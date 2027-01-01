// @formal surface requirement=product.admin_console.console_workflows
// @formal reason: Pure static OpenAPI 3.1 contract descriptors for the app-backend and browser-client planes; executes no runtime I/O, authz, or secret handling.
//! Dual-plane OpenAPI 3.1 contracts separating **Backend Application APIs**
//! (`app-backend`, `AWAKEN_API_KEY`, server-only) from **Browser Data-Plane APIs**
//! (`browser-client`, `Bearer aat_*`, CORS-enabled).
//!
//! Retired/deprecated legacy routes (`/v1/awaken/client-sessions*`,
//! `/v1/awaken/client-tokens*`, `/v1/application-access-tokens*`,
//! `/v1/awaken/sessions/{id}/sandbox/suspend`) remain mounted at runtime with
//! RFC 8594 `Deprecation: true` headers for existing callers, but are
//! intentionally omitted from both public contracts so new integrations and AI
//! coding agents only discover canonical routes.

use serde_json::{Value, json};

fn sref(name: &str) -> Value {
    json!({ "$ref": format!("#/components/schemas/{name}") })
}

fn path_param(name: &str, description: &str) -> Value {
    json!({
        "name": name,
        "in": "path",
        "required": true,
        "schema": { "type": "string" },
        "description": description
    })
}

fn query_int_param(name: &str, description: &str) -> Value {
    json!({
        "name": name,
        "in": "query",
        "required": false,
        "schema": { "type": "integer", "minimum": 1 },
        "description": description
    })
}

#[derive(Clone, Copy)]
struct PlaneMeta {
    surface: &'static str,
    audience: &'static str,
}

struct OpHead<'a> {
    id: &'a str,
    tag: &'a str,
    summary: &'a str,
}

fn plane_op(
    meta: PlaneMeta,
    head: OpHead<'_>,
    params: &[Value],
    request: Option<Value>,
    status: u16,
    response: Value,
) -> Value {
    let mut operation = json!({
        "operationId": head.id,
        "tags": [head.tag],
        "summary": head.summary,
        "x-awaken-surface": meta.surface,
        "x-awaken-audience": meta.audience,
        "responses": {
            status.to_string(): {
                "description": "Success",
                "content": { "application/json": { "schema": response } }
            },
            "default": {
                "description": "Error (RFC 9457 Problem Details)",
                "content": { "application/problem+json": { "schema": sref("ProblemDetails") } }
            }
        }
    });
    if !params.is_empty() {
        operation["parameters"] = Value::Array(params.to_vec());
    }
    if let Some(schema) = request {
        operation["requestBody"] = json!({
            "required": true,
            "content": { "application/json": { "schema": schema } }
        });
    }
    operation
}

fn problem_details_schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "type": { "type": "string", "format": "uri" },
            "code": { "type": "string" },
            "title": { "type": "string" },
            "status": { "type": "integer" },
            "detail": { "type": "string" },
            "current_version": { "type": ["integer", "null"] },
            "current_updated_at": { "type": "string", "format": "date-time" },
            "current_metadata": { "type": "object", "additionalProperties": { "type": "string" } }
        },
        "required": ["type", "title"]
    })
}

/// OpenAPI 3.1 contract for **server-only Backend Application APIs**
/// (`contracts/openapi.app-backend.generated.json`).
#[must_use]
pub fn app_backend_openapi_document() -> Value {
    json!({
        "openapi": "3.1.0",
        "info": {
            "title": "Awaken App Backend API (Tier 2 Extensions)",
            "version": crate::API_VERSION,
            "summary": "Server-only Awaken backend extensions paired with the official @anthropic-ai/sdk / anthropic Tier 1 Managed Agents surface. Never call these endpoints from a browser or with browser aat_* tokens.",
            "x-awaken-surface": "app-backend",
            "x-awaken-audience": "server-only"
        },
        "security": [{ "WorkspaceApiKey": [] }],
        "tags": [
            { "name": "agents", "description": "Declarative Agent Core+Overlay push and incremental runtime extensions" },
            { "name": "sessions", "description": "User-blind browser token minting, sandbox suspend, retention, and execution evidence" },
            { "name": "sandbox-policies", "description": "Fine-grained Sandbox execution, resource, network, and idle checkpoint policies" },
            { "name": "catalog", "description": "Read-only active BYOK and local ACP model discovery" }
        ],
        "paths": app_backend_paths(),
        "components": {
            "securitySchemes": {
                "WorkspaceApiKey": {
                    "type": "http",
                    "scheme": "bearer",
                    "description": "Server-only Workspace Service API Key (AWAKEN_API_KEY). Never embed in browser code."
                }
            },
            "schemas": app_backend_schemas()
        }
    })
}

fn app_backend_paths() -> Value {
    let op = |id: &str,
              tag: &str,
              summary: &str,
              params: &[Value],
              req: Option<Value>,
              status: u16,
              res: Value| {
        plane_op(
            PlaneMeta {
                surface: "app-backend",
                audience: "server-only",
            },
            OpHead { id, tag, summary },
            params,
            req,
            status,
            res,
        )
    };
    let agent_id = path_param("id", "Agent identifier or deterministic slug");
    let session_id = path_param("id", "Managed Session identifier");
    let env_id = path_param("id", "Environment identifier");
    let policy_id = path_param("id", "Sandbox execution policy identifier");

    json!({
            "/v1/config/catalog": {
                "get": op(
                    "get_active_model_catalog",
                    "catalog",
                    "Read active connected BYOK and local ACP model offerings",
                    &[],
                    None,
                    200,
                    sref("ActiveCatalogView")
                )
            },
            "/v1/awaken/agents/{id}/spec": {
                "get": op(
                    "get_agent_spec",
                    "agents",
                    "Read the unified lossless Agent spec (Core + Awaken Overlay) at latest or ?version=N",
                    &[agent_id.clone(), query_int_param("version", "Optional exact historical version")],
                    None,
                    200,
                    sref("AgentSpecView")
                ),
                "put": op(
                    "put_agent_spec",
                    "agents",
                    "Atomically push Core + Awaken Overlay (single immutable version, idempotent no-op, optional dry_run diff)",
                    std::slice::from_ref(&agent_id),
                    Some(sref("PutAgentSpecRequest")),
                    200,
                    sref("AgentSpecView")
                )
            },
            "/v1/awaken/agents/{id}/extensions": {
                "get": op(
                    "get_agent_extensions",
                    "agents",
                    "Read Awaken-native Agent runtime extensions at latest or ?version=N",
                    &[agent_id.clone(), query_int_param("version", "Optional exact historical version")],
                    None,
                    200,
                    sref("AgentExtensionsView")
                ),
                "patch": op(
                    "patch_agent_extensions",
                    "agents",
                    "Incrementally patch Awaken runtime extensions without modifying Anthropic Core fields",
                    &[agent_id],
                    Some(sref("PatchAgentExtensionsRequest")),
                    200,
                    sref("AgentExtensionsView")
                )
            },
            "/v1/awaken/agents/execution-evidence": {
                "get": op(
                    "get_agent_execution_evidence",
                    "agents",
                    "Read diagnostic execution coordinates for published Agent revisions",
                    &[
                        json!({ "name": "agent_id", "in": "query", "required": false, "schema": { "type": "string" } }),
                        query_int_param("version", "Optional exact published version")
                    ],
                    None,
                    200,
                    sref("AgentExecutionEvidenceList")
                )
            },
            "/v1/awaken/sessions/{id}/tokens": {
                "post": op(
                    "mint_session_browser_token",
                    "sessions",
                    "Mint or renew a short-lived (<= 900s) browser capability token (aat_*) bound to one Managed Session",
                    std::slice::from_ref(&session_id),
                    Some(sref("MintSessionTokenRequest")),
                    201,
                    sref("IssuedBrowserToken")
                )
            },
            "/v1/awaken/sessions/{id}/tokens/{token_id}": {
                "delete": op(
                    "revoke_session_browser_token",
                    "sessions",
                    "Immediately revoke a browser capability token bound to this Session",
                    &[session_id.clone(), path_param("token_id", "Browser capability token id")],
                    None,
                    204,
                    json!({})
                )
            },
            "/v1/awaken/sessions/{id}/suspend": {
                "post": op(
                    "suspend_session_sandbox",
                    "sessions",
                    "Explicitly hibernate idle Sandbox compute while keeping the Session resumable",
                    std::slice::from_ref(&session_id),
                    None,
                    200,
                    sref("SessionSuspendResult")
                )
            },
            "/v1/awaken/sessions/{id}/retention": {
                "get": op(
                    "get_session_retention",
                    "sessions",
                    "Read effective per-Session idle suspend, archive, and delete retention policy",
                    std::slice::from_ref(&session_id),
                    None,
                    200,
                    sref("SessionRetentionView")
                ),
                "patch": op(
                    "patch_session_retention",
                    "sessions",
                    "Override per-Session idle suspend, auto-archive, and auto-delete thresholds",
                    std::slice::from_ref(&session_id),
                    Some(sref("PatchSessionRetentionRequest")),
                    200,
                    sref("SessionRetentionView")
                )
            },
            "/v1/awaken/sessions/{id}/permission": {
                "get": op(
                    "get_session_permission",
                    "sessions",
                    "Read per-Session permission narrowing overrides and guardrail checks",
                    std::slice::from_ref(&session_id),
                    None,
                    200,
                    sref("SessionPermissionView")
                ),
                "patch": op(
                    "patch_session_permission",
                    "sessions",
                    "Set per-Session permission narrowing overrides (mode, on_error, allowlisted evaluator models, appended guidance, and deterministic/semantic guardrail checks)",
                    std::slice::from_ref(&session_id),
                    Some(sref("PatchSessionPermissionRequest")),
                    200,
                    sref("SessionPermissionView")
                )
            },
            "/v1/awaken/sessions/{id}/release": {
                "post": op(
                    "release_session_sandbox",
                    "sessions",
                    "Release active compute resources for a Session",
                    std::slice::from_ref(&session_id),
                    None,
                    200,
                    json!({ "type": "object", "additionalProperties": true })
                )
            },
            "/v1/awaken/sessions/{id}/execution-evidence": {
                "get": op(
                    "get_session_execution_evidence",
                    "sessions",
                    "Read diagnostic execution and sandbox state evidence for a Session",
                    &[session_id],
                    None,
                    200,
                    json!({ "type": "object", "additionalProperties": true })
                )
            },
            "/v1/awaken/sandbox-execution-policies": {
                "post": op(
                    "create_sandbox_execution_policy",
                    "sandbox-policies",
                    "Create a versioned SandboxExecutionPolicy (startup mode, CPU/memory/disk, network allowlist, idle checkpointing)",
                    &[],
                    Some(sref("SandboxExecutionPolicyInput")),
                    201,
                    sref("SandboxExecutionPolicyView")
                )
            },
            "/v1/awaken/sandbox-execution-policies/{id}/versions": {
                "post": op(
                    "create_sandbox_execution_policy_version",
                    "sandbox-policies",
                    "Publish a new immutable version of an existing SandboxExecutionPolicy",
                    std::slice::from_ref(&policy_id),
                    Some(sref("SandboxExecutionPolicyInput")),
                    201,
                    sref("SandboxExecutionPolicyView")
                )
            },
            "/v1/awaken/sandbox-execution-policies/{id}/versions/{version}": {
                "get": op(
                    "get_sandbox_execution_policy_version",
                    "sandbox-policies",
                    "Read one exact immutable SandboxExecutionPolicy version",
                    &[policy_id, path_param("version", "Policy version number")],
                    None,
                    200,
                    sref("SandboxExecutionPolicyView")
                )
            },
            "/v1/awaken/environments/default": {
                "get": op(
                    "get_default_environment",
                    "sandbox-policies",
                    "Read the Workspace default Environment binding",
                    &[],
                    None,
                    200,
                    json!({ "type": "object", "additionalProperties": true })
                ),
                "put": op(
                    "set_default_environment",
                    "sandbox-policies",
                    "Set the Workspace default Environment binding",
                    &[],
                    Some(json!({ "type": "object", "properties": { "environment_id": { "type": "string" } }, "required": ["environment_id"] })),
                    200,
                    json!({ "type": "object", "additionalProperties": true })
                )
            },
            "/v1/awaken/environments/{id}/sandbox-execution-policy": {
                "get": op(
                    "get_environment_sandbox_policy",
                    "sandbox-policies",
                    "Read the SandboxExecutionPolicy bound to an Environment",
                    std::slice::from_ref(&env_id),
                    None,
                    200,
                    json!({ "type": "object", "additionalProperties": true })
                ),
                "post": op(
                    "bind_environment_sandbox_policy",
                    "sandbox-policies",
                    "Bind a specific immutable SandboxExecutionPolicy version to an Environment",
                    &[env_id],
                    Some(sref("BindEnvironmentSandboxPolicyRequest")),
                    200,
                    json!({ "type": "object", "additionalProperties": true })
                )
            }
    })
}

fn app_backend_schemas() -> Value {
    json!({
                "ProblemDetails": problem_details_schema(),
                "ActiveCatalogView": {
                    "type": "object",
                    "properties": {
                        "offerings": { "type": "array", "items": { "type": "object", "additionalProperties": true } }
                    }
                },
                "PutAgentSpecRequest": {
                    "type": "object",
                    "required": ["core"],
                    "properties": {
                        "core": { "type": "object", "additionalProperties": true },
                        "extensions": { "type": ["object", "null"], "additionalProperties": true },
                        "expected_version": { "type": "integer", "minimum": 0 },
                        "publish": { "type": "boolean", "default": true },
                        "dry_run": { "type": "boolean", "default": false }
                    }
                },
                "AgentSpecView": {
                    "type": "object",
                    "required": ["agent_id", "object", "version", "published", "core", "extensions"],
                    "properties": {
                        "agent_id": { "type": "string" },
                        "object": { "const": "awaken.agent_spec" },
                        "version": { "type": "integer" },
                        "published": { "type": "boolean" },
                        "publication_id": { "type": "string" },
                        "fingerprint": { "type": "string" },
                        "updated_at": { "type": "string", "format": "date-time" },
                        "dry_run": { "type": "boolean" },
                        "valid": { "type": "boolean" },
                        "changed": { "type": "boolean" },
                        "changed_fields": { "type": "array", "items": { "type": "string" } },
                        "next_version": { "type": "integer" },
                        "core": { "type": "object", "additionalProperties": true },
                        "extensions": { "type": "object", "additionalProperties": true }
                    }
                },
                "PatchAgentExtensionsRequest": {
                    "type": "object",
                    "properties": {
                        "version": { "type": "integer", "minimum": 1 },
                        "publish": { "type": "boolean", "default": true },
                        "dry_run": { "type": "boolean", "default": false },
                        "plugins": { "type": "array", "items": { "type": "string" } },
                        "plugin_config": { "type": "object", "additionalProperties": true },
                        "model_candidates": { "type": "array", "items": { "type": "object", "additionalProperties": true } },
                        "max_steps": { "type": ["integer", "null"], "minimum": 1 },
                        "context_policy": { "type": "object", "additionalProperties": true },
                        "delegation_limits": { "type": "object", "additionalProperties": true },
                        "recovery_policies": { "type": "object", "additionalProperties": true },
                        "compaction": { "type": ["object", "null"], "additionalProperties": true },
                        "tool_exposure": { "type": "object", "additionalProperties": true },
                        "tool_discovery": { "type": "object", "additionalProperties": true },
                        "tool_patterns": { "type": "array", "items": { "type": "string" } },
                        "tool_overrides": { "type": "array", "items": { "type": "object", "additionalProperties": true } }
                    }
                },
                "AgentExtensionsView": {
                    "type": "object",
                    "required": ["agent_id", "object", "version", "published", "plugins", "plugin_config"],
                    "properties": {
                        "agent_id": { "type": "string" },
                        "object": { "const": "awaken.agent_extensions" },
                        "version": { "type": "integer" },
                        "published": { "type": "boolean" },
                        "publication_id": { "type": "string" },
                        "fingerprint": { "type": "string" },
                        "dry_run": { "type": "boolean" },
                        "changed": { "type": "boolean" },
                        "changed_fields": { "type": "array", "items": { "type": "string" } },
                        "next_version": { "type": "integer" },
                        "plugins": { "type": "array", "items": { "type": "string" } },
                        "plugin_config": { "type": "object", "additionalProperties": true },
                        "model_candidates": { "type": "array", "items": { "type": "object", "additionalProperties": true } },
                        "max_steps": { "type": ["integer", "null"] },
                        "context_policy": { "type": "object", "additionalProperties": true },
                        "delegation_limits": { "type": "object", "additionalProperties": true },
                        "recovery_policies": { "type": "object", "additionalProperties": true },
                        "compaction": { "type": ["object", "null"], "additionalProperties": true },
                        "tool_exposure": { "type": "object", "additionalProperties": true },
                        "tool_discovery": { "type": "object", "additionalProperties": true },
                        "tool_patterns": { "type": "array", "items": { "type": "string" } },
                        "tool_overrides": { "type": "array", "items": { "type": "object", "additionalProperties": true } }
                    }
                },
                "AgentExecutionEvidenceList": {
                    "type": "object",
                    "properties": {
                        "data": { "type": "array", "items": { "type": "object", "additionalProperties": true } }
                    }
                },
                "MintSessionTokenRequest": {
                    "type": "object",
                    "properties": {
                        "external_thread_id": { "type": "string" },
                        "protocols": { "type": "array", "items": { "type": "string", "enum": ["ai-sdk", "ag-ui"] } },
                        "operations": {
                            "type": "array",
                            "items": { "type": "string", "enum": ["thread.run", "thread.messages.read", "thread.attachments.upload"] }
                        },
                        "expires_in_seconds": { "type": "integer", "minimum": 1, "maximum": 900, "default": 300 },
                        "allowed_origin": { "type": "string", "format": "uri" }
                    }
                },
                "IssuedBrowserToken": {
                    "type": "object",
                    "required": ["id", "object", "token_type", "access_token", "expires_at", "session_id", "external_thread_id", "protocols", "operations", "endpoints"],
                    "properties": {
                        "id": { "type": "string" },
                        "object": { "const": "client_token" },
                        "token_type": { "const": "Bearer" },
                        "access_token": { "type": "string", "description": "Short-lived aat_* browser capability token" },
                        "expires_at": { "type": "string", "format": "date-time" },
                        "session_id": { "type": "string" },
                        "external_thread_id": { "type": "string" },
                        "protocols": { "type": "array", "items": { "type": "string" } },
                        "operations": { "type": "array", "items": { "type": "string" } },
                        "allowed_origin": { "type": "string" },
                        "endpoints": { "type": "object", "additionalProperties": { "type": "string" } }
                    }
                },
                "SessionSuspendResult": {
                    "type": "object",
                    "required": ["session_id", "sandbox_state"],
                    "properties": {
                        "session_id": { "type": "string" },
                        "sandbox_state": { "type": "string", "enum": ["unmaterialized", "hibernated", "suspending", "resident", "restoring"] },
                        "checkpoint_id": { "type": "string" }
                    }
                },
                "SessionRetentionView": {
                    "type": "object",
                    "required": ["object", "session_id"],
                    "properties": {
                        "object": { "const": "awaken.session_retention" },
                        "session_id": { "type": "string" },
                        "idle_suspend_after_secs": { "type": ["integer", "null"] },
                        "idle_archive_after_secs": { "type": ["integer", "null"] },
                        "archived_delete_after_secs": { "type": ["integer", "null"] },
                        "effective_idle_suspend_after_secs": { "type": ["integer", "null"] },
                        "inherited_environment_idle_mode": { "type": "string" },
                        "inherited_environment_idle_suspend_after_secs": { "type": ["integer", "null"] }
                    }
                },
                "PatchSessionRetentionRequest": {
                    "type": "object",
                    "properties": {
                        "idle_suspend_after_secs": { "type": ["integer", "null"], "minimum": 1 },
                        "idle_archive_after_secs": { "type": ["integer", "null"], "minimum": 1 },
                        "archived_delete_after_secs": { "type": ["integer", "null"], "minimum": 1 }
                    }
                },
                "PermissionArgMatcher": {
                    "type": "object",
                    "description": "Zero-latency deterministic argument condition evaluated in-process without calling an LLM.",
                    "properties": {
                        "key": { "type": "string", "description": "Optional dot-separated argument key path (omit to inspect full JSON arguments)" },
                        "contains": { "type": "string" },
                        "glob": { "type": "string" },
                        "prefix": { "type": "string" },
                        "case_insensitive": { "type": "boolean", "default": true }
                    }
                },
                "PermissionCheckRule": {
                    "type": "object",
                    "required": ["id", "effect"],
                    "properties": {
                        "id": { "type": "string", "minLength": 1, "maxLength": 64 },
                        "match_tools": { "type": "array", "items": { "type": "string" } },
                        "match_args": { "type": "array", "items": sref("PermissionArgMatcher") },
                        "prompt": { "type": "string", "maxLength": 1024 },
                        "effect": { "type": "string", "enum": ["deny", "ask"] },
                        "threshold": { "type": "number", "exclusiveMinimum": 0.0, "maximum": 1.0 },
                        "scope": { "type": "string", "enum": ["auto_only", "all_allowed"], "default": "auto_only" }
                    }
                },
                "EvaluatorBackendConfig": {
                    "type": "object",
                    "required": ["kind", "model_ref"],
                    "properties": {
                        "kind": { "type": "string", "enum": ["system_one", "llm"] },
                        "model_ref": { "type": "string" },
                        "timeout_ms": { "type": "integer", "minimum": 100, "maximum": 30000, "default": 2000 },
                        "thresholds": {
                            "type": "object",
                            "properties": {
                                "allow_min_prob": { "type": "number", "exclusiveMinimum": 0.0, "maximum": 1.0 },
                                "deny_min_prob": { "type": "number", "exclusiveMinimum": 0.0, "maximum": 1.0 },
                                "max_injection_prob": { "type": "number", "exclusiveMinimum": 0.0, "maximum": 1.0 }
                            }
                        }
                    }
                },
                "PatchSessionPermissionRequest": {
                    "type": "object",
                    "properties": {
                        "mode": { "type": "string", "enum": ["observing_only", "system_one", "llm", "hybrid", "disabled"] },
                        "on_error": { "type": "string", "enum": ["indeterminate", "deny"] },
                        "primary": sref("EvaluatorBackendConfig"),
                        "escalation": sref("EvaluatorBackendConfig"),
                        "guidance": { "type": "string", "maxLength": 4096 },
                        "checks": { "type": "array", "items": sref("PermissionCheckRule") }
                    }
                },
                "SessionPermissionView": {
                    "type": "object",
                    "required": ["object", "session_id", "revision", "checks"],
                    "properties": {
                        "object": { "const": "awaken.session_permission" },
                        "session_id": { "type": "string" },
                        "revision": { "type": "integer" },
                        "mode": { "type": "string", "enum": ["observing_only", "system_one", "llm", "hybrid", "disabled"] },
                        "on_error": { "type": "string", "enum": ["indeterminate", "deny"] },
                        "primary": sref("EvaluatorBackendConfig"),
                        "escalation": sref("EvaluatorBackendConfig"),
                        "guidance": { "type": "string" },
                        "checks": { "type": "array", "items": sref("PermissionCheckRule") }
                    }
                },
                "SandboxExecutionPolicyInput": {
                    "type": "object",
                    "properties": {
                        "id": { "type": "string" },
                        "config": { "type": "object", "additionalProperties": true },
                        "idle_retention": { "type": "object", "additionalProperties": true }
                    }
                },
                "SandboxExecutionPolicyView": {
                    "type": "object",
                    "properties": {
                        "id": { "type": "string" },
                        "version": { "type": "integer" },
                        "config": { "type": "object", "additionalProperties": true },
                        "idle_retention": { "type": "object", "additionalProperties": true }
                    }
                },
                "BindEnvironmentSandboxPolicyRequest": {
                    "type": "object",
                    "required": ["policy_id", "version"],
                    "properties": {
                        "policy_id": { "type": "string" },
                        "version": { "type": "integer", "minimum": 1 }
                    }
                }
    })
}

/// OpenAPI 3.1 contract for **browser-callable Data-Plane APIs**
/// (`contracts/openapi.browser-client.generated.json`).
#[must_use]
pub fn browser_client_openapi_document() -> Value {
    json!({
        "openapi": "3.1.0",
        "info": {
            "title": "Awaken Browser Data-Plane API",
            "version": crate::API_VERSION,
            "summary": "Browser-callable data-plane routes authenticated exclusively with short-lived single-Session capability tokens (Bearer aat_*). Never ship AWAKEN_API_KEY to browser code.",
            "x-awaken-surface": "browser-client",
            "x-awaken-audience": "browser-aat"
        },
        "security": [{ "BrowserCapabilityToken": [] }],
        "tags": [
            { "name": "ai-sdk", "description": "Vercel AI SDK UI Message Stream endpoints" },
            { "name": "ag-ui", "description": "AG-UI streaming agent protocol endpoints" },
            { "name": "client-attachments", "description": "Protocol-neutral browser file attachment upload and rollback" }
        ],
        "paths": browser_client_paths(),
        "components": {
            "securitySchemes": {
                "BrowserCapabilityToken": {
                    "type": "http",
                    "scheme": "bearer",
                    "description": "Short-lived (<= 900s) single-Session browser capability token (aat_*) minted by your BFF via POST /v1/awaken/sessions/{id}/tokens. Keep strictly in JS memory."
                }
            },
            "schemas": browser_client_schemas()
        }
    })
}

fn browser_client_paths() -> Value {
    let op = |id: &str,
              tag: &str,
              summary: &str,
              params: &[Value],
              req: Option<Value>,
              status: u16,
              res: Value| {
        plane_op(
            PlaneMeta {
                surface: "browser-client",
                audience: "browser-aat",
            },
            OpHead { id, tag, summary },
            params,
            req,
            status,
            res,
        )
    };
    let thread_id = path_param(
        "thread_id",
        "Application-owned external_thread_id bound in the aat_* grant",
    );

    json!({
            "/v1/ai-sdk/threads/{thread_id}/runs": {
                "post": op(
                    "ai_sdk_start_thread_run",
                    "ai-sdk",
                    "Submit user messages or tool approvals and stream UI Message SSE chunks",
                    std::slice::from_ref(&thread_id),
                    Some(sref("AiSdkRunRequest")),
                    200,
                    sref("SseStreamBody")
                ),
                "delete": op(
                    "ai_sdk_stop_thread_run",
                    "ai-sdk",
                    "Explicitly interrupt the active run on this thread before aborting the browser stream",
                    std::slice::from_ref(&thread_id),
                    None,
                    200,
                    json!({ "type": "object", "additionalProperties": true })
                )
            },
            "/v1/ai-sdk/threads/{thread_id}/messages": {
                "get": op(
                    "ai_sdk_list_thread_messages",
                    "ai-sdk",
                    "Hydrate durable UI message history for the bound thread",
                    std::slice::from_ref(&thread_id),
                    None,
                    200,
                    sref("ThreadMessagesView")
                )
            },
            "/v1/ai-sdk/threads/{thread_id}/stream": {
                "get": op(
                    "ai_sdk_resume_thread_stream",
                    "ai-sdk",
                    "Reconnect to an in-flight UI Message SSE stream for the bound thread",
                    std::slice::from_ref(&thread_id),
                    None,
                    200,
                    sref("SseStreamBody")
                )
            },
            "/v1/ai-sdk/chat": {
                "post": op(
                    "ai_sdk_chat",
                    "ai-sdk",
                    "Start a streaming AI SDK turn bound to the token's external_thread_id",
                    &[],
                    Some(sref("AiSdkRunRequest")),
                    200,
                    sref("SseStreamBody")
                )
            },
            "/v1/ag-ui": {
                "post": op(
                    "ag_ui_run",
                    "ag-ui",
                    "Execute an AG-UI run over SSE for the token-bound Session",
                    &[],
                    Some(sref("AgUiRunRequest")),
                    200,
                    sref("SseStreamBody")
                )
            },
            "/v1/ag-ui/agents/{agent_id}": {
                "post": op(
                    "ag_ui_agent_run",
                    "ag-ui",
                    "Execute an AG-UI run addressed by agent_id over SSE",
                    &[path_param("agent_id", "Published Agent identifier")],
                    Some(sref("AgUiRunRequest")),
                    200,
                    sref("SseStreamBody")
                )
            },
            "/v1/ag-ui/threads/{thread_id}/messages": {
                "get": op(
                    "ag_ui_list_thread_messages",
                    "ag-ui",
                    "Read durable AG-UI message history for the bound thread",
                    std::slice::from_ref(&thread_id),
                    None,
                    200,
                    sref("ThreadMessagesView")
                )
            },
            "/v1/ag-ui/threads/{thread_id}/runs": {
                "delete": op(
                    "ag_ui_stop_thread_run",
                    "ag-ui",
                    "Explicitly interrupt the active AG-UI run on this thread",
                    std::slice::from_ref(&thread_id),
                    None,
                    200,
                    json!({ "type": "object", "additionalProperties": true })
                )
            },
            "/v1/client/threads/{thread_id}/attachments": {
                "post": op(
                    "upload_thread_attachment",
                    "client-attachments",
                    "Upload a browser file attachment (multipart/form-data) and mount it onto the bound Session (requires thread.attachments.upload)",
                    std::slice::from_ref(&thread_id),
                    Some(sref("AttachmentUploadRequest")),
                    201,
                    sref("UploadedAttachmentView")
                )
            },
            "/v1/client/threads/{thread_id}/attachments/{resource_id}": {
                "delete": op(
                    "delete_thread_attachment",
                    "client-attachments",
                    "Detach an uploaded file attachment from the bound Session (requires thread.attachments.upload)",
                    &[thread_id, path_param("resource_id", "Session resource identifier")],
                    None,
                    204,
                    json!({})
                )
            }
    })
}

fn browser_client_schemas() -> Value {
    json!({
                "ProblemDetails": problem_details_schema(),
                "SseStreamBody": {
                    "type": "string",
                    "description": "text/event-stream SSE event stream"
                },
                "AiSdkRunRequest": {
                    "type": "object",
                    "properties": {
                        "id": { "type": "string" },
                        "messages": { "type": "array", "items": { "type": "object", "additionalProperties": true } }
                    }
                },
                "AgUiRunRequest": {
                    "type": "object",
                    "properties": {
                        "threadId": { "type": "string" },
                        "runId": { "type": "string" },
                        "messages": { "type": "array", "items": { "type": "object", "additionalProperties": true } }
                    }
                },
                "ThreadMessagesView": {
                    "type": "object",
                    "properties": {
                        "messages": { "type": "array", "items": { "type": "object", "additionalProperties": true } }
                    }
                },
                "AttachmentUploadRequest": {
                    "type": "object",
                    "properties": {
                        "file": { "type": "string", "format": "binary" }
                    },
                    "required": ["file"]
                },
                "UploadedAttachmentView": {
                    "type": "object",
                    "required": ["resource_id", "file_id", "filename"],
                    "properties": {
                        "resource_id": { "type": "string" },
                        "file_id": { "type": "string" },
                        "filename": { "type": "string" },
                        "mount_path": { "type": "string" },
                        "size_bytes": { "type": "integer" }
                    }
                }
    })
}
