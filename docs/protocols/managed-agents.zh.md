# Awaken 协议契约 — Anthropic Managed Agents API

> **适用范围**：服务端对服务端集成——直接使用官方 **`@anthropic-ai/sdk`**（Node/TS）或 **`anthropic`**（Python）SDK 对接 Awaken 的 Anthropic 兼容 Managed Agents 路由。请配合 [llms-app-starter.zh.md](../llms-app-starter.zh.md) 阅读。

## 1. 官方 SDK 优先（覆盖 139 个兼容操作）+ 极薄 Awaken Web 扩展
- **所有 139 个兼容后端操作，一律优先使用官方 `@anthropic-ai/sdk`（Node/TS）或 `anthropic`（Python）SDK**（将 `baseURL` 指向 `AWAKEN_BASE_URL`，默认 `http://127.0.0.1:8080`）：涵盖 `beta.agents`、`beta.environments`、`beta.sessions`、`beta.sessions.events`、`beta.vaults`、`beta.vaults.credentials`、`beta.deployments`、`beta.deploymentRuns`、`beta.dreams`、`files`、`skills` 和 `models`。官方 SDK 自动处理强类型、`next_page` 游标自动翻页（`for await`）、multipart 文件上传，以及互斥 `anthropic-beta` 请求头。
- **仅对 Anthropic SDK 中不存在的 3 处应用身份无感知 Awaken 扩展使用极薄 HTTP（或 `@awaken/server`）**：`GET /v1/config/catalog`（已连接 BYOK/ACP 模型发现，显式返回 `status`）、`GET`/`PATCH /v1/awaken/agents/:id/extensions`（增量叠加 `state_machine` / `max_steps` / 灾备模型等扩展），以及 `/v1/awaken/sessions/:id/{tokens,suspend}`（为标准 Managed Session 签发/吊销 300s 短期浏览器 `aat_*` 令牌与主动休眠空闲沙箱）。Awaken 对应用 `user`/`owner`/`tenant` 100% 不可见——在同一个后端里干净组合官方 SDK 与这 3 处扩展，绝不要为 Agents、Sessions、Events、Files、Skills、Vaults、Deployments 或 Dreams 手写原生 `fetch` 封装。

## 2. 官方 SDK 快速上手（Node.js 与 Python）

### Node.js（`npm install @anthropic-ai/sdk`）
```js
import Anthropic from '@anthropic-ai/sdk';

const client = new Anthropic({
  baseURL: process.env.AWAKEN_BASE_URL ?? 'http://127.0.0.1:8080',
  apiKey: process.env.AWAKEN_API_KEY ?? 'local-no-login', // 仅限服务端！
  maxRetries: 0, // 避免非幂等写操作重复提交
});
const scope = { betas: ['managed-agents-2026-04-01'] };

// 1) 创建 Managed Session（environment_id 必填；绝不调用 /v1/threads）
const session = await client.beta.sessions.create({
  agent: 'my-agent-id',
  environment_id: 'env_default',
  title: 'Backend task',
  ...scope,
});

// 2) 发送用户消息（或 user.tool_confirmation）
await client.beta.sessions.events.send(session.id, {
  events: [{ type: 'user.message', content: [{ type: 'text', text: 'Summarize status.' }] }],
  ...scope,
});

// 3) 自动游标翻页读取事件（自动处理 { data, next_page }）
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

### Python（`pip install anthropic`）
```python
import os
from anthropic import Anthropic

client = Anthropic(
    base_url=os.environ.get("AWAKEN_BASE_URL", "http://127.0.0.1:8080"),
    api_key=os.environ.get("AWAKEN_API_KEY", "local-no-login"),  # 仅限服务端！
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

## 3. 精确路由与 Beta Header 规则
- **请求头**：`anthropic-beta: managed-agents-2026-04-01`（与 `files-api-2025-04-14`、`skills-2025-10-02`、`agent-memory-2026-07-22` **严格互斥**，不能在同一请求中混传）。
- **认证**：仅限后端 `Authorization: Bearer ${AWAKEN_API_KEY}`（`self-managed` 模式下浏览器 `aat_*` 令牌访问控制面路由会返回 `401`）。
- `POST /v1/sessions` — 创建 Managed Session（**`environment_id` 必填**，如 `"env_default"`）。绝不调用不存在的 `/v1/managed_sessions` 或 `/v1/threads`。
- `GET /v1/sessions`、`GET /v1/sessions/:sid`、`POST /v1/sessions/:sid/archive`、`DELETE /v1/sessions/:sid`。
- `GET /v1/sessions/:sid/events` — 返回 `{ "data": Event[], "next_page": string | null }`（默认 `limit=50`；通过 `?page=<cursor>` 翻页）。
- `POST /v1/sessions/:sid/events` — 发送 `{ "events": [...] }`（`user.message`、`user.tool_confirmation`、`user.interrupt`）。
- `GET /v1/sessions/:sid/events/stream` — Session 事件 SSE 流。
- `POST /v1/vaults`、`POST /v1/vaults/:vid/credentials` — 创建 Vault 与只写 MCP/环境变量凭据（`static_bearer`、`mcp_oauth`、`environment_variable`）。
- `POST /v1/deployments`、`GET /v1/deployments` — 创建/列出定时 Cron 部署（**需传 `anthropic-beta: managed-agents-2026-04-01` 且 `name` 必填**）。注意响应中 `agent` 为对象 `{ "id": "...", "type": "agent", "version": ... }`，而非纯字符串。
- `POST /v1/deployments/:id/run` — 立即触发一次运行（返回含 `session_id` 的 `deployment_run`）。
- **Awaken 原生 Agent 扩展增量挂载**：`GET` / `PATCH /v1/awaken/agents/:id/extensions`（不传 `anthropic-beta` 头）— 在官方 `beta.agents.create()` 创建的 Agent 上仅增量挂载 Awaken 专属扩展（`plugins`、`plugin_config` 如 `state_machine`、多模型故障转移 `model_candidates`、`max_steps`、`recovery_policies`、`compaction`、`tool_overrides`），无需重传或整包覆盖 Anthropic 核心字段；默认先校验再原子发布（`publish: true`），且后续官方 `beta.agents.update()` 会完整保留已挂载扩展。详见 [api-surface.md](api-surface.md)。

## 4. Session `resources[]` 与 Vault 载荷
- **文件资源**：`{ "type": "file", "file_id": "file_xxx", "mount_path": "/mnt/session/uploads/doc.txt" }` — 沙箱文件挂载路径始终解析到 `/mnt/session/uploads/` 下（省略 `mount_path` 时默认 `/mnt/session/uploads/{file_id}`）。
- **记忆存储资源**（优先通过官方 SDK `client.beta.memoryStores.create({ name: 'user-memory' })` 创建，SDK 会自动携带 `anthropic-beta: agent-memory-2026-07-22`）：
  ```json
  { "type": "memory_store", "memory_store_id": "mem_xxx", "access": "read_write" }
  ```
- **Dream 记忆整理（`anthropic-beta: dreaming-2026-04-21`，`@anthropic-ai/sdk` `beta.dreams.create` 自动携带）**：
  ```js
  await client.beta.dreams.create({ inputs: [{ type: 'memory_store', memory_store_id: 'mem_xxx' }], model: 'deepseek-chat' });
  ```
- **控制台会话直达链接与核心事件字段**：Console 路由为 `/w/<workspace_id>/sessions/<session_id>`。`events.list` 常见事件：`user.message`、`agent.message`、`agent.tool_use`（含 `id`/`name`/`input`）、`user.tool_confirmation`（`tool_use_id`/`result: "allow"|"deny"`/`deny_message`）、`agent.tool_result`、`session.status_idle`（`stop_reason.type === "requires_action"` 时携带 `stop_reason.event_ids`）。
- **私有 GitHub 仓库资源**（`authorization_token` 仅写不回显）：
  ```json
  { "type": "github_repository", "url": "https://github.com/org/repo", "authorization_token": "ghp_xxx", "mount_path": "/workspace/repo" }
  ```
- **MCP Vault 凭据**（`anthropic-beta: managed-agents-2026-04-01`，在创建 Session 时通过 `vault_ids: ["vlt_xxx"]` 挂载）：
  ```json
  // 1) POST /v1/vaults -> { "id": "vlt_xxx", ... }
  { "display_name": "mcp-prod" }
  // 2) POST /v1/vaults/vlt_xxx/credentials
  { "auth": { "type": "static_bearer", "mcp_server_url": "https://mcp.example.com", "token": "secret" }, "display_name": "mcp-token" }
  ```

## 5. 定时 Cron Deployment 载荷与响应结构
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
响应结构（`GET /v1/deployments` 返回 `{ "data": Deployment[] }`）：
```json
{ "id": "depl_xxx", "type": "deployment", "name": "daily-check", "status": "active", "agent": { "id": "my-agent-id", "type": "agent", "version": 1 }, "environment_id": "env_default", "schedule": { "type": "cron", "expression": "0 9 * * *", "timezone": "Asia/Shanghai" } }
```

## 6. 其他后端语言（Go / Java / .NET）与流式取消规则
- **Go (`anthropic-sdk-go`) / Java (`anthropic-java`) / .NET 官方 SDK**：将 SDK 的 `baseURL` 指向 `AWAKEN_BASE_URL`，传入 `AWAKEN_API_KEY` 与 beta 头 `managed-agents-2026-04-01`；对 Awaken 扩展（`/v1/awaken/*`、`/v1/config/*`，以及若该语言 SDK 尚未覆盖的 `/v1/deployments`）使用极薄 HTTP。
- **不同运行时的流式代理取消规则**（代理 `/v1/ai-sdk/.../runs` 或 `/events/stream` 时）：
  - **Node 22 + Express**：监听 `res.on('close')` 且仅在 `!res.writableEnded` 时取消上游（**严禁**监听 `req.on('close')`，其在请求体读取完毕即触发）。
  - **Go (`net/http`)**：将 `r.Context()` 直接透传至 `http.NewRequestWithContext`。
  - **Python (FastAPI / Starlette)**：通过 `StreamingResponse` 流式输出，并在 `await request.is_disconnected()` 为真时取消上游。
- **Rust 单进程轻量嵌入式 Agent（无需 Awaken Server）**：见 [Rust 嵌入式 Agent 指南](../guides/rust-embedded-agent.zh.md)。
