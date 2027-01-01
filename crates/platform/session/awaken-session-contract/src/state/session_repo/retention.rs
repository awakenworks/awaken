// @formal surface requirement=session.lifecycle.session_state
// @formal reason: Pure validated value object, tri-state patch, and read-only due-check
// @formal reason: projections for per-Session idle suspend/archive/delete retention overrides.
//! Per-Session configurable retention policy overrides.

use serde::{Deserialize, Serialize};

use super::{PersistedSession, SessionDisposition, SessionExecutionState};

/// Minimum allowed retention threshold in seconds (1 second).
pub const MIN_SESSION_RETENTION_SECS: u64 = 1;

/// Maximum allowed retention threshold in seconds (365 days).
pub const MAX_SESSION_RETENTION_SECS: u64 = 31_536_000;

/// Validation or lifecycle error when applying a [`SessionRetentionPolicyPatch`].
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum SessionRetentionPolicyError {
    #[error(
        "{field} must be between {MIN_SESSION_RETENTION_SECS} and {MAX_SESSION_RETENTION_SECS} seconds, got {value}"
    )]
    OutOfRange { field: &'static str, value: u64 },
    #[error(
        "idle_suspend_after_secs ({idle_suspend_after_secs}) must be strictly less than idle_archive_after_secs ({idle_archive_after_secs})"
    )]
    SuspendNotBeforeArchive {
        idle_suspend_after_secs: u64,
        idle_archive_after_secs: u64,
    },
    #[error("Session is terminal and its retention policy can no longer be changed")]
    Terminal,
}

/// Per-Session retention overrides stored on [`PersistedSession`].
///
/// Any `None` field inherits the Session's frozen Environment default (for
/// `idle_suspend_after_secs`) or disables automatic termination (for
/// `idle_archive_after_secs` / `archived_delete_after_secs`).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SessionRetentionPolicy {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    idle_suspend_after_secs: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    idle_archive_after_secs: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    archived_delete_after_secs: Option<u64>,
}

impl SessionRetentionPolicy {
    #[must_use]
    pub const fn idle_suspend_after_secs(&self) -> Option<u64> {
        self.idle_suspend_after_secs
    }

    #[must_use]
    pub const fn idle_archive_after_secs(&self) -> Option<u64> {
        self.idle_archive_after_secs
    }

    #[must_use]
    pub const fn archived_delete_after_secs(&self) -> Option<u64> {
        self.archived_delete_after_secs
    }

    #[must_use]
    pub const fn is_empty(&self) -> bool {
        self.idle_suspend_after_secs.is_none()
            && self.idle_archive_after_secs.is_none()
            && self.archived_delete_after_secs.is_none()
    }

    pub fn validate(&self) -> Result<(), SessionRetentionPolicyError> {
        validate_bound("idle_suspend_after_secs", self.idle_suspend_after_secs)?;
        validate_bound("idle_archive_after_secs", self.idle_archive_after_secs)?;
        validate_bound(
            "archived_delete_after_secs",
            self.archived_delete_after_secs,
        )?;
        if let (Some(suspend), Some(archive)) =
            (self.idle_suspend_after_secs, self.idle_archive_after_secs)
            && suspend >= archive
        {
            return Err(SessionRetentionPolicyError::SuspendNotBeforeArchive {
                idle_suspend_after_secs: suspend,
                idle_archive_after_secs: archive,
            });
        }
        Ok(())
    }

    #[must_use]
    pub fn normalized(self) -> Option<Self> {
        if self.is_empty() { None } else { Some(self) }
    }
}

/// Tri-state patch for updating per-Session retention overrides:
/// - `None`: leave field unchanged
/// - `Some(None)`: clear override (inherit Environment default / disable)
/// - `Some(Some(secs))`: set override to `secs`
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SessionRetentionPolicyPatch {
    idle_suspend_after_secs: Option<Option<u64>>,
    idle_archive_after_secs: Option<Option<u64>>,
    archived_delete_after_secs: Option<Option<u64>>,
}

impl SessionRetentionPolicyPatch {
    #[must_use]
    pub const fn new(
        idle_suspend_after_secs: Option<Option<u64>>,
        idle_archive_after_secs: Option<Option<u64>>,
        archived_delete_after_secs: Option<Option<u64>>,
    ) -> Self {
        Self {
            idle_suspend_after_secs,
            idle_archive_after_secs,
            archived_delete_after_secs,
        }
    }

    pub fn apply_to(
        &self,
        current: Option<&SessionRetentionPolicy>,
    ) -> Result<Option<SessionRetentionPolicy>, SessionRetentionPolicyError> {
        let mut next = current.cloned().unwrap_or_default();
        if let Some(value) = self.idle_suspend_after_secs {
            next.idle_suspend_after_secs = value;
        }
        if let Some(value) = self.idle_archive_after_secs {
            next.idle_archive_after_secs = value;
        }
        if let Some(value) = self.archived_delete_after_secs {
            next.archived_delete_after_secs = value;
        }
        next.validate()?;
        Ok(next.normalized())
    }
}

/// Read-only projection of a Session's per-Session retention overrides, if any.
#[must_use]
pub fn session_retention_policy(session: &PersistedSession) -> Option<&SessionRetentionPolicy> {
    session.retention_policy.as_ref()
}

/// Effective idle Sandbox suspend threshold in seconds: per-Session override
/// when set, otherwise the frozen Environment's
/// `idle_retention.checkpoint_after_secs` when `CheckpointAndRelease` is enabled.
#[must_use]
pub fn session_effective_idle_suspend_after_secs(session: &PersistedSession) -> Option<u64> {
    let env_policy = session
        .frozen_baseline()
        .map(|baseline| &baseline.environment.idle_retention)?;
    if env_policy.mode != crate::state::SandboxIdleRetentionMode::CheckpointAndRelease {
        return None;
    }
    Some(
        session
            .retention_policy
            .as_ref()
            .and_then(SessionRetentionPolicy::idle_suspend_after_secs)
            .unwrap_or(env_policy.checkpoint_after_secs),
    )
}

/// Authoritative idle-start timestamp (unix ms) for per-Session idle archive
/// evaluation. Returns `None` when the Session is terminal, non-idle, has open
/// activities/intervals, or has no durable timestamp.
#[must_use]
pub fn session_idle_since_for_retention_unix_ms(session: &PersistedSession) -> Option<u64> {
    if session.is_terminal()
        || session.execution != SessionExecutionState::Idle
        || session.has_active_activities()
        || session.running_interval.is_some()
    {
        return None;
    }
    let resident_idle = match &session.environment {
        crate::state::SessionEnvironmentState::Resident {
            idle_since_unix_ms, ..
        } => *idle_since_unix_ms,
        _ => None,
    };
    let last_closed_run = session
        .closed_runtime_intervals
        .last()
        .map(|interval| interval.ended_at_unix_ms);
    [
        last_closed_run,
        resident_idle,
        session.updated_at_unix_ms,
        session.created_at_unix_ms,
    ]
    .into_iter()
    .flatten()
    .max()
}

/// Whether this Session's per-Session `idle_archive_after_secs` deadline has
/// elapsed at `now_unix_ms`.
#[must_use]
pub fn session_retention_archive_due_at(session: &PersistedSession, now_unix_ms: u64) -> bool {
    let Some(threshold_secs) = session
        .retention_policy
        .as_ref()
        .and_then(SessionRetentionPolicy::idle_archive_after_secs)
    else {
        return false;
    };
    let Some(idle_since) = session_idle_since_for_retention_unix_ms(session) else {
        return false;
    };
    now_unix_ms >= idle_since.saturating_add(threshold_secs.saturating_mul(1_000))
}

/// Whether this archived Session's per-Session `archived_delete_after_secs`
/// deadline has elapsed at `now_unix_ms`.
#[must_use]
pub fn session_retention_delete_due_at(session: &PersistedSession, now_unix_ms: u64) -> bool {
    if !matches!(session.disposition, SessionDisposition::Archived { .. }) {
        return false;
    }
    let Some(threshold_secs) = session
        .retention_policy
        .as_ref()
        .and_then(SessionRetentionPolicy::archived_delete_after_secs)
    else {
        return false;
    };
    let Some(archived_at_ms) = session.archived_at_unix_ms() else {
        return false;
    };
    now_unix_ms >= archived_at_ms.saturating_add(threshold_secs.saturating_mul(1_000))
}

fn validate_bound(
    field: &'static str,
    value: Option<u64>,
) -> Result<(), SessionRetentionPolicyError> {
    if let Some(value) = value
        && !(MIN_SESSION_RETENTION_SECS..=MAX_SESSION_RETENTION_SECS).contains(&value)
    {
        return Err(SessionRetentionPolicyError::OutOfRange { field, value });
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn retention_policy_validation_and_tri_state_patch_decision_table() {
        // R1: Valid initial patch sets all three fields.
        let initial = SessionRetentionPolicyPatch::new(
            Some(Some(300)),
            Some(Some(3_600)),
            Some(Some(86_400)),
        )
        .apply_to(None)
        .expect("R1 valid")
        .expect("R1 non-empty");
        assert_eq!(initial.idle_suspend_after_secs(), Some(300));
        assert_eq!(initial.idle_archive_after_secs(), Some(3_600));
        assert_eq!(initial.archived_delete_after_secs(), Some(86_400));

        // R2: Partial patch keeps untouched fields and clears null fields.
        let updated = SessionRetentionPolicyPatch::new(Some(None), None, Some(Some(7_200)))
            .apply_to(Some(&initial))
            .expect("R2 partial")
            .expect("R2 still non-empty");
        assert_eq!(updated.idle_suspend_after_secs(), None);
        assert_eq!(updated.idle_archive_after_secs(), Some(3_600));
        assert_eq!(updated.archived_delete_after_secs(), Some(7_200));

        // R3: Clearing all fields normalizes to None (omitted in storage).
        let cleared = SessionRetentionPolicyPatch::new(None, Some(None), Some(None))
            .apply_to(Some(&updated))
            .expect("R3 clear");
        assert_eq!(cleared, None);

        // R4: Out-of-range bounds (0 or > 365d) are rejected.
        assert_eq!(
            SessionRetentionPolicyPatch::new(Some(Some(0)), None, None).apply_to(None),
            Err(SessionRetentionPolicyError::OutOfRange {
                field: "idle_suspend_after_secs",
                value: 0,
            })
        );
        assert_eq!(
            SessionRetentionPolicyPatch::new(
                None,
                Some(Some(MAX_SESSION_RETENTION_SECS + 1)),
                None
            )
            .apply_to(None),
            Err(SessionRetentionPolicyError::OutOfRange {
                field: "idle_archive_after_secs",
                value: MAX_SESSION_RETENTION_SECS + 1,
            })
        );

        // R5: idle_suspend_after_secs >= idle_archive_after_secs is rejected (both initial & cross-patch).
        assert_eq!(
            SessionRetentionPolicyPatch::new(Some(Some(3_600)), Some(Some(3_600)), None)
                .apply_to(None),
            Err(SessionRetentionPolicyError::SuspendNotBeforeArchive {
                idle_suspend_after_secs: 3_600,
                idle_archive_after_secs: 3_600,
            })
        );
        assert_eq!(
            SessionRetentionPolicyPatch::new(Some(Some(4_000)), None, None)
                .apply_to(Some(&updated)),
            Err(SessionRetentionPolicyError::SuspendNotBeforeArchive {
                idle_suspend_after_secs: 4_000,
                idle_archive_after_secs: 3_600,
            })
        );
    }

    #[test]
    fn per_session_idle_suspend_override_and_due_checks() {
        use crate::state::{
            SandboxGeneration, SandboxIdleRetentionMode, SandboxIdleRetentionPolicy,
            SessionAggregate, SessionBaselineState, SessionEnvironmentFacts,
            SessionEnvironmentState, SessionExecutionState,
        };

        let mut root = crate::state::session_repo::mutation_tests::session(
            "sesn_ret_override",
            crate::state::SessionRevision(0),
        );
        if let SessionBaselineState::Preparing(mut intent) = root.baseline {
            intent.control.environment.idle_retention = SandboxIdleRetentionPolicy {
                mode: SandboxIdleRetentionMode::CheckpointAndRelease,
                checkpoint_after_secs: 600,
                retention_secs: 3_600,
                max_checkpoint_bytes: 16 * 1024 * 1024,
                ..Default::default()
            };
            root.baseline =
                SessionBaselineState::Frozen(intent.finalize().expect("fixture baseline").baseline);
        }
        root.created_at_unix_ms = Some(1_000);
        root.updated_at_unix_ms = Some(1_000);
        root.execution = SessionExecutionState::Idle;
        root.environment = SessionEnvironmentState::Resident {
            binding: "sandbox-1".into(),
            effect_id: Some("eff-1".into()),
            generation: Some(SandboxGeneration::new(
                &crate::state::SessionId::from("sesn_ret_override"),
                1_000,
                10_000_000,
                "env-fp",
                "img-fp",
            )),
            idle_since_unix_ms: Some(1_000),
        };

        // Legacy JSON without `retention_policy` round-trips cleanly.
        let mut wire = serde_json::to_value(&root).unwrap();
        assert!(wire.get("retention_policy").is_none());
        let decoded: crate::state::PersistedSession = serde_json::from_value(wire.clone()).unwrap();
        assert_eq!(session_retention_policy(&decoded), None);
        assert_eq!(
            session_effective_idle_suspend_after_secs(&decoded),
            Some(600)
        );

        // Without override: not due at +60s (Env default is 600s).
        assert!(!SessionEnvironmentFacts::project_continuation(&root, 61_000).suspend_due);

        // Apply per-Session override: suspend after 60s, archive after 120s, delete after 300s.
        let mut agg = SessionAggregate::try_from(root).unwrap();
        agg.apply_retention_policy_patch(&SessionRetentionPolicyPatch::new(
            Some(Some(60)),
            Some(Some(120)),
            Some(Some(300)),
        ))
        .unwrap();
        let root = agg.into_snapshot();
        assert_eq!(session_effective_idle_suspend_after_secs(&root), Some(60));

        // Override fires at +60s (not +59s).
        assert!(!SessionEnvironmentFacts::project_continuation(&root, 60_999).suspend_due);
        assert!(SessionEnvironmentFacts::project_continuation(&root, 61_000).suspend_due);

        // Archive due at +120s (not +119s), and never while Running.
        assert!(!session_retention_archive_due_at(&root, 120_999));
        assert!(session_retention_archive_due_at(&root, 121_000));
        let mut running = root.clone();
        running.execution = SessionExecutionState::Running;
        assert!(!session_retention_archive_due_at(&running, 999_000));

        // Delete due only when Archived and >= archived_at + 300s.
        assert!(!session_retention_delete_due_at(&root, 999_000));
        let mut archived = root;
        archived.disposition = crate::state::SessionDisposition::Archived {
            archived_at: "2026-12-20T00:02:01Z".into(),
            archived_at_unix_ms: Some(121_000),
        };
        assert!(!session_retention_delete_due_at(&archived, 420_999));
        assert!(session_retention_delete_due_at(&archived, 421_000));

        // Terminal Session refuses further retention patches.
        let mut term_agg = SessionAggregate::try_from(archived).unwrap();
        assert_eq!(
            term_agg.apply_retention_policy_patch(&SessionRetentionPolicyPatch::new(
                None,
                Some(Some(240)),
                None,
            )),
            Err(SessionRetentionPolicyError::Terminal)
        );
        wire["retention_policy"] = serde_json::json!({ "idle_archive_after_secs": 90 });
        let with_override: crate::state::PersistedSession = serde_json::from_value(wire).unwrap();
        assert_eq!(
            session_retention_policy(&with_override)
                .and_then(SessionRetentionPolicy::idle_archive_after_secs),
            Some(90)
        );
    }
}
