# Changelog

Notable changes to `awaken-runtime-contract`. Versions follow the [SDK versioning policy](../../../../docs/design/sdk-versioning.md); the first entry is compared with the SDK baseline `50b3f3e22d` (`1.0.0`).

## [2.0.0] - Unreleased

### Breaking

- Added `ProviderServerTool::WebFetch` variant and `ToolDescriptor::defer_loading` field for deferred tool loading and web-fetch routing.

### Added

- `permission_evaluation` module for model-backed `auto` permission evaluation.

## [1.1.0] - Unreleased

### Added

- `permission_evaluation` module defining tenant/session `auto` permission evaluation configuration, CMA trust-boundary `AutoEvaluationContext`, `AutoEvaluationReport`, and `PermissionCapabilityView`.

## [1.0.1] - 2026-12-27

- Align workspace version for the Awaken 1.0.1 patch release (no public API changes).

## [1.0.0] - 2026-12-03

### Breaking

- Durable-input values and requirement descriptions belong to AgentContract's
  published operator-input owner. The pure requirement/tag compiler lives with
  the existing `resolved::Backend` parser; executor SPI imports that one owner.
  Existing execution capability constants/mapping retain their same-crate
  public paths and implementation; mode/tag/wire semantics are unchanged.

- `RunExecutor::capabilities_for_activation` is required: implementers explicitly
  observe their selected leaf rather than inherit an unqualified capability
  declaration. The registry and composition wrappers forward the same frozen
  activation; coordination facades without that observation return a resolution
  error while retaining their existing execution behavior. Fixed leaf executors
  declare their own capabilities. `RuntimeRunContext::committed_history_and_fresh_input` owns
  the original shared ID partition used by Native and ACP recovery.

- `ExecutorCapabilities` explicitly separates durable operator input from
  process-local LiveInput/Wait. Native defaults and uninstalled leaves retain
  `Unsupported`; exact backend contract tags alone cannot advertise support.
  BeforeInferenceV1 and OpaqueStepV1 are distinct guarantees: opaque ACP internal
  inference is not a Native model-step boundary. Frozen fallbacks retain only
  their common observable guarantee.

- `boundary::evaluate_boundary` takes optional prepared operator effects and an
  explicit observation scope, and returns their audit with the existing fold.
  Durable step-boundary reads do not advance the old best-effort completion
  timing; both use the one pause-before-input-before-idle selector.

- `RuntimeRunContext` carries an optional exact-attempt `OperatorInputReader`.
  The async port projects the existing accepted Root/Inbox/atomic application
  source; read failures retain typed deferral/authority-loss diagnostics rather
  than fabricating NoPending. `OperatorInputReadError` classifies each failed
  read operation, preserves canonical `OperatorInputError` prefix failures, and
  distinguishes missing original Work authority from unknown tenure; diagnostic
  codes and current-ownership deferral remain unchanged. Child/retry ingress
  clears the handle.

- `OwnedToolContinuation::tool_review` is a required pure projection over its
  actual frozen export descriptor; absence cannot fall back to raw arguments.

- `ModelProvisioning::Provider` gains `image_input`. Its accepted default is omitted from serialized routes, preserving existing route fingerprints.

- The forwarding-only `credential` module and the first-party Agent/Tool forwarding paths are removed; import those items from `awaken-agent-contract` and `awaken-tool-contract`.
- `diagnostic::Error` gains the variant `Admission`.
- `llm::{ThreadUsage, ThreadUsageKey, THREAD_USAGE_STATE_KEY}` are removed; import them from `awaken_agent_contract::thread::usage`.
- `resilience::RetryPolicy::decide` takes the `ModelReentry` projection instead of `ModelExecutionEvidence`.
- `live_inbox::LiveInbox::version` returns `Option<u64>`, and `EditError` and `WaitOutcome` gain `Unavailable`: a poisoned inbox admits nothing, reads as closed and empty, and reports itself unavailable instead of panicking.
- Its public API names types of `awaken-agent-contract` 2.0 and `awaken-tool-contract` 2.0; a caller upgrades them together, because a 1.x type is a different type.
- `RuntimeRunContext` gains the public field `cancellation_cause`: who fired the attempt's cancellation token. Only a cause that ends the Run lets an executor commit `Ended(Cancelled)`; an attempt stopped by authority loss (proof expiry, lost claim, Worker revocation, host drain) commits nothing and returns the `attempt_abandoned` diagnostic.

### Added

- `boundary::prepare_operator_fold` prepares every eligible guidance and pause
  from the original accepted prefix, preserving stable identities and gaps.
  This pure core does not advertise an installed durable executor/reader.

- The shared resume validator accepts the existing message-free `ResumeResult::Continue` for an exact manual-pause ticket. Session public replies cannot supply the separate budget controller's admission.

- `ImageInput` (also under `resolved`) and `ResolvedModelCandidate::with_image_input` freeze the selected provider candidate's tool-image input policy.

- `cancellation` module: `CancellationCause`, `CancellationCauseCell`, `AttemptCancellation`, `AbandonedAttempt`, `abandoned_attempt`, `abandoned_attempt_cause` and `ABANDONED_ATTEMPT_CODE`.
- `RuntimeRunContext::{with_cancellation_cause, abandoned_by, admit_terminal_commit}`.
