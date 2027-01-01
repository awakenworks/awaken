// @formal surface requirement=control.agent_profiles.immutable_profile
// @formal reason: The extracted Managed Agent projection validates and maps the existing immutable Agent
// @formal reason: profile between the wire and ConfigPlane boundaries; it carries references only,
// @formal reason: resolves no secret material, and adds no authoring authority.
//! Managed Agent wire/domain projections and boundary validation.

#[cfg_attr(not(test), expect(clippy::wildcard_imports))]
use super::*;

pub(super) fn register_roster_name(
    seen: &mut BTreeMap<String, String>,
    agent_id: &str,
    name: &str,
) -> Result<(), ManagedAgentError> {
    let name = name.trim();
    if name.is_empty() {
        return Err(ManagedAgentError::Invalid(format!(
            "multiagent Agent `{agent_id}` has an empty callable name"
        )));
    }
    let normalized = name.to_lowercase();
    if matches!(normalized.as_str(), "self" | "anthropic.advisor") {
        return Err(ManagedAgentError::Invalid(format!(
            "multiagent Agent `{agent_id}` uses reserved callable name `{name}`"
        )));
    }
    if let Some(existing) = seen.insert(normalized, agent_id.to_string()) {
        return Err(ManagedAgentError::Invalid(format!(
            "multiagent Agents `{existing}` and `{agent_id}` have the same callable name `{name}`"
        )));
    }
    Ok(())
}

pub(super) fn client_tools(tools: &[AgentTool]) -> Vec<ToolDescriptor> {
    tools
        .iter()
        .filter_map(|tool| match tool {
            AgentTool::Custom {
                name,
                description,
                input_schema,
                ..
            } => Some(ToolDescriptor::client_executed(
                name,
                description,
                serde_json::to_value(input_schema).expect("typed custom-tool schema serializes"),
            )),
            AgentTool::AgentToolset20260401 { .. } | AgentTool::McpToolset { .. } => None,
        })
        .collect()
}

pub(super) fn typed_mcp_servers(values: Vec<AgentMcpServer>) -> Vec<AgentMcpServerBinding> {
    values
        .into_iter()
        .map(|server| AgentMcpServerBinding {
            name: server.name,
            transport: awaken_runtime_contract::agent_bindings::AgentMcpTransportBinding::http(
                server.url,
            ),
            prompts_as_skills: false,
            credential: None,
        })
        .collect()
}

pub(super) fn typed_skills(values: Vec<AgentSkill>) -> Vec<AgentSkillBinding> {
    values.into_iter().map(AgentSkill::into_binding).collect()
}

pub(super) fn typed_multiagent(
    value: WireMultiagent,
) -> Result<Option<MultiagentConfig>, ManagedAgentError> {
    match value {
        WireMultiagent::Coordinator { agents } => Ok(Some(MultiagentConfig {
            agents: agents
                .into_iter()
                .map(|entry| match entry {
                    MultiagentRosterEntry::Id(id) => MultiagentTarget::Agent { id, version: None },
                    MultiagentRosterEntry::Reference(reference) => MultiagentTarget::Agent {
                        id: reference.id,
                        version: reference.version,
                    },
                    MultiagentRosterEntry::SelfReference(_) => MultiagentTarget::SelfReference,
                    MultiagentRosterEntry::Advisor(advisor) => MultiagentTarget::Advisor {
                        model: advisor.model,
                    },
                })
                .collect(),
        })),
        WireMultiagent::Multiagent20261001 {
            advisor,
            subagents,
            workflows,
        } => {
            use awaken_protocol_managed::types::agent::{
                MultiagentAdvisorConfig, MultiagentInlineAgents, MultiagentPredefinedAgent,
                MultiagentSubagentsConfig, MultiagentWorkflowsConfig,
            };
            let mut targets = Vec::new();
            match workflows {
                Some(MultiagentWorkflowsConfig::Disabled {}) => {}
                None | Some(MultiagentWorkflowsConfig::Enabled { .. }) => {
                    return Err(ManagedAgentError::Invalid(
                        "multiagent_20261001 workflows are not supported on this service; set workflows to {\"type\":\"disabled\"}".into(),
                    ));
                }
            }
            match subagents {
                Some(MultiagentSubagentsConfig::Disabled {}) => {}
                None => {
                    return Err(ManagedAgentError::Invalid(
                        "multiagent_20261001 inline_agents are not supported on this service; set subagents.inline_agents to {\"type\":\"disabled\"} with predefined_agents".into(),
                    ));
                }
                Some(MultiagentSubagentsConfig::Enabled {
                    inline_agents,
                    predefined_agents,
                }) => {
                    if !matches!(inline_agents, Some(MultiagentInlineAgents::Disabled {})) {
                        return Err(ManagedAgentError::Invalid(
                            "multiagent_20261001 inline_agents are not supported on this service; set subagents.inline_agents to {\"type\":\"disabled\"}".into(),
                        ));
                    }
                    let predefined = predefined_agents.unwrap_or_default();
                    if predefined.is_empty() {
                        return Err(ManagedAgentError::Invalid(
                            "subagents.predefined_agents must name at least one agent when inline_agents is disabled".into(),
                        ));
                    }
                    for entry in predefined {
                        targets.push(match entry {
                            MultiagentPredefinedAgent::Id(id) => {
                                MultiagentTarget::Agent { id, version: None }
                            }
                            MultiagentPredefinedAgent::Reference(reference) => {
                                MultiagentTarget::Agent {
                                    id: reference.id,
                                    version: reference.version,
                                }
                            }
                            MultiagentPredefinedAgent::SelfReference(_) => {
                                MultiagentTarget::SelfReference
                            }
                        });
                    }
                }
            }
            if let Some(MultiagentAdvisorConfig::Enabled { model }) = advisor {
                targets.push(MultiagentTarget::Advisor { model });
            }
            if targets.is_empty() {
                Ok(None)
            } else {
                Ok(Some(MultiagentConfig { agents: targets }))
            }
        }
    }
}

pub(super) fn config_from_create(
    id: String,
    params: AgentCreateParams,
) -> Result<AgentConfig, ManagedAgentError> {
    let compiled = compile_agent_tools(&params.tools)
        .map_err(|error| ManagedAgentError::Invalid(error.to_string()))?;
    let model = params.model.into_config().into_resolved();
    let inference = model.inference_options();
    let model_binding = parse_managed_model_id(&model.id)
        .map_err(|error| ManagedAgentError::Invalid(error.to_string()))?;
    let multiagent = params
        .multiagent
        .map(typed_multiagent)
        .transpose()?
        .flatten();
    let config = AgentConfig {
        id,
        instructions: params.system.unwrap_or_default(),
        max_steps: awaken_runtime_contract::DEFAULT_MAX_STEPS,
        delegation_limits: Default::default(),
        model_binding,
        inference,
        tool_ids: Vec::new(),
        toolsets: compiled.toolsets,
        client_tools: client_tools(&params.tools),
        plugin_ids: Vec::new(),
        plugin_config: BTreeMap::new(),
        context_policy: Default::default(),
        tool_patterns: Vec::new(),
        model_fallbacks: Vec::new(),
        name: Some(params.name),
        description: params.description,
        metadata: params.metadata,
        mcp_servers: typed_mcp_servers(params.mcp_servers),
        skills: typed_skills(params.skills),
        multiagent,
        disabled_at: None,
        archived_at: None,
        tool_overrides: Vec::new(),
        tool_exposure: Default::default(),
        tool_discovery: Default::default(),
        recovery_policies: BTreeMap::new(),
        compaction: None,
    };
    validate_managed_agent_config(&config)?;
    Ok(config)
}

pub(super) fn validate_managed_agent_config(config: &AgentConfig) -> Result<(), ManagedAgentError> {
    let name_chars = config.name.as_deref().unwrap_or_default().chars().count();
    if !(1..=256).contains(&name_chars) {
        return Err(ManagedAgentError::Invalid(
            "name must be 1-256 characters".into(),
        ));
    }
    if config
        .description
        .as_ref()
        .is_some_and(|description| description.chars().count() > 2_048)
    {
        return Err(ManagedAgentError::Invalid(
            "description supports at most 2048 characters".into(),
        ));
    }
    if config.instructions.chars().count() > 100_000 {
        return Err(ManagedAgentError::Invalid(
            "system supports at most 100000 characters".into(),
        ));
    }
    if config.metadata.len() > 16
        || config
            .metadata
            .iter()
            .any(|(key, value)| key.chars().count() > 64 || value.chars().count() > 512)
    {
        return Err(ManagedAgentError::Invalid(
            "metadata supports at most 16 pairs with 64-character keys and 512-character values"
                .into(),
        ));
    }
    if config.skills.len() > 20 {
        return Err(ManagedAgentError::Invalid(
            "skills supports at most 20 entries".into(),
        ));
    }
    if config.max_steps == Some(0) {
        return Err(ManagedAgentError::Invalid(
            "max_steps must be greater than or equal to 1".into(),
        ));
    }
    config
        .validate_managed_tool_bindings()
        .map_err(ManagedAgentError::Invalid)?;
    // `validate_agent_tools` already closed incoming Managed wire membership.
    // Runtime-only Agent overrides may still be present because the update owner
    // preserved them from the versioned current config; they are not wire-authored.
    awaken_agent_contract::validate_agent_skills(&config.skills)
        .map_err(ManagedAgentError::Invalid)?;
    if let Some(multiagent) = &config.multiagent {
        multiagent
            .validate(&config.id)
            .map_err(ManagedAgentError::Invalid)?;
    }
    Ok(())
}

pub(super) fn acp_configuration_to_preserve(
    config: &AgentConfig,
    incoming_model_id: &str,
) -> Option<awaken_agent_contract::AcpSessionConfiguration> {
    let same_model = render_managed_model_id(&config.model_binding)
        .is_ok_and(|current| current == incoming_model_id);
    (same_model && matches!(config.kind(), AgentKind::Acp(_)))
        .then(|| config.model_binding.acp_configuration().cloned())
        .flatten()
}

/// The one Managed model-id string for a stored selection.
///
/// The Managed wire carries the model as a single opaque string, so a selection
/// that string cannot spell — `Auto` before publication pins it, or a catalog
/// `Target` naming a protocol endpoint — has no Managed representation at all.
/// This used to be `unwrap_or_default()`, which answered the empty string: not
/// merely lossy but actively wrong, because a client that read it and wrote it
/// back would replace the Agent's real model with nothing. Report the exhausted
/// vocabulary instead and leave such an Agent to the config plane that owns its
/// richer wire.
fn managed_model_id(selection: &ModelSelection) -> Result<String, ManagedAgentError> {
    render_managed_model_id(selection).map_err(|error| {
        ManagedAgentError::Invalid(format!(
            "Agent model selection has no Managed model-id representation ({error}); \
             use GET/PUT /v1/awaken/agents/{{id}}/spec or the config plane for lossless access"
        ))
    })
}

pub(super) fn wire_tools(
    toolsets: &[ToolsetPolicy],
    client_tools: &[ToolDescriptor],
) -> Result<Vec<AgentTool>, ManagedAgentError> {
    // Cause graph: server tool id -> runtime-only capability (no Managed wire
    // representation); toolset -> typed server capability; client descriptor ->
    // complete custom definition. Projecting a server id as `custom` would change
    // execution ownership and create a second, incomplete representation.
    //
    // Decision table:
    // | domain source          | Managed `tools` projection |
    // | server `tool_ids`      | omitted                    |
    // | typed toolset          | typed toolset              |
    // | client tool descriptor | complete `custom`          |
    let mut tools = resolved_toolsets(toolsets)
        .map_err(|error| ManagedAgentError::Invalid(error.to_string()))?;
    // A stored client tool whose schema is not an object schema is a shape this
    // wire cannot carry. The admission check that makes that impossible lives in
    // another crate, so the guarantee cannot be asserted from here: report the
    // mismatch rather than hiding it behind an `expect` that turns a config
    // defect into a panic in the read path.
    for tool in client_tools {
        tools.push(AgentTool::Custom {
            name: tool.id.clone(),
            description: tool.description.clone(),
            input_schema: CustomToolInputSchema::from_value(tool.model_parameters()).map_err(
                |error| {
                    ManagedAgentError::Invalid(format!(
                        "client tool `{}` has no Managed input_schema representation: {error}",
                        tool.id
                    ))
                },
            )?,
            permission_policy: None,
        });
    }
    Ok(tools)
}

pub(super) fn project(
    revision: AgentConfigRevision,
    clock: &dyn awaken_time::WallClock,
) -> Result<Agent, ManagedAgentError> {
    let revision_number = revision.revision;
    let fallback_timestamp = lifecycle_timestamp_at(clock);
    let created_at = revision
        .created_at_unix_ms
        .map(awaken_time::utc::epoch_millis_to_rfc3339)
        .unwrap_or_else(|| fallback_timestamp.clone());
    let updated_at = revision
        .updated_at_unix_ms
        .map(awaken_time::utc::epoch_millis_to_rfc3339)
        .unwrap_or(fallback_timestamp);
    let config = revision.config;
    let id = config.id.clone();
    let model = managed_model_id(&config.model_binding)?;
    let tools = wire_tools(&config.toolsets, &config.client_tools)?;
    Ok(Agent {
        id: id.clone(),
        object_type: "agent",
        archived_at: config.archived_at,
        created_at,
        updated_at,
        name: config.name.unwrap_or_else(|| id.clone()),
        description: config.description,
        model: awaken_protocol_managed::types::ModelConfig::from_inference(model, config.inference),
        system: (!config.instructions.is_empty()).then_some(config.instructions),
        metadata: config.metadata,
        mcp_servers: config
            .mcp_servers
            .into_iter()
            .filter_map(|server| match server.transport {
                awaken_runtime_contract::agent_bindings::AgentMcpTransportBinding::Http(
                    transport,
                ) => Some(awaken_protocol_managed::types::agent::AgentMcpServer {
                    name: server.name,
                    url: transport.url,
                }),
                awaken_runtime_contract::agent_bindings::AgentMcpTransportBinding::SandboxStdio(
                    _,
                ) => None,
            })
            .collect(),
        skills: config
            .skills
            .into_iter()
            .map(AgentSkill::from_binding)
            .collect(),
        tools,
        multiagent: config.multiagent.map(|value| {
            let mut agents = value
                .agents
                .into_iter()
                .map(|target| match target {
                    MultiagentTarget::Agent { id, version } => {
                        MultiagentRosterEntry::Reference(
                            awaken_protocol_managed::types::agent::AgentRosterReference {
                                id,
                                kind: awaken_protocol_managed::types::agent::AgentRosterReferenceKind::Agent,
                                version: Some(version.unwrap_or(1)),
                            },
                        )
                    }
                    MultiagentTarget::SelfReference => MultiagentRosterEntry::Reference(
                        awaken_protocol_managed::types::agent::AgentRosterReference {
                            id: id.clone(),
                            kind: awaken_protocol_managed::types::agent::AgentRosterReferenceKind::Agent,
                            version: Some(revision_number),
                        },
                    ),
                    MultiagentTarget::Advisor { model } => MultiagentRosterEntry::Advisor(
                        AdvisorRosterEntry {
                            model,
                            kind: AdvisorRosterEntryKind::Advisor,
                        },
                    ),
                })
                .collect::<Vec<_>>();
            // The authoring order remains ConfigPlane truth. Managed wire has one
            // additional representation rule: the optional advisor is always the
            // final roster entry while ordinary/self references keep their stable
            // relative order.
            agents.sort_by_key(|entry| matches!(entry, MultiagentRosterEntry::Advisor(_)));
            WireMultiagent::Coordinator { agents }
        }),
        version: revision.revision,
    })
}
