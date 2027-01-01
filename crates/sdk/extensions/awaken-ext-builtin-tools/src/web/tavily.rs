// @formal surface requirement=runtime.builtin_tools.tool_registration
// @formal reason: Tavily search provider implements the existing WebSearchProvider port over
// @formal reason: awaken-outbound-http; Vault resolution and domain post-filtering remain upstream.
//! Tavily Web Search provider adapter with native `include_domains` / `exclude_domains` pushdown.

use async_trait::async_trait;
use awaken_agent_contract::credential::{Credential, CredentialUsage};
use awaken_outbound_http::{ExternalHttpClient, JsonRequest, status_is_retryable};
use awaken_tool_contract::tool::ToolError;
use serde::Deserialize;
use serde_json::{Value, json};

use super::{
    DEFAULT_WEB_SEARCH_TIMEOUT, MAX_SEARCH_RESPONSE_BYTES, TAVILY_PROVIDER_ID, WebDomainFilter,
    WebSearchCredentialRequirement, WebSearchProvider, WebSearchProviderDescriptor,
    WebSearchRequest, WebSearchResult,
};

pub struct TavilySearchProvider;

#[derive(Deserialize, Default)]
struct TavilyResponse {
    #[serde(default)]
    answer: Option<String>,
    #[serde(default)]
    results: Vec<TavilyResult>,
}

#[derive(Deserialize, Default)]
struct TavilyResult {
    #[serde(default)]
    title: String,
    #[serde(default)]
    url: String,
    #[serde(default)]
    content: String,
    #[serde(default)]
    published_date: Option<String>,
}

fn collect_domain_lists(filters: &[WebDomainFilter]) -> (Vec<String>, Vec<String>) {
    let mut include = Vec::new();
    let mut exclude = Vec::new();
    for filter in filters {
        match filter {
            WebDomainFilter::Allow(domains) => include.extend(domains.iter().cloned()),
            WebDomainFilter::Block(domains) => exclude.extend(domains.iter().cloned()),
        }
    }
    include.sort();
    include.dedup();
    exclude.sort();
    exclude.dedup();
    (include, exclude)
}

async fn execute_tavily_search(
    endpoint: &str,
    request: WebSearchRequest,
    credential: Credential,
) -> Result<Vec<WebSearchResult>, ToolError> {
    let (header_name, header_value) = credential
        .header()
        .ok_or_else(|| ToolError::DefinitiveFailure("Tavily API credential is missing".into()))?;

    let mut payload = serde_json::Map::new();
    payload.insert("query".into(), json!(request.query));
    payload.insert("max_results".into(), json!(request.count));

    if let Some(options) = request.options.as_object() {
        for key in ["search_depth", "topic", "time_range"] {
            if let Some(value) = options.get(key).and_then(Value::as_str) {
                payload.insert(key.into(), json!(value));
            }
        }
        if let Some(include_answer) = options.get("include_answer").and_then(Value::as_bool) {
            payload.insert("include_answer".into(), json!(include_answer));
        }
        if let Some(country) = request
            .user_location
            .as_ref()
            .and_then(|loc| loc.country.as_deref())
            .or_else(|| options.get("country").and_then(Value::as_str))
        {
            payload.insert("country".into(), json!(country.to_ascii_lowercase()));
        }
    } else if let Some(country) = request
        .user_location
        .as_ref()
        .and_then(|loc| loc.country.as_deref())
    {
        payload.insert("country".into(), json!(country.to_ascii_lowercase()));
    }

    let (include_domains, exclude_domains) = collect_domain_lists(&request.domain_filters);
    if !include_domains.is_empty() {
        payload.insert("include_domains".into(), json!(include_domains));
    }
    if !exclude_domains.is_empty() {
        payload.insert("exclude_domains".into(), json!(exclude_domains));
    }

    let body = serde_json::to_string(&Value::Object(payload))
        .map_err(|err| ToolError::DefinitiveFailure(format!("encode Tavily request: {err}")))?;
    let client = ExternalHttpClient::for_target(endpoint, DEFAULT_WEB_SEARCH_TIMEOUT)
        .map_err(|err| ToolError::UnavailableBeforeDispatch(format!("Tavily client: {err}")))?;
    let http_request = JsonRequest::post(endpoint)
        .header("Accept", "application/json")
        .header(header_name, header_value)
        .json_body(body);
    let reply = client
        .send_bounded(&http_request, MAX_SEARCH_RESPONSE_BYTES)
        .await
        .map_err(|err| ToolError::UnavailableBeforeDispatch(format!("Tavily search: {err}")))?;
    if !reply.is_success() {
        let message = format!("Tavily search HTTP {}", reply.status());
        return Err(if status_is_retryable(reply.status()) {
            ToolError::UnavailableBeforeDispatch(message)
        } else {
            ToolError::DefinitiveFailure(message)
        });
    }
    let parsed: TavilyResponse = serde_json::from_str(reply.body())
        .map_err(|err| ToolError::DefinitiveFailure(format!("parse Tavily search: {err}")))?;

    let mut results = Vec::new();
    if let Some(answer) = parsed.answer.filter(|text| !text.trim().is_empty())
        && parsed.results.is_empty()
    {
        results.push(WebSearchResult {
            title: "Tavily Summary".into(),
            url: String::new(),
            snippet: answer,
        });
    }
    results.extend(parsed.results.into_iter().map(|item| {
        let snippet = match item.published_date.filter(|d| !d.trim().is_empty()) {
            Some(date) => format!("[{date}] {}", item.content),
            None => item.content,
        };
        WebSearchResult {
            title: item.title,
            url: item.url,
            snippet,
        }
    }));
    Ok(results)
}

#[async_trait]
impl WebSearchProvider for TavilySearchProvider {
    fn descriptor(&self) -> WebSearchProviderDescriptor {
        WebSearchProviderDescriptor {
            id: TAVILY_PROVIDER_ID.into(),
            label: "Tavily Search API".into(),
            credential: WebSearchCredentialRequirement::Exact(CredentialUsage::HttpHeader {
                name: "Authorization".into(),
                scheme: Some("Bearer".into()),
            }),
            options_schema: json!({
                "type": "object",
                "properties": {
                    "search_depth": { "type": "string", "enum": ["basic", "advanced", "fast", "ultra-fast"] },
                    "topic": { "type": "string", "enum": ["general", "news", "finance"] },
                    "time_range": { "type": "string", "enum": ["day", "week", "month", "year"] },
                    "include_answer": { "type": "boolean" },
                    "country": { "type": "string", "minLength": 2, "maxLength": 2 }
                },
                "additionalProperties": false
            }),
        }
    }

    async fn search(
        &self,
        request: WebSearchRequest,
        credential: Option<&Credential>,
    ) -> Result<Vec<WebSearchResult>, ToolError> {
        let credential = credential
            .ok_or_else(|| ToolError::DefinitiveFailure("Tavily API key is missing".into()))?
            .clone();
        execute_tavily_search("https://api.tavily.com/search", request, credential).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Mutex};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    #[tokio::test]
    async fn tavily_pushes_down_domains_sends_bearer_and_classifies_429_as_retryable() {
        // Decision table:
        // T1 valid 200 + domain filters => Bearer header sent, include/exclude_domains in JSON, results normalized
        // T2 HTTP 429 => UnavailableBeforeDispatch (eligible for fallback)
        // T3 HTTP 401 => DefinitiveFailure (never silently masked by fallback)
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let captured = Arc::new(Mutex::new(Vec::<String>::new()));
        let captured_bg = captured.clone();

        let _server = tokio::spawn(async move {
            for status in [200u16, 429, 401] {
                let (mut stream, _) = listener.accept().await.unwrap();
                let mut buf = vec![0u8; 8192];
                let n = stream.read(&mut buf).await.unwrap();
                captured_bg
                    .lock()
                    .unwrap()
                    .push(String::from_utf8_lossy(&buf[..n]).into_owned());
                let (head, body) = match status {
                    200 => (
                        "HTTP/1.1 200 OK",
                        r#"{"results":[{"title":"Docs","url":"https://docs.rs/tokio","content":"Async runtime","published_date":"2026-10-01"}]}"#,
                    ),
                    429 => (
                        "HTTP/1.1 429 Too Many Requests",
                        r#"{"error":"rate_limit"}"#,
                    ),
                    _ => ("HTTP/1.1 401 Unauthorized", r#"{"error":"bad_key"}"#),
                };
                let resp = format!(
                    "{head}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = stream.write_all(resp.as_bytes()).await;
            }
        });

        let endpoint = format!("http://{addr}/search");
        let cred = Credential::Header {
            name: "Authorization".into(),
            value: "Bearer tvly-secret".into(),
        };
        let req = WebSearchRequest {
            query: "tokio runtime".into(),
            count: 5,
            options: json!({"search_depth": "advanced", "topic": "general"}),
            user_location: None,
            domain_filters: vec![
                WebDomainFilter::Allow(vec!["docs.rs".into()]),
                WebDomainFilter::Block(vec!["spam.example".into()]),
            ],
        };

        let results = execute_tavily_search(&endpoint, req.clone(), cred.clone())
            .await
            .unwrap();
        assert_eq!(results.len(), 1);
        assert_eq!(results[0].url, "https://docs.rs/tokio");
        assert!(results[0].snippet.contains("[2026-10-01] Async runtime"));

        let err_429 = execute_tavily_search(&endpoint, req.clone(), cred.clone())
            .await
            .unwrap_err();
        assert!(matches!(err_429, ToolError::UnavailableBeforeDispatch(_)));

        let err_401 = execute_tavily_search(&endpoint, req, cred)
            .await
            .unwrap_err();
        assert!(matches!(err_401, ToolError::DefinitiveFailure(_)));

        let first_req = &captured.lock().unwrap()[0];
        assert!(
            first_req.contains("authorization: Bearer tvly-secret")
                || first_req.contains("Authorization: Bearer tvly-secret")
        );
        assert!(first_req.contains("\"include_domains\":[\"docs.rs\"]"));
        assert!(first_req.contains("\"exclude_domains\":[\"spam.example\"]"));
    }
}
