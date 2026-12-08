// @formal surface requirement=runtime.capabilities.capability_floor
// @formal reason: This protocol adapter publishes and binds exact Sandbox policy revisions under the
// @formal reason: existing capability-floor product requirement; this classification is not a new
// @formal reason: authorization path or a formal-proof claim.
//! Awaken sandbox execution-policy authoring protocol.

use std::collections::BTreeMap;
use std::sync::Arc;

use awaken_environment_application::{EnvironmentApplication, EnvironmentApplicationError};
use awaken_provisioning_contract::{
    SandboxExecutionPolicy, SandboxExecutionPolicyError, SandboxExecutionPolicyId,
    SandboxExecutionPolicyRef, SandboxExecutionPolicyStore, SandboxExecutionPolicyVersion,
};
use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::routing::{get, post};
use axum::{Json, Router};
use serde::{Deserialize, Serialize};

struct EnvironmentExtensionsState {
    application: Arc<EnvironmentApplication>,
    sandbox_policies: Option<Arc<dyn SandboxExecutionPolicyStore>>,
}

pub fn environment_extensions_router(
    application: Arc<EnvironmentApplication>,
    sandbox_policies: Option<Arc<dyn SandboxExecutionPolicyStore>>,
) -> Router {
    Router::new()
        .route("/v1/awaken/environments", post(create_environment))
        .route(
            "/v1/awaken/sandbox-execution-policies",
            post(create_sandbox_policy),
        )
        .route(
            "/v1/awaken/sandbox-execution-policies/{id}/versions",
            post(publish_sandbox_policy),
        )
        .route(
            "/v1/awaken/sandbox-execution-policies/{id}/versions/{version}",
            get(get_exact_sandbox_policy),
        )
        .route(
            "/v1/awaken/environments/{id}/sandbox-execution-policy",
            get(get_environment_sandbox_policy).post(bind_environment_sandbox_policy),
        )
        .with_state(Arc::new(EnvironmentExtensionsState {
            application,
            sandbox_policies,
        }))
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct SandboxPolicyCreate {
    pub id: String,
    pub config: awaken_provisioning_contract::SandboxOverride,
    #[serde(default)]
    pub provisioning: awaken_provisioning_contract::SandboxProvisioning,
    #[serde(default)]
    pub idle_retention: awaken_provisioning_contract::SandboxIdleRetentionPolicy,
    #[serde(default)]
    pub disabled: bool,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SandboxPolicyPublish {
    expected_current: u64,
    config: awaken_provisioning_contract::SandboxOverride,
    #[serde(default)]
    provisioning: awaken_provisioning_contract::SandboxProvisioning,
    #[serde(default)]
    idle_retention: awaken_provisioning_contract::SandboxIdleRetentionPolicy,
    #[serde(default)]
    disabled: bool,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct SandboxPolicyBindingInput {
    pub policy_id: String,
    pub version: u64,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct EnvironmentCreateInput {
    pub command_id: String,
    pub name: String,
    #[serde(default)]
    pub description: Option<String>,
    #[serde(default)]
    pub metadata: BTreeMap<String, String>,
    #[serde(default)]
    pub scope: Option<String>,
    pub config: awaken_environment_contract::EnvironmentConfig,
    #[serde(default)]
    pub sandbox_policy: Option<SandboxPolicyBindingInput>,
}

#[derive(Debug, Deserialize, PartialEq, Serialize)]
struct SandboxPolicyBindingOutput {
    environment_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    policy_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    version: Option<u64>,
    provisioning: awaken_provisioning_contract::SandboxProvisioning,
}

fn policy_store(
    state: &EnvironmentExtensionsState,
) -> Result<Arc<dyn SandboxExecutionPolicyStore>, StatusCode> {
    state
        .sandbox_policies
        .clone()
        .ok_or(StatusCode::SERVICE_UNAVAILABLE)
}

async fn project_policy_binding(
    state: &EnvironmentExtensionsState,
    environment_id: String,
    reference: SandboxExecutionPolicyRef,
) -> Result<SandboxPolicyBindingOutput, StatusCode> {
    let policy = policy_store(state)?
        .get_exact(&reference)
        .await
        .map_err(map_policy_error)?;
    Ok(SandboxPolicyBindingOutput {
        environment_id,
        policy_id: Some(reference.id.0),
        version: Some(reference.version.get()),
        provisioning: policy.provisioning,
    })
}

async fn create_sandbox_policy(
    State(state): State<Arc<EnvironmentExtensionsState>>,
    Json(input): Json<SandboxPolicyCreate>,
) -> Result<(StatusCode, Json<SandboxExecutionPolicy>), StatusCode> {
    let policy = SandboxExecutionPolicy {
        id: SandboxExecutionPolicyId(input.id),
        version: SandboxExecutionPolicyVersion::INITIAL,
        config: input.config,
        provisioning: input.provisioning,
        idle_retention: input.idle_retention,
        disabled: input.disabled,
    };
    policy_store(&state)?
        .create(policy.clone())
        .await
        .map_err(map_policy_error)?;
    Ok((StatusCode::CREATED, Json(policy)))
}

async fn publish_sandbox_policy(
    State(state): State<Arc<EnvironmentExtensionsState>>,
    Path(id): Path<String>,
    Json(input): Json<SandboxPolicyPublish>,
) -> Result<Json<SandboxExecutionPolicy>, StatusCode> {
    let current = SandboxExecutionPolicyVersion::new(input.expected_current);
    // The value type owns succession; this adapter preserves the existing
    // exhausted-version conflict before checking store availability.
    let next = current.checked_next().map_err(|_| StatusCode::CONFLICT)?;
    let policy = SandboxExecutionPolicy {
        id: SandboxExecutionPolicyId(id),
        version: next,
        config: input.config,
        provisioning: input.provisioning,
        idle_retention: input.idle_retention,
        disabled: input.disabled,
    };
    policy_store(&state)?
        .publish(current, policy.clone())
        .await
        .map_err(map_policy_error)?;
    Ok(Json(policy))
}

async fn get_exact_sandbox_policy(
    State(state): State<Arc<EnvironmentExtensionsState>>,
    Path((id, version)): Path<(String, u64)>,
) -> Result<Json<SandboxExecutionPolicy>, StatusCode> {
    let policy = policy_store(&state)?
        .get_exact(&SandboxExecutionPolicyRef {
            id: SandboxExecutionPolicyId(id),
            version: SandboxExecutionPolicyVersion::new(version),
        })
        .await
        .map_err(map_policy_error)?;
    Ok(Json(policy))
}

// Keep this adapter's original status/empty-body contract. Only committed
// command facts share an HTTP presentation owner with the Managed adapter.
fn map_command_error(error: EnvironmentApplicationError) -> axum::response::Response {
    use axum::response::IntoResponse as _;
    let headers = awaken_environment_command_headers::committed_environment_headers(
        error.committed_environment_id(),
        error
            .committed_environment()
            .map(|environment| environment.revision.0),
    );
    let mut response = map_application_error(error).into_response();
    response.headers_mut().extend(headers);
    response
}

async fn create_environment(
    State(state): State<Arc<EnvironmentExtensionsState>>,
    Json(input): Json<EnvironmentCreateInput>,
) -> Result<(StatusCode, Json<awaken_environment_contract::EnvItem>), axum::response::Response> {
    let sandbox_policy = input.sandbox_policy.map(|reference| {
        awaken_environment_contract::EnvironmentSandboxPolicyRef {
            policy_id: reference.policy_id,
            version: reference.version,
        }
    });
    let item = state
        .application
        .create(awaken_environment_contract::CreateEnvironmentCommand {
            command_id: input.command_id,
            name: input.name,
            description: input.description,
            metadata: input.metadata,
            scope: input.scope,
            config: input.config,
            sandbox_policy,
        })
        .await
        .map_err(map_command_error)?;
    Ok((StatusCode::CREATED, Json(item)))
}

async fn bind_environment_sandbox_policy(
    State(state): State<Arc<EnvironmentExtensionsState>>,
    Path(environment_id): Path<String>,
    Json(input): Json<SandboxPolicyBindingInput>,
) -> Result<Json<SandboxPolicyBindingOutput>, StatusCode> {
    let reference = SandboxExecutionPolicyRef {
        id: SandboxExecutionPolicyId(input.policy_id),
        version: SandboxExecutionPolicyVersion::new(input.version),
    };
    state
        .application
        .bind_sandbox_policy(&environment_id, reference.clone())
        .await
        .map_err(map_application_error)?;
    Ok(Json(
        project_policy_binding(&state, environment_id, reference).await?,
    ))
}

async fn get_environment_sandbox_policy(
    State(state): State<Arc<EnvironmentExtensionsState>>,
    Path(environment_id): Path<String>,
) -> Result<Json<SandboxPolicyBindingOutput>, StatusCode> {
    let environment = state
        .application
        .get(&environment_id)
        .await
        .map_err(map_application_error)?
        .ok_or(StatusCode::NOT_FOUND)?;
    let Some(reference) = environment
        .sandbox_policy
        .map(|reference| SandboxExecutionPolicyRef {
            id: SandboxExecutionPolicyId(reference.policy_id),
            version: SandboxExecutionPolicyVersion::new(reference.version),
        })
    else {
        return Ok(Json(SandboxPolicyBindingOutput {
            environment_id,
            policy_id: None,
            version: None,
            provisioning: Default::default(),
        }));
    };
    Ok(Json(
        project_policy_binding(&state, environment_id, reference).await?,
    ))
}

fn map_application_error(error: EnvironmentApplicationError) -> StatusCode {
    match error {
        EnvironmentApplicationError::NotFound => StatusCode::NOT_FOUND,
        EnvironmentApplicationError::BuiltinImmutable | EnvironmentApplicationError::Archived => {
            StatusCode::CONFLICT
        }
        EnvironmentApplicationError::Policy(error) => map_policy_error(error),
        EnvironmentApplicationError::Create(
            awaken_environment_contract::CreateEnvironmentError::IdempotencyConflict
            | awaken_environment_contract::CreateEnvironmentError::OriginalResultUnavailable {
                ..
            },
        ) => StatusCode::CONFLICT,
        EnvironmentApplicationError::Create(
            awaken_environment_contract::CreateEnvironmentError::InvalidConfig(_),
        )
        | EnvironmentApplicationError::Store(
            awaken_environment_contract::EnvironmentStoreError::InvalidConfig(_),
        ) => StatusCode::UNPROCESSABLE_ENTITY,
        EnvironmentApplicationError::Store(
            awaken_environment_contract::EnvironmentStoreError::RevisionConflict
            | awaken_environment_contract::EnvironmentStoreError::RevisionExhausted,
        ) => StatusCode::CONFLICT,
        EnvironmentApplicationError::Create(
            awaken_environment_contract::CreateEnvironmentError::Store(_),
        )
        | EnvironmentApplicationError::Registration(_)
        | EnvironmentApplicationError::Store(
            awaken_environment_contract::EnvironmentStoreError::Backend(_),
        )
        | EnvironmentApplicationError::RegistrationInvariant(_)
        | EnvironmentApplicationError::CommittedRegistrationPending { .. } => {
            StatusCode::SERVICE_UNAVAILABLE
        }
    }
}

fn map_policy_error(error: SandboxExecutionPolicyError) -> StatusCode {
    match error {
        SandboxExecutionPolicyError::NotFound => StatusCode::NOT_FOUND,
        SandboxExecutionPolicyError::VersionConflict => StatusCode::CONFLICT,
        SandboxExecutionPolicyError::Disabled | SandboxExecutionPolicyError::Invalid(_) => {
            StatusCode::UNPROCESSABLE_ENTITY
        }
        SandboxExecutionPolicyError::StoreFailed(_) => StatusCode::INTERNAL_SERVER_ERROR,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use awaken_executable_environment_catalog::{
        ExecutableEnvironmentCatalog, LocalExecutableEnvironmentRegistrar,
    };
    use axum::body::{Body, to_bytes};
    use axum::http::Request;
    use tower::ServiceExt;

    #[test]
    fn sandbox_policy_error_decision_table_is_explicit() {
        // Cause/effect rules: C1 absent policy -> E1 404; C2 stale publish ->
        // E2 409; C3 invalid/disabled policy -> E3 422; C4 store failure -> E4
        // 500. This is Awaken-only wire behavior, never an Anthropic endpoint.
        assert_eq!(
            map_policy_error(SandboxExecutionPolicyError::NotFound),
            StatusCode::NOT_FOUND
        );
        assert_eq!(
            map_policy_error(SandboxExecutionPolicyError::VersionConflict),
            StatusCode::CONFLICT
        );
        assert_eq!(
            map_policy_error(SandboxExecutionPolicyError::Disabled),
            StatusCode::UNPROCESSABLE_ENTITY
        );
        assert_eq!(
            map_policy_error(SandboxExecutionPolicyError::StoreFailed("x".into())),
            StatusCode::INTERNAL_SERVER_ERROR
        );
        // Application composition must preserve the same domain cause instead
        // of string-erasing NotFound into the generic 422 arm. The application
        // always holds its policy store, so its failures arrive as `Policy`.
        assert_eq!(
            map_application_error(EnvironmentApplicationError::Policy(
                SandboxExecutionPolicyError::NotFound
            )),
            StatusCode::NOT_FOUND
        );
        assert_eq!(
            map_application_error(EnvironmentApplicationError::Create(
                awaken_environment_contract::CreateEnvironmentError::IdempotencyConflict,
            )),
            StatusCode::CONFLICT,
            "C5a conflicting command replay is a domain conflict"
        );
        // C5b a domain-invalid Environment is a client error regardless of
        // whether it is rejected on create or update -> E5b 422.
        assert_eq!(
            map_application_error(EnvironmentApplicationError::Create(
                awaken_environment_contract::CreateEnvironmentError::InvalidConfig(
                    awaken_environment_contract::InvalidEnvironmentConfig::InvalidPackageRequirement { manager: "npm" },
                ),
            )),
            StatusCode::UNPROCESSABLE_ENTITY
        );
        assert_eq!(
            map_application_error(EnvironmentApplicationError::Store(
                awaken_environment_contract::EnvironmentStoreError::InvalidConfig(
                    awaken_environment_contract::InvalidEnvironmentConfig::InvalidPackageRequirement { manager: "npm" },
                ),
            )),
            StatusCode::UNPROCESSABLE_ENTITY
        );
        // C5c another author advances the Environment after policy validation
        // -> E5c 409, so the caller retries against the new aggregate revision.
        // A stale or exhausted revision is a domain conflict, never a backend outage.
        for error in [
            awaken_environment_contract::EnvironmentStoreError::RevisionConflict,
            awaken_environment_contract::EnvironmentStoreError::RevisionExhausted,
        ] {
            assert_eq!(
                map_application_error(EnvironmentApplicationError::Store(error)),
                StatusCode::CONFLICT
            );
        }
        // C6 outbox unavailable or structurally inconsistent -> E6 503; callers
        // must not observe authoring success before executable acknowledgement.
        assert_eq!(
            map_application_error(EnvironmentApplicationError::Store(
                awaken_environment_contract::EnvironmentStoreError::Backend("x".into()),
            )),
            StatusCode::SERVICE_UNAVAILABLE
        );
        assert_eq!(
            map_application_error(EnvironmentApplicationError::RegistrationInvariant(
                "x".into()
            )),
            StatusCode::SERVICE_UNAVAILABLE
        );
    }

    #[tokio::test]
    async fn committed_create_error_keeps_native_status_and_empty_body() {
        // R1 definition committed, original revision known -> existing 503/empty
        // body plus exact receipt. R2 precommit -> same status, no false receipt.
        // R3 legacy identity -> 409 with id only, never a made-up revision.
        let mut environment = awaken_environment_application::builtin_local_environment();
        environment.id = "env_original".into();
        environment.revision = awaken_environment_contract::EnvironmentRevision(u64::MAX);
        let response =
            map_command_error(EnvironmentApplicationError::CommittedRegistrationPending {
                environment: Box::new(environment),
                cause: Box::new(EnvironmentApplicationError::RegistrationInvariant(
                    "private".into(),
                )),
            });
        assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(
            response.headers()["x-awaken-environment-id"],
            "env_original"
        );
        assert_eq!(
            response.headers()["x-awaken-environment-revision"],
            "18446744073709551615"
        );
        assert_eq!(response.headers()["x-should-retry"], "false");
        assert!(
            to_bytes(response.into_body(), usize::MAX)
                .await
                .unwrap()
                .is_empty()
        );
        let response = map_command_error(EnvironmentApplicationError::RegistrationInvariant(
            "private".into(),
        ));
        assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
        assert!(response.headers().get("x-awaken-command-status").is_none());
        let legacy = map_command_error(EnvironmentApplicationError::Create(
            awaken_environment_contract::CreateEnvironmentError::OriginalResultUnavailable {
                environment_id: "env_legacy".into(),
            },
        ));
        assert_eq!(legacy.status(), StatusCode::CONFLICT);
        assert_eq!(legacy.headers()["x-awaken-environment-id"], "env_legacy");
        assert!(
            legacy
                .headers()
                .get("x-awaken-environment-revision")
                .is_none()
        );
    }

    #[test]
    fn authoring_clients_serialize_the_same_closed_requests_as_server_decoders() {
        // W1 client serializes the authoritative create values; W2 server uses
        // those same decoders; W3 caller attempts to choose policy version.
        // R1 W1+W2 preserves scope, command id, Cloud config and exact binding.
        // R2 W3 rejects unknown version: policy creation always assigns INITIAL.
        let policy = SandboxPolicyCreate {
            id: "scoped-policy".into(),
            config: Default::default(),
            provisioning: awaken_provisioning_contract::SandboxProvisioning::OnToolUse,
            idle_retention: Default::default(),
            disabled: false,
        };
        let mut encoded = serde_json::to_value(&policy).unwrap();
        assert!(encoded.get("version").is_none());
        let decoded: SandboxPolicyCreate = serde_json::from_value(encoded.clone()).unwrap();
        assert_eq!(decoded.provisioning, policy.provisioning);
        encoded["version"] = serde_json::json!(7);
        assert!(serde_json::from_value::<SandboxPolicyCreate>(encoded).is_err());
        let environment = EnvironmentCreateInput {
            command_id: "same-create-command".into(),
            name: "Managed".into(),
            description: Some("Worker Environment".into()),
            metadata: Default::default(),
            scope: Some("execution-workspace".into()),
            config: awaken_environment_contract::EnvironmentConfig::Cloud {
                networking: Default::default(),
                packages: Default::default(),
            },
            sandbox_policy: Some(SandboxPolicyBindingInput {
                policy_id: "scoped-policy".into(),
                version: 1,
            }),
        };
        let encoded = serde_json::to_value(&environment).unwrap();
        assert_eq!(
            encoded["sandbox_policy"],
            serde_json::json!({"policy_id":"scoped-policy","version":1})
        );
        let decoded: EnvironmentCreateInput = serde_json::from_value(encoded).unwrap();
        assert_eq!(decoded.scope, environment.scope);
        assert_eq!(decoded.command_id, environment.command_id);
        assert_eq!(decoded.config, environment.config);
    }

    #[tokio::test]
    async fn environment_create_selects_an_exact_policy_atomically() {
        // Cause/effect graph: C1 Environment kind={self_hosted,cloud}; C2 exact
        // policy={trusted_host,missing}; C3 binding={present,absent}. Effects:
        // E1 a compatible exact version is persisted in revision 1 and returned;
        // E2 missing policy -> 404 and no Environment fact; E3 cloud+trusted ->
        // 422 and no Environment fact. Constraints: trusted_host requires both
        // self_hosted and workdir, and creation cannot expose a create-then-bind
        // intermediate state.
        //
        // | Rule | C1          | C2           | C3      | Effect |
        // | R1   | self_hosted | trusted_host | present | E1     |
        // | R2   | self_hosted | missing      | present | E2     |
        // | R3   | cloud       | trusted_host | present | E3     |
        let store =
            Arc::new(awaken_sandbox_policy_store::InMemorySandboxExecutionPolicyStore::default());
        store
            .create(SandboxExecutionPolicy {
                id: SandboxExecutionPolicyId("trusted-local".into()),
                version: SandboxExecutionPolicyVersion::INITIAL,
                config: awaken_provisioning_contract::SandboxOverride {
                    isolation: Some(awaken_provisioning_contract::IsolationClass::Workdir),
                    host_access: awaken_provisioning_contract::HostAccessPolicy::TrustedHost,
                    ..Default::default()
                },
                provisioning: Default::default(),
                idle_retention: Default::default(),
                disabled: false,
            })
            .await
            .unwrap();
        let envs = Arc::new(awaken_env_store::InMemoryEnvRegistry::new(
            awaken_time::system_clock(),
        ));
        let catalog = Arc::new(ExecutableEnvironmentCatalog::new());
        let application = Arc::new(EnvironmentApplication::new(
            envs.clone(),
            Arc::new(LocalExecutableEnvironmentRegistrar::new(catalog)),
            store.clone(),
        ));
        let app = environment_extensions_router(application, Some(store));
        let create =
            |command_id: &'static str, config: serde_json::Value, policy_id: &'static str| {
                Request::post("/v1/awaken/environments")
                    .header("content-type", "application/json")
                    .body(Body::from(
                        serde_json::to_vec(&serde_json::json!({
                            "command_id": command_id,
                            "name": command_id,
                            "config": config,
                            "sandbox_policy": {"policy_id": policy_id, "version": 1}
                        }))
                        .unwrap(),
                    ))
                    .unwrap()
            };

        let response = app
            .clone()
            .oneshot(create(
                "R1",
                serde_json::json!({"type": "self_hosted"}),
                "trusted-local",
            ))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::CREATED, "R1");
        let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
        let created: awaken_environment_contract::EnvItem = serde_json::from_slice(&body).unwrap();
        assert_eq!(created.revision.0, 1, "R1");
        assert_eq!(
            created.sandbox_policy,
            Some(awaken_environment_contract::EnvironmentSandboxPolicyRef {
                policy_id: "trusted-local".into(),
                version: 1,
            }),
            "R1"
        );

        let missing = app
            .clone()
            .oneshot(create(
                "R2",
                serde_json::json!({"type": "self_hosted"}),
                "missing",
            ))
            .await
            .unwrap();
        assert_eq!(missing.status(), StatusCode::NOT_FOUND, "R2");
        let incompatible = app
            .oneshot(create(
                "R3",
                serde_json::json!({
                    "type": "cloud",
                    "networking": {"type": "unrestricted"},
                    "packages": {}
                }),
                "trusted-local",
            ))
            .await
            .unwrap();
        assert_eq!(
            incompatible.status(),
            StatusCode::UNPROCESSABLE_ENTITY,
            "R3"
        );
        assert_eq!(
            awaken_environment_contract::EnvironmentDefinitionQueries::list_all(envs.as_ref())
                .await
                .unwrap()
                .len(),
            1,
            "R2/R3 must not persist partial Environments"
        );
    }

    #[tokio::test]
    async fn existing_environment_without_binding_projects_the_eager_default() {
        // Cause/effect graph: Environment existence and optional policy binding
        // are independent. An absent Environment is still 404, while an existing
        // Environment without a binding has the effective eager default. The UI
        // can therefore render the ordinary state without manufacturing an HTTP
        // failure or treating absence as an authorization problem.
        let catalog = Arc::new(ExecutableEnvironmentCatalog::new());
        let application = Arc::new(EnvironmentApplication::new(
            Arc::new(awaken_env_store::InMemoryEnvRegistry::new(
                awaken_time::system_clock(),
            )),
            Arc::new(LocalExecutableEnvironmentRegistrar::new(catalog)),
            Arc::new(awaken_sandbox_policy_store::InMemorySandboxExecutionPolicyStore::default()),
        ));
        let created = application
            .create(awaken_environment_contract::CreateEnvironmentCommand {
                command_id: "default-binding".into(),
                name: "Default binding".into(),
                description: Some(String::new()),
                metadata: Default::default(),
                scope: None,
                config: awaken_environment_contract::EnvironmentConfig::SelfHosted,
                sandbox_policy: None,
            })
            .await
            .expect("create the unbound Environment fixture");
        let environment_id = created.id;
        let app = environment_extensions_router(application, None);

        let response = app
            .clone()
            .oneshot(
                Request::get(format!(
                    "/v1/awaken/environments/{environment_id}/sandbox-execution-policy"
                ))
                .body(Body::empty())
                .expect("build the policy projection request"),
            )
            .await
            .expect("serve the policy projection request");
        assert_eq!(response.status(), StatusCode::OK);
        let body = to_bytes(response.into_body(), usize::MAX)
            .await
            .expect("read the policy projection response");
        assert_eq!(
            serde_json::from_slice::<SandboxPolicyBindingOutput>(&body)
                .expect("decode the typed policy projection"),
            SandboxPolicyBindingOutput {
                environment_id,
                policy_id: None,
                version: None,
                provisioning: awaken_provisioning_contract::SandboxProvisioning::Eager,
            }
        );
        let encoded = std::str::from_utf8(&body).expect("projection response is UTF-8 JSON");
        assert!(!encoded.contains("policy_id"));
        assert!(!encoded.contains("version"));

        let missing = app
            .oneshot(
                Request::get("/v1/awaken/environments/missing/sandbox-execution-policy")
                    .body(Body::empty())
                    .expect("build the missing Environment request"),
            )
            .await
            .expect("serve the missing Environment request");
        assert_eq!(missing.status(), StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn exact_policy_http_read_is_versioned_and_fail_closed() {
        // Cause/effect graph: immutable create/publish commands -> exact store
        // versions -> GET(id,version), never the mutable current pointer.
        // Decision table: R0 create/publish HTTP commands carry resource
        // requests into immutable versions; R1 v1 exists -> return the exact v1 config; R2 v2
        // exists with different config -> each URL preserves its own version;
        // R3 absent id/version -> 404; R4 unavailable policy store -> 503. The
        // successor/store decision table adds R5 exhausted+available -> 409
        // without changing either exact version; R6 exhausted+unavailable ->
        // 409 before store admission; R7 nonexhausted+unavailable -> 503.
        // test drives the public Awaken-only router so path extraction, status
        // mapping, and response serialization are covered together.
        let store =
            Arc::new(awaken_sandbox_policy_store::InMemorySandboxExecutionPolicyStore::default());
        let first = SandboxExecutionPolicy {
            id: SandboxExecutionPolicyId("design-runtime".into()),
            version: SandboxExecutionPolicyVersion::INITIAL,
            config: awaken_provisioning_contract::SandboxOverride {
                isolation: Some(awaken_provisioning_contract::IsolationClass::Container),
                requests: awaken_provisioning_contract::ResourceRequests {
                    cpu_millis: Some(500),
                    memory_bytes: Some(1_073_741_824),
                    disk_bytes: Some(2_147_483_648),
                },
                ..Default::default()
            },
            provisioning: Default::default(),
            idle_retention: Default::default(),
            disabled: false,
        };
        let mut second = first.clone();
        second.version = SandboxExecutionPolicyVersion::new(2);
        second.config.requests.cpu_millis = Some(750);
        let catalog = Arc::new(ExecutableEnvironmentCatalog::new());
        let application = Arc::new(EnvironmentApplication::new(
            Arc::new(awaken_env_store::InMemoryEnvRegistry::new(
                awaken_time::system_clock(),
            )),
            Arc::new(LocalExecutableEnvironmentRegistrar::new(catalog)),
            store.clone(),
        ));
        let app = environment_extensions_router(application, Some(store));
        let get = |path: &'static str| Request::get(path).body(Body::empty()).expect("GET request");
        let post = |path: &'static str, body: serde_json::Value| {
            Request::post(path)
                .header("content-type", "application/json")
                .body(Body::from(serde_json::to_vec(&body).unwrap()))
                .expect("POST request")
        };

        let created = app
            .clone()
            .oneshot(post(
                "/v1/awaken/sandbox-execution-policies",
                serde_json::json!({
                    "id": "design-runtime",
                    "config": {
                        "isolation": "container",
                        "requests": {
                            "cpu_millis": 500,
                            "memory_bytes": 1_073_741_824u64,
                            "disk_bytes": 2_147_483_648u64
                        }
                    }
                }),
            ))
            .await
            .unwrap();
        assert_eq!(created.status(), StatusCode::CREATED, "R0");
        let published = app
            .clone()
            .oneshot(post(
                "/v1/awaken/sandbox-execution-policies/design-runtime/versions",
                serde_json::json!({
                    "expected_current": 1,
                    "config": {
                        "isolation": "container",
                        "requests": {
                            "cpu_millis": 750,
                            "memory_bytes": 1_073_741_824u64,
                            "disk_bytes": 2_147_483_648u64
                        }
                    }
                }),
            ))
            .await
            .unwrap();
        assert_eq!(published.status(), StatusCode::OK, "R0");

        let exhausted = app
            .clone()
            .oneshot(post(
                "/v1/awaken/sandbox-execution-policies/design-runtime/versions",
                serde_json::json!({"expected_current": u64::MAX, "config": {}}),
            ))
            .await
            .unwrap();
        assert_eq!(exhausted.status(), StatusCode::CONFLICT, "R5");

        let response = app
            .clone()
            .oneshot(get(
                "/v1/awaken/sandbox-execution-policies/design-runtime/versions/1",
            ))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK, "R1");
        let exact: SandboxExecutionPolicy =
            serde_json::from_slice(&to_bytes(response.into_body(), usize::MAX).await.unwrap())
                .unwrap();
        assert_eq!(exact, first, "R1");

        let response = app
            .clone()
            .oneshot(get(
                "/v1/awaken/sandbox-execution-policies/design-runtime/versions/2",
            ))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK, "R2");
        let exact: SandboxExecutionPolicy =
            serde_json::from_slice(&to_bytes(response.into_body(), usize::MAX).await.unwrap())
                .unwrap();
        assert_eq!(exact, second, "R2");

        let missing = app
            .clone()
            .oneshot(get(
                "/v1/awaken/sandbox-execution-policies/design-runtime/versions/3",
            ))
            .await
            .unwrap();
        assert_eq!(missing.status(), StatusCode::NOT_FOUND, "R3");

        let unavailable_router = environment_extensions_router(
            Arc::new(EnvironmentApplication::new(
                Arc::new(awaken_env_store::InMemoryEnvRegistry::new(
                    awaken_time::system_clock(),
                )),
                Arc::new(LocalExecutableEnvironmentRegistrar::new(Arc::new(
                    ExecutableEnvironmentCatalog::new(),
                ))),
                std::sync::Arc::new(
                    awaken_sandbox_policy_store::InMemorySandboxExecutionPolicyStore::default(),
                ),
            )),
            None,
        );
        let unavailable = unavailable_router
            .clone()
            .oneshot(get(
                "/v1/awaken/sandbox-execution-policies/design-runtime/versions/1",
            ))
            .await
            .unwrap();
        assert_eq!(unavailable.status(), StatusCode::SERVICE_UNAVAILABLE, "R4");
        for (expected_current, status, rule) in [
            (u64::MAX, StatusCode::CONFLICT, "R6"),
            (1, StatusCode::SERVICE_UNAVAILABLE, "R7"),
        ] {
            let response = unavailable_router
                .clone()
                .oneshot(post(
                    "/v1/awaken/sandbox-execution-policies/design-runtime/versions",
                    serde_json::json!({"expected_current": expected_current, "config": {}}),
                ))
                .await
                .unwrap();
            assert_eq!(response.status(), status, "{rule}");
        }
    }

    #[tokio::test]
    async fn environment_to_sandbox_policy_lifecycle_decision_table() {
        // Cause/effect graph for the full Environment -> Sandbox policy boundary:
        // C1 invalid policy authoring (empty/slash id, requests > limits, invalid idle_retention) -> 422;
        // C2 built-in env_local GET projects eager default (200) and POST bind refuses (409);
        // C3 disabled policy bind -> 422 with no Environment mutation;
        // C4 trusted_host policy bound to cloud Environment or update switching self_hosted->cloud -> 422;
        // C5 version pinning: bind v1 (on_tool_use), publish v2 (eager), env stays on v1 until explicit rebind to v2;
        // C6 archived Environment: bind refuses (409) while GET preserves the frozen binding (200).
        let store =
            Arc::new(awaken_sandbox_policy_store::InMemorySandboxExecutionPolicyStore::default());
        let envs = Arc::new(awaken_env_store::InMemoryEnvRegistry::new(
            awaken_time::system_clock(),
        ));
        let catalog = Arc::new(ExecutableEnvironmentCatalog::new());
        let application = Arc::new(EnvironmentApplication::new(
            envs.clone(),
            Arc::new(LocalExecutableEnvironmentRegistrar::new(catalog)),
            store.clone(),
        ));
        let app = environment_extensions_router(application.clone(), Some(store.clone()));
        let post = |uri: &str, body: serde_json::Value| {
            Request::post(uri)
                .header("content-type", "application/json")
                .body(Body::from(serde_json::to_vec(&body).unwrap()))
                .unwrap()
        };
        let get = |uri: &str| Request::get(uri).body(Body::empty()).unwrap();

        // C1: invalid policy payloads fail closed with 422 before persistence.
        for (label, payload) in [
            ("empty id", serde_json::json!({"id": "", "config": {}})),
            (
                "slash id",
                serde_json::json!({"id": "bad/id", "config": {}}),
            ),
            (
                "requests > limits",
                serde_json::json!({
                    "id": "impossible-bounds",
                    "config": {
                        "requests": {"cpu_millis": 1000},
                        "limits": {"cpu_millis": 250}
                    }
                }),
            ),
            (
                "invalid idle_retention",
                serde_json::json!({
                    "id": "bad-retention",
                    "config": {},
                    "idle_retention": {
                        "mode": "checkpoint_and_release",
                        "checkpoint_after_secs": 60,
                        "retention_secs": 30,
                        "max_checkpoint_bytes": 1024,
                        "max_checkpoint_duration_secs": 10,
                        "checkpoint_format": "awaken-fs-tar-v1"
                    }
                }),
            ),
        ] {
            let resp = app
                .clone()
                .oneshot(post("/v1/awaken/sandbox-execution-policies", payload))
                .await
                .unwrap();
            assert_eq!(
                resp.status(),
                StatusCode::UNPROCESSABLE_ENTITY,
                "C1 {label}"
            );
        }

        // C2: built-in env_local projects eager default and refuses policy mutation.
        let local_get = app
            .clone()
            .oneshot(get(
                "/v1/awaken/environments/env_local/sandbox-execution-policy",
            ))
            .await
            .unwrap();
        assert_eq!(local_get.status(), StatusCode::OK, "C2 GET env_local");
        let local_body: SandboxPolicyBindingOutput =
            serde_json::from_slice(&to_bytes(local_get.into_body(), usize::MAX).await.unwrap())
                .unwrap();
        assert_eq!(
            local_body,
            SandboxPolicyBindingOutput {
                environment_id: "env_local".into(),
                policy_id: None,
                version: None,
                provisioning: awaken_provisioning_contract::SandboxProvisioning::Eager,
            }
        );

        // Create active v1 (on_tool_use), disabled policy, and trusted_host policy.
        for (label, payload) in [
            (
                "v1 lazy",
                serde_json::json!({
                    "id": "lifecycle-policy",
                    "config": {"isolation": "namespace"},
                    "provisioning": "on_tool_use"
                }),
            ),
            (
                "disabled",
                serde_json::json!({
                    "id": "disabled-policy",
                    "config": {},
                    "disabled": true
                }),
            ),
            (
                "trusted host",
                serde_json::json!({
                    "id": "trusted-only",
                    "config": {"isolation": "workdir", "host_access": "trusted_host"}
                }),
            ),
        ] {
            let resp = app
                .clone()
                .oneshot(post("/v1/awaken/sandbox-execution-policies", payload))
                .await
                .unwrap();
            assert_eq!(resp.status(), StatusCode::CREATED, "seed {label}");
        }

        let local_bind = app
            .clone()
            .oneshot(post(
                "/v1/awaken/environments/env_local/sandbox-execution-policy",
                serde_json::json!({"policy_id": "lifecycle-policy", "version": 1}),
            ))
            .await
            .unwrap();
        assert_eq!(
            local_bind.status(),
            StatusCode::CONFLICT,
            "C2 bind env_local"
        );

        // Create one self-hosted and one cloud Environment.
        let self_hosted_env = application
            .create(awaken_environment_contract::CreateEnvironmentCommand {
                command_id: "cmd-sh".into(),
                name: "self-hosted".into(),
                description: None,
                metadata: Default::default(),
                scope: None,
                config: awaken_environment_contract::EnvironmentConfig::SelfHosted,
                sandbox_policy: None,
            })
            .await
            .unwrap();
        let cloud_env = application
            .create(awaken_environment_contract::CreateEnvironmentCommand {
                command_id: "cmd-cloud".into(),
                name: "cloud".into(),
                description: None,
                metadata: Default::default(),
                scope: None,
                config: awaken_environment_contract::EnvironmentConfig::Cloud {
                    networking: awaken_environment_contract::EnvironmentNetworking::Unrestricted {},
                    packages: Default::default(),
                },
                sandbox_policy: None,
            })
            .await
            .unwrap();

        // C3: disabled policy cannot be bound.
        let disabled_bind = app
            .clone()
            .oneshot(post(
                &format!(
                    "/v1/awaken/environments/{}/sandbox-execution-policy",
                    self_hosted_env.id
                ),
                serde_json::json!({"policy_id": "disabled-policy", "version": 1}),
            ))
            .await
            .unwrap();
        assert_eq!(
            disabled_bind.status(),
            StatusCode::UNPROCESSABLE_ENTITY,
            "C3 disabled policy"
        );

        // C4: trusted_host cannot bind to cloud, and self_hosted+trusted_host cannot switch to cloud.
        let cloud_trusted = app
            .clone()
            .oneshot(post(
                &format!(
                    "/v1/awaken/environments/{}/sandbox-execution-policy",
                    cloud_env.id
                ),
                serde_json::json!({"policy_id": "trusted-only", "version": 1}),
            ))
            .await
            .unwrap();
        assert_eq!(
            cloud_trusted.status(),
            StatusCode::UNPROCESSABLE_ENTITY,
            "C4 cloud + trusted_host bind"
        );
        let sh_trusted = app
            .clone()
            .oneshot(post(
                &format!(
                    "/v1/awaken/environments/{}/sandbox-execution-policy",
                    self_hosted_env.id
                ),
                serde_json::json!({"policy_id": "trusted-only", "version": 1}),
            ))
            .await
            .unwrap();
        assert_eq!(
            sh_trusted.status(),
            StatusCode::OK,
            "C4 self_hosted + trusted_host bind"
        );
        let switch_to_cloud = application
            .update(
                &self_hosted_env.id,
                awaken_environment_contract::EnvUpdate {
                    config: Some(awaken_environment_contract::EnvironmentConfigMutation::Replace(
                        awaken_environment_contract::EnvironmentConfig::Cloud {
                            networking:
                                awaken_environment_contract::EnvironmentNetworking::Unrestricted {},
                            packages: Default::default(),
                        },
                    )),
                    ..Default::default()
                },
            )
            .await;
        assert!(
            matches!(
                switch_to_cloud,
                Err(EnvironmentApplicationError::Policy(
                    SandboxExecutionPolicyError::Invalid(_)
                ))
            ),
            "C4 switching self_hosted+trusted_host to cloud must fail closed: {switch_to_cloud:?}"
        );

        // C5: pin v1 (on_tool_use), publish v2 (eager), confirm pin stays v1 until rebind.
        let bind_v1 = app
            .clone()
            .oneshot(post(
                &format!(
                    "/v1/awaken/environments/{}/sandbox-execution-policy",
                    self_hosted_env.id
                ),
                serde_json::json!({"policy_id": "lifecycle-policy", "version": 1}),
            ))
            .await
            .unwrap();
        assert_eq!(bind_v1.status(), StatusCode::OK, "C5 bind v1");
        let publish_v2 = app
            .clone()
            .oneshot(post(
                "/v1/awaken/sandbox-execution-policies/lifecycle-policy/versions",
                serde_json::json!({
                    "expected_current": 1,
                    "config": {"isolation": "namespace", "limits": {"cpu_millis": 500}},
                    "provisioning": "eager"
                }),
            ))
            .await
            .unwrap();
        assert_eq!(publish_v2.status(), StatusCode::OK, "C5 publish v2");
        let pinned_v1: SandboxPolicyBindingOutput = serde_json::from_slice(
            &to_bytes(
                app.clone()
                    .oneshot(get(&format!(
                        "/v1/awaken/environments/{}/sandbox-execution-policy",
                        self_hosted_env.id
                    )))
                    .await
                    .unwrap()
                    .into_body(),
                usize::MAX,
            )
            .await
            .unwrap(),
        )
        .unwrap();
        assert_eq!(pinned_v1.version, Some(1), "C5 stays pinned at v1");
        assert_eq!(
            pinned_v1.provisioning,
            awaken_provisioning_contract::SandboxProvisioning::OnToolUse
        );

        let rebind_v2 = app
            .clone()
            .oneshot(post(
                &format!(
                    "/v1/awaken/environments/{}/sandbox-execution-policy",
                    self_hosted_env.id
                ),
                serde_json::json!({"policy_id": "lifecycle-policy", "version": 2}),
            ))
            .await
            .unwrap();
        assert_eq!(rebind_v2.status(), StatusCode::OK, "C5 rebind v2");
        let projected_v2: SandboxPolicyBindingOutput =
            serde_json::from_slice(&to_bytes(rebind_v2.into_body(), usize::MAX).await.unwrap())
                .unwrap();
        assert_eq!(projected_v2.version, Some(2));
        assert_eq!(
            projected_v2.provisioning,
            awaken_provisioning_contract::SandboxProvisioning::Eager
        );

        // C6: archive freezes binding — further rebinds return 409 while GET stays readable.
        application.archive(&self_hosted_env.id).await.unwrap();
        let archived_bind = app
            .clone()
            .oneshot(post(
                &format!(
                    "/v1/awaken/environments/{}/sandbox-execution-policy",
                    self_hosted_env.id
                ),
                serde_json::json!({"policy_id": "lifecycle-policy", "version": 1}),
            ))
            .await
            .unwrap();
        assert_eq!(
            archived_bind.status(),
            StatusCode::CONFLICT,
            "C6 archived bind"
        );
        let archived_get = app
            .oneshot(get(&format!(
                "/v1/awaken/environments/{}/sandbox-execution-policy",
                self_hosted_env.id
            )))
            .await
            .unwrap();
        assert_eq!(archived_get.status(), StatusCode::OK, "C6 archived GET");
        let archived_binding: SandboxPolicyBindingOutput = serde_json::from_slice(
            &to_bytes(archived_get.into_body(), usize::MAX)
                .await
                .unwrap(),
        )
        .unwrap();
        assert_eq!(archived_binding.version, Some(2), "C6 archived retains v2");
    }
}
