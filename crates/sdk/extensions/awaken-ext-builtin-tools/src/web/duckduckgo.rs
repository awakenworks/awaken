// @formal surface requirement=runtime.builtin_tools.tool_registration
// @formal reason: Credential-free DuckDuckGo Instant Answer adapter over awaken-outbound-http.
//! Credential-free DuckDuckGo Instant Answer search adapter and response normalization.

use async_trait::async_trait;
use awaken_agent_contract::credential::Credential;
use awaken_outbound_http::{ExternalHttpClient, JsonRequest, status_is_retryable};
use awaken_tool_contract::tool::ToolError;
use serde::Deserialize;
use serde_json::json;

use super::{
    DEFAULT_WEB_SEARCH_TIMEOUT, DUCKDUCKGO_PROVIDER_ID, MAX_SEARCH_RESPONSE_BYTES,
    WebSearchCredentialRequirement, WebSearchProvider, WebSearchProviderDescriptor,
    WebSearchRequest, WebSearchResult,
};

pub struct DuckDuckGoProvider;

#[derive(Deserialize, Default)]
struct DdgResponse {
    #[serde(default, rename = "Heading")]
    heading: String,
    #[serde(default, rename = "AbstractText")]
    abstract_text: String,
    #[serde(default, rename = "AbstractURL")]
    abstract_url: String,
    #[serde(default, rename = "RelatedTopics")]
    related_topics: Vec<DdgTopic>,
}

#[derive(Deserialize, Default)]
struct DdgTopic {
    #[serde(default, rename = "Text")]
    text: String,
    #[serde(default, rename = "FirstURL")]
    first_url: String,
}

fn normalize_results(response: DdgResponse, count: usize) -> Vec<WebSearchResult> {
    let mut results = Vec::new();
    if !response.abstract_text.is_empty() {
        results.push(WebSearchResult {
            title: response.heading,
            url: response.abstract_url,
            snippet: response.abstract_text,
        });
    }
    results.extend(
        response
            .related_topics
            .into_iter()
            .filter(|topic| !topic.text.is_empty())
            .map(|topic| WebSearchResult {
                title: topic.text.clone(),
                url: topic.first_url,
                snippet: topic.text,
            }),
    );
    results.truncate(count);
    results
}

#[async_trait]
impl WebSearchProvider for DuckDuckGoProvider {
    fn descriptor(&self) -> WebSearchProviderDescriptor {
        WebSearchProviderDescriptor {
            id: DUCKDUCKGO_PROVIDER_ID.into(),
            label: "DuckDuckGo Instant Answer (free demo)".into(),
            credential: WebSearchCredentialRequirement::None,
            options_schema: json!({ "type": "object", "additionalProperties": false }),
        }
    }

    async fn search(
        &self,
        request: WebSearchRequest,
        _credential: Option<&Credential>,
    ) -> Result<Vec<WebSearchResult>, ToolError> {
        let mut url = url::Url::parse("https://api.duckduckgo.com/")
            .expect("constant DuckDuckGo endpoint URL");
        {
            let mut pairs = url.query_pairs_mut();
            pairs.append_pair("q", &request.query);
            pairs.append_pair("format", "json");
            pairs.append_pair("no_html", "1");
            pairs.append_pair("no_redirect", "1");
        }
        let client = ExternalHttpClient::for_target(url.as_str(), DEFAULT_WEB_SEARCH_TIMEOUT)
            .map_err(|err| {
                ToolError::UnavailableBeforeDispatch(format!("DuckDuckGo client: {err}"))
            })?;
        let http_request = JsonRequest::get(url.as_str()).header("Accept", "application/json");
        let reply = client
            .send_bounded(&http_request, MAX_SEARCH_RESPONSE_BYTES)
            .await
            .map_err(|err| {
                ToolError::UnavailableBeforeDispatch(format!("DuckDuckGo search: {err}"))
            })?;
        if !reply.is_success() {
            let message = format!("DuckDuckGo search HTTP {}", reply.status());
            return Err(if status_is_retryable(reply.status()) {
                ToolError::UnavailableBeforeDispatch(message)
            } else {
                ToolError::DefinitiveFailure(message)
            });
        }
        let response: DdgResponse = serde_json::from_str(reply.body()).map_err(|err| {
            ToolError::DefinitiveFailure(format!("parse DuckDuckGo search: {err}"))
        })?;
        Ok(normalize_results(response, request.count))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn response_normalizes_abstract_and_topics() {
        // Cause/effect rule D1: one abstract plus one non-empty related topic,
        // with a limit above both, yields two normalized results in source
        // order. Normalization remains owned by the provider adapter.
        let results = normalize_results(
            DdgResponse {
                heading: "Rust".into(),
                abstract_text: "A language".into(),
                abstract_url: "https://rust-lang.org".into(),
                related_topics: vec![DdgTopic {
                    text: "Cargo".into(),
                    first_url: "https://doc.rust-lang.org/cargo".into(),
                }],
            },
            8,
        );
        assert_eq!(results.len(), 2, "D1");
        assert_eq!(results[0].title, "Rust", "D1");
        assert_eq!(results[1].url, "https://doc.rust-lang.org/cargo", "D1");
    }
}
