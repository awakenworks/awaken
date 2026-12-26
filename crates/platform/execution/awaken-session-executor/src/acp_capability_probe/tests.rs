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
    let refusal = AcpCapabilityNegotiator::negotiate(&later, &argv, probe_cwd(), None)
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
    // environment, and verifies capabilities.
    AcpCapabilityNegotiator::negotiate(&negotiator, &argv, probe_cwd(), None)
        .await
        .expect("subsequent probe settles the already-removed strand and recovers");
    assert_eq!(negotiator.probe.stranded.current_generation(&scope), 1);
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
