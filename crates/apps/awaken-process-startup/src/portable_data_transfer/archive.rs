// @formal surface requirement=assembly.binary_roles.role_assembly
// @formal reason: Pure portable logical snapshot archive codec (manifest schema, SHA-256 digest
// @formal reason: verification, zip-slip path validation) shared by SQLite, PostgreSQL, and
// @formal reason: ObjectFileStore sources and sinks under ADR-0109.
//! Pure portable snapshot archive format, manifest verification, and path
//! validation shared by all transfer sources and sinks.

use std::collections::BTreeMap;
use std::fs;
use std::io::{Read as _, Write as _};
use std::path::{Path, PathBuf};

use awaken_resource_contract::content_id;
use serde::{Deserialize, Serialize};
use zip::write::SimpleFileOptions;

pub(super) const EXPORT_MANIFEST_FILE: &str = "export-manifest.json";
pub(super) const EXPORT_SCHEMA_VERSION: u32 = 1;
pub(super) const SEAL_KEY_ARCHIVE_PATH: &str = "identity/control-seal.key";

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct ExportManifest {
    pub(super) schema: u32,
    pub(super) source_backend: String,
    pub(super) source_layout_version: Option<u32>,
    pub(super) created_at_unix_ms: u64,
    pub(super) platform_workspace_id: Option<String>,
    pub(super) includes_seal_key: bool,
    #[serde(default)]
    pub(super) has_sealed_credentials: bool,
    #[serde(default)]
    pub(super) seal_key_fingerprint: Option<String>,
    pub(super) seal_key_sha256: Option<String>,
    pub(super) tables: Vec<ExportTableEntry>,
    pub(super) skills: Vec<ExportSkillEntry>,
    #[serde(default)]
    pub(super) object_blobs: Vec<ExportBlobEntry>,
    #[serde(default)]
    pub(super) checkpoints: Vec<ExportCheckpointEntry>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct ExportTableEntry {
    pub(super) domain: String,
    pub(super) table: String,
    pub(super) columns: Vec<String>,
    pub(super) row_count: u64,
    pub(super) path: String,
    pub(super) sha256: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct ExportSkillEntry {
    pub(super) workspace_id: String,
    pub(super) skill_id: String,
    pub(super) path: String,
    pub(super) sha256: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct ExportBlobEntry {
    pub(super) blob_id: String,
    pub(super) size_bytes: u64,
    pub(super) path: String,
    pub(super) sha256: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct ExportCheckpointEntry {
    pub(super) checkpoint_id: String,
    pub(super) data_path: String,
    pub(super) data_sha256: String,
    pub(super) meta_path: String,
    pub(super) meta_sha256: String,
}

/// Lossless cross-dialect cell representation stored in JSONL rows.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
pub(super) enum PortableValue {
    Null,
    Int { i: i64 },
    Real { f: f64 },
    Text { s: String },
    Blob { b: String },
}

pub(super) struct VerifiedExportArchive {
    pub(super) manifest: ExportManifest,
    pub(super) table_rows: BTreeMap<String, Vec<Vec<PortableValue>>>,
    pub(super) skill_bodies: BTreeMap<(String, String), String>,
    pub(super) object_blobs: BTreeMap<String, Vec<u8>>,
    pub(super) checkpoints: BTreeMap<String, (Vec<u8>, Vec<u8>)>,
    pub(super) seal_key_bytes: Option<Vec<u8>>,
}

pub(super) struct ExportStagingDir {
    path: PathBuf,
}

impl ExportStagingDir {
    pub(super) fn create(now_ms: u64) -> Result<Self, String> {
        let path = std::env::temp_dir().join(format!(
            "awaken-export-{}-{now_ms}-{}",
            std::process::id(),
            uuid::Uuid::new_v4()
        ));
        fs::create_dir_all(&path)
            .map_err(|error| format!("create export staging {}: {error}", path.display()))?;
        Ok(Self { path })
    }

    pub(super) fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for ExportStagingDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

/// Non-secret 16-hex-char fingerprint of a seal key for operator verification (FM4).
pub(super) fn seal_key_fingerprint(raw_bytes: &[u8]) -> String {
    let digest = content_id(raw_bytes);
    digest.chars().take(16).collect()
}

pub(super) fn validate_archive_rel_path(rel: &str) -> Result<(), String> {
    let path = Path::new(rel);
    if rel.is_empty() || path.is_absolute() || rel.contains('\\') {
        return Err(format!("archive_unsafe_path: unsafe archive path {rel:?}"));
    }
    for component in path.components() {
        if !matches!(component, std::path::Component::Normal(_)) {
            return Err(format!("archive_unsafe_path: unsafe archive path {rel:?}"));
        }
    }
    Ok(())
}

pub(super) fn write_export_archive(
    output: &Path,
    staging: &ExportStagingDir,
    manifest: &ExportManifest,
    staged_files: &[(String, Vec<u8>)],
) -> Result<(), String> {
    if output.exists() {
        return Err(format!(
            "target_not_empty: refusing to overwrite existing export archive {}",
            output.display()
        ));
    }
    if let Some(parent) = output.parent()
        && !parent.as_os_str().is_empty()
    {
        fs::create_dir_all(parent)
            .map_err(|error| format!("create export parent {}: {error}", parent.display()))?;
    }

    let tmp_output = staging.path().join("export.zip");
    {
        let file = fs::File::create(&tmp_output).map_err(|error| {
            format!("create temporary export {}: {error}", tmp_output.display())
        })?;
        let mut zip = zip::ZipWriter::new(file);
        let options =
            SimpleFileOptions::default().compression_method(zip::CompressionMethod::Deflated);
        let manifest_bytes = serde_json::to_vec_pretty(manifest)
            .map_err(|error| format!("encode export manifest: {error}"))?;
        zip.start_file(EXPORT_MANIFEST_FILE, options)
            .map_err(|error| format!("write {EXPORT_MANIFEST_FILE}: {error}"))?;
        zip.write_all(&manifest_bytes)
            .map_err(|error| format!("write {EXPORT_MANIFEST_FILE}: {error}"))?;

        for (archive_path, bytes) in staged_files {
            validate_archive_rel_path(archive_path)?;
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
    Ok(())
}

pub(super) fn load_and_verify_export_archive(
    input: &Path,
) -> Result<VerifiedExportArchive, String> {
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
                "export_digest_mismatch: {} expected {}, got {}",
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
                "export_digest_mismatch: row count mismatch for {}: manifest declares {}, archive contains {}",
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
                "export_digest_mismatch: skill {} expected {}, got {}",
                skill.path, skill.sha256, digest
            ));
        }
        let body = String::from_utf8(bytes)
            .map_err(|error| format!("non-UTF-8 skill aggregate {}: {error}", skill.path))?;
        let _: serde_json::Value = serde_json::from_str(&body)
            .map_err(|error| format!("invalid skill JSON {}: {error}", skill.path))?;
        skill_bodies.insert((skill.workspace_id.clone(), skill.skill_id.clone()), body);
    }

    let mut object_blobs = BTreeMap::new();
    for blob in &manifest.object_blobs {
        validate_archive_rel_path(&blob.path)?;
        let bytes = read_zip_bytes(&mut zip, &blob.path)?;
        let digest = content_id(&bytes);
        if digest != blob.sha256 || bytes.len() as u64 != blob.size_bytes {
            return Err(format!(
                "export_digest_mismatch: blob {} expected {} ({} bytes), got {} ({} bytes)",
                blob.path,
                blob.sha256,
                blob.size_bytes,
                digest,
                bytes.len()
            ));
        }
        object_blobs.insert(blob.blob_id.clone(), bytes);
    }

    let mut checkpoints = BTreeMap::new();
    for cp in &manifest.checkpoints {
        validate_archive_rel_path(&cp.checkpoint_id)?;
        validate_archive_rel_path(&cp.data_path)?;
        validate_archive_rel_path(&cp.meta_path)?;
        let data_bytes = read_zip_bytes(&mut zip, &cp.data_path)?;
        if content_id(&data_bytes) != cp.data_sha256 {
            return Err(format!(
                "export_digest_mismatch: checkpoint payload {} failed SHA-256 verification",
                cp.data_path
            ));
        }
        let meta_bytes = read_zip_bytes(&mut zip, &cp.meta_path)?;
        if content_id(&meta_bytes) != cp.meta_sha256 {
            return Err(format!(
                "export_digest_mismatch: checkpoint metadata {} failed SHA-256 verification",
                cp.meta_path
            ));
        }
        let _: serde_json::Value = serde_json::from_slice(&meta_bytes).map_err(|error| {
            format!("invalid checkpoint metadata JSON {}: {error}", cp.meta_path)
        })?;
        checkpoints.insert(cp.checkpoint_id.clone(), (data_bytes, meta_bytes));
    }

    let seal_key_bytes = if let Some(expected_sha) = &manifest.seal_key_sha256 {
        let bytes = read_zip_bytes(&mut zip, SEAL_KEY_ARCHIVE_PATH)?;
        let actual_sha = content_id(&bytes);
        if actual_sha != *expected_sha {
            return Err(format!(
                "export_digest_mismatch: {SEAL_KEY_ARCHIVE_PATH} expected {expected_sha}, got {actual_sha}"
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
        object_blobs,
        checkpoints,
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
