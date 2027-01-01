# Awaken 协议契约 — AG-UI（`@ag-ui/client`）

> **适用范围（一等支持：双向共享状态 / 交互画布 / CopilotKit）**：基于 Awaken **AG-UI** 协议构建事件驱动前端。常规对话与开箱工具审批卡片可优先选用 [ai-sdk.zh.md](ai-sdk.zh.md)；需要双向 `state` 同步、前端工具或 CopilotKit 生态时选用 AG-UI。需先阅读 [llms-app-starter.zh.md](../llms-app-starter.zh.md)。

## 1. 官方依赖
- 安装 `@ag-ui/client`（官方 `HttpAgent`）。

## 2. 精确端点与能力令牌（无需 `anthropic-beta` 头）
- `POST /v1/ag-ui` — 接收 AG-UI 运行请求（`threadId`、`runId`、`messages`、`tools`、`context`、`state`），输出标准 AG-UI SSE 事件流（`RUN_STARTED`、`TEXT_MESSAGE_*`、`TOOL_CALL_*`、`RUN_FINISHED`、`RUN_ERROR`）。
- `GET /v1/ag-ui/threads/:tid/messages`（可选分页 `?size=50&cursor=...`）— 返回权威已提交历史 `{ "items": AgUiMessage[], "cursor": string | null }`（含 `user` / `assistant` / `tool` 与 `toolCalls`）。
- `GET /v1/ag-ui/threads/:tid/children` — 列出当前 Session 下的协调子线程（`{ "items": [{ id: "sthr_*", parent_thread_id, target_kind, agent_id, latest_run_id }] }`）；父 Session 的同一枚 `aat_*` 令牌自动覆盖扁平子线程 `GET /v1/ag-ui/threads/:sthr/messages` 历史读取与 `DELETE /v1/ag-ui/threads/:sthr/runs` 独立停止（禁止向子线程自由 `POST` 且跨 Session 返回 `403`）。
- `DELETE /v1/ag-ui/threads/:tid/runs` — 显式停止当前运行（返回 `202 Accepted` 及 `{ id, thread_id }` 回执）。
- **前后端鉴权链路**：应用后端负责终端用户登录与业务库 ACL（`conversation_id -> awaken_session_id`，Awaken 对 `user`/`owner`/`tenant` 100% 不可见），通过官方 `@anthropic-ai/sdk` `beta.sessions.create()` 建标准会话，再经 `POST /v1/awaken/sessions/:id/tokens` 签发短效 `aat_*` 令牌，传 `protocols: ["ag-ui"]`、`operations: ["thread.run", "thread.messages.read"]`（只读视图仅传 `["thread.messages.read"]`）以及可选 `allowed_origin` 绑定。
- 请求体里的 `threadId` **必须与令牌绑定的 `external_thread_id` 完全一致**。

## 3. 浏览器接入样例（历史恢复 + 异步续期 + `HttpAgent` + Stop）
```ts
import { HttpAgent } from '@ag-ui/client';

async function getValidToken() {
  const cur = tokenRef.current;
  if (cur && Date.parse(cur.expires_at) - Date.now() > 30_000) return cur;
  const fresh = await fetch(`/api/conversations/${encodeURIComponent(conversationId)}/token`, { method: 'POST', credentials: 'same-origin' }).then((r) => r.json());
  tokenRef.current = fresh;
  return fresh;
}

// 1) F5 刷新 / 切换会话时从权威历史恢复
async function hydrateHistory(dataPlaneBase: string, threadId: string) {
  const grant = await getValidToken();
  const { items } = await fetch(`${dataPlaneBase}/v1/ag-ui/threads/${encodeURIComponent(threadId)}/messages`, {
    headers: { Authorization: `Bearer ${grant.access_token}` },
  }).then((r) => r.json());
  return items;
}

// 2) 发起一次 AG-UI Run（失败重试须保留同一个 runId）
const grant = await getValidToken();
const agent = new HttpAgent({
  url: grant.endpoints.ag_ui, // 如公网直连 https://client.awaken.dev/v1/ag-ui 或内网代理 /awaken/v1/ag-ui
  threadId: grant.thread_id,
  headers: { Authorization: `Bearer ${grant.access_token}` },
});
await agent.runAgent({ runId: crypto.randomUUID() }, {
  onTextMessageContentEvent: ({ event }) => appendDelta(event.delta),
  onRunFinishedEvent: () => markIdle(),
  onRunErrorEvent: ({ event }) => showError(event.message),
});

// 3) 显式停止：DELETE ${dataPlaneBase}/v1/ag-ui/threads/:tid/runs（等待 202）
```

## 4. 数据面接入（公网直连 vs 私有化代理）与重试铁律
- **模式 A — 公网托管数据面直连（默认推荐，BFF 零 SSE 代理代码）**：在 Awaken 配置 `browser_origins` 与 `client_base_url`，签发 `aat_*` 时传 `allowed_origin`；CORS 放行 `/v1/ag-ui*` 的 `GET/HEAD/POST/DELETE`，控制面保持 100% 封闭。
- **模式 B — 可选窄同源代理（私有化内网部署）**：仅放行 `POST /v1/ag-ui`、`GET /v1/ag-ui/threads/:tid/messages`、`DELETE /v1/ag-ui/threads/:tid/runs`，强制透传浏览器 `Bearer aat_*`（严禁回退注入 `AWAKEN_API_KEY`），监听 `res.on('close')` 并用 `Readable.fromWeb(upstream.body).pipe(res)` 无缓冲透传 SSE。
- **保留原始身份**：重试未确认的 AG-UI Run 前先调 `GET .../messages` 核对历史；确认未落地再重试，且必须复用**相同 `runId` 与消息 ID** 以便幂等去重。
