//! `awaken-control` — the Control-only executable over the shared startup.
#![warn(unreachable_pub)]

use std::process::ExitCode;

#[global_allocator]
static GLOBAL: awaken_process_startup::MiMalloc = awaken_process_startup::MiMalloc;

fn main() -> ExitCode {
    awaken_process_startup::block_on_service(|| {
        awaken_process_startup::run_service_binary(awaken_process_startup::ServiceRole::Control)
    })
}
