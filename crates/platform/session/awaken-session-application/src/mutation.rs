// @formal entrypoint session.internal_create_accepts_only_a_complete_durable_root_and_recovers_without_a_job_store
// @formal entrypoint session_time.root_observations_are_revision_bound_and_replay_stable
// @formal evidence session.delete_retry_never_reopens_duplicates_fact_or_changes_cleanup_identity
//! Canonical durable Session root mutation boundary.

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use crate::SessionCreationError;
use awaken_session_contract::SessionAggregate;
use awaken_session_contract::{
    IdempotencyRecord, ManagedLifecycleFact, PersistedSession, SessionMutation,
    SessionMutationPayload, SessionMutationResult, SessionRepositoryError,
};
use awaken_session_contract::{SessionRepository, SessionRepositoryReads};
use awaken_session_execution_contract::{
    BeginSessionRealization, RenewSessionRealization, SessionRealizationControl as _,
    SessionRealizationControlFailure, SessionRealizationDirective, SessionRealizationLeaseReceipt,
};
pub use awaken_session_execution_contract::{
    SessionAdmissionFailure, SessionMutationError, SessionRootCommit, SessionStateViolation,
};
use awaken_session_types::SessionRevision;
use awaken_time::WallClockExt as _;

use crate::creation::{
    CompleteSessionCreateResult, CompleteSessionRoot, DurableSessionRoot,
    SessionCreationCompletion, validated_create_replay,
};

pub(crate) fn repository_failure(error: SessionRepositoryError) -> SessionMutationError {
    error.into()
}

pub(crate) async fn session_owner(
    repository: &dyn SessionRepositoryReads,
    session_id: &awaken_session_types::SessionId,
) -> Result<String, SessionMutationError> {
    repository
        .owner(session_id)
        .await
        .map_err(repository_failure)
}

/// What one snapshot commit did to the durable root: the committed aggregate,
/// whether *this* call applied it, and the original atomic receipt revision.
///
/// These values are sealed because the result and its revision are decisions
/// a caller must not author. A concurrent replay loses the root CAS and reads
/// the winner's
/// aggregate back; reporting that read as an application is what duplicated a
/// terminal fact on the delete path. That reload may observe a later mutation,
/// so its revision cannot replace the original receipt. All three values leave
/// the CAS
/// together, and the only producer is
/// [`SessionMutations::commit_session_snapshot_with_record`] — a literal is a
/// compile error outside this module:
///
/// ```compile_fail,E0451
/// use awaken_session_application::SnapshotCommit;
///
/// fn fabricate(session: awaken_session_contract::PersistedSession) -> SnapshotCommit {
///     SnapshotCommit {
///         session,
///         transitioned: true,
///         committed_revision: awaken_session_types::SessionRevision(1),
///     }
/// }
/// ```
#[derive(Clone, Debug, PartialEq)]
#[must_use = "a snapshot commit carries the applied/replayed outcome; name what happens to it"]
pub struct SnapshotCommit {
    session: PersistedSession,
    transitioned: bool,
    committed_revision: SessionRevision,
}

impl SnapshotCommit {
    /// Whether this call won the root CAS. `false` is an absorbing replay whose
    /// aggregate was written by a concurrent winner.
    #[must_use]
    pub fn transitioned(&self) -> bool {
        self.transitioned
    }

    #[must_use]
    pub fn session(&self) -> &PersistedSession {
        &self.session
    }

    /// Original revision of this command's atomic repository receipt. A replay
    /// may reload a newer aggregate; its current revision cannot replace this
    /// immutable command coordinate.
    #[must_use]
    pub fn committed_revision(&self) -> SessionRevision {
        self.committed_revision
    }

    /// Take the current committed aggregate and deliberately drop the receipt
    /// outcome/revision, for a command whose response does not report them.
    #[must_use]
    pub fn into_session(self) -> PersistedSession {
        self.session
    }
}

/// Update only the existing root observation. The caller compiles idempotency
/// before invoking this kernel, and only the repository CAS can persist it.
#[cfg(any(test, kani))]
fn observe_root_update(previous: &mut Option<u64>, now: u64) {
    *previous = awaken_session_contract::session_root_update_observation(*previous, now);
}

/// Interpret the actual repository receipt once. Both successful variants keep
/// their original revision; only Applied permits accepting the local candidate.
/// Replay requires loading the durable root through the existing port.
fn snapshot_commit_receipt(
    result: SessionMutationResult,
) -> Result<(SessionRevision, bool), SessionMutationError> {
    match result {
        SessionMutationResult::Applied { new_revision } => Ok((new_revision, true)),
        SessionMutationResult::Replayed { new_revision } => Ok((new_revision, false)),
        SessionMutationResult::Conflict { .. } => Err(SessionMutationError::Conflict),
        SessionMutationResult::IdempotencyMismatch => {
            Err(SessionMutationError::IdempotencyMismatch)
        }
        SessionMutationResult::AcknowledgedNoOp { .. } => Err(SessionMutationError::Internal(
            "an Event no-op receipt cannot certify a root mutation".into(),
        )),
    }
}

/// The sole full-snapshot key/hash compiler for application commands and
/// Environment admission/receipts. Unlike default Create request identity,
/// this fingerprint retains all server-owned materialization facts.
/// The existing B16 CAS-race and T6 old-create-replay cause tables cover the
/// distinction: different first expiry is a different snapshot command;
/// missing/present-empty is excluded only from default Create request identity.
pub(crate) fn compile_session_snapshot_idempotency(
    session: &SessionAggregate,
    operation: &str,
) -> IdempotencyRecord {
    let payload_hash = SessionMutationPayload::Replace(session.snapshot().clone()).stable_hash();
    IdempotencyRecord {
        key: format!(
            "session:{operation}:{}:{}:{payload_hash}",
            session.session_id, session.revision.0
        ),
        payload_hash,
    }
}

pub(crate) fn aggregate_from_snapshot(
    session: PersistedSession,
) -> Result<SessionAggregate, SessionRepositoryError> {
    SessionAggregate::try_from(session)
        .map_err(|error| SessionRepositoryError::Corrupt(error.to_string()))
}

/// One root-CAS retry bound shared by commands and binding receipts.
pub(crate) const ROOT_CAS_ATTEMPTS: usize = 6;

/// The one Session-root mutation component. Use-case services share the
/// original Repository and Clock; this component does not create a store,
/// driver, retry queue or alternative idempotency protocol.
pub struct SessionMutations {
    repository: Arc<dyn SessionRepository>,
    conditional_publication:
        Option<Arc<dyn awaken_session_contract::SessionConditionalPublication>>,
    clock: Arc<dyn awaken_time::WallClock>,
    mutation_sequence: Arc<AtomicU64>,
    observe_commits: bool,
}

impl SessionMutations {
    pub(crate) fn new(
        repository: Arc<dyn SessionRepository>,
        clock: Arc<dyn awaken_time::WallClock>,
    ) -> Self {
        Self {
            repository,
            conditional_publication: None,
            clock,
            mutation_sequence: Arc::new(AtomicU64::new(0)),
            observe_commits: true,
        }
    }

    pub(crate) fn with_repository(
        &self,
        repository: Arc<dyn SessionRepository>,
        observe_commits: bool,
    ) -> Self {
        Self {
            repository,
            // A conditional claim retains no backend resource, so its selected
            // source is the unshared original repository; the publication role
            // selected with that repository is the one its Root CAS consumes.
            conditional_publication: self.conditional_publication.clone(),
            clock: self.clock.clone(),
            mutation_sequence: self.mutation_sequence.clone(),
            observe_commits: self.observe_commits && observe_commits,
        }
    }

    pub(crate) fn with_conditional_publication(
        mut self,
        publication: Option<Arc<dyn awaken_session_contract::SessionConditionalPublication>>,
    ) -> Self {
        self.conditional_publication = publication;
        self
    }

    pub(crate) fn repository(&self) -> &Arc<dyn SessionRepository> {
        &self.repository
    }

    /// Shared replacement boundary for application commands and Runtime binding
    /// receipts. Idempotency is compiled before observation; the repository remains
    /// the sole CAS owner. Callers retain their domain-specific retry/error policy.
    pub(crate) async fn commit_observed_snapshot(
        repository: &dyn SessionRepository,
        owner_scope: &str,
        session: &mut SessionAggregate,
        idempotency: IdempotencyRecord,
        lifecycle_facts: Vec<ManagedLifecycleFact>,
        now: u64,
    ) -> Result<SessionMutationResult, SessionRepositoryError> {
        Self::commit_candidate(
            |mutation| repository.commit(owner_scope, mutation),
            session.compile_mutation(owner_scope, idempotency, lifecycle_facts, now),
            now,
            true,
        )
        .await
    }

    async fn commit_candidate<F, Fut, E>(
        commit: F,
        mutation: SessionMutation,
        now: u64,
        observe_commits: bool,
    ) -> Result<SessionMutationResult, E>
    where
        F: FnOnce(SessionMutation) -> Fut + Send,
        Fut: std::future::Future<Output = Result<SessionMutationResult, E>> + Send,
    {
        let observation = observe_commits
            .then(|| crate::sandbox_observation::prepare(&mutation.payload, now))
            .flatten();
        let result = commit(mutation).await;
        crate::sandbox_observation::committed(observation, result.as_ref().ok());
        result
    }

    /// Import one authoritative read into the controlled working candidate.
    pub(crate) async fn session_aggregate(
        &self,
        session_id: &awaken_session_types::SessionId,
    ) -> Result<SessionAggregate, SessionRepositoryError> {
        self.repository
            .get(session_id)
            .await
            .and_then(aggregate_from_snapshot)
    }

    pub(crate) async fn session_mutation_input(
        &self,
        session_id: &awaken_session_types::SessionId,
    ) -> Result<
        (
            SessionAggregate,
            Option<awaken_session_contract::SessionPredecessor>,
        ),
        SessionRepositoryError,
    > {
        let (root, point) = self.repository.read_for_mutation(session_id).await?;
        Ok((aggregate_from_snapshot(root)?, point))
    }

    /// Allocate one process-call identity for a mutation that intentionally has
    /// no external idempotency key. The identity remains stable across this
    /// call's root-CAS retries, while two genuinely distinct concurrent calls
    /// can never collapse merely because their compiled snapshots are equal.
    pub(crate) fn fresh_mutation_record(
        &self,
        runtime_incarnation: &str,
        session_id: &str,
        operation: &str,
    ) -> IdempotencyRecord {
        let sequence = self.mutation_sequence.fetch_add(1, Ordering::Relaxed);
        let identity = awaken_agent_contract::stable_fingerprint(&(
            "session-application-mutation-v1",
            runtime_incarnation,
            sequence,
            session_id,
            operation,
        ));
        IdempotencyRecord {
            key: format!("session:{operation}:{session_id}:{identity}"),
            payload_hash: identity,
        }
    }

    /// Withdraw only an unissued run-free preparation lease through the
    /// aggregate's guarded `withdraw_unused_preparation` transition. Consumes
    /// the move-only [`awaken_session_contract::UnissuedPreparationGrant`]
    /// minted by `begin_run_free_preparation`, making it a compile-time error
    /// to pass an arbitrary Run lease or withdraw the same grant twice.
    pub(crate) async fn withdraw_unused_preparation(
        &self,
        session_id: &awaken_session_types::SessionId,
        grant: awaken_session_contract::UnissuedPreparationGrant,
    ) -> Result<awaken_session_contract::SessionRealizationRetirement, SessionMutationError> {
        for attempt in 0..ROOT_CAS_ATTEMPTS {
            let owner_scope = match self.owner(session_id).await {
                Ok(owner_scope) => owner_scope,
                Err(SessionMutationError::NotFound) => {
                    return Ok(
                        awaken_session_contract::SessionRealizationRetirement::Superseded {},
                    );
                }
                Err(error) => return Err(error),
            };
            let mut session = match self.session_aggregate(session_id).await {
                Ok(session) => session,
                Err(SessionRepositoryError::NotFound) => {
                    return Ok(
                        awaken_session_contract::SessionRealizationRetirement::Superseded {},
                    );
                }
                Err(error) => return Err(repository_failure(error)),
            };
            let before = session.realization.clone();
            let outcome = session.assignment().withdraw_unused_preparation(&grant);
            if outcome != (awaken_session_contract::SessionRealizationRetirement::Retired {})
                || session.realization == before
            {
                return Ok(outcome);
            }
            match self
                .commit_session_snapshot_with_outcome(
                    &owner_scope,
                    session,
                    "withdraw-unused-preparation",
                    Vec::new(),
                )
                .await
            {
                Ok(_) => return Ok(outcome),
                Err(SessionMutationError::Conflict) if attempt + 1 < ROOT_CAS_ATTEMPTS => {}
                Err(error) => return Err(error),
            }
        }
        Err(SessionMutationError::Conflict)
    }

    pub(crate) async fn retire_issued_realization(
        &self,
        command: awaken_session_execution_contract::RetireSessionRealization,
    ) -> Result<awaken_session_contract::SessionRealizationRetirement, SessionMutationError> {
        for _ in 0..ROOT_CAS_ATTEMPTS {
            let owner = self.owner(&command.session_id).await?;
            let mut session = self.session_aggregate(&command.session_id).await?;
            let before = session.realization.clone();
            let outcome = session.assignment().retire_issued(&command.lease);
            if outcome != (awaken_session_contract::SessionRealizationRetirement::Retired {})
                || session.realization == before
            {
                return Ok(outcome);
            }
            match self
                .commit_session_snapshot_with_outcome(
                    &owner,
                    session,
                    "retire-issued-session-realization",
                    Vec::new(),
                )
                .await
            {
                Ok(_) => return Ok(outcome),
                Err(SessionMutationError::Conflict) => continue,
                Err(error) => return Err(error),
            }
        }
        Err(SessionMutationError::Conflict)
    }

    pub async fn owner(
        &self,
        session_id: &awaken_session_types::SessionId,
    ) -> Result<String, SessionMutationError> {
        session_owner(self.repository.as_ref(), session_id).await
    }

    /// Insert one newly compiled Session root. Exact replays return the durable
    /// aggregate; a different command targeting the same identity conflicts.
    pub(crate) async fn create_session_root(
        &self,
        owner_scope: &str,
        mut root: CompleteSessionRoot,
        idempotency: IdempotencyRecord,
        lifecycle_facts: Vec<ManagedLifecycleFact>,
    ) -> Result<CompleteSessionCreateResult, SessionCreationError> {
        let private_binding =
            awaken_session_contract::SessionPrivateBinding::of(root.as_session()).cloned();
        // Receipt identity was compiled before this server-owned observation.
        // A repository replay returns the first committed times unchanged.
        let now = self.clock.now_ms();
        root.observe_creation(now)?;
        let result = self
            .repository
            .create(
                owner_scope,
                root.into_session(),
                idempotency,
                lifecycle_facts,
            )
            .await
            .map_err(SessionCreationError::repository)?;
        let returned = match &result {
            awaken_session_contract::SessionCreateResult::Applied(session)
            | awaken_session_contract::SessionCreateResult::Replayed(session) => session,
        };
        // A valid receipt identifies an original effect, never a different
        // private owner. Check before projection, realization or returning it.
        if awaken_session_contract::SessionPrivateBinding::of(returned) != private_binding.as_ref()
        {
            return Err(SessionCreationError::Conflict);
        }
        match result {
            awaken_session_contract::SessionCreateResult::Applied(session) => {
                crate::sandbox_observation::created(&session, session.revision, now);
                Ok(CompleteSessionCreateResult::Applied(
                    DurableSessionRoot::from_applied(session)?,
                ))
            }
            awaken_session_contract::SessionCreateResult::Replayed(session) => {
                Ok(CompleteSessionCreateResult::Replayed(
                    DurableSessionRoot::from_recovery(session)
                        .map_err(|message| SessionCreationError::Internal(message.into()))?,
                ))
            }
        }
    }

    /// Atomically inspect the repository's create receipt and identity. This is
    /// the only preflight used by deterministic protocol creates; it never
    /// assembles receipt, aggregate, and owner from separate reads.
    pub async fn replay_session_create(
        &self,
        owner_scope: &str,
        session_id: &awaken_session_types::SessionId,
        idempotency: &IdempotencyRecord,
    ) -> Result<Option<PersistedSession>, SessionCreationError> {
        self.replay_session_create_with_completion(
            owner_scope,
            session_id,
            idempotency,
            SessionCreationCompletion::AwaitRealization,
            None,
        )
        .await
    }

    /// Atomically inspect an asynchronous create receipt without converting a
    /// durably failed realization into a transport-level create conflict. The
    /// repository read and identity comparison remain the same authority as
    /// [`Self::replay_session_create`]; only the caller's completion boundary
    /// differs.
    pub async fn replay_accepted_session_create(
        &self,
        owner_scope: &str,
        session_id: &awaken_session_types::SessionId,
        idempotency: &IdempotencyRecord,
    ) -> Result<Option<PersistedSession>, SessionCreationError> {
        self.replay_session_create_with_completion(
            owner_scope,
            session_id,
            idempotency,
            SessionCreationCompletion::AcceptDurableRoot,
            None,
        )
        .await
    }

    /// Recover an exact private create receipt after current trusted ingress.
    /// Ownership is checked against the original root in the same repository
    /// result; this method never upgrades a Workspace or legacy root.
    pub async fn replay_private_session_create(
        &self,
        binding: &awaken_session_contract::SessionPrivateBinding,
        session_id: &awaken_session_types::SessionId,
        idempotency: &IdempotencyRecord,
    ) -> Result<Option<PersistedSession>, SessionCreationError> {
        self.replay_session_create_with_completion(
            binding.workspace_id(),
            session_id,
            idempotency,
            SessionCreationCompletion::AwaitRealization,
            Some(binding),
        )
        .await
    }

    /// Recover a private accepted root without re-entering realization.
    pub async fn replay_accepted_private_session_create(
        &self,
        binding: &awaken_session_contract::SessionPrivateBinding,
        session_id: &awaken_session_types::SessionId,
        idempotency: &IdempotencyRecord,
    ) -> Result<Option<PersistedSession>, SessionCreationError> {
        self.replay_session_create_with_completion(
            binding.workspace_id(),
            session_id,
            idempotency,
            SessionCreationCompletion::AcceptDurableRoot,
            Some(binding),
        )
        .await
    }

    pub(super) async fn replay_session_create_with_completion(
        &self,
        owner_scope: &str,
        session_id: &awaken_session_types::SessionId,
        idempotency: &IdempotencyRecord,
        completion: SessionCreationCompletion,
        private_binding: Option<&awaken_session_contract::SessionPrivateBinding>,
    ) -> Result<Option<PersistedSession>, SessionCreationError> {
        self.repository
            .replay_create(owner_scope, session_id, idempotency)
            .await
            .map_err(SessionCreationError::repository)?
            .filter(|session| {
                awaken_session_contract::SessionPrivateBinding::of(session) == private_binding
            })
            .map(|session| validated_create_replay(session, completion))
            .transpose()
    }

    /// Commit a complete aggregate replacement through the sole root CAS and
    /// return the canonical Applied/Replayed outcome with it.
    ///
    /// There is deliberately no outcome-discarding sibling. The one that
    /// existed returned only the aggregate, so a command that *did* report
    /// applied/replayed had to invent the second half beside the call — which
    /// is exactly how a concurrent archive replay came to report itself as an
    /// application. A caller whose response does not carry the distinction
    /// names the discard with [`SnapshotCommit::into_session`].
    pub async fn commit_session_snapshot_with_outcome(
        &self,
        owner_scope: &str,
        session: SessionAggregate,
        operation: &str,
        lifecycle_facts: Vec<ManagedLifecycleFact>,
    ) -> Result<SnapshotCommit, SessionMutationError> {
        self.commit_session_snapshot_with_outcome_using(
            self,
            owner_scope,
            session,
            operation,
            lifecycle_facts,
        )
        .await
    }

    pub async fn commit_session_snapshot_with_outcome_using(
        &self,
        commit: &dyn SessionRootCommit,
        owner_scope: &str,
        session: SessionAggregate,
        operation: &str,
        lifecycle_facts: Vec<ManagedLifecycleFact>,
    ) -> Result<SnapshotCommit, SessionMutationError> {
        // Keep the shared aggregate-owning future off each caller's stack, as
        // at the existing creation boundary. Polling/cancellation remain inline
        // with this caller; no task or retry owner is detached.
        let idempotency = compile_session_snapshot_idempotency(&session, operation);
        Box::pin(self.commit_session_snapshot_with_record_using(
            commit,
            owner_scope,
            session,
            idempotency,
            lifecycle_facts,
        ))
        .await
    }

    pub async fn commit_session_snapshot_with_record(
        &self,
        owner_scope: &str,
        session: SessionAggregate,
        idempotency: IdempotencyRecord,
        lifecycle_facts: Vec<ManagedLifecycleFact>,
    ) -> Result<SnapshotCommit, SessionMutationError> {
        self.commit_session_snapshot_with_record_using(
            self,
            owner_scope,
            session,
            idempotency,
            lifecycle_facts,
        )
        .await
    }

    pub async fn commit_session_snapshot_with_record_using(
        &self,
        commit: &dyn SessionRootCommit,
        owner_scope: &str,
        session: SessionAggregate,
        idempotency: IdempotencyRecord,
        lifecycle_facts: Vec<ManagedLifecycleFact>,
    ) -> Result<SnapshotCommit, SessionMutationError> {
        Box::pin(self.commit_read_snapshot(
            commit,
            owner_scope,
            session,
            idempotency,
            lifecycle_facts,
            None,
        ))
        .await
    }

    pub(crate) async fn commit_read_snapshot(
        &self,
        commit: &dyn SessionRootCommit,
        owner_scope: &str,
        mut session: SessionAggregate,
        idempotency: IdempotencyRecord,
        lifecycle_facts: Vec<ManagedLifecycleFact>,
        predecessor: Option<awaken_session_contract::SessionPredecessor>,
    ) -> Result<SnapshotCommit, SessionMutationError> {
        let session_id = session.session_id.clone();
        let now = self.clock.now_ms();
        let result = Self::commit_candidate(
            |mutation| async move {
                use awaken_session_contract::SessionObservedCommit;
                let mutation = match predecessor {
                    Some(predecessor) => match commit
                        .commit_observed(owner_scope, mutation, predecessor)
                        .await?
                    {
                        SessionObservedCommit::Committed(result) => return Ok(result),
                        SessionObservedCommit::Unhandled(mutation) => *mutation,
                    },
                    None => mutation,
                };
                commit.commit(owner_scope, mutation).await
            },
            session.compile_mutation(owner_scope, idempotency, lifecycle_facts, now),
            now,
            self.observe_commits,
        )
        .await?;
        let (committed_revision, transitioned) = snapshot_commit_receipt(result)?;
        let session = if transitioned {
            session
                .into_applied_snapshot(committed_revision)
                .map_err(SessionStateViolation::from)?
        } else {
            self.repository
                .get(&session_id)
                .await
                .map_err(repository_failure)?
        };
        Ok(SnapshotCommit {
            session,
            transitioned,
            committed_revision,
        })
    }

    /// Execute any validated root mutation, including terminal tombstones.
    /// Aggregate command compilation happens before this boundary; repository
    /// result classification happens only here.
    pub async fn commit_mutation(
        &self,
        owner_scope: &str,
        mutation: SessionMutation,
    ) -> Result<SessionMutationResult, SessionMutationError> {
        Self::commit_candidate(
            |mutation| self.repository.commit(owner_scope, mutation),
            mutation,
            self.clock.now_ms(),
            self.observe_commits,
        )
        .await
        .map_err(repository_failure)
    }
}

/// The object adapter consumes the exact claim condition in the root CAS.
pub(crate) struct ConditionalSessionRootCommit<'a> {
    pub(crate) mutations: &'a SessionMutations,
    pub(crate) session: &'a awaken_session_types::SessionId,
    pub(crate) condition: &'a awaken_session_types::SessionPublicationCondition,
}

impl ConditionalSessionRootCommit<'_> {
    fn publication(
        &self,
    ) -> Result<&dyn awaken_session_contract::SessionConditionalPublication, SessionMutationError>
    {
        self.mutations
            .conditional_publication
            .as_deref()
            .ok_or_else(|| {
                repository_failure(awaken_session_contract::SessionRepositoryError::NotApplied(
                    "Session repository cannot consume the publication condition".into(),
                ))
            })
    }
}

#[async_trait::async_trait]
impl SessionRootCommit for ConditionalSessionRootCommit<'_> {
    async fn validate_claim(&self) -> Result<(), SessionMutationError> {
        if !self
            .publication()?
            .validate_publication_condition(self.session, self.condition, None)
            .await
            .map_err(repository_failure)?
        {
            return Err(SessionMutationError::Conflict);
        }
        Ok(())
    }

    async fn commit(
        &self,
        owner_scope: &str,
        mutation: SessionMutation,
    ) -> Result<SessionMutationResult, SessionMutationError> {
        self.publication()?
            .commit_conditionally(owner_scope, mutation, self.condition)
            .await
            .map_err(repository_failure)
    }

    async fn validate(
        &self,
        id: &awaken_session_types::SessionId,
        revision: SessionRevision,
    ) -> Result<bool, SessionMutationError> {
        if id != self.session {
            return Err(SessionMutationError::Conflict);
        }
        self.publication()?
            .validate_publication_condition(id, self.condition, Some(revision))
            .await
            .map_err(repository_failure)
    }
}

#[async_trait::async_trait]
impl SessionRootCommit for SessionMutations {
    async fn validate_claim(&self) -> Result<(), SessionMutationError> {
        Ok(())
    }

    async fn commit(
        &self,
        owner_scope: &str,
        mutation: SessionMutation,
    ) -> Result<SessionMutationResult, SessionMutationError> {
        self.repository
            .commit(owner_scope, mutation)
            .await
            .map_err(repository_failure)
    }

    async fn commit_observed(
        &self,
        owner_scope: &str,
        mutation: SessionMutation,
        predecessor: awaken_session_contract::SessionPredecessor,
    ) -> Result<awaken_session_contract::SessionObservedCommit, SessionMutationError> {
        self.repository
            .commit_observed(owner_scope, mutation, predecessor)
            .await
            .map_err(repository_failure)
    }

    async fn validate(
        &self,
        _: &awaken_session_types::SessionId,
        _: SessionRevision,
    ) -> Result<bool, SessionMutationError> {
        // The ordinary application path has no external Dispatch tenure. Its
        // aggregate/Repository CAS retains exactly the existing authority law.
        Ok(true)
    }
}

/// Classify a conditional realization failure when an Object Engine backend
/// returned `Unavailable` (mapped from `SessionRepositoryError::NotApplied`).
///
/// Decision table (unit tests in `mutation::admission_cause_tests`):
/// | Rule | Result | Condition | `validate_publication_condition` | Final outcome |
/// | R1 | `Ok(v)` | any | not called | `Ok(v)` |
/// | R2 | `Err(Unavailable)` | `None` | not called | `Err(Unavailable)` (503) |
/// | R3 | `Err(Unavailable)` | `Some(c)` | `Ok(false)` (cancelled/expired/superseded) | `Err(StaleOwnership)` (409) |
/// | R4 | `Err(Unavailable)` | `Some(c)` | `Ok(true)` (transient CAS contention) | `Err(Unavailable)` (503) |
/// | R5 | `Err(Unavailable)` | `Some(c)` | `Err(_)` (backend unreachable) | `Err(Unavailable)` (503) |
/// | R6 | `Err(other)` | any | not called | `Err(other)` |
async fn classify_conditional_realization_failure<T>(
    conditional_publication: Option<&dyn awaken_session_contract::SessionConditionalPublication>,
    session: &awaken_session_types::SessionId,
    condition: Option<&awaken_session_types::SessionPublicationCondition>,
    result: Result<T, SessionRealizationControlFailure>,
) -> Result<T, SessionRealizationControlFailure> {
    match result {
        Err(SessionRealizationControlFailure::Unavailable(detail)) => {
            if let (Some(publication), Some(condition)) = (conditional_publication, condition)
                && matches!(
                    publication
                        .validate_publication_condition(session, condition, None)
                        .await,
                    Ok(false)
                )
            {
                return Err(SessionRealizationControlFailure::StaleOwnership);
            }
            Err(SessionRealizationControlFailure::Unavailable(detail))
        }
        other => other,
    }
}

// Object publication conditions select the same Root CAS at the application boundary.
impl crate::SessionRealizations {
    /// Adapt the object claim observation to the shared final Root gate.
    pub async fn begin_session_realization_conditionally(
        &self,
        command: BeginSessionRealization,
        condition: Option<&awaken_session_types::SessionPublicationCondition>,
    ) -> Result<SessionRealizationDirective, SessionRealizationControlFailure> {
        let session = command.session_id.clone();
        let conditional =
            condition.map(|condition| crate::mutation::ConditionalSessionRootCommit {
                mutations: self.mutations.as_ref(),
                session: &session,
                condition,
            });
        let commit: &dyn crate::SessionRootCommit = match &conditional {
            Some(gate) => gate,
            None => self.mutations.as_ref(),
        };
        let result = self
            .begin_session_realization_with_commit(command, commit)
            .await;
        classify_conditional_realization_failure(
            self.mutations.conditional_publication.as_deref(),
            &session,
            condition,
            result,
        )
        .await
    }

    pub(crate) async fn renew_with_publication_condition(
        &self,
        command: RenewSessionRealization,
        condition: Option<&awaken_session_types::SessionPublicationCondition>,
    ) -> Result<SessionRealizationLeaseReceipt, SessionRealizationControlFailure> {
        let Some(condition) = condition else {
            return self.renew_session_realization(command).await;
        };
        let session = command.session_id.clone();
        let commit = crate::mutation::ConditionalSessionRootCommit {
            mutations: self.mutations.as_ref(),
            session: &session,
            condition,
        };
        let lease = classify_conditional_realization_failure(
            self.mutations.conditional_publication.as_deref(),
            &session,
            Some(condition),
            self.renew_session_realization_with_commit(command, &commit)
                .await,
        )
        .await?;
        SessionRealizationLeaseReceipt::issued_at(lease, self.clock.now_ms())
    }
}

#[cfg(any(test, kani))]
mod observation_proofs;

#[cfg(test)]
mod admission_cause_tests {
    use super::*;
    use awaken_runtime_contract::runs::{RunError, RunErrorKind};
    use awaken_session_execution_contract::SessionRealizationControlFailure as Control;

    #[test]
    fn admission_retains_original_runtime_or_control_cause() {
        // Cause/effect graph: R1 Runtime cause => preserve kind/code/message;
        // R2 original Control cause => preserve the exact closed variant through
        // the cloneable CAS error. Identical text cannot classify either cause.
        // The old Runtime inlet and new Begin-only inlet share one carrier;
        // Control::NotReady must not become generic Unavailable, and stale must
        // not become an ordinary Root CAS Conflict. All closed causes are total.
        for kind in [
            RunErrorKind::BadRequest,
            RunErrorKind::Conflict,
            RunErrorKind::Internal,
            RunErrorKind::Unavailable,
        ] {
            let original = RunError {
                kind,
                code: "same-code".into(),
                message: "same-text".into(),
            };
            let mutation = SessionMutationError::admission(original);
            let round: RunError = mutation.into();
            assert_eq!(
                (round.kind, round.code.as_str(), round.message.as_str()),
                (kind, "same-code", "same-text"),
                "R1"
            );
        }
        for cause in [
            Control::NotFound,
            Control::NotReady,
            Control::Retired,
            Control::Terminal,
            Control::StaleOwnership,
            Control::Conflict,
            Control::Invalid("same-text".into()),
            Control::Unavailable("same-text".into()),
            Control::Internal("same-text".into()),
        ] {
            let mutation: SessionMutationError = cause.clone().into();
            let round: Control = mutation.clone().into();
            assert_eq!(round, cause, "R2 exact Control, independent of text");
            let run: RunError = mutation.into();
            let expected: RunError = cause.into();
            assert_eq!(
                (run.kind, run.code, run.message),
                (expected.kind, expected.code, expected.message),
                "R2 neutral projection"
            );
        }
    }

    struct StubConditionalPublication {
        outcome: Result<bool, awaken_session_contract::SessionRepositoryError>,
    }

    #[async_trait::async_trait]
    impl awaken_session_contract::SessionConditionalPublication for StubConditionalPublication {
        async fn commit_conditionally(
            &self,
            _: &str,
            _: awaken_session_contract::SessionMutation,
            _: &awaken_session_types::SessionPublicationCondition,
        ) -> Result<
            awaken_session_contract::SessionMutationResult,
            awaken_session_contract::SessionRepositoryError,
        > {
            unreachable!("decision-table stub only exercises validate_publication_condition")
        }

        async fn validate_publication_condition(
            &self,
            _: &awaken_session_types::SessionId,
            _: &awaken_session_types::SessionPublicationCondition,
            _: Option<awaken_session_types::SessionRevision>,
        ) -> Result<bool, awaken_session_contract::SessionRepositoryError> {
            self.outcome.clone()
        }
    }

    #[tokio::test]
    async fn conditional_realization_failure_classification_decision_table() {
        let sid = awaken_session_types::SessionId::from("sesn_cond_fence");
        let cond = awaken_session_types::SessionPublicationCondition::new("cond-token".into())
            .expect("valid condition");
        let fenced_pub = StubConditionalPublication { outcome: Ok(false) };
        let live_pub = StubConditionalPublication { outcome: Ok(true) };
        let down_pub = StubConditionalPublication {
            outcome: Err(
                awaken_session_contract::SessionRepositoryError::AuthorityUnavailable(
                    "s3 down".into(),
                ),
            ),
        };

        // R1: Ok passes through unchanged
        assert_eq!(
            classify_conditional_realization_failure(Some(&fenced_pub), &sid, Some(&cond), Ok(42))
                .await,
            Ok(42),
            "R1"
        );
        // R2: Unavailable without condition stays Unavailable (503)
        assert_eq!(
            classify_conditional_realization_failure::<()>(
                Some(&fenced_pub),
                &sid,
                None,
                Err(Control::Unavailable("busy".into())),
            )
            .await,
            Err(Control::Unavailable("busy".into())),
            "R2"
        );
        // R3: Unavailable + fenced condition (Ok(false)) -> StaleOwnership (409)
        assert_eq!(
            classify_conditional_realization_failure::<()>(
                Some(&fenced_pub),
                &sid,
                Some(&cond),
                Err(Control::Unavailable(
                    "Session publication condition fenced".into()
                )),
            )
            .await,
            Err(Control::StaleOwnership),
            "R3"
        );
        // R4: Unavailable + still-live condition (Ok(true)) -> stays Unavailable (503)
        assert_eq!(
            classify_conditional_realization_failure::<()>(
                Some(&live_pub),
                &sid,
                Some(&cond),
                Err(Control::Unavailable("contention".into())),
            )
            .await,
            Err(Control::Unavailable("contention".into())),
            "R4"
        );
        // R5: Unavailable + unreachable condition store -> stays Unavailable (503)
        assert_eq!(
            classify_conditional_realization_failure::<()>(
                Some(&down_pub),
                &sid,
                Some(&cond),
                Err(Control::Unavailable("s3 timeout".into())),
            )
            .await,
            Err(Control::Unavailable("s3 timeout".into())),
            "R5"
        );
        // R6: Other error variants pass through unchanged
        for other in [
            Control::Conflict,
            Control::NotFound,
            Control::Terminal,
            Control::Invalid("bad".into()),
            Control::Internal("bug".into()),
        ] {
            assert_eq!(
                classify_conditional_realization_failure::<()>(
                    Some(&fenced_pub),
                    &sid,
                    Some(&cond),
                    Err(other.clone()),
                )
                .await,
                Err(other),
                "R6"
            );
        }
    }
}
