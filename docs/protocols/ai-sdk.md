# Awaken Protocol Contract — Vercel AI SDK (v5 / v6 / v7)

> **Scope (Preferred Browser Frontend)**: Streaming chat & native zero-polling tool approvals over Awaken's Vercel **AI SDK UI Message Stream v1** (`x-vercel-ai-ui-message-stream: v1`). For bidirectional shared `state`, frontend tools, or CopilotKit apps, use [ag-ui.md](ag-ui.md). Pair with [llms-app-starter.en.md](../llms-app-starter.en.md).

## 1. Required SDK Versions
- Install **`ai@^7` + `@ai-sdk/react@^4`** (Awaken is compatible with `ai@5/6/7` + `@ai-sdk/react@2/3/4` using `DefaultChatTransport` and `{ id, role, parts }` UI messages).
- **Never install AI SDK v4 (`@ai-sdk/react@1.x`)** — incompatible wire format.

## 2. Exact Endpoints (No `anthropic-beta` Header)
- `POST /v1/ai-sdk/chat` — **Native Vercel AI SDK `DefaultChatTransport` endpoint** (`grant.endpoints.ai_sdk_chat`): accepts native `{ "id": "<thread_id>", "messages": [...] }` and streams UI Message Stream v1 SSE. Pairs with `GET /v1/ai-sdk/chat/:tid/stream` so `resume: true` works out of the box with zero URL glue.
- `POST /v1/ai-sdk/threads/:tid/runs` — Thread-pinned alias (`grant.endpoints.ai_sdk`), streams AI SDK UI Message Stream v1 SSE response.
- `GET /v1/ai-sdk/threads/:tid/messages` — Returns `{ "items": UIMessage[] }` (authoritative committed history + pending `approval-requested` parts).
- `DELETE /v1/ai-sdk/threads/:tid/runs` — Explicitly stops an active run (`202 Accepted` with `{ id, thread_id }` receipt).
- `GET /v1/ai-sdk/threads/:tid/stream?after=<message_id>` (and `GET /v1/ai-sdk/chat/:tid/stream`) — Reattaches to an in-flight run after reload/disconnect (`204 No Content` when idle).
- **Multi-Agent Sub-Threads (Flat URLs, Same Session `aat_*`)**:
  - `GET /v1/ai-sdk/threads/:tid/children` — Lists coordinated child subagent threads (`{ "items": [{ id: "sthr_*", parent_thread_id, target_kind, agent_id, latest_run_id }] }`).
  - `GET /v1/ai-sdk/threads/:sthr/messages`, `GET /v1/ai-sdk/threads/:sthr/stream`, and `DELETE /v1/ai-sdk/threads/:sthr/runs` — Automatically authorized by the parent Session's `aat_*` token to inspect, live-stream, or stop an individual subagent without affecting the primary thread. Free-form `POST` to a child thread and cross-session access are rejected with `403`.
- **Frontend ↔ Backend Auth Flow**: Your backend authenticates end-users, verifies DB ACL (`conversation_id -> awaken_session_id`; Awaken stays blind to your `user`/`owner`/`tenant`), creates standard Sessions via official `@anthropic-ai/sdk` `beta.sessions.create()`, optionally sets per-Session idle cleanup via `PATCH /v1/awaken/sessions/:id/retention`, and mints short-lived `aat_*` tokens via `POST /v1/awaken/sessions/:id/tokens` (300s default, 900s max, optional `allowed_origin` pinning, `Cache-Control: no-store`, kept strictly in JS memory).

## 3. React Integration (Async Pre-Expiry Renewal + Reload + Stop)
```tsx
import { useChat } from '@ai-sdk/react';
import { DefaultChatTransport, lastAssistantMessageIsCompleteWithApprovalResponses } from 'ai';

async function getValidToken(): Promise<{ access_token: string; expires_at: string; thread_id: string; endpoints: { ai_sdk?: string; ai_sdk_messages?: string } }> {
  const cur = tokenRef.current;
  if (cur && Date.parse(cur.expires_at) - Date.now() > 30_000) return cur;
  const fresh = await fetch(`/api/conversations/${encodeURIComponent(conversationId)}/token`, { method: 'POST', credentials: 'same-origin' }).then((r) => r.json());
  tokenRef.current = fresh;
  return fresh;
}

// Hydrate authoritative history on load / session switch (works identically against
// public hosted client_base_url endpoints OR a private same-origin proxy):
// const grant = await getValidToken();
// const { items } = await fetch(grant.endpoints.ai_sdk_messages!, {
//   headers: { Authorization: `Bearer ${grant.access_token}` },
// }).then((r) => r.json());
// setMessages(items);

const transport = useMemo(() => new DefaultChatTransport({
  api: runEndpointUrl, // grant.endpoints.ai_sdk (e.g. https://client.awaken.dev/v1/ai-sdk/threads/:tid/runs)
  headers: async () => ({ Authorization: `Bearer ${(await getValidToken()).access_token}` }),
}), [runEndpointUrl]);

const { messages, sendMessage, setMessages, stop, addToolApprovalResponse, status, error } = useChat({
  id: threadId,
  transport,
  sendAutomaticallyWhen: lastAssistantMessageIsCompleteWithApprovalResponses,
});

// Send: await sendMessage({ text: input });
// Stop: wait for 202 acknowledgement, then stop()
async function handleStop() {
  const grant = await getValidToken();
  await fetch(runEndpointUrl, {
    method: 'DELETE',
    headers: { Authorization: `Bearer ${grant.access_token}` },
  });
  stop();
}
```

## 4. Native In-Chat Tool Approval (Zero Polling)
Awaken natively streams `ToolApprovalRequest` over AI SDK SSE and preserves pending approvals across page refresh in `GET .../messages`:
- Render approval controls when `part.state === 'approval-requested'` and `part.approval?.id` is present:
  ```tsx
  <button onClick={() => addToolApprovalResponse({ id: part.approval.id, approved: true })}>Allow</button>
  <button onClick={() => addToolApprovalResponse({ id: part.approval.id, approved: false })}>Deny</button>
  ```
- Only use backend official `@anthropic-ai/sdk` `awaken.beta.sessions.events.list(sid)` + `events.send(sid, { events: [{ type: 'user.tool_confirmation', tool_use_id, result }] })` for role-separated approval inboxes or headless sessions.

## 5. Data-Plane Delivery: Public Hosted Direct Mode (Recommended) vs Same-Origin Proxy
- **Mode A — Public Hosted Direct Data-Plane (Zero SSE proxy code in BFF/Serverless/Mobile)**: Configure `browser_origins = ["https://app.example.com"]` and `client_base_url = "https://client.awaken.dev"` on Awaken, pass `allowed_origin: "https://app.example.com"` when calling `POST /v1/awaken/sessions/:id/tokens`, and let the browser talk directly to `grant.endpoints.ai_sdk` / `ai_sdk_messages` (`GET/HEAD/POST/DELETE` CORS is enabled ONLY on `/v1/ai-sdk/*` and `/v1/ag-ui*`; control-plane routes stay 100% closed; `Access-Control-Allow-Credentials` is never emitted).
- **Mode B — Optional Narrow Same-Origin Proxy (Private Internal Awaken, Node 22 + Express)**:
1. Whitelist ONLY `GET .../messages`, `GET .../stream`, and `POST|DELETE .../runs`;
2. Require client `Authorization: Bearer aat_*` (**never** fall back to `AWAKEN_API_KEY`);
3. Always listen to `res.on('close')` (**never** `req.on('close')`).
```js
import { Readable } from 'node:stream';

const allowed = (resource === 'messages' && req.method === 'GET') || (resource === 'runs' && ['POST', 'DELETE'].includes(req.method));
if (!allowed) return res.status(404).end();
if (!req.headers.authorization?.startsWith('Bearer ')) return res.status(401).json({ error: 'Missing token' });

const abortController = new AbortController();
res.on('close', () => { if (!res.writableEnded) abortController.abort(); });
const upstream = await fetch(`${AWAKEN_BASE_URL}/v1/ai-sdk/threads/${encodeURIComponent(tid)}/${resource}`, {
  method: req.method,
  headers: {
    authorization: req.headers.authorization,
    accept: req.headers.accept || 'application/json',
    ...(req.headers['content-type'] ? { 'content-type': req.headers['content-type'] } : {}),
  },
  ...(req.method === 'POST' ? { body: JSON.stringify(req.body) } : {}),
  signal: abortController.signal,
});
res.status(upstream.status);
for (const h of ['content-type', 'x-vercel-ai-ui-message-stream']) {
  const v = upstream.headers.get(h);
  if (v) res.setHeader(h, v);
}
if (upstream.headers.get('content-type')?.includes('text/event-stream')) {
  res.setHeader('Cache-Control', 'no-cache, no-transform');
  res.setHeader('X-Accel-Buffering', 'no');
}
if (upstream.status === 202 || upstream.status === 204 || !upstream.body) return res.end();
Readable.fromWeb(upstream.body).pipe(res);
```
