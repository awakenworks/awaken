// @formal surface requirement=runtime.builtin_tools.tool_registration
// @formal reason: SearXNG provider implements WebSearchProvider over an operator-frozen base_url
// @formal reason: validated at authoring/publication time; models cannot supply or redirect base_url.
//! Self-hosted SearXNG Web Search provider adapter (credential-optional).

use async_trait::async_trait;
use awaken_agent_contract::credential::{Credential, CredentialUsage};
use awaken_outbound_http::{
    ExternalHttpClient, JsonRequest, normalize_http_base_url, status_is_retryable,
};
use awaken_tool_contract::tool::ToolError;
use serde::Deserialize;
use serde_json::{Value, json};

use super::{
    DEFAULT_WEB_SEARCH_TIMEOUT, MAX_SEARCH_RESPONSE_BYTES, SEARXNG_PROVIDER_ID,
    WebSearchCredentialRequirement, WebSearchProvider, WebSearchProviderDescriptor,
    WebSearchRequest, WebSearchResult, query_with_domain_pushdown,
};

pub struct SearxngSearchProvider;

#[derive(Deserialize, Default)]
struct SearxngResponse {
    #[serde(default)]
    results: Vec<SearxngItem>,
}

#[derive(Deserialize, Default)]
struct SearxngItem {
    #[serde(default)]
    title: String,
    #[serde(default)]
    url: String,
    #[serde(default)]
    content: String,
    #[serde(default, rename = "publishedDate")]
    published_date: Option<String>,
}

fn validate_searxng_base_url(options: &Value) -> Result<String, String> {
    let raw = options
        .get("base_url")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .ok_or_else(|| "searxng requires a non-empty options.base_url".to_owned())?;
    normalize_http_base_url(raw).map_err(|err| format!("invalid searxng options.base_url: {err}"))
}

#[async_trait]
impl WebSearchProvider for SearxngSearchProvider {
    fn descriptor(&self) -> WebSearchProviderDescriptor {
        WebSearchProviderDescriptor {
            id: SEARXNG_PROVIDER_ID.into(),
            label: "SearXNG (self-hosted)".into(),
            credential: WebSearchCredentialRequirement::Optional(CredentialUsage::HttpHeader {
                name: "Authorization".into(),
                scheme: Some("Bearer".into()),
            }),
            options_schema: json!({
                "type": "object",
                "properties": {
                    "base_url": { "type": "string", "minLength": 1, "title": "SearXNG base URL" },
                    "engines": { "type": "string" },
                    "categories": { "type": "string" },
                    "language": { "type": "string" },
                    "time_range": { "type": "string", "enum": ["day", "month", "year"] },
                    "safesearch": { "type": "integer", "enum": [0, 1, 2] }
                },
                "required": ["base_url"],
                "additionalProperties": false
            }),
        }
    }

    fn validate_options(&self, options: &Value) -> Result<(), String> {
        let Some(map) = options.as_object() else {
            return Err("provider options must be an object".into());
        };
        let _ = validate_searxng_base_url(options)?;
        if let Some(time_range) = map.get("time_range")
            && !matches!(time_range.as_str(), Some("day" | "month" | "year"))
        {
            return Err("searxng time_range must be day, month, or year".into());
        }
        if let Some(safesearch) = map.get("safesearch")
            && !matches!(safesearch.as_u64(), Some(0..=2))
        {
            return Err("searxng safesearch must be 0, 1, or 2".into());
        }
        Ok(())
    }

    async fn search(
        &self,
        request: WebSearchRequest,
        credential: Option<&Credential>,
    ) -> Result<Vec<WebSearchResult>, ToolError> {
        let base_url =
            validate_searxng_base_url(&request.options).map_err(ToolError::DefinitiveFailure)?;
        let search_url = format!("{base_url}/search");
        let mut parsed = url::Url::parse(&search_url)
            .map_err(|err| ToolError::DefinitiveFailure(format!("invalid searxng URL: {err}")))?;
        let effective_query = query_with_domain_pushdown(&request.query, &request.domain_filters);
        {
            let mut pairs = parsed.query_pairs_mut();
            pairs.append_pair("q", &effective_query);
            pairs.append_pair("format", "json");
            for key in ["engines", "categories", "language", "time_range"] {
                if let Some(value) = request.options.get(key).and_then(Value::as_str)
                    && !value.trim().is_empty()
                {
                    pairs.append_pair(key, value);
                }
            }
            if let Some(safesearch) = request.options.get("safesearch").and_then(Value::as_u64) {
                pairs.append_pair("safesearch", &safesearch.to_string());
            }
        }

        let client = ExternalHttpClient::for_target(parsed.as_str(), DEFAULT_WEB_SEARCH_TIMEOUT)
            .map_err(|err| {
                ToolError::UnavailableBeforeDispatch(format!("SearXNG client: {err}"))
            })?;
        let mut http_request =
            JsonRequest::get(parsed.as_str()).header("Accept", "application/json");
        if let Some(cred) = credential
            && let Some((name, value)) = cred.header()
        {
            http_request = http_request.header(name, value);
        }
        let reply = client
            .send_bounded(&http_request, MAX_SEARCH_RESPONSE_BYTES)
            .await
            .map_err(|err| {
                ToolError::UnavailableBeforeDispatch(format!("SearXNG search: {err}"))
            })?;
        if !reply.is_success() {
            let message = format!("SearXNG search HTTP {}", reply.status());
            return Err(if status_is_retryable(reply.status()) {
                ToolError::UnavailableBeforeDispatch(message)
            } else {
                ToolError::DefinitiveFailure(message)
            });
        }
        let body: SearxngResponse = serde_json::from_str(reply.body())
            .map_err(|err| ToolError::DefinitiveFailure(format!("parse SearXNG search: {err}")))?;
        let mut results: Vec<WebSearchResult> = body
            .results
            .into_iter()
            .map(|item| {
                let snippet = match item.published_date.filter(|d| !d.trim().is_empty()) {
                    Some(date) => format!("[{date}] {}", item.content),
                    None => item.content,
                };
                WebSearchResult {
                    title: item.title,
                    url: item.url,
                    snippet,
                }
            })
            .collect();
        results.truncate(request.count);
        Ok(results)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Mutex};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    #[test]
    fn searxng_validates_base_url_and_rejects_query_or_non_http_schemes() {
        let provider = SearxngSearchProvider;
        assert!(
            provider
                .validate_options(&json!({"base_url": "https://search.internal:8080/"}))
                .is_ok()
        );
        assert!(
            provider
                .validate_options(&json!({"base_url": "http://127.0.0.1:8080"}))
                .is_ok()
        );
        assert!(provider.validate_options(&json!({})).is_err());
        assert!(
            provider
                .validate_options(&json!({"base_url": "file:///etc/passwd"}))
                .is_err()
        );
        assert!(
            provider
                .validate_options(&json!({"base_url": "https://s.test?foo=1"}))
                .is_err()
        );
    }

    #[tokio::test]
    async fn searxng_supports_credential_free_and_optional_bearer_auth() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let captured = Arc::new(Mutex::new(Vec::<String>::new()));
        let captured_bg = captured.clone();

        let _server = tokio::spawn(async move {
            for _ in 0..2 {
                let (mut stream, _) = listener.accept().await.unwrap();
                let mut buf = vec![0u8; 4096];
                let n = stream.read(&mut buf).await.unwrap();
                captured_bg
                    .lock()
                    .unwrap()
                    .push(String::from_utf8_lossy(&buf[..n]).into_owned());
                let body = r#"{"results":[{"title":"SelfHosted","url":"https://docs.example.org/a","content":"Local result"}]}"#;
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = stream.write_all(resp.as_bytes()).await;
            }
        });

        let provider = SearxngSearchProvider;
        let req = WebSearchRequest {
            query: "awaken".into(),
            count: 5,
            options: json!({"base_url": format!("http://{addr}"), "engines": "duckduckgo,google"}),
            user_location: None,
            domain_filters: Vec::new(),
        };

        let r1 = provider.search(req.clone(), None).await.unwrap();
        assert_eq!(r1.len(), 1);
        assert_eq!(r1[0].url, "https://docs.example.org/a");

        let r2 = provider
            .search(
                req,
                Some(&Credential::Header {
                    name: "Authorization".into(),
                    value: "Bearer internal-proxy-token".into(),
                }),
            )
            .await
            .unwrap();
        assert_eq!(r2.len(), 1);

        let reqs = captured.lock().unwrap();
        assert!(!reqs[0].to_ascii_lowercase().contains("authorization:"));
        assert!(
            reqs[1]
                .to_ascii_lowercase()
                .contains("authorization: bearer internal-proxy-token")
        );
    }
}
