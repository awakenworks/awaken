# Awaken Protocol Contract — MCP & A2A

> **Scope**: Discovering and invoking exported Awaken tools via Model Context Protocol (MCP) and delegating Agent-to-Agent tasks via A2A. Pair with [llms-app-starter.en.md](../llms-app-starter.en.md).

## 1. MCP (Streamable HTTP)
- Official SDK: `@modelcontextprotocol/sdk` (`Client` + `StreamableHTTPClientTransport`).
- Auth: Backend `Authorization: Bearer ${AWAKEN_API_KEY}` (no `anthropic-beta` header).
- Note: `listTools()` is read-only discovery and does not execute tools or mutate workspace state.

## 2. A2A (Agent-to-Agent)
- Official SDK: `@a2a-js/sdk/client`.
- Endpoints: Agent Card discovery (`GET /v1/a2a/agent-card`), `POST /v1/message:send`, `POST /v1/a2a/message:send`, `POST /v1/a2a/agents/:agent_id/message:send`, `POST /v1/message:stream`, `/v1/a2a/*` (backend-only, `HOSTED_RUN_POLICY`, no `anthropic-beta` header).
- Minimal `POST /v1/message:send` request / response envelope:
  ```json
  // Request
  { "message": { "role": "user", "messageId": "msg_1", "contextId": "ctx_1", "parts": [{ "text": "Review release diff." }] } }
  // Response
  { "task": { "id": "task_1", "contextId": "ctx_1", "status": { "state": "completed" } } }
  ```
- Lifecycle: An `input-required` Task waits for an explicit follow-up message carrying the returned `taskId` / `contextId`; cancellation follows the returned Task contract.
