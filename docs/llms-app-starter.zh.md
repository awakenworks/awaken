# Awaken Agents 应用构建契约（`llms-app-starter.txt`）

> **定位**：面向任意 Coding Agent / LLM 的 **100% 应用中立**机器可读构建契约（`< 11 KB`）。不假设任何行业、UI 风格或产品形态。任何 Web / 桌面 / 后端应用均按「**核心契约 + 按需组合 M1–M4 正交能力模块**」构建，**零自定义 SDK**，直接复用官方 `@anthropic-ai/sdk` 与 `@ai-sdk/react`。

---

## 1. 架构与安全铁律（不可违反）

1. **零自建 Agent Loop**：严禁直连 OpenAI / Anthropic / DeepSeek / Gemini 等推理端点或手写工具循环；所有推理、沙箱、工具、恢复全部交由 Awaken 执行。
2. **单一历史权威**：应用数据库**只存映射** `conversation_id ↔ { user_id, agent_id, managed_session_id, external_thread_id, title }`，**严禁**复制聊天正文（Transcript）；刷新页面必须从 Awaken 读取历史。
3. **密钥零进浏览器**：`AWAKEN_API_KEY` 仅允许存在于服务端；浏览器只能通过 BFF 换取 **300 秒**短期 `application-access-token` 并仅存内存变量（严禁写 `localStorage` / `sessionStorage` / `VITE_*`）。
4. **身份与密钥区分**：
   - `identity_mode = "no-login"`（仅限本机开发）：服务端传占位值 `local-no-login` 即可，免创建 Key。
   - `identity_mode = "self-managed"`（受保护/生产）：在 Awaken Console →「访问密钥（`/w/default/access`）」创建「工作区管理员（`workspace_admin`）」Service API Key 填入服务端 `AWAKEN_API_KEY`（**切勿与上游模型供应商 Key 混淆**）。
5. **先发布再运行**：未发布草稿不能启动 Session；配置或修改 Agent 后必须调用 `/publish`。
6. **Fail-Closed 与反假实现禁令**：
   - 上游 Awaken 返回非 2xx 或连接失败时必须原样返回 `502 / 401` 错误，**严禁**在 `catch` 或失败分支返回 `mock_token`、拼接 `AWAKEN_API_KEY` 或在代理中回退注入 `AWAKEN_API_KEY`；
   - 严禁使用 `alert()`、硬编码示例产物或纯本地 `useState` 伪造上传、审批或产物下载。

---

## 2. 精确 API 与请求头契约（严禁编造路径或字段名）

> **请求头铁律**：以下 4 组 `anthropic-beta` 头**严格互斥，绝不混拼**；Control API、`/v1/awaken/*`、`/v1/application-access-tokens`、`/v1/ai-sdk/*`、`/v1/ag-ui*`、`/v1/deployments` **不需要**任何 `anthropic-beta` 头。

| 路由家族 | 精确路径 | `anthropic-beta` 头 |
| --- | --- | --- |
| 控制面（Agent 配置/发布） | `PUT /v1/config/agents/:id`<br>`POST /v1/config/agents/:id/publish`<br>`PUT /v1/config/agents/:id/resources` | **无** |
| **原生浏览器令牌（推荐）** | `POST /v1/awaken/client-tokens`（一步建/绑会话+签令牌）<br>`DELETE /v1/awaken/client-tokens/:id`（吊销） | **无** |
| 显式休眠沙箱（仅服务端） | `POST /v1/awaken/sessions/:sid/sandbox/suspend` | **无** |
| 底层批量浏览器令牌 | `POST /v1/application-access-tokens`（兼容/多绑定） | **无** |
| 前端 AI SDK / AG-UI 入口 | `GET /v1/ai-sdk/threads/:tid/messages`<br>`POST\|DELETE /v1/ai-sdk/threads/:tid/runs`<br>`POST /v1/ag-ui` | **无** |
| 定时部署（Cron） | `POST /v1/deployments`<br>`POST /v1/deployments/:id/run` | **无** |
| Managed Sessions & 审批 | `POST /v1/sessions`（**不存在** `/v1/managed_sessions` 或 `/v1/threads`）<br>`GET\|POST /v1/sessions/:sid/events` | `managed-agents-2026-04-01` |
| 文件上传/下载 | `POST /v1/files`、`GET /v1/files/:fid/content` | `files-api-2025-04-14` |
| 技能上传 | `POST /v1/skills`（multipart: `file` 文件名**必须为字面量 `SKILL.md`** + `display_title`） | `skills-2025-10-02` |
| 持久记忆库 | `POST /v1/memory_stores` | `agent-memory-2026-07-22` |

### 精确请求体样例（原样遵循字段名）

#### (A) 配置并发布 Agent（`PUT /v1/config/agents/:id` → `POST .../publish`）
```json
{
  "id": "my-agent-id",
  "name": "显示名称",
  "description": "用途说明",
  "model": { "id": "<从 AWAKEN_MODEL_ID 或 GET /v1/config/catalog 获取的已就绪模型ID，勿硬编码 default>" },
  "system": "系统指令正文",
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
> 注意：若不启用插件，`plugins` 必须为 `[]`、`plugin_config` 为 `{}`。

#### (B) 推荐：一步签发浏览器令牌与会话（`POST /v1/awaken/client-tokens`，无 `anthropic-beta`）
首轮懒建会话（带 `Idempotency-Key` 请求头；`environment_id` 可省略以使用默认 Environment）：
```json
{
  "external_thread_id": "thr_conv_1",
  "create_session": { "agent": "my-agent-id", "title": "会话标题" },
  "protocols": ["ai-sdk", "ag-ui"],
  "operations": ["thread.run", "thread.messages.read"],
  "expires_in_seconds": 900
}
```
已有会话或续期（改传 `session_id`，绝不重复建会话）：
```json
{
  "external_thread_id": "thr_conv_1",
  "session_id": "sesn_...",
  "protocols": ["ai-sdk", "ag-ui"],
  "operations": ["thread.run", "thread.messages.read"],
  "expires_in_seconds": 900
}
```
> 返回 `{ "token_id", "access_token", "expires_at", "session_id", "thread_id", "agent_id", "endpoints": { "ai_sdk", "ag_ui", "messages", "stop" } }`；BFF 返回浏览器必带 `Cache-Control: no-store`。浏览器令牌访问 `/v1/awaken/client-tokens` 或 `/v1/awaken/sessions/:sid/sandbox/suspend` 会被服务端直接拒绝（`401`）。

#### (C) 底层会话与批量令牌（`POST /v1/sessions` + `POST /v1/application-access-tokens`）
当服务端直接通过 `@anthropic-ai/sdk` 管理 Session（`anthropic-beta: managed-agents-2026-04-01`，`environment_id` 可选）或需单令牌绑定多会话时使用；**不存在 `/v1/threads` 端点**。服务端可调用 `POST /v1/awaken/sessions/:sid/sandbox/suspend` 提前休眠沙箱（下次发消息自动恢复）。

---

## 3. 核心 BFF 安全边界（最小可拷贝参考，Node 22 原生 `fetch`）

```js
// 1) POST /api/connection：校验同源 Origin + 业务用户权限后签发短期令牌（也可直接使用 @awaken/server）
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

// 2) 窄同源流式代理：仅放行 GET .../messages 与 POST|DELETE .../runs，严禁回退注入 AWAKEN_API_KEY
// 匹配 /awaken/v1/ai-sdk/threads/:tid/:resource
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

## 4. 按需组合的 4 个正交能力模块

### M1 · 前端实时流式对话与刷新零丢历史（`@ai-sdk/react`）
- 切会话或页面加载时先调 `POST /api/connection` 拿到内存态 `{ access_token, thread_id }`；
- 立刻调 `GET /awaken/v1/ai-sdk/threads/${thread_id}/messages`（带 `Authorization: Bearer ${access_token}`），读取返回 JSON 中的 **`body.items`** 回填 `setMessages(body.items)`；
- `useChat` 必须指向 **`api: /awaken/v1/ai-sdk/threads/${thread_id}/runs`**（注意必须带 `/runs`）；点击「停止」调 `DELETE /awaken/v1/ai-sdk/threads/${thread_id}/runs`（预期返回 `202`）。

### M2 · 文件附件、技能包与跨会话记忆
- **上传附件**：浏览器传给 BFF `POST /api/files`，BFF 转发 `POST /v1/files`（`anthropic-beta: files-api-2025-04-14`）拿到 `file_id`，通过 `PUT /v1/config/agents/:id/resources` 或 Session 资源绑定挂载为 `read_only`；产物通过 `GET /v1/sessions/:sid/events` / `/v1/files/:fid/content` 真实读取下载。
- **技能包（Skills）**：`POST /v1/skills`（`anthropic-beta: skills-2025-10-02`），`form.append('file', blob, 'SKILL.md')`（第三个参数文件名**必须为字面量 `'SKILL.md'`**，否则报 `skill upload has no SKILL.md at the bundle root`）+ `form.append('display_title', title)`，再在 Agent `skills` 字段以 `{ type: "custom", skill_id, version: "latest" }` 绑定。
- **持久记忆（Memory）**：`POST /v1/memory_stores`（`anthropic-beta: agent-memory-2026-07-22`），在 Agent `resources` 中以 `{ target: { kind: "memory_store", id }, mount_path: "/mnt/memory/...", access: "read_write" }` 挂载。

### M3 · 人工审批、行为状态机、多智能体与定时/评测
- **工具人工审批**：BFF 暴露 `GET /api/conversations/:id/events` 与 `POST /api/conversations/:id/confirm`，服务端调用 `POST /v1/sessions/:sid/events`（`anthropic-beta: managed-agents-2026-04-01`）提交精确事件：
  ```json
  { "events": [{ "type": "user.tool_confirmation", "tool_use_id": "<id>", "result": "allow" }] }
  ```
- **操作顺序状态机**：在 Agent `plugins: ["state_machine"]` + `plugin_config.state_machine.machines` 声明前置转移规则与 `on_violation: { action: "deny", reason: "..." }`。
- **多智能体委托**：在协调 Agent 上配置 `multiagent: { type: "coordinator", agents: [{ type: "agent", id: "<published-specialist-id>" }] }` + `delegation_limits: { max_depth, max_parallel, max_total }`。
- **定时调度**：`POST /v1/deployments`（含 `agent`, `environment_id`, `schedule: { type: "cron", expression, timezone }`, `initial_events`）与 `POST /v1/deployments/:id/run`（返回独立 `session_id`）。
- **批量评测**：产品库维护不可变 `Dataset` 与 `BatchRun`，Worker 按每个 Case 启动锁版 `Session` 并调用 `define_outcome` / `outcome_evaluation`。

### M4 · 可执行产物双源隔离预览与不可变版本（凡渲染生成 HTML/组件必选）
- 严禁在主站同源域内用 `dangerouslySetInnerHTML` 或同源 `iframe` 渲染生成内容；
- 独立进程/端口启动 `preview-server`（Origin B），凭 HMAC 短期签名票据提供内容寻址只读字节，并通过 Nonce `postMessage` 桥与主站（Origin A）交换节点选区、批注锚点与视口信息；
- Agent 提交物仅为候选 Proposal，经宿主结构/安全校验后落盘不可变 `Revision`（`r1 → r2`），验收采用携带 `lockVersion` 乐观锁（过期返回 `409`）。

---

## 5. 交付前必跑的 4 项机械自检
1. **逐文件语法校验**：对所有生成 `.mjs` 文件逐个运行 `node --check <file>`，确认 0 语法错误。
2. **静态安全扫描**：确认 `web/` 目录零出现 `AWAKEN_API_KEY`、`localStorage`、`sessionStorage` 或上游推理 URL；`server/` 零出现自定义工具循环或 `AWAKEN_API_KEY` 失败回退。
3. **契约核对**：确认不存在 `/v1/managed_sessions`、`/v1/threads` 等伪造端点；`useChat` 指向 `.../runs` 且启动拉取 `GET .../messages` 的 `body.items`。
4. **真机冒烟**：启动本地 Awaken（`no-login` 或 `self-managed`）运行 `seed` 脚本与核心链路，确认发消息 → 刷新零丢历史 → 真实审批/文件闭环通过。
