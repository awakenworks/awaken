// @formal surface obligation=ingress.pending_input_exactly_once
// @formal surface obligation=run_ingress.dispatch_transition_is_claim_fenced_exact_terminal_and_cancel_absorbing
// @formal reason: In-memory Outbox projection mutates the parent MemoryDispatchStore under its single
// @formal reason: transaction mutex and reuses canonical Run identity and pending-input idempotency.
//! Atomic outbox relay operations for the in-memory Dispatch aggregate.
//!
//! The parent module still owns the one mutex-backed state and validation
//! helpers. This module is only the `Outbox` port projection over that authority.

#[cfg_attr(not(test), expect(clippy::wildcard_imports))]
use super::*;

#[async_trait]
impl Outbox for MemoryDispatchStore {
    async fn stage(&self, input: PendingInput) -> Result<bool, DispatchError> {
        let mut state = lock(&self.state)?;
        let input = normalize_pending_millis(input);
        input.validate()?;
        if let Some(existing) = state
            .outbox
            .iter()
            .find(|i| i.message_id == input.message_id)
        {
            return if existing == &input {
                Ok(false)
            } else {
                Err(DispatchError::Conflict(format!(
                    "idempotency key `{}` was reused with another outbox payload",
                    input.message_id
                )))
            };
        }
        state.outbox.push(input);
        Ok(true)
    }

    async fn relay(&self) -> Result<usize, DispatchError> {
        let mut state = lock(&self.state)?;
        // Validate the whole in-memory transaction before moving anything: an
        // outbox retry may match an existing pending row exactly, but the same
        // id with another payload is corruption and must leave the outbox intact.
        for input in &state.outbox {
            if let Some(existing) = state
                .pending
                .iter()
                .find(|pending| pending.input.message_id == input.message_id)
                && existing.input != *input
            {
                return Err(DispatchError::Conflict(format!(
                    "idempotency key `{}` was reused with another relayed payload",
                    input.message_id
                )));
            }
        }
        // Preserve this owner's pre-validation law for definite conflicts.
        // Unknown operator source alone is deferred per message below, so an
        // independent Session's ordinary delivery can still make progress.
        for input in &state.outbox {
            if !input.is_delivery() {
                let source = super::admission_reads::observe_source(&state, &input.run_id)?;
                if let Err(error) = crate::operator_input::operator_append(input, &source)
                    && !matches!(error, DispatchError::Unavailable(_))
                {
                    return Err(error);
                }
            }
        }
        let staged = std::mem::take(&mut state.outbox);
        let mut relayed = 0;
        let mut deferred = None;
        for input in staged {
            if !input.is_delivery() {
                let plan = super::admission_reads::observe_source(&state, &input.run_id)
                    .and_then(|source| crate::operator_input::operator_append(&input, &source));
                match plan {
                    Ok(crate::operator_input::OperatorAppend::Completed) => {
                        relayed += 1;
                        continue;
                    }
                    Ok(crate::operator_input::OperatorAppend::Append) => {}
                    Err(error) => {
                        state.outbox.push(input);
                        deferred.get_or_insert(error);
                        continue;
                    }
                }
            }
            // Idempotent target append: skip a message already pending.
            if !state
                .pending
                .iter()
                .any(|p| p.input.message_id == input.message_id)
            {
                append_pending(&mut state, input)?;
            }
            relayed += 1;
        }
        deferred.map_or(Ok(relayed), Err)
    }
}

#[async_trait]
impl awaken_dispatch_contract::SessionContinuationOutbox for MemoryDispatchStore {
    async fn stage_session_resume(
        &self,
        input: PendingInput,
        session_thread_id: &ThreadId,
        prior_session_activity_epoch: Option<u64>,
        session_activity_epoch: Option<u64>,
    ) -> Result<bool, DispatchError> {
        let mut state = lock(&self.state)?;
        let input = normalize_pending_millis(input);
        let row = state.rows.get(&input.run_id).ok_or_else(|| {
            DispatchError::Rejected(format!(
                "Session resume Run `{}` was not found",
                input.run_id.0
            ))
        })?;
        validate_session_resume_target(
            &row.request,
            &input,
            session_thread_id,
            prior_session_activity_epoch,
            session_activity_epoch,
        )?;
        let current_epoch = row.request.session_activity_epoch;
        let accepts_new_resume = !row.cancellation_requested
            && matches!(
                (row.state, row.lease.is_some()),
                (DispatchState::Pending | DispatchState::Awaiting, false)
                    | (DispatchState::Leased, true)
            );
        let exact = validate_session_resume_evidence(
            &input,
            state
                .outbox
                .iter()
                .chain(state.pending.iter().map(|pending| &pending.input)),
        )?;
        if !validate_session_resume_activity_transition(
            current_epoch,
            prior_session_activity_epoch,
            session_activity_epoch,
            exact,
        )? {
            return Ok(false);
        }
        if !accepts_new_resume {
            return Err(DispatchError::Rejected(
                "Session resume requires a Pending, Awaiting, or currently Leased dispatch"
                    .to_string(),
            ));
        }
        state
            .rows
            .get_mut(&input.run_id)
            .expect("validated dispatch row remains under the transaction mutex")
            .request
            .session_activity_epoch = session_activity_epoch;
        state.outbox.push(input);
        Ok(true)
    }

    async fn relay_and_enqueue(
        &self,
        input: PendingInput,
        request: RunDispatch,
        admission: ContinuationAdmission,
    ) -> Result<(), DispatchError> {
        let mut state = lock(&self.state)?;
        let message_id = input.message_id.clone();
        // Canonical Run identity is checked first so a conflicting retry cannot
        // consume or alter the independently durable report.
        let replay = known_run_identity(&state, &request)?;
        let position = state
            .outbox
            .iter()
            .position(|candidate| candidate.message_id == message_id);
        let existing = position
            .map(|position| state.outbox[position].clone())
            .or_else(|| {
                state
                    .pending
                    .iter()
                    .find(|pending| pending.input.message_id == message_id)
                    .map(|pending| pending.input.clone())
            });
        if existing.as_ref().is_some_and(|existing| existing != &input) {
            return Err(DispatchError::Conflict(format!(
                "idempotency key `{message_id}` was reused with another continuation payload"
            )));
        }
        validate_outbox_continuation(&input, &request, &admission)?;
        if replay {
            if let Some(position) = position {
                state.outbox.remove(position);
            }
            return Ok(());
        }

        // The in-memory mutex is the transaction boundary. Validate pending
        // idempotency before enqueue so every remaining step is infallible and
        // an error cannot expose a half-applied state.
        if let Some(existing) = state
            .pending
            .iter()
            .find(|pending| pending.input.message_id == input.message_id)
            && existing.input != input
        {
            return Err(DispatchError::Conflict(format!(
                "idempotency key `{}` was reused with another pending-input payload",
                input.message_id
            )));
        }
        if let ContinuationAdmission::SessionChild(policy) = &admission {
            let parent = session_child_parent(&request)?.clone();
            ensure_session_child_capacity(
                &request,
                policy,
                known_session_child_threads(&state, &parent),
            )?;
        }
        enqueue_with_local(&mut state, request, SubmitOptions::default())?;
        append_pending(&mut state, input)?;
        if let Some(position) = position {
            state.outbox.remove(position);
        }
        Ok(())
    }
}
