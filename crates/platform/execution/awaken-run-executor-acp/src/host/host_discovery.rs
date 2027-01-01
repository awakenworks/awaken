// @formal surface obligation=worker.acp_capability_is_detected_only_after_a_verified_handshake
// @formal surface obligation=observation_reconcile.evidence_aba_has_fresh_fence
// @formal surface obligation=worker_credential.projected_binding_use_rechecks_after_probe
// @formal surface obligation=worker_credential.host_observation_projection_is_backend_scoped
// @formal reason: Discovers and refreshes ACP host observations. One checked discovery consumer binds
// @formal reason: reply identity to the requested catalog backend before the existing resolver cache,
// @formal reason: capability fallback or default catalog walk can project it. Foreign replies carry no
// @formal reason: borrowed evidence; paired TLC identity invariants and actual await-barrier/capability
// @formal reason: tables cross-check the boundary without proving process IO or Rust refinement.
//! Data-driven discovery of ACP agents installed on the trusted local host.
//!
//! The [`AcpCli`] catalog owns every command and classification
//! rule. This module owns the generic process mechanism and produces secret-free
//! observations; it never opens a provider's authentication files.

use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;

use crate::{AcpCli, AcpProbeCommand, AcpProbePredicate, AcpVersion, known_acp_clis};
use async_trait::async_trait;
use awaken_credential_contract::CredentialObservationState;
use tokio::process::Command;

use awaken_acp_contract::{AcpDetectionState, AcpHostObservation};

/// Raw, bounded output from the process-probe port.
#[derive(Debug, Clone, PartialEq, Eq)]
struct AcpProbeOutput {
    pub exit_code: Option<i32>,
    pub stdout: String,
    pub stderr: String,
}

impl AcpProbeOutput {
    fn success(&self) -> bool {
        self.exit_code == Some(0)
    }

    fn matches(&self, predicate: AcpProbePredicate) -> bool {
        match predicate {
            AcpProbePredicate::ExitSuccess => self.success(),
            AcpProbePredicate::ExitCode(code) => self.exit_code == Some(code),
            AcpProbePredicate::CombinedOutputContains(needle) => {
                let needle = needle.to_ascii_lowercase();
                self.stdout.to_ascii_lowercase().contains(&needle)
                    || self.stderr.to_ascii_lowercase().contains(&needle)
            }
            AcpProbePredicate::StdoutJsonBoolean { field, value } => {
                json_boolean_field(&self.stdout, field) == Some(value)
            }
        }
    }

    fn version(&self) -> Option<String> {
        self.stdout
            .lines()
            .chain(self.stderr.lines())
            .map(str::trim)
            .find(|line| !line.is_empty())
            .map(str::to_string)
    }
}

fn parse_semver_triple(input: &str) -> Option<AcpVersion> {
    awaken_acp_catalog::parse_version(input)
}

fn version_is_compatible(version: Option<&str>, minimum: AcpVersion) -> bool {
    minimum == AcpVersion::new(0, 0, 0)
        || version
            .and_then(parse_semver_triple)
            .is_some_and(|observed| observed >= minimum)
}

/// Read one top-level boolean from a probe's JSON object without introducing a
/// general JSON/value dependency into the Worker application boundary.
///
/// Probe descriptors name the exact field and accept only a literal boolean.
/// Strings and nested objects cannot accidentally satisfy the predicate.
fn json_boolean_field(input: &str, field: &str) -> Option<bool> {
    let bytes = input.as_bytes();
    let mut depth = 0_u32;
    let mut index = 0;
    while index < bytes.len() {
        match bytes[index] {
            b'{' => {
                depth = depth.checked_add(1)?;
                index += 1;
            }
            b'}' => {
                depth = depth.checked_sub(1)?;
                index += 1;
            }
            b'"' => {
                let (value, next) = json_string(input, index)?;
                index = next;
                if depth != 1 || value != field {
                    continue;
                }
                index = skip_ascii_whitespace(bytes, index);
                if bytes.get(index) != Some(&b':') {
                    continue;
                }
                index = skip_ascii_whitespace(bytes, index + 1);
                if bytes.get(index..index + 4) == Some(b"true") {
                    return Some(true);
                }
                if bytes.get(index..index + 5) == Some(b"false") {
                    return Some(false);
                }
            }
            _ => index += 1,
        }
    }
    None
}

fn json_string(input: &str, quote: usize) -> Option<(&str, usize)> {
    let bytes = input.as_bytes();
    let start = quote + 1;
    let mut index = start;
    while index < bytes.len() {
        match bytes[index] {
            b'\\' => index = index.checked_add(2)?,
            b'"' => return Some((&input[start..index], index + 1)),
            _ => index += 1,
        }
    }
    None
}

fn skip_ascii_whitespace(bytes: &[u8], mut index: usize) -> usize {
    while bytes
        .get(index)
        .is_some_and(|byte| byte.is_ascii_whitespace())
    {
        index += 1;
    }
    index
}

/// Failure of the host process mechanism, before profile classification.
#[derive(Debug, Clone, PartialEq, Eq)]
enum AcpProcessProbeError {
    ExecutableNotFound { executable: String },
    TimedOut { executable: String },
    SpawnFailed { executable: String },
}

impl std::fmt::Display for AcpProcessProbeError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let (kind, executable) = match self {
            Self::ExecutableNotFound { executable } => ("executable not found", executable),
            Self::TimedOut { executable } => ("probe timed out", executable),
            Self::SpawnFailed { executable } => ("probe spawn failed", executable),
        };
        write!(formatter, "{kind}: {executable}")
    }
}

impl std::error::Error for AcpProcessProbeError {}

/// Process I/O port for host discovery. Tests and alternative local runtimes
/// implement this port without changing classification behavior.
#[async_trait]
trait AcpProcessProbe: Send + Sync {
    async fn run(&self, command: AcpProbeCommand) -> Result<AcpProbeOutput, AcpProcessProbeError>;
}

/// Tokio adapter for the real local host. It uses the same PATH/HOME-only
/// context as trusted local launch, so a probe cannot bless credentials the
/// eventual ACP process would not receive.
struct TokioAcpProcessProbe {
    timeout: Duration,
}

impl TokioAcpProcessProbe {
    #[must_use]
    fn new(timeout: Duration) -> Self {
        Self { timeout }
    }
}

#[async_trait]
impl AcpProcessProbe for TokioAcpProcessProbe {
    #[expect(
        clippy::disallowed_methods,
        reason = "trusted host launch resolves only operator-owned executable locations"
    )]
    async fn run(&self, probe: AcpProbeCommand) -> Result<AcpProbeOutput, AcpProcessProbeError> {
        let argv = super::command::resolve(
            probe.executable,
            probe.args,
            std::env::var_os("PATH").as_deref(),
        )
        .map_err(|_| AcpProcessProbeError::ExecutableNotFound {
            executable: probe.executable.to_string(),
        })?
        .argv;
        let mut command = Command::new(&argv[0]);
        command
            .args(&argv[1..])
            .env_clear()
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        super::npm_launch::inherit_host_environment(&mut command);
        let output = super::process_output::output(&mut command, self.timeout)
            .await
            .map_err(|error| {
                if error.kind() == std::io::ErrorKind::TimedOut {
                    AcpProcessProbeError::TimedOut {
                        executable: probe.executable.to_string(),
                    }
                } else if error.kind() == std::io::ErrorKind::NotFound {
                    AcpProcessProbeError::ExecutableNotFound {
                        executable: probe.executable.to_string(),
                    }
                } else {
                    AcpProcessProbeError::SpawnFailed {
                        executable: probe.executable.to_string(),
                    }
                }
            })?;
        Ok(AcpProbeOutput {
            exit_code: output.exit_code,
            stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
            stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
        })
    }
}

/// Generic domain service over the catalog and process port.
pub struct AcpHostDiscovery {
    process: Arc<dyn AcpProcessProbe>,
}

/// Secret-free discovery port shared by Worker liveness and diagnostics.
#[async_trait]
pub trait AcpDiscovery: Send + Sync {
    async fn discover(&self, cli: &AcpCli) -> AcpHostObservation;

    async fn discover_all(&self) -> Vec<AcpHostObservation> {
        let mut observations = Vec::with_capacity(known_acp_clis().len());
        for cli in known_acp_clis() {
            observations.push(discover_scoped(self, cli).await);
        }
        observations
    }
}

/// Bind adapter evidence to the exact catalog request before any caller can
/// cache it, project credentials, or negotiate a backend capability. A failed
/// adapter contract carries no version/login/capability evidence across CLIs.
pub(super) async fn discover_scoped(
    discovery: &(impl AcpDiscovery + ?Sized),
    cli: &AcpCli,
) -> AcpHostObservation {
    let observed = discovery.discover(cli).await;
    if observed.cli_id != cli.id {
        return observation(
            cli,
            AcpDetectionState::ProbeFailed,
            "acp_discovery_backend_mismatch",
        );
    }
    observed
}

impl AcpHostDiscovery {
    /// Discover against the real trusted host with a per-command timeout.
    #[must_use]
    pub fn local(timeout: Duration) -> Self {
        Self {
            process: Arc::new(TokioAcpProcessProbe::new(timeout)),
        }
    }

    #[cfg(test)]
    fn with_process(process: Arc<dyn AcpProcessProbe>) -> Self {
        Self { process }
    }
}

#[async_trait]
impl AcpDiscovery for AcpHostDiscovery {
    async fn discover(&self, cli: &AcpCli) -> AcpHostObservation {
        let version = match self.process.run(cli.discovery.version).await {
            Err(AcpProcessProbeError::ExecutableNotFound { .. }) => {
                return observation(cli, AcpDetectionState::Missing, "acp_agent_missing");
            }
            Err(_) => {
                return observation(
                    cli,
                    AcpDetectionState::ProbeFailed,
                    "acp_version_probe_failed",
                );
            }
            Ok(output) if !output.success() => {
                return observation(
                    cli,
                    AcpDetectionState::ProbeFailed,
                    "acp_version_probe_failed",
                );
            }
            Ok(output) => output.version(),
        };
        if !version_is_compatible(version.as_deref(), cli.discovery.minimum_version) {
            return AcpHostObservation {
                cli_id: cli.id.to_string(),
                display_name: cli.display_name.to_string(),
                detection: AcpDetectionState::ProbeFailed,
                version,
                credential_state: None,
                reason_code: Some("acp_version_unsupported".to_string()),
                capability_state: None,
                capability_fingerprint: None,
                capability_reason_code: None,
            };
        }

        let login_output = match self.process.run(cli.discovery.login.command).await {
            Ok(output) => output,
            Err(_) => {
                return AcpHostObservation {
                    cli_id: cli.id.to_string(),
                    display_name: cli.display_name.to_string(),
                    detection: AcpDetectionState::Detected,
                    version,
                    credential_state: Some(CredentialObservationState::ProbeFailed),
                    reason_code: Some("acp_login_probe_failed".to_string()),
                    capability_state: None,
                    capability_fingerprint: None,
                    capability_reason_code: None,
                };
            }
        };
        let classified = cli
            .discovery
            .login
            .rules
            .iter()
            .find(|rule| login_output.matches(rule.predicate));
        AcpHostObservation {
            cli_id: cli.id.to_string(),
            display_name: cli.display_name.to_string(),
            detection: AcpDetectionState::Detected,
            version,
            credential_state: Some(
                classified
                    .map(|rule| rule.state)
                    .unwrap_or(CredentialObservationState::ProbeFailed),
            ),
            reason_code: Some(
                classified
                    .map(|rule| rule.reason_code)
                    .unwrap_or("acp_login_probe_unrecognized")
                    .to_string(),
            ),
            capability_state: None,
            capability_fingerprint: None,
            capability_reason_code: None,
        }
    }
}

fn observation(
    cli: &AcpCli,
    detection: AcpDetectionState,
    reason_code: &str,
) -> AcpHostObservation {
    AcpHostObservation {
        cli_id: cli.id.to_string(),
        display_name: cli.display_name.to_string(),
        detection,
        version: None,
        credential_state: None,
        reason_code: Some(reason_code.to_string()),
        capability_state: None,
        capability_fingerprint: None,
        capability_reason_code: None,
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::sync::Mutex;

    use super::*;
    use crate::acp_cli;

    #[derive(Default)]
    struct ScriptedProbe {
        outputs: Mutex<BTreeMap<Vec<String>, Result<AcpProbeOutput, AcpProcessProbeError>>>,
    }

    impl ScriptedProbe {
        fn with(self, argv: &[&str], output: Result<AcpProbeOutput, AcpProcessProbeError>) -> Self {
            self.outputs
                .lock()
                .unwrap()
                .insert(argv.iter().map(ToString::to_string).collect(), output);
            self
        }
    }

    #[async_trait]
    impl AcpProcessProbe for ScriptedProbe {
        async fn run(
            &self,
            command: AcpProbeCommand,
        ) -> Result<AcpProbeOutput, AcpProcessProbeError> {
            let argv: Vec<String> = std::iter::once(command.executable)
                .chain(command.args.iter().copied())
                .map(ToString::to_string)
                .collect();
            self.outputs
                .lock()
                .unwrap()
                .get(&argv)
                .cloned()
                .unwrap_or_else(|| {
                    Err(AcpProcessProbeError::ExecutableNotFound {
                        executable: command.executable.to_string(),
                    })
                })
        }
    }

    fn output(code: i32, stdout: &str, stderr: &str) -> AcpProbeOutput {
        AcpProbeOutput {
            exit_code: Some(code),
            stdout: stdout.to_string(),
            stderr: stderr.to_string(),
        }
    }

    #[test]
    fn json_boolean_probe_matches_only_the_named_top_level_literal() {
        // Cause graph:
        // C1 named top-level key + boolean literal -> E1 exact boolean.
        // C2 whitespace/order -> E2 same result.
        // C3 string/nested/other key/malformed input -> E3 no result.
        //
        // Decision table:
        // J1 top-level true          -> Some(true)
        // J2 top-level false/spaces  -> Some(false)
        // J3 value inside a string   -> None
        // J4 value in nested object  -> None
        // J5 malformed/non-boolean   -> None
        assert_eq!(
            json_boolean_field(r#"{"loggedIn":true,"other":false}"#, "loggedIn"),
            Some(true),
            "J1"
        );
        assert_eq!(
            json_boolean_field("{ \"other\": true, \"loggedIn\" : false }", "loggedIn"),
            Some(false),
            "J2"
        );
        assert_eq!(
            json_boolean_field(r#"{"message":"\"loggedIn\":true"}"#, "loggedIn"),
            None,
            "J3"
        );
        assert_eq!(
            json_boolean_field(r#"{"nested":{"loggedIn":true}}"#, "loggedIn"),
            None,
            "J4"
        );
        for input in [
            r#"{"loggedIn":"true"}"#,
            r#"{"loggedIn":null}"#,
            r#"{"loggedIn":tru}"#,
            "not-json",
        ] {
            assert_eq!(json_boolean_field(input, "loggedIn"), None, "J5 {input}");
        }
    }

    #[test]
    fn decorated_versions_are_compared_as_semver_triples() {
        // Decision table:
        // V1 exact minimum / decorated output -> accepted
        // V2 newer minor or major            -> accepted (forward compatible)
        // V3 older patch                     -> rejected
        // V4 absent/malformed/overflow       -> rejected
        let minimum = AcpVersion::new(1, 18, 12);
        for version in [
            "1.18.12",
            "opencode 1.18.12",
            "OpenCode v1.19.0 (build 7)",
            "OpenCode 2.0.0",
        ] {
            assert!(
                version_is_compatible(Some(version), minimum),
                "V1/V2 {version}"
            );
        }
        assert!(
            !version_is_compatible(Some("opencode 1.18.11"), minimum),
            "V3"
        );
        for version in [
            None,
            Some("opencode unknown"),
            Some("opencode 1.18"),
            Some("18446744073709551616.18.12"),
        ] {
            assert!(!version_is_compatible(version, minimum), "V4 {version:?}");
        }
        assert!(
            version_is_compatible(None, AcpVersion::new(0, 0, 0)),
            "test-only catalog rows may explicitly disable the version floor"
        );
    }

    #[tokio::test]
    async fn profile_rules_classify_login_without_cli_id_branches() {
        // Cause graph:
        // CLI/version evidence ──> Detected ──> ordered profile rules
        // missing evidence       ──> Missing       ├─ match -> exact state
        // broken evidence        ──> ProbeFailed  └─ none  -> ProbeFailed
        //
        // Decision table (representative catalog mechanisms):
        // D1 Codex marker      -> Available
        // D2 Claude JSON false -> LoginRequired
        // D3 Gemini exit 41    -> LoginRequired
        // D4 OpenCode 0 creds  -> LoginRequired
        let probe = ScriptedProbe::default()
            .with(
                &["codex", "--version"],
                Ok(output(0, "codex-cli 0.146.0", "")),
            )
            .with(
                &["codex", "login", "status"],
                Ok(output(0, "Logged in using ChatGPT", "")),
            )
            .with(
                &["claude", "--version"],
                Ok(output(0, "2.1.221 (Claude Code)", "")),
            )
            .with(
                &["claude", "auth", "status", "--json"],
                Ok(output(1, r#"{"loggedIn":false}"#, "")),
            )
            .with(&["gemini", "--version"], Ok(output(0, "0.53.1", "")))
            .with(&["gemini", "--list-sessions"], Ok(output(41, "", "auth")))
            .with(&["opencode", "--version"], Ok(output(0, "1.18.12", "")))
            .with(
                &["opencode", "auth", "list"],
                Ok(output(0, "0 credentials", "")),
            );
        let observations = AcpHostDiscovery::with_process(Arc::new(probe))
            .discover_all()
            .await;
        let state = |id: &str| {
            observations
                .iter()
                .find(|observation| observation.cli_id == id)
                .and_then(|observation| observation.credential_state)
        };
        assert_eq!(state("codex"), Some(CredentialObservationState::Available));
        for id in ["claude", "gemini", "opencode"] {
            assert_eq!(
                state(id),
                Some(CredentialObservationState::LoginRequired),
                "{id}"
            );
        }
    }

    #[tokio::test]
    async fn missing_broken_and_unrecognized_evidence_fail_closed() {
        // Decision table:
        // D1 missing CLI          -> Missing/no credential state
        // D2 nonzero version      -> ProbeFailed/no credential state
        // D3 unrecognized login   -> Detected/ProbeFailed
        let missing = AcpHostDiscovery::with_process(Arc::new(ScriptedProbe::default()))
            .discover(acp_cli("codex").unwrap())
            .await;
        assert_eq!(missing.detection, AcpDetectionState::Missing, "D1");
        assert_eq!(missing.credential_state, None, "D1");

        let broken_probe =
            ScriptedProbe::default().with(&["gemini", "--version"], Ok(output(2, "", "broken")));
        let broken = AcpHostDiscovery::with_process(Arc::new(broken_probe))
            .discover(acp_cli("gemini").unwrap())
            .await;
        assert_eq!(broken.detection, AcpDetectionState::ProbeFailed, "D2");
        assert_eq!(broken.credential_state, None, "D2");

        let unknown_probe = ScriptedProbe::default()
            .with(&["gemini", "--version"], Ok(output(0, "gemini 0.53.1", "")))
            .with(
                &["gemini", "--list-sessions"],
                Ok(output(9, "", "unexpected")),
            );
        let unknown = AcpHostDiscovery::with_process(Arc::new(unknown_probe))
            .discover(acp_cli("gemini").unwrap())
            .await;
        assert_eq!(unknown.detection, AcpDetectionState::Detected, "D3");
        assert_eq!(
            unknown.credential_state,
            Some(CredentialObservationState::ProbeFailed),
            "D3"
        );
    }

    #[tokio::test]
    async fn outdated_or_unparseable_versions_fail_before_login_probe() {
        // The probe intentionally contains no login response. Reaching the
        // login probe would therefore change this result to Detected, proving
        // the version floor is enforced before capability/login publication.
        for (raw, case) in [
            ("opencode 1.18.11", "old"),
            ("development build", "unknown"),
        ] {
            let probe =
                ScriptedProbe::default().with(&["opencode", "--version"], Ok(output(0, raw, "")));
            let observed = AcpHostDiscovery::with_process(Arc::new(probe))
                .discover(acp_cli("opencode").unwrap())
                .await;
            assert_eq!(observed.detection, AcpDetectionState::ProbeFailed, "{case}");
            assert_eq!(observed.version.as_deref(), Some(raw), "{case}");
            assert_eq!(
                observed.reason_code.as_deref(),
                Some("acp_version_unsupported"),
                "{case}"
            );
            assert_eq!(observed.credential_state, None, "{case}");
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn local_process_probe_is_bounded_and_uses_the_launch_environment() {
        // Mechanism decision table:
        // D1 exits in time -> bounded stdout/status
        // D2 missing       -> ExecutableNotFound
        // D3 exceeds bound -> TimedOut
        // The shell also proves Cargo's ambient env is cleared while HOME remains.
        // Successful process startup is not a timing assertion. Give the host a
        // production-like budget so scheduler/load variance cannot turn valid
        // environment evidence into a false timeout.
        let ordinary_probe = TokioAcpProcessProbe::new(Duration::from_secs(2));
        let output = ordinary_probe
            .run(AcpProbeCommand {
                executable: "/bin/sh",
                args: &["-c", "test -n \"$HOME\" && test -n \"$PATH\" && env"],
            })
            .await
            .expect("D1");
        assert_eq!(output.exit_code, Some(0), "D1");
        assert!(output.stdout.contains("HOME="), "D1");
        assert!(output.stdout.contains("PATH="), "D1");
        assert!(!output.stdout.contains("CARGO_"), "D1");

        assert!(matches!(
            ordinary_probe
                .run(AcpProbeCommand {
                    executable: "/definitely/missing/awaken-acp-probe",
                    args: &[],
                })
                .await,
            Err(AcpProcessProbeError::ExecutableNotFound { .. })
        ));
        // Timeout behavior is a separate deterministic case: `exec` makes the
        // shell and sleeper one kill-on-drop process instead of leaving a child
        // that can retain the captured output pipes.
        let bounded_probe = TokioAcpProcessProbe::new(Duration::from_millis(25));
        assert!(matches!(
            bounded_probe
                .run(AcpProbeCommand {
                    executable: "/bin/sh",
                    args: &["-c", "exec sleep 10"],
                })
                .await,
            Err(AcpProcessProbeError::TimedOut { .. })
        ));
    }

    #[tokio::test]
    async fn agy_login_probe_classifies_all_auth_and_signed_out_partitions() {
        // Equivalence partitioning for `agy` login probe output:
        // P1: exit 0 -> Available (`acp_login_available`)
        // P2: non-zero + "not signed in" (macOS agy 1.6.7 actual stderr) -> LoginRequired
        // P3: non-zero + "not logged in" / "login required" / "unauthenticated" -> LoginRequired
        // P4: non-zero + unrecognized crash stderr -> ProbeFailed (`acp_login_probe_unrecognized`)
        let agy = acp_cli("agy").unwrap();
        let cases = [
            (
                "P1 signed in",
                Some(0),
                "models list ok",
                "",
                CredentialObservationState::Available,
                "acp_login_available",
            ),
            (
                "P2a macOS please sign in (agy 1.6.7 real output)",
                Some(1),
                "Fetching available models...\n",
                "Error: Please sign in to view available models. Launch the CLI without arguments to sign in.",
                CredentialObservationState::LoginRequired,
                "acp_login_required",
            ),
            (
                "P2b macOS not signed in",
                Some(1),
                "",
                "Error: not signed in; run 'agy login' to sign in",
                CredentialObservationState::LoginRequired,
                "acp_login_required",
            ),
            (
                "P3a not logged in",
                Some(1),
                "",
                "not logged in",
                CredentialObservationState::LoginRequired,
                "acp_login_required",
            ),
            (
                "P3b login required",
                Some(1),
                "login required",
                "",
                CredentialObservationState::LoginRequired,
                "acp_login_required",
            ),
            (
                "P3c unauthenticated",
                Some(1),
                "",
                "UNAUTHENTICATED: token expired",
                CredentialObservationState::LoginRequired,
                "acp_login_required",
            ),
            (
                "P4 unrecognized error",
                Some(1),
                "",
                "fatal: unexpected transport panic",
                CredentialObservationState::ProbeFailed,
                "acp_login_probe_unrecognized",
            ),
        ];
        for (label, code, stdout, stderr, want_state, want_reason) in cases {
            let probe = AcpHostDiscovery::with_process(Arc::new(
                ScriptedProbe::default()
                    .with(
                        &["agy", "--version"],
                        Ok(AcpProbeOutput {
                            exit_code: Some(0),
                            stdout: "1.6.7\n".into(),
                            stderr: String::new(),
                        }),
                    )
                    .with(
                        &["agy", "models"],
                        Ok(AcpProbeOutput {
                            exit_code: code,
                            stdout: stdout.into(),
                            stderr: stderr.into(),
                        }),
                    ),
            ));
            let observed = probe.discover(agy).await;
            assert_eq!(observed.detection, AcpDetectionState::Detected, "{label}");
            assert_eq!(observed.credential_state, Some(want_state), "{label}");
            assert_eq!(
                observed.reason_code.as_deref(),
                Some(want_reason),
                "{label}"
            );
        }
    }
}
