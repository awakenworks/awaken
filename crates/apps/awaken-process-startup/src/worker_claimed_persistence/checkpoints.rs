// @formal surface requirement=worker.remote_execution.remote_protocol
// @formal reason: The already-selected server port uses the existing claim and checkpoint/recovery kernels.
//! Existing claimed checkpoint/recovery verbs on one coherent transaction.
use super::{
    ClaimConnectionUse, ClaimPurpose, LoadedRunRecovery, PostgresWorkerClaims, RunClaim,
    SessionWorkAuthorityReceipt, ThreadPrefixRef, TxAttemptError, commit_tx_error, internal,
    retry_serialization_conflict, unavailable,
};
use awaken_agent_contract::observation::Observed;
use awaken_agent_contract::stream::checkpoint::StreamCheckpoint;
use awaken_dispatch::SettleOutcome;
use awaken_dispatch_contract::ClaimedCheckpointTransport;
use awaken_runtime_contract::runs::RunError;

fn map_claim_lock_error(
    error: awaken_dispatch_store::PostgresClaimLockError,
) -> TxAttemptError<RunError> {
    match error {
        awaken_dispatch_store::PostgresClaimLockError::SerializationConflict(detail) => {
            TxAttemptError::RetryableConflict(detail)
        }
        awaken_dispatch_store::PostgresClaimLockError::Dispatch(error) => {
            TxAttemptError::Terminal(internal(error))
        }
    }
}

fn map_checkpoint_write_error(
    error: awaken_dispatch_store::PostgresCheckpointWriteError,
) -> TxAttemptError<RunError> {
    match error {
        awaken_dispatch_store::PostgresCheckpointWriteError::SerializationConflict(detail) => {
            TxAttemptError::RetryableConflict(detail)
        }
        awaken_dispatch_store::PostgresCheckpointWriteError::Checkpoint(error) => {
            TxAttemptError::Terminal(internal(error))
        }
    }
}

#[async_trait::async_trait]
impl ClaimedCheckpointTransport<RunError> for PostgresWorkerClaims {
    async fn load_stream_checkpoint(
        &self,
        claim: &RunClaim,
    ) -> Result<Option<StreamCheckpoint>, RunError> {
        retry_serialization_conflict(unavailable, || async {
            let mut transaction = self
                .transaction(ClaimPurpose::Recovery)
                .await
                .map_err(TxAttemptError::Terminal)?;
            if awaken_dispatch_store::lock_live_running_claim_checked(&mut transaction, claim)
                .await
                .map_err(map_claim_lock_error)?
                .is_none()
            {
                transaction
                    .rollback()
                    .await
                    .map_err(|error| TxAttemptError::Terminal(internal(error)))?;
                return Err(TxAttemptError::Terminal(RunError::conflict_classified(
                    awaken_dispatch_contract::COMMIT_FENCED,
                    "checkpoint claim is no longer current",
                )));
            }
            let observed = awaken_dispatch_store::PostgresStreamCheckpointStore::get_on(
                &mut transaction,
                &claim.run_id.0,
            )
            .await;
            transaction
                .rollback()
                .await
                .map_err(|error| TxAttemptError::Terminal(internal(error)))?;
            match observed {
                Observed::Present(checkpoint) => Ok(Some(checkpoint)),
                Observed::Absent => Ok(None),
                Observed::Unknown(cause) => Err(TxAttemptError::Terminal(internal(cause))),
            }
        })
        .await
    }

    async fn put_stream_checkpoint(
        &self,
        claim: &RunClaim,
        checkpoint: StreamCheckpoint,
    ) -> Result<SettleOutcome, RunError> {
        if checkpoint.run_id != claim.run_id.0 {
            return Err(RunError::bad_request(
                "checkpoint run id does not match claim",
            ));
        }
        retry_serialization_conflict(unavailable, || {
            let checkpoint = checkpoint.clone();
            async move {
                let mut transaction = self
                    .transaction(ClaimPurpose::Recovery)
                    .await
                    .map_err(TxAttemptError::Terminal)?;
                if awaken_dispatch_store::lock_live_running_claim_checked(&mut transaction, claim)
                    .await
                    .map_err(map_claim_lock_error)?
                    .is_none()
                {
                    transaction
                        .rollback()
                        .await
                        .map_err(|error| TxAttemptError::Terminal(internal(error)))?;
                    return Ok(SettleOutcome::Fenced);
                }
                awaken_dispatch_store::PostgresStreamCheckpointStore::put_checked_on(
                    &mut transaction,
                    checkpoint,
                )
                .await
                .map_err(map_checkpoint_write_error)?;
                transaction
                    .commit()
                    .await
                    .map_err(|error| commit_tx_error(error, internal))?;
                Ok(SettleOutcome::Applied)
            }
        })
        .await
    }

    async fn delete_stream_checkpoint(&self, claim: &RunClaim) -> Result<SettleOutcome, RunError> {
        retry_serialization_conflict(unavailable, || async {
            let mut transaction = self
                .transaction(ClaimPurpose::Recovery)
                .await
                .map_err(TxAttemptError::Terminal)?;
            if awaken_dispatch_store::lock_live_running_claim_checked(&mut transaction, claim)
                .await
                .map_err(map_claim_lock_error)?
                .is_none()
            {
                transaction
                    .rollback()
                    .await
                    .map_err(|error| TxAttemptError::Terminal(internal(error)))?;
                return Ok(SettleOutcome::Fenced);
            }
            awaken_dispatch_store::PostgresStreamCheckpointStore::delete_checked_on(
                &mut transaction,
                &claim.run_id.0,
            )
            .await
            .map_err(map_checkpoint_write_error)?;
            transaction
                .commit()
                .await
                .map_err(|error| commit_tx_error(error, internal))?;
            Ok(SettleOutcome::Applied)
        })
        .await
    }

    async fn load_recovery(
        &self,
        claim: &RunClaim,
        work: Option<&SessionWorkAuthorityReceipt>,
        cached: Option<ThreadPrefixRef>,
    ) -> Result<LoadedRunRecovery, RunError> {
        retry_serialization_conflict(unavailable, || async {
            let mut transaction = self
                .transaction(ClaimPurpose::Recovery)
                .await
                .map_err(TxAttemptError::Terminal)?;
            let current = self
                .observe_in_tx(&mut transaction, claim, ClaimPurpose::Recovery)
                .await
                .map_err(|error| error.map_terminal(RunError::from))?;
            match (current.request.requires_session_work_authority(), work) {
                (false, None) => {}
                (false, Some(_)) => {
                    return Err(TxAttemptError::Terminal(RunError::bad_request(
                        "ordinary recovery cannot present Session Work authority",
                    )));
                }
                (true, None) => {
                    return Err(TxAttemptError::Terminal(RunError::bad_request(
                        "recovery requires exact Session Work authority",
                    )));
                }
                (true, Some(receipt)) => {
                    self.work_in_tx(
                        &mut transaction,
                        &current.request,
                        receipt,
                        &claim.owner,
                        Self::work_observation_cause(ClaimPurpose::Recovery, &current),
                    )
                    .await?;
                }
            }
            let recovery = self
                .recovery_on(&mut transaction, &current.request, cached)
                .await
                .map_err(TxAttemptError::Terminal)?;
            transaction.commit().await.map_err(|error| {
                commit_tx_error(error, |err| {
                    if work.is_some() {
                        unavailable(err)
                    } else {
                        internal(err)
                    }
                })
            })?;
            Ok(recovery)
        })
        .await
    }

    async fn load_operator_input(
        &self,
        claim: &RunClaim,
        work: Option<&SessionWorkAuthorityReceipt>,
        verified_worker: Option<&awaken_worker_contract::WorkerIdentity>,
    ) -> Result<awaken_dispatch_contract::OperatorInputRecovery, RunError> {
        // This method is reached only after the HTTP owner's directory/lease
        // authentication. A local call without that exact identity cannot read
        // a selected physical execution, and must fail before SQL/Work effects.
        let worker = verified_worker.ok_or_else(|| {
            RunError::bad_request("operator read requires an authenticated Worker identity")
        })?;
        if worker.lease_owner() != claim.owner {
            return Err(RunError::bad_request(
                "operator read Worker does not own the claim",
            ));
        }
        let recovery = retry_serialization_conflict(unavailable, || async {
            let mut transaction = self
                .transaction(ClaimPurpose::Recovery)
                .await
                .map_err(TxAttemptError::Terminal)?;
            let current = self
                .observe_in_tx(&mut transaction, claim, ClaimPurpose::Recovery)
                .await
                .map_err(|error| error.map_terminal(RunError::from))?;
            if !awaken_time::Expiry::from_epoch_ms(current.expires_ms).is_live_at(self.clock.now())
            {
                return Err(TxAttemptError::Terminal(RunError::conflict(
                    "operator read claim expired",
                )));
            }
            if current.request.durable_operator_boundary()
                == awaken_agent_contract::agent::operator_input::DurableInput::Unsupported
            {
                return Err(TxAttemptError::Terminal(RunError::bad_request(
                    "frozen Run does not require a durable operator executor/reader",
                )));
            }
            let physical =
                awaken_dispatch_store::postgres_physical_attempt_on(&mut transaction, &claim.run_id)
                    .await
                    .map_err(|error| TxAttemptError::Terminal(RunError::from(error)))?;
            let physical = awaken_dispatch_contract::require_operator_input_attempt(
                physical,
                &current.request,
                claim,
            )
            .map_err(|error| TxAttemptError::Terminal(RunError::from(error)))?;
            if physical.binding.as_ref().map(|binding| binding.worker()) != Some(worker) {
                return Err(TxAttemptError::Terminal(RunError::conflict(
                    "operator read physical Worker binding differs from authenticated incarnation",
                )));
            }
            match (current.request.requires_session_work_authority(), work) {
                (false, None) => {}
                (false, Some(_)) => {
                    return Err(TxAttemptError::Terminal(RunError::bad_request(
                        "ordinary recovery cannot present Session Work authority",
                    )));
                }
                (true, None) => {
                    return Err(TxAttemptError::Terminal(RunError::bad_request(
                        "recovery requires exact Session Work authority",
                    )));
                }
                (true, Some(receipt)) => {
                    // An operator read feeds a realizing Run; it is never terminal
                    // control, so it keeps realization renewal.
                    self.work_in_tx(
                        &mut transaction,
                        &current.request,
                        receipt,
                        &claim.owner,
                        awaken_session_application_contract::SessionWorkAcquisition::RealizationRenewal,
                    )
                    .await?;
                }
            }
            let snapshot = match self
                .recovery_on(&mut transaction, &current.request, None)
                .await
                .map_err(TxAttemptError::Terminal)?
            {
                LoadedRunRecovery::Full { snapshot, .. } => *snapshot,
                LoadedRunRecovery::Reuse { .. } => {
                    return Err(TxAttemptError::Terminal(RunError::bad_request(
                        "operator selection requires a complete current snapshot",
                    )));
                }
            };
            let session = awaken_session_types::SessionId::from(
                current.request.session_thread_id().0.clone(),
            );
            // Operator admission needs the exact accepted Event batch facts.
            // Expand through the original owner on the already selected source.
            let root = match self.roots {
                ClaimConnectionUse::Borrowed => {
                    awaken_session_store::postgres_session_root_on(&mut transaction, &session).await
                }
                ClaimConnectionUse::Independent => self.views.roots.get(&session).await,
            }
            .map_err(|error| TxAttemptError::Terminal(unavailable(error)))?;
            if root.session_id != session {
                return Err(TxAttemptError::Terminal(RunError::conflict(
                    "operator Root partition differs from its claim",
                )));
            }
            let accepted = awaken_session_contract::accepted_session_operator_inputs(
                &root.session_id,
                current.request.run_id(),
                &root.event_batches,
            )
            .map_err(|error| TxAttemptError::Terminal(unavailable(error)))?
            .into_iter()
            .map(|source| source.into_input())
            .collect::<Vec<_>>();
            let mut observations = Vec::new();
            for input in &accepted {
                observations.push(
                    awaken_dispatch_store::postgres_operator_input_on(
                        &mut transaction,
                        &claim.run_id,
                        &input.operation_id,
                    )
                    .await
                    .map_err(|error| TxAttemptError::Terminal(RunError::from(error)))?,
                );
            }
            let recovery = awaken_dispatch_contract::OperatorInputRecovery::from_observations(
                &current.request,
                snapshot,
                accepted,
                observations,
            )
            .map_err(|error| TxAttemptError::Terminal(RunError::from(error)))?;
            if !awaken_time::Expiry::from_epoch_ms(current.expires_ms).is_live_at(self.clock.now())
            {
                return Err(TxAttemptError::Terminal(RunError::conflict(
                    "operator read expired before publication",
                )));
            }
            transaction
                .commit()
                .await
                .map_err(|error| commit_tx_error(error, unavailable))?;
            Ok(recovery)
        })
        .await?;
        #[cfg(test)]
        if let Some(cut) = &self.cut {
            cut.observe_operator_read();
        }
        Ok(recovery)
    }

    async fn load_recovery_snapshot(
        &self,
        claim: &RunClaim,
        work: Option<&SessionWorkAuthorityReceipt>,
    ) -> Result<awaken_agent_contract::thread::read::recovery::RunRecoverySnapshot, RunError> {
        match self.load_recovery(claim, work, None).await? {
            LoadedRunRecovery::Full { snapshot, .. } => Ok(*snapshot),
            LoadedRunRecovery::Reuse { .. } => Err(RunError::internal(
                "recovery attempted to reuse a prefix that was not supplied",
            )),
        }
    }
}
