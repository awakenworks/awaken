// @formal surface requirement=assembly.binary_roles.role_assembly
// @formal reason: Streaming constant-memory portable logical snapshot archive codec (manifest
// @formal reason: schema, BLAKE3 digest verification, zip-slip validation, bounded row streams)
// @formal reason: shared by SQLite, PostgreSQL, and ObjectFileStore transfer under ADR-0109.
//! Pure streaming portable snapshot archive format, manifest verification, and
//! path validation shared by all transfer sources and sinks.
//!
//! Both export (`ExportArchiveWriter`) and import (`VerifiedExportArchive`) use
//! fixed-size buffers and bounded channels so multi-gigabyte tables, blobs, and
//! checkpoints never accumulate in memory.

use std::fs;
use std::io::{self, BufRead as _, BufReader, BufWriter, Read as _, Write as _};
use std::path::{Path, PathBuf};

use awaken_resource_contract::content_id;
use serde::{Deserialize, Serialize};
use tokio::sync::mpsc;
use zip::write::SimpleFileOptions;

pub(super) const EXPORT_MANIFEST_FILE: &str = "export-manifest.json";
pub(super) const EXPORT_SCHEMA_VERSION: u32 = 1;
pub(super) const SEAL_KEY_ARCHIVE_PATH: &str = "identity/control-seal.key";
const STREAM_BUF_BYTES: usize = 64 * 1024;
const ROW_STREAM_CHANNEL_CAPACITY: usize = 64;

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

/// Disk-backed verified portable archive handle.
///
/// Pass 1 (`load_and_verify_export_archive`) stream-verifies every declared
/// path, row count, JSON syntax, and BLAKE3 digest with constant RAM. Pass 2
/// reads tables, skills, blobs, and checkpoints on demand from `archive_path`.
pub(super) struct VerifiedExportArchive {
    archive_path: PathBuf,
    pub(super) manifest: ExportManifest,
    pub(super) seal_key_bytes: Option<Vec<u8>>,
}

impl VerifiedExportArchive {
    /// Stream rows of one verified table through a bounded channel (constant memory).
    pub(super) fn stream_table_rows(
        &self,
        entry: &ExportTableEntry,
    ) -> mpsc::Receiver<Result<Vec<PortableValue>, String>> {
        let (tx, rx) = mpsc::channel(ROW_STREAM_CHANNEL_CAPACITY);
        let archive_path = self.archive_path.clone();
        let entry_path = entry.path.clone();
        let table_name = entry.table.clone();
        let expected_cols = entry.columns.len();
        tokio::task::spawn_blocking(move || {
            let result: Result<(), String> = (|| {
                let file = fs::File::open(&archive_path)
                    .map_err(|error| format!("open {}: {error}", archive_path.display()))?;
                let mut zip = zip::ZipArchive::new(file).map_err(|error| {
                    format!("read zip archive {}: {error}", archive_path.display())
                })?;
                let zip_entry = zip
                    .by_name(&entry_path)
                    .map_err(|error| format!("missing archive entry {entry_path}: {error}"))?;
                let mut reader = BufReader::with_capacity(STREAM_BUF_BYTES, zip_entry);
                let mut line = String::new();
                let mut line_no = 0usize;
                loop {
                    line.clear();
                    let bytes_read = reader
                        .read_line(&mut line)
                        .map_err(|error| format!("read {entry_path}: {error}"))?;
                    if bytes_read == 0 {
                        break;
                    }
                    line_no += 1;
                    let trimmed = line.trim();
                    if trimmed.is_empty() {
                        continue;
                    }
                    let row: Vec<PortableValue> =
                        serde_json::from_str(trimmed).map_err(|error| {
                            format!("parse {entry_path}:{line_no} for table {table_name}: {error}")
                        })?;
                    if row.len() != expected_cols {
                        return Err(format!(
                            "column count mismatch in {entry_path}:{line_no} for table {table_name}: expected {expected_cols}, got {}",
                            row.len()
                        ));
                    }
                    if tx.blocking_send(Ok(row)).is_err() {
                        // Consumer stopped early (e.g. error); exit promptly.
                        return Ok(());
                    }
                }
                Ok(())
            })();
            if let Err(err) = result {
                let _ = tx.blocking_send(Err(err));
            }
        });
        rx
    }

    /// Read one verified skill aggregate JSON body on demand.
    pub(super) fn read_skill_body(&self, skill: &ExportSkillEntry) -> Result<String, String> {
        let mut zip = self.open_zip()?;
        let bytes = read_zip_bytes(&mut zip, &skill.path)?;
        let digest = content_id(&bytes);
        if digest != skill.sha256 {
            return Err(format!(
                "export_digest_mismatch: skill {} expected {}, got {digest}",
                skill.path, skill.sha256
            ));
        }
        String::from_utf8(bytes)
            .map_err(|error| format!("non-UTF-8 skill aggregate {}: {error}", skill.path))
    }

    /// Read one verified external object blob on demand (at most 1 blob in RAM).
    pub(super) fn read_object_blob(&self, blob: &ExportBlobEntry) -> Result<Vec<u8>, String> {
        let mut zip = self.open_zip()?;
        let bytes = read_zip_bytes(&mut zip, &blob.path)?;
        let digest = content_id(&bytes);
        if digest != blob.sha256 || bytes.len() as u64 != blob.size_bytes {
            return Err(format!(
                "export_digest_mismatch: blob {} expected {} ({} bytes), got {digest} ({} bytes)",
                blob.path,
                blob.sha256,
                blob.size_bytes,
                bytes.len()
            ));
        }
        Ok(bytes)
    }

    /// Stream one verified checkpoint payload + metadata pair directly to disk (constant memory).
    pub(super) fn extract_checkpoint_to_files(
        &self,
        cp: &ExportCheckpointEntry,
        data_dest: &Path,
        meta_dest: &Path,
    ) -> Result<(), String> {
        let mut zip = self.open_zip()?;
        if let Some(parent) = data_dest.parent() {
            fs::create_dir_all(parent)
                .map_err(|error| format!("create checkpoint dir {}: {error}", parent.display()))?;
        }
        stream_zip_entry_to_file(&mut zip, &cp.data_path, data_dest, &cp.data_sha256)?;
        stream_zip_entry_to_file(&mut zip, &cp.meta_path, meta_dest, &cp.meta_sha256)?;
        Ok(())
    }

    fn open_zip(&self) -> Result<zip::ZipArchive<fs::File>, String> {
        let file = fs::File::open(&self.archive_path)
            .map_err(|error| format!("open {}: {error}", self.archive_path.display()))?;
        zip::ZipArchive::new(file)
            .map_err(|error| format!("read zip archive {}: {error}", self.archive_path.display()))
    }
}

/// Crash-safe streaming ZIP writer that computes BLAKE3 digests on the fly
/// without buffering entries in memory, writes `export-manifest.json` last,
/// fsyncs, and atomically renames into place.
pub(super) struct ExportArchiveWriter {
    output: PathBuf,
    temp_path: PathBuf,
    zip: Option<zip::ZipWriter<BufWriter<fs::File>>>,
    options: SimpleFileOptions,
}

impl ExportArchiveWriter {
    pub(super) fn create(output: &Path, now_ms: u64) -> Result<Self, String> {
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
        let parent = output
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."));
        let file_name = output
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("export.zip");
        let temp_path = parent.join(format!(
            ".{file_name}.tmp-{}-{now_ms}-{}",
            std::process::id(),
            uuid::Uuid::new_v4()
        ));
        let file = fs::File::create(&temp_path).map_err(|error| {
            format!(
                "create temporary export archive {}: {error}",
                temp_path.display()
            )
        })?;
        let zip = zip::ZipWriter::new(BufWriter::with_capacity(STREAM_BUF_BYTES, file));
        let options =
            SimpleFileOptions::default().compression_method(zip::CompressionMethod::Deflated);
        Ok(Self {
            output: output.to_path_buf(),
            temp_path,
            zip: Some(zip),
            options,
        })
    }

    /// Start one streamed ZIP entry and return a BLAKE3 hashing writer over it.
    pub(super) fn start_entry<'a>(
        &'a mut self,
        archive_path: &str,
    ) -> Result<HashingZipEntry<'a>, String> {
        validate_archive_rel_path(archive_path)?;
        let zip = self
            .zip
            .as_mut()
            .ok_or_else(|| "export archive writer already finalized".to_owned())?;
        zip.start_file(archive_path, self.options)
            .map_err(|error| format!("start zip entry {archive_path}: {error}"))?;
        Ok(HashingZipEntry {
            zip,
            hasher: blake3::Hasher::new(),
            bytes_written: 0,
        })
    }

    /// Write a single in-memory payload (e.g., skill JSON, seal key, single blob) and return `(blake3, len)`.
    pub(super) fn write_bytes_entry(
        &mut self,
        archive_path: &str,
        bytes: &[u8],
    ) -> Result<(String, u64), String> {
        let mut entry = self.start_entry(archive_path)?;
        entry
            .write_all(bytes)
            .map_err(|error| format!("write zip entry {archive_path}: {error}"))?;
        Ok(entry.finish())
    }

    /// Stream an arbitrary disk file into the archive with a fixed 64 KiB buffer, returning `(blake3, len)`.
    pub(super) fn stream_file_entry(
        &mut self,
        archive_path: &str,
        disk_path: &Path,
    ) -> Result<(String, u64), String> {
        let mut file = fs::File::open(disk_path)
            .map_err(|error| format!("open {} for export: {error}", disk_path.display()))?;
        let mut entry = self.start_entry(archive_path)?;
        let mut buf = vec![0u8; STREAM_BUF_BYTES];
        loop {
            let read = file
                .read(&mut buf)
                .map_err(|error| format!("read {} for export: {error}", disk_path.display()))?;
            if read == 0 {
                break;
            }
            entry
                .write_all(&buf[..read])
                .map_err(|error| format!("write zip entry {archive_path}: {error}"))?;
        }
        Ok(entry.finish())
    }

    /// Write `export-manifest.json`, finalize the ZIP, fsync, and atomically commit `output`.
    pub(super) fn finish(mut self, manifest: &ExportManifest) -> Result<(), String> {
        let mut zip = self
            .zip
            .take()
            .ok_or_else(|| "export archive writer already finalized".to_owned())?;
        let manifest_bytes = serde_json::to_vec_pretty(manifest)
            .map_err(|error| format!("encode export manifest: {error}"))?;
        zip.start_file(EXPORT_MANIFEST_FILE, self.options)
            .map_err(|error| format!("write {EXPORT_MANIFEST_FILE}: {error}"))?;
        zip.write_all(&manifest_bytes)
            .map_err(|error| format!("write {EXPORT_MANIFEST_FILE}: {error}"))?;
        let mut buffered = zip
            .finish()
            .map_err(|error| format!("finalize export archive: {error}"))?;
        buffered
            .flush()
            .map_err(|error| format!("flush export archive: {error}"))?;
        let file = buffered
            .into_inner()
            .map_err(|error| format!("unwrap export archive file: {}", error.error()))?;
        file.sync_all()
            .map_err(|error| format!("fsync export archive: {error}"))?;
        drop(file);
        fs::rename(&self.temp_path, &self.output)
            .map_err(|error| format!("commit export archive {}: {error}", self.output.display()))?;
        Ok(())
    }
}

impl Drop for ExportArchiveWriter {
    fn drop(&mut self) {
        if self.zip.is_some() {
            let _ = self.zip.take();
            let _ = fs::remove_file(&self.temp_path);
        }
    }
}

pub(super) struct HashingZipEntry<'a> {
    zip: &'a mut zip::ZipWriter<BufWriter<fs::File>>,
    hasher: blake3::Hasher,
    bytes_written: u64,
}

impl HashingZipEntry<'_> {
    pub(super) fn finish(self) -> (String, u64) {
        (
            self.hasher.finalize().to_hex().to_string(),
            self.bytes_written,
        )
    }
}

impl io::Write for HashingZipEntry<'_> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let written = self.zip.write(buf)?;
        self.hasher.update(&buf[..written]);
        self.bytes_written = self.bytes_written.saturating_add(written as u64);
        Ok(written)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.zip.flush()
    }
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
    crate::local_data_ops::validate_archive_rel_path(rel).map(|_| ())
}

/// Pass 1 (constant memory): verify manifest schema, every entry path against
/// zip-slip, every table JSONL line & row count, every skill/checkpoint JSON
/// validity, and every BLAKE3 digest without buffering full entries in RAM.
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
        let entry = zip
            .by_name(EXPORT_MANIFEST_FILE)
            .map_err(|error| format!("missing {EXPORT_MANIFEST_FILE}: {error}"))?;
        let raw = read_bounded_zip_entry(entry, MAX_ARCHIVE_MANIFEST_BYTES, EXPORT_MANIFEST_FILE)?;
        serde_json::from_slice(&raw)
            .map_err(|error| format!("parse {EXPORT_MANIFEST_FILE}: {error}"))?
    };
    if manifest.schema != EXPORT_SCHEMA_VERSION {
        return Err(format!(
            "unsupported export manifest schema {}; expected {}",
            manifest.schema, EXPORT_SCHEMA_VERSION
        ));
    }

    // 1. Stream-verify every table JSONL entry (1 line in RAM at a time).
    for entry in &manifest.tables {
        validate_archive_rel_path(&entry.path)?;
        let zip_entry = zip
            .by_name(&entry.path)
            .map_err(|error| format!("missing archive entry {}: {error}", entry.path))?;
        let mut reader = BufReader::with_capacity(STREAM_BUF_BYTES, zip_entry);
        let mut hasher = blake3::Hasher::new();
        let mut raw_line = Vec::new();
        let mut row_count = 0u64;
        let mut line_no = 0usize;
        loop {
            raw_line.clear();
            let n = reader
                .read_until(b'\n', &mut raw_line)
                .map_err(|error| format!("read archive entry {}: {error}", entry.path))?;
            if n == 0 {
                break;
            }
            line_no += 1;
            hasher.update(&raw_line);
            let text = std::str::from_utf8(&raw_line)
                .map_err(|error| format!("non-UTF-8 table export {}: {error}", entry.path))?;
            let trimmed = text.trim();
            if trimmed.is_empty() {
                continue;
            }
            let row: Vec<PortableValue> = serde_json::from_str(trimmed).map_err(|error| {
                format!(
                    "parse {}:{} for table {}: {error}",
                    entry.path, line_no, entry.table
                )
            })?;
            if row.len() != entry.columns.len() {
                return Err(format!(
                    "column count mismatch in {}:{} for table {}: expected {}, got {}",
                    entry.path,
                    line_no,
                    entry.table,
                    entry.columns.len(),
                    row.len()
                ));
            }
            row_count += 1;
        }
        let digest = hasher.finalize().to_hex().to_string();
        if digest != entry.sha256 {
            return Err(format!(
                "export_digest_mismatch: {} expected {}, got {digest}",
                entry.path, entry.sha256
            ));
        }
        if row_count != entry.row_count {
            return Err(format!(
                "export_digest_mismatch: row count mismatch for {}: manifest declares {}, archive contains {row_count}",
                entry.table, entry.row_count
            ));
        }
    }

    // 2. Verify every skill aggregate JSON entry (discard body after verification).
    for skill in &manifest.skills {
        validate_archive_rel_path(&skill.path)?;
        let bytes = read_zip_bytes(&mut zip, &skill.path)?;
        let digest = content_id(&bytes);
        if digest != skill.sha256 {
            return Err(format!(
                "export_digest_mismatch: skill {} expected {}, got {digest}",
                skill.path, skill.sha256
            ));
        }
        let body = std::str::from_utf8(&bytes)
            .map_err(|error| format!("non-UTF-8 skill aggregate {}: {error}", skill.path))?;
        let _: serde_json::Value = serde_json::from_str(body)
            .map_err(|error| format!("invalid skill JSON {}: {error}", skill.path))?;
    }

    // 3. Stream-verify every object blob with a fixed 64 KiB buffer.
    let mut scratch = vec![0u8; STREAM_BUF_BYTES];
    for blob in &manifest.object_blobs {
        validate_archive_rel_path(&blob.path)?;
        let (digest, size_bytes) = hash_zip_entry(&mut zip, &blob.path, &mut scratch)?;
        if digest != blob.sha256 || size_bytes != blob.size_bytes {
            return Err(format!(
                "export_digest_mismatch: blob {} expected {} ({} bytes), got {digest} ({size_bytes} bytes)",
                blob.path, blob.sha256, blob.size_bytes
            ));
        }
    }

    // 4. Stream-verify every checkpoint payload (64 KiB buffer) + metadata JSON.
    for cp in &manifest.checkpoints {
        validate_archive_rel_path(&cp.checkpoint_id)?;
        validate_archive_rel_path(&cp.data_path)?;
        validate_archive_rel_path(&cp.meta_path)?;
        let (data_digest, _) = hash_zip_entry(&mut zip, &cp.data_path, &mut scratch)?;
        if data_digest != cp.data_sha256 {
            return Err(format!(
                "export_digest_mismatch: checkpoint payload {} failed BLAKE3 verification",
                cp.data_path
            ));
        }
        let meta_bytes = read_zip_bytes(&mut zip, &cp.meta_path)?;
        if content_id(&meta_bytes) != cp.meta_sha256 {
            return Err(format!(
                "export_digest_mismatch: checkpoint metadata {} failed BLAKE3 verification",
                cp.meta_path
            ));
        }
        let _: serde_json::Value = serde_json::from_slice(&meta_bytes).map_err(|error| {
            format!("invalid checkpoint metadata JSON {}: {error}", cp.meta_path)
        })?;
    }

    // 5. Verify optional 32-byte seal key.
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
        archive_path: input.to_path_buf(),
        manifest,
        seal_key_bytes,
    })
}

fn hash_zip_entry(
    zip: &mut zip::ZipArchive<fs::File>,
    path: &str,
    buf: &mut [u8],
) -> Result<(String, u64), String> {
    let mut entry = zip
        .by_name(path)
        .map_err(|error| format!("missing archive entry {path}: {error}"))?;
    let mut hasher = blake3::Hasher::new();
    let mut size = 0u64;
    loop {
        let read = entry
            .read(buf)
            .map_err(|error| format!("read archive entry {path}: {error}"))?;
        if read == 0 {
            break;
        }
        hasher.update(&buf[..read]);
        size = size.saturating_add(read as u64);
    }
    Ok((hasher.finalize().to_hex().to_string(), size))
}

fn stream_zip_entry_to_file(
    zip: &mut zip::ZipArchive<fs::File>,
    archive_path: &str,
    dest: &Path,
    expected_digest: &str,
) -> Result<(), String> {
    let mut entry = zip
        .by_name(archive_path)
        .map_err(|error| format!("missing archive entry {archive_path}: {error}"))?;
    let mut out =
        fs::File::create(dest).map_err(|error| format!("create {}: {error}", dest.display()))?;
    let mut hasher = blake3::Hasher::new();
    let mut buf = vec![0u8; STREAM_BUF_BYTES];
    loop {
        let read = entry
            .read(&mut buf)
            .map_err(|error| format!("read archive entry {archive_path}: {error}"))?;
        if read == 0 {
            break;
        }
        let chunk = &buf[..read];
        hasher.update(chunk);
        out.write_all(chunk)
            .map_err(|error| format!("write {}: {error}", dest.display()))?;
    }
    out.sync_all()
        .map_err(|error| format!("fsync {}: {error}", dest.display()))?;
    let actual = hasher.finalize().to_hex().to_string();
    if actual != expected_digest {
        let _ = fs::remove_file(dest);
        return Err(format!(
            "export_digest_mismatch: {archive_path} changed during extraction (expected {expected_digest}, got {actual})"
        ));
    }
    Ok(())
}

const MAX_ARCHIVE_MANIFEST_BYTES: usize = 16 * 1024 * 1024;
const MAX_ARCHIVE_AUX_ENTRY_BYTES: usize = 64 * 1024 * 1024;

fn read_bounded_zip_entry<R: io::Read>(
    entry: R,
    max_bytes: usize,
    label: &str,
) -> Result<Vec<u8>, String> {
    let mut buf = Vec::new();
    entry
        .take((max_bytes as u64).saturating_add(1))
        .read_to_end(&mut buf)
        .map_err(|error| format!("read archive entry {label}: {error}"))?;
    if buf.len() > max_bytes {
        return Err(format!(
            "archive entry {label} exceeded {max_bytes} byte decompression limit"
        ));
    }
    Ok(buf)
}

fn read_zip_bytes(zip: &mut zip::ZipArchive<fs::File>, path: &str) -> Result<Vec<u8>, String> {
    let entry = zip
        .by_name(path)
        .map_err(|error| format!("missing archive entry {path}: {error}"))?;
    read_bounded_zip_entry(entry, MAX_ARCHIVE_AUX_ENTRY_BYTES, path)
}

#[cfg(test)]
mod archive_bounds_tests {
    use super::*;

    #[test]
    fn bounded_zip_entry_rejects_oversized_decompressed_payload_before_oom() {
        let ok = read_bounded_zip_entry(&b"{\"ok\":true}"[..], 64, "manifest.json").unwrap();
        assert_eq!(ok, b"{\"ok\":true}");

        let oversized = [b'A'; 128];
        let err = read_bounded_zip_entry(&oversized[..], 64, "manifest.json")
            .expect_err("entry exceeding max_bytes must fail closed");
        assert!(err.contains("byte decompression limit"));
    }
}
