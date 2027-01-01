// @formal surface obligation=agent_inputs.applied_revision_is_exact_successor
// @formal reason: Revisioned Workspace permission configuration aggregate and CAS write/readback validators enforcing monotonic revision succession.
//! Workspace-level permission evaluation configuration and its repository port.
//!
//! Stores the secret-free, revisioned [`WorkspacePermissionConfiguration`] for
//! `/v1/config/permission`. Both SQLite and PostgreSQL admin stores implement
//! [`WorkspacePermissionRepository`] with compare-and-set optimistic concurrency.

use awaken_runtime_contract::permission_evaluation::{
    PermissionConfigError, PermissionConfiguration,
};
use serde::{Deserialize, Serialize};

/// One Workspace's authored permission configuration. `revision` is the
/// compare-and-set generation: `0` means unwritten (default `observing_only`),
/// and every write advances it by exactly one.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WorkspacePermissionConfiguration {
    pub workspace_id: String,
    pub revision: u64,
    #[serde(default)]
    pub config: PermissionConfiguration,
}

impl WorkspacePermissionConfiguration {
    #[must_use]
    pub fn new(workspace_id: String) -> Self {
        Self {
            workspace_id,
            revision: 0,
            config: PermissionConfiguration::default(),
        }
    }

    pub fn validate(&self) -> Result<(), PermissionStoreError> {
        if self.workspace_id.trim().is_empty() {
            return Err(PermissionStoreError::Invalid(
                "permission configuration requires a Workspace".into(),
            ));
        }
        self.config
            .validate()
            .map_err(|err| PermissionStoreError::Invalid(err.to_string()))?;
        Ok(())
    }

    pub fn updated(
        &self,
        expected: u64,
        config: PermissionConfiguration,
    ) -> Result<Self, PermissionStoreError> {
        if self.revision != expected {
            return Err(PermissionStoreError::Conflict);
        }
        config
            .validate()
            .map_err(|err| PermissionStoreError::Invalid(err.to_string()))?;
        let revision = expected
            .checked_add(1)
            .ok_or_else(|| PermissionStoreError::Invalid("revision exhausted".into()))?;
        Ok(Self {
            workspace_id: self.workspace_id.clone(),
            revision,
            config,
        })
    }
}

/// Failure from reading or writing a Workspace's permission configuration.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum PermissionStoreError {
    #[error("permission configuration revision conflict")]
    Conflict,
    #[error("invalid permission configuration: {0}")]
    Invalid(String),
    #[error("permission configuration storage failure: {0}")]
    Storage(String),
}

impl From<PermissionConfigError> for PermissionStoreError {
    fn from(value: PermissionConfigError) -> Self {
        Self::Invalid(value.to_string())
    }
}

/// Durable repository for Workspace permission configurations.
#[async_trait::async_trait]
pub trait WorkspacePermissionRepository: Send + Sync {
    async fn get_permission_configuration(
        &self,
        workspace: &str,
    ) -> Result<Option<WorkspacePermissionConfiguration>, PermissionStoreError>;

    async fn put_permission_configuration(
        &self,
        expected: u64,
        next: &WorkspacePermissionConfiguration,
    ) -> Result<(), PermissionStoreError>;
}

/// Shared admission check every adapter runs before its compare-and-set write.
pub fn validate_permission_configuration_write(
    expected: u64,
    next: &WorkspacePermissionConfiguration,
) -> Result<(), PermissionStoreError> {
    next.validate()?;
    if expected.checked_add(1) != Some(next.revision) {
        return Err(PermissionStoreError::Invalid(
            "permission configuration revision must advance by one".into(),
        ));
    }
    Ok(())
}

/// Shared readback guard ensuring a stored row matches the requested scope and revision.
pub fn validate_stored_permission_configuration(
    workspace: &str,
    revision: u64,
    stored: &WorkspacePermissionConfiguration,
) -> Result<(), PermissionStoreError> {
    stored.validate()?;
    if stored.workspace_id != workspace || stored.revision != revision || revision == 0 {
        return Err(PermissionStoreError::Storage(
            "permission stored scope/revision mismatch".into(),
        ));
    }
    Ok(())
}

/// In-memory repository for tests and ephemeral process fixtures.
#[derive(Default)]
pub struct InMemoryWorkspacePermissionRepository {
    rows: awaken_sync::InvariantLock<
        std::collections::BTreeMap<String, WorkspacePermissionConfiguration>,
    >,
}

#[async_trait::async_trait]
impl WorkspacePermissionRepository for InMemoryWorkspacePermissionRepository {
    async fn get_permission_configuration(
        &self,
        workspace: &str,
    ) -> Result<Option<WorkspacePermissionConfiguration>, PermissionStoreError> {
        let rows = self
            .rows
            .lock()
            .map_err(|_| PermissionStoreError::Storage("lock poisoned".into()))?;
        Ok(rows.get(workspace).cloned())
    }

    async fn put_permission_configuration(
        &self,
        expected: u64,
        next: &WorkspacePermissionConfiguration,
    ) -> Result<(), PermissionStoreError> {
        validate_permission_configuration_write(expected, next)?;
        let mut rows = self
            .rows
            .lock()
            .map_err(|_| PermissionStoreError::Storage("lock poisoned".into()))?;
        let current_rev = rows.get(&next.workspace_id).map_or(0, |r| r.revision);
        if current_rev != expected {
            return Err(PermissionStoreError::Conflict);
        }
        rows.insert(next.workspace_id.clone(), next.clone());
        Ok(())
    }
}
