use std::path::PathBuf;
use std::process::ExitCode;

#[global_allocator]
static GLOBAL: awaken_service_lifecycle::MiMalloc = awaken_service_lifecycle::MiMalloc;

fn main() -> ExitCode {
    awaken_service_lifecycle::block_on_service(|| async {
        match run().await {
            Ok(()) => ExitCode::SUCCESS,
            Err(error) => {
                eprintln!("awaken-worker: {error}");
                ExitCode::FAILURE
            }
        }
    })
}

#[derive(Debug, PartialEq, Eq)]
enum WorkerCliAction {
    Help,
    Run {
        config: PathBuf,
        server: Option<String>,
    },
}

fn parse_worker_args(mut args: impl Iterator<Item = String>) -> Result<WorkerCliAction, String> {
    let mut server = None;
    let mut config = None;
    while let Some(argument) = args.next() {
        match argument.as_str() {
            "--server" => {
                let value = args
                    .next()
                    .filter(|v| !v.is_empty())
                    .ok_or_else(|| "--server requires a URL".to_owned())?;
                server = Some(value);
            }
            "--config" => {
                let value = args
                    .next()
                    .filter(|v| !v.is_empty())
                    .ok_or_else(|| "--config requires a PATH".to_owned())?;
                config = Some(PathBuf::from(value));
            }
            "--help" | "-h" => return Ok(WorkerCliAction::Help),
            value if value.starts_with("--server=") => {
                let url = &value[9..];
                if url.is_empty() {
                    return Err("--server requires a URL".to_owned());
                }
                server = Some(url.to_owned());
            }
            value if value.starts_with("--config=") => {
                let path = &value[9..];
                if path.is_empty() {
                    return Err("--config requires a PATH".to_owned());
                }
                config = Some(PathBuf::from(path));
            }
            other => return Err(format!("unexpected argument {other:?}")),
        }
    }
    let config = config.ok_or_else(|| "--config PATH is required".to_owned())?;
    Ok(WorkerCliAction::Run { config, server })
}

struct ObservabilityShutdownGuard;

impl Drop for ObservabilityShutdownGuard {
    fn drop(&mut self) {
        awaken_observability::shutdown();
    }
}

async fn run() -> Result<(), String> {
    let (config, server) = match parse_worker_args(std::env::args().skip(1))? {
        WorkerCliAction::Help => {
            println!("awaken-worker --config PATH [--server URL]");
            return Ok(());
        }
        WorkerCliAction::Run { config, server } => (config, server),
    };
    let deployment = awaken_worker::WorkerDaemonConfig::load(
        &config,
        server,
        awaken_worker::PodIdentity::installed(),
    )?;
    awaken_observability::init(&deployment.observability);
    let _observability_shutdown = ObservabilityShutdownGuard;
    deployment
        .build()
        .await?
        .run_until_shutdown()
        .await
        .map_err(|error| error.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_worker_args_rejects_missing_server_value() {
        let err = parse_worker_args(
            ["--config", "worker.toml", "--server"]
                .into_iter()
                .map(String::from),
        )
        .expect_err("trailing --server without URL must fail closed");
        assert!(err.contains("--server"), "unexpected error: {err}");
    }
}
