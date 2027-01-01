use super::*;
use awaken_runtime_contract::llm::{ChatRequest, ChatResponse, LlmExecutor};

struct NoLlm;
#[async_trait]
impl LlmExecutor for NoLlm {
    async fn infer(
        &self,
        _request: ChatRequest,
    ) -> awaken_runtime_contract::llm::Result<ChatResponse> {
        unreachable!("a capability probe never calls the model")
    }
}

/// Pends forever once the probe reaches the handshake, which is strictly after
/// the environment and the agent process exist. Cancelling there is the exact
/// shape the defect describes: both resources stand, and the task that knew
/// their name is gone.
struct StalledHandshake;
#[async_trait]
impl AcpCapabilityHandshake for StalledHandshake {
    async fn negotiate(
        &self,
        _channel: &mut dyn awaken_agent_channel::AgentChannel,
        _config: &AcpCapabilityProbeConfig,
    ) -> Result<NegotiatedAcpCapabilities, String> {
        std::future::pending().await
    }
}

struct ReadyHandshake;
#[async_trait]
impl AcpCapabilityHandshake for ReadyHandshake {
    async fn negotiate(
        &self,
        _channel: &mut dyn awaken_agent_channel::AgentChannel,
        _config: &AcpCapabilityProbeConfig,
    ) -> Result<NegotiatedAcpCapabilities, String> {
        Ok(NegotiatedAcpCapabilities {
            protocol_version: "1".into(),
            load_session: false,
            prompt_image: false,
            prompt_audio: false,
            prompt_embedded_context: false,
            mcp_http: false,
            mcp_sse: false,
            session_list: false,
            modes: Vec::new(),
            config_options: Vec::new(),
        })
    }
}

struct PairedHandshake(Arc<tokio::sync::Barrier>);
#[async_trait]
impl AcpCapabilityHandshake for PairedHandshake {
    async fn negotiate(
        &self,
        channel: &mut dyn awaken_agent_channel::AgentChannel,
        config: &AcpCapabilityProbeConfig,
    ) -> Result<NegotiatedAcpCapabilities, String> {
        self.0.wait().await;
        ReadyHandshake.negotiate(channel, config).await
    }
}

#[tokio::test]
async fn shared_workspace_worker_incarnations_probe_independently_and_blank_owner_has_no_effect() {
    // C1 shared platform Workspace/provider/argv; C2 distinct registry-issued
    // runtime incarnations. R1 C1+C2 -> concurrent independent realizations,
    // both exact disposals, no name collision. R2 missing owner -> reject
    // before create. The barrier requires both actual processes to reach
    // handshake; changing back to shared Workspace naming fails this row.
    let base = tempfile::tempdir().unwrap();
    let handshake = Arc::new(PairedHandshake(Arc::new(tokio::sync::Barrier::new(2))));
    let mut first = probe_negotiator(base.path(), "shared-workspace", handshake.clone()).await;
    let mut second = probe_negotiator(base.path(), "shared-workspace", handshake).await;
    first.scope_owner = "worker-a/incarnation-1".into();
    second.scope_owner = "worker-b/incarnation-2".into();
    let argv = probe_argv();
    let (a, b) = tokio::time::timeout(Duration::from_secs(5), async {
        tokio::join!(
            first.negotiate(&argv, probe_cwd(), None),
            second.negotiate(&argv, probe_cwd(), None),
        )
    })
    .await
    .expect("R1 both independent environments reached handshake");
    a.expect("R1 first disposed");
    b.expect("R1 second disposed");
    for owner in [&first.scope_owner, &second.scope_owner] {
        assert!(
            !base
                .path()
                .join(SessionAcpCapabilityNegotiator::probe_scope(
                    owner, &argv, None
                ))
                .exists()
        );
    }
    first.scope_owner.clear();
    assert!(
        first
            .negotiate(&argv, probe_cwd(), None)
            .await
            .unwrap_err()
            .contains("incarnation"),
        "R2"
    );
}

#[tokio::test]
async fn a_cancelled_owned_probe_can_be_reconciled_without_creating_a_second_scope() {
    // Causes: P1 create and prompt-free child started; P2 the caller is
    // cancelled during handshake; P3 a later owner repeats the exact inputs.
    // Effects: retain one discoverable realization, independently close its
    // old participants, retry on that same scope, then dispose it. R1 P1+P2+P3
    // must converge without a second orphan or a fabricated capability. A
    // foreign owner/argv/auth and unproved physical closure remain refusal rows
    // in the adjacent identity and provider tests.
    let base = tempfile::tempdir().unwrap();
    let argv = probe_argv();
    let original =
        probe_negotiator(base.path(), "probe-recovery", Arc::new(StalledHandshake)).await;
    assert!(
        tokio::time::timeout(
            Duration::from_millis(1500),
            AcpCapabilityNegotiator::negotiate(&original, &argv, probe_cwd(), None)
        )
        .await
        .is_err()
    );
    let scope = SessionAcpCapabilityNegotiator::probe_scope("probe-recovery", &argv, None);
    assert!(
        original.background.drain(Duration::from_secs(5)).await,
        "the original exact-handle cleanup must finish before a later Host can create"
    );
    assert!(
        !base.path().join(&scope).exists(),
        "cleanup physically disposed the original"
    );
    let later = probe_negotiator(base.path(), "probe-recovery", Arc::new(ReadyHandshake)).await;
    AcpCapabilityNegotiator::negotiate(&later, &argv, probe_cwd(), None)
        .await
        .expect("P1-P3 verified reconciliation must converge on the original scope");
    assert!(
        !base.path().join(&scope).exists(),
        "one scope fully disposed"
    );
}

/// A Workdir Session provider rooted in `base`. The Workdir tier is the one
/// that needs no daemon, and it stamps the scope on the resource the same way
/// every other tier does: the environment *is* the directory named by it.
async fn probe_negotiator(
    base: &Path,
    owner: &str,
    handshake: Arc<dyn AcpCapabilityHandshake>,
) -> SessionAcpCapabilityNegotiator {
    let mut dependencies = crate::SessionExecutorBuilder::ephemeral(Arc::new(NoLlm), "stub")
        .await
        .with_local_workspace(owner);
    dependencies.env.session_provider =
        awaken_session_environment::SandboxEnvironmentProvider::workdir(base).into_provider_roles();
    SessionAcpCapabilityNegotiator::new(
        (dependencies)
            .build()
            .expect("validated Host dependencies")
            .run_assembly()
            .clone(),
        owner.to_owned(),
        Duration::from_secs(30),
        handshake,
    )
}

fn probe_argv() -> Vec<String> {
    // C1 requires a live, stdin-bound child before the injected handshake stalls.
    // The probe's identity uses these exact argv bytes on either host OS.
    #[cfg(windows)]
    {
        vec![
            std::env::var("ComSpec").expect("Windows command interpreter"),
            "/c".into(),
            "more".into(),
        ]
    }
    #[cfg(not(windows))]
    {
        vec!["/bin/cat".into()]
    }
}

fn probe_cwd() -> &'static Path {
    Path::new(pc::WorkspaceLayout::OUTPUTS_ROOT)
}

#[tokio::test]
async fn probe_handshake_timeout_and_spawn_failure_dispose_without_capability_evidence() {
    // R1 exact create + handshake deadline -> error and exact disposal;
    // R2 exact create + failed exec -> error and exact disposal. Neither row
    // returns protocol capability evidence or leaves a false settled strand.
    for fail_spawn in [false, true] {
        let base = tempfile::tempdir().unwrap();
        let argv = if fail_spawn {
            vec!["/missing-acp-test-program".into()]
        } else {
            probe_argv()
        };
        let mut negotiator =
            probe_negotiator(base.path(), "probe-failure", Arc::new(StalledHandshake)).await;
        negotiator.probe.timeout = Duration::from_millis(20);
        let scope = SessionAcpCapabilityNegotiator::probe_scope("probe-failure", &argv, None);
        let error = AcpCapabilityNegotiator::negotiate(&negotiator, &argv, probe_cwd(), None)
            .await
            .unwrap_err();
        assert!(
            error.contains(if fail_spawn {
                "spawn ACP"
            } else {
                "probe timed out"
            }),
            "{error}"
        );
        assert!(
            !base.path().join(&scope).exists(),
            "R1/R2 provider disposal"
        );
        assert!(
            !negotiator.probe.stranded.contains(&scope),
            "R1/R2 no false strand"
        );
    }
}

/// Probe lifecycle decision table: R1 caller cancellation after create ->
/// exact-handle cleanup continues in the Host registry; R2 later Host after
/// proved disposal -> fresh create at the same scope; R3 foreign/process-loss
/// legacy tree -> refuse and preserve bytes; R4 normal handshake -> verified
/// capabilities only after disposal, with no stranded ledger entry. Different
/// owner, argv and auth are distinct discovery coordinates, never grants.
#[tokio::test]
async fn a_cancelled_probe_strands_an_environment_that_its_own_scope_still_names() {
    let argv = probe_argv();

    // R1: dropping the receiver cancels handshake; the owner still runs cleanup.
    let stranded_base = tempfile::tempdir().unwrap();
    let negotiator =
        probe_negotiator(stranded_base.path(), "ws-alpha", Arc::new(StalledHandshake)).await;
    let cancelled = tokio::time::timeout(
        Duration::from_millis(1500),
        AcpCapabilityNegotiator::negotiate(&negotiator, &argv, probe_cwd(), None),
    )
    .await;
    assert!(
        cancelled.is_err(),
        "the stalled handshake must leave the probe unsettled, not finish it"
    );

    let scope = SessionAcpCapabilityNegotiator::probe_scope("ws-alpha", &argv, None);
    assert!(negotiator.background.drain(Duration::from_secs(5)).await);
    assert!(
        !stranded_base.path().join(&scope).exists(),
        "receiver cancellation must finish exact-handle disposal"
    );
    assert!(
        !negotiator.probe.stranded.contains(&scope),
        "verified disposal settles the strand"
    );
    assert!(
        !negotiator
            .probe
            .stranded
            .contains(&SessionAcpCapabilityNegotiator::probe_scope(
                "ws-beta", &argv, None
            )),
        "E2 the retention names the probe that ran, not every scope"
    );

    // R2: only the actual disposal above permits fresh creation.
    let later = probe_negotiator(stranded_base.path(), "ws-alpha", Arc::new(ReadyHandshake)).await;
    AcpCapabilityNegotiator::negotiate(&later, &argv, probe_cwd(), None)
        .await
        .expect("E4 retry follows proved disposal, not adoption by name");
    // A process-loss/foreign legacy tree carries no transferable authority.
    // Same derived name still cannot grant adoption or destructive cleanup.
    std::fs::create_dir(stranded_base.path().join(&scope)).unwrap();
    std::fs::write(stranded_base.path().join(&scope).join("foreign"), "retain").unwrap();
    let after_restart =
        probe_negotiator(stranded_base.path(), "ws-alpha", Arc::new(ReadyHandshake)).await;
    let refusal = AcpCapabilityNegotiator::negotiate(&after_restart, &argv, probe_cwd(), None)
        .await
        .unwrap_err();
    assert!(refusal.contains(&scope));
    assert_eq!(
        std::fs::read_to_string(stranded_base.path().join(&scope).join("foreign")).unwrap(),
        "retain"
    );

    // R3 — a different runtime owner, a different CLI or a different auth
    // method is a different effect and must never adopt this one.
    for (owner, other_argv, auth) in [
        ("ws-beta", argv.clone(), None),
        ("ws-alpha", vec!["/bin/echo".to_string()], None),
        ("ws-alpha", argv.clone(), Some("oauth")),
    ] {
        assert_ne!(
            SessionAcpCapabilityNegotiator::probe_scope(owner, &other_argv, auth),
            scope,
            "E5 {owner}/{other_argv:?}/{auth:?} must not collide with the probe scope"
        );
    }

    // R4 — a probe that completes disposes its own environment, so a settled
    // claim never leaves a false strand behind for an operator to chase.
    let clean_base = tempfile::tempdir().unwrap();
    let clean = probe_negotiator(clean_base.path(), "ws-alpha", Arc::new(ReadyHandshake)).await;
    AcpCapabilityNegotiator::negotiate(&clean, &argv, probe_cwd(), None)
        .await
        .expect("E3 a completed probe negotiates");
    assert!(
        !clean_base.path().join(&scope).exists(),
        "E3 a completed probe disposes its environment"
    );
    assert!(
        !clean.probe.stranded.contains(&scope),
        "E3 a settled claim records no strand"
    );
}

/// The scope is a pure function: same inputs, same name, in any process.
#[test]
fn the_probe_scope_is_a_stable_function_of_owner_and_probe_inputs() {
    let argv = probe_argv();
    let scope = SessionAcpCapabilityNegotiator::probe_scope("ws-alpha", &argv, Some("oauth"));
    assert_eq!(
        scope,
        SessionAcpCapabilityNegotiator::probe_scope("ws-alpha", &argv, Some("oauth")),
        "a repeat probe must land on the same environment"
    );
    // Container labels, Kubernetes object names and filesystem leaves all have
    // to accept it, so keep it to the intersection of what they allow.
    assert!(
        scope.len() < 63
            && scope
                .chars()
                .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-'),
        "the scope must be admissible as a label, an object name and a path leaf: {scope}"
    );
}

/// Rows S1 and S2 of `StrandedProbeEnvironments::lock`: a poisoned ledger
/// reads like the empty ledger a restart leaves and decides no lifecycle.
#[test]
fn a_poisoned_stranded_probe_ledger_reads_as_empty() {
    let ledger = StrandedProbeEnvironments::default();
    ledger.record("scope-a".into());
    assert!(ledger.contains("scope-a"), "S1 record");
    ledger.settle("scope-a");
    assert!(!ledger.contains("scope-a"), "S1 settle");
    ledger.record("scope-a".into());
    crate::session_execution_error::poison_for_test(&ledger.scopes);
    assert!(!ledger.contains("scope-a"), "S2 no strand hint");
    ledger.record("scope-b".into());
    ledger.settle("scope-a");
    assert!(!ledger.contains("scope-b"), "S2 no effect");
}

async fn probe_composition(base: &Path) -> Arc<crate::ExecutorComponents> {
    let mut dependencies = crate::SessionExecutorBuilder::ephemeral(Arc::new(NoLlm), "stub").await;
    dependencies.env.session_provider =
        awaken_session_environment::SandboxEnvironmentProvider::workdir(base).into_provider_roles();
    dependencies.build().expect("original process composition")
}

#[tokio::test]
async fn retained_acp_probe_releases_unrelated_session_owners() {
    // A1 idle Context installed + retained negotiator + composition dropped =>
    // original Assembly, installed Sessions and Context are released. A2 retained negotiator
    // still probes through the selected provider and the original task registry,
    // then physically disposes its own Workdir scope.
    let base = tempfile::tempdir().unwrap();
    let host = probe_composition(base.path()).await;
    let context = host
        .run_assembly
        .ctx_for_session_coordination("acp-owner-idle", None, None)
        .await
        .unwrap();
    assert!(context.env.is_none() && !context.has_active_run());
    let background = host.resources.memory.background();
    let probe = SessionAcpCapabilityNegotiator::new(
        host.run_assembly.clone(),
        "released-acp-owner".into(),
        Duration::from_secs(5),
        Arc::new(ReadyHandshake),
    );
    assert!(
        Arc::ptr_eq(&probe.background, &background),
        "same original task registry"
    );
    let assembly = Arc::downgrade(&host.run_assembly);
    let installed_sessions = Arc::downgrade(&host.run_assembly.installed_sessions);
    let cached = Arc::downgrade(&context);
    drop(context);
    drop(host);
    assert!(
        assembly.upgrade().is_none()
            && installed_sessions.upgrade().is_none()
            && cached.upgrade().is_none()
    );
    let argv = probe_argv();
    probe
        .negotiate(&argv, probe_cwd(), None)
        .await
        .expect("selected provider remains usable");
    assert!(background.drain(Duration::from_secs(5)).await);
    let scope = SessionAcpCapabilityNegotiator::probe_scope("released-acp-owner", &argv, None);
    assert!(
        !base.path().join(scope).exists(),
        "original exact-handle cleanup disposed the scope"
    );
    assert!(
        installed_sessions.upgrade().is_none(),
        "probe does not recreate installed Sessions"
    );
}

struct EnteredHandshake(Arc<tokio::sync::Notify>);

#[async_trait]
impl AcpCapabilityHandshake for EnteredHandshake {
    async fn negotiate(
        &self,
        _: &mut dyn awaken_agent_channel::AgentChannel,
        _: &AcpCapabilityProbeConfig,
    ) -> Result<NegotiatedAcpCapabilities, String> {
        self.0.notify_one();
        std::future::pending().await
    }
}

#[tokio::test]
async fn cancelled_acp_probe_joins_cleanup_after_composition_release() {
    // B1 real Environment + stdin-bound process exist at handshake entry.
    // B2 release the process composition => unrelated installed Sessions are released while
    // the original owned probe continues. B3 abort its caller => the original
    // BackgroundRuns joins the exact process/environment cleanup tail.
    let base = tempfile::tempdir().unwrap();
    let host = probe_composition(base.path()).await;
    let background = host.resources.memory.background();
    let entered = Arc::new(tokio::sync::Notify::new());
    let probe = SessionAcpCapabilityNegotiator::new(
        host.run_assembly.clone(),
        "cancelled-released-acp".into(),
        Duration::from_secs(30),
        Arc::new(EnteredHandshake(entered.clone())),
    );
    let argv = probe_argv();
    let scope = SessionAcpCapabilityNegotiator::probe_scope("cancelled-released-acp", &argv, None);
    let caller = tokio::spawn(async move { probe.negotiate(&argv, probe_cwd(), None).await });
    tokio::time::timeout(Duration::from_secs(5), entered.notified())
        .await
        .expect("real process reached handshake");
    assert!(base.path().join(&scope).exists());
    let assembly = Arc::downgrade(&host.run_assembly);
    let installed_sessions = Arc::downgrade(&host.run_assembly.installed_sessions);
    drop(host);
    assert!(assembly.upgrade().is_none() && installed_sessions.upgrade().is_none());
    caller.abort();
    assert!(caller.await.unwrap_err().is_cancelled());
    assert!(
        background.drain(Duration::from_secs(5)).await,
        "original cleanup task is joined"
    );
    assert!(!base.path().join(scope).exists());
    assert!(installed_sessions.upgrade().is_none());
}

/// A real probe environment's lifecycle whose first `stalls` disposals never
/// finish, as a container runtime wedged under load does; later disposals
/// reach the real adapter.
struct StallingDispose {
    inner: Arc<dyn EnvironmentLifecycle>,
    stalls: std::sync::atomic::AtomicUsize,
}

#[async_trait]
impl EnvironmentLifecycle for StallingDispose {
    fn handle(&self) -> pc::SandboxHandle {
        self.inner.handle()
    }

    async fn stop_bound_processes(
        &self,
    ) -> Result<awaken_session_environment_contract::EnvironmentStopProof, pc::SandboxError> {
        self.inner.stop_bound_processes().await
    }

    async fn quiesce(
        &self,
    ) -> Result<awaken_session_environment_contract::EnvironmentQuiescenceProof, pc::SandboxError>
    {
        self.inner.quiesce().await
    }

    async fn dispose(&self) -> Result<(), pc::SandboxError> {
        let stalled = self
            .stalls
            .fetch_update(
                std::sync::atomic::Ordering::SeqCst,
                std::sync::atomic::Ordering::SeqCst,
                |left| left.checked_sub(1),
            )
            .is_ok();
        if stalled {
            std::future::pending::<()>().await;
        }
        self.inner.dispose().await
    }

    async fn acknowledge_memory_reconciliation(
        &self,
        effect_fence: &pc::SandboxEffectFence,
        complete_materializations: &[pc::MemoryMaterializationEvidence],
        authority: &dyn pc::CurrentExecutionAuthority,
    ) -> Result<(), pc::SandboxError> {
        self.inner
            .acknowledge_memory_reconciliation(effect_fence, complete_materializations, authority)
            .await
    }

    async fn prepare_disposal_for_effect(
        &self,
        effect_fence: &pc::SandboxEffectFence,
        authority: &dyn pc::CurrentExecutionAuthority,
    ) -> Result<pc::SandboxEffectFence, pc::SandboxError> {
        self.inner
            .prepare_disposal_for_effect(effect_fence, authority)
            .await
    }

    async fn dispose_for_effect(
        &self,
        authorization: &pc::SandboxDisposalAuthorization,
        authority: &dyn pc::CurrentExecutionAuthority,
    ) -> Result<(), pc::SandboxError> {
        self.inner
            .dispose_for_effect(authorization, authority)
            .await
    }

    async fn checkpoint_for_effect(
        &self,
        request: &pc::SandboxCheckpointCaptureRequest,
        store: &dyn pc::SandboxCheckpointStore,
        effect_fence: &pc::SandboxEffectFence,
        authority: &dyn pc::CurrentExecutionAuthority,
    ) -> Result<pc::SandboxCheckpointRef, pc::SandboxError> {
        self.inner
            .checkpoint_for_effect(request, store, effect_fence, authority)
            .await
    }

    async fn cleanup_checkpoint_for_terminal(
        &self,
        request: &pc::SandboxCheckpointCaptureRequest,
        store: &dyn pc::SandboxCheckpointStore,
        expected_effect_fence: &pc::SandboxEffectFence,
        terminal_effect_fence: &pc::SandboxEffectFence,
        authority: &dyn pc::CurrentExecutionAuthority,
    ) -> Result<(), pc::SandboxError> {
        self.inner
            .cleanup_checkpoint_for_terminal(
                request,
                store,
                expected_effect_fence,
                terminal_effect_fence,
                authority,
            )
            .await
    }
}

/// A probe whose disposal outlives its bound leaves a realization at the
/// derived scope that the provider refuses to create over. Causes: C1 the
/// disposal bound elapsed; C2 a later probe of the same CLI in this process;
/// C3 the runtime now completes the retained disposal. Effects: E1 the probe
/// answers with a timeout and the ledger retains the exact handle; E2 the
/// leftover blocks a plain create at that scope; E3 the later probe reaps the
/// handle first, then creates, negotiates and disposes its own environment;
/// E4 a reap that still cannot finish refuses before any create, keeps the
/// handle, and the following probe recovers.
///
/// | Rule | C1 | C2 | C3 | Effect |
/// |---|---|---|---|---|
/// | P1 | Y | N | - | E1 + E2 |
/// | P2 | Y | Y | N | E4 (refused, handle kept) |
/// | P3 | Y | Y | Y | E3 (verified capability, scope gone, strand settled) |
#[tokio::test]
async fn a_probe_whose_disposal_timed_out_is_reaped_by_the_next_probe_at_its_scope() {
    let base = tempfile::tempdir().unwrap();
    let mut negotiator = probe_negotiator(
        base.path(),
        "probe-dispose-timeout",
        Arc::new(ReadyHandshake),
    )
    .await;
    negotiator.probe.dispose_bound = Duration::from_secs(1);
    let argv = probe_argv();
    let scope = SessionAcpCapabilityNegotiator::probe_scope("probe-dispose-timeout", &argv, None);
    let spec = crate::sandbox_layout::agent_run_sandbox_spec(&scope);
    let stranded = Arc::clone(&negotiator.probe.stranded);

    // P1: the probe environment exists and its disposal does not finish.
    let environment = negotiator
        .probe
        .provider
        .realizer()
        .create_unattached(&spec)
        .await
        .expect("probe environment realized");
    let error = stranded
        .dispose_within(
            &scope,
            Arc::new(StallingDispose {
                inner: environment.lifecycle().clone(),
                stalls: 2.into(),
            }),
            negotiator.probe.dispose_bound,
        )
        .await
        .unwrap_err();
    assert!(error.to_string().contains("timed out"), "P1 E1 {error}");
    assert!(stranded.contains(&scope), "P1 E1 strand recorded");
    assert!(
        base.path().join(&scope).exists(),
        "P1 the realization still stands"
    );
    assert!(
        negotiator
            .probe
            .provider
            .realizer()
            .create_unattached(&spec)
            .await
            .is_err(),
        "P1 E2 the leftover realization blocks a create at its scope"
    );

    // P2: the retained disposal stalls again, so the probe refuses before create.
    let refusal = AcpCapabilityNegotiator::negotiate(&negotiator, &argv, probe_cwd(), None)
        .await
        .unwrap_err();
    assert!(
        refusal.contains("left its environment undisposed") && refusal.contains(&scope),
        "P2 E4 {refusal}"
    );
    assert!(stranded.contains(&scope), "P2 E4 handle kept");
    assert!(base.path().join(&scope).exists());

    // P3: the runtime completes the retained disposal; the probe recovers.
    AcpCapabilityNegotiator::negotiate(&negotiator, &argv, probe_cwd(), None)
        .await
        .expect("P3 E3 the later probe reaps the strand and verifies the capability");
    assert!(!base.path().join(&scope).exists(), "P3 E3 scope disposed");
    assert!(!stranded.contains(&scope), "P3 E3 strand settled");
}

/// Models a Container environment whose first disposal removes the physical
/// environment and reports a skipped in-container harvest (non-404 quiescence
/// failure), while the subsequent retry on the same handle observes completed
/// removal and succeeds idempotently.
struct RemovedWithSkippedHarvestOnce {
    inner: Arc<dyn EnvironmentLifecycle>,
    failed_once: std::sync::atomic::AtomicBool,
}

#[async_trait]
impl EnvironmentLifecycle for RemovedWithSkippedHarvestOnce {
    fn handle(&self) -> pc::SandboxHandle {
        self.inner.handle()
    }

    async fn stop_bound_processes(
        &self,
    ) -> Result<awaken_session_environment_contract::EnvironmentStopProof, pc::SandboxError> {
        self.inner.stop_bound_processes().await
    }

    async fn quiesce(
        &self,
    ) -> Result<awaken_session_environment_contract::EnvironmentQuiescenceProof, pc::SandboxError>
    {
        self.inner.quiesce().await
    }

    async fn dispose(&self) -> Result<(), pc::SandboxError> {
        self.inner.dispose().await?;
        if !self
            .failed_once
            .swap(true, std::sync::atomic::Ordering::SeqCst)
        {
            return Err(pc::SandboxError::backend(
                "dispose",
                "removed the environment but skipped its in-container harvest, \
                 because the container could not be quiesced: reaping exited with Some(125)",
            ));
        }
        Ok(())
    }

    async fn acknowledge_memory_reconciliation(
        &self,
        effect_fence: &pc::SandboxEffectFence,
        complete_materializations: &[pc::MemoryMaterializationEvidence],
        authority: &dyn pc::CurrentExecutionAuthority,
    ) -> Result<(), pc::SandboxError> {
        self.inner
            .acknowledge_memory_reconciliation(effect_fence, complete_materializations, authority)
            .await
    }

    async fn prepare_disposal_for_effect(
        &self,
        effect_fence: &pc::SandboxEffectFence,
        authority: &dyn pc::CurrentExecutionAuthority,
    ) -> Result<pc::SandboxEffectFence, pc::SandboxError> {
        self.inner
            .prepare_disposal_for_effect(effect_fence, authority)
            .await
    }

    async fn dispose_for_effect(
        &self,
        authorization: &pc::SandboxDisposalAuthorization,
        authority: &dyn pc::CurrentExecutionAuthority,
    ) -> Result<(), pc::SandboxError> {
        self.inner
            .dispose_for_effect(authorization, authority)
            .await
    }

    async fn checkpoint_for_effect(
        &self,
        request: &pc::SandboxCheckpointCaptureRequest,
        store: &dyn pc::SandboxCheckpointStore,
        effect_fence: &pc::SandboxEffectFence,
        authority: &dyn pc::CurrentExecutionAuthority,
    ) -> Result<pc::SandboxCheckpointRef, pc::SandboxError> {
        self.inner
            .checkpoint_for_effect(request, store, effect_fence, authority)
            .await
    }

    async fn cleanup_checkpoint_for_terminal(
        &self,
        request: &pc::SandboxCheckpointCaptureRequest,
        store: &dyn pc::SandboxCheckpointStore,
        expected_effect_fence: &pc::SandboxEffectFence,
        terminal_effect_fence: &pc::SandboxEffectFence,
        authority: &dyn pc::CurrentExecutionAuthority,
    ) -> Result<(), pc::SandboxError> {
        self.inner
            .cleanup_checkpoint_for_terminal(
                request,
                store,
                expected_effect_fence,
                terminal_effect_fence,
                authority,
            )
            .await
    }
}

#[tokio::test]
async fn a_probe_whose_disposal_removed_the_environment_recovers_on_the_next_reap() {
    let base = tempfile::tempdir().unwrap();
    let negotiator = probe_negotiator(
        base.path(),
        "probe-dispose-removed-skip",
        Arc::new(ReadyHandshake),
    )
    .await;
    let argv = probe_argv();
    let scope =
        SessionAcpCapabilityNegotiator::probe_scope("probe-dispose-removed-skip", &argv, None);
    let spec = crate::sandbox_layout::agent_run_sandbox_spec(&scope);
    let stranded = Arc::clone(&negotiator.probe.stranded);

    let environment = negotiator
        .probe
        .provider
        .realizer()
        .create_unattached(&spec)
        .await
        .expect("probe environment realized");
    let first_err = stranded
        .dispose_within(
            &scope,
            Arc::new(RemovedWithSkippedHarvestOnce {
                inner: environment.lifecycle().clone(),
                failed_once: std::sync::atomic::AtomicBool::new(false),
            }),
            negotiator.probe.dispose_bound,
        )
        .await
        .expect_err("first disposal fails closed on skipped harvest");
    assert!(
        first_err
            .to_string()
            .contains("skipped its in-container harvest"),
        "{first_err}"
    );
    assert!(stranded.contains(&scope), "handle retained after failure");
    assert!(
        !base.path().join(&scope).exists(),
        "physical scope was already removed on first disposal"
    );

    // Next probe reaps the already-removed handle idempotently, settles the
    // strand, advances generation to a fresh scope, creates a fresh
    // environment, verifies capabilities, and retires that disposed generation.
    AcpCapabilityNegotiator::negotiate(&negotiator, &argv, probe_cwd(), None)
        .await
        .expect("subsequent probe settles the already-removed strand and recovers");
    assert_eq!(negotiator.probe.stranded.current_generation(&scope), 2);
    let next_scope = SessionAcpCapabilityNegotiator::probe_scope_for_generation(&scope, 1);
    assert_ne!(next_scope, scope);
    assert!(!base.path().join(&scope).exists());
    assert!(!base.path().join(&next_scope).exists());
    assert!(!stranded.contains(&scope));
    assert!(!stranded.contains(&next_scope));
}

#[tokio::test]
async fn failed_probe_with_proved_disposal_advances_generation_and_respects_bound() {
    struct FailOnceHandshake(std::sync::atomic::AtomicBool);

    #[async_trait]
    impl AcpCapabilityHandshake for FailOnceHandshake {
        async fn negotiate(
            &self,
            _channel: &mut dyn awaken_agent_channel::AgentChannel,
            _config: &AcpCapabilityProbeConfig,
        ) -> Result<NegotiatedAcpCapabilities, String> {
            if !self.0.swap(true, std::sync::atomic::Ordering::SeqCst) {
                return Err("transient handshake error".into());
            }
            Ok(NegotiatedAcpCapabilities {
                protocol_version: "1".into(),
                load_session: true,
                prompt_image: false,
                prompt_audio: false,
                prompt_embedded_context: false,
                mcp_http: true,
                mcp_sse: false,
                session_list: false,
                modes: Vec::new(),
                config_options: Vec::new(),
            })
        }
    }

    let base = tempfile::tempdir().unwrap();
    let negotiator = probe_negotiator(
        base.path(),
        "probe-retry-gen",
        Arc::new(FailOnceHandshake(std::sync::atomic::AtomicBool::new(false))),
    )
    .await;
    let argv = probe_argv();
    let base_scope = SessionAcpCapabilityNegotiator::probe_scope("probe-retry-gen", &argv, None);

    let err = AcpCapabilityNegotiator::negotiate(&negotiator, &argv, probe_cwd(), None)
        .await
        .unwrap_err();
    assert!(err.contains("transient handshake error"), "{err}");
    assert_eq!(negotiator.probe.stranded.current_generation(&base_scope), 1);
    assert!(!base.path().join(&base_scope).exists());

    // Simulate an occupied/retired generation-0 scope: generation-1 succeeds cleanly.
    std::fs::create_dir(base.path().join(&base_scope)).unwrap();
    AcpCapabilityNegotiator::negotiate(&negotiator, &argv, probe_cwd(), None)
        .await
        .expect("retry uses fresh generation-1 scope");
    let gen1 = SessionAcpCapabilityNegotiator::probe_scope_for_generation(&base_scope, 1);
    assert!(!base.path().join(&gen1).exists());
    assert!(gen1.len() < 63);

    // Exhausting MAX_PROBE_RETRY_GENERATIONS persists the exhausted sentinel so
    // subsequent probes fail locally with ZERO provider create_unattached calls
    // instead of hammering the broker with retired gen-N tickets.
    let overflow = negotiator
        .probe
        .stranded
        .advance_generation(&base_scope, MAX_PROBE_RETRY_GENERATIONS)
        .unwrap_err();
    assert!(
        overflow
            .to_string()
            .contains("exceeded maximum bounded retry generations"),
        "{overflow}"
    );
    assert!(
        matches!(
            negotiator
                .probe
                .stranded
                .current_generation_state(&base_scope),
            ProbeGenerationState::Cooldown { next_epoch, .. } if next_epoch.raw() == 1
        ),
        "exhausting epoch 0 must enter bounded Cooldown before epoch 1"
    );
    assert!(
        negotiator.probe.stranded.current_generation(&base_scope) > MAX_PROBE_RETRY_GENERATIONS,
        "exhausted sentinel must persist after advance_generation overflow"
    );
    let post_exhaust_err =
        AcpCapabilityNegotiator::negotiate(&negotiator, &argv, probe_cwd(), None)
            .await
            .unwrap_err();
    assert!(
        post_exhaust_err.contains("exceeded maximum bounded retry generations"),
        "post-exhaustion negotiate must fail fast locally before create_unattached: {post_exhaust_err}"
    );
    let gen_max = SessionAcpCapabilityNegotiator::probe_scope_for_generation(
        &base_scope,
        MAX_PROBE_RETRY_GENERATIONS,
    );
    assert!(
        !base.path().join(&gen_max).exists(),
        "post-exhaustion call must not create any provider sandbox"
    );
}

/// Strict one-shot Create contract harness modeling the Kubernetes Create
/// Broker's single-use ticket law: once a scope is realized, even after
/// disposal, any subsequent Create for that same scope fails with a Conflict/503
/// replay refusal.
struct OneShotCreateProvider {
    inner: awaken_session_environment_contract::SandboxProviderRoles,
    created_scopes: awaken_sync::LeafLock<Vec<String>>,
    retired_scopes: awaken_sync::LeafLock<std::collections::BTreeSet<String>>,
    duplicate_scope_creates: std::sync::atomic::AtomicUsize,
    post_commit_create_failures: std::sync::atomic::AtomicUsize,
}

impl OneShotCreateProvider {
    fn wrap(inner: awaken_session_environment_contract::SandboxProviderRoles) -> Arc<Self> {
        Arc::new(Self {
            inner,
            created_scopes: awaken_sync::LeafLock::new(Vec::new()),
            retired_scopes: awaken_sync::LeafLock::new(std::collections::BTreeSet::new()),
            duplicate_scope_creates: std::sync::atomic::AtomicUsize::new(0),
            post_commit_create_failures: std::sync::atomic::AtomicUsize::new(0),
        })
    }

    fn inject_post_commit_create_failures(&self, count: usize) {
        self.post_commit_create_failures
            .store(count, std::sync::atomic::Ordering::SeqCst);
    }

    fn create_count(&self) -> usize {
        self.created_scopes.lock().len()
    }

    fn duplicate_creates(&self) -> usize {
        self.duplicate_scope_creates
            .load(std::sync::atomic::Ordering::SeqCst)
    }

    fn created_scopes(&self) -> Vec<String> {
        self.created_scopes.lock().clone()
    }
}

#[async_trait]
impl pc::SandboxReadiness for OneShotCreateProvider {
    fn capabilities(&self) -> pc::SandboxCapabilities {
        self.inner.readiness().capabilities()
    }

    fn checkpoint_formats(&self) -> Vec<String> {
        self.inner.readiness().checkpoint_formats()
    }

    fn supports_resident_quiescence(&self) -> bool {
        self.inner.readiness().supports_resident_quiescence()
    }

    async fn probe_ready(&self) -> Result<(), pc::SandboxError> {
        self.inner.readiness().probe_ready().await
    }
}

impl pc::SandboxInstallation for OneShotCreateProvider {
    fn install_memory_mounter(&self, mounter: Arc<dyn pc::MemoryMounter>) {
        self.inner.installation().install_memory_mounter(mounter);
    }

    fn install_secret_broker(&self, broker: Arc<dyn pc::SecretBroker>) {
        self.inner.installation().install_secret_broker(broker);
    }
}

#[async_trait]
impl awaken_session_environment_contract::EnvironmentRealizer for OneShotCreateProvider {
    fn supports_host_identity(&self) -> bool {
        self.inner.realizer().supports_host_identity()
    }

    fn effective_spec(&self, spec: &pc::SandboxSpec) -> Result<pc::SandboxSpec, pc::SandboxError> {
        self.inner.realizer().effective_spec(spec)
    }

    async fn prewarm_images(&self, specs: &[pc::SandboxSpec]) -> Result<(), pc::SandboxError> {
        self.inner.realizer().prewarm_images(specs).await
    }

    async fn create_effective_for_effect(
        &self,
        spec: &pc::SandboxSpec,
        effect: pc::SandboxEffect<'_>,
        source_handle: Option<&pc::SandboxHandle>,
        kind: awaken_session_environment_contract::EnvironmentRealizationKind,
    ) -> Result<awaken_session_environment_contract::SessionEnvironment, pc::SandboxError> {
        let scope = spec.scope.clone();
        self.created_scopes.lock().push(scope.clone());
        if !self.retired_scopes.lock().insert(scope.clone()) {
            self.duplicate_scope_creates
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            return Err(pc::SandboxError::backend(
                "one-shot K8s Create ledger",
                format!(
                    "Kubernetes broker refused replay for already-retired scope `{scope}`: 409 Conflict"
                ),
            ));
        }
        if self
            .post_commit_create_failures
            .fetch_update(
                std::sync::atomic::Ordering::SeqCst,
                std::sync::atomic::Ordering::SeqCst,
                |n| n.checked_sub(1),
            )
            .is_ok()
        {
            return Err(pc::SandboxError::backend(
                "simulated post-create failure",
                "pod readiness timed out after one-shot Create committed",
            ));
        }
        self.inner
            .realizer()
            .create_effective_for_effect(spec, effect, source_handle, kind)
            .await
    }
}

#[async_trait]
impl awaken_session_environment_contract::EnvironmentAdoption for OneShotCreateProvider {
    fn effective_adoption_layout(
        &self,
        spec: &pc::SandboxSpec,
        handle: &pc::SandboxHandle,
    ) -> Result<awaken_session_environment_contract::EnvironmentAdoptionLayout, pc::SandboxError>
    {
        self.inner
            .adoption()
            .effective_adoption_layout(spec, handle)
    }

    async fn observe_effective(
        &self,
        spec: &pc::SandboxSpec,
        handle: &pc::SandboxHandle,
        retained: Option<&awaken_session_environment_contract::SessionEnvironment>,
        basis: pc::SandboxObservationBasis<'_>,
        purpose: pc::SandboxObservationPurpose,
    ) -> Result<pc::SandboxObservation, pc::SandboxError> {
        self.inner
            .adoption()
            .observe_effective(spec, handle, retained, basis, purpose)
            .await
    }

    fn validate_closed_observation(
        &self,
        handle: &pc::SandboxHandle,
        observation: &pc::SandboxObservation,
    ) -> Result<(), pc::SandboxError> {
        self.inner
            .adoption()
            .validate_closed_observation(handle, observation)
    }

    async fn adopt_effective_for_effect(
        &self,
        spec: &pc::SandboxSpec,
        handle: &pc::SandboxHandle,
        effect: pc::SandboxEffect<'_>,
    ) -> Result<awaken_session_environment_contract::SessionEnvironment, pc::SandboxError> {
        self.inner
            .adoption()
            .adopt_effective_for_effect(spec, handle, effect)
            .await
    }

    async fn rebind_retained(
        &self,
        spec: &pc::SandboxSpec,
        handle: &pc::SandboxHandle,
        retained: &awaken_session_environment_contract::SessionEnvironment,
        effect: pc::SandboxEffect<'_>,
    ) -> Result<awaken_session_environment_contract::SessionEnvironment, pc::SandboxError> {
        self.inner
            .adoption()
            .rebind_retained(spec, handle, retained, effect)
            .await
    }
}

#[async_trait]
impl awaken_session_environment_contract::EnvironmentTerminalRealization for OneShotCreateProvider {
    fn terminal_data_is_readable(&self) -> bool {
        self.inner.terminal().terminal_data_is_readable()
    }

    async fn prepare_terminal_effective_for_effect(
        &self,
        spec: &pc::SandboxSpec,
        handle: Option<&pc::SandboxHandle>,
        expected_effect_fence: Option<&pc::SandboxEffectFence>,
        terminal_effect_fence: &pc::SandboxEffectFence,
        authority: &dyn pc::CurrentExecutionAuthority,
    ) -> Result<Option<awaken_session_environment_contract::SessionEnvironment>, pc::SandboxError>
    {
        self.inner
            .terminal()
            .prepare_terminal_effective_for_effect(
                spec,
                handle,
                expected_effect_fence,
                terminal_effect_fence,
                authority,
            )
            .await
    }

    async fn restore(
        &self,
        spec: &pc::SandboxSpec,
        request: &pc::SandboxRestoreRequest,
        store: &dyn pc::SandboxCheckpointStore,
        effect: pc::SandboxEffect<'_>,
    ) -> Result<pc::SandboxHandle, pc::SandboxError> {
        self.inner
            .terminal()
            .restore(spec, request, store, effect)
            .await
    }

    async fn dispose_restored(
        &self,
        spec: &pc::SandboxSpec,
        request: &pc::SandboxRestoreRequest,
        authorization: &pc::SandboxDisposalAuthorization,
        authority: &dyn pc::CurrentExecutionAuthority,
    ) -> Result<(), pc::SandboxError> {
        self.inner
            .terminal()
            .dispose_restored(spec, request, authorization, authority)
            .await
    }
}

struct AlwaysFailHandshake;
#[async_trait]
impl AcpCapabilityHandshake for AlwaysFailHandshake {
    async fn negotiate(
        &self,
        _channel: &mut dyn awaken_agent_channel::AgentChannel,
        _config: &AcpCapabilityProbeConfig,
    ) -> Result<NegotiatedAcpCapabilities, String> {
        Err("agent stream ended before turn end".into())
    }
}

#[tokio::test]
async fn exhausted_failing_probe_stops_creating_after_bounded_generations() {
    // L1+L2 end-to-end regression against a strict one-shot Create harness:
    // Driving public negotiate() past MAX_PROBE_RETRY_GENERATIONS + 1 must
    // transition into Exhausted on the final disposed generation and emit
    // zero provider Create calls on all subsequent retries (no -r8 storm).
    let base = tempfile::tempdir().unwrap();
    let mut negotiator = probe_negotiator(
        base.path(),
        "probe-exhausted-loop",
        Arc::new(AlwaysFailHandshake),
    )
    .await;
    let one_shot = OneShotCreateProvider::wrap(negotiator.probe.provider.clone());
    negotiator.probe.provider =
        awaken_session_environment_contract::SandboxProviderRoles::new(one_shot.clone());

    let argv = probe_argv();
    let base_scope =
        SessionAcpCapabilityNegotiator::probe_scope("probe-exhausted-loop", &argv, None);
    let max_creates = (MAX_PROBE_RETRY_GENERATIONS as usize) + 1;

    for attempt in 0..max_creates {
        let err = AcpCapabilityNegotiator::negotiate(&negotiator, &argv, probe_cwd(), None)
            .await
            .unwrap_err();
        assert!(
            err.contains("agent stream ended before turn end"),
            "attempt {attempt} should report real handshake failure: {err}"
        );
        assert_eq!(one_shot.create_count(), attempt + 1);
        assert_eq!(one_shot.duplicate_creates(), 0);
    }

    assert!(
        matches!(
            negotiator
                .probe
                .stranded
                .current_generation_state(&base_scope),
            ProbeGenerationState::Cooldown { next_epoch, .. } if next_epoch.raw() == 1
        ),
        "retiring MAX_PROBE_RETRY_GENERATIONS in epoch 0 must enter Cooldown for epoch 1"
    );

    // Every subsequent retry during cooldown must fail closed locally with zero
    // provider calls and an identical deterministic error (for log gating).
    let mut cooldown_errors = std::collections::BTreeSet::new();
    for extra in 0..4 {
        let err = AcpCapabilityNegotiator::negotiate(&negotiator, &argv, probe_cwd(), None)
            .await
            .unwrap_err();
        assert!(
            err.contains(ACP_PROBE_RETRY_EXHAUSTED_MARKER) && err.contains("in cooldown"),
            "post-exhaustion attempt {extra} must fail closed in cooldown: {err}"
        );
        cooldown_errors.insert(err);
        assert_eq!(
            one_shot.create_count(),
            max_creates,
            "post-exhaustion attempt {extra} must never call create_unattached"
        );
        assert_eq!(one_shot.duplicate_creates(), 0);
    }
    assert_eq!(
        cooldown_errors.len(),
        1,
        "cooldown error string must remain deterministic across ticks for ProbeFailureLogGate"
    );

    let scopes = one_shot.created_scopes();
    let unique: std::collections::BTreeSet<_> = scopes.iter().collect();
    assert_eq!(
        unique.len(),
        max_creates,
        "all created scopes must be distinct"
    );
}

#[tokio::test]
async fn failed_create_unattached_without_strand_advances_generation_to_avoid_burned_ticket_loop() {
    struct OkHandshake;

    #[async_trait]
    impl AcpCapabilityHandshake for OkHandshake {
        async fn negotiate(
            &self,
            _channel: &mut dyn awaken_agent_channel::AgentChannel,
            _config: &AcpCapabilityProbeConfig,
        ) -> Result<NegotiatedAcpCapabilities, String> {
            Ok(NegotiatedAcpCapabilities {
                protocol_version: "1".into(),
                load_session: true,
                prompt_image: false,
                prompt_audio: false,
                prompt_embedded_context: false,
                mcp_http: true,
                mcp_sse: false,
                session_list: false,
                modes: Vec::new(),
                config_options: Vec::new(),
            })
        }
    }

    let base = tempfile::tempdir().expect("tempdir");
    let negotiator = probe_negotiator(
        base.path(),
        "create-fail-burned-ticket",
        Arc::new(OkHandshake),
    )
    .await;
    let argv = probe_argv();
    let base_scope =
        SessionAcpCapabilityNegotiator::probe_scope("create-fail-burned-ticket", &argv, None);

    // Pre-occupy gen-0 directory so create_unattached fails without a recorded strand
    // (mirroring a burned one-shot broker Create ticket after mid-Create Coordinator kill).
    std::fs::create_dir_all(base.path().join(&base_scope)).expect("pre-occupy gen-0");
    let err = AcpCapabilityNegotiator::negotiate(&negotiator, &argv, probe_cwd(), None)
        .await
        .expect_err("gen-0 create fails because scope is occupied");
    assert!(
        err.contains("create ACP capability probe environment"),
        "unexpected error: {err}"
    );
    assert_eq!(
        negotiator.probe.stranded.current_generation(&base_scope),
        1,
        "failed create_unattached without strand must advance generation to avoid burned-ticket loop"
    );

    // Subsequent negotiate recovers cleanly on fresh gen-1 scope.
    let caps = AcpCapabilityNegotiator::negotiate(&negotiator, &argv, probe_cwd(), None)
        .await
        .expect("gen-1 succeeds cleanly");
    assert_eq!(caps.protocol_version, "1");
}

#[tokio::test]
async fn succeeded_probe_advances_generation_so_subsequent_refresh_never_collides_with_oneshot_ledger()
 {
    // L1+L2: Even after a healthy probe succeeds and disposes its Pod, a later
    // uncached refresh must advance to a fresh generation instead of reusing
    // the retired generation-0 one-shot Create ticket.
    let base = tempfile::tempdir().unwrap();
    let mut negotiator = probe_negotiator(
        base.path(),
        "probe-healthy-refresh",
        Arc::new(ReadyHandshake),
    )
    .await;
    let one_shot = OneShotCreateProvider::wrap(negotiator.probe.provider.clone());
    negotiator.probe.provider =
        awaken_session_environment_contract::SandboxProviderRoles::new(one_shot.clone());

    let argv = probe_argv();
    for round in 0..3 {
        AcpCapabilityNegotiator::negotiate(&negotiator, &argv, probe_cwd(), None)
            .await
            .unwrap_or_else(|err| panic!("healthy refresh round {round} failed: {err}"));
        assert_eq!(one_shot.create_count(), round + 1);
        assert_eq!(one_shot.duplicate_creates(), 0);
    }
    let scopes = one_shot.created_scopes();
    let unique: std::collections::BTreeSet<_> = scopes.iter().collect();
    assert_eq!(unique.len(), 3, "each refresh must use a distinct scope");
}

#[tokio::test]
async fn stranded_dispose_at_max_generation_reaps_then_exhausts_without_creating() {
    // L1+L2: When disposal fails at MAX_PROBE_RETRY_GENERATIONS, state stays
    // Active(8) so the next probe can reap the retained handle; once reaped,
    // generation transitions to Exhausted with zero new Create calls.
    let base = tempfile::tempdir().unwrap();
    let mut negotiator =
        probe_negotiator(base.path(), "probe-max-strand", Arc::new(ReadyHandshake)).await;
    let one_shot = OneShotCreateProvider::wrap(negotiator.probe.provider.clone());
    negotiator.probe.provider =
        awaken_session_environment_contract::SandboxProviderRoles::new(one_shot.clone());

    let argv = probe_argv();
    let base_scope = SessionAcpCapabilityNegotiator::probe_scope("probe-max-strand", &argv, None);
    let stranded = Arc::clone(&negotiator.probe.stranded);

    // Advance directly to Active(MAX_PROBE_RETRY_GENERATIONS) and simulate a
    // stranded environment at -r8 whose first disposal failed.
    for generation in 0..MAX_PROBE_RETRY_GENERATIONS {
        assert_eq!(
            stranded
                .advance_generation(&base_scope, generation)
                .unwrap(),
            generation + 1
        );
    }
    let max_scope = SessionAcpCapabilityNegotiator::probe_scope_for_generation(
        &base_scope,
        MAX_PROBE_RETRY_GENERATIONS,
    );
    let spec = crate::sandbox_layout::agent_run_sandbox_spec(&max_scope);
    let env = negotiator
        .probe
        .provider
        .realizer()
        .create_unattached(&spec)
        .await
        .expect("max-generation probe realized");
    assert_eq!(one_shot.create_count(), 1);
    stranded
        .dispose_within(
            &max_scope,
            Arc::new(RemovedWithSkippedHarvestOnce {
                inner: env.lifecycle().clone(),
                failed_once: std::sync::atomic::AtomicBool::new(false),
            }),
            negotiator.probe.dispose_bound,
        )
        .await
        .expect_err("first dispose fails and retains handle");

    // Next negotiate() reaps the stranded -r8 handle, transitions to Exhausted,
    // and refuses without creating a new Pod.
    let err = AcpCapabilityNegotiator::negotiate(&negotiator, &argv, probe_cwd(), None)
        .await
        .unwrap_err();
    assert!(
        err.contains("exceeded maximum bounded retry generations"),
        "{err}"
    );
    assert!(!stranded.contains(&max_scope), "strand must be settled");
    assert_eq!(
        one_shot.create_count(),
        1,
        "reap at max gen must not create"
    );
    assert_eq!(one_shot.duplicate_creates(), 0);

    // Subsequent call stays Exhausted with zero creates.
    let err2 = AcpCapabilityNegotiator::negotiate(&negotiator, &argv, probe_cwd(), None)
        .await
        .unwrap_err();
    assert!(
        err2.contains("exceeded maximum bounded retry generations"),
        "{err2}"
    );
    assert_eq!(one_shot.create_count(), 1);
    assert_eq!(one_shot.duplicate_creates(), 0);
}

#[tokio::test]
async fn deterministic_state_machine_fuzz_never_reuses_retired_oneshot_scopes_or_exceeds_bound() {
    // L4 deterministic state-machine fuzzing across 12 seeds x 16 steps mixing
    // HandshakeOk / HandshakeFail outcomes against OneShotCreateProvider.
    struct ScriptedHandshake {
        outcomes: Vec<bool>,
        cursor: std::sync::atomic::AtomicUsize,
    }

    #[async_trait]
    impl AcpCapabilityHandshake for ScriptedHandshake {
        async fn negotiate(
            &self,
            channel: &mut dyn awaken_agent_channel::AgentChannel,
            config: &AcpCapabilityProbeConfig,
        ) -> Result<NegotiatedAcpCapabilities, String> {
            let idx = self
                .cursor
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            if self.outcomes.get(idx).copied().unwrap_or(false) {
                ReadyHandshake.negotiate(channel, config).await
            } else {
                Err(format!("seeded handshake failure #{idx}"))
            }
        }
    }

    let max_creates = (MAX_PROBE_RETRY_GENERATIONS as usize) + 1;
    let argv = probe_argv();
    for seed in 1_u64..=12 {
        let mut rng = seed.wrapping_mul(0x9E37_79B9_7F4A_7C15);
        let mut outcomes = Vec::with_capacity(16);
        for _ in 0..16 {
            rng = rng.wrapping_mul(6364136223846793005).wrapping_add(1);
            outcomes.push((rng >> 63) == 1);
        }
        let base = tempfile::tempdir().unwrap();
        let owner = format!("probe-fuzz-seed-{seed}");
        let mut negotiator = probe_negotiator(
            base.path(),
            &owner,
            Arc::new(ScriptedHandshake {
                outcomes,
                cursor: std::sync::atomic::AtomicUsize::new(0),
            }),
        )
        .await;
        let one_shot = OneShotCreateProvider::wrap(negotiator.probe.provider.clone());
        negotiator.probe.provider =
            awaken_session_environment_contract::SandboxProviderRoles::new(one_shot.clone());
        let base_scope = SessionAcpCapabilityNegotiator::probe_scope(&owner, &argv, None);

        for step in 0..16 {
            let before_creates = one_shot.create_count();
            let was_paused = !matches!(
                negotiator
                    .probe
                    .stranded
                    .current_generation_state(&base_scope),
                ProbeGenerationState::Active(_)
            );
            let res =
                AcpCapabilityNegotiator::negotiate(&negotiator, &argv, probe_cwd(), None).await;
            let after_creates = one_shot.create_count();
            assert_eq!(
                one_shot.duplicate_creates(),
                0,
                "seed={seed} step={step}: duplicate one-shot scope create forbidden"
            );
            assert!(
                after_creates <= max_creates,
                "seed={seed} step={step}: creates {after_creates} exceeded bound {max_creates}"
            );
            if was_paused {
                assert_eq!(
                    after_creates, before_creates,
                    "seed={seed} step={step}: paused/exhausted probe must perform zero creates"
                );
                assert!(
                    res.unwrap_err()
                        .contains("exceeded maximum bounded retry generations"),
                    "seed={seed} step={step}: paused/exhausted probe must return bounded-exhaustion error"
                );
            }
        }
        assert_eq!(one_shot.create_count(), max_creates);
        assert!(matches!(
            negotiator
                .probe
                .stranded
                .current_generation_state(&base_scope),
            ProbeGenerationState::Cooldown { next_epoch, .. } if next_epoch.raw() == 1
        ));
    }
}

#[tokio::test]
async fn create_failure_after_oneshot_ticket_advances_generation_without_replay_storm() {
    // FMECA regression test (r21 live ACK finding):
    // When `create_unattached` fails AFTER the one-shot broker ledger already
    // recorded `scope_0` (e.g., readiness timeout or transient Chaos network
    // fault), the probe MUST retire `Active(0) -> Active(1)` so the next tick
    // uses `scope_0-r1` (`duplicate_creates == 0`) instead of replaying
    // `scope_0` with fresh attempt bytes forever.
    let base = tempfile::tempdir().unwrap();
    let mut negotiator = probe_negotiator(
        base.path(),
        "probe-failed-create-advance",
        Arc::new(ReadyHandshake),
    )
    .await;
    let one_shot = OneShotCreateProvider::wrap(negotiator.probe.provider.clone());
    one_shot.inject_post_commit_create_failures(1);
    negotiator.probe.provider =
        awaken_session_environment_contract::SandboxProviderRoles::new(one_shot.clone());

    let argv = probe_argv();
    let base_scope =
        SessionAcpCapabilityNegotiator::probe_scope("probe-failed-create-advance", &argv, None);

    // Round 0 fails after committing generation 0's ticket -> must advance to generation 1.
    let err = AcpCapabilityNegotiator::negotiate(&negotiator, &argv, probe_cwd(), None)
        .await
        .expect_err("first create fails post-ticket");
    assert!(err.contains("post-create failure"), "{err}");
    assert_eq!(
        negotiator.probe.stranded.current_generation(&base_scope),
        1,
        "failed create must retire generation 0 so next attempt uses -r1"
    );

    // Round 1 uses generation 1 (-r1) with ZERO duplicate one-shot creates and succeeds!
    AcpCapabilityNegotiator::negotiate(&negotiator, &argv, probe_cwd(), None)
        .await
        .expect("second attempt on -r1 must succeed cleanly");
    assert_eq!(one_shot.create_count(), 2);
    assert_eq!(one_shot.duplicate_creates(), 0);
}

#[tokio::test]
async fn probe_interleaved_create_and_dispose_faults_never_collide_on_oneshot_broker_scope() {
    // T1 cross-component state-machine fault amplifier:
    // Interleaves post-commit Create failures (where the broker ledger already
    // recorded generation g's request_scope with immutable attempt bytes) and
    // successful Creates across the entire bounded generation budget, verifying
    // ZERO duplicate scope collisions and clean exhaustion at MAX_PROBE_RETRY_GENERATIONS.
    let base = tempfile::tempdir().unwrap();
    let mut negotiator = probe_negotiator(
        base.path(),
        "probe-t1-interleaved",
        Arc::new(ReadyHandshake),
    )
    .await;
    let one_shot = OneShotCreateProvider::wrap(negotiator.probe.provider.clone());
    negotiator.probe.provider =
        awaken_session_environment_contract::SandboxProviderRoles::new(one_shot.clone());

    let argv = probe_argv();
    let base_scope =
        SessionAcpCapabilityNegotiator::probe_scope("probe-t1-interleaved", &argv, None);
    let max_creates = usize::try_from(MAX_PROBE_RETRY_GENERATIONS).unwrap() + 1;

    for step in 0..(max_creates + 4) {
        if step % 2 == 0 && step < max_creates {
            one_shot.inject_post_commit_create_failures(1);
        }
        let outcome =
            AcpCapabilityNegotiator::negotiate(&negotiator, &argv, probe_cwd(), None).await;
        assert_eq!(
            one_shot.duplicate_creates(),
            0,
            "T1 step={step}: broker one-shot scope collision is forbidden"
        );
        if step >= max_creates {
            let err =
                outcome.expect_err("T1 exhausted budget must fail closed without broker call");
            assert!(
                err.contains("exceeded maximum bounded retry generations"),
                "T1 step={step}: {err}"
            );
        }
    }
    assert_eq!(one_shot.create_count(), max_creates);
    assert!(matches!(
        negotiator
            .probe
            .stranded
            .current_generation_state(&base_scope),
        ProbeGenerationState::Cooldown { next_epoch, .. } if next_epoch.raw() == 1
    ));
}

struct ManualProbeSource(std::sync::atomic::AtomicU64);

impl ManualProbeSource {
    fn new(elapsed_ms: u64) -> Arc<Self> {
        Arc::new(Self(std::sync::atomic::AtomicU64::new(elapsed_ms)))
    }

    fn set_ms(&self, elapsed_ms: u64) {
        self.0
            .store(elapsed_ms, std::sync::atomic::Ordering::SeqCst);
    }
}

impl ProbeMonotonicSource for ManualProbeSource {
    fn elapsed_ms(&self) -> u64 {
        self.0.load(std::sync::atomic::Ordering::SeqCst)
    }
}

#[test]
fn all_bounded_epoch_and_generation_slots_map_injectively_to_dns_safe_scopes() {
    // Exhaustive uniqueness + DNS-1123 proof across every reachable
    // (epoch, generation) pair: (0..=64) x (0..=8) = 585 distinct scopes.
    let argv = probe_argv();
    let base_scope =
        SessionAcpCapabilityNegotiator::probe_scope("worker-k8s-incarnation", &argv, None);
    let mut seen = std::collections::BTreeSet::new();
    for epoch in 0..=MAX_PROBE_RECOVERY_EPOCHS {
        for generation in 0..=MAX_PROBE_RETRY_GENERATIONS {
            let scope = SessionAcpCapabilityNegotiator::probe_scope_for_slot(
                &base_scope,
                epoch,
                generation,
            );
            if epoch == 0 && generation == 0 {
                assert_eq!(scope, base_scope);
            } else if epoch == 0 {
                assert_eq!(scope, format!("{base_scope}-r{generation}"));
            } else {
                assert_eq!(scope, format!("{base_scope}-e{epoch}-r{generation}"));
            }
            assert!(
                scope.len() < 63,
                "scope exceeds K8s DNS-1123 63-char label bound: {scope} ({})",
                scope.len()
            );
            assert!(
                scope
                    .chars()
                    .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-'),
                "scope must stay DNS-safe: {scope}"
            );
            assert!(
                seen.insert(scope.clone()),
                "collision detected for epoch={epoch} generation={generation}: {scope}"
            );
        }
    }
    let expected = (usize::try_from(MAX_PROBE_RECOVERY_EPOCHS).unwrap() + 1)
        * (usize::try_from(MAX_PROBE_RETRY_GENERATIONS).unwrap() + 1);
    assert_eq!(seen.len(), expected);
}

#[tokio::test]
async fn cooldown_self_healing_bva_recovers_after_cooldown_and_caps_lifetime_epochs() {
    // BVA + safety/liveness decision table over bounded cooldown recovery:
    // - Failures 0..=8 in epoch 0 -> enters Cooldown { next_epoch: 1, ready_at: T0 + cooldown }.
    // - At T0 + cooldown - 1ms -> still fails closed with ZERO Creates.
    // - At T0 + cooldown with a stranded prior scope -> stays blocked with ZERO Creates.
    // - Once strand clears at T0 + cooldown -> opens epoch=1, gen=0 (`{base}-e1-r0`),
    //   distinct from all epoch-0 scopes (zero one-shot collisions), and succeeds!
    // - Exhausting final epoch MAX_PROBE_RECOVERY_EPOCHS enters permanent Exhausted;
    //   even advancing monotonic clock by 100 * cooldown performs ZERO Creates.
    struct FlakyUntilRecovery {
        failures_remaining: std::sync::atomic::AtomicUsize,
    }

    #[async_trait]
    impl AcpCapabilityHandshake for FlakyUntilRecovery {
        async fn negotiate(
            &self,
            channel: &mut dyn awaken_agent_channel::AgentChannel,
            config: &AcpCapabilityProbeConfig,
        ) -> Result<NegotiatedAcpCapabilities, String> {
            let fail = self
                .failures_remaining
                .fetch_update(
                    std::sync::atomic::Ordering::SeqCst,
                    std::sync::atomic::Ordering::SeqCst,
                    |n| n.checked_sub(1),
                )
                .is_ok();
            if fail {
                Err("transient cluster outage".into())
            } else {
                ReadyHandshake.negotiate(channel, config).await
            }
        }
    }

    let base = tempfile::tempdir().unwrap();
    let slots_per_cycle = usize::try_from(MAX_PROBE_RETRY_GENERATIONS).unwrap() + 1;
    let clock = ManualProbeSource::new(10_000);
    let cooldown = PROBE_EXHAUSTION_COOLDOWN;
    let cooldown_ms = u64::try_from(cooldown.as_millis()).unwrap();

    let mut negotiator = probe_negotiator(
        base.path(),
        "probe-cooldown-bva",
        Arc::new(FlakyUntilRecovery {
            failures_remaining: std::sync::atomic::AtomicUsize::new(slots_per_cycle),
        }),
    )
    .await;
    negotiator.probe.stranded = Arc::new(StrandedProbeEnvironments::with_source_and_cooldown(
        clock.clone(),
        cooldown,
    ));
    let one_shot = OneShotCreateProvider::wrap(negotiator.probe.provider.clone());
    negotiator.probe.provider =
        awaken_session_environment_contract::SandboxProviderRoles::new(one_shot.clone());

    let argv = probe_argv();
    let base_scope = SessionAcpCapabilityNegotiator::probe_scope("probe-cooldown-bva", &argv, None);

    // Exhaust epoch 0 (generations 0..=8).
    for attempt in 0..slots_per_cycle {
        let err = AcpCapabilityNegotiator::negotiate(&negotiator, &argv, probe_cwd(), None)
            .await
            .unwrap_err();
        assert!(
            err.contains("transient cluster outage"),
            "attempt {attempt}: {err}"
        );
    }
    assert_eq!(one_shot.create_count(), slots_per_cycle);
    assert_eq!(one_shot.duplicate_creates(), 0);
    assert_eq!(
        negotiator
            .probe
            .stranded
            .current_generation_state(&base_scope),
        ProbeGenerationState::Cooldown {
            next_epoch: RecoveryCycle(1),
            ready_at_ms: 10_000 + cooldown_ms,
        }
    );

    // BVA: cooldown - 1ms must still fail closed with ZERO Creates.
    clock.set_ms(10_000 + cooldown_ms - 1);
    let err_before = AcpCapabilityNegotiator::negotiate(&negotiator, &argv, probe_cwd(), None)
        .await
        .unwrap_err();
    assert!(
        err_before.contains(ACP_PROBE_RETRY_EXHAUSTED_MARKER) && err_before.contains("in cooldown"),
        "cooldown - 1ms must fail closed quietly: {err_before}"
    );
    assert_eq!(one_shot.create_count(), slots_per_cycle);
    assert_eq!(one_shot.duplicate_creates(), 0);

    // BVA: exact cooldown boundary with an unsettled strand on a prior scope must remain blocked.
    let prior_max_scope = SessionAcpCapabilityNegotiator::probe_scope_for_slot(
        &base_scope,
        0,
        MAX_PROBE_RETRY_GENERATIONS,
    );
    negotiator.probe.stranded.record(prior_max_scope.clone());
    clock.set_ms(10_000 + cooldown_ms);
    let err_stranded = AcpCapabilityNegotiator::negotiate(&negotiator, &argv, probe_cwd(), None)
        .await
        .unwrap_err();
    assert!(
        err_stranded.contains("blocked by stranded environment"),
        "stranded prior scope must block opening epoch 1: {err_stranded}"
    );
    assert_eq!(one_shot.create_count(), slots_per_cycle);

    // Settle strand -> epoch 1, gen 0 opens with `{base}-e1-r0` and self-heals!
    negotiator.probe.stranded.settle(&prior_max_scope);
    AcpCapabilityNegotiator::negotiate(&negotiator, &argv, probe_cwd(), None)
        .await
        .expect("probe must self-heal in epoch 1 once cooldown elapsed and strand cleared");
    assert_eq!(one_shot.create_count(), slots_per_cycle + 1);
    assert_eq!(one_shot.duplicate_creates(), 0);
    let created = one_shot.created_scopes();
    assert_eq!(
        created.last().map(String::as_str),
        Some(format!("{base_scope}-e1-r0").as_str()),
        "epoch 1 gen 0 must use distinct DNS-safe -e1-r0 scope"
    );

    // Verify lifetime epoch cap: drive state machine to final epoch and exhaust it.
    let capped = StrandedProbeEnvironments::with_source_and_cooldown(clock.clone(), cooldown);
    let cap_scope = "acp-capability-probe-0123456789abcdef0123456789abcdef";
    let mut now_ms = 0_u64;
    let mut total_tickets = 0_usize;
    let mut all_scopes = std::collections::BTreeSet::new();
    for epoch in 0..=MAX_PROBE_RECOVERY_EPOCHS {
        for generation in 0..=MAX_PROBE_RETRY_GENERATIONS {
            clock.set_ms(now_ms);
            let ticket = capped
                .checkout(cap_scope)
                .unwrap_or_else(|e| panic!("epoch={epoch} gen={generation} checkout failed: {e}"));
            assert!(all_scopes.insert(ticket.scope().to_owned()));
            total_tickets += 1;
            capped.retire_failed_create(ticket);
        }
        if epoch < MAX_PROBE_RECOVERY_EPOCHS {
            assert!(matches!(
                capped.current_generation_state(cap_scope),
                ProbeGenerationState::Cooldown { .. }
            ));
            now_ms = now_ms.saturating_add(cooldown_ms);
        }
    }
    let expected_lifetime_cap =
        (usize::try_from(MAX_PROBE_RECOVERY_EPOCHS).unwrap() + 1) * slots_per_cycle;
    assert_eq!(total_tickets, expected_lifetime_cap);
    assert_eq!(all_scopes.len(), expected_lifetime_cap);
    assert_eq!(
        capped.current_generation_state(cap_scope),
        ProbeGenerationState::Exhausted
    );
    // Even after 100x cooldown, permanent Exhausted never mints another ticket.
    clock.set_ms(now_ms.saturating_add(cooldown_ms.saturating_mul(100)));
    let err_cap = capped
        .checkout(cap_scope)
        .err()
        .expect("permanently exhausted");
    assert!(
        err_cap.to_string().contains("recovery epochs"),
        "permanent cap error should report recovery epochs: {err_cap}"
    );
}

#[cfg(unix)]
#[tokio::test]
async fn premature_eof_enriches_probe_error_with_child_exit_status() {
    // Regression for live ACK `acp:agy` premature EOF: when a sandboxed probe
    // process exits immediately (code 127 missing binary or code 1 auth error)
    // causing `agent stream ended before turn end`, SessionAcpCapabilityNegotiator
    // must capture and surface the true exit code before sending SIGKILL.
    for (exit_code, expected_hint) in [
        (
            127,
            "exited with code 127; executable not found in sandbox image",
        ),
        (1, "exited with code 1 before completing ACP handshake"),
    ] {
        let base = tempfile::tempdir().unwrap();
        let negotiator = probe_negotiator(
            base.path(),
            &format!("probe-eof-{exit_code}"),
            Arc::new(AlwaysFailHandshake),
        )
        .await;
        let argv = vec!["/bin/sh".into(), "-c".into(), format!("exit {exit_code}")];
        let err = AcpCapabilityNegotiator::negotiate(&negotiator, &argv, probe_cwd(), None)
            .await
            .unwrap_err();
        assert!(
            err.contains("agent stream ended before turn end"),
            "exit={exit_code}: original handshake error must be preserved: {err}"
        );
        assert!(
            err.contains(expected_hint),
            "exit={exit_code}: diagnostic hint `{expected_hint}` missing from: {err}"
        );
    }
}

#[tokio::test]
async fn probe_retry_generations_emit_distinct_scoped_errors_until_exhausted() {
    // Generation-advance observability contract: each disposed failure advances
    // the retry generation (`r0` -> `r1` -> ...) and embeds its exact realized
    // probe scope in the returned error so `ProbeFailureLogGate` emits every
    // generation transition once, while repeated `Exhausted` ticks remain
    // byte-identical so steady-state noise stays deduplicated.
    let base = tempfile::tempdir().unwrap();
    let mut negotiator = probe_negotiator(
        base.path(),
        "probe-scope-errors",
        Arc::new(StalledHandshake),
    )
    .await;
    negotiator.probe.timeout = Duration::from_millis(20);
    let argv = probe_argv();
    let max_creates = usize::try_from(MAX_PROBE_RETRY_GENERATIONS).unwrap() + 1;

    let mut generation_errors = Vec::new();
    for _ in 0..max_creates {
        let err = AcpCapabilityNegotiator::negotiate(&negotiator, &argv, probe_cwd(), None)
            .await
            .expect_err("stalled probe must fail");
        assert!(err.contains("probe timed out"), "{err}");
        generation_errors.push(err);
    }
    let unique: std::collections::BTreeSet<&str> =
        generation_errors.iter().map(String::as_str).collect();
    assert_eq!(
        unique.len(),
        max_creates,
        "each retry generation must carry its own distinct realized scope: {generation_errors:?}"
    );
    assert!(
        generation_errors[1].contains("-r1)"),
        "second generation must name -r1 scope: {}",
        generation_errors[1]
    );

    let exhausted_1 = AcpCapabilityNegotiator::negotiate(&negotiator, &argv, probe_cwd(), None)
        .await
        .expect_err("exhausted probe 1");
    let exhausted_2 = AcpCapabilityNegotiator::negotiate(&negotiator, &argv, probe_cwd(), None)
        .await
        .expect_err("exhausted probe 2");
    assert!(exhausted_1.contains("exceeded maximum bounded retry generations"));
    assert_eq!(
        exhausted_1, exhausted_2,
        "steady-state exhausted errors stay identical for ProbeFailureLogGate deduplication"
    );
}
