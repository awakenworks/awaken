// @formal surface requirement=assembly.binary_roles.role_assembly
// @formal reason: The final claim/Work/Root check composes existing kernels on the selected connection.
//! Final Root CAS and exact observation boundary; no cold application I/O owns D.
use super::{
    ClaimConnectionUse, ClaimPurpose, LoadedRunRecovery, RootGate, SessionId, TxAttemptError,
    WorkAdmission, commit_tx_error, mutation, retry_serialization_conflict, unavailable,
};
use awaken_runtime_contract::runs::RunError;
use awaken_session_application::{SessionMutationError, SessionRootCommit};
use awaken_session_contract::{SessionMutation, SessionMutationResult, SessionRepositoryError};
use awaken_session_types::SessionRevision;
use sqlx::PgConnection;

impl RootGate {
    pub(super) async fn check_in_tx(
        &self,
        connection: &mut PgConnection,
    ) -> Result<(), TxAttemptError<SessionMutationError>> {
        let observation = self
            .selected
            .observe_in_tx(connection, &self.claim, self.purpose)
            .await
            .map_err(|error| error.map_terminal(SessionMutationError::Admission))?;
        if !observation.request.same_original_dispatch(&self.original) {
            return Err(TxAttemptError::Terminal(SessionMutationError::admission(
                RunError::bad_request("guarded dispatch changed during Session preparation"),
            )));
        }
        if matches!(self.purpose, ClaimPurpose::ResumeBegin) {
            let WorkAdmission::Asserted(receipt) = &self.work else {
                return Err(TxAttemptError::Terminal(SessionMutationError::Internal(
                    "Resume Begin requires its original Work authority".into(),
                )));
            };
            awaken_dispatch_http::require_worker_claimed_preparation(
                &observation,
                &self.claim,
                receipt,
                awaken_time::WallClockExt::now_ms(self.selected.clock.as_ref()),
            )
            .map_err(|error| TxAttemptError::Terminal(SessionMutationError::from(error)))?;
        }
        if let ClaimPurpose::Activity(mode) = self.purpose {
            awaken_dispatch_http::require_worker_run_activity(
                &observation,
                &self.claim,
                &SessionId::from(self.original.session_thread_id().0.clone()),
                &self.original.activation.snapshot.root_agent_id.0,
                &self.claim.run_id,
                mode,
                awaken_time::WallClockExt::now_ms(self.selected.clock.as_ref()),
            )
            .map_err(|error| TxAttemptError::Terminal(SessionMutationError::admission(error)))?;
            if !observation.physical_slot.permits_settlement() {
                return Err(TxAttemptError::Terminal(SessionMutationError::admission(
                    RunError::internal(
                        "prepared reservation requires a live claim and empty physical slot",
                    ),
                )));
            }
        }
        if let WorkAdmission::Asserted(receipt) = &self.work {
            self.selected
                .work_in_tx(
                    connection,
                    &observation.request,
                    receipt,
                    &self.claim.owner,
                    super::PostgresWorkerClaims::work_observation_cause(self.purpose, &observation),
                )
                .await
                .map_err(|error| error.map_terminal(SessionMutationError::admission))?;
        }
        if let Some(frozen) = &self.committed {
            if &frozen.thread != self.original.thread_id() || &frozen.run != self.original.run_id()
            {
                return Err(TxAttemptError::Terminal(SessionMutationError::admission(
                    RunError::internal("committed read fence differs from its claimed scope"),
                )));
            }
            let observed = self
                .selected
                .recovery_on(connection, &self.original, Some(frozen.prefix))
                .await
                .map_err(|error| {
                    TxAttemptError::Terminal(SessionMutationError::admission(error))
                })?;
            if !matches!(observed, LoadedRunRecovery::Reuse { .. }) {
                return Err(TxAttemptError::Terminal(SessionMutationError::admission(
                    RunError::conflict("committed Thread changed during Session admission"),
                )));
            }
        }
        Ok(())
    }
}

#[async_trait::async_trait]
impl SessionRootCommit for RootGate {
    async fn validate_claim(&self) -> Result<(), SessionMutationError> {
        #[cfg(test)]
        if matches!(self.purpose, ClaimPurpose::Activity(_))
            && let Some(cut) = &self.selected.cut
        {
            cut.pause(super::test_cut::FinalAdmissionCutKind::AbsentActivityReceipt)
                .await;
        }
        retry_serialization_conflict(SessionMutationError::NotApplied, || async {
            let mut transaction = self
                .selected
                .transaction(self.purpose)
                .await
                .map_err(|error| TxAttemptError::Terminal(SessionMutationError::admission(error)))?;
            self.check_in_tx(&mut transaction).await?;
            if matches!(self.purpose, ClaimPurpose::Activity(_)) {
                let session = SessionId::from(self.original.session_thread_id().0.clone());
                // H9: a cold negative receipt observation is not final rejection.
                // Serialize this exact re-read with the original Root commit lock.
                match self.selected.roots {
                    ClaimConnectionUse::Borrowed => {
                        awaken_session_store::postgres_session_fence_on(
                            &mut transaction,
                            &session,
                            true,
                        )
                        .await
                        .map_err(|error| match error {
                            SessionRepositoryError::NotApplied(detail) => {
                                TxAttemptError::SerializationConflict(detail)
                            }
                            other => TxAttemptError::Terminal(mutation(other)),
                        })?;
                    }
                    ClaimConnectionUse::Independent => {
                        self.selected
                            .views
                            .roots
                            .get(&session)
                            .await
                            .map_err(|error| TxAttemptError::Terminal(mutation(error)))?;
                    }
                }
                let operation =
                    awaken_session_execution_contract::session_run_activity_operation_id(
                        &session,
                        &self.claim.run_id,
                    );
                let accepted =
                    awaken_session_application::SessionActivities::activity_operation_record(
                        session.as_str(),
                        &operation,
                    );
                let rejected =
                    awaken_session_application::SessionActivities::budget_rejection_record(
                        session.as_str(),
                        &operation,
                    );
                for (record, accepted) in [(accepted, true), (rejected, false)] {
                    let receipt = match self.selected.roots {
                        ClaimConnectionUse::Borrowed => {
                            awaken_session_store::PostgresManagedSessionRepository::idempotency_receipt_on(
                                &mut transaction,
                                &session,
                                &record.key,
                            )
                            .await
                        }
                        ClaimConnectionUse::Independent => {
                            self.selected
                                .application
                                .session_repository_handle()
                                .idempotency_receipt(&session, &record.key)
                                .await
                        }
                    }
                    .map_err(|error| TxAttemptError::Terminal(mutation(error)))?;
                    if let Some(receipt) = receipt {
                        if receipt.payload_hash != record.payload_hash {
                            return Err(TxAttemptError::Terminal(
                                SessionMutationError::IdempotencyMismatch,
                            ));
                        }
                        if accepted {
                            transaction.rollback().await.map_err(|error| {
                                TxAttemptError::Terminal(SessionMutationError::admission(
                                    unavailable(error),
                                ))
                            })?;
                            // The admission owner re-reads the SAME receipt once;
                            // this is not a stale-claim error or a new retry loop.
                            let result = Err(SessionMutationError::Conflict);
                            #[cfg(test)]
                            if let Some(cut) = &self.selected.cut {
                                cut.observe_claim_result(&result);
                            }
                            return result.map_err(TxAttemptError::Terminal);
                        }
                    }
                }
            }
            transaction.commit().await.map_err(|error| {
                commit_tx_error(error, |err| {
                    SessionMutationError::admission(unavailable(err))
                })
            })
        })
        .await
    }

    async fn validate(
        &self,
        session: &SessionId,
        revision: SessionRevision,
    ) -> Result<bool, SessionMutationError> {
        #[cfg(test)]
        if matches!(self.purpose, ClaimPurpose::ResumeBegin)
            && let Some(cut) = &self.selected.cut
        {
            cut.pause(super::test_cut::FinalAdmissionCutKind::PreparedResumeReadValidation)
                .await;
        }
        retry_serialization_conflict(
            |detail| SessionMutationError::admission(unavailable(detail)),
            || async {
                let mut transaction =
                    self.selected
                        .transaction(self.purpose)
                        .await
                        .map_err(|error| {
                            TxAttemptError::Terminal(SessionMutationError::admission(error))
                        })?;
                self.check_in_tx(&mut transaction).await?;
                let (current, _) = self
                    .selected
                    .root_fence(&mut transaction, session)
                    .await
                    .map_err(|error| TxAttemptError::Terminal(mutation(error)))?;
                let matches = current == revision;
                if matches {
                    transaction.commit().await.map_err(|error| {
                        commit_tx_error(error, |err| {
                            SessionMutationError::admission(unavailable(err))
                        })
                    })?;
                } else {
                    transaction.rollback().await.map_err(|error| {
                        TxAttemptError::Terminal(SessionMutationError::admission(unavailable(
                            error,
                        )))
                    })?;
                }
                Ok(matches)
            },
        )
        .await
    }

    async fn commit(
        &self,
        owner: &str,
        mutation: SessionMutation,
    ) -> Result<SessionMutationResult, SessionMutationError> {
        self.write_root(owner, mutation, None).await
    }

    async fn commit_observed(
        &self,
        owner: &str,
        mutation: SessionMutation,
        predecessor: awaken_session_contract::SessionPredecessor,
    ) -> Result<awaken_session_contract::SessionObservedCommit, SessionMutationError> {
        self.write_root(owner, mutation, Some(predecessor))
            .await
            .map(awaken_session_contract::SessionObservedCommit::Committed)
    }
}

impl RootGate {
    async fn write_root(
        &self,
        owner: &str,
        mutation: SessionMutation,
        predecessor: Option<awaken_session_contract::SessionPredecessor>,
    ) -> Result<SessionMutationResult, SessionMutationError> {
        if mutation.payload.session_id().as_str() != self.original.session_thread_id().0 {
            return Err(SessionMutationError::admission(RunError::bad_request(
                "Session mutation differs from its claimed physical Session",
            )));
        }
        #[cfg(test)]
        if matches!(self.purpose, ClaimPurpose::ResumeBegin)
            && let Some(cut) = &self.selected.cut
        {
            cut.pause(super::test_cut::FinalAdmissionCutKind::PreparedResumeRootCommit)
                .await;
        }
        let mut transaction = {
            let mut opened = None;
            for attempt in 0..super::PG_SERIALIZATION_RETRY_ATTEMPTS {
                let mut tx = self
                    .selected
                    .transaction(self.purpose)
                    .await
                    .map_err(SessionMutationError::admission)?;
                // Retry SQLSTATE 40001 on the claim/Work fence before touching
                // the Session mutation so lease-heartbeat updates never abort
                // the caller's already-prepared Root CAS.
                match self.check_in_tx(&mut tx).await {
                    Ok(()) => {
                        opened = Some(tx);
                        break;
                    }
                    Err(TxAttemptError::SerializationConflict(detail)) => {
                        drop(tx);
                        if attempt + 1 < super::PG_SERIALIZATION_RETRY_ATTEMPTS {
                            // awaken-allow(wait): bounded backoff after PostgreSQL
                            // SQLSTATE 40001 aborts an uncommitted REPEATABLE READ
                            // claim/Work lock before retrying in a fresh snapshot.
                            tokio::time::sleep(std::time::Duration::from_millis(5 << attempt))
                                .await;
                            continue;
                        }
                        return Err(SessionMutationError::NotApplied(detail));
                    }
                    Err(TxAttemptError::Terminal(error)) => return Err(error),
                }
            }
            opened.expect("PG_SERIALIZATION_RETRY_ATTEMPTS is non-zero")
        };
        let staged = match self.selected.roots {
            ClaimConnectionUse::Borrowed => {
                awaken_session_store::PostgresManagedSessionRepository::commit_on(
                    &mut transaction,
                    owner,
                    awaken_session_store::PostgresObservedSessionMutation::new(
                        mutation,
                        predecessor,
                    ),
                )
                .await
            }
            ClaimConnectionUse::Independent => {
                use awaken_session_contract::SessionObservedCommit;
                let repository = self.selected.application.session_repository_handle();
                match predecessor {
                    Some(predecessor) => match repository
                        .commit_observed(owner, mutation, predecessor)
                        .await
                    {
                        Ok(SessionObservedCommit::Committed(result)) => Ok(result),
                        Ok(SessionObservedCommit::Unhandled(mutation)) => {
                            repository.commit(owner, *mutation).await
                        }
                        Err(error) => Err(error),
                    },
                    None => repository.commit(owner, mutation).await,
                }
            }
        };
        match staged {
            Ok(
                result @ (SessionMutationResult::Applied { .. }
                | SessionMutationResult::AcknowledgedNoOp { .. }),
            ) => {
                // Only this owner has invoked final COMMIT; transport failure
                // here is unknown, never a fabricated NotApplied certificate.
                transaction
                    .commit()
                    .await
                    .map_err(|error| SessionMutationError::admission(unavailable(error)))?;
                Ok(result)
            }
            Ok(result) => {
                transaction
                    .rollback()
                    .await
                    .map_err(|error| SessionMutationError::admission(unavailable(error)))?;
                Ok(result)
            }
            Err(error) => {
                transaction
                    .rollback()
                    .await
                    .map_err(|rollback| SessionMutationError::admission(unavailable(rollback)))?;
                // Inside a borrowed REPEATABLE READ transaction, commit_on emits
                // SessionRepositoryError::NotApplied exclusively when PostgreSQL
                // aborts `managed_session FOR UPDATE` with SQLSTATE 40001/40P01
                // because another transaction updated that row. Translate it to
                // Conflict here so outer ROOT_CAS_ATTEMPTS loops reload Root and
                // retry, while non-RootGate pre-commit outages keep Q1 NotApplied.
                if matches!(self.selected.roots, ClaimConnectionUse::Borrowed)
                    && !matches!(
                        self.purpose,
                        ClaimPurpose::Resume | ClaimPurpose::ResumeBegin
                    )
                    && matches!(error, SessionRepositoryError::NotApplied(_))
                {
                    return Err(SessionMutationError::Conflict);
                }
                Err(error.into())
            }
        }
    }
}
