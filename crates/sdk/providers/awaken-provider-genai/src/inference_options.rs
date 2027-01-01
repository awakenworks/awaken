// @formal surface requirement=model.routing.exact_binding
// @formal reason: Projects the publication-pinned reasoning policy and typed request controls into the
// @formal reason: exact provider dialect before I/O; provider JSON remains confined to this transport
// @formal reason: adapter and carries no credential material.
//! Typed inference-control projection at the final provider adapter boundary.

use crate::AdapterKind;
use awaken_agent_contract::agent::message::Role;
use awaken_runtime_contract::UnspecifiedReasoning;
use awaken_runtime_contract::agent_bindings::{
    InferenceSpeed, PromptCacheControl, ReasoningEffort, ResponseFormat,
};
use awaken_runtime_contract::llm::{
    ChatRequest, Error, InferenceCallControls, Result, current_inference_call_controls,
};
use genai::chat::{
    CacheControl, ChatOptions, ChatResponseFormat, JsonSpec,
    ReasoningEffort as GenaiReasoningEffort,
};

const FINAL_STEP_SYSTEM_PREFIX: &str = "This is the final inference step.";

fn is_final_step_request(request: &ChatRequest) -> bool {
    !request.tools.is_empty()
        && request.messages.iter().rev().any(|message| {
            message.role == Role::System
                && message.text_content().starts_with(FINAL_STEP_SYSTEM_PREFIX)
        })
}

pub(crate) fn to_genai_cache_control(policy: PromptCacheControl) -> Option<CacheControl> {
    match policy {
        PromptCacheControl::Disabled => None,
        PromptCacheControl::Auto => Some(CacheControl::Ephemeral),
        PromptCacheControl::ExtendedTtl => Some(CacheControl::Ephemeral1h),
    }
}

/// Resolve the effective call controls by merging scoped task-local controls
/// with an executor-level default prompt-cache policy.
pub(crate) fn effective_call_controls(
    default_prompt_cache: Option<PromptCacheControl>,
) -> InferenceCallControls {
    let mut controls = current_inference_call_controls();
    if controls.prompt_cache.is_none() {
        controls.prompt_cache = default_prompt_cache;
    }
    controls
}

/// Materialize typed snapshot/request controls into one provider call. A control
/// the adapter cannot faithfully express is rejected before network I/O.
#[cfg(test)]
pub(crate) fn materialize(
    request: &ChatRequest,
    _streaming: bool,
    unspecified_reasoning: UnspecifiedReasoning,
    adapter: Option<AdapterKind>,
    provider_kind: Option<&str>,
) -> Result<ChatOptions> {
    materialize_with_controls(
        request,
        _streaming,
        unspecified_reasoning,
        adapter,
        provider_kind,
        &current_inference_call_controls(),
    )
}

pub(crate) fn materialize_with_controls(
    request: &ChatRequest,
    _streaming: bool,
    unspecified_reasoning: UnspecifiedReasoning,
    adapter: Option<AdapterKind>,
    provider_kind: Option<&str>,
    controls: &InferenceCallControls,
) -> Result<ChatOptions> {
    if request.inference.speed == Some(InferenceSpeed::Fast) {
        return Err(Error::InvalidRequest(
            "inference speed `fast` is not supported by the configured genai adapter".into(),
        ));
    }
    if let Some(geo) = &request.inference.inference_geo {
        return Err(Error::InvalidRequest(format!(
            "inference_geo `{geo}` is not supported by the configured genai adapter"
        )));
    }
    let mut options = ChatOptions::default();
    if let Some(response_format) = &controls.response_format {
        response_format.validate().map_err(Error::InvalidRequest)?;
        match response_format {
            ResponseFormat::Text => {}
            ResponseFormat::JsonObject => {
                options = options.with_response_format(ChatResponseFormat::JsonMode);
            }
            ResponseFormat::JsonSchema {
                name,
                description,
                schema,
                ..
            } => {
                let mut spec = JsonSpec::new(name.clone(), schema.clone());
                if let Some(desc) = description.as_ref().filter(|d| !d.trim().is_empty()) {
                    spec = spec.with_description(desc.clone());
                }
                options = options.with_response_format(ChatResponseFormat::JsonSpec(spec));
            }
        }
    }
    if let Some(policy) = controls.prompt_cache
        && let Some(cache_control) = to_genai_cache_control(policy)
    {
        options = options.with_cache_control(cache_control);
    }
    let mut extra = serde_json::Map::new();
    if let Some(effort) = request.inference.effort {
        options = options.with_reasoning_effort(match effort {
            ReasoningEffort::Low => GenaiReasoningEffort::Low,
            ReasoningEffort::Medium => GenaiReasoningEffort::Medium,
            ReasoningEffort::High => GenaiReasoningEffort::High,
            ReasoningEffort::Xhigh => GenaiReasoningEffort::XHigh,
            ReasoningEffort::Max => GenaiReasoningEffort::Max,
        });
    } else if unspecified_reasoning == UnspecifiedReasoning::Disabled {
        // JSON is intentionally confined to this SDK transport boundary. The
        // control/runtime boundary carries only the closed policy enum.
        extra.insert(
            "thinking".to_string(),
            serde_json::json!({ "type": "disabled" }),
        );
    }
    if is_final_step_request(request) && provider_kind != Some("deepseek") {
        // Reserve the final inference step for a natural text reply while
        // keeping tool schemas visible for cache & typed-protocol parity.
        // Skip `tool_choice: none` on DeepSeek (deepseek-ai/DeepSeek-V3#1807):
        // combining `tools` with `tool_choice: "none"` disables DeepSeek's
        // server-side DSML parser without masking DSML tokens, leaking raw
        // `<｜｜DSML｜｜tool_calls>` into assistant text. Awaken's MaxSteps
        // boundary still refuses any attempted tool call without executing it.
        let tool_choice = match adapter {
            Some(AdapterKind::Anthropic) => serde_json::json!({ "type": "none" }),
            _ => serde_json::json!("none"),
        };
        extra.insert("tool_choice".to_string(), tool_choice);
    }
    if !extra.is_empty() {
        options = options.with_extra_body(serde_json::Value::Object(extra));
    }
    Ok(options)
}

#[cfg(test)]
mod tests {
    use awaken_agent_contract::agent::content::ContentBlock;
    use awaken_agent_contract::agent::message::Role;
    use awaken_runtime_contract::UnspecifiedReasoning;
    use awaken_runtime_contract::agent_bindings::{
        InferenceOptions, InferenceSpeed, ReasoningEffort,
    };
    use awaken_runtime_contract::llm::{ChatMessage, ChatRequest};
    use awaken_runtime_contract::resolved::ModelBinding;
    use genai::chat::ReasoningEffort as GenaiReasoningEffort;

    use super::materialize;
    use crate::{AdapterKind, GenaiExecutor};

    fn controlled_request(inference: InferenceOptions) -> ChatRequest {
        ChatRequest {
            model_binding: ModelBinding::new("provider", "claude-opus-4-8", "genai"),
            inference,
            messages: vec![ChatMessage {
                role: Role::User,
                content: vec![ContentBlock::text("hello")],
            }],
            tools: Vec::new(),
        }
    }

    #[test]
    fn typed_inference_controls_are_materialized_or_rejected_before_io() {
        // Causal graph / decision table:
        // C1 high + standard + no geo -> provider reasoning effort High.
        // C2 no controls -> provider defaults.
        // C3 fast -> stable pre-I/O rejection.
        // C4 processing geography -> stable pre-I/O rejection.
        let standard = controlled_request(InferenceOptions {
            effort: Some(ReasoningEffort::High),
            speed: Some(InferenceSpeed::Standard),
            inference_geo: None,
        });
        let options = materialize(
            &standard,
            false,
            UnspecifiedReasoning::ProviderDefault,
            None,
            None,
        )
        .unwrap();
        assert!(matches!(
            options.reasoning_effort,
            Some(GenaiReasoningEffort::High)
        ));

        let defaults = materialize(
            &controlled_request(Default::default()),
            false,
            UnspecifiedReasoning::ProviderDefault,
            None,
            None,
        )
        .unwrap();
        assert!(defaults.reasoning_effort.is_none());

        let fast = controlled_request(InferenceOptions {
            effort: Some(ReasoningEffort::Max),
            speed: Some(InferenceSpeed::Fast),
            inference_geo: None,
        });
        let error = materialize(
            &fast,
            false,
            UnspecifiedReasoning::ProviderDefault,
            None,
            None,
        )
        .unwrap_err();
        assert_eq!(error.code(), "invalid_request");

        let geo = controlled_request(InferenceOptions {
            effort: None,
            speed: None,
            inference_geo: Some(awaken_runtime_contract::agent_bindings::InferenceGeography::Us),
        });
        let error = materialize(
            &geo,
            false,
            UnspecifiedReasoning::ProviderDefault,
            None,
            None,
        )
        .unwrap_err();
        assert_eq!(error.code(), "invalid_request");
        assert!(error.to_string().contains("inference_geo `us`"));
    }

    #[test]
    fn unspecified_reasoning_is_driven_by_policy_not_provider_hostname() {
        // Cause/effect decision table:
        // D1 explicit Disabled + no authored effort -> adapter-only JSON field.
        // D2 explicit Disabled + authored effort -> authored request wins.
        // D3 DeepSeek-shaped URL + default policy -> no hostname inference.
        let defaults = materialize(
            &controlled_request(Default::default()),
            true,
            UnspecifiedReasoning::Disabled,
            Some(AdapterKind::OpenAI),
            None,
        )
        .unwrap();
        assert_eq!(
            defaults.extra_body,
            Some(serde_json::json!({ "thinking": { "type": "disabled" } })),
            "D1",
        );

        let reasoned = materialize(
            &controlled_request(InferenceOptions {
                effort: Some(ReasoningEffort::High),
                ..Default::default()
            }),
            true,
            UnspecifiedReasoning::Disabled,
            Some(AdapterKind::OpenAI),
            None,
        )
        .unwrap();
        assert!(reasoned.extra_body.is_none(), "D2");
        assert!(matches!(
            reasoned.reasoning_effort,
            Some(GenaiReasoningEffort::High)
        ));

        let compatible = GenaiExecutor::from_materialized_endpoint(
            AdapterKind::OpenAI,
            "https://api.deepseek.com",
            "fixture-key",
        )
        .expect("explicit client construction");
        assert!(
            compatible
                .chat_options(&controlled_request(Default::default()), true)
                .unwrap()
                .extra_body
                .is_none(),
            "D3",
        );
    }

    #[test]
    fn final_step_sets_dialect_appropriate_tool_choice_none() {
        use awaken_runtime_contract::resolved::ToolDescriptor;

        let mut req = controlled_request(Default::default());
        req.tools.push(ToolDescriptor::pinned(
            "builtin:hand",
            "bash",
            "Run bash",
            serde_json::json!({"type": "object"}),
        ));
        req.messages.push(ChatMessage {
            role: Role::System,
            content: vec![ContentBlock::text(
                "This is the final inference step. NO TOOLS ALLOWED.",
            )],
        });

        let openai_opts = materialize(
            &req,
            false,
            UnspecifiedReasoning::Disabled,
            Some(AdapterKind::OpenAI),
            Some("openai"),
        )
        .unwrap();
        assert_eq!(
            openai_opts.extra_body,
            Some(serde_json::json!({
                "thinking": { "type": "disabled" },
                "tool_choice": "none"
            }))
        );

        let anthropic_opts = materialize(
            &req,
            false,
            UnspecifiedReasoning::ProviderDefault,
            Some(AdapterKind::Anthropic),
            Some("anthropic"),
        )
        .unwrap();
        assert_eq!(
            anthropic_opts.extra_body,
            Some(serde_json::json!({
                "tool_choice": { "type": "none" }
            }))
        );

        // DeepSeek omits `tool_choice: "none"` on final_step (DeepSeek-V3#1807)
        // while retaining `thinking` overrides and leaving non-DeepSeek intact.
        let deepseek_disabled_opts = materialize(
            &req,
            false,
            UnspecifiedReasoning::Disabled,
            Some(AdapterKind::OpenAI),
            Some("deepseek"),
        )
        .unwrap();
        assert_eq!(
            deepseek_disabled_opts.extra_body,
            Some(serde_json::json!({
                "thinking": { "type": "disabled" }
            }))
        );

        let deepseek_default_opts = materialize(
            &req,
            false,
            UnspecifiedReasoning::ProviderDefault,
            Some(AdapterKind::OpenAI),
            Some("deepseek"),
        )
        .unwrap();
        assert!(deepseek_default_opts.extra_body.is_none());

        let deepseek_anthropic_opts = materialize(
            &req,
            false,
            UnspecifiedReasoning::ProviderDefault,
            Some(AdapterKind::Anthropic),
            Some("deepseek"),
        )
        .unwrap();
        assert!(deepseek_anthropic_opts.extra_body.is_none());

        // Provider identity must come from explicit `provider_kind`, never hostname.
        let deepseek_bound = GenaiExecutor::from_materialized_provider_endpoint(
            "deepseek",
            AdapterKind::OpenAI,
            "https://api.deepseek.com",
            "fixture-key",
            UnspecifiedReasoning::ProviderDefault,
        )
        .expect("explicit provider client construction");
        assert!(
            deepseek_bound
                .chat_options(&req, true)
                .unwrap()
                .extra_body
                .is_none()
        );

        let unbound_endpoint = GenaiExecutor::from_materialized_endpoint(
            AdapterKind::OpenAI,
            "https://api.deepseek.com",
            "fixture-key",
        )
        .expect("explicit client construction");
        assert_eq!(
            unbound_endpoint
                .chat_options(&req, true)
                .unwrap()
                .extra_body,
            Some(serde_json::json!({ "tool_choice": "none" }))
        );
    }

    #[test]
    fn response_format_and_prompt_cache_decision_table_validates_and_projects() {
        use awaken_runtime_contract::agent_bindings::{PromptCacheControl, ResponseFormat};
        use awaken_runtime_contract::llm::InferenceCallControls;
        use genai::chat::{CacheControl, ChatResponseFormat};

        let req = controlled_request(Default::default());

        // R1: Text -> response_format stays None
        let text_opts = super::materialize_with_controls(
            &req,
            false,
            UnspecifiedReasoning::ProviderDefault,
            None,
            None,
            &InferenceCallControls::default().with_response_format(ResponseFormat::Text),
        )
        .unwrap();
        assert!(text_opts.response_format.is_none());

        // R2: JsonObject -> ChatResponseFormat::JsonMode
        let json_obj = super::materialize_with_controls(
            &req,
            false,
            UnspecifiedReasoning::ProviderDefault,
            None,
            None,
            &InferenceCallControls::default().with_response_format(ResponseFormat::JsonObject),
        )
        .unwrap();
        assert!(matches!(
            json_obj.response_format,
            Some(ChatResponseFormat::JsonMode)
        ));

        // R3: Valid JsonSchema -> ChatResponseFormat::JsonSpec
        let schema = serde_json::json!({
            "type": "object",
            "properties": { "ok": { "type": "boolean" } },
            "required": ["ok"]
        });
        let json_schema = super::materialize_with_controls(
            &req,
            false,
            UnspecifiedReasoning::ProviderDefault,
            None,
            None,
            &InferenceCallControls::default()
                .with_response_format(ResponseFormat::JsonSchema {
                    name: "decision".into(),
                    description: Some("Structured decision".into()),
                    schema: schema.clone(),
                    strict: true,
                })
                .with_prompt_cache(PromptCacheControl::ExtendedTtl),
        )
        .unwrap();
        match json_schema.response_format {
            Some(ChatResponseFormat::JsonSpec(spec)) => {
                assert_eq!(spec.name, "decision");
                assert_eq!(spec.description.as_deref(), Some("Structured decision"));
                assert_eq!(spec.schema, schema);
            }
            other => panic!("expected JsonSpec, got {other:?}"),
        }
        assert_eq!(json_schema.cache_control, Some(CacheControl::Ephemeral1h));

        // R4: Invalid JsonSchema (empty name or non-object schema) fails closed before I/O
        let empty_name = super::materialize_with_controls(
            &req,
            false,
            UnspecifiedReasoning::ProviderDefault,
            None,
            None,
            &InferenceCallControls::default().with_response_format(ResponseFormat::json_schema(
                "   ",
                serde_json::json!({"type": "object"}),
            )),
        )
        .unwrap_err();
        assert_eq!(empty_name.code(), "invalid_request");

        let non_object = super::materialize_with_controls(
            &req,
            false,
            UnspecifiedReasoning::ProviderDefault,
            None,
            None,
            &InferenceCallControls::default()
                .with_response_format(ResponseFormat::json_schema("bad", serde_json::json!(42))),
        )
        .unwrap_err();
        assert_eq!(non_object.code(), "invalid_request");

        // R5: PromptCacheControl::Disabled emits no cache_control
        let disabled = super::materialize_with_controls(
            &req,
            false,
            UnspecifiedReasoning::ProviderDefault,
            None,
            None,
            &InferenceCallControls::default().with_prompt_cache(PromptCacheControl::Disabled),
        )
        .unwrap();
        assert!(disabled.cache_control.is_none());
    }
}
