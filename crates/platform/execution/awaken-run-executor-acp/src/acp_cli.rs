// @formal surface obligation=credential.http_effect_usage_binds_exact_fields_and_placements
// @formal reason: Projects a catalog row and the host-owned secret reference onto the one ACP process launch.
//! Projection of one ACP catalog row onto a concrete process launch.
//!
//! The catalog (`awaken-acp-catalog`) owns the rows; this module owns how a
//! resolved model, compaction window and per-agent environment become an
//! [`AcpLaunch`]. Precedence and the fail-closed rules live here once.

use crate::{AcpLaunch, AcpLaunchIdentity, OpenError};
use awaken_acp_catalog::{AcpCli, BackendModelInterface, ManagedModelInterface};
use awaken_provisioning_contract as pc;
use awaken_runtime_contract::resolved::BackendModelSelection;

mod managed_delivery;
mod provider_config;
use managed_delivery::project_acp_session;
pub use managed_delivery::{ProcessSecretRequirement, ResolvedModel};
pub use provider_config::ProviderConfigFile;

impl From<awaken_acp_catalog::ProviderServerToolRefusal> for OpenError {
    fn from(refusal: awaken_acp_catalog::ProviderServerToolRefusal) -> Self {
        Self(refusal.0)
    }
}

impl AcpLaunch {
    /// Project the resolved model + optional compaction window + per-agent env
    /// overrides onto a concrete [`AcpLaunch`]. Precedence (low→high):
    /// static defaults < per-agent passthrough < typed model delivery < the secret
    /// API key (host-controlled, never overridable by passthrough). So a modeled
    /// fact (model/base_url) always wins over a stray passthrough key, and the key
    /// is always the host's.
    pub fn from_catalog(
        cli: &AcpCli,
        model: &ResolvedModel,
        context_window: Option<u64>,
        extra_env: &[(String, String)],
    ) -> Result<Self, OpenError> {
        Self::from_catalog_with_argv(cli, model, context_window, extra_env, None)
    }

    /// Project with an acquisition-resolved base argv. Product startup uses
    /// this for an absolute, already-installed wrapper path; callers without an
    /// override use the profile's preinstalled binary name.
    pub fn from_catalog_with_argv(
        cli: &AcpCli,
        model: &ResolvedModel,
        context_window: Option<u64>,
        extra_env: &[(String, String)],
        resolved_argv: Option<&[String]>,
    ) -> Result<Self, OpenError> {
        use std::collections::BTreeMap;
        let mut env: BTreeMap<String, pc::EnvVar> = BTreeMap::new();
        let inline = |name: &str, value: String| pc::EnvVar {
            name: name.to_string(),
            value: pc::EnvValue::Inline { value },
            visibility: pc::EnvVisibility::Process,
        };
        for (k, v) in cli.env {
            env.insert((*k).to_string(), inline(k, (*v).to_string()));
        }
        for (k, v) in extra_env {
            env.insert(k.clone(), inline(k, v.clone()));
        }
        let mut argv = resolved_argv
            .map(<[String]>::to_vec)
            .unwrap_or_else(|| cli.acquisition.local_argv());
        if argv.is_empty() || argv[0].trim().is_empty() {
            return Err(OpenError(
                "resolved ACP launch argv must not be empty".into(),
            ));
        }
        let mut session_config_options = BTreeMap::new();
        let mut session_mode = None;
        let mut session_working_directory = None;
        if let ResolvedModel::BackendOwned {
            model_selection,
            model,
            capability,
            session_configuration,
        } = model
        {
            session_configuration
                .validate_working_directory()
                .map_err(|reason| OpenError(format!("invalid ACP working directory: {reason}")))?;
            session_mode.clone_from(&session_configuration.mode);
            session_working_directory.clone_from(&session_configuration.working_directory);
            for (config_id, value) in &session_configuration.options {
                session_config_options.insert(config_id.clone(), value.clone());
            }
            // A retained managed projection cannot shadow the CLI-owned account,
            // endpoint, model, or home. Production supplies no extra env for this
            // mode; stripping catalog-known keys makes the boundary fail safe for
            // alternate resolvers and stale snapshots too.
            if let Some(delivery) = cli.model_delivery {
                for key in std::iter::once(delivery.base_url)
                    .chain(std::iter::once(delivery.model))
                    .chain(delivery.credential_env.iter().copied())
                    .chain(delivery.aliases.iter().copied())
                {
                    env.remove(key);
                }
            }
            if let Some(delivery) = cli.managed_provider_config {
                env.remove(delivery.config_env);
                if !delivery.provider_env.is_empty() {
                    env.remove(delivery.provider_env);
                }
            }
            for key in cli
                .config_home_env
                .into_iter()
                .chain(cli.config_home_aliases.iter().copied())
                .chain(cli.context_window_env)
            {
                env.remove(key);
            }
            match model_selection {
                BackendModelSelection::Default if !model.is_empty() => {
                    return Err(OpenError(
                        "backend_default_model_must_not_carry_an_exact_id".into(),
                    ));
                }
                BackendModelSelection::Default => {}
                BackendModelSelection::Exact if model.trim().is_empty() => {
                    return Err(OpenError("backend_exact_model_id_required".into()));
                }
                BackendModelSelection::Exact => match cli.backend_model_interface {
                    BackendModelInterface::ConfigOverride { flag, key } => {
                        argv.push(flag.to_string());
                        argv.push(format!("{key}={model:?}"));
                    }
                    BackendModelInterface::Flag { flag } => {
                        argv.push(flag.to_string());
                        argv.push(model.clone());
                    }
                    BackendModelInterface::SessionConfigOption { config_id } => {
                        match session_config_options.get(config_id) {
                            Some(value) if value != model => {
                                return Err(OpenError(format!(
                                    "backend model conflicts with ACP option `{config_id}`"
                                )));
                            }
                            Some(_) => {}
                            None => {
                                session_config_options.insert(config_id.to_string(), model.clone());
                            }
                        }
                    }
                    BackendModelInterface::Unsupported => {
                        return Err(OpenError(format!(
                            "backend_exact_model_unsupported: {}",
                            cli.id
                        )));
                    }
                },
            }
            return Ok(AcpLaunch {
                tool_narrowing_check: AcpLaunch::opaque_tool_narrowing,
                argv,
                env: env.into_values().collect(),
                identity: AcpLaunchIdentity::BackendOwned,
                session_model: None,
                session_mode,
                tool_aliases: Default::default(),
                session_config_options: session_config_options
                    .into_iter()
                    .map(
                        |(config_id, value)| awaken_protocol_acp::SessionConfigOptionSelection {
                            config_id,
                            value,
                        },
                    )
                    .collect(),
                session_working_directory,
                expected_capability: Some(capability.clone()),
                runtime_identity: None,
                instructions: crate::AcpInstructions::default(),
            });
        }

        let ResolvedModel::Managed {
            base_url,
            model,
            process_secret,
            credential_artifact,
            acp,
            provider_server_tools,
        } = model
        else {
            unreachable!("backend-owned launch returned above")
        };
        let d = cli.model_delivery.as_ref();
        if let Some(unsupported) = provider_server_tools
            .iter()
            .find(|tool| !cli.realizes_provider_server_tool(tool))
        {
            return Err(OpenError(format!(
                "provider_server_tool_unsupported: {} cannot realize {}",
                cli.id,
                unsupported.provider_kind()
            )));
        }
        let native_web_search = provider_server_tools.iter().any(|tool| {
            matches!(
                tool,
                awaken_runtime_contract::resolved::ProviderServerTool::OpenAiWebSearch
                    | awaken_runtime_contract::resolved::ProviderServerTool::DeepSeekResponsesWebSearch
            )
        });
        let (session_mode, session_config_options, expected_capability) =
            project_acp_session(cli.id, acp.as_ref());
        if let Some(profile) = acp.as_ref() {
            profile
                .session_configuration
                .validate_working_directory()
                .map_err(|reason| OpenError(format!("invalid ACP working directory: {reason}")))?;
        }
        let session_working_directory = acp
            .as_ref()
            .and_then(|profile| profile.session_configuration.working_directory.clone());
        let session_model = match cli.managed_model_interface {
            ManagedModelInterface::Environment => None,
            ManagedModelInterface::SessionModel if model.trim().is_empty() => {
                return Err(OpenError("managed_session_model_id_required".into()));
            }
            ManagedModelInterface::SessionModel => Some(model.clone()),
        };
        if process_secret.is_some() && !cli.managed_credential_delivery.allows_process_secret() {
            return Err(OpenError(format!(
                "credential_delivery_mismatch: {} requires a managed artifact",
                cli.id
            )));
        }
        if credential_artifact.is_some() && cli.managed_credential_delivery.allows_process_secret()
        {
            return Err(OpenError(format!(
                "credential_delivery_mismatch: {} requires a process secret",
                cli.id
            )));
        }
        if d.is_none() && credential_artifact.is_none() {
            return Err(OpenError(format!("credential_driver_required: {}", cli.id)));
        }
        let Some(d) = d else {
            return Ok(AcpLaunch {
                tool_narrowing_check: AcpLaunch::opaque_tool_narrowing,
                argv,
                env: env.into_values().collect(),
                identity: AcpLaunchIdentity::Managed,
                session_model,
                session_mode,
                tool_aliases: Default::default(),
                session_config_options,
                session_working_directory,
                expected_capability,
                runtime_identity: None,
                instructions: crate::AcpInstructions::default(),
            });
        };
        if !base_url.is_empty() {
            env.insert(d.base_url.to_string(), inline(d.base_url, base_url.clone()));
        }
        if !model.is_empty() {
            env.insert(d.model.to_string(), inline(d.model, model.clone()));
            for alias in d.aliases {
                env.insert((*alias).to_string(), inline(alias, model.clone()));
            }
        }
        if let Some(config) = cli.managed_provider_config {
            let rendered = provider_config::render_managed_provider_config(
                config,
                base_url,
                model,
                context_window,
                native_web_search,
            )?;
            let _ = &rendered.startup_file;
            env.insert(
                config.config_env.to_string(),
                inline(config.config_env, rendered.env_json),
            );
            if !config.provider_env.is_empty() {
                env.insert(
                    config.provider_env.to_string(),
                    inline(config.provider_env, config.provider_id.to_string()),
                );
            }
        }
        if let (Some(key), Some(window)) = (cli.context_window_env, context_window) {
            env.insert(key.to_string(), inline(key, window.to_string()));
        }
        // The typed secret goes last so no passthrough key can shadow it.
        if let Some(secret) = process_secret {
            let key = match secret.environment_variable() {
                Some(key) if d.supports_credential_env(key) => key,
                Some(key) => {
                    return Err(OpenError(format!(
                        "credential_environment_unsupported: {} does not accept {key}",
                        cli.id
                    )));
                }
                None => d.default_credential_env().ok_or_else(|| {
                    OpenError(format!(
                        "credential_environment_missing: {} has no process-secret environment",
                        cli.id
                    ))
                })?,
            };
            env.insert(
                key.to_string(),
                pc::EnvVar {
                    name: key.to_string(),
                    value: pc::EnvValue::Secret {
                        reference: secret.reference().to_string(),
                    },
                    visibility: pc::EnvVisibility::Process,
                },
            );
        }

        Ok(AcpLaunch {
            tool_narrowing_check: AcpLaunch::opaque_tool_narrowing,
            argv,
            env: env.into_values().collect(),
            identity: AcpLaunchIdentity::Managed,
            session_model,
            session_mode,
            tool_aliases: Default::default(),
            session_config_options,
            session_working_directory,
            expected_capability,
            runtime_identity: None,
            instructions: crate::AcpInstructions::default(),
        })
    }

    /// Project a unified semantic `reasoning_effort` (`low` / `medium` / `high` /
    /// `xhigh` / `max`) onto this CLI's declared `reasoning_effort_channel`
    /// without overriding an explicit session config option already supplied.
    pub fn project_reasoning_effort(&mut self, cli: &AcpCli, effort: &str) {
        let trimmed = effort.trim();
        if trimmed.is_empty() {
            return;
        }
        let Some(config_id) = cli.reasoning_effort_channel.option_id() else {
            return;
        };
        if self
            .session_config_options
            .iter()
            .any(|opt| opt.config_id == config_id)
        {
            return;
        }
        self.session_config_options
            .push(awaken_protocol_acp::SessionConfigOptionSelection {
                config_id: config_id.to_owned(),
                value: trimmed.to_owned(),
            });
    }

    /// Apply this CLI's declared unattended permission policy (`SessionMode` or
    /// `LaunchArgs`) without duplicating flags or overriding an explicit
    /// `session_mode` already selected by the caller.
    ///
    /// Default launches omit unattended bypasses so interactive Chat and
    /// approval-guarded runs pass through ACP `session/request_permission`;
    /// callers opt into unattended mode explicitly through this method.
    pub fn project_unattended_mode(&mut self, cli: &AcpCli) {
        match cli.unattended_permission_policy {
            awaken_acp_catalog::StaticUnattendedPermissionPolicy::SessionMode(mode_id) => {
                if self.session_mode.is_none() {
                    self.session_mode = Some(mode_id.to_owned());
                }
            }
            awaken_acp_catalog::StaticUnattendedPermissionPolicy::LaunchArgs(args) => {
                for flag in args {
                    if !self.argv.iter().any(|existing| existing == flag) {
                        self.argv.push((*flag).to_owned());
                    }
                }
            }
            awaken_acp_catalog::StaticUnattendedPermissionPolicy::None => {}
        }
    }

    /// Apply this CLI's declared unattended permission policy validated against
    /// a live [`awaken_acp_contract::NegotiatedAcpCapabilities`] profile when
    /// available.
    ///
    /// If the CLI uses `SessionMode` and the negotiated profile does not
    /// advertise that mode, this fails closed instead of silently falling back
    /// to an unverified posture.
    pub fn project_unattended_mode_with_capabilities(
        &mut self,
        cli: &AcpCli,
        negotiated: Option<&awaken_acp_contract::NegotiatedAcpCapabilities>,
    ) -> Result<(), OpenError> {
        if let awaken_acp_catalog::StaticUnattendedPermissionPolicy::SessionMode(mode_id) =
            cli.unattended_permission_policy
            && self.session_mode.is_none()
            && let Some(capabilities) = negotiated
            && !capabilities
                .modes
                .iter()
                .any(|mode| mode.native_id == mode_id)
        {
            return Err(OpenError(format!(
                "unattended_session_mode_unsupported: `{}` does not advertise mode `{mode_id}`",
                cli.id
            )));
        }
        self.project_unattended_mode(cli);
        Ok(())
    }
}

#[cfg(test)]
#[path = "acp_cli/tests.rs"]
mod tests;
