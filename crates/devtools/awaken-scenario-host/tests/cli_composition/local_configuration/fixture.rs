//! The original local configuration fixture, shared by awaited and cancelled updates.
use std::sync::Arc;
use std::time::Duration;

use awaken_agent_contract::agent::message::{Id as MessageId, Message, Role};
use awaken_dispatch::{DispatchClaimOwnership as _, DispatchControlReads as _};
use awaken_runtime_contract::runs::OwnedRuns as _;
use awaken_session_application::{
    CreateSessionCommand, McpAttachmentCandidate, McpAttachmentCandidateTarget, SessionMcpUpdate,
    SessionUpdateCommand,
};
use awaken_session_configuration_contract::{
    ControlSessionCreationInputs, SessionCreationIntent, SessionSystemPromptSelection,
};
use awaken_session_contract::PersistedSession;
use awaken_session_realization::worker_projection::SessionProjectionExecution as _;
use awaken_session_types::SessionId;

pub(super) const WAIT: Duration = Duration::from_secs(10);
const SERVER: &str = r#"import json,sys
for line in sys.stdin:
    request=json.loads(line)
    if 'id' not in request: continue
    method=request.get('method')
    result={'protocolVersion':'2025-06-18','capabilities':{'tools':{}},'serverInfo':{'name':'local-update','version':'1'}} if method=='initialize' else {'tools':[]}
    print(json.dumps({'jsonrpc':'2.0','id':request['id'],'result':result}),flush=True)
"#;

pub(super) struct LocalConfiguration {
    pub(super) assembled: awaken_scenario_host::LocalManagedState,
    pub(super) session_id: SessionId,
    pub(super) before: PersistedSession,
    completed_run: bool,
    previous_claim: Option<awaken_worker_contract::RunClaim>,
    previous_dispatch: Option<awaken_dispatch::DispatchSummary>,
}

impl LocalConfiguration {
    pub(super) async fn new(id: &str, completed_run: bool) -> Self {
        // Both cases consume the same typed scenario Deployment. The original
        // selector supplies MCP processes, the qualified Namespace Hand and
        // original Supervisor; a Workdir substitute cannot qualify this case.
        let (dependencies, resources) = awaken_scenario_host::build_unmounted_platform(
            Arc::new(awaken_scenario_host::EchoModel),
            "stub",
            false,
        )
        .await;
        let dependencies = awaken_execution_composition::with_session_environment_from_deployment(
            dependencies,
            &awaken_scenario_host::scenario_deployment(),
            Some(awaken_tool_relay::relay_hand_executor_factory()),
            &awaken_execution_composition::ContainerTierPolicy::default(),
        )
        .await
        .expect("C1 the original typed environment composition");
        let assembled = awaken_scenario_host::local_managed_state(dependencies, &resources).await;
        let app = &assembled.state.sessions;
        let session_id = SessionId::from(id);
        let mut environment = awaken_protocol_managed_testkit::sample_persisted("template")
            .frozen_baseline()
            .unwrap()
            .environment
            .clone();
        // Authored creation input, never a mutation of persisted state.
        environment.sandbox_provisioning = serde_json::from_value(serde_json::json!("on_tool_use"))
            .expect("the existing typed provisioning vocabulary");
        app.creation_commands()
            .create_session(CreateSessionCommand {
                owner_scope: "workspace".into(),
                session_id: id.to_owned(),
                intent: SessionCreationIntent {
                    control: ControlSessionCreationInputs {
                        mutation_policy:
                            awaken_session_configuration_contract::resource::SessionMutationPolicy::Managed,
                        application_origin: None,
                        environment,
                        runtime_placement: awaken_session_types::SessionRuntimePlacement::Local,
                        agent_id: "agent".into(),
                        agent_revision: None,
                        inline_agent_publication: None,
                        model_override: None,
                        system_prompt: SessionSystemPromptSelection::Inherit,
                        model: "stub".into(),
                        execution_model_ref: "stub".into(),
                        runtime: None,
                        mcp_authoring: Default::default(),
                        delegate_ids: Vec::new(),
                        toolsets: Vec::new(),
                        mounts: Vec::new(),
                        env: Vec::new(),
                        prompts: Vec::new(),
                        transcript_prefix: None,
                        resources: Default::default(),
                        initial_mcp: Vec::new(),
                    },
                },
                title: None,
                metadata: Default::default(),
                tools: Default::default(),
                budget: Default::default(),
                repository_configurations: Vec::new(),
                idempotency: None,
                initial_events: None,
                initial_agent_configuration: None,
            })
            .await
            .expect("C1 actual local creation");
        let mut ended_run = None;
        if completed_run {
            assembled
                .state
                .execution
                .dispatch_lifecycle
                .start()
                .unwrap();
            let result = assembled
                .state
                .execution
                .session_runs
                .run_streaming_for_owner(
                    "workspace",
                    "ordinary-local-run",
                    id,
                    None,
                    vec![Message::text(
                        MessageId("local-input".into()),
                        Role::User,
                        "hello",
                    )],
                    Arc::new(awaken_store_inmem::MemoryStreamSink::new()),
                )
                .await
                .expect("C2 ordinary local Run");
            assert_eq!(
                result.state(),
                &awaken_agent_contract::agent::run::RunState::Ended(
                    awaken_agent_contract::agent::run::EndCause::NaturalEnd
                )
            );
            ended_run = result.run_id().cloned();
            assert!(ended_run.is_some(), "C2 original durable Run identity");
        }
        let repository = app.session_repository_handle();
        if completed_run {
            // C2 returns committed Run truth before the Session settlement may
            // finish. Reuse the sole Managed durable-fact wait owner: the only
            // Run in this fresh Session must have its committed response, and
            // C3 additionally requires the actual root to be Idle. The GET is
            // read-only; neither adapter reconciles or drives another Run.
            use http_body_util::BodyExt as _;
            use std::sync::atomic::{AtomicBool, Ordering};
            use tower::ServiceExt as _;
            let router = awaken_protocol_managed::router(assembled.state.managed.clone()).layer(
                axum::Extension(awaken_runtime_contract::runs::scope::WorkspaceScope(
                    "workspace".into(),
                )),
            );
            let uri = format!("/v1/sessions/{id}/events?limit=500");
            let idle = AtomicBool::new(false);
            let (router, uri, repository, session_id, idle) =
                (&router, uri.as_str(), &repository, &session_id, &idle);
            awaken_protocol_managed_testkit::wait_for_session_events(
                awaken_protocol_managed_testkit::DurableFact::committed_event("agent.message"),
                WAIT,
                "the single completed local Run and its durable Idle root",
                move || async move {
                    let response = router
                        .clone()
                        .oneshot(
                            axum::http::Request::get(uri)
                                .body(axum::body::Body::empty())
                                .unwrap(),
                        )
                        .await
                        .unwrap();
                    let status = response.status().as_u16();
                    let bytes = response.into_body().collect().await.unwrap().to_bytes();
                    let root = repository.get(session_id).await.unwrap();
                    idle.store(root.execution.as_str() == "idle", Ordering::SeqCst);
                    (
                        status,
                        serde_json::from_slice::<serde_json::Value>(&bytes).unwrap(),
                    )
                },
                |_| idle.load(Ordering::SeqCst),
            )
            .await;
        }
        let before = repository.get(&session_id).await.unwrap();
        assert_eq!(
            before.execution.as_str(),
            "idle",
            "C3 durable Idle before update"
        );
        assert!(
            before.environment.binding().is_none(),
            "C3 OnToolUse remains unmaterialized"
        );
        let projection = assembled.host.run_assembly().sessions();
        let observed = projection
            .modify_session(id, |slot| {
                (
                    slot.realization.execution().driver.clone(),
                    slot.run.dispatch_claim().cloned(),
                    slot.driving_dispatch_claim().cloned(),
                )
            })
            .unwrap()
            .expect("same installed local Session");
        assert!(
            observed.0.is_none(),
            "no phase is running before the ordinary update"
        );
        eprintln!(
            "local configuration control: completed_run={completed_run}, retained_task_reference={}",
            observed.1.is_some()
        );
        assert_eq!(
            observed.1.is_some(),
            completed_run,
            "C2 the real resolver installed the completed task reference"
        );
        let dispatch = assembled
            .host
            .coordination()
            .coordinator_dispatch()
            .unwrap();
        let previous_dispatch = if let Some(previous) = &observed.1 {
            assert_eq!(
                Some(&previous.run_id),
                ended_run.as_ref(),
                "C2 original task record"
            );
            assert!(
                !dispatch.claim_is_current(previous).await.unwrap(),
                "C2 ordinary task has settled"
            );
            dispatch.dispatch_summary(&previous.run_id).await.unwrap()
        } else {
            None
        };
        assert!(
            previous_dispatch
                .as_ref()
                .is_none_or(|row| !row.sandbox_bound),
            "C3 the original task has no Sandbox cache"
        );
        Self {
            assembled,
            session_id,
            before,
            completed_run,
            previous_claim: observed.1,
            previous_dispatch,
        }
    }

    pub(super) fn update_command(&self) -> SessionUpdateCommand {
        SessionUpdateCommand {
            title: None,
            metadata: None,
            budget: None,
            tools: None,
            mcp_update: Some(SessionMcpUpdate::PublicReplacement(vec![
                McpAttachmentCandidate {
                    name: "local-update".into(),
                    target: McpAttachmentCandidateTarget::SandboxStdio {
                        command: "python3".into(),
                        args: vec!["-u".into(), "-c".into(), SERVER.into()],
                    },
                    prompts_as_skills: false,
                    published_credential: None,
                    origin:
                        awaken_session_configuration_contract::mcp::McpAttachmentOrigin::Session,
                },
            ])),
            idempotency_key: Some("add-local-mcp".into()),
            request_fingerprint: format!("local-update:{}", self.completed_run),
            if_match: Some(self.before.revision),
        }
    }

    pub(super) async fn root(&self) -> PersistedSession {
        self.assembled
            .state
            .sessions
            .session_repository_handle()
            .get(&self.session_id)
            .await
            .unwrap()
    }

    pub(super) fn assert_acknowledged(root: &PersistedSession) {
        assert!(
            root.environment.binding().is_some(),
            "C4 actual late Environment binding"
        );
        assert_eq!(
            root.mcp.attachments.len(),
            1,
            "C4 the requested endpoint remains present"
        );
        let attachment = &root.mcp.attachments[0];
        assert_eq!(attachment.name, "local-update");
        assert!(
            matches!(
                attachment.state,
                awaken_session_configuration_contract::mcp::McpAttachmentState::Active
            ) && attachment.publication_acknowledged,
            "C4 the original MCP generation is acknowledged"
        );
    }

    pub(super) async fn assert_previous_dispatch_unchanged(&self) {
        if let Some(previous) = &self.previous_claim {
            let dispatch = self
                .assembled
                .host
                .coordination()
                .coordinator_dispatch()
                .unwrap();
            assert!(
                !dispatch.claim_is_current(previous).await.unwrap(),
                "the previous ordinary task remains settled"
            );
            assert_eq!(
                dispatch.dispatch_summary(&previous.run_id).await.unwrap(),
                self.previous_dispatch,
                "the independent update never writes the old task's Sandbox cache"
            );
        }
    }

    pub(super) async fn drain(&self) {
        if self.completed_run {
            assert!(
                self.assembled
                    .state
                    .execution
                    .dispatch_lifecycle
                    .drain(Duration::from_secs(5))
                    .await,
                "the fixture drains only after the configuration update"
            );
        }
    }
}
