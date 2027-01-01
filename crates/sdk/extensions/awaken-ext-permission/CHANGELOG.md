# Changelog

Notable changes to `awaken-ext-permission`. Versions follow the [SDK versioning policy](../../../../docs/design/sdk-versioning.md); the first entry is compared with the SDK baseline `50b3f3e22d` (`1.0.0`).

## [2.0.0] - Unreleased

### Breaking

- Follows `awaken-runtime-contract` `2.0.0` public dependency identity.

### Added

- `AsyncAutoPermissionEvaluator` and `SyncAutoEvaluatorAdapter`.

## [1.1.0] - Unreleased

### Added

- `AsyncAutoPermissionEvaluator`, `AutoContextProvider`, `SyncAutoEvaluatorAdapter`, and `RuleBasedToolPermissionPolicy::{with_async_auto_evaluator, with_context_provider}` for asynchronous, context-aware `auto` permission evaluation with `process_bound()` delegation and monotonic narrowing checks.

## [1.0.1] - 2026-12-27

- Align workspace version for the Awaken 1.0.1 patch release (no public API changes).

## [1.0.0] - 2026-12-03

### Breaking

- Its public API names types of `awaken-agent-contract` 2.0 and `awaken-runtime-contract` 2.0; a caller upgrades them together, because a 1.x type is a different type.
