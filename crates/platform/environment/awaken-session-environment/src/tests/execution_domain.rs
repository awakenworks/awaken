use super::*;

#[tokio::test]
async fn realized_and_deferred_hand_share_the_same_pre_entry_process_domain() {
    use awaken_tool_contract::tool_batch::ToolExecutionDomain;
    // C1 provider has exact retained binding / no evidence / read failure;
    // C2 first or repeated metadata read through environment/direct Hand.
    // R1 exact => same controlled coordinate at both entrances; R2 absent =>
    // opaque, never Worker; R3 failure => unavailable before tool dispatch.
    // Every row must perform zero Hand launches/channel opens: metadata is not
    // execution, and reacquisition must not silently widen the durable domain.
    let provider = Arc::new(FakeContainerProvider::default());
    let environment = SandboxEnvironmentProvider::container(
        provider.clone(),
        Vec::new(),
        ScriptedHandFactory::new([ScriptedHandOutcome::Success]),
        "/usr/local/bin/awaken-sandbox",
    )
    .into_provider_roles()
    .realizer()
    .create_unattached(&spec())
    .await
    .unwrap();
    let executor = environment.agent_tools().tool_executor();
    let call = ToolCall {
        call_id: "domain".into(),
        tool_id: "bash".into(),
        arguments: serde_json::json!({}),
    };
    for row in ["exact", "absent", "error"] {
        {
            let mut shared = provider.shared.lock();
            shared.remove("__process_binding");
            shared.remove("__process_binding_error");
            if row == "exact" {
                shared.insert("__process_binding".into(), b"retained-pod-uid".to_vec());
            } else if row == "error" {
                shared.insert("__process_binding_error".into(), Vec::new());
            }
        }
        for _ in 0..2 {
            let environment_domain = environment.agent_tools().tool_execution_domain().await;
            let hand_domain = executor.execution_domain(&call).await;
            if row == "error" {
                assert!(environment_domain.is_err(), "R3");
                assert!(
                    matches!(
                        hand_domain,
                        Err(awaken_tool_contract::tool::ToolError::UnavailableBeforeDispatch(_))
                    ),
                    "R3"
                );
            } else {
                let expected = if row == "exact" {
                    ToolExecutionDomain::ControlledProcess {
                        provider_ref: "kubernetes-sandbox".into(),
                        execution_ref: "retained-pod-uid".into(),
                        resource_origin: None,
                    }
                } else {
                    ToolExecutionDomain::Opaque {
                        resource_origin: None,
                    }
                };
                assert_eq!(environment_domain.unwrap(), expected, "{row}");
                assert_eq!(hand_domain.unwrap(), expected, "{row}");
            }
        }
    }
    assert_eq!(provider.hand_spawns.load(Ordering::SeqCst), 0);
    assert_eq!(provider.resident_channel_opens.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn workdir_without_scoped_execution_stays_opaque_with_zero_hand_spawns() {
    use awaken_tool_contract::tool_batch::ToolExecutionDomain;
    let tmp = tempfile::tempdir().unwrap();
    let mut provider = SandboxEnvironmentProvider::workdir(tmp.path());
    provider.install_workdir_hand(
        ScriptedHandFactory::new([ScriptedHandOutcome::Success]),
        "/usr/local/bin/awaken-sandbox".into(),
        std::time::Duration::from_secs(60),
    );
    let environment = provider
        .into_provider_roles()
        .realizer()
        .create_unattached(&spec())
        .await
        .unwrap();
    let domain = environment
        .agent_tools()
        .tool_execution_domain()
        .await
        .unwrap();
    assert_eq!(
        domain,
        ToolExecutionDomain::Opaque {
            resource_origin: None
        }
    );
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn fenced_namespace_hand_emits_local_sandbox_domain_only_when_egress_denied() {
    use awaken_tool_contract::tool_batch::ToolExecutionDomain;
    struct AlwaysLive;
    impl pc::CurrentExecutionAuthority for AlwaysLive {
        fn with_current(
            &self,
            effect: &mut dyn FnMut(std::time::Duration) -> std::io::Result<()>,
        ) -> std::io::Result<()> {
            effect(std::time::Duration::from_secs(60))
        }

        fn with_current_effect(
            &self,
            asserted: &pc::SandboxEffectFence,
            effect: &mut dyn FnMut(
                &pc::SandboxEffectFence,
                std::time::Duration,
            ) -> std::io::Result<()>,
        ) -> std::io::Result<()> {
            effect(asserted, std::time::Duration::from_secs(60))
        }
    }

    let tmp = tempfile::tempdir().unwrap();
    let ns_probe = awaken_sandbox_local::NamespaceProvider::new(tmp.path());
    if ns_probe.probe_ready().await.is_err() {
        return;
    }
    let provider = SandboxEnvironmentProvider::namespace_with_agent_stderr(
        tmp.path(),
        false,
        ScriptedHandFactory::new([ScriptedHandOutcome::Success]),
        "/usr/local/bin/awaken-sandbox",
        std::time::Duration::from_secs(60),
    )
    .into_provider_roles();

    // Isolated (NetworkPolicy::None) + fenced realization => ControlledProcess("local-sandbox").
    let mut iso_spec = spec();
    iso_spec.network = pc::NetworkPolicy::None;
    let fence = pc::SandboxEffectFence::new("op-iso", "owner", "inc-1", 1, 60_000).unwrap();
    let iso_env = provider
        .realizer()
        .create_effective_for_effect(
            &iso_spec,
            pc::SandboxEffect::Fenced {
                fence: &fence,
                authority: &AlwaysLive,
            },
            None,
            awaken_session_environment_contract::EnvironmentRealizationKind::Create,
        )
        .await
        .unwrap();
    let iso_domain = iso_env.agent_tools().tool_execution_domain().await.unwrap();
    assert!(
        matches!(
            iso_domain,
            ToolExecutionDomain::ControlledProcess { ref provider_ref, .. }
            if provider_ref == "local-sandbox"
        ),
        "expected local-sandbox controlled process, got {iso_domain:?}"
    );

    // Egress-enabled (NetworkPolicy::Unrestricted) => Opaque (fail closed).
    let mut egress_spec = spec();
    egress_spec.scope = "egress-scope".into();
    egress_spec.network = pc::NetworkPolicy::Unrestricted;
    let egress_fence =
        pc::SandboxEffectFence::new("op-egress", "owner", "inc-1", 1, 60_000).unwrap();
    let egress_env = provider
        .realizer()
        .create_effective_for_effect(
            &egress_spec,
            pc::SandboxEffect::Fenced {
                fence: &egress_fence,
                authority: &AlwaysLive,
            },
            None,
            awaken_session_environment_contract::EnvironmentRealizationKind::Create,
        )
        .await
        .unwrap();
    let egress_domain = egress_env
        .agent_tools()
        .tool_execution_domain()
        .await
        .unwrap();
    assert_eq!(
        egress_domain,
        ToolExecutionDomain::Opaque {
            resource_origin: None
        }
    );
}
