// @formal surface exclude=test_only
// @formal owner crates/platform/execution/awaken-session-executor/src/process_roles.rs
// @formal reason: cfg(test) only; strict unused-role ports for existing mechanism fixtures. Production startup tests use the public complete constructor.
use awaken_agent_contract::agent::{message::Message, run::Id as RunId, thread::Id as ThreadId};
use awaken_runtime_contract::runs::RunError;

use awaken_session_application_contract::SessionRunBackgroundApplication;
use awaken_session_contract::SessionThreadToolReplyCommand;
use awaken_session_execution_contract::*;
use awaken_session_types::SessionId;
use std::sync::{Arc, OnceLock};

pub(crate) struct UnusedApplications {
    _host: Option<Arc<crate::ExecutorComponents>>,
}
pub(crate) fn fresh() -> Arc<UnusedApplications> {
    Arc::new(UnusedApplications { _host: None })
}
pub(crate) fn retaining(host: Arc<crate::ExecutorComponents>) -> Arc<UnusedApplications> {
    Arc::new(UnusedApplications { _host: Some(host) })
}
impl awaken_session_application_contract::SessionPersistenceSource for UnusedApplications {
    fn prepare_session_persistence(
        &self,
        _: Option<Arc<dyn std::any::Any + Send + Sync>>,
    ) -> Result<awaken_session_application_contract::ClaimedSessionPersistence, RunError> {
        panic!("unused persistence selection role was invoked")
    }
}
#[async_trait::async_trait]
impl awaken_agent_contract::thread::read::recovery::RunRecoverySource for UnusedApplications {
    async fn recovery_snapshot(
        &self,
        _: &ThreadId,
        _: &RunId,
    ) -> Result<
        awaken_agent_contract::thread::read::recovery::RunRecoverySnapshot,
        awaken_agent_contract::thread::read::recovery::RecoveryError,
    > {
        panic!("unused recovery read role was invoked")
    }
}
impl awaken_dispatch_contract::ClaimedRunRecoverySource for UnusedApplications {
    fn prepare_claimed_recovery(
        self: Arc<Self>,
        guard: &dyn awaken_dispatch_contract::ClaimedBackendResource,
    ) -> Result<
        Arc<dyn awaken_agent_contract::thread::read::recovery::RunRecoverySource>,
        awaken_runtime_contract::runs::RunError,
    > {
        guard.prepare_unshared_recovery(self)
    }
}
#[async_trait::async_trait]
impl SessionAgentCoordination for UnusedApplications {
    // This complete-startup fixture owns lifetimes only. B's prepared callbacks
    // must remain strict unused roles, never fake a reservation/activity grant.
    async fn prepare_prepared_session_run_activity(
        &self,
        _: &SessionId,
        _: &str,
        _: &RunId,
        _: SessionRunActivityAdmissionMode,
    ) -> Result<Option<awaken_session_types::SessionRevision>, RunError> {
        panic!("unused prepared coordination projection role was invoked")
    }
    async fn admit_prepared_session_run_activity(
        &self,
        _: &SessionId,
        _: &RunId,
        _: SessionRunActivityAdmissionMode,
        _: PreparedSessionRunActivity,
    ) -> Result<SessionRunActivityAdmission, RunError> {
        panic!("unused prepared coordination activity role was invoked")
    }
    async fn admit_session_run_activity(
        &self,
        _: &SessionId,
        _: &str,
        _: &RunId,
        _: SessionRunActivityAdmissionMode,
    ) -> Result<SessionRunActivityAdmission, RunError> {
        panic!("unused coordination activity role was invoked")
    }
    async fn admit_session_model_request(
        &self,
        _: &SessionId,
        _: &ThreadId,
        _: &RunId,
    ) -> Result<bool, RunError> {
        panic!("unused model admission role was invoked")
    }
    async fn list_session_agents(
        &self,
        _: &SessionId,
    ) -> Result<Vec<SessionAgentRosterEntry>, RunError> {
        panic!("unused coordination roster role was invoked")
    }
    async fn send_session_agent_message(
        &self,
        _: SessionAgentMessageCommand,
    ) -> Result<SessionAgentMessageReceipt, RunError> {
        panic!("unused coordination send role was invoked")
    }
    async fn settle_session_agent_boundary(
        &self,
        _: SessionAgentBoundaryCommand,
    ) -> Result<(), RunError> {
        panic!("unused coordination settle role was invoked")
    }
    async fn finalize_session_agent_boundary(
        &self,
        _: SessionAgentBoundaryCommand,
    ) -> Result<(), RunError> {
        panic!("unused coordination finalize role was invoked")
    }
    async fn interrupt_session_thread(&self, _: &SessionId, _: &ThreadId) -> Result<(), RunError> {
        panic!("unused coordination interrupt role was invoked")
    }
    async fn list_session_child_threads(
        &self,
        _: &SessionId,
        _: bool,
    ) -> Result<Vec<SessionChildThreadSummary>, RunError> {
        panic!("unused coordination child-thread list role was invoked")
    }
    async fn archive_session_thread(&self, _: &SessionId, _: &ThreadId) -> Result<(), RunError> {
        panic!("unused coordination archive role was invoked")
    }
    async fn reply_session_thread_tool(
        &self,
        _: SessionThreadToolReplyCommand,
    ) -> Result<(), RunError> {
        panic!("unused coordination reply role was invoked")
    }
}
#[async_trait::async_trait]
impl RetainedSessionAgentCoordination for UnusedApplications {
    // Local fixture ownership supplies this same complete role; selected-source
    // effects are unused and must not become successful placeholder receipts.
    async fn admit_claimed_session_model_request(
        &self,
        _: &SessionId,
        _: &ThreadId,
        _: &RunId,
        _: awaken_session_application_contract::ClaimedSessionPersistence,
        _: Option<Arc<dyn std::any::Any + Send + Sync>>,
        _condition: Option<&awaken_session_types::SessionPublicationCondition>,
    ) -> Result<SessionModelAdmissionCompletion, RunError> {
        panic!("unused retained model admission role was invoked")
    }

    async fn admit_claimed_prepared_session_run_activity(
        &self,
        _: &SessionId,
        _: &RunId,
        _: SessionRunActivityAdmissionMode,
        _: PreparedSessionRunActivity,
        _: awaken_session_application_contract::PreparedSessionPersistence,
    ) -> Result<SessionRunActivityAdmission, RunError> {
        panic!("unused retained prepared coordination activity role was invoked")
    }
}
#[async_trait::async_trait]
impl SessionRunBackgroundApplication for UnusedApplications {
    async fn submit_session_run_background(
        &self,
        _: &str,
        _: &str,
        _: Option<String>,
        _: Vec<Message>,
        _: Option<String>,
    ) -> Result<RunId, RunError> {
        panic!("unused background submission role was invoked")
    }
    async fn submit_task_attention(
        &self,
        _: awaken_session_application_contract::TaskAttention,
    ) -> Result<awaken_session_application_contract::TaskAttentionAck, RunError> {
        panic!("unused Task attention role was invoked")
    }

    // This binding fixture owns lifetimes only; no receipt authority is installed.
    async fn task_attention_receipt(
        &self,
        _: awaken_session_application_contract::TaskAttention,
    ) -> Result<
        Option<awaken_session_application_contract::TaskAttentionAck>,
        awaken_runtime_contract::runs::RunError,
    > {
        panic!("unused Task attention receipt role was invoked")
    }
}
fn unused() -> Arc<UnusedApplications> {
    static PORTS: OnceLock<Arc<UnusedApplications>> = OnceLock::new();
    PORTS.get_or_init(fresh).clone()
}
pub(crate) fn background() -> Arc<dyn SessionRunBackgroundApplication> {
    unused()
}
pub(crate) fn coordination() -> Arc<dyn RetainedSessionAgentCoordination> {
    unused()
}
pub(crate) fn persistence() -> Arc<dyn awaken_session_application_contract::SessionPersistenceSource>
{
    unused()
}
pub(crate) fn recovery() -> Arc<dyn awaken_dispatch_contract::ClaimedRunRecoverySource> {
    unused()
}

/// Select ordinary Thread execution explicitly for a lower-level fixture.
/// No Session application is silently installed, and production preconditions
/// remain owned by the same public constructor used in startup tests.
pub(crate) fn select_standalone(
    host: &crate::ExecutorComponents,
) -> Result<(), SessionApplicationBindingError> {
    drop(crate::session_dispatch_lifecycle(
        host,
        host.worker_completion_sink(),
        SessionApplications::Standalone,
    )?);
    Ok(())
}

// Role-only setup for legacy mechanism fixtures: callers retain their tested
// application; the complementary unused role is process-static and panics on
// use. Ownership/startup sign-off always uses the production constructor.
fn bind_local(
    binding: &SessionApplicationBinding,
    coordination: Arc<dyn RetainedSessionAgentCoordination>,
    background_runs: Arc<dyn SessionRunBackgroundApplication>,
) -> Result<(), SessionApplicationBindingError> {
    drop(binding.bind(&SessionApplications::Local {
        coordination,
        background_runs,
        persistence: persistence(),
    })?);
    Ok(())
}
pub(crate) fn select_coordination(
    host: &crate::ExecutorComponents,
    application: Arc<dyn RetainedSessionAgentCoordination>,
) -> Result<(), SessionApplicationBindingError> {
    bind_local(
        host.session_application_binding(),
        application,
        background(),
    )
}
pub(crate) fn select_background(
    host: &crate::ExecutorComponents,
    application: Arc<dyn SessionRunBackgroundApplication>,
) -> Result<(), SessionApplicationBindingError> {
    bind_local(
        host.session_application_binding(),
        coordination(),
        application,
    )
}

/// A binding of its own for an adapter test that holds no executor; the
/// caller retains `application`.
pub(crate) fn coordination_binding(
    application: Arc<dyn RetainedSessionAgentCoordination>,
) -> SessionApplicationBinding {
    let binding = SessionApplicationBinding::default();
    bind_local(&binding, application, background()).expect("a fresh binding binds once");
    binding
}
pub(crate) fn background_binding(
    application: Arc<dyn SessionRunBackgroundApplication>,
) -> SessionApplicationBinding {
    let binding = SessionApplicationBinding::default();
    bind_local(&binding, coordination(), application).expect("a fresh binding binds once");
    binding
}

/// The co-located Task attention route over a freshly bound application.
pub(crate) fn background_route(
    application: Arc<dyn SessionRunBackgroundApplication>,
) -> crate::background_task::TaskAttentionRoute {
    crate::background_task::TaskAttentionRoute::CoLocated(background_binding(application))
}

/// Existing lower-level fixtures may reuse their already-selected complete
/// applications. New production readiness tests never use this helper.
pub(crate) fn lifecycle(
    host: &crate::ExecutorComponents,
    completion: Arc<dyn awaken_dispatch_contract::CompletionSink>,
) -> awaken_session_run_delivery::SessionDispatchLifecycle<SessionApplicationLifetime> {
    if host.session_application_binding().mode().is_ok() {
        crate::process_roles::selected_test_lifecycle(host, completion)
            .expect("fixture must retain both complete local roles")
    } else {
        let selected = if host
            .run_assembly
            .authority
            .committed_truth()
            .hosts_session_application()
        {
            SessionApplications::Standalone
        } else {
            SessionApplications::ClaimedWorker
        };
        crate::session_dispatch_lifecycle(host, completion, selected)
            .expect("explicit complete fixture topology")
    }
}
