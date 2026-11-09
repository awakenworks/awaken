// @formal surface requirement=worker.remote_execution.remote_protocol
// @formal reason: Closed transport DTOs only; the existing handlers retain authorization and effects.
//! Closed HTTP request DTOs for Worker Session control. No realization policy or effects.
use awaken_dispatch::{RunClaim, WorkerIdentity};
use serde::Deserialize;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct SessionResumeReq {
    #[serde(default)]
    pub(super) observe_remote_reattachment: bool,
    pub(super) claim: RunClaim,
    pub(super) identity: WorkerIdentity,
    pub(super) session_id: String,
    pub(super) session_work_authority:
        Option<awaken_session_application_contract::SessionWorkAuthorityReceipt>,
    pub(super) continuation:
        Option<awaken_session_configuration_contract::resource::SessionRealizationLease>,
}

impl SessionResumeReq {
    pub(super) fn resume_command(
        &self,
        realization_expiry: u64,
        registry_expiry: u64,
    ) -> crate::WorkerSessionResumeCommand {
        crate::WorkerSessionResumeCommand {
            claim: self.claim.clone(),
            session_id: awaken_session_types::SessionId::from(&self.session_id),
            work_authority: self.session_work_authority.clone(),
            continuation: self.continuation.clone(),
            target: awaken_session_execution_contract::SessionRealizationTarget {
                owner: self.identity.worker_id.clone(),
                runtime_incarnation: self.identity.lease_owner(),
                lease_expires_at_unix_ms: realization_expiry,
                // Work retirement may have closed the predecessor in this
                // process. The root checks whether the new claim can take over.
                reassign_existing_lease: self.continuation.is_none(),
            },
            registry_expires_at_unix_ms: registry_expiry,
        }
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct SessionCleanupPollReq {
    pub(super) identity: WorkerIdentity,
    pub(super) session_id: String,
    pub(super) lease: awaken_session_configuration_contract::resource::SessionRealizationLease,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct SessionCleanupClaimNextReq {
    pub(super) identity: WorkerIdentity,
    pub(super) target: awaken_session_execution_contract::SessionRealizationTarget,
    pub(super) sweep_cursor_version: u8,
    #[serde(default)]
    pub(super) after_session_id: Option<awaken_session_types::SessionId>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct SessionPreparationClaimNextReq {
    pub(super) identity: WorkerIdentity,
    pub(super) target: awaken_session_execution_contract::SessionRealizationTarget,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct SessionCleanupPreparationRecordReq {
    pub(super) identity: WorkerIdentity,
    pub(super) lease: awaken_session_configuration_contract::resource::SessionRealizationLease,
    pub(super) preparation: awaken_session_contract::SessionCleanupPreparation,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct SessionCleanupPreparationAuthorizeReq {
    pub(super) identity: WorkerIdentity,
    pub(super) effect: awaken_session_contract::SessionTerminalCleanupEffect,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct SessionCleanupDisposalAuthorizeReq {
    pub(super) identity: WorkerIdentity,
    pub(super) effect: awaken_session_contract::SessionTerminalCleanupDisposalEffect,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct SessionCleanupDisposalRecordReq {
    pub(super) identity: WorkerIdentity,
    pub(super) lease: awaken_session_configuration_contract::resource::SessionRealizationLease,
    pub(super) receipt: awaken_session_contract::SessionCleanupDisposalReceipt,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct SessionRealizationReq<T> {
    pub(super) identity: WorkerIdentity,
    pub(super) command: T,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct SessionEnvironmentIntentReq {
    pub(super) identity: WorkerIdentity,
    pub(super) intent: awaken_session_contract::SessionEnvironmentEffectIntent,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct SessionEnvironmentReceiptReq {
    pub(super) identity: WorkerIdentity,
    pub(super) receipt: awaken_session_contract::SessionEnvironmentReceipt,
}
