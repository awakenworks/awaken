// @formal surface requirement=runtime.permission.authority_never_widens
// @formal reason: The CLI assembly consumes the canonical workspace and hosted-runtime authorization
// @formal reason: profiles; this classification covers wiring, not a direct formal-proof claim.
//! `awaken` — product launcher, operator commands, AllInOne startup, and
//! embedded multi-call `__sandbox` role dispatch.

use std::process::ExitCode;

#[global_allocator]
static GLOBAL: awaken_process_startup::MiMalloc = awaken_process_startup::MiMalloc;

use awaken_process_startup::ServiceRole;
use awaken_process_startup::config::{ConfigOverrides, ResolvedDeployment, SandboxDoctorCheck};
use awaken_process_startup::console::{self, Command};

fn main() -> ExitCode {
    // CRITICAL: intercept embedded multi-call sandbox dispatch BEFORE building
    // any Tokio runtime so sync roles and Linux single-threaded pre-exec
    // contexts stay strictly single-threaded.
    let mut raw_args = std::env::args();
    let argv0 = raw_args.next();
    let rest: Vec<String> = raw_args.collect();
    if let Some(sandbox_args) = embedded_sandbox_args(argv0.as_deref(), &rest) {
        return awaken_sandbox::run_sandbox_cli(sandbox_args, awaken_time::system_clock());
    }
    awaken_process_startup::block_on_service(async_main)
}

/// Detect whether this process invocation targets the embedded multi-call
/// sandbox dispatcher:
/// - `awaken __sandbox <role> [args...]` -> `Some(&args[1..])`
/// - `awaken-sandbox <role> [args...]` (symlink/copy basename) -> `Some(args)`
fn embedded_sandbox_args<'a>(argv0: Option<&str>, args: &'a [String]) -> Option<&'a [String]> {
    if args.first().map(String::as_str) == Some(awaken_local_process::EMBEDDED_SANDBOX_ARG) {
        return Some(&args[1..]);
    }
    if argv0.is_some_and(is_sandbox_binary_name) {
        return Some(args);
    }
    None
}

fn is_sandbox_binary_name(argv0: &str) -> bool {
    let file_name = argv0.rsplit(['/', '\\']).next().unwrap_or(argv0);
    let stem = file_name
        .strip_suffix(".exe")
        .or_else(|| file_name.strip_suffix(".EXE"))
        .unwrap_or(file_name);
    stem.eq_ignore_ascii_case("awaken-sandbox")
}

async fn async_main() -> ExitCode {
    let command = match console::parse_args(std::env::args().skip(1)) {
        Ok(command) => command,
        Err(error) => {
            eprintln!("awaken: {error}\n");
            console::print_help();
            return ExitCode::FAILURE;
        }
    };

    match run(command).await {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("awaken: {error}");
            ExitCode::FAILURE
        }
    }
}

async fn run(command: Command) -> Result<(), String> {
    match command {
        Command::Console(args) => {
            awaken_process_startup::local_console::open(args, awaken_time::system_clock()).await
        }
        Command::Help => {
            console::print_help();
            Ok(())
        }
        Command::Version => {
            println!("awaken {}", env!("CARGO_PKG_VERSION"));
            Ok(())
        }
        Command::Config {
            json,
            config_path,
            sandbox,
            workdir,
            container_image,
        } => {
            let deployment = ResolvedDeployment::load(
                ConfigOverrides {
                    config_path,
                    sandbox_tier: sandbox,
                    sandbox_workdir: workdir,
                    container_image,
                    ..Default::default()
                },
                awaken_time::system_clock(),
            )?;
            println!("{}", deployment.report(json).trim_end());
            Ok(())
        }
        Command::Doctor {
            json,
            config_path,
            sandbox,
            workdir,
            container_image,
        } => {
            let deployment = ResolvedDeployment::load(
                ConfigOverrides {
                    config_path,
                    sandbox_tier: sandbox,
                    sandbox_workdir: workdir,
                    container_image,
                    ..Default::default()
                },
                awaken_time::system_clock(),
            )?;
            let sandbox_check = probe_sandbox_doctor(&deployment).await;
            let report = deployment
                .doctor_diagnostics_with_sandbox(json, Some(sandbox_check))
                .await;
            println!("{}", report.output.trim_end());
            if report.ready {
                Ok(())
            } else {
                Err("deployment readiness checks failed".into())
            }
        }
        Command::DoctorAcp {
            json,
            probe,
            config_path,
        } => {
            let report = if probe || config_path.is_some() {
                let deployment = ResolvedDeployment::load(
                    ConfigOverrides {
                        config_path,
                        ..Default::default()
                    },
                    awaken_time::system_clock(),
                )?;
                let report = awaken_cli::local_acp_diagnostics_with_options(
                    json,
                    probe,
                    &deployment.data_dir.join("acp-wrappers"),
                    deployment.configured_acp_clis.as_deref(),
                )
                .await?;
                println!("{}", report.output.trim_end());
                return if report.ready {
                    Ok(())
                } else {
                    Err("ACP protocol readiness probe failed".into())
                };
            } else {
                awaken_cli::local_acp_diagnostics(json).await
            };
            println!("{}", report.trim_end());
            Ok(())
        }
        Command::DatabaseMigrate(args) => {
            awaken_process_startup::migrate_service_with_request(args).await
        }
        Command::Data(args) => {
            let output =
                awaken_process_startup::local_data_ops::run(args, awaken_time::system_clock())
                    .await?;
            println!("{output}");
            Ok(())
        }
        Command::ControlIamProfile => print_json(
            &awaken_control::workspace_authorization_profile(),
            "Workspace IAM profile",
        ),
        Command::ControlIamRuntimeProfile => print_json(
            &awaken_control::hosted_runtime_authorization_profile(),
            "Hosted Runtime IAM profile",
        ),
        Command::ControlHostedRuntimeRouteProfile => print_json(
            &awaken_control::hosted_runtime_route_profile(
                std::num::NonZeroU64::new(
                    awaken_coordinator::application_access::APPLICATION_ACCESS_MAX_TTL_SECONDS,
                )
                .expect("Coordinator application-access maximum TTL must remain positive"),
            ),
            "Hosted Runtime route profile",
        ),
        Command::AllInOne(args) => awaken_cli::run_all_in_one(args).await,
        Command::Control(args) => {
            awaken_process_startup::run_service(args, ServiceRole::Control).await
        }
        Command::Coordinator(args) => {
            awaken_process_startup::run_service(args, ServiceRole::Coordinator).await
        }
    }
}

async fn probe_sandbox_doctor(deployment: &ResolvedDeployment) -> SandboxDoctorCheck {
    use awaken_deployment_config::SandboxTier;
    let tier = deployment.runtime.sandbox_tier;
    let workdir = deployment.runtime.sandbox.workdir.clone();
    let base = awaken_deployment_config::session_sandbox_base(&deployment.runtime);
    match tier {
        SandboxTier::Local => {
            let mut detail =
                "sandbox isolation explicitly disabled (local unsandboxed execution)".to_owned();
            if let Some(dir) = &workdir {
                detail.push_str(&format!("; workdir={}", dir.display()));
            }
            SandboxDoctorCheck {
                ready: true,
                status: "disabled",
                tier: tier.as_str(),
                isolated: false,
                companion_mode: None,
                container_hand_bin: None,
                workdir,
                detail,
            }
        }
        SandboxTier::Namespace => {
            let backend = match awaken_execution_composition::local_tier_readiness(tier, &base) {
                Some(probe) => probe.probe_ready().await,
                None => Ok(()),
            };
            let companion = awaken_execution_composition::probe_namespace_companion().await;
            match (backend, companion) {
                (Ok(()), Ok(companion)) => {
                    let mode = if companion.is_embedded() {
                        "embedded_self_reexec"
                    } else {
                        "external_companion"
                    };
                    let mut detail = format!(
                        "OS-native namespace isolation ready (companion={mode}, binary={})",
                        companion.program().display()
                    );
                    if let Some(dir) = &workdir {
                        detail.push_str(&format!("; workdir={}", dir.display()));
                    }
                    SandboxDoctorCheck {
                        ready: true,
                        status: "ready",
                        tier: tier.as_str(),
                        isolated: true,
                        companion_mode: Some(mode.to_owned()),
                        container_hand_bin: None,
                        workdir,
                        detail,
                    }
                }
                (Err(error), _) => SandboxDoctorCheck {
                    ready: false,
                    status: "blocked",
                    tier: tier.as_str(),
                    isolated: true,
                    companion_mode: None,
                    container_hand_bin: None,
                    workdir,
                    detail: format!(
                        "OS-native namespace sandbox unavailable: {error} \
                         (install bwrap on Linux, use macOS Seatbelt, or pass --no-sandbox / --sandbox docker|podman|k8s)"
                    ),
                },
                (Ok(()), Err(error)) => SandboxDoctorCheck {
                    ready: false,
                    status: "blocked",
                    tier: tier.as_str(),
                    isolated: true,
                    companion_mode: None,
                    container_hand_bin: None,
                    workdir,
                    detail: format!("namespace hand companion check failed: {error}"),
                },
            }
        }
        SandboxTier::Docker | SandboxTier::Podman | SandboxTier::K8s => {
            let compiled = (tier == SandboxTier::Docker && cfg!(feature = "container-docker"))
                || (tier == SandboxTier::Podman && cfg!(feature = "container-podman"))
                || (tier == SandboxTier::K8s && cfg!(feature = "container-k8s"));
            let hand_bin = deployment.runtime.sandbox.container_hand_bin.clone();
            if !compiled {
                return SandboxDoctorCheck {
                    ready: false,
                    status: "blocked",
                    tier: tier.as_str(),
                    isolated: true,
                    companion_mode: Some("container_image".to_owned()),
                    container_hand_bin: Some(hand_bin),
                    workdir: None,
                    detail: format!(
                        "container tier {} requires building with feature container-{}",
                        tier.as_str(),
                        tier.as_str()
                    ),
                };
            }
            let image = deployment
                .runtime
                .container_image
                .as_deref()
                .filter(|value| !value.trim().is_empty());
            let Some(image) = image else {
                return SandboxDoctorCheck {
                    ready: false,
                    status: "blocked",
                    tier: tier.as_str(),
                    isolated: true,
                    companion_mode: Some("container_image".to_owned()),
                    container_hand_bin: Some(hand_bin),
                    workdir: None,
                    detail: format!(
                        "container tier {} requires --container-image / AWAKEN_CONTAINER_IMAGE (or container_image in config.toml)",
                        tier.as_str()
                    ),
                };
            };
            let live_check = awaken_execution_composition::probe_container_tier_readiness(
                tier,
                &deployment.runtime.sandbox,
            )
            .await;
            match live_check {
                Ok(()) => SandboxDoctorCheck {
                    ready: true,
                    status: "ready",
                    tier: tier.as_str(),
                    isolated: true,
                    companion_mode: Some("container_image".to_owned()),
                    container_hand_bin: Some(hand_bin.clone()),
                    workdir: None,
                    detail: format!(
                        "container tier {} reachable and configured (image={image}, container_hand_bin={hand_bin})",
                        tier.as_str()
                    ),
                },
                Err(error) => SandboxDoctorCheck {
                    ready: false,
                    status: "blocked",
                    tier: tier.as_str(),
                    isolated: true,
                    companion_mode: Some("container_image".to_owned()),
                    container_hand_bin: Some(hand_bin),
                    workdir: None,
                    detail: format!(
                        "container tier {} is configured (image={image}) but backend is unreachable: {error} \
                         (start the {} daemon/engine, or pass --no-sandbox for unsandboxed local execution)",
                        tier.as_str(),
                        tier.as_str()
                    ),
                },
            }
        }
    }
}

fn print_json(value: &impl serde::Serialize, label: &str) -> Result<(), String> {
    println!(
        "{}",
        serde_json::to_string_pretty(value)
            .map_err(|error| format!("serialize {label}: {error}"))?
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn embedded_sandbox_dispatch_matches_flag_and_argv0_stem_across_platforms() {
        let args = vec!["__sandbox".into(), "hand".into(), "--check".into()];
        assert_eq!(
            embedded_sandbox_args(Some("/usr/local/bin/awaken"), &args),
            Some(&args[1..])
        );
        assert_eq!(
            embedded_sandbox_args(Some(r"C:\Awaken\awaken.exe"), &args),
            Some(&args[1..])
        );

        let direct = vec!["hand".into(), "--check".into()];
        assert_eq!(
            embedded_sandbox_args(Some("/opt/awaken/awaken-sandbox"), &direct),
            Some(direct.as_slice())
        );
        assert_eq!(
            embedded_sandbox_args(Some(r"C:\Awaken\awaken-sandbox.exe"), &direct),
            Some(direct.as_slice())
        );

        let normal = vec!["all-in-one".into(), "--no-sandbox".into()];
        assert_eq!(
            embedded_sandbox_args(Some("/usr/local/bin/awaken"), &normal),
            None
        );
    }

    #[tokio::test]
    async fn probe_sandbox_doctor_blocks_missing_image_and_unreachable_container_daemon() {
        // Cause/effect decision table for `probe_sandbox_doctor` on container tiers:
        // R1: container tier + missing container_image -> ready=false, status="blocked"
        // R2: podman tier + image configured + unreachable podman binary -> ready=false,
        //     status="blocked", detail names unreachable + `--no-sandbox` remediation
        let dir = tempfile::tempdir().unwrap();
        let mut deployment = awaken_process_startup::config::local_test_deployment_at(
            dir.path().to_path_buf(),
            awaken_time::system_clock(),
        );
        deployment.runtime.sandbox_tier = awaken_deployment_config::SandboxTier::Podman;
        deployment.runtime.container_image = None;
        let r1 = probe_sandbox_doctor(&deployment).await;
        assert!(!r1.ready, "R1 missing image must block");
        assert_eq!(r1.status, "blocked");
        assert!(r1.detail.contains("--container-image"), "{}", r1.detail);

        #[cfg(feature = "container-podman")]
        {
            deployment.runtime.container_image = Some("awaken-sandbox:local".into());
            deployment.runtime.sandbox.podman_bin =
                "/definitely/missing/awaken-doctor-podman".into();
            let r2 = probe_sandbox_doctor(&deployment).await;
            assert!(!r2.ready, "R2 unreachable daemon must block");
            assert_eq!(r2.status, "blocked");
            assert!(r2.detail.contains("unreachable"), "{}", r2.detail);
            assert!(r2.detail.contains("--no-sandbox"), "{}", r2.detail);
        }
    }
}
