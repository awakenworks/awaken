// @formal entrypoint skill.pinned_version_survives_retirement
//! Durable Skill aggregate repository for the resources plane.
//!
//! One repository owns definitions, immutable versions, and binary-safe bundles.
//! Runtime and HTTP adapters consume the same truth; there is no process-local
//! version registry beside it. Authorization stays outside this crate: operations
//! receive an already-trusted Workspace id and enforce only intrinsic ownership.

#[cfg(any(test, feature = "test-support"))]
use awaken_sync::LeafLock;
use std::collections::BTreeMap;
use std::fs::{File, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use async_trait::async_trait;
use serde::{Deserialize, Serialize};

#[cfg(feature = "postgres")]
mod postgres;
#[cfg(any(feature = "sqlite", feature = "postgres"))]
mod schema;
#[cfg(feature = "sqlite")]
mod sqlite;

#[cfg(feature = "postgres")]
pub use postgres::{PgSkillStore, PgStoreError};
#[cfg(any(feature = "sqlite", feature = "postgres"))]
pub use schema::{BUNDLE_ID, skill_store_bundle};
#[cfg(feature = "sqlite")]
pub use sqlite::{SqliteSkillStore, StoreError};

/// Reduce `name` to a safe single file stem: keep alphanumerics, `-`, `_`; map every
/// other run to a single `-`; never empty; bounded length. This is an API naming
/// helper, not repository identity normalization: stable ids are stored verbatim.
pub use awaken_resource_contract::{skill_catalog_id as catalog_id, skill_stem as sanitize_stem};

// The aggregate port + values live in the port-only contract crate.
pub use awaken_resource_contract::{
    SkillBundleFile, SkillDefinition, SkillId, SkillStore, SkillStoreError, SkillVersion,
    SkillVersionId, skill_bundle_sha256 as bundle_sha256,
};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct SkillAggregate {
    pub definition: SkillDefinition,
    pub versions: BTreeMap<u64, SkillVersion>,
    #[serde(default)]
    pub retired_versions: std::collections::BTreeSet<u64>,
    #[serde(default)]
    pub deleted: bool,
}

fn corrupt(detail: impl Into<String>) -> SkillStoreError {
    SkillStoreError::CorruptData {
        detail: format!("invalid persisted Skill aggregate: {}", detail.into()),
    }
}

/// One encoding boundary for all persisted Skill substrates. A serialization
/// failure precedes the write; it must not masquerade as an unknown commit.
pub(crate) fn encode_aggregate(aggregate: &SkillAggregate) -> Result<String, SkillStoreError> {
    serde_json::to_string(aggregate).map_err(|error| SkillStoreError::EncodingFailure {
        detail: error.to_string(),
    })
}

/// Decode one persisted aggregate and re-establish every invariant that a valid
/// write guarantees. Repository adapters call this at their read boundary so a
/// damaged row cannot be projected as a different Workspace/Skill or reach runtime
/// materialization as a silently changed immutable version.
pub(crate) fn decode_aggregate(
    data: &[u8],
    workspace_id: &str,
    skill_id: &str,
) -> Result<SkillAggregate, SkillStoreError> {
    let aggregate: SkillAggregate = serde_json::from_slice(data)
        .map_err(|error| corrupt(format!("malformed JSON: {error}")))?;
    if aggregate.definition.workspace_id.as_str() != workspace_id
        || aggregate.definition.id.as_str() != skill_id
    {
        return Err(corrupt("stored identity does not match its repository key"));
    }
    let Some((&last, _)) = aggregate.versions.last_key_value() else {
        return Err(corrupt("version history is empty"));
    };
    if aggregate.definition.last_version != last {
        return Err(corrupt("last_version does not match version history"));
    }
    if aggregate
        .retired_versions
        .iter()
        .any(|version| !aggregate.versions.contains_key(version))
    {
        return Err(corrupt("retired version is absent from version history"));
    }
    let latest = aggregate
        .versions
        .keys()
        .rev()
        .find(|version| !aggregate.retired_versions.contains(version))
        .copied()
        .ok_or_else(|| corrupt("no visible version remains"))?;
    if aggregate.definition.latest_version != latest {
        return Err(corrupt(
            "latest_version does not identify the newest visible version",
        ));
    }
    for (ordinal, version) in &aggregate.versions {
        if *ordinal == 0
            || version.version != *ordinal
            || version.skill_id.as_str() != skill_id
            || version.files.is_empty()
            || version.skill_md().is_none()
            || version.bundle_sha256 != bundle_sha256(&version.files)
        {
            return Err(corrupt(format!(
                "version {ordinal} is inconsistent or its bundle hash changed"
            )));
        }
    }
    Ok(aggregate)
}

pub(crate) fn append_to(
    aggregate: &mut SkillAggregate,
    version: SkillVersion,
) -> Result<(), SkillStoreError> {
    if aggregate.deleted {
        return Err(SkillStoreError::NotFound(
            aggregate.definition.id.to_string(),
        ));
    }
    let next = aggregate.definition.checked_next_version();
    // Keep structural admission ahead of the exhausted-ordinal conflict. At
    // MAX only a candidate at that exact high-water mark can be shape-valid;
    // identity, ordinal and bundle defects keep their original classification.
    let expected = next
        .as_ref()
        .copied()
        .unwrap_or(aggregate.definition.last_version);
    if version.skill_id != aggregate.definition.id
        || version.version != expected
        || version.bundle_sha256 != bundle_sha256(&version.files)
        || version.skill_md().is_none()
    {
        return Err(SkillStoreError::InvalidVersion {
            detail: "Skill version must be the next valid immutable bundle".into(),
        });
    }
    next?;
    if aggregate.versions.contains_key(&version.version) {
        return Err(SkillStoreError::VersionConflict(
            version.version.to_string(),
        ));
    }
    aggregate.definition.latest_version = version.version;
    aggregate.definition.last_version = version.version;
    aggregate
        .definition
        .timestamps
        .touch(version.created_unix_nanos);
    aggregate.versions.insert(version.version, version);
    Ok(())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SkillVersionRetirementDecision {
    Unchanged,
    RejectOnlyVisible,
    RetireVisibility,
}

const fn skill_version_retirement_decision(
    deleted: bool,
    version_present: bool,
    already_retired: bool,
    visible_versions: usize,
) -> SkillVersionRetirementDecision {
    if deleted || !version_present || already_retired {
        SkillVersionRetirementDecision::Unchanged
    } else if visible_versions <= 1 {
        SkillVersionRetirementDecision::RejectOnlyVisible
    } else {
        SkillVersionRetirementDecision::RetireVisibility
    }
}

/// Apply the sole Skill-version retirement transition. `versions` is shared for
/// the complete transition: Rust's borrow checker prevents this owner from
/// changing or removing immutable history while it changes only visibility.
pub(crate) fn remove_version_from(
    definition: &mut SkillDefinition,
    versions: &BTreeMap<u64, SkillVersion>,
    retired_versions: &mut std::collections::BTreeSet<u64>,
    deleted: bool,
    version: u64,
) -> Result<bool, SkillStoreError> {
    let visible_versions = versions
        .keys()
        .filter(|candidate| !retired_versions.contains(candidate))
        .count();
    match skill_version_retirement_decision(
        deleted,
        versions.contains_key(&version),
        retired_versions.contains(&version),
        visible_versions,
    ) {
        SkillVersionRetirementDecision::Unchanged => return Ok(false),
        SkillVersionRetirementDecision::RejectOnlyVisible => {
            return Err(SkillStoreError::LifecycleConflict {
                detail: "the only Skill version cannot be deleted; delete the Skill instead".into(),
            });
        }
        SkillVersionRetirementDecision::RetireVisibility => {}
    }

    retired_versions.insert(version);
    if definition.latest_version == version {
        definition.latest_version = *versions
            .keys()
            .rev()
            .find(|candidate| !retired_versions.contains(candidate))
            .expect("at least one visible version remains");
    }
    Ok(true)
}

#[cfg(kani)]
/// @obligation skill.pinned_version_survives_retirement
/// @proof-input-debt free_symbol skill_version_retirement_decision already_retired
/// @proof-input-debt free_symbol skill_version_retirement_decision version_present
#[kani::proof]
fn skill_version_retirement_is_visibility_only_and_total() {
    // Causes: C1 aggregate deleted; C2 target is stored; C3 target already
    // retired; C4 visible count is zero/one/many. Effects: E1 unchanged, E2
    // reject, E3 retire visibility. C1/!C2/C3 -> E1; !C1+C2+!C3+C4<=1 ->
    // E2; !C1+C2+!C3+C4>1 -> E3. No assumption or bounded collection model is
    // used; the production transition's shared history borrow supplies the
    // separate no-byte-removal guarantee.
    let deleted: bool = kani::any();
    let version_present: bool = kani::any();
    let already_retired: bool = kani::any();
    let visible_versions: usize = kani::any();
    let expected = if deleted || !version_present || already_retired {
        SkillVersionRetirementDecision::Unchanged
    } else if visible_versions <= 1 {
        SkillVersionRetirementDecision::RejectOnlyVisible
    } else {
        SkillVersionRetirementDecision::RetireVisibility
    };
    assert_eq!(
        skill_version_retirement_decision(
            deleted,
            version_present,
            already_retired,
            visible_versions,
        ),
        expected
    );
}

/// In-memory [`SkillStore`] for tests and scenario fixtures.
#[cfg(any(test, feature = "test-support"))]
#[derive(Default)]
pub struct InMemorySkillStore {
    // workspace_id → (id → complete aggregate)
    inner: LeafLock<BTreeMap<String, BTreeMap<SkillId, SkillAggregate>>>,
}

#[cfg(any(test, feature = "test-support"))]
impl InMemorySkillStore {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }
}

#[async_trait]
#[cfg(any(test, feature = "test-support"))]
impl SkillStore for InMemorySkillStore {
    async fn workspace_ids(&self) -> Result<Vec<String>, SkillStoreError> {
        Ok(self
            .inner
            .lock()
            .iter()
            .filter(|(_, skills)| skills.values().any(|skill| !skill.deleted))
            .map(|(workspace_id, _)| workspace_id.clone())
            .collect())
    }

    async fn create(
        &self,
        definition: SkillDefinition,
        initial_version: SkillVersion,
    ) -> Result<(), SkillStoreError> {
        definition.validate_initial_version(&initial_version)?;
        let mut inner = self.inner.lock();
        let workspace = inner.entry(definition.workspace_id.clone()).or_default();
        if workspace.contains_key(&definition.id) {
            return Err(SkillStoreError::AlreadyExists(definition.id.to_string()));
        }
        workspace.insert(
            definition.id.clone(),
            SkillAggregate {
                definition,
                versions: BTreeMap::from([(initial_version.version, initial_version)]),
                retired_versions: Default::default(),
                deleted: false,
            },
        );
        Ok(())
    }

    async fn append_version(
        &self,
        workspace_id: &str,
        skill_id: &str,
        version: SkillVersion,
    ) -> Result<(), SkillStoreError> {
        let mut inner = self.inner.lock();
        let aggregate = inner
            .get_mut(workspace_id)
            .and_then(|workspace| workspace.get_mut(&SkillId::from(skill_id)))
            .ok_or_else(|| SkillStoreError::NotFound(skill_id.into()))?;
        append_to(aggregate, version)
    }

    async fn definition(
        &self,
        workspace_id: &str,
        skill_id: &str,
    ) -> Result<Option<SkillDefinition>, SkillStoreError> {
        Ok(self
            .inner
            .lock()
            .get(workspace_id)
            .and_then(|ws| ws.get(&SkillId::from(skill_id)))
            .filter(|aggregate| !aggregate.deleted)
            .map(|aggregate| aggregate.definition.clone()))
    }

    async fn list_definitions(
        &self,
        workspace_id: &str,
    ) -> Result<Vec<SkillDefinition>, SkillStoreError> {
        Ok(self
            .inner
            .lock()
            .get(workspace_id)
            .map(|ws| {
                ws.values()
                    .filter(|aggregate| !aggregate.deleted)
                    .map(|aggregate| aggregate.definition.clone())
                    .collect()
            })
            .unwrap_or_default())
    }

    async fn list_active_skill_ids(
        &self,
        workspace_id: &str,
    ) -> Result<Vec<String>, SkillStoreError> {
        Ok(self
            .inner
            .lock()
            .get(workspace_id)
            .map(|ws| {
                ws.values()
                    .filter(|aggregate| !aggregate.deleted)
                    .map(|aggregate| aggregate.definition.id.to_string())
                    .collect()
            })
            .unwrap_or_default())
    }

    async fn snapshot_latest_versions(
        &self,
        workspace_id: &str,
    ) -> Result<Vec<SkillVersion>, SkillStoreError> {
        Ok(self
            .inner
            .lock()
            .get(workspace_id)
            .map(|workspace| {
                workspace
                    .values()
                    .filter(|aggregate| !aggregate.deleted)
                    .map(|aggregate| {
                        aggregate
                            .versions
                            .get(&aggregate.definition.latest_version)
                            .cloned()
                            .expect("validated Skill aggregate has its latest version")
                    })
                    .collect()
            })
            .unwrap_or_default())
    }

    async fn version(
        &self,
        workspace_id: &str,
        skill_id: &str,
        version: u64,
    ) -> Result<Option<SkillVersion>, SkillStoreError> {
        Ok(self
            .inner
            .lock()
            .get(workspace_id)
            .and_then(|ws| ws.get(&SkillId::from(skill_id)))
            .and_then(|aggregate| aggregate.versions.get(&version).cloned()))
    }

    async fn list_versions(
        &self,
        workspace_id: &str,
        skill_id: &str,
    ) -> Result<Vec<SkillVersion>, SkillStoreError> {
        Ok(self
            .inner
            .lock()
            .get(workspace_id)
            .and_then(|ws| ws.get(&SkillId::from(skill_id)))
            .filter(|aggregate| !aggregate.deleted)
            .map(|aggregate| {
                aggregate
                    .versions
                    .iter()
                    .filter(|(version, _)| !aggregate.retired_versions.contains(version))
                    .map(|(_, version)| version.clone())
                    .collect()
            })
            .unwrap_or_default())
    }

    async fn delete_version(
        &self,
        workspace_id: &str,
        skill_id: &str,
        version: u64,
    ) -> Result<bool, SkillStoreError> {
        let mut inner = self.inner.lock();
        let Some(aggregate) = inner
            .get_mut(workspace_id)
            .and_then(|workspace| workspace.get_mut(&SkillId::from(skill_id)))
        else {
            return Ok(false);
        };
        remove_version_from(
            &mut aggregate.definition,
            &aggregate.versions,
            &mut aggregate.retired_versions,
            aggregate.deleted,
            version,
        )
    }

    async fn delete_skill(
        &self,
        workspace_id: &str,
        skill_id: &str,
    ) -> Result<bool, SkillStoreError> {
        let mut inner = self.inner.lock();
        let Some(aggregate) = inner
            .get_mut(workspace_id)
            .and_then(|workspace| workspace.get_mut(&SkillId::from(skill_id)))
        else {
            return Ok(false);
        };
        if aggregate.deleted {
            return Ok(false);
        }
        aggregate.deleted = true;
        Ok(true)
    }

    async fn purge_skill(
        &self,
        workspace_id: &str,
        skill_id: &str,
    ) -> Result<u64, SkillStoreError> {
        let mut inner = self.inner.lock();
        let Some(workspace) = inner.get_mut(workspace_id) else {
            return Ok(0);
        };
        let skill_id = SkillId::from(skill_id);
        let Some(aggregate) = workspace.get(&skill_id) else {
            return Ok(0);
        };
        if !aggregate.deleted {
            return Err(SkillStoreError::LifecycleConflict {
                detail: "an active Skill cannot be physically reclaimed".into(),
            });
        }
        let versions = aggregate.versions.len() as u64;
        workspace.remove(&skill_id);
        Ok(versions)
    }
}

/// Filesystem repository: one JSON aggregate per Skill. Identity components are
/// encoded byte-for-byte as hex, avoiding traversal *and* lossy sanitization
/// collisions between Workspaces or Skill ids.
pub struct FsSkillStore {
    root: PathBuf,
}

static FS_SKILL_TEMP_SEQUENCE: AtomicU64 = AtomicU64::new(0);

impl FsSkillStore {
    /// Open (creating if absent) the catalog rooted at `root`.
    pub fn open(root: impl Into<PathBuf>) -> std::io::Result<Self> {
        let root = root.into();
        std::fs::create_dir_all(&root)?;
        OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(root.join(".awaken-skill.lock"))?
            .sync_all()?;
        awaken_fs_durability::sync_directory(&root)?;
        let store = Self { root };
        Ok(store)
    }

    /// The catalog's root directory.
    #[must_use]
    pub fn root(&self) -> &Path {
        &self.root
    }

    fn encoded(value: &str) -> String {
        value
            .as_bytes()
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect()
    }

    fn decoded(value: &str) -> Result<String, SkillStoreError> {
        if !value.len().is_multiple_of(2) {
            return Err(corrupt("malformed encoded Workspace identity"));
        }
        let bytes = (0..value.len())
            .step_by(2)
            .map(|offset| {
                u8::from_str_radix(&value[offset..offset + 2], 16)
                    .map_err(|_| corrupt("malformed encoded Workspace identity"))
            })
            .collect::<Result<Vec<_>, _>>()?;
        String::from_utf8(bytes).map_err(|_| corrupt("Workspace identity is not UTF-8"))
    }

    fn ws_dir(&self, workspace_id: &str) -> PathBuf {
        self.root.join(Self::encoded(workspace_id))
    }

    fn aggregate_path(&self, workspace_id: &str, skill_id: &str) -> PathBuf {
        self.ws_dir(workspace_id)
            .join(format!("{}.json", Self::encoded(skill_id)))
    }

    fn shared_lock(&self) -> Result<File, SkillStoreError> {
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .open(self.root.join(".awaken-skill.lock"))
            .map_err(SkillStoreError::from)?;
        file.lock_shared().map_err(SkillStoreError::from)?;
        Ok(file)
    }

    fn exclusive_lock(&self) -> Result<File, SkillStoreError> {
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .open(self.root.join(".awaken-skill.lock"))
            .map_err(SkillStoreError::from)?;
        file.lock().map_err(SkillStoreError::from)?;
        Ok(file)
    }

    fn read_aggregate(
        &self,
        workspace: &str,
        id: &str,
    ) -> Result<Option<SkillAggregate>, SkillStoreError> {
        match std::fs::read(self.aggregate_path(workspace, id)) {
            Ok(bytes) => decode_aggregate(&bytes, workspace, id).map(Some),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(SkillStoreError::from(error)),
        }
    }

    fn write_aggregate(&self, aggregate: &SkillAggregate) -> Result<(), SkillStoreError> {
        let dir = self.ws_dir(aggregate.definition.workspace_id.as_str());
        std::fs::create_dir_all(&dir).map_err(SkillStoreError::from)?;
        sync_skill_directory(&self.root)?;
        let path = self.aggregate_path(
            aggregate.definition.workspace_id.as_str(),
            aggregate.definition.id.as_str(),
        );
        let temp = path.with_extension(format!(
            "json.tmp-{}-{}",
            std::process::id(),
            FS_SKILL_TEMP_SEQUENCE.fetch_add(1, Ordering::Relaxed)
        ));
        let bytes = encode_aggregate(aggregate)?;
        let publish = (|| -> std::io::Result<()> {
            let mut file = OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&temp)?;
            file.write_all(bytes.as_bytes())?;
            file.sync_all()?;
            std::fs::rename(&temp, &path)?;
            awaken_fs_durability::sync_directory(&dir)
        })();
        if let Err(error) = publish {
            let _ = std::fs::remove_file(&temp);
            return Err(SkillStoreError::from(error));
        }
        Ok(())
    }

    fn visible_aggregates(
        &self,
        workspace_id: &str,
    ) -> Result<Vec<SkillAggregate>, SkillStoreError> {
        let dir = self.ws_dir(workspace_id);
        let read_dir = match std::fs::read_dir(&dir) {
            Ok(entries) => entries,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(error) => return Err(SkillStoreError::from(error)),
        };
        let mut out = Vec::new();
        for entry in read_dir {
            let path = entry.map_err(SkillStoreError::from)?.path();
            if path
                .extension()
                .is_some_and(|extension| extension == "json")
            {
                let bytes = std::fs::read(&path).map_err(SkillStoreError::from)?;
                let aggregate: SkillAggregate = serde_json::from_slice(&bytes)
                    .map_err(|error| corrupt(format!("malformed JSON: {error}")))?;
                let aggregate =
                    decode_aggregate(&bytes, workspace_id, aggregate.definition.id.as_str())?;
                if path != self.aggregate_path(workspace_id, aggregate.definition.id.as_str()) {
                    return Err(corrupt("stored identity does not match its filesystem key"));
                }
                if aggregate.definition.workspace_id.as_str() == workspace_id && !aggregate.deleted
                {
                    out.push(aggregate);
                }
            }
        }
        out.sort_by(|a, b| a.definition.id.cmp(&b.definition.id));
        Ok(out)
    }
}

#[async_trait]
impl SkillStore for FsSkillStore {
    async fn workspace_ids(&self) -> Result<Vec<String>, SkillStoreError> {
        let _guard = self.shared_lock()?;
        let mut workspaces = Vec::new();
        for entry in std::fs::read_dir(&self.root).map_err(SkillStoreError::from)? {
            let entry = entry.map_err(SkillStoreError::from)?;
            if entry.file_type().map_err(SkillStoreError::from)?.is_dir() {
                let encoded = entry
                    .file_name()
                    .into_string()
                    .map_err(|_| corrupt("encoded Workspace directory name is not valid UTF-8"))?;
                workspaces.push(Self::decoded(&encoded)?);
            }
        }
        workspaces.sort();
        workspaces.dedup();
        Ok(workspaces)
    }

    async fn create(
        &self,
        definition: SkillDefinition,
        initial_version: SkillVersion,
    ) -> Result<(), SkillStoreError> {
        definition.validate_initial_version(&initial_version)?;
        let _guard = self.exclusive_lock()?;
        if self
            .read_aggregate(definition.workspace_id.as_str(), definition.id.as_str())?
            .is_some()
        {
            return Err(SkillStoreError::AlreadyExists(definition.id.to_string()));
        }
        self.write_aggregate(&SkillAggregate {
            definition,
            versions: BTreeMap::from([(initial_version.version, initial_version)]),
            retired_versions: Default::default(),
            deleted: false,
        })
    }

    async fn append_version(
        &self,
        workspace_id: &str,
        skill_id: &str,
        version: SkillVersion,
    ) -> Result<(), SkillStoreError> {
        let _guard = self.exclusive_lock()?;
        let mut aggregate = self
            .read_aggregate(workspace_id, skill_id)?
            .ok_or_else(|| SkillStoreError::NotFound(skill_id.into()))?;
        append_to(&mut aggregate, version)?;
        self.write_aggregate(&aggregate)
    }

    async fn definition(
        &self,
        workspace_id: &str,
        skill_id: &str,
    ) -> Result<Option<SkillDefinition>, SkillStoreError> {
        let _guard = self.shared_lock()?;
        Ok(self
            .read_aggregate(workspace_id, skill_id)?
            .filter(|aggregate| !aggregate.deleted)
            .map(|aggregate| aggregate.definition))
    }

    async fn list_definitions(
        &self,
        workspace_id: &str,
    ) -> Result<Vec<SkillDefinition>, SkillStoreError> {
        let _guard = self.shared_lock()?;
        Ok(self
            .visible_aggregates(workspace_id)?
            .into_iter()
            .map(|aggregate| aggregate.definition)
            .collect())
    }

    async fn list_active_skill_ids(
        &self,
        workspace_id: &str,
    ) -> Result<Vec<String>, SkillStoreError> {
        let _guard = self.shared_lock()?;
        Ok(self
            .visible_aggregates(workspace_id)?
            .into_iter()
            .map(|aggregate| aggregate.definition.id.to_string())
            .collect())
    }

    async fn snapshot_latest_versions(
        &self,
        workspace_id: &str,
    ) -> Result<Vec<SkillVersion>, SkillStoreError> {
        let _guard = self.shared_lock()?;
        self.visible_aggregates(workspace_id)?
            .into_iter()
            .map(|aggregate| {
                aggregate
                    .versions
                    .get(&aggregate.definition.latest_version)
                    .cloned()
                    .ok_or_else(|| corrupt("Skill latest version is missing"))
            })
            .collect()
    }

    async fn version(
        &self,
        workspace_id: &str,
        skill_id: &str,
        version: u64,
    ) -> Result<Option<SkillVersion>, SkillStoreError> {
        let _guard = self.shared_lock()?;
        Ok(self
            .read_aggregate(workspace_id, skill_id)?
            .and_then(|aggregate| aggregate.versions.get(&version).cloned()))
    }

    async fn list_versions(
        &self,
        workspace_id: &str,
        skill_id: &str,
    ) -> Result<Vec<SkillVersion>, SkillStoreError> {
        let _guard = self.shared_lock()?;
        Ok(self
            .read_aggregate(workspace_id, skill_id)?
            .filter(|aggregate| !aggregate.deleted)
            .map(|aggregate| {
                aggregate
                    .versions
                    .into_iter()
                    .filter(|(version, _)| !aggregate.retired_versions.contains(version))
                    .map(|(_, version)| version)
                    .collect()
            })
            .unwrap_or_default())
    }

    async fn delete_version(
        &self,
        workspace_id: &str,
        skill_id: &str,
        version: u64,
    ) -> Result<bool, SkillStoreError> {
        let _guard = self.exclusive_lock()?;
        let Some(mut aggregate) = self.read_aggregate(workspace_id, skill_id)? else {
            return Ok(false);
        };
        let removed = remove_version_from(
            &mut aggregate.definition,
            &aggregate.versions,
            &mut aggregate.retired_versions,
            aggregate.deleted,
            version,
        )?;
        if removed {
            self.write_aggregate(&aggregate)?;
        }
        Ok(removed)
    }

    async fn delete_skill(
        &self,
        workspace_id: &str,
        skill_id: &str,
    ) -> Result<bool, SkillStoreError> {
        let _guard = self.exclusive_lock()?;
        let Some(mut aggregate) = self.read_aggregate(workspace_id, skill_id)? else {
            return Ok(false);
        };
        if aggregate.deleted {
            return Ok(false);
        }
        aggregate.deleted = true;
        self.write_aggregate(&aggregate)?;
        Ok(true)
    }

    async fn purge_skill(
        &self,
        workspace_id: &str,
        skill_id: &str,
    ) -> Result<u64, SkillStoreError> {
        let _guard = self.exclusive_lock()?;
        let Some(aggregate) = self.read_aggregate(workspace_id, skill_id)? else {
            return Ok(0);
        };
        if !aggregate.deleted {
            return Err(SkillStoreError::LifecycleConflict {
                detail: "an active Skill cannot be physically reclaimed".into(),
            });
        }
        match std::fs::remove_file(self.aggregate_path(workspace_id, skill_id)) {
            Ok(()) => {
                sync_skill_directory(&self.ws_dir(workspace_id))?;
                Ok(aggregate.versions.len() as u64)
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(0),
            Err(error) => Err(SkillStoreError::from(error)),
        }
    }
}

fn sync_skill_directory(path: &Path) -> Result<(), SkillStoreError> {
    awaken_fs_durability::sync_directory(path).map_err(SkillStoreError::from)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn skill_version_retirement_decision_table_is_total_and_fail_closed() {
        // Causes: C1 aggregate deleted; C2 target stored; C3 target already
        // retired; C4 visible count 0/1/>1. Effects: E1 unchanged, E2 reject,
        // E3 retire visibility. Rules: C1|!C2|C3 -> E1;
        // !C1+C2+!C3+C4<=1 -> E2; !C1+C2+!C3+C4>1 -> E3. Counts 0 and
        // usize::MAX cross corrupt/limit edges without weakening the oracle.
        for deleted in [false, true] {
            for version_present in [false, true] {
                for already_retired in [false, true] {
                    for visible_versions in [0, 1, 2, usize::MAX] {
                        let expected = if deleted || !version_present || already_retired {
                            SkillVersionRetirementDecision::Unchanged
                        } else if visible_versions <= 1 {
                            SkillVersionRetirementDecision::RejectOnlyVisible
                        } else {
                            SkillVersionRetirementDecision::RetireVisibility
                        };
                        assert_eq!(
                            skill_version_retirement_decision(
                                deleted,
                                version_present,
                                already_retired,
                                visible_versions,
                            ),
                            expected
                        );
                    }
                }
            }
        }
    }

    fn aggregate(workspace: &str, id: &str) -> (SkillDefinition, SkillVersion) {
        let files = vec![SkillBundleFile {
            path: "SKILL.md".into(),
            content: b"---\ndescription: test\n---\nbody".to_vec(),
            executable: false,
        }];
        (
            SkillDefinition {
                id: id.into(),
                workspace_id: workspace.into(),
                display_title: None,
                latest_version: 1,
                last_version: 1,
                timestamps: Default::default(),
            },
            SkillVersion {
                id: format!("skver-{id}-1").into(),
                skill_id: id.into(),
                version: 1,
                name: id.into(),
                description: "test".into(),
                directory: format!("/skills/{id}"),
                bundle_sha256: bundle_sha256(&files),
                files,
                created_unix_nanos: 0,
            },
        )
    }

    #[test]
    fn persisted_frames_are_classified_as_corrupt_not_input_or_io_failures() {
        // Cause table: C1 key identity drift; C2 empty/invalid history;
        // C3 broken retirement/head coordinates; C4 changed immutable bundle;
        // C5 malformed encoding. R1 valid => exact codec round-trip;
        // R2 any C1-C5 => CorruptData. These are observations of durable data,
        // never caller Invalid errors or evidence of an absent Skill.
        let (definition, version) = aggregate("w", "s");
        let frame = SkillAggregate {
            definition,
            versions: BTreeMap::from([(1, version)]),
            retired_versions: Default::default(),
            deleted: false,
        };
        let valid = serde_json::to_value(&frame).unwrap();
        let encoded = encode_aggregate(&frame).unwrap();
        assert_eq!(
            encoded.as_bytes(),
            serde_json::to_vec(&frame).unwrap(),
            "R1 byte compatibility"
        );
        assert_eq!(
            encode_aggregate(&decode_aggregate(encoded.as_bytes(), "w", "s").unwrap()).unwrap(),
            encoded
        );
        for fault in 0..10 {
            let mut value = valid.clone();
            match fault {
                0 => value["definition"]["workspace_id"] = "foreign".into(),
                1 => value["definition"]["id"] = "foreign".into(),
                2 => value["versions"] = serde_json::json!({}),
                3 => value["definition"]["last_version"] = 2.into(),
                4 => value["retired_versions"] = serde_json::json!([2]),
                5 => value["retired_versions"] = serde_json::json!([1]),
                6 => value["definition"]["latest_version"] = 2.into(),
                7 => value["versions"]["1"]["version"] = 2.into(),
                8 => value["versions"]["1"]["bundle_sha256"] = "wrong".into(),
                _ => value["versions"]["1"]["files"] = serde_json::json!([]),
            }
            assert!(
                matches!(
                    decode_aggregate(&serde_json::to_vec(&value).unwrap(), "w", "s"),
                    Err(SkillStoreError::CorruptData { .. })
                ),
                "R2 fault={fault}"
            );
        }
        assert!(
            matches!(
                decode_aggregate(b"not-json", "w", "s"),
                Err(SkillStoreError::CorruptData { .. })
            ),
            "C5"
        );
    }

    fn scratch(tag: &str) -> PathBuf {
        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::SystemTime::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        std::env::temp_dir().join(format!("awaken-skillstore-{tag}-{stamp}"))
    }

    async fn tombstone_and_purge_conformance(store: &dyn SkillStore) {
        let (definition, version) = aggregate("workspace", "retained");
        store.create(definition, version.clone()).await.unwrap();
        assert!(matches!(
            store.purge_skill("workspace", "retained").await,
            Err(SkillStoreError::LifecycleConflict { .. })
        ));
        assert!(store.delete_skill("workspace", "retained").await.unwrap());
        assert!(
            store
                .definition("workspace", "retained")
                .await
                .unwrap()
                .is_none()
        );
        assert_eq!(
            store.version("workspace", "retained", 1).await.unwrap(),
            Some(version),
            "a retained Session pin survives logical deletion"
        );
        assert_eq!(store.purge_skill("workspace", "retained").await.unwrap(), 1);
        assert!(
            store
                .version("workspace", "retained", 1)
                .await
                .unwrap()
                .is_none()
        );
        assert_eq!(store.purge_skill("workspace", "retained").await.unwrap(), 0);
    }

    #[tokio::test]
    async fn in_memory_tombstone_and_purge_conformance() {
        tombstone_and_purge_conformance(&InMemorySkillStore::new()).await;
    }

    #[tokio::test]
    async fn filesystem_tombstone_and_purge_conformance() {
        // C1 a new directory, committed Skill aggregate, tombstone, and purge;
        // C2 Unix or Windows native directory flush. R1 every acknowledged
        // mutation remains visible through the same durable store protocol;
        // R2 no platform-specific directory-open denial masks that outcome.
        let root = scratch("purge");
        tombstone_and_purge_conformance(&FsSkillStore::open(&root).unwrap()).await;
        std::fs::remove_dir_all(root).ok();
    }

    #[test]
    fn sanitize_stem_edge_cases() {
        // Safe characters survive verbatim, including case, `_`, `-`, and digits.
        assert_eq!(sanitize_stem("greet"), "greet");
        assert_eq!(sanitize_stem("a_b-C9"), "a_b-C9");
        // Every run of unsafe chars collapses to a single `-`.
        assert_eq!(sanitize_stem("a b"), "a-b");
        assert_eq!(sanitize_stem("a....b"), "a-b");
        // Leading/trailing separators are trimmed off the stem.
        assert_eq!(sanitize_stem("--foo_bar--"), "foo_bar");
        // Empty and all-unsafe ids both collapse to the shared "skill" fallback.
        assert_eq!(sanitize_stem(""), "skill");
        assert_eq!(sanitize_stem("***"), "skill");
        assert_eq!(sanitize_stem("/"), "skill");
        // Collision domain: distinct raw ids can sanitize onto the SAME stem.
        assert_eq!(sanitize_stem("a b"), sanitize_stem("a/b"));
        assert_ne!(sanitize_stem("a"), sanitize_stem("b"));
        // Length is bounded so a crafted long id cannot blow up a filename.
        assert!(sanitize_stem(&"x".repeat(300)).len() <= 120);
    }

    #[test]
    fn catalog_id_is_stable_and_tagged() {
        // Tagged catalog form, deterministic across calls (survives a restart).
        let a = catalog_id("Greeter");
        assert!(a.starts_with("skill_"), "tagged form: {a}");
        assert_eq!(a, catalog_id("Greeter"));
        // Agrees whether fed the raw frontmatter name or the durable stem it sanitizes
        // to — so advertisement (from stems) and the registry (from names) line up.
        assert_eq!(catalog_id("Greeter"), catalog_id(&sanitize_stem("Greeter")));
        assert_eq!(catalog_id("my skill!"), catalog_id("my-skill"));
        // Distinct skills get distinct ids.
        assert_ne!(catalog_id("greeter"), catalog_id("farewell"));
    }

    #[tokio::test]
    async fn crafted_ids_cannot_escape_root() {
        let root = scratch("escape");
        let store = FsSkillStore::open(&root).unwrap();
        let (definition, version) = aggregate("../workspace", "../../etc/passwd");
        store.create(definition, version).await.unwrap();
        assert!(
            store
                .definition("../workspace", "../../etc/passwd")
                .await
                .unwrap()
                .is_some()
        );
        assert!(!root.parent().unwrap().join("passwd.json").exists());
        std::fs::remove_dir_all(&root).ok();
    }

    /// Listing only projects valid aggregate documents and ignores unrelated files.
    #[tokio::test]
    async fn list_ignores_non_aggregate_files_in_the_workspace_dir() {
        let root = scratch("stray");
        let store = FsSkillStore::open(&root).unwrap();
        for id in ["greet", "review"] {
            let (definition, version) = aggregate("ws", id);
            store.create(definition, version).await.unwrap();
        }
        let ws_dir = store.ws_dir("ws");
        std::fs::write(ws_dir.join("notes.txt"), "not a skill").unwrap();
        std::fs::write(ws_dir.join("README"), "no extension at all").unwrap();

        let ids: Vec<String> = store
            .list_definitions("ws")
            .await
            .unwrap()
            .into_iter()
            .map(|definition| definition.id.to_string())
            .collect();
        assert_eq!(ids, vec!["greet", "review"]);
        std::fs::remove_dir_all(&root).ok();
    }
}
