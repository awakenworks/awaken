//! ACP capability negotiation through the already-selected Session Environment.
//!
//! The Worker ACP application remains the observation owner. This adapter only
//! opens a prompt-free process/channel in the same Namespace/Container provider
//! that later realizes published Runs, then tears the probe environment down.
//!
//! A scope derived from owner/argv/auth makes interrupted resources discoverable.
//! It does not confer adoption or deletion authority after process loss.
//! The Host task registry retains each live handle through caller cancellation;
//! a later process still needs the provider’s durable effect and physical proof.

#![deny(unused_must_use)]
#![deny(clippy::let_underscore_must_use)]

use awaken_session_environment_contract::EnvironmentLifecycle;
use awaken_session_realization::peers::EnvironmentPeer as _;
use awaken_sync::InvariantLock;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use awaken_acp_contract::{
    AcpCapabilityHandshake, AcpCapabilityNegotiator, AcpCapabilityProbeConfig,
    NegotiatedAcpCapabilities,
};
use awaken_provisioning_contract as pc;

/// The reader a probe claim names.
///
/// Each tier's reconciliation reads the stamp back with its own scan —
/// `DockerRuntime::existing_realizations`, the Kubernetes object lookup,
/// `observe_adoption` on the filesystem tiers — so naming one of them here
/// would name the wrong one everywhere else. What every scan has in common is
/// that it needs the scope, and [`SessionAcpCapabilityNegotiator::probe_scope`]
/// is the function that recovers it from inputs that outlive any task.
const PROBE_RECONCILER: &str = "SessionAcpCapabilityNegotiator::probe_scope";

/// How long a probe waits for its environment's disposal before it answers.
/// Disposal crosses the container runtime boundary; the bound keeps a wedged
/// daemon from holding the capability refresh (and therefore a Worker
/// heartbeat or lease) forever. It bounds the answer, not the cleanup: an
/// environment whose disposal did not finish stays retained for the next
/// probe at its scope to reap.
const PROBE_DISPOSE_BOUND: Duration = Duration::from_secs(10);

/// Substring emitted when an ACP capability probe is paused in bounded
/// cooldown or permanently exhausted across all bounded recovery epochs.
pub const ACP_PROBE_RETRY_EXHAUSTED_MARKER: &str = "exceeded maximum bounded retry generations";

/// Upper bound on retry scope generations per epoch per probe input so a
/// permanently broken CLI cannot exhaust bounded provider Create ledgers.
const MAX_PROBE_RETRY_GENERATIONS: u32 = 8;

/// Upper bound on bounded cooldown recovery epochs (`0..=MAX_PROBE_RECOVERY_EPOCHS`)
/// per Worker incarnation so total lifetime Create ledger entries remain strictly
/// bounded while allowing automatic self-healing once transient faults clear.
const MAX_PROBE_RECOVERY_EPOCHS: u32 = 64;

/// Monotonic cooldown window after an epoch's `0..=MAX_PROBE_RETRY_GENERATIONS`
/// slots are exhausted before opening the next recovery epoch (15 minutes).
const PROBE_EXHAUSTION_COOLDOWN: Duration = Duration::from_secs(900);

/// Monotonic elapsed-millisecond source used for bounded exhaustion cooldown
/// windows. Production measures elapsed duration since [`awaken_time::mono::now`];
/// tests inject a manual monotonic counter for instant deterministic BVA without
/// wall-clock sleeps.
trait ProbeMonotonicSource: Send + Sync {
    fn elapsed_ms(&self) -> u64;
}

struct TokioMonoSource {
    origin: awaken_time::mono::Instant,
}

impl Default for TokioMonoSource {
    fn default() -> Self {
        Self {
            origin: awaken_time::mono::now(),
        }
    }
}

impl ProbeMonotonicSource for TokioMonoSource {
    fn elapsed_ms(&self) -> u64 {
        let elapsed = awaken_time::mono::now().saturating_duration_since(self.origin);
        u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX)
    }
}

/// Invariant-preserving bounded retry generation (`0..=MAX_PROBE_RETRY_GENERATIONS`).
/// Private field makes out-of-range generations unconstructable at compile time.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
struct BoundedGeneration(u32);

impl BoundedGeneration {
    const ZERO: Self = Self(0);

    #[must_use]
    const fn raw(self) -> u32 {
        self.0
    }

    #[must_use]
    const fn next(self) -> Option<Self> {
        if self.0 < MAX_PROBE_RETRY_GENERATIONS {
            Some(Self(self.0 + 1))
        } else {
            None
        }
    }
}

/// Invariant-preserving bounded recovery cycle (`0..=MAX_PROBE_RECOVERY_EPOCHS`).
/// Private field makes out-of-range recovery cycles unconstructable at compile time.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
struct RecoveryCycle(u32);

impl RecoveryCycle {
    const ZERO: Self = Self(0);

    #[must_use]
    const fn raw(self) -> u32 {
        self.0
    }

    #[must_use]
    const fn next(self) -> Option<Self> {
        if self.0 < MAX_PROBE_RECOVERY_EPOCHS {
            Some(Self(self.0 + 1))
        } else {
            None
        }
    }
}

/// One unique `(epoch, generation)` Create slot in the one-shot scope space.
/// Lexicographic ordering guarantees strict monotonicity across retirements
/// and cooldown recoveries.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
struct ProbeSlot {
    epoch: RecoveryCycle,
    generation: BoundedGeneration,
}

impl ProbeSlot {
    const ZERO: Self = Self {
        epoch: RecoveryCycle::ZERO,
        generation: BoundedGeneration::ZERO,
    };

    #[must_use]
    const fn is_ge(self, other: Self) -> bool {
        self.epoch.raw() > other.epoch.raw()
            || (self.epoch.raw() == other.epoch.raw()
                && self.generation.raw() >= other.generation.raw())
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ProbeGenerationState {
    Active(ProbeSlot),
    /// Current epoch exhausted all `0..=MAX_PROBE_RETRY_GENERATIONS` slots;
    /// waits in bounded monotonic cooldown until `now_ms >= ready_at_ms` AND no
    /// stranded environment remains for the base scope before opening
    /// `Active(ProbeSlot { epoch: next_epoch, generation: 0 })`.
    Cooldown {
        next_epoch: RecoveryCycle,
        ready_at_ms: u64,
    },
    /// All `0..=MAX_PROBE_RECOVERY_EPOCHS` epochs consumed: permanently
    /// absorbing for this Worker incarnation.
    Exhausted,
}

impl ProbeGenerationState {
    /// Total state transition after a slot is provably disposed or failed
    /// post-commit create. Never returns `Result`, so callers cannot swallow an
    /// exhaustion or cooldown transition.
    #[must_use]
    const fn retire(self, retired: ProbeSlot, now_ms: u64, cooldown_ms: u64) -> Self {
        match self {
            Self::Exhausted => Self::Exhausted,
            Self::Cooldown {
                next_epoch,
                ready_at_ms,
            } => Self::Cooldown {
                next_epoch,
                ready_at_ms,
            },
            Self::Active(current) => {
                let high = if current.is_ge(retired) {
                    current
                } else {
                    retired
                };
                match high.generation.next() {
                    Some(next_gen) => Self::Active(ProbeSlot {
                        epoch: high.epoch,
                        generation: next_gen,
                    }),
                    None => match high.epoch.next() {
                        Some(next_epoch) => Self::Cooldown {
                            next_epoch,
                            ready_at_ms: now_ms.saturating_add(cooldown_ms),
                        },
                        None => Self::Exhausted,
                    },
                }
            }
        }
    }

    /// Resolve whether a `Cooldown` window may open its next recovery epoch.
    /// Requires BOTH `now_ms >= ready_at_ms` AND no stranded environment for
    /// this base scope; `Exhausted` remains permanently absorbing.
    #[must_use]
    const fn resolve_for_checkout(self, now_ms: u64, has_stranded_for_base_scope: bool) -> Self {
        match self {
            Self::Active(slot) => Self::Active(slot),
            Self::Cooldown {
                next_epoch,
                ready_at_ms,
            } => {
                if now_ms >= ready_at_ms && !has_stranded_for_base_scope {
                    Self::Active(ProbeSlot {
                        epoch: next_epoch,
                        generation: BoundedGeneration::ZERO,
                    })
                } else {
                    Self::Cooldown {
                        next_epoch,
                        ready_at_ms,
                    }
                }
            }
            Self::Exhausted => Self::Exhausted,
        }
    }
}

const _: () = {
    let mut state = ProbeGenerationState::Active(ProbeSlot::ZERO);
    let mut now_ms = 0_u64;
    let cooldown_ms = 900_000_u64;
    let mut cycle = 0_u32;
    while cycle <= MAX_PROBE_RECOVERY_EPOCHS {
        let mut generation = 0_u32;
        while generation <= MAX_PROBE_RETRY_GENERATIONS {
            let ProbeGenerationState::Active(slot) = state else {
                panic!("expected Active slot during epoch walk");
            };
            assert!(slot.epoch.raw() == cycle);
            assert!(slot.generation.raw() == generation);
            state = state.retire(slot, now_ms, cooldown_ms);
            generation += 1;
        }
        if cycle < MAX_PROBE_RECOVERY_EPOCHS {
            let ProbeGenerationState::Cooldown {
                next_epoch,
                ready_at_ms,
            } = state
            else {
                panic!("expected Cooldown after exhausting non-final epoch");
            };
            assert!(next_epoch.raw() == cycle + 1);
            assert!(matches!(
                state.resolve_for_checkout(ready_at_ms - 1, false),
                ProbeGenerationState::Cooldown { .. }
            ));
            assert!(matches!(
                state.resolve_for_checkout(ready_at_ms, true),
                ProbeGenerationState::Cooldown { .. }
            ));
            now_ms = ready_at_ms;
            state = state.resolve_for_checkout(now_ms, false);
        } else {
            assert!(matches!(state, ProbeGenerationState::Exhausted));
            assert!(matches!(
                state.resolve_for_checkout(u64::MAX, false),
                ProbeGenerationState::Exhausted
            ));
        }
        cycle += 1;
    }
};

#[cfg(kani)]
/// @obligation worker.acp_capability_is_detected_only_after_a_verified_handshake
/// @kani profile=solver-kissat-v1 tier=nightly
#[kani::proof]
#[kani::unwind(16)]
fn probe_broker_product_never_collides_on_oneshot_scope() {
    // Formal product-automaton verification of ProbeGenerationState × one-shot
    // Create ledger `(epoch, generation)` tuples:
    // For ANY symbolic starting epoch `0..=MAX_PROBE_RECOVERY_EPOCHS` and ANY
    // arbitrary sequence of probe outcomes, monotonic timestamps, cooldown
    // durations, and strand observations:
    //   1. Every checked-out `(epoch, generation)` slot is strictly greater in
    //      lexicographic order than every previously used slot (zero collisions
    //      across both generations and recovery epochs).
    //   2. `Cooldown` never admits a Create while `now_ms < ready_at_ms` OR
    //      while a stranded environment remains for the prior scope.
    //   3. After `MAX_PROBE_RECOVERY_EPOCHS` is exhausted, `Exhausted` is
    //      permanently absorbing regardless of clock advance or late retire.
    let start_epoch_raw: u32 = kani::any();
    kani::assume(start_epoch_raw <= MAX_PROBE_RECOVERY_EPOCHS);
    let cooldown_ms: u64 = kani::any();
    kani::assume(cooldown_ms > 0 && cooldown_ms <= 3_600_000);
    let mut now_ms: u64 = kani::any();
    kani::assume(now_ms <= u64::MAX - 10_000_000);

    let start_slot = ProbeSlot {
        epoch: RecoveryCycle(start_epoch_raw),
        generation: BoundedGeneration::ZERO,
    };
    let mut state = ProbeGenerationState::Active(start_slot);
    let mut last_used: Option<ProbeSlot> = None;

    let mut step = 0_usize;
    while step < (MAX_PROBE_RETRY_GENERATIONS as usize) + 5 {
        let delta: u64 = kani::any();
        kani::assume(delta <= 1_800_000);
        now_ms = now_ms.saturating_add(delta);
        let has_stranded: bool = kani::any();

        let prev_state = state;
        state = state.resolve_for_checkout(now_ms, has_stranded);
        if let ProbeGenerationState::Cooldown { ready_at_ms, .. } = prev_state {
            if now_ms < ready_at_ms || has_stranded {
                assert!(
                    matches!(state, ProbeGenerationState::Cooldown { .. }),
                    "cooldown must not open next epoch early or while stranded"
                );
            }
        }

        match state {
            ProbeGenerationState::Active(slot) => {
                assert!(slot.epoch.raw() <= MAX_PROBE_RECOVERY_EPOCHS);
                assert!(slot.generation.raw() <= MAX_PROBE_RETRY_GENERATIONS);
                if let Some(prev) = last_used {
                    assert!(
                        slot.epoch.raw() > prev.epoch.raw()
                            || (slot.epoch.raw() == prev.epoch.raw()
                                && slot.generation.raw() > prev.generation.raw()),
                        "one-shot broker Create (epoch, generation) slot must strictly increase and never collide"
                    );
                }
                last_used = Some(slot);
                let disposed: bool = kani::any();
                if disposed {
                    state = state.retire(slot, now_ms, cooldown_ms);
                } else {
                    break;
                }
            }
            ProbeGenerationState::Cooldown { .. } => {
                // Late retire during cooldown must not regress or clear cooldown.
                let extra_gen: u32 = kani::any();
                kani::assume(extra_gen <= MAX_PROBE_RETRY_GENERATIONS);
                let late = ProbeSlot {
                    epoch: RecoveryCycle(start_epoch_raw),
                    generation: BoundedGeneration(extra_gen),
                };
                assert_eq!(state.retire(late, now_ms, cooldown_ms), state);
            }
            ProbeGenerationState::Exhausted => {
                let extra_epoch: u32 = kani::any();
                let extra_gen: u32 = kani::any();
                kani::assume(extra_epoch <= MAX_PROBE_RECOVERY_EPOCHS);
                kani::assume(extra_gen <= MAX_PROBE_RETRY_GENERATIONS);
                let extra = ProbeSlot {
                    epoch: RecoveryCycle(extra_epoch),
                    generation: BoundedGeneration(extra_gen),
                };
                assert!(matches!(
                    state.retire(extra, now_ms, cooldown_ms),
                    ProbeGenerationState::Exhausted
                ));
                assert!(matches!(
                    state.resolve_for_checkout(u64::MAX, false),
                    ProbeGenerationState::Exhausted
                ));
            }
        }
        step += 1;
    }
}

/// Affine (non-`Clone`, non-`Copy`) ticket authorizing at most one physical
/// probe Create. Only [`StrandedProbeEnvironments::checkout`] can mint it, and
/// [`AcpProbe::realize_probe`] consumes it by value so the borrow checker
/// rejects reusing one ticket for two Creates (`E0382`).
#[must_use = "active probe ticket must be consumed by create or released"]
struct ActiveProbeTicket {
    base_scope: String,
    slot: ProbeSlot,
    scope: String,
}

impl ActiveProbeTicket {
    fn base_scope(&self) -> &str {
        &self.base_scope
    }

    fn slot(&self) -> ProbeSlot {
        self.slot
    }

    fn scope(&self) -> &str {
        &self.scope
    }
}

/// Affine handle tying one realized probe environment to its exact slot until
/// `dispose_within` either produces a [`DisposedProbeReceipt`] or retains it
/// as a strand.
#[must_use = "realized probe scope must be disposed"]
struct RealizedProbeScope {
    base_scope: String,
    slot: ProbeSlot,
    scope: String,
}

/// Affine (non-`Clone`, non-`Copy`) proof that one probe environment was
/// provably disposed. Must be consumed by [`StrandedProbeEnvironments::retire`]
/// so neither success nor failure paths can forget to advance the slot.
#[must_use = "disposed probe receipt must retire its generation"]
struct DisposedProbeReceipt {
    base_scope: String,
    slot: ProbeSlot,
}

pub(crate) struct StrandedProbeEnvironments {
    scopes: InvariantLock<Vec<StrandedProbe>>,
    generations: InvariantLock<std::collections::BTreeMap<String, ProbeGenerationState>>,
    mono_source: Arc<dyn ProbeMonotonicSource>,
    cooldown: Duration,
}

impl Default for StrandedProbeEnvironments {
    fn default() -> Self {
        Self {
            scopes: InvariantLock::default(),
            generations: InvariantLock::default(),
            mono_source: Arc::new(TokioMonoSource::default()),
            cooldown: PROBE_EXHAUSTION_COOLDOWN,
        }
    }
}

/// One scope this process believes still has an environment standing.
struct StrandedProbe {
    scope: String,
    /// The exact environment whose bounded disposal did not prove it gone.
    /// Present when this process still holds the handle, so the next probe
    /// at the same scope can finish that disposal; absent when only a
    /// cancellation retention named the scope.
    environment: Option<Arc<dyn EnvironmentLifecycle>>,
}

impl StrandedProbeEnvironments {
    /// The retention handed to [`pc::EffectClaim::durable`]: it records the
    /// active `scope` if and only if the claimed probe is dropped before it
    /// settles. Built before the future, because a retention constructed
    /// afterwards would be exactly the ordering the claim exists to forbid.
    fn retain(
        self: &Arc<Self>,
        active_scope: Arc<InvariantLock<String>>,
    ) -> impl FnOnce() + Send + 'static {
        let ledger = Arc::clone(self);
        move || {
            if let Ok(scope) = active_scope.lock() {
                ledger.record(scope.clone());
            }
        }
    }

    #[cfg(test)]
    fn with_source_and_cooldown(
        mono_source: Arc<dyn ProbeMonotonicSource>,
        cooldown: Duration,
    ) -> Self {
        Self {
            scopes: InvariantLock::default(),
            generations: InvariantLock::default(),
            mono_source,
            cooldown,
        }
    }

    fn cooldown_ms(&self) -> u64 {
        u64::try_from(self.cooldown.as_millis()).unwrap_or(u64::MAX)
    }

    fn scope_belongs_to_base(scope: &str, base_scope: &str) -> bool {
        scope == base_scope
            || scope
                .strip_prefix(base_scope)
                .is_some_and(|rest| rest.starts_with('-'))
    }

    #[must_use]
    fn has_stranded_for_base_scope(&self, base_scope: &str) -> bool {
        self.lock().is_some_and(|scopes| {
            scopes
                .iter()
                .any(|recorded| Self::scope_belongs_to_base(&recorded.scope, base_scope))
        })
    }

    #[cfg(test)]
    fn current_generation_state(&self, base_scope: &str) -> ProbeGenerationState {
        self.generations
            .lock()
            .ok()
            .and_then(|map| map.get(base_scope).copied())
            .unwrap_or(ProbeGenerationState::Active(ProbeSlot::ZERO))
    }

    #[cfg(test)]
    fn current_generation(&self, base_scope: &str) -> u32 {
        match self.current_generation_state(base_scope) {
            ProbeGenerationState::Active(slot) => slot.generation.raw(),
            ProbeGenerationState::Cooldown { .. } | ProbeGenerationState::Exhausted => {
                MAX_PROBE_RETRY_GENERATIONS.saturating_add(1)
            }
        }
    }

    fn cooldown_error(
        base_scope: &str,
        cooldown: Duration,
        next_epoch: RecoveryCycle,
    ) -> pc::SandboxError {
        pc::SandboxError::backend(
            "create ACP capability probe environment",
            format!(
                "probe `{base_scope}` {ACP_PROBE_RETRY_EXHAUSTED_MARKER} ({MAX_PROBE_RETRY_GENERATIONS}); \
                 in cooldown ({}s) before recovery epoch {}",
                cooldown.as_secs(),
                next_epoch.raw()
            ),
        )
    }

    fn cooldown_stranded_error(base_scope: &str, next_epoch: RecoveryCycle) -> pc::SandboxError {
        pc::SandboxError::backend(
            "create ACP capability probe environment",
            format!(
                "probe `{base_scope}` {ACP_PROBE_RETRY_EXHAUSTED_MARKER} ({MAX_PROBE_RETRY_GENERATIONS}); \
                 cooldown recovery epoch {} blocked by stranded environment",
                next_epoch.raw()
            ),
        )
    }

    fn exhausted_error(base_scope: &str) -> pc::SandboxError {
        pc::SandboxError::backend(
            "create ACP capability probe environment",
            format!(
                "probe `{base_scope}` {ACP_PROBE_RETRY_EXHAUSTED_MARKER} ({MAX_PROBE_RETRY_GENERATIONS}) \
                 across all {MAX_PROBE_RECOVERY_EPOCHS} recovery epochs"
            ),
        )
    }

    /// Mint one non-`Clone` [`ActiveProbeTicket`] if `base_scope` is active or
    /// its bounded cooldown elapsed with no stranded environment. Fails closed
    /// before any provider effect while in `Cooldown` or `Exhausted`.
    fn checkout(&self, base_scope: &str) -> Result<ActiveProbeTicket, pc::SandboxError> {
        let now_ms = self.mono_source.elapsed_ms();
        let has_stranded = self.has_stranded_for_base_scope(base_scope);
        let state = if let Ok(mut map) = self.generations.lock() {
            let current = map
                .get(base_scope)
                .copied()
                .unwrap_or(ProbeGenerationState::Active(ProbeSlot::ZERO));
            let resolved = current.resolve_for_checkout(now_ms, has_stranded);
            if resolved != current {
                map.insert(base_scope.to_owned(), resolved);
            }
            resolved
        } else {
            ProbeGenerationState::Active(ProbeSlot::ZERO)
        };
        match state {
            ProbeGenerationState::Active(slot) => Ok(ActiveProbeTicket {
                base_scope: base_scope.to_owned(),
                slot,
                scope: SessionAcpCapabilityNegotiator::probe_scope_for_slot(
                    base_scope,
                    slot.epoch.raw(),
                    slot.generation.raw(),
                ),
            }),
            ProbeGenerationState::Cooldown {
                next_epoch,
                ready_at_ms,
            } => {
                if now_ms >= ready_at_ms && has_stranded {
                    Err(Self::cooldown_stranded_error(base_scope, next_epoch))
                } else {
                    Err(Self::cooldown_error(base_scope, self.cooldown, next_epoch))
                }
            }
            ProbeGenerationState::Exhausted => Err(Self::exhausted_error(base_scope)),
        }
    }

    /// Consume a [`DisposedProbeReceipt`] and apply the total state transition
    /// (`Active(e, g) -> Active(e, g+1) | Cooldown(e+1) | Exhausted`). Cannot
    /// fail or be ignored.
    fn retire(&self, receipt: DisposedProbeReceipt) {
        let now_ms = self.mono_source.elapsed_ms();
        let cooldown_ms = self.cooldown_ms();
        if let Ok(mut map) = self.generations.lock() {
            let entry = map
                .entry(receipt.base_scope)
                .or_insert(ProbeGenerationState::Active(ProbeSlot::ZERO));
            *entry = entry.retire(receipt.slot, now_ms, cooldown_ms);
        }
    }

    /// Consume an [`ActiveProbeTicket`] whose `create_unattached` failed so
    /// subsequent probes never replay a potentially committed one-shot broker
    /// Create ticket with different attempt bytes.
    fn retire_failed_create(&self, ticket: ActiveProbeTicket) {
        self.retire(DisposedProbeReceipt {
            base_scope: ticket.base_scope,
            slot: ticket.slot,
        });
    }

    #[cfg(test)]
    fn advance_generation(
        &self,
        base_scope: &str,
        disposed_generation: u32,
    ) -> Result<u32, pc::SandboxError> {
        let current_epoch = match self.current_generation_state(base_scope) {
            ProbeGenerationState::Active(slot) => slot.epoch,
            ProbeGenerationState::Cooldown { next_epoch, .. } => {
                return Err(Self::cooldown_error(base_scope, self.cooldown, next_epoch));
            }
            ProbeGenerationState::Exhausted => return Err(Self::exhausted_error(base_scope)),
        };
        if disposed_generation > MAX_PROBE_RETRY_GENERATIONS {
            if let Ok(mut map) = self.generations.lock() {
                map.insert(base_scope.to_owned(), ProbeGenerationState::Exhausted);
            }
            return Err(Self::exhausted_error(base_scope));
        }
        self.retire(DisposedProbeReceipt {
            base_scope: base_scope.to_owned(),
            slot: ProbeSlot {
                epoch: current_epoch,
                generation: BoundedGeneration(disposed_generation),
            },
        });
        match self.current_generation_state(base_scope) {
            ProbeGenerationState::Active(slot) => Ok(slot.generation.raw()),
            ProbeGenerationState::Cooldown { next_epoch, .. } => {
                Err(Self::cooldown_error(base_scope, self.cooldown, next_epoch))
            }
            ProbeGenerationState::Exhausted => Err(Self::exhausted_error(base_scope)),
        }
    }

    fn record(&self, scope: String) {
        let Some(mut scopes) = self.lock() else {
            return;
        };
        if !scopes.iter().any(|recorded| recorded.scope == scope) {
            scopes.push(StrandedProbe {
                scope,
                environment: None,
            });
        }
    }

    /// Retain the exact environment whose disposal at `scope` did not finish.
    fn retain_environment(&self, scope: &str, environment: Arc<dyn EnvironmentLifecycle>) {
        let Some(mut scopes) = self.lock() else {
            return;
        };
        match scopes.iter_mut().find(|recorded| recorded.scope == scope) {
            Some(recorded) => recorded.environment = Some(environment),
            None => scopes.push(StrandedProbe {
                scope: scope.to_string(),
                environment: Some(environment),
            }),
        }
    }

    /// Take the retained environment at `scope`, leaving the strand recorded
    /// until a disposal proves the environment gone.
    fn take_environment(&self, scope: &str) -> Option<Arc<dyn EnvironmentLifecycle>> {
        self.lock()?
            .iter_mut()
            .find(|recorded| recorded.scope == scope)
            .and_then(|recorded| recorded.environment.take())
    }

    /// The environment at `scope` is provably gone, so the strand is over.
    fn settle(&self, scope: &str) {
        if let Some(mut scopes) = self.lock() {
            scopes.retain(|recorded| recorded.scope != scope);
        }
    }

    /// Whether this process believes `scope` still has an environment standing.
    #[must_use]
    fn contains(&self, scope: &str) -> bool {
        self.lock()
            .is_some_and(|scopes| scopes.iter().any(|recorded| recorded.scope == scope))
    }

    /// Dispose one probe environment within `bound`. Success proves it gone
    /// and settles the strand; a failure or an elapsed bound retains the exact
    /// handle, because the scope is a pure function of the probe inputs and
    /// every later probe of the same CLI lands on it again:
    ///
    /// | Rule | disposal within `bound` | ledger after | returned |
    /// |---|---|---|---|
    /// | D1 | proved gone | strand settled | `Ok` |
    /// | D2 | failed | handle retained at `scope` | the failure |
    /// | D3 | bound elapsed | handle retained at `scope` | timeout |
    async fn dispose_within(
        &self,
        scope: &str,
        environment: Arc<dyn EnvironmentLifecycle>,
        bound: Duration,
    ) -> Result<(), pc::SandboxError> {
        let disposed = tokio::time::timeout(bound, environment.dispose())
            .await
            .map_err(|_| {
                pc::SandboxError::timeout("dispose ACP capability probe environment timed out")
            })
            .and_then(|result| {
                result.map_err(|error| {
                    error.map_detail(|detail| {
                        format!("dispose ACP capability probe environment: {detail}")
                    })
                })
            });
        if disposed.is_ok() {
            self.settle(scope);
        } else {
            self.retain_environment(scope, environment);
        }
        disposed
    }

    /// Dispose one realized probe environment within `bound` and mint an
    /// affine [`DisposedProbeReceipt`] iff disposal proved it gone.
    async fn dispose_realized(
        &self,
        realized: RealizedProbeScope,
        environment: Arc<dyn EnvironmentLifecycle>,
        bound: Duration,
    ) -> Result<DisposedProbeReceipt, pc::SandboxError> {
        self.dispose_within(&realized.scope, environment, bound)
            .await?;
        Ok(DisposedProbeReceipt {
            base_scope: realized.base_scope,
            slot: realized.slot,
        })
    }

    /// Before a probe creates at `ticket`, finish the disposal an earlier probe
    /// in this process left unfinished there. Returns `Ok(Some(receipt))` when
    /// a retained environment was provably disposed and settled, or `Ok(None)`
    /// when no retained handle existed at `ticket.scope()`.
    async fn reap(
        &self,
        ticket: &ActiveProbeTicket,
        bound: Duration,
    ) -> Result<Option<DisposedProbeReceipt>, pc::SandboxError> {
        let scope = ticket.scope();
        let Some(environment) = self.take_environment(scope) else {
            return Ok(None);
        };
        self.dispose_within(scope, environment, bound)
            .await
            .map_err(|error| {
                error.map_detail(|detail| {
                    format!(
                        "an earlier probe at scope `{scope}` left its environment undisposed \
                         and it is still not gone: {detail}"
                    )
                })
            })?;
        Ok(Some(DisposedProbeReceipt {
            base_scope: ticket.base_scope().to_owned(),
            slot: ticket.slot(),
        }))
    }

    /// The ledger, unless its lock is poisoned. The ledger is an index whose
    /// loss costs only a diagnostic shortcut (the record is the scope stamped
    /// on the resource), so a poisoned ledger reads exactly like the empty
    /// ledger a restart leaves:
    ///
    /// | Rule | ledger lock | `record` / `settle` | `contains` |
    /// |---|---|---|---|
    /// | S1 | healthy  | updates the index | the index's answer |
    /// | S2 | poisoned | no effect          | `false` (no strand hint in the create error) |
    ///
    /// S2 decides no lifecycle: reconciliation reads the stamped scope, never
    /// this index. A poisoned ledger also retains no handle, so a later probe
    /// meets the provider's own refusal exactly as after a restart.
    fn lock(&self) -> Option<std::sync::MutexGuard<'_, Vec<StrandedProbe>>> {
        self.scopes.lock().ok()
    }
}

#[derive(Clone)]
pub struct SessionAcpCapabilityNegotiator {
    probe: AcpProbe,
    background: Arc<awaken_session_run_delivery::BackgroundRuns>,
    scope_owner: String,
}

/// Only the selected execution inputs cross into the owned task. In particular,
/// the task does not retain its own background supervisor or Session owners.
#[derive(Clone)]
struct AcpProbe {
    provider: crate::session_environment::SandboxProviderRoles,
    timeout: Duration,
    dispose_bound: Duration,
    handshake: Arc<dyn AcpCapabilityHandshake>,
    stranded: Arc<StrandedProbeEnvironments>,
}

impl SessionAcpCapabilityNegotiator {
    #[must_use]
    pub fn new(
        assembly: Arc<crate::RunAssembly>,
        scope_owner: String,
        timeout: Duration,
        handshake: Arc<dyn AcpCapabilityHandshake>,
    ) -> Self {
        Self {
            probe: AcpProbe {
                provider: assembly
                    .realization_executor
                    .environments()
                    .providers()
                    .session_provider
                    .clone(),
                timeout,
                dispose_bound: PROBE_DISPOSE_BOUND,
                handshake,
                stranded: Arc::default(),
            },
            background: assembly.resources.memory.background(),
            scope_owner,
        }
    }

    /// The one scope a probe of `argv` under `owner` uses, on every tier and in
    /// every process.
    ///
    /// `owner` is the injected runtime incarnation coordinate, so two
    /// runtimes sharing a container daemon or a Kubernetes namespace cannot
    /// adopt each other's probe. The rest is exactly the probe's inputs: argv
    /// decides which CLI is launched and the auth method decides which
    /// handshake it performs, so two probes that differ in either are different
    /// effects and must not share an environment.
    #[must_use]
    pub(crate) fn probe_scope(
        owner: &str,
        argv: &[String],
        auth_method_id: Option<&str>,
    ) -> String {
        let digest = awaken_agent_contract::fingerprint::canonical_json_sha256(
            "awaken.acp.capability-probe.v1",
            &(owner, argv, auth_method_id),
        )
        .expect("probe inputs are strings and always serialize");
        // A scope becomes a container label, a Kubernetes object name and a
        // filesystem leaf, so keep it to the intersection: lowercase hex with
        // a readable prefix, well under every tier's length limit.
        let hex = digest.trim_start_matches("sha256:");
        format!("acp-capability-probe-{}", &hex[..32])
    }

    /// Derive the physical scope for retry `generation` of `base_scope` in
    /// epoch 0. Generation 0 preserves the exact canonical scope name;
    /// subsequent generations after proved disposal receive a distinct, bounded
    /// DNS-safe suffix so brokered single-create Kubernetes ledgers admit a
    /// fresh Pod.
    #[must_use]
    pub(crate) fn probe_scope_for_generation(base_scope: &str, generation: u32) -> String {
        if generation == 0 {
            base_scope.to_owned()
        } else {
            format!("{base_scope}-r{generation}")
        }
    }

    /// Derive the physical scope for `(epoch, generation)` of `base_scope`.
    /// Epoch 0 preserves exact `{base_scope}` / `{base_scope}-r{generation}`;
    /// recovery epochs `epoch > 0` append `-e{epoch}-r{generation}` (<= 60 chars,
    /// strictly DNS-1123 safe and injective across all bounded slots).
    #[must_use]
    pub(crate) fn probe_scope_for_slot(base_scope: &str, epoch: u32, generation: u32) -> String {
        if epoch == 0 {
            Self::probe_scope_for_generation(base_scope, generation)
        } else {
            format!("{base_scope}-e{epoch}-r{generation}")
        }
    }
}

fn format_probe_exit_status(argv: &[String], status: &pc::ExitStatus) -> String {
    let program = argv.first().map_or("agent", String::as_str);
    match (status.code, status.signaled) {
        (Some(127), _) => format!(
            "process `{program}` exited with code 127; executable not found in sandbox image"
        ),
        (Some(126), _) => format!(
            "process `{program}` exited with code 126; executable is not runnable in sandbox image"
        ),
        (Some(code), _) => {
            format!("process `{program}` exited with code {code} before completing ACP handshake")
        }
        (None, true) => {
            format!("process `{program}` terminated by signal before completing ACP handshake")
        }
        (None, false) => {
            format!("process `{program}` exited without status before completing ACP handshake")
        }
    }
}

impl AcpProbe {
    /// Consume one affine [`ActiveProbeTicket`] to realize at most one physical
    /// probe environment. Moving `ticket` ensures one ticket cannot drive two
    /// provider Creates at compile time.
    async fn realize_probe(
        &self,
        ticket: ActiveProbeTicket,
    ) -> Result<
        (
            RealizedProbeScope,
            awaken_session_environment_contract::SessionEnvironment,
        ),
        pc::SandboxError,
    > {
        let spec = crate::sandbox_layout::agent_run_sandbox_spec(ticket.scope());
        let environment = match self.provider.realizer().create_unattached(&spec).await {
            Ok(environment) => environment,
            Err(error) => {
                // A derived scope means a failure here is usually the *previous*
                // probe's strand occupying it. Say so: "the root is not absent"
                // sends an operator hunting, the scope plus the reason sends
                // them straight at the one environment to reconcile.
                let scope = ticket.scope().to_owned();
                let strand = if self.stranded.contains(&scope) {
                    format!(
                        "; an earlier probe at scope `{scope}` was interrupted and its \
                         environment was never disposed"
                    )
                } else {
                    String::new()
                };
                // A failed create may already have committed a one-shot broker
                // Create ticket for `ticket.scope()`. Retire this generation
                // unconditionally so the next probe never replays the same
                // object name with fresh attempt bytes.
                self.stranded.retire_failed_create(ticket);
                return Err(error.map_detail(|detail| {
                    format!("create ACP capability probe environment: {detail}{strand}")
                }));
            }
        };
        Ok((
            RealizedProbeScope {
                base_scope: ticket.base_scope,
                slot: ticket.slot,
                scope: ticket.scope,
            },
            environment,
        ))
    }

    /// Create, handshake, kill, dispose. Everything from the first physical
    /// effect to the last is inside this one future, so the claim that wraps it
    /// covers every cancellation point rather than only the create.
    async fn probe(
        &self,
        base_scope: &str,
        active_scope: &Arc<InvariantLock<String>>,
        argv: &[String],
        cwd: &Path,
        auth_method_id: Option<&str>,
        response: &mut tokio::sync::oneshot::Sender<
            Result<NegotiatedAcpCapabilities, pc::SandboxError>,
        >,
    ) -> Result<NegotiatedAcpCapabilities, pc::SandboxError> {
        let mut ticket = self.stranded.checkout(base_scope)?;
        if let Ok(mut current) = active_scope.lock() {
            *current = ticket.scope().to_owned();
        }
        if let Some(receipt) = self.stranded.reap(&ticket, self.dispose_bound).await? {
            // The earlier environment at `ticket.scope()` was just provably
            // disposed; retire it unconditionally and check out a fresh ticket
            // (failing closed if MAX_PROBE_RETRY_GENERATIONS is now exhausted).
            self.stranded.retire(receipt);
            drop(ticket);
            ticket = self.stranded.checkout(base_scope)?;
            if let Ok(mut current) = active_scope.lock() {
                *current = ticket.scope().to_owned();
            }
        }
        let (realized, environment) = self.realize_probe(ticket).await?;
        let probe_scope = realized.scope.clone();
        let result = async {
            if response.is_closed() {
                return Err(pc::SandboxError::timeout("ACP capability probe caller cancelled"));
            }
            let (process, mut channel) = environment
                .agent_process()
                .spawn_agent(pc::Command {
                    argv: argv.to_vec(),
                    cwd: cwd.to_string_lossy().into_owned(),
                    env: Vec::new(),
                    stdio: pc::Stdio::Piped,
                })
                .await
                .map_err(|error| {
                    error.map_detail(|detail| {
                        format!("spawn ACP capability probe ({probe_scope}): {detail}")
                    })
                })?;
            let config = AcpCapabilityProbeConfig {
                session_cwd: Some(cwd.to_string_lossy().into_owned()),
                auth_method_id: auth_method_id.map(str::to_string),
                phase_timeout: None,
            };
            let handshake = tokio::time::timeout(
                self.timeout,
                self.handshake.negotiate(channel.as_mut(), &config),
            );
            let negotiated = tokio::select! {
                biased;
                () = response.closed() => Err(pc::SandboxError::timeout("ACP capability probe caller cancelled")),
                result = handshake => result
            .map_err(|_| {
                pc::SandboxError::timeout(format!("ACP capability probe timed out ({probe_scope})"))
            })
            .and_then(|result| {
                result.map_err(|error| {
                    pc::SandboxError::backend("negotiate ACP capabilities", error)
                        .map_detail(|detail| format!("({probe_scope}) {detail}"))
                })
            })
            };
            drop(channel);
            // If the handshake failed before caller cancellation (for example,
            // premature EOF "agent stream ended before turn end"), observe
            // whether the child already exited BEFORE sending SIGKILL so we
            // preserve its real exit status (e.g. 127 missing binary, 1 auth/init
            // failure) instead of masking it with SIGKILL.
            let premature_exit = if let Err(error) = &negotiated
                && !response.is_closed()
            {
                if matches!(error, pc::SandboxError::Timeout(_)) {
                    process.poll().await.ok().flatten()
                } else {
                    match tokio::time::timeout(Duration::from_millis(250), process.wait()).await {
                        Ok(Ok(status)) => Some(status),
                        _ => None,
                    }
                }
            } else {
                None
            };
            if premature_exit.is_none() {
                // A runtime signal is external I/O. If it stalls, proceeding to
                // environment disposal is the only path that can still reap the
                // container and release Worker capacity.
                drop(
                    tokio::time::timeout(Duration::from_secs(2), process.signal(pc::Signal::Kill))
                        .await,
                );
                drop(tokio::time::timeout(Duration::from_secs(2), process.wait()).await);
            }
            match (negotiated, premature_exit) {
                (Err(error), Some(status)) => {
                    let diagnostic = format_probe_exit_status(argv, &status);
                    Err(error.map_detail(|detail| format!("{detail} ({diagnostic})")))
                }
                (other, _) => other,
            }
        }
        .await;
        // A disposal that did not prove the environment gone is a strand this
        // process *observed*, not one a cancellation hid; the ledger retains
        // its exact handle rather than waiting for a claim about to settle.
        let dispose = self
            .stranded
            .dispose_realized(
                realized,
                environment.lifecycle().clone(),
                self.dispose_bound,
            )
            .await;
        let dispose_outcome = match dispose {
            Ok(receipt) => {
                // Affine receipt must be retired unconditionally so no later
                // retry or refresh can collide with the retired one-shot
                // broker Create ticket.
                self.stranded.retire(receipt);
                Ok(())
            }
            Err(error) => Err(error),
        };
        match (result, dispose_outcome) {
            (Ok(negotiated), Ok(())) => Ok(negotiated),
            (Err(error), _) | (Ok(_), Err(error)) => Err(error),
        }
    }
}

#[async_trait]
impl AcpCapabilityNegotiator for SessionAcpCapabilityNegotiator {
    async fn negotiate_command(
        &self,
        argv: &awaken_acp_contract::AcpCommand,
        cwd: &Path,
        auth_method_id: Option<&str>,
    ) -> Result<NegotiatedAcpCapabilities, String> {
        if !argv.env.is_empty() || argv.runtime.is_some() {
            return Err("host launcher coordinates cannot run in a Session environment".into());
        }
        let argv = &argv.argv;
        if self.scope_owner.trim().is_empty() {
            return Err("ACP probe requires its runtime incarnation discovery coordinate".into());
        }
        let base_scope = Self::probe_scope(&self.scope_owner, argv, auth_method_id);
        let preview_ticket = self
            .probe
            .stranded
            .checkout(&base_scope)
            .map_err(|error| error.to_string())?;
        let initial_scope = preview_ticket.scope().to_owned();
        drop(preview_ticket);
        let active_scope = Arc::new(InvariantLock::new(initial_scope));
        // The claim is minted from the active scope and the ledger before the
        // probe future is built, so nothing can be polled — and therefore no
        // environment or process can exist — before a record names it. The
        // durable half of that record is the scope the provider stamps on the
        // resource; the retention covers the window before that stamp lands,
        // which the stamp itself cannot.
        let claim = pc::EffectClaim::durable(
            PROBE_RECONCILER,
            self.probe.stranded.retain(Arc::clone(&active_scope)),
        );
        let (mut response, result) = tokio::sync::oneshot::channel();
        let probe = self.probe.clone();
        let argv = argv.to_vec();
        let cwd = cwd.to_owned();
        let auth_method_id = auth_method_id.map(str::to_owned);
        // This is the Host's existing drainable task registry, shared with
        // auxiliary execution. Receiver cancellation may interrupt handshake,
        // but cannot drop a create response or the exact-handle cleanup tail.
        self.background
            .spawn(
                awaken_session_run_delivery::BackgroundWorkClass::UnattachedEnvironment,
                async move {
                    let outcome = pc::ClaimedEffect::new(
                        claim,
                        probe.probe(
                            &base_scope,
                            &active_scope,
                            &argv,
                            &cwd,
                            auth_method_id.as_deref(),
                            &mut response,
                        ),
                    )
                    .await;
                    drop(response.send(outcome));
                },
            )
            .await;
        result
            .await
            .map_err(|_| "ACP capability probe owner ended before cleanup completed".to_string())?
            .map_err(|error| error.to_string())
    }
}

#[cfg(test)]
#[path = "acp_capability_probe/tests.rs"]
mod tests;
