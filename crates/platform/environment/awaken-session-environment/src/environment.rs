// @formal surface requirement=worker.remote_execution.remote_protocol
// @formal reason: This source implements the repository-controlled remote worker product boundary and is
// @formal reason: classified against its product requirement; this link is not a formal-proof claim.
//! One realized Sandbox shared by every Run attempt in a Session.

use std::sync::Arc;

use awaken_agent_channel::AgentChannel;
use awaken_provisioning_contract as pc;
use awaken_sandbox_local::{LocalSandbox, NamespaceSandbox};
use awaken_tool_contract::tool::{RawTool, RawToolRegistry, ToolExecutor};

use super::HandExecutorFactory;
use super::container_skills::ContainerSkillCache;
use super::session_hand::{HandProjectionUpdate, SessionHandExecutor};

pub(crate) use awaken_session_environment_contract::{
    EnvironmentQuiescenceProof, EnvironmentStopProof,
};

/// One realized sandbox shared by every Run attempt in a Session.
pub enum SandboxEnvironment {
    Workdir {
        sandbox: Arc<LocalSandbox>,
        hand: Option<Arc<SessionHandExecutor>>,
    },
    Namespace {
        sandbox: Arc<NamespaceSandbox>,
        hand: Arc<SessionHandExecutor>,
    },
    Container {
        sandbox: Arc<dyn awaken_provisioning_contract::SessionSandbox>,
        hand: Arc<SessionHandExecutor>,
        skills: Arc<ContainerSkillCache>,
        capabilities: pc::SandboxCapabilities,
        /// The Host's process clock Repository credentials are stamped on.
        clock: Arc<dyn awaken_time::WallClock>,
        /// The physical provider instance that realized this Environment.
        source: ContainerProviderSource,
    },
}

/// Instance identity of the container provider that realized one live
/// Environment. Two provider instances may mint byte-equal handles; only the
/// realizing instance may rebind its execution and lifecycle capabilities.
#[derive(Clone)]
pub struct ContainerProviderSource(
    Arc<dyn pc::SandboxProvider<Environment = dyn pc::SessionSandbox>>,
);

impl ContainerProviderSource {
    pub(crate) fn of(
        provider: &Arc<dyn pc::SandboxProvider<Environment = dyn pc::SessionSandbox>>,
    ) -> Self {
        Self(provider.clone())
    }

    /// Whether `provider` is this exact instance (address identity; the held
    /// clone keeps the address from being reused while compared).
    pub(crate) fn is(
        &self,
        provider: &Arc<dyn pc::SandboxProvider<Environment = dyn pc::SessionSandbox>>,
    ) -> bool {
        std::ptr::addr_eq(Arc::as_ptr(&self.0), Arc::as_ptr(provider))
    }
}

impl SandboxEnvironment {
    pub(crate) async fn tool_execution_domain(
        &self,
    ) -> Result<awaken_tool_contract::tool_batch::ToolExecutionDomain, pc::SandboxError> {
        match self {
            Self::Workdir {
                hand: Some(hand), ..
            }
            | Self::Namespace { hand, .. }
            | Self::Container { hand, .. } => hand.contained_execution_domain().await,
            Self::Workdir { hand: None, .. } => Ok(Default::default()),
        }
    }
    /// Resolve the same directory interpretation used by Skill materialization
    /// and discovery. Workdir's lexical root and an isolated workspace are
    /// different physical layouts; neither may be inferred from a model's cwd.
    pub(crate) fn skill_directory_path(&self, directory: &str) -> Result<String, pc::SandboxError> {
        match self {
            Self::Workdir { .. } => super::container_files::sandbox_absolute_path(&format!(
                "/{}",
                directory.trim_start_matches('/')
            )),
            Self::Namespace { .. } | Self::Container { .. } => {
                super::container_files::logical_path(directory)
            }
        }
    }

    pub(crate) fn agent_filesystem_view(
        &self,
        working_directory: Option<&str>,
        client: super::AgentFilesystemClient,
    ) -> super::AgentFilesystemView {
        match self {
            Self::Workdir { sandbox, hand } => {
                // The embedded file/Bash tools are rooted at the physical
                // sandbox root, unlike a Hand or ACP process launched inside
                // /workspace. Use that same cwd for all prompt paths; only
                // selected mount prefixes have absolute aliases in these tools.
                if client == super::AgentFilesystemClient::NativeTools && hand.is_none() {
                    if let Some(external) = sandbox.external_workspace() {
                        return super::AgentFilesystemView {
                            protocol_cwd: external.to_string_lossy().into_owned(),
                            command_cwd: pc::WorkspaceLayout::ROOT.into(),
                            prompt_paths:
                                awaken_session_environment_contract::AgentPathView::workdir_relative(
                                    pc::WorkspaceLayout::ROOT,
                                ),
                        };
                    }
                    let protocol_cwd = sandbox.workspace_path().to_string_lossy().into_owned();
                    return super::AgentFilesystemView {
                        protocol_cwd,
                        command_cwd: "/".into(),
                        prompt_paths:
                            awaken_session_environment_contract::AgentPathView::workdir_relative(
                                "/",
                            ),
                    };
                }
                // working_directory is an ACP session option. The Native Hand
                // starts at WorkspaceLayout::ROOT; its Bash tool may cd later,
                // but that must not rewrite the frozen prompt's reference cwd.
                let working_directory = match client {
                    super::AgentFilesystemClient::NativeTools => None,
                    super::AgentFilesystemClient::AcpProcess => working_directory,
                };
                let logical_cwd = working_directory.map_or_else(
                    || pc::WorkspaceLayout::ROOT.to_string(),
                    |relative| {
                        format!(
                            "{}/{}",
                            pc::WorkspaceLayout::ROOT.trim_end_matches('/'),
                            relative
                        )
                    },
                );
                let mut protocol_cwd = sandbox.effective_workspace_dir();
                if let Some(relative) = working_directory {
                    // ACP validates a portable `/`-delimited relative path at
                    // admission. Push its components separately so the one
                    // physical cwd uses native separators on Windows too.
                    for component in relative.split('/') {
                        protocol_cwd.push(component);
                    }
                }
                super::AgentFilesystemView {
                    protocol_cwd: protocol_cwd.to_string_lossy().into_owned(),
                    command_cwd: logical_cwd.clone(),
                    prompt_paths:
                        awaken_session_environment_contract::AgentPathView::workdir_relative(
                            logical_cwd,
                        ),
                }
            }
            Self::Namespace { .. } | Self::Container { .. } => {
                let protocol_cwd = working_directory.map_or_else(
                    || pc::WorkspaceLayout::ROOT.to_string(),
                    |relative| {
                        format!(
                            "{}/{}",
                            pc::WorkspaceLayout::ROOT.trim_end_matches('/'),
                            relative
                        )
                    },
                );
                super::AgentFilesystemView {
                    command_cwd: protocol_cwd.clone(),
                    protocol_cwd,
                    prompt_paths:
                        awaken_session_environment_contract::AgentPathView::sandbox_absolute(),
                }
            }
        }
    }

    pub(crate) fn agent_workspace_context(
        &self,
        working_directory: Option<&str>,
        has_acp: bool,
        has_native: bool,
    ) -> Result<Option<awaken_session_environment_contract::AgentWorkspaceContext>, &'static str>
    {
        if matches!(self, Self::Workdir { .. }) && has_acp && has_native {
            return Err(
                "TrustedHost fallback candidates cannot mix ACP and Native filesystem clients",
            );
        }
        let client = if has_acp {
            super::AgentFilesystemClient::AcpProcess
        } else {
            super::AgentFilesystemClient::NativeTools
        };
        let view = self.agent_filesystem_view(working_directory, client);
        match self {
            Self::Namespace { .. } | Self::Container { .. } => Ok(Some(
                awaken_session_environment_contract::AgentWorkspaceContext::SandboxAbsolute {
                    workspace_cwd: view.command_cwd,
                    outputs_dir: pc::WorkspaceLayout::OUTPUTS_ROOT.into(),
                },
            )),
            Self::Workdir { sandbox, .. } => {
                if sandbox.external_workspace().is_some() {
                    Ok(Some(
                        awaken_session_environment_contract::AgentWorkspaceContext::AuthorizedLocalWorkdir {
                            workspace_cwd: view.protocol_cwd,
                        },
                    ))
                } else {
                    Ok(Some(
                        awaken_session_environment_contract::AgentWorkspaceContext::IsolatedWorkdirRelative,
                    ))
                }
            }
        }
    }

    #[must_use]
    pub fn workdir(sandbox: LocalSandbox) -> Self {
        Self::Workdir {
            sandbox: Arc::new(sandbox),
            hand: None,
        }
    }

    pub(super) fn with_workdir_hand(
        mut self,
        config: Option<&super::provider::WorkdirHandConfig>,
    ) -> Self {
        if let (Self::Workdir { sandbox, hand }, Some(config)) = (&mut self, config) {
            *hand = Some(Arc::new(SessionHandExecutor::workdir_companion(
                sandbox.clone(),
                config.factory.clone(),
                config.companion.clone(),
                config.idle_after,
            )));
        }
        self
    }

    #[must_use]
    pub fn namespace(
        sandbox: NamespaceSandbox,
        hand_factory: Arc<dyn HandExecutorFactory>,
        hand_bin: impl Into<String>,
        hand_idle_after: std::time::Duration,
    ) -> Self {
        Self::namespace_companion(
            sandbox,
            hand_factory,
            awaken_sandbox_local::SandboxCompanion::standalone(hand_bin.into()),
            hand_idle_after,
        )
    }

    #[must_use]
    pub fn namespace_companion(
        sandbox: NamespaceSandbox,
        hand_factory: Arc<dyn HandExecutorFactory>,
        hand_companion: awaken_sandbox_local::SandboxCompanion,
        hand_idle_after: std::time::Duration,
    ) -> Self {
        Self::namespace_shared_companion(
            Arc::new(sandbox),
            hand_factory,
            hand_companion,
            hand_idle_after,
        )
    }

    pub(super) fn namespace_shared_companion(
        sandbox: Arc<NamespaceSandbox>,
        hand_factory: Arc<dyn HandExecutorFactory>,
        hand_companion: awaken_sandbox_local::SandboxCompanion,
        hand_idle_after: std::time::Duration,
    ) -> Self {
        let hand = Arc::new(SessionHandExecutor::namespace_companion(
            sandbox.clone(),
            hand_factory,
            hand_companion,
            hand_idle_after,
        ));
        Self::Namespace { sandbox, hand }
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) async fn container(
        sandbox: Arc<dyn awaken_provisioning_contract::SessionSandbox>,
        hand_factory: Arc<dyn HandExecutorFactory>,
        hand_bin: &str,
        hand_idle_after: std::time::Duration,
        hand_residency: awaken_session_environment_contract::ContainerHandResidency,
        capabilities: pc::SandboxCapabilities,
        clock: Arc<dyn awaken_time::WallClock>,
        source: ContainerProviderSource,
    ) -> Result<Self, pc::SandboxError> {
        let skills = Arc::new(ContainerSkillCache::default());
        let hand = Arc::new(SessionHandExecutor::container(
            sandbox.clone(),
            skills.clone(),
            hand_factory,
            hand_bin,
            hand_idle_after,
            hand_residency,
        ));
        Ok(Self::Container {
            sandbox,
            hand,
            skills,
            capabilities,
            clock,
            source,
        })
    }

    /// Exact capability evidence of the provider that created this live
    /// environment. Resource hot-plug admission must inspect the resident
    /// environment rather than a process default that may select another tier.
    pub(crate) fn capabilities(&self) -> pc::SandboxCapabilities {
        match self {
            Self::Workdir { .. } => awaken_sandbox_local::LocalProvider::capabilities(),
            Self::Namespace { .. } => awaken_sandbox_local::NamespaceProvider::capabilities(),
            Self::Container { capabilities, .. } => capabilities.clone(),
        }
    }

    /// Validate a complete replacement manifest against the resident backend's
    /// mount guarantees and hot-plug support before any projection is changed.
    pub(crate) fn validate_live_mount_replacement(
        &self,
        previous: &[pc::MountRequirement],
        next: &[pc::MountRequirement],
    ) -> Result<(), pc::SandboxError> {
        let capabilities = self.capabilities();
        if matches!(self, Self::Workdir { sandbox, .. } if sandbox.has_trusted_host_access()) {
            pc::validate_trusted_host_mount_requirements(next, &capabilities)
        } else {
            pc::validate_mount_requirements(next, &capabilities)
        }
        .map_err(pc::SandboxError::from)?;
        if previous != next
            && let Self::Container { sandbox, .. } = self
            && !sandbox.supports_live_mount_replacement(previous, next)
        {
            return Err(pc::SandboxError::unsupported(
                "late mount replacement is unsupported for this container input set",
            ));
        }
        Ok(())
    }

    /// Ordinary Workdir and Namespace never execute credentialed Repository Git
    /// operations on the host. Only Container Sandboxes and operator-authorized
    /// TrustedHost Workdir boundaries may carry credentialed Repository effects.
    pub(crate) fn allows_credentialed_repository(&self) -> bool {
        match self {
            Self::Container { .. } => true,
            Self::Workdir { sandbox, .. } => sandbox.has_trusted_host_access(),
            Self::Namespace { .. } => false,
        }
    }

    pub(crate) fn check_credentialed_repository(
        &self,
        credential: Option<&pc::RepositoryHttpBasicCredential>,
    ) -> Result<(), pc::SandboxError> {
        if credential.is_some() && !self.allows_credentialed_repository() {
            return Err(pc::SandboxError::unsupported(
                "credentialed Repository effects require a container Sandbox",
            ));
        }
        Ok(())
    }

    /// Fence tool dispatch and hibernate the current sandbox-resident Hand before
    /// changing the live resource projection. Workdir has no process-level path
    /// fidelity and retains its existing host-side structured-tool behavior.
    pub(crate) async fn begin_live_projection_update(
        &self,
    ) -> Result<Option<HandProjectionUpdate<'_>>, pc::SandboxError> {
        match self {
            Self::Workdir {
                hand: Some(hand), ..
            }
            | Self::Namespace { hand, .. }
            | Self::Container { hand, .. } => hand.begin_projection_update().await.map(Some),
            Self::Workdir { hand: None, .. } => Ok(None),
        }
    }

    /// Executable Hand for this realized environment. Namespace and Container
    /// execute through one sandbox-resident channel; only the explicitly weaker
    /// Only an explicitly weaker Workdir embedding uses host-side rooted tools;
    /// an installed TrustedHost Hand never falls back to that path.
    pub(crate) fn tool_executor(&self) -> Arc<dyn ToolExecutor> {
        match self {
            Self::Workdir {
                hand: Some(hand), ..
            }
            | Self::Namespace { hand, .. }
            | Self::Container { hand, .. } => hand.clone(),
            Self::Workdir { hand: None, .. } => Arc::new(RawToolRegistry::new(self.rooted_tools())),
        }
    }

    pub(crate) fn rooted_tools(&self) -> Vec<Arc<dyn RawTool>> {
        match self {
            Self::Workdir {
                sandbox,
                hand: None,
            } => sandbox.rooted_tools(),
            // Descriptors remain the canonical built-in set; execution is forced
            // through this environment's bound Hand in `SessionCtx`.
            Self::Workdir { hand: Some(_), .. }
            | Self::Namespace { .. }
            | Self::Container { .. } => awaken_ext_builtin_tools::all_hand_tools(),
        }
    }

    pub(crate) async fn spawn_agent(
        &self,
        command: pc::Command,
    ) -> Result<(Box<dyn pc::ProcessHandle>, Box<dyn AgentChannel>), pc::SandboxError> {
        match self {
            Self::Workdir {
                sandbox,
                hand: None,
            } => sandbox.spawn_agent(command).await,
            Self::Workdir {
                hand: Some(hand), ..
            }
            | Self::Namespace { hand, .. }
            | Self::Container { hand, .. } => hand.launcher().spawn_agent(command).await,
        }
    }
}
