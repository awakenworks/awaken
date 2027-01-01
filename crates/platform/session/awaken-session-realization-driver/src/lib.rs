//! The Session realization drivers: stateless executors of the Stage,
//! Activate, Publish/Drain, Acknowledge and terminal-cleanup actions the
//! Session aggregate projects, over contract ports only, and the one terminal
//! cleanup recovery orchestration (absence handling, retirement, revocation
//! and the bounded recovery sweep).
//!
//! Both sides of the topology run them: the Session application drives a
//! Coordinator-local Session, and the Runtime Host's Worker resolver drives a
//! claimed one. Keeping the drivers in neither lets each depend on them
//! without one context reaching into the other's application.

mod control_deadline;
mod projection_retirement;
mod session_realization_driver;
mod terminal_cleanup_driver;
mod terminal_cleanup_lease;
mod terminal_cleanup_recovery;
pub use terminal_cleanup_lease::{
    LOCAL_SESSION_REALIZATION_LEASE_MS, LOCAL_TERMINAL_CLEANUP_RENEW_INTERVAL_MS,
    supervise_session_terminal_cleanup_lease,
};

pub use control_deadline::{
    ControlRequestPermit, DeadlineSessionRealizationControl,
    MAX_CONCURRENT_SESSION_REALIZATION_REQUESTS,
};

pub use session_realization_driver::drive_session_realization;
pub use terminal_cleanup_driver::{
    SessionTerminalCleanupDriveOutcome, drive_session_terminal_cleanup,
};
pub use terminal_cleanup_recovery::{
    MAX_ASSIGNMENTS_PER_RECOVERY_SWEEP, MAX_CONCURRENT_TERMINAL_RECOVERIES,
    MAX_POISON_BACKOFF_ENTRIES, POISON_QUARANTINE_THRESHOLD, PoisonBackoffEntry,
    TerminalCleanupSweepState, TerminalReconciliation, TerminalRecoveryError,
    TerminalRecoveryParticipants, TerminalRecoveryProjections, TerminalRecoverySweepError,
    reconcile_terminal_cleanup, recover_terminal_cleanup_assignments,
    recover_terminal_cleanup_assignments_from_cursor,
    recover_terminal_cleanup_assignments_with_state,
};
