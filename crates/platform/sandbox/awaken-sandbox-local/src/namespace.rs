// @formal entrypoint sandbox.workspace_path_projection_is_one_logical_root_and_never_discloses_provider_host_paths
// awaken-allow(file-limit-ceiling): 1677
//! `NamespaceProvider` — the OS-native process sandbox tier: bubblewrap namespaces
//! on Linux and Seatbelt on macOS (ADR-0041 Slice 2). Unlike the lexical
//! `LocalProvider`, this tier is **tool-transparent**: an opaque process (Claude
//! Code, any CLI) is confined by the OS regardless of what it does. Linux also has
//! real sandbox-absolute bind paths; Seatbelt has no mount namespace, so macOS
//! advertises `path_fidelity = false` and translates cwd/known argv paths while
//! exporting the realized workspace/output host paths through reserved env vars.
//!
//! The launcher argv is rendered by pure functions ([`bubblewrap_argv`],
//! [`sandbox_exec_argv`]) — unit-testable without the tool installed; the actual
//! exec requires the matching OS launcher on the host.

mod repositories;

use std::path::PathBuf;
use std::process::Stdio as ProcStdio;

use async_trait::async_trait;
use awaken_agent_channel::{AgentChannel, SplitChannel};
use awaken_local_process::LocalProcess;
use awaken_provisioning_contract as pc;
use awaken_sandbox_control::{SANDBOX_CONTROL_DIRECTORY_PATH, SandboxControlServiceKind};
use tokio::process::Command as TokioCommand;

use std::sync::Arc;

use crate::provider::{resolve_source, verify};
use crate::read_only_tree::materialize_read_only_tree_at;
use crate::{
    DiscoveredSkillFile, IsolatedRoot, list_files_at, provision_repo_at_with_roots,
    push_repo_to_at, scan_skill_dir_at,
};
use awaken_resource_contract::content_id;

mod control;
mod process;
mod seatbelt;
pub(crate) mod warm_pool;
use crate::FilesystemHandleCodec as _;
use control::{
    NamespaceControlPublicationRegistry, private_control_host_directory, private_control_mount,
};
#[cfg(target_os = "linux")]
pub(crate) use process::attach_syscall_profile as attach_workload_syscall_profile;
pub use seatbelt::sandbox_exec_argv;
#[cfg(all(test, unix))]
use seatbelt::{is_projectable_runtime_root, projected_runtime_roots};
use seatbelt::{projected_runtime_roots_for_command, single_file_executable_mount};
pub use warm_pool::{WarmNamespacePool, WarmNamespacePoolConfig};

/// Probe the actual launch profile, not only the presence of a user namespace.
/// This is deliberately not cached: installation, permissions and host policy
/// can change during a Worker incarnation. Readiness is observation, not consent
/// or a process-tree supervision attestation.
#[cfg(target_os = "linux")]
const PROBE_RUNTIME_ROOT: &str = "/usr/bin";

#[cfg(target_os = "linux")]
fn linux_probe_argv() -> Vec<String> {
    let mut argv = bubblewrap_argv(&RenderInput {
        host_workspace: std::path::Path::new("/tmp"),
        host_outputs: std::path::Path::new("/tmp"),
        outputs_path: pc::WorkspaceLayout::OUTPUTS_ROOT,
        mounts: &[],
        env: &[],
        network: &pc::NetworkPolicy::None,
        cwd: "",
        argv: &["/usr/bin/true".to_owned()],
    });
    // Readiness must exercise the directory-fd option production runtime
    // projections require, not only namespaces and the syscall profile.
    let position = argv.iter().position(|argument| argument == "--").unwrap();
    argv.splice(
        position..position,
        [
            "--ro-bind-fd".to_owned(),
            process::runtime_root_fd(0)
                .expect("first runtime descriptor")
                .to_string(),
            PROBE_RUNTIME_ROOT.to_owned(),
        ],
    );
    argv
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[expect(
    clippy::disallowed_methods,
    reason = "the local Sandbox provider passes the host PATH and passthrough variables to the processes it launches"
)]
async fn run_native_probe_argv(argv: &[String], timeout: std::time::Duration) -> bool {
    use pc::{ProcessHandle as _, Signal};
    if timeout.is_zero() {
        return false;
    }
    let Some(program) = argv.first() else {
        return false;
    };
    let Ok(launcher) = awaken_local_process::resolve_operator_launcher(program) else {
        return false;
    };
    let mut command = TokioCommand::new(launcher);
    #[cfg(target_os = "linux")]
    {
        let roots = if argv.iter().any(|argument| argument == "--ro-bind-fd") {
            let Ok(root) = awaken_fs_durability::ProjectionRoot::capture(std::path::Path::new(
                PROBE_RUNTIME_ROOT,
            )) else {
                return false;
            };
            vec![root]
        } else {
            Vec::new()
        };
        if process::attach_syscall_profile(
            &mut command,
            awaken_local_process::seccomp::SyscallProfile::Namespace,
            roots,
        )
        .is_err()
        {
            return false;
        }
    }
    command
        .args(&argv[1..])
        .env_clear()
        .stdin(ProcStdio::null())
        .stdout(ProcStdio::null())
        .stderr(ProcStdio::null());
    // The launcher must be resolved from the same operator PATH as production,
    // not the libc default search path selected by env_clear. No HOME, loader
    // hooks or credential environment accompanies that executable lookup.
    if let Some(path) = std::env::var_os("PATH") {
        command.env("PATH", path);
    }
    let Ok(process) = LocalProcess::spawn(&mut command) else {
        return false;
    };
    match tokio::time::timeout(timeout, process.wait()).await {
        Ok(Ok(status)) => status.code == Some(0),
        Ok(Err(_)) => false,
        Err(_) => {
            let _ = process.signal(Signal::Kill).await;
            // A stop request is not evidence of quiescence. Probe failure never
            // becomes readiness, even when this bounded cleanup cannot finish.
            let _ = tokio::time::timeout(timeout, process.wait()).await;
            false
        }
    }
}

/// Run the actual throwaway isolation probe: bwrap (Linux) / `sandbox-exec` (macOS)
/// must run a trivial confined `true` here.
async fn run_os_native_probe() -> bool {
    #[cfg(target_os = "macos")]
    let argv = {
        sandbox_exec_argv(&RenderInput {
            host_workspace: std::path::Path::new("/private/var/empty"),
            host_outputs: std::path::Path::new("/private/var/empty"),
            outputs_path: pc::WorkspaceLayout::OUTPUTS_ROOT,
            mounts: &[],
            env: &[],
            network: &pc::NetworkPolicy::None,
            cwd: "",
            argv: &["/usr/bin/true".to_string()],
        })
    };
    #[cfg(target_os = "linux")]
    let argv = linux_probe_argv();
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    {
        run_native_probe_argv(&argv, std::time::Duration::from_secs(3)).await
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    {
        false
    }
}

/// One realized bind for the launcher: a host path exposed at a sandbox path.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RenderMount {
    pub host: PathBuf,
    pub dest: String,
    pub read_only: bool,
    pub boundary: RenderMountBoundary,
}

/// Namespace policy owned by the mount's domain, kept separate from byte access.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum RenderMountBoundary {
    #[default]
    General,
    /// A MemoryStore child bind whose `/mnt/memory` parent must remain read-only.
    ManagedMemoryStore,
    /// Runtime-owned rendezvous projected read-only into the workload.
    PrivateRendezvous,
}

/// Everything the pure launcher renderers need. Host paths appear only here (a
/// renderer input), never in the neutral contract (G3).
pub struct RenderInput<'a> {
    pub host_workspace: &'a std::path::Path,
    pub host_outputs: &'a std::path::Path,
    pub outputs_path: &'a str,
    pub mounts: &'a [RenderMount],
    pub env: &'a [(String, String)],
    pub network: &'a pc::NetworkPolicy,
    pub cwd: &'a str,
    pub argv: &'a [String],
}

fn s(v: impl Into<String>) -> String {
    v.into()
}

fn sandbox_mount_destination(dest: &str) -> String {
    if dest.starts_with('/') {
        dest.to_string()
    } else {
        pc::WorkspaceLayout::child(dest)
    }
}

fn workspace_relative(logical: &str) -> &str {
    pc::WorkspaceLayout::relative(logical)
        .or_else(|| logical.strip_prefix("workspace/"))
        .or_else(|| (logical == "workspace").then_some(""))
        .unwrap_or_else(|| logical.trim_start_matches('/'))
}

/// A poisoned mount layout refuses every launch and mount change that reads it.
fn layout_poisoned(poisoned: awaken_sync::LockPoisoned) -> pc::SandboxError {
    pc::SandboxError::backend("namespace layout", poisoned)
}

fn host_projection_path(
    root: &IsolatedRoot,
    host_workspace: &std::path::Path,
    logical: &str,
) -> Result<PathBuf, pc::SandboxError> {
    if !logical.starts_with('/') || pc::WorkspaceLayout::contains(logical) {
        IsolatedRoot::new(host_workspace)
            .resolve(workspace_relative(logical))
            .map_err(pc::SandboxError::from)
    } else {
        root.resolve(logical).map_err(pc::SandboxError::from)
    }
}

fn replay_render_layout(
    root: &IsolatedRoot,
    host_workspace: &std::path::Path,
    spec: &pc::SandboxSpec,
) -> Result<Vec<RenderMount>, pc::SandboxError> {
    let mut layout = spec
        .mounts
        .iter()
        .map(|mount| {
            Ok(RenderMount {
                host: host_projection_path(root, host_workspace, &mount.mount_path)?,
                dest: mount.mount_path.clone(),
                read_only: mount.access == pc::MountAccess::ReadOnly,
                boundary: if matches!(mount.source, pc::MountSource::MemoryStore { .. }) {
                    RenderMountBoundary::ManagedMemoryStore
                } else {
                    RenderMountBoundary::General
                },
            })
        })
        .collect::<Result<Vec<_>, pc::SandboxError>>()?;
    if let Some(directory) = control_directory_for(root, &spec.control_services)? {
        layout.push(private_control_mount(directory));
    }
    Ok(layout)
}

fn control_directory_for(
    root: &IsolatedRoot,
    control_services: &std::collections::BTreeSet<SandboxControlServiceKind>,
) -> Result<Option<PathBuf>, pc::SandboxError> {
    if control_services.contains(&SandboxControlServiceKind::RepositoryGitCredential) {
        private_control_host_directory(root).map(Some)
    } else {
        Ok(None)
    }
}

/// Host system roots every Namespace launch sees read-only.
const NAMESPACE_SYSTEM_ROOTS: [&str; 6] = ["/usr", "/bin", "/sbin", "/lib", "/lib64", "/etc"];

/// Host resolver runtime directories. `/etc/resolv.conf` is commonly a symlink
/// into one of them, so binding `/etc` alone leaves a dangling link and an
/// unrestricted namespace fails DNS with EAI_AGAIN. They also hold the
/// resolver's own AF_UNIX endpoints (systemd-resolved's varlink
/// `io.systemd.Resolve`), and a read-only bind does not stop `connect(2)` on a
/// socket inode: projected into a networkless namespace they would resolve any
/// name through the host and turn `--unshare-net` into a DNS channel. Only the
/// policy that already shares the host network namespace receives them.
fn resolver_runtime_roots(network: &pc::NetworkPolicy) -> &'static [&'static str] {
    match network {
        pc::NetworkPolicy::Unrestricted => &["/run/systemd/resolve", "/run/NetworkManager"],
        pc::NetworkPolicy::Allowlist { .. } | pc::NetworkPolicy::None => &[],
    }
}

/// Render a `bwrap` command line (unprivileged, Linux). Deterministic and pure.
/// Layout: unshare namespaces, mount `/proc` `/dev` `/tmp`, read-only-bind the
/// host userland (so interpreters exist), bind the workspace and outputs, bind
/// each declared mount (ro/rw), inject reserved + user env, `--chdir`, then `--`
/// and the program argv.
#[must_use]
pub fn bubblewrap_argv(input: &RenderInput) -> Vec<String> {
    let mut a = vec![s("bwrap")];
    a.extend(
        awaken_local_process::BUBBLEWRAP_PROCESS_BOUNDARY
            .into_iter()
            .map(s),
    );
    a.extend(["--unshare-ipc", "--unshare-uts"].into_iter().map(s));
    // The launch maps the compiled workload syscall profile onto these fds.
    a.extend(awaken_local_process::bubblewrap_seccomp_args());
    match input.network {
        pc::NetworkPolicy::Unrestricted => {} // share the host network namespace
        _ => a.push(s("--unshare-net")),
    }
    a.extend(["--proc", "/proc"].into_iter().map(s));
    a.extend(["--dev", "/dev"].into_iter().map(s));
    a.extend(["--tmpfs", "/tmp"].into_iter().map(s));
    let managed_memory_destinations = input
        .mounts
        .iter()
        .filter(|mount| mount.boundary == RenderMountBoundary::ManagedMemoryStore)
        .map(|mount| sandbox_mount_destination(&mount.dest))
        .filter(|dest| dest.starts_with("/mnt/memory/"))
        .collect::<Vec<_>>();
    if !managed_memory_destinations.is_empty() {
        // Managed Agents reserves the parent as a read-only directory while
        // each named Store bind independently carries its declared RO/RW mode.
        // Create every bind target before sealing the parent; later child bind
        // mounts may still be writable without widening the parent directory.
        a.extend([s("--dir"), s("/mnt")]);
        // `--remount-ro` requires a mount point, so the reserved parent is an
        // empty tmpfs rather than a directory on bubblewrap's root mount.
        a.extend([s("--tmpfs"), s("/mnt/memory")]);
        let mut directories = std::collections::BTreeSet::new();
        for destination in &managed_memory_destinations {
            let mut current = String::new();
            for component in destination.trim_start_matches('/').split('/') {
                current.push('/');
                current.push_str(component);
                if current.starts_with("/mnt/memory/") {
                    directories.insert(current.clone());
                }
            }
        }
        for directory in directories {
            a.extend([s("--dir"), directory]);
        }
        a.extend([s("--remount-ro"), s("/mnt/memory")]);
    }
    if input
        .mounts
        .iter()
        .any(|mount| mount.boundary == RenderMountBoundary::PrivateRendezvous)
    {
        a.extend([s("--dir"), s("/run")]);
        a.extend([s("--dir"), s("/run/awaken")]);
        a.extend([s("--dir"), s(SANDBOX_CONTROL_DIRECTORY_PATH)]);
    }
    // The `-try` form stays portable when a root is absent on this host.
    for &dir in NAMESPACE_SYSTEM_ROOTS
        .iter()
        .chain(resolver_runtime_roots(input.network))
    {
        a.push(s("--ro-bind-try"));
        a.push(s(dir));
        a.push(s(dir));
    }
    // A projected PATH may name an operator-managed runtime outside the system
    // roots above (NVM, ~/.local/bin, etc.). Expose only those explicitly
    // allowlisted PATH roots read-only. NVM's bin entries symlink into the
    // sibling lib tree, so bind the complete version root.
    let runtime_roots = projected_runtime_roots_for_command(input.env, input.argv);
    for root in &runtime_roots {
        a.push(s("--ro-bind-try"));
        a.push(root.clone());
        a.push(root.clone());
    }
    // Single-binary self-reexec (e.g. `~/awaken` or `/tmp/awaken`): when the
    // executable's parent directory is not a projectable runtime root, expose
    // ONLY that exact file read-only without exposing sibling host files.
    if let Some(executable) = single_file_executable_mount(input.argv, &runtime_roots) {
        let path = executable.to_string_lossy().into_owned();
        a.push(s("--ro-bind-try"));
        a.push(path.clone());
        a.push(path);
    }
    a.push(s("--bind"));
    a.push(input.host_workspace.to_string_lossy().into_owned());
    a.push(s(pc::WorkspaceLayout::ROOT));
    a.push(s("--bind"));
    a.push(input.host_outputs.to_string_lossy().into_owned());
    a.push(s(input.outputs_path));
    for m in input.mounts {
        a.push(s(if m.read_only { "--ro-bind" } else { "--bind" }));
        a.push(m.host.to_string_lossy().into_owned());
        a.push(sandbox_mount_destination(&m.dest));
    }
    // Environment is supplied through the wrapper process after `env_clear`, not
    // as bwrap argv. This keeps process-secret values out of `/proc/*/cmdline`.
    a.push(s("--chdir"));
    a.push(s(if input.cwd.is_empty() {
        pc::WorkspaceLayout::ROOT
    } else {
        input.cwd
    }));
    a.push(s("--"));
    a.extend(input.argv.iter().cloned());
    a
}

/// Realizes [`NamespaceSandbox`] environments (bubblewrap tier).
pub struct NamespaceProvider {
    base: PathBuf,
    inherit_agent_stderr: bool,
    blobs: std::collections::HashMap<String, Vec<u8>>,
    file_store: Option<Arc<dyn pc::BlobSource>>,
    secret_broker: Arc<awaken_sync::LeafRwLock<Option<Arc<dyn pc::SecretBroker>>>>,
    /// Optional memory-store realizer. A FUSE-preferring mounter
    /// ([`MemoryStoreMounter::new`]) works on this tier: the store is FUSE-mounted on the
    /// host path that then binds into the bwrap namespace, so the agent reads/writes it
    /// LIVE (write-through) — the ADR-0053 item-2 splice, which survives bwrap's
    /// `--unshare-user` (the mount's owner uid is identity-mapped, so no `allow_other` is
    /// needed; proven by `namespace_provider::bwrap_splices_a_live_fuse_memory_mount…`).
    /// A copy-only mounter ([`MemoryStoreMounter::copy_only`]) is the fallback for a host
    /// without `/dev/fuse`: the store is materialized to files that bind in, harvested on
    /// dispose. The FUSE-preferring mounter degrades to copy automatically off `/dev/fuse`.
    memory_mounter: Arc<awaken_sync::LeafRwLock<Option<Arc<dyn pc::MemoryMounter>>>>,
    memory_mounts: crate::MemoryMountRegistry,
    /// Roots named by a creation claim that was dropped before it settled.
    abandoned: Arc<crate::AbandonedRealizations>,
    allowed_local_repository_roots: Arc<[PathBuf]>,
    /// Optional pre-warmed Bubblewrap sandbox pool implementing `SandboxCapacity`.
    warm_pool: Option<Arc<WarmNamespacePool>>,
    /// Optional user-selected external host directory (`--workdir`) bound as
    /// `/workspace`. Never created inside or deleted with the sandbox root.
    external_workspace: Option<PathBuf>,
}

impl NamespaceProvider {
    /// The durable handle discriminator owned by this platform's namespace
    /// adapter. Runtime-side adoption preflight consumes this same classifier,
    /// so handle validation cannot drift from the provider that later opens it.
    #[must_use]
    pub fn provider_kind() -> crate::NamespaceProviderKind {
        if cfg!(target_os = "macos") {
            crate::NamespaceProviderKind::Seatbelt
        } else {
            crate::NamespaceProviderKind::Bubblewrap
        }
    }

    pub fn new(base: impl Into<PathBuf>) -> Self {
        Self {
            base: base.into(),
            inherit_agent_stderr: false,
            blobs: std::collections::HashMap::new(),
            file_store: None,
            secret_broker: Arc::new(awaken_sync::LeafRwLock::new(None)),
            memory_mounter: Arc::new(awaken_sync::LeafRwLock::new(None)),
            memory_mounts: crate::MemoryMountRegistry::default(),
            abandoned: Arc::default(),
            allowed_local_repository_roots: Arc::from([]),
            warm_pool: None,
            external_workspace: None,
        }
    }

    /// Bind a user-selected host directory directly as `/workspace` inside the
    /// Namespace sandbox. Awaken-owned state stays under `self.base` and
    /// disposal NEVER deletes the external workspace.
    #[must_use]
    pub fn with_external_workspace(mut self, path: impl Into<PathBuf>) -> Self {
        self.external_workspace = Some(path.into());
        self
    }

    /// The configured external working directory, if any.
    #[must_use]
    pub fn external_workspace(&self) -> Option<&std::path::Path> {
        self.external_workspace.as_deref()
    }

    fn resolve_host_workspace(&self, root: &IsolatedRoot) -> Result<PathBuf, pc::SandboxError> {
        match &self.external_workspace {
            Some(external) => crate::validate_external_workspace_disjoint(root.root(), external),
            None => root
                .resolve(pc::WorkspaceLayout::ROOT)
                .map_err(pc::SandboxError::from),
        }
    }

    /// Configure operator-whitelisted host directories for local `file://` bare Git repos.
    #[must_use]
    pub fn with_allowed_local_repository_roots(mut self, roots: Vec<PathBuf>) -> Self {
        self.allowed_local_repository_roots = Arc::from(roots);
        self
    }

    /// Attach a pre-warmed Bubblewrap sandbox pool (`SandboxCapacity`) to this
    /// provider so poolable Sessions check out an already-running `bwrap` Hand
    /// with zero cold-fork latency.
    #[must_use]
    pub fn with_warm_pool(mut self, pool: Arc<WarmNamespacePool>) -> Self {
        self.warm_pool = Some(pool);
        self
    }

    /// Return the installed warm pool, if any.
    #[must_use]
    pub fn warm_pool(&self) -> Option<&Arc<WarmNamespacePool>> {
        self.warm_pool.as_ref()
    }
    /// Every sandbox root a cancelled creation left behind on this provider,
    /// for the reconciler to read the durable marker of.
    #[must_use]
    pub fn abandoned_realizations(&self) -> Arc<crate::AbandonedRealizations> {
        Arc::clone(&self.abandoned)
    }

    /// Select whether an opaque agent child inherits the host stderr.
    #[must_use]
    pub fn with_agent_stderr(mut self, inherit: bool) -> Self {
        self.inherit_agent_stderr = inherit;
        self
    }

    #[must_use]
    pub fn inherits_agent_stderr(&self) -> bool {
        self.inherit_agent_stderr
    }

    #[must_use]
    pub fn with_blob(mut self, id: impl Into<String>, bytes: impl Into<Vec<u8>>) -> Self {
        self.blobs.insert(id.into(), bytes.into());
        self
    }

    /// Resolve `File`/`Resource` mounts from a content-addressed store.
    #[must_use]
    pub fn with_blob_source(mut self, store: Arc<dyn pc::BlobSource>) -> Self {
        self.file_store = Some(store);
        self
    }

    #[must_use]
    pub fn with_secret_broker(self, broker: Arc<dyn pc::SecretBroker>) -> Self {
        self.install_secret_broker(broker);
        self
    }

    pub fn install_secret_broker(&self, broker: Arc<dyn pc::SecretBroker>) {
        *self.secret_broker.write() = Some(broker);
    }

    /// Realize `MemoryStore` mounts via an injected mounter. It uses live FUSE where
    /// the platform supports it and automatically copy+harvests otherwise. Without
    /// a mounter, a `MemoryStore` mount fails loud.
    #[must_use]
    pub fn with_memory_mounter(self, mounter: Arc<dyn pc::MemoryMounter>) -> Self {
        self.install_memory_mounter(mounter);
        self
    }

    pub fn install_memory_mounter(&self, mounter: Arc<dyn pc::MemoryMounter>) {
        *self.memory_mounter.write() = Some(mounter);
    }

    /// Static capability evidence shared by provider admission and owners of an
    /// already-created namespace environment.
    pub fn capabilities() -> pc::SandboxCapabilities {
        awaken_session_environment_contract::namespace_capabilities()
    }

    /// Realize the mounts under `root`, all-or-nothing: any failure reaps the tree.
    /// The caller retains every acquired Memory guard immediately, including a
    /// guard whose post-mount validation fails, so compensation cannot consume
    /// or silently discard a failed teardown.
    async fn realize_layout(
        &self,
        root: &IsolatedRoot,
        host_workspace: &std::path::Path,
        spec: &pc::SandboxSpec,
        memory_mounts: &mut crate::MemoryMountState,
        memory_materializations: &mut Vec<pc::MemoryMaterializationEvidence>,
        mutation_guard: &crate::realization_marker::ProviderCreationGuard<'_>,
    ) -> Result<(Vec<RenderMount>, Vec<pc::RealizedMount>), pc::SandboxError> {
        let root_identity = mutation_guard.root_identity()?.ok_or_else(|| {
            pc::SandboxError::invalid("namespace layout has no exact admitted root identity")
        })?;
        let mut layout = Vec::new();
        let mut realized = Vec::new();
        for req in &spec.mounts {
            let host = host_projection_path(root, host_workspace, &req.mount_path)?;
            if matches!(req.source, pc::MountSource::CacheVolume { .. }) {
                return Err(pc::SandboxError::unsupported(format!(
                    "mount {:?}: cache_volume is not supported by the local OS sandbox",
                    req.mount_id
                )));
            }
            // memory_store is a keyed store, not a byte blob (ADR-0038/0053): the mounter
            // realizes it at `host` (a live FUSE mount with a FUSE-preferring mounter, or
            // materialized files on the copy fallback) which then binds into the namespace
            // — live write-through FUSE-in-bwrap works (ADR-0053 item 2); copy harvests on
            // dispose.
            let is_memory = matches!(&req.source, pc::MountSource::MemoryStore { .. });
            if is_memory {
                mutation_guard.validate_before_mutation()?;
            }
            let memory =
                crate::mount_memory_requirement(&self.memory_mounter, req, &host, memory_mounts)
                    .await?;
            // The external mounter may finish after the admission observed
            // above. Revalidate under the same held creation guard before the
            // realized mode/evidence can enter the completion receipt.
            if memory.is_some() {
                mutation_guard.validate_before_mutation()?;
            }
            if let Some((mount, materialization)) = memory {
                layout.push(RenderMount {
                    host,
                    dest: req.mount_path.clone(),
                    read_only: req.access == pc::MountAccess::ReadOnly,
                    boundary: RenderMountBoundary::ManagedMemoryStore,
                });
                realized.push(mount);
                if let Some(materialization) = materialization {
                    memory_materializations.push(materialization);
                }
                continue;
            }
            let secret_broker = self.secret_broker.read().clone();
            if secret_broker.is_some()
                && matches!(req.source, pc::MountSource::Secret { .. })
                && req.access == pc::MountAccess::ReadWrite
            {
                return Err(pc::SandboxError::unsupported(
                    "the Namespace provider cannot write back a brokered writable Secret mount",
                ));
            }
            mutation_guard.validate_before_mutation()?;
            let bytes = resolve_source(
                &req.source,
                &self.blobs,
                &self.file_store,
                secret_broker.as_ref(),
            )
            .await?;
            match &bytes {
                Some(bytes) => {
                    verify(&req.source, bytes)?; // fail closed on content-hash mismatch
                    let relative = host.strip_prefix(root.root()).map_err(|_| {
                        pc::SandboxError::invalid("namespace mount escaped its exact sandbox root")
                    })?;
                    mutation_guard.with_mutation(|| {
                        awaken_fs_durability::write_relative_file_atomic(
                            root.root(),
                            root_identity,
                            relative,
                            bytes,
                            0o600,
                        )
                        .map_err(|error| pc::SandboxError::backend("realize_layout", error))
                    })?;
                }
                None if req.required => {
                    return Err(pc::SandboxError::not_found(format!(
                        "required mount {:?} has no resolvable source",
                        req.mount_id
                    )));
                }
                None => {
                    let relative = host.strip_prefix(root.root()).map_err(|_| {
                        pc::SandboxError::invalid("namespace mount escaped its exact sandbox root")
                    })?;
                    mutation_guard.with_mutation(|| {
                        awaken_fs_durability::write_relative_file_atomic(
                            root.root(),
                            root_identity,
                            relative,
                            b"",
                            0o600,
                        )
                        .map_err(|error| pc::SandboxError::backend("realize_layout", error))
                    })?;
                }
            }
            layout.push(RenderMount {
                host: host.clone(),
                dest: req.mount_path.clone(),
                read_only: req.access == pc::MountAccess::ReadOnly,
                boundary: RenderMountBoundary::General,
            });
            realized.push(pc::RealizedMount {
                mount_id: req.mount_id.clone(),
                mount_path: req.mount_path.clone(),
                access: req.access,
                realization: pc::Realization::Bind,
                content_hash: bytes.as_ref().map(|b| content_id(b)),
            });
        }
        Ok((layout, realized))
    }
}

mod provider;

impl NamespaceProvider {
    // Relocated from the Sandbox/SandboxProvider trait: the unfenced ports
    // are no longer a trait obligation or a reachable escape hatch. They stay
    // as this type's own implementation detail, used by its fenced edges.
    pub async fn create(
        &self,
        spec: &pc::SandboxSpec,
    ) -> Result<Box<dyn pc::Sandbox>, pc::SandboxError> {
        Ok(Box::new(self.create_sandbox(spec).await?))
    }
    pub async fn adopt(
        &self,
        handle: &pc::SandboxHandle,
    ) -> Result<Box<dyn pc::Sandbox>, pc::SandboxError> {
        Ok(Box::new(self.adopt_sandbox(handle).await?))
    }
}

impl NamespaceProvider {
    /// Realize a sandbox and return the concrete [`NamespaceSandbox`], so a caller
    /// can use the tool-transparent [`NamespaceSandbox::spawn_agent`] capability.
    /// The trait `create` delegates here and boxes the result.
    pub async fn create_sandbox(
        &self,
        spec: &pc::SandboxSpec,
    ) -> Result<NamespaceSandbox, pc::SandboxError> {
        self.create_sandbox_inner(spec, None, None).await
    }

    /// Realize a current durable Namespace sandbox under one aggregate-owned
    /// fence. Its marker writes, root mutations and Ready publication run inside
    /// the borrowed authority's synchronous critical section, as the Local
    /// provider's do ([`crate::LocalProvider::create_sandbox_for_effect`]), and
    /// are scheduled the same way: without mounts, on a multi-thread runtime,
    /// the creation runs whole in [`tokio::task::block_in_place`], so the
    /// worker hands its queued tasks (a lease heartbeat among them) to another
    /// thread before its `fsync`s block it. Mounts resolve through async
    /// sources a caller may abandon, and a current-thread runtime has no
    /// worker to hand off to; both stay inline.
    #[expect(
        clippy::disallowed_methods,
        reason = "runs borrowed-authority fsync critical section whole in block_in_place on multi-thread runtimes"
    )]
    pub async fn create_sandbox_for_effect(
        &self,
        spec: &pc::SandboxSpec,
        effect_fence: &pc::SandboxEffectFence,
        source_handle: Option<&pc::SandboxHandle>,
        authority: &dyn pc::CurrentExecutionAuthority,
    ) -> Result<NamespaceSandbox, pc::SandboxError> {
        if let Some(handle) = source_handle {
            handle.namespace_payload(Self::provider_kind())?;
        }
        match tokio::runtime::Handle::try_current() {
            Ok(runtime)
                if spec.mounts.is_empty()
                    && matches!(
                        runtime.runtime_flavor(),
                        tokio::runtime::RuntimeFlavor::MultiThread
                    ) =>
            {
                tokio::task::block_in_place(move || {
                    runtime.block_on(self.create_sandbox_inner(
                        spec,
                        Some((effect_fence, authority)),
                        source_handle,
                    ))
                })
            }
            _ => {
                self.create_sandbox_inner(spec, Some((effect_fence, authority)), source_handle)
                    .await
            }
        }
    }

    async fn create_sandbox_inner(
        &self,
        spec: &pc::SandboxSpec,
        effect: Option<(&pc::SandboxEffectFence, &dyn pc::CurrentExecutionAuthority)>,
        source_handle: Option<&pc::SandboxHandle>,
    ) -> Result<NamespaceSandbox, pc::SandboxError> {
        pc::prepare_environment(spec, &Self::capabilities()).map_err(pc::SandboxError::from)?;
        // Neither bwrap nor the Seatbelt adapter can enforce a DNS-host allowlist;
        // refuse it rather than silently blocking all egress or allowing too much.
        if matches!(spec.network, pc::NetworkPolicy::Allowlist { .. }) {
            return Err(pc::SandboxError::unsupported(
                "local OS sandbox supports on/off egress only, not a host allowlist",
            ));
        }

        let base_env = spec.env.clone();

        let raw_root = crate::sandbox_dir(&self.base, &spec.scope);
        let memory_mounts = self.memory_mounts.owner(&raw_root);
        let realization_fingerprint = pc::SandboxRealizationFingerprint::from_spec(spec);
        let mut realization_guard = match effect {
            Some((effect_fence, authority)) => {
                crate::realization_marker::ProviderCreationGuard::current(
                    &raw_root,
                    &realization_fingerprint,
                    effect_fence,
                    source_handle
                        .map(crate::realization_marker::rebuild_source)
                        .transpose()?,
                    authority,
                )?
            }
            None if source_handle.is_none() => {
                crate::realization_marker::ProviderCreationGuard::Legacy(
                    crate::realization_marker::begin_legacy(&raw_root)?,
                )
            }
            None => {
                return Err(pc::SandboxError::fence_rejected(
                    "sandbox rebuild requires an aggregate effect fence",
                ));
            }
        };
        let raw_isolated_root = IsolatedRoot::new(raw_root.clone());
        let raw_workspace = raw_isolated_root
            .resolve(pc::WorkspaceLayout::ROOT)
            .map_err(pc::SandboxError::from)?;
        let raw_secret_paths = spec
            .mounts
            .iter()
            .filter(|mount| matches!(mount.source, pc::MountSource::Secret { .. }))
            .map(|mount| {
                host_projection_path(&raw_isolated_root, &raw_workspace, &mount.mount_path)
            })
            .collect::<Result<Vec<_>, _>>()?;

        // The completed root and mount decisions are authoritative in the marker
        // receipt. Replay preserves every surviving Bind/Copy projection and uses
        // the same MemoryMounter only to reacquire a process-owned FUSE guard; it
        // never re-extracts ordinary inputs or invents a different realization.
        if let Some(receipt) = realization_guard.completed_receipt()?.cloned() {
            let (realized, memory_materializations) =
                crate::replay_completion_receipt(spec, &receipt, pc::Realization::Bind)?;
            let raw_identity = realization_guard.root_identity()?.ok_or_else(|| {
                pc::SandboxError::invalid("Ready Namespace sandbox has no root identity")
            })?;
            let canonical_root = std::fs::canonicalize(&raw_root)
                .map_err(|error| pc::SandboxError::backend("create_sandbox_inner", error))?;
            if awaken_fs_durability::directory_identity_nofollow(&canonical_root)
                .map_err(|error| pc::SandboxError::backend("create_sandbox_inner", error))?
                != raw_identity
            {
                return Err(pc::SandboxError::conflict(
                    "namespace sandbox root changed identity during Ready replay",
                ));
            }
            let root = IsolatedRoot::new(canonical_root);
            let host_workspace = self.resolve_host_workspace(&root)?;
            let host_outputs = root
                .resolve(&spec.outputs_path)
                .map_err(pc::SandboxError::from)?;
            let secret_paths = spec
                .mounts
                .iter()
                .filter(|mount| matches!(mount.source, pc::MountSource::Secret { .. }))
                .map(|mount| host_projection_path(&root, &host_workspace, &mount.mount_path))
                .collect::<Result<Vec<_>, _>>()?;
            let layout = realization_guard
                .with_mutation(|| replay_render_layout(&root, &host_workspace, spec))?;
            let host_paths = layout
                .iter()
                .take(spec.mounts.len())
                .map(|mount| mount.host.clone())
                .collect::<Vec<_>>();
            let memory_mounts = crate::replay_memory_mount_guards(
                &self.memory_mounter,
                memory_mounts,
                spec,
                &realized,
                &host_paths,
                || realization_guard.validate_memory_replay(),
            )
            .await?;
            let control_directory = layout
                .iter()
                .find(|mount| mount.boundary == RenderMountBoundary::PrivateRendezvous)
                .map(|mount| mount.host.clone());
            let realization = match realization_guard.complete(&receipt) {
                Ok(realization) => realization,
                Err(cause) => {
                    let teardown = memory_mounts
                        .lock()
                        .await
                        .release_unconfirmed(|| realization_guard.validate_memory_replay())
                        .await;
                    return Err(match teardown {
                        Ok(()) => cause,
                        Err(teardown) => cause.map_detail(|detail| format!("Namespace Ready replay publication failed: {detail}; Memory replay teardown failed: {teardown}"
                        )),
                    });
                }
            };
            return Ok(NamespaceSandbox {
                id: spec.scope.clone(),
                realization_root: raw_root,
                root,
                outputs_path: spec.outputs_path.clone(),
                host_workspace,
                host_outputs,
                base_env,
                inherit_agent_stderr: self.inherit_agent_stderr,
                secret_broker: self.secret_broker.clone(),
                network: spec.network.clone(),
                control_services: spec.control_services.clone(),
                control_directory,
                control_publication: Arc::new(NamespaceControlPublicationRegistry::default()),
                layout: awaken_sync::InvariantRwLock::new(layout),
                realized,
                secret_paths,
                memory_mounts,
                memory_materializations: awaken_sync::LeafLock::new(memory_materializations),
                memory_reconciliation_ack: pc::MemoryReconciliationAck::default(),
                memory_mounter: self.memory_mounter.clone(),
                realization,
                terminal_removal: tokio::sync::Mutex::new(None),
                owned_paths: awaken_sync::LeafLock::new(
                    spec.mounts.iter().map(|m| m.mount_path.clone()).collect(),
                ),
                adopted_handle: None,
                allowed_local_repository_roots: Arc::clone(&self.allowed_local_repository_roots),
                #[cfg(target_os = "linux")]
                owned_executions: awaken_sync::LeafLock::new(Vec::new()),
                prewarmed_hand: tokio::sync::Mutex::new(None),
            });
        }
        crate::memory_mount::prepare_memory_before_root(&memory_mounts, &realization_guard).await?;
        if realization_guard.is_incomplete() {
            realization_guard.with_authority(|| {
                crate::shred_secret_paths_at(
                    &raw_isolated_root,
                    realization_guard.root_identity()?,
                    &raw_secret_paths,
                )
            })?;
        }
        realization_guard.prepare_root()?;
        let mut memory_state = memory_mounts.lock().await;
        let mut memory_materializations = Vec::new();
        let realization = async {
            // `/var` is a symlink to `/private/var` on macOS. Seatbelt evaluates some
            // operations against the canonical vnode path, so build every rule/env/cwd
            // from one canonical root or write grants can miss their target.
            let raw_identity = awaken_fs_durability::directory_identity_nofollow(&raw_root)
                .map_err(|error| pc::SandboxError::backend("create_sandbox_inner", error))?;
            let canonical_root = std::fs::canonicalize(&raw_root)
                .map_err(|error| pc::SandboxError::backend("create_sandbox_inner", error))?;
            if awaken_fs_durability::directory_identity_nofollow(&canonical_root)
                .map_err(|error| pc::SandboxError::backend("create_sandbox_inner", error))?
                != raw_identity
            {
                return Err(pc::SandboxError::conflict(
                    "namespace sandbox root changed identity during canonicalization",
                ));
            }
            let root = IsolatedRoot::new(canonical_root);
            let host_workspace = self.resolve_host_workspace(&root)?;
            let secret_paths = spec
                .mounts
                .iter()
                .filter(|mount| matches!(mount.source, pc::MountSource::Secret { .. }))
                .map(|mount| host_projection_path(&root, &host_workspace, &mount.mount_path))
                .collect::<Result<Vec<_>, _>>()?;
            let host_outputs = root
                .resolve(&spec.outputs_path)
                .map_err(pc::SandboxError::from)?;
            let mut prewarmed_hand = None;
            let mut dirs_from_warm_pool = false;
            if source_handle.is_none()
                && self.external_workspace.is_none()
                && let Some(pool) = self.warm_pool.as_ref()
                && warm_pool::poolable_namespace_shape(spec).is_some()
            {
                if let Some(mut checked_out) = pool.try_checkout(spec).await {
                    let parent_ready = if let Some(outputs_parent) = host_outputs.parent()
                        && outputs_parent != root.root()
                        && let Ok(rel_parent) = outputs_parent.strip_prefix(root.root())
                    {
                        realization_guard
                            .with_mutation(|| {
                                awaken_fs_durability::create_relative_directory_all(
                                    root.root(),
                                    raw_identity,
                                    rel_parent,
                                )
                                .map_err(|error| {
                                    pc::SandboxError::backend("create_sandbox_inner", error)
                                })
                            })
                            .is_ok()
                    } else {
                        true
                    };
                    let moved_ws = parent_ready
                        && std::fs::rename(&checked_out.workspace_dir, &host_workspace).is_ok();
                    let moved_out = moved_ws
                        && std::fs::rename(&checked_out.outputs_dir, &host_outputs).is_ok();
                    if moved_out {
                        let _ = std::fs::remove_dir(&checked_out.dir);
                        prewarmed_hand = checked_out.hand.take();
                        dirs_from_warm_pool = true;
                    } else {
                        if moved_ws {
                            let _ = std::fs::rename(&host_workspace, &checked_out.workspace_dir);
                        }
                        checked_out.retire();
                    }
                } else {
                    pool.ensure_auto_warm(spec);
                }
            }
            if !dirs_from_warm_pool {
                if self.external_workspace.is_none() {
                    realization_guard.with_mutation(|| {
                        awaken_fs_durability::create_relative_directory_all(
                            root.root(),
                            raw_identity,
                            std::path::Path::new(pc::WorkspaceLayout::ROOT.trim_start_matches('/')),
                        )
                        .map_err(|error| pc::SandboxError::backend("create_sandbox_inner", error))
                    })?;
                }
                realization_guard.with_mutation(|| {
                    awaken_fs_durability::create_relative_directory_all(
                        root.root(),
                        raw_identity,
                        std::path::Path::new(spec.outputs_path.trim_start_matches('/')),
                    )
                    .map_err(|error| pc::SandboxError::backend("create_sandbox_inner", error))
                })?;
            }

            // Only incomplete creation reaches materialization. Ready returned
            // above by projecting its receipt without rewriting Agent bytes.
            let (mut layout, realized) = self
                .realize_layout(
                    &root,
                    &host_workspace,
                    spec,
                    &mut memory_state,
                    &mut memory_materializations,
                    &realization_guard,
                )
                .await?;
            let control_directory = realization_guard
                .with_mutation(|| control_directory_for(&root, &spec.control_services))?;
            if let Some(directory) = control_directory.clone() {
                layout.push(private_control_mount(directory));
            }
            let receipt = crate::realization_marker::RealizationCompletionReceipt::new(
                &realized,
                memory_materializations.clone(),
            )?;
            let (realized, canonical_materializations) =
                crate::replay_completion_receipt(spec, &receipt, pc::Realization::Bind)?;
            memory_materializations = canonical_materializations;
            Ok::<_, pc::SandboxError>((
                root,
                host_workspace,
                host_outputs,
                layout,
                realized,
                secret_paths,
                control_directory,
                receipt,
                prewarmed_hand,
            ))
        }
        .await;
        let (
            root,
            host_workspace,
            host_outputs,
            layout,
            realized,
            secret_paths,
            control_directory,
            receipt,
            prewarmed_hand,
        ) = match realization {
            Ok(realization) => realization,
            Err(cause) => {
                return Err(crate::compensate_creation_failure(
                    realization_guard,
                    &mut memory_state,
                    &raw_isolated_root,
                    &raw_secret_paths,
                    "namespace realization",
                    cause,
                )
                .await);
            }
        };
        let realization = match realization_guard.complete(&receipt) {
            Ok(realization) => realization,
            Err(cause) => {
                return Err(crate::compensate_creation_failure(
                    realization_guard,
                    &mut memory_state,
                    &raw_isolated_root,
                    &raw_secret_paths,
                    "namespace Ready publication",
                    cause,
                )
                .await);
            }
        };

        realization_guard.with_authority(|| {
            memory_state.confirm_all();
            Ok(())
        })?;
        drop(memory_state);
        Ok(NamespaceSandbox {
            id: spec.scope.clone(),
            realization_root: raw_root,
            root,
            outputs_path: spec.outputs_path.clone(),
            host_workspace,
            host_outputs,
            base_env,
            inherit_agent_stderr: self.inherit_agent_stderr,
            secret_broker: self.secret_broker.clone(),
            network: spec.network.clone(),
            control_services: spec.control_services.clone(),
            control_directory,
            control_publication: Arc::new(NamespaceControlPublicationRegistry::default()),
            layout: awaken_sync::InvariantRwLock::new(layout),
            realized,
            secret_paths,
            memory_mounts,
            memory_materializations: awaken_sync::LeafLock::new(memory_materializations),
            memory_reconciliation_ack: pc::MemoryReconciliationAck::default(),
            memory_mounter: self.memory_mounter.clone(),
            realization,
            terminal_removal: tokio::sync::Mutex::new(None),
            owned_paths: awaken_sync::LeafLock::new(
                spec.mounts.iter().map(|m| m.mount_path.clone()).collect(),
            ),
            adopted_handle: None,
            allowed_local_repository_roots: Arc::clone(&self.allowed_local_repository_roots),
            #[cfg(target_os = "linux")]
            owned_executions: awaken_sync::LeafLock::new(Vec::new()),
            prewarmed_hand: tokio::sync::Mutex::new(prewarmed_hand),
        })
    }

    /// Re-open a namespace sandbox from its durable handle so companion
    /// capabilities operate on the Run's existing environment.
    pub async fn adopt_sandbox(
        &self,
        handle: &pc::SandboxHandle,
    ) -> Result<NamespaceSandbox, pc::SandboxError> {
        self.adopt_sandbox_inner(None, handle, pc::SandboxEffect::Unattached, None)
            .await
    }

    pub async fn adopt_sandbox_with_control_services(
        &self,
        handle: &pc::SandboxHandle,
        control_services: &std::collections::BTreeSet<SandboxControlServiceKind>,
    ) -> Result<NamespaceSandbox, pc::SandboxError> {
        self.adopt_sandbox_inner(
            None,
            handle,
            pc::SandboxEffect::Unattached,
            Some(control_services),
        )
        .await
    }

    pub async fn adopt_sandbox_for_effect(
        &self,
        spec: &pc::SandboxSpec,
        handle: &pc::SandboxHandle,
        effect_fence: &pc::SandboxEffectFence,
        authority: &dyn pc::CurrentExecutionAuthority,
    ) -> Result<NamespaceSandbox, pc::SandboxError> {
        self.adopt_sandbox_inner(
            Some(spec),
            handle,
            pc::SandboxEffect::Fenced {
                fence: effect_fence,
                authority,
            },
            None,
        )
        .await
    }

    /// Reconstruct only the exact terminal participant for a `Removing`
    /// namespace realization. Copy participants retain their exact durable
    /// evidence; an exact Ready receipt may reacquire only its process-owned
    /// FUSE guard through the canonical MemoryMounter. No launcher or ordinary
    /// adoption effect occurs on this seam.
    pub async fn prepare_terminal_sandbox_for_effect(
        &self,
        spec: &pc::SandboxSpec,
        handle: Option<&pc::SandboxHandle>,
        expected_effect_fence: Option<&pc::SandboxEffectFence>,
        terminal_effect_fence: &pc::SandboxEffectFence,
        authority: &dyn pc::CurrentExecutionAuthority,
    ) -> Result<Option<NamespaceSandbox>, pc::SandboxError> {
        let fingerprint = pc::SandboxRealizationFingerprint::from_spec(spec);
        let (id, outputs_path, base_env, network, owned_paths) = if let Some(handle) = handle {
            let payload = handle.namespace_payload(Self::provider_kind())?;
            if handle.realization_fingerprint() != Some(&fingerprint)
                || payload.outputs_path != spec.outputs_path
                || payload.base_env != spec.env
                || payload.network != spec.network
                || payload.control_services != spec.control_services
            {
                return Err(pc::SandboxError::conflict(
                    "Namespace terminal handle does not match the effective authorization spec",
                ));
            }
            (
                handle.sandbox_id.as_str(),
                payload.outputs_path.clone(),
                payload.base_env.clone(),
                payload.network.clone(),
                handle.owned_paths().unwrap_or_default().to_vec(),
            )
        } else {
            (
                spec.scope.as_str(),
                spec.outputs_path.clone(),
                spec.env.clone(),
                spec.network.clone(),
                spec.mounts
                    .iter()
                    .map(|mount| mount.mount_path.clone())
                    .collect(),
            )
        };
        let raw_root = crate::sandbox_dir(&self.base, id);
        // `/var` is a symlink to `/private/var` on macOS. Match `create_sandbox_inner`
        // and `adopt_sandbox_inner` by canonicalizing an existing root so FUSE mount
        // keys compare against the same host path during terminal replay.
        let canonical_root = match awaken_fs_durability::directory_identity_nofollow(&raw_root) {
            Ok(raw_identity) => {
                let canonical = std::fs::canonicalize(&raw_root).map_err(|error| {
                    pc::SandboxError::backend("prepare_terminal_sandbox_for_effect", error)
                })?;
                if awaken_fs_durability::directory_identity_nofollow(&canonical).map_err(
                    |error| pc::SandboxError::backend("prepare_terminal_sandbox_for_effect", error),
                )? != raw_identity
                {
                    return Err(pc::SandboxError::conflict(
                        "namespace sandbox root changed identity during terminal replay",
                    ));
                }
                canonical
            }
            Err(_) => raw_root.clone(),
        };
        let root = IsolatedRoot::new(canonical_root);
        let host_workspace = self.resolve_host_workspace(&root)?;
        let host_outputs = root
            .resolve(&outputs_path)
            .map_err(pc::SandboxError::from)?;
        let secret_paths = spec
            .mounts
            .iter()
            .filter(|mount| matches!(mount.source, pc::MountSource::Secret { .. }))
            .map(|mount| host_projection_path(&root, &host_workspace, &mount.mount_path))
            .collect::<Result<_, _>>()?;
        let replay_layout = replay_render_layout(&root, &host_workspace, spec)?;
        let host_paths = replay_layout
            .iter()
            .take(spec.mounts.len())
            .map(|mount| mount.host.clone())
            .collect::<Vec<_>>();
        // The provider-neutral terminal Memory owner performs the one typed
        // preflight->takeover->receipt/FUSE replay sequence. Namespace only
        // supplies its root/path projection and wraps the returned participant.
        let terminal = crate::prepare_terminal_memory_replay(
            &self.memory_mounter,
            self.memory_mounts.owner(&raw_root),
            &raw_root,
            &fingerprint,
            spec,
            handle,
            expected_effect_fence,
            terminal_effect_fence,
            authority,
            pc::Realization::Bind,
            &host_paths,
        )
        .await?;
        let Some(crate::TerminalMemoryReplay {
            realization,
            removal,
            owned_root_present,
            realized,
            materializations,
            memory_mounts,
        }) = terminal
        else {
            return Ok(None);
        };
        let layout = if realized.is_empty() || !owned_root_present {
            Vec::new()
        } else {
            replay_layout
        };
        Ok(Some(NamespaceSandbox {
            id: id.to_owned(),
            realization_root: raw_root,
            root,
            outputs_path: outputs_path.clone(),
            host_workspace,
            host_outputs,
            base_env,
            inherit_agent_stderr: self.inherit_agent_stderr,
            secret_broker: self.secret_broker.clone(),
            network,
            control_services: spec.control_services.clone(),
            control_directory: None,
            control_publication: Arc::new(NamespaceControlPublicationRegistry::default()),
            layout: awaken_sync::InvariantRwLock::new(layout),
            realized,
            secret_paths,
            memory_mounts,
            memory_materializations: awaken_sync::LeafLock::new(materializations),
            memory_reconciliation_ack: pc::MemoryReconciliationAck::default(),
            memory_mounter: self.memory_mounter.clone(),
            realization: crate::realization_marker::LiveRealization::Current(realization),
            terminal_removal: tokio::sync::Mutex::new(Some(removal)),
            owned_paths: awaken_sync::LeafLock::new(owned_paths),
            adopted_handle: None,
            allowed_local_repository_roots: Arc::clone(&self.allowed_local_repository_roots),
            #[cfg(target_os = "linux")]
            owned_executions: awaken_sync::LeafLock::new(Vec::new()),
            prewarmed_hand: tokio::sync::Mutex::new(None),
        }))
    }

    async fn adopt_sandbox_inner(
        &self,
        spec: Option<&pc::SandboxSpec>,
        handle: &pc::SandboxHandle,
        effect: pc::SandboxEffect<'_>,
        requested_control_services: Option<&std::collections::BTreeSet<SandboxControlServiceKind>>,
    ) -> Result<NamespaceSandbox, pc::SandboxError> {
        let effect_fence = effect.fence();
        let admit = || effect.admit();
        admit()?;
        let payload = handle.namespace_payload(Self::provider_kind())?;
        let requested_control_services = spec
            .map(|spec| &spec.control_services)
            .or(requested_control_services);
        let control_services = pc::validate_adopted_sandbox_control_services(
            requested_control_services,
            &payload.control_services,
            &Self::capabilities(),
        )
        .map_err(pc::SandboxError::from)?;
        if let Some(spec) = spec
            && (handle.realization_fingerprint()
                != Some(&pc::SandboxRealizationFingerprint::from_spec(spec))
                || payload.outputs_path != spec.outputs_path
                || payload.base_env != spec.env
                || payload.network != spec.network)
        {
            return Err(pc::SandboxError::conflict(
                "Namespace sandbox handle does not match the effective adoption spec",
            ));
        }
        let outputs_path = payload.outputs_path.clone();
        let raw_root = crate::sandbox_dir(&self.base, &handle.sandbox_id);
        let verified = crate::realization_marker::verify_adoption(
            &raw_root,
            handle.realization_fingerprint(),
            handle.filesystem_effect_fence()?,
            handle.filesystem_physical_incarnation()?.as_deref(),
            effect_fence,
        )?;
        let completion = verified.as_ref().map(|(_, receipt)| receipt.clone());
        let current_evidence = verified.as_ref().map(|(evidence, _)| evidence.clone());
        let realization = match verified {
            Some((evidence, _)) => crate::realization_marker::LiveRealization::Current(evidence),
            None => crate::realization_marker::LiveRealization::LegacyAdopted,
        };
        let raw_identity = awaken_fs_durability::directory_identity_nofollow(&raw_root)
            .map_err(|error| pc::SandboxError::backend("adopt_sandbox_inner", error))?;
        if realization
            .current()
            .is_some_and(|evidence| evidence.root_identity() != raw_identity)
        {
            return Err(pc::SandboxError::conflict(
                "namespace sandbox root was substituted after fenced adoption",
            ));
        }
        let canonical_root = std::fs::canonicalize(&raw_root)
            .map_err(|error| pc::SandboxError::backend("adopt_sandbox_inner", error))?;
        if awaken_fs_durability::directory_identity_nofollow(&canonical_root)
            .map_err(|error| pc::SandboxError::backend("adopt_sandbox_inner", error))?
            != raw_identity
        {
            return Err(pc::SandboxError::conflict(
                "namespace sandbox root changed identity during adoption",
            ));
        }
        let root = IsolatedRoot::new(canonical_root);
        let host_workspace = self.resolve_host_workspace(&root)?;
        let host_outputs = root
            .resolve(&outputs_path)
            .map_err(pc::SandboxError::from)?;
        let secret_paths = if let Some(spec) = spec {
            spec.mounts
                .iter()
                .filter(|mount| matches!(mount.source, pc::MountSource::Secret { .. }))
                .map(|mount| host_projection_path(&root, &host_workspace, &mount.mount_path))
                .collect::<Result<_, _>>()?
        } else {
            Vec::new()
        };
        let legacy_control_directory = if spec.is_none() {
            control_directory_for(&root, &control_services)?
        } else {
            None
        };
        // Finish every fallible provider-specific path projection before the
        // shared adoption owner can reacquire an external FUSE participant.
        let mut layout = if let Some(spec) = spec {
            replay_render_layout(&root, &host_workspace, spec)?
        } else {
            Vec::new()
        };
        let host_paths = spec.map(|spec| {
            layout
                .iter()
                .take(spec.mounts.len())
                .map(|mount| mount.host.clone())
                .collect::<Vec<_>>()
        });
        let (realized, materializations, memory_mounts) = if let Some(receipt) = completion.as_ref()
        {
            let crate::AdoptionMemoryReplay {
                realized,
                materializations,
                memory_mounts,
            } = crate::prepare_adoption_memory_replay(
                &self.memory_mounter,
                self.memory_mounts.owner(&raw_root),
                &raw_root,
                current_evidence.as_ref(),
                effect,
                spec,
                receipt,
                handle,
                pc::Realization::Bind,
                host_paths.as_deref(),
            )
            .await?;
            (realized, materializations, memory_mounts)
        } else {
            (
                Vec::new(),
                handle
                    .memory_materializations()?
                    .unwrap_or_default()
                    .to_vec(),
                self.memory_mounts.owner(&raw_root),
            )
        };
        let control_directory = layout
            .iter()
            .find(|mount| mount.boundary == RenderMountBoundary::PrivateRendezvous)
            .map(|mount| mount.host.clone())
            .or(legacy_control_directory);
        if spec.is_none()
            && let Some(directory) = control_directory.clone()
        {
            layout.push(private_control_mount(directory));
        }
        admit()?;
        Ok(NamespaceSandbox {
            id: handle.sandbox_id.clone(),
            realization_root: raw_root,
            root,
            outputs_path,
            host_workspace,
            host_outputs,
            base_env: payload.base_env.clone(),
            inherit_agent_stderr: self.inherit_agent_stderr,
            secret_broker: self.secret_broker.clone(),
            network: payload.network.clone(),
            control_services,
            control_directory,
            control_publication: Arc::new(NamespaceControlPublicationRegistry::default()),
            layout: awaken_sync::InvariantRwLock::new(layout),
            realized,
            secret_paths,
            memory_mounts,
            memory_materializations: awaken_sync::LeafLock::new(materializations),
            memory_reconciliation_ack: pc::MemoryReconciliationAck::default(),
            memory_mounter: self.memory_mounter.clone(),
            realization,
            terminal_removal: tokio::sync::Mutex::new(None),
            owned_paths: awaken_sync::LeafLock::new(
                handle.owned_paths().unwrap_or_default().to_vec(),
            ),
            adopted_handle: handle.restoration().map(|_| handle.clone()),
            allowed_local_repository_roots: Arc::clone(&self.allowed_local_repository_roots),
            #[cfg(target_os = "linux")]
            owned_executions: awaken_sync::LeafLock::new(Vec::new()),
            prewarmed_hand: tokio::sync::Mutex::new(None),
        })
    }
}

/// A realized OS-confined environment (bubblewrap on Linux, Seatbelt on macOS).
pub struct NamespaceSandbox {
    id: String,
    /// Stable provider pathname that owns marker/stage publication. The
    /// execution root may be canonicalized for Seatbelt, but lifecycle evidence
    /// must never silently migrate to that alternate spelling.
    realization_root: PathBuf,
    root: IsolatedRoot,
    outputs_path: String,
    host_workspace: PathBuf,
    host_outputs: PathBuf,
    base_env: Vec<pc::EnvVar>,
    inherit_agent_stderr: bool,
    secret_broker: Arc<awaken_sync::LeafRwLock<Option<Arc<dyn pc::SecretBroker>>>>,
    network: pc::NetworkPolicy,
    control_services: std::collections::BTreeSet<SandboxControlServiceKind>,
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    control_directory: Option<PathBuf>,
    control_publication: Arc<NamespaceControlPublicationRegistry>,
    layout: awaken_sync::InvariantRwLock<Vec<RenderMount>>,
    realized: Vec<pc::RealizedMount>,
    /// Host paths of realized secrets, shredded at dispose before the tree is
    /// reaped (ADR-0023). Unfenced legacy adoption has no frozen projection;
    /// exact spec-aware adoption reconstructs these paths.
    secret_paths: Vec<PathBuf>,
    /// Live memory-store mounts, harvested / unmounted at dispose before the
    /// tree is reaped. Exact spec-aware adoption reacquires Ready FUSE guards;
    /// unfenced adoption rejects FUSE because it cannot reconstruct one.
    memory_mounts: crate::MemoryMountOwner,
    /// Canonical durable heads for copy-backed Memory mounts. A leaf: every
    /// critical section reads the list or appends one independent entry, so a
    /// panicking holder cannot leave it half-written.
    memory_materializations: awaken_sync::LeafLock<Vec<pc::MemoryMaterializationEvidence>>,
    /// One process-local exact-evidence/effect acknowledgement. Durable Memory
    /// heads remain owned by the handle and store; this only gates guard drain
    /// against physical disposal.
    memory_reconciliation_ack: pc::MemoryReconciliationAck,
    memory_mounter: Arc<awaken_sync::LeafRwLock<Option<Arc<dyn pc::MemoryMounter>>>>,
    /// One coherent marker/legacy realization authority.
    realization: crate::realization_marker::LiveRealization,
    terminal_removal: tokio::sync::Mutex<Option<crate::realization_marker::RemovalGuard>>,
    owned_paths: awaken_sync::LeafLock<Vec<String>>,
    /// Complete Phase-A future restoration wire retained only for pass-through.
    /// Ordinary P/V2 handles remain derived from the provider marker authority.
    adopted_handle: Option<pc::SandboxHandle>,
    allowed_local_repository_roots: Arc<[PathBuf]>,
    /// Exact execution identities recorded by this wrapper's own live bwrap
    /// launches. Warm observation uses these only to avoid mistaking this
    /// process's own live processes (such as a resident Hand awaiting terminal
    /// stop) for surviving foreign participants from another Worker. Cold
    /// adoption, checkpointing, and disposal still require strict quiescence.
    #[cfg(target_os = "linux")]
    owned_executions: awaken_sync::LeafLock<Vec<awaken_local_process::ProcessExecutionIdentity>>,
    /// Optional pre-warmed `bwrap + awaken-sandbox` Hand checked out from
    /// [`WarmNamespacePool`], consumed once by the first matching `spawn_agent`.
    prewarmed_hand: tokio::sync::Mutex<Option<warm_pool::PrewarmedNamespaceHand>>,
}

impl NamespaceSandbox {
    #[cfg(test)]
    pub(crate) async fn has_prewarmed_hand(&self) -> bool {
        self.prewarmed_hand.lock().await.is_some()
    }

    #[cfg(test)]
    pub(crate) fn host_workspace(&self) -> &std::path::Path {
        &self.host_workspace
    }

    #[cfg(test)]
    pub(crate) fn host_outputs(&self) -> &std::path::Path {
        &self.host_outputs
    }
    fn root_identity_for_access(
        &self,
    ) -> Result<Option<awaken_fs_durability::DirectoryIdentity>, pc::SandboxError> {
        self.realization.root_identity_for_access(self.root.root())
    }

    fn require_root_identity(
        &self,
    ) -> Result<awaken_fs_durability::DirectoryIdentity, pc::SandboxError> {
        self.realization.require_root_identity(self.root.root())
    }

    /// Reserve one provider-visible path in the durable V2 handle before a
    /// live projection effect starts. Reservations remain monotonic so crash
    /// recovery never loses evidence for a possibly materialized tree.
    pub fn reserve_owned_path(&self, path: &str) {
        let mut owned = self.owned_paths.lock();
        if !owned.iter().any(|current| current == path) {
            owned.push(path.to_string());
        }
    }

    fn workspace_root(&self) -> IsolatedRoot {
        IsolatedRoot::new(self.host_workspace.clone())
    }

    /// Materialize an immutable runtime-owned tree through the shared lexical jail.
    pub fn materialize_read_only_tree(
        &self,
        subdir: &str,
        files: &[(String, Vec<u8>, bool)],
    ) -> Result<(), pc::SandboxError> {
        let root_identity = self.require_root_identity()?;
        let sandbox_relative = pc::WorkspaceLayout::child(workspace_relative(subdir));
        materialize_read_only_tree_at(
            &self.root,
            root_identity,
            sandbox_relative.trim_start_matches('/'),
            files,
        )
    }

    /// Tear down every live memory mount (harvest a copy / unmount a FUSE), draining
    /// the guard list so a later dispose is a no-op.
    pub async fn release_memory_mounts(&self) -> Result<(), pc::SandboxError> {
        crate::release_memory_mounts(&self.memory_mounts, || Ok(())).await
    }

    /// Remove only the runtime-owned resource projection while retaining the
    /// Session workspace and every non-resource file.
    pub fn clear_resource_projection(&self) -> Result<(), pc::SandboxError> {
        let root_identity = self.require_root_identity()?;
        awaken_fs_durability::remove_relative_entry_exact(
            self.root.root(),
            root_identity,
            std::path::Path::new(
                pc::WorkspaceLayout::RESOURCE_PROJECTION_ROOT.trim_start_matches('/'),
            ),
        )
        .map_err(|error| pc::SandboxError::backend("clear_resource_projection", error))
    }

    pub fn list_files(&self, subdir: &str) -> Result<Vec<(String, Vec<u8>)>, pc::SandboxError> {
        let has_copy_materializations = !self.memory_materializations.lock().is_empty();
        let Some(identity) = self.root_identity_for_access()? else {
            if has_copy_materializations {
                return Err(pc::SandboxError::gone(
                    "copy-backed Memory lost its exact namespace root before reconciliation",
                ));
            }
            return Ok(Vec::new());
        };
        let files = if subdir.starts_with('/') && !pc::WorkspaceLayout::contains(subdir) {
            list_files_at(&self.root, identity, subdir.trim_start_matches('/'))
        } else {
            let sandbox_relative = pc::WorkspaceLayout::child(workspace_relative(subdir));
            list_files_at(
                &self.root,
                identity,
                sandbox_relative.trim_start_matches('/'),
            )
        }?;
        // A recovered copy must never turn concurrent physical-root loss into
        // an empty CAS candidate. The bytes above are descriptor-captured; this
        // postcheck distinguishes a missing-root convenience result.
        if has_copy_materializations {
            self.require_root_identity()?;
        }
        Ok(files)
    }

    pub fn scan_skill_dir(
        &self,
        subdir: &str,
    ) -> Result<Vec<DiscoveredSkillFile>, pc::SandboxError> {
        let Some(identity) = self.root_identity_for_access()? else {
            return Ok(Vec::new());
        };
        let logical_subdir = workspace_relative(subdir);
        let sandbox_relative = pc::WorkspaceLayout::child(logical_subdir);
        scan_skill_dir_at(
            &self.root,
            identity,
            sandbox_relative.trim_start_matches('/'),
            logical_subdir,
        )
    }

    pub fn materialize_inline(
        &self,
        logical: &str,
        contents: &[u8],
    ) -> Result<(), pc::SandboxError> {
        let root_identity = self.require_root_identity()?;
        let sandbox_relative = pc::WorkspaceLayout::child(workspace_relative(logical));
        awaken_fs_durability::write_relative_file_atomic(
            self.root.root(),
            root_identity,
            std::path::Path::new(sandbox_relative.trim_start_matches('/')),
            contents,
            0o600,
        )
        .map_err(|error| pc::SandboxError::backend("materialize_inline", error))
    }

    /// Remove one dynamically projected workspace path. Missing paths are an
    /// idempotent success and lexical traversal is rejected by the shared jail.
    pub fn remove_inline(&self, logical: &str) -> Result<(), pc::SandboxError> {
        let root_identity = self.require_root_identity()?;
        let sandbox_relative = pc::WorkspaceLayout::child(workspace_relative(logical));
        awaken_fs_durability::remove_relative_entry_exact(
            self.root.root(),
            root_identity,
            std::path::Path::new(sandbox_relative.trim_start_matches('/')),
        )
        .map_err(|error| pc::SandboxError::backend("remove_inline", error))
    }

    /// Revoke a dynamically attached mount and its runtime-owned backing path.
    /// Non-mount workspace paths retain the ordinary lexical removal behavior.
    pub fn remove_mount(&self, logical: &str) -> Result<(), pc::SandboxError> {
        let root_identity = self.require_root_identity()?;
        let removed = {
            let mut layout = self.layout.write().map_err(layout_poisoned)?;
            let before = layout.len();
            layout.retain(|mount| mount.dest != logical);
            layout.len() != before
        };
        if !removed {
            return self.remove_inline(logical);
        }
        let path = host_projection_path(&self.root, &self.host_workspace, logical)?;
        let relative = path.strip_prefix(self.root.root()).map_err(|_| {
            pc::SandboxError::invalid("namespace mount path escaped its sandbox root")
        })?;
        awaken_fs_durability::remove_relative_entry_exact(self.root.root(), root_identity, relative)
            .map_err(|error| pc::SandboxError::backend("remove_mount", error))
    }

    fn translate_macos_path(&self, value: &str) -> Option<String> {
        let mount_root = self.root.root().join("mnt");
        let mut mappings: Vec<(&str, &std::path::Path)> = vec![
            (pc::WorkspaceLayout::ROOT, &self.host_workspace),
            (&self.outputs_path, &self.host_outputs),
            ("/mnt", &mount_root),
        ];
        // A poisoned layout translates nothing; launch rendering refuses it.
        let Ok(layout) = self.layout.read() else {
            return None;
        };
        mappings.extend(
            layout
                .iter()
                .map(|mount| (mount.dest.as_str(), mount.host.as_path())),
        );
        // Prefer the most-specific mount when paths overlap.
        mappings.sort_by_key(|(dest, _)| std::cmp::Reverse(dest.len()));
        for (dest, host) in mappings {
            if value == dest {
                return Some(host.to_string_lossy().into_owned());
            }
            if let Some(suffix) = value.strip_prefix(dest)
                && suffix.starts_with('/')
            {
                return Some(format!("{}{suffix}", host.to_string_lossy()));
            }
        }
        None
    }

    fn translate_macos_argument(&self, value: &str) -> String {
        if let Some(translated) = self.translate_macos_path(value) {
            return translated;
        }
        if let Some((key, path)) = value.split_once('=')
            && let Some(translated) = self.translate_macos_path(path)
        {
            return format!("{key}={translated}");
        }
        value.to_string()
    }

    async fn materialize_command(
        &self,
        command: pc::Command,
    ) -> Result<pc::MaterializedCommand, pc::SandboxError> {
        let broker = self.secret_broker.read().clone();
        pc::materialize_process_command(&self.base_env, command, broker.as_ref()).await
    }

    fn configure_command(
        &self,
        process: &mut TokioCommand,
        command: &pc::MaterializedCommand,
    ) -> Result<(), pc::SandboxError> {
        process.env_clear();
        if cfg!(target_os = "macos") {
            let cwd = if command.cwd.is_empty() {
                self.host_workspace.clone()
            } else if let Some(translated) = self.translate_macos_path(&command.cwd) {
                PathBuf::from(translated)
            } else {
                self.root
                    .resolve(&command.cwd)
                    .map_err(pc::SandboxError::from)?
            };
            process.current_dir(cwd);
            crate::RuntimePathEnv::new(
                self.host_workspace.to_string_lossy().into_owned(),
                self.host_outputs.to_string_lossy().into_owned(),
            )
            .apply(process);
        } else {
            crate::RuntimePathEnv::new(pc::WorkspaceLayout::ROOT, self.outputs_path.clone())
                .apply(process);
        }
        for var in &command.env {
            process.env(&var.name, var.value.expose());
        }
        Ok(())
    }

    /// The rendered launcher argv for `command` (bwrap or Seatbelt wrapping the program).
    fn render_argv(
        &self,
        command: &pc::MaterializedCommand,
    ) -> Result<(Vec<String>, Vec<String>), pc::SandboxError> {
        if command.argv.is_empty() {
            return Err(pc::SandboxError::invalid("command argv is empty"));
        }
        // Only PATH is needed by the pure renderer to expose an explicitly
        // selected runtime root. Secret values never enter renderer/argv data.
        let path_env: Vec<(String, String)> = command
            .env
            .iter()
            .filter(|var| var.name == "PATH" && !var.value.is_secret())
            .map(|var| (var.name.clone(), var.value.expose().to_string()))
            .collect();
        let macos_argv: Vec<String> = command
            .argv
            .iter()
            .map(|arg| self.translate_macos_argument(arg))
            .collect();
        let layout = self.layout.read().map_err(layout_poisoned)?;
        let input = RenderInput {
            host_workspace: &self.host_workspace,
            host_outputs: &self.host_outputs,
            outputs_path: &self.outputs_path,
            mounts: &layout,
            env: &path_env,
            network: &self.network,
            cwd: &command.cwd,
            argv: if cfg!(target_os = "macos") {
                &macos_argv
            } else {
                &command.argv
            },
        };
        // OS-native launcher: bubblewrap on Linux, Seatbelt (`sandbox-exec`) on macOS.
        // `cfg!` keeps both branches type-checked on every target; only the matching
        // one is live. Both renderers take the same `RenderInput`.
        #[cfg(target_os = "macos")]
        let argv = {
            let roots = projected_runtime_roots_for_command(input.env, input.argv)
                .iter()
                .map(|root| seatbelt::prepare_runtime_root(root))
                .collect::<Result<Vec<_>, _>>()?;
            let canonical: Vec<String> = roots
                .iter()
                .flatten()
                .map(|(path, _)| path.to_string_lossy().into_owned())
                .collect();
            seatbelt::sandbox_exec_argv_with_runtime_roots(&input, &canonical)
        };
        #[cfg(target_os = "linux")]
        let argv = bubblewrap_argv(&input);
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        {
            let runtime_roots = projected_runtime_roots_for_command(input.env, input.argv);
            Ok((argv, runtime_roots))
        }
        #[cfg(not(any(target_os = "linux", target_os = "macos")))]
        {
            let _ = input;
            Err(pc::SandboxError::unsupported(
                "OS-native Namespace sandbox is unsupported on this platform",
            ))
        }
    }

    /// Both opaque agents and ordinary commands use the same isolation launch
    /// and process-identity binding; only their stdio projections differ.
    fn process_command(
        &self,
        command: &pc::MaterializedCommand,
        with_pre_go_gate: bool,
    ) -> Result<(TokioCommand, process::LaunchInfo), pc::SandboxError> {
        let (argv, runtime_roots) = self.render_argv(command)?;
        #[cfg(target_os = "linux")]
        let (argv, pinned_roots) = {
            let mut argv = argv;
            let pinned = process::pin_runtime_roots(&mut argv, &runtime_roots)?;
            (argv, pinned)
        };
        #[cfg(not(target_os = "linux"))]
        let pinned_roots = {
            let _ = runtime_roots;
            Vec::new()
        };
        let mut cmd = TokioCommand::new(awaken_local_process::resolve_operator_launcher(&argv[0])?);
        let launch_info = if with_pre_go_gate {
            process::LaunchInfo::attach_with_pre_go_gate(&mut cmd, pinned_roots)?
        } else {
            process::LaunchInfo::attach(&mut cmd, pinned_roots)?
        };
        cmd.args(&argv[1..]);
        self.configure_command(&mut cmd, command)?;
        Ok((cmd, launch_info))
    }

    /// Immutable physical binding for crash-recovery quiescence verification.
    ///
    /// Present only on Linux when this sandbox has a fenced realization marker
    /// AND denies network egress (`NetworkPolicy::None`): bwrap's
    /// `--unshare-pid --die-with-parent` then confines every descendant to a
    /// private PID namespace whose participants are durably recorded in the
    /// realization marker strictly before bubblewrap `execve`s user code.
    pub fn controlled_process_binding(&self) -> Option<crate::LocalSandboxProcessBinding> {
        crate::realization_marker::controlled_process_binding_for(
            self.root.root(),
            self.realization.current(),
            self.network == pc::NetworkPolicy::None,
            true,
        )
    }

    /// The tool-transparent agent launch (ADR-0041 amendment), namespace-tier twin
    /// of [`crate::LocalSandbox::spawn_agent`]: run an opaque agent under bwrap
    /// with piped stdio and hand back its [`pc::ProcessHandle`] plus a duplex
    /// [`AgentChannel`] (its stdout+stdin). The bridge drives ACP over the channel
    /// while the supervisor polls the handle; the OS confines the process — and,
    /// under [`pc::NetworkPolicy::None`], unshares its network namespace —
    /// regardless of what the agent does.
    /// Prepare a tracked execution guard for Linux `NetworkPolicy::None`
    /// fenced realizations so both `Sandbox::spawn` and `spawn_agent` share
    /// the exact same pre-GO `--block-fd` participant recording contract.
    #[cfg(target_os = "linux")]
    fn begin_tracked_execution(
        &self,
    ) -> Result<Option<crate::realization_marker::ReadyOperationGuard>, pc::SandboxError> {
        if self.network != pc::NetworkPolicy::None {
            return Ok(None);
        }
        match self.realization.current() {
            Some(evidence) => {
                crate::realization_marker::begin_execution(self.root.root(), evidence).map(Some)
            }
            None => Ok(None),
        }
    }

    #[cfg(target_os = "linux")]
    pub(crate) fn track_owned_execution(
        &self,
        identity: &awaken_local_process::ProcessExecutionIdentity,
    ) {
        let mut owned = self.owned_executions.lock();
        owned.retain(|entry| entry.is_quiescent().ok() != Some(true));
        if !owned.contains(identity) {
            owned.push(identity.clone());
        }
    }

    #[cfg(target_os = "linux")]
    pub(crate) fn live_execution_identities(
        &self,
    ) -> Vec<awaken_local_process::ProcessExecutionIdentity> {
        let mut owned = self.owned_executions.lock();
        owned.retain(|entry| entry.is_quiescent().ok() != Some(true));
        owned.clone()
    }

    pub async fn spawn_agent(
        &self,
        command: pc::Command,
    ) -> Result<(Box<dyn pc::ProcessHandle>, Box<dyn AgentChannel>), pc::SandboxError> {
        self.require_root_identity()?;
        #[cfg(target_os = "linux")]
        let mut execution_guard = self.begin_tracked_execution()?;
        let command = self.materialize_command(command).await?;
        // Fast path: hand off a pre-warmed Bubblewrap Hand checked out from
        // `WarmNamespacePool` iff it is still alive, no dynamic mounts were
        // added after checkout, and the requested command matches exactly.
        if let Some(mut hand) = self.prewarmed_hand.lock().await.take() {
            let layout_empty = self.layout.read().map(|l| l.is_empty()).unwrap_or(false);
            let command_matches = hand.matches_hand_command(&command);
            let alive = if layout_empty && command_matches {
                hand.is_alive().await
            } else {
                false
            };
            match warm_pool::warm_slot_checkout_decision(
                false,
                alive,
                layout_empty,
                command_matches,
            ) {
                warm_pool::WarmSlotDecision::Admit => {
                    #[cfg(target_os = "linux")]
                    if let Some((mut process, identity, channel)) = hand.into_parts() {
                        if let Some(guard) = execution_guard.as_mut()
                            && let Err(error) = guard.record_execution(&identity)
                        {
                            process.kill_and_reap_sync();
                            return Err(error);
                        }
                        return Ok((Box::new(process), channel));
                    }
                    #[cfg(not(target_os = "linux"))]
                    if let Some((process, channel)) = hand.into_parts() {
                        return Ok((Box::new(process), channel));
                    }
                }
                warm_pool::WarmSlotDecision::RetireAndFallback => {
                    hand.retire_sync();
                }
            }
        }
        #[cfg(target_os = "linux")]
        let with_pre_go_gate = execution_guard.is_some();
        #[cfg(not(target_os = "linux"))]
        let with_pre_go_gate = false;
        let (mut cmd, launch_info) = self.process_command(&command, with_pre_go_gate)?;
        let stderr = if self.inherit_agent_stderr {
            ProcStdio::inherit()
        } else {
            ProcStdio::null()
        };
        cmd.stdin(ProcStdio::piped())
            .stdout(ProcStdio::piped())
            .stderr(stderr);
        let mut pending = launch_info.spawn(&mut cmd, "spawn_agent")?;
        drop(cmd); // Close the parent copies of bubblewrap's report and block fds.
        let stdin = pending
            .take_stdin()
            .ok_or_else(|| pc::SandboxError::backend("spawn_agent", "agent stdin was not piped"))?;
        let stdout = pending.take_stdout().ok_or_else(|| {
            pc::SandboxError::backend("spawn_agent", "agent stdout was not piped")
        })?;
        let channel: Box<dyn AgentChannel> = Box::new(SplitChannel::new(stdout, stdin));
        #[cfg(target_os = "linux")]
        let process = if let Some(guard) = execution_guard.as_mut() {
            pending
                .bind_with_pre_go_record(|identity| {
                    guard.record_execution(identity)?;
                    self.track_owned_execution(identity);
                    Ok(())
                })
                .await?
        } else {
            pending.bind().await?
        };
        #[cfg(not(target_os = "linux"))]
        let process = pending.bind().await?;
        Ok((Box::new(process), channel))
    }
}

#[path = "namespace/sandbox_contract.rs"]
mod sandbox_contract;
impl NamespaceSandbox {
    fn shred_secrets(&self) -> Result<(), pc::SandboxError> {
        crate::shred_secret_paths_at(
            &self.root,
            self.root_identity_for_access()?,
            &self.secret_paths,
        )
    }
}

#[cfg(test)]
#[path = "namespace/tests.rs"]
mod tests;

#[cfg(all(test, any(target_os = "linux", target_os = "macos")))]
#[path = "namespace/probe_tests.rs"]
mod probe_tests;
