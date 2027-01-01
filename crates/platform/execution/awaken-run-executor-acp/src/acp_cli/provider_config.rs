// @formal surface obligation=credential.http_effect_usage_binds_exact_fields_and_placements
// @formal reason: Mirrors only the frozen managed provider route into the Session-owned startup config, excluding credentials and instructions.
//! Process-level provider selection in the Session-owned CLI home.
//!
//! Codex validates a thread's provider against the app-server's startup config.
//! Its ACP adapter's per-thread CODEX_CONFIG alone cannot satisfy that check.
//! The same frozen, secret-free route must reach both configuration scopes.
//! Hermes must select its model before new/load registers the ACP MCP toolsets.

use crate::{AcpLaunch, AcpLaunchIdentity, OpenError};
use awaken_acp_catalog::{AcpCli, ManagedProviderConfigCodec, ManagedProviderConfigDelivery};
use awaken_provisioning_contract::EnvValue;

/// Single-pass rendered managed provider route for one ACP CLI.
///
/// Both the process environment JSON (`config.config_env`) and any startup
/// config file (`.codex/config.toml`, `config.yaml`) derive from one codec
/// projection so route keys and context-window limits cannot drift.
pub(super) struct RenderedManagedProviderConfig {
    pub(super) env_json: String,
    pub(super) startup_file: Option<ProviderConfigFile>,
}

pub(super) fn render_managed_provider_config(
    config: ManagedProviderConfigDelivery,
    base_url: &str,
    model: &str,
    context_window: Option<u64>,
    native_web_search: bool,
) -> Result<RenderedManagedProviderConfig, OpenError> {
    let invalid = || OpenError("managed_provider_config_invalid: startup encoding".into());
    match config.codec {
        ManagedProviderConfigCodec::Codex => {
            let route = serde_json::json!({
                "name": "Awaken managed provider",
                "base_url": base_url,
                "wire_api": config.wire_api,
                "requires_openai_auth": config.requires_openai_auth,
                "supports_standalone_web_search": native_web_search,
            });
            let mut providers = serde_json::Map::new();
            providers.insert(config.provider_id.to_string(), route);
            let mut document = serde_json::json!({
                "model": model,
                "model_provider": config.provider_id,
                "model_providers": providers,
            });
            if native_web_search {
                document["web_search"] = serde_json::json!("live");
            }
            let env_json = serde_json::to_string(&document)
                .map_err(|error| OpenError(format!("managed_provider_config_invalid: {error}")))?;
            let contents = toml::to_string(&document).map_err(|_| invalid())?;
            Ok(RenderedManagedProviderConfig {
                env_json,
                startup_file: Some(ProviderConfigFile {
                    relative_path: ".codex/config.toml",
                    contents,
                }),
            })
        }
        ManagedProviderConfigCodec::Hermes => {
            let document = serde_json::json!({
                "model": { "default": model, "provider": config.provider_id },
            });
            let env_json = serde_json::to_string(&document)
                .map_err(|error| OpenError(format!("managed_provider_config_invalid: {error}")))?;
            Ok(RenderedManagedProviderConfig {
                env_json: env_json.clone(),
                startup_file: Some(ProviderConfigFile {
                    relative_path: "config.yaml",
                    contents: env_json,
                }),
            })
        }
        ManagedProviderConfigCodec::OpenCode {
            provider_package,
            credential_env,
        } => {
            let mut model_entry = serde_json::json!({ "name": model });
            if let Some(window) = context_window {
                model_entry["limit"] = serde_json::json!({ "context": window });
            }
            let mut models = serde_json::Map::new();
            models.insert(model.to_string(), model_entry);
            let mut providers = serde_json::Map::new();
            providers.insert(
                config.provider_id.to_string(),
                serde_json::json!({
                    "npm": provider_package,
                    "name": "Awaken managed provider",
                    "options": {
                        "baseURL": base_url,
                        "apiKey": format!("{{env:{credential_env}}}"),
                    },
                    "models": models,
                }),
            );
            let document = serde_json::json!({
                "model": format!("{}/{}", config.provider_id, model),
                "provider": providers,
            });
            let env_json = serde_json::to_string(&document)
                .map_err(|error| OpenError(format!("managed_provider_config_invalid: {error}")))?;
            Ok(RenderedManagedProviderConfig {
                env_json,
                startup_file: None,
            })
        }
    }
}

/// A non-secret provider configuration written before the agent is spawned.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProviderConfigFile {
    /// Relative to the managed Session's private config home.
    pub relative_path: &'static str,
    pub contents: String,
}

impl AcpLaunch {
    /// Backend-owned launches retain the operator's configuration. Managed
    /// launches project only the route keys, excluding prompt and credential
    /// material; no host configuration is read or updated.
    pub fn provider_config_file(
        &self,
        cli: &AcpCli,
    ) -> Result<Option<ProviderConfigFile>, OpenError> {
        if self.identity != AcpLaunchIdentity::Managed {
            return Ok(None);
        }
        let Some(delivery) = cli.managed_provider_config else {
            return Ok(None);
        };
        if matches!(delivery.codec, ManagedProviderConfigCodec::OpenCode { .. }) {
            return Ok(None);
        }
        let value = self.env.iter().find_map(|entry| {
            (entry.name == delivery.config_env)
                .then_some(&entry.value)
                .and_then(|value| match value {
                    EnvValue::Inline { value } => Some(value.as_str()),
                    _ => None,
                })
        });
        let invalid = || OpenError("managed_provider_config_invalid: missing startup route".into());
        let document: serde_json::Value =
            serde_json::from_str(value.ok_or_else(invalid)?).map_err(|_| invalid())?;
        if delivery.codec == ManagedProviderConfigCodec::Hermes {
            let model = document["model"]["default"].as_str().ok_or_else(invalid)?;
            if document["model"]["provider"].as_str() != Some(delivery.provider_id) {
                return Err(invalid());
            }
            return Ok(Some(ProviderConfigFile {
                relative_path: "config.yaml",
                contents: serde_json::json!({
                    "model": {"default": model, "provider": delivery.provider_id},
                })
                .to_string(),
            }));
        }
        let route = document["model_providers"]
            .get(delivery.provider_id)
            .and_then(serde_json::Value::as_object)
            .ok_or_else(invalid)?;
        if document["model_provider"].as_str() != Some(delivery.provider_id)
            || !document["model"].is_string()
        {
            return Err(invalid());
        }
        let route: serde_json::Map<String, serde_json::Value> = [
            "name",
            "base_url",
            "wire_api",
            "requires_openai_auth",
            "supports_standalone_web_search",
        ]
        .into_iter()
        .filter_map(|key| route.get(key).map(|value| (key.into(), value.clone())))
        .collect();
        let providers = serde_json::Map::from_iter([(
            delivery.provider_id.to_string(),
            serde_json::Value::Object(route),
        )]);
        let mut startup = serde_json::json!({
            "model": document["model"],
            "model_provider": delivery.provider_id,
            "model_providers": providers,
        });
        if let Some(search) = document.get("web_search") {
            startup["web_search"] = search.clone();
        }
        let contents = toml::to_string(&startup)
            .map_err(|_| OpenError("managed_provider_config_invalid: startup encoding".into()))?;
        Ok(Some(ProviderConfigFile {
            relative_path: ".codex/config.toml",
            contents,
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{CredentialArtifactRequirement, ResolvedModel, acp_cli};

    #[test]
    fn managed_startup_route_matches_thread_route_without_persisting_secrets_or_prompts() {
        // C1 managed Codex + provider route -> E1 startup and thread provider
        // agree. C2 unrelated env/config contains secrets or prompts -> E2
        // neither enters the startup file. C3 backend-owned/other CLI -> E3 no
        // operator file. A real app-server enforces C1 before the first prompt.
        let cli = acp_cli("codex").unwrap();
        let model = ResolvedModel::managed(
            "https://provider.invalid/v1",
            "model\"name",
            None,
            Some(CredentialArtifactRequirement::new(
                "secret://opaque",
                ".codex/auth.json",
            )),
        );
        let mut launch = AcpLaunch::from_catalog(
            cli,
            &model,
            None,
            &[("UNRELATED_API_KEY".into(), "private-value".into())],
        )
        .unwrap();
        launch
            .project_instructions(cli.instructions, "private-instructions")
            .unwrap();
        let file = launch.provider_config_file(cli).unwrap().unwrap();
        let parsed: toml::Value = toml::from_str(&file.contents).unwrap();
        assert_eq!(file.relative_path, ".codex/config.toml");
        assert_eq!(parsed["model_provider"].as_str(), Some("awaken-managed"));
        assert_eq!(parsed["model"].as_str(), Some("model\"name"));
        assert_eq!(
            parsed["model_providers"]["awaken-managed"]["base_url"].as_str(),
            Some("https://provider.invalid/v1")
        );
        for forbidden in [
            "private-value",
            "private-instructions",
            "secret://",
            "OPENAI_API_KEY",
        ] {
            assert!(!file.contents.contains(forbidden), "E2 {forbidden}");
        }
        launch.identity = AcpLaunchIdentity::BackendOwned;
        assert!(launch.provider_config_file(cli).unwrap().is_none(), "E3");
        launch.identity = AcpLaunchIdentity::Managed;
        assert!(
            launch
                .provider_config_file(acp_cli("claude").unwrap())
                .unwrap()
                .is_none()
        );
        launch.env.retain(|entry| entry.name != "CODEX_CONFIG");
        assert!(
            launch.provider_config_file(cli).is_err(),
            "missing route fails before spawn"
        );
    }

    #[test]
    fn unified_launch_projection_covers_opencode_context_window_reasoning_effort_and_unattended_policy()
     {
        // U1: OpenCode receives `limit.context` in OPENCODE_CONFIG_CONTENT.
        let opencode = acp_cli("opencode").unwrap();
        let oc_model = ResolvedModel::managed(
            "https://api.deepseek.com/v1",
            "deepseek-chat",
            Some(crate::ProcessSecretRequirement::new("secret://ds")),
            None,
        );
        let oc_launch = AcpLaunch::from_catalog(opencode, &oc_model, Some(131_072), &[]).unwrap();
        let oc_cfg = oc_launch
            .env
            .iter()
            .find_map(|entry| (entry.name == "OPENCODE_CONFIG_CONTENT").then_some(&entry.value))
            .and_then(|value| match value {
                EnvValue::Inline { value } => Some(value.as_str()),
                _ => None,
            })
            .expect("OPENCODE_CONFIG_CONTENT present");
        let parsed: serde_json::Value = serde_json::from_str(oc_cfg).unwrap();
        assert_eq!(
            parsed["provider"]["awaken-managed"]["models"]["deepseek-chat"]["limit"]["context"],
            131_072,
            "U1 context_window projected into OpenCode model limit"
        );

        // U2: unified reasoning_effort projects to `thought_level` on AGY and
        // `reasoning_effort` on Codex without clobbering explicit overrides.
        let agy = acp_cli("agy").unwrap();
        let cap = awaken_protocol_acp::AcpCapabilityExpectation {
            adapter_id: "agy".into(),
            adapter_version: "1.5.25".into(),
            fingerprint: "fp".into(),
        };
        let agy_model = ResolvedModel::BackendOwned {
            model_selection: awaken_runtime_contract::resolved::BackendModelSelection::Exact,
            model: "gemini-4-carbon".into(),
            capability: cap,
            session_configuration: Default::default(),
        };
        let mut agy_launch = AcpLaunch::from_catalog(agy, &agy_model, None, &[]).unwrap();
        assert_eq!(
            agy_launch.argv,
            vec!["agy".to_string(), "acp".to_string(), "--stdio".to_string()],
            "U2a default AGY launch omits unattended bypass so interactive Chat can approve tools"
        );
        agy_launch.project_reasoning_effort(agy, "low");
        agy_launch.project_reasoning_effort(agy, "high"); // must not overwrite
        agy_launch.project_unattended_mode(agy); // LaunchArgs -> appends flag, no session_mode
        agy_launch.project_unattended_mode(agy); // idempotent: no duplicate flag
        assert!(agy_launch.session_mode.is_none());
        assert_eq!(
            agy_launch.argv,
            vec![
                "agy".to_string(),
                "acp".to_string(),
                "--stdio".to_string(),
                "--dangerously-skip-permissions".to_string(),
            ],
            "U2b projecting unattended mode on AGY appends its declared LaunchArgs once"
        );
        assert!(
            agy_launch
                .session_config_options
                .iter()
                .any(|o| o.config_id == "thought_level" && o.value == "low"),
            "U2 AGY maps unified reasoning_effort to thought_level"
        );
        assert!(
            !agy_launch
                .session_config_options
                .iter()
                .any(|o| o.config_id == "thought_level" && o.value == "high"),
            "U2 explicit option is preserved"
        );

        // U3: Claude unattended policy maps to SessionMode("bypassPermissions")
        // and capability-checked projection fails closed when the live adapter
        // does not advertise that mode (no silent fallback).
        let claude = acp_cli("claude").unwrap();
        let claude_model = ResolvedModel::managed(
            "https://api.anthropic.com/v1",
            "claude-sonnet-4-5",
            Some(crate::ProcessSecretRequirement::new("secret://ant")),
            None,
        );
        let mut claude_launch =
            AcpLaunch::from_catalog(claude, &claude_model, Some(200_000), &[]).unwrap();
        assert!(claude_launch.session_mode.is_none());
        let missing_mode_caps = awaken_acp_contract::NegotiatedAcpCapabilities {
            protocol_version: "1".into(),
            load_session: false,
            prompt_image: false,
            prompt_audio: false,
            prompt_embedded_context: false,
            mcp_http: false,
            mcp_sse: false,
            session_list: false,
            modes: vec![awaken_acp_contract::AcpSessionModeDescriptor {
                native_id: "default".into(),
                name: "Default".into(),
                description: None,
                current: true,
            }],
            config_options: Vec::new(),
        };
        assert!(
            claude_launch
                .project_unattended_mode_with_capabilities(claude, Some(&missing_mode_caps))
                .is_err(),
            "U3a unadvertised unattended session_mode must fail closed"
        );
        assert!(claude_launch.session_mode.is_none());
        let advertised_mode_caps = awaken_acp_contract::NegotiatedAcpCapabilities {
            modes: vec![awaken_acp_contract::AcpSessionModeDescriptor {
                native_id: "bypassPermissions".into(),
                name: "Bypass".into(),
                description: None,
                current: false,
            }],
            ..missing_mode_caps
        };
        claude_launch
            .project_unattended_mode_with_capabilities(claude, Some(&advertised_mode_caps))
            .unwrap();
        assert_eq!(
            claude_launch.session_mode.as_deref(),
            Some("bypassPermissions")
        );

        // U4: OpenClaw managed launch injects OPENAI_BASE_URL + OPENAI_MODEL + ProcessSecret.
        let openclaw = acp_cli("openclaw").unwrap();
        let openclaw_launch = AcpLaunch::from_catalog(openclaw, &oc_model, None, &[]).unwrap();
        assert_eq!(openclaw_launch.argv, vec!["openclaw", "acp"]);
        assert!(
            openclaw_launch
                .env
                .iter()
                .any(|e| e.name == "OPENAI_BASE_URL")
        );
        assert!(openclaw_launch.env.iter().any(|e| e.name == "OPENAI_MODEL"));
    }

    #[test]
    fn unattended_mode_projection_decision_table_is_data_driven_and_fails_closed() {
        // Decision table for `project_unattended_mode_with_capabilities`:
        // | Rule | policy      | caller session_mode | negotiated caps      | Result |
        // | D1   | SessionMode | None                | None                 | Ok, sets mode |
        // | D2   | SessionMode | None                | Some(advertised)     | Ok, sets mode |
        // | D3   | SessionMode | None                | Some(not advertised) | Err, unchanged |
        // | D4   | SessionMode | Some("plan")        | Some(not advertised) | Ok, keeps "plan" |
        // | D5   | LaunchArgs  | None                | Some(empty modes)    | Ok, appends flags once |
        // | D6   | None        | None                | Some(empty modes)    | Ok, no-op |
        // | D7   | relabeled id (data-driven negative control): policy datum, not cli.id, decides |
        let empty_caps = awaken_acp_contract::NegotiatedAcpCapabilities {
            protocol_version: "1".into(),
            load_session: false,
            prompt_image: false,
            prompt_audio: false,
            prompt_embedded_context: false,
            mcp_http: false,
            mcp_sse: false,
            session_list: false,
            modes: Vec::new(),
            config_options: Vec::new(),
        };
        let advertised_caps = awaken_acp_contract::NegotiatedAcpCapabilities {
            modes: vec![awaken_acp_contract::AcpSessionModeDescriptor {
                native_id: "bypassPermissions".into(),
                name: "Bypass".into(),
                description: None,
                current: false,
            }],
            ..empty_caps.clone()
        };

        let claude = *acp_cli("claude").unwrap();
        let claude_model = ResolvedModel::managed(
            "https://api.anthropic.com/v1",
            "claude-sonnet-4-5",
            Some(crate::ProcessSecretRequirement::new("secret://ant")),
            None,
        );

        // D1: negotiated = None -> projects SessionMode directly
        let mut d1 = AcpLaunch::from_catalog(&claude, &claude_model, None, &[]).unwrap();
        d1.project_unattended_mode_with_capabilities(&claude, None)
            .unwrap();
        assert_eq!(d1.session_mode.as_deref(), Some("bypassPermissions"), "D1");

        // D2: negotiated advertises mode -> projects SessionMode
        let mut d2 = AcpLaunch::from_catalog(&claude, &claude_model, None, &[]).unwrap();
        d2.project_unattended_mode_with_capabilities(&claude, Some(&advertised_caps))
            .unwrap();
        assert_eq!(d2.session_mode.as_deref(), Some("bypassPermissions"), "D2");

        // D3: negotiated omits mode -> fails closed without mutating launch
        let mut d3 = AcpLaunch::from_catalog(&claude, &claude_model, None, &[]).unwrap();
        let err = d3
            .project_unattended_mode_with_capabilities(&claude, Some(&empty_caps))
            .unwrap_err();
        assert!(err.0.contains("unattended_session_mode_unsupported"), "D3");
        assert!(d3.session_mode.is_none(), "D3");

        // D4: caller already pinned explicit session_mode -> preserved even when
        // unattended mode is not advertised
        let mut d4 = AcpLaunch::from_catalog(&claude, &claude_model, None, &[]).unwrap();
        d4.session_mode = Some("plan".into());
        d4.project_unattended_mode_with_capabilities(&claude, Some(&empty_caps))
            .unwrap();
        assert_eq!(d4.session_mode.as_deref(), Some("plan"), "D4");

        // D5: LaunchArgs succeeds with empty negotiated modes and is idempotent
        let agy = *acp_cli("agy").unwrap();
        let agy_model = ResolvedModel::backend_owned(
            awaken_runtime_contract::resolved::BackendModelSelection::Default,
            "",
            "agy",
            "1.5.25",
            "fp",
            Default::default(),
        );
        let mut d5 = AcpLaunch::from_catalog(&agy, &agy_model, None, &[]).unwrap();
        d5.project_unattended_mode_with_capabilities(&agy, Some(&empty_caps))
            .unwrap();
        d5.project_unattended_mode_with_capabilities(&agy, Some(&empty_caps))
            .unwrap();
        assert_eq!(
            d5.argv
                .iter()
                .filter(|arg| arg.as_str() == "--dangerously-skip-permissions")
                .count(),
            1,
            "D5"
        );
        assert!(d5.session_mode.is_none(), "D5");

        // D6: None policy leaves argv and session_mode untouched
        let gemini = *acp_cli("gemini").unwrap();
        let gemini_model = ResolvedModel::managed(
            "https://generativelanguage.googleapis.com",
            "gemini-2.5-pro",
            Some(crate::ProcessSecretRequirement::new("secret://gem")),
            None,
        );
        let mut d6 = AcpLaunch::from_catalog(&gemini, &gemini_model, None, &[]).unwrap();
        let before_argv = d6.argv.clone();
        d6.project_unattended_mode_with_capabilities(&gemini, Some(&empty_caps))
            .unwrap();
        assert_eq!(d6.argv, before_argv, "D6");
        assert!(d6.session_mode.is_none(), "D6");

        // D7: negative control — relabeling cli.id never changes policy projection
        let mut relabeled_none = gemini;
        relabeled_none.id = "agy";
        let mut d7_none =
            AcpLaunch::from_catalog(&relabeled_none, &gemini_model, None, &[]).unwrap();
        let d7_before = d7_none.argv.clone();
        d7_none.project_unattended_mode(&relabeled_none);
        assert_eq!(d7_none.argv, d7_before, "D7a id alone grants no flag");

        let mut relabeled_launch_args = agy;
        relabeled_launch_args.id = "custom";
        let mut d7_args =
            AcpLaunch::from_catalog(&relabeled_launch_args, &agy_model, None, &[]).unwrap();
        d7_args.project_unattended_mode(&relabeled_launch_args);
        assert!(
            d7_args
                .argv
                .iter()
                .any(|arg| arg == "--dangerously-skip-permissions"),
            "D7b policy datum drives projection regardless of cli.id"
        );
    }
}
