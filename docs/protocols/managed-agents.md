# Awaken Protocol Contract — Anthropic Managed Agents API

> **Scope**: Direct server-to-server integration using the official **`@anthropic-ai/sdk`** (Node/TS) or **`anthropic`** (Python) SDK against Awaken's Anthropic-compatible Managed Agents routes. Pair with [llms-app-starter.en.md](../llms-app-starter.en.md).

## 1. Official SDK First (139 Compatible Operations) + Thin Awaken Web Extensions
- **Always prefer the official `@anthropic-ai/sdk` (Node/TS) or `anthropic` (Python) SDK** (pointing `baseURL` to `AWAKEN_BASE_URL`, default `http://127.0.0.1:8080`) for **all 139 compatible backend operations**: `beta.agents`, `beta.environments`, `beta.sessions`, `beta.sessions.events`, `beta.vaults`, `beta.vaults.credentials`, `beta.deployments`, `beta.deploymentRuns`, `beta.dreams`, `files`, `skills`, and `models`. The SDK handles strong types, automatic `next_page` cursor pagination (`for await`), multipart uploads, and mutually exclusive `anthropic-beta` headers automatically.
- **Use thin plain HTTP (or `@awaken/server`) ONLY for the 3 user-blind Awaken extensions not in Anthropic's SDK**: `GET /v1/config/catalog` (connected BYOK/ACP model discovery with explicit `status`), `GET`/`PATCH /v1/awaken/agents/:id/extensions` (incremental `state_machine` / `max_steps` / failover overlay), and `/v1/awaken/sessions/:id/{tokens,suspend}` (short-lived 300s browser `aat_*` tokens and explicit idle sandbox suspend for standard Managed Sessions). Awaken stays 100% blind to application `user`/`owner`/`tenant` — combine the official SDK and these 3 extensions cleanly in one backend, and never hand-write raw `fetch` wrappers for Agents, Sessions, Events, Files, Skills, Vaults, Deployments, or Dreams.

## 2. Official SDK Quickstart (Node.js & Python)

### Node.js (`npm install @anthropic-ai/sdk`)
```js
import Anthropic from '@anthropic-ai/sdk';

const client = new Anthropic({
  baseURL: process.env.AWAKEN_BASE_URL ?? 'http://127.0.0.1:8080',
  apiKey: process.env.AWAKEN_API_KEY ?? 'local-no-login', // server-only!
  maxRetries: 0, // avoid duplicating non-idempotent mutations
});
const scope = { betas: ['managed-agents-2026-04-01'] };

// 1) Create a Managed Session (environment_id is required; never call /v1/threads)
const session = await client.beta.sessions.create({
  agent: 'my-agent-id',
  environment_id: 'env_default',
  title: 'Backend task',
  ...scope,
});

// 2) Send a user message (or user.tool_confirmation)
await client.beta.sessions.events.send(session.id, {
  events: [{ type: 'user.message', content: [{ type: 'text', text: 'Summarize status.' }] }],
  ...scope,
});

// 3) Read events with automatic cursor pagination (handles { data, next_page })
for await (const ev of client.beta.sessions.events.list(session.id, { order: 'asc', ...scope })) {
  if (ev.type === 'session.status_idle' && ev.stop_reason?.type === 'requires_action') {
    for (const toolUseId of ev.stop_reason.event_ids ?? []) {
      await client.beta.sessions.events.send(session.id, {
        events: [{ type: 'user.tool_confirmation', tool_use_id: toolUseId, result: 'allow' }],
        ...scope,
      });
    }
  }
}
```

### Python (`pip install anthropic`)
```python
import os
from anthropic import Anthropic

client = Anthropic(
    base_url=os.environ.get("AWAKEN_BASE_URL", "http://127.0.0.1:8080"),
    api_key=os.environ.get("AWAKEN_API_KEY", "local-no-login"),  # server-only!
    max_retries=0,
)
scope = {"betas": ["managed-agents-2026-04-01"]}

session = client.beta.sessions.create(
    agent="my-agent-id",
    environment_id="env_default",
    title="Python backend task",
    **scope,
)
client.beta.sessions.events.send(
    session.id,
    events=[{"type": "user.message", "content": [{"type": "text", "text": "Summarize status."}]}],
    **scope,
)
for ev in client.beta.sessions.events.list(session.id, order="asc", **scope):
    if ev.type == "agent.message":
        print(ev.content)
```

## 3. Exact Routes & Beta Header Rules
- **Header**: `anthropic-beta: managed-agents-2026-04-01` (strictly mutually exclusive with `files-api-2025-04-14`, `skills-2025-10-02`, and `agent-memory-2026-07-22`).
- **Auth**: Backend-only `Authorization: Bearer ${AWAKEN_API_KEY}` (browser `aat_*` tokens are rejected with `401`).
- `POST /v1/sessions` — Create a Managed Session (**`environment_id` is required**, e.g. `"env_default"`). Never call `/v1/managed_sessions` or `/v1/threads` (they do not exist).
- `GET /v1/sessions`, `GET /v1/sessions/:sid`, `POST /v1/sessions/:sid/archive`, `DELETE /v1/sessions/:sid`.
- `GET /v1/sessions/:sid/events` — Returns `{ "data": Event[], "next_page": string | null }` (default `limit=50`; follow `next_page` via `?page=<cursor>`).
- `POST /v1/sessions/:sid/events` — Send `{ "events": [...] }` (`user.message`, `user.tool_confirmation`, `user.interrupt`).
- `GET /v1/sessions/:sid/events/stream` — SSE stream of Session events.
- `POST /v1/vaults`, `POST /v1/vaults/:vid/credentials` — Create Vaults and write-only MCP/env credentials (`static_bearer`, `mcp_oauth`, `environment_variable`).
- `POST /v1/deployments`, `GET /v1/deployments` — Create/list scheduled Cron deployments (**requires `anthropic-beta: managed-agents-2026-04-01` and required `name` field**). Note: response `agent` is an object `{ "id": "...", "type": "agent", "version": ... }`, not a plain string.
- `POST /v1/deployments/:id/run` — Trigger immediate deployment run (returns `deployment_run` with `session_id`).
- **Awaken-native Agent extensions overlay**: `GET` / `PATCH /v1/awaken/agents/:id/extensions` (no `anthropic-beta` header) — Attach Awaken-only runtime extensions (`plugins`, `plugin_config` such as `state_machine`, failover `model_candidates`, `max_steps`, `recovery_policies`, `compaction`, `tool_overrides`) onto an Agent created with official `beta.agents.create()` without repeating or overwriting Anthropic core fields; defaults to atomic pre-validated publish (`publish: true`) and survives subsequent `beta.agents.update()` calls. See [api-surface.md](api-surface.md).

## 4. Session `resources[]` & Vault Payloads
- **File resource**: `{ "type": "file", "file_id": "file_xxx", "mount_path": "/mnt/session/uploads/doc.txt" }` — Sandbox file mounts always resolve under `/mnt/session/uploads/` (omitting `mount_path` defaults to `/mnt/session/uploads/{file_id}`).
- **Memory Store resource** (create via official SDK `client.beta.memoryStores.create({ name: 'user-memory' })`, which automatically sets `anthropic-beta: agent-memory-2026-07-22`):
  ```json
  { "type": "memory_store", "memory_store_id": "mem_xxx", "access": "read_write" }
  ```
- **Dream consolidation (`anthropic-beta: dreaming-2026-04-21`, set automatically by `@anthropic-ai/sdk` `beta.dreams.create`)**:
  ```js
  await client.beta.dreams.create({ inputs: [{ type: 'memory_store', memory_store_id: 'mem_xxx' }], model: 'deepseek-chat' });
  ```
- **Console session deep-link & core event shapes**: Console route is `/w/<workspace_id>/sessions/<session_id>`. Common `events.list` types: `user.message`, `agent.message`, `agent.tool_use` (`id`/`name`/`input`), `user.tool_confirmation` (`tool_use_id`/`result: "allow"|"deny"`/`deny_message`), `agent.tool_result`, `session.status_idle` (`stop_reason.type === "requires_action"` carries `stop_reason.event_ids`).
- **Private GitHub Repository resource** (`authorization_token` is write-only and never echoed):
  ```json
  { "type": "github_repository", "url": "https://github.com/org/repo", "authorization_token": "ghp_xxx", "mount_path": "/workspace/repo" }
  ```
- **MCP Vault credential** (`anthropic-beta: managed-agents-2026-04-01`, attach via `vault_ids: ["vlt_xxx"]` on Session create):
  ```json
  // 1) POST /v1/vaults -> { "id": "vlt_xxx", ... }
  { "display_name": "mcp-prod" }
  // 2) POST /v1/vaults/vlt_xxx/credentials
  { "auth": { "type": "static_bearer", "mcp_server_url": "https://mcp.example.com", "token": "secret" }, "display_name": "mcp-token" }
  ```

## 5. Scheduled Cron Deployment Payload & Response Shape
```json
// POST /v1/deployments (anthropic-beta: managed-agents-2026-04-01)
{
  "name": "daily-check",
  "agent": "my-agent-id",
  "environment_id": "env_default",
  "schedule": { "type": "cron", "expression": "0 9 * * *", "timezone": "Asia/Shanghai" },
  "initial_events": [
    { "type": "user.message", "content": [{ "type": "text", "text": "Run daily inspection" }] }
  ]
}
```
Response shape (`GET /v1/deployments` returns `{ "data": Deployment[] }`):
```json
{ "id": "depl_xxx", "type": "deployment", "name": "daily-check", "status": "active", "agent": { "id": "my-agent-id", "type": "agent", "version": 1 }, "environment_id": "env_default", "schedule": { "type": "cron", "expression": "0 9 * * *", "timezone": "Asia/Shanghai" } }
```

## 6. Other Backend Languages (Go / Java / .NET) & Streaming Cancellation
- **Official Anthropic SDKs in Go (`anthropic-sdk-go`), Java (`anthropic-java`), and .NET**: Set the SDK's `baseURL` to `AWAKEN_BASE_URL`, pass `AWAKEN_API_KEY`, and supply beta `managed-agents-2026-04-01`; use plain HTTP for Awaken extensions (`/v1/awaken/*`, `/v1/config/*`, and `/v1/deployments` if your language SDK does not yet expose it).
- **Streaming proxy cancellation rule by runtime** (when proxying `/v1/ai-sdk/.../runs` or `/events/stream`):
  - **Node 22 + Express**: abort upstream on `res.on('close')` when `!res.writableEnded` (**never** `req.on('close')`, which fires right after request body parsing).
  - **Go (`net/http`)**: propagate `r.Context()` directly into `http.NewRequestWithContext`.
  - **Python (FastAPI / Starlette)**: stream via `StreamingResponse` and cancel upstream when `await request.is_disconnected()` becomes true.
- **Rust single-process lightweight agents (no Awaken Server)**: see [Rust Embedded Agent Guide](../guides/rust-embedded-agent.md).
