// @formal surface exclude=secret_boundary
// @formal reason: Pure secret-free operator onboarding guide and descriptor DTOs; plaintext handling lives in awaken-credential-materializer.
// @formal owner crates/platform/execution/awaken-credential-materializer/src/credential_artifact.rs
//! Secret-free declarative ACP backend descriptors and auth setup guides.
//!
//! These pure data contracts live in `awaken-acp-contract` so the catalog,
//! control plane, CLI diagnostics, and downstream application facades share
//! one vocabulary without duplicating CLI-specific branches or prose.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use crate::managed_credential::CredentialArtifactCodec;

/// Wire tool-name charset expected by an ACP CLI's MCP client.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum McpWireToolNameStyle {
    /// Canonical dotted identifiers (e.g. `resource.invoke.<hash>`).
    #[default]
    Dotted,
    /// Strict `^[a-zA-Z0-9_-]{1,64}$` underscore mapping (e.g. `resource_invoke_<hash>`).
    Underscore,
}

/// How an ACP CLI enters unattended (non-interactive) execution mode.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum UnattendedPermissionPolicy {
    /// Select a negotiated ACP session mode during `session/new`.
    SessionMode { mode_id: String },
    /// Append CLI launch arguments when entering unattended mode (e.g.
    /// `["--dangerously-skip-permissions"]`), keeping default/interactive
    /// launches on the normal ACP permission-approval path.
    LaunchArgs {
        #[serde(default)]
        args: Vec<String>,
    },
    /// No special unattended flag/mode declared.
    None,
}

/// Const-friendly counterpart of [`UnattendedPermissionPolicy`] for `AcpCli`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StaticUnattendedPermissionPolicy {
    SessionMode(&'static str),
    LaunchArgs(&'static [&'static str]),
    None,
}

impl StaticUnattendedPermissionPolicy {
    #[must_use]
    pub fn to_owned_policy(self) -> UnattendedPermissionPolicy {
        match self {
            Self::SessionMode(mode_id) => UnattendedPermissionPolicy::SessionMode {
                mode_id: mode_id.to_owned(),
            },
            Self::LaunchArgs(args) => UnattendedPermissionPolicy::LaunchArgs {
                args: args.iter().map(|arg| (*arg).to_owned()).collect(),
            },
            Self::None => UnattendedPermissionPolicy::None,
        }
    }
}

/// Declared tool-restriction capability of an ACP adapter row.
///
/// Strictly separates a certified native `NoTools` execution profile (eligible
/// for hard `ToolCapabilityNarrowing::DenyAll`) from best-effort dynamic
/// approval denial (requires launching without unattended bypass flags and
/// never satisfies hard `DenyAll`), and fully opaque CLIs.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AcpToolRestrictionCapability {
    /// Certified native no-tools execution profile (eligible for hard `DenyAll`).
    NativeNoTools,
    /// No native no-tools profile; when launched without unattended bypass
    /// flags, tool requests sent over ACP `session/request_permission` can be
    /// denied dynamically (best-effort only; never satisfies hard `DenyAll`).
    ApprovalDenyOnly,
    /// Opaque adapter with no certified tool restriction or approval-denial path.
    #[default]
    Opaque,
}

impl AcpToolRestrictionCapability {
    /// Whether this adapter row has a certified native `NoTools` profile that
    /// can satisfy hard `ToolCapabilityNarrowing::DenyAll`.
    #[must_use]
    pub const fn supports_deny_all(self) -> bool {
        matches!(self, Self::NativeNoTools)
    }

    /// Whether this adapter row can deny tool calls dynamically via ACP
    /// `session/request_permission` when launched without unattended bypass
    /// flags (or natively disables tools).
    #[must_use]
    pub const fn supports_approval_denial(self) -> bool {
        matches!(self, Self::NativeNoTools | Self::ApprovalDenyOnly)
    }

    /// Stable wire label matching serde serialization.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::NativeNoTools => "native_no_tools",
            Self::ApprovalDenyOnly => "approval_deny_only",
            Self::Opaque => "opaque",
        }
    }
}

/// How unified semantic `reasoning_effort` maps onto an ACP CLI.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum ReasoningEffortChannel {
    /// Set through an ACP `session/set_config_option` id (e.g. `thought_level`).
    SessionConfigOption(&'static str),
    /// This adapter does not declare a normalized reasoning-effort option.
    #[default]
    None,
}

impl ReasoningEffortChannel {
    #[must_use]
    pub const fn option_id(self) -> Option<&'static str> {
        match self {
            Self::SessionConfigOption(id) => Some(id),
            Self::None => None,
        }
    }
}

/// Canonical onboarding / authentication mode advertised to operators and UIs.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AuthSetupMode {
    ApiKeyProvider,
    OAuthInteractive,
    OAuthArtifactImport,
    HostCliLogin,
    None,
}

/// Deployment topology where an [`AuthSetupGuide`] applies.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DeploymentScope {
    Local,
    Cloud,
    Both,
}

/// One operator step in an [`AuthSetupGuide`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AuthSetupStep {
    pub instruction: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub command: Option<String>,
}

/// Const-friendly counterpart of [`AuthSetupStep`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StaticAuthSetupStep {
    pub instruction: &'static str,
    pub command: Option<&'static str>,
}

impl StaticAuthSetupStep {
    #[must_use]
    pub fn to_owned_step(self) -> AuthSetupStep {
        AuthSetupStep {
            instruction: self.instruction.to_owned(),
            command: self.command.map(str::to_owned),
        }
    }
}

/// Secret-free schema and OS path guidance for importing a CLI credential artifact.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AuthArtifactHint {
    pub codec: CredentialArtifactCodec,
    pub default_paths: BTreeMap<String, String>,
    pub format: String,
    pub required_fields: Vec<String>,
    pub accepts_bare_refresh_token: bool,
    pub additional_properties_allowed: bool,
    pub redaction_hint: String,
}

/// Const-friendly counterpart of [`AuthArtifactHint`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StaticAuthArtifactHint {
    pub codec: CredentialArtifactCodec,
    pub default_paths: &'static [(&'static str, &'static str)],
    pub format: &'static str,
    pub required_fields: &'static [&'static str],
    pub accepts_bare_refresh_token: bool,
    pub additional_properties_allowed: bool,
    pub redaction_hint: &'static str,
}

impl StaticAuthArtifactHint {
    #[must_use]
    pub fn to_owned_hint(self) -> AuthArtifactHint {
        AuthArtifactHint {
            codec: self.codec,
            default_paths: self
                .default_paths
                .iter()
                .map(|(os, path)| ((*os).to_owned(), (*path).to_owned()))
                .collect(),
            format: self.format.to_owned(),
            required_fields: self
                .required_fields
                .iter()
                .map(|field| (*field).to_owned())
                .collect(),
            accepts_bare_refresh_token: self.accepts_bare_refresh_token,
            additional_properties_allowed: self.additional_properties_allowed,
            redaction_hint: self.redaction_hint.to_owned(),
        }
    }
}

/// Structured, secret-free onboarding guide for one authentication path.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AuthSetupGuide {
    pub mode: AuthSetupMode,
    pub target_deployment: DeploymentScope,
    pub title: String,
    pub summary: String,
    pub steps: Vec<AuthSetupStep>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub artifact_hint: Option<AuthArtifactHint>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expiry_note: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub documentation_url: Option<String>,
}

/// Const-friendly counterpart of [`AuthSetupGuide`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StaticAuthSetupGuide {
    pub mode: AuthSetupMode,
    pub target_deployment: DeploymentScope,
    pub title: &'static str,
    pub summary: &'static str,
    pub steps: &'static [StaticAuthSetupStep],
    pub artifact_hint: Option<StaticAuthArtifactHint>,
    pub expiry_note: Option<&'static str>,
    pub documentation_url: Option<&'static str>,
}

impl StaticAuthSetupGuide {
    #[must_use]
    pub fn to_owned_guide(self) -> AuthSetupGuide {
        AuthSetupGuide {
            mode: self.mode,
            target_deployment: self.target_deployment,
            title: self.title.to_owned(),
            summary: self.summary.to_owned(),
            steps: self.steps.iter().map(|step| step.to_owned_step()).collect(),
            artifact_hint: self.artifact_hint.map(|hint| hint.to_owned_hint()),
            expiry_note: self.expiry_note.map(str::to_owned),
            documentation_url: self.documentation_url.map(str::to_owned),
        }
    }
}

/// Secret-free, data-driven descriptor of one ACP backend row in the catalog.
#[derive(Debug, Clone, Eq, Serialize, Deserialize)]
pub struct AcpBackendDescriptor {
    pub backend_ref: String,
    pub cli_id: String,
    pub display_name: String,
    pub description: String,
    pub model_api_dialects: Vec<String>,
    pub supports_api_key_delivery: bool,
    pub mcp_client_credential_injection: bool,
    pub mcp_wire_tool_name_style: McpWireToolNameStyle,
    pub unattended_permission_policy: UnattendedPermissionPolicy,
    #[serde(default)]
    pub tool_restriction: AcpToolRestrictionCapability,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning_effort_option_id: Option<String>,
    pub supports_context_window: bool,
    pub image_baked: bool,
    pub auth_setup_guides: Vec<AuthSetupGuide>,
}

impl AcpBackendDescriptor {
    /// Exact identity coordinate `(backend_ref, cli_id)` for this catalog row.
    #[must_use]
    pub fn identity(&self) -> (&str, &str) {
        (self.backend_ref.as_str(), self.cli_id.as_str())
    }
}

impl PartialEq for AcpBackendDescriptor {
    fn eq(&self, other: &Self) -> bool {
        self.identity() == other.identity()
            && self.display_name == other.display_name
            && self.description == other.description
            && self.model_api_dialects == other.model_api_dialects
            && self.supports_api_key_delivery == other.supports_api_key_delivery
            && self.mcp_client_credential_injection == other.mcp_client_credential_injection
            && self.mcp_wire_tool_name_style == other.mcp_wire_tool_name_style
            && self.unattended_permission_policy == other.unattended_permission_policy
            && self.tool_restriction == other.tool_restriction
            && self.reasoning_effort_option_id == other.reasoning_effort_option_id
            && self.supports_context_window == other.supports_context_window
            && self.image_baked == other.image_baked
            && self.auth_setup_guides == other.auth_setup_guides
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn static_auth_guide_projects_cleanly_and_round_trips_json() {
        let guide = StaticAuthSetupGuide {
            mode: AuthSetupMode::OAuthArtifactImport,
            target_deployment: DeploymentScope::Cloud,
            title: "Import AGY OAuth token",
            summary: "Upload antigravity-oauth-token JSON into Awaken Vault.",
            steps: &[StaticAuthSetupStep {
                instruction: "Sign in locally with Antigravity CLI.",
                command: Some("agy acp --login"),
            }],
            artifact_hint: Some(StaticAuthArtifactHint {
                codec: CredentialArtifactCodec::AgyOAuthJson,
                default_paths: &[("linux", "~/.gemini/antigravity-cli/antigravity-oauth-token")],
                format: "json",
                required_fields: &["token.refresh_token"],
                accepts_bare_refresh_token: true,
                additional_properties_allowed: true,
                redaction_hint: "Stored encrypted in Awaken Vault; never echoed back.",
            }),
            expiry_note: Some("Access token expires every 1h; refresh_token auto-refreshes."),
            documentation_url: None,
        };
        let owned = guide.to_owned_guide();
        let encoded = serde_json::to_string(&owned).unwrap();
        let decoded: AuthSetupGuide = serde_json::from_str(&encoded).unwrap();
        assert_eq!(decoded, owned);
        assert_eq!(
            decoded.artifact_hint.unwrap().codec,
            CredentialArtifactCodec::AgyOAuthJson
        );
    }

    #[test]
    fn unattended_policy_and_tool_restriction_round_trip_and_preserve_legacy_wire() {
        // Cause/effect table:
        // U1 LaunchArgs with explicit flags -> round-trips exact args
        // U2 legacy wire `{"kind":"launch_args"}` without `args` -> decodes with empty args
        // U3 SessionMode / None -> exact round-trip
        // R1 NativeNoTools -> supports_deny_all=true, supports_approval_denial=true
        // R2 ApprovalDenyOnly -> supports_deny_all=false, supports_approval_denial=true
        // R3 Opaque -> both false
        let launch_args =
            StaticUnattendedPermissionPolicy::LaunchArgs(&["--dangerously-skip-permissions"])
                .to_owned_policy();
        let encoded = serde_json::to_string(&launch_args).unwrap();
        let decoded: UnattendedPermissionPolicy = serde_json::from_str(&encoded).unwrap();
        assert_eq!(decoded, launch_args, "U1");

        let legacy: UnattendedPermissionPolicy =
            serde_json::from_str(r#"{"kind":"launch_args"}"#).unwrap();
        assert_eq!(
            legacy,
            UnattendedPermissionPolicy::LaunchArgs { args: Vec::new() },
            "U2"
        );

        for policy in [
            StaticUnattendedPermissionPolicy::SessionMode("bypassPermissions").to_owned_policy(),
            StaticUnattendedPermissionPolicy::None.to_owned_policy(),
        ] {
            let wire = serde_json::to_string(&policy).unwrap();
            assert_eq!(
                serde_json::from_str::<UnattendedPermissionPolicy>(&wire).unwrap(),
                policy,
                "U3"
            );
        }

        for (cap, wire, deny_all, approval_denial) in [
            (
                AcpToolRestrictionCapability::NativeNoTools,
                "\"native_no_tools\"",
                true,
                true,
            ),
            (
                AcpToolRestrictionCapability::ApprovalDenyOnly,
                "\"approval_deny_only\"",
                false,
                true,
            ),
            (
                AcpToolRestrictionCapability::Opaque,
                "\"opaque\"",
                false,
                false,
            ),
        ] {
            assert_eq!(serde_json::to_string(&cap).unwrap(), wire);
            assert_eq!(
                serde_json::from_str::<AcpToolRestrictionCapability>(wire).unwrap(),
                cap
            );
            assert_eq!(cap.supports_deny_all(), deny_all);
            assert_eq!(cap.supports_approval_denial(), approval_denial);
        }

        // Legacy descriptor/publication payloads without `tool_restriction`
        // must deserialize fail-closed to `Opaque`, and `PartialEq` must
        // remain sensitive to `tool_restriction` changes alone.
        let legacy_descriptor: AcpBackendDescriptor = serde_json::from_value(serde_json::json!({
            "backend_ref": "acp:legacy",
            "cli_id": "legacy",
            "display_name": "Legacy",
            "description": "Legacy row",
            "model_api_dialects": [],
            "supports_api_key_delivery": false,
            "mcp_client_credential_injection": false,
            "mcp_wire_tool_name_style": "dotted",
            "unattended_permission_policy": {"kind": "launch_args"},
            "supports_context_window": false,
            "image_baked": false,
            "auth_setup_guides": []
        }))
        .unwrap();
        assert_eq!(
            legacy_descriptor.tool_restriction,
            AcpToolRestrictionCapability::Opaque
        );
        let mut altered = legacy_descriptor.clone();
        altered.tool_restriction = AcpToolRestrictionCapability::ApprovalDenyOnly;
        assert_ne!(legacy_descriptor, altered);

        let legacy_pub: crate::AcpPublicationCapability =
            serde_json::from_value(serde_json::json!({
                "backend_ref": "acp:legacy",
                "model_api_dialects": [],
                "model_selection": "default_only",
                "model_delivery_credential_environments": null
            }))
            .unwrap();
        assert_eq!(
            legacy_pub.tool_restriction,
            AcpToolRestrictionCapability::Opaque
        );
        assert!(!legacy_pub.tool_restriction.supports_deny_all());
    }
}
