// @formal evidence llm.inference_budget_requires_positive_response_before_actual_watchdog
use async_trait::async_trait;
use awaken_agent_contract::agent::content::{
    ContentBlock, DocumentSource, ImageSource, SearchResultContent,
};
use awaken_agent_contract::agent::message::Role;
use awaken_agent_contract::audit::model_request::TokenUsage;
use awaken_runtime_contract::llm::{
    AssistantOutput, ChatRequest, ChatResponse, Error, LlmExecutor,
};
use awaken_runtime_contract::model_operation::{ModelExecutionEvidence, NoDispatchProof};
use awaken_runtime_contract::resolved::ProviderServerTool;
#[cfg(test)]
use awaken_runtime_contract::resolved::{
    OpenRouterSearchEngine, OpenRouterWebFetchParameters, OpenRouterWebSearchParameters,
};
use reqwest::Url;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::error_classification::{WireFailure, classify_wire_failure};
use crate::stop_reason::{
    ProviderStopClass, map_responses_terminal_stop_reason, project_stop_class,
};

/// Dedicated OpenAI Responses API adapter. It never aliases the Responses wire
/// onto the genai OpenAI Chat Completions adapter.
pub struct OpenAiResponsesExecutor {
    client: reqwest::Client,
    url: Url,
    authentication: String,
    provider_kind: String,
}

impl OpenAiResponsesExecutor {
    /// Construct an executor for one exact provider implementation of the
    /// Responses dialect. Provider-native server tools are admitted only when
    /// their descriptor names this same provider kind.
    pub fn from_materialized_endpoint(
        provider_kind: impl Into<String>,
        base_url: &str,
        authentication: impl Into<String>,
    ) -> Result<Self, Error> {
        let mut url = Url::parse(base_url)
            .map_err(|error| Error::Binding(format!("invalid Responses base URL: {error}")))?;
        if !url.path().trim_end_matches('/').ends_with("responses") {
            url.set_path(&format!("{}/responses", url.path().trim_end_matches('/')));
        }
        let client = crate::model_http_client()?;
        Ok(Self {
            client,
            url,
            authentication: authentication.into(),
            provider_kind: provider_kind.into(),
        })
    }

    async fn execute(&self, request: &ChatRequest) -> Result<ResponsesResponse, Error> {
        let deadline = crate::inference_budget::current_attempt_timing()?
            .response_deadline()
            .instant();
        let body = request_body_for_provider(request, &self.provider_kind).map_err(|error| {
            // Nothing was encoded, so nothing reached the transport.
            error.with_execution_evidence(ModelExecutionEvidence::NotDispatched(
                NoDispatchProof::request_projection(),
            ))
        })?;
        let (status, headers, text) = tokio::time::timeout_at(deadline, async {
            let response = self
                .client
                .post(self.url.clone())
                .bearer_auth(&self.authentication)
                .json(&body)
                .send()
                .await
                .map_err(|error| {
                    classify_wire_failure(WireFailure::transport(&error.without_url()))
                })?;
            let status = response.status();
            let headers = response.headers().clone();
            let text = response.text().await.map_err(reqwest::Error::without_url);
            Ok::<_, Error>((status, headers, text))
        })
        .await
        .map_err(|_| {
            Error::Timeout("Responses call exceeded its complete-response budget".into())
        })??;
        if !status.is_success() {
            let (body, complete) = match &text {
                Ok(text) => (text.as_str().into(), true),
                Err(error) => (format!("failed to read error body: {error}").into(), false),
            };
            return Err(classify_wire_failure(WireFailure {
                status: Some(status),
                headers: Some(&headers),
                body,
                complete,
                unsent: false,
            }));
        }
        let text = text.map_err(|error| Error::Provider(error.to_string()))?;
        serde_json::from_str(&text)
            .map_err(|error| Error::Provider(format!("invalid Responses JSON: {error}")))
    }
}

#[async_trait]
impl LlmExecutor for OpenAiResponsesExecutor {
    fn effect_scope(
        &self,
        request: &ChatRequest,
    ) -> awaken_runtime_contract::model_operation::ModelEffectScope {
        crate::provider_model_effect_scope(
            &self.provider_kind,
            "open_ai_responses",
            "openai",
            request,
        )
    }

    async fn infer(&self, request: ChatRequest) -> Result<ChatResponse, Error> {
        response_from_wire(self.execute(&request).await?)
    }
}

#[derive(Debug, Serialize)]
struct ResponsesRequest {
    model: String,
    input: Vec<ResponseInputItem>,
    store: bool,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    tools: Vec<ResponseTool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    text: Option<ResponsesTextOptions>,
}

#[derive(Debug, Serialize)]
struct ResponsesTextOptions {
    format: ResponsesTextFormat,
}

#[derive(Debug, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum ResponsesTextFormat {
    JsonObject,
    JsonSchema {
        name: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        description: Option<String>,
        schema: Value,
        strict: bool,
    },
}

#[derive(Debug, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum ResponseInputItem {
    Message {
        role: ResponseRole,
        content: ResponseMessageContent,
    },
    FunctionCall {
        call_id: String,
        name: String,
        arguments: String,
    },
    FunctionCallOutput {
        call_id: String,
        output: ResponseFunctionOutput,
    },
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "snake_case")]
enum ResponseRole {
    System,
    User,
    Assistant,
}

#[derive(Debug, Serialize)]
#[serde(untagged)]
enum ResponseMessageContent {
    Text(String),
    Blocks(Vec<ResponseInputContent>),
}

#[derive(Debug, Serialize)]
#[serde(untagged)]
enum ResponseFunctionOutput {
    Text(String),
    Blocks(Vec<ResponseInputContent>),
}

#[derive(Debug, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum ResponseInputContent {
    #[serde(rename = "input_text")]
    Text { text: String },
    #[serde(rename = "input_image")]
    Image { image_url: String },
    #[serde(rename = "input_file")]
    File {
        #[serde(skip_serializing_if = "Option::is_none")]
        filename: Option<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        file_data: Option<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        file_url: Option<String>,
    },
}

#[derive(Debug, Serialize)]
#[serde(untagged)]
enum ResponseTool {
    Function {
        #[serde(rename = "type")]
        kind: ResponseToolType,
        name: String,
        description: String,
        parameters: Value,
        strict: bool,
    },
    NativeWebSearch {
        #[serde(rename = "type")]
        kind: NativeWebSearchType,
        #[serde(skip_serializing_if = "Option::is_none")]
        filters: Option<OpenAiWebSearchFilters>,
        #[serde(skip_serializing_if = "Option::is_none")]
        search_context_size: Option<awaken_runtime_contract::resolved::OpenRouterSearchContextSize>,
        #[serde(skip_serializing_if = "Option::is_none")]
        external_web_access: Option<bool>,
        #[serde(skip_serializing_if = "Option::is_none")]
        user_location: Option<OpenAiUserLocationWire>,
    },
    OpenRouterToolSearch {
        #[serde(rename = "type")]
        kind: OpenRouterToolSearchType,
        #[serde(skip_serializing_if = "Option::is_none")]
        parameters: Option<OpenRouterToolSearchParameters>,
    },
    OpenRouterWebSearch {
        #[serde(rename = "type")]
        kind: OpenRouterWebSearchType,
        #[serde(
            skip_serializing_if = "awaken_runtime_contract::resolved::OpenRouterWebSearchParameters::is_empty"
        )]
        parameters: awaken_runtime_contract::resolved::OpenRouterWebSearchParameters,
    },
    OpenRouterWebFetch {
        #[serde(rename = "type")]
        kind: OpenRouterWebFetchType,
        #[serde(
            skip_serializing_if = "awaken_runtime_contract::resolved::OpenRouterWebFetchParameters::is_empty"
        )]
        parameters: awaken_runtime_contract::resolved::OpenRouterWebFetchParameters,
    },
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "snake_case")]
enum ResponseToolType {
    Function,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "snake_case")]
enum NativeWebSearchType {
    WebSearch,
}

#[derive(Debug, Serialize)]
struct OpenAiWebSearchFilters {
    allowed_domains: Vec<String>,
}

#[derive(Debug, Serialize)]
struct OpenAiUserLocationWire {
    #[serde(rename = "type")]
    kind: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    country: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    city: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    region: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    timezone: Option<String>,
}

#[derive(Debug, Serialize)]
enum OpenRouterToolSearchType {
    #[serde(rename = "openrouter:tool_search")]
    ToolSearch,
}

#[derive(Debug, Serialize)]
enum OpenRouterWebSearchType {
    #[serde(rename = "openrouter:web_search")]
    WebSearch,
}

#[derive(Debug, Serialize)]
enum OpenRouterWebFetchType {
    #[serde(rename = "openrouter:web_fetch")]
    WebFetch,
}

#[derive(Debug, Serialize)]
struct OpenRouterToolSearchParameters {
    max_results: u8,
}

#[cfg(test)]
fn request_body(request: &ChatRequest) -> Result<ResponsesRequest, Error> {
    request_body_for_provider(request, "openai")
}

fn request_body_for_provider(
    request: &ChatRequest,
    provider_kind: &str,
) -> Result<ResponsesRequest, Error> {
    let mut items = Vec::new();
    for message in &request.messages {
        let mut text = String::new();
        let mut media = Vec::new();
        for block in &message.content {
            match block {
                ContentBlock::Text { text: value } => text.push_str(value),
                ContentBlock::Image { source } => media.push(image_content(source)?),
                ContentBlock::Document { source, title, .. } => {
                    media.push(document_content(source, title.as_deref())?)
                }
                ContentBlock::SearchResult {
                    source,
                    title,
                    content,
                    ..
                } => media.push(ResponseInputContent::Text {
                    text: render_search_result(source, title, content),
                }),
                ContentBlock::ToolReference { tool_name } => {
                    text.push_str(&format!("Deferred tool `{tool_name}` is now available."));
                }
                ContentBlock::Redacted | ContentBlock::Thinking { .. } => {}
                ContentBlock::ToolUse { id, name, input } => {
                    items.push(ResponseInputItem::FunctionCall {
                        call_id: id.clone(),
                        name: name.clone(),
                        arguments: serde_json::to_string(input)
                            .map_err(|error| Error::InvalidRequest(error.to_string()))?,
                    });
                }
                ContentBlock::ToolResult {
                    tool_use_id,
                    content,
                    is_error,
                } => items.push(ResponseInputItem::FunctionCallOutput {
                    call_id: tool_use_id.clone(),
                    output: tool_output(content, *is_error)?,
                }),
            }
        }
        if !text.is_empty() || !media.is_empty() {
            let role = match message.role {
                Role::System => ResponseRole::System,
                Role::User | Role::Tool => ResponseRole::User,
                Role::Assistant => ResponseRole::Assistant,
            };
            let content = if media.is_empty() {
                ResponseMessageContent::Text(text)
            } else {
                let mut content = Vec::new();
                if !text.is_empty() {
                    content.push(ResponseInputContent::Text { text });
                }
                content.extend(media);
                ResponseMessageContent::Blocks(content)
            };
            items.push(ResponseInputItem::Message { role, content });
        }
    }
    let tools = request
        .tools
        .iter()
        .map(|tool| {
            if let Some(projection) = &tool.provider_server_tool {
                if projection.provider_kind() != provider_kind {
                    return Err(Error::Binding(format!(
                        "tool `{}` requires provider `{}` but exact route uses `{provider_kind}`",
                        tool.id,
                        projection.provider_kind()
                    )));
                }
                return Ok(match projection {
                    ProviderServerTool::OpenAiWebSearch
                    | ProviderServerTool::DeepSeekResponsesWebSearch => {
                        ResponseTool::NativeWebSearch {
                            kind: NativeWebSearchType::WebSearch,
                            filters: None,
                            search_context_size: None,
                            external_web_access: None,
                            user_location: None,
                        }
                    }
                    ProviderServerTool::OpenAiWebSearchConfigured { parameters } => {
                        ResponseTool::NativeWebSearch {
                            kind: NativeWebSearchType::WebSearch,
                            filters: (!parameters.allowed_domains.is_empty()).then(|| {
                                OpenAiWebSearchFilters {
                                    allowed_domains: parameters.allowed_domains.clone(),
                                }
                            }),
                            search_context_size: parameters.search_context_size,
                            external_web_access: parameters.external_web_access,
                            user_location: parameters
                                .user_location
                                .as_ref()
                                .filter(|loc| !loc.is_empty())
                                .map(|loc| OpenAiUserLocationWire {
                                    kind: "approximate",
                                    country: loc.country.clone(),
                                    city: loc.city.clone(),
                                    region: loc.region.clone(),
                                    timezone: loc.timezone.clone(),
                                }),
                        }
                    }
                    ProviderServerTool::AnthropicWebSearch
                    | ProviderServerTool::DeepSeekAnthropicWebSearch
                    | ProviderServerTool::GeminiWebSearch
                    | ProviderServerTool::VertexWebSearch => {
                        return Err(Error::Binding(format!(
                            "tool `{}` requires a non-Responses native adapter",
                            tool.id
                        )));
                    }
                    ProviderServerTool::OpenRouterToolSearch { max_results } => {
                        ResponseTool::OpenRouterToolSearch {
                            kind: OpenRouterToolSearchType::ToolSearch,
                            parameters: max_results.map(|limit| OpenRouterToolSearchParameters {
                                max_results: limit.get(),
                            }),
                        }
                    }
                    ProviderServerTool::OpenRouterWebSearch { parameters } => {
                        ResponseTool::OpenRouterWebSearch {
                            kind: OpenRouterWebSearchType::WebSearch,
                            parameters: parameters.clone(),
                        }
                    }
                    ProviderServerTool::OpenRouterWebFetch { parameters } => {
                        ResponseTool::OpenRouterWebFetch {
                            kind: OpenRouterWebFetchType::WebFetch,
                            parameters: parameters.clone(),
                        }
                    }
                });
            }
            Ok(ResponseTool::Function {
                kind: ResponseToolType::Function,
                name: tool.id.clone(),
                description: tool.description.clone(),
                parameters: tool.model_parameters(),
                strict: false,
            })
        })
        .collect::<Result<Vec<_>, Error>>()?;
    let controls = awaken_runtime_contract::llm::current_inference_call_controls();
    let text = match controls.response_format {
        None | Some(awaken_runtime_contract::agent_bindings::ResponseFormat::Text) => None,
        Some(ref format) => {
            format.validate().map_err(Error::InvalidRequest)?;
            match format {
                awaken_runtime_contract::agent_bindings::ResponseFormat::Text => None,
                awaken_runtime_contract::agent_bindings::ResponseFormat::JsonObject => {
                    Some(ResponsesTextOptions {
                        format: ResponsesTextFormat::JsonObject,
                    })
                }
                awaken_runtime_contract::agent_bindings::ResponseFormat::JsonSchema {
                    name,
                    description,
                    schema,
                    strict,
                } => Some(ResponsesTextOptions {
                    format: ResponsesTextFormat::JsonSchema {
                        name: name.clone(),
                        description: description
                            .as_ref()
                            .filter(|d| !d.trim().is_empty())
                            .cloned(),
                        schema: schema.clone(),
                        strict: *strict,
                    },
                }),
            }
        }
    };
    Ok(ResponsesRequest {
        model: request.model_binding.identity().1.to_owned(),
        input: items,
        store: false,
        tools,
        text,
    })
}

fn image_content(source: &ImageSource) -> Result<ResponseInputContent, Error> {
    let image_url = match source {
        ImageSource::Url { url } => url.clone(),
        ImageSource::Base64 { media_type, data } => {
            format!("data:{media_type};base64,{data}")
        }
        ImageSource::File { file_id } => {
            return Err(unmaterialized_file(file_id));
        }
    };
    Ok(ResponseInputContent::Image { image_url })
}

fn document_content(
    source: &DocumentSource,
    title: Option<&str>,
) -> Result<ResponseInputContent, Error> {
    let default_filename = || title.unwrap_or("document").to_owned();
    match source {
        DocumentSource::Base64 { media_type, data } => Ok(ResponseInputContent::File {
            filename: Some(default_filename()),
            file_data: Some(format!("data:{media_type};base64,{data}")),
            file_url: None,
        }),
        DocumentSource::Text { media_type, data } => {
            use base64::Engine as _;
            Ok(ResponseInputContent::File {
                filename: Some(title.unwrap_or("document.txt").to_owned()),
                file_data: Some(format!(
                    "data:{media_type};base64,{}",
                    base64::engine::general_purpose::STANDARD.encode(data)
                )),
                file_url: None,
            })
        }
        DocumentSource::Url { url } => Ok(ResponseInputContent::File {
            filename: None,
            file_data: None,
            file_url: Some(url.clone()),
        }),
        DocumentSource::File { file_id } => Err(unmaterialized_file(file_id)),
    }
}

fn tool_output(blocks: &[ContentBlock], is_error: bool) -> Result<ResponseFunctionOutput, Error> {
    let mut output = Vec::new();
    if is_error {
        output.push(ResponseInputContent::Text {
            text: "Tool execution failed.".into(),
        });
    }
    for block in blocks {
        match block {
            ContentBlock::Text { text } => {
                output.push(ResponseInputContent::Text { text: text.clone() })
            }
            ContentBlock::Image { source } => output.push(image_content(source)?),
            ContentBlock::Document { source, title, .. } => {
                output.push(document_content(source, title.as_deref())?);
            }
            ContentBlock::SearchResult {
                source,
                title,
                content,
                ..
            } => output.push(ResponseInputContent::Text {
                text: render_search_result(source, title, content),
            }),
            ContentBlock::ToolReference { tool_name } => {
                output.push(ResponseInputContent::Text {
                    text: format!("Deferred tool `{tool_name}` is now available."),
                });
            }
            ContentBlock::Redacted | ContentBlock::Thinking { .. } => {}
            ContentBlock::ToolUse { .. } | ContentBlock::ToolResult { .. } => {
                return Err(Error::InvalidRequest(
                    "Responses tool output cannot contain nested tool protocol blocks".into(),
                ));
            }
        }
    }
    if output.len() == 1
        && let ResponseInputContent::Text { text } = output.remove(0)
    {
        Ok(ResponseFunctionOutput::Text(text))
    } else {
        Ok(ResponseFunctionOutput::Blocks(output))
    }
}

fn render_search_result(source: &str, title: &str, content: &[SearchResultContent]) -> String {
    format!(
        "{title}\nSource: {source}\n{}",
        content
            .iter()
            .map(|part| part.text.as_str())
            .collect::<Vec<_>>()
            .join("\n")
    )
}

fn unmaterialized_file(file_id: &str) -> Error {
    Error::InvalidRequest(format!(
        "File {file_id} was not materialized before Responses dispatch"
    ))
}

#[derive(Debug, Deserialize)]
struct ResponsesResponse {
    status: Option<String>,
    output: Vec<ResponseOutputItem>,
    usage: Option<ResponseUsage>,
    incomplete_details: Option<ResponseIncompleteDetails>,
}

#[derive(Debug, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum ResponseOutputItem {
    Message {
        #[serde(default)]
        content: Vec<ResponseOutputContent>,
    },
    FunctionCall {
        call_id: String,
        name: String,
        arguments: String,
    },
    #[serde(other)]
    Unsupported,
}

#[derive(Debug, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum ResponseOutputContent {
    OutputText {
        text: String,
        #[serde(default)]
        annotations: Vec<ResponseAnnotation>,
    },
    #[serde(other)]
    Unsupported,
}

#[derive(Debug, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum ResponseAnnotation {
    UrlCitation {
        url: String,
        title: String,
    },
    #[serde(other)]
    Unsupported,
}

#[derive(Debug, Deserialize)]
struct ResponseUsage {
    #[serde(default)]
    input_tokens: u64,
    #[serde(default)]
    output_tokens: u64,
    input_tokens_details: Option<ResponseInputTokenDetails>,
}

#[derive(Debug, Deserialize)]
struct ResponseInputTokenDetails {
    #[serde(default)]
    cached_tokens: u64,
}

#[derive(Debug, Deserialize)]
struct ResponseIncompleteDetails {
    reason: Option<String>,
}

#[cfg(test)]
fn response_from_value(value: Value) -> Result<ChatResponse, Error> {
    let wire: ResponsesResponse = serde_json::from_value(value)
        .map_err(|error| Error::Provider(format!("invalid Responses JSON: {error}")))?;
    response_from_wire(wire)
}

fn response_from_wire(wire: ResponsesResponse) -> Result<ChatResponse, Error> {
    // One receipt per decoded body, minted from the wire status before any of
    // this body's output is read. Every terminal diagnosis below reuses it
    // instead of re-asserting termination from a local parse failure.
    let (terminal_stop_reason, receipt) = map_responses_terminal_stop_reason(
        wire.status.as_deref(),
        wire.incomplete_details
            .as_ref()
            .and_then(|details| details.reason.as_deref()),
    )?;
    let mut blocks = Vec::new();
    for item in wire.output {
        match item {
            ResponseOutputItem::Message { content } => {
                for content in content {
                    if let ResponseOutputContent::OutputText { text, annotations } = content {
                        blocks.push(ContentBlock::text(text));
                        blocks.extend(annotations.into_iter().filter_map(|annotation| {
                            let ResponseAnnotation::UrlCitation { url, title } = annotation else {
                                return None;
                            };
                            Some(ContentBlock::SearchResult {
                                source: url,
                                title,
                                content: Vec::new(),
                                citations:
                                    awaken_agent_contract::agent::content::SearchResultCitations {
                                        enabled: true,
                                    },
                            })
                        }));
                    }
                }
            }
            ResponseOutputItem::FunctionCall {
                call_id,
                name,
                arguments,
            } => {
                let arguments = serde_json::from_str(&arguments).map_err(|error| {
                    Error::Provider(format!("function_call arguments are invalid JSON: {error}"))
                        .with_execution_evidence(ModelExecutionEvidence::Terminated(receipt))
                })?;
                blocks.push(ContentBlock::tool_use(call_id, name, arguments));
            }
            ResponseOutputItem::Unsupported => {}
        }
    }
    let usage = wire.usage.map(|usage| TokenUsage {
        prompt_tokens: usage.input_tokens,
        completion_tokens: usage.output_tokens,
        cache_read_tokens: usage
            .input_tokens_details
            .map_or(0, |details| details.cached_tokens),
        cache_creation_tokens: 0,
    });
    let stop_reason = if blocks
        .iter()
        .any(|block| matches!(block, ContentBlock::ToolUse { .. }))
    {
        project_stop_class(ProviderStopClass::ToolCall)
    } else {
        Some(terminal_stop_reason)
    };
    Ok(ChatResponse {
        output: AssistantOutput::from_blocks(blocks),
        usage,
        stop_reason,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use awaken_runtime_contract::llm::{ChatMessage, LlmExecutor, StopReason};
    use awaken_runtime_contract::resolved::{ModelBinding, ToolDescriptor};
    use serde_json::json;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    /// Every terminal diagnosis in this dialect rests on the status token the
    /// provider put on the wire, so the expected evidence is one minted
    /// receipt whose recorded wire fact is `Status`.
    fn terminated_by_status() -> ModelExecutionEvidence {
        ModelExecutionEvidence::Terminated(
            awaken_runtime_contract::model_operation::TerminalReceipt::from_wire_status(Some(
                "failed",
            ))
            .unwrap(),
        )
    }

    fn request(messages: Vec<ChatMessage>) -> ChatRequest {
        ChatRequest {
            model_binding: ModelBinding::new("openai", "gpt-exact", "genai"),
            inference: Default::default(),
            messages,
            tools: Vec::new(),
        }
    }

    #[test]
    fn request_maps_multimodal_messages_tools_and_tool_results() {
        // Cause/effect graph and FMECA for Responses request projection:
        // C1=text/image/document input -> E1 typed input_* block; C2=tool result
        // text/image/document -> E2 typed function_call_output content; C3=search
        // result -> E3 deterministic citation-bearing text fallback; C4=logical
        // Awaken File -> E4 fail before HTTP. FMECA: passing an Awaken id as an
        // OpenAI id is cross-authority disclosure (critical, C4 gate); flattening
        // document/image tool output loses semantics (high, closed DTO list);
        // fabricating OpenAI search result wire is protocol-invalid (high, E3).
        // Decision rule O1=C1+C2+C3; O2=C4 is covered by the next test.
        // Constraints/invariants: the publication-pinned model and `store=false`
        // are unconditional; function arguments/schemas cross only as JSON and
        // Chat Completions is never selected by this projection.
        let mut request = request(vec![
            ChatMessage {
                role: Role::User,
                content: vec![
                    ContentBlock::text("look"),
                    ContentBlock::image_url("https://example.test/image.png"),
                ],
            },
            ChatMessage {
                role: Role::Assistant,
                content: vec![ContentBlock::tool_use(
                    "call_1",
                    "weather",
                    json!({"city":"Paris"}),
                )],
            },
            ChatMessage {
                role: Role::Tool,
                content: vec![ContentBlock::tool_result(
                    "call_1",
                    vec![
                        ContentBlock::text("sunny"),
                        ContentBlock::Document {
                            source: DocumentSource::Base64 {
                                media_type: "application/pdf".into(),
                                data: "cGRm".into(),
                            },
                            title: Some("weather.pdf".into()),
                            context: None,
                        },
                        ContentBlock::SearchResult {
                            source: "https://example.test/weather".into(),
                            title: "Weather".into(),
                            content: vec![SearchResultContent::text("clear")],
                            citations:
                                awaken_agent_contract::agent::content::SearchResultCitations {
                                    enabled: true,
                                },
                        },
                        ContentBlock::tool_reference("create_issue"),
                    ],
                )],
            },
        ]);
        request.tools.push(ToolDescriptor::pinned(
            "test",
            "weather",
            "Get weather",
            json!({"type":"object"}),
        ));
        let body = serde_json::to_value(request_body(&request).unwrap()).unwrap();
        assert_eq!(body["model"], "gpt-exact");
        assert_eq!(body["store"], false);
        assert_eq!(body["input"][0]["content"][0]["type"], "input_text");
        assert_eq!(body["input"][0]["content"][1]["type"], "input_image");
        assert_eq!(body["input"][1]["type"], "function_call");
        assert_eq!(body["input"][2]["type"], "function_call_output");
        assert_eq!(body["input"][2]["output"][1]["type"], "input_file");
        assert!(
            body["input"][2]["output"][2]["text"]
                .as_str()
                .unwrap()
                .contains("https://example.test/weather"),
            "O1/E3"
        );
        assert_eq!(
            body["input"][2]["output"][3]["text"], "Deferred tool `create_issue` is now available.",
            "OpenAI/OpenRouter-compatible projections retain the same tool_search style through a deterministic text fallback"
        );
        assert_eq!(body["tools"][0]["name"], "weather");
        // Cause/effect rule O1: a legacy zero-argument object descriptor is
        // projected through the same canonical ToolDescriptor schema owner.
        assert_eq!(body["tools"][0]["parameters"]["properties"], json!({}));
    }

    #[test]
    fn request_rejects_unmaterialized_awaken_file_ids() {
        // Test design — Cause: a neutral Document still carries an Awaken File
        // id rather than provider-ready bytes/URL. Effect: request construction
        // fails before HTTP. Constraints: local logical ids never masquerade as
        // OpenAI file ids across authorities. Decision rule O2=unmaterialized
        // File=>provider error with zero request side effect.
        let error = request_body(&request(vec![ChatMessage {
            role: Role::User,
            content: vec![ContentBlock::document_file("file-awaken")],
        }]))
        .expect_err("O2 logical File must not cross the provider boundary");
        assert!(
            error.to_string().contains("not materialized"),
            "O2: {error}"
        );
    }

    #[test]
    fn provider_server_tools_require_the_exact_provider() {
        // Cause/effect decision table: R1 exact OpenRouter projection + exact
        // OpenRouter route -> provider server wire; R2 the same descriptor on
        // any compatible non-OpenRouter route -> binding error before HTTP.
        let mut request = request(Vec::new());
        request.tools.push(
            ToolDescriptor::pinned(
                "builtin",
                "tool_search",
                "Search deferred tools",
                json!({"type":"object"}),
            )
            .with_provider_server_tool(ProviderServerTool::openrouter_tool_search(
                Some(
                    awaken_tool_contract::tool_discovery::ToolSearchLimit::new(5)
                        .expect("valid documented limit"),
                ),
            )),
        );
        request.tools.push(
            ToolDescriptor::pinned(
                "builtin",
                "web_search",
                "Search the web",
                json!({"type":"object"}),
            )
            .with_provider_server_tool(ProviderServerTool::openrouter_web_search(
                OpenRouterWebSearchParameters {
                    engine: Some(OpenRouterSearchEngine::Exa),
                    max_results: std::num::NonZeroU32::new(3),
                    ..Default::default()
                },
            )),
        );
        request.tools.push(
            ToolDescriptor::pinned(
                "builtin",
                "web_fetch",
                "Fetch a URL",
                json!({"type":"object"}),
            )
            .with_provider_server_tool(ProviderServerTool::openrouter_web_fetch(
                OpenRouterWebFetchParameters::default(),
            )),
        );
        let body = serde_json::to_value(
            request_body_for_provider(&request, "openrouter").expect("R1 exact route"),
        )
        .unwrap();
        assert_eq!(body["tools"][0]["type"], "openrouter:tool_search");
        assert_eq!(body["tools"][0]["parameters"]["max_results"], 5);
        assert_eq!(body["tools"][1]["type"], "openrouter:web_search");
        assert_eq!(body["tools"][1]["parameters"]["engine"], "exa");
        assert_eq!(body["tools"][1]["parameters"]["max_results"], 3);
        assert_eq!(body["tools"][2]["type"], "openrouter:web_fetch");
        assert!(
            body["tools"][2].get("parameters").is_none(),
            "empty typed parameters are omitted rather than serialized as an open JSON bag"
        );
        assert!(
            request_body_for_provider(&request, "openai")
                .unwrap_err()
                .to_string()
                .contains("requires provider `openrouter`"),
            "R2"
        );
    }

    #[test]
    fn openai_and_deepseek_responses_use_native_web_search_only_on_exact_routes() {
        for (provider, projection) in [
            ("openai", ProviderServerTool::OpenAiWebSearch),
            ("deepseek", ProviderServerTool::DeepSeekResponsesWebSearch),
        ] {
            let mut request = request(Vec::new());
            request.tools.push(
                ToolDescriptor::pinned(
                    "builtin",
                    "web_search",
                    "Search the web",
                    json!({"type":"object"}),
                )
                .with_provider_server_tool(projection),
            );
            let body = serde_json::to_value(
                request_body_for_provider(&request, provider).expect("exact native route"),
            )
            .expect("serialize request");
            assert_eq!(body["tools"], json!([{"type":"web_search"}]));

            let wrong_provider = if provider == "openai" {
                "deepseek"
            } else {
                "openai"
            };
            assert!(
                request_body_for_provider(&request, wrong_provider)
                    .unwrap_err()
                    .to_string()
                    .contains("requires provider"),
                "compatible Responses endpoint must not inherit another provider capability"
            );
        }
    }

    #[test]
    fn openai_configured_web_search_lowers_domains_location_and_overrides_on_openai_only() {
        use awaken_runtime_contract::resolved::{
            OpenAiWebSearchParameters, OpenRouterSearchContextSize, ProviderWebSearchUserLocation,
        };
        let mut request = request(Vec::new());
        request.tools.push(
            ToolDescriptor::pinned(
                "builtin",
                "web_search",
                "Search the web",
                json!({"type":"object"}),
            )
            .with_provider_server_tool(ProviderServerTool::openai_web_search_with(
                OpenAiWebSearchParameters {
                    allowed_domains: vec!["docs.rs".into(), "rust-lang.org".into()],
                    search_context_size: Some(OpenRouterSearchContextSize::High),
                    external_web_access: Some(true),
                    user_location: Some(ProviderWebSearchUserLocation {
                        country: Some("US".into()),
                        city: Some("Seattle".into()),
                        region: Some("WA".into()),
                        timezone: Some("America/Los_Angeles".into()),
                    }),
                },
            )),
        );
        let body = serde_json::to_value(
            request_body_for_provider(&request, "openai").expect("exact openai route"),
        )
        .expect("serialize request");
        assert_eq!(
            body["tools"][0],
            json!({
                "type": "web_search",
                "filters": { "allowed_domains": ["docs.rs", "rust-lang.org"] },
                "search_context_size": "high",
                "external_web_access": true,
                "user_location": {
                    "type": "approximate",
                    "country": "US",
                    "city": "Seattle",
                    "region": "WA",
                    "timezone": "America/Los_Angeles"
                }
            })
        );
        assert!(
            request_body_for_provider(&request, "deepseek").is_err(),
            "DeepSeek must not accept OpenAI-configured web search"
        );
    }

    #[test]
    fn responses_preserve_hosted_search_citations_as_neutral_results() {
        let response = response_from_value(json!({
            "status": "completed",
            "output": [{
                "type": "message",
                "content": [{
                    "type": "output_text",
                    "text": "Current result [1]",
                    "annotations": [{
                        "type": "url_citation",
                        "url": "https://example.test/current",
                        "title": "Current source",
                        "start_index": 15,
                        "end_index": 18
                    }]
                }]
            }]
        }))
        .expect("hosted-search response");
        assert_eq!(response.output.text_content(), "Current result [1]");
        assert!(matches!(
            &response.output.blocks[1],
            ContentBlock::SearchResult { source, title, .. }
                if source == "https://example.test/current" && title == "Current source"
        ));
    }

    #[test]
    fn portable_and_openrouter_native_tool_search_names_never_masquerade_as_each_other() {
        // Cause/effect table:
        // P1 ordinary `tool_search` on an exact OpenRouter Responses route ->
        // an application-executed function tool; P2 provider-owned projection
        // -> `openrouter:tool_search`; P3 either server projection on OpenAI ->
        // fail before HTTP. Keeping both spellings distinct prevents a local
        // task from being silently transferred to provider execution.
        let mut portable = request(Vec::new());
        portable.tools.push(ToolDescriptor::pinned(
            "builtin:presentation",
            awaken_runtime_contract::resolved::TOOL_SEARCH_ID,
            "Search the local deferred catalog",
            json!({"type":"object","properties":{"query":{"type":"string"}}}),
        ));
        let portable_body = serde_json::to_value(
            request_body_for_provider(&portable, "openrouter").expect("P1 portable projection"),
        )
        .expect("serialize portable request");
        assert_eq!(portable_body["tools"][0]["type"], "function");
        assert_eq!(portable_body["tools"][0]["name"], "tool_search");

        let mut native = request(Vec::new());
        native.tools.push(
            ToolDescriptor::pinned(
                "openrouter",
                "openrouter_tool_search",
                "OpenRouter-owned deferred catalog search",
                json!({"type":"object"}),
            )
            .with_provider_server_tool(ProviderServerTool::openrouter_tool_search(
                Some(
                    awaken_tool_contract::tool_discovery::ToolSearchLimit::new(5)
                        .expect("valid documented limit"),
                ),
            )),
        );
        let native_body = serde_json::to_value(
            request_body_for_provider(&native, "openrouter").expect("P2 native projection"),
        )
        .expect("serialize native request");
        assert_eq!(native_body["tools"][0]["type"], "openrouter:tool_search");
        assert_eq!(native_body["tools"][0]["parameters"]["max_results"], 5);
        assert!(request_body_for_provider(&native, "openai").is_err(), "P3");
    }

    /// Response decision table and FMECA: R1=completed text -> NaturalEnd; R2=valid
    /// function call -> typed ToolUse; R3=incomplete max tokens -> MaxTokens;
    /// R4=content filter -> ContentFilter; R5=missing required output or invalid
    /// function JSON -> provider error. Silent success on R5 is critical; typed
    /// deserialization and fail-closed argument parsing mitigate it. This test
    /// owns R1-R3; the following two tests own R4-R5.
    /// Constraints/invariants: output order and typed tool arguments are
    /// preserved; malformed required data never degrades to successful text.
    #[test]
    fn response_folds_text_tools_usage_and_incomplete_reason() {
        let response = response_from_value(json!({
            "status":"incomplete", "incomplete_details":{"reason":"max_output_tokens"},
            "output":[{"type":"message","content":[{"type":"output_text","text":"hello"}]}],
            "usage":{"input_tokens":12,"output_tokens":3,"input_tokens_details":{"cached_tokens":4}}
        }))
        .unwrap();
        assert_eq!(response.output.text_content(), "hello");
        assert_eq!(response.stop_reason, Some(StopReason::MaxTokens));
        assert_eq!(response.usage.unwrap().cache_read_tokens, 4);

        let response = response_from_value(json!({
            "status":"completed",
            "output":[{"type":"function_call","call_id":"call_1","name":"weather","arguments":"{\"city\":\"Paris\"}"}]
        }))
        .unwrap();
        assert_eq!(response.stop_reason, Some(StopReason::ToolUse));
        assert_eq!(response.output.tool_calls()[0].tool_id, "weather");
    }

    #[test]
    fn response_stop_reasons_cover_completed_and_content_filter() {
        // Test design — Causes: Responses reports completed or incomplete with
        // content_filter. Effects: neutral stop reason is NaturalEnd or
        // ContentFilter respectively. Constraints/invariants: the two statuses
        // remain distinct and neither falls back to unknown. Decision rule S1:
        // completed=>NaturalEnd; S2: incomplete/content_filter=>ContentFilter.
        let completed = response_from_value(json!({
            "status":"completed",
            "output":[{"type":"message","content":[{"type":"output_text","text":"done"}]}]
        }))
        .unwrap();
        assert_eq!(completed.stop_reason, Some(StopReason::NaturalEnd));

        let filtered = response_from_value(json!({
            "status":"incomplete", "incomplete_details":{"reason":"content_filter"},
            "output":[]
        }))
        .unwrap();
        assert_eq!(filtered.stop_reason, Some(StopReason::ContentFilter));
    }

    #[test]
    fn incomplete_response_requires_a_classified_reason_before_output_can_escape() {
        // Cause/effect graph: C1 Responses reports the terminal `incomplete`
        // status; C2 its reason is absent, null, or a future unclassified value;
        // C3 its payload contains text or an otherwise valid tool call. Effects:
        // E1 every C1+C2 row returns provider_error with Terminated execution
        // evidence; E2 no C3 payload can turn that unknown reason into natural
        // completion or executable ToolUse. Decision table R1-R6 is the Cartesian
        // product of the three C2 values and two C3 payloads. Known reasons are
        // owned by the adjacent MaxTokens/ContentFilter tests. Constraint: the
        // common stop-class projection remains the sole neutral mapping kernel.
        for incomplete_details in [
            None,
            Some(json!({"reason": null})),
            Some(json!({"reason": "future_reason"})),
        ] {
            for output in [
                json!([{"type":"message","content":[{"type":"output_text","text":"partial"}]}]),
                json!([{"type":"function_call","call_id":"c","name":"tool","arguments":"{}"}]),
            ] {
                let mut response = json!({"status":"incomplete","output":output});
                if let Some(details) = incomplete_details.clone() {
                    response["incomplete_details"] = details;
                }
                let error = response_from_value(response).expect_err("R1-R6/E1");
                assert_eq!(error.code(), "provider_error", "R1-R6/E1");
                assert_eq!(
                    error.execution_evidence(),
                    terminated_by_status(),
                    "R1-R6/E1"
                );
            }
        }
    }

    #[test]
    fn malformed_response_payloads_fail_closed() {
        // Test design — Causes: C1 required output is absent; C2 a function call
        // carries invalid JSON arguments. Effects: both return provider_error and
        // no partial assistant output. Constraints: untyped provider data crosses
        // only through complete typed parsing. Decision rules R5a=C1=>error;
        // R5b=C2=>error cover structural and semantic malformed partitions.
        let missing_output = response_from_value(json!({"status":"completed"})).unwrap_err();
        assert_eq!(missing_output.code(), "provider_error");
        assert_eq!(
            missing_output.execution_evidence(),
            ModelExecutionEvidence::Unknown
        );

        let malformed_arguments = response_from_value(json!({
            "status":"completed",
            "output":[{"type":"function_call","call_id":"call_1","name":"weather","arguments":"{"}]
        }))
        .unwrap_err();
        assert_eq!(malformed_arguments.code(), "provider_error");
        assert_eq!(
            malformed_arguments.execution_evidence(),
            terminated_by_status()
        );
    }

    #[test]
    fn response_requires_terminal_evidence_independent_of_partial_content() {
        // T1 absent/queued/in_progress/unknown status => Unknown even if text
        // or a complete tool call is present; T2 failed/cancelled => terminal
        // failure, not successful output. T3 completed/incomplete success and
        // malformed terminal arguments are covered by adjacent tests.
        for status in [
            None,
            Some("queued"),
            Some("in_progress"),
            Some("future_status"),
            Some("failed"),
            Some("cancelled"),
        ] {
            for output in [
                json!([{"type":"message","content":[{"type":"output_text","text":"partial"}]}]),
                json!([{"type":"function_call","call_id":"c","name":"tool","arguments":"{}"}]),
            ] {
                let error =
                    response_from_value(json!({"status":status,"output":output})).unwrap_err();
                assert_eq!(
                    error.execution_evidence(),
                    if matches!(status, Some("failed" | "cancelled")) {
                        terminated_by_status()
                    } else {
                        ModelExecutionEvidence::Unknown
                    }
                );
            }
        }
    }

    #[tokio::test]
    async fn executor_posts_the_responses_path_with_bearer_auth() {
        // Test design — Causes: text input plus a publication-pinned model/base
        // and credential reach a successful localhost Responses server. Effects:
        // one POST targets `/v1/responses` with Bearer auth, exact model and
        // `store=false`; returned text/usage fold into the neutral response.
        // Constraints: this executor never calls Chat Completions or delegates
        // model selection/provider persistence. Decision rule H1=200=>exact
        // captured request and committed response semantics.
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut bytes = Vec::new();
            let mut buffer = [0u8; 4096];
            loop {
                let read = socket.read(&mut buffer).await.unwrap();
                if read == 0 {
                    break;
                }
                bytes.extend_from_slice(&buffer[..read]);
                let text = String::from_utf8_lossy(&bytes);
                let Some(head_end) = text.find("\r\n\r\n") else {
                    continue;
                };
                let length = text[..head_end]
                    .lines()
                    .find_map(|line| {
                        let lower = line.to_ascii_lowercase();
                        lower
                            .strip_prefix("content-length: ")
                            .and_then(|value| value.parse::<usize>().ok())
                    })
                    .unwrap_or(0);
                if bytes.len() >= head_end + 4 + length {
                    break;
                }
            }
            let captured = String::from_utf8_lossy(&bytes).into_owned();
            let body = r#"{"status":"completed","output":[{"type":"message","content":[{"type":"output_text","text":"ok"}]}],"usage":{"input_tokens":2,"output_tokens":1}}"#;
            let response = format!(
                "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                body.len()
            );
            socket.write_all(response.as_bytes()).await.unwrap();
            captured
        });

        let executor = OpenAiResponsesExecutor::from_materialized_endpoint(
            "openai",
            &format!("http://{address}/v1"),
            "private-key",
        )
        .unwrap();
        let result = executor
            .infer(request(vec![ChatMessage {
                role: Role::User,
                content: vec![ContentBlock::text("hello")],
            }]))
            .await
            .unwrap();
        assert_eq!(result.output.text_content(), "ok");
        let captured = server.await.unwrap();
        assert!(
            captured.starts_with("POST /v1/responses HTTP/1.1"),
            "{captured}"
        );
        assert!(
            captured
                .to_ascii_lowercase()
                .contains("authorization: bearer private-key")
        );
        assert!(captured.contains("\"model\":\"gpt-exact\""));
        assert!(captured.contains("\"store\":false"));
    }

    #[tokio::test]
    async fn executor_classifies_non_success_status() {
        // Test design — Cause: the real HTTP seam returns 401 with provider error
        // JSON. Effect: inference returns neutral `unauthorized` and no assistant
        // response. Constraints: non-success status is classified before payload
        // success folding. Decision rule H2=401=>unauthorized fail-closed result.
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut buffer = [0u8; 4096];
            let _ = socket.read(&mut buffer).await.unwrap();
            let body = r#"{"error":{"message":"bad key"}}"#;
            let response = format!(
                "HTTP/1.1 401 Unauthorized\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                body.len()
            );
            socket.write_all(response.as_bytes()).await.unwrap();
        });

        let executor = OpenAiResponsesExecutor::from_materialized_endpoint(
            "openai",
            &format!("http://{address}/v1"),
            "bad-key",
        )
        .unwrap();
        let error = executor
            .infer(request(vec![ChatMessage {
                role: Role::User,
                content: vec![ContentBlock::text("hello")],
            }]))
            .await
            .unwrap_err();
        assert_eq!(error.code(), "unauthorized");
        server.await.unwrap();
    }

    #[tokio::test]
    async fn responses_request_projects_structured_output_and_rejects_invalid_schema() {
        use awaken_runtime_contract::agent_bindings::ResponseFormat;
        use awaken_runtime_contract::llm::{InferenceCallControls, scope_inference_call_controls};

        let req = request(vec![ChatMessage {
            role: Role::User,
            content: vec![ContentBlock::text("grade this")],
        }]);

        let schema = serde_json::json!({
            "type": "object",
            "properties": { "score": { "type": "integer" } },
            "required": ["score"],
            "additionalProperties": false
        });
        let body = scope_inference_call_controls(
            InferenceCallControls::default()
                .with_response_format(ResponseFormat::json_schema("grade_output", schema.clone())),
            async { request_body_for_provider(&req, "openai") },
        )
        .await
        .expect("valid json_schema serializes");
        let json = serde_json::to_value(&body).unwrap();
        assert_eq!(json["text"]["format"]["type"], "json_schema");
        assert_eq!(json["text"]["format"]["name"], "grade_output");
        assert_eq!(json["text"]["format"]["strict"], true);
        assert_eq!(json["text"]["format"]["schema"], schema);

        let obj_body = scope_inference_call_controls(
            InferenceCallControls::default().with_response_format(ResponseFormat::JsonObject),
            async { request_body_for_provider(&req, "openai") },
        )
        .await
        .expect("json_object serializes");
        let obj_json = serde_json::to_value(&obj_body).unwrap();
        assert_eq!(obj_json["text"]["format"]["type"], "json_object");

        let err = scope_inference_call_controls(
            InferenceCallControls::default().with_response_format(ResponseFormat::json_schema(
                "",
                serde_json::json!({"type": "object"}),
            )),
            async { request_body_for_provider(&req, "openai") },
        )
        .await
        .unwrap_err();
        assert_eq!(err.code(), "invalid_request");
    }
}
