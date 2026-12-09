//! Shared Git Smart-HTTP proxy protocol, pkt-line ref fence, remote/local
//! backends, and whitelisted bare-repository atomic `merge_cas` with a
//! per-branch merge queue.
//!
//! Designed to be shared across:
//! - `awaken` (local sandbox & runtime Git Smart-HTTP proxy + bare-repo engine),
//! - `awaken-cloud` (`awaken-egress-gateway` pkt-line parsing, ref fence, and
//!   remote HTTPS backend), and
//! - `awaken-flow` (standalone local Git Smart-HTTP proxy + `local_git` egress
//!   delegation without duplicating Git protocol or merge-queue logic).

pub mod backend;
pub mod capability;
#[cfg(feature = "axum-router")]
pub mod http;
#[cfg(feature = "local-bare")]
pub mod local_bare;
pub mod pkt_line;
#[cfg(feature = "remote-http")]
pub mod remote_http;

pub use backend::{
    AuthorizedGitGrant, CompositeGitSmartHttpBackend, GitGrantAuthorizer, GitOperation,
    GitProxyError, GitService, GitSmartHttpBackend, GitStreamResponse, GitTarget, PushReceipt,
    PushReceiptSink,
};
pub use capability::{InMemoryRunGitGrantRegistry, RunGitGrantSpec, normalize_repo_ref};
#[cfg(feature = "axum-router")]
pub use http::{
    GitSmartHttpControlState, GitSmartHttpState, MintGitGrantRequest, MintGitGrantResponse,
    extract_git_capability, git_smart_http_control_router, git_smart_http_router,
};
#[cfg(feature = "local-bare")]
pub use local_bare::{LocalBareGitBackend, LocalBareGitEngine, LocalGitPolicy};
pub use pkt_line::{
    GitReceivePackCommand, ReceivePackReportStatus, RefPushPolicy, RefPushRejection,
    parse_receive_pack_commands, parse_receive_pack_report_status, parse_receive_pack_target_refs,
};
#[cfg(feature = "remote-http")]
pub use remote_http::RemoteHttpGitBackend;
