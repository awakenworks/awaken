// @formal surface requirement=runtime.permission.authority_never_widens
// @formal reason: The CLI assembly consumes the canonical workspace and hosted-runtime authorization
// @formal reason: profiles; this classification covers wiring, not a direct formal-proof claim.
//! `awaken` — product launcher, operator commands, and AllInOne startup.

use std::process::ExitCode;

#[global_allocator]
static GLOBAL: awaken_process_startup::MiMalloc = awaken_process_startup::MiMalloc;

use awaken_process_startup::ServiceRole;
use awaken_process_startup::config::{ConfigOverrides, ResolvedDeployment};
use awaken_process_startup::console::{self, Command};

fn main() -> ExitCode {
    awaken_process_startup::block_on_service(async_main)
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
        Command::Config { json, config_path } => {
            let deployment = ResolvedDeployment::load(
                ConfigOverrides {
                    config_path,
                    ..Default::default()
                },
                awaken_time::system_clock(),
            )?;
            println!("{}", deployment.report(json).trim_end());
            Ok(())
        }
        Command::Doctor { json, config_path } => {
            let deployment = ResolvedDeployment::load(
                ConfigOverrides {
                    config_path,
                    ..Default::default()
                },
                awaken_time::system_clock(),
            )?;
            let report = deployment.doctor_diagnostics(json).await;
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

fn print_json(value: &impl serde::Serialize, label: &str) -> Result<(), String> {
    println!(
        "{}",
        serde_json::to_string_pretty(value)
            .map_err(|error| format!("serialize {label}: {error}"))?
    );
    Ok(())
}
