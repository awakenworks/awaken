// @formal surface obligation=remote_worker.execution_requires_claimed_snapshot
// @formal reason: In-process ExecutionAuthority::Local worker constructors; library and
// @formal reason: unit-test entry points with no served-binary caller.
use std::sync::Arc;

use awaken_agent_contract::thread::commit::coordinator::{
    Coordinator as CommitCoordinator, OperationCoordinator,
};
use awaken_agent_contract::thread::read::committed_thread_view::CommittedThreadView;
use awaken_agent_contract::thread::read::recovery::RunRecoverySource;
use awaken_dispatch_contract::{DispatchCommitAuthority, DispatchExecution};
use awaken_runtime::Runtime;

use crate::RecoveryProjection;
use crate::commit_fence::GuardedRunCommit;
use crate::control_dispatch::LocalWorkerDispatch;

use super::{
    DispatchWorker, ExecutionAuthority, WorkerCommit, WorkerRecoverySource,
    construct_dispatch_worker,
};

impl<S: DispatchExecution + 'static> DispatchWorker<S> {
    /// Wire a worker to its runtime, dispatch store, and durable commit boundary.
    /// The `commit` handle is the single source of durable truth: it is the
    /// commit coordinator the runtime writes through *and* the read port the
    /// worker consults for the ticket and run record (G6 same-source wiring).
    pub fn new<C>(
        runtime: Arc<Runtime>,
        store: Arc<S>,
        commit: Arc<C>,
        owner: impl Into<String>,
    ) -> Self
    where
        C: OperationCoordinator + CommittedThreadView + RunRecoverySource + Send + Sync + 'static,
        S: LocalWorkerDispatch,
    {
        // Both erased write ports retain this same actual authority. In
        // particular, installing a projection cannot fabricate operation CAS.
        let base_commit: Arc<dyn CommitCoordinator> = commit.clone();
        let guard: Arc<dyn DispatchCommitAuthority> = store.clone();
        let claimed_commit = Arc::new(GuardedRunCommit::new(commit.clone(), guard));
        let recovery_source: Arc<dyn RunRecoverySource> = commit;
        let projection = Arc::new(RecoveryProjection::new());
        let reader: Arc<dyn CommittedThreadView> = projection.clone();
        let ports = ExecutionAuthority::Local {
            dispatch: store.clone(),
            checkpoint: None,
        };
        let mut worker = construct_dispatch_worker(
            runtime,
            store,
            base_commit,
            reader,
            owner,
            ports,
            WorkerCommit::Versioned(claimed_commit),
        );
        worker.recovery_projection = Some(projection);
        worker.recovery_source = Some(WorkerRecoverySource::Unshared(recovery_source));
        worker
    }

    /// Build an erased local terminal observer. The split reader has no atomic
    /// recovery source and cannot authorize physical execution; executable root
    /// and child Workers use `new`/`new_bound` with their combined authority.
    pub fn from_parts(
        runtime: Arc<Runtime>,
        store: Arc<S>,
        commit: Arc<dyn CommitCoordinator>,
        reader: Arc<dyn CommittedThreadView>,
        owner: impl Into<String>,
    ) -> Self
    where
        S: LocalWorkerDispatch,
    {
        let guard: Arc<dyn DispatchCommitAuthority> = store.clone();
        let claimed_commit = Arc::new(GuardedRunCommit::from_plain(commit.clone(), guard));
        let ports = ExecutionAuthority::Local {
            dispatch: store.clone(),
            checkpoint: None,
        };
        construct_dispatch_worker(
            runtime,
            store,
            commit,
            reader,
            owner,
            ports,
            WorkerCommit::Embedded(claimed_commit),
        )
    }
}
