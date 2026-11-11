// @formal entrypoint credential_effect.boundary_preserves_exact_materialization_authority
// @formal entrypoint worker.secret_materialization_is_claim_fenced
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use thiserror::Error;

use awaken_agent_contract::agent::run::RunState;

use crate::resolved::{Backend, durable_operator_requirement};
use crate::runtime_context::{AttemptOwnershipError, AttemptOwnershipVerifier};

pub use crate::resolved::{
    A2A_RUNTIME_CAPABILITY, NATIVE_RUNTIME_CAPABILITY, execution_capability,
};

pub use crate::diagnostic::{Error, Result};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AttemptOwnershipAdmission {
    Unbound,
    Current,
    Rejected,
}

impl AttemptOwnershipAdmission {
    #[must_use]
    const fn from_observation(authority_bound: bool, observation_current: bool) -> Self {
        match (authority_bound, observation_current) {
            (false, _) => Self::Unbound,
            (true, true) => Self::Current,
            (true, false) => Self::Rejected,
        }
    }

    #[must_use]
    const fn admits_external_effect(self) -> bool {
        !matches!(self, Self::Rejected)
    }
}

/// Verify the one claim-bound authority immediately before an external
/// execution boundary.
///
/// Direct and embedded callers have no dispatch claim, so an absent verifier
/// preserves that topology. Once ingress supplies an authority, both a lost
/// claim and an unavailable authority fail closed through the ordinary attempt
/// error path.
pub async fn verify_attempt_ownership(
    ownership: Option<&dyn AttemptOwnershipVerifier>,
) -> Result<()> {
    check_attempt_ownership(ownership).await.map_err(|error| {
        Error::Execution(format!(
            "Run attempt no longer owns external execution: {error}"
        ))
    })
}

/// Grade a model ownership check before any Provider request. A transport
/// failure denies the current send but allows the caller to retry admission
/// under its normal budget. The caller owns proof that no request was sent.
pub async fn verify_model_attempt_ownership(
    ownership: Option<&dyn AttemptOwnershipVerifier>,
    reject_lost: impl FnOnce(String) -> crate::llm::Error,
) -> crate::llm::Result<()> {
    use crate::llm::Error as LlmError;

    check_attempt_ownership(ownership)
        .await
        .map_err(|error| match error {
            AttemptOwnershipError::Lost => reject_lost(error.to_string()),
            AttemptOwnershipError::Unavailable(_) => LlmError::Admission {
                source: Box::new(LlmError::Provider(error.to_string())),
            },
        })
}

/// Observe the current claim while preserving the distinction between an
/// authoritative loss and an unavailable ownership check.
pub async fn check_attempt_ownership(
    ownership: Option<&dyn AttemptOwnershipVerifier>,
) -> std::result::Result<(), AttemptOwnershipError> {
    let (admission, rejection) = match ownership {
        None => (
            AttemptOwnershipAdmission::from_observation(false, false),
            None,
        ),
        Some(ownership) => match ownership.verify_current().await {
            Ok(()) => (
                AttemptOwnershipAdmission::from_observation(true, true),
                None,
            ),
            Err(error) => (
                AttemptOwnershipAdmission::from_observation(true, false),
                Some(error),
            ),
        },
    };
    if admission.admits_external_effect() {
        Ok(())
    } else {
        Err(rejection.expect("rejected ownership admission retains its cause"))
    }
}

/// How an executor can be stopped in flight. The host branches on this before it
/// offers cancel/interrupt for a run — the axis is worth typing because it differs
/// across execution altitudes (ADR-0055): the native loop observes a cooperative
/// token at a boundary; an ACP/A2A backend aborts an opaque remote attempt.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Cancellation {
    /// The executor cannot be stopped in flight.
    None,
    /// A cooperative cancellation token observed at the next safe boundary (the
    /// native engine).
    CooperativeToken,
    /// The executor aborts an opaque remote/CLI attempt (ACP interrupt / A2A cancel).
    RemoteAbort,
}

/// What an executor can pause a run to wait for (await-and-resume). Kept minimal —
/// only what the host branches on today.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Wait {
    /// The executor never awaits awaiting for out-of-band input.
    None,
    /// It can await for input (a decision or a steered message).
    Input,
    /// It can await for authorization.
    Auth,
    /// It can await for input or authorization.
    Both,
}

/// Whether an executor consumes attempt-local input at the shared safe boundary.
///
/// This is deliberately independent from [`Wait`]: an opaque executor may support
/// durable await-and-resume without exposing an in-process boundary at which a
/// [`LiveInbox`](crate::live_inbox::LiveInbox) can be drained.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LiveInput {
    /// No process-local input endpoint may be advertised for this executor.
    None,
    /// The executor drains the attempt's inbox through the shared boundary policy.
    SafeBoundary,
}

use awaken_agent_contract::agent::operator_input::DurableInput;

/// The in-flight-control surface an executor supports, so the host adapts rather
/// than assuming the native-engine model for every backend (ADR-0055). Only the
/// axes the host branches on are modeled; more are added when a consumer needs them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ExecutorCapabilities {
    pub cancellation: Cancellation,
    pub wait: Wait,
    pub live_input: LiveInput,
    pub durable_input: DurableInput,
}

impl ExecutorCapabilities {
    /// The native in-process loop: cooperative-token cancellation and durable
    /// await-and-resume for input or authorization.
    pub const NATIVE: Self = Self {
        cancellation: Cancellation::CooperativeToken,
        wait: Wait::Both,
        live_input: LiveInput::SafeBoundary,
        durable_input: DurableInput::Unsupported,
    };
}

#[async_trait::async_trait]
pub trait RunExecutor: Send + Sync {
    async fn execute(
        &self,
        activation: crate::activation::RunActivation,
        context: crate::runtime_context::RuntimeRunContext,
    ) -> Result<RunState>;

    /// The in-flight-control surface this executor supports. Defaults to the
    /// native-engine model; a backend over an opaque remote/CLI attempt overrides it.
    fn capabilities(&self) -> ExecutorCapabilities {
        ExecutorCapabilities::NATIVE
    }

    /// Observe the actual selected leaf for this same frozen activation.
    /// Fixed leaves explicitly return their own declaration; routers and
    /// decorators delegate through the existing exact selection. A facade
    /// without that observation returns a resolution error. This required
    /// method cannot inherit an unqualified declaration as activation proof.
    fn capabilities_for_activation(
        &self,
        activation: &crate::activation::RunActivation,
    ) -> Result<ExecutorCapabilities>;
}

/// Admission policy for a replacement Worker that recovered an interrupted
/// durable Run while the predecessor's physical-attempt slot is still present.
///
/// Most executors cannot prove what an opaque external operation did after the
/// local Future disappeared, so they retain the fail-closed default. A leaf
/// executor may select `ContinueDurableRemoteOperation` only when committed Run
/// state binds the replacement to the exact remote operation and its execute
/// path is continuation-only (it cannot submit the initiating effect again).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AttemptRecoveryMode {
    RequirePredecessorQuiescence,
    ContinueDurableRemoteOperation,
}

/// A Run executor that can drive both a fresh activation and a committed resume
/// boundary. Durable dispatch depends on this port instead of assuming every Run
/// is owned by the in-process native `Runtime`; Native, ACP, and future adapters
/// therefore share one claim/fence/settle path.
#[async_trait::async_trait]
pub trait RunAttemptExecutor: RunExecutor {
    /// Classify recovered `execute` admission from committed execution state.
    ///
    /// This does not grant mutation authority: the durable Dispatch claim still
    /// must be current, and the Dispatch aggregate atomically replaces its own
    /// physical slot. The default preserves the ordinary quiescence fence.
    fn physical_attempt_recovery(
        &self,
        _activation: &crate::activation::RunActivation,
        _context: &crate::runtime_context::RuntimeRunContext,
    ) -> AttemptRecoveryMode {
        AttemptRecoveryMode::RequirePredecessorQuiescence
    }

    /// Resume `activation` using the already-validated, durable identity carried
    /// by `command`. The live reader/commit/cancellation handles remain in
    /// `context`, exactly as for [`RunExecutor::execute`].
    async fn resume(
        &self,
        activation: crate::activation::RunActivation,
        command: crate::resume::ResumeCommand,
        context: crate::runtime_context::RuntimeRunContext,
    ) -> Result<RunState>;

    /// Abort external work retained by this Run, if the executor owns any.
    ///
    /// Durable ingress invokes this after claiming and fencing a cancellation
    /// intent but before it commits the local terminal `Cancelled` fact. Native
    /// has no separate backend cancel request; its terminal writer observes
    /// retained execution evidence inside the same physical Attempt, before any
    /// ACK. This no-op alone is not a termination proof. Remote executors recover
    /// their opaque execution reference from committed state in `context` and
    /// fail the cancellation when
    /// delivery cannot be confirmed, leaving the durable intent retryable.
    async fn cancel(
        &self,
        _activation: crate::activation::RunActivation,
        _context: crate::runtime_context::RuntimeRunContext,
    ) -> Result<()> {
        Ok(())
    }
}

/// Invalid or conflicting executor registration.
#[derive(Debug, Error, Clone, PartialEq, Eq)]
pub enum AttemptExecutorRegistryError {
    #[error("backend_ref is not an exact ACP or A2A route: {0}")]
    InvalidBackendRef(String),
    #[error("attempt executor is already registered for {0}")]
    DuplicateBackend(String),
}

/// Exact-match router for immutable publication `backend_ref` values.
///
/// Native provider refs share one in-process executor. ACP CLI ids and A2A
/// endpoints are registered under their complete `acp:*` / `a2a:*` refs, so a
/// nearby but unregistered route fails closed.
#[derive(Clone, Default)]
pub struct AttemptExecutorRegistry {
    native: Option<Arc<dyn RunAttemptExecutor>>,
    exact: BTreeMap<String, Arc<dyn RunAttemptExecutor>>,
}

impl AttemptExecutorRegistry {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    pub fn register_native(
        &mut self,
        executor: Arc<dyn RunAttemptExecutor>,
    ) -> std::result::Result<(), AttemptExecutorRegistryError> {
        if self.native.is_some() {
            return Err(AttemptExecutorRegistryError::DuplicateBackend(
                NATIVE_RUNTIME_CAPABILITY.to_string(),
            ));
        }
        self.native = Some(executor);
        Ok(())
    }

    pub fn register(
        &mut self,
        backend_ref: impl Into<String>,
        executor: Arc<dyn RunAttemptExecutor>,
    ) -> std::result::Result<(), AttemptExecutorRegistryError> {
        let backend_ref = backend_ref.into();
        let valid = matches!(
            Backend::from_ref(&backend_ref),
            Backend::Acp(_) | Backend::Remote(_)
        );
        if !valid {
            return Err(AttemptExecutorRegistryError::InvalidBackendRef(backend_ref));
        }
        if self.exact.contains_key(&backend_ref) {
            return Err(AttemptExecutorRegistryError::DuplicateBackend(backend_ref));
        }
        self.exact.insert(backend_ref, executor);
        Ok(())
    }

    /// Capabilities derived from executable registrations, never free-form
    /// declarations.
    #[must_use]
    pub fn manifest_capabilities(&self) -> BTreeSet<String> {
        let mut capabilities = self.exact.keys().cloned().collect::<BTreeSet<_>>();
        if self.native.is_some() {
            capabilities.insert(NATIVE_RUNTIME_CAPABILITY.to_string());
        }
        let native = self.native.iter().map(|leaf| ("native", leaf));
        for (backend, leaf) in native.chain(
            self.exact
                .iter()
                .map(|(backend, leaf)| (backend.as_str(), leaf)),
        ) {
            if let Some(requirement) = durable_operator_requirement(backend) {
                let actual = leaf.capabilities().durable_input;
                if actual == requirement.boundary
                    || (requirement.boundary == DurableInput::OpaqueStepV1
                        && actual == DurableInput::BeforeInferenceV1)
                {
                    capabilities.insert(requirement.capability);
                }
            }
        }
        capabilities
    }

    #[must_use]
    pub fn supports(&self, backend_ref: &str) -> bool {
        match Backend::from_ref(backend_ref) {
            Backend::Native => self.native.is_some(),
            Backend::Acp(_) | Backend::Remote(_) => self.exact.contains_key(backend_ref),
            Backend::Invalid(_) => false,
        }
    }

    fn executor(
        &self,
        activation: &crate::activation::RunActivation,
    ) -> Result<Arc<dyn RunAttemptExecutor>> {
        let binding = &activation.snapshot.resolved_spec.model_binding;
        let backend_ref = binding.identity().2;
        match binding.backend() {
            Backend::Native => self.native.clone().ok_or_else(|| {
                Error::Resolution(format!(
                    "no native attempt executor is registered for {backend_ref}"
                ))
            }),
            Backend::Acp(_) | Backend::Remote(_) => {
                self.exact.get(backend_ref).cloned().ok_or_else(|| {
                    Error::Resolution(format!(
                        "no attempt executor is registered for exact backend_ref {backend_ref}"
                    ))
                })
            }
            Backend::Invalid(invalid) => Err(Error::Resolution(format!(
                "invalid backend_ref {}",
                invalid.as_str()
            ))),
        }
    }
}

#[async_trait::async_trait]
impl RunExecutor for AttemptExecutorRegistry {
    fn capabilities_for_activation(
        &self,
        activation: &crate::activation::RunActivation,
    ) -> Result<ExecutorCapabilities> {
        self.executor(activation)?
            .capabilities_for_activation(activation)
    }
    async fn execute(
        &self,
        activation: crate::activation::RunActivation,
        context: crate::runtime_context::RuntimeRunContext,
    ) -> Result<RunState> {
        self.executor(&activation)?
            .execute(activation, context)
            .await
    }
}

#[async_trait::async_trait]
impl RunAttemptExecutor for AttemptExecutorRegistry {
    fn physical_attempt_recovery(
        &self,
        activation: &crate::activation::RunActivation,
        context: &crate::runtime_context::RuntimeRunContext,
    ) -> AttemptRecoveryMode {
        self.executor(activation).map_or(
            AttemptRecoveryMode::RequirePredecessorQuiescence,
            |executor| executor.physical_attempt_recovery(activation, context),
        )
    }

    async fn resume(
        &self,
        activation: crate::activation::RunActivation,
        command: crate::resume::ResumeCommand,
        context: crate::runtime_context::RuntimeRunContext,
    ) -> Result<RunState> {
        self.executor(&activation)?
            .resume(activation, command, context)
            .await
    }

    async fn cancel(
        &self,
        activation: crate::activation::RunActivation,
        context: crate::runtime_context::RuntimeRunContext,
    ) -> Result<()> {
        self.executor(&activation)?
            .cancel(activation, context)
            .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::resolved::{CatalogFingerprint, ModelBinding, ResolvedSpec};
    use crate::snapshot::{AgentId, ExecutableAgentSnapshot, ExecutableAgentSnapshotId};
    use awaken_agent_contract::agent::message::{Id as MessageId, Message, Role};
    use awaken_agent_contract::agent::run::{EndCause, Id as RunId};
    use awaken_agent_contract::agent::thread::Id as ThreadId;

    struct FixedOwnership(std::result::Result<(), crate::runtime_context::AttemptOwnershipError>);

    #[async_trait::async_trait]
    impl crate::runtime_context::AttemptOwnershipVerifier for FixedOwnership {
        async fn verify_current(
            &self,
        ) -> std::result::Result<(), crate::runtime_context::AttemptOwnershipError> {
            self.0.clone()
        }
    }

    #[tokio::test]
    async fn external_execution_ownership_is_optional_but_fail_closed_when_bound() {
        // Cause/effect graph: C1=dispatch authority is absent, current, lost, or
        // unavailable. E1=admit the external execution boundary; E2=return an
        // attempt error before that boundary. Constraint: absence is valid only
        // for direct/embedded execution; a bound authority is never bypassed.
        //
        // | Rule | C1          | Effect |
        // | O1   | absent      | E1     |
        // | O2   | current     | E1     |
        // | O3   | lost        | E2     |
        // | O4   | unavailable | E2     |
        verify_attempt_ownership(None).await.expect("O1/E1");
        let current = FixedOwnership(Ok(()));
        verify_attempt_ownership(Some(&current))
            .await
            .expect("O2/E1");

        let lost = FixedOwnership(Err(crate::runtime_context::AttemptOwnershipError::Lost));
        assert!(
            verify_attempt_ownership(Some(&lost)).await.is_err(),
            "O3/E2"
        );
        let unavailable = FixedOwnership(Err(
            crate::runtime_context::AttemptOwnershipError::Unavailable("authority down".into()),
        ));
        assert!(
            verify_attempt_ownership(Some(&unavailable)).await.is_err(),
            "O4/E2"
        );
    }

    struct DefaultExecutor;

    #[async_trait::async_trait]
    impl RunExecutor for DefaultExecutor {
        fn capabilities_for_activation(
            &self,
            _activation: &crate::activation::RunActivation,
        ) -> Result<ExecutorCapabilities> {
            // Fixed legacy-control fixture; its declaration remains Native-shaped with durable Unsupported.
            Ok(self.capabilities())
        }

        async fn execute(
            &self,
            _activation: crate::activation::RunActivation,
            _context: crate::runtime_context::RuntimeRunContext,
        ) -> Result<RunState> {
            unreachable!("capabilities-only test")
        }
    }

    #[test]
    fn default_capabilities_are_the_native_model() {
        let caps = DefaultExecutor.capabilities();
        assert_eq!(caps, ExecutorCapabilities::NATIVE);
        assert_eq!(caps.cancellation, Cancellation::CooperativeToken);
        assert_eq!(caps.wait, Wait::Both);
        // D1 Native default/Wait::Both/LiveInput never implies durable input.
        assert_eq!(caps.durable_input, DurableInput::Unsupported);
    }

    struct NamedExecutor(&'static str);

    #[async_trait::async_trait]
    impl RunExecutor for NamedExecutor {
        fn capabilities_for_activation(
            &self,
            _activation: &crate::activation::RunActivation,
        ) -> Result<ExecutorCapabilities> {
            // Fixed named fixture; the name labels its outcome, never selects an executor route.
            Ok(self.capabilities())
        }

        async fn execute(
            &self,
            _activation: crate::activation::RunActivation,
            _context: crate::runtime_context::RuntimeRunContext,
        ) -> Result<RunState> {
            Ok(RunState::Ended(EndCause::Stopped(self.0.to_string())))
        }
    }

    #[async_trait::async_trait]
    impl RunAttemptExecutor for NamedExecutor {
        fn physical_attempt_recovery(
            &self,
            _activation: &crate::activation::RunActivation,
            _context: &crate::runtime_context::RuntimeRunContext,
        ) -> AttemptRecoveryMode {
            if self.0 == "remote" {
                AttemptRecoveryMode::ContinueDurableRemoteOperation
            } else {
                AttemptRecoveryMode::RequirePredecessorQuiescence
            }
        }

        async fn resume(
            &self,
            activation: crate::activation::RunActivation,
            _command: crate::resume::ResumeCommand,
            context: crate::runtime_context::RuntimeRunContext,
        ) -> Result<RunState> {
            self.execute(activation, context).await
        }
    }

    fn activation(backend_ref: &str) -> crate::activation::RunActivation {
        crate::activation::RunActivation::new(
            RunId(format!("run-{backend_ref}")),
            ThreadId("thread-registry".into()),
            ExecutableAgentSnapshot {
                id: ExecutableAgentSnapshotId(format!("snapshot-{backend_ref}")),
                metadata: Default::default(),
                root_agent_id: AgentId("agent-registry".into()),
                resolved_spec: ResolvedSpec {
                    model_candidates: Vec::new(),
                    catalog_fingerprint: CatalogFingerprint("catalog-registry".into()),
                    instructions: String::new(),
                    max_steps: Some(1),
                    delegation_limits: Default::default(),
                    model_binding: crate::resolved::ResolvedModelCandidate::host(
                        ModelBinding::new("provider", "model", backend_ref),
                    ),
                    tool_descriptors: Vec::new(),
                    plugin_ids: Vec::new(),
                    plugin_config: Default::default(),
                    context_policy: Default::default(),
                    tool_presentation: Default::default(),
                },
                fingerprint: CatalogFingerprint("snapshot-registry".into()),
            },
            vec![Message::text(MessageId("input".into()), Role::User, "go")],
        )
    }

    #[tokio::test]
    async fn registry_routes_exact_backends_and_derives_capabilities() {
        let mut registry = AttemptExecutorRegistry::new();
        registry
            .register_native(Arc::new(NamedExecutor("native")))
            .unwrap();
        registry
            .register("acp:claude", Arc::new(NamedExecutor("claude")))
            .unwrap();
        registry
            .register("acp:codex", Arc::new(NamedExecutor("codex")))
            .unwrap();
        registry
            .register(
                "a2a:https://agent.example",
                Arc::new(NamedExecutor("remote")),
            )
            .unwrap();

        assert_eq!(
            registry.manifest_capabilities(),
            BTreeSet::from([
                NATIVE_RUNTIME_CAPABILITY.to_string(),
                "a2a:https://agent.example".to_string(),
                "acp:claude".to_string(),
                "acp:codex".to_string(),
            ])
        );
        for (backend_ref, expected) in [
            ("genai", "native"),
            ("acp:claude", "claude"),
            ("acp:codex", "codex"),
            ("a2a:https://agent.example", "remote"),
        ] {
            assert_eq!(
                registry
                    .execute(
                        activation(backend_ref),
                        crate::runtime_context::RuntimeRunContext::new(),
                    )
                    .await
                    .unwrap(),
                RunState::Ended(EndCause::Stopped(expected.to_string()))
            );
        }
        // Cause C1: exact backend selection succeeds; C2: selected leaf reports
        // continuation or strict recovery. Effect E1: the registry transparently
        // returns C2; an unknown route fails closed rather than inventing proof.
        // Rules: R1=remote+continuation=>continuation; R2=native+strict=>strict;
        // R3=unknown=>strict.
        let context = crate::runtime_context::RuntimeRunContext::new();
        let remote = activation("a2a:https://agent.example");
        assert_eq!(
            registry.physical_attempt_recovery(&remote, &context),
            AttemptRecoveryMode::ContinueDurableRemoteOperation,
            "R1"
        );
        let native = activation("genai");
        assert_eq!(
            registry.physical_attempt_recovery(&native, &context),
            AttemptRecoveryMode::RequirePredecessorQuiescence,
            "R2"
        );
        let unknown = activation("a2a:https://unknown.example");
        assert_eq!(
            registry.physical_attempt_recovery(&unknown, &context),
            AttemptRecoveryMode::RequirePredecessorQuiescence,
            "R3"
        );
        assert!(
            registry
                .execute(
                    activation("acp:gemini"),
                    crate::runtime_context::RuntimeRunContext::new(),
                )
                .await
                .is_err(),
            "an unregistered neighboring CLI fails closed"
        );
    }

    #[test]
    fn placement_capability_matches_the_installed_executor_altitude() {
        assert_eq!(execution_capability("genai"), NATIVE_RUNTIME_CAPABILITY);
        assert_eq!(execution_capability("acp:claude"), "acp:claude");
        assert_eq!(
            execution_capability("a2a:https://agent.example"),
            A2A_RUNTIME_CAPABILITY
        );
    }

    struct DeclaredExecutor(DurableInput);
    #[async_trait::async_trait]
    impl RunExecutor for DeclaredExecutor {
        fn capabilities_for_activation(
            &self,
            _activation: &crate::activation::RunActivation,
        ) -> Result<ExecutorCapabilities> {
            // Fixed installed test leaf; return its explicit declaration without execute/resume.
            Ok(self.capabilities())
        }

        fn capabilities(&self) -> ExecutorCapabilities {
            ExecutorCapabilities {
                durable_input: self.0,
                ..ExecutorCapabilities::NATIVE
            }
        }
        async fn execute(
            &self,
            _: crate::activation::RunActivation,
            _: crate::runtime_context::RuntimeRunContext,
        ) -> Result<RunState> {
            panic!("capability projection must not enter an executor")
        }
    }
    #[async_trait::async_trait]
    impl RunAttemptExecutor for DeclaredExecutor {
        async fn resume(
            &self,
            _: crate::activation::RunActivation,
            _: crate::resume::ResumeCommand,
            _: crate::runtime_context::RuntimeRunContext,
        ) -> Result<RunState> {
            panic!("capability projection must not resume an executor")
        }
    }
    #[test]
    fn activation_capability_uses_the_exact_registered_leaf_and_keeps_unknown_unsupported() {
        // C1 actual leaf declares Native step/opaque turn/no boundary; C2 the
        // frozen activation selects an exact registered/unregistered route.
        // L1/L2 matching route -> exact declaration without execute; L3 an
        // ordinary Native-shaped custom leaf retains Unsupported; L4 missing
        // route refuses, never falls back to the registry's Native default.
        // L5 the fixed A2A leaf explicitly remains Unsupported. L6 the trait's
        // required method forces every new implementation to state fixed-leaf,
        // exact-forwarding or unavailable-observation semantics at compile time;
        // there is no provided sibling fallback. Existing production wrappers
        // forward this same activation without changing execute/resume bodies.
        let mut registry = AttemptExecutorRegistry::new();
        registry
            .register_native(Arc::new(DeclaredExecutor(DurableInput::BeforeInferenceV1)))
            .unwrap();
        registry
            .register(
                "acp:claude",
                Arc::new(DeclaredExecutor(DurableInput::OpaqueStepV1)),
            )
            .unwrap();
        registry
            .register("acp:custom", Arc::new(NamedExecutor("custom")))
            .unwrap();
        registry
            .register(
                "a2a:https://agent.example",
                Arc::new(DeclaredExecutor(DurableInput::Unsupported)),
            )
            .unwrap();
        for (route, expected) in [
            ("native", DurableInput::BeforeInferenceV1),
            ("acp:claude", DurableInput::OpaqueStepV1),
            ("acp:custom", DurableInput::Unsupported),
            ("a2a:https://agent.example", DurableInput::Unsupported),
        ] {
            assert_eq!(
                registry
                    .capabilities_for_activation(&activation(route))
                    .unwrap()
                    .durable_input,
                expected
            );
        }
        assert!(
            registry
                .capabilities_for_activation(&activation("acp:missing"))
                .is_err()
        );
        let manifest = registry.manifest_capabilities();
        for route in ["native", "acp:claude"] {
            assert!(manifest.contains(&durable_operator_requirement(route).unwrap().capability));
        }
        assert!(
            !manifest.contains(
                &durable_operator_requirement("acp:custom")
                    .unwrap()
                    .capability
            )
        );
    }

    #[test]
    fn registry_rejects_ambiguous_or_duplicate_registration() {
        let mut registry = AttemptExecutorRegistry::new();
        assert!(matches!(
            registry.register("genai", Arc::new(NamedExecutor("wrong"))),
            Err(AttemptExecutorRegistryError::InvalidBackendRef(_))
        ));
        assert!(matches!(
            registry.register("a2a:", Arc::new(NamedExecutor("empty"))),
            Err(AttemptExecutorRegistryError::InvalidBackendRef(_))
        ));
        registry
            .register("acp:claude", Arc::new(NamedExecutor("first")))
            .unwrap();
        assert!(matches!(
            registry.register("acp:claude", Arc::new(NamedExecutor("second"))),
            Err(AttemptExecutorRegistryError::DuplicateBackend(_))
        ));
    }
}

#[cfg(test)]
mod exhaustive {
    use super::*;

    /// @exhaustive bool(2) x bool(2) = 4
    /// @obligation credential_effect.boundary_preserves_exact_materialization_authority
    /// @obligation worker.secret_materialization_is_claim_fenced
    #[test]
    fn claim_bound_external_effect_admits_only_current_ownership() {
        // Test design — Causes: C1 an attempt authority is bound; C2 its latest
        // observation is current. Effects: E1 admit the external effect or E2
        // reject it. Constraint: an unbound context is the supported embedded/direct
        // topology; claim-bound callers must never inherit that allowance.
        // Decision rules: O1 !C1 -> E1; O2 C1+C2 -> E1; O3 C1+!C2 -> E2.
        for authority_bound in [false, true] {
            for observation_current in [false, true] {
                let admission = AttemptOwnershipAdmission::from_observation(
                    authority_bound,
                    observation_current,
                );
                assert_eq!(
                    admission.admits_external_effect(),
                    !authority_bound || observation_current
                );
                if authority_bound {
                    assert_eq!(admission.admits_external_effect(), observation_current);
                }
            }
        }
    }
}
