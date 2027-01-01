// @formal entrypoint sandbox.scoped_launch_requires_current_grant_and_init_exit_for_quiescence
//! `awaken-sandbox` — the standalone execution-plane binary (opposite the
//! control-plane `awaken`), kept thin for Docker/Podman/Kubernetes sandbox
//! images and release multi-binary bundles.

use std::process::ExitCode;

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    awaken_sandbox::run_sandbox_cli(&args, awaken_time::system_clock())
}
