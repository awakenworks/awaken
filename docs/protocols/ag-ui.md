# Awaken Protocol Contract — AG-UI (`@ag-ui/client`)

> **Scope (First-Class Event & Shared-State Frontend)**: Event-driven integration over Awaken's **AG-UI** protocol. Prefer [ai-sdk.md](ai-sdk.md) for standard chat + turnkey in-chat tool approvals; choose AG-UI when your app relies on bidirectional shared `state`, frontend tools, CopilotKit, or live interactive canvases. Pair with [llms-app-starter.en.md](../llms-app-starter.en.md).

## 1. Required SDK
- Install `@ag-ui/client` (official `HttpAgent`).

## 2. Exact Endpoints & Capability Token (No `anthropic-beta` Header)
- `POST /v1/ag-ui` — Accepts an AG-UI run input (`threadId`, `runId`, `messages`, `tools`, `context`, `state`) and streams AG-UI SSE events (`RUN_STARTED`, `TEXT_MESSAGE_*`, `TOOL_CALL_*`, `RUN_FINISHED`, `RUN_ERROR`).
- `GET /v1/ag-ui/threads/:tid/messages` (optional `?size=50&cursor=...`) — Returns authoritative committed history `{ "items": AgUiMessage[], "cursor": string | null }`.
- `GET /v1/ag-ui/threads/:tid/children` — Lists coordinated child subagent threads (`{ "items": [{ id: "sthr_*", parent_thread_id, target_kind, agent_id, latest_run_id }] }`); the same parent Session `aat_*` token covers flat child `GET /v1/ag-ui/threads/:sthr/messages` and isolated `DELETE /v1/ag-ui/threads/:sthr/runs` (while forbidding free-form `POST` to child threads and cross-session access with `403`).
- `DELETE /v1/ag-ui/threads/:tid/runs` — Explicitly stops an active run (`202 Accepted` with `{ id, thread_id }` receipt).
- **Frontend ↔ Backend Auth Flow**: Your backend authenticates end-users, verifies DB ACL (`conversation_id -> awaken_session_id`; Awaken stays blind to your `user`/`owner`/`tenant`), creates standard Sessions via official `@anthropic-ai/sdk` `beta.sessions.create()`, and mints short-lived `aat_*` tokens via `POST /v1/awaken/sessions/:id/tokens` with `protocols: ["ag-ui"]`, `operations: ["thread.run", "thread.messages.read"]` (or `["thread.messages.read"]` for read-only views), and optional `allowed_origin` pinning.
- The `threadId` in the AG-UI payload **must exactly match** the `external_thread_id` bound to the `aat_*` token.

## 3. Browser Integration (History Hydration + Async Renewal + `HttpAgent` + Stop)
```ts
import { HttpAgent } from '@ag-ui/client';

async function getValidToken() {
  const cur = tokenRef.current;
  if (cur && Date.parse(cur.expires_at) - Date.now() > 30_000) return cur;
  const fresh = await fetch(`/api/conversations/${encodeURIComponent(conversationId)}/token`, { method: 'POST', credentials: 'same-origin' }).then((r) => r.json());
  tokenRef.current = fresh;
  return fresh;
}

async function hydrateHistory(dataPlaneBase: string, threadId: string) {
  const grant = await getValidToken();
  const { items } = await fetch(`${dataPlaneBase}/v1/ag-ui/threads/${encodeURIComponent(threadId)}/messages`, {
    headers: { Authorization: `Bearer ${grant.access_token}` },
  }).then((r) => r.json());
  return items;
}

const grant = await getValidToken();
const agent = new HttpAgent({
  url: grant.endpoints.ag_ui, // e.g. https://client.awaken.dev/v1/ag-ui (public hosted) or /awaken/v1/ag-ui (proxy)
  threadId: grant.thread_id,
  headers: { Authorization: `Bearer ${grant.access_token}` },
});
await agent.runAgent({ runId: crypto.randomUUID() }, {
  onTextMessageContentEvent: ({ event }) => appendDelta(event.delta),
  onRunFinishedEvent: () => markIdle(),
  onRunErrorEvent: ({ event }) => showError(event.message),
});
// Stop: DELETE ${dataPlaneBase}/v1/ag-ui/threads/:tid/runs (wait for 202)
```

## 4. Data-Plane Delivery (Public Hosted Direct vs Proxy) & Retry Rules
- **Mode A — Public Hosted Direct Data-Plane (Recommended, zero SSE proxy code)**: Configure `browser_origins` and `client_base_url` on Awaken and pass `allowed_origin` when minting `aat_*`; CORS permits `GET/HEAD/POST/DELETE` on `/v1/ag-ui*` while keeping control-plane routes 100% closed.
- **Mode B — Optional Same-Origin Narrow Proxy (Private Internal Awaken)**: Whitelist ONLY `POST /v1/ag-ui`, `GET /v1/ag-ui/threads/:tid/messages`, and `DELETE /v1/ag-ui/threads/:tid/runs`. Forward only browser `Bearer aat_*` (never fall back to `AWAKEN_API_KEY`), listen to `res.on('close')`, disable SSE buffering, and pipe via `Readable.fromWeb(upstream.body).pipe(res)`.
- **Inspect before retry**: After an uncertain network failure, call `GET .../messages` first; if retrying, preserve the **exact original `runId` and message IDs** for idempotent deduplication.
