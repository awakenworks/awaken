// @formal surface requirement=runtime.agent_loop.runtime_execution
// @formal reason: Static owner: the Workdir implementation of the Runtime Host's auxiliary-run sandbox
// @formal reason: port; it mints fresh process-unique roots and admits no Session effect. This is a
// @formal reason: product-requirement classification, not a formal-proof claim.
//! Auxiliary-run sandboxes realized by the Workdir provider: the concrete side
//! of the Runtime Host's `awaken-session-environment-contract` ports.

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use async_trait::async_trait;
use awaken_provisioning_contract as pc;
use awaken_session_environment_contract::{
    AuxiliarySandboxFactory, AuxiliarySandboxProvider, RootedToolSandbox,
};
use awaken_tool_contract::tool::RawTool;

use crate::{LocalProvider, LocalSandbox};

impl RootedToolSandbox for LocalSandbox {
    fn rooted_tools(&self) -> Vec<Arc<dyn RawTool>> {
        LocalSandbox::rooted_tools(self)
    }
}

#[async_trait]
impl AuxiliarySandboxProvider for LocalProvider {
    async fn create_rooted_sandbox(
        &self,
        spec: &pc::SandboxSpec,
    ) -> Result<Box<dyn RootedToolSandbox>, pc::SandboxError> {
        Ok(Box::new(self.create_sandbox(spec).await?))
    }
}

/// Process-wide provider counter so distinct `LocalAuxiliarySandboxes`
/// instances sharing the same `base` (for example `in_process_temp_dir()`)
/// never collide on `<pid>-<purpose>-0-0` and delete each other's live root on
/// drop.
static NEXT_PROVIDER_SEQUENCE: AtomicU64 = AtomicU64::new(0);

/// One Workdir provider per auxiliary purpose, each at a fresh process-unique
/// root `<base>/<pid>-<purpose>-<n>`. Consumer: process compositions, which
/// hand it to the Runtime Host for its auxiliary Agent Runs.
pub struct LocalAuxiliarySandboxes {
    base: PathBuf,
}

impl LocalAuxiliarySandboxes {
    /// Auxiliary sandbox roots under `base`.
    #[must_use]
    pub fn new(base: impl Into<PathBuf>) -> Self {
        Self { base: base.into() }
    }

    /// The roots the Runtime Host has always used for auxiliary Runs:
    /// `$TMPDIR/awaken-coordinator`.
    #[must_use]
    pub fn in_process_temp_dir() -> Self {
        Self::new(std::env::temp_dir().join("awaken-coordinator"))
    }
}

/// RAII wrapper over one ephemeral auxiliary [`LocalSandbox`]. Auxiliary runs
/// carry no durable Session effect fence; removing their exclusive directory on
/// drop keeps local All-in-One and temp roots free of leaked directories.
struct EphemeralAuxiliarySandbox {
    sandbox: LocalSandbox,
    owned_dir: PathBuf,
}

impl RootedToolSandbox for EphemeralAuxiliarySandbox {
    fn rooted_tools(&self) -> Vec<Arc<dyn RawTool>> {
        self.sandbox.rooted_tools()
    }
}

impl Drop for EphemeralAuxiliarySandbox {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.owned_dir);
    }
}

struct ScopedAuxiliaryProvider {
    base: PathBuf,
    purpose: String,
    provider_sequence: u64,
    call_sequence: AtomicU64,
}

#[async_trait]
impl AuxiliarySandboxProvider for ScopedAuxiliaryProvider {
    async fn create_rooted_sandbox(
        &self,
        spec: &pc::SandboxSpec,
    ) -> Result<Box<dyn RootedToolSandbox>, pc::SandboxError> {
        let call = self.call_sequence.fetch_add(1, Ordering::SeqCst);
        let owned_dir = self.base.join(format!(
            "{}-{}-{}-{}",
            std::process::id(),
            self.purpose,
            self.provider_sequence,
            call
        ));
        let provider = LocalProvider::new(owned_dir.clone());
        match provider.create_sandbox(spec).await {
            Ok(sandbox) => Ok(Box::new(EphemeralAuxiliarySandbox { sandbox, owned_dir })),
            Err(error) => {
                let _ = std::fs::remove_dir_all(&owned_dir);
                Err(error)
            }
        }
    }
}

impl AuxiliarySandboxFactory for LocalAuxiliarySandboxes {
    fn provider(&self, purpose: &str) -> Arc<dyn AuxiliarySandboxProvider> {
        let provider_sequence = NEXT_PROVIDER_SEQUENCE.fetch_add(1, Ordering::SeqCst);
        Arc::new(ScopedAuxiliaryProvider {
            base: self.base.clone(),
            purpose: purpose.to_owned(),
            provider_sequence,
            call_sequence: AtomicU64::new(0),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn aux_spec() -> pc::SandboxSpec {
        pc::SandboxSpec {
            process_tree_supervision: false,
            scope: "aux-run".into(),
            isolation: pc::IsolationClass::Workdir,
            environment: None,
            command: Vec::new(),
            deny_tool_egress: false,
            mounts: Vec::new(),
            env: Vec::new(),
            packages: Default::default(),
            network: pc::NetworkPolicy::Unrestricted,
            outputs_path: pc::WorkspaceLayout::OUTPUTS_ROOT.into(),
            requests: Default::default(),
            limits: Default::default(),
            filesystem_continuity: pc::FilesystemContinuity::Retained,
            lease_ttl_secs: None,
            control_services: Default::default(),
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn creation_leaves_the_one_async_worker_free_until_it_returns() {
        // Decision table: C1 an auxiliary Run's sandbox (no mounts) is being
        // created on a runtime with one async worker; C2 another task on that
        // worker is ready, as a claim heartbeat is when it comes due.
        // E1 the other task runs before the creation returns: the creation's
        // lock/stage/fsync/rename work runs on the blocking pool;
        // E2 the creation still realizes the sandbox and its rooted tools.
        // Run inline, the creation finishes inside its first poll and the
        // other task can only run after it, however long the fsyncs take.
        let base = tempfile::tempdir().unwrap();
        let provider = LocalAuxiliarySandboxes::new(base.path()).provider("memory");
        let (ran, mut observed) = tokio::sync::oneshot::channel();
        let other = tokio::spawn(async move {
            let _ = ran.send(());
        });

        let created = provider.create_rooted_sandbox(&aux_spec()).await;

        assert!(observed.try_recv().is_ok(), "E1");
        assert!(!created.unwrap().rooted_tools().is_empty(), "E2");
        other.await.unwrap();
    }

    #[tokio::test]
    async fn every_purpose_gets_a_fresh_root_whose_sandbox_exposes_rooted_tools() {
        // Decision table: A1 two providers minted for one purpose => distinct
        // roots; A2 a sandbox realized by a minted provider => its rooted tools
        // are the Workdir provider's own non-empty tool set.
        let base = tempfile::tempdir().unwrap();
        let factory = LocalAuxiliarySandboxes::new(base.path());
        let first = factory.provider("compact");
        let second = factory.provider("compact");
        let spec = aux_spec();
        let a = first.create_rooted_sandbox(&spec).await.unwrap();
        let b = second.create_rooted_sandbox(&spec).await.unwrap();
        assert!(!a.rooted_tools().is_empty(), "A2");
        let roots = std::fs::read_dir(base.path())
            .unwrap()
            .filter_map(Result::ok)
            .count();
        assert_eq!(roots, 2, "A1 one fresh root per minted provider");
        drop((a, b));
        let remaining = std::fs::read_dir(base.path())
            .unwrap()
            .filter_map(Result::ok)
            .count();
        assert_eq!(remaining, 0, "A3 ephemeral auxiliary roots reclaim on drop");
    }

    #[tokio::test]
    async fn single_provider_isolates_concurrent_auxiliary_sandboxes_and_reclaims_each_on_drop() {
        // Decision table: S1 two concurrent calls on one purpose provider =>
        // distinct directories on disk; S2 dropping only the first removes its
        // directory while preserving the second; S3 dropping the second leaves
        // zero leftover directories or lock files under base.
        let base = tempfile::tempdir().unwrap();
        let factory = LocalAuxiliarySandboxes::new(base.path());
        let shared = factory.provider("mem");
        let spec = aux_spec();

        let first = shared.create_rooted_sandbox(&spec).await.unwrap();
        let second = shared.create_rooted_sandbox(&spec).await.unwrap();
        let live_entries = || {
            std::fs::read_dir(base.path())
                .unwrap()
                .filter_map(Result::ok)
                .count()
        };
        assert_eq!(live_entries(), 2, "S1 two isolated roots");
        drop(first);
        assert_eq!(live_entries(), 1, "S2 first reclaimed, second preserved");
        assert!(!second.rooted_tools().is_empty(), "S2 second stays usable");
        drop(second);
        assert_eq!(live_entries(), 0, "S3 zero leaked auxiliary roots");
    }

    #[tokio::test]
    async fn separate_factories_sharing_one_base_never_collide_or_delete_each_others_roots() {
        let base = tempfile::tempdir().unwrap();
        let factory_a = LocalAuxiliarySandboxes::new(base.path());
        let factory_b = LocalAuxiliarySandboxes::new(base.path());
        let provider_a = factory_a.provider("compact");
        let provider_b = factory_b.provider("compact");
        let spec = aux_spec();

        let first = provider_a.create_rooted_sandbox(&spec).await.unwrap();
        let second = provider_b.create_rooted_sandbox(&spec).await.unwrap();
        let live_entries = || {
            std::fs::read_dir(base.path())
                .unwrap()
                .filter_map(Result::ok)
                .count()
        };
        assert_eq!(
            live_entries(),
            2,
            "separate factories on one base must mint process-unique roots"
        );
        drop(first);
        assert_eq!(
            live_entries(),
            1,
            "dropping factory_a sandbox must preserve factory_b sandbox"
        );
        assert!(!second.rooted_tools().is_empty());
        drop(second);
        assert_eq!(live_entries(), 0);
    }
}
