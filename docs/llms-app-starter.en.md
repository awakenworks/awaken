# Awaken Agents Application Starter Contract (`llms-app-starter.txt`)

> **Scope**: 100% application-neutral, machine-readable contract (`< 10 KB`) for any Coding Agent or LLM building a Web, desktop, or backend application on top of Awaken Agents 1.0. Assumes no industry, UI style, or product category. Compose **Core Contract + opt-in orthogonal modules M1–M4** directly with official `@anthropic-ai/sdk` and `@ai-sdk/react` — zero custom SDK required.

---

## 1. Architecture & Security Invariants (Non-Negotiable)

1. **Zero Custom Agent Loop**: Never call upstream LLM inference endpoints (OpenAI / Anthropic / DeepSeek / Gemini) directly or write a local tool loop. Delegate all reasoning, sandboxing, tools, and recovery to Awaken.
2. **Single History Authority**: Your application database stores **only the thin mapping** `conversation_id <-> { user_id, agent_id, managed_session_id, external_thread_id, title }`. Never duplicate chat transcripts; reload committed history directly from Awaken.
3. **Zero Service Secrets in Browser**: `AWAKEN_API_KEY` stays strictly on the backend. Browsers only receive a backend-minted **300-second** `application-access-token` held in memory (never `localStorage`, `sessionStorage`, or `VITE_*`).
4. **Identity & API Key Distinction**:
   - `identity_mode = "no-login"` (local development only): pass a local placeholder such as `local-no-login`; no key creation needed.
   - `identity_mode = "self-managed"` (protected / production): open Awaken Console → Access (`/w/default/access`), create a dedicated `workspace_admin` Workspace service API key, and set `AWAKEN_API_KEY` on the backend (**never confuse it with an upstream model provider key**).
5. **Publish Before Running**: Unpublished drafts cannot start a Session. Always call `/publish` after creating or updating an Agent config.
6. **Fail-Closed & No Fake Placeholders**:
   - Propagate upstream errors (`502` / `401`). Never fabricate a `mock_token`, interpolate `AWAKEN_API_KEY` into fallback responses, or fall back to `AWAKEN_API_KEY` inside the browser proxy.
   - Never fake file uploads, tool approvals, or artifact downloads with `alert()`, hardcoded fixtures, or local-only `useState`.

---

## 2. Exact HTTP & Header Contract (Never Invent Routes or Fields)

> **Header rule**: The four `anthropic-beta` headers below are **mutually exclusive — never combine them**. Control API, `/v1/awaken/*`, `/v1/application-access-tokens`, `/v1/ai-sdk/*`, `/v1/ag-ui*`, and `/v1/deployments` take **no** `anthropic-beta` header.

| Route Family | Exact Path | `anthropic-beta` Header |
| --- | --- | --- |
| Control Plane (Agents) | `PUT /v1/config/agents/:id`<br>`POST /v1/config/agents/:id/publish`<br>`PUT /v1/config/agents/:id/resources` | **none** |
| **Native Browser Token (Recommended)** | `POST /v1/awaken/client-tokens` (1-step create/bind + token)<br>`DELETE /v1/awaken/client-tokens/:id` (revoke) | **none** |
| Explicit Sandbox Hibernate (Server-Only) | `POST /v1/awaken/sessions/:sid/sandbox/suspend` | **none** |
| Low-Level Batch Browser Token | `POST /v1/application-access-tokens` (compat / multi-binding) | **none** |
| Browser AI SDK / AG-UI Ingress | `GET /v1/ai-sdk/threads/:tid/messages`<br>`POST\|DELETE /v1/ai-sdk/threads/:tid/runs`<br>`POST /v1/ag-ui` | **none** |
| Scheduled Deployments | `POST /v1/deployments`<br>`POST /v1/deployments/:id/run` | **none** |
| Managed Sessions & Approvals | `POST /v1/sessions` (**no** `/v1/managed_sessions` or `/v1/threads`)<br>`GET\|POST /v1/sessions/:sid/events` | `managed-agents-2026-04-01` |
| Files (Uploads & Artifacts) | `POST /v1/files`, `GET /v1/files/:fid/content` | `files-api-2025-04-14` |
| Skills | `POST /v1/skills` (multipart: `file` filename **must be literal `SKILL.md`** + `display_title`) | `skills-2025-10-02` |
| Persistent Memory Stores | `POST /v1/memory_stores` | `agent-memory-2026-07-22` |

### Exact Request Payloads (Use Field Names Verbatim)

#### (A) Configure & Publish Agent (`PUT /v1/config/agents/:id` → `POST .../publish`)
```json
{
  "id": "my-agent-id",
  "name": "Display Name",
  "description": "Concise agent purpose",
  "model": { "id": "<ready model id from AWAKEN_MODEL_ID or GET /v1/config/catalog; do not hardcode default>" },
  "system": "System instruction text",
  "tools": [{
    "type": "agent_toolset_20260401",
    "configs": [
      { "name": "read", "enabled": true, "permission_policy": { "type": "always_allow" } },
      { "name": "write", "enabled": true, "permission_policy": { "type": "always_ask" } }
    ],
    "default_config": { "enabled": false, "permission_policy": { "type": "always_ask" } }
  }],
  "tool_overrides": [],
  "mcp_servers": [],
  "skills": [{ "type": "custom", "skill_id": "skill_xxx", "version": "latest" }],
  "plugins": [],
  "plugin_config": {},
  "context_policy": { "kind": "keep_last", "keep_last": 16 },
  "max_steps": 8
}
```
> Note: When no plugins are enabled, keep `"plugins": []` and `"plugin_config": {}`.

#### (B) Recommended 1-Step Browser Token + Session (`POST /v1/awaken/client-tokens`, no `anthropic-beta`)
First turn (atomic Session creation with `Idempotency-Key` header; `environment_id` is optional — omit to use the default Environment):
```json
{
  "external_thread_id": "thr_conv_1",
  "create_session": { "agent": "my-agent-id", "title": "Conversation title" },
  "protocols": ["ai-sdk", "ag-ui"],
  "operations": ["thread.run", "thread.messages.read"],
  "expires_in_seconds": 900
}
```
Renewal or existing Session (pass `session_id` instead of `create_session`; never creates a duplicate Session):
```json
{
  "external_thread_id": "thr_conv_1",
  "session_id": "sesn_...",
  "protocols": ["ai-sdk", "ag-ui"],
  "operations": ["thread.run", "thread.messages.read"],
  "expires_in_seconds": 900
}
```
> Returns `{ "token_id", "access_token", "expires_at", "session_id", "thread_id", "agent_id", "endpoints": { "ai_sdk", "ag_ui", "messages", "stop" } }`. Always reply to the browser with `Cache-Control: no-store`. Browser tokens are rejected (`401`) on `/v1/awaken/client-tokens` and `/v1/awaken/sessions/:sid/sandbox/suspend`.

#### (C) Low-Level Session & Batch Token (`POST /v1/sessions` + `POST /v1/application-access-tokens`)
Use when managing Sessions directly via `@anthropic-ai/sdk` (`anthropic-beta: managed-agents-2026-04-01`, optional `environment_id`) or issuing multi-binding tokens; there is **no `/v1/threads` endpoint**. To release sandbox compute early from your backend (next turn auto-restores), call `POST /v1/awaken/sessions/:sid/sandbox/suspend`.

---

## 3. Minimal BFF Security Boundary (Copy-Safe Reference, Node 22 Native `fetch`)

```js
// 1) POST /api/connection: authorize user + same-origin check, then mint short-lived token (or use @awaken/server)
if (req.headers.origin && req.headers.origin !== `http://${req.headers.host}`) {
  return res.status(403).json({ error: 'Foreign origin' });
}
const r = await fetch(`${AWAKEN_BASE_URL}/v1/awaken/client-tokens`, {
  method: 'POST',
  headers: { Authorization: `Bearer ${AWAKEN_API_KEY}`, 'content-type': 'application/json' },
  body: JSON.stringify({
    external_thread_id: conv.external_thread_id,
    session_id: conv.managed_session_id,
    protocols: ['ai-sdk'],
    operations: ['thread.run', 'thread.messages.read'],
    expires_in_seconds: 900,
  }),
});
if (!r.ok) return res.status(502).json({ error: 'Token issuance failed' });
const grant = await r.json();
res.setHeader('Cache-Control', 'no-store');
res.json({ access_token: grant.access_token, expires_at: grant.expires_at, thread_id: grant.thread_id, endpoints: grant.endpoints });

// 2) Narrow same-origin streaming proxy: /awaken/v1/ai-sdk/threads/:tid/:resource
const allowed = (resource === 'messages' && req.method === 'GET')
  || (resource === 'runs' && ['POST', 'DELETE'].includes(req.method));
if (!allowed) return res.status(404).end();
if (!req.headers.authorization?.startsWith('Bearer ')) {
  return res.status(401).json({ error: 'Missing application token' });
}
const upstreamRes = await fetch(`${AWAKEN_BASE_URL}/v1/ai-sdk/threads/${encodeURIComponent(tid)}/${resource}`, {
  method: req.method,
  headers: {
    authorization: req.headers.authorization,
    accept: req.headers.accept || 'application/json',
    ...(req.headers['content-type'] ? { 'content-type': req.headers['content-type'] } : {}),
  },
  ...(req.method === 'POST' ? { body: JSON.stringify(req.body) } : {}),
  signal: abortController.signal,
});
```

---

## 4. Composable Orthogonal Capability Modules (Select What the App Needs)

### M1 · Streaming Chat & Lossless Refresh (`@ai-sdk/react`)
- On mount or conversation switch, call `POST /api/connection` to hold `{ access_token, thread_id }` in memory.
- Immediately call `GET /awaken/v1/ai-sdk/threads/${thread_id}/messages` with `Authorization: Bearer ${access_token}` and hydrate `setMessages(body.items)`.
- Point `useChat` at **`api: /awaken/v1/ai-sdk/threads/${thread_id}/runs`** (must include `/runs`). Explicit Stop calls `DELETE /awaken/v1/ai-sdk/threads/${thread_id}/runs` (expects `202`).

### M2 · Files, Skills & Persistent Memory
- **Files**: Browser uploads to BFF `POST /api/files` → backend forwards `POST /v1/files` (`anthropic-beta: files-api-2025-04-14`), mounts read-only via Agent/Session resources, and serves outputs via `/v1/files/:fid/content`.
- **Skills**: `POST /v1/skills` (`anthropic-beta: skills-2025-10-02`) with `form.append('file', blob, 'SKILL.md')` (the 3rd argument **must be literal `'SKILL.md'`**) + `form.append('display_title', title)`, bound via `skills: [{ type: "custom", skill_id, version: "latest" }]`.
- **Memory**: `POST /v1/memory_stores` (`anthropic-beta: agent-memory-2026-07-22`), bound via Agent `resources` (`kind: "memory_store"`, `access: "read_write"`).

### M3 · Approvals, State Machines, Multi-Agent, Schedules & Evaluations
- **Human Tool Approval**: Backend `POST /api/conversations/:id/confirm` forwards to `POST /v1/sessions/:sid/events` (`anthropic-beta: managed-agents-2026-04-01`):
  ```json
  { "events": [{ "type": "user.tool_confirmation", "tool_use_id": "<id>", "result": "allow" }] }
  ```
- **Declarative State Machine**: Configure `plugins: ["state_machine"]` + `plugin_config.state_machine.machines` with `on_violation: { action: "deny", reason: "..." }`.
- **Multi-Agent Delegation**: Configure `multiagent: { type: "coordinator", agents: [{ type: "agent", id: "<published-specialist-id>" }] }` + `delegation_limits: { max_depth, max_parallel, max_total }`.
- **Scheduled Runs**: `POST /v1/deployments` (`agent`, `environment_id`, `schedule: { type: "cron", expression, timezone }`, `initial_events`) and `POST /v1/deployments/:id/run` (returns an independent `session_id`).
- **Batch Evaluations**: Store immutable `Dataset` and `BatchRun` in your product DB; worker runs one pinned-version `Session` per case with `define_outcome` / `outcome_evaluation`.

### M4 · Dual-Origin Isolated Preview & Immutable Revisions (For Rendered Executable Artifacts)
- Never render Agent-generated HTML/JS/components via `dangerouslySetInnerHTML` or a same-origin `iframe`.
- Serve verified content-addressed artifact bytes from a separate Preview origin (`preview-server`) gated by short-lived HMAC tickets, and exchange element selection / review anchors / viewport metrics over a Nonce-bound `postMessage` bridge.
- Treat Agent submissions as Proposals until host validation commits an immutable `Revision` (`r1 -> r2`); guard acceptance with optimistic locking (`lockVersion`, rejecting stale locks with `409`).

---

## 5. Required Verification Before Delivery
1. **Syntax check**: Run `node --check <file>` on every generated `.mjs` file — zero syntax errors.
2. **Static security scan**: Confirm `web/` contains zero `AWAKEN_API_KEY`, `localStorage`, `sessionStorage`, or upstream LLM URLs, and `server/` contains zero custom tool loops or `AWAKEN_API_KEY` fallbacks.
3. **Contract check**: Confirm zero hallucinated paths (`/v1/managed_sessions`, `/v1/threads`), `useChat` targets `.../runs`, and reload hydrates `GET .../messages` `body.items`.
4. **Live smoke test**: Run seed + conversation create + token exchange + reload against a real local Awaken instance.
