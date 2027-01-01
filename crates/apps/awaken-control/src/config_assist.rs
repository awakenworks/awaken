// @formal surface requirement=model.routing.exact_binding
// @formal reason: Stateless single-shot advisory endpoint (POST /v1/config/assist/suggest).
// @formal reason: Performs zero database writes and creates zero Managed Sessions. Resolves
// @formal reason: models strictly through ModelPublicationResolver and materializes credentials
// @formal reason: strictly through VaultLocalMaterialAuthority without bypassing isolation.
//! Stateless single-shot structured advisory endpoint (`POST /v1/config/assist/suggest`).
//!
//! Serves inline form assistance (T1) — field optimization, multi-field agent
//! co-optimization, trial task generation, state-machine DSL drafting,
//! natural-language schedule parsing, and skill drafting — without creating a
//! Managed Session or mutating any persisted configuration.

use std::sync::Arc;

use async_trait::async_trait;
use awaken_admin_assistant::CapabilityReader;
use awaken_agent_config::ModelSelection;
use awaken_agent_contract::ScopeId;
use awaken_agent_contract::agent::content::{ContentBlock, extract_text};
use awaken_agent_contract::agent::message::Role;
use awaken_config_service::ModelPublicationResolver;
use awaken_credential_contract::{
    CredentialMaterialRequest, CredentialMaterialResolver, CredentialRealizationProfile,
    candidate_credential_material_binding, candidate_provider_expectation,
};
use awaken_credential_vault::SecretStore;
use awaken_credential_vault::VaultLocalMaterialAuthority;
use awaken_credential_vault::repo::CredentialRepo;
use awaken_deployment_contract::Cron;
use awaken_executable_agent_contract::capability::PluginConfigurationValidator;
use awaken_provider_genai::{AdapterKind, GenaiExecutor, OpenAiResponsesExecutor};
use awaken_runtime_contract::llm::{ChatMessage, ChatRequest, LlmExecutor};
use awaken_runtime_contract::resolved::{ModelProvisioning, ProviderAccessKind};
use awaken_time::{WallClock, WallClockExt as _};
use axum::extract::State;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::post;
use axum::{Json, Router};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

/// Supported stateless advisory kinds for `POST /v1/config/assist/suggest`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum AssistSuggestKind {
    AgentCoOptimize,
    FieldOptimize,
    TrialTask,
    StateMachine,
    ScheduleParse,
    SkillDraft,
    /// Domain-neutral structured object patch for any downstream Awaken product
    /// (e.g. Field mission/rule/basemap forms, Data blueprints, Workforce packs).
    ObjectPatch,
}

impl AssistSuggestKind {
    const fn as_str(self) -> &'static str {
        match self {
            Self::AgentCoOptimize => "agent_co_optimize",
            Self::FieldOptimize => "field_optimize",
            Self::TrialTask => "trial_task",
            Self::StateMachine => "state_machine",
            Self::ScheduleParse => "schedule_parse",
            Self::SkillDraft => "skill_draft",
            Self::ObjectPatch => "object_patch",
        }
    }
}

/// Request payload for `POST /v1/config/assist/suggest`.
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct AssistSuggestRequest {
    pub kind: AssistSuggestKind,
    #[serde(default)]
    pub current: Value,
    #[serde(default)]
    pub target_field: Option<String>,
    #[serde(default)]
    pub preset_id: Option<String>,
    /// Compatibility alias sent by `@awaken/ai-sdk-react`'s `useAwakenObjectPatch`.
    #[serde(default)]
    pub preset: Option<String>,
    #[serde(default)]
    pub instruction: Option<String>,
    /// Optional logical form/surface identifier (e.g. `field.mission_studio`).
    #[serde(default)]
    pub surface: Option<String>,
    /// Optional flat field map sent by `@awaken/ai-sdk-react`'s `useAwakenObjectPatch`.
    #[serde(default)]
    pub fields: Option<Value>,
    /// Optional JSON Schema or field descriptor guiding `object_patch` output.
    #[serde(default)]
    pub field_schema: Option<Value>,
    /// Optional list of fields manually edited by the operator; these are never
    /// auto-selected (`defaultSelected: false`) to prevent silent overwrite.
    #[serde(default)]
    pub human_edited_fields: Vec<String>,
}

/// Deterministic guardrail classification compatible with `@awaken/ui`'s `AiPatchGuardrail`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum AssistPatchGuardrailSeverity {
    Ok,
    Warn,
    Blocked,
}

/// Optional deterministic guardrail verdict attached to a proposed patch.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AssistPatchGuardrail {
    pub severity: AssistPatchGuardrailSeverity,
    pub message: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub code: Option<String>,
}

/// One proposed field patch compatible with `@awaken/ui`'s `AiFieldPatch`.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AssistPatch {
    pub field: String,
    pub label: String,
    pub before: String,
    pub after: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub display_before: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub display_after: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub guardrail: Option<AssistPatchGuardrail>,
    pub default_selected: bool,
}

/// Structured advisory proposal compatible with Vercel AI SDK `useObject`
/// and `@awaken/ui`'s `AiPatchProposal`.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AssistSuggestResponse {
    pub id: String,
    pub rationale: String,
    pub source_label: String,
    pub patches: Vec<AssistPatch>,
}

/// Raw completion returned by the single-shot model invocation seam.
#[derive(Debug, Clone)]
pub struct AssistCompletion {
    pub text: String,
    pub source_label: String,
}

/// Typed failure from the single-shot model invocation seam.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum AssistCompletionError {
    #[error("{0}")]
    NoModelConfigured(String),
    #[error("{0}")]
    ProviderFailed(String),
}

/// Narrow port for stateless single-shot LLM text completion in Control.
#[async_trait]
pub trait AssistCompleter: Send + Sync {
    async fn complete(
        &self,
        workspace_id: &str,
        system_prompt: &str,
        user_prompt: &str,
    ) -> Result<AssistCompletion, AssistCompletionError>;
}

/// Production [`AssistCompleter`] reusing Control's [`ModelPublicationResolver`],
/// [`VaultLocalMaterialAuthority`], and `awaken-provider-genai` without reading
/// ambient environment secrets or creating any Session.
pub struct ControlAssistCompleter {
    model_publication_resolver: Arc<dyn ModelPublicationResolver>,
    credentials: Arc<dyn CredentialRepo>,
    secrets: Arc<dyn SecretStore>,
    assistant_model_selection: Option<ModelSelection>,
    clock: Arc<dyn WallClock>,
}

impl ControlAssistCompleter {
    #[must_use]
    pub fn new(
        model_publication_resolver: Arc<dyn ModelPublicationResolver>,
        credentials: Arc<dyn CredentialRepo>,
        secrets: Arc<dyn SecretStore>,
        assistant_model_selection: Option<ModelSelection>,
        clock: Arc<dyn WallClock>,
    ) -> Self {
        Self {
            model_publication_resolver,
            credentials,
            secrets,
            assistant_model_selection,
            clock,
        }
    }

    async fn resolve_provider_candidate(
        &self,
        workspace: &ScopeId,
    ) -> Result<awaken_runtime_contract::resolved::ResolvedModelCandidate, AssistCompletionError>
    {
        let mut selections = Vec::new();
        if let Some(selection) = self.assistant_model_selection.clone() {
            selections.push(selection);
        }
        if !selections.contains(&ModelSelection::Auto) {
            selections.push(ModelSelection::Auto);
        }
        let mut last_error = "no runnable model is configured in this workspace".to_owned();
        for selection in selections {
            match self
                .model_publication_resolver
                .resolve_models(workspace, &selection, &[])
                .await
            {
                Ok(resolved) => {
                    if matches!(
                        resolved.primary.provisioning(),
                        ModelProvisioning::Provider {
                            access_kind: ProviderAccessKind::Direct,
                            ..
                        }
                    ) {
                        return Ok(resolved.primary);
                    }
                    last_error = format!(
                        "resolved model `{}` uses a non-direct execution backend that cannot run stateless control suggestions",
                        resolved.primary.binding().identity().1
                    );
                }
                Err(error) => {
                    last_error = error.to_string();
                }
            }
        }
        Err(AssistCompletionError::NoModelConfigured(last_error))
    }
}

#[async_trait]
impl AssistCompleter for ControlAssistCompleter {
    async fn complete(
        &self,
        workspace_id: &str,
        system_prompt: &str,
        user_prompt: &str,
    ) -> Result<AssistCompletion, AssistCompletionError> {
        let workspace = ScopeId::from(workspace_id);
        let candidate = self.resolve_provider_candidate(&workspace).await?;
        let public_model_id = candidate.binding().identity().1.to_owned();
        let ModelProvisioning::Provider {
            provider_ref,
            endpoint,
            unspecified_reasoning,
            ..
        } = candidate.provisioning()
        else {
            return Err(AssistCompletionError::NoModelConfigured(
                "resolved model is not backed by a direct provider endpoint".into(),
            ));
        };

        let secret = if let Some((access, binding)) =
            candidate_credential_material_binding(&candidate)
        {
            let authority = VaultLocalMaterialAuthority::new(
                self.credentials.clone(),
                self.secrets.clone(),
                self.clock.clone(),
            );
            let holder = CredentialRealizationProfile::self_hosted_native().inference_holder;
            let expected_provider = candidate_provider_expectation(&candidate).map_err(|reason| {
                AssistCompletionError::NoModelConfigured(format!(
                    "credential binding for model `{public_model_id}` failed provider check: {reason}"
                ))
            })?;
            let resolved_material = authority
                .resolve_exact(CredentialMaterialRequest {
                    access,
                    selected_holder: &holder,
                    binding: &binding,
                    expected_provider: expected_provider.as_ref().map(|e| e.as_borrowed()),
                })
                .await
                .map_err(|error| {
                    AssistCompletionError::NoModelConfigured(format!(
                        "credential for model `{public_model_id}` is unavailable: {error}"
                    ))
                })?;
            Some(resolved_material.material.into_secret().map_err(|error| {
                AssistCompletionError::NoModelConfigured(format!(
                    "credential material for model `{public_model_id}` could not be materialized: {error}"
                ))
            })?)
        } else {
            None
        };

        let auth = secret
            .as_ref()
            .map(|value| value.expose_secret().to_owned())
            .unwrap_or_default();
        let executor: Box<dyn LlmExecutor> = match endpoint.api_dialect.as_str() {
            "open_ai_responses" => Box::new(
                OpenAiResponsesExecutor::from_materialized_endpoint(
                    provider_ref.as_str(),
                    &endpoint.base_url,
                    auth,
                )
                .map_err(|error| AssistCompletionError::ProviderFailed(error.to_string()))?,
            ),
            dialect => {
                let adapter = adapter_kind_for_dialect(dialect, &endpoint.adapter_kind)?;
                Box::new(
                    GenaiExecutor::from_materialized_provider_endpoint(
                        provider_ref.as_str(),
                        adapter,
                        endpoint.base_url.clone(),
                        auth,
                        *unspecified_reasoning,
                    )
                    .map_err(|error| AssistCompletionError::ProviderFailed(error.to_string()))?,
                )
            }
        };

        let model_binding = if !endpoint.upstream_model.trim().is_empty() {
            awaken_runtime_contract::resolved::ModelBinding::parse(
                candidate.binding().identity().0,
                &endpoint.upstream_model,
                candidate.binding().identity().2,
            )
            .unwrap_or_else(|_| candidate.binding().clone())
        } else {
            candidate.binding().clone()
        };

        let request = ChatRequest {
            model_binding,
            inference: Default::default(),
            messages: vec![
                ChatMessage {
                    role: Role::System,
                    content: vec![ContentBlock::text(system_prompt)],
                },
                ChatMessage {
                    role: Role::User,
                    content: vec![ContentBlock::text(user_prompt)],
                },
            ],
            tools: Vec::new(),
        };

        let response = executor
            .infer(request)
            .await
            .map_err(|error| AssistCompletionError::ProviderFailed(error.to_string()))?;
        let text = extract_text(&response.output.blocks);
        Ok(AssistCompletion {
            text,
            source_label: format!("AI Proposal ({public_model_id})"),
        })
    }
}

fn adapter_kind_for_dialect(
    api_dialect: &str,
    adapter_kind: &str,
) -> Result<AdapterKind, AssistCompletionError> {
    match api_dialect {
        "anthropic_messages" => Ok(AdapterKind::Anthropic),
        "open_ai_chat" => Ok(AdapterKind::OpenAI),
        "gemini" => Ok(AdapterKind::Gemini),
        "vertex_gemini" => Ok(AdapterKind::Vertex),
        other => match adapter_kind.to_ascii_lowercase().as_str() {
            "anthropic" => Ok(AdapterKind::Anthropic),
            "openai" => Ok(AdapterKind::OpenAI),
            "gemini" => Ok(AdapterKind::Gemini),
            "vertex" => Ok(AdapterKind::Vertex),
            _ => Err(AssistCompletionError::NoModelConfigured(format!(
                "unsupported provider dialect `{other}` for stateless assist"
            ))),
        },
    }
}

#[derive(Clone)]
pub struct ConfigAssistState {
    completer: Arc<dyn AssistCompleter>,
    capabilities: Option<Arc<dyn CapabilityReader>>,
    state_machine_validator: Option<PluginConfigurationValidator>,
    state_machine_schema: Option<Value>,
    clock: Arc<dyn WallClock>,
}

impl ConfigAssistState {
    #[must_use]
    pub fn new(
        completer: Arc<dyn AssistCompleter>,
        capabilities: Option<Arc<dyn CapabilityReader>>,
        state_machine_validator: Option<PluginConfigurationValidator>,
        state_machine_schema: Option<Value>,
        clock: Arc<dyn WallClock>,
    ) -> Self {
        Self {
            completer,
            capabilities,
            state_machine_validator,
            state_machine_schema,
            clock,
        }
    }
}

/// Mount `POST /v1/config/assist/suggest` inside the Control Service/IAM domain.
pub fn router(state: ConfigAssistState) -> Router {
    Router::new()
        .route("/v1/config/assist/suggest", post(suggest))
        .with_state(state)
}

async fn suggest(
    State(state): State<ConfigAssistState>,
    crate::webhook_authoring::RequiredWorkspaceScope(workspace_id): crate::webhook_authoring::RequiredWorkspaceScope,
    Json(request): Json<AssistSuggestRequest>,
) -> Response {
    if request.kind == AssistSuggestKind::ScheduleParse {
        let now_ms = state.clock.now_ms();
        if let Some(deterministic) = try_deterministic_schedule_parse(&request, now_ms) {
            return (StatusCode::OK, Json(deterministic)).into_response();
        }
    }

    let capability_summary = match &state.capabilities {
        Some(reader) => {
            let caps = reader.capabilities().await;
            json!({
                "models": caps.models,
                "tools": caps.tools,
                "skills": caps.skills,
                "mcp_servers": caps.mcp_servers,
                "memory_stores": caps.memory_stores,
            })
        }
        None => Value::Null,
    };

    let (system_prompt, user_prompt) = build_prompts(
        &request,
        &capability_summary,
        state.state_machine_schema.as_ref(),
    );

    let completion = match state
        .completer
        .complete(&workspace_id, &system_prompt, &user_prompt)
        .await
    {
        Ok(completion) => completion,
        Err(AssistCompletionError::NoModelConfigured(detail)) => {
            return problem_json(
                StatusCode::CONFLICT,
                "assist_model_unavailable",
                "Assist model unavailable",
                detail,
            );
        }
        Err(AssistCompletionError::ProviderFailed(detail)) => {
            return problem_json(
                StatusCode::BAD_GATEWAY,
                "assist_provider_failed",
                "Assist provider failed",
                detail,
            );
        }
    };

    let mut proposal =
        match parse_proposal_response(&completion.text, &completion.source_label, &request) {
            Ok(proposal) => proposal,
            Err(detail) => {
                return problem_json(
                    StatusCode::UNPROCESSABLE_ENTITY,
                    "assist_invalid_proposal",
                    "Invalid assist proposal",
                    detail,
                );
            }
        };

    match request.kind {
        AssistSuggestKind::StateMachine => {
            if let Err(detail) = validate_and_normalize_state_machine_patches(
                &mut proposal.patches,
                state.state_machine_validator,
            ) {
                return problem_json(
                    StatusCode::UNPROCESSABLE_ENTITY,
                    "invalid_state_machine_dsl",
                    "Generated state machine DSL failed validation",
                    detail,
                );
            }
        }
        AssistSuggestKind::ScheduleParse => {
            let now_ms = state.clock.now_ms();
            if let Err(detail) = validate_schedule_patches(&proposal.patches, &request, now_ms) {
                return problem_json(
                    StatusCode::UNPROCESSABLE_ENTITY,
                    "invalid_schedule_cron",
                    "Generated schedule cron expression failed validation",
                    detail,
                );
            }
        }
        AssistSuggestKind::ObjectPatch => {
            if let Err(detail) = validate_object_patch_schema(&proposal.patches, &request) {
                return problem_json(
                    StatusCode::UNPROCESSABLE_ENTITY,
                    "invalid_object_patch_schema",
                    "Generated object patch violated declared field schema",
                    detail,
                );
            }
        }
        _ => {}
    }

    (StatusCode::OK, Json(proposal)).into_response()
}

fn problem_json(
    status: StatusCode,
    code: &str,
    title: &str,
    detail: impl Into<String>,
) -> Response {
    let detail = detail.into();
    (
        status,
        Json(json!({
            "type": "about:blank",
            "code": code,
            "title": title,
            "status": status.as_u16(),
            "detail": detail,
            "message": detail,
        })),
    )
        .into_response()
}

fn build_prompts(
    request: &AssistSuggestRequest,
    capabilities: &Value,
    state_machine_schema: Option<&Value>,
) -> (String, String) {
    let kind_guidance = match request.kind {
        AssistSuggestKind::AgentCoOptimize => {
            "Co-optimize the Agent configuration fields (such as display_name/title, description, system_prompt) consistently from the current draft. Only propose patches for fields that meaningfully improve."
        }
        AssistSuggestKind::FieldOptimize => {
            "Optimize only the requested target_field while staying consistent with the rest of the current object."
        }
        AssistSuggestKind::TrialTask => {
            "Draft a concise, realistic trial task prompt (field: `trial_task` or target_field) that exercises the Agent's instructions and tools."
        }
        AssistSuggestKind::StateMachine => {
            "Generate a valid Awaken state_machine plugin JSON configuration as a pretty-printed JSON string in the `after` value of field `state_machine`. The JSON MUST have top-level `{ \"machines\": [ ... ] }` where each machine has `name`, `initial`, `terminal`, and `transitions` (`on`, `from`, `to`)."
        }
        AssistSuggestKind::ScheduleParse => {
            "Convert the user's natural-language schedule into a standard 5-field cron expression in field `cron` (and optional IANA `timezone` if specified)."
        }
        AssistSuggestKind::SkillDraft => {
            "Draft a clean Awaken Skill definition (fields such as `name`, `description`, `instructions` or `content`) tailored to the user's instruction."
        }
        AssistSuggestKind::ObjectPatch => {
            "Propose minimal, schema-conformant field patches for the caller-supplied domain object. Respect `field_schema` when provided, and never silently overwrite fields listed in `human_edited_fields` (set `defaultSelected: false` for any human-edited field)."
        }
    };

    let schema_hint = if request.kind == AssistSuggestKind::StateMachine {
        state_machine_schema
            .map(|schema| format!("\nState machine JSON Schema:\n{schema}"))
            .unwrap_or_default()
    } else if request.kind == AssistSuggestKind::ObjectPatch {
        request
            .field_schema
            .as_ref()
            .map(|schema| format!("\nCaller field schema:\n{schema}"))
            .unwrap_or_default()
    } else {
        String::new()
    };

    let system_prompt = format!(
        "You are an Awaken configuration advisor. Return ONLY a single valid JSON object with NO markdown prose outside JSON.\n\
         Schema:\n\
         {{\"id\":\"string\",\"rationale\":\"one concise sentence\",\"sourceLabel\":\"AI Proposal\",\"patches\":[{{\"field\":\"string\",\"label\":\"Human Label\",\"before\":\"current string\",\"after\":\"proposed string\",\"reason\":\"optional brief reason\",\"defaultSelected\":true}}]}}\n\
         Rules:\n\
         - Never invent tools, models, or skills outside the provided workspace capabilities.\n\
         - Keep patches focused, deterministic, and directly applicable.\n\
         - {kind_guidance}{schema_hint}"
    );

    let payload = json!({
        "kind": request.kind.as_str(),
        "surface": request.surface,
        "target_field": request.target_field,
        "preset_id": request.preset_id.as_deref().or(request.preset.as_deref()),
        "instruction": request.instruction,
        "current": request.current,
        "field_schema": request.field_schema,
        "human_edited_fields": request.human_edited_fields,
        "workspace_capabilities": capabilities,
    });
    let user_prompt = serde_json::to_string_pretty(&payload).unwrap_or_else(|_| "{}".into());
    (system_prompt, user_prompt)
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawProposal {
    #[serde(default)]
    id: Option<String>,
    #[serde(default)]
    rationale: Option<String>,
    #[serde(default)]
    source_label: Option<String>,
    #[serde(default)]
    patches: Vec<RawPatch>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawPatch {
    field: String,
    #[serde(default)]
    label: Option<String>,
    #[serde(default)]
    before: Option<Value>,
    after: Value,
    #[serde(default)]
    display_before: Option<String>,
    #[serde(default)]
    display_after: Option<String>,
    #[serde(default)]
    reason: Option<String>,
    #[serde(default)]
    guardrail: Option<AssistPatchGuardrail>,
    #[serde(default)]
    default_selected: Option<bool>,
}

fn strip_code_fences(raw: &str) -> &str {
    let trimmed = raw.trim();
    if let Some(rest) = trimmed.strip_prefix("```") {
        let rest = rest
            .strip_prefix("json")
            .or_else(|| rest.strip_prefix("JSON"))
            .unwrap_or(rest);
        let rest = rest.trim_start_matches(['\r', '\n']);
        if let Some(body) = rest.strip_suffix("```") {
            return body.trim();
        }
    }
    trimmed
}

fn extract_json_object(raw: &str) -> &str {
    let stripped = strip_code_fences(raw);
    if stripped.starts_with('{') && stripped.ends_with('}') {
        return stripped;
    }
    if let (Some(start), Some(end)) = (stripped.find('{'), stripped.rfind('}'))
        && start < end
    {
        return &stripped[start..=end];
    }
    stripped
}

fn value_to_patch_string(value: &Value) -> String {
    match value {
        Value::Null => String::new(),
        Value::String(s) => s.clone(),
        other => serde_json::to_string_pretty(other).unwrap_or_else(|_| other.to_string()),
    }
}

fn current_field_string(current: &Value, field: &str) -> String {
    current
        .as_object()
        .and_then(|map| map.get(field))
        .map(value_to_patch_string)
        .unwrap_or_default()
}

fn humanize_field_label(field: &str) -> String {
    field
        .split(['_', '-', '.'])
        .filter(|segment| !segment.is_empty())
        .map(|segment| {
            let mut chars = segment.chars();
            chars.next().map_or_else(String::new, |first| {
                first.to_uppercase().collect::<String>() + chars.as_str()
            })
        })
        .collect::<Vec<_>>()
        .join(" ")
}

fn parse_proposal_response(
    raw: &str,
    default_source_label: &str,
    request: &AssistSuggestRequest,
) -> Result<AssistSuggestResponse, String> {
    let candidate_json = extract_json_object(raw);
    let parsed: RawProposal = serde_json::from_str(candidate_json)
        .map_err(|error| format!("model output was not a valid proposal JSON object: {error}"))?;
    if parsed.patches.is_empty() {
        return Err("model proposal contained no patches".into());
    }
    let mut patches = Vec::with_capacity(parsed.patches.len());
    for raw_patch in parsed.patches {
        let field = raw_patch.field.trim().to_owned();
        if field.is_empty() {
            return Err("proposal patch field must not be empty".into());
        }
        let before = raw_patch
            .before
            .as_ref()
            .map(value_to_patch_string)
            .unwrap_or_else(|| current_field_string(&request.current, &field));
        let after = value_to_patch_string(&raw_patch.after);
        let label = raw_patch
            .label
            .filter(|label| !label.trim().is_empty())
            .unwrap_or_else(|| humanize_field_label(&field));
        let is_human_edited = request
            .human_edited_fields
            .iter()
            .any(|edited| edited.trim() == field);
        let guardrail = raw_patch.guardrail.or_else(|| {
            if is_human_edited {
                Some(AssistPatchGuardrail {
                    severity: AssistPatchGuardrailSeverity::Warn,
                    message: "Field was edited manually; review before overwriting.".into(),
                    code: Some("HUMAN_EDITED_FIELD".into()),
                })
            } else {
                None
            }
        });
        let is_blocked = guardrail
            .as_ref()
            .is_some_and(|g| g.severity == AssistPatchGuardrailSeverity::Blocked);
        let default_selected = if is_blocked || is_human_edited {
            false
        } else {
            raw_patch.default_selected.unwrap_or_else(|| {
                before.trim().is_empty() || request.target_field.as_deref() == Some(field.as_str())
            })
        };
        patches.push(AssistPatch {
            field,
            label,
            before,
            after,
            display_before: raw_patch.display_before.filter(|s| !s.trim().is_empty()),
            display_after: raw_patch.display_after.filter(|s| !s.trim().is_empty()),
            reason: raw_patch.reason.filter(|reason| !reason.trim().is_empty()),
            guardrail,
            default_selected,
        });
    }
    let id = parsed
        .id
        .filter(|id| !id.trim().is_empty())
        .unwrap_or_else(|| format!("asg_{}", uuid::Uuid::new_v4().simple()));
    let rationale = parsed
        .rationale
        .filter(|text| !text.trim().is_empty())
        .unwrap_or_else(|| "Suggested configuration updates based on your current draft.".into());
    let source_label = parsed
        .source_label
        .filter(|label| !label.trim().is_empty())
        .unwrap_or_else(|| default_source_label.to_owned());

    Ok(AssistSuggestResponse {
        id,
        rationale,
        source_label,
        patches,
    })
}

fn validate_object_patch_schema(
    patches: &[AssistPatch],
    request: &AssistSuggestRequest,
) -> Result<(), String> {
    let Some(schema) = request.field_schema.as_ref().and_then(Value::as_object) else {
        return Ok(());
    };
    let forbid_additional =
        schema.get("additionalProperties").and_then(Value::as_bool) == Some(false);
    if !forbid_additional {
        return Ok(());
    }
    let Some(properties) = schema.get("properties").and_then(Value::as_object) else {
        return Ok(());
    };
    for patch in patches {
        if !properties.contains_key(&patch.field) {
            return Err(format!(
                "proposed patch field `{}` is not declared in field_schema.properties",
                patch.field
            ));
        }
    }
    Ok(())
}

fn validate_and_normalize_state_machine_patches(
    patches: &mut [AssistPatch],
    validator: Option<PluginConfigurationValidator>,
) -> Result<(), String> {
    if patches.is_empty() {
        return Err("state_machine suggestion must include a patch".to_owned());
    }
    let idx = patches
        .iter()
        .position(|patch| {
            patch.field == "state_machine" || patch.field == "config" || patch.field == "dsl"
        })
        .unwrap_or(0);
    let target = &mut patches[idx];

    let cleaned = extract_json_object(&target.after);
    let value: Value = serde_json::from_str(cleaned)
        .map_err(|error| format!("state_machine DSL must be valid JSON: {error}"))?;

    // Always run structural validation; additionally run the extension-owned
    // compiler validator when composed from platform_plugins.
    validate_state_machine_json_structure(&value)?;
    if let Some(validate_fn) = validator {
        validate_fn(Some(&value))?;
    }

    target.after = serde_json::to_string_pretty(&value)
        .map_err(|error| format!("serialize state_machine DSL: {error}"))?;
    Ok(())
}

/// Deterministic structural validator matching `awaken-ext-state-machine::StateMachineConfig`.
fn validate_state_machine_json_structure(value: &Value) -> Result<(), String> {
    let root = value
        .as_object()
        .ok_or_else(|| "state_machine config must be a JSON object".to_owned())?;
    for key in root.keys() {
        if !matches!(key.as_str(), "machines" | "continuation") {
            return Err(format!("unknown state_machine top-level field `{key}`"));
        }
    }
    let machines = root
        .get("machines")
        .and_then(Value::as_array)
        .ok_or_else(|| "state_machine config requires a `machines` array".to_owned())?;
    if machines.is_empty() {
        return Err("state_machine config must define at least one machine".to_owned());
    }
    let mut seen_names = std::collections::HashSet::new();
    for (idx, machine) in machines.iter().enumerate() {
        let obj = machine
            .as_object()
            .ok_or_else(|| format!("machines[{idx}] must be an object"))?;
        for key in obj.keys() {
            if !matches!(
                key.as_str(),
                "name"
                    | "scope"
                    | "key"
                    | "key_normalizer"
                    | "initial"
                    | "strict"
                    | "on_unmatched"
                    | "terminal"
                    | "transitions"
            ) {
                return Err(format!("machines[{idx}] has unknown field `{key}`"));
            }
        }
        let name = obj
            .get("name")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| format!("machines[{idx}].name must be a non-empty string"))?;
        if !seen_names.insert(name.to_owned()) {
            return Err(format!("duplicate machine name `{name}`"));
        }
        let initial = obj
            .get("initial")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| format!("machines[{idx}].initial must be a non-empty string"))?;
        let _ = initial;
        if let Some(scope) = obj.get("scope") {
            let valid = scope
                .as_str()
                .is_some_and(|s| matches!(s, "thread" | "run"));
            if !valid {
                return Err(format!("machines[{idx}].scope must be `thread` or `run`"));
            }
        }
        if let Some(transitions) = obj.get("transitions") {
            let arr = transitions
                .as_array()
                .ok_or_else(|| format!("machines[{idx}].transitions must be an array"))?;
            for (t_idx, transition) in arr.iter().enumerate() {
                let t = transition.as_object().ok_or_else(|| {
                    format!("machines[{idx}].transitions[{t_idx}] must be an object")
                })?;
                match t.get("on") {
                    Some(Value::String(s)) if !s.trim().is_empty() => {}
                    Some(Value::Object(map))
                        if map
                            .get("event")
                            .and_then(Value::as_str)
                            .is_some_and(|s| !s.trim().is_empty()) => {}
                    _ => {
                        return Err(format!(
                            "machines[{idx}].transitions[{t_idx}].on must be a tool pattern string or {{ event }}"
                        ));
                    }
                }
                match t.get("from") {
                    Some(Value::String(s)) if !s.trim().is_empty() => {}
                    Some(Value::Array(list))
                        if !list.is_empty()
                            && list
                                .iter()
                                .all(|v| v.as_str().is_some_and(|s| !s.trim().is_empty())) => {}
                    _ => {
                        return Err(format!(
                            "machines[{idx}].transitions[{t_idx}].from must be a non-empty state or array of states"
                        ));
                    }
                }
                let to = t
                    .get("to")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty());
                if to.is_none() {
                    return Err(format!(
                        "machines[{idx}].transitions[{t_idx}].to must be a non-empty state"
                    ));
                }
            }
        }
    }
    Ok(())
}

fn validate_schedule_patches(
    patches: &[AssistPatch],
    request: &AssistSuggestRequest,
    now_ms: u64,
) -> Result<(), String> {
    let cron_patch = patches
        .iter()
        .find(|patch| patch.field == "cron")
        .ok_or_else(|| "schedule_parse proposal must include a `cron` patch".to_owned())?;
    let timezone = patches
        .iter()
        .find(|patch| patch.field == "timezone")
        .map(|patch| patch.after.as_str())
        .or_else(|| {
            request
                .current
                .as_object()
                .and_then(|map| map.get("timezone"))
                .and_then(Value::as_str)
                .filter(|tz| !tz.trim().is_empty())
        })
        .unwrap_or("UTC");
    Cron::parse(cron_patch.after.trim())?;
    Cron::preview_runs(cron_patch.after.trim(), timezone, now_ms, 1)?;
    Ok(())
}

/// Fast deterministic parser for common natural-language schedules and raw 5-field
/// cron expressions, validated through [`Cron::parse`] and [`Cron::preview_runs`].
/// Returns `None` for ambiguous/complex phrasings so the caller falls back to LLM.
pub(crate) fn try_deterministic_schedule_parse(
    request: &AssistSuggestRequest,
    now_ms: u64,
) -> Option<AssistSuggestResponse> {
    let raw_input = request
        .instruction
        .as_deref()
        .or_else(|| {
            request
                .current
                .as_object()
                .and_then(|m| m.get("instruction").or_else(|| m.get("text")))
                .and_then(Value::as_str)
        })?
        .trim();
    if raw_input.is_empty() {
        return None;
    }

    let extracted_tz = extract_timezone(raw_input);
    let effective_tz = extracted_tz
        .as_deref()
        .or_else(|| {
            request
                .current
                .as_object()
                .and_then(|m| m.get("timezone"))
                .and_then(Value::as_str)
                .filter(|tz| !tz.trim().is_empty())
        })
        .unwrap_or("UTC");

    let (cron_expr, summary) = parse_common_schedule(raw_input)?;

    // Deterministic Cron validation before returning.
    Cron::parse(&cron_expr).ok()?;
    let preview = Cron::preview_runs(&cron_expr, effective_tz, now_ms, 1).ok()?;
    let next_hint = preview
        .first()
        .map(|run| format!(" Next run ({effective_tz}): {}.", run.local))
        .unwrap_or_default();

    let current_cron = current_field_string(&request.current, "cron");
    let mut patches = vec![AssistPatch {
        field: "cron".into(),
        label: "Cron Expression".into(),
        before: current_cron,
        after: cron_expr,
        display_before: None,
        display_after: None,
        reason: Some(format!("{summary}.{next_hint}")),
        guardrail: None,
        default_selected: true,
    }];

    if let Some(tz) = extracted_tz {
        let current_tz = current_field_string(&request.current, "timezone");
        if current_tz != tz {
            patches.push(AssistPatch {
                field: "timezone".into(),
                label: "Timezone".into(),
                before: current_tz,
                after: tz,
                display_before: None,
                display_after: None,
                reason: Some("Detected timezone from schedule description.".into()),
                guardrail: None,
                default_selected: true,
            });
        }
    }

    Some(AssistSuggestResponse {
        id: format!("asg_{}", uuid::Uuid::new_v4().simple()),
        rationale: format!("{summary}.{next_hint}"),
        source_label: "Rule Engine".into(),
        patches,
    })
}

fn parse_common_schedule(input: &str) -> Option<(String, String)> {
    let trimmed = input.trim();
    // 1. Direct 5-field cron expression.
    if trimmed.split_whitespace().count() == 5 && Cron::parse(trimmed).is_ok() {
        return Some((
            trimmed.split_whitespace().collect::<Vec<_>>().join(" "),
            "Validated 5-field cron expression".into(),
        ));
    }

    let lower = trimmed.to_ascii_lowercase();

    // 2. Every N minutes / every minute.
    if let Some(mins) = parse_every_n_minutes(&lower, trimmed) {
        let expr = if mins == 1 {
            "* * * * *".to_owned()
        } else {
            format!("*/{mins} * * * *")
        };
        return Some((expr, format!("Runs every {mins} minute(s)")));
    }

    // 3. Hourly / every N hours.
    if let Some(hours) = parse_every_n_hours(&lower, trimmed) {
        let expr = if hours == 1 {
            "0 * * * *".to_owned()
        } else {
            format!("0 */{hours} * * *")
        };
        return Some((expr, format!("Runs every {hours} hour(s)")));
    }

    let (hour, minute) = parse_time_of_day(&lower, trimmed)?;

    // 4. Weekdays (Mon-Fri).
    if lower.contains("weekday")
        || lower.contains("mon-fri")
        || lower.contains("mon to fri")
        || lower.contains("monday through friday")
        || lower.contains("monday to friday")
        || trimmed.contains("工作日")
        || trimmed.contains("周一到周五")
        || trimmed.contains("周一至周五")
    {
        return Some((
            format!("{minute} {hour} * * 1-5"),
            format!("Runs on weekdays (Mon-Fri) at {hour:02}:{minute:02}"),
        ));
    }

    // 5. Weekends (Sat, Sun).
    if lower.contains("weekend") || trimmed.contains("周末") {
        return Some((
            format!("{minute} {hour} * * 0,6"),
            format!("Runs on weekends (Sat-Sun) at {hour:02}:{minute:02}"),
        ));
    }

    // 6. Specific weekday.
    if let Some((dow, day_label)) = parse_single_weekday(&lower, trimmed) {
        return Some((
            format!("{minute} {hour} * * {dow}"),
            format!("Runs every {day_label} at {hour:02}:{minute:02}"),
        ));
    }

    // 7. Monthly on day N.
    if (lower.contains("monthly") || lower.contains("every month") || trimmed.contains("每月"))
        && let Some(dom) = parse_day_of_month(&lower, trimmed)
    {
        return Some((
            format!("{minute} {hour} {dom} * *"),
            format!("Runs monthly on day {dom} at {hour:02}:{minute:02}"),
        ));
    }

    // 8. Daily.
    if lower.contains("daily")
        || lower.contains("every day")
        || lower.contains("everyday")
        || lower.contains("every morning")
        || lower.contains("every evening")
        || lower.contains("every night")
        || trimmed.contains("每天")
        || trimmed.contains("每日")
    {
        return Some((
            format!("{minute} {hour} * * *"),
            format!("Runs daily at {hour:02}:{minute:02}"),
        ));
    }

    None
}

fn parse_every_n_minutes(lower: &str, raw: &str) -> Option<u32> {
    if lower == "every minute" || raw == "每分钟" {
        return Some(1);
    }
    if let Some(rest) = lower.strip_prefix("every ") {
        let mut parts = rest.split_whitespace();
        let n: u32 = parts.next()?.parse().ok()?;
        let unit = parts.next()?;
        if (1..=59).contains(&n) && matches!(unit, "min" | "mins" | "minute" | "minutes") {
            return Some(n);
        }
    }
    if let Some(rest) = raw.strip_prefix("每")
        && let Some(num_part) = rest.strip_suffix("分钟")
    {
        let n: u32 = num_part.trim().parse().ok()?;
        if (1..=59).contains(&n) {
            return Some(n);
        }
    }
    None
}

fn parse_every_n_hours(lower: &str, raw: &str) -> Option<u32> {
    if lower == "hourly" || lower == "every hour" || raw == "每小时" {
        return Some(1);
    }
    if let Some(rest) = lower.strip_prefix("every ") {
        let mut parts = rest.split_whitespace();
        let n: u32 = parts.next()?.parse().ok()?;
        let unit = parts.next()?;
        if (1..=23).contains(&n) && matches!(unit, "hr" | "hrs" | "hour" | "hours") {
            return Some(n);
        }
    }
    if let Some(rest) = raw.strip_prefix("每")
        && let Some(num_part) = rest.strip_suffix("小时")
    {
        let n: u32 = num_part.trim().parse().ok()?;
        if (1..=23).contains(&n) {
            return Some(n);
        }
    }
    None
}

fn parse_time_of_day(lower: &str, raw: &str) -> Option<(u32, u32)> {
    // Handle `HH:MM`, `HH:MMam/pm`, `Ham`, `Hpm`, `H am`, `H pm`.
    let tokens: Vec<&str> = lower
        .split(|ch: char| ch.is_whitespace() || matches!(ch, ',' | ';' | '(' | ')'))
        .filter(|tok| !tok.is_empty())
        .collect();
    for (idx, tok) in tokens.iter().enumerate() {
        let next_meridiem = tokens
            .get(idx + 1)
            .copied()
            .filter(|next| matches!(*next, "am" | "pm"));
        if let Some((h, m)) = parse_clock_token(tok, next_meridiem) {
            return Some((h, m));
        }
    }
    // Handle Chinese time like `早上9点`, `上午9点30分`, `晚上8点`, `14点半`.
    if let Some(pos) = raw.find('点') {
        let prefix = &raw[..pos];
        let digits: String = prefix
            .chars()
            .rev()
            .take_while(|c| c.is_ascii_digit())
            .collect::<String>()
            .chars()
            .rev()
            .collect();
        if let Ok(mut hour) = digits.parse::<u32>() {
            let suffix = &raw[pos + '点'.len_utf8()..];
            let minute = if suffix.starts_with('半') {
                30
            } else {
                let min_digits: String =
                    suffix.chars().take_while(|c| c.is_ascii_digit()).collect();
                if min_digits.is_empty() {
                    0
                } else {
                    min_digits.parse::<u32>().ok()?
                }
            };
            if (raw.contains("下午") || raw.contains("晚上") || raw.contains("傍晚"))
                && (1..=11).contains(&hour)
            {
                hour += 12;
            }
            if hour <= 23 && minute <= 59 {
                return Some((hour, minute));
            }
        }
    }
    if lower.contains("midnight") {
        return Some((0, 0));
    }
    if lower.contains("noon") {
        return Some((12, 0));
    }
    None
}

fn parse_clock_token(tok: &str, trailing_meridiem: Option<&str>) -> Option<(u32, u32)> {
    let (core, meridiem) = if let Some(rest) = tok.strip_suffix("am") {
        (rest, Some("am"))
    } else if let Some(rest) = tok.strip_suffix("pm") {
        (rest, Some("pm"))
    } else {
        (tok, trailing_meridiem)
    };
    if let Some((h_str, m_str)) = core.split_once(':') {
        let mut hour: u32 = h_str.parse().ok()?;
        let minute: u32 = m_str.parse().ok()?;
        if minute > 59 {
            return None;
        }
        hour = apply_meridiem(hour, meridiem)?;
        return (hour <= 23).then_some((hour, minute));
    }
    if let Some(m) = meridiem {
        let hour: u32 = core.parse().ok()?;
        let hour = apply_meridiem(hour, Some(m))?;
        return (hour <= 23).then_some((hour, 0));
    }
    None
}

fn apply_meridiem(hour: u32, meridiem: Option<&str>) -> Option<u32> {
    match meridiem {
        Some("am") => {
            if (1..=12).contains(&hour) {
                Some(if hour == 12 { 0 } else { hour })
            } else {
                None
            }
        }
        Some("pm") => {
            if (1..=12).contains(&hour) {
                Some(if hour == 12 { 12 } else { hour + 12 })
            } else {
                None
            }
        }
        None => Some(hour),
        _ => None,
    }
}

fn parse_single_weekday(lower: &str, raw: &str) -> Option<(u32, &'static str)> {
    const DAYS: &[(&[&str], &[&str], u32, &str)] = &[
        (
            &["sunday", "sundays"],
            &["周日", "星期日", "星期天"],
            0,
            "Sunday",
        ),
        (&["monday", "mondays"], &["周一", "星期一"], 1, "Monday"),
        (&["tuesday", "tuesdays"], &["周二", "星期二"], 2, "Tuesday"),
        (
            &["wednesday", "wednesdays"],
            &["周三", "星期三"],
            3,
            "Wednesday",
        ),
        (
            &["thursday", "thursdays"],
            &["周四", "星期四"],
            4,
            "Thursday",
        ),
        (&["friday", "fridays"], &["周五", "星期五"], 5, "Friday"),
        (
            &["saturday", "saturdays"],
            &["周六", "星期六"],
            6,
            "Saturday",
        ),
    ];
    let mut matched = None;
    for &(en, zh, dow, label) in DAYS {
        if en.iter().any(|w| lower.contains(w)) || zh.iter().any(|w| raw.contains(w)) {
            if matched.is_some() {
                // Multiple distinct weekdays -> let LLM handle or avoid ambiguity.
                return None;
            }
            matched = Some((dow, label));
        }
    }
    matched
}

fn parse_day_of_month(lower: &str, raw: &str) -> Option<u32> {
    for token in lower.split_whitespace() {
        let stripped = token
            .trim_end_matches("st")
            .trim_end_matches("nd")
            .trim_end_matches("rd")
            .trim_end_matches("th");
        if stripped != token
            && let Ok(day) = stripped.parse::<u32>()
            && (1..=31).contains(&day)
        {
            return Some(day);
        }
    }
    if let Some(pos) = lower.find("day ") {
        let rest = &lower[pos + 4..];
        let digits: String = rest.chars().take_while(|c| c.is_ascii_digit()).collect();
        if let Ok(day) = digits.parse::<u32>()
            && (1..=31).contains(&day)
        {
            return Some(day);
        }
    }
    if let Some(pos) = raw.find("每月") {
        let rest = &raw[pos + "每月".len()..];
        let digits: String = rest.chars().take_while(|c| c.is_ascii_digit()).collect();
        if let Ok(day) = digits.parse::<u32>()
            && (1..=31).contains(&day)
        {
            return Some(day);
        }
    }
    None
}

fn extract_timezone(input: &str) -> Option<String> {
    for token in input.split(|c: char| c.is_whitespace() || matches!(c, ',' | '(' | ')')) {
        if token.contains('/')
            && token.len() >= 5
            && token
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'/' | b'_' | b'-' | b'+'))
            && Cron::preview_runs("0 0 * * *", token, 1_700_000_000_000, 1).is_ok()
        {
            return Some(token.to_owned());
        }
    }
    let lower = input.to_ascii_lowercase();
    if lower
        .split_whitespace()
        .any(|tok| tok == "utc" || tok == "gmt")
    {
        return Some("UTC".into());
    }
    if input.contains("北京") || lower.contains("beijing") || lower.contains("shanghai") {
        return Some("Asia/Shanghai".into());
    }
    if input.contains("东京") || lower.contains("tokyo") {
        return Some("Asia/Tokyo".into());
    }
    if lower
        .split_whitespace()
        .any(|tok| matches!(tok, "pst" | "pdt"))
    {
        return Some("America/Los_Angeles".into());
    }
    if lower
        .split_whitespace()
        .any(|tok| matches!(tok, "est" | "edt"))
    {
        return Some("America/New_York".into());
    }
    None
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use awaken_agent_config::ModelSelection;
    use awaken_config_service::{
        ModelPublicationResolver, PublicationResolutionError, ResolvedPublicationModels,
    };
    use awaken_credential_vault::InMemorySecretStore;
    use awaken_credential_vault::repo::InMemoryCredentialRepo;
    use awaken_runtime_contract::resolved::ModelBinding;
    use axum::body::{Body, to_bytes};
    use axum::http::{Request, header};
    use tower::ServiceExt as _;

    use super::*;

    struct FixedCompleter {
        result: Result<AssistCompletion, AssistCompletionError>,
    }

    #[async_trait]
    impl AssistCompleter for FixedCompleter {
        async fn complete(
            &self,
            _workspace_id: &str,
            _system_prompt: &str,
            _user_prompt: &str,
        ) -> Result<AssistCompletion, AssistCompletionError> {
            self.result.clone()
        }
    }

    struct EmptyModelResolver;

    #[async_trait]
    impl ModelPublicationResolver for EmptyModelResolver {
        async fn resolve_models(
            &self,
            _workspace: &ScopeId,
            _selection: &ModelSelection,
            _fallbacks: &[ModelBinding],
        ) -> Result<ResolvedPublicationModels, PublicationResolutionError> {
            Err(PublicationResolutionError::Invalid(
                "no active provider model in workspace".into(),
            ))
        }
    }

    fn stamped(router: Router, workspace: &str) -> Router {
        let workspace = workspace.to_owned();
        router.layer(axum::middleware::from_fn(
            move |mut req: axum::extract::Request, next: axum::middleware::Next| {
                let workspace = workspace.clone();
                async move {
                    req.extensions_mut().insert(
                        awaken_runtime_contract::runs::scope::WorkspaceScope(workspace),
                    );
                    next.run(req).await
                }
            },
        ))
    }

    struct TestClock(u64);

    impl WallClock for TestClock {
        fn now(&self) -> awaken_time::UtcTime {
            awaken_time::UtcTime::from_epoch_ms(self.0)
        }
    }

    fn fixed_clock() -> Arc<dyn WallClock> {
        Arc::new(TestClock(1_700_000_000_000))
    }

    #[tokio::test]
    async fn schedule_parse_handles_common_patterns_deterministically_without_llm() {
        let completer = Arc::new(FixedCompleter {
            result: Err(AssistCompletionError::NoModelConfigured(
                "must not be called for deterministic schedule".into(),
            )),
        });
        let app = stamped(
            router(ConfigAssistState::new(
                completer,
                None,
                None,
                None,
                fixed_clock(),
            )),
            "ws_default",
        );

        for (instruction, expected_cron, expected_tz) in [
            ("weekdays at 9am UTC", "0 9 * * 1-5", Some("UTC")),
            (
                "every day at 08:30 Asia/Shanghai",
                "30 8 * * *",
                Some("Asia/Shanghai"),
            ),
            ("every 15 minutes", "*/15 * * * *", None),
            ("every monday at 10:30pm", "30 22 * * 1", None),
            (
                "每个工作日早上9点 北京时间",
                "0 9 * * 1-5",
                Some("Asia/Shanghai"),
            ),
            ("0 6 * * 1-5", "0 6 * * 1-5", None),
        ] {
            let resp = app
                .clone()
                .oneshot(
                    Request::post("/v1/config/assist/suggest")
                        .header(header::CONTENT_TYPE, "application/json")
                        .body(Body::from(
                            json!({
                                "kind": "schedule_parse",
                                "current": { "cron": "", "timezone": "" },
                                "instruction": instruction
                            })
                            .to_string(),
                        ))
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(resp.status(), StatusCode::OK, "instruction: {instruction}");
            let body: AssistSuggestResponse =
                serde_json::from_slice(&to_bytes(resp.into_body(), 1024 * 64).await.unwrap())
                    .unwrap();
            assert_eq!(body.source_label, "Rule Engine");
            let cron_patch = body
                .patches
                .iter()
                .find(|p| p.field == "cron")
                .expect("cron patch");
            assert_eq!(
                cron_patch.after, expected_cron,
                "instruction: {instruction}"
            );
            assert!(cron_patch.default_selected);
            if let Some(tz) = expected_tz {
                let tz_patch = body
                    .patches
                    .iter()
                    .find(|p| p.field == "timezone")
                    .expect("timezone patch");
                assert_eq!(tz_patch.after, tz);
            }
        }
    }

    #[tokio::test]
    async fn unconfigured_model_returns_409_conflict_problem_json() {
        let completer = Arc::new(ControlAssistCompleter::new(
            Arc::new(EmptyModelResolver),
            Arc::new(InMemoryCredentialRepo::new()),
            Arc::new(InMemorySecretStore::new()),
            None,
            fixed_clock(),
        ));
        let app = stamped(
            router(ConfigAssistState::new(
                completer,
                None,
                None,
                None,
                fixed_clock(),
            )),
            "ws_default",
        );

        let resp = app
            .oneshot(
                Request::post("/v1/config/assist/suggest")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(
                        json!({
                            "kind": "agent_co_optimize",
                            "current": { "display_name": "Helper", "system_prompt": "help users" }
                        })
                        .to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::CONFLICT);
        let body: Value =
            serde_json::from_slice(&to_bytes(resp.into_body(), 1024 * 64).await.unwrap()).unwrap();
        assert_eq!(body["status"], 409);
        assert_eq!(body["code"], "assist_model_unavailable");
    }

    #[tokio::test]
    async fn state_machine_suggest_validates_dsl_deterministically_before_returning() {
        let valid_dsl = json!({
            "machines": [{
                "name": "review_gate",
                "initial": "draft",
                "terminal": ["done"],
                "transitions": [{
                    "on": "read*",
                    "from": "draft",
                    "to": "reviewed"
                }, {
                    "on": "write*",
                    "from": "reviewed",
                    "to": "done"
                }]
            }]
        });
        let valid_completer = Arc::new(FixedCompleter {
            result: Ok(AssistCompletion {
                text: json!({
                    "id": "asg_sm_1",
                    "rationale": "Require reading before writing.",
                    "sourceLabel": "AI Proposal",
                    "patches": [{
                        "field": "state_machine",
                        "label": "State Machine",
                        "before": "",
                        "after": valid_dsl.to_string(),
                        "defaultSelected": true
                    }]
                })
                .to_string(),
                source_label: "AI Proposal".into(),
            }),
        });
        let app = stamped(
            router(ConfigAssistState::new(
                valid_completer,
                None,
                None,
                None,
                fixed_clock(),
            )),
            "ws_default",
        );
        let ok_resp = app
            .oneshot(
                Request::post("/v1/config/assist/suggest")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(
                        json!({
                            "kind": "state_machine",
                            "current": {},
                            "instruction": "Read before writing"
                        })
                        .to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(ok_resp.status(), StatusCode::OK);
        let ok_body: AssistSuggestResponse =
            serde_json::from_slice(&to_bytes(ok_resp.into_body(), 1024 * 64).await.unwrap())
                .unwrap();
        assert_eq!(ok_body.patches.len(), 1);
        assert_eq!(ok_body.patches[0].field, "state_machine");
        let parsed: Value = serde_json::from_str(&ok_body.patches[0].after).unwrap();
        assert_eq!(parsed["machines"][0]["name"], "review_gate");

        // Invalid DSL (missing `initial`) must be rejected with 422.
        let invalid_completer = Arc::new(FixedCompleter {
            result: Ok(AssistCompletion {
                text: json!({
                    "rationale": "Broken machine",
                    "patches": [{
                        "field": "state_machine",
                        "label": "State Machine",
                        "before": "",
                        "after": "{\"machines\":[{\"name\":\"broken\"}]}",
                        "defaultSelected": true
                    }]
                })
                .to_string(),
                source_label: "AI Proposal".into(),
            }),
        });
        let bad_app = stamped(
            router(ConfigAssistState::new(
                invalid_completer,
                None,
                None,
                None,
                fixed_clock(),
            )),
            "ws_default",
        );
        let bad_resp = bad_app
            .oneshot(
                Request::post("/v1/config/assist/suggest")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(
                        json!({
                            "kind": "state_machine",
                            "current": {},
                            "instruction": "broken"
                        })
                        .to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(bad_resp.status(), StatusCode::UNPROCESSABLE_ENTITY);
        let bad_body: Value =
            serde_json::from_slice(&to_bytes(bad_resp.into_body(), 1024 * 64).await.unwrap())
                .unwrap();
        assert_eq!(bad_body["code"], "invalid_state_machine_dsl");
    }

    #[tokio::test]
    async fn agent_co_optimize_returns_structured_camel_case_patches() {
        let completer = Arc::new(FixedCompleter {
            result: Ok(AssistCompletion {
                text: "```json\n{\"rationale\":\"Clarified agent title and prompt.\",\"patches\":[{\"field\":\"display_name\",\"label\":\"Display Name\",\"after\":\"Incident Triage Specialist\",\"reason\":\"More specific role title\",\"defaultSelected\":true},{\"field\":\"system_prompt\",\"label\":\"System Prompt\",\"after\":\"Triage incoming alerts and propose root causes.\",\"defaultSelected\":true}]}\n```".into(),
                source_label: "AI Proposal (test-model)".into(),
            }),
        });
        let app = stamped(
            router(ConfigAssistState::new(
                completer,
                None,
                None,
                None,
                fixed_clock(),
            )),
            "ws_default",
        );
        let resp = app
            .oneshot(
                Request::post("/v1/config/assist/suggest")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(
                        json!({
                            "kind": "agent_co_optimize",
                            "current": {
                                "display_name": "helper",
                                "system_prompt": ""
                            }
                        })
                        .to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let wire: Value =
            serde_json::from_slice(&to_bytes(resp.into_body(), 1024 * 64).await.unwrap()).unwrap();
        assert!(wire["id"].as_str().unwrap().starts_with("asg_"));
        assert_eq!(wire["sourceLabel"], "AI Proposal (test-model)");
        assert_eq!(wire["rationale"], "Clarified agent title and prompt.");
        assert_eq!(wire["patches"][0]["field"], "display_name");
        assert_eq!(wire["patches"][0]["before"], "helper");
        assert_eq!(wire["patches"][0]["after"], "Incident Triage Specialist");
        assert_eq!(wire["patches"][0]["defaultSelected"], true);
        assert_eq!(wire["patches"][1]["before"], "");
        assert_eq!(wire["patches"][1]["defaultSelected"], true);
    }

    #[tokio::test]
    async fn object_patch_supports_generic_surface_schema_and_protects_human_edited_fields() {
        let completer = Arc::new(FixedCompleter {
            result: Ok(AssistCompletion {
                text: json!({
                    "rationale": "Updated mission title and cruising speed from field schema.",
                    "patches": [
                        {
                            "field": "mission_name",
                            "label": "Mission Name",
                            "after": "North Tank Morning Patrol",
                            "defaultSelected": true
                        },
                        {
                            "field": "cruise_speed_mps",
                            "label": "Cruise Speed",
                            "after": "8",
                            "displayBefore": "5 m/s",
                            "displayAfter": "8 m/s",
                            "defaultSelected": true
                        }
                    ]
                })
                .to_string(),
                source_label: "AI Proposal (object-patch)".into(),
            }),
        });
        let app = stamped(
            router(ConfigAssistState::new(
                completer,
                None,
                None,
                None,
                fixed_clock(),
            )),
            "ws_default",
        );
        let resp = app
            .oneshot(
                Request::post("/v1/config/assist/suggest")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(
                        json!({
                            "kind": "object_patch",
                            "surface": "field.mission_studio",
                            "current": {
                                "mission_name": "Manual Title",
                                "cruise_speed_mps": "5"
                            },
                            "human_edited_fields": ["mission_name"],
                            "field_schema": {
                                "type": "object",
                                "additionalProperties": false,
                                "properties": {
                                    "mission_name": { "type": "string" },
                                    "cruise_speed_mps": { "type": "number" }
                                }
                            },
                            "instruction": "Optimize speed for morning patrol"
                        })
                        .to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let wire: Value =
            serde_json::from_slice(&to_bytes(resp.into_body(), 1024 * 64).await.unwrap()).unwrap();
        assert_eq!(wire["patches"][0]["field"], "mission_name");
        assert_eq!(wire["patches"][0]["defaultSelected"], false);
        assert_eq!(wire["patches"][0]["guardrail"]["severity"], "warn");
        assert_eq!(
            wire["patches"][0]["guardrail"]["code"],
            "HUMAN_EDITED_FIELD"
        );
        assert_eq!(wire["patches"][1]["field"], "cruise_speed_mps");
        assert_eq!(wire["patches"][1]["displayAfter"], "8 m/s");
        assert_eq!(wire["patches"][1]["defaultSelected"], true);
    }

    #[tokio::test]
    async fn object_patch_rejects_undeclared_fields_when_schema_forbids_additional_properties() {
        let completer = Arc::new(FixedCompleter {
            result: Ok(AssistCompletion {
                text: json!({
                    "rationale": "Attempted out-of-schema field.",
                    "patches": [
                        {
                            "field": "disable_nfz",
                            "label": "Disable NFZ",
                            "after": "true",
                            "defaultSelected": true
                        }
                    ]
                })
                .to_string(),
                source_label: "AI Proposal (object-patch)".into(),
            }),
        });
        let app = stamped(
            router(ConfigAssistState::new(
                completer,
                None,
                None,
                None,
                fixed_clock(),
            )),
            "ws_default",
        );
        let resp = app
            .oneshot(
                Request::post("/v1/config/assist/suggest")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(
                        json!({
                            "kind": "object_patch",
                            "surface": "field.mission_studio",
                            "current": { "mission_name": "Patrol" },
                            "field_schema": {
                                "type": "object",
                                "additionalProperties": false,
                                "properties": {
                                    "mission_name": { "type": "string" }
                                }
                            }
                        })
                        .to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::UNPROCESSABLE_ENTITY);
        let wire: Value =
            serde_json::from_slice(&to_bytes(resp.into_body(), 1024 * 64).await.unwrap()).unwrap();
        assert_eq!(wire["code"], "invalid_object_patch_schema");
    }

    #[tokio::test]
    async fn suggest_accepts_use_awaken_object_patch_fields_and_preset_while_denying_unknown_keys()
    {
        // Real browser `AgentInlineAssist` / `useAwakenObjectPatch` sends `surface`,
        // `fields`, and `preset` alongside `kind`/`current`/`preset_id`.
        let completer = Arc::new(FixedCompleter {
            result: Ok(AssistCompletion {
                text: json!({
                    "rationale": "Normalized schedule.",
                    "patches": [
                        { "field": "cron", "label": "Cron", "after": "0 9 * * 1-5" }
                    ]
                })
                .to_string(),
                source_label: "AI Proposal".into(),
            }),
        });
        let app = stamped(
            router(ConfigAssistState::new(
                completer,
                None,
                None,
                None,
                fixed_clock(),
            )),
            "ws_default",
        );

        let ok_resp = app
            .clone()
            .oneshot(
                Request::post("/v1/config/assist/suggest")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(
                        json!({
                            "kind": "schedule_parse",
                            "surface": "schedule_parse",
                            "current": { "cron": "0 9 * * *", "timezone": "UTC" },
                            "fields": { "cron": "0 9 * * *", "timezone": "UTC" },
                            "preset_id": "weekday_morning",
                            "preset": "weekday_morning",
                            "instruction": "Weekdays at 9am"
                        })
                        .to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(ok_resp.status(), StatusCode::OK);

        // Truly unknown fields remain rejected with 422 (`deny_unknown_fields`).
        let bad_resp = app
            .oneshot(
                Request::post("/v1/config/assist/suggest")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(
                        json!({
                            "kind": "schedule_parse",
                            "current": {},
                            "unexpected_bogus_key": true
                        })
                        .to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(bad_resp.status(), StatusCode::UNPROCESSABLE_ENTITY);
    }
}
