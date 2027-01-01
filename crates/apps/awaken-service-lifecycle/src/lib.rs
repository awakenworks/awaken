// @formal entrypoint assembly_role.local_managed_mount_requires_exact_local_worker_component
// @formal entrypoint assembly_role.process_role_projects_exact_startup_authority
// @formal entrypoint assembly_role.worker_never_acquires_service_startup_or_migration_authority
// @formal entrypoint service_lifecycle.concurrent_shutdown_waits_for_active_drain
// @formal entrypoint service_lifecycle.return_requires_all_tasks_stopped_or_aborted
// @formal entrypoint service_lifecycle.shutdown_fences_task_registration
// @formal entrypoint service_lifecycle.startup_wiring_fails_closed_for_unknown_missing_or_extra_authority
// @formal entrypoint service_lifecycle.startup_wiring_is_exact_for_every_service_role
// @formal entrypoint service_lifecycle.startup_wiring_requires_every_role_owned_component
//! Service-host supervision for long-lived component tasks.
//!
//! Domain components register their recurring loops here, while the outermost
//! service host remains the sole owner of cancellation, readiness, and bounded join.

use std::future::Future;
use std::mem;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use awaken_sync::LeafLock;
use tokio::sync::{mpsc, watch};
use tokio::task::{AbortHandle, JoinHandle};
use tokio_util::sync::CancellationToken;

pub use mimalloc::MiMalloc;

pub mod release_admission;

/// Run a service future on the canonical Awaken process runtime.
///
/// Managed execution crosses durable ingress, materialization, connector, and
/// child-Run stacks in one poll. Windows also gives the process main thread a
/// smaller stack than that composition needs. Every service launcher therefore
/// polls its root future on one explicitly sized thread and gives Tokio Workers
/// the same process-level budget rather than using launcher-specific link flags.
#[expect(
    clippy::disallowed_methods,
    reason = "canonical top-level process runtime launcher"
)]
pub fn block_on_service<F, Fut, T>(start: F) -> T
where
    F: FnOnce() -> Fut + Send,
    Fut: Future<Output = T>,
    T: Send,
{
    #[cfg(windows)]
    awaken_process_win32::supervise_current_process_children()
        .expect("establish Windows service child-process lifetime");
    const SERVICE_ROOT_STACK_BYTES: usize = 32 * 1024 * 1024;
    const SERVICE_WORKER_STACK_BYTES: usize = 8 * 1024 * 1024;
    const { assert!(SERVICE_ROOT_STACK_BYTES >= SERVICE_WORKER_STACK_BYTES) };
    const { assert!(SERVICE_ROOT_STACK_BYTES.is_multiple_of(mem::size_of::<usize>())) };
    const { assert!(SERVICE_WORKER_STACK_BYTES >= 4 * 1024 * 1024) };
    const { assert!(SERVICE_WORKER_STACK_BYTES.is_multiple_of(mem::size_of::<usize>())) };
    std::thread::scope(|scope| {
        let root = std::thread::Builder::new()
            .name("awaken-service-root".into())
            .stack_size(SERVICE_ROOT_STACK_BYTES)
            .spawn_scoped(scope, move || {
                tokio::runtime::Builder::new_multi_thread()
                    .enable_all()
                    .thread_name("awaken-runtime")
                    .thread_stack_size(SERVICE_WORKER_STACK_BYTES)
                    .build()
                    .expect("build Awaken service runtime")
                    .block_on(start())
            })
            .expect("spawn Awaken service root thread");
        match root.join() {
            Ok(output) => output,
            Err(panic) => std::panic::resume_unwind(panic),
        }
    })
}

/// Run a deeply composed async test on the shared explicit test stack.
///
/// The closure constructs its future inside the dedicated thread, so the
/// future itself may be `!Send`. The single current-thread test Runtime
/// preserves deterministic in-process scheduling while this wrapper owns the
/// larger root-future stack and panic propagation. Product processes continue
/// to use [`block_on_service`] rather than this test-only composition policy.
#[cfg(any(test, feature = "test-support"))]
const COMPOSED_ASYNC_TEST_STACK_BYTES: usize = 32 * 1024 * 1024;

#[cfg(any(test, feature = "test-support"))]
pub fn run_composed_async_test<F, Fut, T>(case: F) -> T
where
    F: FnOnce() -> Fut + Send + 'static,
    Fut: Future<Output = T> + 'static,
    T: Send + 'static,
{
    const { assert!(COMPOSED_ASYNC_TEST_STACK_BYTES >= 4 * 1024 * 1024) };
    const { assert!(COMPOSED_ASYNC_TEST_STACK_BYTES.is_multiple_of(mem::size_of::<usize>())) };
    let test = std::thread::Builder::new()
        .name("awaken-composed-test".into())
        .stack_size(COMPOSED_ASYNC_TEST_STACK_BYTES)
        .spawn(move || {
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("build composed async test runtime")
                .block_on(case())
        })
        .expect("spawn composed async test thread");
    match test.join() {
        Ok(output) => output,
        Err(panic) => std::panic::resume_unwind(panic),
    }
}

/// Every product process role, including the authority-free Worker.
///
/// This is the one closed role vocabulary consumed by CLI configuration,
/// service startup, migration selection, and route mounting. Keeping it beside
/// the startup manifest prevents those adapters from maintaining overlapping
/// role tables.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
#[repr(u8)]
pub enum ProcessRole {
    #[default]
    AllInOne = 0,
    Control = 1,
    Coordinator = 2,
    Worker = 3,
}

impl ProcessRole {
    /// Decode a persisted/process-boundary discriminant. Unknown values carry
    /// no role authority.
    #[must_use]
    pub const fn from_discriminant(value: u8) -> Option<Self> {
        match value {
            0 => Some(Self::AllInOne),
            1 => Some(Self::Control),
            2 => Some(Self::Coordinator),
            3 => Some(Self::Worker),
            _ => None,
        }
    }

    /// Project a product process onto the service-lifecycle owner. Worker is
    /// intentionally absent: it has its own authority-free executable and
    /// cannot be smuggled through a Control/Coordinator startup.
    #[must_use]
    pub const fn startup_role(self) -> Option<StartupRole> {
        match self {
            Self::AllInOne => Some(StartupRole::AllInOne),
            Self::Control => Some(StartupRole::Control),
            Self::Coordinator => Some(StartupRole::Coordinator),
            Self::Worker => None,
        }
    }

    /// Parse only the canonical product vocabulary. Retired overlapping names
    /// fail closed instead of becoming compatibility aliases.
    pub fn parse(value: &str) -> Result<Self, String> {
        match value.trim().to_ascii_lowercase().as_str() {
            "all-in-one" => Ok(Self::AllInOne),
            "control" => Ok(Self::Control),
            "coordinator" => Ok(Self::Coordinator),
            "worker" => Ok(Self::Worker),
            other => Err(format!(
                "invalid role={other:?}: expected all-in-one, control, coordinator, or worker"
            )),
        }
    }

    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::AllInOne => "all-in-one",
            Self::Control => "control",
            Self::Coordinator => "coordinator",
            Self::Worker => "worker",
        }
    }

    /// Whether this process owns one service-startup component. All consumers
    /// derive from the same startup manifest; Worker owns none here.
    #[must_use]
    pub const fn owns_startup_component(self, component: StartupComponent) -> bool {
        match self.startup_role() {
            Some(role) => startup_requires(role, component),
            None => false,
        }
    }

    /// Whether this process mounts the local Managed runtime/resource routers.
    /// Hosted origin reachability remains a composition fact, not role authority.
    #[must_use]
    pub const fn mounts_managed_runtime(self) -> bool {
        self.owns_startup_component(StartupComponent::ColocatedWorker)
    }
}

/// The three product service assemblies that share this lifecycle owner.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[repr(u8)]
pub enum StartupRole {
    AllInOne = 0,
    Control = 1,
    Coordinator = 2,
}

impl StartupRole {
    /// Decode a role supplied at a serialization/process boundary. Unknown
    /// discriminants fail closed instead of inheriting an assembly manifest.
    #[must_use]
    pub const fn from_discriminant(value: u8) -> Option<Self> {
        match value {
            0 => Some(Self::AllInOne),
            1 => Some(Self::Control),
            2 => Some(Self::Coordinator),
            _ => None,
        }
    }
}

/// Independently owned pieces of a service startup.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[repr(u8)]
pub enum StartupComponent {
    Control = 0,
    Resources = 1,
    Coordinator = 2,
    /// The launcher's registered Worker co-located with its Coordinator.
    ColocatedWorker = 3,
}

impl StartupComponent {
    const fn bit(self) -> u8 {
        1 << self as u8
    }
}

const ALL_STARTUP_COMPONENTS: u8 = StartupComponent::Control.bit()
    | StartupComponent::Resources.bit()
    | StartupComponent::Coordinator.bit()
    | StartupComponent::ColocatedWorker.bit();

/// The exact authority manifest for one product service role.
#[must_use]
pub const fn required_startup_components(role: StartupRole) -> u8 {
    match role {
        StartupRole::AllInOne => ALL_STARTUP_COMPONENTS,
        StartupRole::Control => StartupComponent::Control.bit(),
        StartupRole::Coordinator => {
            StartupComponent::Resources.bit() | StartupComponent::Coordinator.bit()
        }
    }
}

/// Whether a role owns one startup component. Product wiring consumes this
/// selector instead of recreating role tests at every store/service boundary.
#[must_use]
pub const fn startup_requires(role: StartupRole, component: StartupComponent) -> bool {
    required_startup_components(role) & component.bit() != 0
}

/// Validate a complete startup manifest received at a process boundary.
/// Unknown roles, missing required components, and extra authority bits all
/// fail closed.
#[must_use]
pub const fn startup_wiring_is_exact(role_discriminant: u8, components: u8) -> bool {
    let Some(role) = StartupRole::from_discriminant(role_discriminant) else {
        return false;
    };
    components & !ALL_STARTUP_COMPONENTS == 0 && components == required_startup_components(role)
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct TaskFailure {
    pub task: String,
    pub cause: String,
}

#[derive(Debug, Eq, PartialEq)]
pub struct ShutdownError {
    pub timed_out: Vec<String>,
}

impl std::fmt::Display for ShutdownError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            formatter,
            "service tasks did not stop before the drain deadline: {}",
            self.timed_out.join(", ")
        )
    }
}

impl std::error::Error for ShutdownError {}

struct TaskHandle {
    name: String,
    task_abort: AbortHandle,
    watcher: JoinHandle<()>,
}

struct Inner {
    cancellation: CancellationToken,
    healthy: Arc<AtomicBool>,
    first_failure: Arc<LeafLock<Option<TaskFailure>>>,
    failure_tx: mpsc::UnboundedSender<TaskFailure>,
    failure_rx: tokio::sync::Mutex<mpsc::UnboundedReceiver<TaskFailure>>,
    registry: LeafLock<TaskRegistry<TaskHandle, Arc<Result<(), ShutdownError>>>>,
    shutdown_changed: watch::Sender<()>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum RegistryPhase<R> {
    Accepting,
    Draining,
    Complete(R),
}

#[derive(Debug, Eq, PartialEq)]
enum ShutdownAdmission<T, R> {
    Lead(Vec<T>),
    Wait,
    Complete(R),
}

struct TaskRegistry<T, R = ()> {
    phase: RegistryPhase<R>,
    tasks: Vec<T>,
}

impl<T, R> TaskRegistry<T, R> {
    fn new() -> Self {
        Self {
            phase: RegistryPhase::Accepting,
            tasks: Vec::new(),
        }
    }

    /// Register through the one lifecycle admission boundary. The builder is
    /// deliberately retained behind the accepting check so rejection cannot
    /// construct or detach work.
    fn register_with(&mut self, build: impl FnOnce() -> T) -> bool {
        if !matches!(&self.phase, RegistryPhase::Accepting) {
            return false;
        }
        self.tasks.push(build());
        true
    }

    /// Admit one shutdown caller through the same lifecycle owner as task
    /// registration. The first caller transfers the exact task set; callers
    /// arriving during that drain must wait, and only a finished drain admits
    /// immediate completion.
    fn begin_shutdown(&mut self) -> ShutdownAdmission<T, R>
    where
        R: Clone,
    {
        match &self.phase {
            RegistryPhase::Accepting => {
                self.phase = RegistryPhase::Draining;
                ShutdownAdmission::Lead(mem::take(&mut self.tasks))
            }
            RegistryPhase::Draining => ShutdownAdmission::Wait,
            RegistryPhase::Complete(result) => ShutdownAdmission::Complete(result.clone()),
        }
    }

    /// Publish completion only after the unique drain task has classified every
    /// transferred handle. The result channel is a projection of this phase,
    /// never a second lifecycle authority.
    fn finish_shutdown(&mut self, result: R) {
        assert!(matches!(&self.phase, RegistryPhase::Draining));
        self.phase = RegistryPhase::Complete(result);
    }
}

impl Drop for Inner {
    fn drop(&mut self) {
        self.cancellation.cancel();
        if let ShutdownAdmission::Lead(tasks) = self.registry.get_mut().begin_shutdown() {
            for task in tasks {
                task.task_abort.abort();
                task.watcher.abort();
            }
        }
    }
}

/// One service-instance registry for critical recurring tasks.
#[derive(Clone)]
pub struct ServiceLifecycle {
    inner: Arc<Inner>,
}

impl Default for ServiceLifecycle {
    fn default() -> Self {
        Self::new()
    }
}

impl ServiceLifecycle {
    #[must_use]
    pub fn new() -> Self {
        let (failure_tx, failure_rx) = mpsc::unbounded_channel();
        let (shutdown_changed, _) = watch::channel(());
        Self {
            inner: Arc::new(Inner {
                cancellation: CancellationToken::new(),
                healthy: Arc::new(AtomicBool::new(true)),
                first_failure: Arc::new(LeafLock::new(None)),
                failure_tx,
                failure_rx: tokio::sync::Mutex::new(failure_rx),
                registry: LeafLock::new(TaskRegistry::new()),
                shutdown_changed,
            }),
        }
    }

    /// Spawn a critical task with a child of the service cancellation token.
    /// Returning before cancellation, returning an error, or panicking marks the
    /// whole group unhealthy. Registration after shutdown is rejected loudly
    /// because silently detaching it would create a second lifecycle.
    pub fn spawn<F, Fut>(&self, name: impl Into<String>, build: F)
    where
        F: FnOnce(CancellationToken) -> Fut + Send + 'static,
        Fut: Future<Output = Result<(), String>> + Send + 'static,
    {
        // Registration and the shutdown transition share one critical section.
        // This is the linearization point: a task is either spawned and owned by
        // the registry, or rejected before its future is constructed.
        let mut registry = self.inner.registry.lock();
        let registered = registry.register_with(|| {
            let name = name.into();
            let cancellation = self.inner.cancellation.child_token();
            let task_cancellation = cancellation.clone();
            let task = tokio::spawn(build(task_cancellation));
            let task_abort = task.abort_handle();
            let healthy = self.inner.healthy.clone();
            let first_failure = self.inner.first_failure.clone();
            let failure_tx = self.inner.failure_tx.clone();
            let task_name = name.clone();
            let watcher = tokio::spawn(async move {
                let outcome = task.await;
                if cancellation.is_cancelled() {
                    return;
                }
                let cause = match outcome {
                    Ok(Ok(())) => "completed unexpectedly".to_owned(),
                    Ok(Err(error)) => error,
                    Err(error) if error.is_panic() => format!("panicked: {error}"),
                    Err(error) => format!("stopped unexpectedly: {error}"),
                };
                let failure = TaskFailure {
                    task: task_name,
                    cause,
                };
                healthy.store(false, Ordering::Release);
                let mut first = first_failure.lock();
                if first.is_none() {
                    *first = Some(failure.clone());
                    let _ = failure_tx.send(failure);
                }
            });
            TaskHandle {
                name,
                task_abort,
                watcher,
            }
        });
        if !registered {
            drop(registry);
            panic!("cannot add a service task after shutdown began");
        }
    }

    #[must_use]
    pub fn is_healthy(&self) -> bool {
        self.inner.healthy.load(Ordering::Acquire)
    }

    /// Wait for the first critical failure, or `None` when normal service
    /// cancellation wins. The first fault is retained as the diagnostic source
    /// of truth; later task fallout cannot overwrite it.
    pub async fn wait_for_failure(&self) -> Option<TaskFailure> {
        if let Some(failure) = self.inner.first_failure.lock().clone() {
            return Some(failure);
        }
        let mut failures = self.inner.failure_rx.lock().await;
        tokio::select! {
            failure = failures.recv() => failure,
            () = self.inner.cancellation.cancelled() => None,
        }
    }

    /// Broadcast cancellation, join every registered task until one shared
    /// deadline, then abort only the tasks that ignored cooperative shutdown.
    pub async fn shutdown(&self, timeout: Duration) -> Result<(), ShutdownError> {
        // The registry is the sole lifecycle authority. The first caller moves
        // it to Draining and transfers the tasks to an independently spawned
        // drain owner. Followers and even a cancelled leader therefore wait on
        // one completion projection instead of dropping or replacing the owner.
        let mut changed = self.inner.shutdown_changed.subscribe();
        let admission = {
            let mut registry = self.inner.registry.lock();
            self.inner.cancellation.cancel();
            registry.begin_shutdown()
        };
        let returns_drain_result = matches!(&admission, ShutdownAdmission::Lead(_));

        if let ShutdownAdmission::Lead(tasks) = admission {
            let inner = self.inner.clone();
            tokio::spawn(async move {
                let deadline = awaken_time::mono::MonoDeadline::after(timeout);
                let mut timed_out = Vec::new();
                for mut task in tasks {
                    if task.watcher.is_finished() {
                        let _ = task.watcher.await;
                        continue;
                    }
                    let remaining = deadline.remaining();
                    if remaining.is_zero()
                        || tokio::time::timeout(remaining, &mut task.watcher)
                            .await
                            .is_err()
                    {
                        timed_out.push(task.name);
                        task.task_abort.abort();
                        task.watcher.abort();
                        let _ = task.watcher.await;
                    }
                }
                let result = Arc::new(if timed_out.is_empty() {
                    Ok(())
                } else {
                    Err(ShutdownError { timed_out })
                });
                inner.registry.lock().finish_shutdown(result);
                inner.shutdown_changed.send_replace(());
            });
        }

        loop {
            let completion = self.inner.registry.lock().begin_shutdown();
            if let ShutdownAdmission::Complete(result) = completion {
                // Preserve the established public contract: only the caller
                // that initiated the drain receives its timeout diagnostic.
                // Followers and repeated calls wait for completion, then return
                // Ok after observing the already-drained lifecycle.
                return if returns_drain_result {
                    match result.as_ref() {
                        Ok(()) => Ok(()),
                        Err(error) => Err(ShutdownError {
                            timed_out: error.timed_out.clone(),
                        }),
                    }
                } else {
                    Ok(())
                };
            }
            changed
                .changed()
                .await
                .expect("service lifecycle retains the shutdown wake sender");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{
        COMPOSED_ASYNC_TEST_STACK_BYTES, ProcessRole, ShutdownAdmission, StartupComponent,
        TaskRegistry, block_on_service, run_composed_async_test,
    };

    #[test]
    fn task_registry_closes_absorbingly_and_transfers_the_exact_prefix() {
        // Cause/effect graph: C1 the registry accepts two ordered builders; C2
        // shutdown begins; C3 a later builder arrives; C4 a follower arrives
        // before finish; C5 finish publishes an exact result and another follower
        // arrives. Effects: E1 each open builder runs once in order; E2 C2 alone
        // transfers that sequence; E3 C3 is rejected without builder execution;
        // E4 C4 receives only Wait; E5 C5 receives exact Complete. Decision table:
        // R1=C1 -> E1; R2=R1+C2 -> E2; R3=R2+C3 -> E3;
        // R4=R2+C4 -> E4; R5=R2+C5 -> E5.
        let mut registry = TaskRegistry::new();
        assert!(registry.register_with(|| 11_u8), "R1 first builder");
        assert!(registry.register_with(|| 29_u8), "R1 second builder");
        assert_eq!(
            registry.begin_shutdown(),
            ShutdownAdmission::Lead(vec![11, 29]),
            "R2"
        );

        let late_builder_called = std::cell::Cell::new(false);
        assert!(
            !registry.register_with(|| {
                late_builder_called.set(true);
                u8::MAX
            }),
            "R3"
        );
        assert!(!late_builder_called.get(), "R3/R4");
        assert_eq!(registry.begin_shutdown(), ShutdownAdmission::Wait, "R4");
        registry.finish_shutdown(());
        assert_eq!(
            registry.begin_shutdown(),
            ShutdownAdmission::Complete(()),
            "R5"
        );
    }

    #[test]
    fn process_role_owns_one_exact_startup_manifest() {
        // Cause/effect decision table:
        // R1 AllInOne -> Control+Resources+Coordinator+ColocatedWorker;
        // R2 Control -> Control only; R3 Coordinator -> Resources+Coordinator;
        // R4 Worker -> no service component, startup role, migration authority,
        // or local Managed mount. Effects: every CLI/store/router consumer sees
        // the same manifest and no role can gain an extra component through a
        // separate mapping. Unknown discriminants fail closed (R5).
        let components = [
            StartupComponent::Control,
            StartupComponent::Resources,
            StartupComponent::Coordinator,
            StartupComponent::ColocatedWorker,
        ];
        for (role, expected) in [
            (ProcessRole::AllInOne, [true, true, true, true]),
            (ProcessRole::Control, [true, false, false, false]),
            (ProcessRole::Coordinator, [false, true, true, false]),
            (ProcessRole::Worker, [false, false, false, false]),
        ] {
            for (component, expected) in components.into_iter().zip(expected) {
                assert_eq!(role.owns_startup_component(component), expected, "R1-R4");
            }
        }
        assert!(ProcessRole::Worker.startup_role().is_none(), "R4");
        assert!(!ProcessRole::Worker.mounts_managed_runtime(), "R4");
        assert!(ProcessRole::from_discriminant(4).is_none(), "R5");
        assert!(ProcessRole::from_discriminant(u8::MAX).is_none(), "R5");
    }

    #[test]
    fn canonical_service_runtime_polls_the_launcher_future() {
        // Cause/effect table: C1=the launcher supplies a Future factory;
        // C2=the canonical owner starts a sized root thread and Tokio Workers;
        // C3=the root future returns normally. E1=it is polled off the caller's
        // smaller stack, E2=the exact output returns, E3=non-Send root futures
        // remain supported. R1=C1+C2+C3 -> E1+E2+E3.
        // Thread/runtime construction failure is terminal, with no second
        // launcher-specific startup path.
        let caller = std::thread::current().id();
        let (root, name, value) = block_on_service(|| async move {
            let value = std::rc::Rc::new("service-ready");
            tokio::task::yield_now().await;
            (
                std::thread::current().id(),
                std::thread::current().name().map(str::to_owned),
                *value,
            )
        });
        assert_ne!(root, caller, "R1/E1");
        assert_eq!(name.as_deref(), Some("awaken-service-root"), "R1/E1");
        assert_eq!(value, "service-ready", "R1/E2+E3");
    }

    #[test]
    fn canonical_service_runtime_resumes_root_panic_on_the_caller() {
        // C1=the root Future panics after construction; C2=the caller joins
        // the sized root thread. E1=the exact panic reaches the caller rather
        // than becoming a successful service result. R2=C1+C2 -> E1.
        let panic =
            std::panic::catch_unwind(|| block_on_service(|| async { panic!("root-failed") }));
        let payload = panic.expect_err("R2/E1");
        assert_eq!(
            payload.downcast_ref::<&str>(),
            Some(&"root-failed"),
            "R2/E1"
        );
    }

    #[test]
    fn composed_test_executor_preserves_output_and_panic_semantics() {
        // Cause/effect decision table: C1=the closure builds a !Send future on
        // the dedicated thread; C2=closure/future returns or panics; C3=thread
        // and Runtime construction succeeds or fails; C4=the single configured
        // test policy is exactly a 32 MiB stack plus current-thread Tokio.
        // Effects: E1=the sole composed-test Runtime polls on that named thread;
        // E2=the exact output returns; E3=the exact panic resumes on the caller;
        // E4=construction failure is terminal with no fallback. Rules
        // R1=C1+C2(return)+C3(success)+C4->E1+E2,
        // R2=C1+C2(panic)+C3(thread started)->E1+E3, and
        // R3=C3(failure)->E4. R3 is a non-injectable resource/build boundary;
        // the single expect/join path is its static oracle. Production keeps
        // its separate service Runtime.
        assert_eq!(COMPOSED_ASYNC_TEST_STACK_BYTES, 32 * 1024 * 1024, "R1/C4");
        let (thread_name, runtime_flavor, value) = run_composed_async_test(|| {
            let marker = std::rc::Rc::new("exact-output");
            async move {
                tokio::task::yield_now().await;
                (
                    std::thread::current()
                        .name()
                        .expect("composed test thread is named")
                        .to_owned(),
                    tokio::runtime::Handle::current().runtime_flavor(),
                    marker.to_string(),
                )
            }
        });
        assert_eq!(thread_name, "awaken-composed-test", "R1/E1");
        assert_eq!(
            runtime_flavor,
            tokio::runtime::RuntimeFlavor::CurrentThread,
            "R1/C4"
        );
        assert_eq!(value, "exact-output", "R1/E2");

        let panic = std::panic::catch_unwind(|| {
            run_composed_async_test(|| async {
                std::panic::panic_any("composed-test-panic");
            });
        })
        .expect_err("R2/E3 panic must resume on the caller");
        assert_eq!(
            panic.downcast_ref::<&'static str>(),
            Some(&"composed-test-panic"),
            "R2/E3 exact panic payload"
        );
    }
}

#[cfg(kani)]
mod verification {
    use super::*;

    /// @obligation service_lifecycle.concurrent_shutdown_waits_for_active_drain
    /// @kani target=lib tier=nightly
    #[kani::proof]
    fn concurrent_shutdown_admission_waits_for_the_active_drain() {
        // Cause/effect graph: C1 the first caller transfers the production
        // registry; C2 a follower arrives before or after finish. Effects: E1
        // C1 alone receives Lead with the exact tasks; E2 a follower before
        // finish receives only Wait; E3 only finish admits Complete. Decision
        // table: R1=C1 -> E1; R2=C1+C2+!finish -> E2;
        // R3=C1+C2+finish -> E3. The symbolic finish placement exhausts both
        // follower rows through the exact production phase owner.
        let finish_before_follower: bool = kani::any();
        let first_task: u8 = kani::any();
        let second_task: u8 = kani::any();
        let exact_result: u8 = kani::any();
        let mut registry: TaskRegistry<u8, u8> = TaskRegistry::new();
        assert!(registry.register_with(|| first_task));
        assert!(registry.register_with(|| second_task));
        assert_eq!(
            registry.begin_shutdown(),
            ShutdownAdmission::Lead(vec![first_task, second_task])
        );

        if finish_before_follower {
            registry.finish_shutdown(exact_result);
            assert_eq!(
                registry.begin_shutdown(),
                ShutdownAdmission::Complete(exact_result)
            );
        } else {
            assert_eq!(registry.begin_shutdown(), ShutdownAdmission::Wait);
        }
    }
}

#[cfg(test)]
mod exhaustive {
    use super::*;

    const EVERY_PROCESS_ROLE: [ProcessRole; 4] = [
        ProcessRole::AllInOne,
        ProcessRole::Control,
        ProcessRole::Coordinator,
        ProcessRole::Worker,
    ];

    const fn listed_process_role(role: ProcessRole) -> usize {
        match role {
            ProcessRole::AllInOne => 0,
            ProcessRole::Control => 1,
            ProcessRole::Coordinator => 2,
            ProcessRole::Worker => 3,
        }
    }

    const EVERY_STARTUP_ROLE: [StartupRole; 3] = [
        StartupRole::AllInOne,
        StartupRole::Control,
        StartupRole::Coordinator,
    ];

    const fn listed_startup_role(role: StartupRole) -> usize {
        match role {
            StartupRole::AllInOne => 0,
            StartupRole::Control => 1,
            StartupRole::Coordinator => 2,
        }
    }

    const EVERY_STARTUP_COMPONENT: [StartupComponent; 4] = [
        StartupComponent::Control,
        StartupComponent::Resources,
        StartupComponent::Coordinator,
        StartupComponent::ColocatedWorker,
    ];

    const fn listed_startup_component(component: StartupComponent) -> usize {
        match component {
            StartupComponent::Control => 0,
            StartupComponent::Resources => 1,
            StartupComponent::Coordinator => 2,
            StartupComponent::ColocatedWorker => 3,
        }
    }

    #[test]
    fn every_role_and_component_is_listed_once() {
        for (index, role) in EVERY_PROCESS_ROLE.into_iter().enumerate() {
            assert_eq!(listed_process_role(role), index);
        }
        for (index, role) in EVERY_STARTUP_ROLE.into_iter().enumerate() {
            assert_eq!(listed_startup_role(role), index);
        }
        for (index, component) in EVERY_STARTUP_COMPONENT.into_iter().enumerate() {
            assert_eq!(listed_startup_component(component), index);
        }
    }

    struct ExpectedRegistry {
        tasks: [u8; 3],
        len: usize,
        phase: RegistryPhase<()>,
    }

    fn assert_task_prefix(actual: &[u8], expected: &ExpectedRegistry) {
        assert_eq!(actual.len(), expected.len);
        if expected.len > 0 {
            assert_eq!(actual[0], expected.tasks[0]);
        }
        if expected.len > 1 {
            assert_eq!(actual[1], expected.tasks[1]);
        }
        if expected.len > 2 {
            assert_eq!(actual[2], expected.tasks[2]);
        }
    }

    fn exercise_registry_step(
        registry: &mut TaskRegistry<u8>,
        expected: &mut ExpectedRegistry,
        close: bool,
        task: u8,
    ) {
        if close {
            match expected.phase {
                RegistryPhase::Accepting => {
                    let ShutdownAdmission::Lead(transferred) = registry.begin_shutdown() else {
                        panic!("the first shutdown caller must lead");
                    };
                    assert_task_prefix(&transferred, expected);
                    expected.len = 0;
                    expected.phase = RegistryPhase::Draining;
                }
                RegistryPhase::Draining => {
                    assert_eq!(registry.begin_shutdown(), ShutdownAdmission::Wait);
                }
                RegistryPhase::Complete(()) => {
                    assert_eq!(registry.begin_shutdown(), ShutdownAdmission::Complete(()));
                }
            }
        } else {
            let builder_called = std::cell::Cell::new(false);
            let admitted = registry.register_with(|| {
                builder_called.set(true);
                task
            });
            let accepting = expected.phase == RegistryPhase::Accepting;
            assert_eq!(admitted, accepting);
            assert_eq!(builder_called.get(), accepting);
            if admitted {
                expected.tasks[expected.len] = task;
                expected.len += 1;
            }
        }
        assert_eq!(registry.phase, expected.phase);
        assert_task_prefix(&registry.tasks, expected);
    }

    /// @exhaustive [bool; 3](8) = 8
    /// @obligation service_lifecycle.shutdown_fences_task_registration
    #[test]
    fn shutdown_registry_fences_registration_and_transfers_exactly_once() {
        // Cause/effect graph: C1 the registry is Accepting; C2 any of three
        // ordered operations begins shutdown; C3 a builder has an observable
        // effect; C4 finish is published. Effects: E1 registration while C1 runs
        // the builder once and appends in order; E2 the first C2 transfers the
        // exact current sequence; E3 later C2 receives Wait and no second transfer;
        // E4 every post-C2 registration rejects without C3; E5 C4 admits exact
        // Complete. Decision table: R1=C1+register -> E1;
        // R2=C1+C2 -> E2; R3=!C1+C2+!C4 -> E3;
        // R4=!C1+register+C3 -> E4; R5=C4+C2 -> E5.
        // Three enumerated positions exhaust every first-shutdown placement; the
        // forced shutdown, late registration, waiting and finish calls close all rows.
        // R5 updates the independent model after finish, then reuses the same
        // step to exercise Complete and check the empty task prefix and phase.
        for bits in 0_u8..8 {
            let closes = [bits & 1 != 0, bits & 2 != 0, bits & 4 != 0];
            let mut registry = TaskRegistry::<u8>::new();
            let mut expected = ExpectedRegistry {
                tasks: [0; 3],
                len: 0,
                phase: RegistryPhase::Accepting,
            };
            exercise_registry_step(&mut registry, &mut expected, closes[0], 0);
            exercise_registry_step(&mut registry, &mut expected, closes[1], 1);
            exercise_registry_step(&mut registry, &mut expected, closes[2], 2);

            match registry.begin_shutdown() {
                ShutdownAdmission::Lead(transferred) => {
                    assert_eq!(expected.phase, RegistryPhase::Accepting);
                    assert_task_prefix(&transferred, &expected);
                }
                ShutdownAdmission::Wait => assert_eq!(expected.phase, RegistryPhase::Draining),
                ShutdownAdmission::Complete(()) => panic!("the drain was not completed"),
            }
            assert_eq!(registry.phase, RegistryPhase::Draining);
            assert!(registry.tasks.is_empty());

            let late_builder_called = std::cell::Cell::new(false);
            assert!(!registry.register_with(|| {
                late_builder_called.set(true);
                u8::MAX
            }));
            assert!(!late_builder_called.get());
            assert_eq!(registry.begin_shutdown(), ShutdownAdmission::Wait);
            registry.finish_shutdown(());
            expected.phase = RegistryPhase::Complete(());
            expected.len = 0;
            exercise_registry_step(&mut registry, &mut expected, true, 0);
        }
    }

    /// @exhaustive StartupRole(3) x StartupComponent(4) = 12
    /// @obligation service_lifecycle.startup_wiring_is_exact_for_every_service_role
    #[test]
    fn startup_wiring_is_exact_for_every_service_role() {
        for role in EVERY_STARTUP_ROLE {
            for component in EVERY_STARTUP_COMPONENT {
                let expected = match role {
                    StartupRole::AllInOne => true,
                    StartupRole::Control => component == StartupComponent::Control,
                    StartupRole::Coordinator => matches!(
                        component,
                        StartupComponent::Resources | StartupComponent::Coordinator
                    ),
                };
                assert_eq!(startup_requires(role, component), expected);
            }
        }
    }

    /// @exhaustive StartupRole(3) x u8(256) x StartupComponent(4) = 3072
    /// @obligation service_lifecycle.startup_wiring_requires_every_role_owned_component
    #[test]
    fn startup_wiring_requires_every_role_owned_component() {
        for role in EVERY_STARTUP_ROLE {
            for components in u8::MIN..=u8::MAX {
                if startup_wiring_is_exact(role as u8, components) {
                    for component in EVERY_STARTUP_COMPONENT {
                        assert_eq!(
                            components & component.bit() != 0,
                            startup_requires(role, component)
                        );
                    }
                }
            }
        }
    }

    /// @exhaustive u8(256) x u8(256) = 65536
    /// @obligation service_lifecycle.startup_wiring_fails_closed_for_unknown_missing_or_extra_authority
    #[test]
    fn startup_wiring_fails_closed_for_unknown_missing_or_extra_authority() {
        for role_discriminant in u8::MIN..=u8::MAX {
            for components in u8::MIN..=u8::MAX {
                let admitted = startup_wiring_is_exact(role_discriminant, components);
                match StartupRole::from_discriminant(role_discriminant) {
                    Some(role) => {
                        assert_eq!(admitted, components == required_startup_components(role));
                    }
                    None => assert!(!admitted),
                }
            }
        }
    }

    /// @exhaustive ProcessRole(4) x StartupComponent(4) = 16
    /// @obligation assembly_role.process_role_projects_exact_startup_authority
    #[test]
    fn process_role_projects_exact_startup_authority() {
        for role in EVERY_PROCESS_ROLE {
            for component in EVERY_STARTUP_COMPONENT {
                let expected = match role {
                    ProcessRole::AllInOne => true,
                    ProcessRole::Control => component == StartupComponent::Control,
                    ProcessRole::Coordinator => matches!(
                        component,
                        StartupComponent::Resources | StartupComponent::Coordinator
                    ),
                    ProcessRole::Worker => false,
                };
                assert_eq!(role.owns_startup_component(component), expected);
            }
        }
    }

    /// @exhaustive StartupComponent(4) = 4
    /// @obligation assembly_role.worker_never_acquires_service_startup_or_migration_authority
    #[test]
    fn worker_never_acquires_service_startup_or_local_mount_authority() {
        for component in EVERY_STARTUP_COMPONENT {
            assert_eq!(ProcessRole::Worker.startup_role(), None);
            assert!(!ProcessRole::Worker.owns_startup_component(component));
            assert!(!ProcessRole::Worker.mounts_managed_runtime());
        }
    }

    /// @exhaustive ProcessRole(4) = 4
    /// @obligation assembly_role.local_managed_mount_requires_exact_local_worker_component
    #[test]
    fn local_managed_mount_is_exactly_the_local_worker_component() {
        for role in EVERY_PROCESS_ROLE {
            assert_eq!(
                role.mounts_managed_runtime(),
                role.owns_startup_component(StartupComponent::ColocatedWorker)
            );
            assert_eq!(role.mounts_managed_runtime(), role == ProcessRole::AllInOne);
        }
    }
}
