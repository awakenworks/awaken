// @formal entrypoint session_realization.control_failure_disposition_and_current_owner_loss_are_total_exact_and_terminal_absorbing
//! Closed classification of a failed Session realization effect (ADR-0092).
//!
//! The realization driver reports a failed effect to Control and returns it to
//! the Worker, which projects it to a claim outcome. Both read this one
//! classification, so they cannot disagree about the same failure; the
//! Session aggregate's retry-budget decision for the report lives here too.

use crate::{FailSessionRealization, RunError, SessionRealizationControlDisposition};
use awaken_session_contract::{PersistedSession, SessionExecutionState};

/// One failed realization effect across projection and driver boundaries.
/// The provider's relative scheduling hint travels beside the unchanged
/// neutral error. It is not a lease, a new provisioning deadline or a retry
/// budget; classification remains [`effect_failure_disposition`].
#[derive(Debug, thiserror::Error)]
#[error("{error}")]
pub struct SessionRealizationEffectFailure {
    #[source]
    error: RunError,
    retry_after: Option<std::time::Duration>,
}

impl SessionRealizationEffectFailure {
    #[must_use]
    pub fn new(error: RunError, retry_after: Option<std::time::Duration>) -> Self {
        Self { error, retry_after }
    }

    #[must_use]
    pub fn run_error(&self) -> &RunError {
        &self.error
    }

    #[must_use]
    pub const fn retry_after(&self) -> Option<std::time::Duration> {
        self.retry_after
    }

    /// Charge only time the driver spent reporting this failure. No clock is
    /// read here and no Provider observation is reclassified; a spent hint is
    /// still present, as zero, so the existing pool immediately re-observes.
    #[must_use]
    pub fn after_wait(mut self, elapsed: std::time::Duration) -> Self {
        self.retry_after = retry_after_wait(self.retry_after, elapsed);
        self
    }
}

impl From<RunError> for SessionRealizationEffectFailure {
    fn from(error: RunError) -> Self {
        Self::new(error, None)
    }
}

impl From<SessionRealizationEffectFailure> for RunError {
    fn from(failure: SessionRealizationEffectFailure) -> Self {
        failure.error
    }
}

fn retry_after_wait(
    hint: Option<std::time::Duration>,
    elapsed: std::time::Duration,
) -> Option<std::time::Duration> {
    hint.map(|remaining| remaining.saturating_sub(elapsed))
}

#[cfg(kani)]
/// @obligation session_realization.control_failure_disposition_and_current_owner_loss_are_total_exact_and_terminal_absorbing
#[kani::proof]
fn driver_wait_never_extends_or_discards_the_original_retry_hint() {
    let duration = || std::time::Duration::new(kani::any(), kani::any::<u32>() % 1_000_000_000);
    let hint = kani::any::<bool>().then(duration);
    let elapsed = duration();
    let remaining = retry_after_wait(hint, elapsed);
    match (hint, remaining) {
        (None, None) => {}
        (Some(before), Some(after)) => {
            assert!(after <= before);
            assert_eq!(after, before.saturating_sub(elapsed));
            if elapsed >= before {
                assert!(after.is_zero());
            }
        }
        _ => unreachable!("waiting never changes hint presence"),
    }
}

/// Stable `RunError` code of a Transient environment failure: the provider
/// mechanism or a transitional state failed and an identical retry may clear.
pub const ENVIRONMENT_UNAVAILABLE_CODE: &str = "environment_unavailable";
/// Stable `RunError` code of an environment backend that had no room for the
/// request: nothing was realized and another Worker, a raised quota or a new
/// node may succeed.
pub const ENVIRONMENT_CAPACITY_UNAVAILABLE_CODE: &str = "environment_capacity_unavailable";
/// Stable `RunError` code of an Environment the provider still reports
/// provisioning before the provider's own deadline: no failure yet, so it
/// defers like a capacity refusal and spends no budget.
pub const ENVIRONMENT_PROVISIONING_CODE: &str = "environment_provisioning";
/// Stable `RunError` code of a Permanent environment failure: an identical
/// retry against the same provider cannot succeed.
pub const ENVIRONMENT_REJECTED_CODE: &str = "environment_rejected";

/// Stable `RunError` code when an Environment's original write-ahead Create,
/// Rebuild, or source closure has not yet settled (`MaterializationPending`).
pub const SESSION_ENVIRONMENT_MATERIALIZATION_PENDING_CODE: &str =
    "session_environment_materialization_pending";
/// Stable `RunError` code when an Environment receipt observed a stale
/// realization lease.
pub const SESSION_REALIZATION_STALE_CODE: &str = "session_realization_stale";
/// Stable `RunError` code when an Environment receipt observed a stale
/// projection revision or resource transition.
pub const SESSION_ENVIRONMENT_RECEIPT_STALE_CODE: &str = "session_environment_receipt_stale";
/// Stable `RunError` code of a provisioning wait with no provider deadline.
const SESSION_ENVIRONMENT_PROVISIONING_UNBOUNDED_CODE: &str = "session_environment_provisioning";
/// Stable `RunError` code of a provisioning wait observed at or after the
/// provider's deadline.
const SESSION_ENVIRONMENT_PROVISIONING_DEADLINE_ELAPSED_CODE: &str =
    "session_environment_provisioning_deadline_elapsed";

/// Default bounded realization retry budget shared across initial preparation,
/// recovery, and dispatch retry exhaustion. Paired with
/// [`transient_materialization_retry_backoff`] (15s -> 30s -> 60s -> 120s ->
/// 240s -> 480s -> 600s = 1,545s / 25m45s across 7 waits before attempt 8
/// exhausts), this survives real Kubernetes node autoscaling, pod eviction,
/// and rolling upgrades without dying prematurely while remaining strictly
/// bounded.
pub const DEFAULT_REALIZATION_RETRY_BUDGET: u32 = 8;

/// Base exponential backoff delay for transient Environment materialization
/// and capacity-wait retries (attempt 1 -> 15s).
pub const TRANSIENT_MATERIALIZATION_BACKOFF_BASE: std::time::Duration =
    std::time::Duration::from_secs(15);

/// Maximum per-attempt backoff delay for transient Environment materialization
/// and capacity-wait retries (10 minutes).
pub const TRANSIENT_MATERIALIZATION_BACKOFF_MAX: std::time::Duration =
    std::time::Duration::from_secs(600);

/// Whether `code` names a transient Environment materialization or capacity
/// wait that should use [`transient_materialization_retry_backoff`] instead of
/// short-burst millisecond retries.
#[must_use]
pub fn is_transient_materialization_code(code: &str) -> bool {
    matches!(
        code,
        SESSION_ENVIRONMENT_MATERIALIZATION_PENDING_CODE
            | ENVIRONMENT_UNAVAILABLE_CODE
            | SESSION_ENVIRONMENT_PROVISIONING_UNBOUNDED_CODE
            | SESSION_ENVIRONMENT_PROVISIONING_DEADLINE_ELAPSED_CODE
            | SESSION_ENVIRONMENT_RECEIPT_STALE_CODE
            | SESSION_REALIZATION_STALE_CODE
    )
}

/// Bounded exponential backoff for transient Environment materialization and
/// `Unavailable` retries: 15s -> 30s -> 60s -> 120s -> 240s -> 480s -> 600s.
///
/// Across [`DEFAULT_REALIZATION_RETRY_BUDGET`] (8 attempts = 7 inter-attempt
/// waits), cumulative wait is 1,545s (25m45s) — long enough to survive
/// Kubernetes node autoscaling and rolling upgrades while remaining strictly
/// bounded and overflow-free for all `attempt: u64`.
#[must_use]
pub const fn transient_materialization_retry_backoff(attempt: u64) -> std::time::Duration {
    let shift = if attempt <= 1 {
        0
    } else {
        let s = attempt - 1;
        if s > 31 { 31 } else { s as u32 }
    };
    let factor = 1_u64 << shift;
    let base_secs = TRANSIENT_MATERIALIZATION_BACKOFF_BASE.as_secs();
    let max_secs = TRANSIENT_MATERIALIZATION_BACKOFF_MAX.as_secs();
    let secs = match base_secs.checked_mul(factor) {
        Some(value) if value <= max_secs => value,
        _ => max_secs,
    };
    std::time::Duration::from_secs(secs)
}

/// Durable earliest retry timestamp (Unix ms) for a Session whose latest
/// realization failure was a transient materialization wait.
///
/// Uses the already-persisted `failed_at_unix_ms`, `last_error_code`, and
/// spent budget on `PersistedSession.realization_progress`, so all Workers
/// and co-located recovery sweeps obey the exact same bounded backoff schedule
/// without extra schema or state. Returns `None` when no transient
/// materialization failure is active or when the spent attempt count is 0
/// (e.g. a refunded capacity deferral).
#[must_use]
pub fn realization_retry_not_before_ms(session: &PersistedSession) -> Option<u64> {
    let progress = session.realization_progress();
    let failed_at = progress.failed_at_unix_ms()?;
    let code = progress.last_error_code()?;
    if !is_transient_materialization_code(code) {
        return None;
    }
    let spent = spent_realization_budget(session);
    if spent == 0 {
        return None;
    }
    let delay_ms = transient_materialization_retry_backoff(u64::from(spent)).as_millis() as u64;
    Some(failed_at.saturating_add(delay_ms))
}

/// Whether `session` is currently within its bounded transient materialization
/// retry backoff window at `now_ms`.
#[must_use]
pub fn is_realization_retry_deferred(session: &PersistedSession, now_ms: u64) -> bool {
    realization_retry_not_before_ms(session).is_some_and(|not_before| now_ms < not_before)
}

/// Stable `RunError` code of a Rebuild whose closed Environment source has
/// nothing to rebuild from (no live checkpoint, retained volume or
/// Repository). It is a state conflict (HTTP 409) that no retry can resolve.
pub const SESSION_ENVIRONMENT_REBUILD_SOURCE_UNAVAILABLE_CODE: &str =
    "session_environment_rebuild_source_unavailable";

/// Stable code of an MCP server connection failure (`awaken-session-mcp`).
const MCP_CONNECTION_FAILED_CODE: &str = "mcp_connection_failed";

/// Stable code of an MCP server connection failure on which the Session's
/// realization retry budget was spent: the Session failed terminally on it
/// and nothing retries it again.
pub const MCP_CONNECTION_EXHAUSTED_CODE: &str = "mcp_connection_exhausted";

/// The class code a realization failure keeps once it made the Session
/// terminal. A retryable effect whose retry budget is spent is no longer
/// "being retried"; only a class a client reads as retrying needs a spent
/// twin, every other code is already final.
///
/// | Rule | effect code | retries exhausted | recorded code |
/// |---|---|---|---|
/// | X1 | `mcp_connection_failed` | yes | `mcp_connection_exhausted` |
/// | X2 | `mcp_connection_failed` | no | `mcp_connection_failed` |
/// | X3 | any other | either | unchanged |
#[must_use]
pub fn terminal_realization_failure_code(code: &str, retries_exhausted: bool) -> &str {
    if retries_exhausted && code == MCP_CONNECTION_FAILED_CODE {
        MCP_CONNECTION_EXHAUSTED_CODE
    } else {
        code
    }
}

/// The closed set of permanent state-conflict codes. An ordinary `Conflict`
/// is a lost compare-and-swap race that a fresh read may win, so it retries;
/// a code listed here names a conflict with committed state that no retry can
/// change, so the Worker fails it once instead of spending its budget.
const PERMANENT_CONFLICT_CODES: &[&str] = &[
    SESSION_ENVIRONMENT_REBUILD_SOURCE_UNAVAILABLE_CODE,
    "session_terminal",
];

/// Whether `code` names a permanent state conflict rather than a lost race.
#[must_use]
pub fn is_permanent_conflict_code(code: &str) -> bool {
    PERMANENT_CONFLICT_CODES.contains(&code)
}

/// The Worker class of an Environment the provider still reports
/// provisioning. Waiting is no failure until the provider's deadline passes:
/// before it the request defers (`NotReady`, no budget); from it on, or with
/// no deadline because no owner progresses the wait, it is a failed attempt
/// (`Retryable` within the caller's budget). It is never terminal: a later
/// attempt may find the Environment ready, or re-provision it.
#[must_use]
pub fn provisioning_disposition(
    deadline: Option<&awaken_provisioning_contract::ProvisioningDeadline>,
) -> SessionRealizationControlDisposition {
    match deadline {
        Some(deadline) if deadline.is_pending() => SessionRealizationControlDisposition::NotReady,
        _ => SessionRealizationControlDisposition::Retryable,
    }
}

/// Whether `code` names a request-local "not yet" rather than a failure: a
/// capacity refusal, a provision within its deadline, or Control not ready.
#[must_use]
pub fn is_not_ready_code(code: &str) -> bool {
    matches!(
        code,
        ENVIRONMENT_CAPACITY_UNAVAILABLE_CODE
            | ENVIRONMENT_PROVISIONING_CODE
            | super::control_failure::SESSION_REALIZATION_NOT_READY_CODE
    )
}

/// Carry one provider failure across the environment realization boundary
/// with its disposition: Transient stays retryable, Permanent is terminal and
/// a capacity refusal keeps its own class.
#[must_use]
pub fn environment_effect_error(error: &awaken_provisioning_contract::SandboxError) -> RunError {
    use awaken_agent_contract::resilience::{Classify, Disposition};
    let message = error.to_string();
    if matches!(
        error,
        awaken_provisioning_contract::SandboxError::CapacityUnavailable(_)
    ) {
        return RunError::unavailable_classified(ENVIRONMENT_CAPACITY_UNAVAILABLE_CODE, message);
    }
    match error.disposition() {
        Disposition::Transient | Disposition::Quota { .. } => {
            RunError::unavailable_classified(ENVIRONMENT_UNAVAILABLE_CODE, message)
        }
        Disposition::Permanent | Disposition::StopRouting => {
            RunError::classified(ENVIRONMENT_REJECTED_CODE, message)
        }
    }
}

/// Whether `code` was produced by [`environment_effect_error`].
#[must_use]
pub fn is_environment_effect_code(code: &str) -> bool {
    matches!(
        code,
        ENVIRONMENT_UNAVAILABLE_CODE
            | ENVIRONMENT_CAPACITY_UNAVAILABLE_CODE
            | ENVIRONMENT_REJECTED_CODE
    )
}

/// The Worker effect class of one failed realization effect, by its typed
/// fault and stable code, never its message: a capacity refusal or a provision
/// within its deadline is `NotReady` (the request-local deferral that keeps
/// every retry budget); any other Unavailable fault, a state conflict and an
/// internal fault no producer classified are `Retryable` within the caller's
/// retry budget; a request fault, a classified internal fault and a permanent
/// state conflict ([`is_permanent_conflict_code`]) are `Terminal`. The exact
/// stale-lease conflict defers without changing its public Conflict status.
/// Other not-ready codes on non-Unavailable faults keep their fault class.
#[must_use]
pub fn effect_failure_disposition(error: &RunError) -> SessionRealizationControlDisposition {
    use awaken_runtime_contract::runs::RunErrorKind;
    match error.kind {
        RunErrorKind::Unavailable if is_not_ready_code(&error.code) => {
            SessionRealizationControlDisposition::NotReady
        }
        RunErrorKind::Conflict
            if error.code == super::control_failure::SESSION_REALIZATION_STALE_OWNERSHIP_CODE =>
        {
            SessionRealizationControlDisposition::NotReady
        }
        // An ordinary Conflict lost a race and may win on a fresh read; a
        // permanent conflict code conflicts with committed state for good.
        RunErrorKind::Conflict if is_permanent_conflict_code(&error.code) => {
            SessionRealizationControlDisposition::Terminal
        }
        RunErrorKind::Unavailable | RunErrorKind::Conflict => {
            SessionRealizationControlDisposition::Retryable
        }
        RunErrorKind::Internal if error.is_unclassified_internal() => {
            SessionRealizationControlDisposition::Retryable
        }
        RunErrorKind::Internal | RunErrorKind::BadRequest => {
            SessionRealizationControlDisposition::Terminal
        }
    }
}

/// The Session aggregate's decision for one exact, current realization
/// failure of initial realization or uncounted recovery/Run-free preparation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RealizationFailureOutcome {
    /// Keep the execution state and expire the lease; `refund_attempt` returns
    /// the attempt the lease's assignment counted (no environment was made).
    Retry { refund_attempt: bool },
    /// Enter the terminal realization failure.
    Absorb,
}

/// A not-ready report (a capacity refusal or a provision within its deadline)
/// never consumes budget and so never exhausts it; a not-ready flag on a
/// non-retryable report is malformed and fails closed.
const fn realization_failure_outcome(
    retryable: bool,
    not_ready: bool,
    execution: SessionExecutionState,
    attempts: u32,
    budget: u32,
) -> Result<RealizationFailureOutcome, &'static str> {
    if not_ready && !retryable {
        return Err("a not-ready failure must be retryable");
    }
    // Only an assignment in Preparing or Activating counted an attempt.
    let assignment_counted = matches!(
        execution,
        SessionExecutionState::Preparing | SessionExecutionState::Activating
    );
    Ok(if not_ready {
        RealizationFailureOutcome::Retry {
            refund_attempt: assignment_counted && attempts > 0,
        }
    } else if retryable && attempts < budget {
        RealizationFailureOutcome::Retry {
            refund_attempt: false,
        }
    } else {
        RealizationFailureOutcome::Absorb
    })
}

impl FailSessionRealization {
    /// The report for one failed effect: its retry class and whether it was a
    /// request-local "not yet", from [`effect_failure_disposition`].
    #[must_use]
    pub fn for_effect(
        session_id: crate::SessionId,
        lease: crate::SessionRealizationLease,
        prepared_resource_revision: Option<u64>,
        source_run_id: Option<awaken_agent_contract::agent::run::Id>,
        error: &RunError,
    ) -> Self {
        let disposition = effect_failure_disposition(error);
        Self {
            session_id,
            lease,
            prepared_resource_revision,
            retryable: disposition != SessionRealizationControlDisposition::Terminal,
            not_ready: disposition == SessionRealizationControlDisposition::NotReady,
            source_run_id,
            reason: error.to_string(),
            code: Some(error.code.clone()),
        }
    }

    /// The class code Control records for this failure: the effect's own
    /// code, or its spent-budget class when this retryable failure made the
    /// Session terminal ([`terminal_realization_failure_code`]).
    #[must_use]
    pub fn recorded_code(&self, made_terminal: bool) -> Option<String> {
        self.code.as_deref().map(|code| {
            terminal_realization_failure_code(code, made_terminal && self.retryable).to_owned()
        })
    }

    /// Classify the current root without mutating its compatible DTO. The
    /// controlled aggregate applies any counted-attempt refund separately.
    ///
    /// P1: callers can inspect the immutable plan. Persisted mutation remains
    /// with the aggregate's existing checked assignment operation and root CAS.
    ///
    /// ```
    /// use awaken_session_execution_contract::{
    ///     FailSessionRealization, RealizationFailureOutcome, SessionRealizationControlFailure,
    /// };
    /// use awaken_session_contract::PersistedSession;
    /// fn observe(command: &FailSessionRealization, session: &PersistedSession)
    ///     -> Result<RealizationFailureOutcome, SessionRealizationControlFailure>
    /// {
    ///     command.initial_realization_failure_plan(session, 3)
    /// }
    /// ```
    ///
    /// P2: the former mutable DTO shortcut is unavailable. This paired negative
    /// case uses the same valid public types as P1, so import errors cannot
    /// masquerade as closure. Other snapshot replacement paths remain outside
    /// this bounded removal; field encapsulation is checked separately.
    ///
    /// ```compile_fail,E0599
    /// use awaken_session_execution_contract::FailSessionRealization;
    /// use awaken_session_contract::PersistedSession;
    /// fn bypass(command: &FailSessionRealization, session: &mut PersistedSession) {
    ///     let _ = command.retries_initial_realization(session, 3);
    /// }
    /// ```
    pub fn initial_realization_failure_plan(
        &self,
        session: &PersistedSession,
        budget: u32,
    ) -> Result<RealizationFailureOutcome, crate::SessionRealizationControlFailure> {
        realization_failure_outcome(
            self.retryable,
            self.not_ready,
            session.execution,
            spent_realization_budget(session),
            budget,
        )
        .map_err(|reason| crate::SessionRealizationControlFailure::Invalid(reason.into()))
    }
}

/// The budget an assignment has spent: counted claims for an initial
/// (Preparing/Activating) realization, otherwise the consecutive failed
/// effects of uncounted recovery or Run-free assignments, which the caller
/// records before planning. Recovery claims never count, so without this a
/// recovery whose effect always fails would be re-claimed forever.
fn spent_realization_budget(session: &PersistedSession) -> u32 {
    let progress = session.realization_progress();
    spent_budget(
        session.execution,
        progress.attempts(),
        progress.uncounted_failures(),
    )
}

const fn spent_budget(
    execution: SessionExecutionState,
    attempts: u32,
    uncounted_failures: u32,
) -> u32 {
    if matches!(
        execution,
        SessionExecutionState::Preparing | SessionExecutionState::Activating
    ) {
        attempts
    } else {
        uncounted_failures
    }
}

const fn run_free_exhausted(
    retryable: bool,
    not_ready: bool,
    uncounted_failures: u32,
    budget: u32,
) -> bool {
    !retryable || (!not_ready && uncounted_failures >= budget)
}

impl FailSessionRealization {
    /// Apply this failure's bounded-retry bookkeeping to the Session before
    /// the budget is planned: count it when its assignment counted no initial
    /// attempt (Run-free preparation, Running/Rescheduling recovery), and, for
    /// an Idle Session whose Run-free preparation is exhausted, fail exactly
    /// the Active generations whose publication was never acknowledged. Those
    /// generations are the demand that re-selects the Session on every poll;
    /// acknowledged (serving) generations are retained unchanged.
    pub fn record_bounded_failure(
        &self,
        session: &mut awaken_session_contract::SessionAggregate,
        budget: u32,
    ) -> Result<(), crate::SessionRealizationControlFailure> {
        let unavailable = |error: &dyn std::fmt::Display| {
            crate::SessionRealizationControlFailure::Unavailable(error.to_string())
        };
        session
            .assignment()
            .note_uncounted_failure(self.not_ready)
            .map_err(|error| unavailable(&error))?;
        if session.execution == SessionExecutionState::Idle
            && self.run_free_preparation_exhausted(session, budget)
        {
            session
                .mcp()
                .fail_unpublished_generations(self.reason.clone())
                .map_err(|error| unavailable(&error))?;
        }
        Ok(())
    }

    /// Whether an Idle Session's Run-free preparation may not be retried
    /// again: a terminal effect failure, or a retryable one that has spent the
    /// realization budget. A not-ready deferral never exhausts it. The caller
    /// then fails the unacknowledged MCP generations that keep demanding it.
    ///
    /// | retryable | not-ready | uncounted failures | exhausted |
    /// |-----------|-----------|--------------------|-----------|
    /// | false     | -         | any                | true      |
    /// | true      | true      | any                | false     |
    /// | true      | false     | < budget           | false     |
    /// | true      | false     | >= budget          | true      |
    #[must_use]
    pub fn run_free_preparation_exhausted(&self, session: &PersistedSession, budget: u32) -> bool {
        run_free_exhausted(
            self.retryable,
            self.not_ready,
            session.realization_progress().uncounted_failures(),
            budget,
        )
    }
}

#[cfg(kani)]
fn symbolic_execution() -> SessionExecutionState {
    match kani::any::<u8>() % 7 {
        0 => SessionExecutionState::Preparing,
        1 => SessionExecutionState::Activating,
        2 => SessionExecutionState::ActivationFailed,
        3 => SessionExecutionState::Running,
        4 => SessionExecutionState::Rescheduling,
        5 => SessionExecutionState::Idle,
        _ => SessionExecutionState::Terminated,
    }
}

#[cfg(kani)]
/// @obligation session_realization.control_failure_disposition_and_current_owner_loss_are_total_exact_and_terminal_absorbing
#[kani::proof]
fn uncounted_failures_bound_recovery_and_run_free_preparation() {
    // For every execution, count and budget: an uncounted assignment spends
    // its consecutive failures, so a retryable non-deferred failure at or
    // above the budget always absorbs, and a deferral never exhausts.
    let execution = symbolic_execution();
    let attempts: u32 = kani::any();
    let failures: u32 = kani::any();
    let budget: u32 = kani::any();
    let spent = spent_budget(execution, attempts, failures);
    let counted = matches!(
        execution,
        SessionExecutionState::Preparing | SessionExecutionState::Activating
    );
    assert!(spent == if counted { attempts } else { failures });
    if !counted && failures >= budget {
        assert!(
            realization_failure_outcome(true, false, execution, spent, budget)
                == Ok(RealizationFailureOutcome::Absorb)
        );
        assert!(run_free_exhausted(true, false, failures, budget));
    }
    assert!(!run_free_exhausted(true, true, failures, budget));
    assert!(run_free_exhausted(false, false, failures, budget));
}

#[cfg(kani)]
/// @obligation session_realization.control_failure_disposition_and_current_owner_loss_are_total_exact_and_terminal_absorbing
#[kani::proof]
fn capacity_failures_never_consume_or_exhaust_the_realization_budget() {
    let retryable: bool = kani::any();
    let capacity: bool = kani::any();
    let execution = symbolic_execution();
    let attempts: u32 = kani::any();
    let budget: u32 = kani::any();
    let counted = matches!(
        execution,
        SessionExecutionState::Preparing | SessionExecutionState::Activating
    );
    match realization_failure_outcome(retryable, capacity, execution, attempts, budget) {
        Err(_) => assert!(capacity && !retryable),
        Ok(RealizationFailureOutcome::Retry { refund_attempt }) => {
            assert!(retryable);
            assert_eq!(refund_attempt, capacity && counted && attempts > 0);
            assert!(capacity || attempts < budget);
        }
        Ok(RealizationFailureOutcome::Absorb) => {
            assert!(!capacity);
            assert!(!retryable || attempts >= budget);
        }
    }
}

#[cfg(kani)]
/// @obligation session_realization.control_failure_disposition_and_current_owner_loss_are_total_exact_and_terminal_absorbing
#[kani::proof]
fn transient_materialization_backoff_is_bounded_monotonic_and_overflow_free() {
    let attempt: u64 = kani::any();
    let delay = transient_materialization_retry_backoff(attempt);
    let next = transient_materialization_retry_backoff(attempt.saturating_add(1));
    assert!(delay >= TRANSIENT_MATERIALIZATION_BACKOFF_BASE);
    assert!(delay <= TRANSIENT_MATERIALIZATION_BACKOFF_MAX);
    assert!(next >= delay);
    if attempt >= 7 {
        assert_eq!(delay, TRANSIENT_MATERIALIZATION_BACKOFF_MAX);
    }
}

#[cfg(kani)]
/// @obligation session_realization.control_failure_disposition_and_current_owner_loss_are_total_exact_and_terminal_absorbing
#[kani::proof]
fn provisioning_defers_only_before_the_providers_deadline() {
    use awaken_provisioning_contract::ProvisioningDeadline;
    // The u16 instant domain keeps the expiry law's millisecond-to-instant
    // conversion tractable, as the realization lease harnesses do; the
    // comparison it decides does not depend on magnitude.
    let deadline_ms = u64::from(kani::any::<u16>());
    let observed_ms = u64::from(kani::any::<u16>());
    let known: bool = kani::any();
    let reading = ProvisioningDeadline::new(deadline_ms, observed_ms);
    match provisioning_disposition(known.then_some(&reading)) {
        SessionRealizationControlDisposition::NotReady => {
            // A deferral needs a known deadline still ahead of the reading.
            assert!(known && observed_ms < deadline_ms);
        }
        SessionRealizationControlDisposition::Retryable => {
            assert!(!known || observed_ms >= deadline_ms);
        }
        SessionRealizationControlDisposition::Terminal => {
            panic!("a provisioning wait is never terminal")
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_spent_retryable_failure_records_its_terminal_class() {
        // Rows X1-X3 of `terminal_realization_failure_code`, and the class a
        // report records through `FailSessionRealization::recorded_code`:
        // the spent twin only when a retryable report made the Session
        // terminal; a terminal-class or retried report keeps its own code.
        assert_eq!(
            terminal_realization_failure_code("mcp_connection_failed", true),
            MCP_CONNECTION_EXHAUSTED_CODE,
            "X1"
        );
        assert_eq!(
            terminal_realization_failure_code("mcp_connection_failed", false),
            "mcp_connection_failed",
            "X2"
        );
        for exhausted in [false, true] {
            for code in [
                "mcp_authentication_failed",
                "environment_unavailable",
                "internal",
            ] {
                assert_eq!(
                    terminal_realization_failure_code(code, exhausted),
                    code,
                    "X3"
                );
            }
        }
        let report = |error: &RunError| {
            FailSessionRealization::for_effect(
                "session".into(),
                crate::SessionRealizationLease {
                    owner: "worker".into(),
                    runtime_incarnation: "worker:1".into(),
                    epoch: 1,
                    expires_at_unix_ms: 1,
                },
                None,
                None,
                error,
            )
        };
        let unreachable = report(&RunError::unavailable_classified(
            "mcp_connection_failed",
            "mcp server `offline`: connection refused",
        ));
        assert_eq!(
            unreachable.recorded_code(true).as_deref(),
            Some(MCP_CONNECTION_EXHAUSTED_CODE),
            "made terminal after its budget"
        );
        assert_eq!(
            unreachable.recorded_code(false).as_deref(),
            Some("mcp_connection_failed"),
            "retried"
        );
        let rejected = report(&RunError::classified(
            "mcp_connection_failed",
            "a terminal-class report of the same code",
        ));
        assert_eq!(
            rejected.recorded_code(true).as_deref(),
            Some("mcp_connection_failed"),
            "a non-retryable report spent no retry budget"
        );
        let mut legacy = unreachable;
        legacy.code = None;
        assert_eq!(
            legacy.recorded_code(true),
            None,
            "an older Worker reports no class"
        );
    }

    #[test]
    fn uncounted_recovery_and_run_free_failures_spend_the_same_budget() {
        // Causes: C1 execution (counted Preparing/Activating vs uncounted
        // Idle/Running/Rescheduling); C2 retryable; C3 not-ready deferral;
        // C4 spent count against a budget of 3.
        // S-rows (spent budget): S1 counted executions read the counted
        // attempts; S2 every other execution reads the consecutive uncounted
        // failures, so a recovery claim that never counts is still bounded.
        // O-rows (Running recovery outcome through the existing budget law):
        // O1 retryable below budget -> Retry; O2 retryable at budget -> Absorb;
        // O3 not-ready at any count -> Retry (no consumption); O4 terminal ->
        // Absorb. X-rows (Idle Run-free exhaustion): X1 terminal -> exhausted;
        // X2 not-ready -> never exhausted; X3 retryable below budget -> not;
        // X4 retryable at or above budget -> exhausted.
        use SessionExecutionState::{
            Activating, ActivationFailed, Idle, Preparing, Rescheduling, Running, Terminated,
        };
        for execution in [Preparing, Activating] {
            assert_eq!(spent_budget(execution, 2, 9), 2, "S1 {execution:?}");
        }
        for execution in [Idle, Running, Rescheduling, ActivationFailed, Terminated] {
            assert_eq!(spent_budget(execution, 2, 9), 9, "S2 {execution:?}");
        }
        let running = |retryable, not_ready, failures| {
            realization_failure_outcome(
                retryable,
                not_ready,
                Running,
                spent_budget(Running, 1, failures),
                3,
            )
            .unwrap()
        };
        let retry = RealizationFailureOutcome::Retry {
            refund_attempt: false,
        };
        assert_eq!(running(true, false, 1), retry, "O1");
        assert_eq!(running(true, false, 2), retry, "O1");
        assert_eq!(
            running(true, false, 3),
            RealizationFailureOutcome::Absorb,
            "O2"
        );
        assert_eq!(running(true, true, u32::MAX), retry, "O3");
        assert_eq!(
            running(false, false, 0),
            RealizationFailureOutcome::Absorb,
            "O4"
        );
        for failures in [0, 1, 3, u32::MAX] {
            assert!(
                run_free_exhausted(false, false, failures, 3),
                "X1 {failures}"
            );
            assert!(
                !run_free_exhausted(true, true, failures, 3),
                "X2 {failures}"
            );
        }
        assert!(!run_free_exhausted(true, false, 2, 3), "X3");
        assert!(run_free_exhausted(true, false, 3, 3), "X4");
        assert!(run_free_exhausted(true, false, 4, 3), "X4");
    }

    #[test]
    fn effect_failures_classify_by_fault_and_code_and_report_capacity() {
        // Causes: C1 the effect's fault (Unavailable / Conflict / Internal /
        // BadRequest); C2 its code is the capacity code; C3 an Internal code is
        // the unclassified one. Effects: E1 the Worker disposition; E2 the
        // FailSessionRealization (retryable, not_ready).
        // | Rule | C1 | C2 | E1 | E2 |
        // | F1 | Unavailable | yes (capacity or provisioning) | NotReady | (true, true) |
        // | F2 | Unavailable | no | Retryable | (true, false) |
        // | F4 | Conflict / unclassified Internal (C3) | no | Retryable | (true, false) |
        // | F3 | classified Internal/BadRequest | any | Terminal | (false, false) |
        // | F5 | Conflict with a permanent conflict code | no | Terminal | (false, false) |
        use awaken_provisioning_contract::SandboxError;
        let capacity =
            environment_effect_error(&SandboxError::capacity_unavailable("exceeded quota"));
        let rows = [
            (
                "F1",
                capacity,
                SessionRealizationControlDisposition::NotReady,
                (true, true),
            ),
            (
                "F1",
                RunError::unavailable_classified(ENVIRONMENT_PROVISIONING_CODE, "provisioning"),
                SessionRealizationControlDisposition::NotReady,
                (true, true),
            ),
            (
                "F2",
                environment_effect_error(&SandboxError::timeout("t")),
                SessionRealizationControlDisposition::Retryable,
                (true, false),
            ),
            (
                "F2",
                RunError::unavailable("u"),
                SessionRealizationControlDisposition::Retryable,
                (true, false),
            ),
            (
                "F4",
                RunError::conflict("raced"),
                SessionRealizationControlDisposition::Retryable,
                (true, false),
            ),
            (
                "F4",
                RunError::internal("unknown"),
                SessionRealizationControlDisposition::Retryable,
                (true, false),
            ),
            (
                "F5",
                RunError::conflict_classified(
                    SESSION_ENVIRONMENT_REBUILD_SOURCE_UNAVAILABLE_CODE,
                    "closed source, nothing to rebuild from",
                ),
                SessionRealizationControlDisposition::Terminal,
                (false, false),
            ),
            (
                "F3",
                environment_effect_error(&SandboxError::unauthorized("u")),
                SessionRealizationControlDisposition::Terminal,
                (false, false),
            ),
            (
                "F3",
                RunError::classified(ENVIRONMENT_CAPACITY_UNAVAILABLE_CODE, "mislabelled"),
                SessionRealizationControlDisposition::Terminal,
                (false, false),
            ),
            (
                "F3",
                RunError::bad_request_classified(ENVIRONMENT_CAPACITY_UNAVAILABLE_CODE, "bad"),
                SessionRealizationControlDisposition::Terminal,
                (false, false),
            ),
        ];
        let lease = crate::SessionRealizationLease {
            owner: "worker".into(),
            runtime_incarnation: "worker/1".into(),
            epoch: 1,
            expires_at_unix_ms: 1,
        };
        for (rule, error, disposition, report) in rows {
            assert_eq!(effect_failure_disposition(&error), disposition, "{rule}");
            let command =
                FailSessionRealization::for_effect("s".into(), lease.clone(), None, None, &error);
            assert_eq!((command.retryable, command.not_ready), report, "{rule}");
            assert_eq!(command.reason, error.to_string(), "{rule}");
            assert!(
                is_environment_effect_code(&error.code)
                    == [
                        ENVIRONMENT_UNAVAILABLE_CODE,
                        ENVIRONMENT_CAPACITY_UNAVAILABLE_CODE,
                        ENVIRONMENT_REJECTED_CODE
                    ]
                    .contains(&error.code.as_str()),
                "{rule}"
            );
        }
    }

    #[test]
    fn a_provisioning_wait_defers_only_before_the_providers_deadline() {
        // Decision table: C1 the provider gave a deadline; C2 the observation
        // is before / at / after it. Effect: the Worker class.
        // | Rule | C1 | C2 | class |
        // | V1 | no (no owner progresses the wait, or a legacy observation) | - | Retryable |
        // | V2 | yes | before | NotReady (no budget) |
        // | V3 | yes | at or after | Retryable (spends the budget) |
        // Never Terminal: a later attempt may find it ready or re-provision.
        use awaken_provisioning_contract::ProvisioningDeadline;
        for (rule, deadline, class) in [
            ("V1", None, SessionRealizationControlDisposition::Retryable),
            (
                "V2",
                Some(ProvisioningDeadline::new(10_000, 9_999)),
                SessionRealizationControlDisposition::NotReady,
            ),
            (
                "V3",
                Some(ProvisioningDeadline::new(10_000, 10_000)),
                SessionRealizationControlDisposition::Retryable,
            ),
            (
                "V3",
                Some(ProvisioningDeadline::new(10_000, 60_000)),
                SessionRealizationControlDisposition::Retryable,
            ),
        ] {
            assert_eq!(provisioning_disposition(deadline.as_ref()), class, "{rule}");
        }
    }

    #[test]
    fn effect_failure_disposition_is_exhaustive_over_fault_and_code() {
        // Exhaustive decision table over the classification's whole input
        // domain that matters: every RunErrorKind x {each stable environment
        // code, the unclassified internal code, a foreign code}. Oracle derived
        // from the row, not the table: only Unavailable + capacity code defers;
        // any other Unavailable, ordinary Conflict and an Internal fault carrying
        // the unclassified code retry; stale-lease Conflict defers; BadRequest and a classified Internal fault
        // are terminal whatever the code; a Conflict carrying a permanent
        // conflict code is terminal (no retry changes committed state).
        use awaken_runtime_contract::runs::RunErrorKind;
        use awaken_runtime_contract::runs::error::UNCLASSIFIED_INTERNAL_CODE;
        for kind in [
            RunErrorKind::Unavailable,
            RunErrorKind::Internal,
            RunErrorKind::BadRequest,
            RunErrorKind::Conflict,
        ] {
            for code in [
                ENVIRONMENT_CAPACITY_UNAVAILABLE_CODE,
                ENVIRONMENT_PROVISIONING_CODE,
                super::super::control_failure::SESSION_REALIZATION_NOT_READY_CODE,
                super::super::control_failure::SESSION_REALIZATION_STALE_OWNERSHIP_CODE,
                ENVIRONMENT_UNAVAILABLE_CODE,
                ENVIRONMENT_REJECTED_CODE,
                UNCLASSIFIED_INTERNAL_CODE,
                SESSION_ENVIRONMENT_REBUILD_SOURCE_UNAVAILABLE_CODE,
                awaken_lease_contract::fence::EpochIntegrityViolation::CODE,
                "unavailable",
                "conflict",
                "",
            ] {
                let error = RunError {
                    message: "m".into(),
                    kind,
                    code: code.into(),
                };
                let capacity = code == ENVIRONMENT_CAPACITY_UNAVAILABLE_CODE
                    || code == ENVIRONMENT_PROVISIONING_CODE
                    || code == super::super::control_failure::SESSION_REALIZATION_NOT_READY_CODE;
                let unclassified = code == UNCLASSIFIED_INTERNAL_CODE;
                let permanent_conflict = kind == RunErrorKind::Conflict
                    && code == SESSION_ENVIRONMENT_REBUILD_SOURCE_UNAVAILABLE_CODE;
                let stale_owner = kind == RunErrorKind::Conflict
                    && code
                        == super::super::control_failure::SESSION_REALIZATION_STALE_OWNERSHIP_CODE;
                let expected = match (kind, capacity, unclassified) {
                    _ if permanent_conflict => SessionRealizationControlDisposition::Terminal,
                    _ if stale_owner => SessionRealizationControlDisposition::NotReady,
                    (RunErrorKind::Unavailable, true, _) => {
                        SessionRealizationControlDisposition::NotReady
                    }
                    (RunErrorKind::Unavailable | RunErrorKind::Conflict, _, _)
                    | (RunErrorKind::Internal, _, true) => {
                        SessionRealizationControlDisposition::Retryable
                    }
                    (RunErrorKind::Internal | RunErrorKind::BadRequest, _, _) => {
                        SessionRealizationControlDisposition::Terminal
                    }
                };
                assert_eq!(
                    effect_failure_disposition(&error),
                    expected,
                    "{kind:?} {code}"
                );
            }
        }
    }

    #[test]
    fn conflict_and_unclassified_internal_retry_until_the_realization_budget_is_spent() {
        // Decision table: C1 the failed effect's fault (state conflict /
        // unclassified internal / classified internal / request fault);
        // C2 the Session's counted attempts against the realization retry
        // budget. Effect: the aggregate's outcome for the reported failure.
        // | Rule | C1 | C2 | outcome |
        // | E1 | conflict / unclassified internal | remaining | Retry, no refund |
        // | E2 | conflict / unclassified internal | exhausted | Absorb |
        // | E3 | classified internal / request fault | remaining | Absorb |
        // | E4 | lease-generation integrity (Work lease Run projection, or the
        //        Session realization lease Control projection) | none spent |
        //        Absorb: the first failure ends the loop, attempt count 1 |
        // The report is built from the error exactly as the driver builds it.
        let budget = 3;
        let lease = crate::SessionRealizationLease {
            owner: "worker".into(),
            runtime_incarnation: "worker/1".into(),
            epoch: 1,
            expires_at_unix_ms: 1,
        };
        let retry = Ok(RealizationFailureOutcome::Retry {
            refund_attempt: false,
        });
        let absorb = Ok(RealizationFailureOutcome::Absorb);
        let rows = [
            ("E1", RunError::conflict("raced"), 2, retry),
            ("E1", RunError::internal("unknown"), 0, retry),
            ("E2", RunError::conflict("raced"), 3, absorb),
            ("E2", RunError::internal("unknown"), 3, absorb),
            (
                "E3",
                RunError::classified("session_realization_invariant_violated", "broken"),
                0,
                absorb,
            ),
            ("E3", RunError::bad_request("bad"), 0, absorb),
            (
                "E4 Work lease",
                RunError::classified(
                    awaken_lease_contract::fence::EpochIntegrityViolation::CODE,
                    "Work lease: lease_generation_integrity_violated: a granted lease carries epoch 0",
                ),
                0,
                absorb,
            ),
            (
                "E4 Session realization lease",
                crate::SessionRealizationControlFailure::from(
                    awaken_lease_contract::fence::EpochIntegrityViolation::Exhausted,
                )
                .into(),
                0,
                absorb,
            ),
        ];
        for (rule, error, attempts, expected) in rows {
            let report =
                FailSessionRealization::for_effect("s".into(), lease.clone(), None, None, &error);
            assert!(!report.not_ready, "{rule}");
            for execution in [
                SessionExecutionState::Preparing,
                SessionExecutionState::Running,
            ] {
                assert_eq!(
                    realization_failure_outcome(
                        report.retryable,
                        report.not_ready,
                        execution,
                        attempts,
                        budget,
                    ),
                    expected,
                    "{rule} {execution:?}"
                );
            }
        }
    }

    #[test]
    fn capacity_failures_retry_without_consuming_and_others_keep_the_budget() {
        // Causes: C1 retryable; C2 capacity refusal (ADR-0092); C3 the lease's
        // assignment counted an attempt; C4 attempts below/at the budget.
        // Effects: E1 retry keeping the attempt; E2 retry refunding it; E3
        // absorb; E4 reject a malformed report.
        // | Rule | C1 | C2 | C3 | C4 | effect |
        // | B1 | yes | no | any | below | E1 |
        // | B2 | yes | no | any | at | E3 |
        // | B3 | no | no | any | any | E3 |
        // | B4 | yes | yes | yes | any (>0) | E2, even at/over budget |
        // | B5 | yes | yes | no | any | E1 (nothing was counted) |
        // | B6 | yes | yes | yes | 0 | E1 (never underflows) |
        // | B7 | no | yes | any | any | E4 fail closed |
        // C3 counted: Preparing/Activating; not counted: Running.
        use SessionExecutionState::{Activating, Preparing, Running};
        let budget = 3;
        let retry = |refund_attempt| Ok(RealizationFailureOutcome::Retry { refund_attempt });
        let absorb = Ok(RealizationFailureOutcome::Absorb);
        let malformed = Err("a not-ready failure must be retryable");
        let rows = [
            ("B1", true, false, Preparing, 2, retry(false)),
            ("B1", true, false, Running, 0, retry(false)),
            ("B2", true, false, Activating, 3, absorb),
            ("B3", false, false, Preparing, 0, absorb),
            ("B3", false, false, Running, 3, absorb),
            ("B4", true, true, Preparing, 1, retry(true)),
            ("B4", true, true, Activating, 3, retry(true)),
            ("B4", true, true, Preparing, u32::MAX, retry(true)),
            ("B5", true, true, Running, 3, retry(false)),
            ("B6", true, true, Preparing, 0, retry(false)),
            ("B7", false, true, Preparing, 1, malformed),
        ];
        for (rule, retryable, capacity, execution, attempts, expected) in rows {
            assert_eq!(
                realization_failure_outcome(retryable, capacity, execution, attempts, budget),
                expected,
                "{rule}"
            );
        }
    }
    #[test]
    fn effect_error_payload_keeps_classification_and_only_shortens_its_hint() {
        // Cause/effect table E1-E4. C1 neutral error kind/code spans the
        // existing NotReady/Retryable/Terminal partitions; C2 hint is absent,
        // zero or positive; C3 reporting wait is below/equal/above the hint.
        // E1 !C2 => None; E2 Some(h)+wait<h => Some(h-wait);
        // E3 Some(h)+wait>=h => Some(0), never discarded; E4 every C1/C2/C3
        // keeps the exact kind/code/message and original classification.
        // The Kani harness exhausts duration arithmetic; these rows prove the
        // real error payload and its neutral projection compose with it.
        use std::time::Duration as D;
        let errors: [fn() -> RunError; 8] = [
            || RunError::unavailable_classified(ENVIRONMENT_PROVISIONING_CODE, "original"),
            || RunError::unavailable_classified(ENVIRONMENT_CAPACITY_UNAVAILABLE_CODE, "original"),
            || {
                RunError::unavailable_classified(
                    super::super::control_failure::SESSION_REALIZATION_NOT_READY_CODE,
                    "original",
                )
            },
            || RunError::unavailable("original"),
            || RunError::conflict("original"),
            || RunError::internal("original"),
            || RunError::classified("classified", "original"),
            || RunError::bad_request("original"),
        ];
        for error in errors {
            for hint in [None, Some(D::ZERO), Some(D::from_secs(5)), Some(D::MAX)] {
                for wait in [
                    D::ZERO,
                    D::from_secs(2),
                    D::from_secs(5),
                    D::from_secs(8),
                    D::MAX,
                ] {
                    let original = error();
                    let expected = (
                        original.kind,
                        original.code.clone(),
                        original.message.clone(),
                        effect_failure_disposition(&original),
                    );
                    let failure =
                        SessionRealizationEffectFailure::new(original, hint).after_wait(wait);
                    assert_eq!(
                        failure.retry_after(),
                        hint.map(|h| h.saturating_sub(wait)),
                        "E1-E3"
                    );
                    assert_eq!(
                        effect_failure_disposition(failure.run_error()),
                        expected.3,
                        "E4 class"
                    );
                    let projected =
                        RunError::from(super::super::SessionRealizationDriveError::Effect(failure));
                    assert_eq!(
                        (projected.kind, projected.code, projected.message),
                        (expected.0, expected.1, expected.2),
                        "E4 exact error"
                    );
                }
            }
        }
        assert!(
            SessionRealizationEffectFailure::from(RunError::internal("plain"))
                .retry_after()
                .is_none(),
            "E1 neutral failure has no invented hint"
        );
    }

    #[test]
    fn transient_materialization_retry_backoff_bva_and_total_window() {
        // BVA on transient materialization backoff schedule:
        // B1 attempt=0|1 -> base 15s; B2 doubling across attempts 2..=6;
        // B3 cap at attempt=7 (600s) and saturation at attempt=8, 64, u64::MAX;
        // B4 cumulative budget across DEFAULT_REALIZATION_RETRY_BUDGET (8 attempts
        //    = 7 inter-attempt waits) is 1,545s (25m45s >= 20m node-autoscale window)
        //    and strictly finite/bounded;
        // B5 code classification distinguishes transient materialization codes from
        //    permanent/capacity/unknown codes.
        use std::time::Duration as D;
        let expected_points = [
            (0_u64, D::from_secs(15)),
            (1, D::from_secs(15)),
            (2, D::from_secs(30)),
            (3, D::from_secs(60)),
            (4, D::from_secs(120)),
            (5, D::from_secs(240)),
            (6, D::from_secs(480)),
            (7, D::from_secs(600)),
            (8, D::from_secs(600)),
            (32, D::from_secs(600)),
            (64, D::from_secs(600)),
            (u64::MAX, D::from_secs(600)),
        ];
        for (attempt, expected) in expected_points {
            assert_eq!(
                transient_materialization_retry_backoff(attempt),
                expected,
                "B1-B3 attempt={attempt}"
            );
        }
        let total_wait_before_exhaustion: D = (1..u64::from(DEFAULT_REALIZATION_RETRY_BUDGET))
            .map(transient_materialization_retry_backoff)
            .sum();
        assert_eq!(
            total_wait_before_exhaustion,
            D::from_secs(1_545),
            "B4 exact cumulative backoff across 7 inter-attempt waits"
        );
        assert!(
            total_wait_before_exhaustion >= D::from_secs(20 * 60),
            "B4 must cover >= 20m Kubernetes node autoscaling recovery window"
        );
        for code in [
            SESSION_ENVIRONMENT_MATERIALIZATION_PENDING_CODE,
            ENVIRONMENT_UNAVAILABLE_CODE,
            SESSION_ENVIRONMENT_PROVISIONING_UNBOUNDED_CODE,
            SESSION_ENVIRONMENT_PROVISIONING_DEADLINE_ELAPSED_CODE,
            SESSION_ENVIRONMENT_RECEIPT_STALE_CODE,
            SESSION_REALIZATION_STALE_CODE,
        ] {
            assert!(
                is_transient_materialization_code(code),
                "B5 transient {code}"
            );
        }
        for code in [
            ENVIRONMENT_CAPACITY_UNAVAILABLE_CODE,
            ENVIRONMENT_PROVISIONING_CODE,
            ENVIRONMENT_REJECTED_CODE,
            SESSION_ENVIRONMENT_REBUILD_SOURCE_UNAVAILABLE_CODE,
            "invalid_request",
            "",
        ] {
            assert!(
                !is_transient_materialization_code(code),
                "B5 non-transient {code}"
            );
        }
    }

    #[test]
    fn realization_retry_not_before_ms_honors_code_attempts_and_saturates() {
        // Decision table for durable realization retry gating:
        // R1 no failed_at_unix_ms -> None;
        // R2 non-transient or absent code -> None;
        // R3 transient code + spent=0 (e.g. refunded capacity) -> None;
        // R4 transient code + Preparing attempts=1..=7 -> failed_at + backoff(attempts);
        // R5 transient code + Running uncounted_failures=1..=7 -> failed_at + backoff(uncounted);
        // R6 failed_at near u64::MAX saturates without wrap.
        let base_session = |execution: &str,
                            attempts: u32,
                            uncounted: u32,
                            failed_at: Option<u64>,
                            code: Option<&str>|
         -> PersistedSession {
            let holder = awaken_agent_contract::credential::PlaintextHolder::new(
                awaken_agent_contract::credential::PlaintextBoundary::Workload,
                "awaken.workload.acp",
            );
            let baseline = awaken_session_configuration_contract::SessionBaseline::compile(
                awaken_session_configuration_contract::SessionBaselineInputs {
                    environment: awaken_session_configuration_contract::EnvironmentSnapshot {
                        environment_id: "env_default".into(),
                        revision: awaken_environment_contract::EnvironmentRevision(1),
                        self_hosted: false,
                        config_fingerprint:
                            awaken_session_configuration_contract::EnvironmentFingerprint(
                                "env-1".into(),
                            ),
                        sandbox: Default::default(),
                        sandbox_provisioning: Default::default(),
                        idle_retention: Default::default(),
                        packages: Default::default(),
                        prepared_image: None,
                        network: awaken_session_configuration_contract::SessionNetworkPolicy::None,
                        credential_realization:
                            awaken_credential_contract::CredentialRealizationProfile {
                                inference_holder: holder.clone(),
                                mcp_holder: holder.clone(),
                                resource_holder: holder,
                            },
                    },
                    runtime_placement: awaken_session_types::SessionRuntimePlacement::Worker,
                    mcp_authoring: Default::default(),
                    agent_id: "coder".into(),
                    agent_revision: None,
                    model_override: None,
                    model: "model-1".into(),
                    runtime: Some("native".into()),
                    delegate_ids: Vec::new(),
                    toolsets: Vec::new(),
                    mounts: Vec::new(),
                    env: Vec::new(),
                    prompts: Vec::new(),
                    transcript_prefix: None,
                },
            );
            let mut session = PersistedSession::frozen_with_budget(
                "sesn_backoff",
                baseline,
                Default::default(),
                Default::default(),
                None,
                Default::default(),
                Default::default(),
                Default::default(),
            );
            session.execution = match execution {
                "preparing" => SessionExecutionState::Preparing,
                "running" => SessionExecutionState::Running,
                "idle" => SessionExecutionState::Idle,
                other => panic!("unexpected fixture execution {other}"),
            };
            let mut value = serde_json::to_value(session).expect("serialize fixture");
            value["realization_progress"] = serde_json::json!({
                "attempts": attempts,
                "uncounted_failures": uncounted,
                "failed_at_unix_ms": failed_at,
                "last_error_code": code,
            });
            serde_json::from_value(value).expect("valid persisted session fixture")
        };

        assert_eq!(
            realization_retry_not_before_ms(&base_session(
                "preparing",
                1,
                0,
                None,
                Some(SESSION_ENVIRONMENT_MATERIALIZATION_PENDING_CODE),
            )),
            None,
            "R1"
        );
        assert_eq!(
            realization_retry_not_before_ms(&base_session("preparing", 1, 0, Some(10_000), None)),
            None,
            "R2 absent code"
        );
        assert_eq!(
            realization_retry_not_before_ms(&base_session(
                "preparing",
                1,
                0,
                Some(10_000),
                Some("mcp_connection_failed"),
            )),
            None,
            "R2 non-materialization code"
        );
        assert_eq!(
            realization_retry_not_before_ms(&base_session(
                "preparing",
                0,
                0,
                Some(10_000),
                Some(SESSION_ENVIRONMENT_MATERIALIZATION_PENDING_CODE),
            )),
            None,
            "R3 refunded capacity leaves spent=0"
        );
        for attempt in 1_u32..=7 {
            let expected = 10_000
                + transient_materialization_retry_backoff(u64::from(attempt)).as_millis() as u64;
            assert_eq!(
                realization_retry_not_before_ms(&base_session(
                    "preparing",
                    attempt,
                    0,
                    Some(10_000),
                    Some(SESSION_ENVIRONMENT_MATERIALIZATION_PENDING_CODE),
                )),
                Some(expected),
                "R4 Preparing attempt={attempt}"
            );
            assert_eq!(
                realization_retry_not_before_ms(&base_session(
                    "running",
                    0,
                    attempt,
                    Some(10_000),
                    Some(ENVIRONMENT_UNAVAILABLE_CODE),
                )),
                Some(expected),
                "R5 Running uncounted={attempt}"
            );
        }
        assert_eq!(
            realization_retry_not_before_ms(&base_session(
                "preparing",
                7,
                0,
                Some(u64::MAX - 10),
                Some(SESSION_ENVIRONMENT_MATERIALIZATION_PENDING_CODE),
            )),
            Some(u64::MAX),
            "R6 saturating add without overflow"
        );
    }
}
