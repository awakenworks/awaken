// @formal surface exclude=authorization
// @formal reason: Pure static ACP CLI catalog rows; runtime authorization and tool permission enforcement live in awaken-run-executor-acp and awaken-protocol-acp.
// @formal owner crates/platform/execution/awaken-run-executor-acp/src/permission.rs
//! Data-only rows for the external ACP adapter catalog.

#[cfg_attr(not(test), expect(clippy::wildcard_imports))]
use super::*;
use crate::{InstructionsChannel, InstructionsDelivery};

// Claude Code does NOT speak ACP natively (there is no `claude --acp`). It is
// fronted by the official adapter package `@agentclientprotocol/claude-agent-acp`,
// installed once into Awaken's data directory. Runtime launches the resolved
// absolute bin and never asks npx to install on demand.
const CLAUDE: AcpCli = AcpCli {
    id: "claude",
    display_name: "Claude Code",
    description: "Claude Code via the pinned ACP adapter. Reads CLAUDE.md.",
    acquisition: AcpAcquisition::PinnedNpmWrapper {
        installer: "npm",
        package: "@agentclientprotocol/claude-agent-acp@0.69.0",
        bin: "claude-agent-acp",
    },
    discovery: AcpDiscoverySpec {
        npm_package: Some("@anthropic-ai/claude-code"),
        version: AcpProbeCommand {
            executable: "claude",
            args: &["--version"],
        },
        minimum_version: AcpVersion::new(2, 1, 221),
        login: AcpLoginProbe {
            command: AcpProbeCommand {
                executable: "claude",
                args: &["auth", "status", "--json"],
            },
            rules: &[
                AcpLoginRule {
                    predicate: AcpProbePredicate::StdoutJsonBoolean {
                        field: "loggedIn",
                        value: true,
                    },
                    state: CredentialObservationState::Available,
                    reason_code: "acp_login_available",
                },
                AcpLoginRule {
                    predicate: AcpProbePredicate::StdoutJsonBoolean {
                        field: "loggedIn",
                        value: false,
                    },
                    state: CredentialObservationState::LoginRequired,
                    reason_code: "acp_login_required",
                },
            ],
            remediation: "Run `claude auth login` and complete the Claude Code login flow.",
        },
        install_remediation: "Install Claude Code and Node.js/npm, then rerun discovery.",
    },
    // Preserve the SDK's qualified stdin-only MCP credential transport.
    host_executable_env: None,
    runtime_version_args: Some(&["--cli", "--version"]),
    incompatible_versions: &[],
    image_requirements: &[
        AcpImageRequirement {
            manager: "npm",
            requirement: "@agentclientprotocol/claude-agent-acp@0.69.0",
        },
        AcpImageRequirement {
            manager: "npm",
            requirement: "@anthropic-ai/claude-code@2.1.221",
        },
    ],
    container_argv: &["claude-agent-acp"],
    container_probe_argv: None,
    capability_probe_auth_method_id: None,
    model_delivery: Some(ModelDelivery {
        base_url: "ANTHROPIC_BASE_URL",
        model: "ANTHROPIC_MODEL",
        credential_env: &["ANTHROPIC_API_KEY", "CLAUDE_CODE_OAUTH_TOKEN"],
        aliases: &[
            "ANTHROPIC_SONNET_MODEL",
            "ANTHROPIC_OPUS_MODEL",
            "ANTHROPIC_HAIKU_MODEL",
        ],
    }),
    model_api_dialects: &["anthropic_messages"],
    backend_model_interface: BackendModelInterface::ConfigOverride {
        flag: "-c",
        key: "model",
    },
    managed_model_interface: ManagedModelInterface::Environment,
    managed_credential_delivery: ManagedCredentialDelivery::ProcessSecret,
    managed_provider_config: None,
    auth_method_id: None,
    mcp_client_credential_injection: true,
    supports_tool_aliases: true,
    // claude-agent-acp 0.69 reads `_meta.systemPrompt` on new/load/resume:
    // a string replaces the `claude_code` preset, `{append}` extends it.
    instructions: InstructionsDelivery {
        replace: Some(InstructionsChannel::SessionMetaSystemPrompt),
        append: Some(InstructionsChannel::SessionMetaSystemPrompt),
    },
    config_home_env: Some("CLAUDE_CONFIG_DIR"),
    config_home_aliases: &[],
    memory_entrypoint: "CLAUDE.md",
    session_export_excludes: &[".credentials.json", "settings.json"],
    // Claude Code stores conversations under `projects/<cwd-slug>/`, keyed by cwd.
    session_persistence: SessionPersistence::LocalDir {
        session_subpath: "projects",
        keyed_by: SessionKey::Cwd,
    },
    context_window_env: Some("CLAUDE_CODE_AUTO_COMPACT_WINDOW"),
    mcp_wire_tool_name_style: McpWireToolNameStyle::Dotted,
    unattended_permission_policy: StaticUnattendedPermissionPolicy::SessionMode(
        "bypassPermissions",
    ),
    tool_restriction: AcpToolRestrictionCapability::ApprovalDenyOnly,
    reasoning_effort_channel: ReasoningEffortChannel::None,
    auth_setup_guides: auth_guides::CLAUDE_GUIDES,
    env: &[],
};

// Codex is likewise fronted by the official adapter package
// (`@agentclientprotocol/codex-acp`),
// not a native `codex acp` subcommand. Credential and model materialization are
// provider-driver responsibilities; the generic environment/file projection is
// deliberately unavailable for this row.
const CODEX: AcpCli = AcpCli {
    id: "codex",
    display_name: "Codex",
    description: "OpenAI Codex via the pinned ACP adapter. Reads AGENTS.md.",
    acquisition: AcpAcquisition::PinnedNpmWrapper {
        installer: "npm",
        package: "@agentclientprotocol/codex-acp@1.10.0",
        bin: "codex-acp",
    },
    discovery: AcpDiscoverySpec {
        npm_package: Some("@openai/codex"),
        version: AcpProbeCommand {
            executable: "codex",
            args: &["--version"],
        },
        minimum_version: AcpVersion::new(0, 146, 0),
        login: AcpLoginProbe {
            command: AcpProbeCommand {
                executable: "codex",
                args: &["login", "status"],
            },
            rules: &[
                AcpLoginRule {
                    predicate: AcpProbePredicate::CombinedOutputContains("not logged in"),
                    state: CredentialObservationState::LoginRequired,
                    reason_code: "acp_login_required",
                },
                AcpLoginRule {
                    predicate: AcpProbePredicate::ExitSuccess,
                    state: CredentialObservationState::Available,
                    reason_code: "acp_login_available",
                },
            ],
            remediation: "Run `codex login` and complete the Codex login flow.",
        },
        install_remediation: "Install Codex and Node.js/npm, then rerun discovery.",
    },
    host_executable_env: Some("CODEX_PATH"),
    runtime_version_args: None,
    incompatible_versions: &[],
    image_requirements: &[
        AcpImageRequirement {
            manager: "npm",
            requirement: "@agentclientprotocol/codex-acp@1.10.0",
        },
        AcpImageRequirement {
            manager: "npm",
            requirement: "@openai/codex@0.153.3",
        },
    ],
    container_argv: &["codex-acp"],
    container_probe_argv: Some(&[
        "/usr/bin/env",
        "OPENAI_API_KEY=awaken-capability-probe",
        "codex-acp",
    ]),
    capability_probe_auth_method_id: Some("api-key"),
    model_delivery: Some(ModelDelivery {
        base_url: "OPENAI_BASE_URL",
        model: "OPENAI_MODEL",
        credential_env: &["OPENAI_API_KEY"],
        aliases: &[],
    }),
    model_api_dialects: &["open_ai_responses"],
    backend_model_interface: BackendModelInterface::SessionConfigOption { config_id: "model" },
    managed_model_interface: ManagedModelInterface::Environment,
    managed_credential_delivery: ManagedCredentialDelivery::Artifact(CredentialArtifactSpec {
        codec: CredentialArtifactCodec::CodexAuthJson,
        relative_path: ".codex/auth.json",
    }),
    managed_provider_config: Some(ManagedProviderConfigDelivery {
        config_env: "CODEX_CONFIG",
        provider_env: "MODEL_PROVIDER",
        provider_id: "awaken-managed",
        wire_api: "responses",
        requires_openai_auth: true,
        codec: ManagedProviderConfigCodec::Codex,
    }),
    auth_method_id: None,
    // Pinned Codex ACP HTTP headers are process-private per-thread config;
    // verify-acp-runtimes --authenticated-mcp codex witnesses auth and no persistence.
    mcp_client_credential_injection: true,
    supports_tool_aliases: false,
    // codex-acp 1.10 forwards `CODEX_CONFIG` as thread config on every
    // start/resume: `instructions` replaces the model's base instructions and
    // `developer_instructions` adds a developer message after them.
    instructions: InstructionsDelivery {
        replace: Some(InstructionsChannel::JsonConfigKey {
            env: "CODEX_CONFIG",
            key: "instructions",
        }),
        append: Some(InstructionsChannel::JsonConfigKey {
            env: "CODEX_CONFIG",
            key: "developer_instructions",
        }),
    },
    config_home_env: None,
    config_home_aliases: &[],
    memory_entrypoint: "AGENTS.md",
    session_export_excludes: &[],
    // Codex writes rollout files under `sessions/`, keyed by an internal id.
    session_persistence: SessionPersistence::None,
    context_window_env: None,
    mcp_wire_tool_name_style: McpWireToolNameStyle::Dotted,
    unattended_permission_policy: StaticUnattendedPermissionPolicy::SessionMode(
        "agent-full-access",
    ),
    tool_restriction: AcpToolRestrictionCapability::ApprovalDenyOnly,
    reasoning_effort_channel: ReasoningEffortChannel::SessionConfigOption("reasoning_effort"),
    auth_setup_guides: auth_guides::CODEX_GUIDES,
    env: &[],
};

// Gemini CLI speaks ACP natively via `--acp` (no npm wrapper), so it
// is a Direct launch with no dynamic-install step.
const GEMINI: AcpCli = AcpCli {
    id: "gemini",
    display_name: "Gemini CLI",
    description: "Gemini CLI via its native ACP mode. Reads GEMINI.md.",
    acquisition: AcpAcquisition::Direct {
        executable: "gemini",
        args: &["--acp"],
    },
    discovery: AcpDiscoverySpec {
        npm_package: Some("@google/gemini-cli"),
        version: AcpProbeCommand {
            executable: "gemini",
            args: &["--version"],
        },
        minimum_version: AcpVersion::new(0, 53, 1),
        login: AcpLoginProbe {
            // Listing local sessions is non-interactive and makes Gemini validate
            // its own selected auth method without issuing a model request.
            command: AcpProbeCommand {
                executable: "gemini",
                args: &["--list-sessions"],
            },
            rules: &[
                AcpLoginRule {
                    // Gemini documents 41 as FatalAuthenticationError.
                    predicate: AcpProbePredicate::ExitCode(41),
                    state: CredentialObservationState::LoginRequired,
                    reason_code: "acp_login_required",
                },
                AcpLoginRule {
                    predicate: AcpProbePredicate::ExitSuccess,
                    state: CredentialObservationState::Available,
                    reason_code: "acp_login_available",
                },
            ],
            remediation: "Run `gemini` and complete the Gemini CLI login flow.",
        },
        install_remediation: "Install Gemini CLI, then rerun discovery.",
    },
    host_executable_env: None,
    runtime_version_args: None,
    incompatible_versions: &[],
    image_requirements: &[AcpImageRequirement {
        manager: "npm",
        requirement: "@google/gemini-cli@0.53.1",
    }],
    container_argv: &["gemini", "--acp"],
    container_probe_argv: Some(&[
        "/usr/bin/env",
        "GEMINI_API_KEY=awaken-capability-probe",
        "gemini",
        "--acp",
    ]),
    // The probe key is already selected before process launch. Gemini 0.53 can
    // deadlock when `authenticate` is sent only after `initialize` completes;
    // opening the prompt-free Session directly uses the exact same key without
    // adding a second protocol-side selection step.
    capability_probe_auth_method_id: None,
    model_delivery: Some(ModelDelivery {
        base_url: "GOOGLE_GEMINI_BASE_URL",
        model: "GEMINI_MODEL",
        credential_env: &["GEMINI_API_KEY"],
        aliases: &[],
    }),
    model_api_dialects: &["gemini"],
    backend_model_interface: BackendModelInterface::Flag { flag: "--model" },
    managed_model_interface: ManagedModelInterface::Environment,
    managed_credential_delivery: ManagedCredentialDelivery::ProcessSecret,
    managed_provider_config: None,
    auth_method_id: None,
    mcp_client_credential_injection: false,
    supports_tool_aliases: false,
    // Gemini 0.53 ignores ACP `_meta`; its only append route is the global
    // memory file below its home, rendered inside the system instruction.
    // `GEMINI_SYSTEM_MD` would replace the tool guidance and is not used.
    instructions: InstructionsDelivery {
        replace: None,
        append: Some(InstructionsChannel::HomeFile {
            relative_path: ".gemini/GEMINI.md",
        }),
    },
    config_home_env: Some("GEMINI_CLI_HOME"),
    config_home_aliases: &[],
    memory_entrypoint: "GEMINI.md",
    session_export_excludes: &[],
    // Gemini keeps chat state under `tmp/<hash>/`, keyed by an internal id
    // (provisional — confirm the exact subtree by capability probe).
    session_persistence: SessionPersistence::LocalDir {
        session_subpath: "tmp",
        keyed_by: SessionKey::InternalId,
    },
    context_window_env: None,
    mcp_wire_tool_name_style: McpWireToolNameStyle::Underscore,
    unattended_permission_policy: StaticUnattendedPermissionPolicy::None,
    tool_restriction: AcpToolRestrictionCapability::ApprovalDenyOnly,
    reasoning_effort_channel: ReasoningEffortChannel::None,
    auth_setup_guides: auth_guides::GEMINI_GUIDES,
    env: &[],
};

// opencode (sst/opencode) is a native, provider-agnostic coding agent that exposes an
// ACP server. Modeled as a Direct launch (no npm wrapper) reading an OpenAI-compatible
// endpoint — the most common opencode provider shape. The exact ACP invocation flag and
// the session subtree are PROVISIONAL (confirm by capability probe, same discipline as
// the Gemini row) — the projection/session/egress contract below is exercised regardless.
const OPENCODE: AcpCli = AcpCli {
    id: "opencode",
    display_name: "OpenCode",
    description: "OpenCode via its native ACP mode. Reads AGENTS.md.",
    acquisition: AcpAcquisition::Direct {
        executable: "opencode",
        args: &["acp"],
    },
    discovery: AcpDiscoverySpec {
        npm_package: Some("opencode-ai"),
        version: AcpProbeCommand {
            executable: "opencode",
            args: &["--version"],
        },
        minimum_version: AcpVersion::new(1, 18, 12),
        login: AcpLoginProbe {
            command: AcpProbeCommand {
                executable: "opencode",
                args: &["auth", "list"],
            },
            rules: &[
                AcpLoginRule {
                    predicate: AcpProbePredicate::CombinedOutputContains("0 credentials"),
                    state: CredentialObservationState::LoginRequired,
                    reason_code: "acp_login_required",
                },
                AcpLoginRule {
                    predicate: AcpProbePredicate::ExitSuccess,
                    state: CredentialObservationState::Available,
                    reason_code: "acp_login_available",
                },
            ],
            remediation: "Run `opencode auth login` and complete the OpenCode login flow.",
        },
        install_remediation: "Install OpenCode, then rerun discovery.",
    },
    host_executable_env: None,
    runtime_version_args: None,
    incompatible_versions: &[],
    image_requirements: &[AcpImageRequirement {
        manager: "npm",
        requirement: "opencode-ai@1.18.12",
    }],
    container_argv: &["opencode", "acp"],
    container_probe_argv: Some(&[
        "/usr/bin/env",
        "OPENCODE_DISABLE_AUTOUPDATE=true",
        "OPENCODE_DISABLE_DEFAULT_PLUGINS=true",
        "OPENCODE_DISABLE_LSP_DOWNLOAD=true",
        "OPENCODE_DISABLE_MODELS_FETCH=true",
        "opencode",
        "acp",
    ]),
    capability_probe_auth_method_id: None,
    model_delivery: Some(ModelDelivery {
        base_url: "OPENAI_BASE_URL",
        model: "OPENAI_MODEL",
        credential_env: &["OPENAI_API_KEY"],
        aliases: &[],
    }),
    model_api_dialects: &["open_ai_chat"],
    backend_model_interface: BackendModelInterface::Unsupported,
    managed_model_interface: ManagedModelInterface::Environment,
    managed_credential_delivery: ManagedCredentialDelivery::ProcessSecret,
    managed_provider_config: Some(ManagedProviderConfigDelivery {
        config_env: "OPENCODE_CONFIG_CONTENT",
        provider_env: "",
        provider_id: "awaken-managed",
        wire_api: "chat",
        requires_openai_auth: true,
        codec: ManagedProviderConfigCodec::OpenCode {
            provider_package: "@ai-sdk/openai-compatible",
            credential_env: "OPENAI_API_KEY",
        },
    }),
    auth_method_id: None,
    mcp_client_credential_injection: false,
    supports_tool_aliases: false,
    // OpenCode 1.18 ignores ACP `_meta`; config `instructions` lists files by
    // absolute path and appends each to the provider system prompt.
    instructions: InstructionsDelivery {
        replace: None,
        append: Some(InstructionsChannel::JsonConfigFileList {
            env: "OPENCODE_CONFIG_CONTENT",
            key: "instructions",
        }),
    },
    config_home_env: Some("OPENCODE_CONFIG_DIR"),
    config_home_aliases: &[
        "XDG_CONFIG_HOME",
        "XDG_DATA_HOME",
        "XDG_CACHE_HOME",
        "XDG_STATE_HOME",
    ],
    memory_entrypoint: "AGENTS.md",
    session_export_excludes: &["auth.json"],
    // OpenCode 1.18 stores opencode.db under $XDG_DATA_HOME/opencode.
    // The subtree also carries storage migration data; credentials are excluded
    // by the one Session blob implementation.
    session_persistence: SessionPersistence::LocalDir {
        session_subpath: "opencode",
        keyed_by: SessionKey::InternalId,
    },
    context_window_env: None,
    mcp_wire_tool_name_style: McpWireToolNameStyle::Dotted,
    unattended_permission_policy: StaticUnattendedPermissionPolicy::None,
    tool_restriction: AcpToolRestrictionCapability::ApprovalDenyOnly,
    reasoning_effort_channel: ReasoningEffortChannel::None,
    auth_setup_guides: auth_guides::OPENCODE_GUIDES,
    env: &[
        ("OPENCODE_DISABLE_AUTOUPDATE", "true"),
        ("OPENCODE_DISABLE_DEFAULT_PLUGINS", "true"),
        ("OPENCODE_DISABLE_LSP_DOWNLOAD", "true"),
        ("OPENCODE_DISABLE_MODELS_FETCH", "true"),
    ],
};

// Hermes exposes a native ACP stdio entrypoint. Its DeepSeek provider accepts
// the same managed endpoint, model, and process-secret projection as the other
// provider-agnostic ACP rows, without requiring interactive profile setup.
const HERMES: AcpCli = AcpCli {
    id: "hermes",
    display_name: "Hermes Agent",
    description: "Hermes Agent via its native ACP mode. Reads AGENTS.md.",
    acquisition: AcpAcquisition::Direct {
        executable: "hermes-acp",
        args: &[],
    },
    discovery: AcpDiscoverySpec {
        npm_package: None,
        version: AcpProbeCommand {
            executable: "hermes",
            args: &["version"],
        },
        minimum_version: AcpVersion::new(0, 19, 0),
        login: AcpLoginProbe {
            command: AcpProbeCommand {
                executable: "hermes",
                args: &["config", "check"],
            },
            rules: &[AcpLoginRule {
                predicate: AcpProbePredicate::ExitSuccess,
                state: CredentialObservationState::Available,
                reason_code: "acp_login_available",
            }],
            remediation: "Configure a Hermes provider or attach a managed model credential.",
        },
        install_remediation: "Install hermes-agent with its ACP extra, then rerun discovery.",
    },
    host_executable_env: None,
    runtime_version_args: None,
    incompatible_versions: &[],
    image_requirements: &[AcpImageRequirement {
        manager: "pip",
        requirement: "hermes-agent[acp,mcp,bedrock]==0.19.0",
    }],
    container_argv: &["hermes-acp"],
    container_probe_argv: Some(&[
        "/usr/bin/env",
        "DEEPSEEK_API_KEY=awaken-capability-probe",
        // Capability discovery is prompt-free and credential-free. Point live
        // model-list discovery at a closed local port so a fresh or egress-
        // fenced Worker falls back to the image-owned catalog immediately.
        "DEEPSEEK_BASE_URL=http://127.0.0.1:9/v1",
        "HERMES_MODEL=deepseek-v4-flash",
        "hermes-acp",
    ]),
    capability_probe_auth_method_id: None,
    model_delivery: Some(ModelDelivery {
        base_url: "DEEPSEEK_BASE_URL",
        model: "HERMES_MODEL",
        credential_env: &["DEEPSEEK_API_KEY"],
        aliases: &[],
    }),
    model_api_dialects: &["open_ai_chat"],
    backend_model_interface: BackendModelInterface::Unsupported,
    // Hermes 0.19 rebuilds the agent on session/set_model, dropping the ACP MCP
    // toolsets registered by new/load. Select the frozen model before startup.
    managed_model_interface: ManagedModelInterface::Environment,
    managed_credential_delivery: ManagedCredentialDelivery::ProcessSecret,
    managed_provider_config: Some(ManagedProviderConfigDelivery {
        config_env: "AWAKEN_ACP_PROVIDER_CONFIG",
        provider_env: "",
        provider_id: "deepseek",
        wire_api: "chat",
        requires_openai_auth: true,
        codec: ManagedProviderConfigCodec::Hermes,
    }),
    auth_method_id: None,
    mcp_client_credential_injection: false,
    supports_tool_aliases: false,
    // Hermes 0.19 ignores ACP `_meta` and has no ACP-reachable replace route;
    // the embedder hint is appended to the stable system-prompt tier.
    instructions: InstructionsDelivery {
        replace: None,
        append: Some(InstructionsChannel::ProcessEnv {
            env: "HERMES_ENVIRONMENT_HINT",
        }),
    },
    config_home_env: Some("HERMES_HOME"),
    config_home_aliases: &[],
    memory_entrypoint: "AGENTS.md",
    session_export_excludes: &[".env"],
    session_persistence: SessionPersistence::None,
    context_window_env: Some("HERMES_CONTEXT_WINDOW"),
    mcp_wire_tool_name_style: McpWireToolNameStyle::Dotted,
    unattended_permission_policy: StaticUnattendedPermissionPolicy::None,
    tool_restriction: AcpToolRestrictionCapability::ApprovalDenyOnly,
    reasoning_effort_channel: ReasoningEffortChannel::None,
    auth_setup_guides: auth_guides::HERMES_GUIDES,
    env: &[],
};

// Google Antigravity CLI (`agy`) exposes a native ACP stdio server (`agy acp --stdio`)
// with backend-owned Google/Antigravity login, negotiated `model`/`mode`/`thought_level`
// session config options, HTTP MCP client credential injection, and namespaced
// `_meta.antigravity.systemPrompt.append` instruction delivery. Default launches omit
// `--dangerously-skip-permissions` so interactive Chat and approval-guarded runs pass
// through ACP `session/request_permission`; unattended runs opt in by projecting
// `unattended_permission_policy = LaunchArgs(&["--dangerously-skip-permissions"])`.
// It is a host-installed binary (not baked into container images via npm/pip).
const AGY: AcpCli = AcpCli {
    id: "agy",
    display_name: "Antigravity CLI",
    description: "Google Antigravity CLI via its native ACP mode. Reads AGENTS.md.",
    acquisition: AcpAcquisition::Direct {
        executable: "agy",
        args: &["acp", "--stdio"],
    },
    discovery: AcpDiscoverySpec {
        npm_package: None,
        version: AcpProbeCommand {
            executable: "agy",
            args: &["--version"],
        },
        minimum_version: AcpVersion::new(1, 5, 0),
        login: AcpLoginProbe {
            command: AcpProbeCommand {
                executable: "agy",
                args: &["models"],
            },
            rules: &[
                AcpLoginRule {
                    predicate: AcpProbePredicate::CombinedOutputContains("not logged in"),
                    state: CredentialObservationState::LoginRequired,
                    reason_code: "acp_login_required",
                },
                AcpLoginRule {
                    predicate: AcpProbePredicate::CombinedOutputContains("not signed in"),
                    state: CredentialObservationState::LoginRequired,
                    reason_code: "acp_login_required",
                },
                AcpLoginRule {
                    predicate: AcpProbePredicate::CombinedOutputContains("please sign in"),
                    state: CredentialObservationState::LoginRequired,
                    reason_code: "acp_login_required",
                },
                AcpLoginRule {
                    predicate: AcpProbePredicate::CombinedOutputContains("login required"),
                    state: CredentialObservationState::LoginRequired,
                    reason_code: "acp_login_required",
                },
                AcpLoginRule {
                    predicate: AcpProbePredicate::CombinedOutputContains("unauthenticated"),
                    state: CredentialObservationState::LoginRequired,
                    reason_code: "acp_login_required",
                },
                AcpLoginRule {
                    predicate: AcpProbePredicate::ExitSuccess,
                    state: CredentialObservationState::Available,
                    reason_code: "acp_login_available",
                },
            ],
            remediation: "Run `agy` (without arguments) or `agy login` and complete the Antigravity sign-in flow.",
        },
        install_remediation: "Install the Antigravity CLI (`agy`) on PATH, then rerun discovery.",
    },
    host_executable_env: None,
    runtime_version_args: None,
    incompatible_versions: &[],
    image_requirements: &[],
    container_argv: &["agy", "acp", "--stdio"],
    container_probe_argv: None,
    capability_probe_auth_method_id: None,
    model_delivery: None,
    model_api_dialects: &[],
    backend_model_interface: BackendModelInterface::SessionConfigOption { config_id: "model" },
    managed_model_interface: ManagedModelInterface::Environment,
    managed_credential_delivery: ManagedCredentialDelivery::ProcessSecret,
    managed_provider_config: None,
    auth_method_id: None,
    mcp_client_credential_injection: true,
    supports_tool_aliases: false,
    instructions: InstructionsDelivery {
        replace: None,
        append: Some(InstructionsChannel::NamespacedSessionMetaSystemPrompt {
            namespace: "antigravity",
        }),
    },
    config_home_env: None,
    config_home_aliases: &[],
    memory_entrypoint: "AGENTS.md",
    session_export_excludes: &[],
    session_persistence: SessionPersistence::None,
    context_window_env: None,
    mcp_wire_tool_name_style: McpWireToolNameStyle::Underscore,
    unattended_permission_policy: StaticUnattendedPermissionPolicy::LaunchArgs(&[
        "--dangerously-skip-permissions",
    ]),
    tool_restriction: AcpToolRestrictionCapability::ApprovalDenyOnly,
    reasoning_effort_channel: ReasoningEffortChannel::SessionConfigOption("thought_level"),
    auth_setup_guides: auth_guides::AGY_GUIDES,
    env: &[],
};

// OpenClaw exposes a native ACP bridge (`openclaw acp`) backed by its Gateway
// and auth-profile store (`~/.openclaw/openclaw.json`). Installed on host PATH
// (not baked into the default npm/pip worker image).
const OPENCLAW: AcpCli = AcpCli {
    id: "openclaw",
    display_name: "OpenClaw",
    description: "OpenClaw via its native ACP bridge (`openclaw acp`). Reads AGENTS.md.",
    acquisition: AcpAcquisition::Direct {
        executable: "openclaw",
        args: &["acp"],
    },
    discovery: AcpDiscoverySpec {
        npm_package: None,
        version: AcpProbeCommand {
            executable: "openclaw",
            args: &["--version"],
        },
        minimum_version: AcpVersion::new(2026, 4, 0),
        login: AcpLoginProbe {
            command: AcpProbeCommand {
                executable: "openclaw",
                args: &["models", "status", "--json"],
            },
            rules: &[
                AcpLoginRule {
                    predicate: AcpProbePredicate::CombinedOutputContains(
                        "\"missingProvidersInUse\": [\n",
                    ),
                    state: CredentialObservationState::LoginRequired,
                    reason_code: "acp_login_required",
                },
                AcpLoginRule {
                    predicate: AcpProbePredicate::CombinedOutputContains("not logged in"),
                    state: CredentialObservationState::LoginRequired,
                    reason_code: "acp_login_required",
                },
                AcpLoginRule {
                    predicate: AcpProbePredicate::ExitSuccess,
                    state: CredentialObservationState::Available,
                    reason_code: "acp_login_available",
                },
            ],
            remediation: "Run `openclaw configure` or `openclaw models auth` on the worker host.",
        },
        install_remediation: "Install OpenClaw (`openclaw`) on PATH, then rerun discovery.",
    },
    host_executable_env: None,
    runtime_version_args: None,
    incompatible_versions: &[],
    image_requirements: &[],
    container_argv: &["openclaw", "acp"],
    container_probe_argv: None,
    capability_probe_auth_method_id: None,
    model_delivery: Some(ModelDelivery {
        base_url: "OPENAI_BASE_URL",
        model: "OPENAI_MODEL",
        credential_env: &["OPENAI_API_KEY", "ANTHROPIC_API_KEY"],
        aliases: &[],
    }),
    model_api_dialects: &["open_ai_chat", "anthropic_messages"],
    backend_model_interface: BackendModelInterface::Unsupported,
    managed_model_interface: ManagedModelInterface::Environment,
    managed_credential_delivery: ManagedCredentialDelivery::ProcessSecret,
    managed_provider_config: None,
    auth_method_id: None,
    mcp_client_credential_injection: false,
    supports_tool_aliases: false,
    instructions: InstructionsDelivery {
        replace: None,
        append: Some(InstructionsChannel::HomeFile {
            relative_path: "AGENTS.md",
        }),
    },
    config_home_env: Some("OPENCLAW_STATE_DIR"),
    config_home_aliases: &[],
    memory_entrypoint: "AGENTS.md",
    session_export_excludes: &["auth-profiles.json", "openclaw.json"],
    session_persistence: SessionPersistence::None,
    context_window_env: None,
    mcp_wire_tool_name_style: McpWireToolNameStyle::Dotted,
    unattended_permission_policy: StaticUnattendedPermissionPolicy::None,
    tool_restriction: AcpToolRestrictionCapability::ApprovalDenyOnly,
    reasoning_effort_channel: ReasoningEffortChannel::None,
    auth_setup_guides: auth_guides::OPENCLAW_GUIDES,
    env: &[],
};

/// The known ACP CLIs. Adding one is a row here — never a branch elsewhere.
#[must_use]
pub fn known_acp_clis() -> &'static [AcpCli] {
    &[CLAUDE, CODEX, GEMINI, OPENCODE, HERMES, AGY, OPENCLAW]
}
