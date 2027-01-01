# Changelog

Notable changes to `awaken-ext-mcp`. Versions follow the [SDK versioning policy](../../../../docs/design/sdk-versioning.md); the first entry is compared with the SDK baseline `50b3f3e22d` (`0.1.0`).

## [2.0.0] - Unreleased

### Breaking

- Follows `awaken-runtime-contract` `2.0.0` public dependency identity (ADR-0086).

## [1.0.1] - 2026-12-27

- Align workspace version for the Awaken 1.0.1 patch release (no public API changes).

## [1.0.0] - 2026-12-03

### Breaking

- HTTP authentication failures use `McpTransportError::AuthenticationRequired` from the pending `awaken-mcp-wire` `0.2.0`; callers classify the typed variant instead of parsing a `ServerError` message.
- Its public API names types of `awaken-agent-contract` 2.0, `awaken-tool-contract` 2.0 and `awaken-runtime-contract` 2.0; a caller upgrades them together, because a 1.x type is a different type.

### Added

- Existing `sensitive` APIs directly re-export the single implementation in
  `awaken-tool-contract`; their signatures and three-marker behavior are retained.

- `McpPlugin::manifest_for` and `StdioTransport::tool_call_timeout`.
