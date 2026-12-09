// @formal surface requirement=assembly.binary_roles.role_assembly
// @formal reason: Local SQLite source and sink for portable logical snapshots (ADR-0109); uses
// @formal reason: read-only VACUUM INTO snapshots on export, canonical store openers (zero DDL)
// @formal reason: on import, and FsSkillStore hex-encoded path translation.
//! SQLite source and Layout v2 SQLite sink for portable data transfer.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use awaken_resource_contract::content_id;
use awaken_sqlite_pool::EmbeddedSqlite;
use awaken_time::WallClock;
use base64::Engine as _;
use sqlx::{Row as _, TypeInfo as _, ValueRef as _};

use crate::config::{LayoutVersion, LocalDataLayout, ResourceStoreBackend};

use super::archive::{
    EXPORT_SCHEMA_VERSION, ExportCheckpointEntry, ExportManifest, ExportSkillEntry,
    ExportStagingDir, ExportTableEntry, PortableValue, SEAL_KEY_ARCHIVE_PATH,
    VerifiedExportArchive, seal_key_fingerprint, write_export_archive,
};
use super::{
    domain_for_sqlite_label, hex_decode_utf8, hex_encode_utf8, is_credential_table,
    is_ledger_or_internal_table, is_preseeded_migration_table, is_trigger_populated_table,
    quote_ident,
};

pub(super) async fn export_from_sqlite(
    layout: &LocalDataLayout,
    output: &Path,
    include_seal_key: bool,
    include_checkpoints: bool,
    json: bool,
    now_ms: u64,
) -> Result<String, String> {
    let staging = ExportStagingDir::create(now_ms)?;
    let mut table_entries = Vec::new();
    let mut staged_files: Vec<(String, Vec<u8>)> = Vec::new();
    let mut seen_tables = BTreeSet::new();

    for (rel_label, db_path) in layout.sqlite_database_files() {
        if !db_path.is_file() {
            continue;
        }
        let domain = domain_for_sqlite_label(rel_label);
        let snap_path = staging
            .path()
            .join(format!("{}.sqlite", rel_label.replace('/', "_")));
        snapshot_sqlite_read_only(&db_path, &snap_path).await?;
        let exported = export_sqlite_file(&snap_path, domain, &mut seen_tables).await?;
        for (entry, bytes) in exported {
            staged_files.push((entry.path.clone(), bytes));
            table_entries.push(entry);
        }
    }

    let mut skill_entries = Vec::new();
    collect_skill_aggregates(&layout.skills_dir(), &mut skill_entries, &mut staged_files)?;

    let mut checkpoint_entries = Vec::new();
    if include_checkpoints {
        collect_local_checkpoints(
            &layout.checkpoints_dir(),
            &mut checkpoint_entries,
            &mut staged_files,
        )?;
    }

    let workspace_file = layout.workspace_id_file();
    let platform_workspace_id = if workspace_file.is_file() {
        let trimmed = fs::read_to_string(&workspace_file)
            .map_err(|error| format!("read {}: {error}", workspace_file.display()))?
            .trim()
            .to_owned();
        (!trimmed.is_empty()).then_some(trimmed)
    } else {
        None
    };

    let has_sealed_credentials = table_entries
        .iter()
        .any(|entry| is_credential_table(&entry.table) && entry.row_count > 0);

    let seal_file = layout.seal_key_file();
    let (seal_key_fingerprint_val, seal_key_sha256) = if seal_file.is_file() {
        let bytes = fs::read(&seal_file)
            .map_err(|error| format!("read {}: {error}", seal_file.display()))?;
        let fp = Some(seal_key_fingerprint(&bytes));
        if include_seal_key {
            let sha = content_id(&bytes);
            staged_files.push((SEAL_KEY_ARCHIVE_PATH.to_owned(), bytes));
            (fp, Some(sha))
        } else {
            (fp, None)
        }
    } else {
        (None, None)
    };

    let total_rows: u64 = table_entries.iter().map(|entry| entry.row_count).sum();
    let manifest = ExportManifest {
        schema: EXPORT_SCHEMA_VERSION,
        source_backend: "sqlite".to_owned(),
        source_layout_version: Some(layout.version().number()),
        created_at_unix_ms: now_ms,
        platform_workspace_id: platform_workspace_id.clone(),
        includes_seal_key: seal_key_sha256.is_some(),
        has_sealed_credentials,
        seal_key_fingerprint: seal_key_fingerprint_val.clone(),
        seal_key_sha256,
        tables: table_entries.clone(),
        skills: skill_entries.clone(),
        object_blobs: Vec::new(),
        checkpoints: checkpoint_entries.clone(),
    };

    write_export_archive(output, &staging, &manifest, &staged_files)?;

    if json {
        return serde_json::to_string_pretty(&serde_json::json!({
            "source_backend": "sqlite",
            "output": output,
            "source_layout": layout.version().as_str(),
            "platform_workspace_id": platform_workspace_id,
            "tables": table_entries.len(),
            "rows": total_rows,
            "skills": skill_entries.len(),
            "checkpoints": checkpoint_entries.len(),
            "has_sealed_credentials": has_sealed_credentials,
            "seal_key_fingerprint": seal_key_fingerprint_val,
            "includes_seal_key": manifest.includes_seal_key,
        }))
        .map_err(|error| format!("encode export report: {error}"));
    }

    let seal_line = if manifest.includes_seal_key {
        format!(
            "included (fingerprint {}; keep private!)",
            seal_key_fingerprint_val.as_deref().unwrap_or("none")
        )
    } else if has_sealed_credentials {
        format!(
            "excluded (WARNING: archive holds sealed credentials; target requires seal key fingerprint {})",
            seal_key_fingerprint_val.as_deref().unwrap_or("unknown")
        )
    } else {
        "excluded (use --include-seal-key to bundle)".to_owned()
    };

    Ok(format!(
        "Exported portable logical snapshot to {}\n  source        : sqlite ({})\n  workspace id  : {}\n  tables        : {}\n  rows          : {}\n  skills        : {}\n  checkpoints   : {}\n  seal key      : {}\n  excluded      : admin-token, active sandboxes, runtime scratch",
        output.display(),
        layout.version().as_str(),
        platform_workspace_id.as_deref().unwrap_or("(none)"),
        table_entries.len(),
        total_rows,
        skill_entries.len(),
        checkpoint_entries.len(),
        seal_line,
    ))
}

async fn snapshot_sqlite_read_only(source: &Path, destination: &Path) -> Result<(), String> {
    let dest_str = destination
        .to_str()
        .ok_or_else(|| format!("non-UTF-8 snapshot destination: {}", destination.display()))?;
    let pool = EmbeddedSqlite::read_only(source)
        .open()
        .await
        .map_err(|error| format!("open {} read-only: {error}", source.display()))?;
    let result = sqlx::query("VACUUM INTO ?1")
        .bind(dest_str)
        .execute(&pool)
        .await;
    pool.close().await;
    result
        .map(|_| ())
        .map_err(|error| format!("VACUUM INTO snapshot of {}: {error}", source.display()))
}

async fn export_sqlite_file(
    sqlite_path: &Path,
    domain: &str,
    seen_tables: &mut BTreeSet<String>,
) -> Result<Vec<(ExportTableEntry, Vec<u8>)>, String> {
    let pool = EmbeddedSqlite::read_only(sqlite_path)
        .open()
        .await
        .map_err(|error| format!("open snapshot {}: {error}", sqlite_path.display()))?;

    let tables: Vec<String> = sqlx::query_scalar(
        "SELECT name FROM sqlite_master WHERE type = 'table' AND sql IS NOT NULL ORDER BY name",
    )
    .fetch_all(&pool)
    .await
    .map_err(|error| format!("list tables in {}: {error}", sqlite_path.display()))?;

    let mut out = Vec::new();
    for table in tables {
        if is_ledger_or_internal_table(&table) {
            continue;
        }
        if !seen_tables.insert(table.clone()) {
            pool.close().await;
            return Err(format!(
                "duplicate table {table:?} encountered while exporting local databases"
            ));
        }
        let quoted_table = quote_ident(&table);
        // Audited: `table` originates directly from `sqlite_master` and is double-quoted.
        let pragma_sql = format!("PRAGMA table_info({quoted_table})");
        let col_rows = sqlx::query(sqlx::AssertSqlSafe(pragma_sql))
            .fetch_all(&pool)
            .await
            .map_err(|error| format!("inspect columns for {table}: {error}"))?;
        let columns: Vec<String> = col_rows
            .iter()
            .map(|row| row.try_get::<String, _>("name"))
            .collect::<Result<Vec<_>, _>>()
            .map_err(|error| format!("decode column names for {table}: {error}"))?;
        if columns.is_empty() {
            continue;
        }

        let col_list = columns
            .iter()
            .map(|col| quote_ident(col))
            .collect::<Vec<_>>()
            .join(", ");
        // Audited: `col_list` and `quoted_table` are verified `sqlite_master` identifiers.
        let select_sql = format!("SELECT {col_list} FROM {quoted_table}");
        let rows = sqlx::query(sqlx::AssertSqlSafe(select_sql))
            .fetch_all(&pool)
            .await
            .map_err(|error| format!("select rows from {table}: {error}"))?;

        let mut jsonl = Vec::new();
        for row in &rows {
            let mut cells = Vec::with_capacity(columns.len());
            for idx in 0..columns.len() {
                cells.push(read_sqlite_cell(row, idx, &table)?);
            }
            let encoded = serde_json::to_vec(&cells)
                .map_err(|error| format!("encode row for {table}: {error}"))?;
            jsonl.extend_from_slice(&encoded);
            jsonl.push(b'\n');
        }

        let sha256 = content_id(&jsonl);
        let archive_path = format!("tables/{domain}/{table}.jsonl");
        out.push((
            ExportTableEntry {
                domain: domain.to_owned(),
                table,
                columns,
                row_count: rows.len() as u64,
                path: archive_path,
                sha256,
            },
            jsonl,
        ));
    }

    pool.close().await;
    Ok(out)
}

fn read_sqlite_cell(
    row: &sqlx::sqlite::SqliteRow,
    idx: usize,
    table: &str,
) -> Result<PortableValue, String> {
    let raw = row
        .try_get_raw(idx)
        .map_err(|error| format!("read cell {idx} in {table}: {error}"))?;
    if raw.is_null() {
        return Ok(PortableValue::Null);
    }
    match raw.type_info().name() {
        "INTEGER" => {
            let v: i64 = row
                .try_get(idx)
                .map_err(|error| format!("decode INTEGER col {idx} in {table}: {error}"))?;
            Ok(PortableValue::Int { i: v })
        }
        "REAL" => {
            let v: f64 = row
                .try_get(idx)
                .map_err(|error| format!("decode REAL col {idx} in {table}: {error}"))?;
            Ok(PortableValue::Real { f: v })
        }
        "BLOB" => {
            let bytes: Vec<u8> = row
                .try_get(idx)
                .map_err(|error| format!("decode BLOB col {idx} in {table}: {error}"))?;
            Ok(PortableValue::Blob {
                b: base64::engine::general_purpose::STANDARD.encode(bytes),
            })
        }
        _ => {
            let s: String = row
                .try_get(idx)
                .map_err(|error| format!("decode TEXT col {idx} in {table}: {error}"))?;
            Ok(PortableValue::Text { s })
        }
    }
}

fn collect_skill_aggregates(
    skills_dir: &Path,
    entries: &mut Vec<ExportSkillEntry>,
    staged_files: &mut Vec<(String, Vec<u8>)>,
) -> Result<(), String> {
    if !skills_dir.is_dir() {
        return Ok(());
    }
    let mut workspace_dirs: Vec<PathBuf> = fs::read_dir(skills_dir)
        .map_err(|error| format!("read {}: {error}", skills_dir.display()))?
        .filter_map(Result::ok)
        .map(|entry| entry.path())
        .filter(|path| path.is_dir())
        .collect();
    workspace_dirs.sort();

    for ws_dir in workspace_dirs {
        let Some(ws_hex) = ws_dir.file_name().and_then(|s| s.to_str()) else {
            continue;
        };
        let workspace_id = hex_decode_utf8(ws_hex)?;
        let mut skill_files: Vec<PathBuf> = fs::read_dir(&ws_dir)
            .map_err(|error| format!("read {}: {error}", ws_dir.display()))?
            .filter_map(Result::ok)
            .map(|entry| entry.path())
            .filter(|path| {
                path.is_file() && path.extension().and_then(|e| e.to_str()) == Some("json")
            })
            .collect();
        skill_files.sort();

        for skill_file in skill_files {
            let Some(skill_hex) = skill_file.file_stem().and_then(|s| s.to_str()) else {
                continue;
            };
            let skill_id = hex_decode_utf8(skill_hex)?;
            let bytes = fs::read(&skill_file)
                .map_err(|error| format!("read {}: {error}", skill_file.display()))?;
            let _: serde_json::Value = serde_json::from_slice(&bytes)
                .map_err(|error| format!("parse skill JSON {}: {error}", skill_file.display()))?;
            let sha256 = content_id(&bytes);
            let archive_path = format!("skills/{ws_hex}/{skill_hex}.json");
            entries.push(ExportSkillEntry {
                workspace_id: workspace_id.clone(),
                skill_id,
                path: archive_path.clone(),
                sha256,
            });
            staged_files.push((archive_path, bytes));
        }
    }
    Ok(())
}

fn collect_local_checkpoints(
    checkpoints_dir: &Path,
    entries: &mut Vec<ExportCheckpointEntry>,
    staged_files: &mut Vec<(String, Vec<u8>)>,
) -> Result<(), String> {
    if !checkpoints_dir.is_dir() {
        return Ok(());
    }
    let mut meta_files = Vec::new();
    let mut stack = vec![checkpoints_dir.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let Ok(read) = fs::read_dir(&dir) else {
            continue;
        };
        for entry in read.flatten() {
            let path = entry.path();
            if path.is_dir() {
                stack.push(path);
            } else if path
                .file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.ends_with(".meta.json"))
            {
                meta_files.push(path);
            }
        }
    }
    meta_files.sort();

    for meta_path in meta_files {
        let meta_bytes = fs::read(&meta_path).map_err(|error| {
            format!("read checkpoint metadata {}: {error}", meta_path.display())
        })?;
        let parsed: serde_json::Value = serde_json::from_slice(&meta_bytes).map_err(|error| {
            format!("parse checkpoint metadata {}: {error}", meta_path.display())
        })?;
        if parsed
            .get("retired")
            .and_then(serde_json::Value::as_bool)
            .unwrap_or(false)
        {
            continue;
        }
        let rel = meta_path
            .strip_prefix(checkpoints_dir)
            .map_err(|error| format!("relativize checkpoint {}: {error}", meta_path.display()))?;
        let rel_str = rel.to_string_lossy().replace('\\', "/");
        let Some(checkpoint_id) = rel_str.strip_suffix(".meta.json") else {
            continue;
        };
        let data_path = checkpoints_dir.join(checkpoint_id);
        if !data_path.is_file() {
            return Err(format!(
                "export_digest_mismatch: missing checkpoint payload for {checkpoint_id}"
            ));
        }
        let data_bytes = fs::read(&data_path)
            .map_err(|error| format!("read checkpoint payload {}: {error}", data_path.display()))?;
        let data_sha256 = content_id(&data_bytes);
        if let Some(expected_digest) = parsed.get("digest").and_then(serde_json::Value::as_str)
            && expected_digest != data_sha256
        {
            return Err(format!(
                "export_digest_mismatch: local checkpoint {checkpoint_id} failed SHA-256 verification"
            ));
        }
        let meta_sha256 = content_id(&meta_bytes);
        let archive_data = format!("checkpoints/{checkpoint_id}");
        let archive_meta = format!("checkpoints/{checkpoint_id}.meta.json");
        entries.push(ExportCheckpointEntry {
            checkpoint_id: checkpoint_id.to_owned(),
            data_path: archive_data.clone(),
            data_sha256,
            meta_path: archive_meta.clone(),
            meta_sha256,
        });
        staged_files.push((archive_data, data_bytes));
        staged_files.push((archive_meta, meta_bytes));
    }
    Ok(())
}

pub(super) async fn import_to_sqlite(
    archive: &VerifiedExportArchive,
    target_dir: &Path,
    dry_run: bool,
    json: bool,
    clock: Arc<dyn WallClock>,
) -> Result<String, String> {
    if target_dir.exists() {
        let mut entries = fs::read_dir(target_dir)
            .map_err(|error| format!("read {}: {error}", target_dir.display()))?;
        if entries.next().is_some() {
            return Err(format!(
                "target_not_empty: refusing to import into non-empty directory {}; provide a new or empty target directory",
                target_dir.display()
            ));
        }
    }

    let total_tables = archive.manifest.tables.len();
    let total_rows: u64 = archive.manifest.tables.iter().map(|t| t.row_count).sum();
    let seal_key_warning =
        archive.manifest.has_sealed_credentials && archive.seal_key_bytes.is_none();

    if dry_run {
        if json {
            return serde_json::to_string_pretty(&serde_json::json!({
                "target": "sqlite",
                "target_dir": target_dir,
                "layout": "v2",
                "dry_run": true,
                "tables": total_tables,
                "rows": total_rows,
                "skills": archive.skill_bodies.len(),
                "object_blobs": archive.object_blobs.len(),
                "checkpoints": archive.checkpoints.len(),
                "platform_workspace_id": archive.manifest.platform_workspace_id,
                "seal_key_fingerprint": archive.manifest.seal_key_fingerprint,
                "seal_key_warning": seal_key_warning,
            }))
            .map_err(|error| format!("encode import report: {error}"));
        }
        return Ok(format!(
            "Dry-run validated SQLite Layout v2 import to {} (zero writes)\n  tables        : {}\n  rows          : {}\n  skills        : {}\n  object blobs  : {}\n  checkpoints   : {}",
            target_dir.display(),
            total_tables,
            total_rows,
            archive.skill_bodies.len(),
            archive.object_blobs.len(),
            archive.checkpoints.len(),
        ));
    }

    let layout = LocalDataLayout::new(target_dir, LayoutVersion::V2Structured);
    layout.ensure_directories()?;

    // Initialize canonical Layout v2 schemas through the real store openers (zero ad-hoc DDL).
    let init_key = [0x11u8; 32];
    {
        let mut postgres_pools = crate::postgres_pools::ProcessPostgresPools::new(1);
        let resources = crate::process_stores::ProcessResources::open(
            ResourceStoreBackend::EmbeddedConsolidated {
                db_path: layout.resources_db(),
                skills_dir: layout.skills_dir(),
            },
            crate::PostgresSchemaMode::Migrate,
            clock.clone(),
            &mut postgres_pools,
        )
        .await?;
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
            postgres_pools: &mut postgres_pools,
            workspace_root: layout.identity_dir(),
            platform_workspace: archive.manifest.platform_workspace_id.clone(),
            publish_local_workspace: archive.manifest.platform_workspace_id.is_some(),
            seal_key: Some(&init_key),
            role: crate::config::Role::AllInOne,
            postgres_schema: crate::PostgresSchemaMode::Migrate,
            clock: clock.clone(),
        })
        .await?;
        drop(stores);
    }
    if archive
        .manifest
        .tables
        .iter()
        .any(|t| t.domain == "dispatch")
    {
        let dispatch_str = layout
            .dispatch_db()
            .to_str()
            .ok_or_else(|| "non-UTF-8 dispatch.db path".to_owned())?
            .to_owned();
        let dispatch_store =
            awaken_dispatch::SqliteDispatchStore::open(&dispatch_str, clock.clone())
                .await
                .map_err(|error| format!("initialize dispatch.db schema: {error}"))?;
        drop(dispatch_store);
    }
    if archive.manifest.tables.iter().any(|t| t.domain == "iam") {
        let ws = archive
            .manifest
            .platform_workspace_id
            .as_deref()
            .unwrap_or("workspace_local_import");
        let iam = awaken_control::embedded_iam_for_tenant_in_layout(
            &layout.iam_dir(),
            &layout.identity_dir(),
            "local",
            ws,
            Box::new(awaken_iam_core::EntitlementEngine::unlicensed()),
            clock,
        )?;
        drop(iam);
        let _ = fs::remove_file(layout.admin_token_file());
    }

    // Discover the exact owning Layout v2 SQLite file for every canonical table
    // from `sqlite_master` (symmetric with `postgres_io` routing via
    // `information_schema.columns`, immune to table-prefix drift).
    let mut table_owner_db: BTreeMap<String, PathBuf> = BTreeMap::new();
    for (_, candidate_db) in layout.sqlite_database_files() {
        if !candidate_db.is_file() {
            continue;
        }
        let pool = EmbeddedSqlite::read_only(&candidate_db)
            .open()
            .await
            .map_err(|error| format!("inspect tables in {}: {error}", candidate_db.display()))?;
        let names: Vec<String> = sqlx::query_scalar(
            "SELECT name FROM sqlite_master WHERE type = 'table' AND sql IS NOT NULL",
        )
        .fetch_all(&pool)
        .await
        .map_err(|error| format!("list tables in {}: {error}", candidate_db.display()))?;
        pool.close().await;
        for name in names {
            if !is_ledger_or_internal_table(&name) {
                table_owner_db
                    .entry(name)
                    .or_insert_with(|| candidate_db.clone());
            }
        }
    }

    let mut by_db: BTreeMap<PathBuf, Vec<&ExportTableEntry>> = BTreeMap::new();
    for entry in &archive.manifest.tables {
        if let Some(owner_db) = table_owner_db.get(&entry.table) {
            by_db.entry(owner_db.clone()).or_default().push(entry);
        } else if super::is_postgres_only_table(&entry.table) {
            continue;
        } else {
            return Err(format!(
                "schema_table_missing: Layout v2 SQLite target {} has no canonical table {:?}",
                target_dir.display(),
                entry.table
            ));
        }
    }

    for (db_path, entries) in &by_db {
        let pool = EmbeddedSqlite::file(db_path)
            .open()
            .await
            .map_err(|error| format!("open {} for import: {error}", db_path.display()))?;
        let mut conn = pool
            .acquire()
            .await
            .map_err(|error| format!("acquire SQLite connection {}: {error}", db_path.display()))?;
        sqlx::query("PRAGMA foreign_keys = OFF")
            .execute(&mut *conn)
            .await
            .map_err(|error| format!("disable foreign_keys on {}: {error}", db_path.display()))?;

        // Check every table exists and build column intersections (handles PG-only
        // additive columns like `control_config_publication.seq` when importing from PG).
        let mut target_columns_by_table: BTreeMap<&str, BTreeSet<String>> = BTreeMap::new();
        for entry in entries {
            let exists: i64 = sqlx::query_scalar(
                "SELECT COUNT(*) FROM sqlite_master WHERE type = 'table' AND name = ?1",
            )
            .bind(&entry.table)
            .fetch_one(&mut *conn)
            .await
            .map_err(|error| {
                format!(
                    "check table {} in {}: {error}",
                    entry.table,
                    db_path.display()
                )
            })?;
            if exists == 0 {
                // Skip PG-only internal storage helper tables when importing from PostgreSQL.
                if super::is_postgres_only_table(&entry.table) {
                    continue;
                }
                return Err(format!(
                    "schema_table_missing: SQLite target {} is missing canonical table {:?}",
                    db_path.display(),
                    entry.table
                ));
            }
            let pragma_sql = format!("PRAGMA table_info({})", quote_ident(&entry.table));
            // Audited: `entry.table` verified in `sqlite_master`.
            let col_rows = sqlx::query(sqlx::AssertSqlSafe(pragma_sql))
                .fetch_all(&mut *conn)
                .await
                .map_err(|error| format!("inspect SQLite columns for {}: {error}", entry.table))?;
            let cols: BTreeSet<String> = col_rows
                .iter()
                .map(|r| r.try_get::<String, _>("name"))
                .collect::<Result<_, _>>()
                .map_err(|error| {
                    format!("decode SQLite column names for {}: {error}", entry.table)
                })?;
            target_columns_by_table.insert(entry.table.as_str(), cols);

            if entry.domain == "iam"
                || (is_preseeded_migration_table(&entry.table)
                    && !archive.table_rows[&entry.table].is_empty())
            {
                let clear_sql = format!("DELETE FROM {}", quote_ident(&entry.table));
                // Audited: `entry.table` verified in `sqlite_master`.
                sqlx::query(sqlx::AssertSqlSafe(clear_sql))
                    .execute(&mut *conn)
                    .await
                    .map_err(|error| format!("clear bootstrap rows in {}: {error}", entry.table))?;
            }
        }

        sqlx::query("BEGIN IMMEDIATE")
            .execute(&mut *conn)
            .await
            .map_err(|error| format!("begin SQLite import tx on {}: {error}", db_path.display()))?;

        let tx_result: Result<(), String> = async {
            for entry in entries {
                let Some(sqlite_cols) = target_columns_by_table.get(entry.table.as_str()) else {
                    continue;
                };
                let rows = &archive.table_rows[&entry.table];
                if rows.is_empty() {
                    continue;
                }
                let projected: Vec<(usize, &String)> = entry
                    .columns
                    .iter()
                    .enumerate()
                    .filter(|(_, col)| sqlite_cols.contains(col.as_str()))
                    .collect();
                if projected.is_empty() {
                    continue;
                }
                let col_list = projected
                    .iter()
                    .map(|(_, c)| quote_ident(c))
                    .collect::<Vec<_>>()
                    .join(", ");
                let placeholders = (1..=projected.len())
                    .map(|idx| format!("?{idx}"))
                    .collect::<Vec<_>>()
                    .join(", ");
                let verb = if is_trigger_populated_table(&entry.table) {
                    "INSERT OR IGNORE INTO"
                } else {
                    "INSERT INTO"
                };
                let insert_sql = format!(
                    "{verb} {} ({col_list}) VALUES ({placeholders})",
                    quote_ident(&entry.table)
                );
                for row in rows {
                    // Audited: verified `sqlite_master` identifiers + parameterized bindings.
                    let mut query = sqlx::query(sqlx::AssertSqlSafe(insert_sql.as_str()));
                    for &(col_idx, _) in &projected {
                        query = bind_sqlite_value(query, &row[col_idx])?;
                    }
                    query
                        .execute(&mut *conn)
                        .await
                        .map_err(|error| format!("insert into {}: {error}", entry.table))?;
                }
            }
            Ok(())
        }
        .await;

        if let Err(error) = tx_result {
            let _ = sqlx::query("ROLLBACK").execute(&mut *conn).await;
            drop(conn);
            pool.close().await;
            return Err(error);
        }

        sqlx::query("COMMIT")
            .execute(&mut *conn)
            .await
            .map_err(|error| {
                format!("commit SQLite import tx on {}: {error}", db_path.display())
            })?;
        sqlx::query("PRAGMA foreign_keys = ON")
            .execute(&mut *conn)
            .await
            .map_err(|error| format!("re-enable foreign_keys on {}: {error}", db_path.display()))?;
        let integrity: String = sqlx::query_scalar("PRAGMA integrity_check")
            .fetch_one(&mut *conn)
            .await
            .map_err(|error| format!("integrity_check {}: {error}", db_path.display()))?;
        if integrity != "ok" {
            return Err(format!(
                "SQLite integrity check failed on {}: {integrity}",
                db_path.display()
            ));
        }
        drop(conn);
        pool.close().await;
    }

    // Materialize any exported external ObjectFileStore blobs into SQLite `file_store_blob` (FM3).
    if !archive.object_blobs.is_empty() {
        let pool = EmbeddedSqlite::file(layout.resources_db())
            .open()
            .await
            .map_err(|error| format!("open resources.db for object blobs: {error}"))?;
        let mut tx = pool
            .begin()
            .await
            .map_err(|error| format!("begin blob import tx: {error}"))?;
        for (blob_id, bytes) in &archive.object_blobs {
            let computed = content_id(bytes);
            if computed != *blob_id {
                return Err(format!(
                    "export_digest_mismatch: blob {blob_id} BLAKE3 digest mismatch (got {computed})"
                ));
            }
            sqlx::query(
                "INSERT OR IGNORE INTO file_store_blob (id, bytes, size) VALUES (?1, ?2, ?3)",
            )
            .bind(blob_id)
            .bind(bytes.as_slice())
            .bind(bytes.len() as i64)
            .execute(&mut *tx)
            .await
            .map_err(|error| format!("insert blob {blob_id} into file_store_blob: {error}"))?;
        }
        tx.commit()
            .await
            .map_err(|error| format!("commit blob import tx: {error}"))?;
        pool.close().await;
    }

    // Restore exported Skill aggregates into FsSkillStore's hex-encoded layout.
    for ((workspace_id, skill_id), body) in &archive.skill_bodies {
        let ws_dir = layout.skills_dir().join(hex_encode_utf8(workspace_id));
        fs::create_dir_all(&ws_dir)
            .map_err(|error| format!("create skill dir {}: {error}", ws_dir.display()))?;
        let dest = ws_dir.join(format!("{}.json", hex_encode_utf8(skill_id)));
        fs::write(&dest, body.as_bytes())
            .map_err(|error| format!("write skill {}: {error}", dest.display()))?;
    }

    // Restore exported checkpoints into archives/checkpoints/ (FM8).
    for (cp_id, (data_bytes, meta_bytes)) in &archive.checkpoints {
        let data_dest = layout.checkpoints_dir().join(cp_id);
        let meta_dest = layout.checkpoints_dir().join(format!("{cp_id}.meta.json"));
        if let Some(parent) = data_dest.parent() {
            fs::create_dir_all(parent)
                .map_err(|error| format!("create checkpoint dir {}: {error}", parent.display()))?;
        }
        fs::write(&data_dest, data_bytes)
            .map_err(|error| format!("write checkpoint {}: {error}", data_dest.display()))?;
        fs::write(&meta_dest, meta_bytes).map_err(|error| {
            format!("write checkpoint metadata {}: {error}", meta_dest.display())
        })?;
    }

    if let Some(workspace_id) = &archive.manifest.platform_workspace_id {
        fs::write(layout.workspace_id_file(), workspace_id)
            .map_err(|error| format!("write platform-workspace-id: {error}"))?;
    } else {
        let _ = fs::remove_file(layout.workspace_id_file());
    }
    if let Some(bytes) = &archive.seal_key_bytes {
        let dest = layout.seal_key_file();
        fs::write(&dest, bytes)
            .map_err(|error| format!("write seal key {}: {error}", dest.display()))?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            let _ = fs::set_permissions(&dest, fs::Permissions::from_mode(0o600));
        }
    }
    layout.write_manifest()?;

    if json {
        return serde_json::to_string_pretty(&serde_json::json!({
            "target": "sqlite",
            "target_dir": target_dir,
            "layout": "v2",
            "dry_run": false,
            "tables": total_tables,
            "rows": total_rows,
            "skills": archive.skill_bodies.len(),
            "object_blobs": archive.object_blobs.len(),
            "checkpoints": archive.checkpoints.len(),
            "platform_workspace_id": archive.manifest.platform_workspace_id,
            "seal_key_fingerprint": archive.manifest.seal_key_fingerprint,
            "seal_key_warning": seal_key_warning,
        }))
        .map_err(|error| format!("encode import report: {error}"));
    }

    let mut out = format!(
        "Imported portable snapshot into SQLite Layout v2 at {}\n  tables        : {}\n  rows          : {}\n  skills        : {}\n  object blobs  : {}\n  checkpoints   : {}\n  workspace id  : {}",
        target_dir.display(),
        total_tables,
        total_rows,
        archive.skill_bodies.len(),
        archive.object_blobs.len(),
        archive.checkpoints.len(),
        archive
            .manifest
            .platform_workspace_id
            .as_deref()
            .unwrap_or("(none)")
    );
    if seal_key_warning {
        out.push_str(&format!(
            "\n  WARNING       : imported sealed credentials without control-seal.key; place key matching fingerprint {} before starting",
            archive
                .manifest
                .seal_key_fingerprint
                .as_deref()
                .unwrap_or("unknown")
        ));
    }
    Ok(out)
}

fn bind_sqlite_value<'q>(
    query: sqlx::query::Query<'q, sqlx::Sqlite, sqlx::sqlite::SqliteArguments>,
    value: &'q PortableValue,
) -> Result<sqlx::query::Query<'q, sqlx::Sqlite, sqlx::sqlite::SqliteArguments>, String> {
    Ok(match value {
        PortableValue::Null => query.bind(Option::<String>::None),
        PortableValue::Int { i } => query.bind(*i),
        PortableValue::Real { f } => query.bind(*f),
        PortableValue::Text { s } => query.bind(s.as_str()),
        PortableValue::Blob { b } => {
            let bytes = base64::engine::general_purpose::STANDARD
                .decode(b)
                .map_err(|error| format!("type_conversion_failed: decode base64 blob: {error}"))?;
            query.bind(bytes)
        }
    })
}
