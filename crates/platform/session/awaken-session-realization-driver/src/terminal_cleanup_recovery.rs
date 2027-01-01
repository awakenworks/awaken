// @formal surface requirement=session.lifecycle.session_state
// @formal reason: Static owner: the one terminal cleanup recovery orchestration (absence handling,
// @formal reason: completed-projection retirement, settled-assignment revocation and the bounded claim
// @formal reason: sweep) over contract participants. It persists no cursor, retry record or phase: the Session
// @formal reason: aggregate stays the only queue and every physical effect runs through the terminal
// @formal reason: cleanup driver, so this is executable orchestration evidence, not a formal-proof claim.
//! Terminal cleanup recovery: the one orchestration that turns a claimed or
//! re-read terminal assignment into the driver's drive, a process-local
//! retirement, or a revocation.
//!
//! The Session executor owns the process-local projections and serves them
//! through [`TerminalRecoveryProjections`]; it decides nothing here. Which
//! projection is retired, when Run controls are signalled, how a settled
//! assignment is revoked and how one recovery sweep is bounded are decided
//! once, in this module.

use awaken_runtime_contract::runs::RunError;
use awaken_session_configuration_contract::resource::SessionRealizationLease;
use awaken_session_execution_contract::{RealizationEffects, RealizationRuntime, TerminalCleanup};
use awaken_session_execution_contract::{
    SessionRealizationControlFailure, SessionRealizationDriveError, SessionRealizationTarget,
    SessionTerminalCleanupControl,
};
use awaken_session_types::SessionId;
use futures_util::StreamExt as _;
use std::collections::BTreeMap;

/// The most assignments one recovery sweep claims, so one sweep cannot
/// monopolize the Worker.
pub const MAX_ASSIGNMENTS_PER_RECOVERY_SWEEP: usize = 64;
/// The most Sessions one recovery sweep drives at a time.
pub const MAX_CONCURRENT_TERMINAL_RECOVERIES: usize = 4;
/// Maximum process-local poison-session backoff entries retained in memory.
pub const MAX_POISON_BACKOFF_ENTRIES: usize = 4_096;
/// Consecutive identical/repeated failures before a cold terminal-cleanup
/// Session enters exponential quarantine backoff (`60s ..= 3600s`).
pub const POISON_QUARANTINE_THRESHOLD: u32 = 4;
const POISON_BASE_BACKOFF_MS: u64 = 60_000;
const POISON_MAX_BACKOFF_MS: u64 = 3_600_000;
/// Historical pruned-ledger quarantine duration (24h), aligned with
/// Coordinator `session_reconciliation::WORKER_EVIDENCE_CONFIG_MISMATCH_BACKOFF_MS`.
const PRUNED_LEDGER_BACKOFF_MS: u64 = 24 * 60 * 60 * 1_000;
const PRUNED_LEDGER_MISSING_MARKER: &str = "old Worker Create ledger ConfigMap was not found";

/// Process-local (non-persisted) backoff state for one repeatedly failing
/// terminal-cleanup Session.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct PoisonBackoffEntry {
    pub consecutive_failures: u32,
    pub retry_after_ms: u64,
    pub quarantined: bool,
}

/// Process-local (non-persisted) sweep cursor and bounded poison-session
/// quarantine table shared across periodic cold terminal-cleanup sweeps.
///
/// The Session aggregate remains the sole authoritative queue; this table only
/// suppresses redundant remote I/O storms (such as pruned-ledger 503 loops)
/// while always re-probing after backoff expiry so fixes self-heal cleanly.
#[derive(Clone, Debug, Default)]
pub struct TerminalCleanupSweepState {
    pub cursor: Option<SessionId>,
    poison_backoff: BTreeMap<SessionId, PoisonBackoffEntry>,
}

impl TerminalCleanupSweepState {
    #[must_use]
    pub fn is_suppressed(&self, session_id: &SessionId, now_ms: u64) -> bool {
        self.poison_backoff
            .get(session_id)
            .is_some_and(|entry| now_ms < entry.retry_after_ms)
    }

    #[must_use]
    pub fn entry(&self, session_id: &SessionId) -> Option<PoisonBackoffEntry> {
        self.poison_backoff.get(session_id).copied()
    }

    #[must_use]
    pub fn quarantined_count(&self) -> usize {
        self.poison_backoff
            .values()
            .filter(|entry| entry.quarantined)
            .count()
    }

    #[must_use]
    pub fn tracked_count(&self) -> usize {
        self.poison_backoff.len()
    }

    pub fn record_success(&mut self, session_id: &SessionId) {
        self.poison_backoff.remove(session_id);
    }

    /// Record a cleanup failure and return the updated backoff entry.
    pub fn record_failure(
        &mut self,
        session_id: &SessionId,
        now_ms: u64,
        error_detail: &str,
    ) -> PoisonBackoffEntry {
        let prev = self
            .poison_backoff
            .get(session_id)
            .map_or(0, |entry| entry.consecutive_failures);
        let consecutive_failures = prev.saturating_add(1);
        let is_pruned_ledger = error_detail.contains(PRUNED_LEDGER_MISSING_MARKER);
        let (backoff_ms, quarantined) = if is_pruned_ledger {
            (PRUNED_LEDGER_BACKOFF_MS, true)
        } else if consecutive_failures >= POISON_QUARANTINE_THRESHOLD {
            let shift = (consecutive_failures - POISON_QUARANTINE_THRESHOLD).min(10);
            let delay = POISON_BASE_BACKOFF_MS
                .saturating_mul(1u64 << shift)
                .min(POISON_MAX_BACKOFF_MS);
            (delay, true)
        } else {
            (0, false)
        };
        let entry = PoisonBackoffEntry {
            consecutive_failures,
            retry_after_ms: now_ms.saturating_add(backoff_ms),
            quarantined,
        };
        if !self.poison_backoff.contains_key(session_id)
            && self.poison_backoff.len() >= MAX_POISON_BACKOFF_ENTRIES
        {
            // Evict the earliest-expiring entry to keep memory strictly bounded.
            if let Some(evict_key) = self
                .poison_backoff
                .iter()
                .min_by_key(|(_, value)| value.retry_after_ms)
                .map(|(key, _)| key.clone())
            {
                self.poison_backoff.remove(&evict_key);
            }
        }
        self.poison_backoff.insert(session_id.clone(), entry);
        entry
    }
}

/// The process-local projections a terminal recovery acts on, served by the
/// executor that installs them. Each method performs one named local effect;
/// the recovery decides which one and when.
#[async_trait::async_trait]
pub trait TerminalRecoveryProjections: Send + Sync {
    /// The installed projection a terminal lookup belongs to, observed before
    /// any Control I/O: its realization phase and its local Run controls.
    type Origin: Send + Sync;

    /// Capture the installed projection without installing a Session.
    /// `Ok(None)`: nothing is installed. An unreadable foreground record is an
    /// error, which refuses the whole recovery before any Control I/O.
    fn capture_terminal_origin(
        &self,
        session_id: &SessionId,
    ) -> Result<Option<Self::Origin>, RunError>;

    /// Retire this generation's completed terminal cleanup projection;
    /// `true` when one was retired.
    async fn retire_completed_terminal_projection(
        &self,
        session_id: &SessionId,
        lease: &SessionRealizationLease,
    ) -> Result<bool, RunError>;

    /// Signal the local Run controls captured in `origin`, if any.
    fn interrupt_origin_runs(&self, origin: &Self::Origin);

    /// Close and retire the projection only while its original phase still
    /// holds this generation (exact or monotonically renewed), signalling the
    /// Run controls captured at that close; a successor generation, a replaced
    /// phase or an absent projection is left untouched.
    async fn retire_origin_generation(
        &self,
        session_id: &SessionId,
        lease: &SessionRealizationLease,
        origin: &Self::Origin,
    ) -> Result<(), RunError>;

    /// Revoke the projection of an assignment another actor settled: it holds
    /// no ordinary Run authority.
    async fn revoke_settled_projection(&self, session_id: &SessionId) -> Result<(), RunError>;
}

/// The participants one terminal recovery runs over, given at the call: the
/// Control that owns the queue, the executor roles the terminal driver needs,
/// and the local projections.
pub struct TerminalRecoveryParticipants<'a, P: ?Sized> {
    pub control: &'a dyn SessionTerminalCleanupControl,
    pub realization: &'a dyn RealizationRuntime,
    pub effects: &'a dyn RealizationEffects,
    pub cleanup: &'a dyn TerminalCleanup,
    pub projections: &'a P,
}

impl<P: ?Sized> Clone for TerminalRecoveryParticipants<'_, P> {
    fn clone(&self) -> Self {
        *self
    }
}

impl<P: ?Sized> Copy for TerminalRecoveryParticipants<'_, P> {}

/// What one terminal reconciliation found.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum TerminalReconciliation {
    /// The terminal fence owns the projection: the drive ran, a completed
    /// projection was retired, or Control no longer knows the Session.
    Fenced,
    /// Another actor settled the assignment before this recovery observed it.
    SettledElsewhere,
}

/// Why one terminal recovery remained pending.
#[derive(Debug, thiserror::Error)]
pub enum TerminalRecoveryError {
    /// Control could not report the Session's terminal cleanup work.
    #[error("terminal cleanup control remained pending: {0}")]
    Control(SessionRealizationControlFailure),
    /// The terminal cleanup drive did not complete.
    #[error("terminal cleanup remained pending: {0}")]
    Drive(SessionRealizationDriveError),
    /// A process-local projection effect failed.
    #[error("{}", .0.message)]
    Projection(RunError),
    /// The claim cursor did not advance: an older Coordinator ignored it. The
    /// sweep never drives the same cleanup twice and retries after Control and
    /// Worker versions converge.
    #[error("terminal cleanup claim cursor did not advance")]
    ClaimCursorStalled,
    /// Control could not claim the next terminal cleanup assignment.
    #[error("cold Session terminal cleanup claim remained pending: {0}")]
    Claim(SessionRealizationControlFailure),
}

/// The first failure of a recovery sweep and the Session it belongs to
/// (`None` for a claim failure).
#[derive(Debug)]
pub struct TerminalRecoverySweepError {
    pub session_id: Option<SessionId>,
    pub error: TerminalRecoveryError,
}

impl std::fmt::Display for TerminalRecoverySweepError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match &self.session_id {
            Some(session_id) => write!(
                formatter,
                "Session `{session_id}` terminal cleanup remained pending: {}",
                self.error
            ),
            None => self.error.fmt(formatter),
        }
    }
}

impl std::error::Error for TerminalRecoverySweepError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(&self.error)
    }
}

/// Reconcile one assignment against the aggregate's terminal cleanup work.
///
/// Decision table (tests `terminal_cleanup_recovery::tests`):
/// | Rule | Control reports | completed projection retired | origin | Effect |
/// | R1 | work | - | - | drive it through the terminal driver; Fenced |
/// | R2 | no work | yes | - | Fenced |
/// | R3 | no work | no | - | SettledElsewhere |
/// | T1 | NotFound | yes | captured | signal the origin's Run controls; Fenced |
/// | T2 | NotFound | no | captured | retire the origin's generation if it still holds it; Fenced |
/// | T3 | NotFound | no | none | nothing; Fenced |
/// | R7 | another failure | - | - | Control error, no local effect |
///
/// A NotFound never interrupts by Session id: a successor may now serve that
/// same Session, so only the controls captured before the lookup (T1) or at
/// the generation's own close (T2) are signalled.
pub async fn reconcile_terminal_cleanup<P>(
    session_id: &SessionId,
    lease: &SessionRealizationLease,
    participants: TerminalRecoveryParticipants<'_, P>,
) -> Result<TerminalReconciliation, TerminalRecoveryError>
where
    P: TerminalRecoveryProjections + ?Sized,
{
    let projections = participants.projections;
    // A delayed NotFound belongs to this original lookup and physical
    // projection, so the origin is captured before the lookup.
    let origin = projections
        .capture_terminal_origin(session_id)
        .map_err(TerminalRecoveryError::Projection)?;
    match participants
        .control
        .terminal_cleanup_work(session_id, lease)
        .await
    {
        Ok(Some(_)) => {
            // The driver re-reads the closed action and owns installation,
            // effect ordering, receipt admission and acknowledgement.
            crate::drive_session_terminal_cleanup(
                session_id,
                lease,
                participants.control,
                participants.realization,
                participants.effects,
                participants.cleanup,
            )
            .await
            .map_err(TerminalRecoveryError::Drive)?;
            Ok(TerminalReconciliation::Fenced)
        }
        Ok(None) => {
            if projections
                .retire_completed_terminal_projection(session_id, lease)
                .await
                .map_err(TerminalRecoveryError::Projection)?
            {
                Ok(TerminalReconciliation::Fenced)
            } else {
                Ok(TerminalReconciliation::SettledElsewhere)
            }
        }
        Err(SessionRealizationControlFailure::NotFound) => {
            if projections
                .retire_completed_terminal_projection(session_id, lease)
                .await
                .map_err(TerminalRecoveryError::Projection)?
            {
                if let Some(origin) = &origin {
                    projections.interrupt_origin_runs(origin);
                }
            } else if let Some(origin) = &origin {
                projections
                    .retire_origin_generation(session_id, lease, origin)
                    .await
                    .map_err(TerminalRecoveryError::Projection)?;
            }
            Ok(TerminalReconciliation::Fenced)
        }
        Err(error) => Err(TerminalRecoveryError::Control(error)),
    }
}

/// Claim every currently discoverable terminal assignment for `target` and
/// reconcile at most [`MAX_CONCURRENT_TERMINAL_RECOVERIES`] Sessions at a
/// time, at most [`MAX_ASSIGNMENTS_PER_RECOVERY_SWEEP`] per sweep. A completed
/// Session admits the next claim without waiting for a slow sibling. The
/// claim is routing and ownership input; the driver alone installs the
/// aggregate's readback. This is the sole recovery selector for
/// exact-current continuation and expired-lease takeover; ordinary terminal
/// settlement stays on the initiating command path. The caller awaits the
/// whole sweep without imposing a timeout on its durable effects.
///
/// Decision table (tests `terminal_cleanup_recovery::tests`):
/// | Rule | Cause | Effect |
/// | S1 | claims until Control has none | each reconciled; count returned |
/// | S2 | more than the sweep bound | only the bound is claimed |
/// | S3 | more than the concurrency bound | at most that many in flight |
/// | S4 | the claim cursor does not advance | claiming stops; ClaimCursorStalled; claimed work finishes |
/// | S5 | a claim fails | claiming stops; Claim error; claimed work finishes |
/// | S6 | another actor settled an assignment | its projection is revoked |
/// | S7 | one Session fails | every claimed Session still runs; the first failure is returned with its Session |
/// | S8 | sweep hits bound behind failing head sessions | in-memory cursor advances past the last claimed Session so the next sweep reaches tail Sessions without starvation, then wraps to None on exhaustion |
pub async fn recover_terminal_cleanup_assignments<P>(
    target: SessionRealizationTarget,
    participants: TerminalRecoveryParticipants<'_, P>,
) -> Result<usize, TerminalRecoverySweepError>
where
    P: TerminalRecoveryProjections + ?Sized,
{
    let mut cursor = None;
    recover_terminal_cleanup_assignments_from_cursor(target, participants, &mut cursor).await
}

/// Starvation-free round-robin variant of [`recover_terminal_cleanup_assignments`].
/// Uses a process-local (non-persisted) cursor so a head-of-line prefix of
/// failing historical assignments cannot starve Sessions beyond
/// [`MAX_ASSIGNMENTS_PER_RECOVERY_SWEEP`].
pub async fn recover_terminal_cleanup_assignments_from_cursor<P>(
    target: SessionRealizationTarget,
    participants: TerminalRecoveryParticipants<'_, P>,
    cursor: &mut Option<SessionId>,
) -> Result<usize, TerminalRecoverySweepError>
where
    P: TerminalRecoveryProjections + ?Sized,
{
    let mut state = TerminalCleanupSweepState {
        cursor: cursor.take(),
        poison_backoff: BTreeMap::new(),
    };
    let result =
        recover_terminal_cleanup_assignments_with_state(target, participants, &mut state, 0).await;
    *cursor = state.cursor;
    result
}

/// Starvation-free and poison-quarantined recovery sweep.
///
/// Combines round-robin cursor progress with bounded per-Session exponential
/// backoff / quarantine so permanently failing Sessions (e.g. pruned historical
/// Create ledgers) cannot generate continuous 503 storms or waste sweep budget
/// ahead of healthy tail Sessions.
pub async fn recover_terminal_cleanup_assignments_with_state<P>(
    target: SessionRealizationTarget,
    participants: TerminalRecoveryParticipants<'_, P>,
    state: &mut TerminalCleanupSweepState,
    now_ms: u64,
) -> Result<usize, TerminalRecoverySweepError>
where
    P: TerminalRecoveryProjections + ?Sized,
{
    let mut recovered = 0;
    let mut scanned = 0;
    let max_scans = MAX_ASSIGNMENTS_PER_RECOVERY_SWEEP.saturating_mul(4);
    let mut first_error: Option<TerminalRecoverySweepError> = None;
    let mut claims_exhausted = false;
    let mut claim_errored = false;
    let mut after_session_id: Option<SessionId> = state.cursor.clone();
    let mut in_flight = futures_util::stream::FuturesUnordered::new();
    loop {
        while in_flight.len() < MAX_CONCURRENT_TERMINAL_RECOVERIES
            && recovered < MAX_ASSIGNMENTS_PER_RECOVERY_SWEEP
            && scanned < max_scans
            && !claims_exhausted
        {
            match participants
                .control
                .claim_next_terminal_cleanup(target.clone(), after_session_id.as_ref())
                .await
            {
                Ok(Some(assignment)) => {
                    if after_session_id
                        .as_ref()
                        .is_some_and(|previous| assignment.session_id <= *previous)
                    {
                        first_error.get_or_insert(TerminalRecoverySweepError {
                            session_id: None,
                            error: TerminalRecoveryError::ClaimCursorStalled,
                        });
                        claims_exhausted = true;
                        claim_errored = true;
                        continue;
                    }
                    after_session_id = Some(assignment.session_id.clone());
                    scanned += 1;
                    if state.is_suppressed(&assignment.session_id, now_ms) {
                        continue;
                    }
                    recovered += 1;
                    in_flight.push(async move {
                        let result = reconcile_terminal_cleanup(
                            &assignment.session_id,
                            &assignment.authority.lease,
                            participants,
                        )
                        .await;
                        (assignment.session_id, result)
                    });
                }
                Ok(None) => claims_exhausted = true,
                Err(error) => {
                    first_error.get_or_insert(TerminalRecoverySweepError {
                        session_id: None,
                        error: TerminalRecoveryError::Claim(error),
                    });
                    claims_exhausted = true;
                    claim_errored = true;
                }
            }
        }
        let Some((session_id, result)) = in_flight.next().await else {
            break;
        };
        let error = match result {
            Ok(TerminalReconciliation::Fenced) => {
                state.record_success(&session_id);
                continue;
            }
            Ok(TerminalReconciliation::SettledElsewhere) => {
                // Another actor completed the operation between claim and
                // poll; this projection has no ordinary Run authority.
                match participants
                    .projections
                    .revoke_settled_projection(&session_id)
                    .await
                {
                    Ok(()) => {
                        state.record_success(&session_id);
                        continue;
                    }
                    Err(error) => TerminalRecoveryError::Projection(error),
                }
            }
            Err(error) => error,
        };
        let detail = error.to_string();
        let entry = state.record_failure(&session_id, now_ms, &detail);
        if entry.quarantined {
            tracing::error!(
                session_id = %session_id,
                consecutive_failures = entry.consecutive_failures,
                retry_after_ms = entry.retry_after_ms,
                quarantined_sessions = state.quarantined_count(),
                %error,
                "cold Session terminal cleanup quarantined after repeated or permanent failure"
            );
        } else {
            // The sweep keeps its first failure, but another pending Session must
            // not hide this assignment's own cause from diagnostics.
            tracing::warn!(
                session_id = %session_id,
                consecutive_failures = entry.consecutive_failures,
                %error,
                "cold Session terminal cleanup assignment remained pending"
            );
        }
        first_error.get_or_insert(TerminalRecoverySweepError {
            session_id: Some(session_id),
            error,
        });
    }
    if first_error.is_none() || (claims_exhausted && !claim_errored) {
        state.cursor = None;
    } else if after_session_id.is_some() {
        state.cursor = after_session_id;
    }
    match first_error {
        Some(error) => Err(error),
        None => Ok(recovered),
    }
}

#[cfg(test)]
mod tests;
