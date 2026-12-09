// @formal surface requirement=runtime.executable_snapshots.immutable_snapshot
// @formal reason: Local filesystem implementation of the canonical SandboxCheckpointStore port
// @formal reason: (ADR-0109 D3); shares the exact v1/scopes checkpoint key format and fail-closed
// @formal reason: digest/retirement semantics with S3CheckpointStore.
//! Local filesystem [`SandboxCheckpointStore`] for single-host All-in-One
//! deployments (`<data_dir>/archives/checkpoints`).

use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use awaken_provisioning_contract::{
    CheckpointObjectMetadata, SandboxCheckpointStore, SandboxError, StoredCheckpointObject,
};
use awaken_resource_contract::content_id;
use serde::{Deserialize, Serialize};

static TEMP_SEQ: AtomicU64 = AtomicU64::new(0);

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct CheckpointSidecar {
    schema: u32,
    digest: String,
    metadata_digest: String,
    size_bytes: u64,
    created_at_unix_ms: u64,
    expires_at_unix_ms: u64,
    retired: bool,
}

/// Content-verified, crash-atomic local filesystem checkpoint store.
#[derive(Debug, Clone)]
pub struct FsCheckpointStore {
    root: PathBuf,
}

impl FsCheckpointStore {
    /// Open or create a local checkpoint store rooted at `root`.
    pub fn open(root: impl Into<PathBuf>) -> Result<Self, String> {
        let root = root.into();
        if root.as_os_str().is_empty() {
            return Err("sandbox_checkpoint_local_dir must not be empty".into());
        }
        std::fs::create_dir_all(&root).map_err(|error| {
            format!(
                "create local Sandbox checkpoint root {}: {error}",
                root.display()
            )
        })?;
        Ok(Self { root })
    }

    #[must_use]
    pub fn root(&self) -> &Path {
        &self.root
    }

    /// Reclaim any crashed `.tmp.*` staging files left beneath `self.root`
    /// without touching committed checkpoint objects or `.meta.json` sidecars
    /// (ADR-0109 FM8).
    pub fn sweep_stale_temps(&self) -> usize {
        fn walk(dir: &Path, removed: &mut usize) {
            let Ok(entries) = std::fs::read_dir(dir) else {
                return;
            };
            for entry in entries.flatten() {
                let path = entry.path();
                if path.is_dir() {
                    walk(&path, removed);
                } else if path
                    .file_name()
                    .and_then(|n| n.to_str())
                    .is_some_and(|n| n.contains(".tmp."))
                    && std::fs::remove_file(&path).is_ok()
                {
                    *removed += 1;
                }
            }
        }
        let mut removed = 0usize;
        walk(&self.root, &mut removed);
        removed
    }

    /// Enumerate all non-retired checkpoint IDs stored under `self.root` in
    /// deterministic ascending order for portable cross-backend inspection.
    pub fn list_live_ids(&self) -> Result<Vec<String>, SandboxError> {
        fn walk(root: &Path, dir: &Path, ids: &mut Vec<String>) -> Result<(), SandboxError> {
            let entries = match std::fs::read_dir(dir) {
                Ok(entries) => entries,
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
                Err(error) => return Err(SandboxError::backend("list local checkpoints", error)),
            };
            for entry in entries.flatten() {
                let path = entry.path();
                if path.is_dir() {
                    walk(root, &path, ids)?;
                } else if path
                    .file_name()
                    .and_then(|n| n.to_str())
                    .is_some_and(|n| n.ends_with(".meta.json"))
                {
                    let Some(meta) = read_sidecar(&path)? else {
                        continue;
                    };
                    if meta.retired {
                        continue;
                    }
                    let rel = path.strip_prefix(root).map_err(|error| {
                        SandboxError::backend("relativize checkpoint path", error)
                    })?;
                    let rel_str = rel.to_string_lossy().replace('\\', "/");
                    if let Some(id) = rel_str.strip_suffix(".meta.json") {
                        ids.push(id.to_owned());
                    }
                }
            }
            Ok(())
        }
        let mut ids = Vec::new();
        walk(&self.root, &self.root, &mut ids)?;
        ids.sort();
        Ok(ids)
    }

    fn resolve_paths(&self, id: &str) -> Result<(PathBuf, PathBuf), SandboxError> {
        let parts = id.split('/').collect::<Vec<_>>();
        match parts.as_slice() {
            [
                "v1",
                "scopes",
                scope,
                "sessions",
                session,
                "sandboxes",
                generation,
                "checkpoints",
                effect,
            ] if [scope, session, generation, effect]
                .into_iter()
                .all(|value| is_digest_id(value)) =>
            {
                let dir = self
                    .root
                    .join("v1")
                    .join("scopes")
                    .join(scope)
                    .join("sessions")
                    .join(session)
                    .join("sandboxes")
                    .join(generation)
                    .join("checkpoints");
                let data_path = dir.join(effect);
                let meta_path = dir.join(format!("{effect}.meta.json"));
                Ok((data_path, meta_path))
            }
            _ => Err(SandboxError::invalid(
                "invalid Sandbox checkpoint object id",
            )),
        }
    }
}

fn is_digest_id(value: &str) -> bool {
    value.len() == 64
        && value
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

fn checkpoint_id(metadata: &CheckpointObjectMetadata) -> Result<String, SandboxError> {
    let [scope, session, generation, effect] = [
        &metadata.workspace_id,
        &metadata.session_id,
        &metadata.generation_id,
        &metadata.suspend_effect_id,
    ];
    if [scope, session, generation, effect]
        .into_iter()
        .any(|id| id.trim().is_empty())
        || metadata.created_at_unix_ms >= metadata.expires_at_unix_ms
    {
        return Err(SandboxError::invalid(
            "incomplete Sandbox checkpoint metadata",
        ));
    }
    Ok(format!(
        "v1/scopes/{}/sessions/{}/sandboxes/{}/checkpoints/{}",
        content_id(scope.as_bytes()),
        content_id(session.as_bytes()),
        content_id(generation.as_bytes()),
        content_id(effect.as_bytes()),
    ))
}

fn metadata_digest(metadata: &CheckpointObjectMetadata) -> String {
    content_id(
        format!(
            "{}:{}",
            metadata.created_at_unix_ms, metadata.expires_at_unix_ms
        )
        .as_bytes(),
    )
}

fn atomic_write(path: &Path, bytes: &[u8]) -> Result<(), SandboxError> {
    let parent = path
        .parent()
        .ok_or_else(|| SandboxError::invalid("checkpoint path missing parent"))?;
    std::fs::create_dir_all(parent)
        .map_err(|error| SandboxError::backend("create checkpoint directory", error))?;
    let seq = TEMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let file_name = path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("object");
    let temp = parent.join(format!(".{file_name}.{}.{seq}.tmp", std::process::id()));
    let write_result = (|| -> std::io::Result<()> {
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&temp)?;
        file.write_all(bytes)?;
        file.sync_all()?;
        Ok(())
    })();
    if let Err(error) = write_result {
        let _ = std::fs::remove_file(&temp);
        return Err(SandboxError::backend("write checkpoint temp file", error));
    }
    if let Err(error) = std::fs::rename(&temp, path) {
        let _ = std::fs::remove_file(&temp);
        return Err(SandboxError::backend("commit checkpoint file", error));
    }
    Ok(())
}

fn read_sidecar(meta_path: &Path) -> Result<Option<CheckpointSidecar>, SandboxError> {
    match std::fs::read(meta_path) {
        Ok(bytes) => serde_json::from_slice::<CheckpointSidecar>(&bytes)
            .map(Some)
            .map_err(|error| SandboxError::backend("decode checkpoint metadata", error)),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(SandboxError::backend("read checkpoint metadata", error)),
    }
}

#[async_trait::async_trait]
impl SandboxCheckpointStore for FsCheckpointStore {
    async fn put(
        &self,
        metadata: &CheckpointObjectMetadata,
        bytes: Vec<u8>,
    ) -> Result<StoredCheckpointObject, SandboxError> {
        let id = checkpoint_id(metadata)?;
        let (data_path, meta_path) = self.resolve_paths(&id)?;
        let digest = content_id(&bytes);
        let size_bytes = bytes.len() as u64;
        let meta_digest = metadata_digest(metadata);
        let sidecar = CheckpointSidecar {
            schema: 1,
            digest: digest.clone(),
            metadata_digest: meta_digest.clone(),
            size_bytes,
            created_at_unix_ms: metadata.created_at_unix_ms,
            expires_at_unix_ms: metadata.expires_at_unix_ms,
            retired: false,
        };
        tokio::task::spawn_blocking(move || {
            if let Some(existing) = read_sidecar(&meta_path)? {
                if !existing.retired
                    && existing.digest == sidecar.digest
                    && existing.metadata_digest == sidecar.metadata_digest
                    && existing.size_bytes == sidecar.size_bytes
                    && data_path.is_file()
                {
                    return Ok(StoredCheckpointObject {
                        id,
                        digest,
                        size_bytes,
                    });
                }
                return Err(SandboxError::conflict(
                    "Sandbox checkpoint object already exists with different bytes, metadata, or retired state",
                ));
            }
            atomic_write(&data_path, &bytes)?;
            let encoded = serde_json::to_vec(&sidecar)
                .map_err(|error| SandboxError::backend("encode checkpoint metadata", error))?;
            atomic_write(&meta_path, &encoded)?;
            Ok(StoredCheckpointObject {
                id,
                digest,
                size_bytes,
            })
        })
        .await
        .map_err(|error| SandboxError::backend("checkpoint put task", error))?
    }

    async fn get(&self, id: &str) -> Result<Vec<u8>, SandboxError> {
        let (data_path, meta_path) = self.resolve_paths(id)?;
        tokio::task::spawn_blocking(move || {
            let Some(meta) = read_sidecar(&meta_path)? else {
                return Err(SandboxError::not_found(
                    "Sandbox checkpoint object not found",
                ));
            };
            if meta.retired {
                return Err(SandboxError::not_found(
                    "Sandbox checkpoint object was retired",
                ));
            }
            let bytes = match std::fs::read(&data_path) {
                Ok(bytes) => bytes,
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                    return Err(SandboxError::not_found(
                        "Sandbox checkpoint payload not found",
                    ));
                }
                Err(error) => return Err(SandboxError::backend("read Sandbox checkpoint", error)),
            };
            if content_id(&bytes) != meta.digest || bytes.len() as u64 != meta.size_bytes {
                return Err(SandboxError::backend(
                    "verify Sandbox checkpoint digest",
                    std::io::Error::new(
                        std::io::ErrorKind::InvalidData,
                        "stored Sandbox checkpoint bytes failed SHA-256 verification",
                    ),
                ));
            }
            Ok(bytes)
        })
        .await
        .map_err(|error| SandboxError::backend("checkpoint get task", error))?
    }

    async fn delete(&self, id: &str) -> Result<(), SandboxError> {
        let (data_path, meta_path) = self.resolve_paths(id)?;
        tokio::task::spawn_blocking(move || {
            let retired = match read_sidecar(&meta_path)? {
                Some(mut existing) => {
                    existing.retired = true;
                    existing
                }
                None => CheckpointSidecar {
                    schema: 1,
                    digest: String::new(),
                    metadata_digest: String::new(),
                    size_bytes: 0,
                    created_at_unix_ms: 0,
                    expires_at_unix_ms: 0,
                    retired: true,
                },
            };
            let encoded = serde_json::to_vec(&retired).map_err(|error| {
                SandboxError::backend("encode retired checkpoint metadata", error)
            })?;
            atomic_write(&meta_path, &encoded)?;
            match std::fs::remove_file(&data_path) {
                Ok(()) => Ok(()),
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
                Err(error) => Err(SandboxError::backend("remove checkpoint payload", error)),
            }
        })
        .await
        .map_err(|error| SandboxError::backend("checkpoint delete task", error))?
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_metadata() -> CheckpointObjectMetadata {
        CheckpointObjectMetadata {
            workspace_id: "ws_local".into(),
            session_id: "sesn_1".into(),
            generation_id: "gen_1".into(),
            suspend_effect_id: "eff_1".into(),
            created_at_unix_ms: 1_000,
            expires_at_unix_ms: 61_000,
        }
    }

    #[tokio::test]
    async fn local_fs_checkpoint_store_enforces_idempotency_conflict_integrity_and_retirement() {
        let dir = tempfile::tempdir().unwrap();
        let store = FsCheckpointStore::open(dir.path()).unwrap();
        let meta = sample_metadata();

        // P1: put creates content-addressed object under v1/scopes/.../checkpoints/...
        let first = store.put(&meta, b"tar-bytes-v1".to_vec()).await.unwrap();
        assert!(first.id.starts_with("v1/scopes/"));
        assert_eq!(first.size_bytes, 12);
        assert_eq!(store.get(&first.id).await.unwrap(), b"tar-bytes-v1");

        // P2: identical replay is idempotent.
        let replay = store.put(&meta, b"tar-bytes-v1".to_vec()).await.unwrap();
        assert_eq!(replay, first);

        // P3: conflicting bytes or metadata fail closed with Conflict.
        let conflict = store
            .put(&meta, b"different-bytes".to_vec())
            .await
            .unwrap_err();
        assert!(
            matches!(conflict, SandboxError::Conflict(_)),
            "{conflict:?}"
        );

        // P4: corrupted payload bytes on disk fail closed on get.
        let (data_path, _) = store.resolve_paths(&first.id).unwrap();
        std::fs::write(&data_path, b"corrupted!!").unwrap();
        assert!(store.get(&first.id).await.is_err());
        std::fs::write(&data_path, b"tar-bytes-v1").unwrap();
        assert_eq!(store.get(&first.id).await.unwrap(), b"tar-bytes-v1");

        // P5: delete retires idempotently and blocks subsequent reads and rewrites.
        store.delete(&first.id).await.unwrap();
        store.delete(&first.id).await.unwrap();
        assert!(matches!(
            store.get(&first.id).await.unwrap_err(),
            SandboxError::NotFound(_)
        ));
        assert!(matches!(
            store
                .put(&meta, b"tar-bytes-v1".to_vec())
                .await
                .unwrap_err(),
            SandboxError::Conflict(_)
        ));

        // P6: path traversal and malformed IDs fail closed.
        for bad in [
            "../escape",
            "v1/scopes/short/sessions/a/sandboxes/b/checkpoints/c",
        ] {
            assert!(matches!(
                store.get(bad).await.unwrap_err(),
                SandboxError::Invalid(_)
            ));
        }
    }

    #[tokio::test]
    async fn fm8_corrupt_sidecar_missing_payload_and_stale_tmp_are_handled_safely() {
        let dir = tempfile::tempdir().unwrap();
        let store = FsCheckpointStore::open(dir.path()).unwrap();
        let meta = sample_metadata();
        let stored = store.put(&meta, b"good-checkpoint".to_vec()).await.unwrap();
        assert_eq!(store.list_live_ids().unwrap(), vec![stored.id.clone()]);

        // Plant a simulated crash `.tmp.` leftover beside the object; sweep reclaims it
        // without touching the committed object or its sidecar.
        let (data_path, meta_path) = store.resolve_paths(&stored.id).unwrap();
        let stale_tmp = data_path.with_file_name("abandoned.tmp.99999.0");
        std::fs::write(&stale_tmp, b"partial-crash-write").unwrap();
        assert_eq!(store.sweep_stale_temps(), 1);
        assert!(!stale_tmp.exists());
        assert_eq!(store.get(&stored.id).await.unwrap(), b"good-checkpoint");

        // Missing payload with intact sidecar fails closed with NotFound.
        std::fs::remove_file(&data_path).unwrap();
        assert!(matches!(
            store.get(&stored.id).await.unwrap_err(),
            SandboxError::NotFound(_)
        ));
        std::fs::write(&data_path, b"good-checkpoint").unwrap();

        // Corrupt/truncated sidecar JSON fails closed on both get and list_live_ids.
        std::fs::write(&meta_path, b"{truncated-json").unwrap();
        assert!(matches!(
            store.get(&stored.id).await.unwrap_err(),
            SandboxError::Backend { .. }
        ));
        assert!(store.list_live_ids().is_err());
    }
}
