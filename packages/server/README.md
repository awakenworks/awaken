# `@awaken/server`

Server-only Awaken BFF SDK for:

1. Issuing and revoking short-lived browser client tokens (`POST/DELETE /v1/awaken/client-tokens`);
2. Explicitly suspending idle Session sandboxes while keeping Sessions resumable (`POST /v1/awaken/sessions/{id}/sandbox/suspend`);
3. Mounting a Web-standard BFF token route (`createClientTokenHandler`) in Next.js, Hono, Workers, or Node.

## Mechanism-Level Browser Protection

- The `"browser"` conditional export resolves to `browser-refusal.js` and throws `AwakenBrowserUsageError` at module evaluation time so no server code or `AWAKEN_API_KEY` usage can be bundled for browsers.
- `AwakenServerClient` and `createClientTokenHandler` also assert server runtime on construction and on every HTTP request before `fetch`.
