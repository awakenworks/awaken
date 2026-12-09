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
    /// Export from a local SQLite installation (Layout v1 or v2).
    SqliteLocal {
        config_path: Option<PathBuf>,
        data_dir: Option<PathBuf>,
    },
    /// Export from one PostgreSQL database whose URL is in this file.
    PostgresUrlFile(PathBuf),
    /// Export from PostgreSQL database(s) (+ optional ObjectFileStore) configured in a TOML file.
    PostgresConfig(PathBuf),
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum ImportTarget {
    /// Import into an empty local directory (initialized as Layout v2 SQLite).
    SqliteDir(PathBuf),
    /// Import into one pre-migrated empty PostgreSQL database whose URL is in this file.
    PostgresUrlFile(PathBuf),
    /// Import into pre-migrated empty PostgreSQL database(s) (+ optional ObjectFileStore) configured in a TOML file.
    PostgresConfig(PathBuf),
}

/// Export a local SQLite or PostgreSQL (+ optional `ObjectFileStore`)
/// installation into a SHA-256 verified portable logical snapshot archive.
pub(crate) async fn export_portable_data(
    source: ExportSource,
    output: &Path,
    include_seal_key: bool,
    include_checkpoints: bool,
    json: bool,
    clock: Arc<dyn WallClock>,
) -> Result<String, String> {
    let now_ms = awaken_time::WallClockExt::now_ms(clock.as_ref());
    match source {
        ExportSource::SqliteLocal {
            config_path,
            data_dir,
        } => {
            if let Some(ref cfg_path) = config_path
                && data_dir.is_none()
            {
                let deployment = ResolvedDeployment::load(
                    ConfigOverrides {
                        config_path: Some(cfg_path.clone()),
                        ..Default::default()
                    },
                    clock.clone(),
                )?;
                let pg_urls = collect_postgres_domain_urls(&deployment);
                if !pg_urls.is_empty() {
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
                    json,
                    now_ms,
                )
                .await;
            }
            let layout = if let Some(ref dir) = data_dir
                && config_path.is_none()
            {
                LocalDataLayout::resolve(dir, None)?
            } else {
                ResolvedDeployment::load(
                    ConfigOverrides {
                        config_path,
                        data_dir,
                        ..Default::default()
                    },
                    clock,
                )?
                .data_layout
            };
            sqlite_io::export_from_sqlite(
                &layout,
                output,
                include_seal_key,
                include_checkpoints,
                json,
                now_ms,
            )
            .await
        }
        ExportSource::PostgresUrlFile(url_file) => {
            let url = read_trimmed_url_file(&url_file)?;
            let domain_urls = single_postgres_domain_map(&url);
            postgres_io::export_from_postgres_urls(&domain_urls, None, output, json, now_ms).await
        }
        ExportSource::PostgresConfig(config_path) => {
            let deployment = ResolvedDeployment::load(
                ConfigOverrides {
                    config_path: Some(config_path),
                    ..Default::default()
                },
                clock,
            )?;
            let domain_urls = collect_postgres_domain_urls(&deployment);
            if domain_urls.is_empty() {
                return Err(
                    "configured deployment has no PostgreSQL store URLs; use --data-dir for local SQLite export"
                        .to_owned(),
                );
            }
            let object_store = open_deployment_object_file_store(&deployment)?;
            postgres_io::export_from_postgres_urls(&domain_urls, object_store, output, json, now_ms)
                .await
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
        ImportTarget::PostgresConfig(config_path) => {
            let deployment = ResolvedDeployment::load(
                ConfigOverrides {
                    config_path: Some(config_path),
                    ..Default::default()
                },
                clock,
            )?;
            let domain_urls = collect_postgres_domain_urls(&deployment);
            if domain_urls.is_empty() {
                return Err(
                    "configured deployment has no PostgreSQL store URLs; use --data-dir for local SQLite import"
                        .to_owned(),
                );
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

pub(super) fn domain_for_pg_table(table: &str) -> &'static str {
    if table.starts_with("resource_")
        || table.starts_with("memory_store_")
        || table.starts_with("file_store_")
        || table.starts_with("skill_store_")
    {
        "resources"
    } else if table.starts_with("captured_content") {
        "captured_content"
    } else if table.starts_with("dispatch_")
        || table.starts_with("worker_")
        || table.starts_with("durable_")
    {
        "dispatch"
    } else if table.starts_with("managed_session")
        || table.starts_with("work_queue_")
        || table.starts_with("env_image_")
    {
        "sessions"
    } else if table.starts_with("iam_") {
        "iam"
    } else {
        "control"
    }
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
        || name.ends_with("_dispatch_claim_retention")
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
