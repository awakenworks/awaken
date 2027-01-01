// @formal surface requirement=runtime.builtin_tools.tool_registration
// @formal reason: Direct fetch delegates transport to awaken-outbound-http's GuardedWebFetcher
// @formal reason: (resolve-and-pin SSRF + hop-by-hop redirect domain checks + bounded reads) and
// @formal reason: runs deterministic HTML-to-Markdown extraction; policy admission remains upstream.
//! Direct and provider-server Web provider adapters.

use awaken_outbound_http::{GuardedWebFetcher, WebFetchLimits, WebFetchTransportError};
use base64::Engine as _;

#[cfg_attr(not(test), expect(clippy::wildcard_imports))]
use super::*;

pub(super) struct ProviderServerWebFetchTool;

#[async_trait]
impl Tool for ProviderServerWebFetchTool {
    type Args = WebFetchArgs;
    type Output = String;
    const ID: &'static str = WEB_FETCH_TOOL_ID;
    const DESCRIPTION: &'static str = "Fetch and extract readable content from one specific `http://` or `https://` URL through the selected model provider. Requires a concrete URL (never pass a search query—call `web_search` first to discover URLs, and never guess or fabricate URLs). Subject to configured domain and `url_sources` policies.";

    async fn call(&self, _args: WebFetchArgs) -> Result<String, ToolError> {
        Err(ToolError::DefinitiveFailure(
            "provider-server WebFetch reached host execution".into(),
        ))
    }
}

/// Direct HTTP(S) fetch provider backed by `awaken-outbound-http::GuardedWebFetcher`.
///
/// By default ([`Self::new`], [`Self::default`]), SSRF protection is ALWAYS enabled:
/// private/loopback/link-local/metadata IPs, non-HTTP(S) schemes, URL userinfo, and
/// DNS-rebinding attacks fail closed on both the initial URL and every redirect hop.
///
/// Optionally accepts a secondary JS-rendering fallback provider via
/// [`Self::with_js_render_fallback`], triggered **only** when static extraction
/// detects an unrendered SPA shell (`js_shell_detected == true`).
#[derive(Clone)]
pub struct AwakenDirectFetchProvider {
    fetcher: GuardedWebFetcher,
    #[cfg(any(test, feature = "test-support"))]
    unguarded_for_tests: bool,
    js_render_fallback: Option<Arc<dyn WebFetchProvider>>,
}

impl std::fmt::Debug for AwakenDirectFetchProvider {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AwakenDirectFetchProvider")
            .field("fetcher", &self.fetcher)
            .field("has_js_render_fallback", &self.js_render_fallback.is_some())
            .finish()
    }
}

impl Default for AwakenDirectFetchProvider {
    fn default() -> Self {
        Self::new()
    }
}

impl AwakenDirectFetchProvider {
    /// Production constructor with resolve-and-pin SSRF guard and 1 MiB body fence.
    #[must_use]
    pub fn new() -> Self {
        Self {
            fetcher: GuardedWebFetcher::guarded(WebFetchLimits {
                max_body_bytes: MAX_BODY as usize,
                ..WebFetchLimits::default()
            }),
            #[cfg(any(test, feature = "test-support"))]
            unguarded_for_tests: false,
            js_render_fallback: None,
        }
    }

    /// Construct with custom transport limits while keeping SSRF guard enabled.
    #[must_use]
    pub fn with_limits(limits: WebFetchLimits) -> Self {
        Self {
            fetcher: GuardedWebFetcher::guarded(limits),
            #[cfg(any(test, feature = "test-support"))]
            unguarded_for_tests: false,
            js_render_fallback: None,
        }
    }

    /// Attach an optional secondary JS-rendering provider (e.g. Playwright /
    /// Firecrawl / Jina Reader) invoked **only** when static HTTP extraction
    /// detects a client-side SPA shell (`js_shell_detected == true`).
    ///
    /// Normal static pages never invoke the fallback provider (zero overhead).
    /// When domain filters are active, the fallback is invoked only if it
    /// declares `enforces_domain_filter() == true`.
    #[must_use]
    pub fn with_js_render_fallback(mut self, fallback: Arc<dyn WebFetchProvider>) -> Self {
        self.js_render_fallback = Some(fallback);
        self
    }

    /// Test-only constructor that permits loopback targets so integration tests
    /// can exercise real local HTTP servers (redirect validation, body cap,
    /// HTML extraction, content safety).
    #[cfg(any(test, feature = "test-support"))]
    #[must_use]
    pub fn unguarded_for_tests() -> Self {
        Self {
            fetcher: GuardedWebFetcher::unguarded_for_tests(WebFetchLimits {
                max_body_bytes: MAX_BODY as usize,
                ..WebFetchLimits::default()
            }),
            unguarded_for_tests: true,
            js_render_fallback: None,
        }
    }

    #[cfg(test)]
    #[must_use]
    pub(super) fn unguarded_for_tests_with_limits(limits: WebFetchLimits) -> Self {
        Self {
            fetcher: GuardedWebFetcher::unguarded_for_tests(limits),
            unguarded_for_tests: true,
            js_render_fallback: None,
        }
    }

    fn fetcher_for_options(&self, options: &Value) -> GuardedWebFetcher {
        let Some(max_redirects) = options
            .get("max_redirects")
            .and_then(Value::as_u64)
            .map(|v| v as usize)
        else {
            return self.fetcher.clone();
        };
        let mut limits = self.fetcher.limits().clone();
        limits.max_redirects = max_redirects;
        self.rebuild_with_limits(limits)
    }

    #[cfg(any(test, feature = "test-support"))]
    fn rebuild_with_limits(&self, limits: WebFetchLimits) -> GuardedWebFetcher {
        if self.unguarded_for_tests {
            GuardedWebFetcher::unguarded_for_tests(limits)
        } else {
            GuardedWebFetcher::guarded(limits)
        }
    }

    #[cfg(not(any(test, feature = "test-support")))]
    fn rebuild_with_limits(&self, limits: WebFetchLimits) -> GuardedWebFetcher {
        GuardedWebFetcher::guarded(limits)
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum RenderJsMode {
    #[default]
    Auto,
    Always,
    Never,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum PdfFetchMode {
    #[default]
    Summary,
    NativeDocument,
    Reject,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum ImageFetchMode {
    #[default]
    Summary,
    NativeImage,
    Reject,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum BinaryFetchMode {
    #[default]
    Summary,
    Reject,
}

pub(super) fn parse_extract_mode(options: &Value) -> Result<extract::WebFetchExtractMode, String> {
    let Some(raw) = options.get("extract_mode") else {
        return Ok(extract::WebFetchExtractMode::Auto);
    };
    serde_json::from_value(raw.clone())
        .map_err(|_| "extract_mode must be one of auto, markdown, text, raw".to_owned())
}

pub(super) fn parse_content_safety_mode(
    options: &Value,
) -> Result<safety::WebContentSafetyMode, String> {
    let Some(raw) = options.get("content_safety") else {
        return Ok(safety::WebContentSafetyMode::Annotate);
    };
    serde_json::from_value(raw.clone())
        .map_err(|_| "content_safety must be one of off, annotate, redact, block".to_owned())
}

pub(super) fn parse_render_js_mode(options: &Value) -> Result<RenderJsMode, String> {
    let Some(raw) = options.get("render_js") else {
        return Ok(RenderJsMode::Auto);
    };
    serde_json::from_value(raw.clone())
        .map_err(|_| "render_js must be one of auto, always, never".to_owned())
}

pub(super) fn parse_pdf_mode(options: &Value) -> Result<PdfFetchMode, String> {
    let Some(raw) = options.get("pdf_mode") else {
        return Ok(PdfFetchMode::Summary);
    };
    serde_json::from_value(raw.clone())
        .map_err(|_| "pdf_mode must be one of summary, native_document, reject".to_owned())
}

pub(super) fn parse_image_mode(options: &Value) -> Result<ImageFetchMode, String> {
    let Some(raw) = options.get("image_mode") else {
        return Ok(ImageFetchMode::Summary);
    };
    serde_json::from_value(raw.clone())
        .map_err(|_| "image_mode must be one of summary, native_image, reject".to_owned())
}

pub(super) fn parse_binary_mode(options: &Value) -> Result<BinaryFetchMode, String> {
    let Some(raw) = options.get("binary_mode") else {
        return Ok(BinaryFetchMode::Summary);
    };
    serde_json::from_value(raw.clone())
        .map_err(|_| "binary_mode must be one of summary, reject".to_owned())
}

pub(super) fn parse_truncation_notice(options: &Value) -> Result<bool, String> {
    let Some(raw) = options.get("truncation_notice") else {
        return Ok(false);
    };
    raw.as_bool()
        .ok_or_else(|| "truncation_notice must be a boolean".to_owned())
}

fn title_from_url(raw_url: &str) -> Option<String> {
    let parsed = url::Url::parse(raw_url).ok()?;
    parsed
        .path_segments()?
        .rfind(|seg| !seg.is_empty())
        .map(ToOwned::to_owned)
}

fn annotate_body_truncated(text: &mut String, max_body_bytes: usize) {
    if text.starts_with("[web_fetch] ")
        && let Some(newline_idx) = text.find('\n')
    {
        if !text[..newline_idx].contains("body_truncated=true") {
            text.insert_str(newline_idx, " body_truncated=true");
        }
    } else if text.starts_with("[web_fetch] ") && !text.contains("body_truncated=true") {
        text.push_str(" body_truncated=true");
    }
    text.push_str(&format!(
        "\n\n[web_fetch_truncated: raw HTTP response exceeded max_body_bytes ({max_body_bytes}); trailing content omitted]"
    ));
}

#[async_trait]
impl WebFetchProvider for AwakenDirectFetchProvider {
    fn descriptor(&self) -> WebFetchProviderDescriptor {
        WebFetchProviderDescriptor {
            id: AWAKEN_DIRECT_PROVIDER_ID.into(),
            label: "Direct HTTP (SSRF-guarded)".into(),
            credential: WebSearchCredentialRequirement::None,
            options_schema: json!({
                "type": "object",
                "properties": {
                    "extract_mode": { "type": "string", "enum": ["auto", "markdown", "text", "raw"] },
                    "content_safety": { "type": "string", "enum": ["off", "annotate", "redact", "block"] },
                    "max_redirects": { "type": "integer", "minimum": 0, "maximum": 10 },
                    "render_js": { "type": "string", "enum": ["auto", "always", "never"] },
                    "pdf_mode": { "type": "string", "enum": ["summary", "native_document", "reject"] },
                    "image_mode": { "type": "string", "enum": ["summary", "native_image", "reject"] },
                    "binary_mode": { "type": "string", "enum": ["summary", "reject"] },
                    "truncation_notice": { "type": "boolean" }
                },
                "additionalProperties": false
            }),
        }
    }

    fn validate_options(&self, options: &Value) -> Result<(), String> {
        validate_object_options(options)?;
        if let Some(map) = options.as_object() {
            for key in map.keys() {
                if !matches!(
                    key.as_str(),
                    "extract_mode"
                        | "content_safety"
                        | "max_redirects"
                        | "render_js"
                        | "pdf_mode"
                        | "image_mode"
                        | "binary_mode"
                        | "truncation_notice"
                ) {
                    return Err(format!("unknown awaken-direct option `{key}`"));
                }
            }
            let _ = parse_extract_mode(options)?;
            let _ = parse_content_safety_mode(options)?;
            let _ = parse_render_js_mode(options)?;
            let _ = parse_pdf_mode(options)?;
            let _ = parse_image_mode(options)?;
            let _ = parse_binary_mode(options)?;
            let _ = parse_truncation_notice(options)?;
            if let Some(max_redirects) = map.get("max_redirects") {
                let valid = max_redirects.as_u64().is_some_and(|n| n <= 10);
                if !valid {
                    return Err("max_redirects must be an integer between 0 and 10".into());
                }
            }
        }
        Ok(())
    }

    fn enforces_domain_filter(&self) -> bool {
        true
    }

    async fn fetch(
        &self,
        request: WebFetchRequest,
        credential: Option<&Credential>,
        domain_filters: &[WebDomainFilter],
    ) -> Result<String, ToolError> {
        self.fetch_extracted_inner(&request, credential, domain_filters)
            .await
            .map(|extracted| extracted.text)
    }

    async fn try_fetch_extracted(
        &self,
        request: &WebFetchRequest,
        credential: Option<&Credential>,
        domain_filters: &[WebDomainFilter],
    ) -> Result<Option<extract::ExtractedWebContent>, ToolError> {
        self.fetch_extracted_inner(request, credential, domain_filters)
            .await
            .map(Some)
    }
}

impl AwakenDirectFetchProvider {
    async fn fetch_extracted_inner(
        &self,
        request: &WebFetchRequest,
        _credential: Option<&Credential>,
        domain_filters: &[WebDomainFilter],
    ) -> Result<extract::ExtractedWebContent, ToolError> {
        let extract_mode =
            parse_extract_mode(&request.options).map_err(ToolError::DefinitiveFailure)?;
        let render_js =
            parse_render_js_mode(&request.options).map_err(ToolError::DefinitiveFailure)?;
        let pdf_mode = parse_pdf_mode(&request.options).map_err(ToolError::DefinitiveFailure)?;
        let image_mode =
            parse_image_mode(&request.options).map_err(ToolError::DefinitiveFailure)?;
        let binary_mode =
            parse_binary_mode(&request.options).map_err(ToolError::DefinitiveFailure)?;
        let truncation_notice =
            parse_truncation_notice(&request.options).map_err(ToolError::DefinitiveFailure)?;
        let allowed_loopback_ips = explicitly_allowed_loopback_ips(domain_filters);
        let fetcher = self
            .fetcher_for_options(&request.options)
            .with_allowed_loopback_ips(allowed_loopback_ips);
        let max_body_bytes = fetcher.limits().max_body_bytes;
        let filters = domain_filters.to_vec();

        let response = fetcher
            .get(&request.url, &[], |hop_url| {
                if filters.is_empty() {
                    return Ok(());
                }
                let parsed = url::Url::parse(hop_url)
                    .map_err(|err| format!("invalid redirect URL: {err}"))?;
                if url_matches_filters(&parsed, &filters) {
                    Ok(())
                } else {
                    Err(format!(
                        "web_fetch redirect target `{hop_url}` is outside the combined domain policy"
                    ))
                }
            })
            .await
            .map_err(|err| match err {
                WebFetchTransportError::HttpStatus {
                    retryable: true, ..
                }
                | WebFetchTransportError::Transport {
                    retryable: true, ..
                } => ToolError::UnavailableBeforeDispatch(err.to_string()),
                other => ToolError::DefinitiveFailure(other.to_string()),
            })?;

        if extract_mode != extract::WebFetchExtractMode::Raw {
            let (media_type, _) = extract::parse_content_type(response.content_type.as_deref());
            if media_type == "application/pdf" {
                match pdf_mode {
                    PdfFetchMode::Reject => {
                        return Err(ToolError::DefinitiveFailure(format!(
                            "unsupported_content_type: {media_type}"
                        )));
                    }
                    PdfFetchMode::NativeDocument => {
                        let title = title_from_url(&response.final_url);
                        if response.body_truncated {
                            let text = format!(
                                "[web_fetch] final_url={} content_type=application/pdf format=binary_summary bytes={} body_truncated=true\n\n[web_fetch_truncated: raw PDF response exceeded max_body_bytes ({max_body_bytes}); native_document omitted to avoid corrupted PDF]",
                                response.final_url,
                                response.body.len()
                            );
                            return Ok(extract::ExtractedWebContent {
                                text,
                                media_type,
                                format_label: "binary_summary",
                                title,
                                was_html_converted: false,
                                js_shell_detected: false,
                                hidden_elements_stripped: 0,
                            });
                        }
                        if !response.body.is_empty() {
                            let data_base64 =
                                base64::engine::general_purpose::STANDARD.encode(&response.body);
                            configured_fetch::record_fetch_attachment(
                                configured_fetch::MultimodalFetchAttachment::Document {
                                    media_type: media_type.clone(),
                                    data_base64,
                                    title: title.clone(),
                                },
                            );
                            let text = format!(
                                "[web_fetch] final_url={} content_type=application/pdf format=native_document bytes={}",
                                response.final_url,
                                response.body.len()
                            );
                            return Ok(extract::ExtractedWebContent {
                                text,
                                media_type,
                                format_label: "native_document",
                                title,
                                was_html_converted: false,
                                js_shell_detected: false,
                                hidden_elements_stripped: 0,
                            });
                        }
                    }
                    PdfFetchMode::Summary => {}
                }
            } else if media_type.starts_with("image/") {
                match image_mode {
                    ImageFetchMode::Reject => {
                        return Err(ToolError::DefinitiveFailure(format!(
                            "unsupported_content_type: {media_type}"
                        )));
                    }
                    ImageFetchMode::NativeImage
                        if matches!(
                            media_type.as_str(),
                            "image/png" | "image/jpeg" | "image/webp" | "image/gif"
                        ) =>
                    {
                        if response.body_truncated {
                            let text = format!(
                                "[web_fetch] final_url={} content_type={media_type} format=binary_summary bytes={} body_truncated=true\n\n[web_fetch_truncated: raw image response exceeded max_body_bytes ({max_body_bytes}); native_image omitted to avoid corrupted image]",
                                response.final_url,
                                response.body.len()
                            );
                            return Ok(extract::ExtractedWebContent {
                                text,
                                media_type,
                                format_label: "binary_summary",
                                title: None,
                                was_html_converted: false,
                                js_shell_detected: false,
                                hidden_elements_stripped: 0,
                            });
                        }
                        if !response.body.is_empty() {
                            let data_base64 =
                                base64::engine::general_purpose::STANDARD.encode(&response.body);
                            configured_fetch::record_fetch_attachment(
                                configured_fetch::MultimodalFetchAttachment::Image {
                                    media_type: media_type.clone(),
                                    data_base64,
                                },
                            );
                            let text = format!(
                                "[web_fetch] final_url={} content_type={media_type} format=native_image bytes={}",
                                response.final_url,
                                response.body.len()
                            );
                            return Ok(extract::ExtractedWebContent {
                                text,
                                media_type,
                                format_label: "native_image",
                                title: None,
                                was_html_converted: false,
                                js_shell_detected: false,
                                hidden_elements_stripped: 0,
                            });
                        }
                    }
                    ImageFetchMode::NativeImage | ImageFetchMode::Summary => {}
                }
            } else if extract::is_binary_media_type(&media_type)
                && matches!(binary_mode, BinaryFetchMode::Reject)
            {
                return Err(ToolError::DefinitiveFailure(format!(
                    "unsupported_content_type: {media_type}"
                )));
            }
        }

        let mut extracted = extract::extract_web_content(
            &response.final_url,
            response.content_type.as_deref(),
            &response.body,
            extract_mode,
        );

        if response.body_truncated && (extracted.was_html_converted || truncation_notice) {
            annotate_body_truncated(&mut extracted.text, max_body_bytes);
        }

        let should_render_js = match render_js {
            RenderJsMode::Never => false,
            RenderJsMode::Auto => extracted.js_shell_detected,
            RenderJsMode::Always => extracted.was_html_converted,
        };

        if should_render_js && let Some(renderer) = &self.js_render_fallback {
            if !domain_filters.is_empty() && !renderer.enforces_domain_filter() {
                extracted.text.push_str(
                    "\n\n[web_fetch] js_render_fallback_skipped: fallback renderer does not enforce domain_filters",
                );
                return Ok(extracted);
            }
            let rendered_request = WebFetchRequest {
                url: response.final_url.clone(),
                options: request.options.clone(),
            };
            let rendered = match renderer
                .try_fetch_extracted(&rendered_request, None, domain_filters)
                .await
            {
                Ok(Some(content)) => Ok(content),
                Ok(None) => renderer
                    .fetch(rendered_request, None, domain_filters)
                    .await
                    .map(|text| extract::ExtractedWebContent {
                        text,
                        media_type: "text/markdown".into(),
                        format_label: "markdown",
                        title: extracted.title.clone(),
                        was_html_converted: true,
                        js_shell_detected: false,
                        hidden_elements_stripped: 0,
                    }),
                Err(err) => Err(err),
            };
            match rendered {
                Ok(content) if !content.text.trim().is_empty() => return Ok(content),
                Ok(_) => return Ok(extracted),
                Err(ToolError::UnavailableBeforeDispatch(reason)) => {
                    extracted.text.push_str(&format!(
                        "\n\n[web_fetch] js_render_fallback_unavailable: {reason}"
                    ));
                    return Ok(extracted);
                }
                Err(err) => return Err(err),
            }
        }

        Ok(extracted)
    }
}

pub(super) fn openrouter_server_search_descriptor() -> WebServerToolProviderDescriptor {
    WebServerToolProviderDescriptor {
        id: OPENROUTER_PROVIDER_ID.into(),
        label: "OpenRouter server search".into(),
        options_schema: json!({
            "type": "object",
            "properties": {
                "engine": { "type": "string", "enum": ["auto", "native", "exa", "firecrawl", "parallel", "perplexity"] },
                "max_results": { "type": "integer", "minimum": 1 },
                "max_total_results": { "type": "integer", "minimum": 1 },
                "search_context_size": { "type": "string", "enum": ["low", "medium", "high"] }
            },
            "additionalProperties": false
        }),
    }
}

/// Extract exact loopback IP literals (`127.0.0.1`, `::1`, etc.) explicitly
/// permitted by every `Allow` filter and not excluded by any `Block` filter.
///
/// Security invariant:
/// - Empty `domain_filters` or hostname-only `Allow` lists return an empty set
///   so SSRF protection against loopback/private/metadata IPs remains closed.
/// - Non-loopback private/metadata IPs (e.g. `169.254.169.254`, `10.0.0.1`)
///   are never admitted.
fn explicitly_allowed_loopback_ips(domain_filters: &[WebDomainFilter]) -> Vec<std::net::IpAddr> {
    let parse_loopback = |raw: &str| -> Option<std::net::IpAddr> {
        let host = raw.trim().split('/').next()?;
        let stripped = host
            .strip_prefix('[')
            .and_then(|value| value.strip_suffix(']'))
            .unwrap_or(host);
        let ip = stripped.parse::<std::net::IpAddr>().ok()?;
        ip.is_loopback().then_some(ip)
    };

    let mut allowed: Option<std::collections::BTreeSet<std::net::IpAddr>> = None;
    let mut blocked = std::collections::BTreeSet::new();
    for filter in domain_filters {
        match filter {
            WebDomainFilter::Allow(domains) => {
                let set: std::collections::BTreeSet<_> = domains
                    .iter()
                    .filter_map(|entry| parse_loopback(entry))
                    .collect();
                allowed = Some(match allowed {
                    Some(prev) => prev.intersection(&set).copied().collect(),
                    None => set,
                });
            }
            WebDomainFilter::Block(domains) => {
                blocked.extend(domains.iter().filter_map(|entry| parse_loopback(entry)));
            }
        }
    }
    allowed
        .unwrap_or_default()
        .into_iter()
        .filter(|ip| !blocked.contains(ip))
        .collect()
}

pub(super) fn native_server_search_descriptors() -> Vec<WebServerToolProviderDescriptor> {
    [
        (OPENAI_PROVIDER_ID, "OpenAI hosted search"),
        (
            DEEPSEEK_RESPONSES_PROVIDER_ID,
            "DeepSeek Responses hosted search",
        ),
        (ANTHROPIC_PROVIDER_ID, "Anthropic server search"),
        (
            DEEPSEEK_ANTHROPIC_PROVIDER_ID,
            "DeepSeek Anthropic server search",
        ),
        (GEMINI_PROVIDER_ID, "Gemini Google Search grounding"),
        (VERTEX_PROVIDER_ID, "Vertex Google Search grounding"),
    ]
    .into_iter()
    .map(|(id, label)| WebServerToolProviderDescriptor {
        id: id.into(),
        label: label.into(),
        options_schema: if id == OPENAI_PROVIDER_ID {
            routing::openai_search_options_schema()
        } else {
            json!({ "type": "object", "additionalProperties": false })
        },
    })
    .collect()
}

pub(super) fn openrouter_server_fetch_descriptor() -> WebServerToolProviderDescriptor {
    WebServerToolProviderDescriptor {
        id: OPENROUTER_PROVIDER_ID.into(),
        label: "OpenRouter server fetch".into(),
        options_schema: json!({
            "type": "object",
            "properties": {
                "engine": { "type": "string", "enum": ["auto", "native", "exa", "openrouter", "firecrawl", "parallel"] },
                "max_uses": { "type": "integer", "minimum": 1 },
                "max_content_tokens": { "type": "integer", "minimum": 1 }
            },
            "additionalProperties": false
        }),
    }
}
