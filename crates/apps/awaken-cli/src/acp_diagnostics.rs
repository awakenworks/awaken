// @formal surface exclude=secret_boundary
// @formal reason: Read-only ACP discovery and secret-free descriptor/schema diagnostics; never opens or materializes credentials.
// @formal owner crates/platform/execution/awaken-credential-materializer/src/credential_artifact.rs
//! Read-only discovery and prompt-free inspection of already prepared ACP agents.
use std::{collections::BTreeSet, path::Path, sync::Arc};

use awaken_acp_catalog::acp_cli;
use awaken_acp_contract::AcpHostObservation;
use awaken_run_executor_acp::host::{
    AcpHostDiscovery, DEFAULT_LOCAL_DISCOVERY_TIMEOUT, HostAcpAdapters, diagnostic_summary,
    discover_selected, prepared_host_command,
};

use crate::acp_local_credentials::credential_state_name;

/// Discover local programs without installing adapters or sending prompts.
pub async fn local_acp_diagnostics(json: bool) -> String {
    let discovery = AcpHostDiscovery::local(DEFAULT_LOCAL_DISCOVERY_TIMEOUT);
    render_diagnostics(&discover_selected(&discovery, None).await, json)
}

/// `--probe` uses an existing adapter and an owned temporary cwd. The configured
/// runtime directory is read only; no login or inference request is performed.
pub struct AcpDiagnosticReport {
    pub output: String,
    pub ready: bool,
}

pub async fn local_acp_diagnostics_with_options(
    json: bool,
    probe: bool,
    wrapper_root: &Path,
    selected: Option<&[String]>,
) -> Result<AcpDiagnosticReport, String> {
    let selected = selected.map(|ids| ids.iter().cloned().collect::<BTreeSet<_>>());
    if let Some(ids) = &selected
        && let Some(id) = ids.iter().find(|id| acp_cli(id).is_none())
    {
        return Err(format!("unknown ACP CLI {id}"));
    }
    let adapters = HostAcpAdapters::production(Arc::new(
        awaken_protocol_acp::ProtocolAcpCapabilityHandshake,
    ));
    let observations = discover_selected(adapters.discovery.as_ref(), selected.as_ref()).await;
    let mut rows = diagnostic_rows(&observations);
    if probe {
        let directory = tempfile::Builder::new()
            .prefix("acp-probe-")
            .tempdir()
            .map_err(|error| format!("create ACP diagnostic cwd: {error}"))?;
        for (observation, row) in observations.iter().zip(&mut rows) {
            let cli = acp_cli(&observation.cli_id).expect("discovery uses the canonical catalog");
            if !observation.detected() {
                row["probe"] = serde_json::json!({"state":"not_run", "reason":"cli_unavailable"});
                continue;
            }
            let started = awaken_time::mono::Stopwatch::start();
            let result = match prepared_host_command(cli, wrapper_root) {
                Ok(Some(mut command)) => {
                    match awaken_run_executor_acp::host::inspect_host_runtime(cli, &command).await {
                        Ok(runtime) => {
                            row["runtime"] = serde_json::json!(runtime);
                            command.runtime = Some(runtime);
                        }
                        Err(error) => {
                            row["probe"] = serde_json::json!({"state":"failed", "error":diagnostic_summary(&error)});
                            continue;
                        }
                    }
                    row["execution_source"] = serde_json::json!(if command.env.is_empty()
                        && matches!(
                            cli.acquisition,
                            awaken_acp_catalog::AcpAcquisition::PinnedNpmWrapper { .. }
                        ) {
                        "adapter_managed"
                    } else {
                        "host"
                    });
                    adapters
                        .negotiator
                        .negotiate_command(&command, directory.path(), cli.auth_method_id)
                        .await
                }
                Ok(None) => {
                    row["probe"] = serde_json::json!({"state":"not_prepared", "reason":"adapter_not_installed"});
                    continue;
                }
                Err(error) => Err(error),
            };
            row["probe"] = match result {
                Ok(negotiated) => {
                    serde_json::json!({"state":"verified", "elapsed_ms":started.elapsed().as_millis(), "capabilities":negotiated})
                }
                Err(error) => {
                    serde_json::json!({"state":"failed", "elapsed_ms":started.elapsed().as_millis(), "error":diagnostic_summary(&error)})
                }
            };
        }
    }
    let ready = !probe || rows.iter().all(|row| row["probe"]["state"] == "verified");
    let output = if json && probe {
        serde_json::to_string_pretty(&serde_json::json!({
            "acp":rows, "probe_ready":ready, "inference_checked":false
        }))
        .expect("ACP diagnostics serialize")
    } else {
        render_rows(&rows, json)
    };
    Ok(AcpDiagnosticReport { output, ready })
}

fn format_remediation(
    cli: &awaken_acp_catalog::AcpCli,
    observation: &AcpHostObservation,
) -> Option<String> {
    if observation.reason_code.as_deref() == Some("acp_version_unsupported") {
        let min = cli.discovery.minimum_version;
        let min_str = format!("{}.{}.{}", min.major, min.minor, min.patch);
        let detected = observation.version.as_deref().unwrap_or("unknown");
        return Some(match cli.discovery.npm_package {
            Some(pkg) => format!(
                "Detected {} ({detected}), but Awaken requires >= {min_str}. Upgrade via `npm i -g {pkg}@latest` and rerun `awaken doctor acp`.",
                cli.display_name
            ),
            None => format!(
                "Detected {} ({detected}), but Awaken requires >= {min_str}. Upgrade {} to >= {min_str} and rerun `awaken doctor acp`.",
                cli.display_name, cli.display_name
            ),
        });
    }
    cli.remediation(observation.reason_code.as_deref())
        .map(str::to_owned)
}

fn diagnostic_rows(observations: &[AcpHostObservation]) -> Vec<serde_json::Value> {
    let catalog_descriptors = awaken_acp_catalog::acp_backend_descriptors();
    observations
        .iter()
        .filter_map(|observation| {
            let cli = acp_cli(&observation.cli_id)?;
            let descriptor = catalog_descriptors
                .iter()
                .find(|entry| entry.identity().1 == observation.cli_id)
                .and_then(|entry| {
                    awaken_acp_catalog::acp_backend_descriptor(entry.identity().0)
                        .filter(|resolved| resolved == entry)
                });
            let artifact_schemas: Vec<serde_json::Value> = descriptor
                .iter()
                .flat_map(|entry| entry.auth_setup_guides.iter())
                .filter_map(|guide| guide.artifact_hint.as_ref())
                .map(|hint| {
                    serde_json::json!({
                        "codec": hint.codec,
                        "schema": awaken_credential_materializer::artifact_input_schema(hint.codec),
                    })
                })
                .collect();
            Some(serde_json::json!({
                "id":observation.cli_id, "name":observation.display_name,
                "supported":true, "detected":observation.detected(),
                "version":observation.version,
                "login_state":observation.credential_state.map(credential_state_name),
                "reason_code":observation.reason_code,
                "remediation":format_remediation(cli, observation),
                "descriptor":descriptor,
                "mcp_wire_tool_name_style":awaken_acp_catalog::mcp_wire_tool_name_style_for_backend(
                    &format!("acp:{}", observation.cli_id)
                ),
                "artifact_schemas":artifact_schemas,
            }))
        })
        .collect()
}

pub(crate) fn render_diagnostics(observations: &[AcpHostObservation], json: bool) -> String {
    render_rows(&diagnostic_rows(observations), json)
}

fn render_rows(rows: &[serde_json::Value], json: bool) -> String {
    if json {
        return serde_json::to_string_pretty(
            &serde_json::json!({"acp":rows, "inference_checked":false}),
        )
        .expect("ACP diagnostics serialize");
    }
    let mut output = String::from("Awaken ACP diagnostics\n\n");
    for row in rows {
        let status = if row["detected"] == true {
            row["login_state"].as_str().unwrap_or("probe_failed")
        } else {
            "not_detected"
        };
        output.push_str(&format!(
            "  {:<12} {:<16} {}\n",
            row["id"].as_str().unwrap_or("unknown"),
            status,
            row["version"].as_str().unwrap_or("-")
        ));
        if let Some(probe) = row.get("probe") {
            output.push_str(&format!(
                "    protocol: {}\n",
                probe["state"].as_str().unwrap_or("not_run")
            ));
            if let Some(error) = probe["error"].as_str() {
                output.push_str(&format!("    {error}\n"));
            }
        }
        if let Some(remediation) = row["remediation"].as_str() {
            output.push_str(&format!("    {remediation}\n"));
        }
    }
    output.push_str("\nInference has not been checked.\n");
    output
}

#[cfg(test)]
mod tests {
    use super::*;
    use awaken_acp_contract::AcpDetectionState;
    use awaken_credential_contract::CredentialObservationState;

    fn obs(
        cli_id: &str,
        version: Option<&str>,
        reason: Option<&str>,
        cred: Option<CredentialObservationState>,
    ) -> AcpHostObservation {
        AcpHostObservation {
            cli_id: cli_id.into(),
            display_name: acp_cli(cli_id).unwrap().display_name.into(),
            detection: if reason == Some("acp_version_unsupported") {
                AcpDetectionState::ProbeFailed
            } else {
                AcpDetectionState::Detected
            },
            version: version.map(str::to_owned),
            credential_state: cred,
            reason_code: reason.map(str::to_owned),
            capability_state: None,
            capability_fingerprint: None,
            capability_reason_code: None,
        }
    }

    #[test]
    fn acp_version_unsupported_remediation_names_detected_minimum_and_upgrade_path() {
        // Decision table for operator remediation formatting:
        // R1: version_unsupported + npm CLI -> names detected, min, and `npm i -g <pkg>@latest`
        // R2: version_unsupported + non-npm CLI -> names detected and min without npm command
        // R3: version_unsupported + missing version -> renders `unknown` cleanly
        // R4: login_required (`agy`) -> delegates to catalog remediation naming `agy login`
        // R5: login_available -> None
        let oc = acp_cli("opencode").unwrap();
        let r1 = format_remediation(
            oc,
            &obs(
                "opencode",
                Some("1.17.9"),
                Some("acp_version_unsupported"),
                None,
            ),
        )
        .expect("R1");
        assert!(r1.contains("1.17.9"), "R1 detected: {r1}");
        assert!(r1.contains("1.18.12"), "R1 min: {r1}");
        assert!(r1.contains("npm i -g opencode-ai@latest"), "R1 npm: {r1}");

        let hermes = acp_cli("hermes").unwrap();
        let r2 = format_remediation(
            hermes,
            &obs(
                "hermes",
                Some("Hermes Agent v0.9.0"),
                Some("acp_version_unsupported"),
                None,
            ),
        )
        .expect("R2");
        assert!(r2.contains("v0.9.0"), "R2 detected: {r2}");
        assert!(r2.contains("0.19.0"), "R2 min: {r2}");
        assert!(!r2.contains("npm i -g"), "R2 non-npm: {r2}");

        let r3 = format_remediation(
            oc,
            &obs("opencode", None, Some("acp_version_unsupported"), None),
        )
        .expect("R3");
        assert!(r3.contains("unknown"), "R3 missing version: {r3}");

        let agy = acp_cli("agy").unwrap();
        let r4 = format_remediation(
            agy,
            &obs(
                "agy",
                Some("1.6.7"),
                Some("acp_login_required"),
                Some(CredentialObservationState::LoginRequired),
            ),
        )
        .expect("R4");
        assert!(r4.contains("agy login"), "R4 agy login hint: {r4}");

        let r5 = format_remediation(
            agy,
            &obs(
                "agy",
                Some("1.6.7"),
                Some("acp_login_available"),
                Some(CredentialObservationState::Available),
            ),
        );
        assert!(r5.is_none(), "R5 available needs no remediation");
    }
}
