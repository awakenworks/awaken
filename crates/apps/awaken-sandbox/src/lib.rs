//! `awaken-sandbox` — the execution-plane library (opposite the control-plane
//! `awaken`). It hosts the roles a sandbox pod or embedded `awaken __sandbox`
//! self-reexec runs: the ACP `bridge` (stdio<->TCP for a process-as-container
//! CLI), `hand` (the neutral tool-execution endpoint), and internal filesystem
//! / credential / scoped-execution helpers. Kept as a lib so each role is
//! unit-testable without spawning the binary and so `awaken-cli` can embed the
//! host multi-call dispatcher without duplicating role logic.

pub mod bridge;
mod control_forwarder;
mod dispatch;
mod git_credential;
mod socket_stdio;

/// The `hand` role (ADR-0044/0045 tool executor). Behind the `hand` feature — it pulls
/// the tool implementations + executor channel, so the default (acp) build stays thin.
#[cfg(feature = "hand")]
pub mod hand;

pub use dispatch::run_sandbox_cli;
