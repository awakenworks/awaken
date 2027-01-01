# `@awaken/server`

Server-only Awaken BFF SDK for the user-blind Awaken HTTP extensions that sit alongside the official `@anthropic-ai/sdk`:

1. Minting/revoking short-lived browser `aat_*` capability tokens (`mintSessionToken`, `revokeSessionToken`), suspending idle sandboxes (`suspendSession`), and configuring per-Session retention (`getSessionRetention`, `patchSessionRetention`) on standard Managed Sessions (`/v1/awaken/sessions/{id}/{tokens,suspend,retention}`);
2. Reading and incrementally patching Awaken-native Agent extensions (`getAgentExtensions`, `patchAgentExtensions` on `/v1/awaken/agents/{id}/extensions`) and discovering ready models (`listActiveCatalogModels` on `/v1/config/catalog`);
3. Mounting a Web-standard BFF token route (`createClientTokenHandler`) in Next.js, Hono, Workers, or Node with a mandatory `authorize(request, context)` callback so end-user RBAC/ownership checks stay strictly in your application.

## Mechanism-Level Browser Protection

- The `"browser"` conditional export resolves to `browser-refusal.js` and throws `AwakenBrowserUsageError` at module evaluation time so no server code or `AWAKEN_API_KEY` usage can be bundled for browsers.
- `AwakenServerClient` and `createClientTokenHandler` also assert server runtime on construction and on every HTTP request before `fetch`.
