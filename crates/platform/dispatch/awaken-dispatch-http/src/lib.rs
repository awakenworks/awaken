//! Coordinator-owned HTTP interfaces over protocol-neutral application ports.
//!
//! Durable operations and the complete registered-Worker dispatch surface are
//! assembled here. The runtime Host supplies only execution/recovery ports; it
//! does not own these routes.

mod claimed_commit_http;
mod claimed_persistence;
mod durable_ops;
mod worker_dispatch;

pub use claimed_commit_http::{ClaimedCommitHttpService, claimed_commit_router};
pub use claimed_persistence::{
    WorkerClaimPersistence, WorkerSessionClaims, WorkerSessionResumeCommand,
    require_worker_run_activity,
};
pub use durable_ops::{
    durable_ops_router_with_session_admission, map_run_error as worker_application_error,
};
pub use worker_dispatch::respond as worker_transport_response;
pub use worker_dispatch::{
    DEFAULT_CAPACITY_DEFER_MS, ExecutionCapacityGate, RealizationHttpError,
    RegisteredDispatchDependencies, WORKER_DISPATCH_MAX_ATTEMPTS, WORKER_REGISTRY_TTL_MS,
    WorkerCredentialGrantIssuers, WorkerDispatchService, dispatch_transport_router_with_service,
    registered_dispatch_router, registered_worker_transport_router_with_services,
    require_worker_claimed_preparation, worker_environment_warmup_router,
    worker_source_retention_router, worker_task_control_router,
};

pub use worker_dispatch::WorkerDispatchAuthority;
