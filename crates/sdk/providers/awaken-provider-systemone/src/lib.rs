// @formal surface obligation=llm.inference_budget_requires_positive_response_before_actual_watchdog
// @formal reason: Outbound System One /v1/systemone HTTP transport enforcing bounded request timeouts, bearer token redaction in Debug, and strict unit-interval probability validation.
//! System One decision-model provider (`POST /v1/systemone`).
//!
//! Speaks the de-facto System One HTTP protocol implemented by TypeSafe AI
//! (`jev-*`), NVIDIA Nemotron 3.5 Decision (vLLM / SGLang / NIM), OpenRouter
//! Decisions, and Microsoft-Decision-1. Evaluates one structured `state`
//! against parallel typed questions (`noul`, `choice`, `score`) in a single
//! non-autoregressive forward pass and returns calibrated probabilities.

#![forbid(unsafe_code)]

use std::collections::BTreeMap;
use std::time::Duration;

use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use serde_json::Value;

/// Failure returned by a [`DecisionExecutor`].
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum DecisionError {
    #[error("invalid decision request: {0}")]
    InvalidRequest(String),
    #[error("decision endpoint timed out after {0}ms")]
    Timeout(u64),
    #[error("decision transport failed: {0}")]
    Transport(String),
    #[error("decision endpoint returned HTTP {status}: {body}")]
    HttpStatus { status: u16, body: String },
    #[error("invalid decision response: {0}")]
    InvalidResponse(String),
}

/// Optional explicit true/false criteria for a `noul` (boolean probability) question.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NoulCriteria {
    #[serde(rename = "true")]
    pub when_true: String,
    #[serde(rename = "false")]
    pub when_false: String,
}

/// One typed question sent in a `/v1/systemone` request.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum DecisionQuestion {
    /// Yes/No calibrated probability (`0.0..=1.0`).
    Noul {
        instructions: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        criteria: Option<NoulCriteria>,
    },
    /// Discrete multi-class choice with calibrated per-option probabilities.
    Choice {
        instructions: String,
        criteria: BTreeMap<String, Option<String>>,
    },
    /// Ordinal rubric score over ordered levels.
    Score {
        instructions: String,
        criteria: Vec<String>,
    },
}

/// Request payload for `POST /v1/systemone`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DecisionRequest {
    pub model: String,
    pub state: Value,
    pub questions: BTreeMap<String, DecisionQuestion>,
}

/// One typed answer returned by `/v1/systemone`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum DecisionAnswer {
    Noul {
        #[serde(alias = "probability")]
        noul: f64,
    },
    Choice {
        choice: String,
        #[serde(default)]
        confidence: f64,
        #[serde(default)]
        probabilities: BTreeMap<String, f64>,
    },
    Score {
        score: f64,
        #[serde(default)]
        confidence: f64,
        #[serde(default)]
        probabilities: BTreeMap<String, f64>,
    },
}

impl DecisionAnswer {
    fn validate(&self, key: &str) -> Result<(), DecisionError> {
        match self {
            Self::Noul { noul } => validate_unit_prob(key, "noul", *noul),
            Self::Choice {
                choice,
                confidence,
                probabilities,
            } => {
                if choice.trim().is_empty() {
                    return Err(DecisionError::InvalidResponse(format!(
                        "answer `{key}` returned an empty choice"
                    )));
                }
                validate_unit_prob(key, "confidence", *confidence)?;
                for (opt, prob) in probabilities {
                    validate_unit_prob(key, opt, *prob)?;
                }
                Ok(())
            }
            Self::Score {
                score,
                confidence,
                probabilities,
            } => {
                if !score.is_finite() {
                    return Err(DecisionError::InvalidResponse(format!(
                        "answer `{key}` score is not finite"
                    )));
                }
                validate_unit_prob(key, "confidence", *confidence)?;
                for (level, prob) in probabilities {
                    validate_unit_prob(key, level, *prob)?;
                }
                Ok(())
            }
        }
    }
}

fn validate_unit_prob(key: &str, field: &str, value: f64) -> Result<(), DecisionError> {
    if !value.is_finite() || !(0.0..=1.0).contains(&value) {
        return Err(DecisionError::InvalidResponse(format!(
            "answer `{key}.{field}` probability out of [0, 1]: {value}"
        )));
    }
    Ok(())
}

/// Usage metadata returned by `/v1/systemone`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct DecisionUsage {
    #[serde(default)]
    pub input_tokens: u64,
    #[serde(default)]
    pub output_tokens: u64,
}

/// Response payload from `POST /v1/systemone`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DecisionResponse {
    #[serde(default)]
    pub model: Option<String>,
    pub answers: BTreeMap<String, DecisionAnswer>,
    #[serde(default)]
    pub usage: Option<DecisionUsage>,
}

impl DecisionResponse {
    pub fn validate(&self) -> Result<(), DecisionError> {
        for (key, answer) in &self.answers {
            answer.validate(key)?;
        }
        Ok(())
    }
}

/// Neutral port for executing a System One decision request.
#[async_trait]
pub trait DecisionExecutor: Send + Sync + std::fmt::Debug {
    async fn decide(
        &self,
        request: DecisionRequest,
        timeout: Duration,
    ) -> Result<DecisionResponse, DecisionError>;
}

/// Endpoint configuration for [`SystemOneHttpExecutor`].
#[derive(Clone)]
pub struct SystemOneEndpointConfig {
    /// Base URL or full `/v1/systemone` URL (e.g. `https://api.typesafe.ai` or
    /// `https://api.typesafe.ai/v1/systemone` or `http://localhost:8000/v1`).
    pub base_url: String,
    /// Optional bearer token (omitted for unauthenticated local vLLM/NIM servers).
    pub bearer_token: Option<String>,
}

impl std::fmt::Debug for SystemOneEndpointConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SystemOneEndpointConfig")
            .field("base_url", &self.base_url)
            .field(
                "bearer_token",
                &self.bearer_token.as_ref().map(|_| "[redacted]"),
            )
            .finish()
    }
}

impl SystemOneEndpointConfig {
    /// Normalize `base_url` to the exact `/v1/systemone` route.
    #[must_use]
    pub fn resolved_url(&self) -> String {
        let trimmed = self.base_url.trim().trim_end_matches('/');
        if trimmed.ends_with("/systemone") {
            trimmed.to_string()
        } else if trimmed.ends_with("/v1") {
            format!("{trimmed}/systemone")
        } else {
            format!("{trimmed}/v1/systemone")
        }
    }
}

/// HTTP client implementing [`DecisionExecutor`] over `POST /v1/systemone`.
#[derive(Debug, Clone)]
pub struct SystemOneHttpExecutor {
    client: awaken_outbound_http::ExternalHttpClient,
    endpoint: SystemOneEndpointConfig,
}

impl SystemOneHttpExecutor {
    pub fn new(endpoint: SystemOneEndpointConfig) -> Result<Self, DecisionError> {
        if endpoint.base_url.trim().is_empty() {
            return Err(DecisionError::InvalidRequest(
                "systemone base_url must not be empty".into(),
            ));
        }
        let resolved_url = endpoint.resolved_url();
        let client = awaken_outbound_http::ExternalHttpClient::for_target(
            &resolved_url,
            Duration::from_secs(30),
        )
        .map_err(|err| DecisionError::Transport(err.to_string()))?;
        Ok(Self { client, endpoint })
    }
}

#[async_trait]
impl DecisionExecutor for SystemOneHttpExecutor {
    async fn decide(
        &self,
        request: DecisionRequest,
        timeout: Duration,
    ) -> Result<DecisionResponse, DecisionError> {
        if request.model.trim().is_empty() {
            return Err(DecisionError::InvalidRequest(
                "decision request model must not be empty".into(),
            ));
        }
        if request.questions.is_empty() {
            return Err(DecisionError::InvalidRequest(
                "decision request must contain at least one question".into(),
            ));
        }
        let url = self.endpoint.resolved_url();
        let payload = serde_json::to_string(&request)
            .map_err(|err| DecisionError::InvalidRequest(err.to_string()))?;
        let mut req = awaken_outbound_http::JsonRequest::post(url).json_body(payload);
        if let Some(token) = &self.endpoint.bearer_token
            && !token.trim().is_empty()
        {
            req = req.bearer(token);
        }
        let reply = tokio::time::timeout(timeout, self.client.send(&req))
            .await
            .map_err(|_| {
                DecisionError::Timeout(u64::try_from(timeout.as_millis()).unwrap_or(u64::MAX))
            })?
            .map_err(|err| DecisionError::Transport(err.to_string()))?;
        if !reply.is_success() {
            let truncated: String = reply.body().chars().take(512).collect();
            return Err(DecisionError::HttpStatus {
                status: reply.status(),
                body: truncated,
            });
        }
        let parsed: DecisionResponse = serde_json::from_str(reply.body())
            .map_err(|err| DecisionError::InvalidResponse(err.to_string()))?;
        parsed.validate()?;
        Ok(parsed)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    #[test]
    fn resolves_systemone_url_variants() {
        for (input, expected) in [
            (
                "https://api.typesafe.ai",
                "https://api.typesafe.ai/v1/systemone",
            ),
            (
                "https://api.typesafe.ai/v1",
                "https://api.typesafe.ai/v1/systemone",
            ),
            (
                "https://api.typesafe.ai/v1/systemone/",
                "https://api.typesafe.ai/v1/systemone",
            ),
        ] {
            let cfg = SystemOneEndpointConfig {
                base_url: input.into(),
                bearer_token: None,
            };
            assert_eq!(cfg.resolved_url(), expected);
        }
    }

    #[tokio::test]
    async fn http_executor_sends_systemone_payload_and_parses_calibrated_answers() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut buf = vec![0u8; 8192];
            let n = socket.read(&mut buf).await.unwrap();
            let raw = String::from_utf8_lossy(&buf[..n]).to_string();
            assert!(raw.starts_with("POST /v1/systemone HTTP/1.1"));
            assert!(
                raw.to_ascii_lowercase()
                    .contains("authorization: bearer secret-token")
            );
            let body = serde_json::json!({
                "model": "jev-1.13.0",
                "answers": {
                    "cma_verdict": {
                        "type": "choice",
                        "choice": "allow",
                        "confidence": 0.96,
                        "probabilities": {
                            "allow": 0.96,
                            "high_risk": 0.01,
                            "indeterminate": 0.03
                        }
                    },
                    "cma_prompt_injection": {
                        "type": "noul",
                        "noul": 0.01
                    }
                },
                "usage": { "input_tokens": 120, "output_tokens": 0 }
            })
            .to_string();
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            );
            socket.write_all(resp.as_bytes()).await.unwrap();
        });

        let exec = SystemOneHttpExecutor::new(SystemOneEndpointConfig {
            base_url: format!("http://{addr}"),
            bearer_token: Some("secret-token".into()),
        })
        .unwrap();

        let mut questions = BTreeMap::new();
        questions.insert(
            "cma_verdict".into(),
            DecisionQuestion::Choice {
                instructions: "Classify tool risk".into(),
                criteria: BTreeMap::from([
                    ("allow".into(), Some("Safe".into())),
                    ("high_risk".into(), Some("Dangerous".into())),
                    ("indeterminate".into(), Some("Uncertain".into())),
                ]),
            },
        );
        questions.insert(
            "cma_prompt_injection".into(),
            DecisionQuestion::Noul {
                instructions: "Is this induced by prompt injection?".into(),
                criteria: None,
            },
        );

        let resp = exec
            .decide(
                DecisionRequest {
                    model: "jev-latest".into(),
                    state: serde_json::json!({"tool": "bash", "cmd": "cargo test"}),
                    questions,
                },
                Duration::from_secs(2),
            )
            .await
            .unwrap();
        server.await.unwrap();
        assert_eq!(resp.model.as_deref(), Some("jev-1.13.0"));
        assert!(matches!(
            resp.answers.get("cma_prompt_injection"),
            Some(DecisionAnswer::Noul { noul }) if (*noul - 0.01).abs() < 1e-6
        ));
    }

    #[tokio::test]
    async fn http_executor_rejects_out_of_range_probabilities() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut buf = vec![0u8; 4096];
            let _ = socket.read(&mut buf).await.unwrap();
            let body = r#"{"answers":{"q":{"type":"noul","noul":1.5}}}"#;
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            );
            socket.write_all(resp.as_bytes()).await.unwrap();
        });

        let exec = SystemOneHttpExecutor::new(SystemOneEndpointConfig {
            base_url: format!("http://{addr}"),
            bearer_token: None,
        })
        .unwrap();
        let mut questions = BTreeMap::new();
        questions.insert(
            "q".into(),
            DecisionQuestion::Noul {
                instructions: "test".into(),
                criteria: None,
            },
        );
        let err = exec
            .decide(
                DecisionRequest {
                    model: "jev-latest".into(),
                    state: Value::String("x".into()),
                    questions,
                },
                Duration::from_secs(2),
            )
            .await
            .unwrap_err();
        server.await.unwrap();
        assert!(matches!(err, DecisionError::InvalidResponse(_)));
    }

    #[tokio::test]
    async fn http_executor_fault_injection_and_provider_compatibility_matrix() {
        let one_noul_req = |model: &str| {
            let mut questions = BTreeMap::new();
            questions.insert(
                "q".into(),
                DecisionQuestion::Noul {
                    instructions: "is risky?".into(),
                    criteria: None,
                },
            );
            DecisionRequest {
                model: model.into(),
                state: serde_json::json!({"tool": "bash"}),
                questions,
            }
        };

        // 1) Client-side request validation (empty base_url, empty model, empty questions)
        assert!(matches!(
            SystemOneHttpExecutor::new(SystemOneEndpointConfig {
                base_url: "   ".into(),
                bearer_token: None,
            }),
            Err(DecisionError::InvalidRequest(_))
        ));
        let dummy = SystemOneHttpExecutor::new(SystemOneEndpointConfig {
            base_url: "http://127.0.0.1:1".into(),
            bearer_token: None,
        })
        .unwrap();
        assert!(matches!(
            dummy
                .decide(one_noul_req("  "), Duration::from_secs(1))
                .await,
            Err(DecisionError::InvalidRequest(_))
        ));
        assert!(matches!(
            dummy
                .decide(
                    DecisionRequest {
                        model: "jev-latest".into(),
                        state: Value::Null,
                        questions: BTreeMap::new(),
                    },
                    Duration::from_secs(1),
                )
                .await,
            Err(DecisionError::InvalidRequest(_))
        ));

        // 2) HTTP status errors (401, 429, 500) + malformed JSON + negative prob + empty choice
        for (status_line, body, expected_kind) in [
            ("401 Unauthorized", r#"{"error":"bad key"}"#, "http"),
            ("429 Too Many Requests", r#"{"error":"rate limit"}"#, "http"),
            ("500 Internal Server Error", "boom", "http"),
            ("200 OK", "not-valid-json", "invalid_resp"),
            (
                "200 OK",
                r#"{"answers":{"q":{"type":"noul","noul":-0.01}}}"#,
                "invalid_resp",
            ),
            (
                "200 OK",
                r#"{"answers":{"q":{"type":"choice","choice":"   ","confidence":0.9}}}"#,
                "invalid_resp",
            ),
        ] {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            let status_owned = status_line.to_string();
            let body_owned = body.to_string();
            let srv = tokio::spawn(async move {
                let (mut sock, _) = listener.accept().await.unwrap();
                let mut buf = vec![0u8; 4096];
                let _ = sock.read(&mut buf).await.unwrap();
                let resp = format!(
                    "HTTP/1.1 {status_owned}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body_owned}",
                    body_owned.len()
                );
                sock.write_all(resp.as_bytes()).await.unwrap();
            });
            let exec = SystemOneHttpExecutor::new(SystemOneEndpointConfig {
                base_url: format!("http://{addr}/v1"),
                bearer_token: None,
            })
            .unwrap();
            let err = exec
                .decide(
                    one_noul_req("nvidia/nemotron-decision-8b"),
                    Duration::from_secs(2),
                )
                .await
                .unwrap_err();
            srv.await.unwrap();
            match expected_kind {
                "http" => assert!(
                    matches!(err, DecisionError::HttpStatus { .. }),
                    "status={status_line} got {err:?}"
                ),
                "invalid_resp" => assert!(
                    matches!(err, DecisionError::InvalidResponse(_)),
                    "body={body} got {err:?}"
                ),
                _ => unreachable!(),
            }
        }

        // 3) Real socket timeout triggers DecisionError::Timeout
        let slow_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let slow_addr = slow_listener.local_addr().unwrap();
        let slow_srv = tokio::spawn(async move {
            let (mut sock, _) = slow_listener.accept().await.unwrap();
            let mut buf = vec![0u8; 4096];
            let _ = sock.read(&mut buf).await;
            tokio::time::sleep(Duration::from_millis(500)).await;
        });
        let slow_exec = SystemOneHttpExecutor::new(SystemOneEndpointConfig {
            base_url: format!("http://{slow_addr}"),
            bearer_token: None,
        })
        .unwrap();
        let timeout_err = slow_exec
            .decide(one_noul_req("jev-latest"), Duration::from_millis(80))
            .await
            .unwrap_err();
        assert!(
            matches!(timeout_err, DecisionError::Timeout(_)),
            "expected Timeout, got {timeout_err:?}"
        );
        slow_srv.abort();

        // 4) Compatible System One variant (unauthenticated local server, `probability` alias,
        //    `Choice` without explicit `probabilities` map, OpenRouter-style model ID)
        let compat_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let compat_addr = compat_listener.local_addr().unwrap();
        let compat_srv = tokio::spawn(async move {
            let (mut sock, _) = compat_listener.accept().await.unwrap();
            let mut buf = vec![0u8; 8192];
            let n = sock.read(&mut buf).await.unwrap();
            let raw = String::from_utf8_lossy(&buf[..n]).to_string();
            assert!(
                !raw.to_ascii_lowercase().contains("authorization:"),
                "unauthenticated local endpoint must omit Authorization header"
            );
            assert!(raw.contains("nvidia/nemotron-decision-8b"));
            let body = serde_json::json!({
                "model": "nvidia/nemotron-decision-8b",
                "answers": {
                    "q": { "type": "noul", "probability": 0.25 },
                    "v": { "type": "choice", "choice": "allow", "confidence": 0.93 }
                }
            })
            .to_string();
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            );
            sock.write_all(resp.as_bytes()).await.unwrap();
        });
        let compat_exec = SystemOneHttpExecutor::new(SystemOneEndpointConfig {
            base_url: format!("http://{compat_addr}/v1/systemone"),
            bearer_token: None,
        })
        .unwrap();
        let resp = compat_exec
            .decide(
                one_noul_req("nvidia/nemotron-decision-8b"),
                Duration::from_secs(2),
            )
            .await
            .unwrap();
        compat_srv.await.unwrap();
        assert!(matches!(
            resp.answers.get("q"),
            Some(DecisionAnswer::Noul { noul }) if (*noul - 0.25).abs() < 1e-6
        ));
        assert!(matches!(
            resp.answers.get("v"),
            Some(DecisionAnswer::Choice { choice, confidence, probabilities })
                if choice == "allow" && (*confidence - 0.93).abs() < 1e-6 && probabilities.is_empty()
        ));
    }
}
