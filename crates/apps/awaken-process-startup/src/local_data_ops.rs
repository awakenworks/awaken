// @formal surface requirement=assembly.binary_roles.role_assembly
// @formal reason: Local All-in-One operational data lifecycle commands (status, archive, restore,
// @formal reason: prune, migrate-layout) governed by ADR-0109; uses EmbeddedSqlite read-only
// @formal reason: VACUUM INTO snapshots and OS-kernel instance lock fencing.
//! Local All-in-One data inspection, hot-consistent archival, restoration,
//! pruning, and Layout v1 -> v2 migration (`awaken data ...`, ADR-0109).

use std::collections::BTreeMap;
use std::fs;
use std::io::{self, BufWriter, Read as _, Write as _};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use awaken_sqlite_pool::EmbeddedSqlite;
use awaken_time::{WallClock, WallClockExt as _};
use serde::{Deserialize, Serialize};
use zip::write::SimpleFileOptions;

use crate::config::{
    ConfigOverrides, LAYOUT_MANIFEST_FILE, LayoutVersion, LocalDataLayout, ResolvedDeployment,
};
pub use crate::portable_data_transfer::{ExportSource, ImportTarget};
use crate::worker_transport::FileLockedInstanceAuthority;

const ARCHIVE_MANIFEST_FILE: &str = "manifest.json";
const ARCHIVE_SCHEMA_VERSION: u32 = 1;

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum DataCommand {
    Status {
        json: bool,
        config_path: Option<PathBuf>,
        data_dir: Option<PathBuf>,
    },
    Archive {
        output: PathBuf,
        include_checkpoints: bool,
        include_seal_key: bool,
        allow_online: bool,
        config_path: Option<PathBuf>,
        data_dir: Option<PathBuf>,
    },
    Restore {
        input: PathBuf,
        data_dir: PathBuf,
    },
    Prune {
        dry_run: bool,
        older_than_days: u64,
        json: bool,
        config_path: Option<PathBuf>,
        data_dir: Option<PathBuf>,
    },
    MigrateLayout {
        config_path: Option<PathBuf>,
        data_dir: Option<PathBuf>,
    },
    Export {
        output: PathBuf,
        source: ExportSource,
        include_seal_key: bool,
        include_checkpoints: bool,
        allow_online: bool,
        json: bool,
    },
    Import {
        input: PathBuf,
        target: ImportTarget,
        dry_run: bool,
        json: bool,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct ArchiveManifest {
    schema: u32,
    layout_version: u32,
    created_at_unix_ms: u64,
    includes_seal_key: bool,
    includes_checkpoints: bool,
    files: Vec<ArchiveFileEntry>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct ArchiveFileEntry {
    path: String,
    #[serde(alias = "sha256")]
    blake3: String,
    size_bytes: u64,
}

#[derive(Debug, Deserialize)]
struct CheckpointMetaView {
    #[serde(default)]
    expires_at_unix_ms: u64,
    #[serde(default)]
    retired: bool,
}

/// Execute one `awaken data <subcommand>` request and return formatted stdout.
pub async fn run(command: DataCommand, clock: Arc<dyn WallClock>) -> Result<String, String> {
    match command {
        DataCommand::Status {
            json,
            config_path,
            data_dir,
        } => {
            let layout = resolve_target_layout(config_path, data_dir, clock)?;
            status_report(&layout, json)
        }
        DataCommand::Archive {
            output,
            include_checkpoints,
            include_seal_key,
            allow_online,
            config_path,
            data_dir,
        } => {
            let layout = resolve_target_layout(config_path, data_dir, clock.clone())?;
            archive_data(
                &layout,
                &output,
                include_checkpoints,
                include_seal_key,
                allow_online,
                clock.now_ms(),
            )
            .await
        }
        DataCommand::Restore { input, data_dir } => restore_data(&input, &data_dir).await,
        DataCommand::Prune {
            dry_run,
            older_than_days,
            json,
            config_path,
            data_dir,
        } => {
            let layout = resolve_target_layout(config_path, data_dir, clock.clone())?;
            prune_data(&layout, dry_run, older_than_days, json, clock.now_ms()).await
        }
        DataCommand::MigrateLayout {
            config_path,
            data_dir,
        } => {
            let layout = resolve_target_layout(config_path, data_dir, clock)?;
            migrate_layout_v1_to_v2(layout.root()).await
        }
        DataCommand::Export {
            output,
            source,
            include_seal_key,
            include_checkpoints,
            allow_online,
            json,
        } => {
            crate::portable_data_transfer::export_portable_data(
                source,
                &output,
                include_seal_key,
                include_checkpoints,
                allow_online,
                json,
                clock,
            )
            .await
        }
        DataCommand::Import {
            input,
            target,
            dry_run,
            json,
        } => {
            crate::portable_data_transfer::import_portable_data(
                &input, target, dry_run, json, clock,
            )
            .await
        }
    }
}

fn resolve_target_layout(
    config_path: Option<PathBuf>,
    data_dir: Option<PathBuf>,
    clock: Arc<dyn WallClock>,
) -> Result<LocalDataLayout, String> {
    if let Some(ref dir) = data_dir
        && config_path.is_none()
    {
        return LocalDataLayout::resolve(dir, None);
    }
    let deployment = ResolvedDeployment::load(
        ConfigOverrides {
            config_path,
            data_dir,
            ..Default::default()
        },
        clock,
    )?;
    Ok(deployment.data_layout)
}

fn file_size(path: &Path) -> u64 {
    fs::metadata(path).map(|meta| meta.len()).unwrap_or(0)
}

fn wal_size(db_path: &Path) -> u64 {
    let mut wal = db_path.as_os_str().to_os_string();
    wal.push("-wal");
    let mut shm = db_path.as_os_str().to_os_string();
    shm.push("-shm");
    file_size(Path::new(&wal)) + file_size(Path::new(&shm))
}

fn dir_stats(dir: &Path) -> (u64, u64) {
    let mut files = 0u64;
    let mut bytes = 0u64;
    let mut stack = vec![dir.to_path_buf()];
    while let Some(current) = stack.pop() {
        let Ok(entries) = fs::read_dir(&current) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            let Ok(meta) = fs::symlink_metadata(&path) else {
                continue;
            };
            if meta.is_dir() {
                stack.push(path);
            } else if meta.is_file() {
                files += 1;
                bytes = bytes.saturating_add(meta.len());
            }
        }
    }
    (files, bytes)
}

fn count_immediate_dirs(dir: &Path) -> u64 {
    fs::read_dir(dir)
        .map(|entries| {
            entries
                .flatten()
                .filter(|entry| entry.path().is_dir())
                .count() as u64
        })
        .unwrap_or(0)
}

fn count_checkpoint_meta(dir: &Path) -> (u64, u64) {
    let mut count = 0u64;
    let mut bytes = 0u64;
    let mut stack = vec![dir.to_path_buf()];
    while let Some(current) = stack.pop() {
        let Ok(entries) = fs::read_dir(&current) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            let Ok(meta) = fs::symlink_metadata(&path) else {
                continue;
            };
            if meta.is_dir() {
                stack.push(path);
            } else if meta.is_file() {
                bytes = bytes.saturating_add(meta.len());
                if let Some(stem) = path
                    .file_name()
                    .and_then(|name| name.to_str())
                    .and_then(|name| name.strip_suffix(".meta.json"))
                {
                    let live = path.with_file_name(stem).is_file()
                        && fs::read(&path)
                            .ok()
                            .and_then(|raw| serde_json::from_slice::<CheckpointMetaView>(&raw).ok())
                            .is_some_and(|view| !view.retired);
                    if live {
                        count += 1;
                    }
                }
            }
        }
    }
    (count, bytes)
}

fn status_report(layout: &LocalDataLayout, json: bool) -> Result<String, String> {
    let mut databases = Vec::new();
    let mut state_bytes = 0u64;
    let mut wal_bytes = 0u64;
    for (label, path) in layout.sqlite_database_files() {
        if path.is_file() {
            let main_bytes = file_size(&path);
            let extra_wal = wal_size(&path);
            state_bytes = state_bytes.saturating_add(main_bytes + extra_wal);
            wal_bytes = wal_bytes.saturating_add(extra_wal);
            databases.push(serde_json::json!({
                "name": label,
                "path": path,
                "bytes": main_bytes,
                "wal_bytes": extra_wal,
            }));
        }
    }
    let (_, skills_bytes) = dir_stats(&layout.skills_dir());
    state_bytes = state_bytes.saturating_add(skills_bytes);

    let identity_bytes = file_size(&layout.workspace_id_file())
        + file_size(&layout.seal_key_file())
        + file_size(&layout.admin_token_file());
    let (_, sandbox_bytes) = dir_stats(&layout.sandboxes_dir());
    let active_sandboxes = count_immediate_dirs(&layout.sandboxes_dir());
    let (checkpoint_count, checkpoint_bytes) = count_checkpoint_meta(&layout.checkpoints_dir());
    let (_, runtime_bytes) = dir_stats(&layout.runtime_dir());
    let (_, logs_bytes) = if layout.version() == LayoutVersion::V1Flat {
        dir_stats(&layout.logs_dir())
    } else {
        (0, 0)
    };
    let runtime_total = runtime_bytes.saturating_add(logs_bytes);

    if json {
        return serde_json::to_string_pretty(&serde_json::json!({
            "data_dir": layout.root(),
            "layout_version": layout.version().as_str(),
            "domains": {
                "identity_bytes": identity_bytes,
                "state_bytes": state_bytes,
                "state_wal_bytes": wal_bytes,
                "sandboxes_bytes": sandbox_bytes,
                "active_sandboxes": active_sandboxes,
                "checkpoints_count": checkpoint_count,
                "checkpoints_bytes": checkpoint_bytes,
                "runtime_bytes": runtime_total,
            },
            "databases": databases,
        }))
        .map_err(|error| format!("serialize data status: {error}"));
    }

    Ok(format!(
        "Data directory  {}\n\
         Layout          {}\n\
         Identity        {} bytes\n\
         State           {} bytes ({} SQLite files, WAL {} bytes)\n\
         Sandboxes       {} bytes ({} directories)\n\
         Checkpoints     {} bytes ({} snapshots)\n\
         Runtime scratch {} bytes",
        layout.root().display(),
        layout.version().as_str(),
        identity_bytes,
        state_bytes,
        databases.len(),
        wal_bytes,
        sandbox_bytes,
        active_sandboxes,
        checkpoint_bytes,
        checkpoint_count,
        runtime_total,
    ))
}

pub(crate) async fn vacuum_sqlite_snapshot(
    source: &Path,
    destination: &Path,
) -> Result<(), String> {
    if let Some(parent) = destination.parent() {
        fs::create_dir_all(parent)
            .map_err(|error| format!("create snapshot directory {}: {error}", parent.display()))?;
    }
    if destination.exists() {
        let _ = fs::remove_file(destination);
    }
    let pool = EmbeddedSqlite::read_only(source)
        .open()
        .await
        .map_err(|error| format!("open {} for hot snapshot: {error}", source.display()))?;
    let dest = destination
        .to_str()
        .ok_or_else(|| format!("snapshot path is not UTF-8: {}", destination.display()))?;
    let result = sqlx::query("VACUUM INTO ?1")
        .bind(dest)
        .execute(&pool)
        .await
        .map_err(|error| format!("VACUUM INTO {} from {}: {error}", dest, source.display()));
    pool.close().await;
    result.map(drop)
}

fn extra_state_sqlite_files(layout: &LocalDataLayout) -> Vec<(String, PathBuf)> {
    let known: std::collections::BTreeSet<PathBuf> = layout
        .sqlite_database_files()
        .into_iter()
        .map(|(_, path)| path)
        .collect();
    let Ok(entries) = fs::read_dir(layout.state_dir()) else {
        return Vec::new();
    };
    let mut extras = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        if !path.is_file() || known.contains(&path) {
            continue;
        }
        let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        if !name.ends_with(".db") && !name.ends_with(".sqlite") {
            continue;
        }
        let archive_rel = match layout.version() {
            LayoutVersion::V1Flat => name.to_owned(),
            LayoutVersion::V2Structured => format!("state/{name}"),
        };
        extras.push((archive_rel, path));
    }
    extras.sort_by(|left, right| left.0.cmp(&right.0));
    extras
}

/// Collect only committed, non-retired checkpoint `(payload, .meta.json)` pairs
/// beneath `base`, excluding staging `.tmp` files (FM8), `retired: true`
/// tombstones, orphan sidecars (missing payload), and corrupt sidecars.
fn collect_live_checkpoint_pairs(
    base: &Path,
    prefix: &str,
) -> Vec<(String, PathBuf, String, PathBuf)> {
    let mut pairs = Vec::new();
    let mut stack = vec![base.to_path_buf()];
    while let Some(current) = stack.pop() {
        let Ok(entries) = fs::read_dir(&current) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            let Ok(meta) = fs::symlink_metadata(&path) else {
                continue;
            };
            if meta.is_dir() {
                stack.push(path);
                continue;
            }
            if !meta.is_file() {
                continue;
            }
            let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
                continue;
            };
            if awaken_deployment_config::is_stale_checkpoint_temp_name(name) {
                continue;
            }
            let Some(stem) = name.strip_suffix(".meta.json") else {
                continue;
            };
            let payload_path = path.with_file_name(stem);
            if !payload_path.is_file() {
                continue;
            }
            let is_live = fs::read(&path)
                .ok()
                .and_then(|raw| serde_json::from_slice::<CheckpointMetaView>(&raw).ok())
                .is_some_and(|view| !view.retired);
            if !is_live {
                continue;
            }
            let (Ok(payload_rel), Ok(meta_rel)) =
                (payload_path.strip_prefix(base), path.strip_prefix(base))
            else {
                continue;
            };
            let to_slash = |rel: &Path| {
                rel.components()
                    .map(|c| c.as_os_str().to_string_lossy().into_owned())
                    .collect::<Vec<_>>()
                    .join("/")
            };
            pairs.push((
                format!("{prefix}/{}", to_slash(payload_rel)),
                payload_path,
                format!("{prefix}/{}", to_slash(meta_rel)),
                path,
            ));
        }
    }
    pairs.sort_by(|left, right| left.0.cmp(&right.0));
    pairs
}

fn collect_relative_files(base: &Path, prefix: &str, out: &mut Vec<(String, PathBuf)>) {
    let mut stack = vec![base.to_path_buf()];
    while let Some(current) = stack.pop() {
        let Ok(entries) = fs::read_dir(&current) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            let Ok(meta) = fs::symlink_metadata(&path) else {
                continue;
            };
            if meta.is_dir() {
                stack.push(path);
            } else if meta.is_file()
                && let Ok(rel) = path.strip_prefix(base)
            {
                let rel_slash = rel
                    .components()
                    .map(|c| c.as_os_str().to_string_lossy().into_owned())
                    .collect::<Vec<_>>()
                    .join("/");
                out.push((format!("{prefix}/{rel_slash}"), path));
            }
        }
    }
}

async fn archive_data(
    layout: &LocalDataLayout,
    output: &Path,
    include_checkpoints: bool,
    include_seal_key: bool,
    allow_online: bool,
    now_ms: u64,
) -> Result<String, String> {
    if !layout.root().is_dir() {
        return Err(format!(
            "data directory {} does not exist",
            layout.root().display()
        ));
    }
    // FM1 / cross-database consistency: hold the exclusive instance lock by default
    // so all 6 SQLite domain databases are archived at one quiescent boundary.
    // Callers may opt into point-in-time per-database VACUUM INTO snapshots via `--online`.
    let offline_lock = match FileLockedInstanceAuthority::acquire(layout.root()) {
        Ok(lock) => Some(lock),
        Err(error) if !allow_online => {
            return Err(format!(
                "instance_lock_held: stop the running Awaken instance before archiving {} \
                 (or pass --online to explicitly allow per-database snapshots while running; \
                 cross-database writes during archival are not globally atomic): {error}",
                layout.root().display()
            ));
        }
        Err(_) => None,
    };
    let online_snapshot = offline_lock.is_none();

    if let Some(parent) = output.parent()
        && !parent.as_os_str().is_empty()
    {
        fs::create_dir_all(parent)
            .map_err(|error| format!("create output parent {}: {error}", parent.display()))?;
    }

    let staging_parent = output
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let staging = staging_parent.join(format!(
        ".awaken-archive-stage-{}-{now_ms}",
        std::process::id()
    ));
    fs::create_dir_all(&staging)
        .map_err(|error| format!("create archive staging dir {}: {error}", staging.display()))?;

    let build = async {
        let mut entries: Vec<(String, PathBuf)> = Vec::new();
        // 1. Hot-consistent SQLite snapshots via read-only VACUUM INTO.
        for (rel_label, db_path) in layout.sqlite_database_files() {
            if !db_path.is_file() {
                continue;
            }
            let archive_rel = match layout.version() {
                LayoutVersion::V1Flat => db_path
                    .file_name()
                    .and_then(|name| name.to_str())
                    .unwrap_or(rel_label)
                    .to_owned(),
                LayoutVersion::V2Structured => rel_label.to_owned(),
            };
            let snapped = staging.join(&archive_rel);
            vacuum_sqlite_snapshot(&db_path, &snapped).await?;
            entries.push((archive_rel, snapped));
        }
        for (archive_rel, db_path) in extra_state_sqlite_files(layout) {
            let snapped = staging.join(&archive_rel);
            vacuum_sqlite_snapshot(&db_path, &snapped).await?;
            entries.push((archive_rel, snapped));
        }

        // 2. Identity & layout files (never admin-token, never locks).
        let manifest_file = layout.root().join(LAYOUT_MANIFEST_FILE);
        if manifest_file.is_file() {
            entries.push((LAYOUT_MANIFEST_FILE.to_owned(), manifest_file));
        }
        let workspace_file = layout.workspace_id_file();
        if workspace_file.is_file() {
            let rel = match layout.version() {
                LayoutVersion::V1Flat => "platform-workspace-id".to_owned(),
                LayoutVersion::V2Structured => "identity/platform-workspace-id".to_owned(),
            };
            entries.push((rel, workspace_file));
        }
        if include_seal_key {
            let seal_file = layout.seal_key_file();
            if seal_file.is_file() {
                let rel = match layout.version() {
                    LayoutVersion::V1Flat => "control-seal.key".to_owned(),
                    LayoutVersion::V2Structured => "identity/control-seal.key".to_owned(),
                };
                entries.push((rel, seal_file));
            }
        }

        // 3. Skills and optional committed live checkpoints (excluding .tmp, retired, orphan, corrupt).
        let skills_prefix = match layout.version() {
            LayoutVersion::V1Flat => "skills",
            LayoutVersion::V2Structured => "state/skills",
        };
        collect_relative_files(&layout.skills_dir(), skills_prefix, &mut entries);
        let checkpoint_pairs = if include_checkpoints {
            collect_live_checkpoint_pairs(&layout.checkpoints_dir(), "archives/checkpoints")
        } else {
            Vec::new()
        };

        entries.sort_by(|left, right| left.0.cmp(&right.0));

        let temp_zip = staging.join("archive.zip.tmp");
        let file = fs::File::create(&temp_zip)
            .map_err(|error| format!("create temp archive {}: {error}", temp_zip.display()))?;
        let mut writer = zip::ZipWriter::new(BufWriter::new(file));
        let options =
            SimpleFileOptions::default().compression_method(zip::CompressionMethod::Deflated);
        let mut manifest_entries = Vec::with_capacity(entries.len() + checkpoint_pairs.len() * 2);

        // Stream every file through a fixed 64 KiB BLAKE3 buffer (constant memory even for GB DBs).
        let mut buf = vec![0u8; 64 * 1024];
        let mut stream_file = |archive_path: &str,
                               disk_path: &Path,
                               mut src: fs::File|
         -> Result<(), String> {
            writer
                .start_file(archive_path, options)
                .map_err(|error| format!("start archive entry {archive_path}: {error}"))?;
            let mut hasher = blake3::Hasher::new();
            let mut size_bytes = 0u64;
            loop {
                let read = src
                    .read(&mut buf)
                    .map_err(|error| format!("read {} for archive: {error}", disk_path.display()))?;
                if read == 0 {
                    break;
                }
                let chunk = &buf[..read];
                hasher.update(chunk);
                writer
                    .write_all(chunk)
                    .map_err(|error| format!("write archive entry {archive_path}: {error}"))?;
                size_bytes = size_bytes.saturating_add(read as u64);
            }
            manifest_entries.push(ArchiveFileEntry {
                path: archive_path.to_owned(),
                blake3: hasher.finalize().to_hex().to_string(),
                size_bytes,
            });
            Ok(())
        };

        for (archive_path, disk_path) in &entries {
            let src = fs::File::open(disk_path)
                .map_err(|error| format!("open {} for archive: {error}", disk_path.display()))?;
            stream_file(archive_path, disk_path, src)?;
        }
        // Stream each checkpoint pair only if both payload and sidecar open cleanly;
        // during `--online`, a concurrent retirement/removal between scan and open is skipped atomically.
        for (payload_rel, payload_path, meta_rel, meta_path) in &checkpoint_pairs {
            let payload_file = match fs::File::open(payload_path) {
                Ok(file) => file,
                Err(error) if online_snapshot && error.kind() == io::ErrorKind::NotFound => {
                    continue;
                }
                Err(error) => {
                    return Err(format!(
                        "open {} for archive: {error}",
                        payload_path.display()
                    ));
                }
            };
            let meta_file = match fs::File::open(meta_path) {
                Ok(file) => file,
                Err(error) if online_snapshot && error.kind() == io::ErrorKind::NotFound => {
                    continue;
                }
                Err(error) => {
                    return Err(format!("open {} for archive: {error}", meta_path.display()));
                }
            };
            stream_file(payload_rel, payload_path, payload_file)?;
            stream_file(meta_rel, meta_path, meta_file)?;
        }

        let manifest = ArchiveManifest {
            schema: ARCHIVE_SCHEMA_VERSION,
            layout_version: layout.version().number(),
            created_at_unix_ms: now_ms,
            includes_seal_key: include_seal_key && layout.seal_key_file().is_file(),
            includes_checkpoints: include_checkpoints,
            files: manifest_entries,
        };
        let manifest_bytes = serde_json::to_vec_pretty(&manifest)
            .map_err(|error| format!("encode archive manifest: {error}"))?;
        writer
            .start_file(ARCHIVE_MANIFEST_FILE, options)
            .map_err(|error| format!("start archive manifest: {error}"))?;
        writer
            .write_all(&manifest_bytes)
            .map_err(|error| format!("write archive manifest: {error}"))?;
        let mut buffered = writer
            .finish()
            .map_err(|error| format!("finalize archive: {error}"))?;
        buffered
            .flush()
            .map_err(|error| format!("flush archive: {error}"))?;
        let finished = buffered
            .into_inner()
            .map_err(|error| format!("unwrap archive file: {}", error.error()))?;
        finished
            .sync_all()
            .map_err(|error| format!("fsync archive: {error}"))?;
        fs::rename(&temp_zip, output)
            .map_err(|error| format!("commit archive {}: {error}", output.display()))?;

        let seal_note = if manifest.includes_seal_key {
            "included (store this archive securely)"
        } else {
            "excluded by default (back up control-seal.key separately)"
        };
        let mode_note = if online_snapshot {
            "\n  Mode      online (--online: per-database VACUUM INTO snapshot; cross-DB writes during archival are not globally atomic)"
        } else {
            "\n  Mode      offline (exclusive instance lock held across all domain databases)"
        };
        Ok(format!(
            "Archived {} files to {}\n  Layout    {}{mode_note}\n  Seal key  {seal_note}\n  Excluded  admin-token, sandboxes/, runtime/",
            manifest.files.len(),
            output.display(),
            layout.version().as_str(),
        ))
    }
    .await;

    drop(offline_lock);
    let _ = fs::remove_dir_all(&staging);
    build
}

pub(crate) fn validate_archive_rel_path(path: &str) -> Result<PathBuf, String> {
    if path.is_empty() || path.starts_with('/') || path.contains('\\') {
        return Err(format!("archive_unsafe_path: unsafe archive path {path:?}"));
    }
    let mut safe = PathBuf::new();
    for segment in path.split('/') {
        if segment.is_empty() || segment == "." || segment == ".." {
            return Err(format!("archive_unsafe_path: unsafe archive path {path:?}"));
        }
        safe.push(segment);
    }
    Ok(safe)
}

pub(crate) fn create_sibling_staging_dir(
    target_dir: &Path,
    label: &str,
) -> Result<PathBuf, String> {
    use std::sync::atomic::{AtomicU64, Ordering};
    static STAGE_SEQ: AtomicU64 = AtomicU64::new(0);

    let parent = target_dir
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    fs::create_dir_all(parent)
        .map_err(|error| format!("create staging parent {}: {error}", parent.display()))?;
    let seq = STAGE_SEQ.fetch_add(1, Ordering::Relaxed);
    let staging = parent.join(format!(
        ".awaken-{label}-stage-{}-{seq}",
        std::process::id()
    ));
    if staging.exists() {
        let _ = fs::remove_dir_all(&staging);
    }
    fs::create_dir_all(&staging)
        .map_err(|error| format!("create staging dir {}: {error}", staging.display()))?;
    Ok(staging)
}

pub(crate) fn commit_staged_directory(staging: &Path, target_dir: &Path) -> Result<(), String> {
    if target_dir.exists() {
        let non_empty = fs::read_dir(target_dir)
            .map_err(|error| format!("inspect target {}: {error}", target_dir.display()))?
            .next()
            .is_some();
        if non_empty {
            return Err(format!(
                "target_not_empty: target directory {} became non-empty before commit",
                target_dir.display()
            ));
        }
        fs::remove_dir(target_dir)
            .map_err(|error| format!("replace empty target {}: {error}", target_dir.display()))?;
    }
    fs::rename(staging, target_dir).map_err(|error| {
        format!(
            "commit staged directory {} -> {}: {error}",
            staging.display(),
            target_dir.display()
        )
    })?;
    if let Some(parent) = target_dir
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
    {
        let _ = awaken_fs_durability::sync_directory(parent);
    }
    Ok(())
}

async fn verify_restored_sqlite_database(db_path: &Path) -> Result<(), String> {
    let pool = EmbeddedSqlite::read_only(db_path)
        .open()
        .await
        .map_err(|error| format!("open restored sqlite {}: {error}", db_path.display()))?;
    let check_result = async {
        let integrity: String = sqlx::query_scalar("PRAGMA integrity_check")
            .fetch_one(&pool)
            .await
            .map_err(|error| format!("integrity_check {}: {error}", db_path.display()))?;
        if integrity != "ok" {
            return Err(format!(
                "SQLite integrity_check failed on {}: {integrity}",
                db_path.display()
            ));
        }
        let fk_violations = sqlx::query("PRAGMA foreign_key_check")
            .fetch_all(&pool)
            .await
            .map_err(|error| format!("foreign_key_check {}: {error}", db_path.display()))?;
        if !fk_violations.is_empty() {
            return Err(format!(
                "SQLite foreign_key_check failed on {} ({} violation(s))",
                db_path.display(),
                fk_violations.len()
            ));
        }
        Ok(())
    }
    .await;
    pool.close().await;
    check_result
}

async fn restore_data(input: &Path, target_dir: &Path) -> Result<String, String> {
    if target_dir.exists() {
        let non_empty = fs::read_dir(target_dir)
            .map_err(|error| format!("inspect target {}: {error}", target_dir.display()))?
            .next()
            .is_some();
        if non_empty {
            return Err(format!(
                "target_not_empty: refusing to restore into non-empty directory {}",
                target_dir.display()
            ));
        }
    }
    let file = fs::File::open(input)
        .map_err(|error| format!("open archive {}: {error}", input.display()))?;
    let mut archive = zip::ZipArchive::new(file)
        .map_err(|error| format!("read zip archive {}: {error}", input.display()))?;

    let manifest: ArchiveManifest = {
        let mut entry = archive
            .by_name(ARCHIVE_MANIFEST_FILE)
            .map_err(|error| format!("archive missing {ARCHIVE_MANIFEST_FILE}: {error}"))?;
        let mut raw = Vec::new();
        entry
            .read_to_end(&mut raw)
            .map_err(|error| format!("read {ARCHIVE_MANIFEST_FILE}: {error}"))?;
        serde_json::from_slice(&raw)
            .map_err(|error| format!("parse {ARCHIVE_MANIFEST_FILE}: {error}"))?
    };
    if manifest.schema != ARCHIVE_SCHEMA_VERSION {
        return Err(format!(
            "unsupported archive schema version {}",
            manifest.schema
        ));
    }
    let layout_version = match manifest.layout_version {
        1 => LayoutVersion::V1Flat,
        2 => LayoutVersion::V2Structured,
        other => return Err(format!("unsupported archive layout_version {other}")),
    };

    let mut expected: BTreeMap<&str, &ArchiveFileEntry> = BTreeMap::new();
    for entry in &manifest.files {
        let _ = validate_archive_rel_path(&entry.path)?;
        if expected.insert(entry.path.as_str(), entry).is_some() {
            return Err(format!("duplicate manifest entry {:?}", entry.path));
        }
    }

    // Pass 1 (constant memory): verify every declared path, size, and BLAKE3 digest
    // before creating anything on disk.
    let mut verified_paths: Vec<(&str, PathBuf)> = Vec::with_capacity(manifest.files.len());
    let mut buf = vec![0u8; 64 * 1024];
    for entry in &manifest.files {
        let rel = validate_archive_rel_path(&entry.path)?;
        let mut zip_entry = archive
            .by_name(&entry.path)
            .map_err(|error| format!("archive missing declared file {}: {error}", entry.path))?;
        let mut hasher = blake3::Hasher::new();
        let mut size_bytes = 0u64;
        loop {
            let read = zip_entry
                .read(&mut buf)
                .map_err(|error| format!("verify {}: {error}", entry.path))?;
            if read == 0 {
                break;
            }
            hasher.update(&buf[..read]);
            size_bytes = size_bytes.saturating_add(read as u64);
        }
        if size_bytes != entry.size_bytes || hasher.finalize().to_hex().as_str() != entry.blake3 {
            return Err(format!(
                "export_digest_mismatch: integrity check failed for archive entry {}",
                entry.path
            ));
        }
        verified_paths.push((entry.path.as_str(), rel));
    }

    // Pass 2 (constant memory): stream every verified entry into a sibling staging
    // directory, run PRAGMA integrity_check + foreign_key_check on every SQLite DB,
    // and atomically rename into `target_dir` only after every check succeeds.
    let staging = create_sibling_staging_dir(target_dir, "restore")?;
    let staged_result = async {
        let mut restored_dbs = Vec::new();
        for (archive_path, rel) in &verified_paths {
            let dest = staging.join(rel);
            if let Some(parent) = dest.parent() {
                fs::create_dir_all(parent)
                    .map_err(|error| format!("create {}: {error}", parent.display()))?;
            }
            let mut zip_entry = archive
                .by_name(archive_path)
                .map_err(|error| format!("reopen archive entry {archive_path}: {error}"))?;
            let mut out_file = fs::File::create(&dest)
                .map_err(|error| format!("create {}: {error}", dest.display()))?;
            io::copy(&mut zip_entry, &mut out_file)
                .map_err(|error| format!("write {}: {error}", dest.display()))?;
            out_file
                .sync_all()
                .map_err(|error| format!("fsync {}: {error}", dest.display()))?;
            #[cfg(unix)]
            if rel
                .file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| name == "control-seal.key")
            {
                use std::os::unix::fs::PermissionsExt as _;
                let _ = fs::set_permissions(&dest, fs::Permissions::from_mode(0o600));
            }
            if rel
                .file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| name.ends_with(".db") || name.ends_with(".sqlite"))
            {
                restored_dbs.push(dest);
            }
        }
        for db_path in &restored_dbs {
            verify_restored_sqlite_database(db_path).await?;
        }
        let layout = LocalDataLayout::new(&staging, layout_version);
        layout.ensure_directories()?;
        commit_staged_directory(&staging, target_dir)?;
        Ok::<(), String>(())
    }
    .await;
    if let Err(error) = staged_result {
        let _ = fs::remove_dir_all(&staging);
        return Err(error);
    }

    let seal_hint = if manifest.includes_seal_key {
        "Restored control-seal.key from archive."
    } else {
        "Place your backed-up control-seal.key before starting if credential.db holds sealed secrets."
    };
    Ok(format!(
        "Restored {} verified files into {} (layout {}).\n{seal_hint}",
        verified_paths.len(),
        target_dir.display(),
        layout_version.as_str(),
    ))
}

async fn prune_data(
    layout: &LocalDataLayout,
    dry_run: bool,
    older_than_days: u64,
    json: bool,
    now_ms: u64,
) -> Result<String, String> {
    // Hold the exclusive instance lock BEFORE mutating checkpoints, runtime
    // scratch, or SQLite WAL files (FM1). `--dry-run` remains read-only.
    let offline_lock = match FileLockedInstanceAuthority::acquire(layout.root()) {
        Ok(lock) => Some(lock),
        Err(error) if !dry_run => {
            return Err(format!(
                "instance_lock_held: stop the running Awaken instance before pruning {}: {error}",
                layout.root().display()
            ));
        }
        Err(_) => None,
    };

    let mut pruned_checkpoints = 0u64;
    let mut reclaimed_checkpoint_bytes = 0u64;
    let mut stack = vec![layout.checkpoints_dir()];
    while let Some(current) = stack.pop() {
        let Ok(entries) = fs::read_dir(&current) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            let Ok(meta) = fs::symlink_metadata(&path) else {
                continue;
            };
            if meta.is_dir() {
                stack.push(path);
                continue;
            }
            let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
                continue;
            };
            let Some(stem) = name.strip_suffix(".meta.json") else {
                continue;
            };
            let payload = path.with_file_name(stem);
            let payload_present = payload.is_file();
            let prunable = match fs::read(&path)
                .ok()
                .and_then(|raw| serde_json::from_slice::<CheckpointMetaView>(&raw).ok())
            {
                Some(parsed) => {
                    let expired =
                        parsed.expires_at_unix_ms > 0 && parsed.expires_at_unix_ms <= now_ms;
                    parsed.retired || expired || !payload_present
                }
                None => true,
            };
            if prunable {
                let bytes = file_size(&path) + file_size(&payload);
                pruned_checkpoints += 1;
                reclaimed_checkpoint_bytes = reclaimed_checkpoint_bytes.saturating_add(bytes);
                if !dry_run {
                    let _ = fs::remove_file(&payload);
                    let _ = fs::remove_file(&path);
                }
            }
        }
    }

    let offline_swept = offline_lock.is_some();
    let mut reclaimed_runtime_bytes = 0u64;
    let mut checkpointed_dbs = 0u64;

    if offline_lock.is_some() {
        // Sweep any stale `.tmp` / `.tmp.*` crash leftovers under checkpoints_dir (FM8).
        if !dry_run && layout.checkpoints_dir().is_dir() {
            let mut cp_stack = vec![layout.checkpoints_dir()];
            while let Some(dir) = cp_stack.pop() {
                if let Ok(entries) = fs::read_dir(&dir) {
                    for entry in entries.flatten() {
                        let path = entry.path();
                        if path.is_dir() {
                            cp_stack.push(path);
                        } else if path
                            .file_name()
                            .and_then(|n| n.to_str())
                            .is_some_and(awaken_deployment_config::is_stale_checkpoint_temp_name)
                        {
                            let _ = fs::remove_file(&path);
                        }
                    }
                }
            }
        }
        for scratch in [
            layout.auxiliary_dir(),
            layout.runtime_dir().join("acp-probe"),
            layout.root().join("acp-probe"),
        ] {
            let (_, bytes) = dir_stats(&scratch);
            reclaimed_runtime_bytes = reclaimed_runtime_bytes.saturating_add(bytes);
            if !dry_run
                && scratch.is_dir()
                && let Ok(entries) = fs::read_dir(&scratch)
            {
                for entry in entries.flatten() {
                    let path = entry.path();
                    if path.is_dir() {
                        let _ = fs::remove_dir_all(&path);
                    } else {
                        let _ = fs::remove_file(&path);
                    }
                }
            }
        }
        // Aged log files older than `older_than_days`.
        let cutoff_secs = older_than_days.saturating_mul(86_400);
        if let Ok(entries) = fs::read_dir(layout.logs_dir()) {
            for entry in entries.flatten() {
                let path = entry.path();
                let Ok(meta) = fs::symlink_metadata(&path) else {
                    continue;
                };
                if !meta.is_file() {
                    continue;
                }
                let modified_ms = meta
                    .modified()
                    .ok()
                    .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                    .map(|d| d.as_millis() as u64)
                    .unwrap_or(now_ms);
                if now_ms.saturating_sub(modified_ms) >= cutoff_secs.saturating_mul(1_000) {
                    reclaimed_runtime_bytes = reclaimed_runtime_bytes.saturating_add(meta.len());
                    if !dry_run {
                        let _ = fs::remove_file(&path);
                    }
                }
            }
        }
        if !dry_run {
            for (_, db_path) in layout.sqlite_database_files() {
                if !db_path.is_file() {
                    continue;
                }
                if compact_sqlite_database(&db_path).await.is_ok() {
                    checkpointed_dbs += 1;
                }
            }
        }
    }
    drop(offline_lock);

    if json {
        return serde_json::to_string_pretty(&serde_json::json!({
            "dry_run": dry_run,
            "offline_lock_acquired": offline_swept,
            "pruned_checkpoints": pruned_checkpoints,
            "reclaimed_checkpoint_bytes": reclaimed_checkpoint_bytes,
            "reclaimed_runtime_bytes": reclaimed_runtime_bytes,
            "checkpointed_databases": checkpointed_dbs,
            "sandboxes_touched": false,
        }))
        .map_err(|error| format!("serialize prune report: {error}"));
    }

    let verb = if dry_run {
        "Would reclaim"
    } else {
        "Reclaimed"
    };
    Ok(format!(
        "{verb} {pruned_checkpoints} expired/retired checkpoints ({reclaimed_checkpoint_bytes} bytes) and {reclaimed_runtime_bytes} bytes of runtime scratch.\n\
         Offline lock: {} (WAL checkpointed: {checkpointed_dbs} DBs; active sandboxes untouched).",
        if offline_swept {
            "acquired"
        } else {
            "busy — skipped offline runtime/WAL sweep"
        }
    ))
}

/// Offline SQLite maintenance: checkpoint WAL and reclaim freed pages.
///
/// For legacy databases still at `auto_vacuum = 0` (NONE) that carry > 256
/// freelist pages (for example after V0013 pruned historical lease-renewal
/// receipts), switches to `auto_vacuum = INCREMENTAL` and runs `VACUUM` once
/// to return space to the OS and enable future incremental reclamation. For
/// databases already in `INCREMENTAL` mode, runs `PRAGMA incremental_vacuum`
/// without rewriting the entire file.
pub(crate) async fn compact_sqlite_database(db_path: &Path) -> Result<(i64, i64), String> {
    let pool = EmbeddedSqlite::file(db_path)
        .open()
        .await
        .map_err(|error| format!("open {} for compaction: {error}", db_path.display()))?;
    let auto_vacuum: i64 = sqlx::query_scalar("PRAGMA auto_vacuum")
        .fetch_one(&pool)
        .await
        .unwrap_or(0);
    let freelist_before: i64 = sqlx::query_scalar("PRAGMA freelist_count")
        .fetch_one(&pool)
        .await
        .unwrap_or(0);
    if auto_vacuum != 2 && freelist_before > 256 {
        let _ = sqlx::query("PRAGMA auto_vacuum = INCREMENTAL")
            .execute(&pool)
            .await;
        let _ = sqlx::query("VACUUM").execute(&pool).await;
    } else if auto_vacuum == 2 && freelist_before > 0 {
        let _ = sqlx::query("PRAGMA incremental_vacuum")
            .execute(&pool)
            .await;
    }
    let _ = sqlx::query("PRAGMA wal_checkpoint(TRUNCATE)")
        .execute(&pool)
        .await;
    let freelist_after: i64 = sqlx::query_scalar("PRAGMA freelist_count")
        .fetch_one(&pool)
        .await
        .unwrap_or(0);
    pool.close().await;
    Ok((freelist_before, freelist_after))
}

async fn sqlite_integrity_and_checkpoint(db_path: &Path) -> Result<(), String> {
    let pool = EmbeddedSqlite::file(db_path)
        .open()
        .await
        .map_err(|error| format!("open {} for integrity check: {error}", db_path.display()))?;
    let integrity: String = sqlx::query_scalar("PRAGMA integrity_check")
        .fetch_one(&pool)
        .await
        .map_err(|error| format!("integrity_check {}: {error}", db_path.display()))?;
    if integrity != "ok" {
        pool.close().await;
        return Err(format!(
            "SQLite integrity check failed for {}: {integrity}",
            db_path.display()
        ));
    }
    sqlx::query("PRAGMA wal_checkpoint(TRUNCATE)")
        .execute(&pool)
        .await
        .map_err(|error| format!("wal_checkpoint {}: {error}", db_path.display()))?;
    pool.close().await;
    Ok(())
}

async fn merge_sqlite_databases(sources: &[PathBuf], destination: &Path) -> Result<usize, String> {
    let existing: Vec<&PathBuf> = sources.iter().filter(|path| path.is_file()).collect();
    if existing.is_empty() {
        return Ok(0);
    }
    if let Some(parent) = destination.parent() {
        fs::create_dir_all(parent)
            .map_err(|error| format!("create {}: {error}", parent.display()))?;
    }
    let temp_dest = destination.with_extension("db.migrating");
    if temp_dest.exists() {
        let _ = fs::remove_file(&temp_dest);
    }
    let pool = EmbeddedSqlite::file(&temp_dest)
        .open()
        .await
        .map_err(|error| format!("open merge target {}: {error}", temp_dest.display()))?;
    // Disable foreign-key checks during bulk table copy so inter-table order
    // inside a source database cannot cause spurious constraint rejections.
    let mut conn = pool
        .acquire()
        .await
        .map_err(|error| format!("acquire merge connection: {error}"))?;
    sqlx::query("PRAGMA foreign_keys = OFF")
        .execute(&mut *conn)
        .await
        .map_err(|error| format!("disable foreign_keys for merge: {error}"))?;

    for src in &existing {
        let src_str = src
            .to_str()
            .ok_or_else(|| format!("non-UTF-8 database path: {}", src.display()))?;
        sqlx::query("ATTACH DATABASE ?1 AS src")
            .bind(src_str)
            .execute(&mut *conn)
            .await
            .map_err(|error| format!("attach {}: {error}", src.display()))?;

        let objects: Vec<(String, String, String)> = sqlx::query_as(
            "SELECT type, name, sql FROM src.sqlite_master \
             WHERE sql IS NOT NULL AND name NOT LIKE 'sqlite_%' \
             ORDER BY CASE type WHEN 'table' THEN 0 WHEN 'index' THEN 1 WHEN 'trigger' THEN 2 ELSE 3 END, name",
        )
        .fetch_all(&mut *conn)
        .await
        .map_err(|error| format!("inspect schema of {}: {error}", src.display()))?;

        let mut tables = Vec::new();
        for (kind, name, sql) in &objects {
            if kind == "table" {
                let exists: i64 = sqlx::query_scalar(
                    "SELECT COUNT(*) FROM main.sqlite_master WHERE type = 'table' AND name = ?1",
                )
                .bind(name)
                .fetch_one(&mut *conn)
                .await
                .map_err(|error| format!("check existing table {name}: {error}"))?;
                if exists == 0 {
                    // Audited: DDL originates directly from `src.sqlite_master` of a local
                    // installation database already fenced by the instance lock.
                    sqlx::query(sqlx::AssertSqlSafe(sql.clone()))
                        .execute(&mut *conn)
                        .await
                        .map_err(|error| {
                            format!(
                                "materialize relation {name} from {}: {error}",
                                src.display()
                            )
                        })?;
                    tables.push((name.clone(), false));
                } else if is_shared_ledger_table(name) {
                    tables.push((name.clone(), true));
                } else {
                    return Err(format!(
                        "cannot consolidate {}: table {name:?} already exists in {}",
                        src.display(),
                        destination.display()
                    ));
                }
            }
        }
        for (table, shared_ledger) in &tables {
            let quoted = table.replace('"', "\"\"");
            let copy_sql = if *shared_ledger {
                format!("INSERT OR IGNORE INTO main.\"{quoted}\" SELECT * FROM src.\"{quoted}\"")
            } else {
                format!("INSERT INTO main.\"{quoted}\" SELECT * FROM src.\"{quoted}\"")
            };
            // Audited: `table` is a verified `sqlite_master` table name and double-quoted.
            sqlx::query(sqlx::AssertSqlSafe(copy_sql))
                .execute(&mut *conn)
                .await
                .map_err(|error| {
                    format!("copy rows for {table} from {}: {error}", src.display())
                })?;
        }
        for (kind, name, sql) in &objects {
            if kind != "table" {
                let exists: i64 = sqlx::query_scalar(
                    "SELECT COUNT(*) FROM main.sqlite_master WHERE type = ?1 AND name = ?2",
                )
                .bind(kind)
                .bind(name)
                .fetch_one(&mut *conn)
                .await
                .map_err(|error| format!("check existing {kind} {name}: {error}"))?;
                if exists == 0 {
                    // Audited: index/trigger DDL originates from `src.sqlite_master`.
                    sqlx::query(sqlx::AssertSqlSafe(sql.clone()))
                        .execute(&mut *conn)
                        .await
                        .map_err(|error| {
                            format!("create {kind} {name} from {}: {error}", src.display())
                        })?;
                }
            }
        }

        sqlx::query("DETACH DATABASE src")
            .execute(&mut *conn)
            .await
            .map_err(|error| format!("detach {}: {error}", src.display()))?;
    }

    sqlx::query("PRAGMA foreign_keys = ON")
        .execute(&mut *conn)
        .await
        .map_err(|error| format!("re-enable foreign_keys: {error}"))?;
    drop(conn);
    pool.close().await;

    sqlite_integrity_and_checkpoint(&temp_dest).await?;
    fs::rename(&temp_dest, destination)
        .map_err(|error| format!("commit merged {}: {error}", destination.display()))?;
    // Clean any leftover WAL/SHM sidecars of the temp file.
    for suffix in ["-wal", "-shm"] {
        let mut sidecar = temp_dest.as_os_str().to_os_string();
        sidecar.push(suffix);
        let _ = fs::remove_file(Path::new(&sidecar));
    }
    Ok(existing.len())
}

fn is_shared_ledger_table(name: &str) -> bool {
    name.contains("migration") || name.starts_with("awaken_installation")
}

fn remove_sqlite_and_wal(path: &Path) {
    let _ = fs::remove_file(path);
    for suffix in ["-wal", "-shm"] {
        let mut sidecar = path.as_os_str().to_os_string();
        sidecar.push(suffix);
        let _ = fs::remove_file(Path::new(&sidecar));
    }
}

fn copy_dir_recursive(src: &Path, dst: &Path) -> Result<(), String> {
    fs::create_dir_all(dst).map_err(|error| format!("create {}: {error}", dst.display()))?;
    let entries = fs::read_dir(src).map_err(|error| format!("read {}: {error}", src.display()))?;
    for entry in entries {
        let entry = entry.map_err(|error| format!("read entry in {}: {error}", src.display()))?;
        let from = entry.path();
        let to = dst.join(entry.file_name());
        let meta = fs::symlink_metadata(&from)
            .map_err(|error| format!("stat {}: {error}", from.display()))?;
        if meta.is_dir() {
            copy_dir_recursive(&from, &to)?;
        } else if meta.is_file() {
            fs::copy(&from, &to)
                .map_err(|error| format!("copy {} to {}: {error}", from.display(), to.display()))?;
        }
    }
    Ok(())
}

async fn migrate_layout_v1_to_v2(root: &Path) -> Result<String, String> {
    let current = LocalDataLayout::resolve(root, None)?;
    if current.version() == LayoutVersion::V2Structured {
        return Ok(format!(
            "Data directory {} is already on Layout v2.",
            root.display()
        ));
    }
    // Hold the exclusive OS lock so no running server can race the migration (FM1).
    let _lock = FileLockedInstanceAuthority::acquire(root).map_err(|error| {
        format!(
            "instance_lock_held: stop the running Awaken instance before migrating {}: {error}",
            root.display()
        )
    })?;

    // 1. Pre-flight integrity & WAL checkpoint on every existing V1 SQLite DB
    //    BEFORE creating any V2 directories (FM2: zero mutation on failure).
    let extra_v1_dbs = extra_state_sqlite_files(&current);
    for (_, path) in current.sqlite_database_files() {
        if path.is_file() {
            sqlite_integrity_and_checkpoint(&path).await?;
        }
    }
    for (_, path) in &extra_v1_dbs {
        sqlite_integrity_and_checkpoint(path).await?;
    }

    // 2. Stage ALL V2 state inside a hidden staging directory so any failure
    //    before the atomic commit point leaves the V1 root untouched (FM2).
    let staging_root = root.join(format!(".v2-migrate-staging-{}", std::process::id()));
    if staging_root.exists() {
        let _ = fs::remove_dir_all(&staging_root);
    }
    let staged = LocalDataLayout::new(&staging_root, LayoutVersion::V2Structured);
    let build_result: Result<(usize, usize, usize), String> = async {
        fs::create_dir_all(staged.identity_dir())
            .map_err(|error| format!("create staged identity dir: {error}"))?;
        fs::create_dir_all(staged.state_dir())
            .map_err(|error| format!("create staged state dir: {error}"))?;

        let control_sources = [
            root.join("catalog.db"),
            root.join("credential.db"),
            root.join("config.db"),
            root.join("admin.db"),
            root.join("data_subject.db"),
            root.join("environments.db"),
        ];
        let merged_control =
            merge_sqlite_databases(&control_sources, &staged.state_dir().join("control.db"))
                .await?;

        let resource_sources = [
            root.join("resources.db"),
            root.join("memory_fs.db"),
            root.join("files.db"),
        ];
        let merged_resources =
            merge_sqlite_databases(&resource_sources, &staged.resources_db()).await?;

        let session_sources = [root.join("sessions.db"), root.join("environment_images.db")];
        let merged_sessions =
            merge_sqlite_databases(&session_sources, &staged.sessions_db()).await?;

        // Copy standalone DBs and identity files into staging and verify DB integrity.
        for (from, to, is_sqlite) in [
            (root.join("iam.sqlite"), staged.iam_db(), true),
            (root.join("dispatch.db"), staged.dispatch_db(), true),
            (
                root.join("captured_content.db"),
                staged.captured_content_db(),
                true,
            ),
            (
                root.join("platform-workspace-id"),
                staged.workspace_id_file(),
                false,
            ),
            (root.join("control-seal.key"), staged.seal_key_file(), false),
            (
                root.join(crate::ADMIN_TOKEN_FILE),
                staged.admin_token_file(),
                false,
            ),
        ] {
            if from.is_file() {
                fs::copy(&from, &to).map_err(|error| {
                    format!("stage {} to {}: {error}", from.display(), to.display())
                })?;
                if is_sqlite {
                    sqlite_integrity_and_checkpoint(&to).await?;
                }
                #[cfg(unix)]
                if !is_sqlite
                    && from
                        .file_name()
                        .and_then(|n| n.to_str())
                        .is_some_and(|n| n == "control-seal.key" || n == crate::ADMIN_TOKEN_FILE)
                {
                    use std::os::unix::fs::PermissionsExt as _;
                    let _ = fs::set_permissions(&to, fs::Permissions::from_mode(0o600));
                }
            }
        }
        for (_, from) in &extra_v1_dbs {
            if let Some(name) = from.file_name() {
                let to = staged.state_dir().join(name);
                fs::copy(from, &to).map_err(|error| {
                    format!("stage {} to {}: {error}", from.display(), to.display())
                })?;
                sqlite_integrity_and_checkpoint(&to).await?;
            }
        }
        let old_skills = root.join("skills");
        if old_skills.is_dir() {
            copy_dir_recursive(&old_skills, &staged.skills_dir())?;
        }
        Ok((merged_control, merged_resources, merged_sessions))
    }
    .await;

    let (merged_control, merged_resources, merged_sessions) = match build_result {
        Ok(counts) => counts,
        Err(error) => {
            let _ = fs::remove_dir_all(&staging_root);
            return Err(error);
        }
    };

    // 3. Promote staged `state/` and `identity/` into root, then atomically
    //    commit `layout.toml` (version = 2) BEFORE removing any V1 source files.
    let v2 = LocalDataLayout::new(root, LayoutVersion::V2Structured);
    for dir in [
        v2.sandboxes_dir(),
        v2.checkpoints_dir(),
        v2.backups_dir(),
        v2.auxiliary_dir(),
        v2.logs_dir(),
    ] {
        fs::create_dir_all(&dir)
            .map_err(|error| format!("create v2 directory {}: {error}", dir.display()))?;
    }
    fs::rename(staged.state_dir(), v2.state_dir()).map_err(|error| {
        let _ = fs::remove_dir_all(&staging_root);
        format!("commit state directory: {error}")
    })?;
    fs::rename(staged.identity_dir(), v2.identity_dir()).map_err(|error| {
        let _ = fs::remove_dir_all(&staging_root);
        format!("commit identity directory: {error}")
    })?;
    let _ = fs::remove_dir_all(&staging_root);

    // Atomic layout.toml commit point: from here onward Layout v2 is authoritative.
    v2.write_manifest()?;

    // 4. Clean superseded V1 source files only AFTER layout.toml is committed.
    for source in [
        root.join("catalog.db"),
        root.join("credential.db"),
        root.join("config.db"),
        root.join("admin.db"),
        root.join("data_subject.db"),
        root.join("environments.db"),
        root.join("resources.db"),
        root.join("memory_fs.db"),
        root.join("files.db"),
        root.join("sessions.db"),
        root.join("environment_images.db"),
        root.join("iam.sqlite"),
        root.join("dispatch.db"),
        root.join("captured_content.db"),
        root.join("platform-workspace-id"),
        root.join("control-seal.key"),
        root.join(crate::ADMIN_TOKEN_FILE),
    ] {
        remove_sqlite_and_wal(&source);
    }
    for (_, source) in &extra_v1_dbs {
        remove_sqlite_and_wal(source);
    }
    let old_skills = root.join("skills");
    if old_skills.is_dir() {
        let _ = fs::remove_dir_all(&old_skills);
    }

    Ok(format!(
        "Migrated {} from Layout v1 to Layout v2 ({merged_control} control DBs -> state/control.db, {merged_resources} resource DBs -> state/resources.db, {merged_sessions} session DBs -> state/sessions.db).",
        root.display()
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn seed_sqlite_table(path: &Path, table: &str, value: &str) {
        let pool = EmbeddedSqlite::file(path).open().await.unwrap();
        sqlx::query(sqlx::AssertSqlSafe(format!(
            "CREATE TABLE {table} (id INTEGER PRIMARY KEY, val TEXT NOT NULL)"
        )))
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query(sqlx::AssertSqlSafe(format!(
            "INSERT INTO {table} (id, val) VALUES (1, ?1)"
        )))
        .bind(value)
        .execute(&pool)
        .await
        .unwrap();
        pool.close().await;
    }

    #[tokio::test]
    async fn archive_and_restore_round_trip_excludes_secrets_and_verifies_digests() {
        let root = tempfile::tempdir().unwrap();
        let data_dir = root.path().join("v1-data");
        fs::create_dir_all(data_dir.join("skills/demo")).unwrap();
        fs::create_dir_all(data_dir.join("sandboxes/sesn_live")).unwrap();
        seed_sqlite_table(&data_dir.join("sessions.db"), "managed_session", "hello").await;
        fs::write(data_dir.join("platform-workspace-id"), "ws_local_1").unwrap();
        fs::write(data_dir.join("admin-token"), "top-secret-admin-token").unwrap();
        fs::write(data_dir.join("control-seal.key"), "seal-key-bytes").unwrap();
        fs::write(data_dir.join("skills/demo/SKILL.md"), "# Demo Skill").unwrap();
        fs::write(data_dir.join("sandboxes/sesn_live/work.txt"), "active").unwrap();

        let layout = LocalDataLayout::resolve(&data_dir, None).unwrap();
        let archive_path = root.path().join("backup.zip");
        let report = archive_data(&layout, &archive_path, false, false, false, 10_000)
            .await
            .unwrap();
        assert!(report.contains("excluded by default"));

        // Restore into a fresh empty directory.
        let restored_dir = root.path().join("restored");
        restore_data(&archive_path, &restored_dir).await.unwrap();
        assert!(restored_dir.join("sessions.db").is_file());
        assert!(restored_dir.join("skills/demo/SKILL.md").is_file());
        assert_eq!(
            fs::read_to_string(restored_dir.join("platform-workspace-id")).unwrap(),
            "ws_local_1"
        );
        // Must never archive admin-token, seal key (by default), or active sandboxes.
        assert!(!restored_dir.join("admin-token").exists());
        assert!(!restored_dir.join("control-seal.key").exists());
        assert!(!restored_dir.join("sandboxes/sesn_live/work.txt").exists());

        // Refuses non-empty target directory.
        assert!(
            restore_data(&archive_path, &restored_dir)
                .await
                .unwrap_err()
                .contains("non-empty")
        );

        // Verify SQLite row survived hot VACUUM INTO + restore.
        let pool = EmbeddedSqlite::read_only(restored_dir.join("sessions.db"))
            .open()
            .await
            .unwrap();
        let val: String = sqlx::query_scalar("SELECT val FROM managed_session WHERE id = 1")
            .fetch_one(&pool)
            .await
            .unwrap();
        pool.close().await;
        assert_eq!(val, "hello");
    }

    #[tokio::test]
    async fn prune_reclaims_expired_checkpoints_and_runtime_scratch_without_touching_sandboxes() {
        let dir = tempfile::tempdir().unwrap();
        let layout = LocalDataLayout::new(dir.path(), LayoutVersion::V2Structured);
        layout.ensure_directories().unwrap();

        // Plant one expired checkpoint, one live checkpoint, one runtime orphan, and one live sandbox.
        let cp_dir = layout.checkpoints_dir().join("v1/scopes/a");
        fs::create_dir_all(&cp_dir).unwrap();
        fs::write(cp_dir.join("expired"), b"old-bytes").unwrap();
        fs::write(
            cp_dir.join("expired.meta.json"),
            r#"{"expires_at_unix_ms": 5000, "retired": false}"#,
        )
        .unwrap();
        fs::write(cp_dir.join("active"), b"live-bytes").unwrap();
        fs::write(
            cp_dir.join("active.meta.json"),
            r#"{"expires_at_unix_ms": 99999, "retired": false}"#,
        )
        .unwrap();
        let aux = layout.auxiliary_dir().join("123-compact-0");
        fs::create_dir_all(&aux).unwrap();
        fs::write(aux.join("tmp.txt"), b"scratch").unwrap();
        let sbx = layout.sandboxes_dir().join("sesn_active");
        fs::create_dir_all(&sbx).unwrap();
        fs::write(sbx.join("important.txt"), b"keep").unwrap();

        // Dry run touches nothing.
        let real_format_tmp = cp_dir.join(".active.99999.0.tmp");
        let legacy_tmp = cp_dir.join("abandoned.tmp.99999.0");
        fs::write(&real_format_tmp, b"partial-atomic-write").unwrap();
        fs::write(&legacy_tmp, b"partial-legacy-write").unwrap();
        let retired_meta = cp_dir.join("retired.meta.json");
        fs::write(
            &retired_meta,
            r#"{"expires_at_unix_ms": 99999, "retired": true}"#,
        )
        .unwrap();
        // Status counts only non-retired checkpoints (expired + active = 2, not retired).
        assert_eq!(count_checkpoint_meta(&layout.checkpoints_dir()).0, 2);

        let dry = prune_data(&layout, true, 30, true, 10_000).await.unwrap();
        assert!(dry.contains("\"pruned_checkpoints\": 2"));
        assert!(cp_dir.join("expired").is_file());
        assert!(real_format_tmp.is_file());
        assert!(legacy_tmp.is_file());
        assert!(aux.is_dir());

        // Real prune removes expired/retired checkpoints, both FM8 tmp formats, and runtime scratch,
        // while preserving live checkpoint + sandbox.
        let real = prune_data(&layout, false, 30, true, 10_000).await.unwrap();
        assert!(real.contains("\"pruned_checkpoints\": 2"));
        assert!(real.contains("\"sandboxes_touched\": false"));
        assert!(!cp_dir.join("expired").exists());
        assert!(!retired_meta.exists());
        assert!(!real_format_tmp.exists());
        assert!(!legacy_tmp.exists());
        assert!(cp_dir.join("active").is_file());
        assert!(!aux.exists());
        assert!(sbx.join("important.txt").is_file());
        assert_eq!(count_checkpoint_meta(&layout.checkpoints_dir()).0, 1);
    }

    #[tokio::test]
    async fn prune_reclaims_orphan_and_corrupt_checkpoint_sidecars_and_status_excludes_them() {
        let dir = tempfile::tempdir().unwrap();
        let layout = LocalDataLayout::new(dir.path(), LayoutVersion::V2Structured);
        layout.ensure_directories().unwrap();

        let cp_dir = layout.checkpoints_dir().join("v1/scopes/heal");
        fs::create_dir_all(&cp_dir).unwrap();

        // 1. Healthy live checkpoint (must be counted and preserved).
        fs::write(cp_dir.join("active"), b"live-bytes").unwrap();
        fs::write(
            cp_dir.join("active.meta.json"),
            r#"{"expires_at_unix_ms": 99999, "retired": false}"#,
        )
        .unwrap();

        // 2. Orphan sidecar: unexpired, non-retired, but payload is missing.
        let orphan_meta = cp_dir.join("orphan.meta.json");
        fs::write(
            &orphan_meta,
            r#"{"expires_at_unix_ms": 99999, "retired": false}"#,
        )
        .unwrap();

        // 3. Corrupt sidecar with leftover payload.
        let corrupt_payload = cp_dir.join("corrupt");
        let corrupt_meta = cp_dir.join("corrupt.meta.json");
        fs::write(&corrupt_payload, b"unverified-payload").unwrap();
        fs::write(&corrupt_meta, b"{not-valid-json").unwrap();

        // 4. Corrupt sidecar without payload.
        let corrupt_only_meta = cp_dir.join("corrupt_only.meta.json");
        fs::write(&corrupt_only_meta, b"truncated").unwrap();

        // Status must count only live non-retired checkpoints with valid metadata + payload.
        assert_eq!(count_checkpoint_meta(&layout.checkpoints_dir()).0, 1);

        // Dry-run counts all 3 broken sidecars without mutating disk.
        let dry = prune_data(&layout, true, 30, true, 10_000).await.unwrap();
        assert!(
            dry.contains("\"pruned_checkpoints\": 3"),
            "dry-run must report 3 prunable orphan/corrupt checkpoints: {dry}"
        );
        assert!(orphan_meta.is_file());
        assert!(corrupt_meta.is_file());
        assert!(corrupt_payload.is_file());
        assert!(corrupt_only_meta.is_file());

        // Real prune self-heals all 3 broken sidecars while preserving the healthy checkpoint.
        let real = prune_data(&layout, false, 30, true, 10_000).await.unwrap();
        assert!(
            real.contains("\"pruned_checkpoints\": 3"),
            "real prune must reclaim 3 orphan/corrupt checkpoints: {real}"
        );
        assert!(!orphan_meta.exists());
        assert!(!corrupt_meta.exists());
        assert!(!corrupt_payload.exists());
        assert!(!corrupt_only_meta.exists());
        assert!(cp_dir.join("active").is_file());
        assert!(cp_dir.join("active.meta.json").is_file());
        assert_eq!(count_checkpoint_meta(&layout.checkpoints_dir()).0, 1);
    }

    #[tokio::test]
    async fn migrate_layout_v1_to_v2_consolidates_control_and_resource_databases_losslessly() {
        let dir = tempfile::tempdir().unwrap();
        seed_sqlite_table(&dir.path().join("catalog.db"), "catalog_provider", "openai").await;
        seed_sqlite_table(
            &dir.path().join("environments.db"),
            "env_registry_env",
            "prod",
        )
        .await;
        seed_sqlite_table(&dir.path().join("resources.db"), "resource_entry", "res_1").await;
        seed_sqlite_table(
            &dir.path().join("memory_fs.db"),
            "memory_store_node",
            "mem_1",
        )
        .await;
        seed_sqlite_table(&dir.path().join("files.db"), "file_store_file", "file_1").await;
        seed_sqlite_table(&dir.path().join("sessions.db"), "managed_session", "sesn_1").await;
        seed_sqlite_table(
            &dir.path().join("custom_extra.db"),
            "custom_extra_entry",
            "extra_1",
        )
        .await;
        fs::write(dir.path().join("platform-workspace-id"), "ws_v1").unwrap();
        fs::write(dir.path().join("control-seal.key"), "seal_v1").unwrap();

        let summary = migrate_layout_v1_to_v2(dir.path()).await.unwrap();
        assert!(summary.contains("Layout v2"), "{summary}");

        let resolved = LocalDataLayout::resolve(dir.path(), None).unwrap();
        assert_eq!(resolved.version(), LayoutVersion::V2Structured);
        assert!(dir.path().join("layout.toml").is_file());
        assert_eq!(
            fs::read_to_string(resolved.workspace_id_file()).unwrap(),
            "ws_v1"
        );
        assert!(!dir.path().join("catalog.db").exists());
        assert!(!dir.path().join("environments.db").exists());
        assert!(!dir.path().join("memory_fs.db").exists());
        assert!(!dir.path().join("files.db").exists());

        // Both Control tables live intact in state/control.db.
        let control = EmbeddedSqlite::read_only(resolved.state_dir().join("control.db"))
            .open()
            .await
            .unwrap();
        let prov: String = sqlx::query_scalar("SELECT val FROM catalog_provider WHERE id = 1")
            .fetch_one(&control)
            .await
            .unwrap();
        let env: String = sqlx::query_scalar("SELECT val FROM env_registry_env WHERE id = 1")
            .fetch_one(&control)
            .await
            .unwrap();
        control.close().await;
        assert_eq!(prov, "openai");
        assert_eq!(env, "prod");

        // All three Resource tables live intact in state/resources.db.
        let res = EmbeddedSqlite::read_only(resolved.resources_db())
            .open()
            .await
            .unwrap();
        let r: String = sqlx::query_scalar("SELECT val FROM resource_entry WHERE id = 1")
            .fetch_one(&res)
            .await
            .unwrap();
        let m: String = sqlx::query_scalar("SELECT val FROM memory_store_node WHERE id = 1")
            .fetch_one(&res)
            .await
            .unwrap();
        let f: String = sqlx::query_scalar("SELECT val FROM file_store_file WHERE id = 1")
            .fetch_one(&res)
            .await
            .unwrap();
        res.close().await;
        assert_eq!((r, m, f), ("res_1".into(), "mem_1".into(), "file_1".into()));

        // Extra V1 SQLite databases (outside the fixed known list) are also carried into state/.
        assert!(!dir.path().join("custom_extra.db").exists());
        let extra = EmbeddedSqlite::read_only(resolved.state_dir().join("custom_extra.db"))
            .open()
            .await
            .unwrap();
        let extra_val: String =
            sqlx::query_scalar("SELECT val FROM custom_extra_entry WHERE id = 1")
                .fetch_one(&extra)
                .await
                .unwrap();
        extra.close().await;
        assert_eq!(extra_val, "extra_1");
    }

    #[tokio::test]
    async fn real_all_in_one_stores_migrate_v1_to_v2_and_reopen_consolidated_cleanly() {
        // End-to-end proof over every real SQLite store (6 Control stores +
        // 3 Resource stores + Sessions + CapturedContent) and real scoped
        // migration ledgers: initialize V1, migrate to V2, and reopen all
        // stores consolidated inside state/control.db and state/resources.db.
        let dir = tempfile::tempdir().unwrap();
        let key = [0x42u8; 32];

        // 1. Open all real All-in-One stores on Layout v1.
        let v1_stores = crate::local_process_stores::open_local_process_stores(dir.path(), &key)
            .await
            .expect("open real V1 all-in-one stores");
        let v1_workspace = v1_stores.platform_workspace.clone();
        drop(v1_stores);

        assert!(dir.path().join("catalog.db").is_file());
        assert!(dir.path().join("environments.db").is_file());
        assert!(dir.path().join("resources.db").is_file());
        assert!(dir.path().join("memory_fs.db").is_file());
        assert!(dir.path().join("files.db").is_file());

        // 2. Migrate V1 -> V2 via the real `migrate_layout_v1_to_v2` routine.
        let summary = migrate_layout_v1_to_v2(dir.path())
            .await
            .expect("migrate real V1 stores to V2");
        assert!(summary.contains("Layout v2"), "{summary}");

        let layout = LocalDataLayout::resolve(dir.path(), None).unwrap();
        assert_eq!(layout.version(), LayoutVersion::V2Structured);
        assert!(layout.state_dir().join("control.db").is_file());
        assert!(layout.resources_db().is_file());
        assert!(layout.sessions_db().is_file());
        assert!(layout.captured_content_db().is_file());

        // 3. Reopen all real All-in-One stores on Layout v2 (consolidated).
        let clock = awaken_time::system_clock();
        let mut postgres_pools = crate::postgres_pools::ProcessPostgresPools::new(1);
        let resources = crate::process_stores::ProcessResources::open(
            crate::config::ResourceStoreBackend::EmbeddedConsolidated {
                db_path: layout.resources_db(),
                skills_dir: layout.skills_dir(),
            },
            crate::PostgresSchemaMode::Migrate,
            clock.clone(),
            &mut postgres_pools,
        )
        .await
        .expect("reopen consolidated Layout v2 resources");
        let v2_stores = crate::open_process_stores(crate::ProcessStoreOpenOptions {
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
            platform_workspace: None,
            publish_local_workspace: true,
            seal_key: Some(&key),
            role: crate::config::Role::AllInOne,
            postgres_schema: crate::PostgresSchemaMode::Migrate,
            clock,
        })
        .await
        .expect("reopen consolidated Layout v2 control + coordinator stores");

        assert_eq!(v2_stores.platform_workspace, v1_workspace);
        assert!(v2_stores.control.is_some());
        assert!(v2_stores.coordinator.is_some());
    }

    #[tokio::test]
    async fn fm1_active_instance_lock_refuses_prune_and_migrate_layout() {
        let dir = tempfile::tempdir().unwrap();
        seed_sqlite_table(&dir.path().join("sessions.db"), "managed_session", "live").await;
        let _active_server_lock = FileLockedInstanceAuthority::acquire(dir.path()).unwrap();

        let layout = LocalDataLayout::resolve(dir.path(), None).unwrap();
        let cp_dir = layout.checkpoints_dir().join("v1/scopes/a");
        fs::create_dir_all(&cp_dir).unwrap();
        fs::write(cp_dir.join("expired"), b"old-bytes").unwrap();
        fs::write(
            cp_dir.join("expired.meta.json"),
            r#"{"expires_at_unix_ms": 5000, "retired": false}"#,
        )
        .unwrap();
        let prune_err = prune_data(&layout, false, 7, false, 10_000)
            .await
            .unwrap_err();
        assert!(
            prune_err.starts_with("instance_lock_held:"),
            "FM1 prune must fail closed while lock is held: {prune_err}"
        );
        // FM1 regression guard: lock failure must occur BEFORE deleting any checkpoint.
        assert!(
            cp_dir.join("expired").is_file() && cp_dir.join("expired.meta.json").is_file(),
            "FM1 prune must not delete checkpoints before acquiring instance lock"
        );

        let migrate_err = migrate_layout_v1_to_v2(dir.path()).await.unwrap_err();
        assert!(
            migrate_err.starts_with("instance_lock_held:"),
            "FM1 migrate must fail closed while lock is held: {migrate_err}"
        );
        assert!(!dir.path().join("layout.toml").exists());
        assert!(dir.path().join("sessions.db").is_file());

        // Default archive refuses while instance lock is held; explicit `--online` succeeds.
        let blocked_archive = dir.path().join("blocked.zip");
        let archive_err = archive_data(&layout, &blocked_archive, false, false, false, 10_000)
            .await
            .unwrap_err();
        assert!(
            archive_err.starts_with("instance_lock_held:"),
            "FM1 archive must fail closed by default while lock is held: {archive_err}"
        );
        assert!(!blocked_archive.exists());

        let online_dir = tempfile::tempdir().unwrap();
        let online_archive = online_dir.path().join("online.zip");
        let online_report = archive_data(&layout, &online_archive, false, false, true, 10_000)
            .await
            .unwrap();
        assert!(
            online_report.contains("online (--online:"),
            "{online_report}"
        );
        assert!(online_archive.is_file());
    }

    #[tokio::test]
    async fn fm2_corrupt_v1_source_leaves_v1_directory_completely_untouched() {
        let dir = tempfile::tempdir().unwrap();
        seed_sqlite_table(&dir.path().join("catalog.db"), "catalog_provider", "ok").await;
        fs::write(dir.path().join("environments.db"), b"not-a-valid-sqlite-db").unwrap();
        fs::write(dir.path().join("platform-workspace-id"), "ws_intact").unwrap();

        let err = migrate_layout_v1_to_v2(dir.path()).await.unwrap_err();
        assert!(!err.is_empty());

        // Original V1 layout must remain 100% intact with zero V2 residue.
        assert!(!dir.path().join("layout.toml").exists());
        assert!(!dir.path().join("state").exists());
        assert!(!dir.path().join("identity").exists());
        assert!(dir.path().join("catalog.db").is_file());
        assert_eq!(
            fs::read_to_string(dir.path().join("platform-workspace-id")).unwrap(),
            "ws_intact"
        );
        assert_eq!(
            LocalDataLayout::resolve(dir.path(), None)
                .unwrap()
                .version(),
            LayoutVersion::V1Flat
        );
    }

    #[tokio::test]
    async fn fm6_restore_rejects_tampered_digest_and_zip_slip_with_zero_writes() {
        let root = tempfile::tempdir().unwrap();

        // Case A: tampered payload digest
        let tampered_zip = root.path().join("tampered.zip");
        {
            let file = fs::File::create(&tampered_zip).unwrap();
            let mut zip = zip::ZipWriter::new(file);
            let opts = SimpleFileOptions::default();
            let manifest = ArchiveManifest {
                schema: ARCHIVE_SCHEMA_VERSION,
                layout_version: 2,
                created_at_unix_ms: 1,
                includes_seal_key: false,
                includes_checkpoints: false,
                files: vec![ArchiveFileEntry {
                    path: "identity/platform-workspace-id".into(),
                    blake3: awaken_resource_contract::content_id(b"original-ws"),
                    size_bytes: 11,
                }],
            };
            zip.start_file(ARCHIVE_MANIFEST_FILE, opts).unwrap();
            zip.write_all(&serde_json::to_vec(&manifest).unwrap())
                .unwrap();
            zip.start_file("identity/platform-workspace-id", opts)
                .unwrap();
            zip.write_all(b"tampered-ws").unwrap();
            zip.finish().unwrap();
        }
        let target_a = root.path().join("target-a");
        let err_a = restore_data(&tampered_zip, &target_a).await.unwrap_err();
        assert!(
            err_a.starts_with("export_digest_mismatch:"),
            "FM6 tampered digest: {err_a}"
        );
        assert!(!target_a.exists());

        // Case B: zip-slip traversal path in manifest
        let slip_zip = root.path().join("slip.zip");
        {
            let file = fs::File::create(&slip_zip).unwrap();
            let mut zip = zip::ZipWriter::new(file);
            let opts = SimpleFileOptions::default();
            let manifest = ArchiveManifest {
                schema: ARCHIVE_SCHEMA_VERSION,
                layout_version: 2,
                created_at_unix_ms: 1,
                includes_seal_key: false,
                includes_checkpoints: false,
                files: vec![ArchiveFileEntry {
                    path: "../escape.txt".into(),
                    blake3: awaken_resource_contract::content_id(b"evil"),
                    size_bytes: 4,
                }],
            };
            zip.start_file(ARCHIVE_MANIFEST_FILE, opts).unwrap();
            zip.write_all(&serde_json::to_vec(&manifest).unwrap())
                .unwrap();
            zip.start_file("../escape.txt", opts).unwrap();
            zip.write_all(b"evil").unwrap();
            zip.finish().unwrap();
        }
        let target_b = root.path().join("target-b");
        let err_b = restore_data(&slip_zip, &target_b).await.unwrap_err();
        assert!(
            err_b.starts_with("archive_unsafe_path:"),
            "FM6 zip-slip: {err_b}"
        );
        assert!(!target_b.exists());
        assert!(!root.path().join("escape.txt").exists());
    }

    #[tokio::test]
    async fn archive_include_checkpoints_skips_temps_retired_orphans_and_corrupt_sidecars() {
        let dir = tempfile::tempdir().unwrap();
        let layout = LocalDataLayout::new(dir.path(), LayoutVersion::V2Structured);
        layout.ensure_directories().unwrap();
        layout.write_manifest().unwrap();

        let cp_dir = layout.checkpoints_dir().join("v1/scopes/a");
        fs::create_dir_all(&cp_dir).unwrap();

        // 1. Live valid checkpoint (MUST be archived: both payload and .meta.json).
        fs::write(cp_dir.join("live"), b"live-payload").unwrap();
        fs::write(
            cp_dir.join("live.meta.json"),
            r#"{"expires_at_unix_ms": 99999, "retired": false}"#,
        )
        .unwrap();

        // 2. Active atomic-write staging temp + legacy temp (MUST NOT be archived).
        fs::write(cp_dir.join(".live.12345.0.tmp"), b"in-flight").unwrap();
        fs::write(cp_dir.join("legacy.tmp.12345.0"), b"legacy-tmp").unwrap();

        // 3. Retired tombstone + leftover payload (MUST NOT be archived).
        fs::write(cp_dir.join("retired"), b"old-payload").unwrap();
        fs::write(
            cp_dir.join("retired.meta.json"),
            r#"{"expires_at_unix_ms": 99999, "retired": true}"#,
        )
        .unwrap();

        // 4. Orphan sidecar with missing payload (MUST NOT be archived).
        fs::write(
            cp_dir.join("orphan.meta.json"),
            r#"{"expires_at_unix_ms": 99999, "retired": false}"#,
        )
        .unwrap();

        // 5. Corrupt sidecar with payload (MUST NOT be archived).
        fs::write(cp_dir.join("corrupt"), b"bad-payload").unwrap();
        fs::write(cp_dir.join("corrupt.meta.json"), b"{broken").unwrap();

        let out_zip = dir.path().join("checkpoints-clean.zip");
        archive_data(&layout, &out_zip, true, false, false, 10_000)
            .await
            .unwrap();

        let file = fs::File::open(&out_zip).unwrap();
        let archive = zip::ZipArchive::new(file).unwrap();
        let mut archived_cp_paths: Vec<String> = archive
            .file_names()
            .map(|r| r.unwrap().into_owned())
            .filter(|name| name.starts_with("archives/checkpoints/"))
            .collect();
        archived_cp_paths.sort();

        assert_eq!(
            archived_cp_paths,
            vec![
                "archives/checkpoints/v1/scopes/a/live".to_owned(),
                "archives/checkpoints/v1/scopes/a/live.meta.json".to_owned(),
            ],
            "archive --include-checkpoints must include only committed non-retired live checkpoints"
        );
    }

    #[tokio::test]
    async fn restore_rejects_corrupt_sqlite_pages_and_leaves_target_clean() {
        let root = tempfile::tempdir().unwrap();
        let bad_zip = root.path().join("corrupt-db-valid-digest.zip");
        let corrupt_db_bytes = b"not-a-valid-sqlite-database-file-bytes";
        {
            let file = fs::File::create(&bad_zip).unwrap();
            let mut zip = zip::ZipWriter::new(file);
            let opts = SimpleFileOptions::default();
            let manifest = ArchiveManifest {
                schema: ARCHIVE_SCHEMA_VERSION,
                layout_version: 2,
                created_at_unix_ms: 1,
                includes_seal_key: false,
                includes_checkpoints: false,
                files: vec![ArchiveFileEntry {
                    path: "state/control.db".into(),
                    blake3: awaken_resource_contract::content_id(corrupt_db_bytes),
                    size_bytes: corrupt_db_bytes.len() as u64,
                }],
            };
            zip.start_file(ARCHIVE_MANIFEST_FILE, opts).unwrap();
            zip.write_all(&serde_json::to_vec(&manifest).unwrap())
                .unwrap();
            zip.start_file("state/control.db", opts).unwrap();
            zip.write_all(corrupt_db_bytes).unwrap();
            zip.finish().unwrap();
        }
        let target_dir = root.path().join("restored-clean");
        let err = restore_data(&bad_zip, &target_dir)
            .await
            .expect_err("restore must reject archive containing corrupt SQLite pages");
        assert!(
            err.contains("integrity_check")
                || err.contains("sqlite")
                || err.contains("not a database"),
            "unexpected restore error: {err}"
        );
        assert!(
            !target_dir.exists(),
            "failed restore must not leave half-written target_dir behind"
        );
    }

    #[tokio::test]
    async fn archive_manifest_writes_blake3_field_and_restores_legacy_sha256_alias() {
        let root = tempfile::tempdir().unwrap();
        let data_dir = root.path().join("src");
        let layout = LocalDataLayout::new(&data_dir, LayoutVersion::V2Structured);
        layout.ensure_directories().unwrap();
        layout.write_manifest().unwrap();
        fs::write(layout.workspace_id_file(), "ws_blake3_test").unwrap();

        let archive_path = root.path().join("modern.zip");
        archive_data(&layout, &archive_path, false, false, false, 10_000)
            .await
            .unwrap();

        // Modern archive manifest must expose honest `blake3` field (not misleading `sha256`).
        let mut zip = zip::ZipArchive::new(fs::File::open(&archive_path).unwrap()).unwrap();
        let mut raw_manifest = String::new();
        zip.by_name(ARCHIVE_MANIFEST_FILE)
            .unwrap()
            .read_to_string(&mut raw_manifest)
            .unwrap();
        assert!(
            raw_manifest.contains("\"blake3\""),
            "manifest must serialize blake3 field: {raw_manifest}"
        );
        assert!(
            !raw_manifest.contains("\"sha256\""),
            "manifest must not emit misleading sha256 key: {raw_manifest}"
        );

        // Legacy archive manifest using `"sha256"` key must still restore cleanly.
        let legacy_zip = root.path().join("legacy.zip");
        let ws_bytes = b"ws_legacy_alias";
        {
            let file = fs::File::create(&legacy_zip).unwrap();
            let mut zw = zip::ZipWriter::new(file);
            let opts = SimpleFileOptions::default();
            let legacy_manifest = serde_json::json!({
                "schema": ARCHIVE_SCHEMA_VERSION,
                "layout_version": 2,
                "created_at_unix_ms": 1,
                "includes_seal_key": false,
                "includes_checkpoints": false,
                "files": [{
                    "path": "identity/platform-workspace-id",
                    "sha256": awaken_resource_contract::content_id(ws_bytes),
                    "size_bytes": ws_bytes.len(),
                }],
            });
            zw.start_file(ARCHIVE_MANIFEST_FILE, opts).unwrap();
            zw.write_all(&serde_json::to_vec(&legacy_manifest).unwrap())
                .unwrap();
            zw.start_file("identity/platform-workspace-id", opts)
                .unwrap();
            zw.write_all(ws_bytes).unwrap();
            zw.finish().unwrap();
        }
        let restored = root.path().join("restored-legacy");
        restore_data(&legacy_zip, &restored).await.unwrap();
        assert_eq!(
            fs::read_to_string(restored.join("identity/platform-workspace-id")).unwrap(),
            "ws_legacy_alias"
        );
    }

    #[tokio::test]
    async fn compact_sqlite_database_reclaims_freelist_and_enables_incremental_vacuum() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("aged-bloat.db");
        let pool = EmbeddedSqlite::file(&db_path).open().await.unwrap();
        // Force legacy auto_vacuum = NONE (0) via VACUUM so we test the legacy upgrade path.
        sqlx::query("PRAGMA auto_vacuum = NONE")
            .execute(&pool)
            .await
            .unwrap();
        sqlx::query("VACUUM").execute(&pool).await.unwrap();
        sqlx::query("CREATE TABLE bloat (id INTEGER PRIMARY KEY, body TEXT NOT NULL)")
            .execute(&pool)
            .await
            .unwrap();
        let payload = "x".repeat(4096);
        for i in 0..400i64 {
            sqlx::query("INSERT INTO bloat (id, body) VALUES (?1, ?2)")
                .bind(i)
                .bind(&payload)
                .execute(&pool)
                .await
                .unwrap();
        }
        sqlx::query("DELETE FROM bloat WHERE id >= 10")
            .execute(&pool)
            .await
            .unwrap();
        sqlx::query("PRAGMA wal_checkpoint(TRUNCATE)")
            .execute(&pool)
            .await
            .unwrap();
        pool.close().await;
        EmbeddedSqlite::file(&db_path).settled().await;

        let size_before = fs::metadata(&db_path).unwrap().len();
        let (free_before, free_after) = compact_sqlite_database(&db_path).await.unwrap();
        EmbeddedSqlite::file(&db_path).settled().await;
        let size_after = fs::metadata(&db_path).unwrap().len();

        assert!(
            free_before > 256,
            "expected > 256 freelist pages before compact, got {free_before}"
        );
        assert_eq!(free_after, 0, "all freelist pages must be reclaimed");
        assert!(
            size_after * 2 < size_before,
            "physical DB size must shrink >50% (before={size_before}, after={size_after})"
        );

        let verify = EmbeddedSqlite::file(&db_path).open().await.unwrap();
        let mode: i64 = sqlx::query_scalar("PRAGMA auto_vacuum")
            .fetch_one(&verify)
            .await
            .unwrap();
        let remaining: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM bloat")
            .fetch_one(&verify)
            .await
            .unwrap();
        assert_eq!(mode, 2, "must now be in INCREMENTAL auto_vacuum mode");
        assert_eq!(remaining, 10, "surviving rows must remain 100% intact");
        verify.close().await;
    }
}
