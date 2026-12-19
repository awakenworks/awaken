// @formal entrypoint environment.registration_intent_is_atomic_recoverable_and_idempotent
//! Control-owned recovery supervisor for static executable registrations.
//!
//! Agent publications and Environment revisions keep their independent
//! aggregates and command paths. This supervisor only owns their shared retry,
//! readiness, and observability lifecycle after authority data has committed.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::time::Duration;

use awaken_time::mono::Stopwatch;

use awaken_config_service::PublicationBindingReconciler;
use awaken_environment_application::EnvironmentRegistrationDelivery;

#[derive(Clone, Copy, Debug)]
pub struct RegistrationSupervisorConfig {
    pub retry_min: Duration,
    pub retry_max: Duration,
    pub settled_interval: Duration,
}

impl Default for RegistrationSupervisorConfig {
    fn default() -> Self {
        Self {
            retry_min: Duration::from_secs(1),
            retry_max: Duration::from_secs(60),
            settled_interval: Duration::from_secs(30),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RegistrationHealthSnapshot {
    pub ready: bool,
    pub pending_domains: usize,
    pub consecutive_failures: u64,
    pub lag_seconds: u64,
}

/// Registration lag is an elapsed duration, never a wall observation: it is
/// measured on the one monotonic scheduling clock from the supervisor's start,
/// so a wall-clock step can neither hide nor fabricate lag.
pub struct RegistrationHealth {
    ready: AtomicBool,
    pending_domains: AtomicUsize,
    consecutive_failures: AtomicU64,
    /// Milliseconds after `started` of the last settled pass; zero until one.
    last_success_since_start_ms: AtomicU64,
    started: Stopwatch,
}

impl Default for RegistrationHealth {
    fn default() -> Self {
        Self {
            // Static registrations are rebuildable projections. Their recovery
            // may degrade individual capabilities, but it must not remove an
            // otherwise healthy HTTP process from every Service endpoint.
            ready: AtomicBool::new(true),
            pending_domains: AtomicUsize::new(2),
            consecutive_failures: AtomicU64::new(0),
            last_success_since_start_ms: AtomicU64::new(0),
            started: Stopwatch::start(),
        }
    }
}

impl RegistrationHealth {
    #[must_use]
    pub fn snapshot(&self) -> RegistrationHealthSnapshot {
        let last_success = self.last_success_since_start_ms.load(Ordering::Acquire);
        let now = self.since_start_ms();
        RegistrationHealthSnapshot {
            ready: self.ready.load(Ordering::Acquire),
            pending_domains: self.pending_domains.load(Ordering::Acquire),
            consecutive_failures: self.consecutive_failures.load(Ordering::Acquire),
            // Before any settled pass the lag runs from the start.
            lag_seconds: now.saturating_sub(last_success) / 1_000,
        }
    }

    fn since_start_ms(&self) -> u64 {
        u64::try_from(self.started.elapsed().as_millis()).unwrap_or(u64::MAX)
    }

    fn record(&self, pending_domains: usize) {
        self.pending_domains
            .store(pending_domains, Ordering::Release);
        if pending_domains == 0 {
            self.last_success_since_start_ms
                .store(self.since_start_ms().max(1), Ordering::Release);
            self.consecutive_failures.store(0, Ordering::Release);
            self.ready.store(true, Ordering::Release);
        } else {
            self.consecutive_failures.fetch_add(1, Ordering::AcqRel);
            // Keep serving last-known-good/durable Coordinator projections.
            // pending_domains and consecutive_failures are the degraded signal;
            // readiness is reserved for process/drain health.
            self.ready.store(true, Ordering::Release);
        }
    }
}

/// Stable diagnostic code for a registration domain that stays pending.
const REGISTRATION_RECOVERY_PENDING: &str = "registration_recovery_pending";
/// The supervisor retries the domain itself; operators need not resubmit.
const RETRY_WITH_BACKOFF: &str = "retry_with_backoff";

/// Non-forgeable witness proving [`StaticRegistrationSupervisor::wait_for_initial_pass`]
/// has completed (settled or bounded-degraded) before the Control component is
/// returned to process startup.
///
/// ```compile_fail
/// // Outer crates cannot forge an InitialRegistrationPassProof without
/// // awaiting `StaticRegistrationSupervisor::wait_for_initial_pass`.
/// use awaken_control::InitialRegistrationPassProof;
/// let _forged = InitialRegistrationPassProof { completed: true };
/// ```
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct InitialRegistrationPassProof {
    completed: bool,
}

impl InitialRegistrationPassProof {
    /// Returns `true` when the initial recovery pass recorded its result
    /// before the startup timeout elapsed, or `false` when the bounded timeout
    /// fired and recovery continues in the background.
    #[must_use]
    pub const fn completed(self) -> bool {
        self.completed
    }
}

pub struct StaticRegistrationSupervisor {
    health: Arc<RegistrationHealth>,
    wake: tokio::sync::watch::Sender<u64>,
    initial_pass: tokio::sync::watch::Receiver<bool>,
}

impl StaticRegistrationSupervisor {
    #[must_use]
    pub fn start(
        agents: Arc<dyn PublicationBindingReconciler>,
        environments: Arc<EnvironmentRegistrationDelivery>,
        service_lifecycle: &awaken_service_lifecycle::ServiceLifecycle,
    ) -> Arc<Self> {
        Self::start_with_config(
            agents,
            environments,
            RegistrationSupervisorConfig::default(),
            service_lifecycle,
        )
    }

    #[must_use]
    pub fn start_with_config(
        agents: Arc<dyn PublicationBindingReconciler>,
        environments: Arc<EnvironmentRegistrationDelivery>,
        config: RegistrationSupervisorConfig,
        service_lifecycle: &awaken_service_lifecycle::ServiceLifecycle,
    ) -> Arc<Self> {
        let health = Arc::new(RegistrationHealth::default());
        let (wake, mut wake_rx) = tokio::sync::watch::channel(0_u64);
        let (initial_pass_tx, initial_pass) = tokio::sync::watch::channel(false);
        let task_health = health.clone();
        service_lifecycle.spawn("control-static-registration", move |cancel| async move {
            let mut failures = 0_u32;
            let mut environment_projection_recovered = false;
            let mut initial_pass_announced = false;
            loop {
                let environment_recovery = async {
                    if environment_projection_recovered {
                        environments.drain_registration_intents().await
                    } else {
                        environments.recover_registration_intents().await
                    }
                };
                let (agent_result, environment_result) =
                    tokio::join!(agents.recover_registrations(), environment_recovery);
                if environment_result.is_ok() {
                    environment_projection_recovered = true;
                }
                let pending =
                    usize::from(agent_result.is_err()) + usize::from(environment_result.is_err());
                task_health.record(pending);
                if !initial_pass_announced {
                    initial_pass_announced = true;
                    let _ = initial_pass_tx.send(true);
                }
                // Recovery errors can carry store URLs and credentials, so
                // diagnostics name only the stable code, the pending domain and
                // the recovery direction, never the raw error text.
                let attempt = failures.saturating_add(1);
                if agent_result.is_err() {
                    tracing::warn!(
                        code = REGISTRATION_RECOVERY_PENDING,
                        domain = "agent",
                        recovery = RETRY_WITH_BACKOFF,
                        attempt,
                        "Agent registration recovery remains pending"
                    );
                }
                if environment_result.is_err() {
                    tracing::warn!(
                        code = REGISTRATION_RECOVERY_PENDING,
                        domain = "environment",
                        recovery = RETRY_WITH_BACKOFF,
                        attempt,
                        "Environment registration recovery remains pending"
                    );
                }
                let delay = if pending == 0 {
                    failures = 0;
                    config.settled_interval
                } else {
                    failures = failures.saturating_add(1);
                    retry_delay(config, failures)
                };
                tokio::select! {
                    () = cancel.cancelled() => break,
                    _ = tokio::time::sleep(delay) => {}
                    changed = wake_rx.changed() => {
                        if changed.is_err() {
                            break;
                        }
                    }
                }
            }
            Ok(())
        });
        Arc::new(Self {
            health,
            wake,
            initial_pass,
        })
    }

    #[must_use]
    pub fn health(&self) -> Arc<RegistrationHealth> {
        self.health.clone()
    }

    /// Wait for the supervisor's first recovery pass to record its result
    /// (whether settled or degraded), bounded by `timeout`.
    ///
    /// Returns an [`InitialRegistrationPassProof`] whose
    /// [`completed()`](InitialRegistrationPassProof::completed) is `true` once
    /// the first pass recorded its result and `false` if `timeout` elapsed or
    /// the task stopped beforehand.
    pub async fn wait_for_initial_pass(&self, timeout: Duration) -> InitialRegistrationPassProof {
        let mut rx = self.initial_pass.clone();
        if *rx.borrow_and_update() {
            return InitialRegistrationPassProof { completed: true };
        }
        let completed = tokio::time::timeout(timeout, async {
            while rx.changed().await.is_ok() {
                if *rx.borrow_and_update() {
                    return true;
                }
            }
            *rx.borrow_and_update()
        })
        .await
        .unwrap_or(false);
        InitialRegistrationPassProof { completed }
    }

    /// Request an immediate idempotent recovery pass. Durable facts remain the
    /// only work source; this signal carries no registration data.
    pub fn wake(&self) {
        self.wake.send_modify(|generation| {
            *generation = generation.saturating_add(1);
        });
    }
}

fn retry_delay(config: RegistrationSupervisorConfig, failures: u32) -> Duration {
    let exponent = failures.saturating_sub(1).min(31);
    config
        .retry_min
        .saturating_mul(1_u32 << exponent)
        .min(config.retry_max)
}

#[cfg(test)]
mod diagnostics_tests;

#[cfg(test)]
mod recovery_state_tests;

#[cfg(test)]
mod tests {
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicBool, Ordering};

    use awaken_environment_application::EnvironmentApplication;
    use awaken_environment_contract::EnvironmentDefinitionStore;
    use awaken_executable_environment_contract::{
        ExecutableEnvironmentRegistrar, ExecutableEnvironmentRegistration,
        ExecutableEnvironmentRegistrationError, ExecutableEnvironmentRegistrationOutcome,
        ExecutableEnvironmentWithdrawal, ExecutableEnvironmentWithdrawalOutcome,
    };

    use super::*;

    struct AgentRecovery {
        fail: AtomicBool,
    }

    #[async_trait::async_trait]
    impl PublicationBindingReconciler for AgentRecovery {
        async fn reconcile(&self) -> Result<usize, String> {
            Ok(0)
        }

        async fn reconcile_all(&self) -> Result<usize, String> {
            Ok(0)
        }

        async fn recover_registrations(&self) -> Result<usize, String> {
            if self.fail.swap(false, Ordering::SeqCst) {
                Err("agent unavailable".into())
            } else {
                Ok(1)
            }
        }
    }

    #[derive(Default)]
    struct EnvironmentRegistrar {
        registrations: Mutex<usize>,
        fail_custom_once: AtomicBool,
    }

    #[async_trait::async_trait]
    impl ExecutableEnvironmentRegistrar for EnvironmentRegistrar {
        async fn restore_historical_registration(
            &self,
            registration: awaken_executable_environment_contract::ExecutableEnvironmentRegistration,
        ) -> Result<
            (),
            awaken_executable_environment_contract::ExecutableEnvironmentRegistrationError,
        > {
            registration.validate()
        }

        async fn register(
            &self,
            registration: ExecutableEnvironmentRegistration,
        ) -> Result<ExecutableEnvironmentRegistrationOutcome, ExecutableEnvironmentRegistrationError>
        {
            if registration.definition.id != awaken_environment_contract::DEFAULT_ENVIRONMENT_ID
                && self.fail_custom_once.swap(false, Ordering::SeqCst)
            {
                return Err(ExecutableEnvironmentRegistrationError::Unavailable(
                    "injected Environment recovery outage".into(),
                ));
            }
            *self.registrations.lock().unwrap() += 1;
            Ok(ExecutableEnvironmentRegistrationOutcome::RegisteredCurrent)
        }

        async fn withdraw(
            &self,
            _withdrawal: ExecutableEnvironmentWithdrawal,
        ) -> Result<ExecutableEnvironmentWithdrawalOutcome, ExecutableEnvironmentRegistrationError>
        {
            Ok(ExecutableEnvironmentWithdrawalOutcome::WithdrawnCurrent)
        }
    }

    #[tokio::test]
    async fn serving_readiness_isolated_from_projection_degradation() {
        // Cause/effect decision table (FMECA malformed-publication
        // S8/O7/D5=280): C1 HTTP process is healthy; C2 Agent recovery fails;
        // C3 Environment recovery succeeds. R1(C1+C2+C3) -> serving remains
        // ready, one degraded domain and one failure are observable. R2(wake +
        // both recover) -> ready with zero degraded domains/failures. R3(repeat
        // failure) -> capped exponential retry without a second work source.
        let agents = Arc::new(AgentRecovery {
            fail: AtomicBool::new(true),
        });
        let envs = Arc::new(awaken_env_store::InMemoryEnvRegistry::new(
            awaken_time::system_clock(),
        ));
        let registrar = Arc::new(EnvironmentRegistrar::default());
        let environments = Arc::new(EnvironmentApplication::new(
            envs,
            registrar,
            std::sync::Arc::new(
                awaken_sandbox_policy_store::InMemorySandboxExecutionPolicyStore::default(),
            ),
        ));
        let service_lifecycle = awaken_service_lifecycle::ServiceLifecycle::new();
        let supervisor = StaticRegistrationSupervisor::start_with_config(
            agents,
            environments.registration_delivery(),
            RegistrationSupervisorConfig {
                retry_min: Duration::from_secs(60),
                retry_max: Duration::from_secs(60),
                settled_interval: Duration::from_secs(60),
            },
            &service_lifecycle,
        );
        for _ in 0..100 {
            if supervisor.health().snapshot().consecutive_failures == 1 {
                break;
            }
            tokio::task::yield_now().await;
        }
        let first = supervisor.health().snapshot();
        assert!(first.ready, "R1");
        assert_eq!(first.pending_domains, 1, "R1");
        assert_eq!(first.consecutive_failures, 1, "R1");

        supervisor.wake();
        for _ in 0..100 {
            let snapshot = supervisor.health().snapshot();
            if snapshot.pending_domains == 0 && snapshot.consecutive_failures == 0 {
                break;
            }
            tokio::task::yield_now().await;
        }
        let recovered = supervisor.health().snapshot();
        assert!(recovered.ready, "R2");
        assert_eq!(recovered.pending_domains, 0, "R2");
        assert_eq!(recovered.consecutive_failures, 0, "R2");

        assert_eq!(
            retry_delay(
                RegistrationSupervisorConfig {
                    retry_min: Duration::from_secs(2),
                    retry_max: Duration::from_secs(5),
                    settled_interval: Duration::from_secs(10),
                },
                8,
            ),
            Duration::from_secs(5),
            "R3"
        );
        service_lifecycle
            .shutdown(Duration::from_secs(1))
            .await
            .expect("test supervisor stops cooperatively");
    }

    #[tokio::test]
    async fn supervisor_rebuilds_with_all_until_success_then_uses_pending_only() {
        // FMECA: F1 startup marks recovery complete after a partial replay
        // (S9/O3/D5, RPN135) -> an empty executable projection stays incomplete;
        // F2 every settled pass replays delivered history (S5/O6/D3, RPN90) ->
        // redundant image/catalog work. Mitigation is the explicit supervisor
        // state transition `Recovering(All) --success--> Settled(Pending)`;
        // failures retain Recovering and wake carries no alternative work list.
        //
        // Cause/effect graph: C1 projection starts empty; C2 All replay fails;
        // C3 retry succeeds; C4 subsequent wake. E1 first/second reads are All;
        // E2 health is degraded then recovered; E3 third read is Pending.
        // | Rule | recovered-before | pass result | effect |
        // | S1 | F | error | All again, degraded |
        // | S2 | F | success | transition settled |
        // | S3 | T | success | Pending only |
        // Constraints/invariants: only a complete successful All pass crosses
        // the recovery boundary; wakes never create an alternate work-list owner.
        let registry = Arc::new(awaken_env_store::InMemoryEnvRegistry::new(
            awaken_time::system_clock(),
        ));
        registry
            .create_once(awaken_environment_contract::CreateEnvironmentCommand {
                command_id: "supervisor-state".into(),
                name: "custom".into(),
                description: None,
                metadata: Default::default(),
                scope: None,
                config: awaken_environment_contract::EnvironmentConfig::SelfHosted,
                sandbox_policy: None,
            })
            .await
            .unwrap();
        let envs = registry.clone();
        let registrar = Arc::new(EnvironmentRegistrar {
            registrations: Mutex::new(0),
            fail_custom_once: AtomicBool::new(true),
        });
        let environments = Arc::new(EnvironmentApplication::new(
            envs,
            registrar,
            std::sync::Arc::new(
                awaken_sandbox_policy_store::InMemorySandboxExecutionPolicyStore::default(),
            ),
        ));
        let agents = Arc::new(AgentRecovery {
            fail: AtomicBool::new(false),
        });
        let service_lifecycle = awaken_service_lifecycle::ServiceLifecycle::new();
        let supervisor = StaticRegistrationSupervisor::start_with_config(
            agents,
            environments.registration_delivery(),
            RegistrationSupervisorConfig {
                retry_min: Duration::from_secs(60),
                retry_max: Duration::from_secs(60),
                settled_interval: Duration::from_secs(60),
            },
            &service_lifecycle,
        );

        for _ in 0..1_000 {
            if !registry.registration_intent_filters().is_empty()
                && supervisor.health().snapshot().pending_domains == 1
            {
                break;
            }
            tokio::task::yield_now().await;
        }
        supervisor.wake();
        for _ in 0..1_000 {
            if registry.registration_intent_filters().len() >= 2
                && supervisor.health().snapshot().pending_domains == 0
            {
                break;
            }
            tokio::task::yield_now().await;
        }
        supervisor.wake();
        for _ in 0..1_000 {
            if registry.registration_intent_filters().len() >= 3 {
                break;
            }
            tokio::task::yield_now().await;
        }
        assert_eq!(
            registry.registration_intent_filters(),
            [
                awaken_environment_contract::EnvironmentRegistrationIntentFilter::All,
                awaken_environment_contract::EnvironmentRegistrationIntentFilter::All,
                awaken_environment_contract::EnvironmentRegistrationIntentFilter::Pending,
            ],
            "S1/S2/S3"
        );
        service_lifecycle
            .shutdown(Duration::from_secs(1))
            .await
            .expect("test supervisor stops cooperatively");
    }

    #[tokio::test]
    async fn wait_for_initial_pass_gates_cold_start_without_blocking_degraded_or_hung_peers() {
        // Decision table for `wait_for_initial_pass(timeout)`:
        // I1 first pass succeeds after async work -> returns true only after
        //    both agent and environment catalogs are hydrated (pending_domains == 0)
        // I2 first pass degrades (remote outage) -> returns true promptly once
        //    the first attempt records pending_domains > 0, ready remains true
        // I3 first pass stalls beyond timeout -> returns false when timeout
        //    elapses so process startup never deadlocks.
        struct GatedAgentRecovery {
            entered: Arc<tokio::sync::Notify>,
            release: Arc<tokio::sync::Notify>,
            fail: bool,
        }

        #[async_trait::async_trait]
        impl PublicationBindingReconciler for GatedAgentRecovery {
            async fn reconcile(&self) -> Result<usize, String> {
                Ok(0)
            }

            async fn reconcile_all(&self) -> Result<usize, String> {
                Ok(0)
            }

            async fn recover_registrations(&self) -> Result<usize, String> {
                self.entered.notify_one();
                tokio::time::timeout(Duration::from_secs(5), self.release.notified())
                    .await
                    .expect("test releases gated agent recovery");
                if self.fail {
                    Err("agent unavailable".into())
                } else {
                    Ok(1)
                }
            }
        }

        // I1: settled pass completes hydration before returning true.
        let env_store = Arc::new(awaken_env_store::InMemoryEnvRegistry::new(
            awaken_time::system_clock(),
        ));
        let custom = env_store
            .create_once(awaken_environment_contract::CreateEnvironmentCommand {
                command_id: "cold-start-initial-pass".into(),
                name: "custom-cold-start".into(),
                description: None,
                metadata: Default::default(),
                scope: None,
                config: awaken_environment_contract::EnvironmentConfig::SelfHosted,
                sandbox_policy: None,
            })
            .await
            .unwrap();
        let registrar = Arc::new(EnvironmentRegistrar::default());
        let environments = Arc::new(EnvironmentApplication::new(
            env_store,
            registrar.clone(),
            Arc::new(awaken_sandbox_policy_store::InMemorySandboxExecutionPolicyStore::default()),
        ));
        let entered = Arc::new(tokio::sync::Notify::new());
        let release = Arc::new(tokio::sync::Notify::new());
        let agents = Arc::new(GatedAgentRecovery {
            entered: entered.clone(),
            release: release.clone(),
            fail: false,
        });
        let lifecycle = awaken_service_lifecycle::ServiceLifecycle::new();
        let supervisor = StaticRegistrationSupervisor::start_with_config(
            agents,
            environments.registration_delivery(),
            RegistrationSupervisorConfig {
                retry_min: Duration::from_secs(60),
                retry_max: Duration::from_secs(60),
                settled_interval: Duration::from_secs(60),
            },
            &lifecycle,
        );
        tokio::time::timeout(Duration::from_secs(2), entered.notified())
            .await
            .expect("supervisor enters initial agent recovery pass");
        // I3: while the first pass is still blocked, a short timeout returns completed=false.
        assert!(
            !supervisor
                .wait_for_initial_pass(Duration::from_millis(20))
                .await
                .completed(),
            "I3: bounded timeout must return completed=false while initial pass is still running"
        );
        release.notify_one();
        assert!(
            supervisor
                .wait_for_initial_pass(Duration::from_secs(2))
                .await
                .completed(),
            "I1: wait_for_initial_pass must return completed=true once the initial pass completes"
        );
        assert!(
            *registrar.registrations.lock().unwrap() >= 1,
            "I1: user-created environment `{custom:?}` must be registered before returning",
        );
        assert_eq!(supervisor.health().snapshot().pending_domains, 0, "I1");
        // Calling again after completion returns immediately.
        assert!(
            supervisor
                .wait_for_initial_pass(Duration::from_millis(1))
                .await
                .completed(),
            "I1: subsequent wait returns immediately"
        );
        lifecycle
            .shutdown(Duration::from_secs(1))
            .await
            .expect("I1 lifecycle stops");

        // I2: degraded first pass still completes promptly and keeps ready=true.
        let degraded_envs = Arc::new(EnvironmentApplication::new(
            Arc::new(awaken_env_store::InMemoryEnvRegistry::new(
                awaken_time::system_clock(),
            )),
            Arc::new(EnvironmentRegistrar::default()),
            Arc::new(awaken_sandbox_policy_store::InMemorySandboxExecutionPolicyStore::default()),
        ));
        let degraded_agents = Arc::new(AgentRecovery {
            fail: AtomicBool::new(true),
        });
        let degraded_lifecycle = awaken_service_lifecycle::ServiceLifecycle::new();
        let degraded_supervisor = StaticRegistrationSupervisor::start_with_config(
            degraded_agents,
            degraded_envs.registration_delivery(),
            RegistrationSupervisorConfig {
                retry_min: Duration::from_secs(60),
                retry_max: Duration::from_secs(60),
                settled_interval: Duration::from_secs(60),
            },
            &degraded_lifecycle,
        );
        assert!(
            degraded_supervisor
                .wait_for_initial_pass(Duration::from_secs(2))
                .await
                .completed(),
            "I2: degraded first pass must still unblock startup promptly"
        );
        let degraded_snapshot = degraded_supervisor.health().snapshot();
        assert!(degraded_snapshot.ready, "I2: process stays ready");
        assert_eq!(degraded_snapshot.pending_domains, 1, "I2: pending recorded");
        degraded_lifecycle
            .shutdown(Duration::from_secs(1))
            .await
            .expect("I2 lifecycle stops");
    }
}
