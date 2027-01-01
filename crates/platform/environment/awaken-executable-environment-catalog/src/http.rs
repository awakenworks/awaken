// @formal surface obligation=executable_projection.runtime_admission_requires_both_refreshes
// @formal surface obligation=executable_projection.failed_refresh_never_enters_handler
// @formal surface obligation=environment.registration_intent_is_atomic_recoverable_and_idempotent
// @formal reason: Private HTTP executable-Environment projection boundary.
//! Authenticated HTTP adapters for executable Environment registration.

use std::sync::Arc;
use std::time::Duration;

use awaken_executable_environment_contract::{
    ExecutableEnvironmentRegistrar, ExecutableEnvironmentRegistration,
    ExecutableEnvironmentRegistrationError, ExecutableEnvironmentRegistrationOutcome,
    ExecutableEnvironmentWithdrawal, ExecutableEnvironmentWithdrawalOutcome,
};
use awaken_service_auth_contract::{
    COORDINATOR_SERVICE_AUDIENCE, ServiceAuthError, ServiceAuthorizationRequirement,
    ServiceBearerTokenSource, ServiceRequestAuthenticator,
};
use axum::Json;
use axum::Router;
use axum::extract::State;
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::IntoResponse;
use axum::routing::post;
use serde::Serialize;
use serde::de::DeserializeOwned;

pub const EXECUTABLE_ENVIRONMENT_REGISTER_PATH: &str =
    "/internal/v1/executable-environments/register";
pub const EXECUTABLE_ENVIRONMENT_RESTORE_HISTORY_PATH: &str =
    "/internal/v1/executable-environments/restore-history";
pub const EXECUTABLE_ENVIRONMENT_WITHDRAW_PATH: &str =
    "/internal/v1/executable-environments/withdraw";
pub const EXECUTABLE_ENVIRONMENT_SET_DEFAULT_PATH: &str =
    "/internal/v1/executable-environments/default";
pub const EXECUTABLE_ENVIRONMENT_PUBLISH_PERMISSION: &str = "environment:publish";
pub const EXECUTABLE_ENVIRONMENT_WITHDRAW_PERMISSION: &str = "environment:withdraw";
/// Total per-attempt deadline for one private control-plane call.
const REQUEST_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);
const IDEMPOTENT_ATTEMPTS: usize = 3;
const RETRY_DELAY: Duration = Duration::from_millis(25);

#[derive(Clone)]
struct RegistrationHttpState {
    registrar: Arc<dyn ExecutableEnvironmentRegistrar>,
    authenticator: Arc<dyn ServiceRequestAuthenticator>,
}

pub fn executable_environment_registration_router(
    registrar: Arc<dyn ExecutableEnvironmentRegistrar>,
    bearer_token: impl Into<String>,
) -> Result<Router, String> {
    Ok(
        executable_environment_registration_router_with_authenticator(
            registrar,
            awaken_service_auth_contract::static_token_authenticator(bearer_token)?,
        ),
    )
}

pub fn executable_environment_registration_router_with_authenticator(
    registrar: Arc<dyn ExecutableEnvironmentRegistrar>,
    authenticator: Arc<dyn ServiceRequestAuthenticator>,
) -> Router {
    Router::new()
        .route(EXECUTABLE_ENVIRONMENT_REGISTER_PATH, post(register))
        .route(
            EXECUTABLE_ENVIRONMENT_RESTORE_HISTORY_PATH,
            post(restore_history),
        )
        .route(EXECUTABLE_ENVIRONMENT_WITHDRAW_PATH, post(withdraw))
        .route(
            EXECUTABLE_ENVIRONMENT_SET_DEFAULT_PATH,
            post(set_default_environment),
        )
        .with_state(RegistrationHttpState {
            registrar,
            authenticator,
        })
}

fn authorize(
    headers: &HeaderMap,
    authenticator: &dyn ServiceRequestAuthenticator,
    requirement: ServiceAuthorizationRequirement<'_>,
) -> Result<(), StatusCode> {
    match authenticator.authenticate(
        headers
            .get(header::AUTHORIZATION)
            .map(|value| value.as_bytes()),
        requirement,
    ) {
        Ok(_) => Ok(()),
        Err(ServiceAuthError::Unauthorized) => Err(StatusCode::UNAUTHORIZED),
        Err(ServiceAuthError::Forbidden) => Err(StatusCode::FORBIDDEN),
        Err(ServiceAuthError::Unavailable(_)) => Err(StatusCode::SERVICE_UNAVAILABLE),
    }
}

async fn register(
    State(state): State<RegistrationHttpState>,
    headers: HeaderMap,
    Json(command): Json<ExecutableEnvironmentRegistration>,
) -> impl IntoResponse {
    if let Err(status) = authorize(
        &headers,
        state.authenticator.as_ref(),
        ServiceAuthorizationRequirement::new(
            COORDINATOR_SERVICE_AUDIENCE,
            EXECUTABLE_ENVIRONMENT_PUBLISH_PERMISSION,
        ),
    ) {
        return status.into_response();
    }
    match state.registrar.register(command).await {
        Ok(outcome) => (
            StatusCode::OK,
            Json(Some(Ok::<_, ExecutableEnvironmentRegistrationError>(
                outcome,
            ))),
        )
            .into_response(),
        Err(error) => error_response(error),
    }
}

async fn restore_history(
    State(state): State<RegistrationHttpState>,
    headers: HeaderMap,
    Json(command): Json<ExecutableEnvironmentRegistration>,
) -> impl IntoResponse {
    if let Err(status) = authorize(
        &headers,
        state.authenticator.as_ref(),
        ServiceAuthorizationRequirement::new(
            COORDINATOR_SERVICE_AUDIENCE,
            EXECUTABLE_ENVIRONMENT_PUBLISH_PERMISSION,
        ),
    ) {
        return status.into_response();
    }
    match state
        .registrar
        .restore_historical_registration(command)
        .await
    {
        Ok(()) => (
            StatusCode::OK,
            Json(Some(Ok::<(), ExecutableEnvironmentRegistrationError>(()))),
        )
            .into_response(),
        Err(error) => error_response(error),
    }
}

async fn withdraw(
    State(state): State<RegistrationHttpState>,
    headers: HeaderMap,
    Json(command): Json<ExecutableEnvironmentWithdrawal>,
) -> impl IntoResponse {
    if let Err(status) = authorize(
        &headers,
        state.authenticator.as_ref(),
        ServiceAuthorizationRequirement::new(
            COORDINATOR_SERVICE_AUDIENCE,
            EXECUTABLE_ENVIRONMENT_WITHDRAW_PERMISSION,
        ),
    ) {
        return status.into_response();
    }
    match state.registrar.withdraw(command).await {
        Ok(outcome) => (
            StatusCode::OK,
            Json(Some(Ok::<_, ExecutableEnvironmentRegistrationError>(
                outcome,
            ))),
        )
            .into_response(),
        Err(error) => error_response(error),
    }
}

async fn set_default_environment(
    State(state): State<RegistrationHttpState>,
    headers: HeaderMap,
    Json(selection): Json<awaken_environment_contract::DefaultEnvironmentSelection>,
) -> impl IntoResponse {
    if let Err(status) = authorize(
        &headers,
        state.authenticator.as_ref(),
        ServiceAuthorizationRequirement::new(
            COORDINATOR_SERVICE_AUDIENCE,
            EXECUTABLE_ENVIRONMENT_PUBLISH_PERMISSION,
        ),
    ) {
        return status.into_response();
    }
    match state.registrar.set_default_environment(selection).await {
        Ok(()) => (
            StatusCode::OK,
            Json(Some(Ok::<(), ExecutableEnvironmentRegistrationError>(()))),
        )
            .into_response(),
        Err(error) => error_response(error),
    }
}

fn error_response(error: ExecutableEnvironmentRegistrationError) -> axum::response::Response {
    let status = match error {
        ExecutableEnvironmentRegistrationError::Invalid(_) => StatusCode::BAD_REQUEST,
        ExecutableEnvironmentRegistrationError::Conflict(_) => StatusCode::CONFLICT,
        ExecutableEnvironmentRegistrationError::Unavailable(_)
        | ExecutableEnvironmentRegistrationError::Storage(_) => StatusCode::SERVICE_UNAVAILABLE,
    };
    (status, Json(Some(Err::<serde_json::Value, _>(error)))).into_response()
}

#[derive(Clone)]
pub struct HttpExecutableEnvironmentRegistrar {
    base_url: String,
    token_source: Arc<dyn ServiceBearerTokenSource>,
    client: awaken_outbound_http::InternalHttpClient,
}

impl HttpExecutableEnvironmentRegistrar {
    pub fn new(
        base_url: impl Into<String>,
        bearer_token: impl Into<String>,
    ) -> Result<Self, ExecutableEnvironmentRegistrationError> {
        let source = awaken_service_auth_contract::static_token_source(bearer_token)
            .map_err(ExecutableEnvironmentRegistrationError::Invalid)?;
        Self::with_token_source(base_url, source)
    }

    pub fn with_token_source(
        base_url: impl Into<String>,
        token_source: Arc<dyn ServiceBearerTokenSource>,
    ) -> Result<Self, ExecutableEnvironmentRegistrationError> {
        let base_url = base_url.into().trim_end_matches('/').to_owned();
        if base_url.is_empty() {
            return Err(ExecutableEnvironmentRegistrationError::Invalid(
                "Coordinator URL and registration bearer token are required".into(),
            ));
        }
        awaken_service_auth_contract::resolve_service_bearer_token(token_source.as_ref())
            .map_err(ExecutableEnvironmentRegistrationError::Invalid)?;
        let base_url =
            awaken_outbound_http::normalize_http_base_url(&base_url).map_err(|rejected| {
                match rejected {
                awaken_outbound_http::BaseUrlRejected::Malformed => {
                    ExecutableEnvironmentRegistrationError::Invalid(format!(
                        "invalid Coordinator registration URL: {rejected}"
                    ))
                }
                _ => ExecutableEnvironmentRegistrationError::Invalid(
                    "Coordinator registration URL must be an http(s) base URL without query or \
                     fragment"
                        .into(),
                ),
            }
            })?;
        Ok(Self {
            base_url,
            token_source,
            client: awaken_outbound_http::InternalHttpClient::new(REQUEST_TIMEOUT).map_err(
                |error| ExecutableEnvironmentRegistrationError::Unavailable(error.to_string()),
            )?,
        })
    }

    async fn post<T: Serialize + ?Sized, O: DeserializeOwned>(
        &self,
        path: &str,
        command: &T,
    ) -> Result<O, ExecutableEnvironmentRegistrationError> {
        let mut last_unavailable = None;
        for attempt in 1..=IDEMPOTENT_ATTEMPTS {
            let bearer_token = awaken_service_auth_contract::resolve_service_bearer_token(
                self.token_source.as_ref(),
            )
            .map_err(ExecutableEnvironmentRegistrationError::Unavailable)?;
            let body = serde_json::to_string(command).map_err(|error| {
                ExecutableEnvironmentRegistrationError::Invalid(format!(
                    "encode Coordinator registration command: {error}"
                ))
            })?;
            let response = self
                .client
                .send(
                    &awaken_outbound_http::JsonRequest::post(format!("{}{}", self.base_url, path))
                        .bearer(bearer_token.as_ref())
                        .json_body(body),
                )
                .await;
            let response = match response {
                Ok(response) => response,
                Err(error) => {
                    last_unavailable = Some(error.to_string());
                    if attempt < IDEMPOTENT_ATTEMPTS {
                        tokio::time::sleep(RETRY_DELAY).await;
                        continue;
                    }
                    break;
                }
            };
            let status = response.status();
            let decoded = serde_json::from_str::<
                Option<Result<O, ExecutableEnvironmentRegistrationError>>,
            >(response.body());
            match awaken_service_auth_contract::classify_internal_http_status(status, false) {
                awaken_service_auth_contract::InternalHttpStatusDecision::Success => {
                    match decoded {
                        Ok(Some(Ok(value))) => return Ok(value),
                        Ok(Some(Err(error))) => return Err(error),
                        Ok(None) => {
                            last_unavailable =
                                Some("Coordinator returned an empty registration response".into());
                        }
                        Err(error) => {
                            last_unavailable = Some(format!(
                                "Coordinator registration response decode failed: {error}"
                            ));
                        }
                    }
                    if attempt < IDEMPOTENT_ATTEMPTS {
                        tokio::time::sleep(RETRY_DELAY).await;
                        continue;
                    }
                    break;
                }
                awaken_service_auth_contract::InternalHttpStatusDecision::Unauthorized => {
                    let rotated = awaken_service_auth_contract::service_bearer_token_rotated(
                        self.token_source.as_ref(),
                        bearer_token.as_ref(),
                    )
                    .map_err(ExecutableEnvironmentRegistrationError::Unavailable)?;
                    if attempt < IDEMPOTENT_ATTEMPTS && rotated {
                        continue;
                    }
                    return Err(ExecutableEnvironmentRegistrationError::Invalid(
                        "Coordinator rejected registration credentials".into(),
                    ));
                }
                awaken_service_auth_contract::InternalHttpStatusDecision::TerminalClientError
                | awaken_service_auth_contract::InternalHttpStatusDecision::AbsentConflict => {
                    if let Ok(Some(Err(error))) = decoded {
                        return Err(error);
                    }
                    return Err(ExecutableEnvironmentRegistrationError::Unavailable(
                        format!("Coordinator registration returned {status}"),
                    ));
                }
                awaken_service_auth_contract::InternalHttpStatusDecision::RetryServerError => {
                    if let Ok(Some(Err(error))) = decoded {
                        if matches!(
                            error,
                            ExecutableEnvironmentRegistrationError::Unavailable(_)
                                | ExecutableEnvironmentRegistrationError::Storage(_)
                        ) && attempt < IDEMPOTENT_ATTEMPTS
                        {
                            last_unavailable = Some(error.to_string());
                            tokio::time::sleep(RETRY_DELAY).await;
                            continue;
                        }
                        return Err(error);
                    }
                    if attempt < IDEMPOTENT_ATTEMPTS {
                        last_unavailable = Some(format!("Coordinator returned {status}"));
                        tokio::time::sleep(RETRY_DELAY).await;
                        continue;
                    }
                    return Err(ExecutableEnvironmentRegistrationError::Unavailable(
                        format!("Coordinator registration returned {status}"),
                    ));
                }
            }
        }
        Err(ExecutableEnvironmentRegistrationError::Unavailable(
            last_unavailable.unwrap_or_else(|| "Coordinator registration unavailable".into()),
        ))
    }
}

#[async_trait::async_trait]
impl ExecutableEnvironmentRegistrar for HttpExecutableEnvironmentRegistrar {
    async fn restore_historical_registration(
        &self,
        registration: ExecutableEnvironmentRegistration,
    ) -> Result<(), ExecutableEnvironmentRegistrationError> {
        self.post(EXECUTABLE_ENVIRONMENT_RESTORE_HISTORY_PATH, &registration)
            .await
    }

    async fn register(
        &self,
        registration: ExecutableEnvironmentRegistration,
    ) -> Result<ExecutableEnvironmentRegistrationOutcome, ExecutableEnvironmentRegistrationError>
    {
        self.post(EXECUTABLE_ENVIRONMENT_REGISTER_PATH, &registration)
            .await
    }

    async fn withdraw(
        &self,
        withdrawal: ExecutableEnvironmentWithdrawal,
    ) -> Result<ExecutableEnvironmentWithdrawalOutcome, ExecutableEnvironmentRegistrationError>
    {
        self.post(EXECUTABLE_ENVIRONMENT_WITHDRAW_PATH, &withdrawal)
            .await
    }

    async fn set_default_environment(
        &self,
        selection: awaken_environment_contract::DefaultEnvironmentSelection,
    ) -> Result<(), ExecutableEnvironmentRegistrationError> {
        self.post(EXECUTABLE_ENVIRONMENT_SET_DEFAULT_PATH, &selection)
            .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{ExecutableEnvironmentCatalog, LocalExecutableEnvironmentRegistrar};
    use awaken_environment_contract::{EnvItem, EnvironmentConfig, EnvironmentRevision};

    #[tokio::test]
    async fn private_history_route_retains_exact_facts_without_admission_and_rejects_wrong_credentials()
     {
        // T1 authenticated remote history uses the explicit history command,
        // never ordinary register; T2 wrong bearer mutates no catalog fact;
        // T3 normal remote register can later promote the exact retained fact.
        let catalog = Arc::new(ExecutableEnvironmentCatalog::new());
        let router = executable_environment_registration_router(
            Arc::new(LocalExecutableEnvironmentRegistrar::new(catalog.clone())),
            "history-test-token",
        )
        .unwrap();
        let listener = tokio::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
            .await
            .unwrap();
        let endpoint = format!("http://{}", listener.local_addr().unwrap());
        let (stop, stopped) = tokio::sync::oneshot::channel::<()>();
        let server = tokio::spawn(async move {
            axum::serve(listener, router)
                .with_graceful_shutdown(async {
                    let _ = stopped.await;
                })
                .await
                .unwrap();
        });
        let client =
            HttpExecutableEnvironmentRegistrar::new(&endpoint, "history-test-token").unwrap();
        let exact = ExecutableEnvironmentRegistration::new(
            EnvItem {
                id: "http-history".into(),
                revision: EnvironmentRevision(1),
                name: "frozen".into(),
                description: None,
                metadata: Default::default(),
                scope: None,
                config: EnvironmentConfig::SelfHosted,
                sandbox_policy: None,
                created_at: None,
                updated_at: None,
                archived_at: None,
            },
            None,
        );
        client
            .restore_historical_registration(exact.clone())
            .await
            .unwrap();
        client
            .restore_historical_registration(exact.clone())
            .await
            .unwrap();
        assert_eq!(
            catalog.at_revision("http-history", EnvironmentRevision(1)),
            Some(exact.clone()),
            "T1"
        );
        assert!(catalog.current("http-history").is_none(), "T1");
        let unauthorized =
            HttpExecutableEnvironmentRegistrar::new(&endpoint, "wrong-token").unwrap();
        let mut forged = exact.definition.clone();
        forged.revision = EnvironmentRevision(2);
        assert!(
            unauthorized
                .restore_historical_registration(ExecutableEnvironmentRegistration::new(
                    forged, None
                ))
                .await
                .is_err(),
            "T2"
        );
        assert!(
            catalog
                .at_revision("http-history", EnvironmentRevision(2))
                .is_none(),
            "T2"
        );
        assert_eq!(
            client.register(exact.clone()).await.unwrap(),
            ExecutableEnvironmentRegistrationOutcome::RegisteredCurrent,
            "T3"
        );
        assert_eq!(catalog.current("http-history"), Some(exact), "T3");
        stop.send(()).unwrap();
        server.await.unwrap();
    }

    #[tokio::test]
    async fn private_default_environment_route_enforces_monotonicity_auth_and_strict_schema() {
        use awaken_environment_contract::DefaultEnvironmentSelection;

        let catalog = Arc::new(ExecutableEnvironmentCatalog::new());
        let router = executable_environment_registration_router(
            Arc::new(LocalExecutableEnvironmentRegistrar::new(catalog.clone())),
            "default-route-token",
        )
        .unwrap();

        let listener = tokio::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
            .await
            .unwrap();
        let endpoint = format!("http://{}", listener.local_addr().unwrap());
        let (stop, stopped) = tokio::sync::oneshot::channel::<()>();
        let server = tokio::spawn(async move {
            axum::serve(listener, router)
                .with_graceful_shutdown(async {
                    let _ = stopped.await;
                })
                .await
                .unwrap();
        });

        // Strict-schema check over live HTTP: unknown fields are rejected before reaching the registrar.
        let raw_client = awaken_outbound_http::InternalHttpClient::new(REQUEST_TIMEOUT).unwrap();
        let unknown_field_resp = raw_client
            .send(
                &awaken_outbound_http::JsonRequest::post(format!(
                    "{endpoint}{EXECUTABLE_ENVIRONMENT_SET_DEFAULT_PATH}"
                ))
                .bearer("default-route-token")
                .json_body(r#"{"environment_id":"env_forged","revision":9,"unexpected":true}"#),
            )
            .await
            .unwrap();
        assert_eq!(
            unknown_field_resp.status(),
            StatusCode::UNPROCESSABLE_ENTITY,
            "unknown fields must fail closed"
        );
        assert_eq!(
            catalog.default_environment_id(),
            awaken_environment_contract::DEFAULT_ENVIRONMENT_ID
        );

        let client =
            HttpExecutableEnvironmentRegistrar::new(&endpoint, "default-route-token").unwrap();
        let unauthorized =
            HttpExecutableEnvironmentRegistrar::new(&endpoint, "wrong-token").unwrap();

        assert!(
            unauthorized
                .set_default_environment(DefaultEnvironmentSelection {
                    environment_id: "env_forged".into(),
                    revision: EnvironmentRevision(5),
                })
                .await
                .is_err(),
            "wrong bearer must be rejected"
        );
        assert_eq!(
            catalog.default_environment_id(),
            awaken_environment_contract::DEFAULT_ENVIRONMENT_ID
        );

        client
            .set_default_environment(DefaultEnvironmentSelection {
                environment_id: "env_team".into(),
                revision: EnvironmentRevision(2),
            })
            .await
            .unwrap();
        assert_eq!(catalog.default_environment_id(), "env_team");

        // Out-of-order older revision is accepted as a no-op and never regresses state.
        client
            .set_default_environment(DefaultEnvironmentSelection {
                environment_id: "env_default".into(),
                revision: EnvironmentRevision(1),
            })
            .await
            .unwrap();
        assert_eq!(catalog.default_environment_id(), "env_team");

        // Same revision with different target maps to Conflict; invalid selection maps to Invalid.
        assert!(matches!(
            client
                .set_default_environment(DefaultEnvironmentSelection {
                    environment_id: "env_other".into(),
                    revision: EnvironmentRevision(2),
                })
                .await,
            Err(ExecutableEnvironmentRegistrationError::Conflict(_))
        ));
        assert!(matches!(
            client
                .set_default_environment(DefaultEnvironmentSelection {
                    environment_id: "   ".into(),
                    revision: EnvironmentRevision(3),
                })
                .await,
            Err(ExecutableEnvironmentRegistrationError::Invalid(_))
        ));
        assert_eq!(catalog.default_environment_id(), "env_team");

        stop.send(()).unwrap();
        server.await.unwrap();
    }

    #[tokio::test]
    async fn environment_registrar_recovers_from_real_tcp_drop_truncated_200_401_and_503() {
        use awaken_environment_contract::{DefaultEnvironmentSelection, EnvironmentRevision};
        use std::sync::atomic::{AtomicUsize, Ordering};
        use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

        #[derive(Clone, Copy)]
        enum Fault {
            TcpDrop,
            Truncated200,
            UnauthorizedRotate,
            ServiceUnavailable,
            BadRequest,
        }
        struct RotatingTokens {
            reads: AtomicUsize,
            rotate: bool,
        }
        impl ServiceBearerTokenSource for RotatingTokens {
            fn current_token(&self) -> Result<Arc<str>, String> {
                let n = self.reads.fetch_add(1, Ordering::SeqCst);
                if self.rotate && n >= 2 {
                    Ok(Arc::from("rotated-secret"))
                } else {
                    Ok(Arc::from("initial-secret"))
                }
            }
        }
        let ok_body =
            serde_json::to_string(&Some(Ok::<(), ExecutableEnvironmentRegistrationError>(())))
                .unwrap();

        for (fault, expect_ok, expect_hits) in [
            (Fault::TcpDrop, true, 2),
            (Fault::Truncated200, true, 2),
            (Fault::UnauthorizedRotate, true, 2),
            (Fault::ServiceUnavailable, true, 2),
            (Fault::BadRequest, false, 1),
        ] {
            let hits = Arc::new(AtomicUsize::new(0));
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let url = format!("http://{}", listener.local_addr().unwrap());
            let ok_body = ok_body.clone();
            let server = tokio::spawn({
                let hits = hits.clone();
                async move {
                    loop {
                        let Ok((mut socket, _)) = listener.accept().await else {
                            break;
                        };
                        let hits = hits.clone();
                        let ok_body = ok_body.clone();
                        tokio::spawn(async move {
                            let mut buf = vec![0_u8; 8192];
                            let n = socket.read(&mut buf).await.unwrap_or(0);
                            let req = String::from_utf8_lossy(&buf[..n]);
                            let attempt = hits.fetch_add(1, Ordering::SeqCst);
                            match (fault, attempt) {
                                (Fault::TcpDrop, 0) => drop(socket),
                                (Fault::Truncated200, 0) => {
                                    let _ = socket
                                        .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 5\r\nConnection: close\r\n\r\n{\"Ok\"")
                                        .await;
                                }
                                (Fault::UnauthorizedRotate, 0) => {
                                    let _ = socket
                                        .write_all(b"HTTP/1.1 401 Unauthorized\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
                                        .await;
                                }
                                (Fault::UnauthorizedRotate, _) => {
                                    assert!(req.contains("Bearer rotated-secret"));
                                    let resp = format!(
                                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                                        ok_body.len(),
                                        ok_body
                                    );
                                    let _ = socket.write_all(resp.as_bytes()).await;
                                }
                                (Fault::ServiceUnavailable, 0) => {
                                    let _ = socket
                                        .write_all(b"HTTP/1.1 503 Service Unavailable\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
                                        .await;
                                }
                                (Fault::BadRequest, _) => {
                                    let _ = socket
                                        .write_all(b"HTTP/1.1 400 Bad Request\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
                                        .await;
                                }
                                _ => {
                                    let resp = format!(
                                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                                        ok_body.len(),
                                        ok_body
                                    );
                                    let _ = socket.write_all(resp.as_bytes()).await;
                                }
                            }
                        });
                    }
                }
            });
            let tokens = Arc::new(RotatingTokens {
                reads: AtomicUsize::new(0),
                rotate: matches!(fault, Fault::UnauthorizedRotate),
            });
            let client =
                HttpExecutableEnvironmentRegistrar::with_token_source(url, tokens).unwrap();
            let result = client
                .set_default_environment(DefaultEnvironmentSelection {
                    environment_id: "env_team".into(),
                    revision: EnvironmentRevision(2),
                })
                .await;
            assert_eq!(result.is_ok(), expect_ok);
            assert_eq!(hits.load(Ordering::SeqCst), expect_hits);
            server.abort();
        }
    }
}
