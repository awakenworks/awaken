# Developer Guide — Authentication, BFF & Forward Auth

See also [application-authentication.md](../application-authentication.md) and [protocols/api-surface.md](../protocols/api-surface.md) for the complete token matrix and HTTP surface governance.

## 1. Identity Modes
- `identity_mode = "no-login"` (local development only — **never expose publicly**): pass a placeholder bearer (`Bearer local-no-login`) from your backend.
- `identity_mode = "self-managed"` (protected / production): create a least-privilege Workspace service API key (`workspace_admin` / `developer` / `readonly`) in Awaken Console → Access (`/w/default/access`) and place it in backend `AWAKEN_API_KEY`. Never expose it to browsers.

## 2. Token Type × API Matrix & Mandatory Security Rules

| Token / Credential | Allowed API Scope | Fail-Closed Rejection | Security Rules |
|---|---|---|---|
| **Workspace Service API Key** (`AWAKEN_API_KEY`) | Backend Tier 1 (`/v1/agents*`, `/v1/sessions*`, `/v1/files*`, `/v1/messages`, etc.), Tier 2 (`/v1/awaken/*`), `GET /v1/config/catalog`, role-permitted `/v1/config/*` | `403` without required role (e.g. `TokenAdmin` for `/v1/config/iam/*`); never sent from browsers | Server-only env/KMS; plaintext shown once; revoke immediately on leak (`401`); separate from upstream LLM provider keys |
| **Browser Capability Token** (`Bearer aat_*`, `<= 900s`) | Bound Session browser data-plane only: `POST /v1/ai-sdk/chat`, `GET /v1/ai-sdk/chat/:tid/stream`, `/v1/ai-sdk/threads/:tid/{runs,messages,children}`, flat `sthr_*` read/stream/stop, `POST /v1/ag-ui`, `/v1/ag-ui/threads/:tid/{messages,children}` | **`401`** on ALL `/v1/awaken/*`, `/v1/config/*`, `/v1/sessions*`, `/v1/agents*`; **`403`** on writes with read-only ops, free-form `POST` on `sthr_*`, cross-Session access, or `Origin != allowed_origin` | Mint endpoint MUST set `Cache-Control: no-store`; store strictly in JS memory (never `localStorage`/`sessionStorage`/URL); enforce `allowed_origin` + `ai_sdk_browser_origins` in production; revoke on logout (`DELETE /v1/awaken/sessions/:id/tokens/:token_id`) |
| **Console Session Cookie / OIDC** | Console UI & `/v1/config/*` management | Not for server-to-server automation | `HttpOnly` + `SameSite`; require TLS + `self-managed` on public networks |
| **MCP / A2A Token** (`mcp_bearer_token` / workspace-scoped) | Inbound `/v1/mcp`, `/v1/a2a*` | Cannot escalate to `/v1/config/*` or arbitrary Sessions | Least-privilege tool export; keep outbound and `sandbox_stdio` MCP secrets write-only in Vaults |
| **Ops / Infrastructure Endpoints** | `/readyz`, `/metrics`, `/admin/drain`, `/v1/durable/threads/:t/*` | Never expose `/admin/drain` or `/v1/durable/*` publicly | Restrict via K8s NetworkPolicy / Gateway mTLS |

## 3. Authorization Architecture: Application Owns Business Permissions
Awaken is **100% blind** to application-defined `user`, `owner`, `tenant`, and business ACLs. Choose one of two clean boundary patterns:

### Pattern A · Gateway / Reverse Proxy Forward Auth (Recommended when you already run an API Gateway)
Place Nginx `auth_request`, Traefik `ForwardAuth`, Envoy `ext_authz`, or your BFF in front of Awaken:
1. Browser sends its normal app Cookie / JWT to your gateway.
2. Gateway calls your app's authz endpoint to verify identity + session permission (`read` / `write` / `confirm` / `admin`).
3. Only on `200 OK` does the gateway forward to Awaken; on `401`/`403` or timeout, fail closed.

### Pattern B · App Backend ACL + Origin-Locked Short-Lived Capability Tokens (`aat_*`)
Ideal for public hosted deployments where browsers stream directly to Awaken's data-plane (`POST /v1/ai-sdk/chat` or `POST /v1/ag-ui`):
1. App backend enforces login + user/tenant ownership (`conversation_id <-> awaken_session_id` in your app DB) on all `/api/*` control routes, and manages sessions via official `@anthropic-ai/sdk` (`/v1/sessions`, zero `user_id`/`tenant_id` sent to Awaken).
2. App backend maps the caller's permission to minimal Awaken `operations` when minting a `300s` (max `900s`) `aat_*` via `POST /v1/awaken/sessions/:id/tokens` with `allowed_origin`:
   - Read-only viewer / shared link → `operations: ["thread.messages.read"]` (Awaken rejects `POST /v1/ai-sdk/chat` and `POST .../runs` with `403`).
   - Interactive member → `operations: ["thread.run", "thread.messages.read"]`.
   - Per-Session lifecycle bounds → configure idle suspend/archive/delete via `PATCH /v1/awaken/sessions/:id/retention`.
3. Browser keeps `aat_*` strictly in JS memory and talks directly to Awaken's public data-plane (`endpoints.ai_sdk_chat` with `ai_sdk_browser_origins` CORS), or via a narrow same-origin dev forwarder listening on `res.on('close')`.
4. Awaken rejects `aat_*` on all `/v1/awaken/*`, `/v1/config/*`, and `/v1/sessions*` backend routes with `401`.
5. Revoke immediately on logout/demotion via `DELETE /v1/awaken/sessions/:id/tokens/:token_id`.

> Note: Legacy `/v1/awaken/client-sessions*` and `/v1/awaken/client-tokens*` are deprecated (RFC 8594 `Deprecation: true` + `Link: rel="successor-version"`) in favor of standard `/v1/sessions` + `/v1/awaken/sessions/:id/tokens`.
