// @formal surface requirement=dispatch.durable_ingress.claim_and_delivery
// @formal reason: Transient signed-recovery evidence joins the original SDK prefix kernel;
// @formal reason: it persists no queue/Root state and cannot grant physical execution authority.
//! Explicit operator selection on the existing claim-fenced recovery transport.
use crate::{DispatchError, PendingInput, PendingInputPayload};
use awaken_agent_contract::agent::operator_input::{
    OperatorInputEnvelope, OperatorInputPrefix, operator_input_prefix,
};
use awaken_agent_contract::thread::read::recovery::RunRecoverySnapshot;
use awaken_agent_contract::{RunId, ThreadId};
use serde::{Deserialize, Serialize};

/// Required wrapper distinguishes selected evidence from an old server's plain
/// snapshot response. The SDK snapshot remains the immutable Thread prefix.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OperatorInputRecovery {
    pub snapshot: RunRecoverySnapshot,
    pub accepted: Vec<OperatorInputEnvelope>,
    pub staged: Vec<PendingInput>,
    pub materialized: Vec<PendingInput>,
}
impl OperatorInputRecovery {
    /// Join source-checked queue observations with the exact accepted Root and
    /// complete immutable Thread prefix. This grants no execution authority.
    pub fn from_observations(
        request: &crate::RunDispatch,
        snapshot: RunRecoverySnapshot,
        accepted: Vec<OperatorInputEnvelope>,
        observations: Vec<crate::SessionOperatorInputObservation>,
    ) -> Result<Self, DispatchError> {
        let mut staged = Vec::new();
        let mut materialized = Vec::new();
        for observed in observations {
            if !matches!(&observed.source, crate::SessionRunAdmissionObservation::Live(actual) if actual.as_ref() == request)
            {
                return Err(DispatchError::Conflict(
                    "operator queue source changed from its guarded Run".into(),
                ));
            }
            staged.extend(observed.staged);
            materialized.extend(observed.materialized);
        }
        let recovery = Self {
            snapshot,
            accepted,
            staged,
            materialized,
        };
        recovery.prefix(request.run_id(), request.thread_id())?;
        Ok(recovery)
    }

    /// Both local and signed remote adapters use this exact decoder and shared
    /// full-body/order join; queue location alone never fabricates application.
    pub fn prefix(
        &self,
        run: &RunId,
        thread: &ThreadId,
    ) -> Result<OperatorInputPrefix, DispatchError> {
        if &self.snapshot.claimed_run_id != run || &self.snapshot.thread_id != thread {
            return Err(DispatchError::Conflict(
                "operator recovery has another Run/Thread".into(),
            ));
        }
        let decode = |inputs: &[PendingInput]| {
            inputs
                .iter()
                .map(|pending| {
                    pending.validate()?;
                    let PendingInputPayload::Operator { position, input } = &pending.payload else {
                        return Err(DispatchError::Conflict(
                            "operator recovery contained a Delivery".into(),
                        ));
                    };
                    Ok(OperatorInputEnvelope {
                        operation_id: pending.message_id.clone(),
                        run_id: pending.run_id.clone(),
                        thread_id: pending.thread_id.clone(),
                        position: *position,
                        input: input.clone(),
                    })
                })
                .collect::<Result<Vec<_>, DispatchError>>()
        };
        let applied = self
            .snapshot
            .applied_operator_inputs(run)
            .map_err(|error| DispatchError::Unavailable(error.to_string()))?;
        for input in &self.accepted {
            // A matching/orphan Message cannot be folded again as if its audit
            // were absent; the complete original read owner checks that join.
            self.snapshot
                .operator_input_resolution(input)
                .map_err(|error| DispatchError::Unavailable(error.to_string()))?;
        }
        operator_input_prefix(
            run,
            thread,
            &self.accepted,
            &decode(&self.staged)?,
            &decode(&self.materialized)?,
            &applied,
        )
        .map_err(|error| DispatchError::Unavailable(error.to_string()))
    }
}
