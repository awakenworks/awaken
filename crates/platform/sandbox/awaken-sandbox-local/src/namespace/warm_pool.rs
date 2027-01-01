//! Warm Bubblewrap namespace pool (`WarmNamespacePool`) + background idle reaper.
//!
//! Mirrors `awaken-sandbox-container`'s `WarmContainerPool<R>` on the exact same
//! [`pc::SandboxCapacity`] + [`pc::SandboxCapacityShapeId`] contract so single-node
//! Linux Bubblewrap deployments and Kubernetes/Docker fleets share one unified
//! placement, prewarm, shape-discard, and shutdown-drain lifecycle.
//!
//! Safety invariants:
//! 1. Only mount-less, control-service-less specs are pooled; each warm `bwrap`
//!    process is fresh (never ran a prior Session) and checked out at most once.
//! 2. `NamespaceProvider::create_sandbox_inner` still executes the full fenced
//!    `ProviderCreationGuard` on the Session's canonical root before atomically
//!    swapping the warm slot's empty `workspace/` and `outputs/` directories in
//!    (Linux bind mounts follow the directory inode across same-FS `rename`).
//! 3. Before the pre-warmed `bwrap + awaken-sandbox` hand is handed to
//!    `SessionHandExecutor`, `NamespaceSandbox::spawn_agent` durably records its
//!    captured `ProcessExecutionIdentity` into the Session's `realization_marker`
//!    and verifies that no dynamic mounts were added after checkout.
//! 4. Every unused warm slot carries an idle TTL (`warm_pool_idle_ttl_secs`) and
//!    a synchronous `Drop` guard (`kill_and_reap_sync`), guaranteeing zero orphan
//!    `bwrap` processes on idle expiry, shape discard, drop, or shutdown.

use std::collections::{HashMap, VecDeque};
use std::path::PathBuf;
use std::process::Stdio as ProcStdio;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Weak};
use std::time::Duration;

use async_trait::async_trait;
use awaken_agent_channel::{AgentChannel, SplitChannel};
use awaken_local_process::LocalProcess;
use awaken_provisioning_contract as pc;
use awaken_sync::InvariantLock;
use awaken_time::mono::{Instant, now as mono_now};
use tokio::process::Command as TokioCommand;

#[cfg(target_os = "linux")]
use super::{RenderInput, bubblewrap_argv, process};

static WARM_NS_SEQ: AtomicU64 = AtomicU64::new(0);
static WARM_POOL_INSTANCE_SEQ: AtomicU64 = AtomicU64::new(0);

/// Monotonic time source for [`WarmNamespacePool`] idle-TTL and burst-cooldown
/// measurements. Production always uses [`MonoInstantSource`] backed by
/// [`awaken_time::mono::now`]; tests may inject a deterministic manual source
/// for 0ms boundary verification without wall-clock sleeps.
trait MonotonicTimeSource: Send + Sync {
    /// Current monotonic instant reading.
    fn current_instant(&self) -> Instant;
}

struct MonoInstantSource;

impl MonotonicTimeSource for MonoInstantSource {
    fn current_instant(&self) -> Instant {
        mono_now()
    }
}

/// Pool sizing and idle-reap policy for [`WarmNamespacePool`], sourced directly
/// from the same `SandboxSettings` fields used by Kubernetes and Docker pools.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WarmNamespacePoolConfig {
    /// Steady-state target of ready, never-used sandboxes per exact shape.
    pub per_shape_target: usize,
    /// Global cap across all pooled shapes on this Worker/host.
    pub total_cap: usize,
    /// Idle horizon after which an unused warm slot is reaped (`Duration::ZERO` disables).
    pub idle_ttl: Duration,
    /// Maximum concurrent background `bwrap` replenishment spawns across all
    /// shapes so background refill never starves foreground requests.
    pub max_replenish_inflight: usize,
    /// Backpressure pause after a foreground warm-pool miss (cold fork): pauses
    /// background replenishment while a foreground burst is active, then
    /// refills smoothly once the cooldown elapses (`Duration::ZERO` disables).
    pub burst_cooldown: Duration,
}

impl Default for WarmNamespacePoolConfig {
    fn default() -> Self {
        Self {
            per_shape_target: 0,
            total_cap: 16,
            idle_ttl: Duration::from_secs(300),
            max_replenish_inflight: 2,
            burst_cooldown: Duration::from_millis(150),
        }
    }
}

/// Admission rule for Bubblewrap warm capacity.
///
/// Unlike container pools (which cannot rename a live container or attach a
/// retained PVC after creation), Bubblewrap executes the Session's receipt-fenced
/// `ProviderCreationGuard` first and swaps only empty `workspace/` + `outputs/`
/// directories while recording `ProcessExecutionIdentity` into the marker before
/// any tool executes. Both `Ephemeral` and `Retained` mount-less, control-service-
/// less specs are therefore safely poolable (and remain distinct shapes under
/// [`pc::SandboxCapacityShapeId`]).
#[must_use]
pub(crate) fn poolable_namespace_shape(
    spec: &pc::SandboxSpec,
) -> Option<pc::SandboxCapacityShapeId> {
    if !spec.mounts.is_empty() || !spec.control_services.is_empty() {
        return None;
    }
    if matches!(spec.network, pc::NetworkPolicy::Allowlist { .. }) {
        return None;
    }
    pc::SandboxCapacityShapeId::from_spec(spec)
}

/// Pure admission predicate for spawning one more warm slot in a shape bucket.
#[must_use]
pub(crate) const fn warm_pool_can_admit_slot(
    shutting_down: bool,
    shape_ready: usize,
    shape_in_flight: usize,
    shape_target: usize,
    total_ready: usize,
    total_in_flight: usize,
    total_cap: usize,
) -> bool {
    if shutting_down || shape_target == 0 || total_cap == 0 {
        return false;
    }
    shape_ready.saturating_add(shape_in_flight) < shape_target
        && total_ready.saturating_add(total_in_flight) < total_cap
}

/// Pure paced-replenish admission predicate combining capacity bounds with
/// bounded background spawn concurrency (`max_replenish_inflight`) and
/// foreground burst backpressure (`burst_active`).
#[must_use]
#[allow(clippy::too_many_arguments)]
pub(crate) const fn warm_pool_can_spawn_replenish(
    shutting_down: bool,
    burst_active: bool,
    shape_ready: usize,
    shape_in_flight: usize,
    shape_target: usize,
    total_ready: usize,
    total_in_flight: usize,
    total_cap: usize,
    max_replenish_inflight: usize,
) -> bool {
    if burst_active || max_replenish_inflight == 0 {
        return false;
    }
    total_in_flight < max_replenish_inflight
        && warm_pool_can_admit_slot(
            shutting_down,
            shape_ready,
            shape_in_flight,
            shape_target,
            total_ready,
            total_in_flight,
            total_cap,
        )
}

/// Pure checkout-once conservation step on a shape bucket's ready count.
/// Returns `Some((next_ready, next_checked_out_total))` iff a slot is available.
#[must_use]
pub(crate) const fn warm_pool_checkout_transition(
    ready: usize,
    checked_out_total: u64,
) -> Option<(usize, u64)> {
    if ready == 0 {
        return None;
    }
    Some((ready - 1, checked_out_total.saturating_add(1)))
}

/// Pure decision on whether an unused warm slot has reached its idle-reap horizon.
#[must_use]
pub(crate) const fn warm_slot_idle_reap_due(age_ms: u64, idle_ttl_ms: u64) -> bool {
    idle_ttl_ms > 0 && age_ms >= idle_ttl_ms
}

/// Disposition when attempting to hand off a pre-warmed Bubblewrap Hand process
/// on `NamespaceSandbox::spawn_agent`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum WarmSlotDecision {
    Admit,
    RetireAndFallback,
}

/// Pure fail-closed handoff predicate: a pre-warmed Hand may be admitted ONLY if
/// it is non-expired, its process is still alive, no dynamic mounts were attached
/// after checkout, and the requested command matches the exact pre-warmed Hand argv.
#[must_use]
pub(crate) const fn warm_slot_checkout_decision(
    is_expired: bool,
    process_alive: bool,
    layout_empty: bool,
    command_matches: bool,
) -> WarmSlotDecision {
    if !is_expired && process_alive && layout_empty && command_matches {
        WarmSlotDecision::Admit
    } else {
        WarmSlotDecision::RetireAndFallback
    }
}

/// A pre-warmed `bwrap + awaken-sandbox hand --stdio` (or
/// `bwrap + awaken __sandbox hand --stdio`) process bound to an empty isolated
/// workspace/outputs pair, ready for zero-fork handoff to one Session.
pub(crate) struct PrewarmedNamespaceHand {
    pub(crate) hand_companion: crate::SandboxCompanion,
    process: Option<LocalProcess>,
    #[cfg(target_os = "linux")]
    pub(crate) identity: awaken_local_process::ProcessExecutionIdentity,
    channel: Option<Box<dyn AgentChannel>>,
}

impl PrewarmedNamespaceHand {
    fn expected_hand_argv(companion: &crate::SandboxCompanion) -> Vec<String> {
        companion.role_argv(
            "hand",
            [
                "--stdio".to_owned(),
                "--mount-root".to_owned(),
                "/mnt".to_owned(),
            ],
        )
    }

    pub(crate) fn matches_hand_command(&self, command: &pc::MaterializedCommand) -> bool {
        command.argv == Self::expected_hand_argv(&self.hand_companion)
            && command.cwd == pc::WorkspaceLayout::ROOT
            && command.stdio == pc::Stdio::Piped
    }

    pub(crate) async fn is_alive(&mut self) -> bool {
        use pc::ProcessHandle as _;
        match self.process.as_ref() {
            Some(process) => matches!(process.poll().await, Ok(None)),
            None => false,
        }
    }

    #[cfg(target_os = "linux")]
    pub(crate) fn into_parts(
        mut self,
    ) -> Option<(
        LocalProcess,
        awaken_local_process::ProcessExecutionIdentity,
        Box<dyn AgentChannel>,
    )> {
        let process = self.process.take()?;
        let channel = self.channel.take()?;
        Some((process, self.identity.clone(), channel))
    }

    #[cfg(not(target_os = "linux"))]
    pub(crate) fn into_parts(mut self) -> Option<(LocalProcess, Box<dyn AgentChannel>)> {
        let process = self.process.take()?;
        let channel = self.channel.take()?;
        Some((process, channel))
    }

    pub(crate) fn retire_sync(mut self) {
        if let Some(mut process) = self.process.take() {
            #[cfg(unix)]
            process.kill_and_reap_sync();
            drop(process);
        }
        drop(self.channel.take());
    }
}

impl Drop for PrewarmedNamespaceHand {
    fn drop(&mut self) {
        if let Some(mut process) = self.process.take() {
            #[cfg(unix)]
            process.kill_and_reap_sync();
            drop(process);
        }
        drop(self.channel.take());
    }
}

/// One checked-out warm slot whose empty `workspace/` and `outputs/` directories
/// are ready to be atomically renamed into the Session's fenced sandbox root.
pub(crate) struct CheckedOutWarmNamespace {
    pub(crate) dir: PathBuf,
    pub(crate) workspace_dir: PathBuf,
    pub(crate) outputs_dir: PathBuf,
    pub(crate) hand: Option<PrewarmedNamespaceHand>,
}

impl CheckedOutWarmNamespace {
    pub(crate) fn retire(mut self) {
        if let Some(hand) = self.hand.take() {
            hand.retire_sync();
        }
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

impl Drop for CheckedOutWarmNamespace {
    fn drop(&mut self) {
        if let Some(hand) = self.hand.take() {
            hand.retire_sync();
        }
        if self.dir.exists() {
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }
}

#[derive(Clone)]
struct WarmShapeTemplate {
    outputs_path: String,
    network: pc::NetworkPolicy,
    base_env: Vec<pc::EnvVar>,
}

impl WarmShapeTemplate {
    fn from_spec(spec: &pc::SandboxSpec) -> Self {
        Self {
            outputs_path: spec.outputs_path.clone(),
            network: spec.network.clone(),
            base_env: spec.env.clone(),
        }
    }
}

struct WarmNamespaceSlot {
    dir: Option<PathBuf>,
    workspace_dir: PathBuf,
    outputs_dir: PathBuf,
    created_at: Instant,
    hand: Option<PrewarmedNamespaceHand>,
}

impl WarmNamespaceSlot {
    fn retire(mut self) {
        if let Some(hand) = self.hand.take() {
            hand.retire_sync();
        }
        if let Some(dir) = self.dir.take() {
            let _ = std::fs::remove_dir_all(&dir);
        }
    }

    fn age_ms(&self, now: Instant) -> u64 {
        u64::try_from(now.saturating_duration_since(self.created_at).as_millis())
            .unwrap_or(u64::MAX)
    }

    fn into_checked_out(mut self) -> CheckedOutWarmNamespace {
        CheckedOutWarmNamespace {
            dir: self.dir.take().unwrap_or_default(),
            workspace_dir: std::mem::take(&mut self.workspace_dir),
            outputs_dir: std::mem::take(&mut self.outputs_dir),
            hand: self.hand.take(),
        }
    }
}

impl Drop for WarmNamespaceSlot {
    fn drop(&mut self) {
        if let Some(hand) = self.hand.take() {
            hand.retire_sync();
        }
        if let Some(dir) = self.dir.take()
            && dir.exists()
        {
            let _ = std::fs::remove_dir_all(&dir);
        }
    }
}

struct WarmShapeBucket {
    template: WarmShapeTemplate,
    target: usize,
    in_flight: usize,
    ready: VecDeque<WarmNamespaceSlot>,
    checked_out_total: u64,
}

impl WarmShapeBucket {
    fn new(template: WarmShapeTemplate, target: usize) -> Self {
        Self {
            template,
            target,
            in_flight: 0,
            ready: VecDeque::new(),
            checked_out_total: 0,
        }
    }
}

struct WarmNamespacePoolInner {
    base: PathBuf,
    hand_companion: crate::SandboxCompanion,
    inherit_agent_stderr: bool,
    incarnation: String,
    config: WarmNamespacePoolConfig,
    time_source: Arc<dyn MonotonicTimeSource>,
    shutting_down: AtomicBool,
    burst_until: InvariantLock<Option<Instant>>,
    delayed_replenish_scheduled: AtomicBool,
    buckets: InvariantLock<HashMap<pc::SandboxCapacityShapeId, WarmShapeBucket>>,
}

impl Drop for WarmNamespacePoolInner {
    fn drop(&mut self) {
        self.shutting_down.store(true, Ordering::Release);
        if let Ok(mut buckets) = self.buckets.lock() {
            for (_, bucket) in buckets.drain() {
                for slot in bucket.ready {
                    slot.retire();
                }
            }
        }
        let _ = std::fs::remove_dir(self.pool_root());
    }
}

impl WarmNamespacePoolInner {
    fn pool_root(&self) -> PathBuf {
        self.base.join(".warmpool")
    }

    fn next_warm_dir(&self) -> PathBuf {
        let seq = WARM_NS_SEQ.fetch_add(1, Ordering::Relaxed);
        self.pool_root()
            .join(format!("warm-{}-{seq}", self.incarnation))
    }

    fn idle_ttl_ms(&self) -> u64 {
        u64::try_from(self.config.idle_ttl.as_millis()).unwrap_or(u64::MAX)
    }

    fn totals_locked(
        buckets: &HashMap<pc::SandboxCapacityShapeId, WarmShapeBucket>,
    ) -> (usize, usize) {
        let mut total_ready = 0_usize;
        let mut total_in_flight = 0_usize;
        for bucket in buckets.values() {
            total_ready = total_ready.saturating_add(bucket.ready.len());
            total_in_flight = total_in_flight.saturating_add(bucket.in_flight);
        }
        (total_ready, total_in_flight)
    }

    async fn spawn_slot(
        &self,
        template: &WarmShapeTemplate,
    ) -> Result<WarmNamespaceSlot, pc::SandboxError> {
        #[cfg(not(target_os = "linux"))]
        {
            let _ = template;
            Err(pc::SandboxError::unsupported(
                "warm Bubblewrap pool requires Linux namespaces",
            ))
        }
        #[cfg(target_os = "linux")]
        {
            let dir = self.next_warm_dir();
            let workspace_dir = dir.join("workspace");
            let outputs_dir = dir.join("outputs");
            std::fs::create_dir_all(&workspace_dir)
                .map_err(|error| pc::SandboxError::backend("warm_pool_mkdir_workspace", error))?;
            if let Err(error) = std::fs::create_dir_all(&outputs_dir) {
                let _ = std::fs::remove_dir_all(&dir);
                return Err(pc::SandboxError::backend("warm_pool_mkdir_outputs", error));
            }

            let command_argv = PrewarmedNamespaceHand::expected_hand_argv(&self.hand_companion);
            let path_env: Vec<(String, String)> = template
                .base_env
                .iter()
                .filter_map(|var| {
                    if var.name == "PATH"
                        && let pc::EnvValue::Inline { value } = &var.value
                    {
                        Some((var.name.clone(), value.clone()))
                    } else {
                        None
                    }
                })
                .collect();
            let input = RenderInput {
                host_workspace: &workspace_dir,
                host_outputs: &outputs_dir,
                outputs_path: &template.outputs_path,
                mounts: &[],
                env: &path_env,
                network: &template.network,
                cwd: pc::WorkspaceLayout::ROOT,
                argv: &command_argv,
            };
            let argv = bubblewrap_argv(&input);
            let runtime_roots = super::projected_runtime_roots_for_command(input.env, input.argv);
            let (argv, pinned_roots) = {
                let mut argv = argv;
                let pinned = match process::pin_runtime_roots(&mut argv, &runtime_roots) {
                    Ok(pinned) => pinned,
                    Err(error) => {
                        let _ = std::fs::remove_dir_all(&dir);
                        return Err(error);
                    }
                };
                (argv, pinned)
            };
            let launcher = match awaken_local_process::resolve_operator_launcher(&argv[0]) {
                Ok(launcher) => launcher,
                Err(error) => {
                    let _ = std::fs::remove_dir_all(&dir);
                    return Err(error);
                }
            };
            let mut cmd = TokioCommand::new(launcher);
            let launch_info =
                match process::LaunchInfo::attach_with_pre_go_gate(&mut cmd, pinned_roots) {
                    Ok(info) => info,
                    Err(error) => {
                        let _ = std::fs::remove_dir_all(&dir);
                        return Err(error);
                    }
                };
            cmd.args(&argv[1..]);
            cmd.env_clear();
            crate::RuntimePathEnv::new(pc::WorkspaceLayout::ROOT, template.outputs_path.clone())
                .apply(&mut cmd);
            for var in &template.base_env {
                if let pc::EnvValue::Inline { value } = &var.value {
                    cmd.env(&var.name, value);
                }
            }
            let stderr = if self.inherit_agent_stderr {
                ProcStdio::inherit()
            } else {
                ProcStdio::null()
            };
            cmd.stdin(ProcStdio::piped())
                .stdout(ProcStdio::piped())
                .stderr(stderr);

            let mut pending = match launch_info.spawn(&mut cmd, "warm_pool_spawn") {
                Ok(pending) => pending,
                Err(error) => {
                    let _ = std::fs::remove_dir_all(&dir);
                    return Err(error);
                }
            };
            drop(cmd);
            let Some(stdin) = pending.take_stdin() else {
                drop(pending);
                let _ = std::fs::remove_dir_all(&dir);
                return Err(pc::SandboxError::backend(
                    "warm_pool_spawn",
                    "warm hand stdin was not piped",
                ));
            };
            let Some(stdout) = pending.take_stdout() else {
                drop(pending);
                let _ = std::fs::remove_dir_all(&dir);
                return Err(pc::SandboxError::backend(
                    "warm_pool_spawn",
                    "warm hand stdout was not piped",
                ));
            };
            let channel: Box<dyn AgentChannel> = Box::new(SplitChannel::new(stdout, stdin));
            let mut captured_identity = None;
            let process = match pending
                .bind_with_pre_go_record(|identity| {
                    captured_identity = Some(identity.clone());
                    Ok(())
                })
                .await
            {
                Ok(process) => process,
                Err(error) => {
                    let _ = std::fs::remove_dir_all(&dir);
                    return Err(error);
                }
            };
            let Some(identity) = captured_identity else {
                let mut process = process;
                process.kill_and_reap_sync();
                let _ = std::fs::remove_dir_all(&dir);
                return Err(pc::SandboxError::backend(
                    "warm_pool_spawn",
                    "pre-GO identity was not captured",
                ));
            };

            Ok(WarmNamespaceSlot {
                dir: Some(dir),
                workspace_dir,
                outputs_dir,
                created_at: self.time_source.current_instant(),
                hand: Some(PrewarmedNamespaceHand {
                    hand_companion: self.hand_companion.clone(),
                    process: Some(process),
                    identity,
                    channel: Some(channel),
                }),
            })
        }
    }

    fn reap_expired_locked(&self) -> Vec<WarmNamespaceSlot> {
        let idle_ttl_ms = self.idle_ttl_ms();
        if idle_ttl_ms == 0 {
            return Vec::new();
        }
        let now = self.time_source.current_instant();
        let Ok(mut buckets) = self.buckets.lock() else {
            return Vec::new();
        };
        let mut expired = Vec::new();
        for bucket in buckets.values_mut() {
            let mut kept = VecDeque::with_capacity(bucket.ready.len());
            while let Some(slot) = bucket.ready.pop_front() {
                if warm_slot_idle_reap_due(slot.age_ms(now), idle_ttl_ms) {
                    expired.push(slot);
                } else {
                    kept.push_back(slot);
                }
            }
            bucket.ready = kept;
        }
        expired
    }

    fn burst_is_active(&self) -> bool {
        if self.config.burst_cooldown.is_zero() {
            return false;
        }
        let Ok(guard) = self.burst_until.lock() else {
            return false;
        };
        guard.is_some_and(|until| self.time_source.current_instant() < until)
    }

    fn record_foreground_burst_miss(self: &Arc<Self>, shape_id: pc::SandboxCapacityShapeId) {
        if self.config.burst_cooldown.is_zero() || self.shutting_down.load(Ordering::Acquire) {
            return;
        }
        let deadline = self.time_source.current_instant() + self.config.burst_cooldown;
        if let Ok(mut guard) = self.burst_until.lock() {
            *guard = Some(match *guard {
                Some(existing) if existing > deadline => existing,
                _ => deadline,
            });
        }
        self.schedule_post_burst_replenish(shape_id);
    }

    fn schedule_post_burst_replenish(self: &Arc<Self>, shape_id: pc::SandboxCapacityShapeId) {
        if self.shutting_down.load(Ordering::Acquire) {
            return;
        }
        if tokio::runtime::Handle::try_current().is_err() {
            return;
        }
        if self
            .delayed_replenish_scheduled
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            return;
        }
        let weak = Arc::downgrade(self);
        tokio::spawn(async move {
            loop {
                let sleep_for = {
                    let Some(inner) = weak.upgrade() else {
                        return;
                    };
                    if inner.shutting_down.load(Ordering::Acquire) {
                        inner
                            .delayed_replenish_scheduled
                            .store(false, Ordering::Release);
                        return;
                    }
                    let until = inner.burst_until.lock().ok().and_then(|guard| *guard);
                    match until {
                        Some(deadline) => {
                            let now = inner.time_source.current_instant();
                            if deadline > now {
                                Some(deadline.saturating_duration_since(now))
                            } else {
                                None
                            }
                        }
                        None => None,
                    }
                };
                if let Some(delay) = sleep_for {
                    tokio::time::sleep(delay).await;
                    continue;
                }
                if let Some(inner) = weak.upgrade() {
                    inner
                        .delayed_replenish_scheduled
                        .store(false, Ordering::Release);
                    if !inner.shutting_down.load(Ordering::Acquire) {
                        let shapes: Vec<pc::SandboxCapacityShapeId> = inner
                            .buckets
                            .lock()
                            .map(|buckets| buckets.keys().cloned().collect())
                            .unwrap_or_else(|_| vec![shape_id.clone()]);
                        for shape in shapes {
                            inner.spawn_replenish(shape);
                        }
                    }
                }
                break;
            }
        });
    }

    fn spawn_replenish(self: &Arc<Self>, shape_id: pc::SandboxCapacityShapeId) {
        if self.shutting_down.load(Ordering::Acquire) {
            return;
        }
        if self.burst_is_active() {
            self.schedule_post_burst_replenish(shape_id);
            return;
        }
        let max_inflight = self.config.max_replenish_inflight.max(1);
        let reserved = {
            let Ok(mut buckets) = self.buckets.lock() else {
                return;
            };
            let (total_ready, total_in_flight) = Self::totals_locked(&buckets);
            let Some(bucket) = buckets.get_mut(&shape_id) else {
                return;
            };
            if !warm_pool_can_spawn_replenish(
                self.shutting_down.load(Ordering::Acquire),
                false,
                bucket.ready.len(),
                bucket.in_flight,
                bucket.target,
                total_ready,
                total_in_flight,
                self.config.total_cap,
                max_inflight,
            ) {
                return;
            }
            bucket.in_flight = bucket.in_flight.saturating_add(1);
            bucket.template.clone()
        };
        let inner = Arc::clone(self);
        tokio::spawn(async move {
            let result = inner.spawn_slot(&reserved).await;
            let mut excess_slot = None;
            let mut spawn_another = false;
            let burst_active = inner.burst_is_active();
            if let Ok(mut buckets) = inner.buckets.lock() {
                let (total_ready, total_in_flight) = Self::totals_locked(&buckets);
                if let Some(bucket) = buckets.get_mut(&shape_id) {
                    bucket.in_flight = bucket.in_flight.saturating_sub(1);
                    if let Ok(slot) = result {
                        let still_fits = !inner.shutting_down.load(Ordering::Acquire)
                            && bucket.ready.len() < bucket.target
                            && total_ready < inner.config.total_cap;
                        if still_fits {
                            bucket.ready.push_back(slot);
                            spawn_another = warm_pool_can_spawn_replenish(
                                inner.shutting_down.load(Ordering::Acquire),
                                burst_active,
                                bucket.ready.len(),
                                bucket.in_flight,
                                bucket.target,
                                total_ready.saturating_add(1),
                                total_in_flight.saturating_sub(1),
                                inner.config.total_cap,
                                max_inflight,
                            );
                        } else {
                            excess_slot = Some(slot);
                        }
                    }
                } else if let Ok(slot) = result {
                    excess_slot = Some(slot);
                }
            } else if let Ok(slot) = result {
                excess_slot = Some(slot);
            }
            if let Some(slot) = excess_slot {
                slot.retire();
            }
            if spawn_another {
                inner.spawn_replenish(shape_id);
            } else if burst_active {
                inner.schedule_post_burst_replenish(shape_id);
            }
        });
    }
}

/// Pre-warmed Bubblewrap namespace sandbox pool implementing [`pc::SandboxCapacity`].
#[derive(Clone)]
pub struct WarmNamespacePool {
    inner: Arc<WarmNamespacePoolInner>,
}

impl WarmNamespacePool {
    /// Construct a new warm Bubblewrap pool under `base` and spawn its background
    /// idle-reaper task when `config.idle_ttl` is non-zero.
    #[must_use]
    pub fn new(
        base: impl Into<PathBuf>,
        hand_bin: impl Into<String>,
        inherit_agent_stderr: bool,
        config: WarmNamespacePoolConfig,
    ) -> Self {
        Self::with_companion(
            base,
            crate::SandboxCompanion::standalone(hand_bin.into()),
            inherit_agent_stderr,
            config,
        )
    }

    /// Construct a new warm Bubblewrap pool using a typed [`crate::SandboxCompanion`]
    /// (standalone `awaken-sandbox` or embedded `awaken __sandbox`).
    #[must_use]
    pub fn with_companion(
        base: impl Into<PathBuf>,
        hand_companion: crate::SandboxCompanion,
        inherit_agent_stderr: bool,
        config: WarmNamespacePoolConfig,
    ) -> Self {
        Self::new_with_time_source(
            base,
            hand_companion,
            inherit_agent_stderr,
            config,
            Arc::new(MonoInstantSource),
            true,
        )
    }

    /// Construct a pool backed by an explicit monotonic time source without
    /// spawning the wall-clock background reaper task, enabling 0ms deterministic
    /// TTL/cooldown verification under tests.
    #[cfg(test)]
    fn with_time_source(
        base: impl Into<PathBuf>,
        hand_bin: impl Into<String>,
        inherit_agent_stderr: bool,
        config: WarmNamespacePoolConfig,
        time_source: Arc<dyn MonotonicTimeSource>,
    ) -> Self {
        Self::new_with_time_source(
            base,
            crate::SandboxCompanion::standalone(hand_bin.into()),
            inherit_agent_stderr,
            config,
            time_source,
            false,
        )
    }

    fn new_with_time_source(
        base: impl Into<PathBuf>,
        hand_companion: crate::SandboxCompanion,
        inherit_agent_stderr: bool,
        config: WarmNamespacePoolConfig,
        time_source: Arc<dyn MonotonicTimeSource>,
        spawn_reaper: bool,
    ) -> Self {
        let instance_id = WARM_POOL_INSTANCE_SEQ.fetch_add(1, Ordering::Relaxed);
        let incarnation = format!("p{}-i{instance_id}", std::process::id());
        let inner = Arc::new(WarmNamespacePoolInner {
            base: base.into(),
            hand_companion,
            inherit_agent_stderr,
            incarnation,
            config,
            time_source,
            shutting_down: AtomicBool::new(false),
            burst_until: InvariantLock::new(None),
            delayed_replenish_scheduled: AtomicBool::new(false),
            buckets: InvariantLock::new(HashMap::new()),
        });
        if spawn_reaper {
            Self::spawn_idle_reaper(Arc::downgrade(&inner));
        }
        Self { inner }
    }

    fn spawn_idle_reaper(weak: Weak<WarmNamespacePoolInner>) {
        let Some(inner) = weak.upgrade() else {
            return;
        };
        let ttl = inner.config.idle_ttl;
        if ttl.is_zero() {
            return;
        }
        let interval = (ttl / 4).clamp(Duration::from_millis(50), Duration::from_secs(5));
        drop(inner);
        if tokio::runtime::Handle::try_current().is_err() {
            return;
        }
        tokio::spawn(async move {
            loop {
                tokio::time::sleep(interval).await;
                let Some(inner) = weak.upgrade() else {
                    break;
                };
                if inner.shutting_down.load(Ordering::Acquire) {
                    break;
                }
                let expired = inner.reap_expired_locked();
                for slot in expired {
                    slot.retire();
                }
            }
        });
    }

    /// Pool configuration snapshot.
    #[must_use]
    pub fn config(&self) -> WarmNamespacePoolConfig {
        self.inner.config
    }

    /// Opportunistically register and begin background warming for `spec` using
    /// `config.per_shape_target` (useful in All-in-One mode so the second Session
    /// onwards hits warm capacity even without an external catalog prewarm call).
    pub fn ensure_auto_warm(&self, spec: &pc::SandboxSpec) {
        if self.inner.config.per_shape_target == 0
            || self.inner.shutting_down.load(Ordering::Acquire)
        {
            return;
        }
        let Some(shape_id) = poolable_namespace_shape(spec) else {
            return;
        };
        let target = self
            .inner
            .config
            .per_shape_target
            .min(self.inner.config.total_cap);
        if let Ok(mut buckets) = self.inner.buckets.lock() {
            let bucket = buckets.entry(shape_id.clone()).or_insert_with(|| {
                WarmShapeBucket::new(WarmShapeTemplate::from_spec(spec), target)
            });
            if bucket.target == 0 {
                bucket.target = target;
            }
        }
        self.inner.spawn_replenish(shape_id);
    }

    /// Atomically check out at most one live, non-expired pre-warmed slot for `spec`
    /// and trigger background replenishment back to the shape's target.
    pub(crate) async fn try_checkout(
        &self,
        spec: &pc::SandboxSpec,
    ) -> Option<CheckedOutWarmNamespace> {
        if self.inner.shutting_down.load(Ordering::Acquire) {
            return None;
        }
        let shape_id = poolable_namespace_shape(spec)?;
        let idle_ttl_ms = self.inner.idle_ttl_ms();

        loop {
            let popped = {
                let Ok(mut buckets) = self.inner.buckets.lock() else {
                    return None;
                };
                buckets.get_mut(&shape_id).and_then(|bucket| {
                    let (next_ready, next_total) = warm_pool_checkout_transition(
                        bucket.ready.len(),
                        bucket.checked_out_total,
                    )?;
                    let slot = bucket.ready.pop_front()?;
                    debug_assert_eq!(bucket.ready.len(), next_ready);
                    bucket.checked_out_total = next_total;
                    Some(slot)
                })
            };
            let Some(mut popped) = popped else {
                // Foreground warm-pool miss -> caller will fall back to cold fork.
                // Pause background replenishment briefly so foreground burst gets
                // full CPU/namespace-fork throughput, then refill smoothly.
                self.inner.record_foreground_burst_miss(shape_id);
                return None;
            };

            let expired = warm_slot_idle_reap_due(
                popped.age_ms(self.inner.time_source.current_instant()),
                idle_ttl_ms,
            );
            let alive = if expired {
                false
            } else if let Some(hand) = popped.hand.as_mut() {
                hand.is_alive().await
            } else {
                false
            };
            if matches!(
                warm_slot_checkout_decision(expired, alive, true, true),
                WarmSlotDecision::Admit
            ) {
                self.inner.spawn_replenish(shape_id);
                return Some(popped.into_checked_out());
            }
            popped.retire();
        }
    }

    /// Manually trigger one idle-reap sweep (primarily for deterministic testing).
    #[cfg(test)]
    pub(crate) fn reap_expired_now(&self) -> usize {
        let expired = self.inner.reap_expired_locked();
        let count = expired.len();
        for slot in expired {
            slot.retire();
        }
        count
    }
}

#[async_trait]
impl pc::SandboxCapacity for WarmNamespacePool {
    async fn prewarm_to(
        &self,
        spec: &pc::SandboxSpec,
        target: usize,
    ) -> Result<usize, pc::SandboxError> {
        if self.inner.shutting_down.load(Ordering::Acquire) {
            return Ok(0);
        }
        let Some(shape_id) = poolable_namespace_shape(spec) else {
            return Ok(0);
        };
        let bounded_target = target.min(self.inner.config.total_cap);
        let to_spawn = {
            let mut buckets = self
                .inner
                .buckets
                .lock()
                .map_err(|e| pc::SandboxError::backend("warm_pool_lock", e))?;
            let (total_ready, total_in_flight) = WarmNamespacePoolInner::totals_locked(&buckets);
            let bucket = buckets.entry(shape_id.clone()).or_insert_with(|| {
                WarmShapeBucket::new(WarmShapeTemplate::from_spec(spec), bounded_target)
            });
            bucket.target = bounded_target;
            let mut needed = 0_usize;
            while warm_pool_can_admit_slot(
                self.inner.shutting_down.load(Ordering::Acquire),
                bucket.ready.len(),
                bucket.in_flight.saturating_add(needed),
                bounded_target,
                total_ready,
                total_in_flight.saturating_add(needed),
                self.inner.config.total_cap,
            ) {
                needed += 1;
            }
            bucket.in_flight = bucket.in_flight.saturating_add(needed);
            needed
        };

        let template = WarmShapeTemplate::from_spec(spec);
        let mut first_error = None;
        for _ in 0..to_spawn {
            let result = self.inner.spawn_slot(&template).await;
            let mut excess = None;
            if let Ok(mut buckets) = self.inner.buckets.lock() {
                let (total_ready, _) = WarmNamespacePoolInner::totals_locked(&buckets);
                if let Some(bucket) = buckets.get_mut(&shape_id) {
                    bucket.in_flight = bucket.in_flight.saturating_sub(1);
                    match result {
                        Ok(slot) => {
                            if !self.inner.shutting_down.load(Ordering::Acquire)
                                && bucket.ready.len() < bucket.target
                                && total_ready < self.inner.config.total_cap
                            {
                                bucket.ready.push_back(slot);
                            } else {
                                excess = Some(slot);
                            }
                        }
                        Err(error) => {
                            if first_error.is_none() {
                                first_error = Some(error);
                            }
                        }
                    }
                } else if let Ok(slot) = result {
                    excess = Some(slot);
                }
            } else if let Ok(slot) = result {
                excess = Some(slot);
            }
            if let Some(slot) = excess {
                slot.retire();
            }
        }
        let ready = self.ready_capacity(spec);
        if ready == 0
            && to_spawn > 0
            && let Some(error) = first_error
        {
            return Err(error);
        }
        Ok(ready)
    }

    fn ready_capacity(&self, spec: &pc::SandboxSpec) -> usize {
        if self.inner.shutting_down.load(Ordering::Acquire) {
            return 0;
        }
        let Some(shape_id) = poolable_namespace_shape(spec) else {
            return 0;
        };
        let idle_ttl_ms = self.inner.idle_ttl_ms();
        let now = self.inner.time_source.current_instant();
        let Ok(buckets) = self.inner.buckets.lock() else {
            return 0;
        };
        let Some(bucket) = buckets.get(&shape_id) else {
            return 0;
        };
        bucket
            .ready
            .iter()
            .filter(|slot| !warm_slot_idle_reap_due(slot.age_ms(now), idle_ttl_ms))
            .count()
    }

    async fn discard_shape(&self, spec: &pc::SandboxSpec) {
        let Some(shape_id) = poolable_namespace_shape(spec) else {
            return;
        };
        let removed = {
            let Ok(mut buckets) = self.inner.buckets.lock() else {
                return;
            };
            buckets.remove(&shape_id)
        };
        if let Some(bucket) = removed {
            for slot in bucket.ready {
                slot.retire();
            }
        }
    }

    async fn shutdown_capacity(&self) {
        self.inner.shutting_down.store(true, Ordering::Release);
        let drained: Vec<WarmNamespaceSlot> = {
            let Ok(mut buckets) = self.inner.buckets.lock() else {
                return;
            };
            buckets
                .drain()
                .flat_map(|(_, bucket)| bucket.ready.into_iter())
                .collect()
        };
        for slot in drained {
            slot.retire();
        }
        let _ = std::fs::remove_dir(self.inner.pool_root());
    }
}

#[cfg(kani)]
mod kani_proofs {
    use super::*;

    /// @obligation sandbox.local_process_spawn_policy_and_waiter_lock_ownership_are_preserved
    #[kani::proof]
    fn warm_pool_never_exceeds_per_shape_or_global_cap() {
        let shutting_down: bool = kani::any();
        let shape_ready: usize = kani::any();
        let shape_in_flight: usize = kani::any();
        let shape_target: usize = kani::any();
        let total_ready: usize = kani::any();
        let total_in_flight: usize = kani::any();
        let total_cap: usize = kani::any();

        let admit = warm_pool_can_admit_slot(
            shutting_down,
            shape_ready,
            shape_in_flight,
            shape_target,
            total_ready,
            total_in_flight,
            total_cap,
        );

        if admit {
            assert!(!shutting_down);
            assert!(shape_target > 0);
            assert!(total_cap > 0);
            assert!(shape_ready.saturating_add(shape_in_flight) < shape_target);
            assert!(total_ready.saturating_add(total_in_flight) < total_cap);
            assert!(
                shape_ready
                    .saturating_add(shape_in_flight)
                    .saturating_add(1)
                    <= shape_target
            );
            assert!(
                total_ready
                    .saturating_add(total_in_flight)
                    .saturating_add(1)
                    <= total_cap
            );
        }
        if shutting_down || shape_target == 0 || total_cap == 0 {
            assert!(!admit);
        }
    }

    /// @obligation sandbox.admission_never_weakens_isolation
    #[kani::proof]
    fn warm_slot_checkout_rejects_expired_dead_mounted_or_mismatched_command() {
        let is_expired: bool = kani::any();
        let process_alive: bool = kani::any();
        let layout_empty: bool = kani::any();
        let command_matches: bool = kani::any();

        let decision =
            warm_slot_checkout_decision(is_expired, process_alive, layout_empty, command_matches);
        let expected_admit = !is_expired && process_alive && layout_empty && command_matches;
        assert_eq!(decision == WarmSlotDecision::Admit, expected_admit);
        if is_expired || !process_alive || !layout_empty || !command_matches {
            assert_eq!(decision, WarmSlotDecision::RetireAndFallback);
        }
    }

    /// @obligation sandbox.local_instance_recovery_requires_exclusive_lock_and_quiescence
    #[kani::proof]
    fn warm_slot_idle_reap_respects_zero_disable_and_exact_horizon() {
        let age_ms: u64 = kani::any();
        let idle_ttl_ms: u64 = kani::any();

        let due = warm_slot_idle_reap_due(age_ms, idle_ttl_ms);
        if idle_ttl_ms == 0 {
            assert!(!due);
        } else {
            assert_eq!(due, age_ms >= idle_ttl_ms);
        }
    }

    /// @obligation sandbox.local_process_spawn_policy_and_waiter_lock_ownership_are_preserved
    #[kani::proof]
    fn warm_pool_checkout_conserves_slot_count_without_double_lease() {
        let ready: usize = kani::any();
        let checked_out_total: u64 = kani::any();

        match warm_pool_checkout_transition(ready, checked_out_total) {
            Some((next_ready, next_total)) => {
                assert!(ready > 0);
                assert_eq!(next_ready + 1, ready);
                if checked_out_total < u64::MAX {
                    assert_eq!(next_total, checked_out_total + 1);
                } else {
                    assert_eq!(next_total, u64::MAX);
                }
            }
            None => {
                assert_eq!(ready, 0);
            }
        }
    }

    /// @obligation sandbox.local_process_spawn_policy_and_waiter_lock_ownership_are_preserved
    #[kani::proof]
    fn warm_pool_replenish_respects_inflight_cap_and_burst_throttle() {
        let shutting_down: bool = kani::any();
        let burst_active: bool = kani::any();
        let shape_ready: usize = kani::any();
        let shape_in_flight: usize = kani::any();
        let shape_target: usize = kani::any();
        let total_ready: usize = kani::any();
        let total_in_flight: usize = kani::any();
        let total_cap: usize = kani::any();
        let max_replenish_inflight: usize = kani::any();

        let spawn = warm_pool_can_spawn_replenish(
            shutting_down,
            burst_active,
            shape_ready,
            shape_in_flight,
            shape_target,
            total_ready,
            total_in_flight,
            total_cap,
            max_replenish_inflight,
        );

        if burst_active
            || shutting_down
            || max_replenish_inflight == 0
            || total_in_flight >= max_replenish_inflight
        {
            assert!(!spawn);
        }
        if spawn {
            assert!(!burst_active);
            assert!(total_in_flight < max_replenish_inflight);
            assert!(total_in_flight.saturating_add(1) <= max_replenish_inflight);
            assert!(warm_pool_can_admit_slot(
                shutting_down,
                shape_ready,
                shape_in_flight,
                shape_target,
                total_ready,
                total_in_flight,
                total_cap,
            ));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use pc::SandboxCapacity as _;

    fn base_spec(scope: &str, continuity: pc::FilesystemContinuity) -> pc::SandboxSpec {
        pc::SandboxSpec {
            process_tree_supervision: false,
            scope: scope.into(),
            isolation: pc::IsolationClass::Namespace,
            mounts: Vec::new(),
            env: Vec::new(),
            packages: Default::default(),
            network: pc::NetworkPolicy::None,
            outputs_path: pc::WorkspaceLayout::OUTPUTS_ROOT.into(),
            requests: Default::default(),
            limits: Default::default(),
            filesystem_continuity: continuity,
            lease_ttl_secs: None,
            control_services: Default::default(),
            environment: None,
            command: Vec::new(),
            deny_tool_egress: false,
        }
    }

    #[test]
    fn poolable_shape_decision_table() {
        // S1: mount-less Ephemeral -> poolable
        let ephem = base_spec("s1", pc::FilesystemContinuity::Ephemeral);
        let ephem_id = poolable_namespace_shape(&ephem).expect("ephemeral poolable");

        // S2: mount-less Retained -> poolable and distinct shape from Ephemeral
        let retained = base_spec("s2", pc::FilesystemContinuity::Retained);
        let retained_id = poolable_namespace_shape(&retained).expect("retained poolable");
        assert_ne!(ephem_id, retained_id);

        // S3: different scopes with same shape share the exact shape ID
        let retained_2 = base_spec("s3", pc::FilesystemContinuity::Retained);
        assert_eq!(poolable_namespace_shape(&retained_2), Some(retained_id));

        // S4: any mount disqualifies pooling
        let mut mounted = base_spec("s4", pc::FilesystemContinuity::Ephemeral);
        mounted.mounts.push(pc::MountRequirement {
            mount_id: "m1".into(),
            source: pc::MountSource::Inline {
                contents: "data".into(),
            },
            mount_path: "/input".into(),
            access: pc::MountAccess::ReadOnly,
            lifetime: pc::MountLifetime::PerRun,
            required: true,
        });
        assert_eq!(poolable_namespace_shape(&mounted), None);

        // S5: any control_services disqualifies pooling
        let mut ctrl = base_spec("s5", pc::FilesystemContinuity::Ephemeral);
        ctrl.control_services
            .insert(awaken_sandbox_control::SandboxControlServiceKind::RepositoryGitCredential);
        assert_eq!(poolable_namespace_shape(&ctrl), None);

        // S6: NetworkPolicy::Allowlist disqualifies pooling
        let mut allowlist = base_spec("s6", pc::FilesystemContinuity::Ephemeral);
        allowlist.network = pc::NetworkPolicy::Allowlist {
            hosts: vec!["example.com".into()],
        };
        assert_eq!(poolable_namespace_shape(&allowlist), None);
    }

    #[test]
    fn warm_pool_admission_and_checkout_decision_tables() {
        // Exhaustive 16-row truth table for warm_slot_checkout_decision
        for is_expired in [false, true] {
            for process_alive in [false, true] {
                for layout_empty in [false, true] {
                    for command_matches in [false, true] {
                        let got = warm_slot_checkout_decision(
                            is_expired,
                            process_alive,
                            layout_empty,
                            command_matches,
                        );
                        let expected =
                            if !is_expired && process_alive && layout_empty && command_matches {
                                WarmSlotDecision::Admit
                            } else {
                                WarmSlotDecision::RetireAndFallback
                            };
                        assert_eq!(got, expected);
                    }
                }
            }
        }

        // Idle reap boundary cases
        assert!(!warm_slot_idle_reap_due(0, 0));
        assert!(!warm_slot_idle_reap_due(u64::MAX, 0));
        assert!(!warm_slot_idle_reap_due(99, 100));
        assert!(warm_slot_idle_reap_due(100, 100));
        assert!(warm_slot_idle_reap_due(101, 100));

        // Capacity bounds
        assert!(!warm_pool_can_admit_slot(true, 0, 0, 4, 0, 0, 16));
        assert!(!warm_pool_can_admit_slot(false, 0, 0, 0, 0, 0, 16));
        assert!(!warm_pool_can_admit_slot(false, 2, 0, 2, 2, 0, 16));
        assert!(!warm_pool_can_admit_slot(false, 1, 1, 2, 2, 0, 16));
        assert!(!warm_pool_can_admit_slot(false, 0, 0, 4, 8, 0, 8));
        assert!(warm_pool_can_admit_slot(false, 1, 0, 2, 7, 0, 8));
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn real_bwrap_warm_pool_checkout_rename_idle_reap_and_shutdown() {
        use tokio::io::{AsyncBufReadExt as _, AsyncWriteExt as _, BufReader};

        if !super::super::run_os_native_probe().await {
            eprintln!("skipping real bwrap warm pool test: bwrap unavailable");
            return;
        }
        let tmp = tempfile::tempdir().expect("tempdir");
        let stub_bin = tmp.path().join("fake-hand.sh");
        let out_file = format!("{}/reply.txt", pc::WorkspaceLayout::OUTPUTS_ROOT);
        std::fs::write(
            &stub_bin,
            format!(
                "#!/bin/sh\nwhile IFS= read -r line; do\n  if [ \"$line\" = \"CHECK\" ]; then\n    printf 'FROM_BWRAP\\n' > {out_file}\n    cat /workspace/probe.txt\n  fi\ndone\n"
            ),
        )
        .expect("write stub hand");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            std::fs::set_permissions(&stub_bin, std::fs::Permissions::from_mode(0o755))
                .expect("chmod stub hand");
        }
        let base = tmp.path().join("sandboxes");
        std::fs::create_dir_all(&base).expect("create base");

        let pool = Arc::new(WarmNamespacePool::new(
            &base,
            stub_bin.to_string_lossy().into_owned(),
            false,
            WarmNamespacePoolConfig {
                per_shape_target: 2,
                total_cap: 4,
                // Keep checkout/inode/discard checks decoupled from wall-clock
                // jitter under heavy parallel `llvm-cov` instrumentation; the
                // short-TTL idle-reap path is exercised on an isolated pool
                // immediately below.
                idle_ttl: Duration::from_secs(30),
                ..WarmNamespacePoolConfig::default()
            },
        ));
        let spec_a = base_spec("sess-a", pc::FilesystemContinuity::Retained);
        let spec_b = base_spec("sess-b", pc::FilesystemContinuity::Ephemeral);

        // 1. Prewarm shape A to 2 and shape B to 1.
        assert_eq!(pool.prewarm_to(&spec_a, 2).await.expect("prewarm A"), 2);
        assert_eq!(pool.ready_capacity(&spec_a), 2);
        assert_eq!(pool.prewarm_to(&spec_b, 1).await.expect("prewarm B"), 1);
        assert_eq!(pool.ready_capacity(&spec_b), 1);

        // 2. Create Session A through NamespaceProvider wired with the warm pool.
        let provider = super::super::NamespaceProvider::new(&base).with_warm_pool(pool.clone());
        let sandbox_a = provider
            .create_sandbox(&spec_a)
            .await
            .expect("create sandbox A from warm pool");
        assert!(
            sandbox_a.has_prewarmed_hand().await,
            "checked-out sandbox must carry prewarmed hand"
        );

        // Write file on host into Session A's workspace AFTER rename — proves
        // Linux bind mount followed directory inode seamlessly into running bwrap!
        std::fs::write(
            sandbox_a.host_workspace().join("probe.txt"),
            "HELLO_INODE\n",
        )
        .expect("write host probe");

        let hand_cmd = pc::Command {
            argv: vec![
                stub_bin.to_string_lossy().into_owned(),
                "hand".into(),
                "--stdio".into(),
                "--mount-root".into(),
                "/mnt".into(),
            ],
            cwd: pc::WorkspaceLayout::ROOT.into(),
            env: Vec::new(),
            stdio: pc::Stdio::Piped,
        };
        let (proc_a, mut chan_a) = sandbox_a
            .spawn_agent(hand_cmd)
            .await
            .expect("instant prewarmed handoff");
        assert!(
            !sandbox_a.has_prewarmed_hand().await,
            "prewarmed hand is consumed once"
        );

        chan_a.write_all(b"CHECK\n").await.expect("send CHECK");
        chan_a.flush().await.expect("flush CHECK");
        let mut reader = BufReader::new(chan_a);
        let mut reply = String::new();
        tokio::time::timeout(Duration::from_secs(3), reader.read_line(&mut reply))
            .await
            .expect("read timeout")
            .expect("read io");
        assert_eq!(reply.trim(), "HELLO_INODE");
        assert_eq!(
            std::fs::read_to_string(sandbox_a.host_outputs().join("reply.txt"))
                .expect("read output")
                .trim(),
            "FROM_BWRAP"
        );

        // 3. discard_shape(A) clears unused shape A slots without disturbing active Session A or shape B.
        pool.discard_shape(&spec_a).await;
        assert_eq!(pool.ready_capacity(&spec_a), 0);
        assert_eq!(pool.ready_capacity(&spec_b), 1);
        assert!(matches!(proc_a.poll().await, Ok(None)));

        // 4. Idle reap automatically evicts expired slots on an isolated short-TTL
        //    pool without racing steps 1-3 under instrumented/loaded CI runners.
        let reap_base = tmp.path().join("sandboxes-reap");
        std::fs::create_dir_all(&reap_base).expect("create reap base");
        let reap_pool = Arc::new(WarmNamespacePool::new(
            &reap_base,
            stub_bin.to_string_lossy().into_owned(),
            false,
            WarmNamespacePoolConfig {
                per_shape_target: 1,
                total_cap: 2,
                // awaken-allow(short-ttl): isolated reap-only pool decoupled from checkout assertions
                idle_ttl: Duration::from_millis(250),
                ..WarmNamespacePoolConfig::default()
            },
        ));
        assert_eq!(
            reap_pool
                .prewarm_to(&spec_b, 1)
                .await
                .expect("prewarm reap B"),
            1
        );
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        while reap_pool.ready_capacity(&spec_b) > 0 && tokio::time::Instant::now() < deadline {
            // awaken-allow(wait): real wall-clock idle_ttl (250ms) expiration poll for warm bwrap slots
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        assert_eq!(reap_pool.ready_capacity(&spec_b), 0);
        let _ = reap_pool.reap_expired_now();
        reap_pool.shutdown_capacity().await;

        // 5. Shutdown stops replenishment and drains cleanly.
        pool.shutdown_capacity().await;
        assert_eq!(pool.prewarm_to(&spec_a, 2).await.expect("post-shutdown"), 0);

        let _ = proc_a.signal(pc::Signal::Kill).await;
        let _ = tokio::time::timeout(Duration::from_secs(2), proc_a.wait()).await;
        sandbox_a.dispose().await.expect("dispose A");
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn real_bwrap_warm_pool_retires_prewarmed_hand_on_non_matching_command() {
        use tokio::io::{AsyncBufReadExt as _, BufReader};

        if !super::super::run_os_native_probe().await {
            eprintln!("skipping real bwrap fallback test: bwrap unavailable");
            return;
        }
        let tmp = tempfile::tempdir().expect("tempdir");
        let stub_bin = tmp.path().join("fake-hand.sh");
        std::fs::write(&stub_bin, "#!/bin/sh\nsleep 30\n").expect("write stub");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            std::fs::set_permissions(&stub_bin, std::fs::Permissions::from_mode(0o755))
                .expect("chmod");
        }
        let base = tmp.path().join("sandboxes");
        std::fs::create_dir_all(&base).expect("create base");

        let pool = Arc::new(WarmNamespacePool::new(
            &base,
            stub_bin.to_string_lossy().into_owned(),
            false,
            WarmNamespacePoolConfig {
                per_shape_target: 1,
                total_cap: 2,
                idle_ttl: Duration::from_secs(30),
                ..WarmNamespacePoolConfig::default()
            },
        ));
        let spec = base_spec("sess-fallback", pc::FilesystemContinuity::Retained);
        assert_eq!(pool.prewarm_to(&spec, 1).await.expect("prewarm"), 1);

        let provider = super::super::NamespaceProvider::new(&base).with_warm_pool(pool.clone());
        let sandbox = provider
            .create_sandbox(&spec)
            .await
            .expect("create sandbox");
        assert!(sandbox.has_prewarmed_hand().await);

        // Request a DIFFERENT command (not the pre-warmed Hand): the pre-warmed
        // bwrap process must be retired cleanly and cold bwrap must run `/bin/sh`.
        let other_cmd = pc::Command {
            argv: vec!["/bin/sh".into(), "-c".into(), "echo FALLBACK_OK".into()],
            cwd: pc::WorkspaceLayout::ROOT.into(),
            env: Vec::new(),
            stdio: pc::Stdio::Piped,
        };
        let (proc_h, chan) = sandbox
            .spawn_agent(other_cmd)
            .await
            .expect("fallback spawn");
        assert!(!sandbox.has_prewarmed_hand().await);
        let mut reader = BufReader::new(chan);
        let mut line = String::new();
        tokio::time::timeout(Duration::from_secs(3), reader.read_line(&mut line))
            .await
            .expect("read timeout")
            .expect("read io");
        assert_eq!(line.trim(), "FALLBACK_OK");
        let _ = tokio::time::timeout(Duration::from_secs(2), proc_h.wait()).await;

        pool.shutdown_capacity().await;
        sandbox.dispose().await.expect("dispose");
    }

    #[test]
    fn warm_pool_paced_replenish_decision_table() {
        // Normal replenish admitted under inflight cap.
        assert!(warm_pool_can_spawn_replenish(
            false, false, 0, 1, 8, 0, 1, 16, 2
        ));
        // At inflight cap -> blocked.
        assert!(!warm_pool_can_spawn_replenish(
            false, false, 0, 2, 8, 0, 2, 16, 2
        ));
        // Burst active -> blocked even with 0 in-flight.
        assert!(!warm_pool_can_spawn_replenish(
            false, true, 0, 0, 8, 0, 0, 16, 2
        ));
        // Shutting down -> blocked.
        assert!(!warm_pool_can_spawn_replenish(
            true, false, 0, 0, 8, 0, 0, 16, 2
        ));
        // Zero inflight cap -> blocked.
        assert!(!warm_pool_can_spawn_replenish(
            false, false, 0, 0, 8, 0, 0, 16, 0
        ));
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn real_bwrap_warm_pool_throttles_replenish_during_burst_then_refills() {
        if !super::super::run_os_native_probe().await {
            eprintln!("skipping real bwrap burst-throttle test: bwrap unavailable");
            return;
        }
        let tmp = tempfile::tempdir().expect("tempdir");
        let stub_bin = tmp.path().join("fake-hand.sh");
        std::fs::write(&stub_bin, "#!/bin/sh\nsleep 30\n").expect("write stub");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            std::fs::set_permissions(&stub_bin, std::fs::Permissions::from_mode(0o755))
                .expect("chmod");
        }
        let base = tmp.path().join("sandboxes");
        std::fs::create_dir_all(&base).expect("create base");

        let pool = Arc::new(WarmNamespacePool::new(
            &base,
            stub_bin.to_string_lossy().into_owned(),
            false,
            WarmNamespacePoolConfig {
                per_shape_target: 2,
                total_cap: 4,
                idle_ttl: Duration::from_secs(30),
                max_replenish_inflight: 1,
                burst_cooldown: Duration::from_millis(200),
            },
        ));
        let spec = base_spec("sess-burst", pc::FilesystemContinuity::Retained);

        // Register shape with 0 ready slots, then simulate a foreground miss.
        // Miss activates burst cooldown -> ready capacity stays 0 during window,
        // then delayed refill automatically populates to target=2 after cooldown.
        assert!(pool.try_checkout(&spec).await.is_none());
        pool.ensure_auto_warm(&spec);
        // Immediately during burst cooldown, replenish is deferred.
        assert_eq!(pool.ready_capacity(&spec), 0);

        // Wait past burst cooldown + spawn latency -> pool refills to target=2.
        // awaken-allow(wait): real wall-clock burst_cooldown (200ms) + OS bwrap spawn refill test
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline && pool.ready_capacity(&spec) < 2 {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        assert_eq!(
            pool.ready_capacity(&spec),
            2,
            "pool must automatically refill to per_shape_target after burst cooldown"
        );
        pool.shutdown_capacity().await;
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn real_bwrap_warm_pool_abrupt_drop_and_churn_leak_zero_processes_dirs_or_fds() {
        if !super::super::run_os_native_probe().await {
            eprintln!("skipping real bwrap resource-leak test: bwrap unavailable");
            return;
        }
        let open_fd_count = || -> usize {
            std::fs::read_dir("/proc/self/fd")
                .map(|entries| entries.count())
                .unwrap_or(0)
        };
        let tmp = tempfile::tempdir().expect("tempdir");
        let stub_bin = tmp.path().join("fake-hand.sh");
        std::fs::write(&stub_bin, "#!/bin/sh\nsleep 30\n").expect("write stub");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            std::fs::set_permissions(&stub_bin, std::fs::Permissions::from_mode(0o755))
                .expect("chmod");
        }
        let base = tmp.path().join("sandboxes");
        std::fs::create_dir_all(&base).expect("create base");
        let spec = base_spec("sess-leak", pc::FilesystemContinuity::Retained);

        // Warm once to stabilize baseline FDs, then measure before/after 6 churn cycles.
        let baseline_fds = open_fd_count();
        let mut observed_identities = Vec::new();
        for cycle in 0..6 {
            let pool = WarmNamespacePool::new(
                &base,
                stub_bin.to_string_lossy().into_owned(),
                false,
                WarmNamespacePoolConfig {
                    per_shape_target: 2,
                    total_cap: 2,
                    idle_ttl: Duration::from_secs(30),
                    max_replenish_inflight: 1,
                    burst_cooldown: Duration::from_millis(50),
                },
            );
            assert_eq!(pool.prewarm_to(&spec, 2).await.expect("prewarm"), 2);
            // Check out 1 slot and drop it unused (simulates mid-creation failure/cancel).
            let checked_out = pool.try_checkout(&spec).await.expect("checked out slot");
            if let Some(hand) = &checked_out.hand {
                observed_identities.push(hand.identity.clone());
            }
            drop(checked_out);
            // Drop the pool WITHOUT calling shutdown_capacity() on odd cycles
            // to prove Drop cleans up both bwrap children and .warmpool dirs!
            if cycle % 2 == 0 {
                pool.shutdown_capacity().await;
            }
            drop(pool);
        }
        // Wait for any racing replenish task to retire & exit cleanly (bounded
        // poll avoids fragile fixed-sleep races under heavy llvm-cov load).
        let settle_deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        // awaken-allow(wait): real OS bwrap child-process signal/reap settle poll after Drop
        while tokio::time::Instant::now() < settle_deadline {
            let all_quiescent = observed_identities
                .iter()
                .all(|identity| identity.is_quiescent().unwrap_or(false));
            let warm_root = base.join(".warmpool");
            let dirs_clean = !warm_root.exists()
                || std::fs::read_dir(&warm_root)
                    .map(|mut entries| entries.next().is_none())
                    .unwrap_or(false);
            if all_quiescent && dirs_clean {
                break;
            }
            // awaken-allow(wait): real OS bwrap child-process signal/reap settle poll after Drop
            tokio::time::sleep(Duration::from_millis(25)).await;
        }

        // 1. Every captured bwrap/hand namespace must be quiescent (reaped, zero zombies).
        for identity in observed_identities {
            assert!(
                identity.is_quiescent().expect("quiescence check"),
                "leaked bwrap child namespace: {identity:?}"
            );
        }
        // 2. Zero leftover .warmpool/warm-* directories on disk.
        let warm_root = base.join(".warmpool");
        if warm_root.exists() {
            let leftover: Vec<_> = std::fs::read_dir(&warm_root)
                .expect("read .warmpool")
                .filter_map(Result::ok)
                .collect();
            assert!(
                leftover.is_empty(),
                "leaked warmpool directories on disk: {leftover:?}"
            );
        }
        // 3. Open FD count must not grow monotonically with churn cycles.
        let after_fds = open_fd_count();
        assert!(
            after_fds <= baseline_fds + 6,
            "possible FD leak across warm pool churn: before={baseline_fds}, after={after_fds}"
        );
    }

    struct ManualMonotonicSource {
        origin: Instant,
        elapsed_ms: AtomicU64,
    }

    impl ManualMonotonicSource {
        fn new() -> Self {
            Self {
                origin: mono_now(),
                elapsed_ms: AtomicU64::new(0),
            }
        }

        fn advance_ms(&self, delta_ms: u64) {
            self.elapsed_ms.fetch_add(delta_ms, Ordering::SeqCst);
        }
    }

    impl MonotonicTimeSource for ManualMonotonicSource {
        fn current_instant(&self) -> Instant {
            self.origin + Duration::from_millis(self.elapsed_ms.load(Ordering::SeqCst))
        }
    }

    fn insert_synthetic_slot(
        pool: &WarmNamespacePool,
        spec: &pc::SandboxSpec,
        target: usize,
    ) -> PathBuf {
        let shape_id = poolable_namespace_shape(spec).expect("poolable spec");
        let dir = pool.inner.next_warm_dir();
        let workspace_dir = dir.join("workspace");
        let outputs_dir = dir.join("outputs");
        std::fs::create_dir_all(&workspace_dir).expect("mkdir synthetic workspace");
        std::fs::create_dir_all(&outputs_dir).expect("mkdir synthetic outputs");
        let slot = WarmNamespaceSlot {
            dir: Some(dir.clone()),
            workspace_dir,
            outputs_dir,
            created_at: pool.inner.time_source.current_instant(),
            hand: None,
        };
        let mut buckets = pool
            .inner
            .buckets
            .lock()
            .unwrap_or_else(|e| panic!("lock buckets: {e}"));
        let bucket = buckets
            .entry(shape_id)
            .or_insert_with(|| WarmShapeBucket::new(WarmShapeTemplate::from_spec(spec), target));
        bucket.ready.push_back(slot);
        dir
    }

    #[test]
    fn warm_pool_deterministic_ttl_bva_ready_capacity_and_reap_expired_now() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let base = tmp.path().join("sandboxes");
        std::fs::create_dir_all(&base).expect("create base");
        let source = Arc::new(ManualMonotonicSource::new());
        let pool = WarmNamespacePool::with_time_source(
            &base,
            "/bin/true",
            false,
            WarmNamespacePoolConfig {
                per_shape_target: 2,
                total_cap: 4,
                idle_ttl: Duration::from_secs(30),
                max_replenish_inflight: 1,
                burst_cooldown: Duration::ZERO,
            },
            source.clone(),
        );
        let spec = base_spec("sess-bva-reap", pc::FilesystemContinuity::Retained);

        // BVA 1: age = 0ms and age = ttl - 1ms (29_999ms) stay ready and are not reaped.
        let slot_exact_ttl = insert_synthetic_slot(&pool, &spec, 2);
        assert_eq!(pool.ready_capacity(&spec), 1);
        assert_eq!(pool.reap_expired_now(), 0);
        assert!(slot_exact_ttl.exists());

        source.advance_ms(29_999);
        assert_eq!(
            pool.ready_capacity(&spec),
            1,
            "age = ttl - 1ms must remain ready"
        );
        assert_eq!(
            pool.reap_expired_now(),
            0,
            "age = ttl - 1ms must not be reaped"
        );
        assert!(slot_exact_ttl.exists());

        // Insert a second slot at t=29_999ms so advancing +1ms tests mixed-age reaping:
        // first slot reaches age = ttl (30_000ms), second has age = 1ms.
        let slot_fresh = insert_synthetic_slot(&pool, &spec, 2);
        assert_eq!(pool.ready_capacity(&spec), 2);

        // BVA 2: age = ttl (30_000ms) is immediately excluded from ready_capacity and reaped.
        source.advance_ms(1);
        assert_eq!(
            pool.ready_capacity(&spec),
            1,
            "age = ttl slot must be excluded from ready_capacity while fresh slot stays ready"
        );
        assert_eq!(
            pool.reap_expired_now(),
            1,
            "exactly the age = ttl slot must be reaped"
        );
        assert!(!slot_exact_ttl.exists(), "reaped slot dir must be removed");
        assert!(slot_fresh.exists(), "fresh slot dir must survive reap");
        assert_eq!(pool.reap_expired_now(), 0);

        // BVA 3: age = ttl + 1ms (30_001ms on slot_fresh, currently age=1ms) -> advance +30_000ms.
        source.advance_ms(30_000);
        assert_eq!(
            pool.ready_capacity(&spec),
            0,
            "age = ttl + 1ms must report 0 ready capacity"
        );
        assert_eq!(
            pool.reap_expired_now(),
            1,
            "age = ttl + 1ms slot must be reaped"
        );
        assert!(!slot_fresh.exists(), "age = ttl + 1ms dir must be removed");
        assert_eq!(pool.reap_expired_now(), 0);

        // Disabled TTL (Duration::ZERO) never expires regardless of elapsed time.
        let zero_ttl_pool = WarmNamespacePool::with_time_source(
            tmp.path().join("sandboxes-zero-ttl"),
            "/bin/true",
            false,
            WarmNamespacePoolConfig {
                per_shape_target: 1,
                total_cap: 2,
                idle_ttl: Duration::ZERO,
                max_replenish_inflight: 1,
                burst_cooldown: Duration::ZERO,
            },
            source.clone(),
        );
        let pinned_dir = insert_synthetic_slot(&zero_ttl_pool, &spec, 1);
        source.advance_ms(u64::from(u32::MAX));
        assert_eq!(zero_ttl_pool.ready_capacity(&spec), 1);
        assert_eq!(zero_ttl_pool.reap_expired_now(), 0);
        assert!(pinned_dir.exists());
    }

    #[tokio::test]
    async fn warm_pool_deterministic_ttl_bva_try_checkout_expiry_and_burst_cooldown() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let base = tmp.path().join("sandboxes-checkout");
        std::fs::create_dir_all(&base).expect("create base");
        let source = Arc::new(ManualMonotonicSource::new());
        let pool = WarmNamespacePool::with_time_source(
            &base,
            "/bin/true",
            false,
            WarmNamespacePoolConfig {
                per_shape_target: 1,
                total_cap: 2,
                idle_ttl: Duration::from_secs(30),
                max_replenish_inflight: 1,
                burst_cooldown: Duration::from_millis(200),
            },
            source.clone(),
        );
        let spec = base_spec("sess-bva-checkout", pc::FilesystemContinuity::Ephemeral);

        // At age = ttl (30_000ms), try_checkout must reject, retire the slot dir, and return None.
        let dir_at_ttl = insert_synthetic_slot(&pool, &spec, 1);
        source.advance_ms(30_000);
        assert_eq!(pool.ready_capacity(&spec), 0);
        assert!(
            pool.try_checkout(&spec).await.is_none(),
            "try_checkout must reject slot at exact age = ttl"
        );
        assert!(
            !dir_at_ttl.exists(),
            "try_checkout must retire expired slot directory at age = ttl"
        );

        // Foreground miss activates burst cooldown on the injected monotonic source:
        // active at cooldown - 1ms (199ms), inactive at cooldown (200ms).
        assert!(pool.inner.burst_is_active());
        source.advance_ms(199);
        assert!(
            pool.inner.burst_is_active(),
            "burst cooldown must stay active at elapsed = cooldown - 1ms"
        );
        source.advance_ms(1);
        assert!(
            !pool.inner.burst_is_active(),
            "burst cooldown must expire at elapsed = cooldown"
        );

        // At age = ttl + 1ms (30_001ms), try_checkout must also reject and retire cleanly.
        let dir_past_ttl = insert_synthetic_slot(&pool, &spec, 1);
        source.advance_ms(30_001);
        assert_eq!(pool.ready_capacity(&spec), 0);
        assert!(
            pool.try_checkout(&spec).await.is_none(),
            "try_checkout must reject slot at age = ttl + 1ms"
        );
        assert!(
            !dir_past_ttl.exists(),
            "try_checkout must retire expired slot directory at age = ttl + 1ms"
        );

        pool.shutdown_capacity().await;
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn real_bwrap_warm_pool_deterministic_ttl_bva_checkout_and_reap() {
        if !super::super::run_os_native_probe().await {
            eprintln!("skipping real bwrap deterministic TTL BVA test: bwrap unavailable");
            return;
        }
        let tmp = tempfile::tempdir().expect("tempdir");
        let stub_bin = tmp.path().join("fake-hand.sh");
        std::fs::write(&stub_bin, "#!/bin/sh\nsleep 30\n").expect("write stub");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            std::fs::set_permissions(&stub_bin, std::fs::Permissions::from_mode(0o755))
                .expect("chmod");
        }
        let spec = base_spec("sess-bwrap-bva", pc::FilesystemContinuity::Retained);

        // 1. age = ttl - 1ms (29_999ms): real bwrap slot stays ready and succeeds try_checkout (0ms wall time).
        let source_admit = Arc::new(ManualMonotonicSource::new());
        let base_admit = tmp.path().join("sandboxes-admit");
        std::fs::create_dir_all(&base_admit).expect("create base_admit");
        let pool_admit = WarmNamespacePool::with_time_source(
            &base_admit,
            stub_bin.to_string_lossy().into_owned(),
            false,
            WarmNamespacePoolConfig {
                per_shape_target: 1,
                total_cap: 2,
                idle_ttl: Duration::from_secs(30),
                max_replenish_inflight: 1,
                burst_cooldown: Duration::ZERO,
            },
            source_admit.clone(),
        );
        assert_eq!(pool_admit.prewarm_to(&spec, 1).await.expect("prewarm"), 1);
        source_admit.advance_ms(29_999);
        assert_eq!(pool_admit.ready_capacity(&spec), 1);
        assert_eq!(pool_admit.reap_expired_now(), 0);
        let checked_out = pool_admit
            .try_checkout(&spec)
            .await
            .expect("real bwrap slot at age = ttl - 1ms must be checked out");
        assert!(checked_out.hand.is_some());
        checked_out.retire();
        pool_admit.shutdown_capacity().await;

        // 2. age = ttl (30_000ms): real bwrap slot reports 0 ready_capacity and is rejected & retired by try_checkout.
        let source_exact = Arc::new(ManualMonotonicSource::new());
        let base_exact = tmp.path().join("sandboxes-exact");
        std::fs::create_dir_all(&base_exact).expect("create base_exact");
        let pool_exact = WarmNamespacePool::with_time_source(
            &base_exact,
            stub_bin.to_string_lossy().into_owned(),
            false,
            WarmNamespacePoolConfig {
                per_shape_target: 1,
                total_cap: 2,
                idle_ttl: Duration::from_secs(30),
                max_replenish_inflight: 1,
                burst_cooldown: Duration::ZERO,
            },
            source_exact.clone(),
        );
        assert_eq!(pool_exact.prewarm_to(&spec, 1).await.expect("prewarm"), 1);
        source_exact.advance_ms(30_000);
        assert_eq!(pool_exact.ready_capacity(&spec), 0);
        assert!(
            pool_exact.try_checkout(&spec).await.is_none(),
            "real bwrap slot at age = ttl must be rejected by try_checkout"
        );
        assert_eq!(pool_exact.reap_expired_now(), 0);
        pool_exact.shutdown_capacity().await;

        // 3. age = ttl + 1ms (30_001ms): real bwrap slot reports 0 ready_capacity and is reaped by reap_expired_now.
        let source_past = Arc::new(ManualMonotonicSource::new());
        let base_past = tmp.path().join("sandboxes-past");
        std::fs::create_dir_all(&base_past).expect("create base_past");
        let pool_past = WarmNamespacePool::with_time_source(
            &base_past,
            stub_bin.to_string_lossy().into_owned(),
            false,
            WarmNamespacePoolConfig {
                per_shape_target: 1,
                total_cap: 2,
                idle_ttl: Duration::from_secs(30),
                max_replenish_inflight: 1,
                burst_cooldown: Duration::ZERO,
            },
            source_past.clone(),
        );
        assert_eq!(pool_past.prewarm_to(&spec, 1).await.expect("prewarm"), 1);
        source_past.advance_ms(30_001);
        assert_eq!(pool_past.ready_capacity(&spec), 0);
        assert_eq!(
            pool_past.reap_expired_now(),
            1,
            "real bwrap slot at age = ttl + 1ms must be reaped"
        );
        assert!(pool_past.try_checkout(&spec).await.is_none());
        pool_past.shutdown_capacity().await;
    }
}
