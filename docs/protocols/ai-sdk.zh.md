# Awaken 协议契约 — Vercel AI SDK（v5 / v6 / v7）

> **适用范围（浏览器前端优先推荐）**：基于 Awaken 的 Vercel **AI SDK UI Message Stream v1**（`x-vercel-ai-ui-message-stream: v1`）构建流式对话与原生工具审批前端。若场景需要双向共享 `state`、前端工具调用或 CopilotKit 生态，请改读 [ag-ui.zh.md](ag-ui.zh.md)。需先阅读 [llms-app-starter.zh.md](../llms-app-starter.zh.md)。

## 1. 版本铁律
- 前端**必须安装 `ai@^7` + `@ai-sdk/react@^4`**（Awaken 兼容 `ai@5/6/7` + `@ai-sdk/react@2/3/4` 的 `DefaultChatTransport` 与 `{ id, role, parts }` 消息模型）。
- **严禁安装 AI SDK v4（`@ai-sdk/react@1.x`）**，协议不兼容会导致流挂起或解析失败。

## 2. 精确端点（无需 `anthropic-beta` 头）
- `POST /v1/ai-sdk/chat` — **原生 Vercel AI SDK `DefaultChatTransport` 端点**（`grant.endpoints.ai_sdk_chat`）：直接接受原生 `{ "id": "<thread_id>", "messages": [...] }` 并返回 UI Message Stream v1 SSE；配套 `GET /v1/ai-sdk/chat/:tid/stream` 重连别名，让 `resume: true` 零胶水代码开箱即用。
- `POST /v1/ai-sdk/threads/:tid/runs` — 线程路径别名（`grant.endpoints.ai_sdk`），返回 AI SDK UI Message Stream v1 SSE 流。
- `GET /v1/ai-sdk/threads/:tid/messages` — 返回 `{ "items": UIMessage[] }`（权威已提交历史，含挂起中的 `approval-requested` 状态）。
- `DELETE /v1/ai-sdk/threads/:tid/runs` — 显式停止当前运行（返回 `202 Accepted` 及 `{ id, thread_id }` 回执）。
- `GET /v1/ai-sdk/threads/:tid/stream?after=<message_id>`（及 `GET /v1/ai-sdk/chat/:tid/stream`）— 刷新或断线后重连当前运行（空闲时返回 `204 No Content`）。
- **多 Agent 子线程（扁平 URL，复用同一枚 Session `aat_*`）**：
  - `GET /v1/ai-sdk/threads/:tid/children` — 列出当前 Session 下的协调子线程（`{ "items": [{ id: "sthr_*", parent_thread_id, target_kind, agent_id, latest_run_id }] }`）。
  - `GET /v1/ai-sdk/threads/:sthr/messages`、`GET /v1/ai-sdk/threads/:sthr/stream` 与 `DELETE /v1/ai-sdk/threads/:sthr/runs` — 自动由父 Session 的同一枚 `aat_*` 令牌鉴权，支持观测历史、重连实时流或单独停止某个子 Agent 而不影响主线程；禁止向子线程自由 `POST` 消息且跨 Session 一律 `403`。
- **前后端鉴权链路**：应用后端负责终端用户登录与业务库 ACL（`conversation_id -> awaken_session_id`，Awaken 对 `user`/`owner`/`tenant` 100% 不可见），通过官方 `@anthropic-ai/sdk` `beta.sessions.create()` 建标准会话，可按需通过 `PATCH /v1/awaken/sessions/:id/retention` 配置单会话空闲休眠/自动归档/清理策略，再经 `POST /v1/awaken/sessions/:id/tokens` 签发短期 `aat_*` 令牌（300s 默认、900s 上限、支持 `allowed_origin` 绑定、响应 `Cache-Control: no-store`、前端仅存内存）。

## 3. React 接入样例（异步提前续期 + 无损刷新 + Stop）
```tsx
import { useChat } from '@ai-sdk/react';
import { DefaultChatTransport, lastAssistantMessageIsCompleteWithApprovalResponses } from 'ai';

// tokenRef 仅存内存：{ access_token, expires_at, thread_id, endpoints }，临近过期前 30s 静默调 BFF 换发
async function getValidToken() {
  const cur = tokenRef.current;
  if (cur && Date.parse(cur.expires_at) - Date.now() > 30_000) return cur;
  const fresh = await fetch(`/api/conversations/${encodeURIComponent(conversationId)}/token`, { method: 'POST', credentials: 'same-origin' }).then((r) => r.json());
  tokenRef.current = fresh;
  return fresh;
}

// 进入/切换会话时从权威历史还原（公网直连 endpoints 与内网同源代理写法完全一致）：
// const grant = await getValidToken();
// const { items } = await fetch(grant.endpoints.ai_sdk_messages, {
//   headers: { Authorization: `Bearer ${grant.access_token}` },
// }).then((r) => r.json());
// setMessages(items);

const transport = useMemo(() => new DefaultChatTransport({
  api: runEndpointUrl, // grant.endpoints.ai_sdk（如 https://client.awaken.dev/v1/ai-sdk/threads/:tid/runs）
  headers: async () => ({ Authorization: `Bearer ${(await getValidToken()).access_token}` }),
}), [runEndpointUrl]);

const { messages, sendMessage, setMessages, stop, addToolApprovalResponse, status, error } = useChat({
  id: threadId,
  transport,
  sendAutomaticallyWhen: lastAssistantMessageIsCompleteWithApprovalResponses,
});

// 发送消息：await sendMessage({ text: input });
// 显式停止：先等服务端 202 确认再调 stop()
async function handleStop() {
  const grant = await getValidToken();
  await fetch(runEndpointUrl, {
    method: 'DELETE',
    headers: { Authorization: `Bearer ${grant.access_token}` },
  });
  stop();
}
```

## 4. 聊天窗口内原生工具审批（零轮询）
Awaken 在 AI SDK SSE 流中原生推送 `ToolApprovalRequest`，并在刷新拉取 `GET .../messages` 时完整还原挂起状态：
- 当消息 part 出现 `part.state === 'approval-requested'` 且存在 `part.approval?.id` 时，直接渲染允许/拒绝按钮：
  ```tsx
  <button onClick={() => addToolApprovalResponse({ id: part.approval.id, approved: true })}>允许</button>
  <button onClick={() => addToolApprovalResponse({ id: part.approval.id, approved: false })}>拒绝</button>
  ```
- Awaken 原生接收 `approval-responded` 并自动续流，**无需定时轮询**。
- 仅当需要「对话人 ≠ 审批人」的角色隔离审批或独立审批待办中心时，才改走后端官方 `@anthropic-ai/sdk` `awaken.beta.sessions.events.list(sid)` + `events.send(sid, { events: [{ type: 'user.tool_confirmation', tool_use_id, result }] })`。

## 5. 数据面接入：公网托管直连（默认推荐）vs 私有化同源代理
- **模式 A — 公网托管数据面直连（任意语言 BFF / Serverless / 移动端零 SSE 代理代码）**：在 Awaken 配置 `browser_origins = ["https://app.example.com"]` 与 `client_base_url = "https://client.awaken.dev"`，调 `POST /v1/awaken/sessions/:id/tokens` 时传 `allowed_origin: "https://app.example.com"`，浏览器直接连 `grant.endpoints.ai_sdk` / `ai_sdk_messages`（CORS 仅放行 `/v1/ai-sdk/*` 与 `/v1/ag-ui*` 的 `GET/HEAD/POST/DELETE`，控制面 100% 封闭，且永不发 `Access-Control-Allow-Credentials`）。
- **模式 B — 可选窄同源代理（Awaken 私有化内网部署，Node 22 + Express）**：
1. 仅白名单放行 `GET .../messages`、`GET .../stream` 与 `POST|DELETE .../runs`；
2. 强制透传浏览器 `Authorization: Bearer aat_*`，**严禁回退注入 `AWAKEN_API_KEY`**；
3. 必须监听 `res.on('close')`，**绝不可用 `req.on('close')`**。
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
