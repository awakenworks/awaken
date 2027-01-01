# Changelog

Notable changes to `awaken-agent-contract`. Versions follow the [SDK versioning policy](../../../../docs/design/sdk-versioning.md); the first entry is compared with the SDK baseline `50b3f3e22d` (`1.0.0`).

## [2.0.0] - Unreleased

### Breaking

- `agent::run::Failure::Inference` gains `retry_after_secs: Option<u64>` so
  structured provider retry hints propagate from runtime execution through
  committed failure records and protocol encoders.

## [1.0.1] - 2026-12-27

- Align workspace version for the Awaken 1.0.1 patch release (no public API changes).

## [1.0.0] - 2026-12-03

### Breaking

- `audit::{Kind, run_event::RunEvent}` gain the closed `OperatorInputApplied`
  variant. ThreadCommit validates its exact guidance/manual-Await atomic shape;
  the original recovery snapshot selects only matching same-source applications.

- `resilience::Disposition` gains the variant `StopRouting` (exhaustive enum).

### Added

- `agent::operator_input::DurableInput` publishes the single neutral boundary
  mode and its common-guarantee value rule, plus `DurableInputRequirement` as
  pure boundary/capability data. Consumers import these owning paths directly.

- `agent::operator_input` exposes one neutral exact-Run envelope, original Root
  order validation and materialization prefix preparation. Data values grant no
  permission; missing/Outbox-only evidence never becomes application proof.
  Its derived `OperatorInputStatus` distinguishes positive NoPending, a ready
  prefix and BlockedGap without another stored state.

- `agent::operator_input::{OperatorInput, OperatorInputPosition}`: one closed
  Guidance/Pause body and original producer order for durable boundary delivery.
  These values grant no execution capability or application receipt.

- `RunRecoverySnapshot::applied_resume_operation` selects unique exact committed resume evidence from the same prefix, including original Await occurrence ordering and explicit malformed/ambiguous evidence errors.

- `RunRecoverySnapshot::current_awaiting_occurrence` projects the current exact Run's original Awaiting cursor from its existing committed prefix; rescheduling retains that occurrence and unavailable historical facts remain unknown.
- `agent::awaiting` exposes typed public tool-review presentation. Opaque attempt
  executors may attach this optional display snapshot to their committed ticket;
  it grants no reply capability and legacy tickets remain unchanged.
  The actual Message source is independent of review availability. Opaque
  `Operation::reported_input_json` retains the same already-public normalized
  ToolUse input as exact text; it is distinct from schema-redacted arguments.

- `agent::content::elide_tool_result_images` replaces tool-result images with a text note while preserving the result pairing and other content.

- `thread::usage::{ThreadUsage, ThreadUsageKey, THREAD_USAGE_STATE_KEY}`: committed Thread token usage, moved here from `awaken-runtime-contract::llm`.
- `thread::background_task::{BACKGROUND_TASK_STATE_PREFIX, background_task_state_key, committed_task_slot, committed_task_attempt}`: the committed BackgroundTask slot's state key and the exact origin, holder and nonzero epoch of its current attempt, so platform crates read a Task's held coordinates without depending on `awaken-ext-background-task`.
- `credential::CredentialHandlingMode` and `CredentialExecutionPolicy::{handling_mode, application_managed}`.
- `RunRecoverySnapshot` read accessors and `message::Id` agent-input constructors.
