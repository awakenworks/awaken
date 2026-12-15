use super::*;
use awaken_lease_testkit::ManualClock;

#[test]
fn local_binding_batch_member_admission_is_exact_and_fail_closed() {
    // Causes: C1 the credential id is absent/present; C2 a present row has the
    // exact CredentialRef. Effects: E1 the member may enter the later atomic
    // extend; E2 the entire batch rejects before mutation. R1-R3 cover the
    // closed quotient; add_bindings evaluates every member under one lock.
    //
    // | Rule | existing | exact credential | admitted |
    // |---|---|---|---|
    // | R1 | no  | n/a | yes |
    // | R2 | yes | yes | yes |
    // | R3 | yes | no  | no  |
    assert!(local_binding_update_admitted(false, false), "R1/E1");
    assert!(local_binding_update_admitted(true, true), "R2/E1");
    assert!(!local_binding_update_admitted(true, false), "R3/E2");
}

#[test]
fn local_binding_batch_admission_composes_before_publication() {
    // Causes: C1 every member is admitted; C2 a conflict occurs at the first,
    // middle, or last position. Effects: E1 only C1 permits the complete-map
    // publication value; E2 every C2 position rejects before that value exists.
    // The production stage borrows the current map immutably and returns an
    // owned replacement, so the subsequent assignment has no prefix state.
    //
    // | Rule | members | publication permitted |
    // |---|---|---|
    // | R1 | yes, yes, yes | yes |
    // | R2 | no, yes, yes | no |
    // | R3 | yes, no, yes | no |
    // | R4 | yes, yes, no | no |
    for (rule, members, expected) in [
        ("R1/E1", [true, true, true], true),
        ("R2/E2", [false, true, true], false),
        ("R3/E2", [true, false, true], false),
        ("R4/E2", [true, true, false], false),
    ] {
        let admission = members
            .into_iter()
            .fold(LocalBindingBatchAdmission::empty(), |batch, member| {
                batch.include(member)
            });
        assert_eq!(admission.permits_publication(), expected, "{rule}");
    }
}

#[test]
fn wrapper_cache_requires_the_exact_pinned_package_manifest() {
    let directory = tempfile::tempdir().unwrap();
    let manifest = directory.path().join("package.json");
    std::fs::write(
        &manifest,
        r#"{"dependencies":{"@agentclientprotocol/claude-agent-acp":"0.69.0"}}"#,
    )
    .unwrap();
    assert!(installed_wrapper_matches(
        directory.path(),
        "@agentclientprotocol/claude-agent-acp@0.69.0"
    ));
    assert!(
        !installed_wrapper_matches(
            directory.path(),
            "@agentclientprotocol/claude-agent-acp@0.64.2"
        ),
        "a catalog downgrade or upgrade cannot reuse different bytes"
    );

    std::fs::write(&manifest, b"not-json").unwrap();
    assert!(
        !installed_wrapper_matches(
            directory.path(),
            "@agentclientprotocol/claude-agent-acp@0.69.0"
        ),
        "a corrupt manifest fails closed"
    );
    std::fs::remove_file(&manifest).unwrap();
    assert!(
        !installed_wrapper_matches(
            directory.path(),
            "@agentclientprotocol/claude-agent-acp@0.69.0"
        ),
        "a legacy unversioned cache must be reacquired once"
    );
    assert!(!installed_wrapper_matches(directory.path(), "unversioned"));
}

#[tokio::test]
async fn direct_host_acquisition_pins_the_probe_executable_for_worker_launch() {
    // Causes: C1 a direct catalog executable names a prepared absolute file;
    // C2 it is absent; C3 the catalog carries an ACP flag. Effects: E1 the
    // Worker argv starts with the canonical absolute executable and retains
    // C3, E2 missing executable refuses preparation. The existing wrapper
    // cache test owns pinned npm acquisition; neither branch adds a PATH
    // lookup after the Worker has entered its restricted sandbox.
    // | Rule | C1 | C2 | C3 | Effect |
    // | D1 | yes | no | yes | E1 |
    // | D2 | no | yes | any | E2 |
    let directory = tempfile::tempdir().unwrap();
    let current = std::env::current_exe().unwrap().canonicalize().unwrap();
    let executable: &'static str =
        Box::leak(current.to_string_lossy().into_owned().into_boxed_str());
    let mut cli = *acp_cli("gemini").unwrap();
    cli.acquisition = crate::AcpAcquisition::Direct {
        executable,
        args: &["--acp"],
    };
    let argv = NpmWrapperInstaller
        .resolved_argv(&cli, directory.path())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        argv,
        vec![executable.to_string(), "--acp".into()],
        "D1 production adapter"
    );

    let missing: &'static str = Box::leak(
        directory
            .path()
            .join("missing")
            .to_string_lossy()
            .into_owned()
            .into_boxed_str(),
    );
    cli.acquisition = crate::AcpAcquisition::Direct {
        executable: missing,
        args: &["--acp"],
    };
    let error = NpmWrapperInstaller
        .resolved_argv(&cli, directory.path())
        .await
        .unwrap_err();
    assert!(error.contains("host executable unavailable"), "D2: {error}");
}

struct AvailableDiscovery;

fn observation(
    id: &str,
    detection: AcpDetectionState,
    credential: Option<CredentialObservationState>,
    capability: Option<AcpCapabilityObservationState>,
) -> AcpHostObservation {
    AcpHostObservation {
        cli_id: id.into(),
        display_name: id.into(),
        detection,
        version: None,
        credential_state: credential,
        reason_code: None,
        capability_state: capability,
        capability_fingerprint: None,
        capability_reason_code: None,
    }
}

#[async_trait]
impl AcpDiscovery for AvailableDiscovery {
    async fn discover(&self, cli: &AcpCli) -> AcpHostObservation {
        AcpHostObservation {
            cli_id: cli.id.into(),
            display_name: cli.display_name.into(),
            detection: AcpDetectionState::Detected,
            version: Some("test".into()),
            credential_state: Some(CredentialObservationState::Available),
            reason_code: None,
            capability_state: None,
            capability_fingerprint: None,
            capability_reason_code: None,
        }
    }
}

#[tokio::test]
async fn host_credential_refresh_uses_its_injected_clock_for_each_observation() {
    // Causes: C1 one enabled WorkerLocal binding has an available Host CLI;
    // C2 the composing Worker clock reads 1,000 then 2,000 across refreshes.
    // Effects: R1 C1+C2 returns the same credential and Available state with
    // each exact observed_at_ms; no resolver-local wall clock or stale cached
    // timestamp can strengthen the later heartbeat.
    let clock = Arc::new(ManualClock::new(1_000));
    let resolver = AcpLocalCredentialResolver::from_bindings(
        Arc::new(AvailableDiscovery),
        [AcpLocalCredentialBinding {
            credential: CredentialRef {
                id: "ref-clock".into(),
                revision: 1,
            },
            cli_id: "codex".into(),
            enabled: true,
        }],
        clock.clone(),
    )
    .unwrap();
    let first = resolver.credential_observations().await.unwrap();
    let first = first.iter().next().expect("R1 first observation");
    assert_eq!(first.observed_at_ms, 1_000, "R1 first stamp");
    assert_eq!(first.state, CredentialObservationState::Available, "R1");
    clock.set(2_000);
    let later = resolver.credential_observations().await.unwrap();
    let later = later.iter().next().expect("R1 later observation");
    assert_eq!(later.observed_at_ms, 2_000, "R1 later stamp");
    assert_eq!(later.credential, first.credential, "R1 exact binding");
}

#[test]
fn worker_route_admission_follows_the_capability_decision_table() {
    // Causes: catalog selection, executable detection, current login, and
    // successful protocol negotiation. Acquisition argv is diagnostic
    // evidence until the same route decision admits its CLI. Effects:
    // R1 unselected -> no route; R2 missing -> no route;
    // R3 detected + not logged in -> route for live revalidation;
    // R4 available + negotiation failed -> no route and no launch argv;
    // R5 available + verified -> route and its launch argv.
    let selected = ["codex".to_string()].into_iter().collect();
    assert!(
        routable_cli_ids(
            &[observation(
                "claude",
                AcpDetectionState::Detected,
                None,
                None
            )],
            &selected
        )
        .is_empty(),
        "R1"
    );
    assert!(
        routable_cli_ids(
            &[observation("codex", AcpDetectionState::Missing, None, None)],
            &selected
        )
        .is_empty(),
        "R2"
    );
    assert_eq!(
        routable_cli_ids(
            &[observation(
                "codex",
                AcpDetectionState::Detected,
                Some(CredentialObservationState::LoginRequired),
                Some(AcpCapabilityObservationState::Unavailable),
            )],
            &selected,
        ),
        ["codex"],
        "R3"
    );
    assert!(
        routable_cli_ids(
            &[observation(
                "codex",
                AcpDetectionState::Detected,
                Some(CredentialObservationState::Available),
                Some(AcpCapabilityObservationState::ProbeFailed),
            )],
            &selected,
        )
        .is_empty(),
        "R4"
    );
    assert_eq!(
        routable_cli_ids(
            &[observation(
                "codex",
                AcpDetectionState::Detected,
                Some(CredentialObservationState::Available),
                Some(AcpCapabilityObservationState::Verified),
            )],
            &selected,
        ),
        ["codex"],
        "R5"
    );

    let discovery: Arc<dyn AcpDiscovery> = Arc::new(AvailableDiscovery);
    let resolver = Arc::new(
        AcpLocalCredentialResolver::from_bindings(discovery, [], awaken_time::system_clock())
            .expect("empty resolver"),
    );
    for (rule, capability, expected) in [
        (
            "R4",
            AcpCapabilityObservationState::ProbeFailed,
            BTreeMap::new(),
        ),
        (
            "R5",
            AcpCapabilityObservationState::Verified,
            BTreeMap::from([("codex".to_string(), vec!["/wrapper/codex".to_string()])]),
        ),
    ] {
        let prepared = PreparedHostAcpCapabilities {
            observations: vec![observation(
                "codex",
                AcpDetectionState::Detected,
                Some(CredentialObservationState::Available),
                Some(capability),
            )],
            launch_argv: BTreeMap::from([(
                "codex".to_string(),
                vec!["/wrapper/codex".to_string()],
            )]),
            launch_commands: BTreeMap::new(),
            effective_profiles: BTreeMap::new(),
            resolver: resolver.clone(),
            selected_cli_ids: ["codex".to_string()].into_iter().collect(),
        };
        assert_eq!(prepared.routable_launch_argv(), expected, "{rule}");
    }
}

#[tokio::test]
async fn discovery_starts_only_explicitly_selected_programs() {
    struct SelectedOnly;
    #[async_trait]
    impl AcpDiscovery for SelectedOnly {
        async fn discover(&self, cli: &AcpCli) -> AcpHostObservation {
            assert_eq!(cli.id, "codex", "disabled CLIs must not be executed");
            observation("codex", AcpDetectionState::Detected, None, None)
        }
    }
    let selected = BTreeSet::from(["codex".to_string()]);
    assert_eq!(
        discover_selected(&SelectedOnly, Some(&selected))
            .await
            .len(),
        1
    );
    assert!(
        discover_selected(&SelectedOnly, Some(&BTreeSet::new()))
            .await
            .is_empty()
    );
}

#[tokio::test]
async fn startup_retries_only_prompt_free_negotiation_and_permanent_failure_stays_unroutable() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    struct Installed;
    #[async_trait]
    impl AcpWrapperInstaller for Installed {
        async fn resolved_argv(&self, _: &AcpCli, _: &Path) -> Result<Option<Vec<String>>, String> {
            Ok(Some(vec!["/prepared/codex".into()]))
        }
    }
    struct Negotiator {
        failures: usize,
        calls: AtomicUsize,
    }
    #[async_trait]
    impl AcpCapabilityNegotiator for Negotiator {
        async fn negotiate_command(
            &self,
            _: &awaken_acp_contract::AcpCommand,
            _: &Path,
            _: Option<&str>,
        ) -> Result<awaken_acp_contract::NegotiatedAcpCapabilities, String> {
            if self.calls.fetch_add(1, Ordering::SeqCst) < self.failures {
                return Err("session/new temporarily unavailable".into());
            }
            Ok(awaken_acp_contract::NegotiatedAcpCapabilities {
                protocol_version: "1".into(),
                load_session: false,
                prompt_image: false,
                prompt_audio: false,
                prompt_embedded_context: false,
                mcp_http: false,
                mcp_sse: false,
                session_list: false,
                modes: vec![],
                config_options: vec![],
            })
        }
    }
    for (failures, ready, calls) in [(0, true, 1), (1, true, 2), (usize::MAX, false, 2)] {
        let root = tempfile::tempdir().unwrap();
        let negotiator = Arc::new(Negotiator {
            failures,
            calls: AtomicUsize::new(0),
        });
        let prepared = prepare_host_acp_capabilities_with(
            HostAcpPreparation {
                probe_cwd: root.path().join("probe"),
                wrapper_root: root.path().join("wrappers"),
                selected_cli_ids: Some(BTreeSet::from(["codex".into()])),
                clock: Arc::new(ManualClock::new(1000)),
            },
            Arc::new(AvailableDiscovery),
            Arc::new(Installed),
            negotiator.clone(),
        )
        .await
        .unwrap();
        assert_eq!(negotiator.calls.load(Ordering::SeqCst), calls);
        assert_eq!(!prepared.routable_cli_ids().is_empty(), ready);
        assert_eq!(
            prepared.observations[0].capability_state,
            Some(if ready {
                AcpCapabilityObservationState::Verified
            } else {
                AcpCapabilityObservationState::ProbeFailed
            })
        );
    }
}

#[test]
fn default_local_discovery_timeout_covers_cold_oauth_refresh_probes() {
    assert!(
        DEFAULT_LOCAL_DISCOVERY_TIMEOUT >= std::time::Duration::from_secs(20),
        "cold OAuth login probes such as `agy models` need at least 20s"
    );
}

#[tokio::test]
async fn host_capability_resolver_detects_and_records_inplace_adapter_upgrade() {
    // Decision table (host in-place CLI upgrade without Worker restart):
    //   H1: First refresh observes `agy 1.5.30` (mcp_http=true) -> 0 upgrades recorded.
    //   H2: Host upgrades in-place to `agy 1.5.31` (adds session_list=true) ->
    //       resolver refreshes without stale version cache and records 1 compatible upgrade.
    //   H3: Host changes to `agy 2.0.0` (drops mcp_http=false) ->
    //       resolver records 2nd upgrade marked `compatible_with_previous = false`.
    use std::sync::Mutex;

    struct ScriptedUpgradeDiscovery {
        version: Mutex<String>,
    }

    #[async_trait]
    impl AcpDiscovery for ScriptedUpgradeDiscovery {
        async fn discover(&self, cli: &AcpCli) -> AcpHostObservation {
            AcpHostObservation {
                cli_id: cli.id.into(),
                display_name: cli.display_name.into(),
                detection: AcpDetectionState::Detected,
                version: Some(self.version.lock().unwrap().clone()),
                credential_state: Some(CredentialObservationState::Available),
                reason_code: Some("acp_login_available".into()),
                capability_state: None,
                capability_fingerprint: None,
                capability_reason_code: None,
            }
        }
    }

    struct ScriptedUpgradeNegotiator {
        caps: Mutex<awaken_acp_contract::NegotiatedAcpCapabilities>,
    }

    #[async_trait]
    impl AcpCapabilityNegotiator for ScriptedUpgradeNegotiator {
        async fn negotiate_command(
            &self,
            _: &awaken_acp_contract::AcpCommand,
            _: &Path,
            _: Option<&str>,
        ) -> Result<awaken_acp_contract::NegotiatedAcpCapabilities, String> {
            Ok(self.caps.lock().unwrap().clone())
        }
    }

    let clock = Arc::new(ManualClock::new(1_000));
    let discovery = Arc::new(ScriptedUpgradeDiscovery {
        version: Mutex::new("1.5.30".into()),
    });
    let base_caps = awaken_acp_contract::NegotiatedAcpCapabilities {
        protocol_version: "1".into(),
        load_session: true,
        prompt_image: false,
        prompt_audio: false,
        prompt_embedded_context: false,
        mcp_http: true,
        mcp_sse: false,
        session_list: false,
        modes: vec![],
        config_options: vec![],
    };
    let negotiator = Arc::new(ScriptedUpgradeNegotiator {
        caps: Mutex::new(base_caps.clone()),
    });
    let resolver = AcpLocalCredentialResolver::from_bindings(discovery.clone(), [], clock.clone())
        .unwrap()
        .with_capability_commands(
            negotiator.clone(),
            BTreeMap::from([("agy".into(), AcpCommand::new(vec!["agy".into()]))]),
            PathBuf::from("/tmp"),
        );

    // H1: initial observation 1.5.30
    let first = resolver.capability_observations().await.unwrap();
    assert_eq!(first.len(), 1);
    assert_eq!(first[0].adapter_version(), "1.5.30");
    assert!(resolver.recent_adapter_upgrades().is_empty());

    // H2: in-place compatible upgrade to 1.5.31 (adds session_list)
    clock.set(2_000);
    *discovery.version.lock().unwrap() = "1.5.31".into();
    let mut upgraded_caps = base_caps.clone();
    upgraded_caps.session_list = true;
    *negotiator.caps.lock().unwrap() = upgraded_caps;
    let second = resolver.capability_observations().await.unwrap();
    assert_eq!(second[0].adapter_version(), "1.5.31");
    let upgrades = resolver.recent_adapter_upgrades();
    assert_eq!(upgrades.len(), 1);
    assert_eq!(upgrades[0].backend_ref, "acp:agy");
    assert_eq!(upgrades[0].previous_version, "1.5.30");
    assert_eq!(upgrades[0].current_version, "1.5.31");
    assert!(upgrades[0].compatible_with_previous);
    assert_eq!(upgrades[0].observed_at_ms, 2_000);

    // H3: incompatible regression 2.0.0 (drops mcp_http)
    clock.set(3_000);
    *discovery.version.lock().unwrap() = "2.0.0".into();
    let mut regressed_caps = base_caps;
    regressed_caps.mcp_http = false;
    *negotiator.caps.lock().unwrap() = regressed_caps;
    let third = resolver.capability_observations().await.unwrap();
    assert_eq!(third[0].adapter_version(), "2.0.0");
    let upgrades = resolver.recent_adapter_upgrades();
    assert_eq!(upgrades.len(), 2);
    assert_eq!(upgrades[1].previous_version, "1.5.31");
    assert_eq!(upgrades[1].current_version, "2.0.0");
    assert!(!upgrades[1].compatible_with_previous);
}
