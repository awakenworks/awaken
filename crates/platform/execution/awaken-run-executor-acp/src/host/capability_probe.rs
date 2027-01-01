// @formal surface obligation=worker.acp_capability_is_detected_only_after_a_verified_handshake
// @formal reason: ACP capability is projected from a completed live probe.
//! Bounded Worker-side ACP capability negotiation and evidence fingerprinting.

use std::path::Path;
use std::process::Stdio;
use std::time::Duration;

use async_trait::async_trait;
use awaken_acp_contract::{
    AcpCapabilityHandshake, AcpCapabilityNegotiator, AcpCapabilityProbeConfig, AcpCommand,
    NegotiatedAcpCapabilities,
};
use awaken_agent_channel::{AgentChannel, SplitChannel};
use awaken_local_process::{LocalProcess, resolve_operator_launcher};
use awaken_provisioning_contract::{ProcessHandle, Signal};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EffectiveAcpCapabilityProfile {
    pub cli_id: String,
    pub cli_version: String,
    pub observed_at_unix_ms: u64,
    pub fingerprint: String,
    pub negotiated: NegotiatedAcpCapabilities,
    pub runtime_identity: Option<awaken_acp_contract::AcpExecutableIdentity>,
}

impl EffectiveAcpCapabilityProfile {
    #[must_use]
    pub fn verified(
        cli_id: impl Into<String>,
        cli_version: impl Into<String>,
        negotiated: NegotiatedAcpCapabilities,
        observed_at_unix_ms: u64,
    ) -> Self {
        let cli_id = cli_id.into();
        let cli_version = cli_version.into();
        let fingerprint =
            awaken_acp_contract::capability_fingerprint(&cli_id, &cli_version, &negotiated);
        Self {
            cli_id,
            cli_version,
            observed_at_unix_ms,
            fingerprint,
            negotiated,
            runtime_identity: None,
        }
    }
}

/// Production trusted-host capability probe. It inherits only PATH/HOME, sends
/// no prompt and kills/waits for the short-lived adapter after negotiation.
pub struct HostAcpCapabilityNegotiator {
    timeout: Duration,
    phase_timeout: Option<Duration>,
    handshake: std::sync::Arc<dyn AcpCapabilityHandshake>,
}

impl HostAcpCapabilityNegotiator {
    #[must_use]
    pub fn new(timeout: Duration, handshake: std::sync::Arc<dyn AcpCapabilityHandshake>) -> Self {
        Self {
            timeout,
            phase_timeout: None,
            handshake,
        }
    }

    #[must_use]
    pub fn with_phase_timeout(mut self, timeout: Duration) -> Self {
        self.phase_timeout = Some(timeout);
        self
    }
}

#[async_trait]
impl AcpCapabilityNegotiator for HostAcpCapabilityNegotiator {
    async fn negotiate_command(
        &self,
        launch: &AcpCommand,
        cwd: &Path,
        auth_method_id: Option<&str>,
    ) -> Result<NegotiatedAcpCapabilities, String> {
        if let Some(expected) = &launch.runtime {
            let cli = crate::acp_cli(&expected.cli_id).ok_or("ACP_RUNTIME_UNKNOWN")?;
            if super::inspect_host_runtime(cli, launch).await? != *expected {
                return Err("ACP_RUNTIME_CHANGED_DURING_PREPARATION".into());
            }
        }
        let argv = &launch.argv;
        let (program, args) = argv
            .split_first()
            .ok_or_else(|| "ACP capability probe requires a non-empty argv".to_string())?;
        let executable = resolve_operator_launcher(program)
            .map_err(|error| format!("resolve ACP capability probe `{program}`: {error}"))?;
        let mut command = tokio::process::Command::new(&executable);
        command
            .args(args)
            .current_dir(cwd)
            .env_clear()
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        super::npm_launch::inherit_host_environment(&mut command);
        command.envs(&launch.env);
        let mut child = LocalProcess::spawn(&mut command)
            .map_err(|error| format!("spawn ACP capability probe `{program}`: {error}"))?;
        let stdout = child
            .take_stdout()
            .ok_or_else(|| "ACP capability probe has no stdout".to_string())?;
        let stdin = child
            .take_stdin()
            .ok_or_else(|| "ACP capability probe has no stdin".to_string())?;
        let mut channel: Box<dyn AgentChannel> = Box::new(SplitChannel::new(stdout, stdin));
        let config = AcpCapabilityProbeConfig {
            session_cwd: Some(cwd.to_string_lossy().into_owned()),
            auth_method_id: auth_method_id.map(str::to_string),
            phase_timeout: self.phase_timeout,
        };
        let stderr = child.take_stderr();
        let negotiation = async {
            let negotiated = tokio::time::timeout(
                self.timeout,
                self.handshake.negotiate(channel.as_mut(), &config),
            )
            .await
            .map_err(|_| format!("ACP capability probe `{program}` timed out"))
            .and_then(|result| result);
            drop(channel);
            // Observe premature exit status BEFORE sending SIGKILL so a CLI
            // that exits immediately with empty stderr (e.g. exit 127 or auth
            // error) still surfaces its exit code instead of bare EOF.
            let premature_exit = if negotiated.is_err() {
                match tokio::time::timeout(Duration::from_millis(250), child.wait()).await {
                    Ok(Ok(status)) => Some(status),
                    _ => None,
                }
            } else {
                None
            };
            if premature_exit.is_none() {
                let _ = child.signal(Signal::Kill).await;
                let _ = tokio::time::timeout(Duration::from_secs(2), child.wait()).await;
            }
            (negotiated, premature_exit)
        };
        let reading = tokio::time::timeout(
            self.timeout.saturating_add(Duration::from_secs(2)),
            super::process_output::read_pipe(stderr),
        );
        let ((negotiated, premature_exit), stderr) = tokio::join!(negotiation, reading);
        negotiated.map_err(|error| {
            let exit_note = premature_exit.map(|status| match (status.code, status.signaled) {
                (Some(127), _) => {
                    format!("process `{program}` exited with code 127; executable not found")
                }
                (Some(code), _) => format!("process `{program}` exited with code {code}"),
                (None, true) => format!("process `{program}` terminated by signal"),
                (None, false) => format!("process `{program}` exited without status"),
            });
            let summary = stderr
                .ok()
                .and_then(Result::ok)
                .map(|bytes| super::diagnostic_summary(&String::from_utf8_lossy(&bytes)))
                .filter(|summary| !summary.is_empty());
            match (exit_note, summary) {
                (Some(exit), Some(summary)) => format!("{error} ({exit}); stderr: {summary}"),
                (Some(exit), None) => format!("{error} ({exit})"),
                (None, Some(summary)) => format!("{error}; stderr: {summary}"),
                (None, None) => error,
            }
        })
    }
}

#[cfg(test)]
mod tests {
    use awaken_acp_contract::{
        AcpSessionConfigChoice, AcpSessionConfigOptionDescriptor, AcpSessionModeDescriptor,
        capability_fingerprint,
    };

    use super::*;

    #[cfg(unix)]
    #[tokio::test]
    async fn capability_probe_refuses_paths_the_operator_launcher_cannot_execute() {
        use std::os::unix::fs::PermissionsExt;
        use std::sync::Arc;

        // C1 prepared argv points to a non-executable absolute file;
        // C2 relative argv names an executable in the probe cwd. Both cases
        // must fail resolution before spawning or negotiating. The local ACP
        // runtime E2E owns successful negotiation with valid prepared argv.
        struct UnexpectedHandshake;
        #[async_trait]
        impl AcpCapabilityHandshake for UnexpectedHandshake {
            async fn negotiate(
                &self,
                _channel: &mut dyn AgentChannel,
                _config: &AcpCapabilityProbeConfig,
            ) -> Result<NegotiatedAcpCapabilities, String> {
                panic!("an unresolved command must never negotiate")
            }
        }
        let directory = tempfile::tempdir().unwrap();
        let non_executable = directory.path().join("not-executable");
        std::fs::write(&non_executable, "#!/bin/sh\nexit 0\n").unwrap();
        std::fs::set_permissions(&non_executable, std::fs::Permissions::from_mode(0o644)).unwrap();
        let executable = directory.path().join("probe");
        std::fs::copy(&non_executable, &executable).unwrap();
        std::fs::set_permissions(&executable, std::fs::Permissions::from_mode(0o755)).unwrap();
        let negotiator =
            HostAcpCapabilityNegotiator::new(Duration::from_secs(5), Arc::new(UnexpectedHandshake));
        for program in [non_executable.to_str().unwrap(), "./probe"] {
            let error = negotiator
                .negotiate(&[program.into()], directory.path(), None)
                .await
                .unwrap_err();
            assert!(
                error.starts_with("resolve ACP capability probe"),
                "{program}: {error}"
            );
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn premature_eof_surfaces_host_child_exit_code_even_when_stderr_is_empty() {
        use std::os::unix::fs::PermissionsExt;
        use std::sync::Arc;

        struct EofHandshake;
        #[async_trait]
        impl AcpCapabilityHandshake for EofHandshake {
            async fn negotiate(
                &self,
                _channel: &mut dyn AgentChannel,
                _config: &AcpCapabilityProbeConfig,
            ) -> Result<NegotiatedAcpCapabilities, String> {
                Err("agent stream ended before turn end".into())
            }
        }

        let directory = tempfile::tempdir().unwrap();
        let script = directory.path().join("silent-fail-cli");
        std::fs::write(&script, "#!/bin/sh\nexit 127\n").unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();

        let negotiator =
            HostAcpCapabilityNegotiator::new(Duration::from_secs(5), Arc::new(EofHandshake));
        let error = negotiator
            .negotiate(
                &[script.to_string_lossy().into_owned()],
                directory.path(),
                None,
            )
            .await
            .unwrap_err();
        assert!(
            error.contains("agent stream ended before turn end"),
            "original EOF error preserved: {error}"
        );
        assert!(
            error.contains("exited with code 127; executable not found"),
            "exit code diagnostic surfaced even with empty stderr: {error}"
        );
    }

    fn capabilities() -> NegotiatedAcpCapabilities {
        NegotiatedAcpCapabilities {
            protocol_version: "1".into(),
            load_session: true,
            prompt_image: false,
            prompt_audio: false,
            prompt_embedded_context: true,
            mcp_http: true,
            mcp_sse: false,
            session_list: false,
            modes: vec![
                AcpSessionModeDescriptor {
                    native_id: "plan".into(),
                    name: "Plan".into(),
                    description: None,
                    current: false,
                },
                AcpSessionModeDescriptor {
                    native_id: "code".into(),
                    name: "Code".into(),
                    description: None,
                    current: true,
                },
            ],
            config_options: vec![AcpSessionConfigOptionDescriptor {
                native_id: "reasoning".into(),
                name: "Reasoning".into(),
                description: None,
                category: Some("thought_level".into()),
                current_value: "high".into(),
                choices: vec![
                    AcpSessionConfigChoice {
                        native_value: "high".into(),
                        name: "High".into(),
                        description: None,
                        group_id: None,
                        group_name: None,
                    },
                    AcpSessionConfigChoice {
                        native_value: "low".into(),
                        name: "Low".into(),
                        description: None,
                        group_id: None,
                        group_name: None,
                    },
                ],
            }],
        }
    }

    #[test]
    fn verified_capability_keeps_the_callers_observation_time_out_of_its_fingerprint() {
        // Causes: C1 the same verified CLI/version/capability evidence; C2
        // the Host observes it at two distinct instants. Effects: R1 C1+C2
        // retains each exact supplied observation time, while the capability
        // fingerprint stays equal. The profile cannot sample a second clock
        // and thereby disagree with the Host's published observation batch.
        let first = EffectiveAcpCapabilityProfile::verified("codex", "1.0", capabilities(), 1_000);
        let later = EffectiveAcpCapabilityProfile::verified("codex", "1.0", capabilities(), 2_000);
        assert_eq!(first.observed_at_unix_ms, 1_000, "R1 first");
        assert_eq!(later.observed_at_unix_ms, 2_000, "R1 later");
        assert_eq!(first.fingerprint, later.fingerprint, "R1 exact evidence");
    }

    #[test]
    fn fingerprint_is_order_independent_but_changes_with_effective_evidence() {
        // Cause graph:
        // C1 identical semantic evidence in another wire order -> E1 same hash.
        // C2 effective protocol evidence changes -> E2 different hash.
        //
        // Decision table:
        // F1 reorder modes/choices -> same fingerprint
        // F2 change route-derived current value -> same fingerprint
        // F3 change protocol version -> different fingerprint
        // F4 change CLI version      -> different fingerprint
        let original = capabilities();
        let fingerprint = capability_fingerprint("codex", "1.0", &original);

        let mut reordered = original.clone();
        reordered.modes.reverse();
        reordered.config_options[0].choices.reverse();
        assert_eq!(
            fingerprint,
            capability_fingerprint("codex", "1.0", &reordered),
            "F1"
        );

        let mut changed = original.clone();
        changed.config_options[0].current_value = "low".into();
        assert_eq!(
            fingerprint,
            capability_fingerprint("codex", "1.0", &changed),
            "F2"
        );
        changed.protocol_version = "2".into();
        assert_ne!(
            fingerprint,
            capability_fingerprint("codex", "1.0", &changed),
            "F3"
        );
        assert_ne!(
            fingerprint,
            capability_fingerprint("codex", "2.0", &original),
            "F4"
        );
    }
}
