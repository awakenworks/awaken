// @formal surface requirement=runtime.executable_snapshots.immutable_snapshot
// @formal reason: Projects one frozen Session into the existing complete attempt route; derived request context is never another persisted authority.
//! Session and ACP attempt-context projection, including its behavior tests.

use super::agent_filesystem_context::consistent_agent_filesystem_context;
use awaken_agent_contract::agent::message::{Id as MessageId, Message, Role};
use awaken_agent_contract::agent::run::RunState;
use awaken_runtime_contract::activation::RunActivation;
use awaken_runtime_contract::execution::{ExecutorCapabilities, RunAttemptExecutor};
use std::sync::{Arc, Weak};

/// The single Session-local attempt projection boundary for foreground,
/// durable, Native, ACP, and A2A attempts.
///
/// Mutating only Host state cannot affect an already-serialized activation.
/// Wrapping the authoritative attempt router keeps one mechanism for every
/// topology. The projection applies the complete Session tool replacement and
/// request-only Session context without mutating the retained publication or
/// the durable activation input. Deterministic message ids make a retried
/// attempt byte-for-byte stable while each new attempt reads only the current
/// Resource/MemoryStore/Skill projection.
pub(crate) struct SessionContextAttemptExecutor {
    inner: Arc<dyn RunAttemptExecutor>,
    installed_sessions: Weak<crate::installed_session::InstalledSessions>,
    session_id: String,
    clock: Arc<dyn awaken_time::WallClock>,
    scope: SessionContextScope,
}

/// Which Session projections an attempt receives.
///
/// The environment context (task date, timezone, trigger) is a fact of the
/// Session, so every attempt running inside it receives it, including a
/// delegated child. The Session tool replacement and the Session's
/// product/resource/skill prompts are projections of the root publication; a
/// delegated child runs its own publication and never inherits them.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SessionContextScope {
    Root,
    DelegatedChild,
}

impl SessionContextAttemptExecutor {
    /// Borrows the canonical owner; a cached executor must not own its installed Session table,
    /// so it keeps only a weak edge to it.
    pub(crate) fn new(
        inner: Arc<dyn RunAttemptExecutor>,
        installed_sessions: &Arc<crate::installed_session::InstalledSessions>,
        session_id: impl Into<String>,
        clock: Arc<dyn awaken_time::WallClock>,
    ) -> Self {
        Self {
            inner,
            installed_sessions: Arc::downgrade(installed_sessions),
            session_id: session_id.into(),
            clock,
            scope: SessionContextScope::Root,
        }
    }

    /// Projects only the Session environment context onto a delegated child
    /// attempt running inside `session_id`. The child keeps its own
    /// publication, tools and instructions.
    pub(crate) fn for_delegated_child(
        inner: Arc<dyn RunAttemptExecutor>,
        installed_sessions: Weak<crate::installed_session::InstalledSessions>,
        session_id: impl Into<String>,
        clock: Arc<dyn awaken_time::WallClock>,
    ) -> Self {
        Self {
            inner,
            installed_sessions,
            session_id: session_id.into(),
            clock,
            scope: SessionContextScope::DelegatedChild,
        }
    }

    fn project(
        &self,
        installed_sessions: &Arc<crate::installed_session::InstalledSessions>,
        mut activation: RunActivation,
        context: &mut awaken_runtime_contract::RuntimeRunContext,
    ) -> awaken_runtime_contract::execution::Result<RunActivation> {
        let filesystem = consistent_agent_filesystem_context(&activation.snapshot)?;
        if self.scope == SessionContextScope::DelegatedChild {
            self.project_environment(installed_sessions, &filesystem, context)?;
            return Ok(activation);
        }
        if let Some(result) = installed_sessions
            .read(&self.session_id, |installed| {
                installed.inputs.tools.as_ref().map(|tools| {
                    awaken_session_run_delivery::project_session_tools(
                        &mut activation.snapshot,
                        tools,
                    )
                })
            })
            .map_err(|error| {
                awaken_runtime_contract::execution::Error::Resolution(error.to_string())
            })?
            .flatten()
        {
            result.map_err(|error| {
                awaken_runtime_contract::execution::Error::Resolution(format!(
                    "fingerprint Session tool projection: {error}"
                ))
            })?;
        }
        self.project_environment(installed_sessions, &filesystem, context)?;
        let prompts = installed_sessions
            .realizations()
            .prompts(
                &self.session_id,
                filesystem.working_directory.as_deref(),
                filesystem.has_acp,
                filesystem.has_native,
            )
            .map_err(|error| {
                awaken_runtime_contract::execution::Error::Resolution(error.to_string())
            })?;
        if prompts.is_empty() {
            return Ok(activation);
        }
        let already_present = context
            .request_context
            .iter()
            .chain(&activation.input)
            .filter(|message| message.role == Role::System)
            .flat_map(|message| &message.content)
            .filter_map(|content| match content {
                awaken_agent_contract::agent::content::ContentBlock::Text { text } => {
                    Some(text.clone())
                }
                _ => None,
            })
            .collect::<std::collections::BTreeSet<_>>();
        context.request_context.extend(
            prompts
                .iter()
                .filter(|prompt| !already_present.contains(prompt.as_str()))
                .map(|prompt| {
                    Message::text(
                        MessageId(format!(
                            "session-context:{}",
                            awaken_agent_contract::stable_fingerprint(&(
                                self.session_id.as_str(),
                                prompt.as_str(),
                            ))
                        )),
                        Role::System,
                        prompt.clone(),
                    )
                }),
        );
        Ok(activation)
    }

    /// The one request-only environment message for this attempt, rendered
    /// from the Session's frozen seed (legacy UTC when it has none) plus the
    /// realized sandbox's tiered workspace/outputs anchors when present.
    fn project_environment(
        &self,
        installed_sessions: &Arc<crate::installed_session::InstalledSessions>,
        filesystem: &super::agent_filesystem_context::AgentPromptFilesystemContext,
        context: &mut awaken_runtime_contract::RuntimeRunContext,
    ) -> awaken_runtime_contract::execution::Result<()> {
        let seed = installed_sessions
            .read(&self.session_id, |installed| {
                installed.inputs.baseline.as_ref().map(|baseline| {
                    awaken_session_configuration_contract::SessionContextSeed::from_prompts(
                        &baseline.prompts,
                    )
                })
            })
            .map_err(|error| {
                awaken_runtime_contract::execution::Error::Resolution(error.to_string())
            })?
            .flatten()
            .unwrap_or_else(|| {
                awaken_session_configuration_contract::SessionContextSeed::from_prompts(&[])
            });
        let workspace_context = installed_sessions
            .realizations()
            .workspace_context(
                &self.session_id,
                filesystem.working_directory.as_deref(),
                filesystem.has_acp,
                filesystem.has_native,
            )
            .map_err(|error| {
                awaken_runtime_contract::execution::Error::Resolution(error.to_string())
            })?;
        {
            let seed = seed.map_err(|error| {
                awaken_runtime_contract::execution::Error::Resolution(error.to_string())
            })?;
            context.request_timezone = Some(seed.timezone().to_owned());
            let workspace_lines = workspace_context
                .as_ref()
                .map(awaken_session_environment_contract::AgentWorkspaceContext::render_lines);
            let prefix = format!("session-environment:{}:", self.session_id);
            let id = MessageId(format!(
                "{prefix}{}",
                awaken_agent_contract::stable_fingerprint(&(&seed, &workspace_lines))
            ));
            context
                .request_context
                .retain(|message| !message.id.0.starts_with(&prefix) || message.id == id);
            if !context
                .request_context
                .iter()
                .any(|message| message.id == id)
            {
                let mut prompt =
                    seed.render_at(self.clock.now().as_epoch_ms())
                        .map_err(|error| {
                            awaken_runtime_contract::execution::Error::Resolution(error.to_string())
                        })?;
                if let Some(lines) = workspace_lines {
                    prompt.push('\n');
                    prompt.push_str(&lines);
                }
                context
                    .request_context
                    .push(Message::text(id, Role::System, prompt));
            }
        }
        Ok(())
    }
}

#[async_trait::async_trait]
impl awaken_runtime_contract::execution::RunExecutor for SessionContextAttemptExecutor {
    fn capabilities_for_activation(
        &self,
        activation: &RunActivation,
    ) -> awaken_runtime_contract::execution::Result<
        awaken_runtime_contract::execution::ExecutorCapabilities,
    > {
        self.inner.capabilities_for_activation(activation)
    }

    async fn execute(
        &self,
        activation: RunActivation,
        mut context: awaken_runtime_contract::RuntimeRunContext,
    ) -> awaken_runtime_contract::execution::Result<RunState> {
        let installed_sessions = self.installed_sessions.upgrade().ok_or_else(|| {
            awaken_runtime_contract::execution::Error::Resolution(
                "Session context owner is unavailable".into(),
            )
        })?;
        let activation = self.project(&installed_sessions, activation, &mut context)?;
        let result = self.inner.execute(activation, context).await;
        drop(installed_sessions);
        result
    }

    fn capabilities(&self) -> ExecutorCapabilities {
        self.inner.capabilities()
    }
}

#[async_trait::async_trait]
impl RunAttemptExecutor for SessionContextAttemptExecutor {
    fn physical_attempt_recovery(
        &self,
        activation: &RunActivation,
        context: &awaken_runtime_contract::RuntimeRunContext,
    ) -> awaken_runtime_contract::AttemptRecoveryMode {
        self.inner.physical_attempt_recovery(activation, context)
    }

    async fn resume(
        &self,
        activation: RunActivation,
        command: awaken_runtime_contract::resume::ResumeCommand,
        mut context: awaken_runtime_contract::RuntimeRunContext,
    ) -> awaken_runtime_contract::execution::Result<RunState> {
        let installed_sessions = self.installed_sessions.upgrade().ok_or_else(|| {
            awaken_runtime_contract::execution::Error::Resolution(
                "Session context owner is unavailable".into(),
            )
        })?;
        let activation = self.project(&installed_sessions, activation, &mut context)?;
        let result = self.inner.resume(activation, command, context).await;
        drop(installed_sessions);
        result
    }

    async fn cancel(
        &self,
        activation: RunActivation,
        context: awaken_runtime_contract::RuntimeRunContext,
    ) -> awaken_runtime_contract::execution::Result<()> {
        self.inner.cancel(activation, context).await
    }
}

/// Projects process-local ACP attempt context selected during Session assembly.
/// Automatic Memory contributes request-only context; provider-owned tools
/// contribute a secret-free launch plan. Standard Skills and MemoryStore
/// bindings remain on the shared filesystem/semantic-tool delivery path.
pub(crate) struct AcpContextAttemptExecutor {
    inner: Arc<dyn RunAttemptExecutor>,
    memory: Option<awaken_ext_memory::MemoryRecall>,
    provider_server_tools: Vec<awaken_runtime_contract::resolved::ProviderServerTool>,
}

impl AcpContextAttemptExecutor {
    pub(crate) fn new(
        inner: Arc<dyn RunAttemptExecutor>,
        memory: Option<awaken_ext_memory::MemoryRecall>,
        provider_server_tools: Vec<awaken_runtime_contract::resolved::ProviderServerTool>,
    ) -> Self {
        Self {
            inner,
            memory,
            provider_server_tools,
        }
    }

    async fn load_context(
        &self,
        activation: &RunActivation,
        context: &mut awaken_runtime_contract::RuntimeRunContext,
    ) {
        if !activation
            .snapshot
            .resolved_spec
            .model_binding
            .identity()
            .2
            .starts_with("acp:")
        {
            return;
        }
        context
            .provider_server_tools
            .clone_from(&self.provider_server_tools);
        if let Some(memory) = &self.memory
            && let Some(recalled) = memory.context(&activation.input).await
        {
            context.request_context.push(Message::text(
                MessageId(format!("acp-memory:{}", activation.run_id.0)),
                Role::System,
                recalled,
            ));
        }
    }
}

#[async_trait::async_trait]
impl awaken_runtime_contract::execution::RunExecutor for AcpContextAttemptExecutor {
    fn capabilities_for_activation(
        &self,
        activation: &RunActivation,
    ) -> awaken_runtime_contract::execution::Result<
        awaken_runtime_contract::execution::ExecutorCapabilities,
    > {
        self.inner.capabilities_for_activation(activation)
    }

    async fn execute(
        &self,
        activation: RunActivation,
        mut context: awaken_runtime_contract::RuntimeRunContext,
    ) -> awaken_runtime_contract::execution::Result<RunState> {
        self.load_context(&activation, &mut context).await;
        self.inner.execute(activation, context).await
    }

    fn capabilities(&self) -> ExecutorCapabilities {
        self.inner.capabilities()
    }
}

#[async_trait::async_trait]
impl RunAttemptExecutor for AcpContextAttemptExecutor {
    fn physical_attempt_recovery(
        &self,
        activation: &RunActivation,
        context: &awaken_runtime_contract::RuntimeRunContext,
    ) -> awaken_runtime_contract::AttemptRecoveryMode {
        self.inner.physical_attempt_recovery(activation, context)
    }

    async fn resume(
        &self,
        activation: RunActivation,
        command: awaken_runtime_contract::resume::ResumeCommand,
        mut context: awaken_runtime_contract::RuntimeRunContext,
    ) -> awaken_runtime_contract::execution::Result<RunState> {
        self.load_context(&activation, &mut context).await;
        self.inner.resume(activation, command, context).await
    }

    async fn cancel(
        &self,
        activation: RunActivation,
        context: awaken_runtime_contract::RuntimeRunContext,
    ) -> awaken_runtime_contract::execution::Result<()> {
        self.inner.cancel(activation, context).await
    }
}

#[cfg(test)]
mod acp_context_tests {
    use super::*;
    use awaken_agent_contract::agent::run::Id as RunId;
    use awaken_agent_contract::agent::thread::Id as ThreadId;
    use awaken_runtime_contract::execution::{Error, RunExecutor};
    use awaken_runtime_contract::resolved::ModelBinding;
    use awaken_runtime_contract::snapshot::ExecutableAgentSnapshot;

    struct UnusedExecutor;

    #[async_trait::async_trait]
    impl RunExecutor for UnusedExecutor {
        fn capabilities_for_activation(
            &self,
            _activation: &awaken_runtime_contract::RunActivation,
        ) -> awaken_runtime_contract::execution::Result<
            awaken_runtime_contract::execution::ExecutorCapabilities,
        > {
            // Fixed context-loading fixture; capability observation never enters its unused executor.
            Ok(self.capabilities())
        }

        async fn execute(
            &self,
            _activation: RunActivation,
            _context: awaken_runtime_contract::RuntimeRunContext,
        ) -> Result<RunState, Error> {
            panic!("load_context test never executes the inner adapter")
        }
    }

    #[async_trait::async_trait]
    impl RunAttemptExecutor for UnusedExecutor {
        async fn resume(
            &self,
            _activation: RunActivation,
            _command: awaken_runtime_contract::resume::ResumeCommand,
            _context: awaken_runtime_contract::RuntimeRunContext,
        ) -> Result<RunState, Error> {
            panic!("load_context test never resumes the inner adapter")
        }
    }

    fn activation(backend: &str) -> RunActivation {
        RunActivation::new(
            RunId("run-1".into()),
            ThreadId("session-1".into()),
            ExecutableAgentSnapshot::builder("agent")
                .model(ModelBinding::new("provider", "model", backend))
                .build(),
            vec![Message::text(
                MessageId("user-1".into()),
                Role::User,
                "current request",
            )],
        )
    }

    fn baseline(prompts: Vec<String>) -> awaken_session_configuration_contract::SessionBaseline {
        use awaken_session_configuration_contract as sc;
        sc::SessionBaseline::compile(sc::SessionBaselineInputs {
            environment: sc::EnvironmentSnapshot {
                environment_id: "environment".into(),
                revision: awaken_environment_contract::EnvironmentRevision(1),
                self_hosted: true,
                config_fingerprint: sc::EnvironmentFingerprint("fp".into()),
                sandbox: Default::default(),
                sandbox_provisioning: Default::default(),
                idle_retention: Default::default(),
                packages: Default::default(),
                prepared_image: None,
                network: sc::SessionNetworkPolicy::Unrestricted,
                credential_realization:
                    awaken_credential_contract::CredentialRealizationProfile::self_hosted_native(),
            },
            runtime_placement: awaken_session_types::SessionRuntimePlacement::Worker,
            mcp_authoring: Default::default(),
            agent_id: "agent".into(),
            agent_revision: None,
            model: "model".into(),
            model_override: None,
            runtime: None,
            delegate_ids: Vec::new(),
            toolsets: Vec::new(),
            mounts: Vec::new(),
            env: Vec::new(),
            prompts,
            transcript_prefix: None,
        })
    }

    #[test]
    fn frozen_environment_context_is_shared_request_only_and_stable_per_attempt() {
        // Causes: C1 Native/ACP; C2 frozen timezone/source; C3 clock crosses
        // local midnight; C4 same/new attempt; C5 corrupt seed. Effects:
        // E1 identical task facts; E2 no seed/durable-input leakage; E3 same
        // attempt byte-stable; E4 fresh attempt updates date; E5 reject C5.
        // Rules A1 C1+C2=>E1+E2; A2 C3+same=>E3; A3 C3+new=>E4; A4 C5=>E5.
        use awaken_session_configuration_contract as sc;
        let clock = Arc::new(awaken_lease_testkit::ManualClock::new(
            awaken_time::utc::rfc3339_to_epoch_millis("2026-09-29T15:59:59Z").unwrap(),
        ));
        let seed = sc::SessionContextSeed::from_metadata(
            sc::SessionTrigger::Interactive {},
            &std::collections::BTreeMap::from([(
                "awaken.timezone".into(),
                "Asia/Singapore".into(),
            )]),
            None,
        )
        .unwrap();
        let baseline = baseline(vec![seed.encode(), "product context".into()]);
        let installed_sessions = Arc::new(crate::installed_session::InstalledSessions::default());
        let executor = SessionContextAttemptExecutor::new(
            Arc::new(UnusedExecutor),
            &installed_sessions,
            "session-1",
            clock.clone(),
        );
        // A5 a baseline arrives after construction/legacy projection: replace
        // the owned environment message, never pair its old UTC text with new TZ.
        let mut late = awaken_runtime_contract::RuntimeRunContext::new();
        executor
            .project(&installed_sessions, activation("genai"), &mut late)
            .unwrap();
        assert_eq!(late.request_timezone.as_deref(), Some("UTC"));
        installed_sessions
            .replace_frozen_with("session-1", |next| next.baseline = Some(baseline.clone()))
            .expect("installed Sessions");
        executor
            .project(&installed_sessions, activation("genai"), &mut late)
            .unwrap();
        assert_eq!(
            late.request_context
                .iter()
                .filter(|message| message.id.0.starts_with("session-environment:"))
                .count(),
            1,
            "A5 one owned projection"
        );
        assert!(
            late.request_context
                .iter()
                .any(|message| message.text_content().contains("timezone=Asia/Singapore\n")),
            "A5 coherent new seed"
        );
        let mut observed = Vec::new();
        for backend in ["genai", "acp:claude"] {
            let input = activation(backend);
            let mut context = awaken_runtime_contract::RuntimeRunContext::new();
            let projected = executor
                .project(&installed_sessions, input.clone(), &mut context)
                .unwrap();
            assert_eq!(projected.input, input.input, "E2 durable input");
            assert_eq!(context.request_timezone.as_deref(), Some("Asia/Singapore"));
            let texts = context
                .request_context
                .iter()
                .map(Message::text_content)
                .collect::<Vec<_>>();
            assert_eq!(texts.len(), 2, "one environment + existing product context");
            assert!(texts[0].contains("current_date=2026-09-29\n"));
            assert!(
                texts
                    .iter()
                    .all(|text| !text.contains("AWAKEN_SESSION_CONTEXT_")),
                "E2 consumed seed"
            );
            observed.push(texts);
        }
        assert_eq!(observed[0], observed[1], "E1 Native/ACP");
        let mut context = awaken_runtime_contract::RuntimeRunContext::new();
        executor
            .project(&installed_sessions, activation("genai"), &mut context)
            .unwrap();
        let before = context.request_context.clone();
        clock.advance(1_000);
        executor
            .project(&installed_sessions, activation("genai"), &mut context)
            .unwrap();
        assert_eq!(
            context.request_context, before,
            "E3 provider/reprojection retry"
        );
        let mut fresh = awaken_runtime_contract::RuntimeRunContext::new();
        executor
            .project(&installed_sessions, activation("acp:claude"), &mut fresh)
            .unwrap();
        assert!(
            fresh.request_context[0]
                .text_content()
                .contains("current_date=2026-09-30\n"),
            "E4 restart/resume"
        );
        assert_eq!(
            installed_sessions
                .read("session-1", |installed| installed.inputs.baseline.clone())
                .expect("installed Sessions")
                .unwrap(),
            Some(baseline),
            "frozen truth unchanged"
        );
        installed_sessions
            .install_with("session-1", |installed| {
                let mut baseline = installed.inputs.baseline.clone().unwrap();
                baseline.prompts.push(seed.encode());
                installed.replace_frozen_with(|next| next.baseline = Some(baseline))
            })
            .expect("installed Sessions");
        assert!(
            executor
                .project(&installed_sessions, activation("genai"), &mut fresh)
                .is_err(),
            "E5 before inference"
        );
    }

    #[test]
    fn delegated_child_attempt_receives_only_the_session_environment_context() {
        // Causes: C1 scope root/delegated child; C2 the Session has a frozen
        // seed, a product prompt and a Session tool replacement; C3 the Session
        // is not installed; C4 the frozen seed is duplicated (corrupt).
        // Effects: E1 one environment message, identical to the root's for the
        // same attempt clock; E2 product prompts and tool replacement stay
        // root-only (the child keeps its own publication); E3 legacy UTC
        // environment; E4 rejection before inference.
        //
        // | Rule | C1    | C2  | C3  | C4  | effect  |
        // | D1   | root  | yes | no  | no  | E1 + root prompt/tools |
        // | D2   | child | yes | no  | no  | E1 + E2 |
        // | D3   | child | no  | yes | no  | E3 + E2 |
        // | D4   | child | yes | no  | yes | E4      |
        use awaken_session_configuration_contract as sc;
        let clock = Arc::new(awaken_lease_testkit::ManualClock::new(
            awaken_time::utc::rfc3339_to_epoch_millis("2026-09-29T15:59:59Z").unwrap(),
        ));
        let seed = sc::SessionContextSeed::from_metadata(
            sc::SessionTrigger::Interactive {},
            &std::collections::BTreeMap::from([(
                "awaken.timezone".into(),
                "Asia/Singapore".into(),
            )]),
            None,
        )
        .unwrap();
        let installed_sessions = Arc::new(crate::installed_session::InstalledSessions::default());
        installed_sessions
            .replace_frozen_with("session-1", |next| {
                next.baseline = Some(baseline(vec![seed.encode(), "product context".into()]));
                next.tools = Some(sc::SessionToolConfiguration {
                    toolsets: Vec::new(),
                    client_tools: vec![awaken_agent_contract::ClientToolDescriptor {
                        name: "root_only_client_tool".into(),
                        description: "Session replacement for the root publication".into(),
                        input_schema: serde_json::json!({"type": "object"}),
                    }],
                });
            })
            .expect("installed Sessions");
        let root = SessionContextAttemptExecutor::new(
            Arc::new(UnusedExecutor),
            &installed_sessions,
            "session-1",
            clock.clone(),
        );
        let child = SessionContextAttemptExecutor::for_delegated_child(
            Arc::new(UnusedExecutor),
            Arc::downgrade(&installed_sessions),
            "session-1",
            clock.clone(),
        );
        let has_client_tool = |activation: &RunActivation| {
            activation
                .snapshot
                .resolved_spec
                .tool_descriptors
                .iter()
                .any(|tool| tool.id == "root_only_client_tool")
        };

        let mut root_context = awaken_runtime_contract::RuntimeRunContext::new();
        let root_projected = root
            .project(&installed_sessions, activation("genai"), &mut root_context)
            .unwrap();
        assert!(has_client_tool(&root_projected), "D1 root tools");
        let root_texts = root_context
            .request_context
            .iter()
            .map(Message::text_content)
            .collect::<Vec<_>>();
        assert_eq!(root_texts.len(), 2, "D1 environment + product context");
        assert_eq!(root_texts[1], "product context", "D1 root prompt");

        let child_activation = activation("genai");
        let mut child_context = awaken_runtime_contract::RuntimeRunContext::new();
        let child_projected = child
            .project(
                &installed_sessions,
                child_activation.clone(),
                &mut child_context,
            )
            .unwrap();
        assert_eq!(child_projected, child_activation, "D2/E2 own publication");
        assert!(!has_client_tool(&child_projected), "D2/E2 no Session tools");
        assert_eq!(
            child_context.request_context,
            root_context.request_context[..1],
            "D2/E1 the root's exact environment message and nothing else"
        );
        assert!(
            child_context.request_context[0].text_content().contains(
                "current_date=2026-09-29
timezone=Asia/Singapore
"
            ),
            "D2/E1 Session task-time facts"
        );
        assert_eq!(
            child_context.request_timezone.as_deref(),
            Some("Asia/Singapore"),
            "D2/E1"
        );

        let absent = Arc::new(crate::installed_session::InstalledSessions::default());
        let legacy = SessionContextAttemptExecutor::for_delegated_child(
            Arc::new(UnusedExecutor),
            Arc::downgrade(&absent),
            "session-1",
            clock.clone(),
        );
        let mut legacy_context = awaken_runtime_contract::RuntimeRunContext::new();
        legacy
            .project(&absent, activation("genai"), &mut legacy_context)
            .unwrap();
        assert_eq!(legacy_context.request_context.len(), 1, "D3");
        assert!(
            legacy_context.request_context[0].text_content().contains(
                "timezone=UTC
"
            ),
            "D3/E3 legacy UTC"
        );

        installed_sessions
            .replace_frozen_with("session-1", |next| {
                next.baseline = Some(baseline(vec![seed.encode(), seed.encode()]));
            })
            .expect("installed Sessions");
        assert!(
            child
                .project(
                    &installed_sessions,
                    activation("genai"),
                    &mut awaken_runtime_contract::RuntimeRunContext::new()
                )
                .is_err(),
            "D4/E4"
        );
    }

    /// Session context FMECA cause/effect graph: C1=frozen prompts exist,
    /// C2=durable User input exists, C3=the exact prompt is already in this
    /// attempt context. Effects: E1=append one request-only System message;
    /// E2=leave activation input byte-stable; E3=do not duplicate a replay.
    /// Rules: C1+C2+!C3 -> E1+E2; C1+*+C3 -> E2+E3; !C1 -> E2.
    #[test]
    fn session_context_is_request_only_and_attempt_idempotent() {
        let installed_sessions = Arc::new(crate::installed_session::InstalledSessions::default());
        let executor = SessionContextAttemptExecutor::new(
            Arc::new(UnusedExecutor),
            &installed_sessions,
            "session-1",
            awaken_time::system_clock(),
        );
        // Construction happens before the claim-fenced frozen projection is
        // accepted; realization installs the one authoritative installed Session later.
        installed_sessions.install_realization("session-1", |r| {
            r.staging_mut().resources.prompts = vec!["frozen session prompt".into()];
        });
        let durable = activation("genai");
        let mut context = awaken_runtime_contract::RuntimeRunContext::default();
        let projected = executor
            .project(&installed_sessions, durable.clone(), &mut context)
            .unwrap();
        assert_eq!(projected.input, durable.input, "E2");
        assert_eq!(
            context.request_context.len(),
            2,
            "environment + C1+C2+!C3 -> E1"
        );
        assert_eq!(context.request_context[0].role, Role::System, "E1");
        assert_eq!(
            context.request_context[1].text_content(),
            "frozen session prompt",
            "E1"
        );
        let replayed = executor
            .project(&installed_sessions, projected, &mut context)
            .unwrap();
        assert_eq!(context.request_context.len(), 2, "C1+C3 -> E3");
        assert_eq!(replayed.input, durable.input, "E2");

        let empty_installed_sessions =
            Arc::new(crate::installed_session::InstalledSessions::default());
        let empty = SessionContextAttemptExecutor::new(
            Arc::new(UnusedExecutor),
            &empty_installed_sessions,
            "session-1",
            awaken_time::system_clock(),
        );
        let mut empty_context = awaken_runtime_contract::RuntimeRunContext::default();
        let unchanged = activation("genai");
        assert_eq!(
            empty
                .project(
                    &empty_installed_sessions,
                    unchanged.clone(),
                    &mut empty_context
                )
                .unwrap(),
            unchanged,
            "!C1 -> E2"
        );
        assert_eq!(
            empty_context.request_context.len(),
            1,
            "!C1 still supplies task time"
        );
        assert!(
            empty_context.request_context[0]
                .text_content()
                .contains("timezone=UTC\n")
        );
    }

    #[test]
    fn resource_revision_replacement_exposes_only_current_context() {
        // Cause/effect table: C1 revision R1 owns prompt P1 -> attempt A1 sees
        // only P1; C2 the same installed Session atomically advances to R2/P2 -> fresh A2
        // sees only P2; C3 A1 already captured P1 -> it remains immutable but
        // cannot contaminate A2. Every activation input stays byte-identical.
        let installed_sessions = Arc::new(crate::installed_session::InstalledSessions::default());
        let executor = SessionContextAttemptExecutor::new(
            Arc::new(UnusedExecutor),
            &installed_sessions,
            "session-1",
            awaken_time::system_clock(),
        );
        installed_sessions.install_realization("session-1", |r| {
            r.staging_mut().resources.prompts = vec!["resource revision one".into()]
        });
        let durable = activation("genai");
        let mut first = awaken_runtime_contract::RuntimeRunContext::default();
        let projected = executor
            .project(&installed_sessions, durable.clone(), &mut first)
            .unwrap();
        assert_eq!(projected.input, durable.input, "C1");
        assert_eq!(
            first.request_context[1].text_content(),
            "resource revision one",
            "C1"
        );

        installed_sessions
            .realizations()
            .update_realization("session-1", |r| {
                r.staging_mut().resources.prompts = vec!["resource revision two".into()]
            })
            .expect("installed Sessions");
        let mut second = awaken_runtime_contract::RuntimeRunContext::default();
        let projected = executor
            .project(&installed_sessions, durable.clone(), &mut second)
            .unwrap();
        assert_eq!(projected.input, durable.input, "C2");
        assert_eq!(
            second.request_context.len(),
            2,
            "C2 environment + current resource"
        );
        assert_eq!(
            second.request_context[1].text_content(),
            "resource revision two",
            "C2"
        );
        assert_eq!(
            first.request_context[1].text_content(),
            "resource revision one",
            "C3"
        );
    }

    #[test]
    fn concurrent_attempt_waits_for_one_complete_resource_context_revision() {
        // Concurrency decision table: C1=R1 is resident; C2=the sole installed Session lock
        // is held while replacing the complete prompt vector with R2; C3=a new
        // attempt reads during C2. Effect E1=C3 waits and observes all of R2,
        // never a mixed R1/R2 vector. The barrier makes the interleaving exact:
        // the reader starts only after the writer owns the publication lock.
        let installed_sessions = Arc::new(crate::installed_session::InstalledSessions::default());
        installed_sessions.install_realization("session-1", |r| {
            r.staging_mut().resources.prompts = vec!["r1-a".into(), "r1-b".into()]
        });
        let executor = Arc::new(SessionContextAttemptExecutor::new(
            Arc::new(UnusedExecutor),
            &installed_sessions,
            "session-1",
            awaken_time::system_clock(),
        ));
        let release = Arc::new(std::sync::Barrier::new(2));
        let (writer_locked_tx, writer_locked_rx) = std::sync::mpsc::channel();
        let writer_installed_sessions = installed_sessions.clone();
        let writer_release = release.clone();
        let writer = std::thread::spawn(move || {
            writer_installed_sessions
                .install_with("session-1", |installed| {
                    writer_locked_tx.send(()).unwrap();
                    writer_release.wait();
                    installed.realization.staging_mut().resources.prompts =
                        vec!["r2-a".into(), "r2-b".into()];
                })
                .expect("installed Sessions");
        });
        writer_locked_rx.recv().unwrap();

        let (reader_started_tx, reader_started_rx) = std::sync::mpsc::channel();
        let reader = std::thread::spawn(move || {
            reader_started_tx.send(()).unwrap();
            let mut context = awaken_runtime_contract::RuntimeRunContext::default();
            executor
                .project(&installed_sessions, activation("genai"), &mut context)
                .unwrap();
            context
                .request_context
                .iter()
                .filter(|message| message.id.0.starts_with("session-context:"))
                .map(Message::text_content)
                .collect::<Vec<_>>()
        });
        reader_started_rx.recv().unwrap();
        release.wait();
        writer.join().unwrap();
        assert_eq!(reader.join().unwrap(), ["r2-a", "r2-b"], "C1+C2+C3 -> E1");
    }

    #[test]
    fn claimed_attempt_projects_the_complete_session_tool_configuration() {
        use awaken_agent_contract::{
            ToolExecutionPolicy, ToolPermissionRequirement, ToolPolicyOverride, ToolsetPolicy,
            ToolsetSource,
        };

        // Cause/effect graph: C1 an immutable claimed activation has no Flow MCP
        // toolset; C2 the frozen Session supplies an enabled/disabled Flow policy;
        // C3 it supplies an exact client tool; C4 the same attempt is retried.
        // Effects: E1 the attempt-local snapshot exposes only the Session policy
        // and client surface; E2 the retained publication stays unchanged; E3 a
        // disabled tool remains disabled; E4 replay is byte-stable. The Runtime's
        // model-face decision table owns the downstream dynamic-tool filtering.
        //
        // | Rule | C1 | Session tools | retry | effect |
        // | R1 | yes | enabled MCP + client | no | E1 + E2 |
        // | R2 | yes | disabled MCP | no | E2 + E3 |
        // | R3 | yes | enabled MCP + client | yes | E4 |
        // | R4 | yes | absent | no | unchanged |
        let installed_sessions = Arc::new(crate::installed_session::InstalledSessions::default());
        let executor = SessionContextAttemptExecutor::new(
            Arc::new(UnusedExecutor),
            &installed_sessions,
            "session-1",
            awaken_time::system_clock(),
        );
        let publication = activation("genai");
        let retained = publication.snapshot.clone();
        let flow_policy =
            |enabled| awaken_session_configuration_contract::SessionToolConfiguration {
                toolsets: vec![ToolsetPolicy {
                    source: ToolsetSource::Mcp {
                        server_name: "flow".into(),
                    },
                    default: ToolExecutionPolicy::default(),
                    overrides: vec![ToolPolicyOverride::new(
                        "workflow_get",
                        ToolExecutionPolicy {
                            enabled,
                            permission: ToolPermissionRequirement::AlwaysAllow,
                        },
                    )],
                }],
                client_tools: vec![awaken_agent_contract::ClientToolDescriptor {
                    name: "resource_request".into(),
                    description: "Request one frozen WorkUnit resource".into(),
                    input_schema: serde_json::json!({"type": "object"}),
                }],
            };
        installed_sessions
            .replace_frozen_with("session-1", |next| next.tools = Some(flow_policy(true)))
            .expect("installed Sessions");

        let mut context = awaken_runtime_contract::RuntimeRunContext::default();
        let projected = executor
            .project(&installed_sessions, publication, &mut context)
            .expect("R1 projection");
        assert_eq!(
            projected
                .snapshot
                .resolved_spec
                .plugin_config
                .agent
                .tool_policy("mcp__flow__workflow_get"),
            Some(ToolExecutionPolicy {
                enabled: true,
                permission: ToolPermissionRequirement::AlwaysAllow,
            }),
            "R1/E1"
        );
        assert!(
            projected
                .snapshot
                .resolved_spec
                .tool_descriptors
                .iter()
                .any(|tool| tool.id == "resource_request"),
            "R1/E1"
        );
        assert!(
            retained
                .resolved_spec
                .plugin_config
                .agent
                .toolsets
                .is_empty(),
            "R1/E2"
        );

        let replayed = executor
            .project(&installed_sessions, projected.clone(), &mut context)
            .expect("R3 replay");
        assert_eq!(replayed.snapshot, projected.snapshot, "R3/E4");

        installed_sessions
            .replace_frozen_with("session-1", |next| next.tools = Some(flow_policy(false)))
            .expect("installed Sessions");
        let disabled = executor
            .project(&installed_sessions, activation("genai"), &mut context)
            .expect("R2 projection");
        assert_eq!(
            disabled
                .snapshot
                .resolved_spec
                .plugin_config
                .agent
                .tool_policy("mcp__flow__workflow_get")
                .map(|policy| policy.enabled),
            Some(false),
            "R2/E3"
        );

        let absent_installed_sessions =
            Arc::new(crate::installed_session::InstalledSessions::default());
        let absent = SessionContextAttemptExecutor::new(
            Arc::new(UnusedExecutor),
            &absent_installed_sessions,
            "session-1",
            awaken_time::system_clock(),
        );
        let unchanged = activation("genai");
        let mut absent_context = awaken_runtime_contract::RuntimeRunContext::default();
        assert_eq!(
            absent
                .project(
                    &absent_installed_sessions,
                    unchanged.clone(),
                    &mut absent_context
                )
                .expect("R4 projection"),
            unchanged,
            "R4"
        );
    }

    /// Cause/effect graph: C1 ACP backend, C2 explicitly-selected automatic
    /// Memory extension with content -> E1 one bounded request-only context;
    /// a Native backend (C1=false) -> E2 no adapter context. Standard Skills
    /// are deliberately absent from both rules because discovery is no longer
    /// duplicated by eager ACP prompt injection.
    ///
    /// | Rule | ACP | Memory | Context messages |
    /// | A1 | T | T | memory only |
    /// | A2 | F | T | empty |
    #[tokio::test]
    async fn acp_loads_only_explicit_automatic_memory_as_request_context() {
        let root = std::env::temp_dir().join(format!(
            "awaken-acp-memory-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::SystemTime::UNIX_EPOCH)
                .expect("clock")
                .as_nanos()
        ));
        let memory = awaken_ext_memory::MemoryDir::new(root);
        memory
            .write("preference", "Prefer concise answers.")
            .expect("seed memory");
        let loader = AcpContextAttemptExecutor::new(
            Arc::new(UnusedExecutor),
            Some(awaken_ext_memory::MemoryRecall::new(
                Arc::new(memory),
                awaken_ext_memory::RecallBounds::default(),
            )),
            vec![awaken_runtime_contract::resolved::ProviderServerTool::OpenAiWebSearch],
        );

        let acp = activation("acp:codex");
        let durable_input = acp.input.clone();
        let mut acp_context = awaken_runtime_contract::RuntimeRunContext::default();
        loader.load_context(&acp, &mut acp_context).await;
        assert_eq!(acp_context.request_context.len(), 1, "A1");
        assert_eq!(
            acp_context.provider_server_tools,
            [awaken_runtime_contract::resolved::ProviderServerTool::OpenAiWebSearch],
            "A1 provider execution plan"
        );
        assert!(
            acp_context.request_context[0]
                .text_content()
                .contains("Prefer concise answers"),
            "A1 memory"
        );
        assert_eq!(acp.input, durable_input, "request context is non-durable");

        let native = activation("genai");
        let mut native_context = awaken_runtime_contract::RuntimeRunContext::default();
        loader.load_context(&native, &mut native_context).await;
        assert!(native_context.request_context.is_empty(), "A2");
        assert!(native_context.provider_server_tools.is_empty(), "A2");
    }

    #[tokio::test]
    async fn attempt_environment_context_projects_tiered_workspace_cwd_and_replaces_on_realization()
    {
        // Cause/effect decision table for P1-3:
        // E1: No resident sandbox -> Awaken environment context omits `workspace_cwd=` (zero noise).
        // E2: Resident isolated Workdir (no `--workdir`) -> atomically replaces the single
        //     session-environment message with `workspace_cwd=$AWAKEN_PROJECT_DIR` and never leaks sandbox_base.
        // E3: Resident external Workdir (`--workdir <user_dir>`) -> injects `workspace_cwd=<user_dir>`
        //     and `outputs_dir=$AWAKEN_OUTPUTS_DIR`, never leaking sandbox_base.
        // E4: Re-projecting the same resident environment is idempotent (`len() == 1`).
        use awaken_provisioning_contract::{
            IsolationClass, NetworkPolicy, SandboxSpec, WorkspaceLayout,
        };
        use awaken_sandbox_local::LocalProvider;
        use awaken_session_environment::SandboxEnvironment;
        use awaken_session_realization::environment_owner::{
            BoundSessionEnvironment, BoundSessionEnvironmentIdentity,
            LegacyDirectEnvironmentProvenance, LegacyEnvironmentEffect, SessionEnvironmentOwner,
        };

        let make_spec = |scope: &str| SandboxSpec {
            process_tree_supervision: false,
            scope: scope.into(),
            isolation: IsolationClass::Workdir,
            mounts: Vec::new(),
            env: Vec::new(),
            packages: Default::default(),
            network: NetworkPolicy::Unrestricted,
            outputs_path: WorkspaceLayout::OUTPUTS_ROOT.into(),
            requests: Default::default(),
            limits: Default::default(),
            filesystem_continuity: Default::default(),
            lease_ttl_secs: None,
            control_services: Default::default(),
            environment: None,
            command: Vec::new(),
            deny_tool_egress: false,
        };

        let installed_sessions = Arc::new(crate::installed_session::InstalledSessions::default());
        let executor = SessionContextAttemptExecutor::new(
            Arc::new(UnusedExecutor),
            &installed_sessions,
            "session-ws",
            awaken_time::system_clock(),
        );

        // E1: no sandbox realized yet -> no workspace_cwd line.
        let mut context = awaken_runtime_contract::RuntimeRunContext::default();
        executor
            .project(&installed_sessions, activation("genai"), &mut context)
            .expect("E1");
        assert_eq!(context.request_context.len(), 1, "E1");
        assert!(
            !context.request_context[0]
                .text_content()
                .contains("workspace_cwd="),
            "E1 pure tool session omits workspace_cwd"
        );

        // E2: realize isolated Workdir sandbox -> replaces single environment message without host-root leak.
        let sandbox_base = tempfile::tempdir().unwrap();
        let isolated = LocalProvider::new(sandbox_base.path())
            .create_sandbox(&make_spec("ws-isolated"))
            .await
            .unwrap();
        let isolated_env =
            Arc::new(SandboxEnvironment::workdir(isolated).into_session_environment());
        installed_sessions.install_realization("session-ws", |r| {
            r.environment_mut().owner =
                SessionEnvironmentOwner::Resident(BoundSessionEnvironment {
                    identity: BoundSessionEnvironmentIdentity::LegacyDirect(
                        LegacyDirectEnvironmentProvenance::DurableBinding {
                            binding: "ws-isolated".into(),
                            effect: LegacyEnvironmentEffect::Absent,
                        },
                    ),
                    binding: "local".into(),
                    environment: isolated_env.clone(),
                });
        });

        executor
            .project(&installed_sessions, activation("genai"), &mut context)
            .expect("E2");
        assert_eq!(
            context.request_context.len(),
            1,
            "E2 replaces cold environment message in place"
        );
        let isolated_text = context.request_context[0].text_content();
        assert!(
            isolated_text.contains("workspace_cwd=$AWAKEN_PROJECT_DIR"),
            "E2 isolated anchor: {isolated_text}"
        );
        assert!(
            isolated_text.contains("outputs_dir=$AWAKEN_OUTPUTS_DIR"),
            "E2 outputs anchor: {isolated_text}"
        );
        assert!(
            !isolated_text.contains(&sandbox_base.path().to_string_lossy().to_string()),
            "E2 must never leak operator-private sandbox_base: {isolated_text}"
        );

        // E4: re-projecting is idempotent.
        let before_id = context.request_context[0].id.clone();
        executor
            .project(&installed_sessions, activation("genai"), &mut context)
            .expect("E4");
        assert_eq!(context.request_context.len(), 1, "E4");
        assert_eq!(context.request_context[0].id, before_id, "E4 stable id");

        // E3: explicit `--workdir <user_dir>` exposes user_dir directly while still hiding sandbox_base.
        let user_parent = tempfile::tempdir().unwrap();
        let user_dir = user_parent.path().join("my-local-project");
        std::fs::create_dir(&user_dir).unwrap();
        let canonical_user = std::fs::canonicalize(&user_dir).unwrap();
        let ext_sandbox = LocalProvider::new(sandbox_base.path())
            .with_external_workspace(&user_dir)
            .create_sandbox(&make_spec("ws-external"))
            .await
            .unwrap();
        let ext_env = Arc::new(SandboxEnvironment::workdir(ext_sandbox).into_session_environment());
        installed_sessions.install_realization("session-ws", |r| {
            r.environment_mut().owner =
                SessionEnvironmentOwner::Resident(BoundSessionEnvironment {
                    identity: BoundSessionEnvironmentIdentity::LegacyDirect(
                        LegacyDirectEnvironmentProvenance::DurableBinding {
                            binding: "ws-external".into(),
                            effect: LegacyEnvironmentEffect::Absent,
                        },
                    ),
                    binding: "local".into(),
                    environment: ext_env.clone(),
                });
        });

        executor
            .project(&installed_sessions, activation("genai"), &mut context)
            .expect("E3");
        assert_eq!(context.request_context.len(), 1, "E3");
        let ext_text = context.request_context[0].text_content();
        assert!(
            ext_text.contains(&format!("workspace_cwd={}", canonical_user.display())),
            "E3 authorized local path: {ext_text}"
        );
        assert!(
            ext_text.contains("outputs_dir=$AWAKEN_OUTPUTS_DIR"),
            "E3 outputs anchor: {ext_text}"
        );
        assert!(
            !ext_text.contains(&sandbox_base.path().to_string_lossy().to_string()),
            "E3 must never leak sandbox_base: {ext_text}"
        );

        isolated_env.lifecycle().dispose().await.unwrap();
        ext_env.lifecycle().dispose().await.unwrap();
    }
}
