// @formal surface requirement=assembly.binary_roles.role_assembly
// @formal reason: Orchestrates portable backend-neutral logical snapshot export and import across
// @formal reason: SQLite, PostgreSQL, and ObjectFileStore (ADR-0109) with SHA-256 verification,
// @formal reason: workspace binding checks (FM5), and zero DDL on import.
//! Backend-neutral logical snapshot export and import (`awaken data export` and
//! `awaken data import`, ADR-0109).
//!
//! Unlike `awaken data archive/restore` (physical SQLite page snapshots for fast
//! same-backend local backup), `export/import` operates on a backend-neutral
//! logical representation supporting bidirectional transfer across SQLite,
//! PostgreSQL, and S3/GCS `ObjectFileStore` (`ResourceStoreBackend::PostgresObject`).

mod archive;
mod postgres_io;
mod sqlite_io;
#[cfg(test)]
mod tests;

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use awaken_resource_contract::FileStore;
use awaken_time::WallClock;

use crate::config::{ConfigOverrides, LocalDataLayout, ResolvedDeployment, ResourceStoreBackend};

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum ExportSource {
    /// Export from a local SQLite installation (Layout v1 or v2) or a TOML
    /// deployment config (auto-detecting PostgreSQL + optional ObjectFileStore).
    LocalOrConfig {
        config_path: Option<PathBuf>,
        data_dir: Option<PathBuf>,
    },
    /// Export from one PostgreSQL database whose URL is in this file.
    PostgresUrlFile(PathBuf),
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum ImportTarget {
    /// Import into an empty local directory (initialized as Layout v2 SQLite).
    SqliteDir(PathBuf),
    /// Import into one pre-migrated empty PostgreSQL database whose URL is in this file.
    PostgresUrlFile(PathBuf),
    /// Import into the backend configured in a TOML deployment file (auto-detects
    /// PostgreSQL + optional ObjectFileStore, or local SQLite Layout v2).
    Config(PathBuf),
}

fn reject_unsupported_portable_transfer_backends(
    deployment: &ResolvedDeployment,
    operation: &str,
) -> Result<(), String> {
    if deployment.agent_object_storage.is_some() {
        return Err(format!(
            "data {operation} does not support agent_object_storage deployments; \
             agent/session commits live in external object storage outside SQL snapshots"
        ));
    }
    if matches!(
        deployment.runtime.store,
        awaken_deployment_config::StoreKind::Fs
    ) {
        return Err(format!(
            "data {operation} does not support filesystem commit-log (store = \"fs\") deployments"
        ));
    }
    Ok(())
}

fn reject_sqlite_only_export_flags_for_postgres(
    include_seal_key: bool,
    include_checkpoints: bool,
) -> Result<(), String> {
    if include_checkpoints {
        return Err(
            "data export --include-checkpoints is only supported for local SQLite deployments"
                .to_owned(),
        );
    }
    if include_seal_key {
        return Err(
            "data export --include-seal-key is only supported for local SQLite deployments"
                .to_owned(),
        );
    }
    Ok(())
}

/// Export a local SQLite or PostgreSQL (+ optional `ObjectFileStore`)
/// installation into a BLAKE3-verified portable logical snapshot archive.
pub(crate) async fn export_portable_data(
    source: ExportSource,
    output: &Path,
    include_seal_key: bool,
    include_checkpoints: bool,
    allow_online: bool,
    json: bool,
    clock: Arc<dyn WallClock>,
) -> Result<String, String> {
    let now_ms = awaken_time::WallClockExt::now_ms(clock.as_ref());
    match source {
        ExportSource::LocalOrConfig {
            config_path,
            data_dir,
        } => {
            if let Some(cfg_path) = config_path {
                let deployment = ResolvedDeployment::load(
                    ConfigOverrides {
                        config_path: Some(cfg_path),
                        data_dir: data_dir.clone(),
                        ..Default::default()
                    },
                    clock.clone(),
                )?;
                reject_unsupported_portable_transfer_backends(&deployment, "export")?;
                let pg_urls = collect_postgres_domain_urls(&deployment);
                if !pg_urls.is_empty() {
                    if data_dir.is_some() {
                        return Err(
                            "data export cannot combine --data-dir with a PostgreSQL --config deployment"
                                .to_owned(),
                        );
                    }
                    reject_sqlite_only_export_flags_for_postgres(
                        include_seal_key,
                        include_checkpoints,
                    )?;
                    let object_store = open_deployment_object_file_store(&deployment)?;
                    return postgres_io::export_from_postgres_urls(
                        &pg_urls,
                        object_store,
                        output,
                        json,
                        now_ms,
                    )
                    .await;
                }
                return sqlite_io::export_from_sqlite(
                    &deployment.data_layout,
                    output,
                    include_seal_key,
                    include_checkpoints,
                    allow_online,
                    json,
                    now_ms,
                )
                .await;
            }
            let layout = if let Some(ref dir) = data_dir {
                LocalDataLayout::resolve(dir, None)?
            } else {
                ResolvedDeployment::load(ConfigOverrides::default(), clock)?.data_layout
            };
            sqlite_io::export_from_sqlite(
                &layout,
                output,
                include_seal_key,
                include_checkpoints,
                allow_online,
                json,
                now_ms,
            )
            .await
        }
        ExportSource::PostgresUrlFile(url_file) => {
            reject_sqlite_only_export_flags_for_postgres(include_seal_key, include_checkpoints)?;
            let url = read_trimmed_url_file(&url_file)?;
            let domain_urls = single_postgres_domain_map(&url);
            postgres_io::export_from_postgres_urls(&domain_urls, None, output, json, now_ms).await
        }
    }
}

/// Import a portable logical snapshot archive into either pre-migrated empty
/// PostgreSQL database(s) (+ optional `ObjectFileStore`) or a fresh empty local
/// Layout v2 SQLite directory.
pub(crate) async fn import_portable_data(
    input: &Path,
    target: ImportTarget,
    dry_run: bool,
    json: bool,
    clock: Arc<dyn WallClock>,
) -> Result<String, String> {
    let loaded = archive::load_and_verify_export_archive(input)?;
    match target {
        ImportTarget::SqliteDir(dir) => {
            sqlite_io::import_to_sqlite(&loaded, &dir, dry_run, json, clock).await
        }
        ImportTarget::PostgresUrlFile(url_file) => {
            let url = read_trimmed_url_file(&url_file)?;
            let domain_urls = single_postgres_domain_map(&url);
            postgres_io::import_to_postgres_urls(&loaded, &domain_urls, None, dry_run, json).await
        }
        ImportTarget::Config(config_path) => {
            let deployment = ResolvedDeployment::load(
                ConfigOverrides {
                    config_path: Some(config_path),
                    ..Default::default()
                },
                clock.clone(),
            )?;
            reject_unsupported_portable_transfer_backends(&deployment, "import")?;
            let domain_urls = collect_postgres_domain_urls(&deployment);
            if domain_urls.is_empty() {
                return sqlite_io::import_to_sqlite(
                    &loaded,
                    deployment.data_layout.root(),
                    dry_run,
                    json,
                    clock,
                )
                .await;
            }
            let object_store = open_deployment_object_file_store(&deployment)?;
            postgres_io::import_to_postgres_urls(&loaded, &domain_urls, object_store, dry_run, json)
                .await
        }
    }
}

fn single_postgres_domain_map(url: &str) -> BTreeMap<String, String> {
    let mut map = BTreeMap::new();
    for domain in [
        "control",
        "iam",
        "sessions",
        "dispatch",
        "resources",
        "captured_content",
    ] {
        map.insert(domain.to_owned(), url.to_owned());
    }
    map
}

fn open_deployment_object_file_store(
    deployment: &ResolvedDeployment,
) -> Result<Option<Arc<dyn FileStore>>, String> {
    match &deployment.resources {
        ResourceStoreBackend::PostgresObject { object, .. } => {
            let store = awaken_resource_persistence::open_object_file_store(object.clone())
                .map_err(|error| {
                    format!("object_store_error: open configured ObjectFileStore: {error}")
                })?;
            Ok(Some(store))
        }
        _ => Ok(None),
    }
}

fn read_trimmed_url_file(path: &Path) -> Result<String, String> {
    let raw = fs::read_to_string(path)
        .map_err(|error| format!("read database URL file {}: {error}", path.display()))?;
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(format!("database URL file {} is empty", path.display()));
    }
    if !(trimmed.starts_with("postgres://") || trimmed.starts_with("postgresql://")) {
        return Err(format!(
            "database URL in {} must start with postgres:// or postgresql://",
            path.display()
        ));
    }
    Ok(trimmed.to_owned())
}

fn collect_postgres_domain_urls(deployment: &ResolvedDeployment) -> BTreeMap<String, String> {
    let mut urls = BTreeMap::new();
    let control_candidates = [
        &deployment.control.catalog,
        &deployment.control.credential,
        &deployment.control.config,
        &deployment.control.admin,
        &deployment.control.data_subject,
        &deployment.control.environment,
    ];
    for backend in control_candidates {
        if let awaken_control::StoreBackend::Postgres(url) = backend {
            urls.entry("control".to_owned())
                .or_insert_with(|| url.clone());
        }
    }
    if let awaken_control::StoreBackend::Postgres(url) = &deployment.coordinator.sessions {
        urls.insert("sessions".to_owned(), url.clone());
    }
    if let awaken_control::StoreBackend::Postgres(url) = &deployment.coordinator.captured_content {
        urls.insert("captured_content".to_owned(), url.clone());
    }
    if let Some(url) = deployment.runtime.database_url.as_deref()
        && (url.starts_with("postgres://") || url.starts_with("postgresql://"))
    {
        urls.insert("dispatch".to_owned(), url.to_owned());
    }
    match &deployment.resources {
        ResourceStoreBackend::Postgres(url) | ResourceStoreBackend::PostgresObject { url, .. } => {
            urls.insert("resources".to_owned(), url.clone());
        }
        ResourceStoreBackend::Embedded(_) | ResourceStoreBackend::EmbeddedConsolidated { .. } => {}
    }
    urls
}

pub(super) fn domain_for_sqlite_label(label: &str) -> &'static str {
    if label.contains("control") {
        "control"
    } else if label.contains("iam") {
        "iam"
    } else if label.contains("dispatch") {
        "dispatch"
    } else if label.contains("captured_content") {
        "captured_content"
    } else if label.contains("resources")
        || label.contains("memory_fs")
        || label.contains("files.db")
    {
        "resources"
    } else {
        "sessions"
    }
}

/// Exhaustive transfer classification for any SQLite or PostgreSQL table.
/// Used by the schema-completeness contract test to guarantee every newly added
/// table across all persistence crates is explicitly categorized before release.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum TableTransferClass {
    /// Migration ledger, SQLite internal table, or installation binding (never logically exported).
    LedgerOrInternal,
    /// PostgreSQL-only internal/outbox/storage-format helper table (skipped during transfer).
    PostgresOnly,
    /// Skill aggregate table (`skill_store_aggregate` on PG; `FsSkillStore` on SQLite).
    SkillAggregate,
    /// Binary blob table (`file_store_blob` on SQLite/PG; `ObjectFileStore` on PostgresObject).
    FileBlob,
    /// Credential/secret table requiring FM4 seal-key awareness.
    Credential(&'static str),
    /// Normal domain relational table mapped to one of the 6 canonical domains.
    DomainData(&'static str),
}

pub(super) fn classify_table(table: &str) -> Option<TableTransferClass> {
    if is_ledger_or_internal_table(table) {
        return Some(TableTransferClass::LedgerOrInternal);
    }
    if is_postgres_only_table(table) {
        return Some(TableTransferClass::PostgresOnly);
    }
    if table == "skill_store_aggregate" {
        return Some(TableTransferClass::SkillAggregate);
    }
    if table == "file_store_blob" {
        return Some(TableTransferClass::FileBlob);
    }
    let domain = explicit_domain_for_table(table)?;
    if is_credential_table(table) {
        Some(TableTransferClass::Credential(domain))
    } else {
        Some(TableTransferClass::DomainData(domain))
    }
}

/// Explicit prefix/name mapping from canonical table name to one of the 6
/// logical storage domains. Returns `None` for unrecognized tables so contract
/// tests fail loudly whenever a crate introduces an unmapped table.
pub(super) fn explicit_domain_for_table(table: &str) -> Option<&'static str> {
    if table.starts_with("resource_")
        || table.starts_with("memory_store_")
        || table.starts_with("file_store_")
        || table.starts_with("skill_store_")
    {
        Some("resources")
    } else if table.starts_with("captured_content")
        || table.starts_with("coordinator_data_capture_")
    {
        Some("captured_content")
    } else if table.starts_with("dispatch_")
        || table.starts_with("worker_")
        || table.starts_with("durable_")
        || table.starts_with("runtime_")
        || table.starts_with("awaken_dispatch_")
        || table.starts_with("erasure_")
    {
        Some("dispatch")
    } else if table.starts_with("managed_")
        || table.starts_with("work_queue_")
        || table.starts_with("env_image_")
        || table.starts_with("awaken_session_")
        || table.starts_with("application_access_")
        || table.starts_with("session_")
    {
        Some("sessions")
    } else if table.starts_with("iam_") {
        Some("iam")
    } else if table.starts_with("control_")
        || table.starts_with("catalog_")
        || table.starts_with("credential_")
        || table.starts_with("secret_")
        || table.starts_with("config_")
        || table.starts_with("admin_")
        || table.starts_with("data_subject_")
        || table.starts_with("env_")
        || table.starts_with("environment_")
        || table.starts_with("sandbox_execution_policy_")
        || table.starts_with("provider_")
        || table.starts_with("model_")
        || table.starts_with("agent_")
        || table.starts_with("mcp_")
        || table.starts_with("awaken_control_")
        || table.starts_with("awaken_catalog_")
        || table.starts_with("awaken_credential_")
        || table.starts_with("awaken_config_")
        || table.starts_with("awaken_admin_")
        || table.starts_with("awaken_data_subject_")
        || table.starts_with("awaken_env_")
        || table.starts_with("awaken_model_")
    {
        Some("control")
    } else {
        None
    }
}

pub(super) fn domain_for_pg_table(table: &str) -> &'static str {
    explicit_domain_for_table(table).unwrap_or("control")
}

pub(super) fn is_ledger_or_internal_table(name: &str) -> bool {
    name.starts_with("sqlite_")
        || name.contains("migration")
        || name.starts_with("awaken_installation")
}

pub(super) fn is_postgres_only_table(name: &str) -> bool {
    name.ends_with("_lifecycle_outbox_claim")
        || name.ends_with("_session_revision")
        || name.ends_with("_session_replay_point")
        || name.ends_with("_session_component")
        || name.ends_with("_session_digest_node")
        || name.ends_with("_session_storage_format")
        || name.ends_with("_session_diagnostic_key")
        || name.ends_with("_session_execution_segment")
        || name.ends_with("_run_activation")
        || name.ends_with("_dispatch_claim_request")
        || name.ends_with("_dispatch_claim_retention")
        || name.ends_with("_dispatch_session_membership")
        || name.starts_with("executable_agent_")
        || name.starts_with("executable_environment_")
        || name.starts_with("worker_registry_")
        || matches!(
            name,
            "runtime_commit"
                | "runtime_message"
                | "runtime_state_command"
                | "runtime_event"
                | "runtime_run_record"
                | "runtime_waiting"
                | "runtime_thread_version"
                | "runtime_commit_receipt"
        )
}

pub(super) fn is_preseeded_migration_table(name: &str) -> bool {
    name.ends_with("_identity_allocator")
        || name.ends_with("_dispatch_claim_retention")
        || name.ends_with("_session_diagnostic_key")
        || name.ends_with("_session_storage_format")
        || name.ends_with("_agent_catalog_epoch")
}

pub(super) fn is_trigger_populated_table(name: &str) -> bool {
    name.ends_with("_agent_revision") || name.ends_with("_agent_catalog_epoch")
}

pub(super) fn is_credential_table(name: &str) -> bool {
    name.contains("credential") || name.contains("secret")
}

pub(super) fn quote_ident(name: &str) -> String {
    format!("\"{}\"", name.replace('"', "\"\""))
}

pub(super) fn hex_encode_utf8(value: &str) -> String {
    value
        .as_bytes()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

pub(super) fn hex_decode_utf8(value: &str) -> Result<String, String> {
    if !value.len().is_multiple_of(2) {
        return Err(format!(
            "invalid hex-encoded FsSkillStore segment {value:?}"
        ));
    }
    let mut bytes = Vec::with_capacity(value.len() / 2);
    for offset in (0..value.len()).step_by(2) {
        let byte = u8::from_str_radix(&value[offset..offset + 2], 16)
            .map_err(|_| format!("invalid hex-encoded FsSkillStore segment {value:?}"))?;
        bytes.push(byte);
    }
    String::from_utf8(bytes)
        .map_err(|error| format!("non-UTF-8 decoded FsSkillStore segment {value:?}: {error}"))
}
