// @formal surface exclude=contract_documentation
// @formal owner crates/platform/config/awaken-admin-config-api/tests/openapi_contract.rs
// @formal reason: Emits OpenAPI and JSON Schema documentation from already-defined wire types; real router
// @formal reason: conformance is checked against the generated registry and no request is admitted here.
//! OpenAPI 3.1 contract emission for the admin config plane (ADR-0043),
//! mirroring oversight-next's hand-assembled registry: schemas come from the
//! same schemars derives as `export_schemas` (one schema SSOT), and each route
//! in [`crate::admin_router`] is registered here by hand. The
//! `openapi_contract` test probes every documented operation against the real
//! router, so a route added without a registry entry fails the build.
//!
//! Scope is OUR surface only: the Managed Agents wire (sessions/vaults) is the
//! official `@anthropic-ai/sdk` and is deliberately not described here.

use schemars::schema_for;
use serde_json::{Map, Value, json};

/// Every schema component the contract exposes, keyed by component name. This
/// single list feeds both `export_schemas` (JSON Schema bundle → TS types) and
/// [`openapi_document`] (components.schemas), so the two artifacts cannot
/// drift from each other.
#[must_use]
pub fn contract_schemas() -> Map<String, Value> {
    let mut defs: Map<String, Value> = Map::new();
    macro_rules! add {
        ($name:literal, $ty:ty) => {
            defs.insert(
                $name.to_string(),
                serde_json::to_value(schema_for!($ty)).expect("schema serializes"),
            );
        };
    }

    // Model-catalog domain.
    add!("Provider", awaken_model_catalog::Provider);
    add!(
        "ProviderDriverDescriptor",
        awaken_model_catalog::ProviderDriverDescriptor
    );
    add!("ConfigCapabilitiesView", crate::ConfigCapabilitiesView);
    add!("CloudLoginStatusView", crate::CloudLoginStatusView);
    add!(
        "SaveProviderConnectionRequest",
        crate::SaveProviderConnectionRequest
    );
    add!("ProviderConnectionView", crate::ProviderConnectionView);
    add!(
        "ProviderConnectionSummary",
        crate::ProviderConnectionSummary
    );
    add!(
        "ExecutableModelOption",
        awaken_config_resolver::ExecutableModelOption
    );
    add!(
        "ExecutableModelReadiness",
        awaken_config_resolver::ExecutableModelReadiness
    );
    add!("ProtocolEndpoint", awaken_model_catalog::ProtocolEndpoint);
    add!("Offering", awaken_model_catalog::Offering);
    add!("CatalogSyncResult", awaken_model_catalog::CatalogSyncResult);
    add!(
        "PutModelAttributesRequest",
        crate::PutModelAttributesRequest
    );
    add!("ApiDialect", awaken_model_catalog::ApiDialect);
    add!("ProviderCatalog", awaken_model_catalog::ProviderCatalog);

    // Credential domain (secret-free projections only).
    add!("CredentialSource", crate::CredentialSourceView);
    add!(
        "CredentialBinding",
        awaken_credential_vault::CredentialBinding
    );
    add!("CredentialKind", awaken_credential_vault::CredentialKind);
    add!(
        "CredentialStatus",
        awaken_credential_vault::CredentialStatus
    );
    add!(
        "CredentialPoolId",
        awaken_credential_vault::CredentialPoolId
    );
    add!("CredentialPool", awaken_credential_vault::CredentialPool);
    add!(
        "CredentialPoolMember",
        awaken_credential_vault::CredentialPoolMember
    );

    // Authored aggregates (resolver-side domain types).
    add!("InferenceProfile", awaken_config_resolver::InferenceProfile);
    add!("AgentInputConfig", awaken_config_resolver::AgentInputConfig);
    add!("ModelSelection", awaken_agent_config::ModelSelection);

    // Route request bodies (secret-in is write-only by construction).
    add!("EnterCredentialRequest", crate::EnterCredentialRequest);
    add!("RenewCredentialRequest", crate::RenewCredentialRequest);
    add!(
        "CredentialRenewalObservation",
        crate::CredentialRenewalObservation
    );
    add!("ArchiveCredentialRequest", crate::ArchiveCredentialRequest);
    add!("RotateCredentialRequest", crate::RotateCredentialRequest);
    add!(
        "ValidateCredentialRequest",
        crate::ValidateCredentialRequest
    );
    add!("ResolveRequest", crate::ResolveRequest);
    add!("ModelTarget", awaken_config_resolver::ModelTarget);
    add!("ResolveProfileRequest", crate::ResolveProfileRequest);

    // Route responses (secret-free views).
    add!("ResolvedInferenceView", crate::ResolvedInferenceView);
    add!("ResolvedCandidatesView", crate::ResolvedCandidatesView);
    add!("CredentialValidation", crate::CredentialValidation);
    add!("PoolEligibleView", crate::PoolEligibleView);

    // Model attributes (published independently of offerings) and the credential
    // availability / cooldown surface.
    add!("ModelAttributes", awaken_model_catalog::ModelAttributes);
    add!(
        "AvailabilityState",
        awaken_credential_vault::AvailabilityState
    );
    add!("CooldownRequest", crate::CooldownRequest);

    // RFC 9457 problem details (`awaken-api-contract::ApiError`). Hand-written:
    // the foundation crate derives schemars 0.8 while this crate is on
    // schemars 1, so its derive is not reusable here; the wire shape is a
    // standard and stable.
    defs.insert("ApiError".to_string(), api_error_schema());

    defs
}

/// The RFC 9457 Problem Details schema served on every error response.
fn api_error_schema() -> Value {
    json!({
        "$schema": "https://json-schema.org/draft/2020-12/schema",
        "title": "ApiError",
        "description": "RFC 9457 Problem Details with stable application extension members (`code`, `request_id`, `details`, `errors`).",
        "type": "object",
        "properties": {
            "type": { "type": "string", "description": "URI reference identifying the problem type." },
            "title": { "type": "string", "description": "Stable human-readable summary for this problem type." },
            "status": { "type": "integer", "minimum": 100, "maximum": 599 },
            "detail": { "type": "string", "description": "Request-specific human-readable explanation." },
            "instance": { "type": "string" },
            "code": { "type": "string", "description": "Stable application error code; clients may branch on this." },
            "request_id": { "type": "string", "description": "Correlation id echoed from the `x-request-id` header." },
            "details": { "description": "Type-specific structured metadata." },
            "errors": {
                "type": "array",
                "description": "Field/query/header violations for validation-style problems.",
                "items": {
                    "type": "object",
                    "properties": {
                        "field": { "type": "string" },
                        "code": { "type": "string" },
                        "message": { "type": "string" }
                    },
                    "required": ["field", "code"]
                }
            }
        },
        "required": ["type", "title", "status", "code", "request_id"]
    })
}

/// Build the OpenAPI 3.1 document for the admin config plane.
#[must_use]
pub fn openapi_document() -> Value {
    json!({
        "openapi": "3.1.0",
        "info": {
            "title": "Awaken Admin Config API",
            "version": crate::API_VERSION,
            "summary": "Self-hosted Console/Admin management plane: catalog, credentials, MCP (ADR-0043). App Developers should consume openapi.app-backend.generated.json (server-only) and openapi.browser-client.generated.json (browser aat_*).",
            "x-awaken-surface": "console-admin"
        },
        "tags": [
            { "name": "catalog", "description": "Providers, protocol endpoints, offerings" },
            { "name": "credentials", "description": "Credential sources and pools (secret-in, secret-free-out)" },
            { "name": "inference", "description": "Inference profiles and dry-run resolution" },
            { "name": "mcp", "description": "MCP server definitions and agent bindings" }
        ],
        "paths": paths(),
        "components": { "schemas": Value::Object(contract_schemas()) }
    })
}

fn schema_ref(name: &str) -> Value {
    json!({ "$ref": format!("#/components/schemas/{name}") })
}

fn array_of(name: &str) -> Value {
    json!({ "type": "array", "items": schema_ref(name) })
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

/// One operation object. Every operation carries the RFC 9457 `default` error
/// response; `status` is the success status code.
fn op(
    id: &str,
    tag: &str,
    summary: &str,
    params: &[Value],
    request: Option<Value>,
    status: u16,
    response: Value,
) -> Value {
    let mut operation = json!({
        "operationId": id,
        "tags": [tag],
        "summary": summary,
        "responses": {
            status.to_string(): {
                "description": "Success",
                "content": { "application/json": { "schema": response } }
            },
            "default": {
                "description": "Error (RFC 9457 problem details)",
                "content": { "application/problem+json": { "schema": schema_ref("ApiError") } }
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

fn with_surface(mut operation: Value, surface: &str) -> Value {
    operation["x-awaken-surface"] = json!(surface);
    operation
}

/// The route registry — one entry per route mounted by [`crate::admin_router`].
#[allow(clippy::too_many_lines)]
fn paths() -> Value {
    let id = |desc: &str| vec![path_param("id", desc)];
    json!({
        "/v1/config/capabilities": {
            "get": op("get_config_capabilities", "catalog", "Report identity and local/BYOK/Cloud model feature posture without probing external services",
                &[], None, 200, schema_ref("ConfigCapabilitiesView"))
        },
        "/v1/config/cloud-login": {
            "get": op("get_cloud_login", "identity", "Read secret-free state for the canonical desktop Cloud login operation",
                &[], None, 200, schema_ref("CloudLoginStatusView")),
            "post": op("start_cloud_login", "identity", "Start or join the one canonical desktop Cloud login operation",
                &[], None, 200, schema_ref("CloudLoginStatusView")),
            "delete": op("logout_cloud_login", "identity", "Clear the canonical desktop Cloud credential cache entry",
                &[], None, 204, json!({}))
        },
        "/v1/config/provider-descriptors": {
            "get": op("get_provider_descriptors", "catalog", "List supported provider form descriptors without creating configuration",
                &[], None, 200, array_of("ProviderDriverDescriptor"))
        },
        "/v1/config/provider-connections": {
            "post": op("test_and_save_provider_connection", "catalog", "Test a write-only API key, discover models, then atomically activate the provider connection",
                &[], Some(schema_ref("SaveProviderConnectionRequest")), 201, schema_ref("ProviderConnectionView")),
            "get": op("list_provider_connections", "catalog", "Derive workspace model-source readiness from descriptors, catalog, and credential state",
                &[json!({
                    "name": "workspace_id", "in": "query", "required": false,
                    "schema": { "type": "string" },
                    "description": "Optional claim checked against the resolved Workspace"
                })], None, 200, array_of("ProviderConnectionSummary"))
        },
        "/v1/config/executable-models": {
            "get": op("list_executable_models", "catalog", "List model routes with authoritative catalog and credential readiness",
                &[json!({
                    "name": "workspace_id", "in": "query", "required": false,
                    "schema": { "type": "string" },
                    "description": "Optional claim checked against the resolved Workspace"
                })], None, 200, array_of("ExecutableModelOption"))
        },
        "/v1/config/catalog": {
            "get": with_surface(
                op("get_catalog", "catalog", "Snapshot the full authored catalog (what the resolver binds against)",
                    &[], None, 200, schema_ref("ProviderCatalog")),
                "app-developer",
            )
        },
        "/v1/config/brokered-models/refresh": {
            "post": op("refresh_brokered_models", "catalog", "Fetch the signed-in tenant's current Awaken Cloud model entitlement and atomically reconcile brokered offerings",
                &[], None, 200, schema_ref("CatalogSyncResult"))
        },
        "/v1/config/model-attributes/{model_id}": {
            "put": op("put_model_attributes", "catalog", "Author (upsert) a model's intrinsic attributes; published independently of offerings",
                &[path_param("model_id", "Model id")], Some(schema_ref("PutModelAttributesRequest")), 200, schema_ref("ModelAttributes"))
        },
        "/v1/config/credentials": {
            "post": op("post_credential", "credentials", "Enter a credential, optionally under a stable hosted operation identity (secret-in; material is sealed and never echoed)",
                &[], Some(schema_ref("EnterCredentialRequest")), 201, schema_ref("CredentialSource")),
            "get": op("list_credentials", "credentials", "List secret-free credential sources or look up one exact hosted operation identity",
                &[
                    json!({
                        "name": "workspace_id",
                        "in": "query",
                        "required": false,
                        "schema": { "type": "string" },
                        "description": "Optional claim checked against the resolved Workspace"
                    }),
                    json!({
                        "name": "provider_ref",
                        "in": "query",
                        "required": false,
                        "schema": { "type": "string" },
                        "description": "Opaque hosted provider reference; requires idempotency_key"
                    }),
                    json!({
                        "name": "idempotency_key",
                        "in": "query",
                        "required": false,
                        "schema": { "type": "string", "maxLength": 200 },
                        "description": "Stable hosted operation identity; requires provider_ref"
                    }),
                    json!({
                        "name": "hosted_only",
                        "in": "query",
                        "required": false,
                        "schema": { "type": "boolean", "default": false },
                        "description": "Return only hosted governance Credential Resource receipts"
                    })
                ], None, 200, array_of("CredentialSource"))
        },
        "/v1/config/credentials/{id}": {
            "get": op("get_credential", "credentials", "Fetch one credential source (secret-free)",
                &id("Credential source id"), None, 200, schema_ref("CredentialSource"))
        },
        "/v1/config/credentials/{id}/archive": {
            "post": op("archive_credential", "credentials", "Disable one exact credential revision and reclaim its material",
                &id("Credential source id"), Some(schema_ref("ArchiveCredentialRequest")), 200, schema_ref("CredentialSource"))
        },
        "/v1/config/credentials/{id}/rotate": {
            "post": op("rotate_credential", "credentials", "Rotate one exact active Vault credential revision with write-only material",
                &id("Credential source id"), Some(schema_ref("RotateCredentialRequest")), 200, schema_ref("CredentialSource"))
        },
        "/v1/config/credentials/{id}/renew": {
            "post": op("renew_credential", "credentials", "Renew one exact described grant under a stable hosted operation identity; returns only the replacement receipt",
                &id("Credential source id"), Some(schema_ref("RenewCredentialRequest")), 201, schema_ref("CredentialSource"))
        },
        "/v1/config/credentials/{id}/renewal": {
            "get": op("inspect_credential_renewal", "credentials", "Observe exact grant freshness without acquiring or returning private material",
                &[path_param("id", "Credential source id"),
                  json!({"name":"expected_version","in":"query","required":true,"schema":{"type":"integer","minimum":1}}),
                  json!({"name":"min_validity_ms","in":"query","required":true,"schema":{"type":"integer","minimum":0}})],
                None, 200, schema_ref("CredentialRenewalObservation"))
        },
        "/v1/config/credentials/{id}/validate": {
            "post": op("validate_credential", "credentials", "Live-probe a model credential or validate an exact hosted Credential Resource reference (secret-free result)",
                &id("Credential source id"), Some(schema_ref("ValidateCredentialRequest")), 200, schema_ref("CredentialValidation"))
        },
        "/v1/config/credentials/{id}/cooldown": {
            "post": op("cooldown_credential", "credentials", "Record a cooldown signal (quota/exhausted/clear) against a credential source",
                &id("Credential source id"), Some(schema_ref("CooldownRequest")), 200, schema_ref("AvailabilityState"))
        },
        "/v1/config/credentials/{id}/availability": {
            "get": op("get_availability", "credentials", "Current availability of a credential source (cooldown auto-resumes by time)",
                &id("Credential source id"), None, 200, schema_ref("AvailabilityState"))
        },
        "/v1/config/credential-pools/{id}": {
            "put": op("put_pool", "credentials", "Author (upsert) a credential pool; the path id is authoritative",
                &id("Credential pool id"), Some(schema_ref("CredentialPool")), 200, schema_ref("CredentialPool")),
            "get": op("get_pool", "credentials", "Fetch a credential pool",
                &id("Credential pool id"), None, 200, schema_ref("CredentialPool"))
        },
        "/v1/config/credential-pools/{id}/eligible": {
            "get": op("get_pool_eligible", "credentials", "Which pool members are selectable right now (selection order minus cooled members)",
                &id("Credential pool id"), None, 200, schema_ref("PoolEligibleView"))
        },
        "/v1/config/inference-profiles/{id}": {
            "put": op("put_profile", "inference", "Author (upsert) an inference profile",
                &id("Inference profile id"), Some(schema_ref("InferenceProfile")), 200, schema_ref("InferenceProfile")),
            "get": op("get_profile", "inference", "Fetch an inference profile",
                &id("Inference profile id"), None, 200, schema_ref("InferenceProfile"))
        },
        "/v1/config/inference-profiles/{id}/resolve": {
            "post": op("resolve_profile", "inference", "Dry-run resolve an authored profile (secret-free view)",
                &id("Inference profile id"), Some(schema_ref("ResolveProfileRequest")), 200, schema_ref("ResolvedInferenceView"))
        },
        "/v1/config/inference-profiles/{id}/resolve-candidates": {
            "post": op("resolve_profile_candidates", "inference", "Dry-run resolve a profile's whole model axis into its ordered failover candidate list",
                &id("Inference profile id"), Some(schema_ref("ResolveProfileRequest")), 200, schema_ref("ResolvedCandidatesView"))
        },
        "/v1/config/inference/resolve": {
            "post": op("resolve_inference", "inference", "Dry-run resolve a model + credential binding against the catalog (secret-free view)",
                &[], Some(schema_ref("ResolveRequest")), 200, schema_ref("ResolvedInferenceView"))
        },
        "/v1/config/agents/{agent_id}/resources": {
            "put": op("put_agent_inputs", "mcp", "Bind typed File/Memory/Repository Agent defaults; stored whole, path id authoritative",
                &[path_param("agent_id", "Agent id")], Some(schema_ref("AgentInputConfig")), 200, schema_ref("AgentInputConfig")),
            "get": op("get_agent_inputs", "mcp", "Fetch an Agent's typed default inputs",
                &[path_param("agent_id", "Agent id")], None, 200, schema_ref("AgentInputConfig"))
        }
    })
}
