# Changelog

Notable changes to `awaken-provider-genai`. Versions follow the [SDK versioning policy](../../../../docs/design/sdk-versioning.md); the first entry is compared with the SDK baseline `50b3f3e22d` (`1.0.0`).

## [2.0.0] - Unreleased

### Breaking

- Follows `awaken-runtime-contract` `2.0.0` public dependency identity (ADR-0086).

## [1.0.1] - 2026-12-27

- Align workspace version for the Awaken 1.0.1 patch release (no public API changes).

## [1.0.0] - 2026-12-03

### Added

- `shape_tool_result_images` and the `MAX_TOOL_IMAGES_PER_STEP`, `MAX_TOOL_IMAGES_PER_REQUEST`, and `MAX_TOOL_IMAGE_BYTES_PER_REQUEST` bounds expose the existing per-attempt tool-image request shaping. Committed transcript images remain unchanged.

### Breaking

- The `genai` dependency upgrades to the stable registry release `0.7.6` and is now fully encapsulated behind `awaken-provider-genai`: `AdapterKind` is an Awaken-owned `#[non_exhaustive]` enum (`OpenAI`, `Anthropic`, `Gemini`, `Vertex`), and `with_client_for_adapter` plus the raw `genai` wire-mapping helpers (`to_genai_request*`, `from_genai_*`, `map_*`) are no longer exported.
- `GenaiExecutor::effect_scope` and `OpenAiResponsesExecutor::effect_scope` are removed; `provider_model_effect_scope` returns `model_operation::reentry::ModelEffectScope`.
- Its public API names types of `awaken-agent-contract` 2.0 and `awaken-runtime-contract` 2.0; a caller upgrades them together, because a 1.x type is a different type.
