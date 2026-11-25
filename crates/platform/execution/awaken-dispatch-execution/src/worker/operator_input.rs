// @formal surface requirement=dispatch.durable_ingress.claim_and_delivery
// @formal reason: The original Worker installs a reader only after actual physical admission;
// @formal reason: local and signed transport selections join the same guard/prefix kernel.
//! One attempt's durable-input read adapter, not a second Session/query service.
use crate::{DispatchError, LocalWorkerDispatch, SessionRunAdmissionObserver};
use awaken_agent_contract::agent::operator_input::DurableInput;
use awaken_agent_contract::agent::operator_input::OperatorInputPrefix;
use awaken_agent_contract::{RunId, ThreadId};
use awaken_dispatch_contract::dispatch::AttemptExecutionBinding;
use awaken_dispatch_contract::{ClaimedCheckpointTransport, RunDispatch};
use awaken_runtime_contract::operator_input::{OperatorInputReadError, OperatorInputReader};
use awaken_time::WallClock;
use awaken_worker_contract::RunClaim;
use std::sync::Arc;

mod local;

pub(super) enum ReadSource {
    Local {
        dispatch: Arc<dyn LocalWorkerDispatch>,
        observer: Arc<dyn SessionRunAdmissionObserver>,
        binding: AttemptExecutionBinding,
    },
    Remote(Arc<dyn ClaimedCheckpointTransport>),
}
pub(super) struct ClaimBoundOperatorInputReader {
    source: ReadSource,
    claim: RunClaim,
    request: RunDispatch,
    work: Option<awaken_session_application_contract::SessionWorkAuthorityReceipt>,
    clock: Arc<dyn WallClock>,
}
pub(super) fn transport(error: DispatchError) -> OperatorInputReadError {
    match error {
        DispatchError::Conflict(_) => OperatorInputReadError::Fenced,
        other => OperatorInputReadError::ClaimReadFailed(other.to_string()),
    }
}

impl ClaimBoundOperatorInputReader {
    /// Prepare this reader from original selected ports and frozen attempt
    /// facts before physical entry. No Worker facade/state is retained here.
    pub(super) fn prepare<'a>(
        request: &'a RunDispatch,
        claim: RunClaim,
        work: Option<awaken_session_application_contract::SessionWorkAuthorityReceipt>,
        source: Result<ReadSource, OperatorInputReadError>,
        clock: Arc<dyn WallClock>,
        context: &'a awaken_runtime_contract::RuntimeRunContext,
    ) -> super::ClaimFuture<'a, Option<Arc<dyn OperatorInputReader>>> {
        Box::pin(async move {
            if request.durable_operator_boundary() == DurableInput::Unsupported {
                return Ok(None);
            }
            let source = match source {
                Ok(source) => source,
                Err(error) => {
                    return Err(crate::Error::Execution(
                        awaken_runtime_contract::operator_input::operator_input_failure(
                            context, error,
                        )
                        .await,
                    ));
                }
            };
            let mut work = work;
            if request.requires_session_work_authority() && work.is_none() {
                let acquired = match &source {
                    ReadSource::Local {
                        dispatch, observer, ..
                    } => {
                        local::acquire_local_work_before_entry(
                            dispatch,
                            observer,
                            request,
                            &claim,
                            clock.as_ref(),
                        )
                        .await
                    }
                    ReadSource::Remote(_) => Err(OperatorInputReadError::MissingWorkAuthority),
                };
                work = Some(match acquired {
                    Ok(receipt) => receipt,
                    Err(error) => {
                        return Err(crate::Error::Execution(
                            awaken_runtime_contract::operator_input::operator_input_failure(
                                context, error,
                            )
                            .await,
                        ));
                    }
                });
            }
            Ok(Some(Arc::new(ClaimBoundOperatorInputReader {
                source,
                claim,
                request: request.clone(),
                work,
                clock,
            }) as Arc<dyn OperatorInputReader>))
        })
    }
}

#[async_trait::async_trait]
impl OperatorInputReader for ClaimBoundOperatorInputReader {
    async fn read(
        &self,
        run: &RunId,
        thread: &ThreadId,
    ) -> Result<OperatorInputPrefix, OperatorInputReadError> {
        if run != self.request.run_id()
            || thread != self.request.thread_id()
            || run != &self.claim.run_id
        {
            return Err(OperatorInputReadError::Fenced);
        }
        let evidence = match &self.source {
            ReadSource::Remote(source) => source
                .load_operator_input(&self.claim, self.work.as_ref(), None)
                .await
                .map_err(transport)?,
            ReadSource::Local {
                dispatch,
                observer,
                binding,
            } => {
                local::read_local(
                    dispatch,
                    observer,
                    binding,
                    &self.claim,
                    &self.request,
                    self.work.as_ref(),
                    self.clock.as_ref(),
                    run,
                    thread,
                )
                .await?
            }
        };
        evidence
            .prefix(run, thread)
            .map_err(|error| OperatorInputReadError::PrefixObservationFailed(error.to_string()))
    }
}
