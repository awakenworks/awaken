// @formal surface requirement=control.agent_profiles.immutable_profile
// @formal reason: This source implements the repository-controlled agent profile product boundary and is
// @formal reason: classified against its product requirement; this link is not a formal-proof claim.
//! Compilation: a pure config → executable-snapshot function.

use awaken_agent_contract::{ToolPermissionRequirement, ToolsetSource};
use awaken_runtime_contract::resolved::ResolvedModelCandidate;
use awaken_runtime_contract::resolved::{ToolDescriptor, ToolKind};
use awaken_runtime_contract::snapshot::AgentSnapshotMetadata;
use awaken_runtime_contract::snapshot::ExecutableAgentSnapshot;
use awaken_tool_pattern::tool_id_match;

use crate::config::{AgentConfig, AgentKind, MultiagentConfig};

#[cfg(test)]
mod acp_alias_tests;
mod agent_bindings;
mod executable_projection;
mod fingerprint;
mod processing_geography;
mod tool_presentation;

use fingerprint::fingerprint_of;

mod error;
pub use error::CompileError;

/// Assemble the one immutable publication produced by configuration resolution.
/// `metadata` records every input the configuration plane read; runtime code never
/// calls this function and therefore cannot re-resolve or broaden those inputs.
/// The catalog owner's trusted `pattern_selectable` projection narrows only
/// broad matching; an exact reference still resolves against the full catalog.
pub fn compile_resolved(
    config: &AgentConfig,
    tools: &[ToolDescriptor],
    metadata: AgentSnapshotMetadata,
    pattern_selectable: fn(&ToolDescriptor) -> bool,
) -> Result<ExecutableAgentSnapshot, CompileError> {
    let primary = config
        .model_binding
        .resolved()
        .cloned()
        .map(ResolvedModelCandidate::host);
    let candidates = config
        .model_fallbacks
        .iter()
        .cloned()
        .map(ResolvedModelCandidate::host)
        .collect();
    compile_with_models(
        config,
        tools,
        metadata,
        primary,
        candidates,
        None,
        pattern_selectable,
    )
}

/// Compile a publication whose complete model candidates were resolved by the
/// configuration plane. This is the production publish path; direct examples use
/// [`compile_resolved`] and receive explicit host-executor candidates.
/// Both entrypoints use the same required catalog selection projection.
pub fn compile_published(
    config: &AgentConfig,
    tools: &[ToolDescriptor],
    metadata: AgentSnapshotMetadata,
    primary: ResolvedModelCandidate,
    candidates: Vec<ResolvedModelCandidate>,
    advisor: Option<ResolvedModelCandidate>,
    pattern_selectable: fn(&ToolDescriptor) -> bool,
) -> Result<ExecutableAgentSnapshot, CompileError> {
    compile_with_models(
        config,
        tools,
        metadata,
        Some(primary),
        candidates,
        advisor,
        pattern_selectable,
    )
}

fn compile_with_models(
    config: &AgentConfig,
    tools: &[ToolDescriptor],
    mut metadata: AgentSnapshotMetadata,
    primary: Option<ResolvedModelCandidate>,
    candidates: Vec<ResolvedModelCandidate>,
    advisor: Option<ResolvedModelCandidate>,
    pattern_selectable: fn(&ToolDescriptor) -> bool,
) -> Result<ExecutableAgentSnapshot, CompileError> {
    if config.max_steps == Some(0) {
        return Err(CompileError::InvalidBinding {
            agent: config.id.clone(),
            axis: "max_steps",
            reason: "max_steps must be positive or absent".into(),
        });
    }
    if let Some(configuration) = config.model_binding.acp_configuration()
        && let Err(reason) = configuration.validate_working_directory()
    {
        return Err(CompileError::InvalidResolvedModels {
            agent: config.id.clone(),
            reason: reason.into(),
        });
    }
    config
        .validate_tool_bindings()
        .map_err(|reason| CompileError::InvalidBinding {
            agent: config.id.clone(),
            axis: "tools",
            reason,
        })?;
    let mut descriptors = Vec::with_capacity(config.tool_ids.len());
    let mut seen: std::collections::BTreeSet<String> = std::collections::BTreeSet::new();
    // Exact tool ids: each must resolve (unknown references are rejected, fail-closed).
    for id in &config.tool_ids {
        let descriptor =
            tools
                .iter()
                .find(|t| &t.id == id)
                .ok_or_else(|| CompileError::UnknownTool {
                    agent: config.id.clone(),
                    tool: id.clone(),
                })?;
        descriptors.push(descriptor.clone());
        seen.insert(id.clone());
    }
    // Toolsets are resolved against the exact publication catalog. Unsupported
    // built-ins become disabled in the snapshot; enabled supported members join
    // the same descriptor set as exact `tool_ids` (one execution path).
    let resolved_toolsets = agent_bindings::resolve_toolsets(config, tools)?;
    for toolset in &resolved_toolsets {
        if toolset.source != ToolsetSource::Agent {
            continue;
        }
        for entry in &toolset.overrides {
            if !entry.policy.enabled || !seen.insert(entry.name.clone()) {
                continue;
            }
            if let Some(descriptor) = tools.iter().find(|tool| tool.id == entry.name) {
                descriptors.push(descriptor.clone());
            }
        }
    }
    // Client-executed tools are exact inline capabilities, never aliases for a
    // host executor. Reject identity overlap instead of choosing one execution
    // owner based on insertion order.
    for descriptor in &config.client_tools {
        if descriptor.kind != ToolKind::ClientExecuted {
            return Err(CompileError::InvalidBinding {
                agent: config.id.clone(),
                axis: "client_tools",
                reason: format!("tool {:?} is not client_executed", descriptor.id),
            });
        }
        if !seen.insert(descriptor.id.clone()) {
            return Err(CompileError::InvalidBinding {
                agent: config.id.clone(),
                axis: "client_tools",
                reason: format!("duplicate tool identity {:?}", descriptor.id),
            });
        }
        descriptors.push(descriptor.clone());
    }
    // Glob patterns select only the catalog owner's broad-selection surface,
    // in catalog order. Exact declarations above retain the complete visible
    // catalog, including capabilities that must be explicitly requested.
    // A pattern matching nothing stays a valid filter, not an unknown reference.
    for descriptor in tools {
        if seen.contains(&descriptor.id) {
            continue;
        }
        if config
            .tool_patterns
            .iter()
            .any(|pattern| tool_id_match(pattern, &descriptor.id))
            && pattern_selectable(descriptor)
        {
            descriptors.push(descriptor.clone());
            seen.insert(descriptor.id.clone());
        }
    }

    // A provider-server tool executes inside the model provider. Awaken never
    // receives a callable function boundary that it could durably pause before
    // dispatch, so `always_ask` would be a false safety promise. Reject that
    // combination during publication for every execution backend; selecting an
    // Awaken-hosted provider is the explicit way to retain per-call HITL.
    if let Some(agent_toolset) = resolved_toolsets
        .iter()
        .find(|policy| policy.source == ToolsetSource::Agent)
    {
        for descriptor in &descriptors {
            let policy = agent_toolset.policy_for(&descriptor.id);
            if descriptor.provider_server_tool.is_some()
                && policy.enabled
                && matches!(policy.permission, ToolPermissionRequirement::AlwaysAsk)
            {
                return Err(CompileError::InvalidBinding {
                    agent: config.id.clone(),
                    axis: "tools",
                    reason: format!(
                        "PROVIDER_SERVER_TOOL_APPROVAL_UNSUPPORTED: provider-native tool {:?} cannot satisfy per-call Awaken approval; select an Awaken-hosted provider or use always_allow",
                        descriptor.id
                    ),
                });
            }
        }
    }

    // Delegation capability follows the typed target declaration. Authors never
    // need to repeat `agent_run` in `tool_ids`, and a target-less Agent cannot
    // accidentally publish the delegation tool. The semantic role, not a concrete
    // builtin id, joins the config domain to the extension catalog.
    let has_delegation_targets = config
        .multiagent
        .as_ref()
        .is_some_and(MultiagentConfig::has_delegation_target);
    if has_delegation_targets {
        let mut delegation = tools
            .iter()
            .filter(|tool| tool.kind == ToolKind::AgentDelegation);
        let descriptor = delegation
            .next()
            .ok_or_else(|| CompileError::InvalidBinding {
                agent: config.id.clone(),
                axis: "multiagent",
                reason: "the tool catalog provides no Agent-delegation capability".into(),
            })?;
        if delegation.next().is_some() {
            return Err(CompileError::InvalidBinding {
                agent: config.id.clone(),
                axis: "multiagent",
                reason: "the tool catalog provides more than one Agent-delegation capability"
                    .into(),
            });
        }
        if seen.insert(descriptor.id.clone()) {
            // Project the compiled target Agent ids into `properties.agent_id.enum`
            // so Native-mode models (which do not expose `list_agents`) can select
            // valid targets directly from the tool schema.
            let projected = if let Some(multiagent) = config.multiagent.as_ref() {
                let mut parameters = descriptor.model_parameters();
                if let Some(agent_id_prop) = parameters
                    .get_mut("properties")
                    .and_then(|props| props.get_mut("agent_id"))
                    .and_then(serde_json::Value::as_object_mut)
                {
                    let allowed: Vec<serde_json::Value> = multiagent
                        .agents
                        .iter()
                        .filter(|target| target.advisor_model().is_none())
                        .map(|target| {
                            serde_json::Value::String(target.resolved_id(&config.id).into())
                        })
                        .collect();
                    if !allowed.is_empty() {
                        agent_id_prop.insert("enum".into(), serde_json::Value::Array(allowed));
                    }
                }
                ToolDescriptor::pinned(
                    "builtin:delegation",
                    descriptor.id.clone(),
                    descriptor.description.clone(),
                    parameters,
                )
                .with_kind(descriptor.kind)
                .with_recovery(descriptor.recovery_policy.clone())
                .with_result_trust(descriptor.result_trust)
            } else {
                descriptor.clone()
            };
            descriptors.push(projected);
        }
    } else {
        descriptors.retain(|tool| tool.kind != ToolKind::AgentDelegation);
    }

    let has_advisor = config
        .multiagent
        .as_ref()
        .is_some_and(MultiagentConfig::has_advisor_target);
    if has_advisor {
        if !seen.insert(awaken_runtime_contract::resolved::ADVISOR_TOOL_ID.into()) {
            return Err(CompileError::InvalidBinding {
                agent: config.id.clone(),
                axis: "multiagent",
                reason: "advisor reserved tool identity collides with an authored tool".into(),
            });
        }
        descriptors.push(
            ToolDescriptor::pinned(
                "managed:advisor",
                awaken_runtime_contract::resolved::ADVISOR_TOOL_ID,
                "Consult the configured advisor model for a concise, tool-free second opinion on high-stakes decisions, architectural trade-offs, or when stuck. The advisor automatically sees the conversation so far; avoid calling it for routine steps.",
                serde_json::json!({"type":"object","properties":{},"additionalProperties":false}),
            )
            .with_kind(ToolKind::Advisor)
            // The host materializes an advisor consultation as an ordinary
            // durable child request. ToolBatch recovery reconnects to that
            // request; it never samples a second inline advisor executor.
            .with_recovery(awaken_tool_contract::tool::ToolRecoveryPolicy::durable_request()),
        );
    }

    // Execution recovery is keyed by canonical identity and is resolved into the
    // descriptor carried by the executable snapshot. Capability is intentionally
    // not trusted here: only the executor can attest it, so runtime resolution/
    // recovery performs the fail-closed capability check.
    for (target, policy) in &config.recovery_policies {
        let Some(index) = descriptors.iter().position(|d| &d.id == target) else {
            return Err(CompileError::InvalidToolRecovery {
                agent: config.id.clone(),
                reason: format!("target {target:?} is not a selected static tool"),
            });
        };
        descriptors[index] = descriptors[index].clone().with_recovery(policy.clone());
    }

    let presentation = tool_presentation::compile(config, &descriptors)?;

    // The model must be concrete by now: `Auto` is resolved to a first-offering in
    // `ConfigService::publish` before compile (ADR-0052 D5). A bare compile of an
    // `Auto` config is fail-closed (`UnresolvedModel`), never a silent empty binding.
    let authored_model = config
        .model_binding
        .resolved()
        .ok_or_else(|| CompileError::UnresolvedModel {
            agent: config.id.clone(),
        })?
        .clone();
    let model = primary.ok_or_else(|| CompileError::UnresolvedModel {
        agent: config.id.clone(),
    })?;
    if model.binding() != &authored_model {
        return Err(CompileError::InvalidResolvedModels {
            agent: config.id.clone(),
            reason: "primary candidate does not match the resolved authoring binding".into(),
        });
    }
    let authored_candidates = &config.model_fallbacks;
    if candidates.len() != authored_candidates.len()
        || candidates
            .iter()
            .zip(authored_candidates)
            .any(|(resolved, authored)| resolved.binding() != authored)
    {
        return Err(CompileError::InvalidResolvedModels {
            agent: config.id.clone(),
            reason: "fallback candidates do not match the resolved authoring order".into(),
        });
    }
    if let Some(advisor) = &advisor
        && let Some(existing) = std::iter::once(&model)
            .chain(candidates.iter())
            .find(|candidate| candidate.binding() == advisor.binding())
        && existing != advisor
    {
        return Err(CompileError::InvalidResolvedModels {
            agent: config.id.clone(),
            reason: "advisor and model pool resolve the same binding to different provisioning"
                .into(),
        });
    }

    tool_presentation::validate_backends(
        &config.id,
        &presentation,
        std::iter::once(&model).chain(candidates.iter()),
    )?;

    processing_geography::validate_candidate_pool(
        config.inference.inference_geo,
        &config.id,
        &model,
        &candidates,
        advisor.as_ref(),
    )?;

    // Capability gate (ADR-0057 D2): the execution kind — derived from the now-concrete
    // `backend_ref` — must be able to honor the declared capabilities. A remote (a2a)
    // agent runs everything on the far side, so local skills/MCP would be a silent
    // runtime no-op; reject at publish so the mistake surfaces at authoring time.
    if matches!(config.kind(), AgentKind::A2a(_)) {
        if !config.skills.is_empty() {
            return Err(CompileError::UnsupportedCapability {
                agent: config.id.clone(),
                axis: "skills",
            });
        }
        if !config.mcp_servers.is_empty() {
            return Err(CompileError::UnsupportedCapability {
                agent: config.id.clone(),
                axis: "mcp_servers",
            });
        }
    }
    // Background tool execution retains an identity-bound prepared executor in
    // the Native process. An external ACP or outbound A2A backend cannot honor
    // that local executor contract.
    // Reject the incompatible publication here instead of allowing a reviewed
    // Agent to fail only when its first Session is constructed.
    if matches!(config.kind(), AgentKind::Acp(_) | AgentKind::A2a(_))
        && config.plugin_ids.iter().any(|id| id == "background_task")
    {
        return Err(CompileError::UnsupportedCapability {
            agent: config.id.clone(),
            axis: "background_task",
        });
    }
    // State-machine transitions are executed by the Native model/tool loop.
    // ACP owns that loop externally, so merely exporting tools cannot make the
    // transition engine authoritative. Reject instead of publishing a silent
    // no-op configuration.
    if matches!(config.kind(), AgentKind::Acp(_) | AgentKind::A2a(_))
        && config.plugin_ids.iter().any(|id| id == "state_machine")
    {
        return Err(CompileError::UnsupportedCapability {
            agent: config.id.clone(),
            axis: "state_machine",
        });
    }

    // The normalized binding consumes the resolved advisor candidate, while
    // the content address must independently prove that exact route. Retain one
    // immutable copy for fingerprinting; runtime never re-resolves it.
    let advisor_for_fingerprint = advisor.clone();
    let bindings = agent_bindings::normalize(config, resolved_toolsets, advisor)?;

    if !metadata.is_legacy_default() {
        let mut inputs = std::mem::take(&mut metadata.resolution.inputs);
        inputs.extend(
            descriptors
                .iter()
                .map(|tool| awaken_runtime_contract::ResolvedInputRef {
                    kind: "tool".into(),
                    id: tool.id.clone(),
                    version: awaken_runtime_contract::ResolvedInputVersion::ContentHash(
                        tool.content_hash(),
                    ),
                }),
        );
        metadata.resolution = awaken_runtime_contract::ResolutionManifest::new(inputs)
            .map_err(|error| CompileError::InvalidResolution(error.to_string()))?;
    }

    // Compile authoring integrations into the typed runtime contract. Empty
    // bindings are explicit capability absence. Only executable plugin sections
    // enter the snapshot/content address; inactive authoring residue remains in
    // AgentConfig for lossless editing but cannot perturb runtime identity.
    let mut executable_config = config.clone();
    executable_config.plugin_config = executable_projection::plugin_config(config);
    let fingerprint = fingerprint_of(
        &executable_config,
        &descriptors,
        &metadata,
        &model,
        &candidates,
        advisor_for_fingerprint.as_ref(),
    )?;
    Ok(ExecutableAgentSnapshot::builder(&config.id)
        .instructions(config.instructions.clone())
        .resolved_model(model)
        .resolved_model_candidates(candidates)
        .max_steps(config.max_steps)
        .delegation_limits(config.delegation_limits)
        .tools(descriptors)
        .plugins(config.plugin_ids.clone())
        .plugin_config(executable_config.plugin_config)
        .agent_bindings(bindings)
        .inference_options(config.inference.clone())
        .context_policy(config.context_policy.clone())
        .tool_presentation(presentation)
        .fingerprint(fingerprint)
        .metadata(metadata)
        .build())
}

#[cfg(test)]
#[path = "compile/tests.rs"]
mod tests;
