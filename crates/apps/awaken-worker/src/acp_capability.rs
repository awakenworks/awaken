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

use crate::credential_liveness::{
    PROBE_FAILURE_SUMMARY_EVERY, ProbeFailureLogDecision, ProbeFailureLogGate,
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

#[derive(Debug)]
struct TargetFailureState {
    log_gate: ProbeFailureLogGate,
    exhausted: bool,
}

impl TargetFailureState {
    fn new() -> Self {
        Self {
            log_gate: ProbeFailureLogGate::new(PROBE_FAILURE_SUMMARY_EVERY),
            exhausted: false,
        }
    }
}

struct CachedAcpCapabilityTarget {
    target: ConfiguredAcpCapabilityTarget,
    verified: tokio::sync::OnceCell<AcpCapabilityObservation>,
    failure_state: awaken_sync::LeafLock<TargetFailureState>,
}

fn is_probe_exhausted_error(error: &str) -> bool {
    error.contains(awaken_session_executor::ACP_PROBE_RETRY_EXHAUSTED_MARKER)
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
                    failure_state: awaken_sync::LeafLock::new(TargetFailureState::new()),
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
        let mut observations = Vec::with_capacity(self.targets.len());
        let mut probes = tokio::task::JoinSet::new();
        let permits = Arc::new(tokio::sync::Semaphore::new(MAX_CONCURRENT_ACP_PROBES));
        for (index, entry) in self.targets.iter().cloned().enumerate() {
            if let Some(cached) = entry.verified.get().cloned() {
                observations.push((index, cached));
                continue;
            }
            let negotiator = self.negotiator.clone();
            let cwd = self.cwd.clone();
            let clock = self.clock.clone();
            let permits = Arc::clone(&permits);
            probes.spawn(async move {
                let _permit = permits
                    .acquire_owned()
                    .await
                    .map_err(|_| {
                        (
                            index,
                            entry.target.cli_id.clone(),
                            "ACP capability probe concurrency limiter closed".to_string(),
                        )
                    })?;
                let result = entry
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
                    .await;
                match result {
                    Ok(observation) => {
                        let mut failure_state = entry.failure_state.lock();
                        failure_state.log_gate.record_success();
                        failure_state.exhausted = false;
                        drop(failure_state);
                        awaken_observability::set_worker_acp_probe_exhausted(
                            &entry.target.cli_id,
                            false,
                        );
                        Ok((index, observation.clone()))
                    }
                    Err(error) => {
                        let exhausted = is_probe_exhausted_error(&error);
                        let (was_exhausted, log_decision) = {
                            let mut failure_state = entry.failure_state.lock();
                            let was_exhausted = failure_state.exhausted;
                            failure_state.exhausted = exhausted;
                            let log_decision = failure_state.log_gate.record_failure(&error);
                            (was_exhausted, log_decision)
                        };
                        // Record every real probe failure and the initial transition
                        // into bounded cooldown/exhaustion; avoid inflating the
                        // failure counter on suppressed local cooldown skips.
                        if !exhausted || !was_exhausted {
                            awaken_observability::record_worker_acp_probe_failure(
                                &entry.target.cli_id,
                            );
                        }
                        awaken_observability::set_worker_acp_probe_exhausted(
                            &entry.target.cli_id,
                            exhausted,
                        );
                        match log_decision {
                            ProbeFailureLogDecision::EmitFirst => {
                                tracing::warn!(
                                    cli = %entry.target.cli_id,
                                    exhausted,
                                    error = %error,
                                    "ACP capability probe failed for target; isolating failure from verified sibling targets"
                                );
                            }
                            ProbeFailureLogDecision::EmitRepeated { suppressed } => {
                                tracing::warn!(
                                    cli = %entry.target.cli_id,
                                    exhausted,
                                    suppressed,
                                    error = %error,
                                    "ACP capability probe failed for target (repeated); isolating failure from verified sibling targets"
                                );
                            }
                            ProbeFailureLogDecision::Suppress => {}
                        }
                        Err((index, entry.target.cli_id.clone(), error))
                    }
                }
            });
        }
        let mut failures = Vec::new();
        while let Some(result) = probes.join_next().await {
            // Returning here would drop JoinSet and abort peer create/dispose
            // futures. Always drain every in-flight probe before publishing the
            // verified subset or returning when all targets failed.
            match result {
                Ok(Ok(observation)) => observations.push(observation),
                Ok(Err(failure)) => failures.push(failure),
                Err(join_error) => {
                    failures.push((usize::MAX, "unknown".to_string(), join_error.to_string()))
                }
            }
        }
        observations.sort_by_key(|(index, _)| *index);
        failures.sort_by_key(|(index, _, _)| *index);
        // Bulkhead isolation: publish ALL verified targets even when one or
        // more sibling targets failed (never fabricate or include failed
        // targets). Only fail the batch when ZERO targets succeeded (N/N failed),
        // preserving atomic cache non-renewal when no verified evidence exists.
        if !observations.is_empty() {
            return Ok(observations
                .into_iter()
                .map(|(_, observation)| observation)
                .collect());
        }
        if let Some((_, _, first_error)) = failures.into_iter().next() {
            return Err(first_error);
        }
        Ok(Vec::new())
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
        peer_succeeds: bool,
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
            if self.peer_succeeds {
                Ok(negotiated_capabilities())
            } else {
                Err("injected second peer failure".into())
            }
        }
    }

    #[tokio::test]
    async fn failed_batch_waits_for_other_probe_cleanup_before_returning() {
        // C1 two probes started; C2 one fails; C3 the other's disposal has
        // not returned. R1 C1+C2+C3 -> no batch result before peer finishes;
        // R2a peer succeeds after disposal -> bulkhead returns ONLY the
        // verified peer with disposal complete; R2b peer also fails after
        // disposal -> returns the first failure with disposal complete.
        for peer_succeeds in [true, false] {
            let probe = Arc::new(FailingPeerProbe {
                started: tokio::sync::Barrier::new(2),
                release: tokio::sync::Notify::new(),
                disposed: AtomicUsize::new(0),
                peer_succeeds,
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
                "R1 peer cleanup remains owned (peer_succeeds={peer_succeeds})"
            );
            probe.release.notify_one();
            let outcome = tokio::time::timeout(std::time::Duration::from_secs(1), operation)
                .await
                .unwrap();
            assert_eq!(
                probe.disposed.load(Ordering::SeqCst),
                1,
                "R2 disposal completed (peer_succeeds={peer_succeeds})"
            );
            if peer_succeeds {
                let verified = outcome.expect("R2a bulkhead publishes verified peer");
                assert_eq!(verified.len(), 1);
                assert_eq!(verified[0].backend_ref(), "acp:peer");
                assert_eq!(verified[0].state(), AcpCapabilityObservationState::Verified);
            } else {
                let error = outcome.unwrap_err();
                assert!(error.contains("injected peer failure"), "R2b {error}");
            }
        }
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

        // Round 1: bulkhead isolation immediately publishes verified `acp:good`
        // while isolating failing `acp:flaky` (never fabricating `acp:flaky`).
        let first = source.capability_observations().await.unwrap();
        assert_eq!(first.len(), 1);
        assert_eq!(first[0].backend_ref(), "acp:good");
        assert_eq!(first[0].state(), AcpCapabilityObservationState::Verified);
        assert_eq!(probe.good_creates.load(Ordering::SeqCst), 1);
        assert_eq!(probe.flaky_creates.load(Ordering::SeqCst), 1);

        // Round 2: `acp:good` stays cached (zero extra creates); only `acp:flaky`
        // is retried and joins the verified batch once it succeeds.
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
    async fn bulkhead_matrix_isolates_failing_targets_and_emits_canonical_prometheus_metrics() {
        // Scientific bulkhead matrix across N = 3 targets:
        // | Case  | Failing | Verified published        | Return | Failed targets fabricated? |
        // | 0/N   | 0       | [cli0, cli1, cli2]        | Ok(3)  | never                      |
        // | 1/N   | 1       | [cli0, cli1]              | Ok(2)  | never                      |
        // | N-1/N | 2       | [cli0]                    | Ok(1)  | never                      |
        // | N/N   | 3       | (none; error returned)    | Err    | never                      |
        awaken_observability::init_meters(&awaken_observability::OtelConfig::default())
            .expect("install global meter provider");

        struct MatrixProbe;
        #[async_trait]
        impl AcpCapabilityNegotiator for MatrixProbe {
            async fn negotiate_command(
                &self,
                argv: &awaken_acp_contract::AcpCommand,
                _cwd: &Path,
                _auth_method_id: Option<&str>,
            ) -> Result<NegotiatedAcpCapabilities, String> {
                match argv.argv[0].as_str() {
                    "ok" => Ok(negotiated_capabilities()),
                    "fail" => Err("agent stream ended before turn end".into()),
                    "exhausted" => Err(format!(
                        "probe `x` {} (8); in cooldown (900s) before recovery epoch 1",
                        awaken_session_executor::ACP_PROBE_RETRY_EXHAUSTED_MARKER
                    )),
                    other => panic!("unexpected mode {other}"),
                }
            }
        }

        type BulkheadCase<'a> = (&'a str, [(&'a str, &'a str); 3], Option<&'a [&'a str]>);
        let cases: [BulkheadCase<'_>; 4] = [
            (
                "0/N",
                [("bm-0-a", "ok"), ("bm-0-b", "ok"), ("bm-0-c", "ok")],
                Some(&["acp:bm-0-a", "acp:bm-0-b", "acp:bm-0-c"]),
            ),
            (
                "1/N",
                [("bm-1-a", "ok"), ("bm-1-b", "ok"), ("bm-1-fail", "fail")],
                Some(&["acp:bm-1-a", "acp:bm-1-b"]),
            ),
            (
                "(N-1)/N",
                [
                    ("bm-2-ok", "ok"),
                    ("bm-2-fail", "fail"),
                    ("bm-2-exh", "exhausted"),
                ],
                Some(&["acp:bm-2-ok"]),
            ),
            (
                "N/N",
                [
                    ("bm-3-fail1", "fail"),
                    ("bm-3-fail2", "fail"),
                    ("bm-3-exh", "exhausted"),
                ],
                None,
            ),
        ];

        for (label, specs, expected_verified) in cases {
            let source = ConfiguredAcpCapabilityObservationSource::new(
                specs
                    .iter()
                    .map(|(id, mode)| configured_target(id, mode))
                    .collect(),
                Arc::new(MatrixProbe),
                PathBuf::from("/workspace"),
                awaken_time::system_clock(),
            );
            let result = source.capability_observations().await;
            match expected_verified {
                Some(expected_refs) => {
                    let obs = result.unwrap_or_else(|e| panic!("{label}: expected Ok, got {e}"));
                    let actual_refs: Vec<&str> = obs.iter().map(|o| o.backend_ref()).collect();
                    assert_eq!(actual_refs, expected_refs, "{label}: exact verified subset");
                    assert!(
                        obs.iter()
                            .all(|o| o.state() == AcpCapabilityObservationState::Verified),
                        "{label}: only Verified observations may enter acp_capabilities"
                    );
                }
                None => {
                    let err = result.expect_err("N/N failing must return Err");
                    // Targets are sorted lexicographically by cli_id (`bm-3-exh` < `bm-3-fail1`).
                    assert!(
                        err.contains("acp:bm-3-exh capability probe failed"),
                        "{label}: deterministic first failure preserved: {err}"
                    );
                }
            }
        }

        // Verify cooldown suppression does not inflate failure counter while
        // keeping exhausted gauge at 1.0, and recovery resets exhausted to 0.0.
        struct CooldownThenRecoverProbe {
            stage: AtomicUsize,
        }
        #[async_trait]
        impl AcpCapabilityNegotiator for CooldownThenRecoverProbe {
            async fn negotiate_command(
                &self,
                argv: &awaken_acp_contract::AcpCommand,
                _cwd: &Path,
                _auth_method_id: Option<&str>,
            ) -> Result<NegotiatedAcpCapabilities, String> {
                if argv.argv[0] == "ok" {
                    return Ok(negotiated_capabilities());
                }
                match self.stage.load(Ordering::SeqCst) {
                    0 => Err(format!(
                        "probe `y` {} (8); in cooldown (900s) before recovery epoch 1",
                        awaken_session_executor::ACP_PROBE_RETRY_EXHAUSTED_MARKER
                    )),
                    _ => Ok(negotiated_capabilities()),
                }
            }
        }

        let probe = Arc::new(CooldownThenRecoverProbe {
            stage: AtomicUsize::new(0),
        });
        let recovering = ConfiguredAcpCapabilityObservationSource::new(
            vec![
                configured_target("bm-rec-good", "ok"),
                configured_target("bm-rec-heal", "heal"),
            ],
            probe.clone(),
            PathBuf::from("/workspace"),
            awaken_time::system_clock(),
        );
        // 3 consecutive cooldown ticks: verified peer stays published every tick,
        // exhausted=1.0 for cooling peer, failures_total incremented once (not 3x).
        for _ in 0..3 {
            let obs = recovering.capability_observations().await.unwrap();
            assert_eq!(obs.len(), 1);
            assert_eq!(obs[0].backend_ref(), "acp:bm-rec-good");
        }
        let scrape_cooling = awaken_observability::render_prometheus();
        assert!(
            scrape_cooling.lines().any(|line| {
                line.starts_with("awaken_worker_acp_probe_failures_total{")
                    && line.contains(r#"cli="bm-rec-heal""#)
                    && line.trim_end().ends_with(" 1")
            }),
            "repeated local cooldown ticks must not inflate failures_total:\n{scrape_cooling}"
        );
        assert!(
            scrape_cooling.lines().any(|line| {
                line.starts_with("awaken_worker_acp_probe_exhausted{")
                    && line.contains(r#"cli="bm-rec-heal""#)
                    && line.trim_end().ends_with(" 1")
            }),
            "exhausted gauge must be 1 during cooldown:\n{scrape_cooling}"
        );
        assert!(
            scrape_cooling.lines().any(|line| {
                line.starts_with("awaken_worker_acp_probe_failures_total{")
                    && line.contains(r#"cli="bm-1-fail""#)
            }),
            "failed sibling target must increment failures_total:\n{scrape_cooling}"
        );
        assert!(
            scrape_cooling.lines().any(|line| {
                line.starts_with("awaken_worker_acp_probe_exhausted{")
                    && line.contains(r#"cli="bm-2-exh""#)
                    && line.trim_end().ends_with(" 1")
            }),
            "exhausted sibling target must set exhausted=1:\n{scrape_cooling}"
        );
        assert!(
            scrape_cooling.lines().any(|line| {
                line.starts_with("awaken_worker_acp_probe_exhausted{")
                    && line.contains(r#"cli="bm-2-ok""#)
                    && line.trim_end().ends_with(" 0")
            }),
            "verified sibling target must set exhausted=0:\n{scrape_cooling}"
        );

        // Recovery clears exhausted gauge back to 0.
        probe.stage.store(1, Ordering::SeqCst);
        let recovered = recovering.capability_observations().await.unwrap();
        assert_eq!(recovered.len(), 2);
        let scrape_recovered = awaken_observability::render_prometheus();
        assert!(
            scrape_recovered.lines().any(|line| {
                line.starts_with("awaken_worker_acp_probe_exhausted{")
                    && line.contains(r#"cli="bm-rec-heal""#)
                    && line.trim_end().ends_with(" 0")
            }),
            "recovered target must reset exhausted gauge to 0:\n{scrape_recovered}"
        );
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
