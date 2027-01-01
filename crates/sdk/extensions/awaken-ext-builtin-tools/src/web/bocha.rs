// @formal surface requirement=runtime.builtin_tools.tool_registration
// @formal reason: Bocha search provider implements the existing WebSearchProvider port over
// @formal reason: awaken-outbound-http; Vault resolution and domain post-filtering remain upstream.
//! Bocha (博查) Web Search provider adapter for high-quality Chinese and general web search.

use async_trait::async_trait;
use awaken_agent_contract::credential::{Credential, CredentialUsage};
use awaken_outbound_http::{ExternalHttpClient, JsonRequest, status_is_retryable};
use awaken_tool_contract::tool::ToolError;
use serde::Deserialize;
use serde_json::{Value, json};

use super::{
    BOCHA_PROVIDER_ID, DEFAULT_WEB_SEARCH_TIMEOUT, MAX_SEARCH_RESPONSE_BYTES,
    WebSearchCredentialRequirement, WebSearchProvider, WebSearchProviderDescriptor,
    WebSearchRequest, WebSearchResult, query_with_domain_pushdown,
};

pub struct BochaSearchProvider;

#[derive(Deserialize, Default)]
struct BochaEnvelope {
    #[serde(default)]
    data: Option<BochaData>,
    #[serde(default, rename = "webPages")]
    web_pages: Option<BochaWebPages>,
}

#[derive(Deserialize, Default)]
struct BochaData {
    #[serde(default, rename = "webPages")]
    web_pages: Option<BochaWebPages>,
}

#[derive(Deserialize, Default)]
struct BochaWebPages {
    #[serde(default)]
    value: Vec<BochaWebPage>,
}

#[derive(Deserialize, Default)]
struct BochaWebPage {
    #[serde(default)]
    name: String,
    #[serde(default)]
    url: String,
    #[serde(default)]
    snippet: String,
    #[serde(default)]
    summary: Option<String>,
    #[serde(default, rename = "datePublished")]
    date_published: Option<String>,
}

async fn execute_bocha_search(
    endpoint: &str,
    request: WebSearchRequest,
    credential: Credential,
) -> Result<Vec<WebSearchResult>, ToolError> {
    let (header_name, header_value) = credential
        .header()
        .ok_or_else(|| ToolError::DefinitiveFailure("Bocha API credential is missing".into()))?;

    let effective_query = query_with_domain_pushdown(&request.query, &request.domain_filters);
    let summary = request
        .options
        .get("summary")
        .and_then(Value::as_bool)
        .unwrap_or(true);
    let freshness = request
        .options
        .get("freshness")
        .and_then(Value::as_str)
        .unwrap_or("noLimit");

    let payload = json!({
        "query": effective_query,
        "freshness": freshness,
        "summary": summary,
        "count": request.count,
    });
    let body = serde_json::to_string(&payload)
        .map_err(|err| ToolError::DefinitiveFailure(format!("encode Bocha request: {err}")))?;

    let client = ExternalHttpClient::for_target(endpoint, DEFAULT_WEB_SEARCH_TIMEOUT)
        .map_err(|err| ToolError::UnavailableBeforeDispatch(format!("Bocha client: {err}")))?;
    let http_request = JsonRequest::post(endpoint)
        .header("Accept", "application/json")
        .header(header_name, header_value)
        .json_body(body);
    let reply = client
        .send_bounded(&http_request, MAX_SEARCH_RESPONSE_BYTES)
        .await
        .map_err(|err| ToolError::UnavailableBeforeDispatch(format!("Bocha search: {err}")))?;
    if !reply.is_success() {
        let message = format!("Bocha search HTTP {}", reply.status());
        return Err(if status_is_retryable(reply.status()) {
            ToolError::UnavailableBeforeDispatch(message)
        } else {
            ToolError::DefinitiveFailure(message)
        });
    }
    let parsed: BochaEnvelope = serde_json::from_str(reply.body())
        .map_err(|err| ToolError::DefinitiveFailure(format!("parse Bocha search: {err}")))?;
    let pages = parsed
        .data
        .and_then(|d| d.web_pages)
        .or(parsed.web_pages)
        .unwrap_or_default()
        .value;

    Ok(pages
        .into_iter()
        .map(|page| {
            let text = page
                .summary
                .filter(|s| !s.trim().is_empty())
                .unwrap_or(page.snippet);
            let snippet = match page.date_published.filter(|d| !d.trim().is_empty()) {
                Some(date) => format!("[{date}] {text}"),
                None => text,
            };
            WebSearchResult {
                title: page.name,
                url: page.url,
                snippet,
            }
        })
        .collect())
}

#[async_trait]
impl WebSearchProvider for BochaSearchProvider {
    fn descriptor(&self) -> WebSearchProviderDescriptor {
        WebSearchProviderDescriptor {
            id: BOCHA_PROVIDER_ID.into(),
            label: "Bocha Web Search (博查)".into(),
            credential: WebSearchCredentialRequirement::Exact(CredentialUsage::HttpHeader {
                name: "Authorization".into(),
                scheme: Some("Bearer".into()),
            }),
            options_schema: json!({
                "type": "object",
                "properties": {
                    "freshness": { "type": "string", "enum": ["noLimit", "oneDay", "oneWeek", "oneMonth", "oneYear"] },
                    "summary": { "type": "boolean" }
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
            .ok_or_else(|| ToolError::DefinitiveFailure("Bocha API key is missing".into()))?
            .clone();
        execute_bocha_search("https://api.bochaai.com/v1/web-search", request, credential).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::web::WebDomainFilter;
    use std::sync::{Arc, Mutex};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    #[tokio::test]
    async fn bocha_prefers_summary_pushes_site_filter_and_marks_503_retryable() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let seen = Arc::new(Mutex::new(String::new()));
        let seen_bg = seen.clone();

        let _server = tokio::spawn(async move {
            for status in [200u16, 503] {
                let (mut stream, _) = listener.accept().await.unwrap();
                let mut buf = vec![0u8; 8192];
                let n = stream.read(&mut buf).await.unwrap();
                if status == 200 {
                    *seen_bg.lock().unwrap() = String::from_utf8_lossy(&buf[..n]).into_owned();
                }
                let (head, body) = if status == 200 {
                    (
                        "HTTP/1.1 200 OK",
                        r#"{"data":{"webPages":{"value":[{"name":"中文文档","url":"https://docs.example.cn/guide","snippet":"短摘要","summary":"完整中文正文摘要","datePublished":"2026-12-01"}]}}}"#,
                    )
                } else {
                    ("HTTP/1.1 503 Service Unavailable", r#"{"message":"busy"}"#)
                };
                let resp = format!(
                    "{head}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = stream.write_all(resp.as_bytes()).await;
            }
        });

        let endpoint = format!("http://{addr}/v1/web-search");
        let cred = Credential::Header {
            name: "Authorization".into(),
            value: "Bearer sk-bocha".into(),
        };
        let req = WebSearchRequest {
            query: "Awaken 架构".into(),
            count: 4,
            options: json!({"freshness": "oneWeek", "summary": true}),
            user_location: None,
            domain_filters: vec![WebDomainFilter::Allow(vec!["docs.example.cn".into()])],
        };

        let results = execute_bocha_search(&endpoint, req.clone(), cred.clone())
            .await
            .unwrap();
        assert_eq!(results.len(), 1);
        assert_eq!(results[0].title, "中文文档");
        assert!(results[0].snippet.contains("完整中文正文摘要"));
        assert!(results[0].snippet.contains("[2026-12-01]"));
        assert!(seen.lock().unwrap().contains("site:docs.example.cn"));

        let err = execute_bocha_search(&endpoint, req, cred)
            .await
            .unwrap_err();
        assert!(matches!(err, ToolError::UnavailableBeforeDispatch(_)));
    }
}
