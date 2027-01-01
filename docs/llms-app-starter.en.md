# Awaken Agents Application Starter Contract (`llms-app-starter.txt`)

> **Scope (L1 Core Contract)**: 100% application-neutral, **Official SDK-First** core contract for any Coding Agent or LLM. Local default server URL is **`http://127.0.0.1:8080`** (configurable via `AWAKEN_BASE_URL`). Read this file first, then load only the matching L2 contract(s):
> - Backend standard resources (Agents / Sessions / Events / Files / Skills / Vaults / Deployments / Dreams) → **Use official `@anthropic-ai/sdk` (Node) / `anthropic` (Python)** (139 compatible operations; automatic types, pagination, and mutually-exclusive beta headers), see [`docs/protocols/managed-agents.md`](protocols/managed-agents.md)
> - Browser frontend (**Vercel AI SDK preferred**) → [`docs/protocols/ai-sdk.md`](protocols/ai-sdk.md) (`ai@^7` + `@ai-sdk/react@^4`, native zero-polling approvals)
> - Browser frontend (**AG-UI first-class**, ideal for shared-state canvases / CopilotKit) → [`docs/protocols/ag-ui.md`](protocols/ag-ui.md) (`@ag-ui/client` `HttpAgent`)
> - Stateless LLM Gateway → [`docs/protocols/llm-gateway.md`](protocols/llm-gateway.md) | MCP & A2A → [`docs/protocols/mcp-a2a.md`](protocols/mcp-a2a.md) | Full index → [`docs/llms.txt`](llms.txt) (`https://awakenworks.com/agents/llms.txt`)

---

## 0. Get, Install & Boot Awaken from Zero

If Awaken Agents is not installed or running on the target machine yet, bootstrap it in 3 commands (single static Rust binary with embedded Console; zero Node.js/Python/Rust runtime required to run the server):

```bash
# 1. Install Awaken Agents binary (Windows PowerShell: irm https://awakenworks.com/install.ps1 | iex)
curl -fsSL https://awakenworks.com/install.sh | sh

# 2. Boot local single-node server (SQLite + OS sandbox, default http://127.0.0.1:8080, no-login dev mode)
awaken all-in-one --no-browser

# 3. Verify server readiness & check for at least one active model offering
curl -fsS http://127.0.0.1:8080/readyz
curl -fsS http://127.0.0.1:8080/v1/config/catalog   # require offerings[].status === "active"
```

- **No active model yet?** Open Console (`http://127.0.0.1:8080/w/default/models`) or `POST /v1/config/provider-connections` to add a BYOK provider key (DeepSeek, OpenAI, Anthropic, Gemini, Kimi, OpenRouter, Ollama/vLLM), or enable an already-logged-in local ACP CLI (`claude`, `codex`, `agy`).
- **Production deployment**: Set `identity_mode = "self-managed"` (or deploy on Kubernetes via `oci://ghcr.io/awakenworks/charts/awaken`, `topology=split`), configure `ai_sdk_browser_origins` for direct browser data-plane CORS, and mint a Workspace Service API Key (`AWAKEN_API_KEY`) in Console → Access (`/w/default/access`).

---

## 1. Architecture & Security Invariants (Non-Negotiable)

1. **Official SDK First, Zero Custom Agent Loop**: Use official `@anthropic-ai/sdk` (`baseURL: AWAKEN_BASE_URL`) on the backend for standard resources (Agents, Environments, Sessions, Events, Files, Skills, Vaults, Deployments, Dreams, Memory Stores). Never call upstream LLM inference endpoints directly or write a local tool loop.
2. **Platform Blindness to App Identity (Shared Auth Responsibility)**:
   - **Awaken authenticates ONLY your backend (`AWAKEN_API_KEY`), NEVER your end-users.** Application-defined `user`, `owner`, `tenant`, and business ACLs MUST remain invisible to Awaken.
   - **Your application DB + BFF owns**: end-user login/SSO (Cookie/JWT/Forward Auth), tenant/org membership, RBAC/sharing ACLs, and a thin mapping table (`conversation_id <-> awaken_session_id`).
   - **Awaken owns**: `Workspace` isolation, opaque `session_id` / `external_thread_id`, durable Session message/event history (never duplicate chat transcripts in your app DB), artifacts, sandboxes, and short-lived `aat_*` capability boundaries.
3. **Zero Service Secrets in Browser**: `AWAKEN_API_KEY` stays strictly server-side. Browsers receive only an Awaken-minted short-lived `aat_*` token (**300s default, 900s max**) held in JS memory (never `localStorage`, `sessionStorage`, or `VITE_*`). Browsers renew silently through your authenticated BFF before expiry.
4. **Identity & API Key Distinction**:
   - `identity_mode = "no-login"` (local dev only): pass a placeholder like `local-no-login`.
   - `identity_mode = "self-managed"` (production): create a Workspace Service API Key in Console → Access (`/w/default/access`) and set server-side `AWAKEN_API_KEY` (**never confuse with an upstream model provider key**).
5. **Publish Before Running**: Control API drafts require `/publish` before running; Agents created via official SDK `client.beta.agents.create(...)` are immediately runnable and return an explicit integer `version`.
6. **Fail-Closed & No Fake Placeholders**: Propagate upstream errors (`502` / `401`). Never return `mock_token`, never fall back to `AWAKEN_API_KEY` in the browser proxy, and never fake uploads, approvals, or artifact downloads with `alert()` or local-only `useState`.

---

## 2. Backend Integration: Official `@anthropic-ai/sdk` + Thin Awaken Web Extensions

### (A) Default to Official `@anthropic-ai/sdk` (Zero Manual Beta Header Juggling)
```js
import Anthropic, { toFile } from '@anthropic-ai/sdk';

const awaken = new Anthropic({
  baseURL: process.env.AWAKEN_BASE_URL ?? 'http://127.0.0.1:8080',
  apiKey: process.env.AWAKEN_API_KEY ?? 'local-no-login', // server-only
  maxRetries: 0, // avoid duplicating non-idempotent mutations
});
const MANAGED = { betas: ['managed-agents-2026-04-01'] };

// 1) Files & Skills (top-level files.* / skills.* are GA namespaces in @anthropic-ai/sdk; no manual anthropic-beta header required)
const uploaded = await awaken.files.upload({ file: await toFile(buffer, 'orders.csv', { type: 'text/csv' }) });
// User uploads have downloadable: false (calling download() returns 400); only agent/sandbox outputs have downloadable: true
const { data: files } = await awaken.files.list();
const deliverables = files.filter((f) => f.downloadable); // download via awaken.files.download(deliverables[0].id)

// Skills: filename MUST be literal 'SKILL.md'; duplicate returns 409 -> reuse via skills.list()
const { data: existingSkills } = await awaken.skills.list();
const skill = existingSkills.find((s) => s.display_title === 'Ops Weekly SOP')
  ?? await awaken.skills.create({ display_title: 'Ops Weekly SOP', files: [await toFile(skillBuf, 'SKILL.md', { type: 'text/markdown' })] });

// 2) Create Agent (canonical agent_toolset_20260401 names: read | write | edit | glob | grep | bash; @anthropic-ai/sdk v1+ auto-sends managed-agents-2026-04-01)
const agent = await awaken.beta.agents.create({
  name: 'Operations Copilot',
  model: readyModelId, // from AWAKEN_MODEL_ID or GET /v1/config/catalog; never hardcode
  system: 'Follow the attached skill and cite real file contents.',
  tools: [{
    type: 'agent_toolset_20260401',
    configs: [
      { name: 'read', enabled: true, permission_policy: { type: 'always_allow' } },
      { name: 'glob', enabled: true, permission_policy: { type: 'always_allow' } },
      { name: 'grep', enabled: true, permission_policy: { type: 'always_allow' } },
      { name: 'write', enabled: true, permission_policy: { type: 'always_ask' } },
      { name: 'edit', enabled: true, permission_policy: { type: 'always_ask' } },
      { name: 'bash', enabled: true, permission_policy: { type: 'always_ask' } },
    ],
    default_config: { enabled: false, permission_policy: { type: 'always_ask' } },
  }],
  skills: [{ type: 'custom', skill_id: skill.id, version: 'latest' }],
  ...MANAGED,
});
// 3) Vaults / Deployments / Dreams use the same official SDK client:
// awaken.beta.vaults.create(...) / awaken.beta.vaults.credentials.create(...)
// awaken.beta.deployments.create({ name: 'daily-check', agent: agent.id, environment_id: 'env_default', schedule: {...}, initial_events: [...], ...MANAGED })
// awaken.beta.deployments.run(dep.id, MANAGED)  |  awaken.beta.dreams.create(...)
```
> **Multi-Role Skill Pattern**: Publish **one dedicated Agent per role skill** so concurrent sessions never overwrite each other.
> **Attaching Awaken-Native Plugins (`state_machine`, failover `model_candidates`, `max_steps`, `recovery_policies`)**: Keep creating/updating Agents with official `awaken.beta.agents.create()` / `update()`, then layer ONLY Awaken extension fields via `PATCH /v1/awaken/agents/:id/extensions` (no `anthropic-beta` header; defaults to pre-validated atomic `publish: true`, preserves all Anthropic core fields, and survives subsequent SDK `beta.agents.update()` calls). Reserve `PUT /v1/config/agents/:id` → `POST .../publish` strictly for Console drafts or full-document GitOps.

### (B) Minimal Plain HTTP ONLY for Three User-Blind Awaken Extensions (No `anthropic-beta` Header, Server-Only)

1. **Discover Ready Connected Models (BYOK / Local ACP)**: `GET /v1/config/catalog`
   ```json
   {
     "offerings": [
       { "model_id": "deepseek-chat", "provider_id": "deepseek", "protocol_endpoint_id": "deepseek.open_ai_chat", "dialect": "open_ai_chat", "status": "active" }
     ]
   }
   ```
   > Filter ready models with `offerings.filter((o) => o.status === 'active')` (`status` is always serialized explicitly as `"active" | "unavailable"`). `GET /v1/models` lists only models referenced by already-published Agents.
   >
   > **Model & ACP Executor Selector (`model.id`)**: Pass `<model-id>`, `<model-id>;provider=<p>;api=<d>;endpoint=<e>`, `executor=acp:<runtime>` (supports `agy`, `claude`, `codex`, `gemini`, `opencode`, `hermes` using CLI login/default model), `<model-id>;provider=<p>;api=<d>;endpoint=<e>;executor=acp:<runtime>`, or `profile=<id>`. Override per Session without mutating the Agent via `agent: { type: "agent_with_overrides", id, model: { id: "executor=acp:agy" } }`.

2. **Incremental Agent Extensions Overlay**: `GET` / `PATCH /v1/awaken/agents/:id/extensions`
   ```json
   {
     "version": 1,
     "plugins": ["state_machine"],
     "plugin_config": { "state_machine": { "machines": [{ "name": "workflow", "initial": "INIT", "states": {} }] } },
     "max_steps": 24
   }
   ```
   > Rejects Anthropic core fields (`deny_unknown_fields`), pre-validates before writing (zero corrupt drafts), merges `plugin_config` / `recovery_policies` by key (`null` deletes a key), and atomically publishes (`publish: true` by default).

3. **Short-Lived Browser Tokens (`aat_*`) & Sandbox Suspend for Standard Sessions**: `/v1/awaken/sessions/:id/*` (browser tokens receive `401` in protected mode; zero app `user`/`owner`/`tenant` fields)
   - **Step 1 — Create/Manage Session via Official SDK**: Call `awaken.beta.sessions.create({ agent, environment_id: "env_default", resources, vault_ids, ...MANAGED })`, store `(conversation_id, app_user_id, app_tenant_id, acl, awaken_session_id)` in **your own app DB**, and list/filter conversations from **your own app DB** (Awaken stays 100% blind to your end-users and tenants).
   - **Step 2 — Mint / Renew Browser Token (`201 Created`, BFF MUST set `Cache-Control: no-store`)**: After your BFF verifies end-user login & ACL on `conversation_id`, call `POST /v1/awaken/sessions/:session_id/tokens`:
     ```json
     {
       "protocols": ["ai-sdk"],
       "operations": ["thread.run", "thread.messages.read"],
       "expires_in_seconds": 300,
       "allowed_origin": "https://app.example.com"
     }
     ```
     *(Omit `external_thread_id` to get a stable, deterministic opaque thread ID tied to `:session_id` so F5 reload via `GET .../threads/:tid/messages` stays lossless with zero extra DB column; set `allowed_origin` on web requests to pin the token to your exact browser Origin so even another origin on the same hosted gateway gets `403`; for AG-UI set `protocols: ["ag-ui"]`; for read-only viewers set `operations: ["thread.messages.read"]`.)*
   - **Revoke Token (`204 No Content`)**: `DELETE /v1/awaken/sessions/:session_id/tokens/:token_id` (call immediately on logout or ACL revocation).
   - **Suspend Idle Sandbox (`200 OK` / `202 Accepted`)**: `POST /v1/awaken/sessions/:session_id/suspend` (releases idle Sandbox compute while keeping the Session alive and automatically resumable).
   - **Per-Session Retention Policy (`200 OK`)**: `GET` / `PATCH /v1/awaken/sessions/:session_id/retention` — configure or clear (`null`) per-Session `idle_suspend_after_secs` (overrides Environment default), `idle_archive_after_secs` (auto-archives idle Sessions and emits durable `session.terminated` webhook facts), and `archived_delete_after_secs` (auto-deletes archived Sessions and emits `session.deleted`).
   - **Deprecated legacy aliases** (still mounted with RFC 8594 `Deprecation: true` + `Link` successor headers; do not use in new apps): `/v1/awaken/client-sessions*`, `/v1/awaken/client-tokens*`, `/v1/application-access-tokens*`, `/v1/awaken/sessions/:id/sandbox/suspend`.

### (C) Exact Response Shapes & Canonical Enums (Zero Guessing)
- **Standard Managed `Session` (`awaken.beta.sessions.create` / `retrieve`)**: `{ id, type: "session", agent, environment_id, status, title, metadata, resources, usage, created_at, updated_at, archived_at }` — canonical `status` enum: **`"running" | "rescheduling" | "idle" | "terminated"`**.
- **`IssuedSessionToken` (`POST /v1/awaken/sessions/:id/tokens`)**: `{ id, object: "client_token", token_type: "Bearer", access_token, expires_at /* ISO-8601 string */, session_id, external_thread_id, protocols, operations, endpoints: { ai_sdk?, ai_sdk_chat?, ai_sdk_messages?, ag_ui? } }`.
- **Event Tracing, Separate Approval Inboxes & Evals (Official SDK Primary Path)**: Call `awaken.beta.sessions.retrieve(sid, MANAGED)` for status/usage and iterate `for await (const ev of awaken.beta.sessions.events.list(sid, { order: 'asc', ...MANAGED }))` with automatic cursor pagination. Pending human approvals appear on `ev.type === 'session.status_idle' && ev.stop_reason?.type === 'requires_action'` (`ev.stop_reason.event_ids`); submit decisions via `awaken.beta.sessions.events.send(sid, { events: [{ type: 'user.tool_confirmation', tool_use_id, result: 'allow' | 'deny', deny_message }], ...MANAGED })`.
- **`GET /v1/ai-sdk/threads/:tid/messages` & `GET /v1/ag-ui/threads/:tid/messages`**: Both return `{ items: Message[], cursor?: string | null }` (**`items`**, not `data`).
- **Sandbox files & memory**: Uploaded files always mount under `/mnt/session/uploads/`; create persistent memory stores via official SDK `awaken.beta.memoryStores.create({ name: "user-memory" })` and attach via `resources: [{ type: "memory_store", memory_store_id, access: "read_write" }]`; verify deliverables via `awaken.files.list()` / `awaken.files.retrieveMetadata(id)`.

---

## 3. Auth Boundary: End-User Authorization + Token Minting + Streaming Data Plane

> **Application Owns ALL End-User Authorization (Prevent IDOR)**: Never trust client-supplied `user_id` headers/query params and never forward `:session_id` without checking your own app DB ACL first!
>
> ```js
> // ❌ VULNERABLE (IDOR): trusting browser headers or minting without checking ownership
> const badUser = req.headers['x-user-id']; // attacker can spoof any user!
> await fetch(`${AWAKEN_BASE_URL}/v1/awaken/sessions/${req.params.id}/tokens`, { method: 'POST' }); // steals any session!
>
> // ✅ SECURE: verify your own session cookie/JWT, authorize in your app DB, then mint narrow aat_*
> const currentUser = await verifyAppSessionCookieOrJwt(req);
> const conv = await appDb.findAuthorizedConversation(req.params.convId, currentUser);
> if (!conv) return res.status(403).json({ error: 'Forbidden' });
> const operations = conv.canWrite ? ['thread.run', 'thread.messages.read'] : ['thread.messages.read'];
> // Awaken NEVER sees currentUser.id or currentUser.tenantId — only opaque conv.awakenSessionId!
> ```
>
> **Two Streaming Data-Plane Modes** (browser code is identical in both):
> - **Mode A (Public Hosted Direct Data-Plane — recommended for hosted Awaken Cloud, zero SSE proxy code in any BFF/Serverless/Mobile stack)**: Configure `browser_origins = ["https://app.example.com"]` and `client_base_url = "https://client.awaken.dev"` on Awaken (CORS opens ONLY `/v1/ai-sdk/*` & `/v1/ag-ui*` for `GET/HEAD/POST/DELETE`, never emits `Allow-Credentials`, and keeps `/v1/sessions`, `/v1/agents`, `/v1/awaken/*`, `/v1/config/*` 100% closed). Pass `allowed_origin` when minting `aat_*`, return `{ access_token, expires_at, thread_id, endpoints }` from your BFF, and let browsers stream directly to `endpoints`!
> - **Mode B (Same-Origin Narrow Proxy — optional when Awaken stays on a private internal network)**: BFF proxies ONLY `GET .../messages`, `POST|DELETE .../runs`, and `GET .../stream`, forwarding `Bearer aat_*` verbatim (never injecting `AWAKEN_API_KEY`; in Node 22 + Express **always listen to `res.on('close')`**, never `req.on('close')`).

```js
import { Readable } from 'node:stream';

// 1) POST /api/conversations/:convId/token — verify Origin + app auth + app DB ACL, mint 300s aat_*
if (req.headers.origin && req.headers.origin !== `http://${req.headers.host}`) {
  return res.status(403).json({ error: 'Foreign origin' });
}
const currentUser = await verifyAppSessionCookieOrJwt(req);
const conv = await appDb.findAuthorizedConversation(req.params.convId, currentUser);
if (!conv) return res.status(403).json({ error: 'Forbidden' });
const operations = conv.canWrite ? ['thread.run', 'thread.messages.read'] : ['thread.messages.read'];
const r = await fetch(`${AWAKEN_BASE_URL}/v1/awaken/sessions/${encodeURIComponent(conv.awakenSessionId)}/tokens`, {
  method: 'POST',
  headers: { Authorization: `Bearer ${AWAKEN_API_KEY}`, 'content-type': 'application/json' },
  body: JSON.stringify({ protocols: ['ai-sdk'], operations, expires_in_seconds: 300 }), // use ['ag-ui'] for AG-UI
});
if (!r.ok) return res.status(502).json({ error: 'Token issuance failed' });
const grant = await r.json();
res.setHeader('Cache-Control', 'no-store');
res.json({ access_token: grant.access_token, expires_at: grant.expires_at, thread_id: grant.external_thread_id, endpoints: grant.endpoints });

// 2) Narrow same-origin streaming proxy (AI SDK: GET .../messages, POST|DELETE .../runs; AG-UI: POST /v1/ag-ui, GET .../messages, DELETE .../runs)
if (!req.headers.authorization?.startsWith('Bearer ')) return res.status(401).json({ error: 'Missing token' });
const abortController = new AbortController();
res.on('close', () => { if (!res.writableEnded) abortController.abort(); });
const upstream = await fetch(targetUrl, {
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

---

## 4. Browser Protocol Choice & Advanced Modules

- **Vercel AI SDK — Preferred ([protocols/ai-sdk.md](protocols/ai-sdk.md))**: General chat, file assistants, and turnkey zero-polling in-chat tool approval cards (`ai@^7` + `@ai-sdk/react@^4`, `DefaultChatTransport` pointing to `/v1/ai-sdk/threads/:tid/runs`; never `@ai-sdk/react@1.x`).
- **AG-UI — First-Class ([protocols/ag-ui.md](protocols/ag-ui.md))**: Bidirectional shared `state`, frontend tools, CopilotKit apps, and interactive design canvases (`@ag-ui/client` `HttpAgent`).
- **State Machine & Multi-Agent**: `plugins: ["state_machine"]` + `plugin_config.state_machine.machines`; coordinator `multiagent: { type: "coordinator", agents: [{ type: "agent", id: "<published-id>" }] }`. Example (read-before-write):
  ```json
  { "machines": [{ "name": "read_before_write", "scope": "thread", "key": "{file_path}", "initial": "unread", "transitions": [
    { "on": "read(file_path ~ \"*\")", "from": ["unread", "read", "written"], "to": "read" },
    { "on": "write(file_path ~ \"*\")", "from": ["read", "written"], "to": "written", "on_violation": { "action": "deny", "reason": "Read before writing." } }
  ] }] }
  ```
- **Dual-Origin Isolated Preview**: Never render Agent-generated HTML/JS/CSS via `dangerouslySetInnerHTML` or a same-origin `iframe`; see concrete CSP / HMAC / Nonce / `lockVersion` `409` contract in [`docs/guides/production-checklist.md`](guides/production-checklist.md).

---

## 5. Required Verification Before Delivery
1. **Syntax & Build**: `node --check` on every `.mjs` file; `tsc --noEmit && vite build` on frontend.
2. **Static Security Scan**: Zero `AWAKEN_API_KEY`, `localStorage`/`sessionStorage` tokens, or upstream LLM hosts in browser code; zero custom tool loops or key fallbacks on server; `res.on('close')` on proxies; `Cache-Control: no-store` on token routes.
3. **Contract Check**: Standard backend resources use `@anthropic-ai/sdk`; history reads `body.items`; `/v1/deployments` reads `agent.id` (object, not string).
4. **Live Smoke Test**: Seed → create session & mint token → real streaming reply → F5 lossless reload → approval/file/schedule loop against a live local Awaken instance.
