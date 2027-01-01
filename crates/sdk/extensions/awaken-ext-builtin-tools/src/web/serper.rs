// @formal surface requirement=runtime.builtin_tools.tool_registration
// @formal reason: Serper search provider implements the existing WebSearchProvider port over
// @formal reason: awaken-outbound-http; Vault resolution and domain post-filtering remain upstream.
//! Serper.dev (Google SERP) Web Search provider adapter.

use async_trait::async_trait;
use awaken_agent_contract::credential::{Credential, CredentialUsage};
use awaken_outbound_http::{ExternalHttpClient, JsonRequest, status_is_retryable};
use awaken_tool_contract::tool::ToolError;
use serde::Deserialize;
use serde_json::{Value, json};

use super::{
    DEFAULT_WEB_SEARCH_TIMEOUT, MAX_SEARCH_RESPONSE_BYTES, SERPER_PROVIDER_ID,
    WebSearchCredentialRequirement, WebSearchProvider, WebSearchProviderDescriptor,
    WebSearchRequest, WebSearchResult, query_with_domain_pushdown,
};

pub struct SerperSearchProvider;

#[derive(Deserialize, Default)]
struct SerperResponse {
    #[serde(default)]
    organic: Vec<SerperItem>,
    #[serde(default)]
    news: Vec<SerperItem>,
}

#[derive(Deserialize, Default)]
struct SerperItem {
    #[serde(default)]
    title: String,
    #[serde(default)]
    link: String,
    #[serde(default)]
    snippet: String,
    #[serde(default)]
    date: Option<String>,
}

async fn execute_serper_search(
    base_endpoint: &str,
    request: WebSearchRequest,
    credential: Credential,
) -> Result<Vec<WebSearchResult>, ToolError> {
    let (header_name, header_value) = credential
        .header()
        .ok_or_else(|| ToolError::DefinitiveFailure("Serper API credential is missing".into()))?;

    let search_type = request
        .options
        .get("type")
        .and_then(Value::as_str)
        .unwrap_or("search");
    let endpoint = if search_type == "news" {
        format!("{}/news", base_endpoint.trim_end_matches('/'))
    } else {
        format!("{}/search", base_endpoint.trim_end_matches('/'))
    };

    let effective_query = query_with_domain_pushdown(&request.query, &request.domain_filters);
    let mut payload = serde_json::Map::new();
    payload.insert("q".into(), json!(effective_query));
    payload.insert("num".into(), json!(request.count));

    if let Some(gl) = request
        .user_location
        .as_ref()
        .and_then(|loc| loc.country.as_deref())
        .or_else(|| request.options.get("gl").and_then(Value::as_str))
    {
        payload.insert("gl".into(), json!(gl.to_ascii_lowercase()));
    }
    if let Some(hl) = request.options.get("hl").and_then(Value::as_str) {
        payload.insert("hl".into(), json!(hl));
    }
    if let Some(tbs) = request.options.get("tbs").and_then(Value::as_str) {
        payload.insert("tbs".into(), json!(tbs));
    }

    let body = serde_json::to_string(&Value::Object(payload))
        .map_err(|err| ToolError::DefinitiveFailure(format!("encode Serper request: {err}")))?;
    let client = ExternalHttpClient::for_target(&endpoint, DEFAULT_WEB_SEARCH_TIMEOUT)
        .map_err(|err| ToolError::UnavailableBeforeDispatch(format!("Serper client: {err}")))?;
    let http_request = JsonRequest::post(&endpoint)
        .header("Accept", "application/json")
        .header(header_name, header_value)
        .json_body(body);
    let reply = client
        .send_bounded(&http_request, MAX_SEARCH_RESPONSE_BYTES)
        .await
        .map_err(|err| ToolError::UnavailableBeforeDispatch(format!("Serper search: {err}")))?;
    if !reply.is_success() {
        let message = format!("Serper search HTTP {}", reply.status());
        return Err(if status_is_retryable(reply.status()) {
            ToolError::UnavailableBeforeDispatch(message)
        } else {
            ToolError::DefinitiveFailure(message)
        });
    }
    let parsed: SerperResponse = serde_json::from_str(reply.body())
        .map_err(|err| ToolError::DefinitiveFailure(format!("parse Serper search: {err}")))?;
    let items = if search_type == "news" && !parsed.news.is_empty() {
        parsed.news
    } else {
        parsed.organic
    };

    Ok(items
        .into_iter()
        .map(|item| {
            let snippet = match item.date.filter(|d| !d.trim().is_empty()) {
                Some(date) => format!("[{date}] {}", item.snippet),
                None => item.snippet,
            };
            WebSearchResult {
                title: item.title,
                url: item.link,
                snippet,
            }
        })
        .collect())
}

#[async_trait]
impl WebSearchProvider for SerperSearchProvider {
    fn descriptor(&self) -> WebSearchProviderDescriptor {
        WebSearchProviderDescriptor {
            id: SERPER_PROVIDER_ID.into(),
            label: "Serper (Google Search API)".into(),
            credential: WebSearchCredentialRequirement::Exact(CredentialUsage::HttpHeader {
                name: "X-API-Key".into(),
                scheme: None,
            }),
            options_schema: json!({
                "type": "object",
                "properties": {
                    "type": { "type": "string", "enum": ["search", "news"] },
                    "gl": { "type": "string", "minLength": 2, "maxLength": 2 },
                    "hl": { "type": "string", "minLength": 2 },
                    "tbs": { "type": "string", "enum": ["qdr:h", "qdr:d", "qdr:w", "qdr:m", "qdr:y"] }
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
            .ok_or_else(|| ToolError::DefinitiveFailure("Serper API key is missing".into()))?
            .clone();
        execute_serper_search("https://google.serper.dev", request, credential).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::web::WebSearchUserLocation;
    use std::sync::{Arc, Mutex};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    #[tokio::test]
    async fn serper_sends_x_api_key_maps_user_location_and_routes_news_endpoint() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let seen = Arc::new(Mutex::new(String::new()));
        let seen_bg = seen.clone();

        let _server = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut buf = vec![0u8; 8192];
            let n = stream.read(&mut buf).await.unwrap();
            *seen_bg.lock().unwrap() = String::from_utf8_lossy(&buf[..n]).into_owned();
            let body = r#"{"news":[{"title":"Launch","link":"https://news.example.com/1","snippet":"Released today","date":"2 hours ago"}]}"#;
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            let _ = stream.write_all(resp.as_bytes()).await;
        });

        let results = execute_serper_search(
            &format!("http://{addr}"),
            WebSearchRequest {
                query: "rust release".into(),
                count: 3,
                options: json!({"type": "news", "hl": "en", "tbs": "qdr:w"}),
                user_location: Some(WebSearchUserLocation {
                    country: Some("JP".into()),
                    city: None,
                    region: None,
                    timezone: None,
                }),
                domain_filters: Vec::new(),
            },
            Credential::Header {
                name: "X-API-Key".into(),
                value: "serper-key".into(),
            },
        )
        .await
        .unwrap();

        assert_eq!(results.len(), 1);
        assert_eq!(results[0].url, "https://news.example.com/1");
        assert!(results[0].snippet.contains("[2 hours ago] Released today"));
        let req = seen.lock().unwrap();
        assert!(req.starts_with("POST /news "));
        assert!(req.contains("x-api-key: serper-key") || req.contains("X-API-Key: serper-key"));
        assert!(req.contains("\"gl\":\"jp\""));
    }
}
