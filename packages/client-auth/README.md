# `@awaken/client-auth`

Browser-safe short-lived client-token lifecycle helper for Vercel AI SDK (`ai`) and AG-UI (`@ag-ui/client`).

- Never accepts or transmits `AWAKEN_API_KEY`.
- Single-flight token fetch from your application's BFF (`tokenEndpoint`), proactive silent renewal before `expires_at`, and bounded single-retry on `401 Unauthorized`.
- Allowlist-only destination confinement: refuses to send `Authorization: Bearer <client_token>` to any backend/management API (`/v1/sessions`, `/v1/awaken/sessions/.../sandbox/suspend`, `/v1/config/*`), foreign thread, or foreign origin before calling `fetch`, with `credentials: "omit"` and `redirect: "error"`.
