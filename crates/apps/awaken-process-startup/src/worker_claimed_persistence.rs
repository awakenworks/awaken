// @formal surface requirement=assembly.binary_roles.role_assembly
// @formal reason: Store assembly selects exact pool affinity once and composes original claim, Work, Root and recovery kernels.
//! The process-selected implementation of existing claimed Worker operations.
//! Cold application preparation never owns the Dispatch connection. Each final
//! Root mutation and every returned result re-enters this exact claim boundary.
use std::sync::Arc;

use awaken_agent_contract::thread::read::recovery::{LoadedRunRecovery, ThreadPrefixRef};
use awaken_agent_contract::{RunId, ThreadId};
use awaken_deployment_config::StoreKind;
use awaken_dispatch::{CommitEpochObservation, RunClaim, RunDispatch};
use awaken_dispatch_erasure::RuntimeAuthority;
use awaken_dispatch_http::WorkerClaimPersistence;
use awaken_runtime_contract::runs::RunError;
use awaken_session_application::{
    SessionAdmissionFailure, SessionApplication, SessionMutationError,
};
use awaken_session_application_contract::{
    SessionWorkAcquisition, SessionWorkAuthorityReceipt, SessionWorkGrant, SessionWorkOwnership,
};
use awaken_session_contract::SessionRepositoryError;
use awaken_session_types::SessionId;
use sqlx::{PgConnection, PgPool, Postgres, Transaction};

use crate::{ClaimConnectionUse, SessionWorkReleasePersistence};

mod checkpoints;
mod claimed_preparation;
mod gate;
mod sessions;
#[cfg(test)]
pub(crate) mod test_cut;

/// Reuse the store affinity already selected for conditional Work operations.
/// PostgreSQL dispatch selects Postgres even when Root/Work are independent;
/// independent denotes a Dispatch backend that holds no PostgreSQL connection.
pub fn worker_claimed_persistence(
    persistence: SessionWorkReleasePersistence,
    committed_store: StoreKind,
    runtime: Arc<dyn RuntimeAuthority>,
    application: Arc<SessionApplication>,
    clock: Arc<dyn awaken_time::WallClock>,
) -> WorkerClaimPersistence {
    select_worker_claimed_persistence(
        persistence,
        committed_store,
        runtime,
        application,
        clock,
        #[cfg(test)]
        None,
    )
}

pub(crate) fn select_worker_claimed_persistence(
    persistence: SessionWorkReleasePersistence,
    committed_store: StoreKind,
    runtime: Arc<dyn RuntimeAuthority>,
    application: Arc<SessionApplication>,
    clock: Arc<dyn awaken_time::WallClock>,
    #[cfg(test)] cut: Option<Arc<test_cut::FinalAdmissionTestCut>>,
) -> WorkerClaimPersistence {
    match persistence {
        SessionWorkReleasePersistence::Independent => WorkerClaimPersistence::Independent,
        SessionWorkReleasePersistence::Postgres { pool, roots, work } => {
            let selected = Arc::new(PostgresWorkerClaims {
                pool,
                roots,
                work,
                recovery_borrowed: committed_store == StoreKind::Postgres,
                runtime,
                views: application.work_assignments().persistence_views(),
                application,
                clock,
                #[cfg(test)]
                cut,
            });
            WorkerClaimPersistence::Postgres {
                checkpoints: selected.clone(),
                sessions: selected,
            }
        }
    }
}

#[derive(Clone)]
struct PostgresWorkerClaims {
    pool: PgPool,
    roots: ClaimConnectionUse,
    work: ClaimConnectionUse,
    recovery_borrowed: bool,
    runtime: Arc<dyn RuntimeAuthority>,
    application: Arc<SessionApplication>,
    views: awaken_session_application::SessionWorkPersistenceViews,
    clock: Arc<dyn awaken_time::WallClock>,
    #[cfg(test)]
    cut: Option<Arc<test_cut::FinalAdmissionTestCut>>,
}

#[derive(Clone, Copy)]
enum ClaimPurpose {
    Recovery,
    Resume,
    ResumeBegin,
    Model,
    Activity(awaken_session_execution_contract::SessionRunActivityAdmissionMode),
}
impl ClaimPurpose {
    fn needs_live(self) -> bool {
        matches!(
            self,
            Self::Resume | Self::ResumeBegin | Self::Model | Self::Activity(_)
        )
    }
}

#[derive(Clone)]
enum WorkAdmission {
    NotRequiredByOperation,
    Asserted(SessionWorkAuthorityReceipt),
}

#[derive(Clone)]
struct CommittedReadObservation {
    thread: ThreadId,
    run: RunId,
    prefix: ThreadPrefixRef,
}

struct RootGate {
    selected: Arc<PostgresWorkerClaims>,
    claim: RunClaim,
    original: RunDispatch,
    purpose: ClaimPurpose,
    work: WorkAdmission,
    committed: Option<CommittedReadObservation>,
}

/// Bounded retries for a fresh `REPEATABLE READ` transaction when PostgreSQL
/// aborts an uncommitted lock or statement with `SQLSTATE 40001`.
const PG_SERIALIZATION_RETRY_ATTEMPTS: usize = 4;

enum TxAttemptError<E> {
    SerializationConflict(String),
    Terminal(E),
}

impl<E> TxAttemptError<E> {
    fn map_terminal<U>(self, f: impl FnOnce(E) -> U) -> TxAttemptError<U> {
        match self {
            Self::SerializationConflict(detail) => TxAttemptError::SerializationConflict(detail),
            Self::Terminal(error) => TxAttemptError::Terminal(f(error)),
        }
    }
}

fn is_pg_serialization_failure(error: &sqlx::Error) -> bool {
    error
        .as_database_error()
        .is_some_and(|database| database.code().as_deref() == Some("40001"))
}

fn commit_tx_error<E>(
    error: sqlx::Error,
    map_non_serialization: impl FnOnce(sqlx::Error) -> E,
) -> TxAttemptError<E> {
    if is_pg_serialization_failure(&error) {
        TxAttemptError::SerializationConflict(error.to_string())
    } else {
        TxAttemptError::Terminal(map_non_serialization(error))
    }
}

async fn retry_serialization_conflict<T, E, F, Fut>(
    exhausted: impl Fn(String) -> E,
    mut attempt_fn: F,
) -> Result<T, E>
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = Result<T, TxAttemptError<E>>>,
{
    for attempt in 0..PG_SERIALIZATION_RETRY_ATTEMPTS {
        match attempt_fn().await {
            Ok(value) => return Ok(value),
            Err(TxAttemptError::SerializationConflict(detail)) => {
                if attempt + 1 < PG_SERIALIZATION_RETRY_ATTEMPTS {
                    // awaken-allow(wait): bounded backoff after PostgreSQL
                    // SQLSTATE 40001 aborts an uncommitted REPEATABLE READ
                    // transaction before retrying in a fresh snapshot.
                    tokio::time::sleep(std::time::Duration::from_millis(5 << attempt)).await;
                    continue;
                }
                return Err(exhausted(detail));
            }
            Err(TxAttemptError::Terminal(error)) => return Err(error),
        }
    }
    unreachable!("PG_SERIALIZATION_RETRY_ATTEMPTS is non-zero")
}

fn unavailable(error: impl std::fmt::Display) -> RunError {
    RunError::unavailable(error.to_string())
}
fn mutation(error: SessionRepositoryError) -> SessionMutationError {
    error.into()
}
fn internal(error: impl std::fmt::Display) -> RunError {
    RunError::internal(error.to_string())
}

impl PostgresWorkerClaims {
    async fn transaction(
        &self,
        purpose: ClaimPurpose,
    ) -> Result<Transaction<'_, Postgres>, RunError> {
        let mut transaction = self.pool.begin().await.map_err(internal)?;
        // Resume is the original claim/Work/Root writer: Read Committed lets
        // distinct child claims serialize renewal of their shared parent Work.
        // Recovery and Model/Activity prefix witnesses retain one Repeatable
        // Read snapshot, established before the first claim FOR UPDATE.
        if !matches!(purpose, ClaimPurpose::Resume | ClaimPurpose::ResumeBegin) {
            sqlx::query("SET TRANSACTION ISOLATION LEVEL REPEATABLE READ")
                .execute(&mut *transaction)
                .await
                .map_err(internal)?;
        }
        Ok(transaction)
    }

    async fn observe(
        &self,
        connection: &mut PgConnection,
        claim: &RunClaim,
        purpose: ClaimPurpose,
    ) -> Result<CommitEpochObservation, SessionAdmissionFailure> {
        match self.observe_in_tx(connection, claim, purpose).await {
            Ok(observation) => Ok(observation),
            Err(TxAttemptError::SerializationConflict(detail)) => Err(unavailable(detail).into()),
            Err(TxAttemptError::Terminal(error)) => Err(error),
        }
    }

    async fn observe_in_tx(
        &self,
        connection: &mut PgConnection,
        claim: &RunClaim,
        purpose: ClaimPurpose,
    ) -> Result<CommitEpochObservation, TxAttemptError<SessionAdmissionFailure>> {
        let observation = match purpose {
            ClaimPurpose::Activity(_) => {
                awaken_dispatch::lock_session_run_reservation_checked(connection, claim).await
            }
            _ => awaken_dispatch::lock_running_claim_checked(connection, claim).await,
        }
        .map_err(|error| match error {
            awaken_dispatch::PostgresClaimLockError::SerializationConflict(detail) => {
                TxAttemptError::SerializationConflict(detail)
            }
            awaken_dispatch::PostgresClaimLockError::Dispatch(error) => {
                TxAttemptError::Terminal(internal(error).into())
            }
        })?
        .ok_or_else(|| {
            TxAttemptError::Terminal(match purpose {
                // Begin follows successful input/Work admission. Losing that exact
                // authority during cold preparation is not an invalid initial input.
                ClaimPurpose::ResumeBegin => SessionAdmissionFailure::Control(
                    awaken_session_execution_contract::SessionRealizationControlFailure::StaleOwnership,
                ),
                ClaimPurpose::Recovery => RunError::conflict("run claim is stale").into(),
                _ => RunError::bad_request("Session claim is stale").into(),
            })
        })?;
        if purpose.needs_live()
            && !awaken_time::Expiry::from_epoch_ms(observation.expires_ms)
                .is_live_at(self.clock.now())
        {
            return Err(TxAttemptError::Terminal(
                if matches!(purpose, ClaimPurpose::ResumeBegin) {
                    SessionAdmissionFailure::Control(
                        awaken_session_execution_contract::SessionRealizationControlFailure::StaleOwnership,
                    )
                } else {
                    RunError::bad_request("Session claim lease has expired").into()
                },
            ));
        }
        Ok(observation)
    }

    async fn root_fence(
        &self,
        connection: &mut PgConnection,
        session: &SessionId,
    ) -> Result<
        (
            awaken_session_types::SessionRevision,
            Option<(String, bool)>,
        ),
        SessionRepositoryError,
    > {
        match self.roots {
            ClaimConnectionUse::Borrowed => {
                awaken_session_store::postgres_session_fence_on(connection, session, false).await
            }
            ClaimConnectionUse::Independent => self.views.roots.get(session).await.map(|root| {
                (
                    root.revision,
                    awaken_session_application::session_work_environment(&root),
                )
            }),
        }
    }

    /// The cause re-observing a claim's Work receipt for one purpose. Only a
    /// recovery read of a cancelled row is terminal control; Resume realizes
    /// the Session and therefore always keeps realization renewal.
    fn work_observation_cause(
        purpose: ClaimPurpose,
        observation: &CommitEpochObservation,
    ) -> SessionWorkAcquisition {
        match purpose {
            ClaimPurpose::Recovery => SessionWorkAcquisition::for_claimed_dispatch_recheck(
                observation.cancellation_requested,
            ),
            ClaimPurpose::Resume
            | ClaimPurpose::ResumeBegin
            | ClaimPurpose::Model
            | ClaimPurpose::Activity(_) => SessionWorkAcquisition::RealizationRenewal,
        }
    }

    async fn work(
        &self,
        connection: &mut PgConnection,
        dispatch: &RunDispatch,
        asserted: &SessionWorkAuthorityReceipt,
        owner: &str,
        acquisition: SessionWorkAcquisition,
    ) -> Result<(), RunError> {
        match self
            .work_in_tx(connection, dispatch, asserted, owner, acquisition)
            .await
        {
            Ok(()) => Ok(()),
            Err(TxAttemptError::SerializationConflict(detail)) => Err(unavailable(detail)),
            Err(TxAttemptError::Terminal(error)) => Err(error),
        }
    }

    async fn work_in_tx(
        &self,
        connection: &mut PgConnection,
        dispatch: &RunDispatch,
        asserted: &SessionWorkAuthorityReceipt,
        owner: &str,
        acquisition: SessionWorkAcquisition,
    ) -> Result<(), TxAttemptError<RunError>> {
        let session = SessionId::from(dispatch.session_thread_id().0.clone());
        if asserted.session_id() != session || asserted.worker_owner() != owner {
            return Err(TxAttemptError::Terminal(RunError::bad_request(
                "Session Work authority identity does not match the claim",
            )));
        }
        let environment = match self.root_fence(connection, &session).await {
            Ok((_, environment)) => environment,
            Err(SessionRepositoryError::NotFound) => None,
            Err(error) => return Err(TxAttemptError::Terminal(unavailable(error))),
        };
        let observed = if let Some((environment, terminal)) = environment {
            let Some(lease) = asserted.lease_for_renewal() else {
                // A NotRequired receipt on a self-hosted root is valid only as
                // terminal control of a terminal root whose Work row is
                // retired, decided by the same contract rule as the Session
                // application. Every other cause is refused before Work is
                // touched; terminal control only reads the row.
                let acquisition = acquisition.for_session(terminal);
                if !asserted.matches_observation(&SessionWorkOwnership::NotRequired)
                    || !awaken_session_application_contract::terminal_control_needs_work_row(
                        acquisition,
                        terminal,
                        false,
                    )
                {
                    return Err(TxAttemptError::Terminal(RunError::bad_request(
                        "Session Work authority is stale",
                    )));
                }
                let work = match self.work {
                    ClaimConnectionUse::Borrowed => {
                        awaken_work_store::observe_postgres_session_work_on(
                            connection,
                            &environment,
                            &session,
                        )
                        .await
                        .map_err(|error| TxAttemptError::Terminal(unavailable(error)))?
                    }
                    ClaimConnectionUse::Independent => self
                        .views
                        .leases
                        .observe_session_work(&environment, &session)
                        .await
                        .map_err(|error| TxAttemptError::Terminal(unavailable(error)))?,
                };
                if awaken_session_application_contract::terminal_control_waives_session_work(
                    acquisition,
                    terminal,
                    false,
                    work,
                ) {
                    return Ok(());
                }
                return Err(TxAttemptError::Terminal(RunError::bad_request(
                    "Session Work authority is stale",
                )));
            };
            if lease.environment_id() != environment {
                return Err(TxAttemptError::Terminal(RunError::bad_request(
                    "Session Work authority is stale",
                )));
            }
            let transfer = match self.work {
                ClaimConnectionUse::Borrowed => {
                    awaken_work_store::renew_exact_postgres_session_work_checked(
                        connection,
                        self.clock.as_ref(),
                        &lease,
                    )
                    .await
                    .map_err(|error| match error {
                        awaken_work_store::PostgresSessionWorkError::SerializationConflict(
                            detail,
                        ) => TxAttemptError::SerializationConflict(detail),
                        awaken_work_store::PostgresSessionWorkError::Work(error) => {
                            TxAttemptError::Terminal(unavailable(error))
                        }
                    })?
                }
                ClaimConnectionUse::Independent => self
                    .views
                    .leases
                    .renew_exact_session(&lease)
                    .await
                    .map_err(TxAttemptError::Terminal)?,
            };
            transfer
                .map(SessionWorkGrant::from_transfer)
                .map(SessionWorkOwnership::Leased)
                .unwrap_or(SessionWorkOwnership::Unowned)
        } else {
            SessionWorkOwnership::NotRequired
        };
        if !asserted.matches_observation(&observed) {
            return Err(TxAttemptError::Terminal(RunError::bad_request(
                "Session Work authority is stale",
            )));
        }
        Ok(())
    }

    async fn recovery_on(
        &self,
        connection: &mut PgConnection,
        dispatch: &RunDispatch,
        cached: Option<ThreadPrefixRef>,
    ) -> Result<LoadedRunRecovery, RunError> {
        if self.recovery_borrowed {
            awaken_store_postgres::load_postgres_recovery_on(
                connection,
                dispatch.thread_id(),
                dispatch.run_id(),
                cached,
            )
            .await
            .map_err(internal)
        } else {
            self.runtime
                .open_commit(&dispatch.session_thread_id().0)
                .await
                .map_err(internal)?
                .load_recovery(
                    dispatch.session_thread_id(),
                    dispatch.thread_id(),
                    dispatch.run_id(),
                    cached,
                )
                .await
                .map_err(internal)
        }
    }

    async fn validate_activity(
        &self,
        gate: &RootGate,
        session: &SessionId,
        agent: &str,
        run: &RunId,
        mode: awaken_session_execution_contract::SessionRunActivityAdmissionMode,
    ) -> Result<(), RunError> {
        retry_serialization_conflict(unavailable, || async {
            let mut transaction = self
                .transaction(gate.purpose)
                .await
                .map_err(TxAttemptError::Terminal)?;
            let current = self
                .observe_in_tx(&mut transaction, &gate.claim, gate.purpose)
                .await
                .map_err(|error| error.map_terminal(RunError::from))?;
            if !current.request.same_original_dispatch(&gate.original) {
                return Err(TxAttemptError::Terminal(RunError::bad_request(
                    "prepared reservation changed during preparation",
                )));
            }
            awaken_dispatch_http::require_worker_run_activity(
                &current,
                &gate.claim,
                session,
                agent,
                run,
                mode,
                awaken_time::WallClockExt::now_ms(self.clock.as_ref()),
            )
            .map_err(TxAttemptError::Terminal)?;
            transaction
                .rollback()
                .await
                .map_err(|error| TxAttemptError::Terminal(internal(error)))
        })
        .await
    }

    async fn freeze_committed_read(&self, gate: &mut RootGate) -> Result<(), RunError> {
        let observation = retry_serialization_conflict(unavailable, || async {
            let mut transaction = self
                .transaction(gate.purpose)
                .await
                .map_err(TxAttemptError::Terminal)?;
            gate.check_in_tx(&mut transaction)
                .await
                .map_err(|error| error.map_terminal(RunError::from))?;
            let committed = match self
                .recovery_on(&mut transaction, &gate.original, None)
                .await
                .map_err(TxAttemptError::Terminal)?
            {
                LoadedRunRecovery::Full {
                    prefix: Some(prefix),
                    ..
                } => CommittedReadObservation {
                    thread: gate.original.thread_id().clone(),
                    run: gate.original.run_id().clone(),
                    prefix,
                },
                _ => {
                    return Err(TxAttemptError::Terminal(RunError::internal(
                        "committed admission read did not issue its original prefix",
                    )));
                }
            };
            transaction
                .rollback()
                .await
                .map_err(|error| TxAttemptError::Terminal(internal(error)))?;
            Ok(committed)
        })
        .await?;
        gate.committed = Some(observation);
        Ok(())
    }

    async fn freeze_prepared_activity(&self, gate: &mut RootGate) -> Result<u64, RunError> {
        let (observation, cursor) = retry_serialization_conflict(unavailable, || async {
            let mut transaction = self
                .transaction(gate.purpose)
                .await
                .map_err(TxAttemptError::Terminal)?;
            gate.check_in_tx(&mut transaction)
                .await
                .map_err(|error| error.map_terminal(RunError::from))?;
            let (committed, cursor) = match self
                .recovery_on(&mut transaction, &gate.original, None)
                .await
                .map_err(TxAttemptError::Terminal)?
            {
                LoadedRunRecovery::Full {
                    prefix: Some(prefix),
                    snapshot,
                } => {
                    let cursor = awaken_dispatch_contract::prepared_session_run_admission_cursor(
                        &gate.original,
                        &snapshot,
                    )
                    .map_err(|error| TxAttemptError::Terminal(RunError::internal(error)))?;
                    (
                        CommittedReadObservation {
                            thread: gate.original.thread_id().clone(),
                            run: gate.original.run_id().clone(),
                            prefix,
                        },
                        cursor,
                    )
                }
                _ => {
                    return Err(TxAttemptError::Terminal(RunError::internal(
                        "prepared admission read did not issue its original prefix",
                    )));
                }
            };
            transaction
                .rollback()
                .await
                .map_err(|error| TxAttemptError::Terminal(internal(error)))?;
            Ok((committed, cursor))
        })
        .await?;
        gate.committed = Some(observation);
        Ok(cursor)
    }

    async fn context(
        &self,
        claim: &RunClaim,
        purpose: ClaimPurpose,
        work: WorkAdmission,
    ) -> Result<RootGate, RunError> {
        let original = retry_serialization_conflict(unavailable, || async {
            let mut transaction = self
                .transaction(purpose)
                .await
                .map_err(TxAttemptError::Terminal)?;
            let observation = self
                .observe_in_tx(&mut transaction, claim, purpose)
                .await
                .map_err(|error| error.map_terminal(RunError::from))?;
            if let WorkAdmission::Asserted(receipt) = &work {
                self.work_in_tx(
                    &mut transaction,
                    &observation.request,
                    receipt,
                    &claim.owner,
                    Self::work_observation_cause(purpose, &observation),
                )
                .await?;
            }
            let original = observation.request;
            transaction
                .commit()
                .await
                .map_err(|error| commit_tx_error(error, unavailable))?;
            Ok(original)
        })
        .await?;
        Ok(RootGate {
            selected: Arc::new(self.clone()),
            claim: claim.clone(),
            original,
            purpose,
            work,
            committed: None,
        })
    }
}

#[cfg(test)]
mod serialization_retry_tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[tokio::test]
    async fn repeatable_read_retry_bounds_serialization_conflicts_and_never_retries_fences() {
        // Cause/effect table: C1 transient SQLSTATE 40001 on first 2 attempts
        // then Ok; C2 persistent 40001 across all attempts; C3 stale-claim
        // Terminal error on attempt 1. E1 C1 succeeds in 3 attempts; E2 C2
        // stops at PG_SERIALIZATION_RETRY_ATTEMPTS and returns Unavailable;
        // E3 C3 stops at 1 attempt and preserves BadRequest without retrying.
        let transient_calls = AtomicUsize::new(0);
        let value = retry_serialization_conflict(unavailable, || async {
            if transient_calls.fetch_add(1, Ordering::SeqCst) < 2 {
                Err(TxAttemptError::SerializationConflict(
                    "could not serialize access due to concurrent update".into(),
                ))
            } else {
                Ok("guarded")
            }
        })
        .await
        .expect("E1 transient 40001 retries cleanly");
        assert_eq!(value, "guarded");
        assert_eq!(transient_calls.load(Ordering::SeqCst), 3);

        let exhausted_calls = AtomicUsize::new(0);
        let exhausted = retry_serialization_conflict(unavailable, || async {
            exhausted_calls.fetch_add(1, Ordering::SeqCst);
            Err::<(), _>(TxAttemptError::SerializationConflict("40001".into()))
        })
        .await
        .unwrap_err();
        assert_eq!(
            exhausted.kind,
            awaken_runtime_contract::runs::RunErrorKind::Unavailable
        );
        assert_eq!(
            exhausted_calls.load(Ordering::SeqCst),
            PG_SERIALIZATION_RETRY_ATTEMPTS
        );

        let fenced_calls = AtomicUsize::new(0);
        let fenced = retry_serialization_conflict(unavailable, || async {
            fenced_calls.fetch_add(1, Ordering::SeqCst);
            Err::<(), _>(TxAttemptError::Terminal(RunError::bad_request(
                "Session claim is stale",
            )))
        })
        .await
        .unwrap_err();
        assert_eq!(
            fenced.kind,
            awaken_runtime_contract::runs::RunErrorKind::BadRequest
        );
        assert_eq!(fenced_calls.load(Ordering::SeqCst), 1);
    }
}
