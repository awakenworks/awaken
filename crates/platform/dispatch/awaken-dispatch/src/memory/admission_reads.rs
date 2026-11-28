// @formal surface requirement=dispatch.durable_ingress.claim_and_delivery
// @formal reason: Static owner: the original Memory SessionRunAdmissionReads adapter, under one State
// @formal reason: mutex. Dynamic reads retain exact Run/operation and original Outbox versus Inbox
// @formal reason: locations, delegating full-payload equality to the shared intake owner. Reads never
// @formal reason: mutate, consume or declare Applied. Backend conformance is executable evidence;
// @formal reason: this requirement classification does not claim direct proof of storage or serde.
#[cfg_attr(not(test), expect(clippy::wildcard_imports))]
use super::*;

pub(super) fn observe_source(
    state: &State,
    run_id: &RunId,
) -> Result<awaken_dispatch_contract::SessionRunAdmissionObservation, DispatchError> {
    use awaken_dispatch_contract::SessionRunAdmissionObservation;
    let (live, completed) = stored_run_evidence(state, run_id);
    if let Some(row) = live {
        crate::dispatch::validate_observed_dispatch_key(
            run_id,
            row.request.thread_id(),
            &row.request,
        )?;
        return Ok(SessionRunAdmissionObservation::Live(Box::new(
            row.request.clone(),
        )));
    }
    Ok(
        completed.map_or(SessionRunAdmissionObservation::Missing, |row| {
            SessionRunAdmissionObservation::Completed {
                completion: row.receipt.clone(),
                retained_request: row
                    .retained_request
                    .as_ref()
                    .map(|request| {
                        crate::dispatch::validate_retained_completion_request(
                            &row.receipt,
                            request,
                        )?;
                        Ok(request.clone())
                    })
                    .transpose(),
            }
        }),
    )
}

#[async_trait]
impl awaken_dispatch_contract::SessionRunAdmissionReads for MemoryDispatchStore {
    async fn observe_session_operator_input(
        &self,
        run_id: &RunId,
        message_id: &str,
    ) -> Result<awaken_dispatch_contract::SessionOperatorInputObservation, DispatchError> {
        let state = lock(&self.state)?;
        observe_operator_in_state(&state, run_id, message_id)
    }

    async fn observe_session_resume_input(
        &self,
        run_id: &RunId,
        correlation_id: &str,
        message_id: &str,
    ) -> Result<Option<awaken_dispatch_contract::SessionResumeInputObservation>, DispatchError>
    {
        let state = lock(&self.state)?;
        let inputs = state
            .outbox
            .iter()
            .chain(state.pending.iter().map(|record| &record.input))
            .filter(|input| {
                input.message_id == message_id
                    || (input.run_id == *run_id
                        && input
                            .delivery()
                            .is_ok_and(|delivery| delivery.correlation_id == correlation_id))
            })
            .cloned()
            .collect();
        crate::dispatch::observed_session_resume_input(
            state.rows.get(run_id).map(|row| row.request.clone()),
            run_id,
            correlation_id,
            message_id,
            inputs,
        )
    }

    async fn observe_session_run_admission(
        &self,
        run_id: &RunId,
    ) -> Result<awaken_dispatch_contract::SessionRunAdmissionObservation, DispatchError> {
        let state = lock(&self.state)?;
        observe_source(&state, run_id)
    }
}

pub(super) fn observe_operator_in_state(
    state: &State,
    run_id: &RunId,
    message_id: &str,
) -> Result<awaken_dispatch_contract::SessionOperatorInputObservation, DispatchError> {
    let source = observe_source(state, run_id)?;
    let staged = state
        .outbox
        .iter()
        .filter(|input| input.message_id == message_id)
        .cloned()
        .collect();
    let materialized = state
        .pending
        .iter()
        .filter(|row| row.input.message_id == message_id)
        .map(|row| row.input.clone())
        .collect();
    crate::operator_input::observe_operator_input(run_id, message_id, source, staged, materialized)
}
