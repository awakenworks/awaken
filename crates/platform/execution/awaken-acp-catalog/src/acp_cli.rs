// @formal entrypoint credential.mcp_client_admission_requires_exact_delivery_adapter_and_http_transport
// @formal entrypoint credential.mcp_delivery_mode_is_frozen_and_never_falls_back
//! The **ACP CLI catalog**: one data row per external coding-agent CLI (Claude
//! Code, Codex, Gemini…) describing how to launch it and how the resolved model
//! reaches it. Pure data + a projection function — no `match adapter_kind` anywhere
//! (adding a CLI is a row, not a branch). A row is a *catalog binding* an agent
//! references by id (`Backend::Acp(cli)`), the same category as a model provider
//! — never agent config itself.

use crate::discovery_spec::{
    AcpDiscoverySpec, AcpLoginProbe, AcpLoginRule, AcpProbeCommand, AcpProbePredicate, AcpVersion,
};
pub use awaken_acp_contract::{
    AcpBackendDescriptor, AcpToolRestrictionCapability, AuthArtifactHint, AuthSetupGuide,
    AuthSetupMode, AuthSetupStep, DeploymentScope, McpWireToolNameStyle, ReasoningEffortChannel,
    StaticAuthArtifactHint, StaticAuthSetupGuide, StaticAuthSetupStep,
    StaticUnattendedPermissionPolicy, UnattendedPermissionPolicy,
};
use awaken_credential_contract::CredentialObservationState;

mod acquisition;
mod auth_guides;
mod catalog;
mod image_contract;
mod managed_delivery;
mod publication;
pub use acquisition::AcpAcquisition;
pub use catalog::known_acp_clis;
pub use image_contract::{AcpImageRequirement, image_runtime_contract_json};
pub use managed_delivery::{
    CredentialArtifactCodec, CredentialArtifactRequirement, CredentialArtifactSpec,
    ManagedCredentialDelivery, ManagedProviderConfigCodec, ManagedProviderConfigDelivery,
    ModelDelivery,
};
pub use publication::known_acp_publication_capabilities;

/// How a backend-owned CLI accepts an exact model selection. This is distinct
/// from [`ModelDelivery`]: it never carries an endpoint or credential and is
/// consulted only for `ResolvedModel::BackendOwned`. Adding an ACP client is a
/// catalog row, not another launch branch.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BackendModelInterface {
    /// Generic CLI config override such as `-c model="..."`.
    ConfigOverride {
        flag: &'static str,
        key: &'static str,
    },
    /// Ordinary model flag such as `--model <id>`.
    Flag { flag: &'static str },
    /// ACP `session/set_config_option` after opening the session.
    SessionConfigOption { config_id: &'static str },
    /// The CLI can use its own default, but Awaken cannot guarantee an exact id.
    Unsupported,
}

/// How an ACP CLI receives the managed route's exact model id. Most adapters
/// read it from their catalog-declared environment projection; adapters that
/// own model selection at the protocol layer receive `session/set_model` after
/// the Session is opened. This is catalog data, never an adapter branch.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ManagedModelInterface {
    Environment,
    SessionModel,
}

/// How a CLI keys its persisted sessions — decides whether cross-directory
/// recovery needs a stable interior working directory.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SessionKey {
    /// Keyed by the working directory (e.g. Claude Code's `projects/<cwd-slug>/`):
    /// recovery needs the same interior cwd every relaunch.
    Cwd,
    /// Keyed by an internal session id stored in the session data itself
    /// (e.g. Codex rollout files): cwd-independent.
    InternalId,
}

/// Where a CLI keeps its durable session — the axis that decides how (and whether)
/// we recover it across directories and machines. Three classes: a local config
/// dir we harvest/restore as a portable resource, a server-side gateway that owns
/// the session, or none (recovery is the neutral thread history only). Data-driven
/// per row — no `match adapter_kind`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SessionPersistence {
    /// Session state lives in the CLI's local config home. `session_subpath` is the
    /// portable subtree to harvest (the conversation store); credentials/local
    /// config to exclude are the row's [`AcpCli::session_export_excludes`].
    LocalDir {
        session_subpath: &'static str,
        keyed_by: SessionKey,
    },
    /// Session state lives server-side (a cloud gateway owns it) — no local harvest;
    /// `session/load` resumes by id against the gateway, so it is cross-machine
    /// already.
    Gateway,
    /// No native session persistence; recovery is the neutral thread history only.
    None,
}

/// Pure admission kernel used by [`AcpCli::admits_mcp_client_credential`]. The
/// adapter declaration comes from its authoritative catalog row; accepting an
/// ordinary secret-free MCP route is intentionally insufficient.
#[must_use]
const fn mcp_client_credential_admitted(
    delivery: Option<awaken_credential_contract::McpCredentialDelivery>,
    adapter_declared: bool,
    http_transport: bool,
) -> bool {
    matches!(
        delivery,
        Some(awaken_credential_contract::McpCredentialDelivery::ClientInjection)
    ) && adapter_declared
        && http_transport
}

/// The definition of one external ACP CLI: how to launch it and project config onto
/// it. Referenced by `Backend::Acp(cli)` via [`AcpCli::id`].
#[derive(Debug, Clone, Copy)]
pub struct AcpCli {
    pub id: &'static str,
    /// Operator-facing name projected into the management capability view. The
    /// catalog owns it so authoring cannot advertise an adapter execution cannot
    /// launch.
    pub display_name: &'static str,
    /// Operator-facing launch summary. This is descriptive metadata, never a
    /// second launch/configuration source.
    pub description: &'static str,
    /// Host/local acquisition and argv projection.
    pub acquisition: AcpAcquisition,
    /// Host installation, version, and provider-owned login probes.
    pub discovery: AcpDiscoverySpec,
    /// Optional non-secret binding of a qualified adapter to the host runtime.
    pub host_executable_env: Option<&'static str>,
    /// Wrapper passthrough that reports the CLI actually used by its SDK.
    pub runtime_version_args: Option<&'static [&'static str]>,
    /// Known incompatible CLI releases. Empty means no additional blacklist.
    pub incompatible_versions: &'static [AcpVersion],
    /// Exact packages required by the production execution image. The image
    /// contract generator combines this with the row's canonical argv/auth data.
    pub image_requirements: &'static [AcpImageRequirement],
    /// Equivalent argv for a worker image where the adapter is preinstalled. Keeping
    /// this in the catalog row avoids both runtime package downloads and adapter
    /// branches in the container mechanism.
    pub container_argv: &'static [&'static str],
    /// Optional credential-free argv used only by the prompt-free image
    /// capability probe. It must contain no real credential material and never
    /// participates in an Agent launch.
    pub container_probe_argv: Option<&'static [&'static str]>,
    /// Probe-only ACP authentication method. This is separate from the launch
    /// method because a real session may already have an Awaken-materialized
    /// credential artifact while a capability probe uses a non-secret sentinel.
    pub capability_probe_auth_method_id: Option<&'static str>,
    /// Environment projection used only by legacy API-key adapters. `None`
    /// means the adapter requires its provider-specific credential driver.
    pub model_delivery: Option<ModelDelivery>,
    /// Model API dialects this executor can consume when Awaken supplies a
    /// provider route. Stable protocol tokens keep this runtime catalog
    /// independent from the control-plane catalog crate.
    pub model_api_dialects: &'static [&'static str],
    /// Exact-model interface for backend-owned local login. Default-model
    /// selection never consumes it.
    pub backend_model_interface: BackendModelInterface,
    /// Exact-model interface for an Awaken-managed provider route.
    pub managed_model_interface: ManagedModelInterface,
    /// Managed provider credential delivery. Local backend-owned login is a
    /// separate provisioning mode and does not consume this field.
    pub managed_credential_delivery: ManagedCredentialDelivery,
    /// Optional non-secret adapter config needed to select a managed provider.
    /// This is route projection, not credential delivery.
    pub managed_provider_config: Option<ManagedProviderConfigDelivery>,
    /// ACP authentication method selected after initialize, when the adapter
    /// exposes more than one protocol-level method.
    pub auth_method_id: Option<&'static str>,
    /// Whether this adapter has been verified to accept an HTTP MCP credential
    /// through the process-private ACP `session/new` field. Ordinary MCP route
    /// support does not imply this capability.
    pub mcp_client_credential_injection: bool,
    /// Pinned adapter accepts Claude SDK toolAliases via session metadata.
    pub supports_tool_aliases: bool,
    /// Adapter-owned routes that make the frozen Agent instructions part of
    /// its system prompt (see [`crate::InstructionsDelivery`]).
    pub instructions: crate::InstructionsDelivery,
    /// Env key naming the CLI's isolated config directory (e.g. `CLAUDE_CONFIG_DIR`).
    pub config_home_env: Option<&'static str>,
    /// Additional standard/vendor home variables that point at the same isolated
    /// root. Some CLIs split extensions from global config/data/cache state.
    pub config_home_aliases: &'static [&'static str],
    /// The memory file the CLI reads from its config home (e.g. `CLAUDE.md`).
    pub memory_entrypoint: &'static str,
    /// Credential and machine-local config paths excluded when exporting the
    /// portable session-home. This is not a persistence/include list.
    pub session_export_excludes: &'static [&'static str],
    /// Where this CLI keeps its durable session, deciding cross-directory /
    /// cross-machine recovery (see [`SessionPersistence`]).
    pub session_persistence: SessionPersistence,
    /// Env key for the CLI's own auto-compaction window, if it exposes one.
    pub context_window_env: Option<&'static str>,
    /// Wire tool-name charset expected by this CLI's MCP client.
    pub mcp_wire_tool_name_style: McpWireToolNameStyle,
    /// How this CLI enters unattended execution mode without interactive prompts.
    pub unattended_permission_policy: StaticUnattendedPermissionPolicy,
    /// Declared tool-restriction capability of this CLI row.
    pub tool_restriction: AcpToolRestrictionCapability,
    /// Normalized channel for unified semantic `reasoning_effort`, if supported.
    pub reasoning_effort_channel: ReasoningEffortChannel,
    /// Declarative, secret-free onboarding guides for local and cloud deployments.
    pub auth_setup_guides: &'static [StaticAuthSetupGuide],
    /// Static non-secret env defaults for this CLI (lowest precedence).
    pub env: &'static [(&'static str, &'static str)],
}

impl AcpCli {
    /// Whether this ACP CLI supports injecting an external Awaken-managed
    /// Provider LLM route (endpoint + model + credential delivery).
    #[must_use]
    pub const fn supports_external_llm(&self) -> bool {
        !self.model_api_dialects.is_empty() && self.model_delivery.is_some()
    }

    /// Project this static catalog row into its secret-free wire descriptor.
    #[must_use]
    pub fn descriptor(self) -> AcpBackendDescriptor {
        AcpBackendDescriptor {
            backend_ref: format!("acp:{}", self.id),
            cli_id: self.id.to_owned(),
            display_name: self.display_name.to_owned(),
            description: self.description.to_owned(),
            model_api_dialects: self
                .model_api_dialects
                .iter()
                .map(|dialect| (*dialect).to_owned())
                .collect(),
            supports_api_key_delivery: self.model_delivery.is_some(),
            mcp_client_credential_injection: self.mcp_client_credential_injection,
            mcp_wire_tool_name_style: self.mcp_wire_tool_name_style,
            unattended_permission_policy: self.unattended_permission_policy.to_owned_policy(),
            tool_restriction: self.tool_restriction,
            reasoning_effort_option_id: self
                .reasoning_effort_channel
                .option_id()
                .map(str::to_owned),
            supports_context_window: self.context_window_env.is_some()
                || matches!(
                    self.managed_provider_config.map(|cfg| cfg.codec),
                    Some(ManagedProviderConfigCodec::OpenCode { .. })
                ),
            image_baked: !self.image_requirements.is_empty(),
            auth_setup_guides: self
                .auth_setup_guides
                .iter()
                .map(|guide| guide.to_owned_guide())
                .collect(),
        }
    }
    /// Whether this exact adapter row admits a process-private MCP credential
    /// on its typed ACP `session/new` HTTP field.
    #[must_use]
    pub fn admits_mcp_client_credential(
        &self,
        delivery: Option<awaken_credential_contract::McpCredentialDelivery>,
        http_transport: bool,
    ) -> bool {
        mcp_client_credential_admitted(
            delivery,
            self.mcp_client_credential_injection,
            http_transport,
        )
    }

    /// Operator remediation for one canonical discovery reason. The catalog row
    /// owns adapter-specific commands; diagnostics and capabilities merely
    /// project them and therefore cannot drift.
    #[must_use]
    pub fn remediation(self, reason_code: Option<&str>) -> Option<&'static str> {
        match reason_code? {
            "acp_agent_missing" => Some(self.discovery.install_remediation),
            "acp_login_required" => Some(self.discovery.login.remediation),
            "acp_version_probe_failed"
            | "acp_version_unsupported"
            | "acp_login_probe_failed"
            | "acp_login_probe_unrecognized"
            | "acp_wrapper_install_failed" => {
                Some("Run `awaken doctor acp` after checking the CLI installation and login.")
            }
            _ => None,
        }
    }
}

impl AcpCli {
    /// Closed ACP delivery matrix for provider-owned tools. A compatible wire
    /// protocol is insufficient: the adapter must also have an explicit launch
    /// projection below. Today only Codex Responses WebSearch has that path.
    #[must_use]
    pub fn realizes_provider_server_tool(
        &self,
        tool: &awaken_runtime_contract::resolved::ProviderServerTool,
    ) -> bool {
        matches!(
            (self.id, tool),
            (
                "codex",
                awaken_runtime_contract::resolved::ProviderServerTool::OpenAiWebSearch
                    | awaken_runtime_contract::resolved::ProviderServerTool::DeepSeekResponsesWebSearch
            )
        )
    }

    /// Validate an already-selected provider-tool plan against this adapter's
    /// exact model route. Provider identity, wire dialect, and launch support
    /// form one capability contract; OpenAI-compatible naming alone grants
    /// nothing.
    pub fn validate_provider_server_tool_route(
        &self,
        provider_kind: &str,
        api_dialect: &str,
        tools: &[awaken_runtime_contract::resolved::ProviderServerTool],
    ) -> Result<(), ProviderServerToolRefusal> {
        for tool in tools {
            if tool.provider_kind() != provider_kind {
                return Err(ProviderServerToolRefusal(format!(
                    "provider_server_tool_mismatch: tool requires `{}` but model route is `{provider_kind}`",
                    tool.provider_kind()
                )));
            }
            if !self.realizes_provider_server_tool(tool) {
                return Err(ProviderServerToolRefusal(format!(
                    "provider_server_tool_unsupported: ACP `{}` has no verified launch projection for `{}`",
                    self.id,
                    tool.provider_kind()
                )));
            }
            if api_dialect != "open_ai_responses" {
                return Err(ProviderServerToolRefusal(format!(
                    "provider_server_tool_dialect_mismatch: `{api_dialect}` cannot carry the selected ACP provider tool"
                )));
            }
        }
        Ok(())
    }
}

/// Why an adapter row cannot carry a selected provider-owned tool on a model
/// route. The message starts with a stable reason code; the executor reports it
/// as the Session open failure.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProviderServerToolRefusal(pub String);

impl std::fmt::Display for ProviderServerToolRefusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for ProviderServerToolRefusal {}

/// Resolve an ACP CLI by id (`Backend::Acp(cli)`); `None` is a fail-closed
/// "unknown CLI" the caller rejects (never a silent default).
#[must_use]
pub fn acp_cli(id: &str) -> Option<&'static AcpCli> {
    known_acp_clis().iter().find(|c| c.id == id)
}

/// Secret-free descriptors for every known ACP CLI, in canonical catalog order.
#[must_use]
pub fn acp_backend_descriptors() -> Vec<AcpBackendDescriptor> {
    known_acp_clis()
        .iter()
        .map(|cli| cli.descriptor())
        .collect()
}

/// Look up one secret-free ACP backend descriptor by either `cli_id` (`"agy"`)
/// or full `backend_ref` (`"acp:agy"`).
#[must_use]
pub fn acp_backend_descriptor(id_or_ref: &str) -> Option<AcpBackendDescriptor> {
    let id = id_or_ref.strip_prefix("acp:").unwrap_or(id_or_ref);
    acp_cli(id).map(|cli| cli.descriptor())
}

/// Resolve the MCP wire tool-name charset required by an ACP `backend_ref`
/// (e.g. `"acp:agy"` -> `Underscore`, `"acp:gemini"` -> `Underscore`,
/// `"acp:codex"` -> `Dotted`). Non-ACP or unknown backends default to `Dotted`.
#[must_use]
pub fn mcp_wire_tool_name_style_for_backend(backend_ref: &str) -> McpWireToolNameStyle {
    let Some(id) = backend_ref.strip_prefix("acp:") else {
        return McpWireToolNameStyle::Dotted;
    };
    acp_cli(id)
        .map(|cli| cli.mcp_wire_tool_name_style)
        .unwrap_or(McpWireToolNameStyle::Dotted)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mcp_client_credential_admission_is_exact_and_has_no_gateway_fallback() {
        use awaken_credential_contract::McpCredentialDelivery;
        // Cause/effect graph: C1 delivery is exact ClientInjection; C2 the
        // selected catalog row declares its private field; C3 transport is
        // HTTP. Effect E1 admits credential material iff C1+C2+C3; otherwise
        // E2 rejects before launch. Constraint: all production MCP delivery is
        // the official ACP Session path, so no interface/fallback cause exists.
        // Decision rules: R1=111=>E1; R2=!C1 (None or Gateway)=>E2;
        // R3=1!1=>E2; R4=11!=>E2. These rules give MC/DC for each cause.
        for (delivery, declared, http, admitted) in [
            (
                Some(McpCredentialDelivery::ClientInjection),
                true,
                true,
                true,
            ),
            (
                Some(McpCredentialDelivery::ClientInjection),
                false,
                true,
                false,
            ),
            (
                Some(McpCredentialDelivery::ClientInjection),
                true,
                false,
                false,
            ),
            (None, true, true, false),
            (
                Some(McpCredentialDelivery::GatewayMediation),
                true,
                true,
                false,
            ),
        ] {
            assert_eq!(
                mcp_client_credential_admitted(delivery, declared, http),
                admitted
            );
        }
    }

    #[test]
    fn every_known_acp_cli_projects_complete_auth_guides_and_wire_policies() {
        let descriptors = acp_backend_descriptors();
        let ids: Vec<&str> = descriptors.iter().map(|d| d.cli_id.as_str()).collect();
        assert_eq!(
            ids,
            vec![
                "claude", "codex", "gemini", "opencode", "hermes", "agy", "openclaw"
            ]
        );
        for d in &descriptors {
            assert_eq!(d.backend_ref, format!("acp:{}", d.cli_id));
            assert!(
                !d.auth_setup_guides.is_empty(),
                "{} must declare at least one onboarding guide",
                d.cli_id
            );
            assert_eq!(acp_backend_descriptor(&d.backend_ref).as_ref(), Some(d));
            assert_eq!(acp_backend_descriptor(&d.cli_id).as_ref(), Some(d));
            for guide in &d.auth_setup_guides {
                assert!(!guide.title.is_empty());
                assert!(!guide.steps.is_empty());
                if let Some(doc_url) = guide.documentation_url.as_deref() {
                    assert!(
                        doc_url.starts_with("https://") && !doc_url.contains('@'),
                        "{} guide `{}` documentation_url must be safe HTTPS: {doc_url}",
                        d.cli_id,
                        guide.title
                    );
                }
                if let Some(hint) = &guide.artifact_hint {
                    assert!(hint.additional_properties_allowed);
                    assert!(!hint.required_fields.is_empty());
                    assert!(!hint.default_paths.is_empty());
                }
            }
        }
        assert_eq!(
            mcp_wire_tool_name_style_for_backend("acp:agy"),
            McpWireToolNameStyle::Underscore
        );
        assert_eq!(
            mcp_wire_tool_name_style_for_backend("acp:gemini"),
            McpWireToolNameStyle::Underscore
        );
        assert_eq!(
            mcp_wire_tool_name_style_for_backend("acp:codex"),
            McpWireToolNameStyle::Dotted
        );
        assert_eq!(
            mcp_wire_tool_name_style_for_backend("genai"),
            McpWireToolNameStyle::Dotted
        );
        let agy = acp_backend_descriptor("acp:agy").unwrap();
        assert_eq!(
            agy.reasoning_effort_option_id.as_deref(),
            Some("thought_level")
        );
        assert_eq!(
            agy.unattended_permission_policy,
            UnattendedPermissionPolicy::LaunchArgs {
                args: vec!["--dangerously-skip-permissions".into()]
            }
        );
        assert_eq!(
            agy.tool_restriction,
            AcpToolRestrictionCapability::ApprovalDenyOnly
        );
        assert!(!agy.tool_restriction.supports_deny_all());
        assert!(agy.tool_restriction.supports_approval_denial());
        assert!(!agy.image_baked);
        let codex = acp_backend_descriptor("acp:codex").unwrap();
        assert_eq!(
            codex.reasoning_effort_option_id.as_deref(),
            Some("reasoning_effort")
        );
        assert_eq!(
            codex.unattended_permission_policy,
            UnattendedPermissionPolicy::SessionMode {
                mode_id: "agent-full-access".into()
            }
        );
        assert!(codex.image_baked);
        let openclaw = acp_backend_descriptor("acp:openclaw").unwrap();
        assert!(openclaw.supports_api_key_delivery);
        assert_eq!(
            openclaw.model_api_dialects,
            vec!["open_ai_chat".to_string(), "anthropic_messages".to_string()]
        );

        // Default launches never hardcode their declared unattended bypass
        // flags (or `--dangerously-skip-permissions`), and descriptor +
        // publication projections stay in lockstep for every catalog row.
        let published = known_acp_publication_capabilities();
        for cli in known_acp_clis() {
            let descriptor = acp_backend_descriptor(cli.id).expect("descriptor row");
            assert_eq!(descriptor.tool_restriction, cli.tool_restriction);
            assert_eq!(
                descriptor.unattended_permission_policy,
                cli.unattended_permission_policy.to_owned_policy()
            );
            let local_argv = cli.acquisition.local_argv();
            if let StaticUnattendedPermissionPolicy::LaunchArgs(flags) =
                cli.unattended_permission_policy
            {
                assert!(
                    !flags.is_empty(),
                    "{}: LaunchArgs policy must declare at least one flag",
                    cli.id
                );
                for flag in flags {
                    assert!(
                        !local_argv.iter().any(|arg| arg == flag),
                        "{}: default local_argv must not hardcode unattended flag {flag}",
                        cli.id
                    );
                    assert!(
                        !cli.container_argv.contains(flag),
                        "{}: default container_argv must not hardcode unattended flag {flag}",
                        cli.id
                    );
                }
            }
            assert!(
                !local_argv
                    .iter()
                    .any(|arg| arg == "--dangerously-skip-permissions"),
                "{} must not hardcode unattended bypass in default local_argv",
                cli.id
            );
            assert!(
                !cli.container_argv
                    .contains(&"--dangerously-skip-permissions"),
                "{} must not hardcode unattended bypass in default container_argv",
                cli.id
            );
            let pub_cap = published
                .iter()
                .find(|entry| entry.backend_ref == format!("acp:{}", cli.id))
                .expect("published capability row");
            assert_eq!(pub_cap.tool_restriction, cli.tool_restriction);
            assert_eq!(pub_cap.supports_external_llm(), cli.supports_external_llm());
            assert_eq!(cli.supports_external_llm(), cli.id != "agy");
            assert!(
                !pub_cap.tool_restriction.supports_deny_all(),
                "{} has no certified native NoTools profile yet",
                cli.id
            );
        }
    }
}

#[cfg(test)]
mod exhaustive {
    use super::*;

    /// @exhaustive Option<McpCredentialDelivery>(3) x bool(2) x bool(2) = 12
    /// @obligation credential.mcp_client_admission_requires_exact_delivery_adapter_and_http_transport
    /// @obligation credential.mcp_delivery_mode_is_frozen_and_never_falls_back
    #[test]
    fn mcp_client_credential_admission_has_no_gateway_or_adapter_fallback() {
        // Causes: C1 delivery is ClientInjection rather than None/Gateway;
        // C2 the catalog row declares client injection; C3 transport is HTTP.
        // Effects: E1 admits iff C1+C2+C3; E2 rejects every other combination.
        // Constraint: ACP Session is the sole production MCP delivery path, so
        // adapter identity and a legacy config-file fallback are not inputs.
        // Decision rule: exhaust the 3*2*2 input product and prove E1's exact
        // conjunction, which covers every rejecting rule as its complement.
        for delivery_tag in 0_u8..3 {
            let delivery = match delivery_tag {
                0 => None,
                1 => Some(awaken_credential_contract::McpCredentialDelivery::ClientInjection),
                _ => Some(awaken_credential_contract::McpCredentialDelivery::GatewayMediation),
            };
            for adapter_declared in [false, true] {
                for http_transport in [false, true] {
                    let admitted =
                        mcp_client_credential_admitted(delivery, adapter_declared, http_transport);
                    assert_eq!(
                        admitted,
                        delivery
                            == Some(
                                awaken_credential_contract::McpCredentialDelivery::ClientInjection
                            )
                            && adapter_declared
                            && http_transport
                    );
                }
            }
        }
    }
}
