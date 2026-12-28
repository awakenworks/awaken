// @formal entrypoint ingress.commit_epoch_atomic_local
// @formal entrypoint ingress.commit_epoch_atomic_remote_custom
// @formal entrypoint remote_worker.committed_truth_is_coordinator_owned
// @formal entrypoint remote_worker.execution_requires_claimed_snapshot
// @formal entrypoint remote_worker.single_live_claim_owner
// @formal entrypoint remote_worker.stale_epoch_never_mutates_truth
/// Opaque backend guard which keeps a dispatch epoch stable until it is dropped.
/// PostgreSQL stores a row-locking transaction in it; SQLite stores its shared
/// single-process authority mutex guard. The ingress layer needs only the
/// lifetime, never the backend-specific value.
use std::any::Any;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

use awaken_agent_contract::thread::read::recovery::RunRecoverySource;
use awaken_runtime_contract::runs::RunError;
use awaken_time::WallClockExt as _;

type ReleaseFuture = Pin<Box<dyn Future<Output = Result<(), String>> + Send>>;

/// Production-consumed typestate for the repository-owned part of a guarded
/// commit. The backend guard itself remains opaque, but no completion decision
/// exists until the inner commit has settled and the explicit release result is
/// available.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CommitEpochBoundary;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SettledCommitEpochBoundary;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CommitEpochCompletion {
    ReturnInner,
    FailRelease,
}

/// Storage-neutral decision for installing an exact claim's commit guard.
///
/// A backend supplies facts from one locked row snapshot. An absent or
/// different claim is fenced; a row in the required leased state with a torn
/// owner/expiry pair is corrupt; only the complete exact owner/epoch pair can
/// guard committed-truth mutation. Expiry is retained as evidence but is not a
/// wall-clock admission check: holding the row/aggregate lock prevents reclaim
/// until the guarded commit finishes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CommitEpochAdmission {
    Fenced,
    Corrupt,
    Guarded,
}

#[must_use]
pub const fn classify_commit_epoch_admission(
    row_in_required_state: bool,
    owner_present: bool,
    expiry_present: bool,
    owner_matches: bool,
    epoch_matches: bool,
) -> CommitEpochAdmission {
    if !row_in_required_state {
        return CommitEpochAdmission::Fenced;
    }
    if !owner_present || !expiry_present {
        return CommitEpochAdmission::Corrupt;
    }
    if owner_matches && epoch_matches {
        CommitEpochAdmission::Guarded
    } else {
        CommitEpochAdmission::Fenced
    }
}

impl CommitEpochBoundary {
    #[must_use]
    pub const fn held() -> Self {
        Self
    }

    #[must_use]
    pub const fn settle_inner(self) -> SettledCommitEpochBoundary {
        SettledCommitEpochBoundary
    }
}

impl SettledCommitEpochBoundary {
    /// The exact release truth table. Inner success/failure is deliberately
    /// carried by the caller; this reducer decides only whether that outcome is
    /// safe to expose after the physical claim authority has been released.
    #[must_use]
    pub const fn complete(self, release_succeeded: bool) -> CommitEpochCompletion {
        if release_succeeded {
            CommitEpochCompletion::ReturnInner
        } else {
            CommitEpochCompletion::FailRelease
        }
    }
}

/// How a guarded prepared-activity admission proves the Run's history.
///
/// Decision table (`prepared_admission_requires_exact_absence_and_observed_release`,
/// on a live claim over an empty physical slot):
/// | Rule | recovery | original Thread | Effect |
/// |---|---|---|---|
/// | A1 | `OriginalAuthority` | exact Thread and Run, no Run record | the root runs after the read's store cursor |
/// | A2 | `OriginalAuthority` | foreign Thread or Run, or a Run record | refused as uncertain; no root |
/// | A3 | `OriginalAuthority` | the read fails | refused; no root |
/// | A4 | `ReceiptOnly` | not read | the root runs at cursor 0 and may only recover or refuse its receipt |
#[derive(Clone, Copy)]
pub enum PreparedRunRecovery<'a> {
    /// A projected revision exists: the original committed authority must
    /// certify that this Run has no history yet.
    OriginalAuthority(&'a dyn RunRecoverySource),
    /// No projected revision: nothing certifies historical absence, so the
    /// Session root may only recover an exact receipt or refuse.
    ReceiptOnly,
}

/// Select the owned original recovery source at this same claim boundary.
/// This is synchronous preparation, never a second SDK read implementation.
/// SDK recovery remains free of guards/SQL and returned reads retain only an
/// owned source/resource, not a borrow of this non-Sync guard.
/// An SDK reader alone cannot silently acquire this platform preparation role:
///
/// ```compile_fail,E0046
/// use awaken_agent_contract::{ThreadId, agent::run::Id as RunId};
/// use awaken_agent_contract::thread::read::recovery::{RunRecoverySource, RunRecoverySnapshot, RecoveryError};
/// use awaken_dispatch_contract::ClaimedRunRecoverySource;
/// struct Selected;
/// #[async_trait::async_trait]
/// impl RunRecoverySource for Selected {
///     async fn recovery_snapshot(&self, _: &ThreadId, _: &RunId)
///         -> Result<RunRecoverySnapshot, RecoveryError> { unreachable!() }
/// }
/// impl ClaimedRunRecoverySource for Selected {}
/// ```
pub trait ClaimedRunRecoverySource: RunRecoverySource {
    fn prepare_claimed_recovery(
        self: Arc<Self>,
        guard: &dyn ClaimedBackendResource,
    ) -> Result<Arc<dyn RunRecoverySource>, RunError>;
}

/// The technical backend resource retained by one exact claim authority, and
/// the frozen dispatch that authority protects. A held row lock may carry its
/// transaction; a conditional object observation retains none. Source
/// selection reads only these values: it neither grants nor extends authority.
///
/// Sealed: only the two claim authorities implement it, so no caller can
/// present a fabricated resource or frozen dispatch as claim provenance.
///
/// ```compile_fail,E0277
/// use awaken_dispatch_contract::ClaimedBackendResource;
/// struct Forged;
/// impl ClaimedBackendResource for Forged {
///     fn resource_handle(&self) -> &Option<std::sync::Arc<dyn std::any::Any + Send + Sync>> {
///         unimplemented!()
///     }
/// }
/// ```
pub trait ClaimedBackendResource: claimed_resource_seal::ClaimObservationSource {
    fn resource_handle(&self) -> &Option<Arc<dyn Any + Send + Sync>>;
    /// The frozen dispatch of the exact claim observation this authority holds.
    fn request(&self) -> &RunDispatch {
        &self.claim_observation().request
    }
}

mod claimed_resource_seal {
    /// Nameable only inside this crate, so only its two claim authorities can
    /// supply the observation that seals [`super::ClaimedBackendResource`].
    pub trait ClaimObservationSource {
        fn claim_observation(&self) -> &crate::CommitEpochObservation;
    }
    impl ClaimObservationSource for super::CommitEpochGuard {
        fn claim_observation(&self) -> &crate::CommitEpochObservation {
            &self.observation
        }
    }
    impl ClaimObservationSource for super::ClaimAuthority {
        fn claim_observation(&self) -> &crate::CommitEpochObservation {
            self.observation()
        }
    }
}

impl dyn ClaimedBackendResource + '_ {
    #[must_use]
    pub fn has_resource(&self) -> bool {
        self.resource_handle().is_some()
    }

    /// Exact technical type only; see [`CommitEpochGuard::resource`].
    #[must_use]
    pub fn resource<R: Send + Sync + 'static>(&self) -> Option<Arc<R>> {
        self.resource_handle().clone()?.downcast().ok()
    }

    /// The only unshared-source preparation rule, shared by held and
    /// conditional authorities: a retained backend resource always requires
    /// the actual storage owner's explicit source, never this path.
    pub fn prepare_unshared_recovery(
        &self,
        source: Arc<dyn RunRecoverySource>,
    ) -> Result<Arc<dyn RunRecoverySource>, RunError> {
        if self.has_resource() {
            Err(RunError::classified(
                "runtime_authority_misconfigured",
                "claimed recovery requires the original backend resource source",
            ))
        } else {
            Ok(source)
        }
    }
}

impl ClaimedBackendResource for CommitEpochGuard {
    fn resource_handle(&self) -> &Option<Arc<dyn Any + Send + Sync>> {
        &self.resource
    }
}

/// A conditional observation holds no backend transaction or connection.
static NO_CLAIMED_RESOURCE: Option<Arc<dyn Any + Send + Sync>> = None;

impl ClaimedBackendResource for ClaimAuthority {
    fn resource_handle(&self) -> &Option<Arc<dyn Any + Send + Sync>> {
        ClaimAuthority::resource_handle(self)
    }
}

enum HeldAuthority {
    Drop(Box<dyn Send>),
    Release(ReleaseFuture),
}

pub struct CommitEpochGuard {
    held: HeldAuthority,
    observation: crate::CommitEpochObservation,
    resource: Option<Arc<dyn Any + Send + Sync>>,
    operator_reads: Option<GuardedOperatorReads>,
}

/// The backend's original fixed-Run queue read, retained only by its guard.
/// It grants neither claim ownership nor application; the full snapshot and
/// accepted Root are joined separately through the one shared prefix kernel.
pub type GuardedOperatorObservation = Arc<
    dyn Fn(
            String,
        ) -> Pin<
            Box<dyn Future<Output = Result<SessionOperatorInputObservation, DispatchError>> + Send>,
        > + Send
        + Sync,
>;
pub type GuardedOperatorPhysicalRead = Arc<
    dyn Fn() -> Pin<Box<dyn Future<Output = Result<Option<PhysicalAttempt>, DispatchError>> + Send>>
        + Send
        + Sync,
>;
#[derive(Clone)]
struct GuardedOperatorReads {
    physical: GuardedOperatorPhysicalRead,
    observe: GuardedOperatorObservation,
}

#[path = "commit_epoch/local_operator.rs"]
mod local_operator;

impl CommitEpochGuard {
    #[must_use]
    pub fn new(held: impl Send + 'static, observation: crate::CommitEpochObservation) -> Self {
        Self {
            held: HeldAuthority::Drop(Box::new(held)),
            observation,
            resource: None,
            operator_reads: None,
        }
    }

    /// Keep the existing asynchronous backend close as the one release boundary.
    pub fn new_releasing(
        release: impl Future<Output = Result<(), String>> + Send + 'static,
        observation: crate::CommitEpochObservation,
    ) -> Self {
        Self {
            held: HeldAuthority::Release(Box::pin(release)),
            observation,
            resource: None,
            operator_reads: None,
        }
    }

    /// Facts remain authoritative only while this exact backend fence is held.
    #[must_use]
    pub fn observation(&self) -> &crate::CommitEpochObservation {
        &self.observation
    }

    /// Retain one backend-owned technical resource alongside its sole async
    /// completion owner. A resource clone neither releases nor extends authority.
    /// Consumers clone it synchronously; the guard itself need not be Sync.
    pub fn new_releasing_with_resource<R: Send + Sync + 'static>(
        resource: Arc<R>,
        release: impl Future<Output = Result<(), String>> + Send + 'static,
        observation: crate::CommitEpochObservation,
    ) -> Self {
        Self {
            held: HeldAuthority::Release(Box::pin(release)),
            resource: Some(resource),
            observation,
            operator_reads: None,
        }
    }

    /// Borrow the sole existing technical resource field. Consumers clone it
    /// synchronously before suspension; the guard itself need not be Sync.
    /// The handle contains no claim facts and adds no authority/lifetime.
    #[must_use]
    pub fn resource_handle(&self) -> &Option<Arc<dyn Any + Send + Sync>> {
        &self.resource
    }

    /// Installed by the original backend while its claim row/authority is held.
    /// A missing/unbound/closing physical slot is retained as such, never
    /// inferred from `PhysicalAttemptSlot::ExactClaim` or settlement permission.
    #[must_use]
    pub fn with_operator_input_reads(
        mut self,
        physical: GuardedOperatorPhysicalRead,
        observe: GuardedOperatorObservation,
    ) -> Self {
        self.operator_reads = Some(GuardedOperatorReads { physical, observe });
        self
    }

    /// The returned Send future borrows the guard's lifetime, without holding
    /// a non-Sync `&CommitEpochGuard` across await. Consuming/releasing this
    /// guard therefore prevents a later read; no independent closed flag exists.
    ///
    #[must_use]
    pub fn has_resource(&self) -> bool {
        self.resource.is_some()
    }

    /// Release the exact backend authority before the guarded operation is
    /// reported complete. Drop-only backends release synchronously here;
    /// asynchronous backends must finish their explicit transaction close.
    pub async fn release(self) -> Result<(), String> {
        match self.held {
            HeldAuthority::Drop(held) => {
                drop(held);
                Ok(())
            }
            HeldAuthority::Release(release) => release.await,
        }
    }

    /// Return an already-settled operation result only after this exact backend
    /// authority has observably released. Both embedded commits and remote
    /// claimed-commit ingestion use this boundary, so backend topology cannot
    /// turn an asynchronous release into an early success response.
    pub async fn release_after<T, E>(self, settled: Result<T, E>) -> Result<Result<T, E>, String> {
        let boundary = CommitEpochBoundary::held().settle_inner();
        let release = self.release().await;
        match boundary.complete(release.is_ok()) {
            CommitEpochCompletion::ReturnInner => Ok(settled),
            CommitEpochCompletion::FailRelease => {
                Err(release.expect_err("release failure decision requires an error"))
            }
        }
    }

    /// The one guarded prepared-activity admission boundary. Callers prepare
    /// projections before acquiring this guard, select the original recovery
    /// authority, and supply only their Session root receipt/CAS operation.
    /// [`PreparedRunRecovery::ReceiptOnly`] permits receipt recovery/refusal
    /// only, never evidence of historical Run absence or permission to create
    /// a new activity.
    /// Queue resolution and publication start only after the returned explicit
    /// release result succeeds. This grants no Worker execution authority.
    pub async fn admit_prepared_session_run<T, E, F: Future<Output = Result<T, E>>>(
        self,
        clock: &dyn awaken_time::WallClock,
        recovery: Result<PreparedRunRecovery<'_>, E>,
        admit: impl FnOnce(u64, bool) -> F,
        failure: impl Fn(String) -> E,
    ) -> Result<Result<T, E>, String> {
        // Own observations before suspension: the opaque backend guard is
        // Send, but its storage-specific held value need not be Sync.
        let live = self.is_live_at(clock.now_ms()) && self.permits_settlement();
        let cancelled = self.cancellation_requested();
        let request = self.request().clone();
        let mut admission = async {
            let recovery = recovery?;
            if !live {
                return Err(failure(
                    "prepared reservation requires a live claim and empty physical slot".into(),
                ));
            }
            let cursor = match recovery {
                PreparedRunRecovery::OriginalAuthority(source) => {
                    let snapshot = source
                        .recovery_snapshot_in_session(
                            request.session_thread_id(),
                            request.thread_id(),
                            request.run_id(),
                        )
                        .await
                        .map_err(|error| failure(error.to_string()))?;
                    prepared_session_run_admission_cursor(&request, &snapshot).map_err(&failure)?
                }
                PreparedRunRecovery::ReceiptOnly => 0,
            };
            admit(cursor, cancelled).await
        }
        .await;
        if !self.is_live_at(clock.now_ms()) {
            // The root may have committed despite an expired claim or a lost
            // acknowledgement. Only exact receipt recovery may publish it.
            admission = Err(failure(
                "prepared reservation expired during root admission; recover its exact receipt"
                    .into(),
            ));
        }
        self.release_after(admission).await
    }

    /// The authoritative dispatch payload protected by this exact claim guard.
    /// Recovery uses it to select the Thread without trusting a caller-supplied
    /// Thread id.
    #[must_use]
    pub fn request(&self) -> &RunDispatch {
        &self.observation.request
    }

    /// Compare a Resource effect's scope with the locked dispatch authority.
    /// Outputs belong to the execution Thread, not its parent Session recovery
    /// affinity. Local and remote publication reject caller-supplied scopes.
    #[must_use]
    pub fn matches_execution_scope(&self, workspace_id: &str, session_id: &str) -> bool {
        self.observation
            .request
            .execution_scope
            .as_ref()
            .is_some_and(|scope| scope.0.0 == workspace_id)
            && self.observation.request.thread_id().0 == session_id
    }

    /// Whether the guarded claim's lease is live at `now_ms`: the Expiry law,
    /// dead from the instant a successor may reclaim the row.
    #[must_use]
    pub fn is_live_at(&self, now_ms: u64) -> bool {
        Expiry::from_epoch_ms(self.observation.expires_ms)
            .is_live_at(UtcTime::from_epoch_ms(now_ms))
    }

    /// Expiry of the exact claim protected by this guard.
    #[must_use]
    pub fn expires_ms(&self) -> u64 {
        self.observation.expires_ms
    }

    /// Physical evidence from the same locked row as this exact claim. A
    /// committed terminal is intentionally independent of this permission.
    #[must_use]
    pub fn permits_settlement(&self) -> bool {
        self.observation.physical_slot.permits_settlement()
    }

    /// Whether the same locked dispatch row already requests cancellation.
    #[must_use]
    pub fn cancellation_requested(&self) -> bool {
        self.observation.cancellation_requested
    }
}

/// A guarded prepared reservation can use only its original uncommitted prefix.
/// The caller must keep its claim protected while consuming these read facts.
pub fn prepared_session_run_admission_cursor(
    request: &crate::RunDispatch,
    snapshot: &awaken_agent_contract::thread::read::recovery::RunRecoverySnapshot,
) -> Result<u64, String> {
    if snapshot.thread_id != *request.thread_id()
        || snapshot.claimed_run_id != *request.run_id()
        || snapshot
            .run_record(request.run_id())
            .map_err(|error| error.to_string())?
            .is_some()
    {
        return Err("prepared reservation already has committed or conflicting Run truth; admission remains uncertain".into());
    }
    Ok(snapshot.store_cursor)
}

/// Exact claim facts read from a CAS engine. It is never a held lock.
/// Every dependent mutation must carry the condition to atomic publication.
pub struct ConditionalClaimAuthority {
    pub observation: crate::CommitEpochObservation,
    pub condition: awaken_session_types::SessionPublicationCondition,
    operator_reads: Option<GuardedOperatorReads>,
}
/// A caller explicitly chooses between a held exclusion and a condition
/// consumed by the selected engine. Conditional observations cannot authorize
/// legacy lock-only effects.
pub enum ClaimAuthority {
    Locked(CommitEpochGuard),
    Conditional(ConditionalClaimAuthority),
}
impl ClaimAuthority {
    pub fn observation(&self) -> &crate::CommitEpochObservation {
        match self {
            Self::Locked(guard) => guard.observation(),
            Self::Conditional(authority) => &authority.observation,
        }
    }

    /// Deadline observed with this exact authority; it is never renewed locally.
    pub fn expires_ms(&self) -> u64 {
        match self {
            Self::Locked(g) => g.expires_ms(),
            Self::Conditional(g) => g.observation.expires_ms,
        }
    }
    pub fn request(&self) -> &RunDispatch {
        match self {
            Self::Locked(g) => g.request(),
            Self::Conditional(g) => &g.observation.request,
        }
    }
    pub fn matches_execution_scope(&self, workspace_id: &str, session_id: &str) -> bool {
        self.request()
            .execution_scope
            .as_ref()
            .is_some_and(|scope| scope.0.0 == workspace_id)
            && self.request().thread_id().0 == session_id
    }
    pub fn is_live_at(&self, now_ms: u64) -> bool {
        match self {
            Self::Locked(g) => g.is_live_at(now_ms),
            Self::Conditional(g) => now_ms < g.observation.expires_ms,
        }
    }
    pub fn permits_settlement(&self) -> bool {
        match self {
            Self::Locked(g) => g.permits_settlement(),
            Self::Conditional(g) => g.observation.physical_slot.permits_settlement(),
        }
    }
    pub fn cancellation_requested(&self) -> bool {
        match self {
            Self::Locked(g) => g.cancellation_requested(),
            Self::Conditional(g) => g.observation.cancellation_requested,
        }
    }
    pub fn publication_condition(
        &self,
    ) -> Option<&awaken_session_types::SessionPublicationCondition> {
        match self {
            Self::Locked(_) => None,
            Self::Conditional(g) => Some(&g.condition),
        }
    }
    pub async fn release(self) -> Result<(), String> {
        match self {
            Self::Locked(g) => g.release().await,
            Self::Conditional(_) => Ok(()),
        }
    }
    /// The held guard's retained backend resource. A conditional observation
    /// retains none, so selected sources take their unshared path and must
    /// consume [`Self::publication_condition`] at the final Root CAS.
    #[must_use]
    pub fn resource_handle(&self) -> &Option<Arc<dyn Any + Send + Sync>> {
        match self {
            Self::Locked(guard) => guard.resource_handle(),
            Self::Conditional(_) => &NO_CLAIMED_RESOURCE,
        }
    }
    /// Return an already-settled result only after the exact authority has
    /// observably released. A conditional observation has nothing to release;
    /// its condition was already consumed by the operation's own publication.
    pub async fn release_after<T, E>(self, settled: Result<T, E>) -> Result<Result<T, E>, String> {
        match self {
            Self::Locked(guard) => guard.release_after(settled).await,
            Self::Conditional(_) => Ok(settled),
        }
    }
    /// Only a real lock can authorize an existing lock-only effect.
    pub fn into_locked(self) -> Result<CommitEpochGuard, String> {
        match self {
            Self::Locked(guard) => Ok(guard),
            Self::Conditional(_) => {
                Err("this operation requires conditional publication support".into())
            }
        }
    }
    /// Forward the exact witness to the root CAS. Receipt recovery never creates activity.
    pub async fn admit_prepared_session_run<T, E, F: Future<Output = Result<T, E>>>(
        self,
        clock: &dyn awaken_time::WallClock,
        recovery: Result<PreparedRunRecovery<'_>, E>,
        admit: impl FnOnce(u64, bool, Option<awaken_session_types::SessionPublicationCondition>) -> F,
        failure: impl Fn(String) -> E,
    ) -> Result<Result<T, E>, String> {
        match self {
            Self::Locked(guard) => {
                guard
                    .admit_prepared_session_run(
                        clock,
                        recovery,
                        |cursor, cancelled| admit(cursor, cancelled, None),
                        failure,
                    )
                    .await
            }
            Self::Conditional(authority) => {
                let result = async {
                    let recovery = recovery?;
                    if clock.now_ms() >= authority.observation.expires_ms
                        || !authority.observation.physical_slot.permits_settlement()
                    {
                        return Err(failure(
                            "prepared reservation requires a live claim and empty physical slot"
                                .into(),
                        ));
                    }
                    let request = &authority.observation.request;
                    let cursor = match recovery {
                        PreparedRunRecovery::OriginalAuthority(source) => {
                            let snapshot = source
                                .recovery_snapshot_in_session(
                                    request.session_thread_id(),
                                    request.thread_id(),
                                    request.run_id(),
                                )
                                .await
                                .map_err(|e| failure(e.to_string()))?;
                            prepared_session_run_admission_cursor(request, &snapshot)
                                .map_err(&failure)?
                        }
                        PreparedRunRecovery::ReceiptOnly => 0,
                    };
                    admit(
                        cursor,
                        authority.observation.cancellation_requested,
                        Some(authority.condition),
                    )
                    .await
                }
                .await;
                Ok(result)
            }
        }
    }
}

#[cfg(test)]
mod commit_epoch_tests {
    use super::*;

    struct PreparationOnlySource;
    #[async_trait::async_trait]
    impl RunRecoverySource for PreparationOnlySource {
        async fn recovery_snapshot(
            &self,
            _: &ThreadId,
            _: &RunId,
        ) -> Result<
            awaken_agent_contract::thread::read::recovery::RunRecoverySnapshot,
            awaken_agent_contract::thread::read::recovery::RecoveryError,
        > {
            panic!("source preparation must perform no SDK read")
        }
    }

    #[tokio::test]
    async fn unshared_recovery_preparation_retains_the_exact_source_and_refuses_resources() {
        // U1 no retained resource -> the same Arc, zero SDK calls and no
        // forwarding reader/state. U2 any retained resource -> classified
        // refusal, zero SDK calls, no independent I/O fallback. U3 refusal
        // does not release the actual authority early: its original explicit
        // release still runs exactly once. This tests technical selection;
        // real same-pool PG progress belongs to the original live owner cases.
        let source: Arc<dyn RunRecoverySource> = Arc::new(PreparationOnlySource);
        let request = crate::dispatch::tests::a_request();
        let ordinary = CommitEpochGuard::new(
            (),
            crate::CommitEpochObservation {
                request: request.clone(),
                expires_ms: 100,
                cancellation_requested: false,
                physical_slot: crate::PhysicalAttemptSlot::Empty,
                physical_attempt: None,
            },
        );
        let selected = ordinary.prepare_unshared_recovery(source.clone()).unwrap();
        assert!(Arc::ptr_eq(&selected, &source), "U1 same selected source");
        ordinary.release().await.unwrap();
        let released = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let guard = CommitEpochGuard::new_releasing_with_resource(
            Arc::new(()),
            {
                let released = released.clone();
                async move {
                    released.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    Ok(())
                }
            },
            crate::CommitEpochObservation {
                request,
                expires_ms: 100,
                cancellation_requested: false,
                physical_slot: crate::PhysicalAttemptSlot::Empty,
                physical_attempt: None,
            },
        );
        let error = guard
            .prepare_unshared_recovery(source)
            .err()
            .expect("U2 refuses resource");
        assert_eq!(error.code, "runtime_authority_misconfigured", "U2");
        assert_eq!(
            released.load(std::sync::atomic::Ordering::SeqCst),
            0,
            "U3 still held"
        );
        guard.release().await.unwrap();
        assert_eq!(
            released.load(std::sync::atomic::Ordering::SeqCst),
            1,
            "U3 exact completion"
        );
    }

    struct AdmissionClock(std::sync::atomic::AtomicU64);

    impl awaken_time::WallClock for AdmissionClock {
        fn now(&self) -> awaken_time::UtcTime {
            awaken_time::UtcTime::from_epoch_ms(self.0.load(std::sync::atomic::Ordering::SeqCst))
        }
    }

    struct AdmissionRecovery {
        snapshot: awaken_agent_contract::thread::read::recovery::RunRecoverySnapshot,
        fail: bool,
        reads: std::sync::atomic::AtomicUsize,
    }

    #[async_trait::async_trait]
    impl RunRecoverySource for AdmissionRecovery {
        async fn recovery_snapshot(
            &self,
            _thread: &awaken_agent_contract::ThreadId,
            _run: &awaken_agent_contract::agent::run::Id,
        ) -> Result<
            awaken_agent_contract::thread::read::recovery::RunRecoverySnapshot,
            awaken_agent_contract::thread::read::recovery::RecoveryError,
        > {
            self.reads.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            if self.fail {
                Err(
                    awaken_agent_contract::thread::read::recovery::RecoveryError::Rejected(
                        "source unavailable".into(),
                    ),
                )
            } else {
                Ok(self.snapshot.clone())
            }
        }
    }

    #[tokio::test]
    async fn prepared_admission_requires_exact_absence_and_observed_release() {
        // Causes: C1 live/expired claim; C2 all four physical-slot states;
        // C3 exact absent / foreign Thread / foreign Run / existing Run /
        // duplicate Run / unavailable source / receipt replay / caller refusal;
        // C4 cancellation; C5 root callback success/failure; C6 expiry during
        // the callback; C7 asynchronous release success/failure.
        // Effects: E1 only C1(live)+C2(empty)+C3(absent/replay) enters the root;
        // E2 it receives exact cursor/cancellation; E3 callback error or expiry
        // stays uncertain; E4 every path releases before any result escapes;
        // E5 release failure suppresses either inner outcome.
        // Rules: R1=!C1 or !C2=>no read/root; R2=C1+C2+bad C3=>no root;
        // R3=C1+C2+good C3=>E1/E2; R4=R3+(!C5 or C6)=>E3;
        // R5=any+C7(success)=>E4/exact inner result; R6=any+!C7=>E4/E5.
        // Full product preserves interacting refusals. Receipt replay certifies
        // no absence here; the supplied Session callback still owns that truth.
        use awaken_agent_contract::thread::read::recovery::RunRecoverySnapshot;
        use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering::SeqCst};

        for source_kind in 0..8 {
            for now in [99, 100] {
                for slot in [
                    crate::PhysicalAttemptSlot::Empty,
                    crate::PhysicalAttemptSlot::ExactClaim,
                    crate::PhysicalAttemptSlot::OtherClaim,
                    crate::PhysicalAttemptSlot::Corrupt,
                ] {
                    for cancelled in [false, true] {
                        for inner_fails in [false, true] {
                            for expire_inside in [false, true] {
                                for release_fails in [false, true] {
                                    let request = crate::dispatch::tests::a_request();
                                    let record = awaken_agent_contract::agent::run::Record {
                                        id: request.run_id().clone(),
                                        thread_id: request.thread_id().clone(),
                                        state: awaken_agent_contract::agent::run::RunState::Running,
                                    };
                                    let source = AdmissionRecovery {
                                        snapshot: RunRecoverySnapshot {
                                            thread_id: if source_kind == 1 {
                                                awaken_agent_contract::ThreadId("foreign".into())
                                            } else {
                                                request.thread_id().clone()
                                            },
                                            claimed_run_id: if source_kind == 2 {
                                                awaken_agent_contract::agent::run::Id(
                                                    "foreign".into(),
                                                )
                                            } else {
                                                request.run_id().clone()
                                            },
                                            runs: match source_kind {
                                                3 => vec![record.clone()],
                                                4 => vec![record.clone(), record],
                                                _ => Vec::new(),
                                            },
                                            latest_run_id: None,
                                            messages: Vec::new(),
                                            message_commit_cursors: Vec::new(),
                                            commit_timestamps: Default::default(),
                                            state: Vec::new(),
                                            state_commit_cursors: Vec::new(),
                                            events: Vec::new(),
                                            resume_tickets: Vec::new(),
                                            thread_version: 0,
                                            store_cursor: 37,
                                            next_commit_ordinal: 0,
                                        },
                                        fail: source_kind == 5,
                                        reads: AtomicUsize::new(0),
                                    };
                                    let clock = AdmissionClock(AtomicU64::new(now));
                                    let released = std::sync::Arc::new(AtomicUsize::new(0));
                                    let calls = AtomicUsize::new(0);
                                    let guard = CommitEpochGuard::new_releasing(
                                        {
                                            let released = released.clone();
                                            async move {
                                                released.fetch_add(1, SeqCst);
                                                if release_fails {
                                                    Err("release failed".into())
                                                } else {
                                                    Ok(())
                                                }
                                            }
                                        },
                                        crate::CommitEpochObservation {
                                            request,
                                            expires_ms: 100,
                                            cancellation_requested: cancelled,
                                            physical_slot: slot,
                                            physical_attempt: None,
                                        },
                                    );
                                    let recovery = match source_kind {
                                        6 => Ok(PreparedRunRecovery::ReceiptOnly),
                                        7 => Err("caller refused".to_string()),
                                        _ => Ok(PreparedRunRecovery::OriginalAuthority(&source)),
                                    };
                                    let operation = guard.admit_prepared_session_run(
                                        &clock,
                                        recovery,
                                        |cursor, observed_cancelled| {
                                            calls.fetch_add(1, SeqCst);
                                            assert_eq!(
                                                released.load(SeqCst),
                                                0,
                                                "E4 root precedes release"
                                            );
                                            assert_eq!(
                                                cursor,
                                                if source_kind == 6 { 0 } else { 37 },
                                                "E2 cursor"
                                            );
                                            assert_eq!(
                                                observed_cancelled, cancelled,
                                                "E2 cancellation"
                                            );
                                            if expire_inside {
                                                clock.0.store(100, SeqCst);
                                            }
                                            std::future::ready(if inner_fails {
                                                Err("root failed".to_string())
                                            } else {
                                                Ok(7_u8)
                                            })
                                        },
                                        std::convert::identity,
                                    );
                                    fn require_send<F: Send>(future: F) -> F {
                                        future
                                    }
                                    let result = require_send(operation).await;
                                    let live_empty =
                                        now == 99 && slot == crate::PhysicalAttemptSlot::Empty;
                                    let entered = live_empty && matches!(source_kind, 0 | 6);
                                    assert_eq!(calls.load(SeqCst), usize::from(entered), "R1-R3");
                                    assert_eq!(
                                        source.reads.load(SeqCst),
                                        usize::from(live_empty && source_kind < 6),
                                        "R1/R2 exact read"
                                    );
                                    assert_eq!(released.load(SeqCst), 1, "R5/R6");
                                    if release_fails {
                                        assert_eq!(result, Err("release failed".into()), "R6");
                                    } else if entered && !inner_fails && !expire_inside {
                                        assert_eq!(result, Ok(Ok(7)), "R3/R5");
                                    } else if entered && inner_fails && !expire_inside {
                                        assert_eq!(
                                            result,
                                            Ok(Err("root failed".into())),
                                            "R4/R5 exact callback error"
                                        );
                                    } else {
                                        assert!(result.unwrap().is_err(), "R1/R2/R4/R5");
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }
    }

    #[tokio::test]
    async fn settled_result_is_hidden_until_exact_release_completes() {
        // Cause/effect graph: C1 the inner result is success/failure; C2 backend
        // release is pending/succeeds/fails. Effects: E1 a pending release keeps
        // both inner outcomes hidden; E2 successful release returns the exact
        // settled outcome; E3 failed release suppresses either inner outcome.
        // Decision rules: R1=C1(any)+C2(pending)=>E1,
        // R2=C1(any)+C2(success)=>E2, R3=C1(any)+C2(failure)=>E3. The pure
        // typestate/Kani table owns the same Boolean completion decision; this
        // async test checks its one production consumer boundary.
        let entered = std::sync::Arc::new(tokio::sync::Notify::new());
        let release = std::sync::Arc::new(tokio::sync::Notify::new());
        let releasing = CommitEpochGuard::new_releasing(
            {
                let entered = entered.clone();
                let release = release.clone();
                async move {
                    entered.notify_one();
                    tokio::time::timeout(std::time::Duration::from_secs(30), release.notified())
                        .await
                        .expect("timed out waiting for release.notified()");
                    Ok(())
                }
            },
            crate::CommitEpochObservation {
                request: crate::dispatch::tests::a_request(),
                expires_ms: 1,
                cancellation_requested: false,
                physical_slot: crate::PhysicalAttemptSlot::Empty,
                physical_attempt: None,
            },
        );
        let returning = tokio::spawn(releasing.release_after(Ok::<_, &'static str>(7_u8)));
        tokio::time::timeout(std::time::Duration::from_secs(30), entered.notified())
            .await
            .expect("timed out waiting for entered.notified()");
        tokio::task::yield_now().await;
        assert!(!returning.is_finished(), "R1/E1");
        release.notify_one();
        assert_eq!(returning.await.unwrap().unwrap(), Ok(7), "R2/E2");

        let failed = CommitEpochGuard::new_releasing(
            async { Err("release failed".to_string()) },
            crate::CommitEpochObservation {
                request: crate::dispatch::tests::a_request(),
                expires_ms: 1,
                cancellation_requested: false,
                physical_slot: crate::PhysicalAttemptSlot::Empty,
                physical_attempt: None,
            },
        )
        .release_after::<(), _>(Err("inner failed"))
        .await;
        assert_eq!(failed, Err("release failed".to_string()), "R3/E3");
    }

    #[test]
    fn guard_liveness_follows_the_expiry_law_at_the_boundary() {
        // Boundary decision table for the guard's lease (expiry E = 100):
        // | now   | live | reason                                   |
        // | E - 1 | yes  | before the expiry                        |
        // | E     | no   | the Expiry law: expired from `now >= E`  |
        // | E + 1 | no   | after the expiry                         |
        // | 0 / E=0 | no | a zero expiry is already expired at 0    |
        let guard = |expires_ms| {
            CommitEpochGuard::new(
                (),
                crate::CommitEpochObservation {
                    request: crate::dispatch::tests::a_request(),
                    expires_ms,
                    cancellation_requested: false,
                    physical_slot: crate::PhysicalAttemptSlot::Empty,
                    physical_attempt: None,
                },
            )
        };
        let lease = guard(100);
        assert!(lease.is_live_at(99), "E - 1");
        assert!(!lease.is_live_at(100), "E");
        assert!(!lease.is_live_at(101), "E + 1");
        assert!(!guard(0).is_live_at(0), "E = 0");
        assert!(
            guard(u64::MAX).is_live_at(u64::MAX - 1),
            "E = u64::MAX, one before"
        );
    }

    #[test]
    fn completion_decision_table_requires_release_success() {
        // Cause/effect table: C1 the inner commit has settled (the receiver
        // typestate); C2 release succeeds/fails. R1 C1+C2 => expose the inner
        // result. R2 C1+!C2 => fail release. A pre-C1 completion call is not
        // representable, so the compile-time constraint owns that rule.
        let settled = CommitEpochBoundary::held().settle_inner();
        assert_eq!(
            settled.complete(true),
            CommitEpochCompletion::ReturnInner,
            "R1"
        );
        assert_eq!(
            settled.complete(false),
            CommitEpochCompletion::FailRelease,
            "R2"
        );
    }

    #[test]
    fn guard_admission_requires_one_complete_exact_claim_snapshot() {
        // Cause/effect graph: C1 row is in the required leased state; C2 owner
        // exists; C3 expiry exists; C4 owner matches; C5 epoch matches. Effects:
        // E1 exact complete claim obtains a guard; E2 absent/different claim is
        // fenced; E3 incomplete leased authority is corruption. Decision rules:
        // G1=C1+C2+C3+C4+C5=>E1; G2=!C1 or C1+C2+C3+(!C4 or !C5)=>E2;
        // G3=C1+(!C2 or !C3)=>E3. Backends own only snapshot locking/decoding.
        assert_eq!(
            classify_commit_epoch_admission(true, true, true, true, true),
            CommitEpochAdmission::Guarded,
            "G1/E1"
        );
        assert_eq!(
            classify_commit_epoch_admission(false, true, true, true, true),
            CommitEpochAdmission::Fenced,
            "G2/E2 absent/wrong state"
        );
        assert_eq!(
            classify_commit_epoch_admission(true, true, true, true, false),
            CommitEpochAdmission::Fenced,
            "G2/E2 stale epoch"
        );
        assert_eq!(
            classify_commit_epoch_admission(true, true, false, true, true),
            CommitEpochAdmission::Corrupt,
            "G3/E3"
        );
    }
}

#[cfg(test)]
mod operator_guard_tests {
    use super::*;

    #[tokio::test]
    async fn operator_read_distinguishes_actual_open_binding_unknown_source_and_definite_fence() {
        // G1 exact live physical binding -> same data; G2 closing/foreign
        // epoch/absent slot -> Conflict; G3 missing historical binding or SQL
        // failure -> Unavailable. ExactClaim alone never supplies physical
        // provenance. This tests classification over controlled callback facts;
        // Memory/SQLite/PG conformance owns actual held-source execution.
        let request = crate::dispatch::tests::a_request();
        let worker = WorkerIdentity::new("operator-worker", "boot", 1);
        let claim = RunClaim {
            run_id: request.run_id().clone(),
            owner: worker.lease_owner(),
            epoch: 1,
        };
        let physical = PhysicalAttempt {
            claim: claim.clone(),
            binding: Some(
                AttemptExecutionBinding::new(worker, "test-provider", "physical-1").unwrap(),
            ),
            thread_id: Some(request.thread_id().clone()),
            session_thread_id: request.session_thread_id.clone(),
            closing: false,
        };
        for rule in ["open", "closing", "foreign", "missing", "unbound", "io"] {
            let mut observed = physical.clone();
            match rule {
                "closing" => observed.closing = true,
                "foreign" => {
                    observed.claim.epoch =
                        awaken_lease_contract::fence::Epoch::from_persisted(observed.claim.epoch)
                            .expect("nonzero fixture claim")
                            .next()
                            .expect("fixture successor exists")
                            .get()
                }
                "unbound" => observed.binding = None,
                _ => {}
            }
            let answer = if rule == "io" {
                Err(DispatchError::Unavailable("SQL source failed".into()))
            } else if rule == "missing" {
                Ok(None)
            } else {
                Ok(Some(observed))
            };
            let guard = CommitEpochGuard::new(
                (),
                crate::CommitEpochObservation {
                    request: request.clone(),
                    expires_ms: 100,
                    cancellation_requested: false,
                    physical_slot: crate::PhysicalAttemptSlot::ExactClaim,
                    // The parking witness is exact; the fresh backend callback
                    // below independently exercises changed/unknown provenance.
                    physical_attempt: Some(physical.clone()),
                },
            )
            .with_operator_input_reads(
                Arc::new(move || {
                    let answer = answer.clone();
                    Box::pin(async move { answer })
                }),
                Arc::new(|_| {
                    Box::pin(async { panic!("physical validation cannot read queue payloads") })
                }),
            );
            let result = guard.require_operator_input_attempt(&claim).await;
            match rule {
                "open" => assert_eq!(result.unwrap(), physical),
                "unbound" | "io" => assert!(
                    matches!(result, Err(DispatchError::Unavailable(_))),
                    "G3 {rule}"
                ),
                _ => assert!(
                    matches!(result, Err(DispatchError::Conflict(_))),
                    "G2 {rule}"
                ),
            }
            guard.release().await.unwrap();
        }
    }
}

#[cfg(test)]
mod exhaustive {
    use super::*;

    /// @exhaustive bool(2) = 2
    /// @obligation ingress.commit_epoch_atomic_local
    /// @obligation ingress.commit_epoch_atomic_remote_custom
    /// @obligation remote_worker.stale_epoch_never_mutates_truth
    #[test]
    fn commit_epoch_completion_requires_observed_release() {
        // Cause/effect decision table:
        // C1 inner outcome has settled (enforced structurally by typestate);
        // C2 explicit backend release succeeds/fails. E1 exposes the already
        // settled inner outcome only for C2=true; E2 returns a release failure for
        // C2=false. R1/R2 exhaust Boolean C2, while C1=false cannot construct the
        // settled receiver and therefore has no completion transition.
        for release_succeeded in [false, true] {
            let decision = CommitEpochBoundary::held()
                .settle_inner()
                .complete(release_succeeded);
            assert_eq!(
                decision == CommitEpochCompletion::ReturnInner,
                release_succeeded
            );
        }
    }

    /// @exhaustive bool(2) x bool(2) x bool(2) x bool(2) x bool(2) = 32
    /// @obligation ingress.commit_epoch_atomic_remote_custom
    /// @obligation remote_worker.committed_truth_is_coordinator_owned
    /// @obligation remote_worker.execution_requires_claimed_snapshot
    /// @obligation remote_worker.single_live_claim_owner
    /// @obligation remote_worker.stale_epoch_never_mutates_truth
    #[test]
    fn commit_epoch_guard_admits_only_complete_exact_claim() {
        for row_in_required_state in [false, true] {
            for owner_present in [false, true] {
                for expiry_present in [false, true] {
                    for owner_matches in [false, true] {
                        for epoch_matches in [false, true] {
                            let admission = classify_commit_epoch_admission(
                                row_in_required_state,
                                owner_present,
                                expiry_present,
                                owner_matches,
                                epoch_matches,
                            );
                            assert_eq!(
                                admission == CommitEpochAdmission::Guarded,
                                row_in_required_state
                                    && owner_present
                                    && expiry_present
                                    && owner_matches
                                    && epoch_matches
                            );
                            assert_eq!(
                                admission == CommitEpochAdmission::Corrupt,
                                row_in_required_state && (!owner_present || !expiry_present)
                            );
                        }
                    }
                }
            }
        }
    }
}

/// Validate fresh backend physical facts for the existing operator reader.
/// Parking observations and a logical claim alone cannot establish this binding.
pub fn require_operator_input_attempt(
    physical: Option<PhysicalAttempt>,
    request: &RunDispatch,
    claim: &RunClaim,
) -> Result<PhysicalAttempt, DispatchError> {
    let physical = physical.ok_or_else(|| {
        DispatchError::Conflict("operator read requires an actual physical attempt".into())
    })?;
    if physical.claim != *claim
        || physical.closing
        || physical
            .thread_id
            .as_ref()
            .is_some_and(|thread| thread != request.thread_id())
        || physical.session_thread_id != request.session_thread_id
    {
        return Err(DispatchError::Conflict(
            "operator read does not own the current open physical binding".into(),
        ));
    }
    if physical.thread_id.is_none() || physical.binding.is_none() {
        return Err(DispatchError::Unavailable(
            "operator physical binding provenance is unknown".into(),
        ));
    }
    if physical
        .binding
        .as_ref()
        .is_some_and(|binding| binding.worker().lease_owner() != claim.owner)
    {
        return Err(DispatchError::Conflict(
            "operator physical Worker binding belongs to another incarnation".into(),
        ));
    }
    physical
        .validate_admission()
        .map_err(|error| DispatchError::Unavailable(error.to_string()))?;
    Ok(physical)
}
