// @formal entrypoint sandbox.scoped_launch_requires_current_grant_and_init_exit_for_quiescence
//! Process participation in the one filesystem realization lifecycle.
//! No persisted PID is ever used as signal authority. The same lifecycle lock
//! serializes pre-GO publication against cold adoption, snapshot and deletion.

#[cfg_attr(not(test), expect(clippy::wildcard_imports))]
use super::*;
#[cfg(target_os = "linux")]
use awaken_local_process::ProcessExecutionIdentity;

const MAX_EXECUTIONS: usize = 128;

pub use awaken_local_process::LocalSandboxProcessBinding;

/// Unified controlled-process binding projection shared by both
/// [`crate::LocalSandbox`] and [`crate::NamespaceSandbox`].
///
/// Only Linux fenced realizations with egress denied and scoped/PID-namespace
/// execution publish an immutable [`LocalSandboxProcessBinding`]; every other
/// configuration fails closed to `None` (`ToolExecutionDomain::Opaque`).
pub(crate) fn controlled_process_binding_for(
    root: &Path,
    evidence: Option<&RealizationEvidence>,
    deny_egress: bool,
    scoped_execution: bool,
) -> Option<LocalSandboxProcessBinding> {
    #[cfg(target_os = "linux")]
    {
        if !deny_egress || !scoped_execution {
            return None;
        }
        let evidence = evidence?;
        Some(binding_from_evidence(root, evidence))
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = (root, evidence, deny_egress, scoped_execution);
        None
    }
}

#[cfg(target_os = "linux")]
pub(crate) fn binding_from_evidence(
    root: &Path,
    evidence: &RealizationEvidence,
) -> LocalSandboxProcessBinding {
    let identity = evidence.root_identity();
    LocalSandboxProcessBinding {
        root: root.to_path_buf(),
        device: identity.device,
        inode: identity.inode,
        physical_incarnation: evidence.physical_incarnation().to_owned(),
    }
}

fn execution_list_quiescent(
    executions: &[awaken_local_process::ProcessExecutionIdentity],
    allow_prior_boot: bool,
) -> Result<bool, pc::SandboxError> {
    for identity in executions {
        #[cfg(target_os = "linux")]
        let quiescent = if allow_prior_boot {
            identity.is_quiescent_or_prior_boot()
        } else {
            identity.is_quiescent()
        };
        #[cfg(not(target_os = "linux"))]
        let quiescent = {
            let _ = allow_prior_boot;
            identity.is_quiescent()
        };
        if !quiescent.map_err(|error| pc::SandboxError::backend("is_quiescent", error))? {
            return Ok(false);
        }
    }
    Ok(true)
}

/// Quiescence proof for one frozen [`LocalSandboxProcessBinding`].
///
/// Returns `Ok(true)` ONLY when the exact realization marker (matching
/// `physical_incarnation` and root `device`/`inode`) is observed on disk and
/// every recorded execution participant is proven absent. Missing directories,
/// replaced incarnations, or unmatched inodes fail closed (`Ok(false)`) without
/// creating directories or marker files.
///
/// `allow_prior_boot` may be `true` ONLY when the caller independently proves
/// single-host local filesystem exclusivity (never on shared network storage).
/// When `allow_prior_boot` is `true` and every recorded participant is proven
/// quiescent, any stale prior-boot entries are atomically pruned from the
/// existing marker under the held realization lock so subsequent sandbox
/// adoption and `record_execution` calls after a host reboot succeed cleanly.
pub fn observe_realization_quiescence(
    binding: &LocalSandboxProcessBinding,
    allow_prior_boot: bool,
) -> Result<bool, pc::SandboxError> {
    binding
        .validate()
        .map_err(|error| pc::SandboxError::invalid(error.to_string()))?;
    let Some(lock) = try_acquire_existing(&binding.root)? else {
        return Ok(false);
    };
    let Some(marker) = read_marker_locked(&binding.root, &lock)? else {
        return Ok(false);
    };
    let expected_identity = SerializedDirectoryIdentity {
        device: binding.device,
        inode: binding.inode,
    };
    if marker.physical_incarnation == binding.physical_incarnation {
        if marker.root.identity != Some(expected_identity) {
            return Ok(false);
        }
        if marker.phase != RealizationPhase::Removed {
            let Some(root_leaf) = binding.root.file_name() else {
                return Ok(false);
            };
            let PathEntry::Directory(actual) = lock
                .classify_sibling_nofollow(Path::new(root_leaf))
                .map_err(|error| {
                    pc::SandboxError::backend("observe_realization_quiescence", error)
                })?
            else {
                return Ok(false);
            };
            if actual != DirectoryIdentity::from(expected_identity) {
                return Ok(false);
            }
        }
        if !execution_list_quiescent(&marker.executions, allow_prior_boot)? {
            return Ok(false);
        }
        #[cfg(target_os = "linux")]
        if allow_prior_boot {
            let current_boot = ProcessExecutionIdentity::current_boot_id().map_err(|error| {
                pc::SandboxError::backend("observe_realization_quiescence", error)
            })?;
            if marker
                .executions
                .iter()
                .any(|entry| entry.boot_id() != current_boot)
            {
                let mut cleaned = marker.clone();
                cleaned
                    .executions
                    .retain(|entry| entry.boot_id() == current_boot);
                replace_marker_locked(&binding.root, &lock, &marker, &cleaned)?;
            }
        }
        return Ok(true);
    }
    if let Some(source) = marker.rebuild_source.as_ref()
        && source.physical_incarnation == binding.physical_incarnation
        && source.root.identity == Some(expected_identity)
    {
        if !execution_list_quiescent(&source.executions, allow_prior_boot)? {
            return Ok(false);
        }
        #[cfg(target_os = "linux")]
        if allow_prior_boot {
            let current_boot = ProcessExecutionIdentity::current_boot_id().map_err(|error| {
                pc::SandboxError::backend("observe_realization_quiescence", error)
            })?;
            if source
                .executions
                .iter()
                .any(|entry| entry.boot_id() != current_boot)
            {
                let mut cleaned = marker.clone();
                if let Some(cleaned_source) = cleaned.rebuild_source.as_mut() {
                    cleaned_source
                        .executions
                        .retain(|entry| entry.boot_id() == current_boot);
                }
                replace_marker_locked(&binding.root, &lock, &marker, &cleaned)?;
            }
        }
        return Ok(true);
    }
    Ok(false)
}

pub(super) fn validate(marker: &RealizationMarker) -> Result<(), pc::SandboxError> {
    for (phase, executions) in std::iter::once((marker.phase, &marker.executions)).chain(
        marker
            .rebuild_source
            .iter()
            .map(|source| (source.phase, &source.executions)),
    ) {
        if executions.len() > MAX_EXECUTIONS
            || (!executions.is_empty()
                && !matches!(
                    phase,
                    RealizationPhase::Ready
                        | RealizationPhase::Removing
                        | RealizationPhase::Removed
                ))
        {
            return Err(pc::SandboxError::invalid(
                "invalid execution participant phase or capacity",
            ));
        }
        for (index, identity) in executions.iter().enumerate() {
            identity
                .validate()
                .map_err(|error| pc::SandboxError::backend("validate", error))?;
            if executions[..index].contains(identity) {
                return Err(pc::SandboxError::invalid(
                    "duplicate execution participant identity",
                ));
            }
        }
    }
    Ok(())
}

pub(super) fn is_quiescent(marker: &RealizationMarker) -> Result<bool, pc::SandboxError> {
    for identity in marker.executions.iter().chain(
        marker
            .rebuild_source
            .iter()
            .flat_map(|source| source.executions.iter()),
    ) {
        if !identity
            .is_quiescent()
            .map_err(|error| pc::SandboxError::backend("is_quiescent", error))?
        {
            return Ok(false);
        }
    }
    Ok(true)
}

#[cfg(target_os = "linux")]
pub(super) fn is_quiescent_for_observation(
    marker: &RealizationMarker,
    owned_ready_executions: &[ProcessExecutionIdentity],
) -> Result<bool, pc::SandboxError> {
    // Only the current Ready realization may hold live scoped processes owned
    // by this process's retained LocalSandbox wrapper. Non-Ready phases,
    // rebuild_source participants, and any foreign/untracked execution still
    // require strict OS quiescence.
    let allow_owned = marker.phase == RealizationPhase::Ready && !owned_ready_executions.is_empty();
    for identity in &marker.executions {
        if allow_owned && owned_ready_executions.contains(identity) {
            continue;
        }
        if !identity
            .is_quiescent()
            .map_err(|error| pc::SandboxError::backend("is_quiescent", error))?
        {
            return Ok(false);
        }
    }
    for identity in marker
        .rebuild_source
        .iter()
        .flat_map(|source| source.executions.iter())
    {
        if !identity
            .is_quiescent()
            .map_err(|error| pc::SandboxError::backend("is_quiescent", error))?
        {
            return Ok(false);
        }
    }
    Ok(true)
}

pub(super) fn require_quiescent(marker: &RealizationMarker) -> Result<(), pc::SandboxError> {
    if is_quiescent(marker)? {
        Ok(())
    } else {
        Err(pc::SandboxError::not_ready(
            "filesystem realization still has a live execution participant",
        ))
    }
}

#[cfg(target_os = "linux")]
pub(crate) fn begin_execution(
    root: &Path,
    evidence: &RealizationEvidence,
) -> Result<ReadyOperationGuard, pc::SandboxError> {
    // The creation fence identifies this physical incarnation, but its old
    // expiry must NOT substitute for CURRENT Session authority at GO. This is
    // read-only admission under the same guard used by other Ready operations.
    let guard = begin_ready_operation_with_authorization(
        root,
        evidence,
        evidence.effect_fence(),
        evidence.effect_fence(),
    )?;
    if guard.marker.checkpoint.is_some() {
        return Err(pc::SandboxError::gone(
            "checkpoint participant has closed execution admission",
        ));
    }
    Ok(guard)
}

#[cfg(target_os = "linux")]
pub(crate) fn verify_execution_quiescence(
    root: &Path,
    evidence: &RealizationEvidence,
) -> Result<(), pc::SandboxError> {
    let lock = acquire(root)?;
    let marker = read_marker_locked(root, &lock)?.ok_or_else(|| {
        pc::SandboxError::gone("execution quiescence lost its realization marker")
    })?;
    observation::validate_handle_marker(
        &marker,
        evidence.fingerprint(),
        evidence.effect_fence(),
        evidence.physical_incarnation(),
    )?;
    if required_root_identity(&marker)? != evidence.root_identity() {
        return Err(pc::SandboxError::conflict(
            "execution quiescence changed its physical root evidence",
        ));
    }
    require_quiescent(&marker)
}

#[cfg(target_os = "linux")]
impl RemovalGuard {
    pub(crate) fn verify_execution_quiescence(&self) -> Result<(), pc::SandboxError> {
        let observed = read_marker_locked(&self.root, &self.lock)?;
        if observed.as_ref() != Some(&self.marker) {
            return Err(pc::SandboxError::conflict(
                "execution quiescence changed its retained removal participant",
            ));
        }
        require_quiescent(&self.marker)
    }
}

#[cfg(target_os = "linux")]
impl ReadyOperationGuard {
    /// Invoke only inside current Session authorization, immediately before GO.
    /// A WouldBlock retry is idempotent. A failed GO can leave a participant;
    /// that is deliberately recovered by OS observation, never erased on error.
    pub(crate) fn record_execution(
        &mut self,
        identity: &ProcessExecutionIdentity,
    ) -> Result<(), pc::SandboxError> {
        identity
            .validate()
            .map_err(|error| pc::SandboxError::backend("record_execution", error))?;
        self.current_marker()?;
        if self.marker.checkpoint.is_some() {
            return Err(pc::SandboxError::gone(
                "checkpoint participant has closed execution admission",
            ));
        }
        if self.marker.executions.contains(identity) {
            return Ok(());
        }
        let mut next = self.marker.clone();
        // Reclaim only positively absent records. Unknown participants keep
        // their evidence and conservatively block a new launch as well.
        let mut retained = Vec::new();
        for previous in &next.executions {
            if !previous
                .is_quiescent()
                .map_err(|error| pc::SandboxError::backend("record_execution", error))?
            {
                retained.push(previous.clone());
            }
        }
        if retained.len() >= MAX_EXECUTIONS {
            return Err(pc::SandboxError::not_ready(
                "execution participant capacity reached",
            ));
        }
        retained.push(identity.clone());
        next.executions = retained;
        replace_marker_locked(&self.root, &self.lock, &self.marker, &next)?;
        self.marker = next;
        Ok(())
    }
}
