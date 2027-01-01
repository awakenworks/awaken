// @formal surface requirement=session.lifecycle.session_state
// @formal reason: Serves the Worker terminal-cleanup control roles by forwarding each step to its
// @formal reason: root-derived claim, authorization or receipt owner in this component's modules.
//! Terminal cleanup of a terminal Session: the one durable cleanup operation
//! the Session aggregate owns, scheduled from this application.
//!
//! One use case: release everything a terminal Session still holds. The
//! co-located drive runs the canonical terminal cleanup driver for a local
//! Session; a Worker-owned Session is claimed by an external Worker through
//! the control roles implemented here, and every preparation, disposal and
//! Repository publication outcome is recorded through the Session root CAS.
//! The aggregate decides each step; this component orders reads, decisions,
//! effects and commits and holds no cleanup state of its own.

use std::sync::Arc;

use awaken_session_configuration_contract::resource::SessionRealizationLease;
use awaken_session_execution_contract::{
    ChildRunCoordination, SessionCoordinationReads, SessionDispatchRetirement,
};
use awaken_session_execution_contract::{
    SessionRealizationControlFailure, SessionTerminalCleanupAssignment,
};
use awaken_time::WallClockExt as _;

use crate::realization::unavailable;

mod claims;
mod local_drive;
mod records;

pub struct SessionTerminalCleanups {
    mutations: Arc<crate::SessionMutations>,
    clock: Arc<dyn awaken_time::WallClock>,
    queries: Arc<crate::SessionQueries>,
    lifecycle: Arc<crate::SessionLifecycle>,
    resource_references: Arc<crate::SessionResourceReferences>,
    repository_participants: Arc<crate::SessionRepositoryParticipants>,
    work_assignments: Arc<crate::SessionWorkAssignments>,
    realizations: Arc<crate::SessionRealizations>,
    executable_projections: crate::ExecutableProjections,
    execution_admission: Arc<crate::SessionExecutionAdmission>,
    placement: awaken_session_execution_contract::SessionPlacementRoles,
    coordination: Arc<dyn ChildRunCoordination>,
    coordination_reads: Arc<dyn SessionCoordinationReads>,
    dispatch_retirement: Option<Arc<dyn SessionDispatchRetirement>>,
}

/// The collaborators one [`SessionTerminalCleanups`] is built from.
pub(crate) struct SessionTerminalCleanupCollaborators {
    pub(crate) mutations: Arc<crate::SessionMutations>,
    pub(crate) clock: Arc<dyn awaken_time::WallClock>,
    pub(crate) queries: Arc<crate::SessionQueries>,
    pub(crate) lifecycle: Arc<crate::SessionLifecycle>,
    pub(crate) resource_references: Arc<crate::SessionResourceReferences>,
    pub(crate) repository_participants: Arc<crate::SessionRepositoryParticipants>,
    pub(crate) work_assignments: Arc<crate::SessionWorkAssignments>,
    pub(crate) realizations: Arc<crate::SessionRealizations>,
    pub(crate) executable_projections: crate::ExecutableProjections,
    pub(crate) execution_admission: Arc<crate::SessionExecutionAdmission>,
    pub(crate) runtime: crate::SessionExecutionRoles,
}

impl SessionTerminalCleanups {
    pub(crate) fn new(collaborators: SessionTerminalCleanupCollaborators) -> Self {
        let SessionTerminalCleanupCollaborators {
            mutations,
            clock,
            queries,
            lifecycle,
            resource_references,
            repository_participants,
            work_assignments,
            realizations,
            executable_projections,
            execution_admission,
            runtime,
        } = collaborators;
        Self {
            mutations,
            clock,
            queries,
            lifecycle,
            resource_references,
            repository_participants,
            work_assignments,
            realizations,
            executable_projections,
            execution_admission,
            placement: runtime.placement.clone(),
            coordination: runtime.coordination.clone(),
            coordination_reads: runtime.coordination_reads.clone(),
            dispatch_retirement: runtime.dispatch_retirement.clone(),
        }
    }
}

#[async_trait::async_trait]
impl awaken_session_execution_contract::SessionTerminalCleanupQueue for SessionTerminalCleanups {
    async fn claim_next_terminal_cleanup(
        &self,
        target: awaken_session_execution_contract::SessionRealizationTarget,
        after_session_id: Option<&awaken_session_types::SessionId>,
    ) -> Result<Option<SessionTerminalCleanupAssignment>, SessionRealizationControlFailure> {
        target.validate_at(self.clock.now_ms())?;
        if target.reassign_existing_lease {
            return Err(SessionRealizationControlFailure::Invalid(
                "terminal cleanup recovery claims cannot reassign a live logical owner".into(),
            ));
        }
        let admission = self
            .executable_projections
            .refresh()
            .await
            .map_err(unavailable)?;
        admission
            .enter(|| self.claim_terminal_cleanup_after_refresh(target, after_session_id))
            .await
    }

    async fn terminal_cleanup_work(
        &self,
        session_id: &awaken_session_types::SessionId,
        lease: &SessionRealizationLease,
    ) -> Result<
        Option<awaken_session_execution_contract::SessionTerminalCleanupWork>,
        SessionRealizationControlFailure,
    > {
        self.terminal_cleanup_work_for_lease(session_id, lease)
            .await
    }
}

#[async_trait::async_trait]
impl awaken_session_execution_contract::SessionTerminalPreparationControl
    for SessionTerminalCleanups
{
    async fn authorize_terminal_cleanup_effect(
        &self,
        effect: &awaken_session_contract::SessionTerminalCleanupEffect,
    ) -> Result<
        awaken_session_execution_contract::SessionTerminalCleanupPreparationAuthorization,
        SessionRealizationControlFailure,
    > {
        self.authorize_terminal_cleanup_effect_from_root(effect)
            .await
    }

    async fn record_terminal_cleanup_preparation(
        &self,
        lease: &SessionRealizationLease,
        preparation: awaken_session_contract::SessionCleanupPreparation,
    ) -> Result<(), SessionRealizationControlFailure> {
        self.record_terminal_cleanup_preparation_from_root(lease, preparation)
            .await
    }
}

#[async_trait::async_trait]
impl awaken_session_execution_contract::SessionTerminalDisposalControl for SessionTerminalCleanups {
    async fn authorize_terminal_cleanup_disposal(
        &self,
        effect: &awaken_session_contract::SessionTerminalCleanupDisposalEffect,
    ) -> Result<String, SessionRealizationControlFailure> {
        self.authorize_terminal_cleanup_disposal_from_root(effect)
            .await
    }

    async fn record_terminal_cleanup_disposal(
        &self,
        lease: &SessionRealizationLease,
        receipt: awaken_session_contract::SessionCleanupDisposalReceipt,
    ) -> Result<(), SessionRealizationControlFailure> {
        self.record_terminal_cleanup_disposal_from_root(lease, receipt)
            .await
    }
}

#[async_trait::async_trait]
impl awaken_session_execution_contract::SessionTerminalRepositoryPublicationControl
    for SessionTerminalCleanups
{
    async fn terminal_repository_publication_command(
        &self,
        session_id: &awaken_session_types::SessionId,
        lease: &SessionRealizationLease,
    ) -> Result<
        Option<awaken_session_execution_contract::SessionRepositoryPublicationProjection>,
        SessionRealizationControlFailure,
    > {
        self.terminal_repository_publication_command_for_lease(session_id, lease)
            .await
    }

    async fn record_terminal_repository_publication_receipt(
        &self,
        session_id: &awaken_session_types::SessionId,
        lease: &SessionRealizationLease,
        receipt: awaken_session_contract::SessionRepositoryPublicationReceipt,
    ) -> Result<(), SessionRealizationControlFailure> {
        self.record_terminal_repository_publication_receipt_from_root(session_id, lease, receipt)
            .await
    }

    async fn record_terminal_repository_publication_rejection(
        &self,
        session_id: &awaken_session_types::SessionId,
        lease: &SessionRealizationLease,
        rejection: awaken_session_contract::SessionRepositoryPublicationRejection,
    ) -> Result<(), SessionRealizationControlFailure> {
        self.record_terminal_repository_publication_rejection_from_root(
            session_id, lease, rejection,
        )
        .await
    }
}

impl crate::SessionRealizations {
    pub(crate) fn admit_terminal_cleanup_renewal(
        &self,
        session: &awaken_session_contract::PersistedSession,
    ) -> Result<(SessionRealizationLease, bool), SessionRealizationControlFailure> {
        let lease = session
            .realization
            .clone()
            .ok_or(SessionRealizationControlFailure::StaleOwnership)?;
        let is_terminal = session.is_terminal();
        let epoch = awaken_lease_contract::fence::Epoch::try_from(lease.epoch)
            .map_err(|_| SessionRealizationControlFailure::StaleOwnership)?;
        match self.terminal_renewals.lock().admit(
            &session.session_id,
            epoch,
            is_terminal,
            session.terminal_cleanup.needs_reconciliation(),
        ) {
            awaken_session_contract::TerminalRenewalAdmission::RejectTerminalCompleted => {
                Err(SessionRealizationControlFailure::Terminal)
            }
            awaken_session_contract::TerminalRenewalAdmission::RejectTerminalBudgetExhausted => {
                Err(SessionRealizationControlFailure::Retired)
            }
            awaken_session_contract::TerminalRenewalAdmission::AdmitActive
            | awaken_session_contract::TerminalRenewalAdmission::AdmitTerminalPending => {
                Ok((lease, is_terminal))
            }
        }
    }

    pub(crate) fn finish_committed_renewal(
        &self,
        session_id: &awaken_session_types::SessionId,
        realization: Option<SessionRealizationLease>,
        is_terminal: bool,
    ) -> Result<SessionRealizationLease, SessionRealizationControlFailure> {
        let lease = realization.ok_or(SessionRealizationControlFailure::NotReady)?;
        if is_terminal && let Ok(epoch) = awaken_lease_contract::fence::Epoch::try_from(lease.epoch)
        {
            self.terminal_renewals
                .lock()
                .record_committed(session_id.clone(), epoch);
        }
        Ok(lease)
    }
}
