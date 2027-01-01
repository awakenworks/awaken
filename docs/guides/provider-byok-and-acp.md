# Developer Guide — BYOK Providers & Local ACP Login

## 1. Ambient API-Key Env Vars Are Forbidden at Startup
Awaken enforces fail-closed credential isolation: do not pass `DEEPSEEK_API_KEY`, `OPENAI_API_KEY`, `ANTHROPIC_API_KEY`, or `GEMINI_API_KEY` in the `awaken` process environment. Start local Awaken with ambient provider vars unset:
```bash
env -u DEEPSEEK_API_KEY -u OPENAI_API_KEY -u ANTHROPIC_API_KEY -u GEMINI_API_KEY \
  awaken all-in-one --config awaken.toml --no-browser
```

## 2. Connecting a BYOK Provider (Workspace-Scoped)
Register your provider key into the authenticated workspace via `POST /v1/config/provider-connections`:
```bash
curl -sS -X POST "http://127.0.0.1:8080/v1/config/provider-connections" \
  -H "Authorization: Bearer $AWAKEN_API_KEY" \
  -H "Content-Type: application/json" \
  -d '{
    "workspace_id": "<workspace_id>",
    "provider_id": "deepseek",
    "display_name": "DeepSeek",
    "dialect": "open_ai_chat",
    "base_url": "https://api.deepseek.com",
    "secret": "'"$DEEPSEEK_API_KEY"'",
    "idempotency_key": "connect-deepseek-1"
  }'
```
Then verify discovered models via `GET /v1/config/catalog` (`offerings[].model_id`) or `GET /v1/openai/models`.
Remember: `GET /v1/models` returns only models referenced by already-published Agents.

## 3. Enabling Local ACP Executors (`agy`, `codex`)
1. Log into the CLI locally on the host and verify readiness with `awaken doctor acp --probe`.
2. Add `acp_clis = ["agy", "codex"]` to `awaken.toml`.
3. Configure an Agent with `model: { id: "gemini-4-neon;executor=acp:agy;source=backend" }` (or `"executor=acp:agy"`), then call `POST /v1/config/agents/:id/publish`.
