//! Provider model-directory transport and pagination.
//!
//! This module normalizes provider-owned model identifiers only. Credential
//! selection and management-catalog writes remain outside this runtime adapter.

use std::sync::OnceLock;
use std::time::Duration;

use crate::AdapterKind;

const MAX_DISCOVERY_PAGES: usize = 64;
const MAX_DISCOVERY_RESPONSE_BYTES: usize = 16 * 1024 * 1024;

static DISCOVERY_CLIENT: OnceLock<Result<reqwest::Client, String>> = OnceLock::new();

fn discovery_client() -> Result<&'static reqwest::Client, ModelDiscoveryError> {
    let cached = DISCOVERY_CLIENT.get_or_init(|| {
        reqwest::Client::builder()
            .timeout(Duration::from_secs(30))
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .map_err(|error| error.to_string())
    });
    cached
        .as_ref()
        .map_err(|error| ModelDiscoveryError::Transport(error.clone()))
}

async fn read_bounded_text(
    mut response: reqwest::Response,
    max_bytes: usize,
) -> Result<String, ModelDiscoveryError> {
    if let Some(len) = response.content_length()
        && len > max_bytes as u64
    {
        return Err(ModelDiscoveryError::InvalidResponse(format!(
            "model discovery response exceeded {max_bytes} byte limit"
        )));
    }
    let mut body = Vec::new();
    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(|error| ModelDiscoveryError::Transport(error.without_url().to_string()))?
    {
        if body.len().saturating_add(chunk.len()) > max_bytes {
            return Err(ModelDiscoveryError::InvalidResponse(format!(
                "model discovery response exceeded {max_bytes} byte limit"
            )));
        }
        body.extend_from_slice(&chunk);
    }
    String::from_utf8(body).map_err(|error| ModelDiscoveryError::InvalidResponse(error.to_string()))
}

/// Failure to obtain a complete provider model listing. Callers must not
/// reconcile a partial response because doing so could falsely mark offerings
/// unavailable.
#[derive(Debug, thiserror::Error)]
pub enum ModelDiscoveryError {
    #[error("model discovery is unsupported for adapter {0:?}")]
    Unsupported(AdapterKind),
    #[error("model discovery endpoint is invalid: {0}")]
    InvalidEndpoint(String),
    #[error("model discovery request failed: {0}")]
    Transport(String),
    #[error("model discovery returned HTTP {status}")]
    Http { status: u16 },
    #[error("model discovery response is invalid: {0}")]
    InvalidResponse(String),
}

/// Fetch the complete model directory exposed by a provider API. This adapter
/// performs transport/protocol work only: it neither selects credentials nor
/// writes the management-plane catalog. The already-materialized key exists only
/// for these requests and the result is a normalized, secret-free list of ids.
pub async fn discover_model_ids(
    adapter: AdapterKind,
    base_url: &str,
    authentication: &str,
) -> Result<Vec<String>, ModelDiscoveryError> {
    discover_model_ids_with_limits(
        adapter,
        base_url,
        authentication,
        MAX_DISCOVERY_PAGES,
        MAX_DISCOVERY_RESPONSE_BYTES,
    )
    .await
}

async fn discover_model_ids_with_limits(
    adapter: AdapterKind,
    base_url: &str,
    authentication: &str,
    max_pages: usize,
    max_response_bytes: usize,
) -> Result<Vec<String>, ModelDiscoveryError> {
    let mut url = reqwest::Url::parse(base_url)
        .map_err(|error| ModelDiscoveryError::InvalidEndpoint(error.to_string()))?;
    let model_path = if adapter == AdapterKind::Vertex {
        "publishers/google/models"
    } else {
        "models"
    };
    if !url.path().trim_end_matches('/').ends_with(model_path) {
        let path = format!("{}/{model_path}", url.path().trim_end_matches('/'));
        url.set_path(&path);
    }

    let client = discovery_client()?;
    let mut ids = std::collections::BTreeSet::new();
    let mut cursor: Option<String> = None;
    let mut seen_cursors = std::collections::BTreeSet::new();
    let mut pages = 0usize;
    loop {
        if pages >= max_pages {
            return Err(ModelDiscoveryError::InvalidResponse(format!(
                "provider exceeded maximum discovery page limit ({max_pages})"
            )));
        }
        pages += 1;
        let mut page_url = url.clone();
        {
            let mut query = page_url.query_pairs_mut();
            match adapter {
                AdapterKind::Anthropic => {
                    query.append_pair("limit", "1000");
                    if let Some(cursor) = &cursor {
                        query.append_pair("after_id", cursor);
                    }
                }
                AdapterKind::Gemini | AdapterKind::Vertex => {
                    query.append_pair("pageSize", "1000");
                    if let Some(cursor) = &cursor {
                        query.append_pair("pageToken", cursor);
                    }
                    if adapter == AdapterKind::Gemini {
                        query.append_pair("key", authentication);
                    }
                }
                AdapterKind::OpenAI => {}
            }
        }
        let mut request = client.get(page_url);
        request = match adapter {
            AdapterKind::Anthropic => request
                .header("x-api-key", authentication)
                .header("anthropic-version", "2023-06-01"),
            AdapterKind::OpenAI | AdapterKind::Vertex => request.bearer_auth(authentication),
            AdapterKind::Gemini => request,
        };
        let response = request
            .send()
            .await
            .map_err(|error| ModelDiscoveryError::Transport(error.without_url().to_string()))?;
        let status = response.status();
        if !status.is_success() {
            return Err(ModelDiscoveryError::Http {
                status: status.as_u16(),
            });
        }
        let body = read_bounded_text(response, max_response_bytes).await?;
        let value: serde_json::Value = serde_json::from_str(&body)
            .map_err(|error| ModelDiscoveryError::InvalidResponse(error.to_string()))?;
        let entries = match adapter {
            AdapterKind::Anthropic | AdapterKind::OpenAI => value.get("data"),
            AdapterKind::Gemini | AdapterKind::Vertex => value.get("models"),
        }
        .and_then(serde_json::Value::as_array)
        .ok_or_else(|| ModelDiscoveryError::InvalidResponse("missing model array".into()))?;
        for entry in entries {
            let raw = entry
                .get("id")
                .or_else(|| entry.get("name"))
                .and_then(serde_json::Value::as_str)
                .ok_or_else(|| {
                    ModelDiscoveryError::InvalidResponse("model has no id/name".into())
                })?;
            let id = raw.strip_prefix("models/").unwrap_or(raw).trim();
            if !id.is_empty() {
                ids.insert(id.to_string());
            }
        }
        let next_cursor = match adapter {
            AdapterKind::Anthropic
                if value.get("has_more").and_then(serde_json::Value::as_bool) == Some(true) =>
            {
                Some(
                    value
                        .get("last_id")
                        .and_then(serde_json::Value::as_str)
                        .filter(|cursor| !cursor.is_empty())
                        .ok_or_else(|| {
                            ModelDiscoveryError::InvalidResponse(
                                "Anthropic page has_more=true but carries no last_id".into(),
                            )
                        })?
                        .to_string(),
                )
            }
            AdapterKind::Gemini | AdapterKind::Vertex => value
                .get("nextPageToken")
                .and_then(serde_json::Value::as_str)
                .filter(|token| !token.is_empty())
                .map(str::to_string),
            _ => None,
        };
        let Some(next_cursor) = next_cursor else {
            break;
        };
        if !seen_cursors.insert(next_cursor.clone()) {
            return Err(ModelDiscoveryError::InvalidResponse(
                "provider repeated a pagination cursor".into(),
            ));
        }
        cursor = Some(next_cursor);
    }
    Ok(ids.into_iter().collect())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

    #[tokio::test]
    async fn discovery_enforces_page_limit_body_limit_and_truncated_json_fail_closed() {
        // 1. Rotating cursor exceeding max_pages fails closed rather than looping forever.
        let hits = Arc::new(AtomicUsize::new(0));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn({
            let hits = Arc::clone(&hits);
            async move {
                loop {
                    let Ok((mut socket, _)) = listener.accept().await else {
                        break;
                    };
                    let ordinal = hits.fetch_add(1, Ordering::SeqCst);
                    tokio::spawn(async move {
                        let mut buf = vec![0_u8; 4096];
                        let _ = socket.read(&mut buf).await;
                        let body = format!(
                            r#"{{"data":[{{"id":"m-{ordinal}"}}],"has_more":true,"last_id":"cursor-{ordinal}"}}"#
                        );
                        let resp = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                            body.len(),
                            body
                        );
                        let _ = socket.write_all(resp.as_bytes()).await;
                    });
                }
            }
        });
        let err = discover_model_ids_with_limits(
            AdapterKind::Anthropic,
            &format!("http://{addr}/v1"),
            "test-key",
            3,
            4096,
        )
        .await
        .expect_err("infinite rotating cursors must fail closed at max_pages");
        assert!(matches!(err, ModelDiscoveryError::InvalidResponse(_)));
        assert_eq!(hits.load(Ordering::SeqCst), 3);
        server.abort();

        // 2. Oversized body fails closed without buffering unbounded bytes.
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            if let Ok((mut socket, _)) = listener.accept().await {
                let mut buf = vec![0_u8; 4096];
                let _ = socket.read(&mut buf).await;
                let big = "a".repeat(2048);
                let body = format!(r#"{{"data":[{{"id":"{big}"}}]}}"#);
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
                let _ = socket.write_all(resp.as_bytes()).await;
            }
        });
        let err = discover_model_ids_with_limits(
            AdapterKind::OpenAI,
            &format!("http://{addr}/v1"),
            "test-key",
            3,
            256,
        )
        .await
        .expect_err("oversized discovery body must fail closed");
        assert!(matches!(err, ModelDiscoveryError::InvalidResponse(_)));
        server.abort();

        // 3. Truncated 200 JSON (TCP close before full Content-Length) fails closed.
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            if let Ok((mut socket, _)) = listener.accept().await {
                let mut buf = vec![0_u8; 4096];
                let _ = socket.read(&mut buf).await;
                let resp = "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 500\r\nConnection: close\r\n\r\n{\"data\":[{\"id\":\"partial\"";
                let _ = socket.write_all(resp.as_bytes()).await;
            }
        });
        let err = discover_model_ids_with_limits(
            AdapterKind::OpenAI,
            &format!("http://{addr}/v1"),
            "test-key",
            3,
            4096,
        )
        .await
        .expect_err("truncated 200 JSON must fail closed");
        assert!(matches!(
            err,
            ModelDiscoveryError::Transport(_) | ModelDiscoveryError::InvalidResponse(_)
        ));
        server.abort();
    }
}
