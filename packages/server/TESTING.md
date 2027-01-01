# Testing Design — `@awaken/server`

This suite verifies the server-only BFF contract using explicit cause/effect
decision tables so every security boundary, validation rule, and error mapping
fails closed before touching network or leaking secrets.

## Decision Tables

### DT-SERVER-ENV & DT-BROWSER-EXPORT — Mechanism-Level Browser Refusal
| Rule | Condition | Expected Effect |
|---|---|---|
| E1 | `window` exists | `createAwakenServerClient` and `createClientTokenHandler` throw `AwakenBrowserUsageError` with 0 fetch calls |
| E2 | `document` exists (without `window`) | Throws `AwakenBrowserUsageError` with 0 fetch calls |
| E3 | Runtime flips to browser before request | `#request` re-checks `assertServerRuntime()` and throws before `fetch` |
| E4 | Bundler selects `"browser"` conditional export (`dist/browser-refusal.js`) | Evaluating the module throws `AwakenBrowserUsageError` immediately |
| E5 | Real browser bundler (`esbuild --platform=browser --conditions=browser`) | Resolves `browser-refusal.js`, excludes server endpoints, and throws on evaluation |

### DT-TOKEN-INPUT — Client-Side Validation & Wire Contract
| Rule | Condition | Expected Effect |
|---|---|---|
| T1 | Both `sessionId` and `createSession` supplied | Throws `AwakenValidationError`, 0 fetch calls |
| T2 | Neither `sessionId` nor `createSession` supplied | Throws `AwakenValidationError`, 0 fetch calls |
| T3 | Blank `externalThreadId`, `expiresInSeconds <= 0` or `> 900`, empty `protocols`/`operations`, bad `idempotencyKey`, credentials in `baseUrl` | Throws `AwakenValidationError`, 0 fetch calls |
| T4 | Valid `createSession` (string or `{ id, version }`, omitted `environmentId`) | Sends `POST /v1/awaken/client-sessions` with `client_access`, `Bearer <apiKey>`, `redirect: "error"`, optional `Idempotency-Key` & `anthropic-workspace-id` |
| T5 | Valid `sessionId` attach | Sends `{ external_thread_id, session_id }` without `create_session` |
| T6 | Malformed / incomplete upstream JSON | Fails closed with `AwakenApiError` |
| T7 | Upstream `401`/`409`/`422`/`503` Problem Details | Throws `AwakenApiError` preserving status/detail without exposing `apiKey` |

### DT-BFF-HANDLER — Web-Standard BFF Route Handler
| Rule | Condition | Expected Effect |
|---|---|---|
| H1 | Non-`POST` method | `405`, `Allow: POST`, `Cache-Control: no-store`, 0 Awaken calls |
| H2 | Invalid JSON or missing/blank `external_thread_id` | `400`, `Cache-Control: no-store`, 0 Awaken calls |
| H3 | `authorize()` returns `null` / `undefined` | `401`, `Cache-Control: no-store`, 0 Awaken calls |
| H4 | `authorize()` returns `{ sessionId }` | Mints token, skips `onSessionCreated`, omits `session_id` from browser JSON by default, sets `Cache-Control: no-store` |
| H5 | `authorize()` returns `{ createSession }` | Mints token, awaits `onSessionCreated({ externalThreadId, sessionId })`, returns `200` + `Cache-Control: no-store` |
| H6 | Concurrent duplicate `createSession` with same `idempotencyKey` | Coalesces to 1 Awaken call & 1 `onSessionCreated`; distinct users without matching `idempotencyKey` never coalesce |
| H7 | `onSessionCreated` throws | Fails closed `500`, leaks neither DB message nor `apiKey` |
| H8 | Upstream `409`/`503` | Maps to `409`/`502`, leaks neither upstream body nor `apiKey` |

### DT-SANDBOX-SUSPEND & Revocation
| Rule | Condition | Expected Effect |
|---|---|---|
| S1 | `200 OK` (`hibernated` + `checkpoint_id` or `unmaterialized`) | Returns `{ sessionId, sandboxState, checkpointId?, accepted: false }` |
| S2 | `202 Accepted` (`suspending`) | Returns `{ sessionId, sandboxState: "suspending", accepted: true }` |
| S3 | `409 Conflict` or `404 Not Found` | Throws `AwakenApiError` with exact status |
| S4 | `revokeClientSessionToken(sid, id)` / deprecated `revokeClientToken(id)` -> `204 No Content` | Sends `DELETE /v1/awaken/client-sessions/{sid}/tokens/{id}` (or legacy `/v1/awaken/client-tokens/{id}`) and resolves `void` |
| CS1 | Client Sessions CRUD, cursor pagination, `confirm`, `suspend`, bounded `trace?limit=2`, and `listActiveCatalogModels()` | Filters catalog strictly on `status === "active"`, strips `client_token` from list/get reads, and propagates `truncated` / `next_page` on bounded trace |

## Running

```bash
pnpm --filter @awaken/server test
```
