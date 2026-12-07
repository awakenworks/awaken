// @formal surface requirement=assembly.binary_roles.role_assembly
// @formal reason: The port through which the AllInOne launcher supplies its co-located Worker to the
// @formal reason: shared service lifecycle; classified against the role-assembly requirement, not a proof claim.
//! What a process co-locates with its Coordinator: the Worker of an AllInOne
//! process, or the Session execution of a local claim pool.
//!
//! The process startup owns its supervision: readiness validation before the
//! process advertises itself, restart with backoff after a lost registry
//! authority, and the one shutdown order (the Worker drains before the
//! co-located HTTP surfaces stop). How the Worker is prepared and run belongs
//! to the launcher that links the Worker (`awaken-cli`); a Control or
//! Coordinator process supplies none, so this startup links no Worker.

use std::sync::Arc;

use awaken_tool_contract::tool::RawTool;
use awaken_worker_contract::WorkerShutdown;

use crate::config::ResolvedDeployment;

/// What the AllInOne process lends its co-located Worker at every incarnation:
/// capabilities the Coordinator process holds and the Worker composition
/// cannot obtain by itself. Consumer: the launcher's Worker build
/// (`awaken-cli` `PreparedLocalWorker`). They are in-process handles; none of
/// them crosses the Worker transport, so a remote Worker never receives them.
#[derive(Clone, Default)]
pub struct ColocatedWorkerInputs {
    /// The process's administrative tools.
    pub admin_tools: Vec<Arc<dyn RawTool>>,
    /// The process's Web provider catalog: the built-ins plus the Awaken Cloud
    /// routes its brokered client installed. Control validates publications
    /// against this catalog, so the Worker that executes them uses the same
    /// one. Absent where the process selected none (the Worker keeps its
    /// built-ins).
    pub web_search_providers: Option<awaken_ext_builtin_tools::WebSearchProviderRegistry>,
}

/// Prepares the co-located Worker of an AllInOne deployment. Consumer: the
/// AllInOne service lifecycle, which calls it once, before serving, on the
/// process root task (the preparation future need not be `Send`: it opens the
/// Control credential stores it shares with the process).
#[async_trait::async_trait(?Send)]
pub trait ColocatedWorkerPreparation: Send + Sync {
    /// Prepare the Worker from the resolved deployment. Preparation may record
    /// the deployment's local ACP observations and disable the anonymous
    /// claim pool the registered Worker replaces; `workspace` is the
    /// installation's platform Workspace and `clock` the process clock.
    ///
    /// The deployment is taken and returned by value so the preparation future
    /// owns everything it awaits across.
    async fn prepare(
        &self,
        deployment: ResolvedDeployment,
        seal_key: [u8; 32],
        workspace: Option<String>,
        clock: Arc<dyn awaken_time::WallClock>,
    ) -> Result<(ResolvedDeployment, Arc<dyn ColocatedWorker>), String>;
}

/// One prepared co-located Worker. Consumer: the AllInOne service lifecycle,
/// which validates it before readiness and supervises its incarnations.
#[async_trait::async_trait]
pub trait ColocatedWorker: Send + Sync {
    /// Build one incarnation against `upstream` without running it, so a
    /// composition error stops startup before the process is advertised.
    async fn validate(
        &self,
        upstream: String,
        deployment: &ResolvedDeployment,
        inputs: &ColocatedWorkerInputs,
        clock: Arc<dyn awaken_time::WallClock>,
    ) -> Result<(), String>;

    /// Build one incarnation and run it until `shutdown` selects a mode or it
    /// ends on its own (lost registry authority, failure). The outer error is a
    /// composition failure, which ends supervision; the inner result is how a
    /// built incarnation ended, after which the supervisor may restart it.
    async fn run_incarnation(
        &self,
        upstream: String,
        deployment: &ResolvedDeployment,
        inputs: &ColocatedWorkerInputs,
        clock: Arc<dyn awaken_time::WallClock>,
        shutdown: tokio::sync::watch::Receiver<Option<WorkerShutdown>>,
    ) -> Result<Result<(), String>, String>;

    /// Optional pre-assembled local [`crate::WorkerTransport`] built by the
    /// AllInOne launcher (`awaken-cli`) when single-host SQLite local process
    /// exclusivity is admitted, so `awaken-process-startup` stays decoupled
    /// from local sandbox crates and avoids passing local observers through
    /// distributed Coordinator adapters.
    fn local_worker_transport(
        &self,
        _deployment: &ResolvedDeployment,
        _authenticator: Arc<dyn awaken_worker_transport_security::WorkerRequestAuthenticator>,
    ) -> Result<Option<crate::WorkerTransport>, String> {
        Ok(None)
    }
}
