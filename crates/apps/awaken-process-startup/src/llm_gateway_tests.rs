// @formal surface exclude=test_only
// @formal owner crates/apps/awaken-process-startup/src/llm_gateway.rs
// @formal reason: End-to-end integration test over the real AllInOne router, Catalog, Vault, IAM,
// @formal reason: GenaiExecutor, and a local loopback HTTP provider server; owns no production logic.
//! Full-stack AllInOne integration tests for the stateless LLM Gateway.

use std::time::Duration;

use awaken_agent_contract::RedactedString;
use awaken_credential_contract::CredentialSourceId;
use awaken_credential_vault::{CredentialKind, CredentialSource, CredentialStatus, SecretRef};
use awaken_model_catalog::{
    ApiDialect, BrokeredCatalogProjection, BrokeredModelProjection, DiscoveredModel, Offering,
    OfferingSource, OfferingStatus, ProtocolEndpoint, ProtocolEndpointId, Provider, ProviderId,
};
use axum::Router;
use axum::body::Body;
use axum::http::{HeaderMap, HeaderValue, Method, Request, StatusCode};
use axum::routing::post;
use bytes::Bytes;
use http_body_util::BodyExt as _;
use serde_json::{Value, json};
use tower::ServiceExt as _;

use crate::config::Role;
use crate::hosted_model_publication::PublicationModelSupply;
use crate::local_process_stores::in_memory_process_stores;
use crate::runtime_process_router::prepare_runtime_routers;

async fn spawn_real_mock_provider() -> (String, tokio::task::JoinHandle<()>) {
    let app = Router::new()
        .route(
            "/v1/messages",
            post(|headers: HeaderMap, body: Bytes| async move {
                let api_key = headers
                    .get("x-api-key")
                    .and_then(|v| v.to_str().ok())
                    .unwrap_or("");
                assert!(
                    api_key.starts_with("sk-ant-vault-"),
                    "expected materialized Vault Anthropic key, got `{api_key}`"
                );
                assert!(
                    headers.get("authorization").is_none(),
                    "caller Authorization header must never reach Anthropic upstream"
                );
                let parsed: Value = serde_json::from_slice(&body).unwrap();
                let stream = parsed
                    .get("stream")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                if stream {
                    let sse = concat!(
                        "event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"id\":\"msg_sse\",\"type\":\"message\",\"role\":\"assistant\",\"content\":[],\"model\":\"claude-sonnet-4-5\",\"usage\":{\"input_tokens\":12,\"output_tokens\":0}}}\n\n",
                        "event: content_block_start\ndata: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"text\",\"text\":\"\"}}\n\n",
                        "event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"sse-ok\"}}\n\n",
                        "event: content_block_stop\ndata: {\"type\":\"content_block_stop\",\"index\":0}\n\n",
                        "event: message_delta\ndata: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"end_turn\"},\"usage\":{\"output_tokens\":4}}\n\n",
                        "event: message_stop\ndata: {\"type\":\"message_stop\"}\n\n"
                    );
                    let mut resp = axum::response::Response::new(Body::from(sse));
                    resp.headers_mut().insert(
                        axum::http::header::CONTENT_TYPE,
                        HeaderValue::from_static("text/event-stream; charset=utf-8"),
                    );
                    return resp;
                }
                let reply_text = format!("anthropic-reply:key={api_key}");
                axum::response::IntoResponse::into_response(axum::Json(json!({
                    "id": "msg_real_chain",
                    "type": "message",
                    "role": "assistant",
                    "model": parsed["model"],
                    "content": [{ "type": "text", "text": reply_text }],
                    "stop_reason": "end_turn",
                    "usage": { "input_tokens": 11, "output_tokens": 5 }
                })))
            }),
        )
        .route(
            "/v1/messages/count_tokens",
            post(|headers: HeaderMap, _body: Bytes| async move {
                let api_key = headers
                    .get("x-api-key")
                    .and_then(|v| v.to_str().ok())
                    .unwrap_or("");
                assert!(api_key.starts_with("sk-ant-vault-"));
                axum::Json(json!({ "input_tokens": 37 }))
            }),
        )
        .route(
            "/v1/chat/completions",
            post(|headers: HeaderMap, body: Bytes| async move {
                let auth = headers
                    .get("authorization")
                    .and_then(|v| v.to_str().ok())
                    .unwrap_or("");
                assert!(
                    auth.starts_with("Bearer sk-oai-vault-"),
                    "expected materialized Vault OpenAI bearer, got `{auth}`"
                );
                assert!(
                    headers.get("x-api-key").is_none(),
                    "caller x-api-key must never reach OpenAI upstream"
                );
                let parsed: Value = serde_json::from_slice(&body).unwrap();
                let stream = parsed
                    .get("stream")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                if stream {
                    let sse = concat!(
                        "data: {\"id\":\"chatcmpl-sse\",\"object\":\"chat.completion.chunk\",\"created\":1700000000,\"model\":\"gpt-4.1\",\"choices\":[{\"index\":0,\"delta\":{\"role\":\"assistant\",\"content\":\"oai-sse-ok\"},\"finish_reason\":null}]}\n\n",
                        "data: {\"id\":\"chatcmpl-sse\",\"object\":\"chat.completion.chunk\",\"created\":1700000000,\"model\":\"gpt-4.1\",\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}]}\n\n",
                        "data: [DONE]\n\n"
                    );
                    let mut resp = axum::response::Response::new(Body::from(sse));
                    resp.headers_mut().insert(
                        axum::http::header::CONTENT_TYPE,
                        HeaderValue::from_static("text/event-stream; charset=utf-8"),
                    );
                    return resp;
                }
                let reply_text = format!("openai-reply:auth={auth}");
                axum::response::IntoResponse::into_response(axum::Json(json!({
                    "id": "chatcmpl-real-chain",
                    "object": "chat.completion",
                    "created": 1700000000,
                    "model": parsed["model"],
                    "choices": [{
                        "index": 0,
                        "message": { "role": "assistant", "content": reply_text },
                        "finish_reason": "stop"
                    }],
                    "usage": { "prompt_tokens": 9, "completion_tokens": 6, "total_tokens": 15 }
                })))
            }),
        )
        .route(
            "/v1/responses",
            post(|headers: HeaderMap, body: Bytes| async move {
                let auth = headers
                    .get("authorization")
                    .and_then(|v| v.to_str().ok())
                    .unwrap_or("");
                assert!(auth.starts_with("Bearer sk-oai-vault-"));
                let parsed: Value = serde_json::from_slice(&body).unwrap();
                axum::Json(json!({
                    "id": "resp_real_chain",
                    "object": "response",
                    "created_at": 1700000000,
                    "status": "completed",
                    "model": parsed["model"],
                    "output": [{
                        "id": "msg_1",
                        "type": "message",
                        "status": "completed",
                        "role": "assistant",
                        "content": [{ "type": "output_text", "text": "responses-ok", "annotations": [] }]
                    }],
                    "usage": { "input_tokens": 8, "output_tokens": 3, "total_tokens": 11 }
                }))
            }),
        );

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind local mock provider");
    let addr = listener.local_addr().unwrap();
    let handle = tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    (format!("http://{addr}/v1"), handle)
}

async fn seed_catalog_and_credentials(
    stores: &crate::ProcessStores,
    provider_base_url: &str,
) -> CredentialSource {
    let control = stores.control.as_ref().expect("AllInOne control stores");

    // Providers
    control
        .catalog
        .put_provider(Provider {
            id: ProviderId("anthropic".into()),
            slug: "anthropic".into(),
            display_name: "Anthropic".into(),
            version: 1,
        })
        .await
        .unwrap();
    control
        .catalog
        .put_provider(Provider {
            id: ProviderId("openai".into()),
            slug: "openai".into(),
            display_name: "OpenAI".into(),
            version: 1,
        })
        .await
        .unwrap();

    // Endpoints pointing to our local loopback mock provider (canonical `/v1/` base URL)
    let v1_base_url = format!("{provider_base_url}/");
    control
        .catalog
        .put_endpoint(ProtocolEndpoint {
            workspace_id: None,
            id: ProtocolEndpointId("ep_anthropic".into()),
            provider_id: ProviderId("anthropic".into()),
            dialect: ApiDialect::AnthropicMessages,
            base_url: Some(v1_base_url.clone()),
            timeout_secs: 30,
            display_name: "Anthropic Local Mock".into(),
            version: 1,
        })
        .await
        .unwrap();
    control
        .catalog
        .put_endpoint(ProtocolEndpoint {
            workspace_id: None,
            id: ProtocolEndpointId("ep_openai_chat".into()),
            provider_id: ProviderId("openai".into()),
            dialect: ApiDialect::OpenAiChat,
            base_url: Some(v1_base_url.clone()),
            timeout_secs: 30,
            display_name: "OpenAI Chat Local Mock".into(),
            version: 1,
        })
        .await
        .unwrap();
    control
        .catalog
        .put_endpoint(ProtocolEndpoint {
            workspace_id: None,
            id: ProtocolEndpointId("ep_openai_responses".into()),
            provider_id: ProviderId("openai".into()),
            dialect: ApiDialect::OpenAiResponses,
            base_url: Some(v1_base_url),
            timeout_secs: 30,
            display_name: "OpenAI Responses Local Mock".into(),
            version: 1,
        })
        .await
        .unwrap();

    // Offerings: active Anthropic, active OpenAI Chat, active OpenAI Responses
    for offering in [
        Offering {
            model_id: "claude-sonnet-4-5".into(),
            provider_id: ProviderId("anthropic".into()),
            protocol_endpoint_id: ProtocolEndpointId("ep_anthropic".into()),
            dialect: ApiDialect::AnthropicMessages,
            upstream_model: Some("claude-sonnet-4-5-upstream".into()),
            source: OfferingSource::Manual,
            status: OfferingStatus::Active,
            last_seen_at_unix_ms: Some(1_700_000_000_000),
        },
        Offering {
            model_id: "gpt-4.1".into(),
            provider_id: ProviderId("openai".into()),
            protocol_endpoint_id: ProtocolEndpointId("ep_openai_chat".into()),
            dialect: ApiDialect::OpenAiChat,
            upstream_model: Some("gpt-4.1-upstream".into()),
            source: OfferingSource::Manual,
            status: OfferingStatus::Active,
            last_seen_at_unix_ms: Some(1_700_000_000_000),
        },
        Offering {
            model_id: "gpt-5".into(),
            provider_id: ProviderId("openai".into()),
            protocol_endpoint_id: ProtocolEndpointId("ep_openai_responses".into()),
            dialect: ApiDialect::OpenAiResponses,
            upstream_model: Some("gpt-5-upstream".into()),
            source: OfferingSource::Manual,
            status: OfferingStatus::Active,
            last_seen_at_unix_ms: Some(1_700_000_000_000),
        },
    ] {
        control.catalog.put_offering(offering).await.unwrap();
    }
    // Seed a discovered-then-retired offering (`OfferingStatus::Unavailable`) via reconcile_discovered_models.
    let ep_oai_chat = ProtocolEndpointId("ep_openai_chat".into());
    control
        .catalog
        .reconcile_discovered_models(
            &ep_oai_chat,
            vec![DiscoveredModel {
                model_id: "retired-model".into(),
                upstream_model: None,
            }],
            1_700_000_000_000,
        )
        .await
        .unwrap();
    control
        .catalog
        .reconcile_discovered_models(&ep_oai_chat, vec![], 1_700_000_001_000)
        .await
        .unwrap();
    // Seed a brokered-only offering (`OfferingSource::Brokered`) via reconcile_brokered_projection.
    control
        .catalog
        .reconcile_brokered_projection(BrokeredCatalogProjection {
            broker_id: "awaken-cloud".into(),
            control_base_url: "https://cloud.awaken.invalid".into(),
            models: vec![BrokeredModelProjection {
                provider_id: "openai".into(),
                model_id: "cloud-brokered-only".into(),
                dialect: ApiDialect::OpenAiChat,
                context_window: Some(128_000),
                max_output_tokens: Some(16_384),
                publication_revision: 1,
            }],
            observed_at_unix_ms: 1_700_000_000_000,
        })
        .await
        .unwrap();

    // Secrets & per-workspace credentials:
    // ws_a has BOTH Anthropic and OpenAI keys.
    // ws_b has ONLY an OpenAI key (no Anthropic key).
    control
        .secrets
        .put(
            &SecretRef("sec_ant_a".into()),
            RedactedString::new("sk-ant-vault-ws-a"),
        )
        .await
        .unwrap();
    control
        .secrets
        .put(
            &SecretRef("sec_oai_a".into()),
            RedactedString::new("sk-oai-vault-ws-a"),
        )
        .await
        .unwrap();
    control
        .secrets
        .put(
            &SecretRef("sec_oai_b".into()),
            RedactedString::new("sk-oai-vault-ws-b"),
        )
        .await
        .unwrap();

    let make_cred = |id: &str, ws: &str, provider: &str, secret_ref: &str| CredentialSource {
        id: CredentialSourceId(id.into()),
        replacement_of: None,
        workspace_id: ws.into(),
        kind: CredentialKind::Vault,
        descriptor: None,
        provider_id: Some(provider.into()),
        protocol_endpoint_id: None,
        env_key: None,
        material_ref: Some(SecretRef(secret_ref.into())),
        auxiliary_material_refs: Default::default(),
        oauth_command: None,
        worker_local_binding: None,
        status: CredentialStatus::Active,
        version: 1,
    };

    control
        .credentials
        .put(make_cred("cred_ant_a", "ws_a", "anthropic", "sec_ant_a"))
        .await
        .unwrap();
    control
        .credentials
        .put(make_cred("cred_oai_a", "ws_a", "openai", "sec_oai_a"))
        .await
        .unwrap();
    let ws_b_oai = make_cred("cred_oai_b", "ws_b", "openai", "sec_oai_b");
    control.credentials.put(ws_b_oai.clone()).await.unwrap();
    ws_b_oai
}

async fn send_json(app: &Router, req: Request<Body>) -> (StatusCode, HeaderMap, Value) {
    let resp = app.clone().oneshot(req).await.unwrap();
    let status = resp.status();
    let headers = resp.headers().clone();
    let bytes = resp.into_body().collect().await.unwrap().to_bytes();
    let json = serde_json::from_slice(&bytes)
        .unwrap_or_else(|_| json!({ "raw": String::from_utf8_lossy(&bytes) }));
    (status, headers, json)
}

async fn send_text(app: &Router, req: Request<Body>) -> (StatusCode, HeaderMap, String) {
    let resp = app.clone().oneshot(req).await.unwrap();
    let status = resp.status();
    let headers = resp.headers().clone();
    let bytes = resp.into_body().collect().await.unwrap().to_bytes();
    (status, headers, String::from_utf8_lossy(&bytes).to_string())
}

#[test]
fn allinone_real_chain_passthrough_cross_dialect_multitenancy_vault_revocation_and_authz() {
    awaken_service_lifecycle::run_composed_async_test(|| async {
        let (provider_base_url, mock_server) = spawn_real_mock_provider().await;
        let stores = in_memory_process_stores().await;
        let credentials_repo = stores
            .control
            .as_ref()
            .expect("control stores")
            .credentials
            .clone();
        let mut ws_b_oai_cred = seed_catalog_and_credentials(&stores, &provider_base_url).await;

        let iam_dir = tempfile::tempdir().expect("iam tempdir");
        let iam = awaken_control::embedded_iam(iam_dir.path(), stores.clock.clone())
            .expect("init embedded IAM");

        let ws_a_admin = iam
            .mint_service_token(awaken_control::TokenSpec {
                token_id: "tok_ws_a_admin".into(),
                service_id: "svc_ws_a_admin".into(),
                workspace_id: "ws_a".into(),
                role: "workspace_admin".into(),
                created_at: None,
                expires_at: None,
            })
            .expect("mint ws_a admin key");
        let ws_a_ro = iam
            .mint_service_token(awaken_control::TokenSpec {
                token_id: "tok_ws_a_ro".into(),
                service_id: "svc_ws_a_ro".into(),
                workspace_id: "ws_a".into(),
                role: "workspace_restricted_developer".into(),
                created_at: None,
                expires_at: None,
            })
            .expect("mint ws_a read-only key");
        let ws_a_revoked = iam
            .mint_service_token(awaken_control::TokenSpec {
                token_id: "tok_ws_a_revoked".into(),
                service_id: "svc_ws_a_revoked".into(),
                workspace_id: "ws_a".into(),
                role: "workspace_admin".into(),
                created_at: None,
                expires_at: None,
            })
            .expect("mint ws_a revoked key");
        let ws_b_admin = iam
            .mint_service_token(awaken_control::TokenSpec {
                token_id: "tok_ws_b_admin".into(),
                service_id: "svc_ws_b_admin".into(),
                workspace_id: "ws_b".into(),
                role: "workspace_admin".into(),
                created_at: None,
                expires_at: None,
            })
            .expect("mint ws_b admin key");

        let mut process = crate::exact_host_model::registered_test_process_options(&stores);
        process.role = Role::AllInOne;
        let routers = prepare_runtime_routers(
            stores,
            Some(iam),
            None,
            None,
            PublicationModelSupply::PublishedProviders,
            process,
        )
        .await
        .expect("assemble secured AllInOne router");
        let app = routers.public_router.clone();

        // Revoke `tok_ws_a_revoked` through the real IAM HTTP management route.
        let (revoke_status, _, revoke_body) = send_json(
            &app,
            Request::builder()
                .method(Method::DELETE)
                .uri("/v1/config/iam/tokens/tok_ws_a_revoked")
                .header("authorization", format!("Bearer {ws_a_admin}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await;
        assert_eq!(
            revoke_status,
            StatusCode::OK,
            "revoke ws_a token via HTTP route: {revoke_body}"
        );

        // ── M1: Multi-tenant GET /v1/openai/models & /openai/v1/models isolation ──
        let (status, _, body) = send_json(
            &app,
            Request::builder()
                .method(Method::GET)
                .uri("/v1/openai/models")
                .header("authorization", format!("Bearer {ws_a_admin}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "M1 ws_a list_models: {body}");
        let ws_a_ids: Vec<&str> = body["data"]
            .as_array()
            .unwrap()
            .iter()
            .map(|m| m["id"].as_str().unwrap())
            .collect();
        assert!(
            ws_a_ids.contains(&"claude-sonnet-4-5"),
            "ws_a sees Anthropic"
        );
        assert!(ws_a_ids.contains(&"gpt-4.1"), "ws_a sees OpenAI chat");
        assert!(ws_a_ids.contains(&"gpt-5"), "ws_a sees OpenAI responses");
        assert!(!ws_a_ids.contains(&"retired-model"), "unavailable excluded");
        assert!(
            !ws_a_ids.contains(&"cloud-brokered-only"),
            "disabled brokered model excluded"
        );

        let (status, _, body) = send_json(
            &app,
            Request::builder()
                .method(Method::GET)
                .uri("/openai/v1/models")
                .header("x-api-key", &ws_b_admin)
                .body(Body::empty())
                .unwrap(),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "M1 ws_b list_models via /openai/v1");
        let ws_b_ids: Vec<&str> = body["data"]
            .as_array()
            .unwrap()
            .iter()
            .map(|m| m["id"].as_str().unwrap())
            .collect();
        assert!(ws_b_ids.contains(&"gpt-4.1"));
        assert!(ws_b_ids.contains(&"gpt-5"));
        assert!(
            !ws_b_ids.contains(&"claude-sonnet-4-5"),
            "ws_b has no Anthropic credential and must not see claude-sonnet-4-5"
        );

        // ── M2: Same-dialect Anthropic passthrough (non-streaming + SSE + count_tokens) ──
        let (status, headers, body) = send_json(
            &app,
            Request::builder()
                .method(Method::POST)
                .uri("/v1/messages")
                .header("x-api-key", &ws_a_admin)
                .body(Body::from(
                    serde_json::to_vec(&json!({
                        "model": "claude-sonnet-4-5",
                        "max_tokens": 64,
                        "messages": [{ "role": "user", "content": "hello" }]
                    }))
                    .unwrap(),
                ))
                .unwrap(),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "M2 Anthropic non-streaming: {body}");
        assert!(headers.contains_key("request-id"));
        assert_eq!(
            body["content"][0]["text"],
            "anthropic-reply:key=sk-ant-vault-ws-a"
        );

        let (status, headers, sse_text) = send_text(
            &app,
            Request::builder()
                .method(Method::POST)
                .uri("/v1/messages")
                .header("authorization", format!("Bearer {ws_a_admin}"))
                .body(Body::from(
                    serde_json::to_vec(&json!({
                        "model": "claude-sonnet-4-5",
                        "max_tokens": 64,
                        "stream": true,
                        "messages": [{ "role": "user", "content": "stream" }]
                    }))
                    .unwrap(),
                ))
                .unwrap(),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "M2 Anthropic SSE");
        assert!(
            headers
                .get("content-type")
                .unwrap()
                .to_str()
                .unwrap()
                .starts_with("text/event-stream")
        );
        assert!(sse_text.contains("sse-ok"));

        let (status, _, body) = send_json(
            &app,
            Request::builder()
                .method(Method::POST)
                .uri("/v1/messages/count_tokens")
                .header("x-api-key", &ws_a_admin)
                .body(Body::from(
                    serde_json::to_vec(&json!({
                        "model": "claude-sonnet-4-5",
                        "messages": [{ "role": "user", "content": "count" }]
                    }))
                    .unwrap(),
                ))
                .unwrap(),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "M2 count_tokens: {body}");
        assert_eq!(body["input_tokens"], 37);

        // ── M3: Same-dialect OpenAI passthrough (/v1/openai/*, /openai/v1/*, /v1/responses) ──
        let (status, _, body) = send_json(
            &app,
            Request::builder()
                .method(Method::POST)
                .uri("/openai/v1/chat/completions")
                .header("authorization", format!("Bearer {ws_b_admin}"))
                .body(Body::from(
                    serde_json::to_vec(&json!({
                        "model": "gpt-4.1",
                        "messages": [{ "role": "user", "content": "hi from ws_b" }]
                    }))
                    .unwrap(),
                ))
                .unwrap(),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "M3 ws_b OpenAI passthrough: {body}");
        assert_eq!(
            body["choices"][0]["message"]["content"],
            "openai-reply:auth=Bearer sk-oai-vault-ws-b"
        );

        let (status, _, body) = send_json(
            &app,
            Request::builder()
                .method(Method::POST)
                .uri("/v1/responses")
                .header("authorization", format!("Bearer {ws_a_admin}"))
                .body(Body::from(
                    serde_json::to_vec(&json!({
                        "model": "gpt-5",
                        "input": "hello responses"
                    }))
                    .unwrap(),
                ))
                .unwrap(),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "M3 Responses passthrough: {body}");
        assert_eq!(body["output"][0]["content"][0]["text"], "responses-ok");

        // ── M4: Real Cross-Dialect Translation via LlmExecutorBridge -> GenaiExecutor ──
        let (status, _, body) = send_json(
            &app,
            Request::builder()
                .method(Method::POST)
                .uri("/v1/messages")
                .header("x-api-key", &ws_a_admin)
                .body(Body::from(
                    serde_json::to_vec(&json!({
                        "model": "gpt-4.1",
                        "max_tokens": 64,
                        "messages": [{ "role": "user", "content": "cross dialect ant->oai" }]
                    }))
                    .unwrap(),
                ))
                .unwrap(),
        )
        .await;
        assert_eq!(
            status,
            StatusCode::OK,
            "M4 real cross-dialect Anthropic -> OpenAI via GenaiExecutor: {body}"
        );
        assert_eq!(body["type"], "message");
        assert_eq!(
            body["content"][0]["text"],
            "openai-reply:auth=Bearer sk-oai-vault-ws-a"
        );

        let (status, _, body) = send_json(
            &app,
            Request::builder()
                .method(Method::POST)
                .uri("/v1/openai/chat/completions")
                .header("authorization", format!("Bearer {ws_a_admin}"))
                .body(Body::from(
                    serde_json::to_vec(&json!({
                        "model": "claude-sonnet-4-5",
                        "messages": [{ "role": "user", "content": "cross dialect oai->ant" }]
                    }))
                    .unwrap(),
                ))
                .unwrap(),
        )
        .await;
        assert_eq!(
            status,
            StatusCode::OK,
            "M4 real cross-dialect OpenAI -> Anthropic via GenaiExecutor: {body}"
        );
        assert_eq!(body["object"], "chat.completion");
        assert_eq!(
            body["choices"][0]["message"]["content"],
            "anthropic-reply:key=sk-ant-vault-ws-a"
        );

        // ── M5: Vault credential disablement immediately fails closed ──
        ws_b_oai_cred.status = CredentialStatus::Disabled;
        ws_b_oai_cred.version += 1;
        credentials_repo.put(ws_b_oai_cred).await.unwrap();

        let (status, _, _) = send_json(
            &app,
            Request::builder()
                .method(Method::POST)
                .uri("/v1/openai/chat/completions")
                .header("authorization", format!("Bearer {ws_b_admin}"))
                .body(Body::from(
                    serde_json::to_vec(&json!({
                        "model": "gpt-4.1",
                        "messages": [{ "role": "user", "content": "should fail" }]
                    }))
                    .unwrap(),
                ))
                .unwrap(),
        )
        .await;
        assert_eq!(
            status,
            StatusCode::SERVICE_UNAVAILABLE,
            "M5 disabled Vault credential must fail closed immediately"
        );

        let (status, _, body) = send_json(
            &app,
            Request::builder()
                .method(Method::GET)
                .uri("/v1/openai/models")
                .header("authorization", format!("Bearer {ws_b_admin}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert!(
            body["data"].as_array().unwrap().is_empty(),
            "M5 disabled credential removes models from ws_b list"
        );

        // ── M6: Full AuthN / AuthZ negative control matrix on real AllInOne router ──
        for (method, path) in [
            (Method::POST, "/v1/messages"),
            (Method::POST, "/v1/openai/chat/completions"),
            (Method::POST, "/openai/v1/chat/completions"),
            (Method::GET, "/v1/openai/models"),
        ] {
            let (status, _, _) = send_json(
                &app,
                Request::builder()
                    .method(method)
                    .uri(path)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await;
            assert_eq!(status, StatusCode::UNAUTHORIZED, "M6 missing key {path}");
        }

        // Revoked key -> 401
        let (status, _, _) = send_json(
            &app,
            Request::builder()
                .method(Method::POST)
                .uri("/v1/messages")
                .header("x-api-key", &ws_a_revoked)
                .body(Body::from(r#"{"model":"claude-sonnet-4-5","max_tokens":8,"messages":[{"role":"user","content":"hi"}]}"#))
                .unwrap(),
        )
        .await;
        assert_eq!(status, StatusCode::UNAUTHORIZED, "M6 revoked key");

        // Malformed Authorization header NEVER falls back to valid x-api-key -> 401
        let (status, _, _) = send_json(
            &app,
            Request::builder()
                .method(Method::POST)
                .uri("/v1/messages")
                .header("authorization", "Basic malformed-never-fallback")
                .header("x-api-key", &ws_a_admin)
                .body(Body::from(r#"{"model":"claude-sonnet-4-5","max_tokens":8,"messages":[{"role":"user","content":"hi"}]}"#))
                .unwrap(),
        )
        .await;
        assert_eq!(
            status,
            StatusCode::UNAUTHORIZED,
            "M6 malformed Authorization must never fall back to x-api-key"
        );

        // Read-only key: GET models 200, POST inference 403
        let (status, _, _) = send_json(
            &app,
            Request::builder()
                .method(Method::GET)
                .uri("/v1/openai/models")
                .header("x-api-key", &ws_a_ro)
                .body(Body::empty())
                .unwrap(),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "M6 read-only GET models");
        for path in [
            "/v1/messages",
            "/v1/openai/chat/completions",
            "/openai/v1/chat/completions",
        ] {
            let (status, _, _) = send_json(
                &app,
                Request::builder()
                    .method(Method::POST)
                    .uri(path)
                    .header("x-api-key", &ws_a_ro)
                    .body(Body::from(
                        r#"{"model":"gpt-4.1","messages":[{"role":"user","content":"hi"}]}"#,
                    ))
                    .unwrap(),
            )
            .await;
            assert_eq!(status, StatusCode::FORBIDDEN, "M6 read-only POST {path}");
        }

        // Cross-workspace addressing -> 403
        let (status, _, _) = send_json(
            &app,
            Request::builder()
                .method(Method::POST)
                .uri("/v1/workspaces/ws_a/messages")
                .header("authorization", format!("Bearer {ws_b_admin}"))
                .body(Body::from(r#"{"model":"claude-sonnet-4-5","max_tokens":8,"messages":[{"role":"user","content":"hi"}]}"#))
                .unwrap(),
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN, "M6 cross-workspace POST");

        // Browser application-access / client token shape -> 401
        let (status, _, _) = send_json(
            &app,
            Request::builder()
                .method(Method::POST)
                .uri("/v1/messages")
                .header("authorization", "Bearer aw_app_browser_client_token_example")
                .body(Body::from(r#"{"model":"claude-sonnet-4-5","max_tokens":8,"messages":[{"role":"user","content":"hi"}]}"#))
                .unwrap(),
        )
        .await;
        assert_eq!(
            status,
            StatusCode::UNAUTHORIZED,
            "M6 browser client token rejected on LLM gateway"
        );

        // Non-LLM ACP selector -> 400
        let (status, _, body) = send_json(
            &app,
            Request::builder()
                .method(Method::POST)
                .uri("/v1/messages")
                .header("x-api-key", &ws_a_admin)
                .body(Body::from(r#"{"model":"executor=acp:agy","max_tokens":8,"messages":[{"role":"user","content":"hi"}]}"#))
                .unwrap(),
        )
        .await;
        assert_eq!(
            status,
            StatusCode::BAD_REQUEST,
            "M6 ACP selector 400: {body}"
        );

        routers
            .service_lifecycle
            .shutdown(Duration::from_secs(5))
            .await
            .expect("shutdown AllInOne lifecycle");
        mock_server.abort();
    });
}

#[test]
fn catalog_gateway_resolver_sets_allow_private_http_only_when_cloud_models_disabled() {
    awaken_service_lifecycle::run_composed_async_test(|| async {
        use awaken_protocol_llm_gateway::{
            InboundDialect, LlmGatewayTargetResolver, join_upstream_path, validate_upstream_target,
        };
        use std::sync::Arc;

        let stores = in_memory_process_stores().await;
        let control = stores.control.as_ref().expect("AllInOne control stores");

        control
            .catalog
            .put_provider(Provider {
                id: ProviderId("vllm".into()),
                slug: "vllm".into(),
                display_name: "Self-Hosted vLLM".into(),
                version: 1,
            })
            .await
            .unwrap();
        control
            .secrets
            .put(
                &SecretRef("sec_vllm".into()),
                RedactedString::new("sk-vllm-local-key"),
            )
            .await
            .unwrap();
        control
            .credentials
            .put(CredentialSource {
                id: CredentialSourceId("cred_vllm".into()),
                replacement_of: None,
                workspace_id: "ws_local".into(),
                kind: CredentialKind::Vault,
                descriptor: None,
                provider_id: Some("vllm".into()),
                protocol_endpoint_id: None,
                env_key: None,
                material_ref: Some(SecretRef("sec_vllm".into())),
                auxiliary_material_refs: Default::default(),
                oauth_command: None,
                worker_local_binding: None,
                status: CredentialStatus::Active,
                version: 1,
            })
            .await
            .unwrap();

        let cases = [
            (
                "ep_lan_10",
                "qwen-lan-10",
                "http://10.0.10.16:18080/v1",
                true,
            ),
            (
                "ep_docker_172",
                "qwen-docker-172",
                "http://172.30.0.1:18080/v1",
                true,
            ),
            (
                "ep_lab_http",
                "qwen-lab-http",
                "http://1.1.1.16:18080/v1",
                true,
            ),
            (
                "ep_metadata",
                "qwen-metadata",
                "http://169.254.169.254/latest/meta-data",
                false,
            ),
        ];

        for (ep_id, model_id, base_url, _) in cases {
            control
                .catalog
                .put_endpoint(ProtocolEndpoint {
                    workspace_id: Some("ws_local".into()),
                    id: ProtocolEndpointId(ep_id.into()),
                    provider_id: ProviderId("vllm".into()),
                    dialect: ApiDialect::OpenAiChat,
                    base_url: Some(base_url.into()),
                    timeout_secs: 30,
                    display_name: ep_id.into(),
                    version: 1,
                })
                .await
                .unwrap();
            control
                .catalog
                .put_offering(Offering {
                    model_id: model_id.into(),
                    provider_id: ProviderId("vllm".into()),
                    protocol_endpoint_id: ProtocolEndpointId(ep_id.into()),
                    dialect: ApiDialect::OpenAiChat,
                    upstream_model: Some(model_id.into()),
                    source: OfferingSource::Manual,
                    status: OfferingStatus::Active,
                    last_seen_at_unix_ms: Some(1_700_000_000_000),
                })
                .await
                .unwrap();
        }

        let pub_resolver = Arc::new(
            awaken_control::model_publication::CatalogModelPublicationResolver::from_repo(
                control.catalog.clone(),
                control.credentials.clone(),
                stores.clock.clone(),
            )
            .with_direct_provider_credential_execution(
                awaken_agent_contract::credential::CredentialExecutionPolicy::self_hosted_provider(
                ),
                (
                    awaken_credential_contract::CredentialRealizationProfile::self_hosted_native()
                        .inference_holder,
                    awaken_credential_contract::CredentialRealizationProfile::self_hosted_acp()
                        .inference_holder,
                ),
            ),
        );
        let authority = Arc::new(awaken_credential_vault::VaultLocalMaterialAuthority::new(
            control.credentials.clone(),
            control.secrets.clone(),
            stores.clock.clone(),
        ));

        let local_resolver = super::CatalogLlmGatewayTargetResolver::new(
            control.catalog.clone(),
            control.credentials.clone(),
            pub_resolver.clone(),
            Some(authority.clone()),
            None,
            false,
        );
        let cloud_resolver = super::CatalogLlmGatewayTargetResolver::new(
            control.catalog.clone(),
            control.credentials.clone(),
            pub_resolver,
            Some(authority),
            None,
            true,
        );

        for (_, model_id, _, expected_allowed_in_local) in cases {
            let local_target = local_resolver
                .resolve_target("ws_local", model_id, InboundDialect::OpenAiChat)
                .await
                .expect("resolve target in local mode");
            let local_ep = local_target.passthrough.expect("passthrough endpoint");
            assert!(
                local_ep.allow_private_http,
                "cloud_models_enabled=false must set allow_private_http=true for {model_id}"
            );
            let local_url = join_upstream_path(&local_ep.base_url, "/v1/chat/completions");
            let local_result = validate_upstream_target(
                &local_url,
                local_ep.allow_loopback,
                local_ep.allow_private_http,
            );
            assert_eq!(
                local_result.is_ok(),
                expected_allowed_in_local,
                "local mode validation mismatch for {local_url}: {local_result:?}"
            );

            let cloud_target = cloud_resolver
                .resolve_target("ws_local", model_id, InboundDialect::OpenAiChat)
                .await
                .expect("resolve target in cloud mode");
            let cloud_ep = cloud_target.passthrough.expect("passthrough endpoint");
            assert!(
                !cloud_ep.allow_private_http,
                "cloud_models_enabled=true must keep allow_private_http=false for {model_id}"
            );
            let cloud_url = join_upstream_path(&cloud_ep.base_url, "/v1/chat/completions");
            assert!(
                validate_upstream_target(
                    &cloud_url,
                    cloud_ep.allow_loopback,
                    cloud_ep.allow_private_http,
                )
                .is_err(),
                "cloud mode must reject private/non-HTTPS target {cloud_url}"
            );
        }
    });
}
