// @formal surface requirement=assembly.binary_roles.role_assembly
// @formal reason: Portable backend-neutral logical snapshot export and import (SQLite -> PostgreSQL
// @formal reason: and SQLite -> SQLite) under ADR-0109; enforces read-only VACUUM INTO snapshots,
// @formal reason: SHA-256 manifest verification, zero DDL on import, and atomic target transactions.
//! Backend-neutral logical snapshot export and import (`awaken data export` and
//! `awaken data import`, ADR-0109).
//!
//! Exports every local SQLite domain table into typed JSONL rows plus
//! `FsSkillStore` aggregates inside a SHA-256 verified zip archive, and imports
//! that snapshot cleanly into either:
//! - pre-migrated empty PostgreSQL database(s) (with zero DDL, exact
//!   `information_schema` type conversion, topological FK ordering, trigger &
//!   sequence handling, and `FsSkillStore -> skill_store_aggregate` transfer),
//! - or a fresh empty local Layout v2 SQLite directory initialized through the
//!   canonical store openers.

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::fs;
use std::io::{Read as _, Write as _};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use awaken_resource_contract::content_id;
use awaken_sqlite_pool::EmbeddedSqlite;
use awaken_time::WallClock;
use base64::Engine as _;
use serde::{Deserialize, Serialize};
use sqlx::{Row as _, TypeInfo as _, ValueRef as _};
use zip::write::SimpleFileOptions;

use crate::config::{
    ConfigOverrides, LayoutVersion, LocalDataLayout, ResolvedDeployment, ResourceStoreBackend,
};

const EXPORT_MANIFEST_FILE: &str = "export-manifest.json";
const EXPORT_SCHEMA_VERSION: u32 = 1;
const SEAL_KEY_ARCHIVE_PATH: &str = "identity/control-seal.key";

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum ImportTarget {
    /// Import into an empty local directory (initialized as Layout v2 SQLite).
    SqliteDir(PathBuf),
    /// Import into one pre-migrated empty PostgreSQL database whose URL is in this file.
    PostgresUrlFile(PathBuf),
    /// Import into pre-migrated empty PostgreSQL database(s) configured in a server TOML file.
    PostgresConfig(PathBuf),
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct ExportManifest {
    schema: u32,
    source_backend: String,
    source_layout_version: u32,
    created_at_unix_ms: u64,
    platform_workspace_id: Option<String>,
    includes_seal_key: bool,
    seal_key_sha256: Option<String>,
    tables: Vec<ExportTableEntry>,
    skills: Vec<ExportSkillEntry>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct ExportTableEntry {
    domain: String,
    table: String,
    columns: Vec<String>,
    row_count: u64,
    path: String,
    sha256: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct ExportSkillEntry {
    workspace_id: String,
    skill_id: String,
    path: String,
    sha256: String,
}

/// Lossless SQLite-to-PostgreSQL cell representation stored in JSONL rows.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
enum PortableValue {
    Null,
    Int { i: i64 },
    Real { f: f64 },
    Text { s: String },
    Blob { b: String },
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct PgColumnInfo {
    name: String,
    data_type: String,
    udt_name: String,
    is_nullable: bool,
    is_identity: bool,
}

#[derive(Debug, Clone, PartialEq)]
enum TypedPgValue {
    Bool(Option<bool>),
    Int16(Option<i16>),
    Int32(Option<i32>),
    Int64(Option<i64>),
    Float32(Option<f32>),
    Float64(Option<f64>),
    Bytes(Option<Vec<u8>>),
    Text(Option<String>),
}

struct ExportStagingDir {
    path: PathBuf,
}

impl ExportStagingDir {
    fn create(now_ms: u64) -> Result<Self, String> {
        let path = std::env::temp_dir().join(format!(
            "awaken-export-{}-{now_ms}-{}",
            std::process::id(),
            uuid::Uuid::new_v4()
        ));
        fs::create_dir_all(&path)
            .map_err(|error| format!("create export staging {}: {error}", path.display()))?;
        Ok(Self { path })
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for ExportStagingDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

/// Export a local SQLite All-in-One installation into a portable,
/// backend-neutral logical snapshot archive (`.zip`).
pub(crate) async fn export_local_data(
    layout: &LocalDataLayout,
    output: &Path,
    include_seal_key: bool,
    json: bool,
    now_ms: u64,
) -> Result<String, String> {
    if output.exists() {
        return Err(format!(
            "refusing to overwrite existing export archive {}",
            output.display()
        ));
    }
    if let Some(parent) = output.parent()
        && !parent.as_os_str().is_empty()
    {
        fs::create_dir_all(parent)
            .map_err(|error| format!("create export parent {}: {error}", parent.display()))?;
    }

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

    // Export FsSkillStore JSON aggregates from skills_dir.
    let mut skill_entries = Vec::new();
    collect_skill_aggregates(&layout.skills_dir(), &mut skill_entries, &mut staged_files)?;

    // Platform workspace identity (non-secret continuity coordinate).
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

    // Optional seal key (only when explicitly requested; never exports admin-token).
    let mut seal_key_sha256 = None;
    if include_seal_key {
        let seal_file = layout.seal_key_file();
        if seal_file.is_file() {
            let bytes = fs::read(&seal_file)
                .map_err(|error| format!("read {}: {error}", seal_file.display()))?;
            seal_key_sha256 = Some(content_id(&bytes));
            staged_files.push((SEAL_KEY_ARCHIVE_PATH.to_owned(), bytes));
        }
    }

    let total_rows: u64 = table_entries.iter().map(|entry| entry.row_count).sum();
    let manifest = ExportManifest {
        schema: EXPORT_SCHEMA_VERSION,
        source_backend: "sqlite".to_owned(),
        source_layout_version: layout.version().number(),
        created_at_unix_ms: now_ms,
        platform_workspace_id: platform_workspace_id.clone(),
        includes_seal_key: seal_key_sha256.is_some(),
        seal_key_sha256,
        tables: table_entries.clone(),
        skills: skill_entries.clone(),
    };

    let tmp_output = staging.path().join("export.zip");
    {
        let file = fs::File::create(&tmp_output).map_err(|error| {
            format!("create temporary export {}: {error}", tmp_output.display())
        })?;
        let mut zip = zip::ZipWriter::new(file);
        let options =
            SimpleFileOptions::default().compression_method(zip::CompressionMethod::Deflated);
        let manifest_bytes = serde_json::to_vec_pretty(&manifest)
            .map_err(|error| format!("encode export manifest: {error}"))?;
        zip.start_file(EXPORT_MANIFEST_FILE, options)
            .map_err(|error| format!("write {EXPORT_MANIFEST_FILE}: {error}"))?;
        zip.write_all(&manifest_bytes)
            .map_err(|error| format!("write {EXPORT_MANIFEST_FILE}: {error}"))?;

        for (archive_path, bytes) in &staged_files {
            zip.start_file(archive_path, options)
                .map_err(|error| format!("start zip entry {archive_path}: {error}"))?;
            zip.write_all(bytes)
                .map_err(|error| format!("write zip entry {archive_path}: {error}"))?;
        }
        zip.finish()
            .map_err(|error| format!("finalize export archive: {error}"))?;
    }

    fs::copy(&tmp_output, output)
        .map_err(|error| format!("write export archive {}: {error}", output.display()))?;

    if json {
        return serde_json::to_string_pretty(&serde_json::json!({
            "output": output,
            "source_layout": layout.version().as_str(),
            "platform_workspace_id": platform_workspace_id,
            "tables": table_entries.len(),
            "rows": total_rows,
            "skills": skill_entries.len(),
            "includes_seal_key": manifest.includes_seal_key,
        }))
        .map_err(|error| format!("encode export report: {error}"));
    }

    Ok(format!(
        "Exported portable logical snapshot to {}\n  source layout : {}\n  workspace id  : {}\n  tables        : {}\n  rows          : {}\n  skills        : {}\n  seal key      : {}\n  excluded      : admin-token, active sandboxes, runtime scratch",
        output.display(),
        layout.version().as_str(),
        platform_workspace_id.as_deref().unwrap_or("(none)"),
        table_entries.len(),
        total_rows,
        skill_entries.len(),
        if manifest.includes_seal_key {
            "included (keep private!)"
        } else {
            "excluded (use --include-seal-key to bundle)"
        },
    ))
}

/// Import a portable logical snapshot archive into either pre-migrated empty
/// PostgreSQL database(s) or a fresh empty local Layout v2 SQLite directory.
pub(crate) async fn import_portable_data(
    input: &Path,
    target: ImportTarget,
    dry_run: bool,
    json: bool,
    clock: Arc<dyn WallClock>,
) -> Result<String, String> {
    let loaded = load_and_verify_export_archive(input)?;
    match target {
        ImportTarget::SqliteDir(dir) => import_to_sqlite(&loaded, &dir, dry_run, json, clock).await,
        ImportTarget::PostgresUrlFile(url_file) => {
            let url = read_trimmed_url_file(&url_file)?;
            let mut domain_urls = BTreeMap::new();
            for domain in [
                "control",
                "iam",
                "sessions",
                "dispatch",
                "resources",
                "captured_content",
            ] {
                domain_urls.insert(domain.to_owned(), url.clone());
            }
            import_to_postgres(&loaded, &domain_urls, dry_run, json).await
        }
        ImportTarget::PostgresConfig(config_path) => {
            let deployment = ResolvedDeployment::load(
                ConfigOverrides {
                    config_path: Some(config_path),
                    ..Default::default()
                },
                clock,
            )?;
            let domain_urls = collect_postgres_domain_urls(&deployment)?;
            if domain_urls.is_empty() {
                return Err(
                    "configured deployment has no PostgreSQL store URLs; use --data-dir for local SQLite import"
                        .to_owned(),
                );
            }
            import_to_postgres(&loaded, &domain_urls, dry_run, json).await
        }
    }
}

struct VerifiedExportArchive {
    manifest: ExportManifest,
    table_rows: BTreeMap<String, Vec<Vec<PortableValue>>>,
    skill_bodies: BTreeMap<(String, String), String>,
    seal_key_bytes: Option<Vec<u8>>,
}

fn load_and_verify_export_archive(input: &Path) -> Result<VerifiedExportArchive, String> {
    if !input.is_file() {
        return Err(format!("export archive {} does not exist", input.display()));
    }
    let file =
        fs::File::open(input).map_err(|error| format!("open {}: {error}", input.display()))?;
    let mut zip = zip::ZipArchive::new(file)
        .map_err(|error| format!("read zip archive {}: {error}", input.display()))?;

    let manifest: ExportManifest = {
        let mut entry = zip
            .by_name(EXPORT_MANIFEST_FILE)
            .map_err(|error| format!("missing {EXPORT_MANIFEST_FILE}: {error}"))?;
        let mut raw = Vec::new();
        entry
            .read_to_end(&mut raw)
            .map_err(|error| format!("read {EXPORT_MANIFEST_FILE}: {error}"))?;
        serde_json::from_slice(&raw)
            .map_err(|error| format!("parse {EXPORT_MANIFEST_FILE}: {error}"))?
    };
    if manifest.schema != EXPORT_SCHEMA_VERSION {
        return Err(format!(
            "unsupported export manifest schema {}; expected {}",
            manifest.schema, EXPORT_SCHEMA_VERSION
        ));
    }

    let mut table_rows = BTreeMap::new();
    for entry in &manifest.tables {
        validate_archive_rel_path(&entry.path)?;
        let bytes = read_zip_bytes(&mut zip, &entry.path)?;
        let digest = content_id(&bytes);
        if digest != entry.sha256 {
            return Err(format!(
                "export digest mismatch for {}: expected {}, got {}",
                entry.path, entry.sha256, digest
            ));
        }
        let text = String::from_utf8(bytes)
            .map_err(|error| format!("non-UTF-8 table export {}: {error}", entry.path))?;
        let mut rows = Vec::with_capacity(usize::try_from(entry.row_count).unwrap_or(0));
        for (line_no, line) in text.lines().enumerate() {
            if line.trim().is_empty() {
                continue;
            }
            let row: Vec<PortableValue> = serde_json::from_str(line).map_err(|error| {
                format!(
                    "parse {}:{} for table {}: {error}",
                    entry.path,
                    line_no + 1,
                    entry.table
                )
            })?;
            if row.len() != entry.columns.len() {
                return Err(format!(
                    "column count mismatch in {}:{} for table {}: expected {}, got {}",
                    entry.path,
                    line_no + 1,
                    entry.table,
                    entry.columns.len(),
                    row.len()
                ));
            }
            rows.push(row);
        }
        if rows.len() as u64 != entry.row_count {
            return Err(format!(
                "row count mismatch for {}: manifest declares {}, archive contains {}",
                entry.table,
                entry.row_count,
                rows.len()
            ));
        }
        table_rows.insert(entry.table.clone(), rows);
    }

    let mut skill_bodies = BTreeMap::new();
    for skill in &manifest.skills {
        validate_archive_rel_path(&skill.path)?;
        let bytes = read_zip_bytes(&mut zip, &skill.path)?;
        let digest = content_id(&bytes);
        if digest != skill.sha256 {
            return Err(format!(
                "export digest mismatch for skill {}: expected {}, got {}",
                skill.path, skill.sha256, digest
            ));
        }
        let body = String::from_utf8(bytes)
            .map_err(|error| format!("non-UTF-8 skill aggregate {}: {error}", skill.path))?;
        let _: serde_json::Value = serde_json::from_str(&body)
            .map_err(|error| format!("invalid skill JSON {}: {error}", skill.path))?;
        skill_bodies.insert((skill.workspace_id.clone(), skill.skill_id.clone()), body);
    }

    let seal_key_bytes = if let Some(expected_sha) = &manifest.seal_key_sha256 {
        let bytes = read_zip_bytes(&mut zip, SEAL_KEY_ARCHIVE_PATH)?;
        let actual_sha = content_id(&bytes);
        if actual_sha != *expected_sha {
            return Err(format!(
                "export digest mismatch for {SEAL_KEY_ARCHIVE_PATH}: expected {expected_sha}, got {actual_sha}"
            ));
        }
        Some(bytes)
    } else {
        None
    };

    Ok(VerifiedExportArchive {
        manifest,
        table_rows,
        skill_bodies,
        seal_key_bytes,
    })
}

fn read_zip_bytes(zip: &mut zip::ZipArchive<fs::File>, path: &str) -> Result<Vec<u8>, String> {
    let mut entry = zip
        .by_name(path)
        .map_err(|error| format!("missing archive entry {path}: {error}"))?;
    let mut buf = Vec::new();
    entry
        .read_to_end(&mut buf)
        .map_err(|error| format!("read archive entry {path}: {error}"))?;
    Ok(buf)
}

fn validate_archive_rel_path(rel: &str) -> Result<(), String> {
    let path = Path::new(rel);
    if rel.is_empty() || path.is_absolute() {
        return Err(format!("unsafe archive path {rel:?}"));
    }
    for component in path.components() {
        if !matches!(component, std::path::Component::Normal(_)) {
            return Err(format!("unsafe archive path {rel:?}"));
        }
    }
    Ok(())
}

fn domain_for_sqlite_label(label: &str) -> &'static str {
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

fn is_ledger_or_internal_table(name: &str) -> bool {
    name.starts_with("sqlite_")
        || name.contains("migration")
        || name.starts_with("awaken_installation")
}

fn is_preseeded_migration_table(name: &str) -> bool {
    name.ends_with("_identity_allocator")
        || name.ends_with("_dispatch_claim_retention")
        || name.ends_with("_session_diagnostic_key")
        || name.ends_with("_session_storage_format")
        || name.ends_with("_agent_catalog_epoch")
}

fn is_trigger_populated_table(name: &str) -> bool {
    name.ends_with("_agent_revision") || name.ends_with("_agent_catalog_epoch")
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

fn hex_encode_utf8(value: &str) -> String {
    value
        .as_bytes()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

fn hex_decode_utf8(value: &str) -> Result<String, String> {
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
            // Store under hex segments inside the archive so arbitrary workspace/skill IDs
            // never introduce path separators, while manifest carries canonical UTF-8 IDs.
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

fn collect_postgres_domain_urls(
    deployment: &ResolvedDeployment,
) -> Result<BTreeMap<String, String>, String> {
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
    Ok(urls)
}

async fn import_to_postgres(
    archive: &VerifiedExportArchive,
    domain_urls: &BTreeMap<String, String>,
    dry_run: bool,
    json: bool,
) -> Result<String, String> {
    let distinct_urls: BTreeSet<String> = domain_urls.values().cloned().collect();
    if distinct_urls.is_empty() {
        return Err("no PostgreSQL target database URL resolved".to_owned());
    }

    // Open one pool per distinct PostgreSQL target URL and inspect its canonical schema.
    let mut pools: BTreeMap<String, sqlx::PgPool> = BTreeMap::new();
    let mut schemas: BTreeMap<String, BTreeMap<String, BTreeMap<String, PgColumnInfo>>> =
        BTreeMap::new();
    let mut fk_edges_by_url: BTreeMap<String, Vec<(String, String)>> = BTreeMap::new();

    for url in &distinct_urls {
        let pool = awaken_sql_storage::postgres_pool_options()
            .connect(url)
            .await
            .map_err(|error| format!("connect PostgreSQL target: {error}"))?;
        let schema = inspect_pg_schema(&pool).await?;
        let fks = inspect_pg_foreign_keys(&pool).await?;
        pools.insert(url.clone(), pool);
        schemas.insert(url.clone(), schema);
        fk_edges_by_url.insert(url.clone(), fks);
    }

    // Route every exported table to the exact PG target database that owns it.
    let mut plan_by_url: BTreeMap<String, Vec<&ExportTableEntry>> = BTreeMap::new();
    let mut skipped_iam_tables = Vec::new();
    for entry in &archive.manifest.tables {
        let preferred_url = domain_urls.get(&entry.domain);
        let chosen_url = if let Some(url) = preferred_url
            && schemas
                .get(url)
                .is_some_and(|schema| schema.contains_key(&entry.table))
        {
            Some(url.clone())
        } else {
            let matches: Vec<&String> = schemas
                .iter()
                .filter_map(|(url, schema)| schema.contains_key(&entry.table).then_some(url))
                .collect();
            match matches.as_slice() {
                [only] => Some((*only).clone()),
                [] => None,
                _ => {
                    close_pg_pools(pools).await;
                    return Err(format!(
                        "ambiguous PostgreSQL target for table {:?}: table exists in multiple configured databases",
                        entry.table
                    ));
                }
            }
        };

        match chosen_url {
            Some(url) => plan_by_url.entry(url).or_default().push(entry),
            None if entry.domain == "iam" => {
                skipped_iam_tables.push(entry.table.clone());
            }
            None => {
                close_pg_pools(pools).await;
                return Err(format!(
                    "PostgreSQL target is missing table {:?} (domain {}); run `awaken database migrate` before importing",
                    entry.table, entry.domain
                ));
            }
        }
    }

    // Locate skill_store_aggregate target if the archive carries skills.
    let skill_target_url = if archive.skill_bodies.is_empty() {
        None
    } else {
        let preferred = domain_urls.get("resources");
        let found = if let Some(url) = preferred
            && schemas
                .get(url)
                .is_some_and(|schema| schema.contains_key("skill_store_aggregate"))
        {
            Some(url.clone())
        } else {
            schemas.iter().find_map(|(url, schema)| {
                schema
                    .contains_key("skill_store_aggregate")
                    .then_some(url.clone())
            })
        };
        if found.is_none() {
            close_pg_pools(pools).await;
            return Err(
                "archive contains Skill aggregates but PostgreSQL target is missing `skill_store_aggregate`; run `awaken database migrate` first"
                    .to_owned(),
            );
        }
        found
    };

    // Pre-flight verification: non-empty refusal + full typed value validation across ALL rows.
    let mut prepared_by_url: BTreeMap<String, Vec<PreparedPgTable<'_>>> = BTreeMap::new();
    let mut total_tables = 0usize;
    let mut total_rows = 0u64;

    for (url, entries) in &plan_by_url {
        let pool = &pools[url];
        let schema = &schemas[url];
        let fks = &fk_edges_by_url[url];
        let ordered_names = topological_sort_tables(
            &entries.iter().map(|e| e.table.clone()).collect::<Vec<_>>(),
            fks,
        );
        let entry_by_name: BTreeMap<&str, &ExportTableEntry> =
            entries.iter().map(|e| (e.table.as_str(), *e)).collect();

        let mut prepared_tables = Vec::with_capacity(ordered_names.len());
        for table_name in ordered_names {
            let entry = entry_by_name[table_name.as_str()];
            let pg_cols = &schema[&entry.table];
            if !is_preseeded_migration_table(&entry.table) {
                let count_sql = format!("SELECT COUNT(*) FROM {}", quote_ident(&entry.table));
                // Audited: `entry.table` verified present in `information_schema.columns`.
                let existing_rows: i64 = sqlx::query_scalar(sqlx::AssertSqlSafe(count_sql))
                    .fetch_one(pool)
                    .await
                    .map_err(|error| format!("check row count of {}: {error}", entry.table))?;
                if existing_rows > 0 {
                    close_pg_pools(pools).await;
                    return Err(format!(
                        "refusing to import into non-empty PostgreSQL table {:?} ({existing_rows} existing rows); target database must be freshly migrated and empty",
                        entry.table
                    ));
                }
            }

            let mut target_cols = Vec::with_capacity(entry.columns.len());
            for col_name in &entry.columns {
                let Some(info) = pg_cols.get(col_name) else {
                    close_pg_pools(pools).await;
                    return Err(format!(
                        "PostgreSQL table {:?} is missing exported column {:?}",
                        entry.table, col_name
                    ));
                };
                target_cols.push(info.clone());
            }

            let raw_rows = &archive.table_rows[&entry.table];
            let mut converted_rows = Vec::with_capacity(raw_rows.len());
            for (row_idx, raw_row) in raw_rows.iter().enumerate() {
                let mut typed = Vec::with_capacity(target_cols.len());
                for (cell, col_info) in raw_row.iter().zip(&target_cols) {
                    let converted = convert_cell_for_pg(cell, col_info).map_err(|error| {
                        format!(
                            "table {} row {} column {}: {error}",
                            entry.table,
                            row_idx + 1,
                            col_info.name
                        )
                    })?;
                    typed.push(converted);
                }
                converted_rows.push(typed);
            }

            total_tables += 1;
            total_rows += converted_rows.len() as u64;
            prepared_tables.push(PreparedPgTable {
                entry,
                target_cols,
                rows: converted_rows,
                identity_cols: pg_cols
                    .values()
                    .filter(|c| c.is_identity)
                    .map(|c| c.name.clone())
                    .collect(),
            });
        }
        prepared_by_url.insert(url.clone(), prepared_tables);
    }

    if let Some(ref skill_url) = skill_target_url {
        let existing_skills: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM skill_store_aggregate")
            .fetch_one(&pools[skill_url])
            .await
            .map_err(|error| format!("check skill_store_aggregate row count: {error}"))?;
        if existing_skills > 0 {
            close_pg_pools(pools).await;
            return Err(format!(
                "refusing to import skills into non-empty `skill_store_aggregate` ({existing_skills} existing rows)"
            ));
        }
    }

    if !dry_run {
        for (url, prepared_tables) in &prepared_by_url {
            let pool = &pools[url];
            let mut tx = pool
                .begin()
                .await
                .map_err(|error| format!("begin PostgreSQL import transaction: {error}"))?;
            sqlx::query("SET CONSTRAINTS ALL DEFERRED")
                .execute(&mut *tx)
                .await
                .map_err(|error| format!("defer PostgreSQL constraints: {error}"))?;

            for table in prepared_tables {
                if is_preseeded_migration_table(&table.entry.table) && !table.rows.is_empty() {
                    let clear_sql = format!("DELETE FROM {}", quote_ident(&table.entry.table));
                    // Audited: `table.entry.table` verified against `information_schema.columns`;
                    // clears the fresh-migration singleton seed row before restoring exported state.
                    sqlx::query(sqlx::AssertSqlSafe(clear_sql))
                        .execute(&mut *tx)
                        .await
                        .map_err(|error| {
                            format!("clear seed row in {}: {error}", table.entry.table)
                        })?;
                }
                let col_list = table
                    .target_cols
                    .iter()
                    .map(|c| quote_ident(&c.name))
                    .collect::<Vec<_>>()
                    .join(", ");
                let placeholders = table
                    .target_cols
                    .iter()
                    .enumerate()
                    .map(|(idx, col)| pg_column_placeholder(idx + 1, col))
                    .collect::<Vec<_>>()
                    .join(", ");
                let conflict_clause = if is_trigger_populated_table(&table.entry.table) {
                    " ON CONFLICT DO NOTHING"
                } else {
                    ""
                };
                let insert_sql = format!(
                    "INSERT INTO {} ({col_list}) VALUES ({placeholders}){conflict_clause}",
                    quote_ident(&table.entry.table)
                );

                for row in &table.rows {
                    // Audited: table and column names are verified against `information_schema.columns`
                    // and all values are bound as typed SQL parameters.
                    let mut query = sqlx::query(sqlx::AssertSqlSafe(insert_sql.as_str()));
                    for cell in row {
                        query = bind_pg_value(query, cell);
                    }
                    query
                        .execute(&mut *tx)
                        .await
                        .map_err(|error| format!("insert into {}: {error}", table.entry.table))?;
                }

                for identity_col in &table.identity_cols {
                    let quoted_table = quote_ident(&table.entry.table);
                    let quoted_col = quote_ident(identity_col);
                    // Audited: verified `information_schema` table & identity column identifiers.
                    let seq_sql = format!(
                        "SELECT CASE WHEN pg_get_serial_sequence($1, $2) IS NOT NULL THEN \
                         setval(pg_get_serial_sequence($1, $2), \
                                COALESCE((SELECT MAX({quoted_col}) FROM {quoted_table}), 1), \
                                (SELECT MAX({quoted_col}) IS NOT NULL FROM {quoted_table})) \
                         ELSE 0 END"
                    );
                    let _ = sqlx::query(sqlx::AssertSqlSafe(seq_sql))
                        .bind(&table.entry.table)
                        .bind(identity_col)
                        .execute(&mut *tx)
                        .await
                        .map_err(|error| {
                            format!(
                                "advance sequence for {}.{}: {error}",
                                table.entry.table, identity_col
                            )
                        })?;
                }
            }

            if skill_target_url.as_deref() == Some(url.as_str()) {
                for ((workspace_id, skill_id), body) in &archive.skill_bodies {
                    sqlx::query(
                        "INSERT INTO skill_store_aggregate (workspace_id, id, data) VALUES ($1, $2, $3)",
                    )
                    .bind(workspace_id)
                    .bind(skill_id)
                    .bind(body)
                    .execute(&mut *tx)
                    .await
                    .map_err(|error| {
                        format!("import skill {workspace_id}/{skill_id} into PostgreSQL: {error}")
                    })?;
                }
            }

            tx.commit()
                .await
                .map_err(|error| format!("commit PostgreSQL import transaction: {error}"))?;
        }
    }

    close_pg_pools(pools).await;

    if json {
        return serde_json::to_string_pretty(&serde_json::json!({
            "target": "postgres",
            "dry_run": dry_run,
            "databases": distinct_urls.len(),
            "tables": total_tables,
            "rows": total_rows,
            "skills": archive.skill_bodies.len(),
            "platform_workspace_id": archive.manifest.platform_workspace_id,
            "skipped_iam_tables": skipped_iam_tables,
        }))
        .map_err(|error| format!("encode import report: {error}"));
    }

    let action = if dry_run {
        "Dry-run validated PostgreSQL import (zero writes)"
    } else {
        "Imported portable snapshot into PostgreSQL"
    };
    let mut out = format!(
        "{action}\n  databases     : {}\n  tables        : {}\n  rows          : {}\n  skills        : {}\n  workspace id  : {}",
        distinct_urls.len(),
        total_tables,
        total_rows,
        archive.skill_bodies.len(),
        archive
            .manifest
            .platform_workspace_id
            .as_deref()
            .unwrap_or("(none)")
    );
    if !skipped_iam_tables.is_empty() {
        out.push_str(&format!(
            "\n  skipped iam   : {} table(s) (target PostgreSQL schema does not own embedded SQLite IAM tables)",
            skipped_iam_tables.len()
        ));
    }
    Ok(out)
}

struct PreparedPgTable<'a> {
    entry: &'a ExportTableEntry,
    target_cols: Vec<PgColumnInfo>,
    rows: Vec<Vec<TypedPgValue>>,
    identity_cols: Vec<String>,
}

async fn close_pg_pools(pools: BTreeMap<String, sqlx::PgPool>) {
    for (_, pool) in pools {
        pool.close().await;
    }
}

async fn inspect_pg_schema(
    pool: &sqlx::PgPool,
) -> Result<BTreeMap<String, BTreeMap<String, PgColumnInfo>>, String> {
    let rows = sqlx::query(
        "SELECT table_name, column_name, data_type, udt_name, is_nullable, is_identity \
         FROM information_schema.columns \
         WHERE table_schema = current_schema() \
         ORDER BY table_name, ordinal_position",
    )
    .fetch_all(pool)
    .await
    .map_err(|error| format!("inspect PostgreSQL information_schema.columns: {error}"))?;

    let mut schema: BTreeMap<String, BTreeMap<String, PgColumnInfo>> = BTreeMap::new();
    for row in rows {
        let table: String = row
            .try_get("table_name")
            .map_err(|error| format!("decode table_name: {error}"))?;
        let name: String = row
            .try_get("column_name")
            .map_err(|error| format!("decode column_name: {error}"))?;
        let data_type: String = row
            .try_get("data_type")
            .map_err(|error| format!("decode data_type: {error}"))?;
        let udt_name: String = row
            .try_get("udt_name")
            .map_err(|error| format!("decode udt_name: {error}"))?;
        let is_nullable: String = row
            .try_get("is_nullable")
            .map_err(|error| format!("decode is_nullable: {error}"))?;
        let is_identity: String = row
            .try_get("is_identity")
            .map_err(|error| format!("decode is_identity: {error}"))?;
        schema.entry(table).or_default().insert(
            name.clone(),
            PgColumnInfo {
                name,
                data_type,
                udt_name,
                is_nullable: is_nullable.eq_ignore_ascii_case("YES"),
                is_identity: is_identity.eq_ignore_ascii_case("YES"),
            },
        );
    }
    Ok(schema)
}

async fn inspect_pg_foreign_keys(pool: &sqlx::PgPool) -> Result<Vec<(String, String)>, String> {
    // Returns `(child_table, parent_table)` edges inside current_schema().
    let rows = sqlx::query(
        "SELECT tc.table_name AS child_table, ccu.table_name AS parent_table \
         FROM information_schema.table_constraints AS tc \
         JOIN information_schema.constraint_column_usage AS ccu \
           ON ccu.constraint_name = tc.constraint_name \
          AND ccu.table_schema = tc.table_schema \
         WHERE tc.constraint_type = 'FOREIGN KEY' \
           AND tc.table_schema = current_schema()",
    )
    .fetch_all(pool)
    .await
    .map_err(|error| format!("inspect PostgreSQL foreign keys: {error}"))?;

    let mut edges = Vec::with_capacity(rows.len());
    for row in rows {
        let child: String = row
            .try_get("child_table")
            .map_err(|error| format!("decode child_table: {error}"))?;
        let parent: String = row
            .try_get("parent_table")
            .map_err(|error| format!("decode parent_table: {error}"))?;
        if child != parent {
            edges.push((child, parent));
        }
    }
    Ok(edges)
}

/// Deterministic topological order ensuring parent tables precede child tables.
/// Any cycle falls back cleanly to alphabetical order (PostgreSQL transactions
/// run with `SET CONSTRAINTS ALL DEFERRED`).
fn topological_sort_tables(tables: &[String], fk_edges: &[(String, String)]) -> Vec<String> {
    let table_set: BTreeSet<&str> = tables.iter().map(String::as_str).collect();
    let mut indegree: BTreeMap<&str, usize> = table_set.iter().map(|&t| (t, 0usize)).collect();
    let mut dependents: BTreeMap<&str, BTreeSet<&str>> = BTreeMap::new();

    for (child, parent) in fk_edges {
        let child_s = child.as_str();
        let parent_s = parent.as_str();
        if child_s != parent_s
            && table_set.contains(child_s)
            && table_set.contains(parent_s)
            && dependents.entry(parent_s).or_default().insert(child_s)
        {
            *indegree.entry(child_s).or_insert(0) += 1;
        }
    }

    let mut ready: VecDeque<&str> = indegree
        .iter()
        .filter_map(|(&t, &deg)| (deg == 0).then_some(t))
        .collect();
    let mut ordered = Vec::with_capacity(tables.len());
    let mut visited = BTreeSet::new();

    while let Some(node) = ready.pop_front() {
        if !visited.insert(node) {
            continue;
        }
        ordered.push(node.to_owned());
        if let Some(children) = dependents.get(node) {
            let mut newly_ready = Vec::new();
            for &child in children {
                if let Some(deg) = indegree.get_mut(child) {
                    *deg = deg.saturating_sub(1);
                    if *deg == 0 {
                        newly_ready.push(child);
                    }
                }
            }
            newly_ready.sort_unstable();
            for child in newly_ready {
                ready.push_back(child);
            }
        }
    }

    // Append any remaining cyclic tables deterministically.
    for &t in &table_set {
        if !visited.contains(t) {
            ordered.push(t.to_owned());
        }
    }
    ordered
}

fn pg_column_placeholder(param_index: usize, col: &PgColumnInfo) -> String {
    match col.data_type.as_str() {
        "jsonb" => format!("${param_index}::jsonb"),
        "json" => format!("${param_index}::json"),
        "timestamp with time zone" => format!("${param_index}::timestamptz"),
        "timestamp without time zone" => format!("${param_index}::timestamp"),
        "uuid" => format!("${param_index}::uuid"),
        _ => match col.udt_name.as_str() {
            "jsonb" => format!("${param_index}::jsonb"),
            "json" => format!("${param_index}::json"),
            "timestamptz" => format!("${param_index}::timestamptz"),
            "timestamp" => format!("${param_index}::timestamp"),
            "uuid" => format!("${param_index}::uuid"),
            _ => format!("${param_index}"),
        },
    }
}

fn normalize_sqlite_timestamp(raw: &str) -> String {
    // SQLite `CURRENT_TIMESTAMP` emits `YYYY-MM-DD HH:MM:SS` in UTC without a
    // timezone suffix; normalize to RFC 3339 UTC so PG `timestamptz` parsing is
    // independent of the server's session TimeZone.
    let trimmed = raw.trim();
    if trimmed.len() == 19
        && trimmed.as_bytes()[4] == b'-'
        && trimmed.as_bytes()[7] == b'-'
        && trimmed.as_bytes()[10] == b' '
        && trimmed.as_bytes()[13] == b':'
        && trimmed.as_bytes()[16] == b':'
    {
        return format!("{}T{}Z", &trimmed[..10], &trimmed[11..]);
    }
    trimmed.to_owned()
}

fn convert_cell_for_pg(value: &PortableValue, col: &PgColumnInfo) -> Result<TypedPgValue, String> {
    if matches!(value, PortableValue::Null) {
        if !col.is_nullable {
            return Err(format!("NULL value for NOT NULL column {:?}", col.name));
        }
        return Ok(match col.data_type.as_str() {
            "boolean" => TypedPgValue::Bool(None),
            "smallint" => TypedPgValue::Int16(None),
            "integer" => TypedPgValue::Int32(None),
            "bigint" => TypedPgValue::Int64(None),
            "real" => TypedPgValue::Float32(None),
            "double precision" => TypedPgValue::Float64(None),
            "bytea" => TypedPgValue::Bytes(None),
            _ => TypedPgValue::Text(None),
        });
    }

    match col.data_type.as_str() {
        "boolean" => {
            let parsed = match value {
                PortableValue::Int { i: 0 } => false,
                PortableValue::Int { i: 1 } => true,
                PortableValue::Text { s } if s.eq_ignore_ascii_case("true") || s == "1" => true,
                PortableValue::Text { s } if s.eq_ignore_ascii_case("false") || s == "0" => false,
                other => return Err(format!("cannot convert {other:?} to PostgreSQL boolean")),
            };
            Ok(TypedPgValue::Bool(Some(parsed)))
        }
        "smallint" => {
            let i = extract_i64(value, "smallint")?;
            let v = i16::try_from(i)
                .map_err(|_| format!("integer {i} out of range for PostgreSQL smallint"))?;
            Ok(TypedPgValue::Int16(Some(v)))
        }
        "integer" => {
            let i = extract_i64(value, "integer")?;
            let v = i32::try_from(i)
                .map_err(|_| format!("integer {i} out of range for PostgreSQL integer"))?;
            Ok(TypedPgValue::Int32(Some(v)))
        }
        "bigint" => Ok(TypedPgValue::Int64(Some(extract_i64(value, "bigint")?))),
        "real" => {
            let f = extract_f64(value, "real")?;
            #[allow(clippy::cast_possible_truncation)]
            Ok(TypedPgValue::Float32(Some(f as f32)))
        }
        "double precision" => Ok(TypedPgValue::Float64(Some(extract_f64(
            value,
            "double precision",
        )?))),
        "bytea" => {
            let bytes = match value {
                PortableValue::Blob { b } => base64::engine::general_purpose::STANDARD
                    .decode(b)
                    .map_err(|error| format!("decode base64 blob: {error}"))?,
                PortableValue::Text { s } => s.as_bytes().to_vec(),
                other => return Err(format!("cannot convert {other:?} to PostgreSQL bytea")),
            };
            Ok(TypedPgValue::Bytes(Some(bytes)))
        }
        "json" | "jsonb" => {
            let text = extract_text(value)?;
            let _: serde_json::Value = serde_json::from_str(&text)
                .map_err(|error| format!("invalid JSON for {}: {error}", col.data_type))?;
            Ok(TypedPgValue::Text(Some(text)))
        }
        "timestamp with time zone" => {
            let text = extract_text(value)?;
            Ok(TypedPgValue::Text(Some(normalize_sqlite_timestamp(&text))))
        }
        _ => Ok(TypedPgValue::Text(Some(extract_text(value)?))),
    }
}

fn extract_i64(value: &PortableValue, target: &str) -> Result<i64, String> {
    match value {
        PortableValue::Int { i } => Ok(*i),
        PortableValue::Text { s } => s
            .trim()
            .parse::<i64>()
            .map_err(|_| format!("cannot parse {s:?} as PostgreSQL {target}")),
        other => Err(format!("cannot convert {other:?} to PostgreSQL {target}")),
    }
}

fn extract_f64(value: &PortableValue, target: &str) -> Result<f64, String> {
    match value {
        PortableValue::Real { f } => Ok(*f),
        PortableValue::Int { i } => Ok(*i as f64),
        PortableValue::Text { s } => s
            .trim()
            .parse::<f64>()
            .map_err(|_| format!("cannot parse {s:?} as PostgreSQL {target}")),
        other => Err(format!("cannot convert {other:?} to PostgreSQL {target}")),
    }
}

fn extract_text(value: &PortableValue) -> Result<String, String> {
    match value {
        PortableValue::Text { s } => Ok(s.clone()),
        PortableValue::Int { i } => Ok(i.to_string()),
        PortableValue::Real { f } => Ok(f.to_string()),
        PortableValue::Blob { b } => Ok(b.clone()),
        PortableValue::Null => Err("unexpected NULL value".to_owned()),
    }
}

fn bind_pg_value<'q>(
    query: sqlx::query::Query<'q, sqlx::Postgres, sqlx::postgres::PgArguments>,
    value: &'q TypedPgValue,
) -> sqlx::query::Query<'q, sqlx::Postgres, sqlx::postgres::PgArguments> {
    match value {
        TypedPgValue::Bool(v) => query.bind(*v),
        TypedPgValue::Int16(v) => query.bind(*v),
        TypedPgValue::Int32(v) => query.bind(*v),
        TypedPgValue::Int64(v) => query.bind(*v),
        TypedPgValue::Float32(v) => query.bind(*v),
        TypedPgValue::Float64(v) => query.bind(*v),
        TypedPgValue::Bytes(v) => query.bind(v.as_deref()),
        TypedPgValue::Text(v) => query.bind(v.as_deref()),
    }
}

async fn import_to_sqlite(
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
                "refusing to import into non-empty directory {}; provide a new or empty target directory",
                target_dir.display()
            ));
        }
    }

    let total_tables = archive.manifest.tables.len();
    let total_rows: u64 = archive.manifest.tables.iter().map(|t| t.row_count).sum();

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
                "platform_workspace_id": archive.manifest.platform_workspace_id,
            }))
            .map_err(|error| format!("encode import report: {error}"));
        }
        return Ok(format!(
            "Dry-run validated SQLite Layout v2 import to {} (zero writes)\n  tables        : {}\n  rows          : {}\n  skills        : {}",
            target_dir.display(),
            total_tables,
            total_rows,
            archive.skill_bodies.len(),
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
    // Also initialize Dispatch SQLite schema if dispatch tables are in the archive.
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
    // Initialize IAM SQLite schema if IAM tables are in the archive.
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
        // Remove the temporary bootstrap admin-token created during schema init.
        let _ = fs::remove_file(layout.admin_token_file());
    }

    // Group exported tables by their target Layout v2 SQLite database file.
    let mut by_db: BTreeMap<PathBuf, Vec<&ExportTableEntry>> = BTreeMap::new();
    for entry in &archive.manifest.tables {
        let db_path = match entry.domain.as_str() {
            "control" => layout.state_dir().join("control.db"),
            "iam" => layout.iam_db(),
            "dispatch" => layout.dispatch_db(),
            "resources" => layout.resources_db(),
            "captured_content" => layout.captured_content_db(),
            _ => layout.sessions_db(),
        };
        by_db.entry(db_path).or_default().push(entry);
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

        // Clear any bootstrap rows in IAM tables before importing authoritative exported rows.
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
                return Err(format!(
                    "SQLite target {} is missing canonical table {:?}",
                    db_path.display(),
                    entry.table
                ));
            }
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

        for entry in entries {
            let rows = &archive.table_rows[&entry.table];
            if rows.is_empty() {
                continue;
            }
            let col_list = entry
                .columns
                .iter()
                .map(|c| quote_ident(c))
                .collect::<Vec<_>>()
                .join(", ");
            let placeholders = (1..=entry.columns.len())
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
                // Audited: table/column identifiers verified against `sqlite_master` and
                // values bound via SQLite parameters.
                let mut query = sqlx::query(sqlx::AssertSqlSafe(insert_sql.as_str()));
                for cell in row {
                    query = bind_sqlite_value(query, cell)?;
                }
                query
                    .execute(&mut *conn)
                    .await
                    .map_err(|error| format!("insert into {}: {error}", entry.table))?;
            }
        }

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

    // Restore exported Skill aggregates into FsSkillStore's hex-encoded layout
    // (`state/skills/<hex(workspace_id)>/<hex(skill_id)>.json`).
    for ((workspace_id, skill_id), body) in &archive.skill_bodies {
        let ws_dir = layout.skills_dir().join(hex_encode_utf8(workspace_id));
        fs::create_dir_all(&ws_dir)
            .map_err(|error| format!("create skill dir {}: {error}", ws_dir.display()))?;
        let dest = ws_dir.join(format!("{}.json", hex_encode_utf8(skill_id)));
        fs::write(&dest, body.as_bytes())
            .map_err(|error| format!("write skill {}: {error}", dest.display()))?;
    }

    // Restore workspace identity and optional seal key (owner-only permissions on Unix).
    if let Some(workspace_id) = &archive.manifest.platform_workspace_id {
        fs::write(layout.workspace_id_file(), workspace_id)
            .map_err(|error| format!("write platform-workspace-id: {error}"))?;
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
            "platform_workspace_id": archive.manifest.platform_workspace_id,
        }))
        .map_err(|error| format!("encode import report: {error}"));
    }

    Ok(format!(
        "Imported portable snapshot into SQLite Layout v2 at {}\n  tables        : {}\n  rows          : {}\n  skills        : {}\n  workspace id  : {}",
        target_dir.display(),
        total_tables,
        total_rows,
        archive.skill_bodies.len(),
        archive
            .manifest
            .platform_workspace_id
            .as_deref()
            .unwrap_or("(none)")
    ))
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
                .map_err(|error| format!("decode base64 blob: {error}"))?;
            query.bind(bytes)
        }
    })
}

fn quote_ident(name: &str) -> String {
    format!("\"{}\"", name.replace('"', "\"\""))
}

#[cfg(test)]
mod tests {
    use super::*;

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
        // Boolean from SQLite 0/1 and strings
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

        // JSONB validation + placeholder cast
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

        // SQLite CURRENT_TIMESTAMP normalization to RFC 3339 UTC for TIMESTAMPTZ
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

        // BYTEA base64 decode
        let blob_col = pg_col("payload", "bytea", false);
        let b64 = base64::engine::general_purpose::STANDARD.encode(b"\x00\xffhello");
        assert_eq!(
            convert_cell_for_pg(&PortableValue::Blob { b: b64 }, &blob_col).unwrap(),
            TypedPgValue::Bytes(Some(b"\x00\xffhello".to_vec()))
        );

        // NULL into NOT NULL fails closed; NULL into nullable succeeds.
        assert!(convert_cell_for_pg(&PortableValue::Null, &pg_col("x", "bigint", false)).is_err());
        assert_eq!(
            convert_cell_for_pg(&PortableValue::Null, &pg_col("x", "bigint", true)).unwrap(),
            TypedPgValue::Int64(None)
        );
    }

    #[tokio::test]
    async fn portable_export_and_import_round_trip_preserves_real_stores_and_skills() {
        let root = tempfile::tempdir().unwrap();
        let src_dir = root.path().join("src-v2");
        let dst_dir = root.path().join("dst-v2");
        let archive_path = root.path().join("portable-export.zip");
        let key = [0x55u8; 32];
        let clock = awaken_time::system_clock();

        // 1. Seed a real Layout v2 installation with Control catalog + Resources + Skills.
        let src_layout = LocalDataLayout::new(&src_dir, LayoutVersion::V2Structured);
        src_layout.ensure_directories().unwrap();
        let ws_id = "workspace_local_portable_test".to_owned();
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
            let skill_files = vec![awaken_resource_contract::SkillBundleFile {
                path: "SKILL.md".into(),
                content: b"---\ndescription: portable fixture\n---\nPortable skill".to_vec(),
                executable: false,
            }];
            resources
                .application
                .authorities()
                .skill_store()
                .create(
                    awaken_resource_contract::SkillDefinition {
                        id: "portable-skill".into(),
                        workspace_id: ws_id.clone(),
                        display_title: Some("Portable Skill".into()),
                        latest_version: 1,
                        last_version: 1,
                        timestamps: Default::default(),
                    },
                    awaken_resource_contract::SkillVersion {
                        id: "portable-skill-v1".into(),
                        skill_id: "portable-skill".into(),
                        version: 1,
                        name: "portable-skill".into(),
                        description: "portable fixture".into(),
                        directory: "/skills/portable-skill".into(),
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

            // Write one real provider row through Control's CatalogRepo port.
            stores
                .control
                .as_ref()
                .unwrap()
                .catalog
                .put_provider(awaken_model_catalog::Provider {
                    id: awaken_model_catalog::ProviderId::new("portable-openai"),
                    slug: "portable-openai".into(),
                    display_name: "Portable OpenAI".into(),
                    version: 1,
                })
                .await
                .unwrap();
            drop(stores);
        }

        // Plant a secret admin-token (which must NEVER be exported).
        fs::write(src_layout.admin_token_file(), "never-export-this-token").unwrap();

        // 2. Export portable archive.
        let export_json = export_local_data(&src_layout, &archive_path, false, true, 12_345)
            .await
            .unwrap();
        assert!(export_json.contains("\"skills\": 1"), "{export_json}");
        assert!(
            export_json.contains("\"includes_seal_key\": false"),
            "{export_json}"
        );

        // 3. Dry-run import touches nothing.
        let dry = import_portable_data(
            &archive_path,
            ImportTarget::SqliteDir(dst_dir.clone()),
            true,
            true,
            clock.clone(),
        )
        .await
        .unwrap();
        assert!(dry.contains("\"dry_run\": true"), "{dry}");
        assert!(!dst_dir.exists());

        // 4. Real import into empty target directory.
        let imported = import_portable_data(
            &archive_path,
            ImportTarget::SqliteDir(dst_dir.clone()),
            false,
            true,
            clock.clone(),
        )
        .await
        .unwrap();
        assert!(imported.contains("\"skills\": 1"), "{imported}");

        // 5. Verify imported Layout v2 directory reopens real Control stores with exact data
        //    and NEVER leaked admin-token.
        let dst_layout = LocalDataLayout::resolve(&dst_dir, None).unwrap();
        assert_eq!(dst_layout.version(), LayoutVersion::V2Structured);
        assert!(!dst_layout.admin_token_file().exists());
        assert_eq!(
            fs::read_to_string(dst_layout.workspace_id_file()).unwrap(),
            ws_id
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
        let restored_skill = resources
            .application
            .authorities()
            .skill_store()
            .definition(&ws_id, "portable-skill")
            .await
            .expect("read restored skill")
            .expect("restored skill must exist");
        assert_eq!(
            restored_skill.display_title.as_deref(),
            Some("Portable Skill")
        );
        let restored_version = resources
            .application
            .authorities()
            .skill_store()
            .version(&ws_id, "portable-skill", 1)
            .await
            .expect("read restored skill version")
            .expect("restored skill version 1 must exist");
        assert_eq!(
            restored_version.skill_md(),
            Some(b"---\ndescription: portable fixture\n---\nPortable skill".as_slice())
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
        let provider = reopened
            .control
            .as_ref()
            .unwrap()
            .catalog
            .get_provider(&awaken_model_catalog::ProviderId::new("portable-openai"))
            .await
            .expect("imported Control catalog must preserve provider row");
        assert_eq!(provider.display_name, "Portable OpenAI");

        // 6. Refuses non-empty target directory fail-closed.
        let err = import_portable_data(
            &archive_path,
            ImportTarget::SqliteDir(dst_dir),
            false,
            false,
            awaken_time::system_clock(),
        )
        .await
        .unwrap_err();
        assert!(err.contains("non-empty"), "{err}");
    }
}
