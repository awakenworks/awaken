# Testing Design — `@awaken/client-auth`

This suite verifies browser-side short-lived token lifecycle management and
allowlist destination confinement using deterministic clock injection and
decision tables.

## Decision Tables

### DT-RENEW — Single-Flight, Proactive Renewal, and Bounded 401 Retry
| Rule | Condition | Expected Effect |
|---|---|---|
| R1 | 5 concurrent cold-start `getGrant()` calls | Exactly 1 `POST tokenEndpoint` call; all 5 resolve identical grant |
| R2 | Cached grant with `> refreshBufferMs` remaining | 0 `POST tokenEndpoint` calls (cache hit) |
| R3 | Clock advances into `[expires_at - refreshBufferMs, expires_at]` | Proactive silent renewal fetches fresh token before expiry |
| R4 | Authorized request receives `401 Unauthorized` | Cancels body, refreshes token once, replays exact request at most once; stops if retry also returns `401` |
| R5 | Authorized request receives `403` / `409` / `500` | Does NOT refresh or retry; returns exact response |
| R6 | Token refresh returns different `external_thread_id` or expired `expires_at` | Fails closed with binding/expiry error |
| R7 | BFF `tokenEndpoint` fails (`503`) then recovers | Rejects cleanly, clears `inFlight`, next call succeeds |
| R8 | Concurrent callers coalesce; caller A aborts `signal` mid-flight | Caller A rejects with abort reason; caller B resolves cleanly with 1 BFF call |
| R9 | Non-replayable `ReadableStream` body receives `401` | Invalidates stale cache and returns `401` cleanly without body-unusable crash |

### DT-CONFINEMENT — Allowlist-Only Destination Guard
| Rule | Condition | Expected Effect |
|---|---|---|
| C1 | Authorized `endpoints.ai_sdk`, `/messages`, `/stream`, or `endpoints.ag_ui` on `awakenBaseUrl` origin | Injects `Authorization: Bearer <client_token>`, `credentials: "omit"`, `redirect: "error"`, `cache: "no-store"` |
| C2 | Foreign origin (`https://evil.example/v1/ag-ui`) | Refused before `fetch`; 0 network calls |
| C3 | Backend/management API on same origin (`/v1/sessions`, `/v1/awaken/sessions/s1/sandbox/suspend`, `/v1/config/credentials`) | Refused before `fetch`; 0 network calls |
| C4 | Different thread path (`/v1/ai-sdk/threads/other/runs`) | Refused before `fetch`; 0 network calls |
| C5 | Protocol not granted by token (e.g., `ag_ui` absent) | Refused before `fetch` (`agUiUrl()` & `authorizedFetch("/v1/ag-ui")`) |

### DT-E2E-CHAIN — End-to-End Browser Provider ↔ BFF Handler ↔ Awaken Mock
- Verifies complete chain from `@awaken/client-auth` → `@awaken/server` `createClientTokenHandler` → `POST /v1/awaken/client-sessions` & `/tokens` → `authorizedFetch` → silent renewal → `401` single-retry recovery.
- Verifies `agUiAgentOptions()` and `aiSdkTransportOptions()` inject `authorizedFetch` so long-lived AG-UI and AI SDK sessions (>15 min) automatically renew without static header expiry, and verifies `readMessages()` + `stop()` receipt checking.

## Running

```bash
pnpm --filter @awaken/client-auth test
```
