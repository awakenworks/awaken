//! Host tests, split by capability topic. Shared fixtures live here; the
//! crate-wide ones live in [`fixtures`].
use super::*;
use awaken_dispatch_execution::DEFAULT_LEASE_MS;
use awaken_session_environment::test_support::SandboxEnvironmentAccess;
use awaken_session_execution_contract::RealizationEffects as _;
use awaken_time::system_clock;

#[tokio::test]
async fn native_free_input_reuses_session_continuation_and_committed_reply_receipt() {
    // Causes: C1 exact primary Awaiting/manual-pause ticket; C2 current version;
    // C3 fresh/exact/changed operation; C4 a permission ticket instead of input;
    // C5 ticket was consumed with ResumeApplied; C6 text/Continue on Manual,
    // or Continue on BudgetReached/RateLimit. Effects: E1 one canonical Inbox
    // input and activity rotation; E2 exact retries are inert before/after C5;
    // E3 changed text, stale version or wrong kind produces zero new input.
    // R1=C1+C2+fresh=>E1; R2=exact=>E2; R3=changed|!C2|C4=>E3;
    // R4=C5+exact=>E2; R6=Continue+non-Manual=>E3 without dispatch or Thread
    // mutation. Both Manual reply kinds retain the original R1-R5 crash/retry
    // rows. Real SQLite commit/dispatch owners are used, no receipt map.
    use awaken_agent_contract::agent::awaiting::{AwaitTarget, PauseReason};
    use awaken_agent_contract::thread::commit::coordinator::Coordinator as _;
    use awaken_agent_contract::thread::commit::staged::{RunDisposition, ThreadCommit};
    use awaken_dispatch::{DispatchOutcome, Outbox as _};
    use awaken_session_contract::SessionThreadToolReply;
    // Each row has its own exact Session/Run and sandbox identity. Reusing a
    // retired Host's sandbox id correctly refuses foreign legacy ownership.
    for (case, (reply, result, pause_reason)) in [
        (
            SessionThreadToolReply::Input("answer".into()),
            ResumeResult::Input("answer".into()),
            PauseReason::Manual,
        ),
        (
            SessionThreadToolReply::Continue,
            ResumeResult::Continue,
            PauseReason::Manual,
        ),
        (
            SessionThreadToolReply::Continue,
            ResumeResult::Continue,
            PauseReason::BudgetReached,
        ),
        (
            SessionThreadToolReply::Continue,
            ResumeResult::Continue,
            PauseReason::RateLimit,
        ),
    ]
    .into_iter()
    .enumerate()
    {
        let clock = Arc::new(awaken_lease_testkit::ManualClock::new(0));
        let dispatch = Arc::new(
            awaken_dispatch_store::open_sqlite_dispatch_store_in_memory(clock.clone())
                .await
                .unwrap(),
        );
        let host = (crate::SessionExecutorBuilder::ephemeral(Arc::new(MemoryHostModel), "stub")
            .await
            .with_ephemeral_dispatch(dispatch.clone()))
        .build()
        .expect("validated Host dependencies");
        let _managed = host.clone();
        let thread = ThreadId(format!("native-input-session-{case}"));
        let run = RunId(format!("native-input-run-{case}"));
        let ctx = host.run_assembly.ctx_for(&thread.0, None).await.unwrap();
        let commit = host.thread_reads.commit_for_read(&thread.0).await.unwrap();
        commit
            .commit(ThreadCommit::assemble(
                thread.clone(),
                RunDisposition::running(run.clone()),
                true,
                Vec::new(),
                Vec::new(),
                Vec::new(),
            ))
            .await
            .unwrap();
        let ticket = ResumeTicket::new(
            "native-input-correlation",
            run.clone(),
            thread.clone(),
            "snapshot",
            "catalog",
            AwaitTarget::Pause(pause_reason),
        );
        commit
            .commit(ThreadCommit::assemble(
                thread.clone(),
                RunDisposition::awaiting(ticket.clone()),
                true,
                Vec::new(),
                Vec::new(),
                Vec::new(),
            ))
            .await
            .unwrap();
        let version = commit
            .recovery_snapshot(&thread, &run)
            .await
            .unwrap()
            .thread_version;
        dispatch
            .enqueue(
                RunDispatch::new(RunActivation::new(
                    run.clone(),
                    thread.clone(),
                    ctx.config.clone(),
                    Vec::new(),
                ))
                .for_session(thread.clone())
                .with_session_activity_epoch(10),
            )
            .await
            .unwrap();
        let claimed = dispatch
            .claim_run(
                &run,
                "native-input-owner",
                DEFAULT_LEASE_MS,
                &Default::default(),
            )
            .await
            .unwrap()
            .unwrap();
        dispatch
            .settle(&run, claimed.lease.epoch(), DispatchOutcome::Awaiting, &[])
            .await
            .unwrap();
        let command = awaken_session_contract::SessionThreadToolReplyCommand {
            session_id: SessionId::from(&thread.0),
            tool_request_event_id: Some("native-response-1".into()),
            expected_thread_version: Some(version),
            target: awaken_session_contract::SessionThreadTarget::Primary,
            expected_run_id: run.clone(),
            expected_correlation_id: ticket.correlation_id.clone(),
            tool_use_id: String::new(),
            reply,
            accompanying_system: None,
        };
        if pause_reason != PauseReason::Manual {
            assert!(
                host.coordination
                    .threads()
                    .session_thread_tool_reply_fence(&command)
                    .await
                    .is_err(),
                "R6 public Continue cannot replace the pause's admission owner"
            );
            assert!(
                dispatch.list(&thread).await.unwrap().is_empty(),
                "R6 no delivery"
            );
            assert_eq!(dispatch.relay().await.unwrap(), 0, "R6 no Outbox effect");
            let unchanged = commit.recovery_snapshot(&thread, &run).await.unwrap();
            assert_eq!(unchanged.thread_version, version, "R6 no Thread mutation");
            assert_eq!(unchanged.answerable_ticket(&run).unwrap(), Some(&ticket));
            continue;
        }
        let mut stale = command.clone();
        stale.expected_thread_version = Some(version + 1);
        assert!(
            host.coordination
                .threads()
                .session_thread_tool_reply_fence(&stale)
                .await
                .is_err(),
            "R3 stale version"
        );
        let mut wrong_kind = command.clone();
        wrong_kind.reply =
            awaken_session_contract::SessionThreadToolReply::Confirm(PermissionDecision::Allow {
                note: None,
            });
        assert!(
            host.coordination
                .threads()
                .session_thread_tool_reply_fence(&wrong_kind)
                .await
                .is_err(),
            "R3 manual pause is not permission"
        );
        let fence = host
            .coordination
            .threads()
            .session_thread_tool_reply_fence(&command)
            .await
            .unwrap();
        let delivery = awaken_session_contract::SessionThreadToolReplyDelivery {
            command: command.clone(),
            fence: fence.clone(),
            session_activity_epoch: Some(11),
        };
        host.coordination
            .threads()
            .reply_session_thread_tool(delivery.clone())
            .await
            .unwrap();
        host.coordination
            .threads()
            .reply_session_thread_tool(delivery)
            .await
            .unwrap();
        let pending = dispatch.list(&thread).await.unwrap();
        assert_eq!(pending.len(), 1, "R1/R2");
        assert_eq!(pending[0].input.delivery().unwrap().result, result);
        assert!(
            pending[0]
                .input
                .delivery()
                .unwrap()
                .context_messages
                .is_empty(),
            "R1 no invented context"
        );
        assert_eq!(pending[0].input.message_id, command.delivery_operation_id());
        // R5 ACK lost after durable stage + a reschedule-only commit advances the
        // prefix before ResumeApplied. Exact original DTO still observes accepted
        // input, without rewriting its expected version or creating another input.
        commit
            .commit(ThreadCommit::rescheduled(
                thread.clone(),
                RunDisposition::awaiting(ticket.clone()),
                2,
            ))
            .await
            .unwrap();
        let staged_replay = host
            .coordination
            .threads()
            .session_thread_tool_reply_fence(&command)
            .await
            .expect("R5 exact staged acceptance survives prefix advancement");
        host.coordination
            .threads()
            .reply_session_thread_tool(awaken_session_contract::SessionThreadToolReplyDelivery {
                command: command.clone(),
                fence: staged_replay,
                session_activity_epoch: None,
            })
            .await
            .expect("R5 acceptance replay does not stage again");
        assert_eq!(
            dispatch.list(&thread).await.unwrap(),
            pending,
            "R5 original payload retained once"
        );
        let resumed = dispatch
            .claim_run(
                &run,
                "native-input-owner",
                DEFAULT_LEASE_MS,
                &Default::default(),
            )
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            resumed.request.session_activity_epoch,
            Some(11),
            "R1 atomic rotation"
        );
        commit
            .commit(ThreadCommit::assemble(
                thread.clone(),
                RunDisposition::ended(run.clone(), EndCause::NaturalEnd),
                true,
                Vec::new(),
                Vec::new(),
                vec![
                    awaken_agent_contract::audit::run_event::RunEvent::ResumeApplied {
                        correlation_id: ticket.correlation_id.clone(),
                        operation_id: command.delivery_operation_id(),
                    }
                    .into(),
                ],
            ))
            .await
            .unwrap();
        let replay = host
            .coordination
            .threads()
            .session_thread_tool_reply_fence(&command)
            .await
            .unwrap();
        assert!(replay.is_applied(), "R4");
        host.coordination
            .threads()
            .reply_session_thread_tool(awaken_session_contract::SessionThreadToolReplyDelivery {
                command: command.clone(),
                fence: replay,
                session_activity_epoch: None,
            })
            .await
            .unwrap();
        let mut changed = command;
        changed.reply =
            awaken_session_contract::SessionThreadToolReply::Input("changed answer".into());
        assert!(
            host.coordination
                .threads()
                .session_thread_tool_reply_fence(&changed)
                .await
                .is_err(),
            "R3 changed payload cannot reuse the consumed correlation"
        );
        assert_eq!(dispatch.relay().await.unwrap(), 0, "R4 no second delivery");
        assert_eq!(
            dispatch.list(&thread).await.unwrap().len(),
            1,
            "R4 receipt leaves Inbox unchanged"
        );
    }
}

use awaken_sandbox_container::ContainerHandleCodec as _;
use awaken_session_execution_contract::TerminalCleanup;
use awaken_session_types::SessionId;
mod claimed_dispatch;
mod managed_root;
pub(crate) use managed_root::ManagedSessionRootFixture;
mod cold_terminal_cleanup;
mod compaction_memory;
mod context_construction;
mod coordinated_thread_close;
mod coordination_reads;
mod environment_binding;
mod environment_capacity;
mod environment_installation_order;
mod environment_projection;
pub(crate) mod fixtures;
mod managed_interrupt;
mod mcp_credentials;
mod mcp_generation;
mod mcp_generation_owners;
mod mcp_native_supervision;
mod mcp_plaintext_boundary;
mod mcp_preparation_fence;
mod mcp_realizer_lifecycle;
mod mcp_relay_lease;
mod outcome_query;
mod pinned_skill_read;
mod projection_convergence;
mod realization_renewal;
#[cfg(target_os = "linux")]
mod repository_continuity;
mod repository_credentials;
mod resource_activation;
mod resource_manifest;
mod resource_staging_lease;
mod resume_and_replies;
use fixtures::*;
mod run_boundary;
mod session_projection;
mod session_realizations;
mod skill_delivery;
mod source_retention;
mod terminal_disposal;
mod terminal_memory;
mod unattempted_terminal_cleanup;
mod worker_projection;
use crate::config::block_text;
use awaken_agent_contract::agent::content::ContentBlock;
use awaken_agent_contract::agent::message::Role;
use awaken_provisioning_contract as pc;
use awaken_runtime_contract::llm::{AssistantOutput, ChatRequest, ChatResponse};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::{
    Mutex,
    atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering},
};

fn test_model_binding() -> awaken_runtime_contract::resolved::ModelBinding {
    awaken_runtime_contract::resolved::ModelBinding::new("test", "model", "native")
}

/// Approval-state tests name their precondition explicitly. Managed Agent
/// members default to always-allow; this exact test override asks only for
/// `write` while leaving unrelated follow-up effects unchanged.
fn write_confirmation_gate() -> Arc<awaken_runtime::PermissionGate> {
    let toolsets = [crate::config::test_agent_toolset_permission(
        "write",
        awaken_agent_contract::ToolPermissionRequirement::AlwaysAsk,
    )];
    let policy = crate::config::effective_policy_with_toolsets(
        None,
        &[],
        &toolsets,
        crate::config::platform_auto_evaluator(),
    );
    Arc::new(awaken_runtime::PermissionGate::new(Arc::new(policy)))
}

/// Exercise Host behavior whose stated precondition is an already-admitted
/// Session. The fixture reuses the sole delivery implementation as an ordinary
/// thread extension; it deliberately owns no reservation, activity, or Worker
/// lifecycle. Those effects belong to SessionApplication tests and full E2Es.
/// Causes: C1 prepared frozen inputs and C2 one post-admission input batch.
/// Effects: E1 execute against C1; E2 commit/project one Step. Decision rule
/// T1=C1+C2=>E1+E2. The production Host-command fence remains active elsewhere.
async fn run_prepared_session_messages(
    managed: &Arc<crate::ExecutorComponents>,
    agent: &str,
    thread: &str,
    messages: Vec<Message>,
) -> Result<awaken_runtime_contract::runs::StepOutcome, awaken_runtime_contract::runs::RunError> {
    managed
        .realization_executor
        .validate_thread_resource_bindings(thread)
        .await?;
    let result = managed
        .session_runs
        .run_thread_extension_after_admission(Some(agent), thread, messages)
        .await;
    crate::step_projection::finish_managed_step(result)
}

async fn run_prepared_session(
    managed: &Arc<crate::ExecutorComponents>,
    agent: &str,
    thread: &str,
    content: Vec<ContentBlock>,
) -> Result<awaken_runtime_contract::runs::StepOutcome, awaken_runtime_contract::runs::RunError> {
    run_prepared_session_messages(managed, agent, thread, vec![crate::user_message(content)]).await
}

fn native_credential_profile() -> awaken_credential_contract::CredentialRealizationProfile {
    awaken_credential_contract::CredentialRealizationProfile::self_hosted_native()
}

fn managed_test_container_capabilities() -> awaken_provisioning_contract::SandboxCapabilities {
    awaken_provisioning_contract::SandboxCapabilities {
        process_tree_supervision: false,
        isolation: awaken_provisioning_contract::IsolationClass::Container,
        tool_transparent: true,
        path_fidelity: true,
        enforced_readonly: true,
        network_isolation: true,
        enforced_network_allowlist: true,
        secret_egress_substitution: true,
        resource_limits: true,
        custom_rootfs: true,
        package_provisioning: false,
        control_services: Default::default(),
    }
}

fn session_environment(
    network: awaken_session_configuration_contract::SessionNetworkPolicy,
    sandbox: serde_json::Value,
) -> awaken_session_configuration_contract::EnvironmentSnapshot {
    let sandbox: awaken_provisioning_contract::SandboxOverride =
        serde_json::from_value(sandbox).expect("valid SandboxOverride test fixture");
    let config_fingerprint = awaken_session_configuration_contract::EnvironmentFingerprint(
        awaken_agent_contract::stable_fingerprint(&(network.clone(), sandbox.clone())),
    );
    awaken_session_configuration_contract::EnvironmentSnapshot {
        environment_id: "test-environment".into(),
        revision: awaken_environment_contract::EnvironmentRevision(1),
        self_hosted: false,
        config_fingerprint,
        sandbox,
        sandbox_provisioning: Default::default(),
        idle_retention: Default::default(),
        packages: Default::default(),
        prepared_image: None,
        network,
        credential_realization: native_credential_profile(),
    }
}

fn on_tool_use_environment() -> awaken_session_configuration_contract::EnvironmentSnapshot {
    let mut environment = session_environment(
        awaken_session_configuration_contract::SessionNetworkPolicy::Unrestricted,
        serde_json::json!({}),
    );
    environment.sandbox_provisioning = awaken_provisioning_contract::SandboxProvisioning::OnToolUse;
    environment
}

fn resource_transition(
    workspace: &str,
    previous_revision: u64,
    previous: crate::session_resource::ResolvedSessionResources,
    desired_revision: u64,
    desired: crate::session_resource::ResolvedSessionResources,
) -> crate::session_resource::SessionResourceTransition {
    crate::session_resource::SessionResourceTransition::new(
        crate::session_resource::SessionResourceManifest::at_revision(
            workspace,
            previous_revision,
            previous,
        ),
        crate::session_resource::SessionResourceManifest::at_revision(
            workspace,
            desired_revision,
            desired,
        ),
    )
    .expect("test Resource transition belongs to one Workspace")
}

/// One test fixture for the production SkillVersion authority. Callers vary
/// only identity/body/supporting files, so Managed tests cannot accidentally
/// reintroduce host-static SkillSpec setup as a parallel source.
pub(crate) fn frozen_skill_version(
    id: &str,
    name: &str,
    description: &str,
    body: &str,
    supporting_files: &[(&str, &str)],
) -> awaken_skill_store::SkillVersion {
    let mut files = vec![awaken_skill_store::SkillBundleFile {
        path: "SKILL.md".into(),
        content: format!("---\nname: {id}\ndescription: {description}\n---\n{body}").into_bytes(),
        executable: false,
    }];
    files.extend(supporting_files.iter().map(|(path, content)| {
        awaken_skill_store::SkillBundleFile {
            path: (*path).into(),
            content: content.as_bytes().to_vec(),
            executable: false,
        }
    }));
    awaken_skill_store::SkillVersion {
        id: format!("skver-{id}-1").into(),
        skill_id: id.into(),
        version: 1,
        name: name.into(),
        description: description.into(),
        directory: format!("/skills/{id}"),
        bundle_sha256: awaken_skill_store::bundle_sha256(&files),
        files,
        created_unix_nanos: 0,
    }
}

/// One Managed Skill test setup through the Resource pin and immutable version
/// owner. A test may omit the bytes to exercise the same fail-closed path; it
/// never authors a process-local installed Session as a second selection source.
async fn install_pinned_managed_skill_session(
    host: &Arc<ExecutorComponents>,
    managed: &Arc<crate::ExecutorComponents>,
    thread: &str,
    agent: &str,
    environment: awaken_session_configuration_contract::EnvironmentSnapshot,
    version: &awaken_skill_store::SkillVersion,
    seed_version: bool,
) -> Result<(), awaken_runtime_contract::runs::RunError> {
    install_pinned_managed_skill_session_with_tools(
        host,
        managed,
        thread,
        agent,
        environment,
        version,
        seed_version,
        None,
        awaken_session_configuration_contract::SessionSystemPromptSelection::Inherit,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
async fn install_pinned_managed_skill_session_with_tools(
    host: &Arc<ExecutorComponents>,
    managed: &Arc<crate::ExecutorComponents>,
    thread: &str,
    agent: &str,
    environment: awaken_session_configuration_contract::EnvironmentSnapshot,
    version: &awaken_skill_store::SkillVersion,
    seed_version: bool,
    tools: Option<awaken_session_configuration_contract::SessionToolConfiguration>,
    system_prompt: awaken_session_configuration_contract::SessionSystemPromptSelection,
) -> Result<(), awaken_runtime_contract::runs::RunError> {
    let workspace = host.run_assembly.local_workspace().to_string();
    if seed_version {
        host.capabilities
            .tools
            .skills
            .create(
                awaken_skill_store::SkillDefinition {
                    id: version.skill_id.clone(),
                    workspace_id: workspace.clone(),
                    display_title: None,
                    latest_version: version.version,
                    last_version: version.version,
                    timestamps: Default::default(),
                },
                version.clone(),
            )
            .await
            .expect("test SkillStore")
            .expect("create immutable selected Skill version");
    }
    let resources = pinned_skill_resources(version);
    let mut init = bare_session(agent, &workspace);
    init.environment = environment;
    init.resources = resources.clone();
    init.tools = tools;
    install_complete_test_session_for_realization(managed, thread, init, system_prompt).await?;
    managed
        .realization_executor
        .apply_session_inputs(
            thread,
            &resource_transition(&workspace, 0, Default::default(), 0, resources),
        )
        .await
}

fn pinned_skill_resources(
    version: &awaken_skill_store::SkillVersion,
) -> crate::session_resource::ResolvedSessionResources {
    crate::session_resource::ResolvedSessionResources::default()
        .with_skills(vec![crate::session_resource::ResolvedSkillBinding {
            kind: awaken_agent_contract::AgentSkillKind::Custom,
            skill_id: version.skill_id.to_string(),
            version: version.version,
            bundle_sha256: version.bundle_sha256.clone(),
        }])
        .expect("exact Skill Resource binding")
}

/// Test-only proof that a Managed Session was composed with its required
/// SessionApplication port. Individual coordination adapters have their own
/// behavioral fakes; this one admits the ordinary unlimited model-request path
/// and rejects every coordination command, so an environment test cannot
/// accidentally become a second coordination implementation.
struct RejectingSessionAgentCoordination;

fn reject_environment_test_coordination<T>() -> Result<T, awaken_runtime_contract::runs::RunError> {
    Err(awaken_runtime_contract::runs::RunError::internal(
        "environment test must not invoke Session coordination",
    ))
}

#[async_trait::async_trait]
impl awaken_session_execution_contract::SessionAgentCoordination
    for RejectingSessionAgentCoordination
{
    // Fixture rule P1: environment tests must never invoke coordination.
    // Prepared preparation refuses without changing any recorded effect.
    async fn prepare_prepared_session_run_activity(
        &self,
        _session: &awaken_session_types::SessionId,
        _agent: &str,
        _run: &awaken_agent_contract::agent::run::Id,
        _mode: awaken_session_execution_contract::SessionRunActivityAdmissionMode,
    ) -> Result<
        Option<awaken_session_types::SessionRevision>,
        awaken_runtime_contract::runs::RunError,
    > {
        reject_environment_test_coordination()
    }

    // Fixture rule P1: environment tests must never invoke coordination.
    // Prepared admission refuses without changing any recorded effect.
    async fn admit_prepared_session_run_activity(
        &self,
        _session: &awaken_session_types::SessionId,
        _run: &awaken_agent_contract::agent::run::Id,
        _mode: awaken_session_execution_contract::SessionRunActivityAdmissionMode,
        _preparation: awaken_session_execution_contract::PreparedSessionRunActivity,
    ) -> Result<
        awaken_session_execution_contract::SessionRunActivityAdmission,
        awaken_runtime_contract::runs::RunError,
    > {
        reject_environment_test_coordination()
    }

    async fn admit_session_run_activity(
        &self,
        _session_id: &SessionId,
        _agent_id: &str,
        _run_id: &awaken_agent_contract::agent::run::Id,
        _mode: awaken_session_execution_contract::SessionRunActivityAdmissionMode,
    ) -> Result<
        awaken_session_execution_contract::SessionRunActivityAdmission,
        awaken_runtime_contract::runs::RunError,
    > {
        reject_environment_test_coordination()
    }

    async fn admit_session_model_request(
        &self,
        _session_id: &SessionId,
        _thread_id: &awaken_agent_contract::agent::thread::Id,
        _run_id: &awaken_agent_contract::agent::run::Id,
    ) -> Result<bool, awaken_runtime_contract::runs::RunError> {
        Ok(true)
    }

    async fn list_session_agents(
        &self,
        _session_id: &SessionId,
    ) -> Result<
        Vec<awaken_session_execution_contract::SessionAgentRosterEntry>,
        awaken_runtime_contract::runs::RunError,
    > {
        reject_environment_test_coordination()
    }

    async fn send_session_agent_message(
        &self,
        _command: awaken_session_execution_contract::SessionAgentMessageCommand,
    ) -> Result<
        awaken_session_execution_contract::SessionAgentMessageReceipt,
        awaken_runtime_contract::runs::RunError,
    > {
        reject_environment_test_coordination()
    }

    async fn settle_session_agent_boundary(
        &self,
        _command: awaken_session_execution_contract::SessionAgentBoundaryCommand,
    ) -> Result<(), awaken_runtime_contract::runs::RunError> {
        reject_environment_test_coordination()
    }

    async fn finalize_session_agent_boundary(
        &self,
        _command: awaken_session_execution_contract::SessionAgentBoundaryCommand,
    ) -> Result<(), awaken_runtime_contract::runs::RunError> {
        reject_environment_test_coordination()
    }

    async fn interrupt_session_thread(
        &self,
        _session_id: &SessionId,
        _child_thread_id: &awaken_agent_contract::agent::thread::Id,
    ) -> Result<(), awaken_runtime_contract::runs::RunError> {
        reject_environment_test_coordination()
    }

    async fn list_session_child_threads(
        &self,
        _session_id: &SessionId,
        _include_archived: bool,
    ) -> Result<
        Vec<awaken_session_execution_contract::SessionChildThreadSummary>,
        awaken_runtime_contract::runs::RunError,
    > {
        reject_environment_test_coordination()
    }

    async fn archive_session_thread(
        &self,
        _session_id: &SessionId,
        _child_thread_id: &awaken_agent_contract::agent::thread::Id,
    ) -> Result<(), awaken_runtime_contract::runs::RunError> {
        reject_environment_test_coordination()
    }

    async fn reply_session_thread_tool(
        &self,
        _command: awaken_session_contract::SessionThreadToolReplyCommand,
    ) -> Result<(), awaken_runtime_contract::runs::RunError> {
        reject_environment_test_coordination()
    }
}

#[async_trait::async_trait]
impl awaken_session_execution_contract::RetainedSessionAgentCoordination
    for RejectingSessionAgentCoordination
{
    // Fixture decision rules: Local binding retains this same application;
    // ordinary unlimited model admission keeps the base Ok(true), and ordinary
    // coordination keeps its original rejection. These environment-only cases
    // never select a claimed source: either retained callback is a fixture error,
    // not authority to fabricate persistence or a completion receipt.
    async fn admit_claimed_session_model_request(
        &self,
        _: &awaken_session_types::SessionId,
        _: &awaken_agent_contract::agent::thread::Id,
        _: &awaken_agent_contract::agent::run::Id,
        _: awaken_session_application_contract::ClaimedSessionPersistence,
        _: Option<Arc<dyn std::any::Any + Send + Sync>>,
        _condition: Option<&awaken_session_types::SessionPublicationCondition>,
    ) -> Result<
        awaken_session_execution_contract::SessionModelAdmissionCompletion,
        awaken_runtime_contract::runs::RunError,
    > {
        panic!("unused retained environment model admission role was invoked")
    }

    async fn admit_claimed_prepared_session_run_activity(
        &self,
        _: &awaken_session_types::SessionId,
        _: &awaken_agent_contract::agent::run::Id,
        _: awaken_session_execution_contract::SessionRunActivityAdmissionMode,
        _: awaken_session_execution_contract::PreparedSessionRunActivity,
        _: awaken_session_application_contract::PreparedSessionPersistence,
    ) -> Result<
        awaken_session_execution_contract::SessionRunActivityAdmission,
        awaken_runtime_contract::runs::RunError,
    > {
        panic!("unused retained environment prepared activity role was invoked")
    }
}

/// Install the required Session application edge for tests whose subject is
/// unrelated to coordination or budget admission. A process-static strong
/// owner keeps the production-shaped weak edge alive without adding a second
/// behavioral fake to each fixture.
fn install_test_session_application(host: &Arc<ExecutorComponents>) {
    static APPLICATION: std::sync::OnceLock<
        Arc<dyn awaken_session_execution_contract::RetainedSessionAgentCoordination>,
    > = std::sync::OnceLock::new();
    let application = APPLICATION.get_or_init(|| Arc::new(RejectingSessionAgentCoordination));
    crate::test_application_bindings::select_coordination(host, application.clone())
        .expect("install one test Session application authority");
}

/// Install the existing recording coordination authority for tests that cross
/// a real Session activity settlement boundary. Environment-only fixtures use
/// the stricter rejecting authority above so an accidental coordination effect
/// still fails closed.
fn install_recording_session_application(host: &Arc<ExecutorComponents>) {
    static APPLICATION: std::sync::OnceLock<
        Arc<dyn awaken_session_execution_contract::RetainedSessionAgentCoordination>,
    > = std::sync::OnceLock::new();
    let application = APPLICATION.get_or_init(|| {
        Arc::new(crate::coordination::RecordingSessionAgentCoordination::default())
    });
    crate::test_application_bindings::select_coordination(host, application.clone())
        .expect("install recording Session application authority");
}

async fn resource_registry() -> Arc<awaken_resource_application::RegistryApplication> {
    let storage = awaken_resource_store::SqliteResourceStore::in_memory()
        .await
        .expect("open ephemeral Resource Registry");
    let clock = system_clock();
    awaken_resource_application::RegistryApplication::new(Arc::new(storage), clock).into()
}

#[derive(Default)]
pub(super) struct TestResourceLifecycle {
    intents: Mutex<BTreeMap<String, awaken_resource_contract::ResourcePurgeIntent>>,
    references: Mutex<BTreeSet<awaken_resource_contract::ResourceReferenceRecord>>,
    fences: Mutex<BTreeMap<(awaken_resource_contract::ResourceKind, String), String>>,
}

#[async_trait::async_trait]
impl awaken_resource_contract::ResourcePurgeRepository for TestResourceLifecycle {
    async fn put(
        &self,
        intent: awaken_resource_contract::ResourcePurgeIntent,
    ) -> Result<
        awaken_resource_contract::PutResourcePurgeOutcome,
        awaken_resource_contract::ResourcePurgeError,
    > {
        intent.validate()?;
        let mut intents = self.intents.lock().unwrap();
        if let Some(existing) = intents.get(&intent.intent_id) {
            return if existing.same_request(&intent) {
                Ok(awaken_resource_contract::PutResourcePurgeOutcome::Existing)
            } else {
                Err(
                    awaken_resource_contract::ResourcePurgeError::IdempotencyConflict(
                        intent.idempotency_key,
                    ),
                )
            };
        }
        intents.insert(intent.intent_id.clone(), intent);
        Ok(awaken_resource_contract::PutResourcePurgeOutcome::Inserted)
    }

    async fn get(
        &self,
        intent_id: &str,
    ) -> Result<
        Option<awaken_resource_contract::ResourcePurgeIntent>,
        awaken_resource_contract::ResourcePurgeError,
    > {
        Ok(self.intents.lock().unwrap().get(intent_id).cloned())
    }

    async fn recoverable(
        &self,
        _now_unix_ms: u64,
        _limit: usize,
    ) -> Result<
        Vec<awaken_resource_contract::ResourcePurgeIntent>,
        awaken_resource_contract::ResourcePurgeError,
    > {
        Ok(Vec::new())
    }

    async fn save(
        &self,
        _expected_revision: u64,
        intent: awaken_resource_contract::ResourcePurgeIntent,
    ) -> Result<(), awaken_resource_contract::ResourcePurgeError> {
        self.intents
            .lock()
            .unwrap()
            .insert(intent.intent_id.clone(), intent);
        Ok(())
    }
}

#[async_trait::async_trait]
impl awaken_resource_contract::ResourceReferenceIndex for TestResourceLifecycle {
    fn prepare_reference_index(
        self: std::sync::Arc<Self>,
        resource: Option<std::sync::Arc<dyn std::any::Any + Send + Sync>>,
    ) -> Result<
        std::sync::Arc<dyn awaken_resource_contract::ResourceReferenceIndex>,
        awaken_resource_contract::ResourcePurgeError,
    > {
        if resource.is_some() {
            return Err(
                awaken_resource_contract::ResourcePurgeError::Indeterminate {
                    detail: "this fixture does not support retained File effects".into(),
                },
            );
        }
        Ok(self)
    }

    async fn add_reference(
        &self,
        record: awaken_resource_contract::ResourceReferenceRecord,
    ) -> Result<bool, awaken_resource_contract::ResourcePurgeError> {
        Ok(self.references.lock().unwrap().insert(record))
    }

    async fn remove_reference(
        &self,
        record: &awaken_resource_contract::ResourceReferenceRecord,
    ) -> Result<bool, awaken_resource_contract::ResourcePurgeError> {
        Ok(self.references.lock().unwrap().remove(record))
    }

    async fn replace_references(
        &self,
        kind: awaken_resource_contract::ResourceReferenceKind,
        reference_id: &str,
        records: Vec<awaken_resource_contract::ResourceReferenceRecord>,
    ) -> Result<(), awaken_resource_contract::ResourcePurgeError> {
        let mut references = self.references.lock().unwrap();
        references.retain(|record| {
            record.reference.kind != kind || record.reference.reference_id != reference_id
        });
        references.extend(records);
        Ok(())
    }

    async fn references(
        &self,
        target: &awaken_resource_contract::ResourceTarget,
    ) -> Result<
        Vec<awaken_resource_contract::ResourceReference>,
        awaken_resource_contract::ResourcePurgeError,
    > {
        Ok(self
            .references
            .lock()
            .unwrap()
            .iter()
            .filter(|record| &record.target == target)
            .map(|record| record.reference.clone())
            .collect())
    }

    async fn references_for_resource(
        &self,
        kind: awaken_resource_contract::ResourceKind,
        resource_id: &str,
    ) -> Result<
        Vec<awaken_resource_contract::ResourceReferenceRecord>,
        awaken_resource_contract::ResourcePurgeError,
    > {
        Ok(self
            .references
            .lock()
            .unwrap()
            .iter()
            .filter(|record| record.target.kind == kind && record.target.resource_id == resource_id)
            .cloned()
            .collect())
    }
}

#[async_trait::async_trait]
impl awaken_resource_contract::ResourceReclamationFence for TestResourceLifecycle {
    async fn acquire_reclamation(
        &self,
        intent_id: &str,
        target: &awaken_resource_contract::ResourceTarget,
    ) -> Result<
        awaken_resource_contract::AcquireResourceReclamationOutcome,
        awaken_resource_contract::ResourcePurgeError,
    > {
        let key = (target.kind, target.resource_id.clone());
        let mut fences = self.fences.lock().unwrap();
        if let Some(owner) = fences.get(&key) {
            return Ok(if owner == intent_id {
                awaken_resource_contract::AcquireResourceReclamationOutcome::AlreadyOwned
            } else {
                awaken_resource_contract::AcquireResourceReclamationOutcome::Contended
            });
        }
        fences.insert(key, intent_id.into());
        Ok(awaken_resource_contract::AcquireResourceReclamationOutcome::Acquired)
    }

    async fn release_reclamation(
        &self,
        intent_id: &str,
        target: &awaken_resource_contract::ResourceTarget,
    ) -> Result<bool, awaken_resource_contract::ResourcePurgeError> {
        let key = (target.kind, target.resource_id.clone());
        let mut fences = self.fences.lock().unwrap();
        if fences.get(&key).is_some_and(|owner| owner == intent_id) {
            fences.remove(&key);
            Ok(true)
        } else {
            Ok(false)
        }
    }
}

pub(super) fn test_resource_reclamation()
-> Arc<dyn awaken_resource_contract::ResourceReclamationRepository> {
    Arc::new(TestResourceLifecycle::default())
}

/// Authoring shorthand used only by tests. Production crosses the runtime port
/// exclusively as `ResolvedSessionResources`.
#[derive(Clone)]
struct TestInput {
    kind: String,
    id: String,
    mount_path: String,
    access: awaken_resource_contract::ResourceAccess,
    instructions: Option<String>,
    initial_branch: Option<String>,
    initial_commit: Option<String>,
}

use awaken_resource_contract::ResourceAccess;

pub(crate) fn bind_test_memory(
    host: &ExecutorComponents,
    thread: &str,
    store_id: &str,
    writable: bool,
) {
    let config = awaken_resource_contract::MemoryStoreConfigVersion {
        memory_store_id: store_id.to_string().into(),
        version: awaken_resource_contract::ConfigVersion::INITIAL,
        retention_policy: Default::default(),
    };
    let handle = Arc::new(
        awaken_session_run_delivery::PlatformMemoryHandle::from_roles(
            host.resources.memory_stores.clone(),
            store_id.to_string(),
            writable,
        ),
    );
    host.run_assembly
        .installed_sessions
        .install(thread)
        .expect("installed Sessions");
    host.realization_executor
        .staging()
        .register_thread_memory(
            thread,
            Some(Arc::new(awaken_session_run_delivery::MemoryBinding::new(
                thread,
                "default",
                handle,
                Some(test_resource_validator()),
                &config,
                writable,
            ))),
        )
        .expect("installed Sessions");
}

fn managed_with_resource_source(host: Arc<ExecutorComponents>) -> Arc<crate::ExecutorComponents> {
    managed_with_resource_source_using(host, install_test_session_application)
}

fn managed_with_resource_source_using(
    host: Arc<ExecutorComponents>,
    install_coordination: fn(&Arc<ExecutorComponents>),
) -> Arc<crate::ExecutorComponents> {
    install_coordination(&host);
    host
}

fn http_basic_material(username: &str, password: &str) -> awaken_agent_contract::RedactedString {
    let material = awaken_credential_vault::StructuredCredentialMaterial {
        type_id: awaken_credential_contract::HTTP_BASIC_MATERIAL_TYPE.into(),
        fields: std::collections::BTreeMap::from([
            (
                "username".into(),
                awaken_agent_contract::RedactedString::new(username),
            ),
            (
                "password".into(),
                awaken_agent_contract::RedactedString::new(password),
            ),
        ]),
    };
    awaken_credential_vault::encode_structured_material(material)
        .expect("encode HTTP Basic test material")
}

fn effective_resources(
    resources: Vec<TestInput>,
) -> crate::session_resource::ResolvedSessionResources {
    use awaken_resource_contract::{
        BindingId, FileId, MemoryStoreId, RepositoryId, ResourceAccess,
    };
    use awaken_session_configuration_contract::resource::{ResolvedInput, ResolvedInputSource};

    crate::session_resource::ResolvedSessionResources::try_new(
        resources
            .into_iter()
            .enumerate()
            .map(|(index, resource)| {
                let source = match resource.kind.as_str() {
                    "file" => ResolvedInputSource::File {
                        file_id: FileId::from(resource.id.clone()),
                    },
                    "memory_store" => ResolvedInputSource::MemoryStore {
                        memory_store_id: MemoryStoreId::from(resource.id.clone()),
                        config: awaken_resource_contract::MemoryStoreConfigVersion {
                            memory_store_id: resource.id.clone().into(),
                            version: awaken_resource_contract::ConfigVersion::INITIAL,
                            retention_policy: Default::default(),
                        },
                    },
                    "github_repository" => ResolvedInputSource::Repository {
                        repository_id: RepositoryId::new(format!("test-repo-{index}")),
                        config: awaken_resource_contract::RepositoryConfigVersion {
                            repository_id: format!("test-repo-{index}").into(),
                            version: awaken_resource_contract::ConfigVersion::INITIAL,
                            remote_url: resource.id,
                            credential_binding: None,
                            initial_branch: resource.initial_branch,
                            initial_commit: resource.initial_commit,
                            clone_policy: Default::default(),
                        },
                        credential: None,
                    },
                    kind => panic!("unsupported test input kind {kind}"),
                };
                ResolvedInput {
                    created_at_unix_ms: None,
                    updated_at_unix_ms: None,
                    binding_id: BindingId::new(format!("test-input-{index}")),
                    source,
                    mount_path: resource.mount_path,
                    access: match (resource.kind.as_str(), resource.access) {
                        ("file", _) | (_, ResourceAccess::ReadOnly) => ResourceAccess::ReadOnly,
                        (_, ResourceAccess::ReadWrite) => ResourceAccess::ReadWrite,
                    },
                    instructions: resource.instructions,
                }
            })
            .collect(),
        Vec::new(),
    )
    .unwrap()
}

fn effective_repository(
    id: &str,
    url: &str,
    mount_path: &str,
    credential_binding: Option<String>,
) -> crate::session_resource::ResolvedSessionResources {
    let holder = awaken_credential_contract::CredentialRealizationProfile::self_hosted_native()
        .resource_holder;
    let credential = credential_binding.as_ref().map(|binding| {
        Box::new(crate::session_resource::ResolvedRepositoryCredential {
            access: awaken_agent_contract::credential::CredentialAccess::new(
                awaken_agent_contract::credential::CredentialRef {
                    id: binding.clone(),
                    revision: 1,
                },
                awaken_agent_contract::credential::CredentialMaterialSource::ControlPlaneReference,
                crate::session_resource::repository_transport_credential_usage(),
                awaken_agent_contract::credential::CredentialExecutionPolicy::exact(
                    holder.clone(),
                    awaken_agent_contract::credential::ModelExposurePolicy::Forbidden,
                ),
            )
            .with_target(
                crate::session_resource::repository_transport_credential_target(url)
                    .expect("HTTPS Repository target"),
            ),
            selected_plaintext_holder: holder,
        })
    });
    crate::session_resource::ResolvedSessionResources::try_new(
        vec![crate::session_resource::ResolvedInput {
            created_at_unix_ms: None,
            updated_at_unix_ms: None,
            binding_id: awaken_resource_contract::BindingId::from("test-repository"),
            source: crate::session_resource::ResolvedInputSource::Repository {
                repository_id: awaken_resource_contract::RepositoryId::from(id),
                config: awaken_resource_contract::RepositoryConfigVersion {
                    repository_id: id.into(),
                    version: awaken_resource_contract::ConfigVersion::INITIAL,
                    remote_url: url.into(),
                    credential_binding,
                    initial_branch: None,
                    initial_commit: None,
                    clone_policy: Default::default(),
                },
                credential,
            },
            mount_path: mount_path.into(),
            access: awaken_resource_contract::ResourceAccess::ReadWrite,
            instructions: None,
        }],
        Vec::new(),
    )
    .unwrap()
}

struct FixedRepositoryTransport(awaken_resource_contract::RepositoryTransport);

#[async_trait::async_trait]
impl crate::RepositoryBindingVerifier<crate::ResourceOperationFence> for FixedRepositoryTransport {
    async fn verify(
        &self,
        _workspace_id: &str,
        _repository_id: &str,
        _config_version: awaken_resource_contract::ConfigVersion,
        _authority: Option<&crate::ResourceOperationFence>,
    ) -> Result<
        awaken_resource_contract::RepositoryTransport,
        awaken_resource_contract::RepositoryBindingVerifierError,
    > {
        Ok(self.0.clone())
    }
}

type RepositoryVerificationCall = (
    String,
    String,
    awaken_resource_contract::ConfigVersion,
    Option<crate::ResourceOperationFence>,
);

#[derive(Default)]
struct SequencedRepositoryTransport {
    calls: AtomicUsize,
    seen: Mutex<Vec<RepositoryVerificationCall>>,
    next_error: Mutex<Option<awaken_resource_contract::RepositoryBindingVerifierError>>,
    next_transport: Mutex<Option<awaken_resource_contract::RepositoryTransport>>,
    next_gate: Mutex<Option<(Arc<tokio::sync::Notify>, Arc<tokio::sync::Notify>)>>,
}

#[async_trait::async_trait]
impl crate::RepositoryBindingVerifier<crate::ResourceOperationFence>
    for SequencedRepositoryTransport
{
    async fn verify(
        &self,
        workspace_id: &str,
        repository_id: &str,
        config_version: awaken_resource_contract::ConfigVersion,
        authority: Option<&crate::ResourceOperationFence>,
    ) -> Result<
        awaken_resource_contract::RepositoryTransport,
        awaken_resource_contract::RepositoryBindingVerifierError,
    > {
        let sequence = self.calls.fetch_add(1, Ordering::SeqCst) + 1;
        self.seen.lock().unwrap().push((
            workspace_id.to_owned(),
            repository_id.to_owned(),
            config_version,
            authority.cloned(),
        ));
        let gate = self.next_gate.lock().unwrap().take();
        if let Some((entered, release)) = gate {
            entered.notify_one();
            release.notified().await;
        }
        if let Some(error) = self.next_error.lock().unwrap().take() {
            return Err(error);
        }
        if let Some(transport) = self.next_transport.lock().unwrap().take() {
            return Ok(transport);
        }
        Ok(
            awaken_resource_contract::RepositoryTransport::GatewayMediated {
                remote_url: "https://gateway.internal/git/repo-platform".into(),
                capability: awaken_resource_contract::RepositoryGatewayCapability::new(format!(
                    "repository-capability-{sequence}"
                ))?,
                expires_at_unix_ms: None,
            },
        )
    }
}

fn memory_mount_store_id(mount: &awaken_provisioning_contract::MountRequirement) -> &str {
    let awaken_provisioning_contract::MountSource::MemoryStore { store_id, .. } = &mount.source
    else {
        panic!("expected a governed memory-store source")
    };
    store_id
}

fn test_memory_store_id() -> String {
    format!(
        "test-memory-store-{}",
        BASE_SEQ.fetch_add(1, Ordering::SeqCst)
    )
}

/// A model that blocks on its second inference (the first revision round) until
/// a gate is released, so a concurrent `interrupt` can land while the outcome
/// loop is mid-run. Its reply never contains the rubric, so the guard steers.
struct GatedModel {
    gate: Arc<tokio::sync::Notify>,
    reached: Arc<tokio::sync::Notify>,
    calls: AtomicUsize,
}

#[async_trait::async_trait]
impl LlmExecutor for GatedModel {
    async fn infer(
        &self,
        _request: ChatRequest,
    ) -> awaken_runtime_contract::llm::Result<ChatResponse> {
        let call = self.calls.fetch_add(1, Ordering::SeqCst);
        if call == 2 {
            self.reached.notify_one();
            self.gate.notified().await;
        }
        Ok(ChatResponse {
            output: AssistantOutput::text(if call == 1 {
                r#"{"result":"needs_revision","explanation":"finish the deliverable"}"#
            } else {
                "a rough draft"
            }),
            usage: None,
            stop_reason: None,
        })
    }
}

/// Compile the one complete projection corresponding to `SessionInit` test
/// data. C1 empty/nonempty initial Resources and C2 absent/present model
/// coordinates produce E1 one baseline plus E2 the exact Empty->desired
/// transition input; neither compilation nor Dispatch installation grants I/O.
fn compile_complete_test_session_projection(
    managed: &Arc<crate::ExecutorComponents>,
    init: awaken_session_configuration_contract::SessionInit,
    system_prompt: awaken_session_configuration_contract::SessionSystemPromptSelection,
) -> awaken_session_execution_contract::FrozenSessionProjection {
    let awaken_session_configuration_contract::SessionInit {
        workspace_id,
        agent_id,
        delegate_ids,
        tools,
        resource_revision,
        resources,
        model,
        runtime,
        environment,
    } = init;
    let model = model.unwrap_or_else(|| "stub".into());
    let runtime = runtime.unwrap_or_else(|| "default".into());
    let tools = tools.unwrap_or_else(|| {
        awaken_session_configuration_contract::SessionToolConfiguration::from_capabilities(
            &awaken_session_execution_contract::CapabilityRuntime::capabilities(
                managed.capabilities.as_ref(),
            )
            .expect("healthy registry"),
        )
    });
    let publication = managed
        .capabilities
        .agent
        .agent_publications
        .as_ref()
        .and_then(|source| {
            source
                .current(
                    &workspace_id,
                    &awaken_runtime_contract::snapshot::AgentId(agent_id.clone()),
                )
                .expect("fixture publication source is readable")
        });
    let primary = publication.as_ref().map_or_else(
        || {
            awaken_runtime_contract::resolved::ResolvedModelCandidate::host(
                awaken_runtime_contract::resolved::ModelBinding::new(
                    "test",
                    model.clone(),
                    runtime.clone(),
                ),
            )
        },
        |publication| publication.resolved_spec.model_binding.clone(),
    );
    let published_model = primary.binding().identity().1.to_owned();
    let published_runtime = primary.binding().identity().2.to_owned();
    let model_override = Some(
        awaken_session_configuration_contract::SessionModelOverride {
            publication: Some(Box::new(
                awaken_session_configuration_contract::SessionModelPublication {
                    primary,
                    candidates: publication
                        .as_ref()
                        .map(|publication| publication.resolved_spec.model_candidates.clone())
                        .unwrap_or_default(),
                },
            )),
            inference: Default::default(),
        },
    );
    // The same creation owner freezes a real system selection before Runtime
    // projection. Inherit passes the exact old compile inputs/model reference,
    // Managed policy and no application origin to its unchanged private kernel;
    // Replace never mutates an already compiled baseline or executable spec.
    let compiled = awaken_session_configuration_contract::SessionCreationIntent {
        control: awaken_session_configuration_contract::ControlSessionCreationInputs {
            mutation_policy:
                awaken_session_configuration_contract::resource::SessionMutationPolicy::Managed,
            application_origin: None,
            environment,
            runtime_placement: awaken_session_types::SessionRuntimePlacement::Worker,
            mcp_authoring: Default::default(),
            agent_id,
            agent_revision: None,
            inline_agent_publication: None,
            model: published_model.clone(),
            execution_model_ref: published_model,
            model_override,
            system_prompt,
            runtime: Some(published_runtime),
            delegate_ids,
            toolsets: Vec::new(),
            mounts: Vec::new(),
            env: Vec::new(),
            prompts: Vec::new(),
            transcript_prefix: None,
            resources,
            initial_mcp: Vec::new(),
        },
    }
    .finalize()
    .expect("complete canonical test Session creation");
    let baseline = compiled.baseline;
    let resources = compiled.initial_resources;
    let previous = crate::session_resource::SessionResourceManifest::at_revision(
        workspace_id.clone(),
        0,
        crate::session_resource::ResolvedSessionResources::default(),
    );
    awaken_session_execution_contract::FrozenSessionProjection {
        bound_source_end: None,
        workspace_id,
        revision: awaken_session_types::SessionRevision(1),
        baseline,
        agent_publication: publication,
        environment_materialization: None,
        environment: Default::default(),
        resource_revision,
        resources,
        previous_resource_manifest: Some(previous),
        tools,
        mcp: Vec::new(),
        request_context: Vec::new(),
    }
}

/// Install Dispatch facts only. Physical Managed tests must select the real
/// Root fixture before Host construction rather than acquire an Unowned grant.
async fn install_complete_test_session(
    managed: &Arc<crate::ExecutorComponents>,
    thread: &str,
    init: awaken_session_configuration_contract::SessionInit,
    system_prompt: awaken_session_configuration_contract::SessionSystemPromptSelection,
) -> Result<(), awaken_runtime_contract::runs::RunError> {
    awaken_session_execution_contract::RealizationRuntime::install_session_projection(
        &*managed.run_assembly,
        thread,
        compile_complete_test_session_projection(managed, init, system_prompt),
        awaken_session_execution_contract::SessionProjectionInstallMode::Dispatch,
    )
    .await
    .map_err(Into::into)
}

#[async_trait::async_trait]
trait CompleteTestSessionFixture {
    async fn install_complete_test_session(
        &self,
        thread: &str,
        init: awaken_session_configuration_contract::SessionInit,
    ) -> Result<(), awaken_runtime_contract::runs::RunError>;
}

#[async_trait::async_trait]
impl CompleteTestSessionFixture for Arc<crate::ExecutorComponents> {
    async fn install_complete_test_session(
        &self,
        thread: &str,
        init: awaken_session_configuration_contract::SessionInit,
    ) -> Result<(), awaken_runtime_contract::runs::RunError> {
        install_complete_test_session(
            self,
            thread,
            init,
            awaken_session_configuration_contract::SessionSystemPromptSelection::Inherit,
        )
        .await
    }
}

/// Add the ordinary Session realization authority used by fixtures that must
/// create a physical Environment and later mutate it. C1 a complete Dispatch
/// projection plus C2 one live lease and binding sink produce E1 a fenced V2
/// handle with exact owned-path evidence; tests never synthesize that handle.
async fn install_complete_test_session_for_realization(
    managed: &Arc<crate::ExecutorComponents>,
    thread: &str,
    init: awaken_session_configuration_contract::SessionInit,
    system_prompt: awaken_session_configuration_contract::SessionSystemPromptSelection,
) -> Result<(), awaken_runtime_contract::runs::RunError> {
    managed
        .run_assembly
        .install_test_environment_binding_sink(Arc::new(BindingOrderSink {
            host: Arc::downgrade(managed),
            authorize_calls: AtomicUsize::new(0),
            calls: AtomicUsize::new(0),
            observed_before_publish: AtomicBool::new(false),
            fail: false,
            require_realization: false,
            owned_session_id: None,
            committed_environment: None,
        }));
    install_complete_test_session(managed, thread, init, system_prompt).await?;
    managed
        .run_assembly
        .install_session_realization_lease(
            thread,
            crate::session_resource::SessionRealizationLease {
                owner: "runtime-host-test".into(),
                runtime_incarnation: format!("runtime-host-test-{thread}"),
                epoch: 1,
                expires_at_unix_ms: u64::MAX,
            },
        )
        .unwrap();
    Ok(())
}

/// A trivial model for resource-lifecycle Runs.
struct OkModel;

#[async_trait::async_trait]
impl LlmExecutor for OkModel {
    async fn infer(
        &self,
        _request: ChatRequest,
    ) -> awaken_runtime_contract::llm::Result<ChatResponse> {
        Ok(ChatResponse {
            output: AssistantOutput::text("ok"),
            usage: None,
            stop_reason: None,
        })
    }
}

struct BindingOrderSink {
    host: std::sync::Weak<ExecutorComponents>,
    authorize_calls: AtomicUsize,
    calls: AtomicUsize,
    observed_before_publish: std::sync::atomic::AtomicBool,
    fail: bool,
    require_realization: bool,
    owned_session_id: Option<String>,
    committed_environment:
        Option<Arc<Mutex<Option<awaken_session_contract::SessionEnvironmentState>>>>,
}

fn test_committed_environment(
    receipt: awaken_session_contract::SessionEnvironmentReceipt,
) -> awaken_session_contract::SessionEnvironmentState {
    let generation = awaken_session_contract::SandboxGeneration::new(
        &receipt.session_id,
        1,
        u64::MAX,
        "test-environment",
        "test-image",
    );
    awaken_session_contract::SessionEnvironmentState::Resident {
        binding: receipt.binding,
        effect_id: Some(receipt.effect_id),
        generation: Some(generation),
        idle_since_unix_ms: None,
    }
}

#[async_trait::async_trait]
impl awaken_session_execution_contract::SessionEnvironmentBindingSink for BindingOrderSink {
    async fn authorize(
        &self,
        intent: &awaken_session_contract::SessionEnvironmentEffectIntent,
    ) -> Result<
        awaken_session_contract::SessionEnvironmentEffectAuthorization,
        awaken_runtime_contract::runs::RunError,
    > {
        self.authorize_calls.fetch_add(1, Ordering::SeqCst);
        if self
            .owned_session_id
            .as_deref()
            .is_some_and(|owned| owned != intent.session_id())
        {
            Ok(
                awaken_session_contract::SessionEnvironmentEffectAuthorization::Unowned {
                    intent: Box::new(intent.clone()),
                },
            )
        } else if self.require_realization && intent.realization().is_none() {
            Err(
                awaken_runtime_contract::runs::RunError::unavailable_classified(
                    "session_realization_stale",
                    "replacement realization is not installed",
                ),
            )
        } else {
            Ok(
                awaken_session_contract::SessionEnvironmentEffectAuthorization::Authorized {
                    intent: Box::new(intent.clone()),
                },
            )
        }
    }

    async fn persist(
        &self,
        receipt: awaken_session_contract::SessionEnvironmentReceipt,
    ) -> Result<
        awaken_session_contract::SessionEnvironmentState,
        awaken_runtime_contract::runs::RunError,
    > {
        self.calls.fetch_add(1, Ordering::SeqCst);
        let host = self.host.upgrade().expect("host remains live");
        self.observed_before_publish.store(
            host.realization_executor
                .environments()
                .session_environment(receipt.session_id.as_str())
                .await
                .expect("installed Sessions")
                .is_none(),
            Ordering::SeqCst,
        );
        if self.fail {
            Err(awaken_runtime_contract::runs::RunError::unavailable(
                "binding store unavailable",
            ))
        } else {
            let committed = test_committed_environment(receipt);
            if let Some(recorded) = &self.committed_environment {
                *recorded.lock().unwrap() = Some(committed.clone());
            }
            Ok(committed)
        }
    }
}

// ---------------------------------------------------------------------------
// Resource-plane seam coverage: Runtime consumes one effective Session manifest.
//   G1 consistency  — prompt path/access == realized mount path/access
//   G4 fail-closed  — an effective resource with missing backing aborts preparation
//   G5 distribution — a worker activates carried inputs without an authoring DB
// ---------------------------------------------------------------------------

/// A bare session for `agent` with no wire resources — the common "just run the agent"
/// path where only its bound resources apply.
#[cfg(test)]
fn bare_session(
    agent: &str,
    workspace: &str,
) -> awaken_session_configuration_contract::SessionInit {
    awaken_session_configuration_contract::SessionInit {
        workspace_id: workspace.into(),
        agent_id: agent.into(),
        delegate_ids: Vec::new(),
        tools: None,
        resource_revision: 0,
        resources: Default::default(),
        model: None,
        runtime: None,
        environment: session_environment(
            awaken_session_configuration_contract::SessionNetworkPolicy::Unrestricted,
            serde_json::json!({}),
        ),
    }
}

/// Calls the client-executed tool `lookup` until it sees a tool result, then ends
/// by echoing what the result carried — so a test can prove the delivered client
/// result actually reached the model's next inference.
struct ClientLookupModel;

#[async_trait::async_trait]
impl LlmExecutor for ClientLookupModel {
    async fn infer(
        &self,
        request: ChatRequest,
    ) -> awaken_runtime_contract::llm::Result<ChatResponse> {
        use awaken_tool_contract::tool::ToolCall;
        let tool_text = request
            .messages
            .iter()
            .filter(|m| m.role == Role::Tool)
            .flat_map(|m| m.content.iter())
            .filter_map(|b| match b {
                ContentBlock::ToolResult { content, .. } => Some(block_text(content)),
                _ => None,
            })
            .collect::<Vec<_>>()
            .join(",");
        let output = if tool_text.is_empty() {
            AssistantOutput::from_tool_calls(vec![ToolCall {
                call_id: "c1".into(),
                tool_id: "lookup".into(),
                arguments: serde_json::json!({ "q": "weather" }),
            }])
        } else {
            AssistantOutput::text(format!("result was {tool_text}"))
        };
        Ok(ChatResponse {
            output,
            usage: None,
            stop_reason: None,
        })
    }
}

#[derive(Clone)]
enum TerminalRecoveryScenario {
    Observation(Result<pc::SandboxObservation, pc::SandboxError>),
    OrphanClaim,
    TotalAbsence,
    UnavailableAuxiliaryMemory,
    Disposing,
    LiveMemory,
    Restoring,
}

struct TerminalRecoveryProvider {
    restored_disposals: Mutex<Vec<pc::SandboxDisposalAuthorization>>,
    events: Arc<Mutex<Vec<&'static str>>>,
    scenario: TerminalRecoveryScenario,
    fence_refresh_probe: Option<Arc<TerminalFenceRefreshProbe>>,
}

#[derive(Default)]
struct TerminalFenceRefreshProbe {
    physical_disposal_entries: Mutex<Vec<pc::SandboxDisposalAuthorization>>,

    retention_entered: tokio::sync::Notify,
    retention_release: tokio::sync::Notify,
    retention_source_handle: Mutex<Option<pc::SandboxHandle>>,
    restored_release: tokio::sync::Notify,
    artifact_entered: tokio::sync::Notify,
    artifact_release: tokio::sync::Notify,
    memory_entered: tokio::sync::Notify,
    memory_release: tokio::sync::Notify,
    checkpoint_entered: tokio::sync::Notify,
    checkpoint_release: tokio::sync::Notify,
    fences: Mutex<Vec<(&'static str, pc::SandboxEffectFence)>>,
}

impl TerminalFenceRefreshProbe {
    fn record(&self, boundary: &'static str, fence: &pc::SandboxEffectFence) {
        self.fences.lock().unwrap().push((boundary, fence.clone()));
    }
}

#[async_trait::async_trait]
impl awaken_provisioning_contract::SandboxReadiness for TerminalRecoveryProvider {
    fn supports_resident_quiescence(&self) -> bool {
        false
    }

    fn capabilities(&self) -> pc::SandboxCapabilities {
        managed_test_container_capabilities()
    }

    fn checkpoint_formats(&self) -> Vec<String> {
        Vec::new()
    }

    async fn probe_ready(&self) -> Result<(), pc::SandboxError> {
        Ok(())
    }
}

#[async_trait::async_trait]
impl awaken_provisioning_contract::SandboxProvider for TerminalRecoveryProvider {
    type Environment = dyn awaken_provisioning_contract::SessionSandbox;

    fn adoption_layout(
        &self,
        handle: &awaken_provisioning_contract::SandboxHandle,
    ) -> Result<
        awaken_provisioning_contract::SandboxAdoptionLayout,
        awaken_provisioning_contract::SandboxError,
    > {
        awaken_sandbox_container::container_adoption_layout(handle)
    }

    async fn prewarm_images(
        &self,
        _specs: &[awaken_provisioning_contract::SandboxSpec],
    ) -> Result<(), awaken_provisioning_contract::SandboxError> {
        Ok(())
    }

    fn validate_closed_observation(
        &self,
        handle: &awaken_provisioning_contract::SandboxHandle,
        observation: &awaken_provisioning_contract::SandboxObservation,
    ) -> Result<(), awaken_provisioning_contract::SandboxError> {
        awaken_sandbox_container::validate_container_closed_observation(handle, observation)
    }

    fn claim_for_effect<'a>(
        &'a self,
        spec: &'a awaken_provisioning_contract::SandboxSpec,
        effect: awaken_provisioning_contract::SandboxEffect<'a>,
        intent: awaken_provisioning_contract::SandboxRealizationIntent,
    ) -> awaken_provisioning_contract::ClaimedEffect<
        'a,
        std::sync::Arc<dyn awaken_provisioning_contract::SessionSandbox>,
    > {
        let claim = awaken_provisioning_contract::EffectClaim::in_process(
            awaken_provisioning_contract::test_support::retain_abandoned_effect(spec.scope.clone()),
        );
        awaken_provisioning_contract::ClaimedEffect::new(claim, async move {
            intent.admit_under(effect)?;
            match effect {
                awaken_provisioning_contract::SandboxEffect::Unattached => {
                    let _spec = spec;

                    Err(pc::SandboxError::unsupported(
                        "absent-auxiliary fixture never creates a container",
                    ))
                }
                awaken_provisioning_contract::SandboxEffect::Fenced { fence, authority } => {
                    let _spec = spec;
                    let _effect_fence = fence;
                    let _authority = authority;
                    let _intent = intent;

                    Err(pc::SandboxError::unsupported(
                        "absent-auxiliary fixture never creates a container",
                    ))
                }
            }
        })
    }

    async fn observe(
        &self,
        adoption: awaken_provisioning_contract::SandboxAdoption<'_>,
        basis: pc::SandboxObservationBasis<'_>,
    ) -> Result<pc::SandboxObservation, pc::SandboxError> {
        if matches!(basis, pc::SandboxObservationBasis::Unattached)
            && !matches!(self.scenario, TerminalRecoveryScenario::Observation(_))
        {
            return Err(pc::SandboxError::unsupported(
                "terminal recovery fixture observes only under an effect fence",
            ));
        }
        let physical_incarnation = adoption
            .handle
            .container_physical_incarnation()?
            .to_string();
        match &self.scenario {
            TerminalRecoveryScenario::Observation(outcome) => {
                assert!(matches!(
                    adoption.observation_purpose,
                    pc::SandboxObservationPurpose::WorkerRetirement { .. }
                ));
                self.events.lock().unwrap().push("observe-source-retention");
                if let Some(probe) = &self.fence_refresh_probe {
                    probe.retention_entered.notify_one();
                    probe.retention_release.notified().await;
                }
                outcome.clone()
            }
            TerminalRecoveryScenario::OrphanClaim => {
                self.events.lock().unwrap().push("observe-orphan-claim");
                Ok(pc::SandboxObservation::Incompatible {
                    reason: "live continuation claim has no source Pod cleanup gate".into(),
                })
            }
            TerminalRecoveryScenario::TotalAbsence => {
                self.events.lock().unwrap().push("observe-total-absence");
                Ok(pc::SandboxObservation::DefinitivelyUnavailable {
                    physical_incarnation: Some(physical_incarnation),
                })
            }
            TerminalRecoveryScenario::UnavailableAuxiliaryMemory => {
                self.events
                    .lock()
                    .unwrap()
                    .push("observe-unavailable-memory");
                Ok(pc::SandboxObservation::DefinitivelyUnavailable {
                    physical_incarnation: Some(physical_incarnation),
                })
            }
            TerminalRecoveryScenario::Disposing => {
                self.events.lock().unwrap().push("observe-disposing");
                Ok(pc::SandboxObservation::Disposing {
                    physical_incarnation,
                })
            }
            TerminalRecoveryScenario::LiveMemory => {
                self.events.lock().unwrap().push("observe-live-memory");
                Ok(pc::SandboxObservation::Ready)
            }
            TerminalRecoveryScenario::Restoring => Err(pc::SandboxError::unsupported(
                "Restoring terminal cleanup must not observe an ordinary Environment",
            )),
        }
    }

    async fn adopt_for_effect(
        &self,
        adoption: awaken_provisioning_contract::SandboxAdoption<'_>,
        effect: awaken_provisioning_contract::SandboxEffect<'_>,
    ) -> Result<
        std::sync::Arc<dyn awaken_provisioning_contract::SessionSandbox>,
        awaken_provisioning_contract::SandboxError,
    > {
        match effect {
            awaken_provisioning_contract::SandboxEffect::Unattached => {
                let _adoption = adoption;

                Err(pc::SandboxError::unsupported(
                    "absent-auxiliary fixture never adopts a live container",
                ))
            }
            awaken_provisioning_contract::SandboxEffect::Fenced { fence, authority } => {
                let effect_fence = fence;

                if !matches!(self.scenario, TerminalRecoveryScenario::LiveMemory) {
                    return Err(pc::SandboxError::unsupported(
                        "non-live terminal recovery fixture cannot be ordinarily adopted",
                    ));
                }
                pc::with_current_sandbox_effect(effect_fence, authority, |_| {
                    self.events.lock().unwrap().push("adopt-live-memory");
                    Ok(())
                })?;
                Ok(Arc::new(TerminalRecoveryEnvironment {
                    handle: adoption.handle.clone(),
                    events: self.events.clone(),
                    mode: TerminalRecoveryEnvironmentMode::LiveMemory,
                    fence_refresh_probe: self.fence_refresh_probe.clone(),
                }))
            }
        }
    }

    async fn prepare_terminal_for_effect(
        &self,
        _spec: &pc::SandboxSpec,
        handle: Option<&pc::SandboxHandle>,
        expected_effect_fence: Option<&pc::SandboxEffectFence>,
        terminal_effect_fence: &pc::SandboxEffectFence,
        authority: &dyn pc::CurrentExecutionAuthority,
    ) -> Result<Option<Arc<dyn awaken_provisioning_contract::SessionSandbox>>, pc::SandboxError>
    {
        // Input observation only: this does not certify the source domain or
        // grant disposal. The existing effect guard below remains required.
        if let (Some(probe), Some(original)) = (&self.fence_refresh_probe, expected_effect_fence) {
            probe
                .fences
                .lock()
                .unwrap()
                .push(("original-create-input", original.clone()));
        }
        pc::with_current_sandbox_effect::<
            Option<Arc<dyn awaken_provisioning_contract::SessionSandbox>>,
        >(terminal_effect_fence, authority, |_| match &self.scenario {
            TerminalRecoveryScenario::Observation(_) => Err(pc::SandboxError::unsupported(
                "retention read fixture grants no terminal preparation",
            )),
            TerminalRecoveryScenario::OrphanClaim => Err(pc::SandboxError::unsupported(
                "orphan-claim observation must fail before terminal preparation",
            )),
            TerminalRecoveryScenario::TotalAbsence => {
                self.events.lock().unwrap().push("prepare-total-absence");
                Ok(None)
            }
            TerminalRecoveryScenario::UnavailableAuxiliaryMemory => {
                self.events
                    .lock()
                    .unwrap()
                    .push("reconstruct-unavailable-memory");
                Ok(Some(Arc::new(TerminalRecoveryEnvironment {
                    handle: handle
                        .ok_or_else(|| {
                            pc::SandboxError::unsupported(
                                "unavailable auxiliary Memory fixture requires its durable handle",
                            )
                        })?
                        .clone(),
                    events: self.events.clone(),
                    mode: TerminalRecoveryEnvironmentMode::UnavailableAuxiliaryMemory,
                    fence_refresh_probe: self.fence_refresh_probe.clone(),
                })))
            }
            TerminalRecoveryScenario::Disposing => {
                self.events.lock().unwrap().push("prepare-disposing");
                Ok(Some(Arc::new(TerminalRecoveryEnvironment {
                    handle: handle
                        .ok_or_else(|| {
                            pc::SandboxError::unsupported(
                                "disposing fixture requires an exact durable handle",
                            )
                        })?
                        .clone(),
                    events: self.events.clone(),
                    mode: TerminalRecoveryEnvironmentMode::Disposing,
                    fence_refresh_probe: self.fence_refresh_probe.clone(),
                })))
            }
            TerminalRecoveryScenario::LiveMemory => {
                self.events.lock().unwrap().push("prepare-live-memory");
                Ok(Some(Arc::new(TerminalRecoveryEnvironment {
                    handle: handle
                        .ok_or_else(|| {
                            pc::SandboxError::unsupported(
                                "live Memory fixture requires an exact durable handle",
                            )
                        })?
                        .clone(),
                    events: self.events.clone(),
                    mode: TerminalRecoveryEnvironmentMode::LiveMemory,
                    fence_refresh_probe: self.fence_refresh_probe.clone(),
                })))
            }
            TerminalRecoveryScenario::Restoring => Err(pc::SandboxError::unsupported(
                "Restoring terminal cleanup must use exact target disposal",
            )),
        })
    }

    fn restoration(
        &self,
    ) -> awaken_provisioning_contract::SandboxRestoration<
        '_,
        std::sync::Arc<dyn awaken_provisioning_contract::SessionSandbox>,
    > {
        awaken_provisioning_contract::SandboxRestoration::Targets(self)
    }
}

impl awaken_provisioning_contract::SandboxInstallation for TerminalRecoveryProvider {
    fn install_memory_mounter(
        &self,
        _mounter: std::sync::Arc<dyn awaken_provisioning_contract::MemoryMounter>,
    ) {
    }

    fn install_secret_broker(
        &self,
        _broker: std::sync::Arc<dyn awaken_provisioning_contract::SecretBroker>,
    ) {
    }
}

#[async_trait::async_trait]
impl pc::RestoreTargetProvider<Arc<dyn awaken_provisioning_contract::SessionSandbox>>
    for TerminalRecoveryProvider
{
    async fn acquire_restore(
        &self,
        _spec: &pc::SandboxSpec,
        _request: &pc::SandboxRestoreRequest,
        _effect: awaken_provisioning_contract::SandboxEffect<'_>,
    ) -> Result<
        pc::SandboxRestoreTarget<Arc<dyn awaken_provisioning_contract::SessionSandbox>>,
        pc::SandboxError,
    > {
        Err(pc::SandboxError::unsupported(
            "terminal recovery fixture never acquires a restore target",
        ))
    }

    async fn dispose_restored(
        &self,
        _spec: &pc::SandboxSpec,
        _request: &pc::SandboxRestoreRequest,
        authorization: &pc::SandboxDisposalAuthorization,
        authority: &dyn pc::CurrentExecutionAuthority,
    ) -> Result<(), pc::SandboxError> {
        if !matches!(self.scenario, TerminalRecoveryScenario::Restoring) {
            return Err(pc::SandboxError::unsupported(
                "non-Restoring fixture cannot dispose a restore target",
            ));
        }
        authorization.validate()?;
        pc::with_current_sandbox_effect(authorization.effect_fence(), authority, |_| Ok(()))?;
        self.restored_disposals
            .lock()
            .unwrap()
            .push(authorization.clone());
        self.events.lock().unwrap().push("dispose-restored");
        if let Some(probe) = &self.fence_refresh_probe {
            probe.restored_release.notified().await;
        }
        // Intentionally return the admitted backend result even after proof
        // loss. TR4 must exercise the Host's own post-response guard rather
        // than pass because this fixture preemptively rejects the response.
        Ok(())
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum TerminalRecoveryEnvironmentMode {
    Disposing,
    UnavailableAuxiliaryMemory,
    LiveMemory,
}

struct TerminalRecoveryEnvironment {
    handle: pc::SandboxHandle,
    events: Arc<Mutex<Vec<&'static str>>>,
    mode: TerminalRecoveryEnvironmentMode,
    fence_refresh_probe: Option<Arc<TerminalFenceRefreshProbe>>,
}

#[async_trait::async_trait]
impl pc::Sandbox for TerminalRecoveryEnvironment {
    async fn dispose_unattached(&self) -> Result<(), pc::SandboxError> {
        self.dispose().await
    }

    fn id(&self) -> &str {
        &self.handle.sandbox_id
    }

    fn handle(&self) -> pc::SandboxHandle {
        if self.mode == TerminalRecoveryEnvironmentMode::LiveMemory
            && let Some(handle) = self
                .fence_refresh_probe
                .as_ref()
                .and_then(|probe| probe.retention_source_handle.lock().unwrap().clone())
        {
            return handle;
        }
        self.handle.clone()
    }

    fn checkpointing(&self) -> Option<&dyn pc::CheckpointingSandbox> {
        Some(self)
    }

    async fn spawn(
        &self,
        _command: pc::Command,
    ) -> Result<Box<dyn pc::ProcessHandle>, pc::SandboxError> {
        self.events.lock().unwrap().push("spawn-live-io");
        Err(pc::SandboxError::unsupported(
            "terminal recovery fixture must not spawn a process",
        ))
    }

    async fn attach(
        &self,
        _requirement: pc::MountRequirement,
    ) -> Result<pc::RealizedMount, pc::SandboxError> {
        Err(pc::SandboxError::unsupported(
            "terminal recovery fixture must not attach a mount",
        ))
    }

    async fn artifacts(&self) -> Result<Vec<pc::Artifact>, pc::SandboxError> {
        self.events.lock().unwrap().push("artifacts-live-io");
        Err(pc::SandboxError::unsupported(
            "container Artifact capture must use the batch file seam",
        ))
    }

    async fn read_artifact(&self, _id: &str) -> Result<Vec<u8>, pc::SandboxError> {
        self.events.lock().unwrap().push("artifact-read-live-io");
        Err(pc::SandboxError::unsupported(
            "container Artifact capture must not use per-file reads",
        ))
    }

    fn realized(&self) -> &[pc::RealizedMount] {
        &[]
    }

    async fn process(
        &self,
        _process_id: &str,
    ) -> Result<Box<dyn pc::ProcessHandle>, pc::SandboxError> {
        Err(pc::SandboxError::not_found(
            "terminal recovery fixture has no reconnectable process",
        ))
    }

    async fn status(&self) -> Result<pc::SandboxStatus, pc::SandboxError> {
        Ok(pc::SandboxStatus::Terminated)
    }

    async fn renew_lease(&self) -> Result<(), pc::SandboxError> {
        if self.mode == TerminalRecoveryEnvironmentMode::LiveMemory {
            self.events.lock().unwrap().push("renew-live-memory");
            Ok(())
        } else {
            Err(pc::SandboxError::unsupported(
                "cleanup-only terminal recovery fixture must not renew a lease",
            ))
        }
    }

    async fn acknowledge_memory_reconciliation(
        &self,
        effect_fence: &pc::SandboxEffectFence,
        complete_materializations: &[pc::MemoryMaterializationEvidence],
        authority: &dyn pc::CurrentExecutionAuthority,
    ) -> Result<(), pc::SandboxError> {
        let expected = self.handle.memory_materializations()?.unwrap_or_default();
        if let Some(probe) = &self.fence_refresh_probe {
            probe.record("memory", effect_fence);
            probe.memory_entered.notify_one();
            probe.memory_release.notified().await;
        }
        pc::MemoryReconciliationAck::default().acknowledge(
            effect_fence,
            authority,
            expected,
            complete_materializations,
            |_| {
                if matches!(
                    self.mode,
                    TerminalRecoveryEnvironmentMode::LiveMemory
                        | TerminalRecoveryEnvironmentMode::UnavailableAuxiliaryMemory
                ) {
                    self.events.lock().unwrap().push("ack-memory");
                }
                Ok(())
            },
        )
    }

    async fn prepare_disposal_for_effect(
        &self,
        effect_fence: &pc::SandboxEffectFence,
        authority: &dyn pc::CurrentExecutionAuthority,
    ) -> Result<pc::SandboxEffectFence, pc::SandboxError> {
        // The fixture consumes the actual captured Host authority too; a stale
        // installed Session must not record successful provider preparation.
        pc::MemoryReconciliationAck::default().require_for_disposal(
            &[],
            effect_fence,
            authority,
            |_| Ok(()),
        )?;
        self.events.lock().unwrap().push("prepare-source");
        if let Some(probe) = &self.fence_refresh_probe {
            probe.record("provider", effect_fence);
        }
        Ok(effect_fence.clone())
    }

    async fn dispose_for_effect(
        &self,
        authorization: &pc::SandboxDisposalAuthorization,
        authority: &dyn pc::CurrentExecutionAuthority,
    ) -> Result<(), pc::SandboxError> {
        // Record entry before the provider's own guard: an empty vector
        // proves the Host never invoked physical disposal, rather than merely
        // observing a provider that rejected the operation for us.
        if let Some(probe) = &self.fence_refresh_probe {
            probe
                .physical_disposal_entries
                .lock()
                .unwrap()
                .push(authorization.clone());
        }
        pc::with_current_sandbox_effect(authorization.effect_fence(), authority, |_| {
            self.events.lock().unwrap().push("dispose-physical");
            Ok(())
        })
    }
}

#[async_trait::async_trait]
impl pc::CheckpointingSandbox for TerminalRecoveryEnvironment {
    async fn checkpoint_for_effect(
        &self,
        _request: &pc::SandboxCheckpointCaptureRequest,
        _store: &dyn pc::SandboxCheckpointStore,
        _effect_fence: &pc::SandboxEffectFence,
        _authority: &dyn pc::CurrentExecutionAuthority,
    ) -> Result<pc::SandboxCheckpointRef, pc::SandboxError> {
        Err(pc::SandboxError::unsupported(
            "terminal recovery fixture never takes a new checkpoint",
        ))
    }

    async fn cleanup_checkpoint_for_terminal(
        &self,
        _request: &pc::SandboxCheckpointCaptureRequest,
        _store: &dyn pc::SandboxCheckpointStore,
        _expected_effect_fence: &pc::SandboxEffectFence,
        terminal_effect_fence: &pc::SandboxEffectFence,
        authority: &dyn pc::CurrentExecutionAuthority,
    ) -> Result<(), pc::SandboxError> {
        pc::with_current_sandbox_effect(terminal_effect_fence, authority, |_| {
            self.events.lock().unwrap().push("checkpoint-live-io");
            Ok(())
        })?;
        if let Some(probe) = &self.fence_refresh_probe {
            probe.record("checkpoint", terminal_effect_fence);
            probe.checkpoint_entered.notify_one();
            probe.checkpoint_release.notified().await;
            return pc::with_current_sandbox_effect(terminal_effect_fence, authority, |_| Ok(()));
        }
        Err(pc::SandboxError::not_found(
            "terminal recovery fixture has no pending checkpoint upload",
        ))
    }
}

impl TerminalRecoveryEnvironment {
    // Relocated from the Sandbox/SandboxProvider trait: the unfenced ports
    // are no longer a trait obligation or a reachable escape hatch. They stay
    // as this type's own implementation detail, used by its fenced edges.
    async fn dispose(&self) -> Result<(), pc::SandboxError> {
        Err(pc::SandboxError::fence_rejected(
            "terminal recovery fixture requires the exact effect fence",
        ))
    }
}

#[async_trait::async_trait]
impl awaken_sandbox_control::SandboxControlServicePublisher for TerminalRecoveryEnvironment {
    async fn publish_sandbox_control_service(
        &self,
        _kind: awaken_sandbox_control::SandboxControlServiceKind,
        _service: Arc<dyn awaken_sandbox_control::SandboxControlService>,
    ) -> Result<
        Box<dyn awaken_sandbox_control::PublishedSandboxControlService>,
        awaken_sandbox_control::SandboxControlPublishError,
    > {
        // This recovery fixture declares no control-service topology. It must
        // fail closed instead of manufacturing a provider publication lease.
        Err(awaken_sandbox_control::SandboxControlPublishError)
    }
}

#[async_trait::async_trait]
impl awaken_provisioning_contract::SessionSandbox for TerminalRecoveryEnvironment {
    async fn quiesce_resident(&self) -> Result<(), awaken_provisioning_contract::SandboxError> {
        Err(awaken_provisioning_contract::SandboxError::unsupported(
            "fixture has no physical resident quiescence",
        ))
    }

    async fn owned_process_binding(
        &self,
    ) -> Result<Option<String>, awaken_provisioning_contract::SandboxError> {
        // This fixture retains no process containment.
        Ok(None)
    }

    async fn checkpoint_upload(
        &self,
        _access: awaken_provisioning_contract::SandboxCheckpointAccess<'_>,
        _mutation: awaken_provisioning_contract::SandboxCheckpointMutation<'_>,
    ) -> Result<
        Option<awaken_provisioning_contract::SandboxCheckpointUpload>,
        awaken_provisioning_contract::SandboxError,
    > {
        Err(awaken_provisioning_contract::SandboxError::unsupported(
            "test container environment does not implement a fenced checkpoint participant",
        ))
    }

    async fn remove_live_input_path(
        &self,
        _path: &str,
    ) -> Result<(), awaken_provisioning_contract::SandboxError> {
        Err(awaken_provisioning_contract::SandboxError::unsupported(
            "late mount removal is unsupported on this test container",
        ))
    }

    fn record_owned_path(
        &self,
        path: &str,
    ) -> Result<(), awaken_provisioning_contract::SandboxError> {
        if self.mode == TerminalRecoveryEnvironmentMode::LiveMemory
            && let Some(probe) = &self.fence_refresh_probe
        {
            let mut selected = probe.retention_source_handle.lock().unwrap();
            if let Some(handle) = selected.as_mut() {
                // This private probe selects only the original V2 fixture;
                // rebuilding it must never drop restore or Memory evidence.
                assert_eq!(handle.provider_kind(), "container");
                assert_eq!(handle.payload_schema().unwrap().version(), 2);
                assert!(handle.restoration().is_none());
                assert!(
                    handle
                        .memory_materializations()?
                        .is_none_or(|items| items.is_empty())
                );
                let mut payload = handle
                    .decode_provider_payload::<awaken_sandbox_container::ContainerSandboxHandleV2>(
                    )?;
                payload.owned_paths.push(path.into());
                payload.owned_paths.sort();
                payload.owned_paths.dedup();
                *handle = pc::SandboxHandle::container_v2(handle.sandbox_id.clone(), payload);
                return Ok(());
            }
        }
        Err(awaken_provisioning_contract::SandboxError::unsupported(
            "test container environment does not support durable owned-path evidence",
        ))
    }

    async fn open_agent_channel(
        &self,
    ) -> Result<
        Box<dyn awaken_agent_channel::AgentChannel>,
        awaken_provisioning_contract::SandboxError,
    > {
        Err(awaken_provisioning_contract::SandboxError::unsupported(
            "test container environment does not expose a resident agent channel",
        ))
    }

    async fn spawn_agent_process(
        &self,
        _purpose: pc::SessionProcessPurpose,
        _command: pc::Command,
    ) -> Result<awaken_provisioning_contract::AgentProcess, pc::SandboxError> {
        self.events.lock().unwrap().push("agent-live-io");
        Err(pc::SandboxError::unsupported(
            "terminal recovery fixture must not launch an Agent process",
        ))
    }

    async fn read_files(
        &self,
        root: &str,
    ) -> Result<Vec<awaken_provisioning_contract::SandboxFile>, pc::SandboxError> {
        match self.mode {
            TerminalRecoveryEnvironmentMode::Disposing => {
                self.events.lock().unwrap().push("read-files-live-io");
                Err(pc::SandboxError::unsupported(
                    "Disposing cleanup must not read the container filesystem",
                ))
            }
            TerminalRecoveryEnvironmentMode::UnavailableAuxiliaryMemory => {
                self.events.lock().unwrap().push("read-files-live-io");
                Err(pc::SandboxError::unsupported(
                    "unprepared unavailable Memory must fail before live file reads",
                ))
            }
            TerminalRecoveryEnvironmentMode::LiveMemory if root == self.outputs_path() => {
                self.events.lock().unwrap().push("capture-artifacts");
                if let Some(probe) = &self.fence_refresh_probe {
                    probe.artifact_entered.notify_one();
                    probe.artifact_release.notified().await;
                }
                Ok(Vec::new())
            }
            TerminalRecoveryEnvironmentMode::LiveMemory
                if self
                    .handle
                    .memory_materializations()?
                    .unwrap_or_default()
                    .iter()
                    .any(|materialization| materialization.mount_path == root) =>
            {
                self.events.lock().unwrap().push("read-terminal-memory");
                Ok(vec![awaken_provisioning_contract::SandboxFile {
                    path: "changed.txt".into(),
                    bytes: b"changed-under-terminal-v2".to_vec(),
                }])
            }
            TerminalRecoveryEnvironmentMode::LiveMemory => Err(pc::SandboxError::invalid(
                "live terminal fixture was asked to read an unfrozen path",
            )),
        }
    }
}

pub(super) fn terminal_fixture_container_handle(
    thread: &str,
    spec: &pc::SandboxSpec,
) -> pc::SandboxHandle {
    let fingerprint = pc::SandboxRealizationFingerprint::from_spec(spec);
    pc::SandboxHandle::container_v2(
        thread,
        awaken_sandbox_container::ContainerSandboxHandleV2 {
            creation_rootfs: None,
            previous: awaken_sandbox_container::ContainerSandboxHandleV1 {
                container_id: "awaken-terminal-fixture".into(),
                outputs_path: spec.outputs_path.clone(),
                base_env: spec.env.clone(),
                live_input_projection: false,
                continuation_excluded_paths: Vec::new(),
                runtime_handle: Some(awaken_sandbox_container::ContainerContinuationHandle::KubernetesContinuationV2 {
                    pod_uid: "pod-a".into(),
                    claim_uid: Some("claim-p".into()),
                }),
                sandbox_control_incarnation: None,
                control_services: spec.control_services.clone(),
            },
            adoption_fingerprint: fingerprint.clone(),
            realization_fingerprint: fingerprint,
            owned_paths: Vec::new(),
        },
    )
}

pub(super) struct RecordingTerminalCheckpointStore {
    pub(super) events: Arc<Mutex<Vec<&'static str>>>,
    pub(super) expected_id: String,
    pub(super) delete_gate: Option<Arc<tokio::sync::Semaphore>>,
}

#[async_trait::async_trait]
impl pc::SandboxCheckpointStore for RecordingTerminalCheckpointStore {
    async fn put(
        &self,
        _metadata: &pc::CheckpointObjectMetadata,
        _bytes: Vec<u8>,
    ) -> Result<pc::StoredCheckpointObject, pc::SandboxError> {
        Err(pc::SandboxError::unsupported(
            "terminal committed-checkpoint cleanup must not upload bytes",
        ))
    }

    async fn get(&self, _id: &str) -> Result<Vec<u8>, pc::SandboxError> {
        Err(pc::SandboxError::unsupported(
            "terminal committed-checkpoint cleanup must not read bytes",
        ))
    }

    async fn delete(&self, id: &str) -> Result<(), pc::SandboxError> {
        if id != self.expected_id {
            return Err(pc::SandboxError::conflict(
                "terminal cleanup targeted another checkpoint object",
            ));
        }
        self.events.lock().unwrap().push("delete-checkpoint");
        if let Some(gate) = &self.delete_gate {
            let _permit = gate.acquire().await.unwrap();
        }
        Ok(())
    }
}

pub(super) fn terminal_recovery_effect(
    thread: &str,
    owner: &str,
) -> (
    crate::session_resource::SessionRealizationLease,
    awaken_session_contract::SessionTerminalCleanupEffect,
) {
    let lease = crate::session_resource::SessionRealizationLease {
        owner: owner.into(),
        runtime_incarnation: format!("{owner}:incarnation"),
        epoch: 1,
        expires_at_unix_ms: awaken_session_realization::test_support::wall_clock_now_ms() + 60_000,
    };
    let mut cleanup = awaken_session_contract::SessionCleanupOperation::default();
    assert!(cleanup.request(&awaken_session_types::SessionId::from(thread)));
    cleanup
        .freeze_targets(&awaken_session_types::SessionId::from(thread), [], 0, 0)
        .unwrap();
    let command = cleanup
        .command_for(&awaken_session_types::SessionId::from(thread), thread)
        .unwrap();
    let effect = awaken_session_contract::SessionTerminalCleanupEffect::new(command, lease.clone());
    (lease, effect)
}

pub(super) fn disposing_terminal_environment(
    thread: &str,
    lease: &crate::session_resource::SessionRealizationLease,
    handle: &pc::SandboxHandle,
    checkpoint_id: &str,
) -> (
    awaken_session_contract::SessionEnvironmentState,
    awaken_session_contract::SourceReleasePreparationEffect,
    awaken_session_contract::SourceReleasePreparedReceipt,
) {
    let generation = awaken_session_contract::SandboxGeneration::new(
        &awaken_session_types::SessionId::from(thread),
        1,
        u64::MAX,
        "environment-disposing",
        "image-disposing",
    );
    let operation = awaken_session_contract::SessionEnvironmentOperation::new(
        "terminal-workspace",
        &awaken_session_types::SessionId::from(thread),
        "suspend",
        &generation,
        7,
        Some(lease.clone()),
        None,
    );
    let preparation: awaken_session_contract::SourceReleasePreparationEffect =
        serde_json::from_value(serde_json::json!({
            "operation": operation.clone(),
            "lease": lease.clone(),
        }))
        .expect("decode the aggregate-owned continuation preparation");
    let source_binding = serde_json::to_string(handle).expect("encode disposing source binding");
    let receipt = awaken_session_contract::SourceReleasePreparedReceipt::try_new(
        preparation.clone(),
        preparation.sandbox_effect_fence().unwrap(),
        &generation,
        &source_binding,
    )
    .unwrap();
    let state = awaken_session_contract::SessionEnvironmentState::Suspending {
        operation: operation.clone(),
        source_effect_id: Box::new("terminal-source-effect".into()),
        source_binding,
        generation,
        suspend_phase: awaken_session_contract::SuspendPhase::Disposing,
        checkpoint: Some(awaken_provisioning_contract::SandboxCheckpointRef {
            id: checkpoint_id.into(),
            format: "awaken-fs-v1".into(),
            digest: "checkpoint-digest".into(),
            size_bytes: 1,
            created_at_unix_ms: 1,
            expires_at_unix_ms: u64::MAX,
            environment_fingerprint: "environment-disposing".into(),
            base_image_fingerprint: "image-disposing".into(),
            excluded_mounts: Vec::new(),
            suspend_effect_id: operation.effect_id().to_owned(),
        }),
        source_release_preparation: Some(Box::new(receipt.clone())),
    };
    (state, preparation, receipt)
}

/// Build a fresh selected Control fixture before its first physical Create.
/// This uses the real admission law; it never repairs a historical Store row.
pub(super) fn fresh_terminal_fixture_before_create(
    session_id: &str,
    projection: &mut awaken_session_execution_contract::FrozenSessionProjection,
    lease: &crate::session_resource::SessionRealizationLease,
) -> awaken_session_contract::PersistedSession {
    assert!(matches!(
        projection.environment,
        awaken_session_contract::SessionEnvironmentState::Unmaterialized
    ));
    let mut root = awaken_session_contract::PersistedSession::frozen_with_budget(
        session_id,
        projection.baseline.clone(),
        awaken_session_contract::SessionResourceState::from_active(projection.resources.clone()),
        Default::default(),
        None,
        Default::default(),
        projection.tools.clone(),
        Default::default(),
    );
    // The selected Control input supplies the current lease; admission must
    // validate it and save the first full request before the provider is called.
    root.realization = Some(lease.clone());
    let intent = awaken_session_contract::SessionEnvironmentEffectIntent::new(
        session_id,
        awaken_session_contract::SessionEnvironmentEffectKind::Create,
        Some(lease.clone()),
    )
    .for_environment(projection.baseline.environment.config_fingerprint.0.clone());
    let mut aggregate = awaken_session_contract::SessionAggregate::try_from(root).unwrap();
    let (changed, authorized) = aggregate
        .environment()
        .admit_environment_effect(&projection.workspace_id, &intent, 0)
        .unwrap();
    assert!(
        changed,
        "fresh fixture saves first request before provider I/O"
    );
    assert_eq!(authorized.intent(), &intent);
    projection.environment_materialization = aggregate
        .environment_materialization()
        .cloned()
        .map(Box::new);
    aggregate.snapshot().clone()
}

fn terminal_test_session(
    session_id: &str,
    projection: &awaken_session_execution_contract::FrozenSessionProjection,
    lease: crate::session_resource::SessionRealizationLease,
    children: impl IntoIterator<Item = String>,
    publication: Option<awaken_session_contract::SessionRepositoryPublicationIntent>,
) -> awaken_session_contract::PersistedSession {
    let mut session = awaken_session_contract::PersistedSession::frozen_with_budget(
        session_id,
        projection.baseline.clone(),
        awaken_session_contract::SessionResourceState::from_active(projection.resources.clone()),
        Default::default(),
        None,
        Default::default(),
        Default::default(),
        Default::default(),
    );
    session.environment = projection.environment.clone();
    session.realization = Some(lease);
    // Terminal cleanup retires only a terminal Session (`RetireForCleanup`).
    session.execution = awaken_session_contract::SessionExecutionState::Terminated;
    // Import exactly the selected Control snapshot's existing fact. Known
    // fixtures saved it before I/O; an omitted historical field stays omitted.
    // This is fixture decoding, not a new admission or history-repair command.
    let mut wire = serde_json::to_value(session).unwrap();
    match &projection.environment_materialization {
        Some(fact) => wire["environment_materialization"] = serde_json::to_value(fact).unwrap(),
        None => {
            wire.as_object_mut()
                .unwrap()
                .remove("environment_materialization");
        }
    }
    let mut session: awaken_session_contract::PersistedSession =
        serde_json::from_value(wire).unwrap();
    match publication {
        Some(intent) => {
            session
                .terminal_cleanup
                .request_with_publication(
                    &awaken_session_types::SessionId::from(session_id),
                    intent,
                )
                .expect("request the aggregate-owned terminal publication");
        }
        None => assert!(session.ensure_terminal_cleanup_fence()),
    }
    session
        .freeze_terminal_cleanup_targets(children, 0, 0)
        .expect("freeze the aggregate-owned terminal target set");
    session
}

fn terminal_preparation_authorization(
    effect: &awaken_session_contract::SessionTerminalCleanupEffect,
    projection: &awaken_session_execution_contract::FrozenSessionProjection,
) -> awaken_session_execution_contract::SessionTerminalCleanupPreparationAuthorization {
    let session_id = &effect.command.session_id;
    let thread_id = &effect.command.thread_id;
    let session = terminal_test_session(
        session_id.as_str(),
        projection,
        effect.lease.clone(),
        (thread_id != session_id).then_some(thread_id.clone()),
        None,
    );
    let inherited_provider_disposal = session
        .authorize_terminal_cleanup_effect(effect)
        .expect("derive preparation authorization from the complete Session aggregate");
    awaken_session_execution_contract::SessionTerminalCleanupPreparationAuthorization::try_new(
        effect.clone(),
        projection.workspace_id.clone(),
        inherited_provider_disposal,
    )
    .expect("close the aggregate-derived terminal preparation authorization")
    .with_source_dispatch(
        awaken_session_execution_contract::SessionTerminalSourceDispatch::Settled {},
    )
}

fn terminal_disposal_effect(
    preparation: awaken_session_contract::SessionCleanupPreparation,
    current_lease: crate::session_resource::SessionRealizationLease,
    projection: &awaken_session_execution_contract::FrozenSessionProjection,
) -> awaken_session_contract::SessionTerminalCleanupDisposalEffect {
    let session_id = preparation.effect.command.session_id.clone();
    let thread_id = preparation.effect.command.thread_id.clone();
    let mut session = terminal_test_session(
        session_id.as_str(),
        projection,
        current_lease.clone(),
        (thread_id != session_id).then_some(thread_id.clone()),
        None,
    );
    let mut expected_command = session
        .terminal_cleanup
        .command_for(&session_id, &thread_id)
        .expect("the aggregate retains the exact preparation command");
    if thread_id == session_id
        && let Some(request) = projection
            .environment
            .restoring_request(&projection.workspace_id, &session_id)
    {
        expected_command = expected_command
            .with_restore_target(request)
            .expect("the root command owns its exact restore target");
    }
    assert_eq!(
        expected_command, preparation.effect.command,
        "the Host receipt must bind the aggregate-derived command",
    );
    let repository_preparation = awaken_session_contract::SessionCleanupRepositoryPreparation::new(
        &session_id,
        &projection.workspace_id,
        &session.resources,
    )
    .expect("prepare the aggregate-owned Repository retirement plan");
    session
        .record_terminal_cleanup_preparation(
            &projection.workspace_id,
            &current_lease,
            preparation,
            Some(repository_preparation),
        )
        .expect("admit the exact preparation before projecting disposal");
    let command = match session
        .terminal_cleanup_work_action()
        .expect("project the canonical terminal action")
        .expect("the complete preparation set enters Disposing")
    {
        awaken_session_contract::SessionTerminalCleanupAction::Dispose { command } => command,
        action => panic!("expected aggregate disposal action, got {action:?}"),
    };
    awaken_session_contract::SessionTerminalCleanupDisposalEffect::new(command, current_lease)
}

async fn install_terminal_recovery_projection(
    host: &Arc<ExecutorComponents>,
    managed: &Arc<crate::ExecutorComponents>,
    thread: &str,
    lease: crate::session_resource::SessionRealizationLease,
    environment: awaken_session_contract::SessionEnvironmentState,
) -> awaken_session_execution_contract::FrozenSessionProjection {
    let mut projection = remote_terminal_cleanup_projection();
    awaken_session_execution_contract::RealizationRuntime::install_session_projection(
        &*managed.run_assembly,
        thread,
        projection.clone(),
        awaken_session_execution_contract::SessionProjectionInstallMode::Dispatch,
    )
    .await
    .expect("install frozen terminal recovery projection");
    // A changed aggregate Environment is a new root-CAS snapshot.
    projection.revision.0 += 1;
    projection.environment = environment;
    host.run_assembly
        .installed_sessions
        .install_test_terminal_cleanup_projection(
            (
                &host.run_assembly.realization_executor,
                &host.run_assembly.mcp,
            ),
            &awaken_session_execution_contract::SessionTerminalCleanupAssignment {
                environment_creation_not_attempted: false,
                session_id: thread.into(),
                projection: projection.clone(),
                authority: awaken_session_realization::test_support::test_lease_receipt(lease),
            },
        )
        .await
        .expect("install exact terminal recovery assignment");
    projection
}

fn remote_terminal_cleanup_projection() -> awaken_session_execution_contract::FrozenSessionProjection
{
    remote_terminal_cleanup_projection_with_idle_retention(Default::default())
}

fn remote_terminal_cleanup_projection_with_idle_retention(
    idle_retention: awaken_provisioning_contract::SandboxIdleRetentionPolicy,
) -> awaken_session_execution_contract::FrozenSessionProjection {
    let mut environment = session_environment(
        awaken_session_configuration_contract::SessionNetworkPolicy::Unrestricted,
        serde_json::json!({}),
    );
    environment.idle_retention = idle_retention;
    let baseline = awaken_session_configuration_contract::SessionBaseline::compile(
        awaken_session_configuration_contract::SessionBaselineInputs {
            environment,
            runtime_placement: awaken_session_types::SessionRuntimePlacement::Worker,
            mcp_authoring: Default::default(),
            agent_id: "terminal-agent".into(),
            agent_revision: None,
            model_override: None,
            model: "terminal-model".into(),
            runtime: None,
            delegate_ids: Vec::new(),
            toolsets: Vec::new(),
            mounts: Vec::new(),
            env: Vec::new(),
            prompts: Vec::new(),
            transcript_prefix: None,
        },
    );
    awaken_session_execution_contract::FrozenSessionProjection {
        bound_source_end: None,
        workspace_id: "terminal-workspace".into(),
        revision: awaken_session_types::SessionRevision(1),
        baseline,
        agent_publication: None,
        environment_materialization: None,
        environment: Default::default(),
        resource_revision: 0,
        resources: Default::default(),
        previous_resource_manifest: Some(crate::session_resource::SessionResourceManifest::new(
            "terminal-workspace",
            crate::session_resource::ResolvedSessionResources::default(),
        )),
        mcp: Vec::new(),
        tools: Default::default(),
        request_context: Vec::new(),
    }
}

fn install_test_renewal_authority(
    host: &ExecutorComponents,
    control: &RemoteTerminalCleanupControl,
    session_id: &str,
    lease: crate::session_resource::SessionRealizationLease,
) {
    host.run_assembly
        .install_session_realization_lease(session_id, lease.clone())
        .unwrap();
    control
        .renewals
        .lock()
        .unwrap()
        .insert(session_id.into(), lease);
}

use awaken_dispatch_contract::{
    DispatchClaims as _, DispatchEnqueue as _, DispatchSettlement as _, InboxRead as _,
};

mod close_edge_selection;
mod interruption_selection;

mod terminal_recovery_selection;
