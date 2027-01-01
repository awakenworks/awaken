# Awaken Protocol Contract — Stateless LLM Gateway (Anthropic & OpenAI Compatible)

> **Scope**: Calling provider LLM models directly through Awaken's backend-only stateless LLM Gateway without creating a Managed Session, with full wire compatibility for official Anthropic (`@anthropic-ai/sdk`, Python `anthropic`) and OpenAI (`openai` Node & Python) SDKs. Pair with [llms-app-starter.en.md](../llms-app-starter.en.md).

## 1. Exposed Endpoints

### Anthropic (Claude Platform)
- `POST /v1/messages` — Create a Message (non-streaming JSON and Anthropic SSE streaming, tool use + `tool_result`, `system` string or block array, multimodal base64/URL images).
- `POST /v1/messages/count_tokens` — Token counting (same-dialect passthrough to `anthropic_messages` upstreams; fails closed with `400 invalid_request_error` on non-Anthropic upstreams so no heuristic count is fabricated).

### OpenAI Platform
Configure official OpenAI SDKs with either `baseURL = "<host>/openai/v1"` or `baseURL = "<host>/v1/openai"`:
- `POST /openai/v1/chat/completions`, `POST /v1/openai/chat/completions`, `POST /v1/chat/completions` — Chat Completions (non-streaming JSON and OpenAI SSE streaming terminated with `data: [DONE]`, `stream_options: { include_usage: true }`, `system`/`developer` roles, function `tool_calls` + multi-turn `role: "tool"` results, multimodal `image_url`).
- `POST /openai/v1/responses`, `POST /v1/openai/responses`, `POST /v1/responses` — Responses API (non-streaming JSON and full OpenAI Responses SSE event lifecycle with monotonic `sequence_number`, `instructions`, string or item-array `input`, `function_call` + `function_call_output` multi-turn tool calling).
- `GET /openai/v1/models`, `GET /v1/openai/models` — OpenAI-shaped list of Workspace-authorized stateless LLM models.
- `GET /openai/v1/models/{*id}`, `GET /v1/openai/models/{*id}` — Retrieve a single Workspace-authorized model (supports slash-containing and percent-encoded model IDs such as `qwen/qwen3-235b` / `qwen%2Fqwen3-235b`).

### Related Discovery Routes (Non-Gateway)
- `GET /v1/models` — Owned by `awaken-protocol-managed`; lists models referenced by published Agents.
- `GET /v1/config/catalog` — Connected provider catalog (`offerings[].model_id`).

## 2. Execution Paths & Cross-Dialect Matrix

1. **Same-dialect passthrough (zero-loss fast path)**:
   - Used whenever inbound dialect matches the resolved offering's `api_dialect` (`anthropic_messages` → `/v1/messages` & `/v1/messages/count_tokens`, `open_ai_chat` → `/chat/completions`, `open_ai_responses` → `/responses`).
   - Strips all caller authentication/hop-by-hop headers (`authorization`, `x-api-key`, `x-awaken-api-key`, `cookie`, forwarding headers), injects Vault-materialized upstream credentials, enforces SSRF admission and a 32 MiB non-streaming response cap, streams SSE zero-buffer, forwards SDK retry/rate-limit headers (`retry-after`, `retry-after-ms`, `x-should-retry`, `anthropic-ratelimit-*`, `x-ratelimit-*`), and records token usage (including Anthropic split `message_start`+`message_delta` and OpenAI Responses `response.completed` SSE usage).
2. **Cross-dialect translation (bidirectional)**:
   - Translates standard chat, `system`/`developer`/`instructions`, multimodal images, function tool definitions, multi-turn `tool_use`/`tool_result` (`tool_calls`/`role: "tool"`, `function_call`/`function_call_output` with automatic parallel tool-result merging), and live SSE streaming between:
     - Anthropic Messages client → OpenAI Chat / OpenAI Responses / Gemini upstreams.
     - OpenAI Chat or OpenAI Responses client → Anthropic Messages / Gemini / other OpenAI upstreams.
   - Fails closed with `400` on unsupported dialect-specific features instead of silently degrading:
     - Anthropic cross-dialect rejects `container`, `mcp_servers`, `context_management`, `service_tier`, `output_config`, `response_format`, non-`auto` `tool_choice`, and built-in server tools (`type != "custom"`).
     - OpenAI Chat cross-dialect rejects `n > 1`, `audio`, `prediction`, `web_search_options`, `logprobs`, `top_logprobs`, non-`text` `response_format`, non-`auto` `tool_choice`, and non-`function` tools.
     - OpenAI Responses cross-dialect rejects `previous_response_id`, `background`, `store`, non-`text` `text.format`, non-`auto` `tool_choice`, and built-in tools (`type != "function"`).

## 3. Authentication, Headers & Error Envelopes

- **Caller authentication**: Present an Awaken Workspace API key (`sk-awaken-...`) or scoped ephemeral delegated inference token (`aw_inf_...`) via `Authorization: Bearer <token>` or `x-api-key: <token>`. A malformed `Authorization` header never falls back to `x-api-key`.
- **Forwarded dialect headers (passthrough)**: `accept`, `anthropic-version` (defaults to `2023-06-01` for Anthropic upstreams), `anthropic-beta`, `openai-beta`, `idempotency-key`, `x-stainless-lang`, `x-stainless-package-version`.
- **Error envelopes**:
  - Anthropic routes return `{ "type": "error", "error": { "type": "...", "message": "..." } }` with `request-id` (parsed cleanly into `Anthropic.APIError` subclasses).
  - OpenAI routes return `{ "error": { "message": "...", "type": "...", "param": null, "code": "..." } }` with `x-request-id` (parsed cleanly into `OpenAI.APIError` subclasses).
  - Streaming mid-flight errors emit protocol-native SSE error events (`event: error` on Anthropic, `data: {"error": ...}` before `[DONE]` on OpenAI Chat, `event: error` + `event: response.failed` on OpenAI Responses).

## 4. Official SDK Configuration Snippets

### Anthropic TypeScript (`@anthropic-ai/sdk`)
```ts
import Anthropic from '@anthropic-ai/sdk';

const client = new Anthropic({
  baseURL: 'http://127.0.0.1:8080',
  apiKey: process.env.AWAKEN_API_KEY,
});

const message = await client.messages.create({
  model: 'claude-sonnet-4-5', // or any Workspace-authorized model, e.g. 'gpt-4.1'
  max_tokens: 1024,
  messages: [{ role: 'user', content: 'Hello from Awaken!' }],
});
```

### Anthropic Python (`anthropic`)
```python
import os
import anthropic

client = anthropic.Anthropic(
    base_url="http://127.0.0.1:8080",
    api_key=os.environ["AWAKEN_API_KEY"],
)

with client.messages.stream(
    model="claude-sonnet-4-5",
    max_tokens=1024,
    messages=[{"role": "user", "content": "Hello from Python!"}],
) as stream:
    for text in stream.text_stream:
        print(text, end="", flush=True)
```

### OpenAI TypeScript (`openai`)
```ts
import OpenAI from 'openai';

const client = new OpenAI({
  baseURL: 'http://127.0.0.1:8080/openai/v1', // or 'http://127.0.0.1:8080/v1/openai'
  apiKey: process.env.AWAKEN_API_KEY,
});

const completion = await client.chat.completions.create({
  model: 'gpt-4.1', // or cross-dialect e.g. 'claude-sonnet-4-5'
  messages: [{ role: 'user', content: 'Hello from OpenAI SDK!' }],
});

const response = await client.responses.create({
  model: 'gpt-5',
  instructions: 'Be concise.',
  input: 'Summarize stateless gateway routing.',
});
```

### OpenAI Python (`openai`)
```python
import os
import openai

client = openai.OpenAI(
    base_url="http://127.0.0.1:8080/openai/v1",  # or ".../v1/openai"
    api_key=os.environ["AWAKEN_API_KEY"],
)

models = [m.id for m in client.models.list().data]
response = client.responses.create(
    model="gpt-5",
    instructions="Be concise.",
    input="Hello from Python OpenAI SDK!",
)
print(response.output_text)
```

## 5. BYOK Model Visibility
- Awaken never reads ambient provider API-key env vars (`DEEPSEEK_API_KEY`, `OPENAI_API_KEY`, `ANTHROPIC_API_KEY`, `GEMINI_API_KEY`) — ambient keys are rejected fail-closed at startup.
- Models become visible on `GET /openai/v1/models` and callable on the gateway only after authenticating to the Workspace and binding a provider credential via `POST /v1/config/provider-connections`:
  ```json
  {
    "workspace_id": "<workspace_id>",
    "provider_id": "deepseek",
    "display_name": "DeepSeek",
    "dialect": "open_ai_chat",
    "base_url": "https://api.deepseek.com",
    "secret": "<provider_api_key>",
    "idempotency_key": "connect-deepseek-1"
  }
  ```

## 6. Explicit Non-Goals
- **Non-LLM Agent Executors (`acp:*`, `a2a:*`)**: Selectors targeting local ACP CLI harnesses (e.g. `acp:agy`, `executor=acp:codex`) or remote A2A agents (`a2a:...`) are rejected fail-closed with `400` and zero upstream calls on the stateless gateway. Use Managed Sessions (`/v1/sessions`) for stateful ACP/A2A agent execution.
- **Stateful OpenAI Assistants / Threads / `previous_response_id` / `store: true`**: The LLM Gateway is strictly stateless and stores no conversation history. Cross-dialect requests setting `previous_response_id`, `background`, or `store: true` fail closed with `400`.
- **Cross-dialect `count_tokens` estimation**: `POST /v1/messages/count_tokens` never guesses or fabricates token counts for non-Anthropic upstreams; it fails closed with `400`.
- **Browser-direct secretless calls**: The stateless LLM Gateway is backend-only (Workspace API keys or scoped `aw_inf_` delegated tokens). Browser frontends should use Managed Sessions / AI SDK / AG-UI client tokens.
