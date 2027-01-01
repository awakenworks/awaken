# Awaken Agents 应用构建契约（`llms-app-starter.txt`）

> **定位（L1 核心契约）**：面向任意 Coding Agent / LLM 的 **100% 应用中立、官方 SDK 优先**核心构建契约。默认本地服务地址为 **`http://127.0.0.1:8080`**（通过 `AWAKEN_BASE_URL` 配置）。先读本文件，再按前端/后端协议加载对应 L2 契约：
> - 后端标准资源与事件/审批（Agents / Sessions / Events / Files / Skills / Vaults / Deployments / Dreams）→ **直接用官方 `@anthropic-ai/sdk`（Node）/ `anthropic`（Python）**（覆盖 139 个兼容操作，原生分页与强类型），详见 [`docs/protocols/managed-agents.zh.md`](protocols/managed-agents.zh.md)
> - 浏览器前端（**优先推荐 Vercel AI SDK**）→ [`docs/protocols/ai-sdk.zh.md`](protocols/ai-sdk.zh.md)（`ai@^7` + `@ai-sdk/react@^4`，原生零轮询工具审批）
> - 浏览器前端（**一等支持 AG-UI**，适合双向共享状态/CopilotKit/交互画布）→ [`docs/protocols/ag-ui.zh.md`](protocols/ag-ui.zh.md)（`@ag-ui/client` `HttpAgent`）
> - 无状态 LLM 网关 → [`docs/protocols/llm-gateway.md`](protocols/llm-gateway.md) | MCP / A2A → [`docs/protocols/mcp-a2a.md`](protocols/mcp-a2a.md) | 总索引 → [`docs/llms.txt`](llms.txt)（`https://awakenworks.com/zh/agents/llms.txt`）

---

## 0. 从零获取、安装与启动 Awaken

若目标机器尚未安装或启动 Awaken Agents，可用以下 3 条命令从裸机一键就绪（单二进制内置控制台，服务端运行无需 Node.js / Python / Rust 工具链）：

```bash
# 1. 安装 Awaken Agents 单二进制（Windows PowerShell: irm https://awakenworks.com/install.ps1 | iex）
curl -fsSL https://awakenworks.com/install.sh | sh

# 2. 启动本机单节点服务（SQLite + OS 沙箱，默认 http://127.0.0.1:8080，本地 no-login 免登录模式）
awaken all-in-one --no-browser

# 3. 验证就绪探针与可用模型目录
curl -fsS http://127.0.0.1:8080/readyz
curl -fsS http://127.0.0.1:8080/v1/config/catalog   # 确认存在 offerings[].status === "active"
```

- **尚未连接可用模型？** 打开控制台（`http://127.0.0.1:8080/w/default/models`）或调用 `POST /v1/config/provider-connections` 添加 BYOK 模型密钥（DeepSeek、OpenAI、Anthropic、Gemini、Kimi、OpenRouter、Ollama/vLLM），或直接启用本机已登录的 ACP CLI（`claude`、`codex`、`agy`）。
- **生产部署**：启用 `identity_mode = "self-managed"`（或通过官方 OCI Helm Chart `oci://ghcr.io/awakenworks/charts/awaken`、`topology=split` 部署到 Kubernetes），配置 `ai_sdk_browser_origins` 开启浏览器直连 CORS 白名单，并在控制台 →「访问密钥（`/w/default/access`）」签发工作区服务密钥填入后端 `AWAKEN_API_KEY`。

---

## 1. 架构与安全铁律（不可违反）

1. **官方 SDK 优先、零自建 Agent Loop**：后端一律优先通过官方 `@anthropic-ai/sdk`（`baseURL: AWAKEN_BASE_URL`）操作标准资源（Agents / Environments / Sessions / Events / Files / Skills / Vaults / Deployments / Dreams / Memory Stores），严禁直连上游模型推理端点或手写工具循环。
2. **平台对应用身份完全不可见（安全责任共担）**：
   - **Awaken 只验证你的后端（`AWAKEN_API_KEY`），绝不认识也不感知你的终端用户**。应用定义的 `user`、`owner`、`tenant` 与业务 ACL 对 Awaken 完全不可见。
   - **应用自身数据库 + BFF 负责**：终端用户登录/SSO（Cookie/JWT/Forward Auth）、租户/组织成员关系、RBAC/分享权限校验，以及极薄映射表（`conversation_id <-> awaken_session_id`）。
   - **Awaken 负责**：`Workspace` 隔离、不透明 `session_id` / `external_thread_id`、会话权威消息与事件历史（严禁在应用库复制聊天正文 Transcript）、产物与沙箱，以及短期 `aat_*` 能力令牌边界。
3. **密钥零进浏览器**：`AWAKEN_API_KEY` 仅允许存在于服务端；浏览器仅通过已鉴权 BFF 换发 **300 秒默认（上限 900 秒）**短期能力令牌 `aat_*` 并仅存内存变量（严禁写 `localStorage` / `sessionStorage` / `VITE_*`）。临近过期时由前端凭业务登录态调 BFF 静默换发。
4. **身份与密钥区分**：
   - `identity_mode = "no-login"`（仅本机开发）：传占位值 `local-no-login` 即可，免创建 Key。
   - `identity_mode = "self-managed"`（生产）：在 Console →「访问密钥（`/w/default/access`）」创建 Workspace Service API Key 填入服务端 `AWAKEN_API_KEY`（**切勿与上游模型供应商 Key 混淆**）。
5. **先发布再运行**：通过 Control API 更新草稿后必须调用 `/publish`；使用官方 SDK `client.beta.agents.create(...)` 创建的 Agent 自动可用并返回精确版本号 `version`。
6. **Fail-Closed 与反假实现禁令**：上游非 2xx 必须原样返回 `502 / 401`，严禁在 `catch` 分支返回 `mock_token`、回退注入 `AWAKEN_API_KEY`，或用 `alert()` / 纯前端 `useState` 伪造上传、审批与产物下载。

---

## 2. 后端集成：官方 `@anthropic-ai/sdk` + 极薄 Awaken Web 扩展

### (A) 优先用官方 `@anthropic-ai/sdk`（自动处理类型、分页与互斥 Beta 头）
```js
import Anthropic, { toFile } from '@anthropic-ai/sdk';

const awaken = new Anthropic({
  baseURL: process.env.AWAKEN_BASE_URL ?? 'http://127.0.0.1:8080',
  apiKey: process.env.AWAKEN_API_KEY ?? 'local-no-login', // 仅服务端
  maxRetries: 0, // 避免非幂等写操作自动重发
});
const MANAGED = { betas: ['managed-agents-2026-04-01'] };

// 1) 上传附件 / 技能（@anthropic-ai/sdk 的 files.* / skills.* 为 GA 命名空间，无需手动传 anthropic-beta 头）
const uploaded = await awaken.files.upload({ file: await toFile(buffer, 'orders.csv', { type: 'text/csv' }) });
// 列出/核验正式文件：注意用户上传的输入文件 downloadable 为 false（调 download 会返 400），仅 Agent/沙箱产出的交付文件 downloadable 为 true 可下载
const { data: files } = await awaken.files.list();
const deliverables = files.filter((f) => f.downloadable);
// 下载交付物：const res = await awaken.files.download(deliverables[0].id);

// 技能：文件名必须字面量 'SKILL.md'；重复上传返 409，可先 awaken.skills.list() 幂等复用
const { data: existingSkills } = await awaken.skills.list();
const skill = existingSkills.find((s) => s.display_title === '周报规范')
  ?? await awaken.skills.create({ display_title: '周报规范', files: [await toFile(skillBuf, 'SKILL.md', { type: 'text/markdown' })] });

// 2) 创建 Agent（支持标准 Managed Agents 工具集、Skills、MCP；@anthropic-ai/sdk v1+ 已自动带 managed-agents-2026-04-01，老版本可显式传 ...MANAGED）
// 规范 agent_toolset_20260401 工具名：read | write | edit | glob | grep | bash
const agent = await awaken.beta.agents.create({
  name: '运营分析搭档',
  model: readyModelId, // 从 AWAKEN_MODEL_ID 或 GET /v1/config/catalog 获取，勿硬编码
  system: '严格按挂载技能与真实文件数据分析。',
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
// 3) Vaults / Deployments / Dreams 全部同款官方 SDK 一行调用：
// awaken.beta.vaults.create(...) / awaken.beta.vaults.credentials.create(...)
// awaken.beta.deployments.create({ name: 'daily-check', agent: agent.id, environment_id: 'env_default', schedule: {...}, initial_events: [...], ...MANAGED })
// awaken.beta.deployments.run(dep.id, MANAGED)  |  awaken.beta.dreams.create(...)
```
> **多岗位技能推荐模式**：为每个岗位发布 **1 个独立 Agent**，避免并发修改同一 Agent 互相覆盖。
> **叠加 Awaken 原生扩展（`state_machine`、灾备 `model_candidates`、`max_steps`、`recovery_policies`）**：继续用官方 `awaken.beta.agents.create()` / `update()` 创建和更新 Agent，再通过 `PATCH /v1/awaken/agents/:id/extensions`（无 `anthropic-beta` 头；默认预校验后原子 `publish: true`，保留所有 Anthropic 核心字段，且后续 SDK `beta.agents.update()` 不会覆盖已配置扩展）叠加 Awaken 专有字段。仅当需要控制台草稿流或全量文档 GitOps 时再使用 `PUT /v1/config/agents/:id` → `POST .../publish`。

### (B) 仅在 3 处应用身份无感知的 Awaken 扩展使用极薄裸 HTTP（全部无 `anthropic-beta` 头，仅后端）

1. **查询已连接就绪模型（BYOK / 本机 ACP）**：`GET /v1/config/catalog`
   ```json
   {
     "offerings": [
       { "model_id": "deepseek-chat", "provider_id": "deepseek", "protocol_endpoint_id": "deepseek.open_ai_chat", "dialect": "open_ai_chat", "status": "active" }
     ]
   }
   ```
   > 过滤就绪模型：`offerings.filter((o) => o.status === 'active')`（服务端显式输出 `"status": "active" | "unavailable"`）。`GET /v1/models` 仅返回已发布 Agent 引用到的模型（未发布前为空）。
   >
   > **模型与底层 Agent 执行器选择语法（`model.id`）**：支持 `<model-id>`、`<model-id>;provider=<p>;api=<d>;endpoint=<e>`、`executor=acp:<runtime>`（支持 `agy`、`claude`、`codex`、`gemini`、`opencode`、`hermes`，直接复用本机 CLI 登录态与默认模型）、`<model-id>;provider=<p>;api=<d>;endpoint=<e>;executor=acp:<runtime>` 以及 `profile=<id>`；单个会话可不修改 Agent 直接用 `agent: { type: "agent_with_overrides", id, model: { id: "executor=acp:agy" } }` 覆写。

2. **增量 Agent 扩展叠加**：`GET` / `PATCH /v1/awaken/agents/:id/extensions`
   ```json
   {
     "version": 1,
     "plugins": ["state_machine"],
     "plugin_config": { "state_machine": { "machines": [{ "name": "workflow", "initial": "INIT", "states": {} }] } },
     "max_steps": 24
   }
   ```
   > 严格拒绝 Anthropic 核心字段（`deny_unknown_fields`），写前预校验零损坏草稿，`plugin_config` / `recovery_policies` 按键合并（传 `null` 删除键），默认原子发布（`publish: true`）。

3. **标准会话的短期浏览器令牌（`aat_*`）与沙箱休眠**：`/v1/awaken/sessions/:id/*`（浏览器令牌调此家族在受保护模式一律 `401`；零 `user`/`owner`/`tenant` 字段）
   - **第 1 步 — 用官方 SDK 创建/管理标准 Session**：调用 `awaken.beta.sessions.create({ agent, environment_id: "env_default", resources, vault_ids, ...MANAGED })`，在**应用自身数据库**保存 `(conversation_id, app_user_id, app_tenant_id, acl, awaken_session_id)` 并由应用库负责会话列表/筛选（Awaken 对应用终端用户与租户 100% 不可见）。
   - **第 2 步 — 签发 / 续期短期浏览器令牌（`201 Created`，BFF 必设 `Cache-Control: no-store`）**：BFF 完成终端用户登录校验与 `conversation_id` 业务 ACL 鉴权后，调用 `POST /v1/awaken/sessions/:session_id/tokens`：
     ```json
     {
       "protocols": ["ai-sdk"],
       "operations": ["thread.run", "thread.messages.read"],
       "expires_in_seconds": 300,
       "allowed_origin": "https://app.example.com"
     }
     ```
     *(省略 `external_thread_id` 时，Awaken 会按 `:session_id` 确定性派生稳定的不透明线程 ID，F5 刷新调 `GET .../threads/:tid/messages` 无损恢复且无需额外落库字段；Web 端推荐传 `allowed_origin` 把该枚令牌钉死到你的精确前端 Origin，防止同网关其他源盗用；前端选 AG-UI 时 `protocols` 设为 `["ag-ui"]`；只读视图 `operations` 仅传 `["thread.messages.read"]`。)*
   - **吊销令牌（`204 No Content`）**：`DELETE /v1/awaken/sessions/:session_id/tokens/:token_id`（登出或收回权限时立即调用）。
   - **主动休眠空闲沙箱（`200 OK` / `202 Accepted`）**：`POST /v1/awaken/sessions/:session_id/suspend`（提前释放空闲计算资源，Session 保持存活且后续消息自动恢复）。
   - **单会话保留策略（`200 OK`）**：`GET` / `PATCH /v1/awaken/sessions/:session_id/retention` — 按单个 Session 覆盖或清除（传 `null` 恢复继承 Environment 默认）`idle_suspend_after_secs`（空闲沙箱休眠秒数）、`idle_archive_after_secs`（空闲自动归档并触发持久化 `session.terminated` Webhook 事件）以及 `archived_delete_after_secs`（归档后自动清理并触发 `session.deleted`）。
   - **已废弃旧别名**（仅保留向后兼容并返回 RFC 8594 `Deprecation: true` + `Link` 继任头；新应用禁止使用）：`/v1/awaken/client-sessions*`、`/v1/awaken/client-tokens*`、`/v1/application-access-tokens*`、`/v1/awaken/sessions/:id/sandbox/suspend`。

### (C) 精确响应结构与规范状态枚举（零猜测）
- **标准 Managed `Session`（`awaken.beta.sessions.create` / `retrieve`）**：`{ id, type: "session", agent, environment_id, status, title, metadata, resources, usage, created_at, updated_at, archived_at }` —— `status` 规范枚举：**`"running" | "rescheduling" | "idle" | "terminated"`**。
- **`IssuedSessionToken`（`POST /v1/awaken/sessions/:id/tokens` 响应）**：`{ id, object: "client_token", token_type: "Bearer", access_token, expires_at /* ISO-8601 字符串 */, session_id, external_thread_id, protocols, operations, endpoints: { ai_sdk?, ai_sdk_chat?, ai_sdk_messages?, ag_ui? } }`。
- **事件追踪、独立审批收件箱与评测回放（主推官方 SDK）**：使用 `awaken.beta.sessions.retrieve(sid, MANAGED)` 获取状态与用量，用 `for await (const ev of awaken.beta.sessions.events.list(sid, { order: 'asc', ...MANAGED }))` 自动游标分页读取全部事件；当 `ev.type === 'session.status_idle' && ev.stop_reason?.type === 'requires_action'` 时，`ev.stop_reason.event_ids` 即挂起待人工审批的 `tool_use_id` 列表；审批回传走 `awaken.beta.sessions.events.send(sid, { events: [{ type: 'user.tool_confirmation', tool_use_id, result: 'allow' | 'deny', deny_message }], ...MANAGED })`。
- **`GET /v1/ai-sdk/threads/:tid/messages` & `GET /v1/ag-ui/threads/:tid/messages`**：均返回 `{ items: Message[], cursor?: string | null }`（字段是 **`items`**，不是 `data`）。
- **沙箱文件约定**：用户上传挂载的附件统一规范在 `/mnt/session/uploads/` 下；持久记忆库优先通过官方 SDK `awaken.beta.memoryStores.create({ name: "user-memory" })` 创建并按 `resources: [{ type: "memory_store", memory_store_id, access: "read_write" }]` 挂载；产物核验以 `awaken.files.list()` / `awaken.files.retrieveMetadata(id)` 确认为准。

---

## 3. 核心鉴权边界：终端用户鉴权 + 令牌换发 + 流式数据面

> **应用全权负责终端用户鉴权（严防 IDOR 越权）**：绝不可信任浏览器传入的 `user_id` 头/参数，也绝不可未校验应用库 ACL 就直接拿 `:session_id` 换发令牌！
>
> ```js
> // ❌ 严重越权漏洞（IDOR）：轻信前端头，或未校验归属直接换令牌
> const badUser = req.headers['x-user-id']; // 攻击者可伪造任意用户！
> await fetch(`${AWAKEN_BASE_URL}/v1/awaken/sessions/${req.params.id}/tokens`, { method: 'POST' }); // 盗取任意会话！
>
> // ✅ 安全模式：校验业务 Cookie/JWT -> 查应用自身 DB ACL -> 换发收窄权限的短期 aat_*
> const currentUser = await verifyAppSessionCookieOrJwt(req);
> const conv = await appDb.findAuthorizedConversation(req.params.convId, currentUser);
> if (!conv) return res.status(403).json({ error: 'Forbidden' });
> const operations = conv.canWrite ? ['thread.run', 'thread.messages.read'] : ['thread.messages.read'];
> // Awaken 全程绝不会看到 currentUser.id 或 currentUser.tenantId，只看到不透明的 conv.awakenSessionId！
> ```
>
> **流式数据面 2 种接入模式**（两种模式下浏览器前端代码完全一致）：
> - **模式 A（公网托管数据面直连 — 公网部署默认推荐，任意语言 BFF/Serverless/移动端零 SSE 代理代码）**：在 Awaken 配置 `browser_origins = ["https://app.example.com"]` 与 `client_base_url = "https://client.awaken.dev"`（CORS 仅放行 `/v1/ai-sdk/*` 与 `/v1/ag-ui*` 的 `GET/HEAD/POST/DELETE`，不发 `Allow-Credentials`，`/v1/sessions`、`/v1/agents`、`/v1/awaken/*`、`/v1/config/*` 100% 封闭）。签发 `aat_*` 时传入 `allowed_origin`，BFF 仅返回 `{ access_token, expires_at, thread_id, endpoints }`，浏览器直接按 `endpoints` 流式收发与停止！
> - **模式 B（同源窄流式代理 — Awaken 私有化留在内网时的可选模式）**：BFF 仅放行 `GET .../messages`、`POST|DELETE .../runs` 与 `GET .../stream`，原样透传浏览器 `Bearer aat_*`（严禁注入 `AWAKEN_API_KEY`；在 Node 22 + Express 下**必须监听 `res.on('close')`**，绝不可用 `req.on('close')`）。

```js
import { Readable } from 'node:stream';

// 1) POST /api/conversations/:convId/token — 校验 Origin + 业务登录态 + 应用库 ACL，签发 300s 内存短期 aat_*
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
  body: JSON.stringify({ protocols: ['ai-sdk'], operations, expires_in_seconds: 300 }), // AG-UI 用 ['ag-ui']
});
if (!r.ok) return res.status(502).json({ error: 'Token issuance failed' });
const grant = await r.json();
res.setHeader('Cache-Control', 'no-store');
res.json({ access_token: grant.access_token, expires_at: grant.expires_at, thread_id: grant.external_thread_id, endpoints: grant.endpoints });

// 2) 窄同源流式代理（AI SDK 仅放行 GET .../messages 与 POST|DELETE .../runs；AG-UI 放行 POST /v1/ag-ui 与 GET .../messages、DELETE .../runs）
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

## 4. 前端协议选型与高级模块指引

- **前端优先 Vercel AI SDK（[protocols/ai-sdk.zh.md](protocols/ai-sdk.zh.md)）**：通用对话、文档问答、需要开箱零轮询工具审批卡片（`ai@^7` + `@ai-sdk/react@^4`，`DefaultChatTransport` 指向 `/v1/ai-sdk/threads/:tid/runs`，严禁 `@ai-sdk/react@1.x`）。
- **前端一等支持 AG-UI（[protocols/ag-ui.zh.md](protocols/ag-ui.zh.md)）**：需要双向共享 `state`、前端工具调用、CopilotKit 生态或交互式画布实时状态同步（`@ag-ui/client` `HttpAgent`）。
- **状态机 & 多智能体**：`plugins: ["state_machine"]` + `plugin_config.state_machine.machines`；协调器 `multiagent: { type: "coordinator", agents: [{ type: "agent", id: "<published-id>" }] }`。示例（写前必读）：
  ```json
  { "machines": [{ "name": "read_before_write", "scope": "thread", "key": "{file_path}", "initial": "unread", "transitions": [
    { "on": "read(file_path ~ \"*\")", "from": ["unread", "read", "written"], "to": "read" },
    { "on": "write(file_path ~ \"*\")", "from": ["read", "written"], "to": "written", "on_violation": { "action": "deny", "reason": "Read before writing." } }
  ] }] }
  ```
- **双源隔离预览（交互作品/代码画布）**：严禁主站同源用 `dangerouslySetInnerHTML` 或同源 `iframe` 渲染生成内容；完整双源 CSP / HMAC / Nonce / `lockVersion` `409` 契约见 [`docs/guides/production-checklist.zh.md`](guides/production-checklist.zh.md)。

---

## 5. 交付前必跑的 4 项机械自检
1. **语法与类型检查**：全部 `.mjs` 过 `node --check`，前端过 `tsc --noEmit && vite build`。
2. **静态安全扫描**：前端零 `AWAKEN_API_KEY`、`localStorage`/`sessionStorage` 存令牌或上游 LLM 域名；服务端零自建 Loop、零 Key 回退、代理监听 `res.on('close')`、令牌响应带 `Cache-Control: no-store`。
3. **契约核对**：标准资源优先走 `@anthropic-ai/sdk`（无手拼互斥 Beta 头错误）；历史拉取读 `body.items`；`/v1/deployments` 列表项取 `agent.id`（对象非字符串）。
4. **真机冒烟**：对真实本地 Awaken 跑通初始化 → 建会话/换令牌 → 流式回复 → F5 无损刷新 → 审批/文件/定时闭环。
