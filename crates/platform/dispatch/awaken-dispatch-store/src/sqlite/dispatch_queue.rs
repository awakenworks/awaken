// @formal entrypoint credential_effect.boundary_preserves_exact_materialization_authority
// @formal entrypoint ingress.pending_input_exactly_once
// @formal entrypoint ingress.settle_fence
// @formal entrypoint remote_worker.pending_signal_is_consumed_by_commit
// @formal entrypoint remote_worker.single_live_claim_owner
// @formal entrypoint run_ingress.dispatch_transition_is_claim_fenced_exact_terminal_and_cancel_absorbing
// @formal entrypoint run_ingress.failed_attempt_release_spends_one_attempt_and_exhausts_through_retry_exhaustion
// @formal entrypoint run_ingress.relinquish_requires_exact_current_claim_and_preserves_retry_budget
// @formal entrypoint run_ingress.renewal_projects_cancel_only_to_exact_physical_attempt
// @formal entrypoint run_ingress.request_local_resolution_retry_honors_persisted_deadline
// @formal entrypoint session.agent_message_completed_target_allows_late_source_receipt_without_reexecution
// @formal entrypoint session.agent_message_exact_replay_reuses_one_dispatch_and_payload_conflict_stutters
// @formal entrypoint session_execution.one_physical_attempt_per_thread
// @formal entrypoint session_run.recovery_claim_is_admission_only
// @formal entrypoint session_run.reservation_ttl_uses_store_clock
// @formal entrypoint worker.durable_dispatch_contains_no_plaintext_secret
// @formal evidence ingress.epoch_reclaim
// @formal evidence ingress.single_owner
use awaken_time::WallClockExt;

type LocalClaimCandidateRow = (String, String, String, Option<i64>, i64, i64);

/// Select the next claimable local run in one ranked scan under the exclusive
/// `BEGIN IMMEDIATE` write lock: quiescent physical slots before occupied ones,
/// and within each tier: expired reservation, expired lease, awaiting run with
/// due input/cancel, then fresh pending run.
async fn select_next_local_claim(
    tx: &mut SqliteConnection,
    p: &str,
    now_ms: u64,
    capabilities: &awaken_credential_contract::CredentialRealizationCapabilities,
    reported: &crate::ReportedClaimGenerations,
) -> Result<Option<(String, ExactClaimMode)>, DispatchError> {
    // SQLite has no SKIP LOCKED; the IMMEDIATE transaction is the single-owner
    // guard. One ranked scan replaces the 2×4 sequential band queries while
    // preserving identical ordering across quiescent/occupied tiers and bands.
    let local_eligible = "(d.cancel_requested = 1 OR (\
        COALESCE(json_extract(d.request, '$.placement.location'), 'remote_preferred') \
            <> 'remote_required' AND \
        COALESCE(json_array_length(json_extract(\
            d.request, '$.placement.required_credentials')), 0) = 0))";
    let retry_due = "(d.retry_not_before IS NULL OR d.retry_not_before <= ?1)";
    // ADR-0022 single writer is an open-Run fence: an Awaiting Run keeps
    // ownership until its exact reply/cancel resumes that same row.
    let thread_available = thread_available_for_claim(p);
    let no_peer = no_running_peer(p);
    let pe_due_1 = due_delivery_sql("pe", "?1");
    let band_reservation = crate::dispatch::LocalClaimBand::ReservationRecovery as u8;
    let band_recovery = crate::dispatch::LocalClaimBand::ExpiredLeaseRecovery as u8;
    let band_wake = crate::dispatch::LocalClaimBand::AwaitingWake as u8;
    let band_fresh = crate::dispatch::LocalClaimBand::FreshPending as u8;
    let sql = format!(
        "SELECT d.run_id, d.request, d.status, d.lease_until, d.cancel_requested, d.lease_epoch \
         FROM {p}_dispatch d \
         WHERE {retry_due} AND ( \
             (d.status IN ('reserved', 'reservation_running') \
              AND d.lease_until IS NOT NULL AND d.lease_until <= ?1 AND {no_peer}) \
             OR (d.status = 'running' AND d.lease_until IS NOT NULL \
                 AND d.lease_until <= ?1 AND {local_eligible}) \
             OR (d.status = 'awaiting' AND (d.cancel_requested = 1 OR EXISTS ( \
                 SELECT 1 FROM {p}_pending pe WHERE pe.run_id = d.run_id \
                 AND {pe_due_1})) AND {thread_available} AND {local_eligible}) \
             OR (d.status = 'pending' AND {thread_available} AND {local_eligible}) \
         ) \
         ORDER BY \
             CASE WHEN d.active_attempt_owner IS NULL AND d.active_attempt_epoch IS NULL THEN 0 ELSE 1 END, \
             CASE \
                 WHEN d.status IN ('reserved', 'reservation_running') THEN {band_reservation} \
                 WHEN d.status = 'running' THEN {band_recovery} \
                 WHEN d.status = 'awaiting' THEN {band_wake} \
                 ELSE {band_fresh} \
             END, \
             CASE \
                 WHEN d.status IN ('reserved', 'reservation_running') THEN 0 \
                 WHEN d.cancel_requested = 1 THEN 0 \
                 ELSE 1 \
             END, \
             CASE WHEN d.status = 'pending' THEN d.priority ELSE 0 END DESC, \
             d.created_at"
    );
    // Every predicate above uses literal branches and the built-in runtime
    // namespace; time remains a SQL bind parameter.
    let mut rows = sqlx::query_as::<_, LocalClaimCandidateRow>(sqlx::AssertSqlSafe(sql))
        .bind(crate::clock::db_millis(now_ms))
        .fetch(&mut *tx);
    while let Some((
        run_id,
        request_json,
        status,
        lease_until,
        cancellation_requested,
        lease_epoch,
    )) = rows.try_next().await.map_err(store_error)?
    {
        let cancellation_requested = cancellation_requested != 0;
        let terminal_resolution = matches!(status.as_str(), "reserved" | "reservation_running");
        let request: RunDispatch = serde_json::from_str(&request_json).map_err(json_err)?;
        let operation = claim_credential_operation(terminal_resolution, cancellation_requested);
        if crate::sql_claim_generation_admits(reported, &run_id, lease_epoch)
            && request.worker_codec_admission(None).is_ok()
            && next_claim_epoch(lease_epoch).is_ok_and(|epoch| {
                can_admit_claim_credentials(&request, capabilities, epoch, now_ms, operation)
            })
        {
            let state = DispatchState::from_db(&status).ok_or_else(|| {
                DispatchError::Rejected(format!("unknown persisted dispatch state `{status}`"))
            })?;
            let deadline = lease_until
                .map(crate::clock::millis_from_db)
                .transpose()
                .map_err(|error| DispatchError::Rejected(error.to_string()))?;
            let mode = classify_exact_claim_mode(state, deadline, now_ms);
            return Ok(Some((run_id, mode)));
        }
    }
    Ok(None)
}

// SQLite realization of the one neutral DispatchQueue contract. Included by
// `sqlite.rs` so the public adapter and trait implementation paths do not move.

#[async_trait]
impl awaken_dispatch_contract::DispatchCommitAuthority for SqliteDispatchStore {
    async fn worker_owns_run(
        &self,
        identity: &crate::WorkerIdentity,
        run_id: &RunId,
    ) -> Result<Option<RunClaim>, DispatchError> {
        let now_ms = self.clock.now_ms();
        let run = run_id.0.clone();
        let owner = identity.lease_owner();
        let epoch = sqlx::query_scalar::<_, i64>(
            "SELECT lease_epoch FROM runtime_dispatch \
             WHERE run_id = ?1 AND status = 'running' \
             AND lease_owner = ?2 AND lease_until IS NOT NULL \
             AND lease_until > ?3 AND cancel_requested = 0",
        )
        .bind(&run)
        .bind(&owner)
        .bind(crate::clock::db_millis(now_ms))
        .fetch_optional(&self.pool)
        .await
        .map_err(store_error)?;
        epoch
            .map(|epoch| {
                Ok(RunClaim {
                    run_id: RunId(run),
                    owner,
                    epoch: crate::stored_claim_epoch(epoch)?,
                })
            })
            .transpose()
    }

    async fn observe_commit_epoch(
        &self,
        claim: &RunClaim,
    ) -> Result<Option<awaken_dispatch_contract::CommitEpochObservation>, DispatchError> {
        self.observe_claim_epoch_in_status(claim, "running").await
    }

    async fn lock_commit_epoch(
        &self,
        claim: &RunClaim,
    ) -> Result<Option<CommitEpochGuard>, DispatchError> {
        self.lock_claim_epoch_in_status(claim, "running").await
    }
}

#[async_trait]
impl awaken_dispatch_contract::DispatchClaims for SqliteDispatchStore {
    async fn resolve_claimed_session_run_reservation(
        &self,
        claim: &RunClaim,
        resolution: SessionRunReservationResolution,
    ) -> Result<SettleOutcome, DispatchError> {
        let resolution = validate_session_run_reservation_resolution(resolution)?;
        let store_now_ms = self.clock.now_ms();
        let claim = claim.clone();
        let (_authority, mut conn) = self.with_conn().await?;
        let claim_epoch = durable_i64("dispatch lease epoch", claim.epoch)?;
        let mut tx = immediate(&mut conn).await?;
        let current: Option<(String, i64)> = sqlx::query_as(
            "SELECT request, cancel_requested FROM runtime_dispatch WHERE run_id = ?1 \
             AND status = 'reservation_running' AND lease_owner = ?2 \
             AND lease_epoch = ?3",
        )
        .bind(&claim.run_id.0)
        .bind(&claim.owner)
        .bind(claim_epoch)
        .fetch_optional(&mut *tx)
        .await
        .map_err(store_error)?;
        let Some((request_json, cancellation_requested)) = current else {
            let _ = tx.rollback().await;
            return Ok(SettleOutcome::Fenced);
        };
        let mut request: RunDispatch = serde_json::from_str(&request_json).map_err(json_err)?;
        let transition = crate::persisted_dispatch_transition(
            "reservation_running",
            claim_epoch,
            cancellation_requested != 0,
        )?
        .resolve_reservation(
            claim.epoch,
            true,
            match resolution {
                SessionRunReservationResolution::Admitted { .. } => Some(true),
                SessionRunReservationResolution::Retry { .. } => Some(false),
                SessionRunReservationResolution::Rejected => None,
            },
        );
        let changed = match resolution {
            SessionRunReservationResolution::Admitted {
                session_activity_epoch,
            } => {
                request.session_activity_epoch = Some(session_activity_epoch);
                let awaken_dispatch_contract::GuardedTransition::Applied(next) = transition else {
                    unreachable!("the exact recovery claim is admitted by the kernel")
                };
                sqlx::query(
                    "UPDATE runtime_dispatch SET request = ?1, status = ?5, \
                     lease_owner = NULL, lease_until = NULL, worker_assignment = NULL, \
                     credential_bindings = NULL, credential_receipts = NULL \
                     WHERE run_id = ?2 AND status = 'reservation_running' \
                     AND lease_owner = ?3 AND lease_epoch = ?4",
                )
                .bind(json(&request)?)
                .bind(&claim.run_id.0)
                .bind(&claim.owner)
                .bind(claim_epoch)
                .bind(crate::dispatch_state_db(next.state))
                .execute(&mut *tx)
                .await
                .map_err(store_error)?
                .rows_affected()
            }
            SessionRunReservationResolution::Retry { reservation_ttl_ms } => {
                let awaken_dispatch_contract::GuardedTransition::Applied(next) = transition else {
                    unreachable!("the exact recovery claim is admitted by the kernel")
                };
                sqlx::query(
                    "UPDATE runtime_dispatch SET status = ?5, lease_owner = NULL, \
                     lease_until = ?1, worker_assignment = NULL, credential_bindings = NULL, \
                     credential_receipts = NULL, \
                     created_at = strftime('%Y-%m-%d %H:%M:%f', 'now') \
                     WHERE run_id = ?2 AND status = 'reservation_running' \
                     AND lease_owner = ?3 AND lease_epoch = ?4",
                )
                .bind(crate::clock::db_millis(crate::clock::deadline_millis(
                    store_now_ms,
                    reservation_ttl_ms,
                )))
                .bind(&claim.run_id.0)
                .bind(&claim.owner)
                .bind(claim_epoch)
                .bind(crate::dispatch_state_db(next.state))
                .execute(&mut *tx)
                .await
                .map_err(store_error)?
                .rows_affected()
            }
            SessionRunReservationResolution::Rejected => {
                assert!(matches!(
                    transition,
                    awaken_dispatch_contract::GuardedTransition::Removed
                ));
                let changed = sqlx::query(
                    "DELETE FROM runtime_dispatch WHERE run_id = ?1 \
                     AND status = 'reservation_running' AND lease_owner = ?2 \
                     AND lease_epoch = ?3",
                )
                .bind(&claim.run_id.0)
                .bind(&claim.owner)
                .bind(claim_epoch)
                .execute(&mut *tx)
                .await
                .map_err(store_error)?
                .rows_affected();
                if changed == 1 {
                    sqlx::query("DELETE FROM runtime_pending WHERE run_id = ?1")
                        .bind(&claim.run_id.0)
                        .execute(&mut *tx)
                        .await
                        .map_err(store_error)?;
                }
                changed
            }
        };
        if changed != 1 {
            let _ = tx.rollback().await;
            return Ok(SettleOutcome::Fenced);
        }
        tx.commit().await.map_err(store_error)?;
        Ok(SettleOutcome::Applied)
    }

    async fn claim_new_run(
        &self,
        request: RunDispatch,
        owner: &str,
        lease_ms: u64,
        capabilities: &awaken_credential_contract::CredentialRealizationCapabilities,
    ) -> Result<Option<Claimed>, DispatchError> {
        let now_ms = self.clock.now_ms();
        let run_id = request.run_id().0.clone();
        let (_authority, mut conn) = self.with_conn().await?;
        let p = NS;
        let mut tx = immediate(&mut conn).await?;
        if exact_run_replay(&mut tx, p, &request).await? {
            let claimed = claim_exact_transaction(
                &mut tx,
                &run_id,
                owner,
                lease_ms,
                now_ms,
                None,
                capabilities,
            )
            .await?;
            tx.commit().await.map_err(store_error)?;
            return Ok(claimed);
        }
        validate_executable_dispatch_admission(&request)?;
        if !can_claim_locally(&request.placement) {
            tx.commit().await.map_err(store_error)?;
            return Ok(None);
        }
        insert_new_dispatch(&mut tx, p, &request, &SubmitOptions::default()).await?;
        let claimed = claim_exact_transaction(
            &mut tx,
            &run_id,
            owner,
            lease_ms,
            now_ms,
            None,
            capabilities,
        )
        .await?;
        tx.commit().await.map_err(store_error)?;
        Ok(claimed)
    }

    async fn claim_new_run_compatible(
        &self,
        request: RunDispatch,
        worker: &WorkerSnapshot,
        lease_ms: u64,
    ) -> Result<Option<Claimed>, DispatchError> {
        let now_ms = self.clock.now_ms();
        let run_id = request.run_id().0.clone();
        let (_authority, mut conn) = self.with_conn().await?;
        let p = NS;
        let mut tx = immediate(&mut conn).await?;
        let owner = worker.identity.lease_owner();
        if exact_run_replay(&mut tx, p, &request).await? {
            let claimed = claim_exact_transaction(
                &mut tx,
                &run_id,
                &owner,
                lease_ms,
                now_ms,
                Some(worker),
                &installed_worker_credential_capabilities(worker)?,
            )
            .await?;
            tx.commit().await.map_err(store_error)?;
            return Ok(claimed);
        }
        validate_executable_dispatch_admission(&request)?;
        if can_assign(worker, &request.placement, None, false, now_ms).is_err() {
            tx.commit().await.map_err(store_error)?;
            return Ok(None);
        }
        insert_new_dispatch(&mut tx, p, &request, &SubmitOptions::default()).await?;
        let claimed = claim_exact_transaction(
            &mut tx,
            &run_id,
            &owner,
            lease_ms,
            now_ms,
            Some(worker),
            &installed_worker_credential_capabilities(worker)?,
        )
        .await?;
        tx.commit().await.map_err(store_error)?;
        Ok(claimed)
    }

    async fn deliver_and_claim(
        &self,
        input: PendingInput,
        owner: &str,
        lease_ms: u64,
        capabilities: &awaken_credential_contract::CredentialRealizationCapabilities,
    ) -> Result<Option<Claimed>, DispatchError> {
        let now_ms = self.clock.now_ms();
        let input = normalize_pending_millis(input);
        let run_id = input.run_id.0.clone();
        let (_authority, mut conn) = self.with_conn().await?;
        let p = NS;
        let mut tx = immediate(&mut conn).await?;
        append_pending_row(&mut tx, p, &input).await?;
        let claimed = claim_exact_transaction(
            &mut tx,
            &run_id,
            owner,
            lease_ms,
            now_ms,
            None,
            capabilities,
        )
        .await?;
        tx.commit().await.map_err(store_error)?;
        Ok(claimed)
    }

    async fn deliver_and_claim_compatible(
        &self,
        input: PendingInput,
        worker: &WorkerSnapshot,
        lease_ms: u64,
    ) -> Result<Option<Claimed>, DispatchError> {
        let now_ms = self.clock.now_ms();
        let input = normalize_pending_millis(input);
        let run_id = input.run_id.0.clone();
        let (_authority, mut conn) = self.with_conn().await?;
        let p = NS;
        let mut tx = immediate(&mut conn).await?;
        append_pending_row(&mut tx, p, &input).await?;
        let claimed = claim_exact_transaction(
            &mut tx,
            &run_id,
            &worker.identity.lease_owner(),
            lease_ms,
            now_ms,
            Some(worker),
            &installed_worker_credential_capabilities(worker)?,
        )
        .await?;
        tx.commit().await.map_err(store_error)?;
        Ok(claimed)
    }

    async fn claim(
        &self,
        owner: &str,
        lease_ms: u64,
        capabilities: &awaken_credential_contract::CredentialRealizationCapabilities,
    ) -> Result<Option<Claimed>, DispatchError> {
        let now_ms = self.clock.now_ms();
        let (_authority, mut conn) = self.with_conn().await?;
        let p = NS;
        let mut tx = immediate(&mut conn).await?;
        refuse_untrustworthy_expired_leases(&mut tx, p, now_ms).await?;
        let picked =
            select_next_local_claim(&mut tx, p, now_ms, capabilities, &self.reported).await?;

        let Some((run_id, mode)) = picked else {
            tx.commit().await.map_err(store_error)?;
            return Ok(None);
        };
        let claimed = claim_exact_transaction_with_mode(
            &mut tx,
            &run_id,
            owner,
            lease_ms,
            now_ms,
            None,
            capabilities,
            mode,
        )
        .await?;
        tx.commit().await.map_err(store_error)?;
        Ok(claimed)
    }

    async fn claim_compatible(
        &self,
        worker: &WorkerSnapshot,
        lease_ms: u64,
    ) -> Result<Option<Claimed>, DispatchError> {
        let now_ms = self.clock.now_ms();
        let (_authority, mut conn) = self.with_conn().await?;
        let p = NS;
        let mut tx = immediate(&mut conn).await?;
        refuse_untrustworthy_expired_leases(&mut tx, p, now_ms).await?;
        let thread_available = thread_available_for_claim(p);
        let pe_due_1 = due_delivery_sql("pe", "?1");
        let sql = format!(
            "SELECT d.run_id, d.request, d.sandbox, d.worker_assignment, d.status, d.cancel_requested, d.lease_epoch FROM {p}_dispatch d WHERE \
             ((d.status IN ('reserved', 'reservation_running') AND \
               d.lease_until IS NOT NULL AND d.lease_until <= ?1 AND {}) OR \
             (d.status = 'running' AND d.lease_until IS NOT NULL AND d.lease_until <= ?1) OR \
             (d.status = 'awaiting' AND (d.cancel_requested = 1 OR EXISTS (SELECT 1 FROM {p}_pending pe \
               WHERE pe.run_id = d.run_id AND {pe_due_1}) \
               ) AND {thread_available}) OR \
             (d.status = 'pending' AND {thread_available})) \
             AND (d.retry_not_before IS NULL OR d.retry_not_before <= ?1) \
             ORDER BY CASE WHEN d.active_attempt_owner IS NOT NULL OR d.active_attempt_epoch IS NOT NULL THEN 1 ELSE 0 END, \
                      CASE WHEN d.cancel_requested = 1 THEN 0 WHEN d.status = 'running' THEN 1 WHEN d.status = 'awaiting' THEN 2 ELSE 3 END, \
                      d.priority DESC, d.created_at",
            no_running_peer(p)
        );
        let capabilities = installed_worker_credential_capabilities(worker)?;
        let selected = {
            // Fixed runtime identifiers and closed thread/peer predicates;
            // time and caller data remain bind parameters.
            let mut rows = sqlx::query_as::<_, CompatibleCandidateRow>(sqlx::AssertSqlSafe(sql))
                .bind(crate::clock::db_millis(now_ms))
                .fetch(&mut *tx);
            let mut selected = None;
            while let Some(row) = rows.try_next().await.map_err(store_error)? {
                let (
                    run_id,
                    request_json,
                    sandbox,
                    previous_json,
                    status,
                    cancellation_requested,
                    lease_epoch,
                ) = row;
                if !crate::sql_claim_generation_admits(&self.reported, &run_id, lease_epoch) {
                    continue;
                }
                let cancellation_requested = cancellation_requested != 0;
                let request: RunDispatch = serde_json::from_str(&request_json).map_err(json_err)?;
                if request
                    .worker_codec_admission(Some(&worker.manifest))
                    .is_err()
                {
                    continue;
                }
                let previous: Option<WorkerAssignment> = previous_json
                    .map(|value| serde_json::from_str(&value).map_err(json_err))
                    .transpose()?;
                let next_epoch = next_claim_epoch(lease_epoch)?;
                let credentials_admitted = can_admit_claim_credentials(
                    &request,
                    &capabilities,
                    next_epoch,
                    now_ms,
                    claim_credential_operation(false, cancellation_requested),
                );
                if matches!(status.as_str(), "reserved" | "reservation_running")
                    || (cancellation_requested && credentials_admitted)
                    || (can_assign(
                        worker,
                        &request.placement,
                        previous.as_ref(),
                        sandbox.is_some(),
                        now_ms,
                    )
                    .is_ok()
                        && credentials_admitted)
                {
                    selected = Some(run_id);
                    break;
                }
            }
            selected
        };
        let Some(run_id) = selected else {
            tx.commit().await.map_err(store_error)?;
            return Ok(None);
        };
        let claimed = claim_exact_transaction(
            &mut tx,
            &run_id,
            &worker.identity.lease_owner(),
            lease_ms,
            now_ms,
            Some(worker),
            &capabilities,
        )
        .await?;
        tx.commit().await.map_err(store_error)?;
        Ok(claimed)
    }

    async fn claim_run(
        &self,
        requested_run: &RunId,
        owner: &str,
        lease_ms: u64,
        capabilities: &awaken_credential_contract::CredentialRealizationCapabilities,
    ) -> Result<Option<Claimed>, DispatchError> {
        let now_ms = self.clock.now_ms();
        let (_authority, mut conn) = self.with_conn().await?;
        let mut tx = immediate(&mut conn).await?;
        let claimed = claim_exact_transaction(
            &mut tx,
            &requested_run.0,
            owner,
            lease_ms,
            now_ms,
            None,
            capabilities,
        )
        .await?;
        tx.commit().await.map_err(store_error)?;
        Ok(claimed)
    }

    async fn claim_retry_exhausted(
        &self,
        owner: &str,
        lease_ms: u64,
        max_attempts: u64,
    ) -> Result<Option<Claimed>, DispatchError> {
        let now_ms = self.clock.now_ms();
        let now_ms = crate::clock::normalize_millis(now_ms);
        let max_attempts_i64 = durable_i64("dispatch retry limit", max_attempts)?;
        let has_candidate: bool = sqlx::query_scalar(
            "SELECT EXISTS( \
                 SELECT 1 FROM runtime_dispatch \
                 WHERE status = 'running' AND lease_until IS NOT NULL AND lease_until <= ?1 \
                   AND (attempt_count >= ?2 OR (lease_epoch = ?3 AND (active_attempt_epoch IS NULL OR cancel_requested <> 0))) \
             )",
        )
        .bind(crate::clock::db_millis(now_ms))
        .bind(max_attempts_i64)
        .bind(i64::MAX)
        .fetch_one(&self.pool)
        .await
        .map_err(store_error)?;
        if !has_candidate {
            return Ok(None);
        }
        let (_authority, mut conn) = self.with_conn().await?;
        claim_retry_exhausted_transaction(&mut conn, NS, owner, lease_ms, now_ms, max_attempts)
            .await
    }

    async fn claim_run_compatible(
        &self,
        requested_run: &RunId,
        worker: &WorkerSnapshot,
        lease_ms: u64,
    ) -> Result<Option<Claimed>, DispatchError> {
        let now_ms = self.clock.now_ms();
        let (_authority, mut conn) = self.with_conn().await?;
        let mut tx = immediate(&mut conn).await?;
        let claimed = claim_exact_transaction(
            &mut tx,
            &requested_run.0,
            &worker.identity.lease_owner(),
            lease_ms,
            now_ms,
            Some(worker),
            &installed_worker_credential_capabilities(worker)?,
        )
        .await?;
        tx.commit().await.map_err(store_error)?;
        Ok(claimed)
    }
}

#[async_trait]
impl awaken_dispatch_contract::DispatchEnqueue for SqliteDispatchStore {
    async fn enqueue_with(
        &self,
        request: RunDispatch,
        options: SubmitOptions,
    ) -> Result<(), DispatchError> {
        let (_authority, mut conn) = self.with_conn().await?;
        let p = NS;
        let mut tx = immediate(&mut conn).await?;

        // A replayed completed run is a no-op before supersession, so it
        // cannot mutate sibling rows on its thread (ADR-0060).
        if exact_run_replay(&mut tx, p, &request).await? {
            tx.commit().await.map_err(store_error)?;
            return Ok(());
        }

        validate_executable_dispatch_admission(&request)?;
        insert_new_dispatch(&mut tx, p, &request, &options).await?;
        tx.commit().await.map_err(store_error)?;
        Ok(())
    }
}

#[async_trait]
impl awaken_dispatch_contract::DispatchExecution for SqliteDispatchStore {
    async fn renew_lease(
        &self,
        claim: &RunClaim,
        lease_ms: u64,
    ) -> Result<LeaseRenewalOutcome, DispatchError> {
        let now_ms = self.clock.now_ms();
        let claim = claim.clone();
        let (_authority, mut conn) = self.with_conn().await?;
        let claim_epoch = durable_i64("dispatch lease epoch", claim.epoch)?;
        let mut tx = immediate(&mut conn).await?;
        let current: Option<(
            String,
            Option<String>,
            i64,
            i64,
            Option<String>,
            Option<i64>,
        )> = sqlx::query_as(
            "SELECT status, lease_owner, lease_epoch, cancel_requested, \
                 active_attempt_owner, active_attempt_epoch FROM runtime_dispatch \
                 WHERE run_id = ?1",
        )
        .bind(&claim.run_id.0)
        .fetch_optional(&mut *tx)
        .await
        .map_err(store_error)?;
        let Some((
            status,
            owner,
            persisted_epoch,
            cancellation_requested,
            attempt_owner,
            attempt_epoch,
        )) = current
        else {
            tx.commit().await.map_err(store_error)?;
            return Ok(LeaseRenewalOutcome::Lost);
        };
        let current_claim = matches!(status.as_str(), "running" | "reservation_running")
            && owner.as_deref() == Some(&claim.owner)
            && persisted_epoch == claim_epoch;
        let cancelled_physical_attempt = cancellation_requested != 0
            && attempt_owner.as_deref() == Some(&claim.owner)
            && attempt_epoch == Some(claim_epoch);
        let outcome = decide_lease_renewal(current_claim, cancelled_physical_attempt);
        if outcome == LeaseRenewalOutcome::Current {
            sqlx::query(
                "UPDATE runtime_dispatch SET lease_until = ?1 WHERE run_id = ?2 \
                 AND status IN ('running', 'reservation_running') \
                 AND lease_owner = ?3 AND lease_epoch = ?4",
            )
            .bind(crate::clock::db_millis(crate::clock::deadline_millis(
                now_ms, lease_ms,
            )))
            .bind(&claim.run_id.0)
            .bind(&claim.owner)
            .bind(claim_epoch)
            .execute(&mut *tx)
            .await
            .map_err(store_error)?;
        }
        tx.commit().await.map_err(store_error)?;
        Ok(outcome)
    }

    async fn wait_for_cancellation(
        &self,
        claim: &RunClaim,
        max_wait: std::time::Duration,
    ) -> Result<Option<LeaseRenewalOutcome>, DispatchError> {
        let claim_epoch = durable_i64("dispatch lease epoch", claim.epoch)?;
        self.cancel_wakes
            .wait_until_not_current(&claim.run_id.0, max_wait, || async {
                let row: Option<crate::DispatchClaimObservationRow> = sqlx::query_as(
                    "SELECT status, lease_owner, lease_epoch, cancel_requested, \
                         active_attempt_owner, active_attempt_epoch FROM runtime_dispatch \
                         WHERE run_id = ?1",
                )
                .bind(&claim.run_id.0)
                .fetch_optional(&self.pool)
                .await
                .map_err(store_error)?;
                Ok(crate::renewal_outcome_from_row(
                    row,
                    &claim.owner,
                    claim_epoch,
                ))
            })
            .await
    }

    async fn bind_sandbox(
        &self,
        claim: &RunClaim,
        sandbox_ref: &str,
    ) -> Result<SettleOutcome, DispatchError> {
        let (_authority, mut conn) = self.with_conn().await?;
        let claim_epoch = durable_i64("dispatch lease epoch", claim.epoch)?;
        let changed = sqlx::query(
            "UPDATE runtime_dispatch SET sandbox = ?1 WHERE run_id = ?2 \
             AND status = 'running' AND lease_owner = ?3 AND lease_epoch = ?4",
        )
        .bind(sandbox_ref)
        .bind(&claim.run_id.0)
        .bind(&claim.owner)
        .bind(claim_epoch)
        .execute(&mut *conn)
        .await
        .map_err(store_error)?
        .rows_affected();
        Ok(if changed == 1 {
            SettleOutcome::Applied
        } else {
            SettleOutcome::Fenced
        })
    }

    async fn record_credential_realization(
        &self,
        claim: &RunClaim,
        receipt: CredentialRealizationReceipt,
    ) -> Result<SettleOutcome, DispatchError> {
        let (_authority, mut conn) = self.with_conn().await?;
        let claim_epoch = durable_i64("dispatch lease epoch", claim.epoch)?;
        let mut tx = immediate(&mut conn).await?;
        let current: Option<(Option<String>, Option<String>)> = sqlx::query_as(
            "SELECT credential_bindings, credential_receipts FROM runtime_dispatch \
             WHERE run_id = ?1 AND status = 'running' \
             AND lease_owner = ?2 AND lease_epoch = ?3",
        )
        .bind(&claim.run_id.0)
        .bind(&claim.owner)
        .bind(claim_epoch)
        .fetch_optional(&mut *tx)
        .await
        .map_err(store_error)?;
        let Some((bindings_json, receipts_json)) = current else {
            let _ = tx.rollback().await;
            return Ok(SettleOutcome::Fenced);
        };
        let bindings: Vec<AttemptCredentialBinding> = bindings_json
            .map(|value| serde_json::from_str(&value).map_err(json_err))
            .transpose()?
            .unwrap_or_default();
        verify_credential_realization_receipt(&bindings, &receipt)
            .map_err(|error| DispatchError::Rejected(error.to_string()))?;
        let mut receipts: Vec<CredentialRealizationReceipt> = receipts_json
            .map(|value| serde_json::from_str(&value).map_err(json_err))
            .transpose()?
            .unwrap_or_default();
        let existing = receipts
            .iter()
            .find(|existing| existing.candidate_fingerprint == receipt.candidate_fingerprint);
        match credential_realization_persistence_decision(existing, &receipt) {
            CredentialRealizationPersistenceDecision::Collision => {
                return Err(DispatchError::Rejected(
                    "credential realization receipt conflicts with committed evidence".to_string(),
                ));
            }
            CredentialRealizationPersistenceDecision::ExactReplay => {
                tx.commit().await.map_err(store_error)?;
                return Ok(SettleOutcome::Applied);
            }
            CredentialRealizationPersistenceDecision::Insert => {}
        }
        receipts.push(receipt);
        let changed = sqlx::query(
            "UPDATE runtime_dispatch SET credential_receipts = ?1 \
             WHERE run_id = ?2 AND status = 'running' \
             AND lease_owner = ?3 AND lease_epoch = ?4",
        )
        .bind(json(&receipts)?)
        .bind(&claim.run_id.0)
        .bind(&claim.owner)
        .bind(claim_epoch)
        .execute(&mut *tx)
        .await
        .map_err(store_error)?
        .rows_affected();
        if changed != 1 {
            let _ = tx.rollback().await;
            return Ok(SettleOutcome::Fenced);
        }
        tx.commit().await.map_err(store_error)?;
        Ok(SettleOutcome::Applied)
    }

    async fn begin_attempt(
        &self,
        claim: &RunClaim,
        _binding: Option<&awaken_dispatch_contract::dispatch::AttemptExecutionBinding>,
    ) -> Result<AttemptAdmission, DispatchError> {
        self.admit_physical_attempt(claim, false, _binding, None)
            .await
    }

    async fn handoff_attempt(
        &self,
        claim: &RunClaim,
        _binding: Option<&awaken_dispatch_contract::dispatch::AttemptExecutionBinding>,
    ) -> Result<AttemptAdmission, DispatchError> {
        self.admit_physical_attempt(claim, true, _binding, None)
            .await
    }

    async fn close_attempt(&self, claim: &RunClaim) -> Result<SettleOutcome, DispatchError> {
        self.close_physical_attempt(claim).await
    }
    async fn finish_attempt(
        &self,
        claim: &RunClaim,
        cause: Option<awaken_dispatch_contract::AttemptReturnCause>,
    ) -> Result<SettleOutcome, DispatchError> {
        self.finish_physical_attempt_with(claim, crate::dispatch::AttemptFinish::Ordinary(cause))
            .await
    }

    async fn relinquish_claim(&self, claim: &RunClaim) -> Result<SettleOutcome, DispatchError> {
        let claim = claim.clone();
        let now_ms = self.clock.now_ms();
        let (_authority, mut conn) = self.with_conn().await?;
        release_claim_transaction(
            &mut conn,
            claim,
            None,
            awaken_dispatch_contract::ReleasedAttempt::Unspent,
            now_ms,
        )
        .await
    }

    async fn defer_claim(
        &self,
        claim: &RunClaim,
        retry_after_ms: u64,
    ) -> Result<SettleOutcome, DispatchError> {
        let claim = claim.clone();
        let now_ms = self.clock.now_ms();
        let retry_not_before = durable_i64(
            "dispatch resolution retry deadline",
            crate::clock::deadline_millis(now_ms, retry_after_ms),
        )?;
        let (_authority, mut conn) = self.with_conn().await?;
        release_claim_transaction(
            &mut conn,
            claim,
            Some(retry_not_before),
            awaken_dispatch_contract::ReleasedAttempt::Unspent,
            now_ms,
        )
        .await
    }

    async fn retry_claim(
        &self,
        claim: &RunClaim,
        retry_after_ms: u64,
        max_attempts: u64,
    ) -> Result<SettleOutcome, DispatchError> {
        let claim = claim.clone();
        let now_ms = self.clock.now_ms();
        let retry_not_before = durable_i64(
            "dispatch failed-attempt retry deadline",
            crate::clock::deadline_millis(now_ms, retry_after_ms),
        )?;
        let (_authority, mut conn) = self.with_conn().await?;
        release_claim_transaction(
            &mut conn,
            claim,
            Some(retry_not_before),
            awaken_dispatch_contract::ReleasedAttempt::Failed { max_attempts },
            now_ms,
        )
        .await
    }
}

#[async_trait]
impl awaken_dispatch_contract::DispatchClaimOwnership for SqliteDispatchStore {
    /// The store's own clock decides liveness, exactly as it does for every
    /// other deadline this backend judges. This used to ride the trait default
    /// on a caller-supplied `now_ms`; the caller no longer has a say in when
    /// "now" is for rows this store owns.
    async fn claim_is_current(&self, claim: &RunClaim) -> Result<bool, DispatchError> {
        let now_ms = self.clock.now_ms();
        let epoch = durable_i64("dispatch lease epoch", claim.epoch)?;
        sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM runtime_dispatch WHERE run_id = ?1 \
             AND status = 'running' AND lease_owner = ?2 AND lease_epoch = ?3 \
             AND lease_until IS NOT NULL AND lease_until > ?4)",
        )
        .bind(&claim.run_id.0)
        .bind(&claim.owner)
        .bind(epoch)
        .bind(crate::clock::db_millis(now_ms))
        .fetch_one(&self.pool)
        .await
        .map_err(store_error)
    }
}

/// Write the permanent completion tombstone inside the settling transaction:
/// the accepted request identity plus the row's durable cancel request.
async fn insert_completion(
    tx: &mut sqlx::SqliteConnection,
    run_id: &str,
    request_fingerprint: String,
    request: &RunDispatch,
    cancellation_requested: bool,
) -> Result<(), DispatchError> {
    sqlx::query("INSERT INTO runtime_dispatch_completion \
         (run_id, request_fingerprint, thread_id, session_thread_id, cancel_requested, retained_request) \
         VALUES (?1, ?2, ?3, ?4, ?5, ?6) \
         ON CONFLICT(run_id) DO NOTHING")
    .bind(run_id)
    .bind(request_fingerprint)
    .bind(&request.thread_id().0)
    .bind(request.session_thread_id.as_ref().map(|thread| &thread.0))
    .bind(i64::from(cancellation_requested))
    .bind(crate::dispatch::retains_completion_request(request).then(|| serde_json::to_string(request))
        .transpose().map_err(|error| DispatchError::Unavailable(error.to_string()))?)
    .execute(tx)
    .await
    .map(|_| ())
    .map_err(store_error)
}

#[async_trait]
impl awaken_dispatch_contract::DispatchSettlement for SqliteDispatchStore {
    async fn settle(
        &self,
        run_id: &RunId,
        epoch: u64,
        outcome: DispatchOutcome,
        consumed: &[String],
    ) -> Result<SettleOutcome, DispatchError> {
        let run_id = run_id.0.clone();
        let consumed = consumed.to_vec();
        let now_ms = self.clock.now_ms();
        let (_authority, mut conn) = self.with_conn().await?;
        let epoch_i64 = durable_i64("dispatch lease epoch", epoch)?;
        let mut tx = immediate(&mut conn).await?;
        let authority: Option<(
            String,
            Option<String>,
            i64,
            i64,
            String,
            Option<i64>,
            Option<String>,
        )> = sqlx::query_as("SELECT status, lease_owner, lease_epoch, cancel_requested, request, active_attempt_epoch, active_attempt_owner \
             FROM runtime_dispatch WHERE run_id = ?1")
        .bind(&run_id)
        .fetch_optional(&mut *tx)
        .await
        .map_err(store_error)?;
        let Some((
            status,
            owner,
            persisted_epoch,
            cancellation_requested,
            request_json,
            active_attempt,
            attempt_owner,
        )) = authority
        else {
            let _ = tx.rollback().await;
            return Ok(SettleOutcome::Fenced);
        };
        let slot = awaken_dispatch_contract::PhysicalAttemptSlot::from_facts(
            attempt_owner.is_some(),
            active_attempt.is_some(),
            false,
            false,
        );
        let settled_run_id = RunId(run_id.clone());
        let plan = pending_input_settlement_plan(
            crate::persisted_dispatch_transition(
                &status,
                persisted_epoch,
                cancellation_requested != 0,
            )?,
            epoch,
            outcome,
            slot,
            &settled_run_id,
            &consumed,
        );
        if matches!(plan, PendingInputSettlementPlan::Fenced) {
            let _ = tx.rollback().await;
            return Ok(SettleOutcome::Fenced);
        }
        let Some(owner) = owner else {
            let _ = tx.rollback().await;
            return Ok(SettleOutcome::Fenced);
        };
        let request: RunDispatch = serde_json::from_str(&request_json).map_err(json_err)?;
        let request_fingerprint = request.admission_fingerprint();
        let claim = RunClaim {
            run_id: RunId(run_id.clone()),
            owner,
            epoch,
        };
        // Fence first: mutate the dispatch row ONLY while the caller still holds
        // the current epoch. A stale owner (lower epoch) affects zero rows, so
        // its settle touches neither the dispatch nor its pending.
        let dispatch_rows = match plan {
            PendingInputSettlementPlan::Done { .. } => sqlx::query(
                "DELETE FROM runtime_dispatch WHERE run_id = ?1 \
                 AND status = 'running' AND lease_epoch = ?2",
            )
            .bind(&run_id)
            .bind(epoch_i64)
            .execute(&mut *tx)
            .await
            .map_err(store_error)?
            .rows_affected(),
            PendingInputSettlementPlan::Awaiting { next, .. } => sqlx::query(
                "UPDATE runtime_dispatch SET status = ?3, lease_owner = NULL, \
                 lease_until = NULL, attempt_count = 0 \
                 WHERE run_id = ?1 AND status = 'running' AND lease_epoch = ?2",
            )
            .bind(&run_id)
            .bind(epoch_i64)
            .bind(crate::dispatch_state_db(next.state))
            .execute(&mut *tx)
            .await
            .map_err(store_error)?
            .rows_affected(),
            PendingInputSettlementPlan::Fenced => unreachable!("handled before mutation"),
        };
        if dispatch_rows == 0 {
            // Fenced: re-claimed under a higher epoch (or already gone). Change
            // nothing and report the loss so the stale caller abandons.
            let _ = tx.rollback().await;
            return Ok(SettleOutcome::Fenced);
        }
        if matches!(plan, PendingInputSettlementPlan::Done { .. }) {
            let cancelled = cancellation_requested != 0;
            insert_completion(&mut tx, &run_id, request_fingerprint, &request, cancelled).await?;
        }
        // The fence held; now reconcile the run's pending input.
        match plan {
            PendingInputSettlementPlan::Done { run_id, consumed } => {
                sqlx::query("DELETE FROM runtime_pending WHERE run_id = ?1")
                    .bind(&run_id.0)
                    .execute(&mut *tx)
                    .await
                    .map_err(store_error)?;
                // Also drop anything else consumed this attempt (e.g. unbound
                // idle-thread input, ADR-0021).
                for message_id in consumed {
                    sqlx::query("DELETE FROM runtime_pending WHERE message_id = ?1")
                        .bind(message_id)
                        .execute(&mut *tx)
                        .await
                        .map_err(store_error)?;
                }
            }
            PendingInputSettlementPlan::Awaiting { consumed, .. } => {
                for message_id in consumed {
                    sqlx::query("DELETE FROM runtime_pending WHERE message_id = ?1")
                        .bind(message_id)
                        .execute(&mut *tx)
                        .await
                        .map_err(store_error)?;
                }
            }
            PendingInputSettlementPlan::Fenced => unreachable!("handled before mutation"),
        }
        insert_operation(
            &mut tx,
            &DispatchOperation::Settled { claim, outcome },
            now_ms,
        )
        .await?;
        tx.commit().await.map_err(store_error)?;
        Ok(SettleOutcome::Applied)
    }
}

#[async_trait]
impl awaken_dispatch_contract::DispatchMaintenance for SqliteDispatchStore {
    async fn quarantine_retry_exhausted(
        &self,
        max_attempts: u64,
        expired_before_ms: u64,
    ) -> Result<usize, DispatchError> {
        let now_ms = self.clock.now_ms();
        let (_authority, mut conn) = self.with_conn().await?;
        let p = NS;
        let max_attempts_i64 = durable_i64("dispatch retry limit", max_attempts)?;
        let mut tx = immediate(&mut conn).await?;
        // Fixed expired-lease columns and namespace; time is bound below.
        let candidates = sqlx::query_as::<_, ExpiredLeaseRow>(sqlx::AssertSqlSafe(format!(
            "SELECT {EXPIRED_LEASE_COLUMNS} \
             FROM {p}_dispatch WHERE status = 'running' \
             AND lease_until IS NOT NULL AND lease_until <= ?1 \
             AND attempt_count >= ?2 \
             AND (active_attempt_epoch IS NULL OR cancel_requested <> 0) \
             ORDER BY created_at"
        )))
        .bind(crate::clock::db_millis(expired_before_ms))
        .bind(max_attempts_i64)
        .fetch_all(&mut *tx)
        .await
        .map_err(store_error)?;
        let mut quarantined = 0;
        for row in candidates {
            if dead_letter_expired_lease(
                &mut tx,
                row,
                LeaseLossReason::RetryExhausted,
                expired_before_ms,
                now_ms,
            )
            .await?
            {
                quarantined += 1;
            }
        }
        tx.commit().await.map_err(store_error)?;
        Ok(quarantined)
    }

    async fn purge_dead_letters(&self) -> Result<usize, DispatchError> {
        self.purge_dead_letters_with_cutoff(None).await
    }

    async fn purge_dead_letters_before(&self, cutoff_ms: u64) -> Result<usize, DispatchError> {
        self.purge_dead_letters_with_cutoff(Some(cutoff_ms)).await
    }
}

impl SqliteDispatchStore {
    async fn purge_dead_letters_with_cutoff(
        &self,
        cutoff_ms: Option<u64>,
    ) -> Result<usize, DispatchError> {
        let (_authority, mut conn) = self.with_conn().await?;
        let mut tx = immediate(&mut conn).await?;
        let p = NS;
        // SQL projection of the same actually-empty physical slot used by
        // settlement. Check every retained fact: historical unbound, torn
        // owner/epoch, orphan binding and closing rows must survive GC.
        let age = if cutoff_ms.is_some() {
            " AND dead_lettered_at IS NOT NULL AND dead_lettered_at <= ?1"
        } else {
            ""
        };
        let cond = format!(
            "status = 'dead_letter' AND active_attempt_owner IS NULL \
             AND active_attempt_epoch IS NULL AND active_attempt_binding IS NULL \
             AND active_attempt_closing = FALSE{age}"
        );
        let pending = format!(
            "DELETE FROM {p}_pending WHERE run_id IN \
             (SELECT run_id FROM {p}_dispatch WHERE {cond})"
        );
        // cond is a fixed physical-slot predicate with a closed optional
        // cutoff fragment; p is built in and cutoff remains bound.
        let mut pending = sqlx::query(sqlx::AssertSqlSafe(pending));
        if let Some(cutoff_ms) = cutoff_ms {
            pending = pending.bind(crate::clock::db_millis(cutoff_ms));
        }
        pending.execute(&mut *tx).await.map_err(store_error)?;
        let rows = format!("DELETE FROM {p}_dispatch WHERE {cond}");
        // Same closed condition as the pending deletion in this transaction.
        let mut rows = sqlx::query(sqlx::AssertSqlSafe(rows));
        if let Some(cutoff_ms) = cutoff_ms {
            rows = rows.bind(crate::clock::db_millis(cutoff_ms));
        }
        let removed = rows.execute(&mut *tx).await.map_err(store_error)?;
        tx.commit().await.map_err(store_error)?;
        Ok(affected(removed))
    }
}

#[async_trait]
impl awaken_dispatch_contract::DispatchReads for SqliteDispatchStore {
    async fn dead_letters(&self) -> Result<Vec<RunId>, DispatchError> {
        self.run_ids_by_status("dead_letter").await
    }

    async fn superseded(&self) -> Result<Vec<RunId>, DispatchError> {
        self.run_ids_by_status("superseded").await
    }

    async fn list_dispatches(&self) -> Result<Vec<DispatchSummary>, DispatchError> {
        self.read_dispatch_summaries(None).await
    }

    async fn list_dispatches_for_session(
        &self,
        session_thread_id: &ThreadId,
    ) -> Result<Vec<DispatchSummary>, DispatchError> {
        self.read_session_dispatch_summaries(&session_thread_id.0)
            .await
    }
}

#[async_trait]
impl awaken_dispatch_contract::DispatchAdministration for SqliteDispatchStore {
    async fn requeue(&self, run_id: &RunId) -> Result<bool, DispatchError> {
        let run_id = run_id.0.clone();
        let (_authority, mut conn) = self.with_conn().await?;
        let mut tx = immediate(&mut conn).await?;
        let current: Option<(String, i64, i64)> = sqlx::query_as(
            "SELECT status, lease_epoch, cancel_requested FROM runtime_dispatch \
             WHERE run_id = ?1",
        )
        .bind(&run_id)
        .fetch_optional(&mut *tx)
        .await
        .map_err(store_error)?;
        let Some((status, lease_epoch, cancellation_requested)) = current else {
            tx.commit().await.map_err(store_error)?;
            return Ok(false);
        };
        let Some(next) = crate::persisted_dispatch_transition(
            &status,
            lease_epoch,
            cancellation_requested != 0,
        )?
        .requeue_dead_letter() else {
            tx.commit().await.map_err(store_error)?;
            return Ok(false);
        };
        let n = sqlx::query(
            "UPDATE runtime_dispatch SET status = ?2, attempt_count = 0, \
             lease_owner = NULL, lease_until = NULL \
             WHERE run_id = ?1 AND status = 'dead_letter' \
             AND cancel_requested = 0",
        )
        .bind(&run_id)
        .bind(crate::dispatch_state_db(next.state))
        .execute(&mut *tx)
        .await
        .map_err(store_error)?
        .rows_affected();
        tx.commit().await.map_err(store_error)?;
        Ok(n > 0)
    }

    async fn cancel(&self, run_id: &RunId) -> Result<Option<ThreadId>, DispatchError> {
        let run_id = run_id.0.clone();
        let now_ms = self.clock.now_ms();
        let (_authority, mut conn) = self.with_conn().await?;
        let mut tx = immediate(&mut conn).await?;
        let current: Option<(String, String, Option<String>, i64, i64)> = sqlx::query_as("SELECT thread_id, status, lease_owner, lease_epoch, cancel_requested FROM runtime_dispatch \
             WHERE run_id = ?1 AND status IN \
             ('reserved', 'reservation_running', 'pending', 'awaiting', 'running', 'dead_letter')")
        .bind(&run_id)
        .fetch_optional(&mut *tx)
        .await
        .map_err(store_error)?;
        if let Some((_, status, _, epoch, cancellation_requested)) = &current {
            let transition =
                crate::persisted_dispatch_transition(status, *epoch, *cancellation_requested != 0)?;
            let awaken_dispatch_contract::CancelTransition::Applied {
                state: next,
                revoked_lease,
                clear_retry_deadline,
            } = transition.cancel().map_err(crate::transition_error)?
            else {
                tx.commit().await.map_err(store_error)?;
                return Ok(None);
            };
            sqlx::query(
                "UPDATE runtime_dispatch SET cancel_requested = ?2, lease_epoch = ?3, \
                 lease_owner = CASE WHEN ?4 THEN NULL ELSE lease_owner END, \
                 lease_until = CASE WHEN ?4 AND ?5 = 'reserved' THEN 0 \
                   WHEN ?4 THEN NULL ELSE lease_until END, status = ?5, \
                 retry_not_before = CASE WHEN ?6 THEN NULL ELSE retry_not_before END \
                 WHERE run_id = ?1",
            )
            .bind(&run_id)
            .bind(i64::from(next.cancellation_requested))
            .bind(durable_i64("dispatch lease epoch", next.lease_epoch)?)
            .bind(revoked_lease)
            .bind(crate::dispatch_state_db(next.state))
            .bind(clear_retry_deadline)
            .execute(&mut *tx)
            .await
            .map_err(store_error)?;
            if revoked_lease {
                let (_, _, owner, epoch, _) = current.as_ref().expect("current exists");
                insert_operation(
                    &mut tx,
                    &DispatchOperation::LeaseLost {
                        claim: RunClaim {
                            run_id: RunId(run_id.clone()),
                            owner: owner.clone().ok_or_else(|| {
                                DispatchError::Rejected(
                                    "claimed dispatch has no persisted lease owner".to_string(),
                                )
                            })?,
                            epoch: crate::stored_claim_epoch(*epoch)?,
                        },
                        reason: LeaseLossReason::Cancelled,
                    },
                    now_ms,
                )
                .await?;
            }
        }
        tx.commit().await.map_err(store_error)?;
        if current.is_some() {
            self.cancel_wakes.notify(&run_id);
        }
        Ok(current.map(|(thread, _, _, _, _)| ThreadId(thread)))
    }
}
