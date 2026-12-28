// @formal surface obligation=worker.acp_capability_is_detected_only_after_a_verified_handshake
// @formal reason: Worker-side ACP capability probe implementation.
//! Worker-owned observation of configured image/Pod ACP adapters.

use std::path::PathBuf;
use std::sync::Arc;

use async_trait::async_trait;
#[cfg(test)]
use awaken_acp_contract::AcpCapabilityObservationState;
use awaken_acp_contract::{
    AcpCapabilityNegotiator, AcpCapabilityObservation, AcpCapabilityObservationSource,
};

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ConfiguredAcpCapabilityTarget {
    pub cli_id: String,
    pub adapter_version: String,
    pub argv: Vec<String>,
    pub auth_method_id: Option<String>,
}

impl ConfiguredAcpCapabilityTarget {
    pub(crate) fn new(
        cli_id: impl Into<String>,
        adapter_version: impl Into<String>,
        argv: Vec<String>,
        auth_method_id: Option<String>,
    ) -> Result<Self, String> {
        let target = Self {
            cli_id: cli_id.into(),
            adapter_version: adapter_version.into(),
            argv,
            auth_method_id,
        };
        if target.cli_id.trim().is_empty()
            || target.adapter_version.trim().is_empty()
            || target
                .argv
                .first()
                .is_none_or(|program| program.trim().is_empty())
        {
            return Err(
                "configured ACP capability target requires cli, image identity, and argv".into(),
            );
        }
        Ok(target)
    }
}

struct CachedAcpCapabilityTarget {
    target: ConfiguredAcpCapabilityTarget,
    verified: tokio::sync::OnceCell<AcpCapabilityObservation>,
}

pub(crate) struct ConfiguredAcpCapabilityObservationSource {
    // Each target is rebuilt with the Worker/image incarnation, so a verified
    // target is immutable for that bounded lifetime and is never re-probed if
    // a sibling target fails.
    targets: Vec<Arc<CachedAcpCapabilityTarget>>,
    negotiator: Arc<dyn AcpCapabilityNegotiator>,
    cwd: PathBuf,
    /// The Worker's wall clock; each observation is stamped with it.
    clock: Arc<dyn awaken_time::WallClock>,
}

/// Maximum simultaneous ACP capability probe sandboxes spawned per Worker so a
/// Worker startup or retry wave cannot saturate cluster Pod/CPU capacity while
/// still allowing independent probe targets to overlap.
const MAX_CONCURRENT_ACP_PROBES: usize = 2;

impl ConfiguredAcpCapabilityObservationSource {
    pub(crate) fn new(
        mut targets: Vec<ConfiguredAcpCapabilityTarget>,
        negotiator: Arc<dyn AcpCapabilityNegotiator>,
        cwd: PathBuf,
        clock: Arc<dyn awaken_time::WallClock>,
    ) -> Self {
        targets.sort_by(|left, right| left.cli_id.cmp(&right.cli_id));
        let targets = targets
            .into_iter()
            .map(|target| {
                Arc::new(CachedAcpCapabilityTarget {
                    target,
                    verified: tokio::sync::OnceCell::new(),
                })
            })
            .collect();
        Self {
            targets,
            negotiator,
            cwd,
            clock,
        }
    }

    async fn probe_observations(&self) -> Result<Vec<AcpCapabilityObservation>, String> {
        if let Some(cached) = self
            .targets
            .iter()
            .map(|entry| entry.verified.get().cloned())
            .collect::<Option<Vec<_>>>()
        {
            return Ok(cached);
        }
        let mut probes = tokio::task::JoinSet::new();
        let permits = Arc::new(tokio::sync::Semaphore::new(MAX_CONCURRENT_ACP_PROBES));
        for (index, entry) in self.targets.iter().cloned().enumerate() {
            let negotiator = self.negotiator.clone();
            let cwd = self.cwd.clone();
            let clock = self.clock.clone();
            let permits = Arc::clone(&permits);
            probes.spawn(async move {
                let _permit = permits
                    .acquire_owned()
                    .await
                    .map_err(|_| "ACP capability probe concurrency limiter closed".to_string())?;
                let observation = entry
                    .verified
                    .get_or_try_init(|| async {
                        let target = &entry.target;
                        let observed_at_ms = awaken_time::WallClockExt::now_ms(clock.as_ref());
                        match negotiator
                            .negotiate(&target.argv, &cwd, target.auth_method_id.as_deref())
                            .await
                        {
                            Ok(negotiated) => {
                                let fingerprint = awaken_acp_contract::capability_fingerprint(
                                    &target.cli_id,
                                    &target.adapter_version,
                                    &negotiated,
                                );
                                AcpCapabilityObservation::verified(
                                    format!("acp:{}", target.cli_id),
                                    target.adapter_version.clone(),
                                    observed_at_ms,
                                    fingerprint,
                                    negotiated,
                                )
                                .map_err(|error| error.to_string())
                            }
                            Err(error) => Err(format!(
                                "acp:{} capability probe failed: {error}",
                                target.cli_id
                            )),
                        }
                    })
                    .await?
                    .clone();
                Ok::<_, String>((index, observation))
            });
        }
        let mut observations = Vec::with_capacity(self.targets.len());
        let mut failure = None;
        while let Some(result) = probes.join_next().await {
            // Returning here drops JoinSet and aborts peer create/dispose
            // futures. Drain the existing batch before returning its first
            // error; partial batches are never published, while already
            // verified targets stay cached in their per-target OnceCell.
            match result
                .map_err(|error| error.to_string())
                .and_then(|result| result)
            {
                Ok(observation) => observations.push(observation),
                Err(error) => {
                    failure.get_or_insert(error);
                }
            }
        }
        if let Some(error) = failure {
            return Err(error);
        }
        observations.sort_by_key(|(index, _)| *index);
        Ok(observations
            .into_iter()
            .map(|(_, observation)| observation)
            .collect())
    }
}

#[async_trait]
impl AcpCapabilityObservationSource for ConfiguredAcpCapabilityObservationSource {
    async fn capability_observations(&self) -> Result<Vec<AcpCapabilityObservation>, String> {
        self.probe_observations().await
    }
}

#[cfg(test)]
mod tests {
    use std::path::Path;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use awaken_acp_contract::NegotiatedAcpCapabilities;

    use super::*;

    fn negotiated_capabilities() -> NegotiatedAcpCapabilities {
        NegotiatedAcpCapabilities {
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
        }
    }

    fn configured_target(id: &str, argv: &str) -> ConfiguredAcpCapabilityTarget {
        ConfiguredAcpCapabilityTarget::new(id, "container-image:immutable", vec![argv.into()], None)
            .unwrap()
    }

    struct Probe;

    #[async_trait]
    impl AcpCapabilityNegotiator for Probe {
        async fn negotiate_command(
            &self,
            argv: &awaken_acp_contract::AcpCommand,
            _cwd: &Path,
            _auth_method_id: Option<&str>,
        ) -> Result<NegotiatedAcpCapabilities, String> {
            let argv = &argv.argv;
            (argv[0] == "verified")
                .then(negotiated_capabilities)
                .ok_or_else(|| "probe failed".to_string())
        }
    }

    #[tokio::test]
    async fn configured_capability_decision_table() {
        // Causes: C1 identity/image/argv are complete; C2 live negotiation
        // succeeds. Effects: E1 incomplete targets fail before observation; E2
        // success emits coherent Verified evidence; E3 a failed causal batch
        // returns an error so the liveness cache retains prior verified evidence.
        //
        // | Rule | C1 | C2 | Effect |
        // | T1 | no  | -   | E1 |
        // | T2 | yes | yes | E2 |
        // | T3 | yes | no  | E3 |
        assert!(
            ConfiguredAcpCapabilityTarget::new("", "image:v1", vec!["ok".into()], None).is_err(),
            "T1"
        );
        let verified = ConfiguredAcpCapabilityObservationSource::new(
            vec![
                ConfiguredAcpCapabilityTarget::new(
                    "a-verified",
                    "image:good",
                    vec!["verified".into()],
                    None,
                )
                .unwrap(),
            ],
            Arc::new(Probe),
            PathBuf::from("/workspace"),
            awaken_time::system_clock(),
        );
        let observations = verified.capability_observations().await.unwrap();
        assert_eq!(
            observations[0].state(),
            AcpCapabilityObservationState::Verified,
            "T2"
        );
        assert!(observations[0].fingerprint().is_some(), "T2");
        let failed = ConfiguredAcpCapabilityObservationSource::new(
            vec![
                ConfiguredAcpCapabilityTarget::new(
                    "z-failed",
                    "image:bad",
                    vec!["failed".into()],
                    None,
                )
                .unwrap(),
            ],
            Arc::new(Probe),
            PathBuf::from("/workspace"),
            awaken_time::system_clock(),
        );
        assert!(
            failed
                .capability_observations()
                .await
                .unwrap_err()
                .contains("acp:z-failed capability probe failed"),
            "T3"
        );
    }

    struct ConcurrentProbe {
        barrier: Arc<tokio::sync::Barrier>,
    }

    struct FailingPeerProbe {
        started: tokio::sync::Barrier,
        release: tokio::sync::Notify,
        disposed: AtomicUsize,
    }

    #[async_trait]
    impl AcpCapabilityNegotiator for FailingPeerProbe {
        async fn negotiate_command(
            &self,
            argv: &awaken_acp_contract::AcpCommand,
            _cwd: &Path,
            _auth_method_id: Option<&str>,
        ) -> Result<NegotiatedAcpCapabilities, String> {
            let argv = &argv.argv;
            self.started.wait().await;
            if argv[0] == "fail" {
                return Err("injected peer failure".into());
            }
            self.release.notified().await;
            self.disposed.fetch_add(1, Ordering::SeqCst);
            Ok(negotiated_capabilities())
        }
    }

    #[tokio::test]
    async fn failed_batch_waits_for_other_probe_cleanup_before_returning() {
        // C1 two probes started; C2 one fails; C3 the other's disposal has
        // not returned. R1 C1+C2+C3 -> no batch result and no cache grant;
        // R2 disposal returns -> the original error, with every peer settled.
        // A barrier establishes C1; the disposal witness, not a delay, owns E2.
        let probe = Arc::new(FailingPeerProbe {
            started: tokio::sync::Barrier::new(2),
            release: tokio::sync::Notify::new(),
            disposed: AtomicUsize::new(0),
        });
        let source = ConfiguredAcpCapabilityObservationSource::new(
            vec![
                configured_target("failure", "fail"),
                configured_target("peer", "wait"),
            ],
            probe.clone(),
            PathBuf::from("/workspace"),
            awaken_time::system_clock(),
        );
        let operation = source.capability_observations();
        tokio::pin!(operation);
        assert!(
            tokio::time::timeout(std::time::Duration::from_millis(50), &mut operation)
                .await
                .is_err(),
            "R1 peer cleanup remains owned"
        );
        probe.release.notify_one();
        let error = tokio::time::timeout(std::time::Duration::from_secs(1), operation)
            .await
            .unwrap()
            .unwrap_err();
        assert!(error.contains("injected peer failure"), "R2 original error");
        assert_eq!(
            probe.disposed.load(Ordering::SeqCst),
            1,
            "R2 disposal completed"
        );
    }

    #[async_trait]
    impl AcpCapabilityNegotiator for ConcurrentProbe {
        async fn negotiate_command(
            &self,
            _argv: &awaken_acp_contract::AcpCommand,
            _cwd: &Path,
            _auth_method_id: Option<&str>,
        ) -> Result<NegotiatedAcpCapabilities, String> {
            self.barrier.wait().await;
            Ok(negotiated_capabilities())
        }
    }

    /// Cause/effect rule: two independent configured targets reaching a barrier
    /// complete only when observations run concurrently; sequential probing
    /// times out. The resulting observations remain deterministically sorted.
    #[tokio::test]
    async fn configured_targets_probe_concurrently_and_sort_results() {
        let source = ConfiguredAcpCapabilityObservationSource::new(
            ["second", "first"]
                .into_iter()
                .map(|id| configured_target(id, "probe"))
                .collect(),
            Arc::new(ConcurrentProbe {
                barrier: Arc::new(tokio::sync::Barrier::new(2)),
            }),
            PathBuf::from("/workspace"),
            awaken_time::system_clock(),
        );
        let observations = tokio::time::timeout(
            std::time::Duration::from_secs(1),
            source.capability_observations(),
        )
        .await
        .expect("probes must overlap")
        .unwrap();
        assert_eq!(observations[0].backend_ref(), "acp:first");
        assert_eq!(observations[1].backend_ref(), "acp:second");
    }

    #[derive(Default)]
    struct CountingLifecycleProbe {
        creates: AtomicUsize,
        disposes: AtomicUsize,
        failures_left: AtomicUsize,
    }

    #[async_trait]
    impl AcpCapabilityNegotiator for CountingLifecycleProbe {
        async fn negotiate_command(
            &self,
            _argv: &awaken_acp_contract::AcpCommand,
            _cwd: &Path,
            _auth_method_id: Option<&str>,
        ) -> Result<NegotiatedAcpCapabilities, String> {
            // One production negotiation owns one ephemeral provider create and
            // its matching dispose. Model those physical effects separately so
            // cache behavior cannot regress into hidden Sandbox churn.
            self.creates.fetch_add(1, Ordering::SeqCst);
            tokio::task::yield_now().await;
            let failed = self
                .failures_left
                .fetch_update(Ordering::SeqCst, Ordering::SeqCst, |left| {
                    left.checked_sub(1)
                })
                .is_ok();
            self.disposes.fetch_add(1, Ordering::SeqCst);
            if failed {
                Err("injected capability failure".into())
            } else {
                Ok(negotiated_capabilities())
            }
        }
    }

    /// Configured capability batch cause/effect graph:
    /// C1=the incarnation-local cache is empty; C2=the complete ordered batch
    /// succeeds; C3=refreshes overlap or repeat; C4=a physical probe batch fails;
    /// C5=the source is rebuilt for a new Worker/image incarnation.
    /// Effects: E1=C1+C2 probes every target once and caches only the complete
    /// ordered result; E2=C1+C2+C3 joins or reuses E1 with no extra provider
    /// create/dispose; E3=C1+C4 publishes and caches nothing; E4=the next call
    /// after E3 retries physical create/dispose; E5=C5 owns a fresh cache and
    /// probes once. Decision rules covered here: R1(C1,C2), R2(C1,C2,C3),
    /// R3(C5,C2). The failure rules R4-R5 are covered by the following test.
    #[tokio::test]
    async fn successful_batch_is_single_flight_reused_and_incarnation_scoped() {
        let probe = Arc::new(CountingLifecycleProbe::default());
        let source = ConfiguredAcpCapabilityObservationSource::new(
            ["second", "first"]
                .into_iter()
                .map(|id| configured_target(id, "probe"))
                .collect(),
            probe.clone(),
            PathBuf::from("/workspace"),
            awaken_time::system_clock(),
        );

        let (first, joined) = tokio::join!(
            source.capability_observations(),
            source.capability_observations(),
        );
        let first = first.unwrap();
        assert_eq!(joined.unwrap(), first, "R2");
        assert_eq!(source.capability_observations().await.unwrap(), first, "R2");
        assert_eq!(probe.creates.load(Ordering::SeqCst), 2, "R1-R2");
        assert_eq!(probe.disposes.load(Ordering::SeqCst), 2, "R1-R2");

        let rebuilt = ConfiguredAcpCapabilityObservationSource::new(
            ["second", "first"]
                .into_iter()
                .map(|id| configured_target(id, "probe"))
                .collect(),
            probe.clone(),
            PathBuf::from("/workspace"),
            awaken_time::system_clock(),
        );
        rebuilt.capability_observations().await.unwrap();
        assert_eq!(probe.creates.load(Ordering::SeqCst), 4, "R3");
        assert_eq!(probe.disposes.load(Ordering::SeqCst), 4, "R3");
    }

    /// R4(C1,C4)->E3 and R5(C1,C4,then C2)->E4: a failed batch,
    /// including any partial observations completed before its error, never
    /// initializes the success cell. The next refresh performs one new provider
    /// create/dispose; after that complete success, later refreshes reuse it.
    #[tokio::test]
    async fn failed_batch_is_not_cached_and_complete_retry_is_reused() {
        let probe = Arc::new(CountingLifecycleProbe {
            failures_left: AtomicUsize::new(1),
            ..Default::default()
        });
        let source = ConfiguredAcpCapabilityObservationSource::new(
            vec![configured_target("retry", "probe")],
            probe.clone(),
            PathBuf::from("/workspace"),
            awaken_time::system_clock(),
        );

        assert!(source.capability_observations().await.is_err(), "R4");
        let retried = source.capability_observations().await.unwrap();
        assert_eq!(
            source.capability_observations().await.unwrap(),
            retried,
            "R5"
        );
        assert_eq!(probe.creates.load(Ordering::SeqCst), 2, "R4-R5");
        assert_eq!(probe.disposes.load(Ordering::SeqCst), 2, "R4-R5");
    }

    #[tokio::test]
    async fn partial_batch_failure_retains_verified_peers_and_retries_only_failed_target() {
        struct SelectiveFlakyProbe {
            good_creates: AtomicUsize,
            flaky_creates: AtomicUsize,
            flaky_failures_left: AtomicUsize,
        }

        #[async_trait]
        impl AcpCapabilityNegotiator for SelectiveFlakyProbe {
            async fn negotiate_command(
                &self,
                argv: &awaken_acp_contract::AcpCommand,
                _cwd: &Path,
                _auth_method_id: Option<&str>,
            ) -> Result<NegotiatedAcpCapabilities, String> {
                match argv.argv[0].as_str() {
                    "good" => {
                        self.good_creates.fetch_add(1, Ordering::SeqCst);
                        Ok(negotiated_capabilities())
                    }
                    "flaky" => {
                        self.flaky_creates.fetch_add(1, Ordering::SeqCst);
                        let failed = self
                            .flaky_failures_left
                            .fetch_update(Ordering::SeqCst, Ordering::SeqCst, |left| {
                                left.checked_sub(1)
                            })
                            .is_ok();
                        if failed {
                            Err("transient codex dispose failure".into())
                        } else {
                            Ok(negotiated_capabilities())
                        }
                    }
                    other => panic!("unexpected target {other}"),
                }
            }
        }

        let probe = Arc::new(SelectiveFlakyProbe {
            good_creates: AtomicUsize::new(0),
            flaky_creates: AtomicUsize::new(0),
            flaky_failures_left: AtomicUsize::new(1),
        });
        let source = ConfiguredAcpCapabilityObservationSource::new(
            vec![
                configured_target("good", "good"),
                configured_target("flaky", "flaky"),
            ],
            probe.clone(),
            PathBuf::from("/workspace"),
            awaken_time::system_clock(),
        );

        let err = source.capability_observations().await.unwrap_err();
        assert!(err.contains("acp:flaky capability probe failed"), "{err}");
        assert_eq!(probe.good_creates.load(Ordering::SeqCst), 1);
        assert_eq!(probe.flaky_creates.load(Ordering::SeqCst), 1);

        let observations = source.capability_observations().await.unwrap();
        assert_eq!(observations.len(), 2);
        assert_eq!(observations[0].backend_ref(), "acp:flaky");
        assert_eq!(observations[1].backend_ref(), "acp:good");
        assert_eq!(
            probe.good_creates.load(Ordering::SeqCst),
            1,
            "already verified peer must not recreate its probe environment"
        );
        assert_eq!(probe.flaky_creates.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn bounded_probe_concurrency_caps_simultaneous_sandboxes_at_two() {
        // Cause-effect regression: launching 6 configured ACP probe targets
        // must never spawn more than MAX_CONCURRENT_ACP_PROBES (2) sandboxes
        // concurrently, while still overlapping 2 probes and returning all 6
        // observations sorted by cli_id.
        struct ConcurrencyRecordingProbe {
            in_flight: AtomicUsize,
            max_in_flight: AtomicUsize,
        }

        #[async_trait]
        impl AcpCapabilityNegotiator for ConcurrencyRecordingProbe {
            async fn negotiate_command(
                &self,
                _argv: &awaken_acp_contract::AcpCommand,
                _cwd: &Path,
                _auth_method_id: Option<&str>,
            ) -> Result<NegotiatedAcpCapabilities, String> {
                let now = self.in_flight.fetch_add(1, Ordering::SeqCst) + 1;
                self.max_in_flight.fetch_max(now, Ordering::SeqCst);
                for _ in 0..4 {
                    tokio::task::yield_now().await;
                }
                self.in_flight.fetch_sub(1, Ordering::SeqCst);
                Ok(negotiated_capabilities())
            }
        }

        let probe = Arc::new(ConcurrencyRecordingProbe {
            in_flight: AtomicUsize::new(0),
            max_in_flight: AtomicUsize::new(0),
        });
        let targets = ["f", "e", "d", "c", "b", "a"]
            .into_iter()
            .map(|id| configured_target(id, id))
            .collect();
        let source = ConfiguredAcpCapabilityObservationSource::new(
            targets,
            probe.clone(),
            PathBuf::from("/workspace"),
            awaken_time::system_clock(),
        );

        let observations = source.capability_observations().await.unwrap();
        assert_eq!(observations.len(), 6);
        assert!(
            probe.max_in_flight.load(Ordering::SeqCst) <= MAX_CONCURRENT_ACP_PROBES,
            "concurrent ACP probes must stay bounded at <= {MAX_CONCURRENT_ACP_PROBES}"
        );
        assert_eq!(
            probe.max_in_flight.load(Ordering::SeqCst),
            MAX_CONCURRENT_ACP_PROBES,
            "independent probes still overlap up to the concurrency bound"
        );
    }
}
