// @formal surface requirement=dispatch.durable_ingress.claim_and_delivery
// @formal reason: Static owner: SQLite implementation of the existing ControlDispatchQueue, not a second
// @formal reason: claim or credential authority. Dynamic path: exact owner/epoch/live-lease predicates
// @formal reason: gate credential-binding reads; Session reservations and activation invoke canonical
// @formal reason: classifiers inside BEGIN IMMEDIATE before row/receipt publication. Shared reservation
// @formal reason: and credential conformance own executable evidence; SQL, serde and async refinement are
// @formal reason: not claimed proved.
// SQLite control-only Dispatch authority. Included beside DispatchQueue.

/// One worker-compatible claim candidate: run id, request, sandbox, previous
/// assignment, status, cancellation flag and the persisted lease epoch.
// SQL source: only the existing fixed namespace/column lists or closed test identifiers
// enter format expressions; business values remain SQL bind parameters (main SQLx 0.9).
type CompatibleCandidateRow = (
    String,
    String,
    Option<String>,
    Option<String>,
    String,
    i64,
    i64,
);

#[async_trait]
impl awaken_dispatch_contract::DispatchAttemptControl for SqliteDispatchStore {
    async fn finish_attempt_closure(
        &self,
        record: &crate::AttemptClosureRecord,
    ) -> Result<SettleOutcome, DispatchError> {
        self.finish_physical_attempt_with(
            &record.attempt().claim,
            crate::dispatch::AttemptFinish::Independent(record),
        )
        .await
    }

    async fn admit_attempt_guarded(
        &self,
        claim: &RunClaim,
        binding: Option<&AttemptExecutionBinding>,
        mut guard: awaken_worker_contract::WorkerIncarnationGuard,
        handoff: bool,
    ) -> Result<AttemptAdmission, DispatchError> {
        let snapshot = guard.snapshot().clone();
        if let Err(error) =
            crate::application::validate_guarded_incarnation_identity(&snapshot, claim, binding)
        {
            guard.release().await.map_err(DispatchError::unavailable)?;
            return Err(error);
        }
        let Some((mut registry, pool)) = guard.take_resource::<(
            awaken_sqlite_pool::EmbeddedTransaction,
            awaken_sqlite_pool::EmbeddedPool,
        )>() else {
            // Memory-backed exclusions keep their original generic path. A
            // different backend resource is not consumed by take_resource.
            return crate::application::admit_with_incarnation_guard(
                self,
                self.clock.now_ms(),
                claim,
                binding,
                guard,
                handoff,
            )
            .await;
        };
        let relation = match self.pool.database_relation(&pool) {
            Ok(relation) => relation,
            Err(error) => {
                registry.rollback().await.map_err(store_error)?;
                return Err(store_error(error));
            }
        };
        // Preserve the original standing-before-Dispatch-exclusion law for a
        // known pairing. Unknown is refused as a relationship, never guessed
        // Different. The SQL core rechecks standing after any separate-file wait.
        if relation != awaken_sqlite_pool::DatabaseRelation::Unknown
            && !snapshot.standing(self.clock.now_ms()).holds_authority()
        {
            registry.rollback().await.map_err(store_error)?;
            return Ok(AttemptAdmission::Fenced);
        }
        match relation {
            awaken_sqlite_pool::DatabaseRelation::Same => {
                // An ordinary Dispatch mutation may own this authority while
                // waiting for Registry's same database writer. Do not invert
                // that order: roll back before the original transient source deferral.
                // Different databases retain their original waiting behavior.
                let Ok(_authority) = self.authority.try_lock() else {
                    registry.rollback().await.map_err(store_error)?;
                    return Err(DispatchError::unavailable(
                        "SQLite Dispatch authority is busy during guarded admission",
                    ));
                };
                // Registry already holds the database write transaction. Take
                // only Dispatch's process authority, never its second pool
                // connection/BEGIN; the original clock hold travels with it.
                let result = self
                    .admit_physical_attempt_transaction(
                        &mut registry,
                        claim,
                        self.clock.now_ms(),
                        handoff,
                        binding,
                        Some(&snapshot),
                    )
                    .await;
                match result {
                    Ok(admission) => {
                        registry.commit().await.map_err(store_error)?;
                        Ok(admission)
                    }
                    Err(error) => {
                        registry.rollback().await.map_err(store_error)?;
                        Err(error)
                    }
                }
            }
            awaken_sqlite_pool::DatabaseRelation::Different => {
                // The original separate-file composition retains Registry's
                // exclusion until Dispatch's canonical slot write settles.
                let result = self
                    .admit_physical_attempt(claim, handoff, binding, Some(&snapshot))
                    .await;
                registry.rollback().await.map_err(store_error)?;
                result
            }
            awaken_sqlite_pool::DatabaseRelation::Unknown => {
                registry.rollback().await.map_err(store_error)?;
                Err(DispatchError::Rejected(
                    "SQLite guarded admission cannot establish the database relationship".into(),
                ))
            }
        }
    }
}

#[async_trait]
impl awaken_dispatch_contract::DispatchControlReads for SqliteDispatchStore {
    async fn current_credential_binding(
        &self,
        claim: &RunClaim,
        candidate: &awaken_agent_contract::credential::CandidateFingerprint,
    ) -> Result<Option<AttemptCredentialBinding>, DispatchError> {
        let claim = claim.clone();
        let candidate = candidate.clone();
        let now_ms = self.clock.now_ms();
        let (_authority, mut conn) = self.with_conn().await?;
        let claim_epoch = durable_i64("dispatch lease epoch", claim.epoch)?;
        let now_ms = durable_i64("dispatch store time", now_ms)?;
        let bindings_json: Option<Option<String>> = sqlx::query_scalar(
            "SELECT credential_bindings FROM runtime_dispatch WHERE run_id = ?1 \
             AND status = 'running' AND lease_owner = ?2 AND lease_epoch = ?3 \
             AND lease_until > ?4",
        )
        .bind(&claim.run_id.0)
        .bind(&claim.owner)
        .bind(claim_epoch)
        .bind(now_ms)
        .fetch_optional(&mut *conn)
        .await
        .map_err(store_error)?;
        let bindings: Vec<AttemptCredentialBinding> = bindings_json
            .flatten()
            .map(|value| serde_json::from_str(&value).map_err(json_err))
            .transpose()?
            .unwrap_or_default();
        Ok(bindings
            .into_iter()
            .find(|binding| binding.candidate_fingerprint == candidate))
    }

    async fn dispatch_depths(&self) -> Result<Option<DispatchDepths>, DispatchError> {
        self.query_dispatch_depths().await
    }

    async fn load_physical_attempt(
        &self,
        run_id: &RunId,
    ) -> Result<Option<PhysicalAttempt>, DispatchError> {
        let (_authority, mut connection) = self.with_conn().await?;
        physical_attempt_on_connection(&mut connection, run_id).await
    }

    async fn physical_slot_occupied_guarded(
        &self,
        guard: &mut awaken_worker_contract::WorkerIncarnationGuard,
    ) -> Result<bool, DispatchError> {
        const OCCUPIED: &str =
            "SELECT EXISTS(SELECT 1 FROM runtime_dispatch WHERE active_attempt_owner = ?1)";
        let owner = guard.snapshot().identity.lease_owner();
        // A Registry sharing this database holds its one connection in the
        // transaction physical admission installs slots in: read inside it.
        // An independently persisted Registry keeps its exclusion in the guard
        // while this store's own connection reads.
        if let Some((tx, registry_pool)) =
            guard.resource_mut::<(awaken_sqlite_pool::EmbeddedTransaction, EmbeddedPool)>()
            && self
                .pool
                .shares_database(registry_pool)
                .map_err(store_error)?
        {
            return sqlx::query_scalar::<_, bool>(OCCUPIED)
                .bind(&owner)
                .fetch_one(&mut **tx)
                .await
                .map_err(store_error);
        }
        let (_authority, mut conn) = self.with_conn().await?;
        sqlx::query_scalar::<_, bool>(OCCUPIED)
            .bind(&owner)
            .fetch_one(&mut *conn)
            .await
            .map_err(store_error)
    }

    async fn completion_events_after(
        &self,
        after_sequence: u64,
        limit: usize,
    ) -> Result<Vec<DispatchCompletion>, DispatchError> {
        if limit == 0 {
            return Ok(Vec::new());
        }
        let after_sequence = i64::try_from(after_sequence).map_err(|_| {
            DispatchError::Rejected("completion cursor exceeds INTEGER range".to_string())
        })?;
        let limit = i64::try_from(limit).unwrap_or(i64::MAX);
        let (_authority, mut conn) = self.with_conn().await?;
        let rows = sqlx::query(
            "SELECT sequence, run_id, request_fingerprint, thread_id, session_thread_id, \
             cancel_requested FROM runtime_dispatch_completion \
             WHERE sequence > ?1 ORDER BY sequence LIMIT ?2",
        )
        .bind(after_sequence)
        .bind(limit)
        .fetch_all(&mut *conn)
        .await
        .map_err(store_error)?;
        rows.iter().map(decode_dispatch_completion).collect()
    }

    async fn scan_dispatch_ids(
        &self,
        after: Option<&RunId>,
        limit: usize,
    ) -> Result<Vec<RunId>, DispatchError> {
        if limit == 0 {
            return Ok(Vec::new());
        }
        let limit = i64::try_from(limit).map_err(|_| {
            DispatchError::Rejected("dispatch scan limit exceeds database range".into())
        })?;
        let after = after.map(|id| id.0.clone());
        let (_authority, mut conn) = self.with_conn().await?;
        let sql = if after.is_some() {
            "SELECT run_id FROM runtime_dispatch WHERE run_id > ?2 ORDER BY run_id LIMIT ?1"
        } else {
            "SELECT run_id FROM runtime_dispatch ORDER BY run_id LIMIT ?1"
        };
        let mut query = sqlx::query_scalar::<_, String>(sql).bind(limit);
        if let Some(after) = after {
            query = query.bind(after);
        }
        let ids = query.fetch_all(&mut *conn).await.map_err(store_error)?;
        Ok(ids.into_iter().map(RunId).collect())
    }

    async fn dispatch_summary(
        &self,
        run_id: &RunId,
    ) -> Result<Option<DispatchSummary>, DispatchError> {
        Ok(self
            .read_dispatch_summaries(Some(run_id.0.clone()))
            .await?
            .pop())
    }
}

#[async_trait]
impl awaken_dispatch_contract::SessionRunAdmissionReads for SqliteDispatchStore {
    async fn observe_session_operator_input(
        &self,
        run_id: &RunId,
        message_id: &str,
    ) -> Result<awaken_dispatch_contract::SessionOperatorInputObservation, DispatchError> {
        use sqlx::Connection as _;
        let (_authority, mut conn) = self.with_conn().await?;
        let mut tx = conn.begin().await.map_err(store_error)?;
        let result = observe_operator_input_on_connection(&mut tx, run_id, message_id).await;
        tx.rollback().await.map_err(store_error)?;
        result
    }

    async fn observe_session_resume_input(
        &self,
        run_id: &RunId,
        correlation_id: &str,
        message_id: &str,
    ) -> Result<Option<awaken_dispatch_contract::SessionResumeInputObservation>, DispatchError>
    {
        use sqlx::Connection as _;
        let (_authority, mut conn) = self.with_conn().await?;
        // A deferred read transaction freezes both sides of relay without
        // BEGIN IMMEDIATE or a second writer/claim admission.
        let mut tx = conn.begin().await.map_err(store_error)?;
        let inputs =
            session_resume_inputs_on_connection(&mut tx, run_id, correlation_id, message_id)
                .await?;
        let row = load_run_identity_evidence(&mut tx, NS, run_id).await?;
        let request = decode_live_identity(&row)?;
        if let Some(request) = &request {
            crate::dispatch::validate_observed_dispatch_key(
                run_id,
                &ThreadId(row.try_get("live_thread_id").map_err(store_error)?),
                request,
            )?;
        }
        let observation = crate::dispatch::observed_session_resume_input(
            request,
            run_id,
            correlation_id,
            message_id,
            inputs,
        );
        tx.rollback().await.map_err(store_error)?;
        observation
    }

    async fn observe_session_run_admission(
        &self,
        run_id: &RunId,
    ) -> Result<awaken_dispatch_contract::SessionRunAdmissionObservation, DispatchError> {
        let (_authority, mut conn) = self.with_conn().await?;
        let row = load_run_identity_evidence(&mut conn, NS, run_id).await?;
        decode_admission_observation(run_id, &row)
    }
}

#[async_trait]
impl awaken_dispatch_contract::SessionRunReservations for SqliteDispatchStore {
    async fn adopt_pending_session_run(
        &self,
        expected_original: RunDispatch,
        command_fingerprint: awaken_session_types::SessionRunCommandFingerprint,
        owner: &str,
        lease_ms: u64,
    ) -> Result<Option<RunClaim>, DispatchError> {
        let lease_ms = crate::dispatch::validate_pending_session_run_adoption(
            &expected_original,
            &command_fingerprint,
            owner,
            lease_ms,
        )?;
        let (_authority, mut conn) = self.with_conn().await?;
        let mut tx = immediate(&mut conn).await?;
        let row = sqlx::query("SELECT request, status, lease_epoch, lease_owner, lease_until, cancel_requested, \
             worker_assignment, credential_bindings, credential_receipts, \
             active_attempt_owner, active_attempt_epoch, active_attempt_binding, active_attempt_closing \
             FROM runtime_dispatch WHERE run_id = ?1")
        .bind(&expected_original.run_id().0)
        .fetch_optional(&mut *tx)
        .await
        .map_err(store_error)?;
        let Some(row) = row else {
            tx.commit().await.map_err(store_error)?;
            return Ok(None);
        };
        let stored: RunDispatch =
            serde_json::from_str(&row.try_get::<String, _>("request").map_err(store_error)?)
                .map_err(json_err)?;
        let status: String = row.try_get("status").map_err(store_error)?;
        let epoch: i64 = row.try_get("lease_epoch").map_err(store_error)?;
        let cancelled: i64 = row.try_get("cancel_requested").map_err(store_error)?;
        let lease_owner: Option<String> = row.try_get("lease_owner").map_err(store_error)?;
        let lease_until: Option<i64> = row.try_get("lease_until").map_err(store_error)?;
        let assignment: Option<String> = row.try_get("worker_assignment").map_err(store_error)?;
        let bindings: Option<String> = row.try_get("credential_bindings").map_err(store_error)?;
        let receipts: Option<String> = row.try_get("credential_receipts").map_err(store_error)?;
        let bindings = bindings
            .map(|value| {
                serde_json::from_str::<Vec<AttemptCredentialBinding>>(&value).map_err(json_err)
            })
            .transpose()?
            .unwrap_or_default();
        let receipts = receipts
            .map(|value| {
                serde_json::from_str::<Vec<CredentialRealizationReceipt>>(&value).map_err(json_err)
            })
            .transpose()?
            .unwrap_or_default();
        let physical_owner: Option<String> =
            row.try_get("active_attempt_owner").map_err(store_error)?;
        let physical_epoch: Option<i64> =
            row.try_get("active_attempt_epoch").map_err(store_error)?;
        let physical_binding: Option<String> =
            row.try_get("active_attempt_binding").map_err(store_error)?;
        let closing: i64 = row.try_get("active_attempt_closing").map_err(store_error)?;
        crate::dispatch::observed_physical_attempt_is_present(
            physical_owner.is_some(),
            physical_epoch.is_some(),
            physical_binding.is_some(),
            closing != 0,
        )?;
        let adopted = crate::dispatch::pending_session_run_adoption(
            &stored,
            &expected_original,
            crate::persisted_dispatch_transition(&status, epoch, cancelled != 0)?,
            lease_owner.is_none()
                && lease_until.is_none()
                && assignment.is_none()
                && bindings.is_empty()
                && receipts.is_empty(),
            PhysicalAttemptSlot::from_facts(
                physical_owner.is_some(),
                physical_epoch.is_some(),
                false,
                false,
            ),
            closing != 0,
            command_fingerprint,
        )?;
        let Some((request, next)) = adopted else {
            tx.commit().await.map_err(store_error)?;
            return Ok(None);
        };
        let epoch = durable_i64("dispatch lease epoch", next.lease_epoch)?;
        let deadline = crate::clock::deadline_millis(self.clock.now_ms(), lease_ms);
        sqlx::query(
            "UPDATE runtime_dispatch SET request = ?1, status = 'reservation_running', \
             lease_owner = ?2, lease_until = ?3, lease_epoch = ?4 WHERE run_id = ?5",
        )
        .bind(json(&request)?)
        .bind(owner)
        .bind(crate::clock::db_millis(deadline))
        .bind(epoch)
        .bind(&request.run_id().0)
        .execute(&mut *tx)
        .await
        .map_err(store_error)?;
        tx.commit().await.map_err(store_error)?;
        Ok(Some(RunClaim {
            run_id: request.run_id().clone(),
            owner: owner.to_string(),
            epoch: next.lease_epoch,
        }))
    }

    async fn reserve_session_run(
        &self,
        request: RunDispatch,
        reservation_ttl_ms: u64,
    ) -> Result<SessionRunReservationOutcome, DispatchError> {
        let (request, reservation_ttl_ms) =
            validate_session_run_reservation_request(request, reservation_ttl_ms)?;
        let deadline = crate::clock::deadline_millis(self.clock.now_ms(), reservation_ttl_ms);
        let (_authority, mut conn) = self.with_conn().await?;
        let p = NS;
        let mut tx = immediate(&mut conn).await?;
        let evidence = load_run_identity_evidence(&mut tx, p, request.run_id()).await?;
        if evidence
            .try_get::<Option<String>, _>("live_run_id")
            .map_err(store_error)?
            .is_some()
        {
            let status: String = evidence.try_get("status").map_err(store_error)?;
            let stored = decode_live_dispatch(&evidence)?;
            let state = DispatchState::from_db(&status).ok_or_else(|| {
                DispatchError::Rejected(format!("unknown persisted dispatch state `{status}`"))
            })?;
            let outcome = classify_live_session_run_reservation(&stored, state, &request);
            tx.commit().await.map_err(store_error)?;
            return Ok(outcome);
        }
        let completed = decode_completed_identity(&evidence)?;
        if let Some(request_fingerprint) = completed {
            let outcome = classify_completed_session_run_reservation(
                request_fingerprint.as_deref(),
                &request,
            );
            tx.commit().await.map_err(store_error)?;
            return Ok(outcome);
        } else {
            let options = SubmitOptions {
                supersede: request.session_run_replacement.supersedes_prior(),
                ..Default::default()
            };
            insert_dispatch_with_state(
                &mut tx,
                p,
                &request,
                &options,
                "reserved",
                Some(crate::clock::db_millis(deadline)),
            )
            .await?;
        }
        tx.commit().await.map_err(store_error)?;
        Ok(SessionRunReservationOutcome::Reserved)
    }

    async fn activate_session_run_reservation(
        &self,
        run_id: &RunId,
        session_thread_id: &ThreadId,
        session_activity_epoch: u64,
    ) -> Result<SessionRunReservationActivation, DispatchError> {
        let run_id = run_id.clone();
        let session_thread_id = session_thread_id.clone();
        let (_authority, mut conn) = self.with_conn().await?;
        let mut tx = immediate(&mut conn).await?;
        let current: Option<(String, String, i64, i64)> = sqlx::query_as(
            "SELECT status, request, lease_epoch, cancel_requested \
             FROM runtime_dispatch WHERE run_id = ?1",
        )
        .bind(&run_id.0)
        .fetch_optional(&mut *tx)
        .await
        .map_err(store_error)?;
        let Some((status, request_json, lease_epoch, cancellation_requested)) = current else {
            let completed =
                sqlx::query("SELECT 1 FROM runtime_dispatch_completion WHERE run_id = ?1")
                    .bind(&run_id.0)
                    .fetch_optional(&mut *tx)
                    .await
                    .map_err(store_error)?
                    .is_some();
            let outcome = classify_session_run_reservation_activation(
                None,
                completed,
                &session_thread_id,
                session_activity_epoch,
            )?
            .expect("missing reservation always has a closed outcome");
            tx.commit().await.map_err(store_error)?;
            return Ok(outcome);
        };
        let mut request: RunDispatch = serde_json::from_str(&request_json).map_err(json_err)?;
        let state = DispatchState::from_db(&status).ok_or_else(|| {
            DispatchError::Rejected(format!("unknown persisted dispatch state `{status}`"))
        })?;
        let classified = classify_session_run_reservation_activation(
            Some((&request, state)),
            false,
            &session_thread_id,
            session_activity_epoch,
        )?;
        let outcome = if let Some(outcome) = classified {
            outcome
        } else {
            let next = crate::persisted_dispatch_transition(
                &status,
                lease_epoch,
                cancellation_requested != 0,
            )?
            .activate_reservation()
            .expect("the reservation classifier admitted only Reserved");
            request.session_activity_epoch = Some(session_activity_epoch);
            let changed = sqlx::query(
                "UPDATE runtime_dispatch SET request = ?1, status = ?3, \
                 lease_owner = NULL, lease_until = NULL WHERE run_id = ?2 \
                 AND status = 'reserved'",
            )
            .bind(json(&request)?)
            .bind(&run_id.0)
            .bind(crate::dispatch_state_db(next.state))
            .execute(&mut *tx)
            .await
            .map_err(store_error)?
            .rows_affected();
            if changed == 1 {
                SessionRunReservationActivation::Activated
            } else {
                SessionRunReservationActivation::RecoveryClaimed
            }
        };
        tx.commit().await.map_err(store_error)?;
        Ok(outcome)
    }

    async fn reject_session_run_reservation(&self, run_id: &RunId) -> Result<bool, DispatchError> {
        let run_id = run_id.clone();
        let (_authority, mut conn) = self.with_conn().await?;
        let mut tx = immediate(&mut conn).await?;
        let current: Option<(String, i64, i64)> = sqlx::query_as(
            "SELECT status, lease_epoch, cancel_requested FROM runtime_dispatch \
             WHERE run_id = ?1",
        )
        .bind(&run_id.0)
        .fetch_optional(&mut *tx)
        .await
        .map_err(store_error)?;
        let removable = if let Some((status, lease_epoch, cancellation_requested)) = current {
            matches!(
                crate::persisted_dispatch_transition(
                    &status,
                    lease_epoch,
                    cancellation_requested != 0,
                )?
                .reject_reservation(),
                awaken_dispatch_contract::GuardedTransition::Removed
            )
        } else {
            false
        };
        if !removable {
            tx.commit().await.map_err(store_error)?;
            return Ok(false);
        }
        let changed =
            sqlx::query("DELETE FROM runtime_dispatch WHERE run_id = ?1 AND status = 'reserved'")
                .bind(&run_id.0)
                .execute(&mut *tx)
                .await
                .map_err(store_error)?
                .rows_affected();
        if changed == 1 {
            sqlx::query("DELETE FROM runtime_pending WHERE run_id = ?1")
                .bind(&run_id.0)
                .execute(&mut *tx)
                .await
                .map_err(store_error)?;
        }
        tx.commit().await.map_err(store_error)?;
        Ok(changed == 1)
    }

    async fn enqueue_session_child(
        &self,
        request: RunDispatch,
        admission: SessionChildAdmission,
    ) -> Result<(), DispatchError> {
        let (_authority, mut conn) = self.with_conn().await?;
        let p = NS;
        let mut tx = immediate(&mut conn).await?;
        if exact_run_replay(&mut tx, p, &request).await? {
            tx.commit().await.map_err(store_error)?;
            return Ok(());
        }
        let parent = session_child_parent(&request)?.clone();
        ensure_session_child_capacity(
            &request,
            &admission,
            known_session_child_threads(&mut tx, p, &parent).await?,
        )?;
        insert_new_dispatch(&mut tx, p, &request, &SubmitOptions::default()).await?;
        tx.commit().await.map_err(store_error)?;
        Ok(())
    }
}

#[async_trait::async_trait]
impl awaken_dispatch_contract::SessionReservationAuthority for SqliteDispatchStore {
    async fn lock_session_run_reservation_epoch(
        &self,
        claim: &RunClaim,
    ) -> Result<Option<CommitEpochGuard>, DispatchError> {
        self.lock_claim_epoch_in_status(claim, "reservation_running")
            .await
    }
}

#[async_trait]
impl awaken_dispatch_contract::DispatchControlClaims for SqliteDispatchStore {
    async fn claim_placed(
        &self,
        requester: &WorkerSnapshot,
        workers: Vec<WorkerSnapshot>,
        policy: Arc<dyn PlacementPolicy>,
        lease_ms: u64,
    ) -> Result<Option<Claimed>, DispatchError> {
        let now_ms = self.clock.now_ms();
        let requester = requester.clone();
        let (_authority, mut conn) = self.with_conn().await?;
        let p = NS;
        let mut tx = immediate(&mut conn).await?;
        refuse_untrustworthy_expired_leases(&mut tx, p, now_ms).await?;
        let thread_available = thread_available_for_claim(p);
        // Only a due closed Delivery wakes an awaiting Run, as every other
        // claim kernel; queued Operator input is read by its boundary owner.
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
        let capabilities = installed_worker_credential_capabilities(&requester)?;
        let selected = {
            // Only fixed runtime identifiers and closed thread/peer predicates
            // form SQL text. Time and worker facts never enter that text.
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
                    .worker_codec_admission(Some(&requester.manifest))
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
                    || (policy_selects_requester(
                        &request,
                        policy.as_ref(),
                        DispatchPlacement {
                            recovered: status == "running",
                            previous: previous.as_ref(),
                            sandbox_bound: sandbox.is_some(),
                            requester: &requester.identity,
                            workers: &workers,
                            now_ms,
                        },
                    )? && credentials_admitted)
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
            &requester.identity.lease_owner(),
            lease_ms,
            now_ms,
            Some(&requester),
            &capabilities,
        )
        .await?;
        tx.commit().await.map_err(store_error)?;
        Ok(claimed)
    }

    async fn claim_for_terminal_recovery(
        &self,
        requested_run: &RunId,
        owner: &str,
        lease_ms: u64,
    ) -> Result<Option<Claimed>, DispatchError> {
        let now_ms = self.clock.now_ms();
        let requested_run = requested_run.0.clone();
        let owner = owner.to_string();
        let (_authority, mut conn) = self.with_conn().await?;
        let mut tx = immediate(&mut conn).await?;
        let claimed = claim_exact_transaction_with_mode(
            &mut tx,
            &requested_run,
            &owner,
            lease_ms,
            now_ms,
            None,
            &Default::default(),
            ExactClaimMode::TerminalRecovery,
        )
        .await?;
        tx.commit().await.map_err(store_error)?;
        Ok(claimed)
    }
}

async fn observe_operator_input_on_connection(
    connection: &mut SqliteConnection,
    run_id: &RunId,
    message_id: &str,
) -> Result<awaken_dispatch_contract::SessionOperatorInputObservation, DispatchError> {
    let row = load_run_identity_evidence(&mut *connection, NS, run_id).await?;
    let source = decode_admission_observation(run_id, &row)?;
    let staged = sqlx::query_scalar::<_, String>(sqlx::AssertSqlSafe(format!(
        "SELECT payload FROM {NS}_outbox WHERE message_id = ?1"
    )))
    .bind(message_id)
    .fetch_all(&mut *connection)
    .await
    .map_err(store_error)?
    .into_iter()
    .map(|json| serde_json::from_str::<PendingInput>(&json).map_err(json_err))
    .collect::<Result<Vec<_>, _>>()?;
    let materialized = load_pending_input(&mut *connection, NS, message_id)
        .await?
        .into_iter()
        .collect();
    crate::operator_input::observe_operator_input(run_id, message_id, source, staged, materialized)
}

async fn physical_attempt_on_connection(
    connection: &mut SqliteConnection,
    run_id: &RunId,
) -> Result<Option<PhysicalAttempt>, DispatchError> {
    let p = NS;
    let row: Option<crate::dispatch::PhysicalAttemptStorageRow<String>> =
            sqlx::query_as(sqlx::AssertSqlSafe(format!(
                "SELECT active_attempt_owner, active_attempt_epoch, active_attempt_binding, request, active_attempt_closing FROM {p}_dispatch WHERE run_id = ?1"
            )))
            .bind(&run_id.0)
            .fetch_optional(&mut *connection)
            .await
            .map_err(store_error)?;
    let Some((owner, epoch, binding, request_json, closing)) = row else {
        return Ok(None);
    };
    let request: RunDispatch = serde_json::from_str(&request_json).map_err(json_err)?;
    crate::dispatch::decode_physical_attempt(
        run_id,
        owner,
        epoch.map(crate::stored_claim_epoch).transpose()?,
        binding,
        closing,
    )
    .map(|attempt| {
        attempt.map(|mut attempt| {
            attempt.thread_id = Some(request.thread_id().clone());
            attempt.session_thread_id = request.session_thread_id.clone();
            attempt
        })
    })
}
