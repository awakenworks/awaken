// @formal surface requirement=runtime.builtin_tools.tool_registration
// @formal reason: Brave Search provider adapter over awaken-outbound-http; Vault lookup and
// @formal reason: policy remain upstream.
//! Brave Search provider adapter. The provider owns only its descriptor and
//! wire protocol; Vault lookup and policy remain outside this module.

use async_trait::async_trait;
use awaken_agent_contract::credential::{Credential, CredentialUsage};
use awaken_outbound_http::{ExternalHttpClient, JsonRequest, status_is_retryable};
use awaken_tool_contract::tool::ToolError;
use serde::Deserialize;
use serde_json::{Value, json};

use super::{
    BRAVE_PROVIDER_ID, DEFAULT_WEB_SEARCH_TIMEOUT, MAX_SEARCH_RESPONSE_BYTES,
    WebSearchCredentialRequirement, WebSearchProvider, WebSearchProviderDescriptor,
    WebSearchRequest, WebSearchResult, query_with_domain_pushdown,
};

pub struct BraveSearchProvider;

#[derive(Deserialize, Default)]
struct BraveResponse {
    web: Option<BraveWeb>,
}

#[derive(Deserialize, Default)]
struct BraveWeb {
    #[serde(default)]
    results: Vec<BraveResult>,
}

#[derive(Deserialize, Default)]
struct BraveResult {
    #[serde(default)]
    title: String,
    #[serde(default)]
    url: String,
    #[serde(default)]
    description: String,
    #[serde(default)]
    age: Option<String>,
}

async fn execute_brave_search(
    endpoint: String,
    request: WebSearchRequest,
    credential: Credential,
) -> Result<Vec<WebSearchResult>, ToolError> {
    let (header_name, header_value) = credential.header().ok_or_else(|| {
        ToolError::DefinitiveFailure("outbound HTTP credential is missing".into())
    })?;
    let mut url = url::Url::parse(&endpoint)
        .map_err(|err| ToolError::DefinitiveFailure(format!("Brave endpoint URL: {err}")))?;
    let effective_query = query_with_domain_pushdown(&request.query, &request.domain_filters);
    {
        let mut pairs = url.query_pairs_mut();
        pairs.append_pair("q", &effective_query);
        pairs.append_pair("count", &request.count.to_string());
        if let Some(options) = request.options.as_object() {
            for key in ["search_lang", "safesearch", "freshness"] {
                if let Some(value) = options.get(key).and_then(Value::as_str) {
                    pairs.append_pair(key, value);
                }
            }
        }
        // Per-Run Agent configuration is more specific than the provider
        // publication's static default. Providers receive the complete
        // location; Brave can realize its country component directly.
        if let Some(country) = request
            .user_location
            .as_ref()
            .and_then(|location| location.country.as_deref())
            .or_else(|| request.options.get("country").and_then(Value::as_str))
        {
            pairs.append_pair("country", country);
        }
    }

    let client = ExternalHttpClient::for_target(url.as_str(), DEFAULT_WEB_SEARCH_TIMEOUT)
        .map_err(|err| ToolError::UnavailableBeforeDispatch(format!("Brave client: {err}")))?;
    let http_request = JsonRequest::get(url.as_str())
        .header("Accept", "application/json")
        .header(header_name, header_value);
    let reply = client
        .send_bounded(&http_request, MAX_SEARCH_RESPONSE_BYTES)
        .await
        .map_err(|err| ToolError::UnavailableBeforeDispatch(format!("Brave search: {err}")))?;
    if !reply.is_success() {
        let message = format!("Brave search HTTP {}", reply.status());
        return Err(if status_is_retryable(reply.status()) {
            ToolError::UnavailableBeforeDispatch(message)
        } else {
            ToolError::DefinitiveFailure(message)
        });
    }
    let response: BraveResponse = serde_json::from_str(reply.body())
        .map_err(|err| ToolError::DefinitiveFailure(format!("parse Brave search: {err}")))?;
    Ok(response
        .web
        .unwrap_or_default()
        .results
        .into_iter()
        .map(|result| {
            let snippet = match result.age.filter(|a| !a.trim().is_empty()) {
                Some(age) => format!("[{age}] {}", result.description),
                None => result.description,
            };
            WebSearchResult {
                title: result.title,
                url: result.url,
                snippet,
            }
        })
        .collect())
}

#[async_trait]
impl WebSearchProvider for BraveSearchProvider {
    fn descriptor(&self) -> WebSearchProviderDescriptor {
        WebSearchProviderDescriptor {
            id: BRAVE_PROVIDER_ID.into(),
            label: "Brave Search API".into(),
            credential: WebSearchCredentialRequirement::Exact(CredentialUsage::HttpHeader {
                name: "X-Subscription-Token".into(),
                scheme: None,
            }),
            options_schema: json!({
                "type": "object",
                "properties": {
                    "country": { "type": "string" },
                    "search_lang": { "type": "string" },
                    "safesearch": { "type": "string", "enum": ["off", "moderate", "strict"] },
                    "freshness": { "type": "string", "enum": ["pd", "pw", "pm", "py"] },
                },
                "additionalProperties": false,
            }),
        }
    }

    async fn search(
        &self,
        request: WebSearchRequest,
        credential: Option<&Credential>,
    ) -> Result<Vec<WebSearchResult>, ToolError> {
        let credential = credential
            .ok_or_else(|| ToolError::DefinitiveFailure("Brave Search API key is missing".into()))?
            .clone();
        execute_brave_search(
            "https://api.search.brave.com/res/v1/web/search".into(),
            request,
            credential,
        )
        .await
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    use super::*;

    #[tokio::test]
    async fn published_wire_credential_has_no_second_header_rule() {
        // Cause/effect rules B1/E1-E3 plus B2 retryable 429: exact header is
        // sent, key never leaks into rendered output, and 429 maps to
        // UnavailableBeforeDispatch so fallback activates.
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let captured = Arc::new(Mutex::new(String::new()));
        let captured_server = captured.clone();
        let server = tokio::spawn(async move {
            for status in [200u16, 429] {
                let (mut stream, _) = listener.accept().await.unwrap();
                let mut buf = [0u8; 4096];
                let n = stream.read(&mut buf).await.unwrap();
                if status == 200 {
                    *captured_server.lock().unwrap() =
                        String::from_utf8_lossy(&buf[..n]).into_owned();
                }
                let (head, body) = if status == 200 {
                    (
                        "HTTP/1.1 200 OK",
                        r#"{"web":{"results":[{"title":"Cycle","url":"https://result.test","description":"Rain"}]}}"#,
                    )
                } else {
                    ("HTTP/1.1 429 Too Many Requests", r#"{"error":"rate"}"#)
                };
                let response = format!(
                    "{head}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = stream.write_all(response.as_bytes()).await;
            }
        });

        let endpoint = format!("http://{addr}/res/v1/web/search");
        let req = WebSearchRequest {
            query: "water cycle".into(),
            count: 3,
            options: json!({"safesearch":"strict"}),
            user_location: None,
            domain_filters: Vec::new(),
        };
        let cred = Credential::Header {
            name: "X-Subscription-Token".into(),
            value: "vault-key".into(),
        };

        let results = execute_brave_search(endpoint.clone(), req.clone(), cred.clone())
            .await
            .unwrap();
        let err_429 = execute_brave_search(endpoint, req, cred).await.unwrap_err();
        server.await.unwrap();

        let request = captured.lock().unwrap().clone();
        let lower = request.to_ascii_lowercase();
        assert_eq!(
            lower.matches("x-subscription-token: vault-key").count(),
            1,
            "B1/E1: {request}"
        );
        assert!(!lower.contains("authorization:"), "B1/E2: {request}");
        let output = super::super::render_results(&results);
        assert!(output.contains("https://result.test"), "B1/E3");
        assert!(!output.contains("vault-key"), "B1/E3");
        assert!(matches!(err_429, ToolError::UnavailableBeforeDispatch(_)));
    }
}
