use std::collections::BTreeMap;
use std::fs;
use std::io::Write as _;
use std::sync::{Arc, Mutex};

use awaken_resource_contract::{FileStore, FileStoreError, content_id};
use base64::Engine as _;
use zip::write::SimpleFileOptions;

use super::archive::{
    EXPORT_MANIFEST_FILE, EXPORT_SCHEMA_VERSION, ExportBlobEntry, ExportManifest, ExportSkillEntry,
    ExportTableEntry, PortableValue, load_and_verify_export_archive,
};
use super::postgres_io::{
    PgColumnInfo, TypedPgValue, convert_cell_for_pg, export_from_postgres_pools,
    import_to_postgres_pools, pg_column_placeholder, stream_blobs_to_object_store,
    topological_sort_tables, verify_pg_workspace_binding,
};
use super::*;
use crate::config::{LayoutVersion, LocalDataLayout, ResourceStoreBackend};

/// Deterministic in-memory `FileStore` enforcing BLAKE3 content addressing and
/// sorted listing, used to exercise the `ResourceStoreBackend::PostgresObject`
/// transfer seam (FM3) without network credentials.
#[derive(Default)]
struct InMemoryObjectFileStore {
    blobs: Mutex<BTreeMap<String, Vec<u8>>>,
}

#[async_trait::async_trait]
impl FileStore for InMemoryObjectFileStore {
    fn prepare_file_store(
        self: Arc<Self>,
        _resource: Option<Arc<dyn std::any::Any + Send + Sync>>,
    ) -> Result<Arc<dyn FileStore>, FileStoreError> {
        Ok(self)
    }

    async fn put(&self, bytes: &[u8]) -> Result<String, FileStoreError> {
        let id = content_id(bytes);
        self.blobs
            .lock()
            .unwrap()
            .insert(id.clone(), bytes.to_vec());
        Ok(id)
    }

    async fn get(&self, id: &str) -> Result<Option<Vec<u8>>, FileStoreError> {
        Ok(self.blobs.lock().unwrap().get(id).cloned())
    }

    async fn list(&self) -> Result<Vec<String>, FileStoreError> {
        Ok(self.blobs.lock().unwrap().keys().cloned().collect())
    }

    async fn delete(&self, id: &str) -> Result<bool, FileStoreError> {
        Ok(self.blobs.lock().unwrap().remove(id).is_some())
    }
}

fn pg_col(name: &str, data_type: &str, is_nullable: bool) -> PgColumnInfo {
    PgColumnInfo {
        name: name.to_owned(),
        data_type: data_type.to_owned(),
        udt_name: data_type.to_owned(),
        is_nullable,
        is_identity: false,
    }
}

#[test]
fn topological_sort_orders_parents_before_children_deterministically() {
    let tables = vec![
        "child_b".into(),
        "grandchild".into(),
        "parent".into(),
        "child_a".into(),
        "standalone".into(),
    ];
    let edges = vec![
        ("child_a".into(), "parent".into()),
        ("child_b".into(), "parent".into()),
        ("grandchild".into(), "child_b".into()),
    ];
    let ordered = topological_sort_tables(&tables, &edges);
    let pos = |name: &str| ordered.iter().position(|t| t == name).unwrap();
    assert!(pos("parent") < pos("child_a"));
    assert!(pos("parent") < pos("child_b"));
    assert!(pos("child_b") < pos("grandchild"));
    assert_eq!(ordered.len(), 5);
}

#[test]
fn pg_type_conversion_handles_sqlite_to_postgres_dialect_mappings_and_fails_closed() {
    assert_eq!(
        convert_cell_for_pg(
            &PortableValue::Int { i: 1 },
            &pg_col("flag", "boolean", false)
        )
        .unwrap(),
        TypedPgValue::Bool(Some(true))
    );
    assert_eq!(
        convert_cell_for_pg(
            &PortableValue::Int { i: 0 },
            &pg_col("flag", "boolean", false)
        )
        .unwrap(),
        TypedPgValue::Bool(Some(false))
    );
    assert!(
        convert_cell_for_pg(
            &PortableValue::Int { i: 2 },
            &pg_col("flag", "boolean", false)
        )
        .is_err()
    );

    let jsonb_col = pg_col("data", "jsonb", false);
    assert_eq!(pg_column_placeholder(3, &jsonb_col), "$3::jsonb");
    assert_eq!(
        convert_cell_for_pg(
            &PortableValue::Text {
                s: r#"{"a":1}"#.into()
            },
            &jsonb_col
        )
        .unwrap(),
        TypedPgValue::Text(Some(r#"{"a":1}"#.into()))
    );
    assert!(
        convert_cell_for_pg(
            &PortableValue::Text {
                s: "not-json".into()
            },
            &jsonb_col
        )
        .is_err()
    );

    let ts_col = pg_col("created_at", "timestamp with time zone", false);
    assert_eq!(pg_column_placeholder(1, &ts_col), "$1::timestamptz");
    assert_eq!(
        convert_cell_for_pg(
            &PortableValue::Text {
                s: "2026-12-09 10:30:00".into()
            },
            &ts_col
        )
        .unwrap(),
        TypedPgValue::Text(Some("2026-12-09T10:30:00Z".into()))
    );

    let blob_col = pg_col("payload", "bytea", false);
    let b64 = base64::engine::general_purpose::STANDARD.encode(b"\x00\xffhello");
    assert_eq!(
        convert_cell_for_pg(&PortableValue::Blob { b: b64 }, &blob_col).unwrap(),
        TypedPgValue::Bytes(Some(b"\x00\xffhello".to_vec()))
    );

    assert!(convert_cell_for_pg(&PortableValue::Null, &pg_col("x", "bigint", false)).is_err());
    assert_eq!(
        convert_cell_for_pg(&PortableValue::Null, &pg_col("x", "bigint", true)).unwrap(),
        TypedPgValue::Int64(None)
    );
}

#[test]
fn fm5_verify_pg_workspace_binding_fails_closed_on_mismatch() {
    verify_pg_workspace_binding(Some("ws_a"), Some("ws_a")).unwrap();
    verify_pg_workspace_binding(None, Some("ws_a")).unwrap();
    verify_pg_workspace_binding(Some("ws_a"), None).unwrap();
    let err = verify_pg_workspace_binding(Some("ws_a"), Some("ws_b")).unwrap_err();
    assert!(
        err.starts_with("workspace_identity_mismatch:"),
        "FM5 must fail closed with structured prefix: {err}"
    );
}

#[test]
fn fm6_adversarial_export_archive_rejects_tampering_and_zip_slip() {
    let dir = tempfile::tempdir().unwrap();

    // 1. Tampered JSONL table entry -> export_digest_mismatch
    let tampered_table = dir.path().join("tampered-table.zip");
    {
        let file = fs::File::create(&tampered_table).unwrap();
        let mut zip = zip::ZipWriter::new(file);
        let opts = SimpleFileOptions::default();
        let manifest = ExportManifest {
            schema: EXPORT_SCHEMA_VERSION,
            source_backend: "sqlite".into(),
            source_layout_version: Some(2),
            created_at_unix_ms: 1,
            platform_workspace_id: None,
            includes_seal_key: false,
            has_sealed_credentials: false,
            seal_key_fingerprint: None,
            seal_key_sha256: None,
            tables: vec![ExportTableEntry {
                domain: "control".into(),
                table: "t".into(),
                columns: vec!["id".into()],
                row_count: 1,
                path: "tables/control/t.jsonl".into(),
                sha256: content_id(b"[{\"i\":1}]\n"),
            }],
            skills: vec![],
            object_blobs: vec![],
            checkpoints: vec![],
        };
        zip.start_file(EXPORT_MANIFEST_FILE, opts).unwrap();
        zip.write_all(&serde_json::to_vec(&manifest).unwrap())
            .unwrap();
        zip.start_file("tables/control/t.jsonl", opts).unwrap();
        zip.write_all(b"[{\"i\":2}]\n").unwrap();
        zip.finish().unwrap();
    }
    let err = load_and_verify_export_archive(&tampered_table)
        .err()
        .expect("must reject tampered table");
    assert!(err.starts_with("export_digest_mismatch:"), "{err}");

    // 2. Zip-slip path traversal in blob entry -> archive_unsafe_path
    let zip_slip = dir.path().join("zip-slip.zip");
    {
        let file = fs::File::create(&zip_slip).unwrap();
        let mut zip = zip::ZipWriter::new(file);
        let opts = SimpleFileOptions::default();
        let manifest = ExportManifest {
            schema: EXPORT_SCHEMA_VERSION,
            source_backend: "postgres".into(),
            source_layout_version: None,
            created_at_unix_ms: 1,
            platform_workspace_id: None,
            includes_seal_key: false,
            has_sealed_credentials: false,
            seal_key_fingerprint: None,
            seal_key_sha256: None,
            tables: vec![],
            skills: vec![],
            object_blobs: vec![ExportBlobEntry {
                blob_id: content_id(b"evil"),
                size_bytes: 4,
                path: "../outside.bin".into(),
                sha256: content_id(b"evil"),
            }],
            checkpoints: vec![],
        };
        zip.start_file(EXPORT_MANIFEST_FILE, opts).unwrap();
        zip.write_all(&serde_json::to_vec(&manifest).unwrap())
            .unwrap();
        zip.start_file("../outside.bin", opts).unwrap();
        zip.write_all(b"evil").unwrap();
        zip.finish().unwrap();
    }
    let err = load_and_verify_export_archive(&zip_slip)
        .err()
        .expect("must reject zip-slip");
    assert!(err.starts_with("archive_unsafe_path:"), "{err}");

    // 3. Tampered skill JSON -> export_digest_mismatch
    let tampered_skill = dir.path().join("tampered-skill.zip");
    {
        let file = fs::File::create(&tampered_skill).unwrap();
        let mut zip = zip::ZipWriter::new(file);
        let opts = SimpleFileOptions::default();
        let manifest = ExportManifest {
            schema: EXPORT_SCHEMA_VERSION,
            source_backend: "sqlite".into(),
            source_layout_version: Some(2),
            created_at_unix_ms: 1,
            platform_workspace_id: None,
            includes_seal_key: false,
            has_sealed_credentials: false,
            seal_key_fingerprint: None,
            seal_key_sha256: None,
            tables: vec![],
            skills: vec![ExportSkillEntry {
                workspace_id: "ws".into(),
                skill_id: "s".into(),
                path: "skills/ws/s.json".into(),
                sha256: content_id(b"{}"),
            }],
            object_blobs: vec![],
            checkpoints: vec![],
        };
        zip.start_file(EXPORT_MANIFEST_FILE, opts).unwrap();
        zip.write_all(&serde_json::to_vec(&manifest).unwrap())
            .unwrap();
        zip.start_file("skills/ws/s.json", opts).unwrap();
        zip.write_all(b"{\"tampered\":true}").unwrap();
        zip.finish().unwrap();
    }
    let err = load_and_verify_export_archive(&tampered_skill)
        .err()
        .expect("must reject tampered skill");
    assert!(err.starts_with("export_digest_mismatch:"), "{err}");
}

#[tokio::test]
async fn multi_domain_sqlite_export_and_import_preserves_catalog_aead_secrets_memory_files_skills_and_checkpoints()
 {
    // Comprehensive 6-domain + FM3/FM4/FM8 proof:
    // Control Catalog + AEAD Sealed Credential + Memory + Binary File + Skill + Local Checkpoint
    // -> export -> dry-run -> import -> reopen ALL real stores -> decrypt AEAD secret + verify bytes.
    let root = tempfile::tempdir().unwrap();
    let src_dir = root.path().join("src-v2");
    let dst_with_key = root.path().join("dst-with-key");
    let dst_without_key = root.path().join("dst-without-key");
    let archive_with_key = root.path().join("portable-with-key.zip");
    let archive_without_key = root.path().join("portable-without-key.zip");
    let key = [0x55u8; 32];
    let key_hex: String = key.iter().map(|b| format!("{b:02x}")).collect();
    let clock = awaken_time::system_clock();

    let src_layout = LocalDataLayout::new(&src_dir, LayoutVersion::V2Structured);
    src_layout.ensure_directories().unwrap();
    fs::write(src_layout.seal_key_file(), &key_hex).unwrap();
    let ws_id = "workspace_local_multi_domain_fmeca".to_owned();
    let binary_payload = b"\x00\x01\xffawaken-binary-file-evidence".to_vec();
    let uploaded_blob_id;
    let secret_ref = awaken_credential_vault::SecretRef("cred-secret-fm4".into());

    {
        let mut postgres_pools = crate::postgres_pools::ProcessPostgresPools::new(1);
        let resources = crate::process_stores::ProcessResources::open(
            ResourceStoreBackend::EmbeddedConsolidated {
                db_path: src_layout.resources_db(),
                skills_dir: src_layout.skills_dir(),
            },
            crate::PostgresSchemaMode::Migrate,
            clock.clone(),
            &mut postgres_pools,
        )
        .await
        .unwrap();

        // Memory + Binary File + Real Skill
        resources
            .application
            .memory_stores()
            .create(awaken_resource_contract::CreateMemoryStoreCommand {
                workspace_id: ws_id.clone(),
                id: Some("mem-fmeca".into()),
                name: "FMECA Memory".into(),
                description: "round-trip test".into(),
                metadata: Default::default(),
                initial_state: awaken_resource_contract::ResourceState::Active,
                retention_policy: Default::default(),
            })
            .await
            .unwrap();
        resources
            .application
            .authorities()
            .memory_writer()
            .create("mem-fmeca", "/notes/hello.md", "memory survives transfer")
            .await
            .unwrap();
        let file = resources
            .application
            .files()
            .create_uploaded_file(
                &ws_id,
                "evidence.bin".into(),
                "application/octet-stream".into(),
                &binary_payload,
            )
            .await
            .unwrap();
        uploaded_blob_id = file.blob_id;

        let skill_files = vec![awaken_resource_contract::SkillBundleFile {
            path: "SKILL.md".into(),
            content: b"---\ndescription: fmeca fixture\n---\nFMECA skill".to_vec(),
            executable: false,
        }];
        resources
            .application
            .authorities()
            .skill_store()
            .create(
                awaken_resource_contract::SkillDefinition {
                    id: "fmeca-skill".into(),
                    workspace_id: ws_id.clone(),
                    display_title: Some("FMECA Skill".into()),
                    latest_version: 1,
                    last_version: 1,
                    timestamps: Default::default(),
                },
                awaken_resource_contract::SkillVersion {
                    id: "fmeca-skill-v1".into(),
                    skill_id: "fmeca-skill".into(),
                    version: 1,
                    name: "fmeca-skill".into(),
                    description: "fmeca fixture".into(),
                    directory: "/skills/fmeca-skill".into(),
                    bundle_sha256: awaken_resource_contract::skill_bundle_sha256(&skill_files),
                    files: skill_files,
                    created_unix_nanos: 1,
                },
            )
            .await
            .unwrap();

        let stores = crate::open_process_stores(crate::ProcessStoreOpenOptions {
            agent_sessions: None,
            conditional_sessions: None,
            captured_content: None,
            control: src_layout.control_store_config(None, None, None, None, None, None),
            agent_governance: None,
            coordinator: crate::config::CoordinatorStoreConfig {
                sessions: awaken_control::StoreBackend::Sqlite(src_layout.sessions_db()),
                captured_content: awaken_control::StoreBackend::Sqlite(
                    src_layout.captured_content_db(),
                ),
            },
            resources: Some(resources),
            postgres_pools: &mut postgres_pools,
            workspace_root: src_layout.identity_dir(),
            platform_workspace: Some(ws_id.clone()),
            publish_local_workspace: true,
            seal_key: Some(&key),
            role: crate::config::Role::AllInOne,
            postgres_schema: crate::PostgresSchemaMode::Migrate,
            clock: clock.clone(),
        })
        .await
        .unwrap();

        let control = stores.control.as_ref().unwrap();
        control
            .catalog
            .put_provider(awaken_model_catalog::Provider {
                id: awaken_model_catalog::ProviderId::new("fmeca-openai"),
                slug: "fmeca-openai".into(),
                display_name: "FMECA OpenAI".into(),
                version: 1,
            })
            .await
            .unwrap();
        // FM4: Write a real AEAD-sealed secret into Control's SecretStore.
        control
            .secrets
            .put(&secret_ref, "sk-fm4-top-secret-value".to_owned().into())
            .await
            .unwrap();
        drop(stores);
    }

    // Plant one local checkpoint (FM8) and a secret admin-token (must NEVER be exported).
    let cp_rel = "v1/scopes/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa/sessions/bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb/sandboxes/cccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccc/checkpoints/dddddddddddddddddddddddddddddddddddddddddddddddddddddddddddddddd";
    let cp_bytes = b"checkpoint-tar-payload-v1";
    let cp_data = src_layout.checkpoints_dir().join(cp_rel);
    fs::create_dir_all(cp_data.parent().unwrap()).unwrap();
    fs::write(&cp_data, cp_bytes).unwrap();
    fs::write(
        src_layout
            .checkpoints_dir()
            .join(format!("{cp_rel}.meta.json")),
        serde_json::json!({
            "schema": 1,
            "digest": content_id(cp_bytes),
            "metadata_digest": "deadbeef",
            "size_bytes": cp_bytes.len(),
            "created_at_unix_ms": 1000,
            "expires_at_unix_ms": 99999,
            "retired": false
        })
        .to_string(),
    )
    .unwrap();
    fs::write(src_layout.admin_token_file(), "never-export-this-token").unwrap();

    // Export WITHOUT seal key -> FM4 must report has_sealed_credentials=true + fingerprint + warning.
    let export_no_key = export_portable_data(
        ExportSource::LocalOrConfig {
            config_path: None,
            data_dir: Some(src_dir.clone()),
        },
        &archive_without_key,
        false,
        false,
        false,
        true,
        clock.clone(),
    )
    .await
    .unwrap();
    let export_no_key_json: serde_json::Value = serde_json::from_str(&export_no_key).unwrap();
    assert_eq!(export_no_key_json["has_sealed_credentials"], true);
    assert_eq!(export_no_key_json["includes_seal_key"], false);
    assert!(
        export_no_key_json["seal_key_fingerprint"]
            .as_str()
            .is_some()
    );

    // FM3 unit proof: stream_blobs_to_object_store streams exact BLAKE3 binary blob from SQLite export.
    let verified_no_key = load_and_verify_export_archive(&archive_without_key).unwrap();
    let probe_store = InMemoryObjectFileStore::default();
    let streamed_count = stream_blobs_to_object_store(&verified_no_key, &probe_store)
        .await
        .unwrap();
    assert_eq!(streamed_count, 1);
    assert_eq!(
        probe_store.get(&uploaded_blob_id).await.unwrap(),
        Some(binary_payload.clone())
    );

    // Dry-run import without key emits seal_key_warning=true and writes nothing.
    let dry_no_key = import_portable_data(
        &archive_without_key,
        ImportTarget::SqliteDir(dst_without_key.clone()),
        true,
        true,
        clock.clone(),
    )
    .await
    .unwrap();
    let dry_no_key_json: serde_json::Value = serde_json::from_str(&dry_no_key).unwrap();
    assert_eq!(dry_no_key_json["seal_key_warning"], true);
    assert!(!dst_without_key.exists());

    // Export WITH seal key + checkpoints -> import into dst_with_key.
    let export_full = export_portable_data(
        ExportSource::LocalOrConfig {
            config_path: None,
            data_dir: Some(src_dir.clone()),
        },
        &archive_with_key,
        true,
        true,
        false,
        true,
        clock.clone(),
    )
    .await
    .unwrap();
    let export_full_json: serde_json::Value = serde_json::from_str(&export_full).unwrap();
    assert_eq!(export_full_json["checkpoints"], 1);
    assert_eq!(export_full_json["skills"], 1);
    assert_eq!(export_full_json["includes_seal_key"], true);

    let imported_full = import_portable_data(
        &archive_with_key,
        ImportTarget::SqliteDir(dst_with_key.clone()),
        false,
        true,
        clock.clone(),
    )
    .await
    .unwrap();
    let imported_json: serde_json::Value = serde_json::from_str(&imported_full).unwrap();
    assert_eq!(imported_json["checkpoints"], 1);
    assert_eq!(imported_json["seal_key_warning"], false);

    // Reopen ALL real stores in dst_with_key and verify every domain + decrypted secret + checkpoint!
    let dst_layout = LocalDataLayout::resolve(&dst_with_key, None).unwrap();
    assert_eq!(dst_layout.version(), LayoutVersion::V2Structured);
    assert!(!dst_layout.admin_token_file().exists());
    assert_eq!(
        fs::read_to_string(dst_layout.seal_key_file()).unwrap(),
        key_hex
    );
    assert_eq!(
        fs::read(dst_layout.checkpoints_dir().join(cp_rel)).unwrap(),
        cp_bytes
    );

    let mut postgres_pools = crate::postgres_pools::ProcessPostgresPools::new(1);
    let resources = crate::process_stores::ProcessResources::open(
        ResourceStoreBackend::EmbeddedConsolidated {
            db_path: dst_layout.resources_db(),
            skills_dir: dst_layout.skills_dir(),
        },
        crate::PostgresSchemaMode::Migrate,
        clock.clone(),
        &mut postgres_pools,
    )
    .await
    .unwrap();
    assert_eq!(
        resources
            .application
            .authorities()
            .file_store()
            .get(&uploaded_blob_id)
            .await
            .unwrap()
            .unwrap(),
        binary_payload
    );
    assert_eq!(
        resources
            .application
            .authorities()
            .skill_store()
            .version(&ws_id, "fmeca-skill", 1)
            .await
            .unwrap()
            .unwrap()
            .skill_md(),
        Some(b"---\ndescription: fmeca fixture\n---\nFMECA skill".as_slice())
    );
    assert!(
        resources
            .application
            .memory_stores()
            .get(&ws_id, "mem-fmeca")
            .await
            .unwrap()
            .is_some()
    );

    let reopened = crate::open_process_stores(crate::ProcessStoreOpenOptions {
        agent_sessions: None,
        conditional_sessions: None,
        captured_content: None,
        control: dst_layout.control_store_config(None, None, None, None, None, None),
        agent_governance: None,
        coordinator: crate::config::CoordinatorStoreConfig {
            sessions: awaken_control::StoreBackend::Sqlite(dst_layout.sessions_db()),
            captured_content: awaken_control::StoreBackend::Sqlite(
                dst_layout.captured_content_db(),
            ),
        },
        resources: Some(resources),
        postgres_pools: &mut postgres_pools,
        workspace_root: dst_layout.identity_dir(),
        platform_workspace: None,
        publish_local_workspace: true,
        seal_key: Some(&key),
        role: crate::config::Role::AllInOne,
        postgres_schema: crate::PostgresSchemaMode::Migrate,
        clock,
    })
    .await
    .unwrap();

    let control = reopened.control.as_ref().unwrap();
    let provider = control
        .catalog
        .get_provider(&awaken_model_catalog::ProviderId::new("fmeca-openai"))
        .await
        .unwrap();
    assert_eq!(provider.display_name, "FMECA OpenAI");
    // FM4: AEAD secret decrypts identically using the transferred seal key!
    let decrypted = control.secrets.get(&secret_ref).await.unwrap();
    assert_eq!(decrypted.expose_secret(), "sk-fm4-top-secret-value");

    // Non-empty target fails closed with structured prefix.
    let err = import_portable_data(
        &archive_with_key,
        ImportTarget::SqliteDir(dst_with_key),
        false,
        false,
        awaken_time::system_clock(),
    )
    .await
    .unwrap_err();
    assert!(err.starts_with("target_not_empty:"), "{err}");
}

/// Live PostgreSQL + ObjectFileStore bidirectional round-trip (FM3, FM4, FM5, FM7).
/// Runs whenever `AWAKEN_TEST_DATABASE_URL` is configured.
#[tokio::test(flavor = "multi_thread")]
async fn live_postgres_bidirectional_transfer_with_object_file_store_and_fm5_fm7_guards() {
    let Some(base_url) = awaken_reliability_testkit::postgres_fixture_url() else {
        return;
    };
    let root = tempfile::tempdir().unwrap();
    let src_dir = root.path().join("src-sqlite");
    let rt_sqlite_dir = root.path().join("roundtrip-sqlite");
    let sqlite_export_zip = root.path().join("sqlite-to-pg.zip");
    let pg_export_zip = root.path().join("pg-to-sqlite.zip");
    let key = [0x66u8; 32];
    let clock = awaken_time::system_clock();
    let unique = uuid::Uuid::new_v4().simple().to_string();
    let ws_id = format!("workspace_pg_live_{unique}");
    let schema_name = format!("portable_transfer_{}", &unique[..12]);
    let binary_payload = b"\x00\xfe\xedlive-postgres-object-blob".to_vec();
    let secret_ref = awaken_credential_vault::SecretRef(format!("pg-secret-{unique}"));
    let uploaded_blob_id;

    // 1. Seed a real Layout v2 SQLite installation across Control + AEAD Secret + Resources + Binary File + Skill.
    let src_layout = LocalDataLayout::new(&src_dir, LayoutVersion::V2Structured);
    src_layout.ensure_directories().unwrap();
    {
        let mut pg_pools = crate::postgres_pools::ProcessPostgresPools::new(1);
        let resources = crate::process_stores::ProcessResources::open(
            ResourceStoreBackend::EmbeddedConsolidated {
                db_path: src_layout.resources_db(),
                skills_dir: src_layout.skills_dir(),
            },
            crate::PostgresSchemaMode::Migrate,
            clock.clone(),
            &mut pg_pools,
        )
        .await
        .unwrap();
        let file = resources
            .application
            .files()
            .create_uploaded_file(
                &ws_id,
                "live-pg.bin".into(),
                "application/octet-stream".into(),
                &binary_payload,
            )
            .await
            .unwrap();
        uploaded_blob_id = file.blob_id;
        let skill_files = vec![awaken_resource_contract::SkillBundleFile {
            path: "SKILL.md".into(),
            content: b"---\ndescription: pg live\n---\nPG skill".to_vec(),
            executable: false,
        }];
        resources
            .application
            .authorities()
            .skill_store()
            .create(
                awaken_resource_contract::SkillDefinition {
                    id: "pg-skill".into(),
                    workspace_id: ws_id.clone(),
                    display_title: Some("PG Live Skill".into()),
                    latest_version: 1,
                    last_version: 1,
                    timestamps: Default::default(),
                },
                awaken_resource_contract::SkillVersion {
                    id: "pg-skill-v1".into(),
                    skill_id: "pg-skill".into(),
                    version: 1,
                    name: "pg-skill".into(),
                    description: "pg live".into(),
                    directory: "/skills/pg-skill".into(),
                    bundle_sha256: awaken_resource_contract::skill_bundle_sha256(&skill_files),
                    files: skill_files,
                    created_unix_nanos: 1,
                },
            )
            .await
            .unwrap();

        let stores = crate::open_process_stores(crate::ProcessStoreOpenOptions {
            agent_sessions: None,
            conditional_sessions: None,
            captured_content: None,
            control: src_layout.control_store_config(None, None, None, None, None, None),
            agent_governance: None,
            coordinator: crate::config::CoordinatorStoreConfig {
                sessions: awaken_control::StoreBackend::Sqlite(src_layout.sessions_db()),
                captured_content: awaken_control::StoreBackend::Sqlite(
                    src_layout.captured_content_db(),
                ),
            },
            resources: Some(resources),
            postgres_pools: &mut pg_pools,
            workspace_root: src_layout.identity_dir(),
            platform_workspace: Some(ws_id.clone()),
            publish_local_workspace: true,
            seal_key: Some(&key),
            role: crate::config::Role::AllInOne,
            postgres_schema: crate::PostgresSchemaMode::Migrate,
            clock: clock.clone(),
        })
        .await
        .unwrap();
        let control = stores.control.as_ref().unwrap();
        control
            .catalog
            .put_provider(awaken_model_catalog::Provider {
                id: awaken_model_catalog::ProviderId::new("pg-live-provider"),
                slug: "pg-live-provider".into(),
                display_name: "PG Live Provider".into(),
                version: 1,
            })
            .await
            .unwrap();
        control
            .secrets
            .put(&secret_ref, "sk-pg-live-secret".to_owned().into())
            .await
            .unwrap();
        drop(stores);
    }

    // Export portable snapshot from SQLite.
    export_portable_data(
        ExportSource::LocalOrConfig {
            config_path: None,
            data_dir: Some(src_dir.clone()),
        },
        &sqlite_export_zip,
        false,
        false,
        false,
        true,
        clock.clone(),
    )
    .await
    .unwrap();

    // 2. Provision an isolated PostgreSQL schema and migrate canonical schemas into it.
    let admin_pool = awaken_sql_storage::postgres_pool_options()
        .connect(&base_url)
        .await
        .unwrap();
    sqlx::query(sqlx::AssertSqlSafe(format!(
        "CREATE SCHEMA \"{schema_name}\""
    )))
    .execute(&admin_pool)
    .await
    .unwrap();

    let sep = if base_url.contains('?') { '&' } else { '?' };
    let scoped_url = format!("{base_url}{sep}options=-c%20search_path%3D{schema_name}");
    let pg_pool = awaken_sql_storage::postgres_pool_options()
        .connect(&scoped_url)
        .await
        .unwrap();

    // Migrate all real PG Control + Coordinator + Resources tables into `schema_name`.
    let object_store = Arc::new(InMemoryObjectFileStore::default());
    let object_store_port: Arc<dyn FileStore> = object_store.clone();
    {
        let mut pools = crate::postgres_pools::ProcessPostgresPools::new(4);
        let pg_resources = awaken_resource_persistence::open_postgres_with_pool(
            pg_pool.clone(),
            awaken_resource_persistence::SchemaMode::Migrate,
            Some(object_store_port.clone()),
            clock.clone(),
            Arc::new(awaken_resource_contract::LocalInvalidator::new(64)),
        )
        .await
        .unwrap();
        let pg_stores = crate::open_process_stores(crate::ProcessStoreOpenOptions {
            agent_sessions: None,
            conditional_sessions: None,
            captured_content: None,
            control: awaken_control::ControlStoreConfig {
                catalog: awaken_control::StoreBackend::Postgres(scoped_url.clone()),
                credential: awaken_control::StoreBackend::Postgres(scoped_url.clone()),
                config: awaken_control::StoreBackend::Postgres(scoped_url.clone()),
                admin: awaken_control::StoreBackend::Postgres(scoped_url.clone()),
                data_subject: awaken_control::StoreBackend::Postgres(scoped_url.clone()),
                environment: awaken_control::StoreBackend::Postgres(scoped_url.clone()),
            },
            agent_governance: None,
            coordinator: crate::config::CoordinatorStoreConfig {
                sessions: awaken_control::StoreBackend::Postgres(scoped_url.clone()),
                captured_content: awaken_control::StoreBackend::Postgres(scoped_url.clone()),
            },
            resources: Some(crate::process_stores::ProcessResources {
                application: pg_resources,
                invalidator: Arc::new(awaken_resource_contract::LocalInvalidator::new(64)),
            }),
            postgres_pools: &mut pools,
            workspace_root: root.path().join("pg-meta"),
            platform_workspace: Some(ws_id.clone()),
            publish_local_workspace: false,
            seal_key: Some(&key),
            role: crate::config::Role::AllInOne,
            postgres_schema: crate::PostgresSchemaMode::Migrate,
            clock: clock.clone(),
        })
        .await
        .unwrap();
        drop(pg_stores);
    }

    // Seed `awaken_installation_binding` with a MISMATCHED workspace first to prove FM5 on live PG!
    sqlx::query(
        "CREATE TABLE awaken_installation_binding (\
            singleton SMALLINT PRIMARY KEY CHECK (singleton = 1), \
            platform_workspace_id TEXT NOT NULL, \
            binding_origin TEXT NOT NULL, \
            operator_reference TEXT NOT NULL\
        )",
    )
    .execute(&pg_pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO awaken_installation_binding (singleton, platform_workspace_id, binding_origin, operator_reference) \
         VALUES (1, 'wrong-workspace-fm5', 'fresh_initialization', 'test-fm5')",
    )
    .execute(&pg_pool)
    .await
    .unwrap();

    let verified = load_and_verify_export_archive(&sqlite_export_zip).unwrap();
    let domain_urls = single_postgres_domain_map(&scoped_url);
    let pools_map = BTreeMap::from([(scoped_url.clone(), pg_pool.clone())]);

    // FM5 live proof: mismatched PG installation binding fails closed BEFORE any write.
    let fm5_err = import_to_postgres_pools(
        &verified,
        &domain_urls,
        &pools_map,
        Some(object_store_port.clone()),
        false,
        false,
    )
    .await
    .unwrap_err();
    assert!(
        fm5_err.starts_with("workspace_identity_mismatch:"),
        "FM5 live PG mismatch must fail closed: {fm5_err}"
    );
    assert!(object_store.list().await.unwrap().is_empty());

    // Bind PG to the matching workspace ID so normal import & reverse export carry it.
    sqlx::query(
        "UPDATE awaken_installation_binding SET platform_workspace_id = $1 WHERE singleton = 1",
    )
    .bind(&ws_id)
    .execute(&pg_pool)
    .await
    .unwrap();

    // 3. Dry-run PG + ObjectFileStore import writes zero bytes.
    let dry = import_to_postgres_pools(
        &verified,
        &domain_urls,
        &pools_map,
        Some(object_store_port.clone()),
        true,
        true,
    )
    .await
    .unwrap();
    assert!(dry.contains("\"dry_run\": true"), "{dry}");
    assert!(object_store.list().await.unwrap().is_empty());

    // 4. Real PG + ObjectFileStore import (FM3: blobs go to ObjectFileStore, NOT PG file_store_blob!).
    let imported = import_to_postgres_pools(
        &verified,
        &domain_urls,
        &pools_map,
        Some(object_store_port.clone()),
        false,
        true,
    )
    .await
    .unwrap();
    assert!(
        imported.contains("\"uses_object_file_store\": true"),
        "{imported}"
    );
    assert_eq!(
        object_store.get(&uploaded_blob_id).await.unwrap(),
        Some(binary_payload.clone())
    );
    let pg_blob_rows: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM file_store_blob")
        .fetch_one(&pg_pool)
        .await
        .unwrap();
    assert_eq!(
        pg_blob_rows, 0,
        "FM3: PostgresObject must not duplicate blobs in PG"
    );

    // 5. Reopen PostgreSQL Resources in SchemaMode::Verify and verify Skill + File bytes!
    let reopened_pg_res = awaken_resource_persistence::open_postgres_with_pool(
        pg_pool.clone(),
        awaken_resource_persistence::SchemaMode::Verify,
        Some(object_store_port.clone()),
        clock.clone(),
        Arc::new(awaken_resource_contract::LocalInvalidator::new(64)),
    )
    .await
    .unwrap();
    assert_eq!(
        reopened_pg_res
            .authorities()
            .file_store()
            .get(&uploaded_blob_id)
            .await
            .unwrap(),
        Some(binary_payload.clone())
    );
    assert_eq!(
        reopened_pg_res
            .authorities()
            .skill_store()
            .version(&ws_id, "pg-skill", 1)
            .await
            .unwrap()
            .unwrap()
            .skill_md(),
        Some(b"---\ndescription: pg live\n---\nPG skill".as_slice())
    );

    // 6. Second import into now-non-empty PG refuses fail-closed with target_not_empty.
    let dup_err = import_to_postgres_pools(
        &verified,
        &domain_urls,
        &pools_map,
        Some(object_store_port.clone()),
        false,
        false,
    )
    .await
    .unwrap_err();
    assert!(dup_err.starts_with("target_not_empty:"), "{dup_err}");

    // 7. Verify REPEATABLE READ READ ONLY MVCC snapshot isolation on PostgreSQL directly,
    // then run reverse export: PostgreSQL + ObjectFileStore -> portable zip -> SQLite Layout v2!
    {
        sqlx::query("CREATE TEMP TABLE IF NOT EXISTS _noop_check (id INT)")
            .execute(&pg_pool)
            .await
            .unwrap();
        let mut snap_tx = postgres_io::begin_pg_export_snapshot_tx(&pg_pool)
            .await
            .unwrap();
        let isolation: String = sqlx::query_scalar("SHOW transaction_isolation")
            .fetch_one(&mut *snap_tx)
            .await
            .unwrap();
        let read_only: String = sqlx::query_scalar("SHOW transaction_read_only")
            .fetch_one(&mut *snap_tx)
            .await
            .unwrap();
        assert_eq!(isolation, "repeatable read");
        assert_eq!(read_only, "on");

        let count_before: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM file_store_blob")
            .fetch_one(&mut *snap_tx)
            .await
            .unwrap();
        // Concurrent writer commits outside the snapshot tx; snapshot must not observe it.
        sqlx::query("INSERT INTO file_store_blob (id, bytes, size) VALUES ($1, $2, $3)")
            .bind("concurrent_mvcc_probe_blob")
            .bind(&b"probe"[..])
            .bind(5_i64)
            .execute(&pg_pool)
            .await
            .unwrap();
        let count_in_snap: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM file_store_blob")
            .fetch_one(&mut *snap_tx)
            .await
            .unwrap();
        assert_eq!(
            count_in_snap, count_before,
            "REPEATABLE READ snapshot must isolate concurrent committed writes"
        );
        // Read-only enforcement: writing inside snapshot tx must fail closed.
        assert!(
            sqlx::query("DELETE FROM file_store_blob WHERE id = 'concurrent_mvcc_probe_blob'")
                .execute(&mut *snap_tx)
                .await
                .is_err()
        );
        snap_tx.rollback().await.unwrap();
        sqlx::query("DELETE FROM file_store_blob WHERE id = $1")
            .bind("concurrent_mvcc_probe_blob")
            .execute(&pg_pool)
            .await
            .unwrap();
    }

    let pg_exported = export_from_postgres_pools(
        &pools_map,
        Some(object_store_port.clone()),
        &pg_export_zip,
        true,
        99_999,
    )
    .await
    .unwrap();
    assert!(pg_exported.contains("\"object_blobs\": 1"), "{pg_exported}");
    assert!(pg_exported.contains("\"skills\": 1"), "{pg_exported}");
    assert!(
        pg_exported.contains("\"snapshot_isolation\": \"repeatable_read_read_only\""),
        "PG export must run in REPEATABLE READ READ ONLY snapshot tx: {pg_exported}"
    );

    import_portable_data(
        &pg_export_zip,
        ImportTarget::SqliteDir(rt_sqlite_dir.clone()),
        false,
        true,
        clock.clone(),
    )
    .await
    .unwrap();

    // 8. Reopen final SQLite Layout v2 and verify Provider, AEAD Secret, Binary File, and Skill!
    let rt_layout = LocalDataLayout::resolve(&rt_sqlite_dir, None).unwrap();
    let mut pools = crate::postgres_pools::ProcessPostgresPools::new(1);
    let rt_resources = crate::process_stores::ProcessResources::open(
        ResourceStoreBackend::EmbeddedConsolidated {
            db_path: rt_layout.resources_db(),
            skills_dir: rt_layout.skills_dir(),
        },
        crate::PostgresSchemaMode::Migrate,
        clock.clone(),
        &mut pools,
    )
    .await
    .unwrap();
    assert_eq!(
        rt_resources
            .application
            .authorities()
            .file_store()
            .get(&uploaded_blob_id)
            .await
            .unwrap(),
        Some(binary_payload)
    );
    assert_eq!(
        rt_resources
            .application
            .authorities()
            .skill_store()
            .version(&ws_id, "pg-skill", 1)
            .await
            .unwrap()
            .unwrap()
            .skill_md(),
        Some(b"---\ndescription: pg live\n---\nPG skill".as_slice())
    );
    let rt_stores = crate::open_process_stores(crate::ProcessStoreOpenOptions {
        agent_sessions: None,
        conditional_sessions: None,
        captured_content: None,
        control: rt_layout.control_store_config(None, None, None, None, None, None),
        agent_governance: None,
        coordinator: crate::config::CoordinatorStoreConfig {
            sessions: awaken_control::StoreBackend::Sqlite(rt_layout.sessions_db()),
            captured_content: awaken_control::StoreBackend::Sqlite(rt_layout.captured_content_db()),
        },
        resources: Some(rt_resources),
        postgres_pools: &mut pools,
        workspace_root: rt_layout.identity_dir(),
        platform_workspace: Some(ws_id),
        publish_local_workspace: true,
        seal_key: Some(&key),
        role: crate::config::Role::AllInOne,
        postgres_schema: crate::PostgresSchemaMode::Migrate,
        clock,
    })
    .await
    .unwrap();
    let rt_control = rt_stores.control.as_ref().unwrap();
    assert_eq!(
        rt_control
            .catalog
            .get_provider(&awaken_model_catalog::ProviderId::new("pg-live-provider"))
            .await
            .unwrap()
            .display_name,
        "PG Live Provider"
    );
    assert_eq!(
        rt_control
            .secrets
            .get(&secret_ref)
            .await
            .unwrap()
            .expose_secret(),
        "sk-pg-live-secret"
    );

    // P1-B PG exhaustiveness check: every real PostgreSQL table created by canonical
    // migrations must be explicitly classified by `classify_table` (zero silent drift).
    let pg_tables: Vec<String> = sqlx::query_scalar(
        "SELECT table_name FROM information_schema.tables \
         WHERE table_schema = current_schema() AND table_type = 'BASE TABLE' \
         ORDER BY table_name",
    )
    .fetch_all(&pg_pool)
    .await
    .unwrap();
    let mut unclassified_pg = Vec::new();
    for table in &pg_tables {
        if classify_table(table).is_none() {
            unclassified_pg.push(table.clone());
        }
    }
    assert!(
        unclassified_pg.is_empty(),
        "P1-B PG schema completeness contract failed: unclassified PostgreSQL tables: {unclassified_pg:?}"
    );

    pg_pool.close().await;
    let _ = sqlx::query(sqlx::AssertSqlSafe(format!(
        "DROP SCHEMA IF EXISTS \"{schema_name}\" CASCADE"
    )))
    .execute(&admin_pool)
    .await;
    admin_pool.close().await;
}

#[tokio::test]
async fn fm1_export_refuses_running_instance_by_default_and_allows_explicit_online() {
    let root = tempfile::tempdir().unwrap();
    let src_dir = root.path().join("live-src");
    let layout = LocalDataLayout::new(&src_dir, LayoutVersion::V2Structured);
    layout.ensure_directories().unwrap();
    layout.write_manifest().unwrap();
    let pool = awaken_sqlite_pool::EmbeddedSqlite::file(layout.state_dir().join("control.db"))
        .open()
        .await
        .unwrap();
    sqlx::query("CREATE TABLE export_lock_probe (id TEXT PRIMARY KEY)")
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query("INSERT INTO export_lock_probe (id) VALUES ('live_1')")
        .execute(&pool)
        .await
        .unwrap();
    pool.close().await;

    let _active_lock =
        crate::worker_transport::FileLockedInstanceAuthority::acquire(&src_dir).unwrap();
    let clock = awaken_time::system_clock();

    let blocked = root.path().join("blocked-export.zip");
    let err = export_portable_data(
        ExportSource::LocalOrConfig {
            config_path: None,
            data_dir: Some(src_dir.clone()),
        },
        &blocked,
        false,
        false,
        false,
        true,
        clock.clone(),
    )
    .await
    .unwrap_err();
    assert!(
        err.starts_with("instance_lock_held:"),
        "FM1 export must fail closed by default when instance lock is held: {err}"
    );
    assert!(!blocked.exists());

    let online = root.path().join("online-export.zip");
    let report = export_portable_data(
        ExportSource::LocalOrConfig {
            config_path: None,
            data_dir: Some(src_dir),
        },
        &online,
        false,
        false,
        true,
        true,
        clock,
    )
    .await
    .unwrap();
    let parsed: serde_json::Value = serde_json::from_str(&report).unwrap();
    assert_eq!(parsed["online_snapshot"], true);
    assert!(online.is_file());
}

#[tokio::test]
async fn p1_exhaustive_schema_classification_contract_covers_all_canonical_tables() {
    use sqlx::Row as _;

    let root = tempfile::tempdir().unwrap();
    let data_dir = root.path().join("schema-audit");
    let layout = LocalDataLayout::new(&data_dir, LayoutVersion::V2Structured);
    layout.ensure_directories().unwrap();
    let clock = awaken_time::system_clock();
    let key = [0x33u8; 32];

    // Initialize every real Layout v2 SQLite store across all 6 domain DBs.
    {
        let mut pools = crate::postgres_pools::ProcessPostgresPools::new(1);
        let resources = crate::process_stores::ProcessResources::open(
            ResourceStoreBackend::EmbeddedConsolidated {
                db_path: layout.resources_db(),
                skills_dir: layout.skills_dir(),
            },
            crate::PostgresSchemaMode::Migrate,
            clock.clone(),
            &mut pools,
        )
        .await
        .unwrap();
        let stores = crate::open_process_stores(crate::ProcessStoreOpenOptions {
            agent_sessions: None,
            conditional_sessions: None,
            captured_content: None,
            control: layout.control_store_config(None, None, None, None, None, None),
            agent_governance: None,
            coordinator: crate::config::CoordinatorStoreConfig {
                sessions: awaken_control::StoreBackend::Sqlite(layout.sessions_db()),
                captured_content: awaken_control::StoreBackend::Sqlite(
                    layout.captured_content_db(),
                ),
            },
            resources: Some(resources),
            postgres_pools: &mut pools,
            workspace_root: layout.identity_dir(),
            platform_workspace: Some("ws_schema_contract".into()),
            publish_local_workspace: true,
            seal_key: Some(&key),
            role: crate::config::Role::AllInOne,
            postgres_schema: crate::PostgresSchemaMode::Migrate,
            clock: clock.clone(),
        })
        .await
        .unwrap();
        drop(stores);
    }
    let dispatch = awaken_dispatch::SqliteDispatchStore::open(
        layout.dispatch_db().to_str().unwrap(),
        clock.clone(),
    )
    .await
    .unwrap();
    drop(dispatch);
    let iam = awaken_control::embedded_iam_for_tenant_in_layout(
        &layout.iam_dir(),
        &layout.identity_dir(),
        "local",
        "ws_schema_contract",
        Box::new(awaken_iam_core::EntitlementEngine::unlicensed()),
        clock,
    )
    .unwrap();
    drop(iam);

    // Audited allowlist of tables whose columns contain `secret`/`credential`/`private_key`
    // substrings but are NOT sealed by `control-seal.key` (e.g. embedded IAM password/token
    // auth tables or non-AEAD metadata references). Any new AEAD secret table MUST match
    // `is_credential_table`, not be silently added here.
    let non_aead_secret_like_allowlist: std::collections::BTreeSet<&str> = [
        "iam_users",
        "iam_api_keys",
        "iam_oauth_clients",
        "iam_sessions",
        "iam_signing_keys",
        "iam_refresh_tokens",
    ]
    .into_iter()
    .collect();

    let mut unclassified = Vec::new();
    let mut domain_mismatches = Vec::new();
    let mut missing_credential_markers = Vec::new();
    let mut total_tables_audited = 0usize;

    for (rel_label, db_path) in layout.sqlite_database_files() {
        assert!(
            db_path.is_file(),
            "expected canonical Layout v2 DB {}",
            db_path.display()
        );
        let expected_domain = domain_for_sqlite_label(rel_label);
        let pool = awaken_sqlite_pool::EmbeddedSqlite::read_only(&db_path)
            .open()
            .await
            .unwrap();
        let tables: Vec<String> = sqlx::query_scalar(
            "SELECT name FROM sqlite_master WHERE type = 'table' AND sql IS NOT NULL ORDER BY name",
        )
        .fetch_all(&pool)
        .await
        .unwrap();

        for table in tables {
            total_tables_audited += 1;
            match classify_table(&table) {
                None => unclassified.push(format!("{expected_domain}:{table}")),
                Some(TableTransferClass::LedgerOrInternal | TableTransferClass::PostgresOnly) => {}
                Some(TableTransferClass::SkillAggregate | TableTransferClass::FileBlob) => {
                    if expected_domain != "resources" {
                        domain_mismatches.push(format!(
                            "{table}: owned by {expected_domain}, classified as resources"
                        ));
                    }
                }
                Some(
                    TableTransferClass::DomainData(classified_domain)
                    | TableTransferClass::Credential(classified_domain),
                ) => {
                    if classified_domain != expected_domain {
                        domain_mismatches.push(format!(
                            "{table}: owned by {expected_domain}, classified as {classified_domain}"
                        ));
                    }
                }
            }

            if is_ledger_or_internal_table(&table) {
                continue;
            }
            let pragma_sql = format!("PRAGMA table_info({})", quote_ident(&table));
            let col_rows = sqlx::query(sqlx::AssertSqlSafe(pragma_sql))
                .fetch_all(&pool)
                .await
                .unwrap();
            let mut looks_sensitive = table.contains("ciphertext")
                || table.contains("sealed")
                || table.contains("secret")
                || table.contains("credential")
                || table.contains("private_key");
            for col_row in col_rows {
                let col_name: String = col_row.try_get("name").unwrap();
                let lower = col_name.to_ascii_lowercase();
                if lower.contains("ciphertext")
                    || lower.contains("sealed_")
                    || lower.contains("encrypted_")
                    || lower.contains("private_key")
                {
                    looks_sensitive = true;
                }
            }
            if looks_sensitive
                && !is_credential_table(&table)
                && !non_aead_secret_like_allowlist.contains(table.as_str())
            {
                missing_credential_markers.push(format!("{expected_domain}:{table}"));
            }
        }
        pool.close().await;
    }

    assert!(
        total_tables_audited >= 30,
        "expected >= 30 canonical Layout v2 tables audited, got {total_tables_audited}"
    );
    assert!(
        unclassified.is_empty(),
        "P1-B contract failed: unclassified canonical tables (update `explicit_domain_for_table`): {unclassified:?}"
    );
    assert!(
        domain_mismatches.is_empty(),
        "P1-B contract failed: domain classification mismatches between Layout v2 DB owner and `explicit_domain_for_table`: {domain_mismatches:?}"
    );
    assert!(
        missing_credential_markers.is_empty(),
        "P1-B FM4 contract failed: sensitive/ciphertext tables missing `is_credential_table` coverage: {missing_credential_markers:?}"
    );
}

#[tokio::test]
async fn p2_streaming_export_and_import_handles_large_batches_and_multi_megabyte_payloads() {
    let root = tempfile::tempdir().unwrap();
    let src_dir = root.path().join("stream-src");
    let dst_dir = root.path().join("stream-dst");
    let archive_path = root.path().join("stream-export.zip");
    let clock = awaken_time::system_clock();
    let key = [0x99u8; 32];

    let src_layout = LocalDataLayout::new(&src_dir, LayoutVersion::V2Structured);
    src_layout.ensure_directories().unwrap();

    // Seed 160 catalog providers (>2x the 64-row streaming channel capacity),
    // a 2 MiB binary file blob, and a 512 KiB checkpoint payload.
    let large_blob: Vec<u8> = (0..(2 * 1024 * 1024))
        .map(|i| ((i * 31 + 17) & 0xff) as u8)
        .collect();
    let large_blob_id: String;
    {
        let mut pools = crate::postgres_pools::ProcessPostgresPools::new(1);
        let resources = crate::process_stores::ProcessResources::open(
            ResourceStoreBackend::EmbeddedConsolidated {
                db_path: src_layout.resources_db(),
                skills_dir: src_layout.skills_dir(),
            },
            crate::PostgresSchemaMode::Migrate,
            clock.clone(),
            &mut pools,
        )
        .await
        .unwrap();
        large_blob_id = resources
            .application
            .authorities()
            .file_store()
            .put(&large_blob)
            .await
            .unwrap();
        let stores = crate::open_process_stores(crate::ProcessStoreOpenOptions {
            agent_sessions: None,
            conditional_sessions: None,
            captured_content: None,
            control: src_layout.control_store_config(None, None, None, None, None, None),
            agent_governance: None,
            coordinator: crate::config::CoordinatorStoreConfig {
                sessions: awaken_control::StoreBackend::Sqlite(src_layout.sessions_db()),
                captured_content: awaken_control::StoreBackend::Sqlite(
                    src_layout.captured_content_db(),
                ),
            },
            resources: Some(resources),
            postgres_pools: &mut pools,
            workspace_root: src_layout.identity_dir(),
            platform_workspace: Some("ws_stream_p2".into()),
            publish_local_workspace: true,
            seal_key: Some(&key),
            role: crate::config::Role::AllInOne,
            postgres_schema: crate::PostgresSchemaMode::Migrate,
            clock: clock.clone(),
        })
        .await
        .unwrap();
        let catalog = &stores.control.as_ref().unwrap().catalog;
        for idx in 0..160u32 {
            let slug = format!("stream-provider-{idx:03}");
            catalog
                .put_provider(awaken_model_catalog::Provider {
                    id: awaken_model_catalog::ProviderId::new(&slug),
                    slug: slug.clone(),
                    display_name: format!("Stream Provider {idx}"),
                    version: 1,
                })
                .await
                .unwrap();
        }
        drop(stores);
    }
    src_layout.write_manifest().unwrap();

    let cp_rel = "v1/scopes/1111111111111111111111111111111111111111111111111111111111111111/sessions/2222222222222222222222222222222222222222222222222222222222222222/sandboxes/3333333333333333333333333333333333333333333333333333333333333333/checkpoints/4444444444444444444444444444444444444444444444444444444444444444";
    let cp_bytes: Vec<u8> = (0..(512 * 1024))
        .map(|i| ((i * 13 + 7) & 0xff) as u8)
        .collect();
    let cp_data = src_layout.checkpoints_dir().join(cp_rel);
    fs::create_dir_all(cp_data.parent().unwrap()).unwrap();
    fs::write(&cp_data, &cp_bytes).unwrap();
    fs::write(
        src_layout
            .checkpoints_dir()
            .join(format!("{cp_rel}.meta.json")),
        serde_json::json!({
            "digest": content_id(&cp_bytes),
            "size_bytes": cp_bytes.len(),
            "retired": false
        })
        .to_string(),
    )
    .unwrap();

    // Stream-export -> Pass 1 verify -> Stream-import -> Verify byte-for-byte integrity!
    export_portable_data(
        ExportSource::LocalOrConfig {
            config_path: None,
            data_dir: Some(src_dir),
        },
        &archive_path,
        false,
        true,
        false,
        true,
        clock.clone(),
    )
    .await
    .unwrap();

    import_portable_data(
        &archive_path,
        ImportTarget::SqliteDir(dst_dir.clone()),
        false,
        true,
        clock.clone(),
    )
    .await
    .unwrap();

    let dst_layout = LocalDataLayout::resolve(&dst_dir, None).unwrap();
    assert_eq!(
        fs::read(dst_layout.checkpoints_dir().join(cp_rel)).unwrap(),
        cp_bytes
    );

    let mut pools = crate::postgres_pools::ProcessPostgresPools::new(1);
    let dst_resources = crate::process_stores::ProcessResources::open(
        ResourceStoreBackend::EmbeddedConsolidated {
            db_path: dst_layout.resources_db(),
            skills_dir: dst_layout.skills_dir(),
        },
        crate::PostgresSchemaMode::Migrate,
        clock.clone(),
        &mut pools,
    )
    .await
    .unwrap();
    assert_eq!(
        dst_resources
            .application
            .authorities()
            .file_store()
            .get(&large_blob_id)
            .await
            .unwrap(),
        Some(large_blob)
    );
    let dst_stores = crate::open_process_stores(crate::ProcessStoreOpenOptions {
        agent_sessions: None,
        conditional_sessions: None,
        captured_content: None,
        control: dst_layout.control_store_config(None, None, None, None, None, None),
        agent_governance: None,
        coordinator: crate::config::CoordinatorStoreConfig {
            sessions: awaken_control::StoreBackend::Sqlite(dst_layout.sessions_db()),
            captured_content: awaken_control::StoreBackend::Sqlite(
                dst_layout.captured_content_db(),
            ),
        },
        resources: Some(dst_resources),
        postgres_pools: &mut pools,
        workspace_root: dst_layout.identity_dir(),
        platform_workspace: Some("ws_stream_p2".into()),
        publish_local_workspace: true,
        seal_key: Some(&key),
        role: crate::config::Role::AllInOne,
        postgres_schema: crate::PostgresSchemaMode::Migrate,
        clock,
    })
    .await
    .unwrap();
    let dst_catalog = &dst_stores.control.as_ref().unwrap().catalog;
    for idx in [0u32, 63, 64, 127, 159] {
        let slug = format!("stream-provider-{idx:03}");
        assert_eq!(
            dst_catalog
                .get_provider(&awaken_model_catalog::ProviderId::new(&slug))
                .await
                .unwrap()
                .display_name,
            format!("Stream Provider {idx}")
        );
    }
}

#[test]
fn live_postgres_bidirectional_transfer_fixture_admission() {
    awaken_reliability_testkit::assert_postgres_fixture_child_contract(
        "portable_data_transfer::tests::live_postgres_bidirectional_transfer_with_object_file_store_and_fm5_fm7_guards",
    );
}

#[tokio::test]
async fn import_to_sqlite_rejects_foreign_key_violation_and_leaves_target_empty() {
    let dir = tempfile::tempdir().unwrap();
    let archive_path = dir.path().join("fk-violation.zip");
    let fk_row = b"[{\"s\":\"sesn_missing_parent\"},{\"s\":\"vault_orphan\"}]\n";
    {
        let file = fs::File::create(&archive_path).unwrap();
        let mut zip = zip::ZipWriter::new(file);
        let opts = SimpleFileOptions::default();
        let manifest = ExportManifest {
            schema: EXPORT_SCHEMA_VERSION,
            source_backend: "sqlite".into(),
            source_layout_version: Some(2),
            created_at_unix_ms: 1,
            platform_workspace_id: Some("ws_fk_test".into()),
            includes_seal_key: false,
            has_sealed_credentials: false,
            seal_key_fingerprint: None,
            seal_key_sha256: None,
            tables: vec![ExportTableEntry {
                domain: "sessions".into(),
                table: "managed_session_vault_reference".into(),
                columns: vec!["session_id".into(), "vault_id".into()],
                row_count: 1,
                path: "tables/sessions/managed_session_vault_reference.jsonl".into(),
                sha256: content_id(fk_row),
            }],
            skills: vec![],
            object_blobs: vec![],
            checkpoints: vec![],
        };
        zip.start_file(EXPORT_MANIFEST_FILE, opts).unwrap();
        zip.write_all(&serde_json::to_vec(&manifest).unwrap())
            .unwrap();
        zip.start_file(
            "tables/sessions/managed_session_vault_reference.jsonl",
            opts,
        )
        .unwrap();
        zip.write_all(fk_row).unwrap();
        zip.finish().unwrap();
    }

    let target_dir = dir.path().join("fk-target");
    let clock = awaken_time::system_clock();
    let err = import_portable_data(
        &archive_path,
        ImportTarget::SqliteDir(target_dir.clone()),
        false,
        false,
        clock,
    )
    .await
    .expect_err("import_to_sqlite must reject foreign key violation");
    assert!(
        err.contains("foreign_key_check") || err.contains("foreign key"),
        "expected foreign_key_check error, got: {err}"
    );
    assert!(
        !target_dir.exists(),
        "failed import_to_sqlite must leave target_dir absent so retry does not hit target_not_empty"
    );
}

#[tokio::test]
async fn export_and_import_config_routing_is_symmetric_and_rejects_conflicting_pg_flags() {
    let dir = tempfile::tempdir().unwrap();
    let clock = awaken_time::system_clock();

    // 1. Seed a tiny local SQLite Layout v2 installation + export via `--config sqlite.toml`.
    let src_dir = dir.path().join("sqlite-src");
    let src_layout = LocalDataLayout::new(&src_dir, LayoutVersion::V2Structured);
    src_layout.ensure_directories().unwrap();
    src_layout.write_manifest().unwrap();
    fs::write(src_layout.workspace_id_file(), "ws_cfg_sym").unwrap();

    let src_cfg = dir.path().join("sqlite-src.toml");
    fs::write(
        &src_cfg,
        format!("data_dir = {:?}\n", src_dir.to_string_lossy()),
    )
    .unwrap();
    let exported_zip = dir.path().join("cfg-export.zip");
    export_portable_data(
        ExportSource::LocalOrConfig {
            config_path: Some(src_cfg),
            data_dir: None,
        },
        &exported_zip,
        false,
        false,
        false,
        true,
        clock.clone(),
    )
    .await
    .unwrap();

    // 2. Symmetric `import --config sqlite-dst.toml` must import into SQLite Layout v2.
    let dst_dir = dir.path().join("sqlite-dst");
    let dst_cfg = dir.path().join("sqlite-dst.toml");
    fs::write(
        &dst_cfg,
        format!("data_dir = {:?}\n", dst_dir.to_string_lossy()),
    )
    .unwrap();
    let imported = import_portable_data(
        &exported_zip,
        ImportTarget::Config(dst_cfg),
        false,
        true,
        clock.clone(),
    )
    .await
    .expect("import --config pointing to SQLite deployment must succeed symmetrically");
    assert!(imported.contains("\"target\": \"sqlite\""), "{imported}");
    assert_eq!(
        fs::read_to_string(dst_dir.join("identity/platform-workspace-id")).unwrap(),
        "ws_cfg_sym"
    );

    // 3. PG config combined with `--data-dir` or SQLite-only flags must fail closed.
    let pg_url = "postgres://user:pass@127.0.0.1:5432/unused";
    let pg_url_file = dir.path().join("pg.url");
    fs::write(&pg_url_file, format!("{pg_url}\n")).unwrap();
    let seal_key_hex = "00112233445566778899aabbccddeeff00112233445566778899aabbccddeeff"; // awaken-allow(secret): unit test fixture
    let pg_cfg = dir.path().join("pg.toml");
    fs::write(
        &pg_cfg,
        format!(
            "identity_mode = \"no-login\"\ncontrol_seal_key = {seal_key_hex:?}\nruntime_database_url = {pg_url:?}\nresource_database_url = {pg_url:?}\ncatalog_db = {pg_url:?}\ncredential_db = {pg_url:?}\nconfig_db = {pg_url:?}\nadmin_db = {pg_url:?}\ndata_subject_db = {pg_url:?}\nenvironment_db = {pg_url:?}\nsessions_db = {pg_url:?}\ncaptured_content_db = {pg_url:?}\n",
        ),
    )
    .unwrap();
    let unused_out = dir.path().join("should-not-exist.zip");

    let err_conflict = export_portable_data(
        ExportSource::LocalOrConfig {
            config_path: Some(pg_cfg.clone()),
            data_dir: Some(src_dir.clone()),
        },
        &unused_out,
        false,
        false,
        false,
        false,
        clock.clone(),
    )
    .await
    .expect_err("combining PostgreSQL --config with --data-dir must fail closed");
    assert!(
        err_conflict.contains("--data-dir"),
        "expected --data-dir conflict error, got: {err_conflict}"
    );

    let err_cp = export_portable_data(
        ExportSource::LocalOrConfig {
            config_path: Some(pg_cfg.clone()),
            data_dir: None,
        },
        &unused_out,
        false,
        true,
        false,
        false,
        clock.clone(),
    )
    .await
    .expect_err("PostgreSQL export with --include-checkpoints must fail closed");
    assert!(err_cp.contains("--include-checkpoints"), "{err_cp}");

    let err_seal = export_portable_data(
        ExportSource::PostgresUrlFile(pg_url_file),
        &unused_out,
        true,
        false,
        false,
        false,
        clock,
    )
    .await
    .expect_err("PostgreSQL URL-file export with --include-seal-key must fail closed");
    assert!(err_seal.contains("--include-seal-key"), "{err_seal}");
}

#[test]
fn rejects_agent_object_storage_and_fs_store_backends_for_portable_transfer() {
    let dir = tempfile::tempdir().expect("tempdir");
    let mut deployment = ResolvedDeployment::load(
        ConfigOverrides {
            data_dir: Some(dir.path().to_path_buf()),
            ..Default::default()
        },
        awaken_time::system_clock(),
    )
    .expect("load local deployment");

    assert!(
        reject_unsupported_portable_transfer_backends(&deployment, "export").is_ok(),
        "standard local SQLite deployment must remain exportable"
    );

    deployment.runtime.store = awaken_deployment_config::StoreKind::Fs;
    let fs_err = reject_unsupported_portable_transfer_backends(&deployment, "export")
        .expect_err("store = fs must fail closed for portable export");
    assert!(fs_err.contains("store = \"fs\""), "{fs_err}");

    deployment.runtime.store = awaken_deployment_config::StoreKind::Sqlite;
    deployment.agent_object_storage = Some(awaken_coordinator::AgentObjectStorageConfig {
        bucket: "awaken-test-bucket".to_owned(),
        prefix: String::new(),
        region: Some("us-east-1".to_owned()),
        endpoint: None,
        allow_http: false,
        default_scope: "default".to_owned(),
    });
    let obj_err = reject_unsupported_portable_transfer_backends(&deployment, "import")
        .expect_err("agent_object_storage must fail closed for portable import");
    assert!(obj_err.contains("agent_object_storage"), "{obj_err}");
}
