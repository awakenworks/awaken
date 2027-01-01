// @formal surface requirement=session.lifecycle.session_state
// @formal reason: Declares the ACP process-launching role port of the one Session-owned environment;
// @formal reason: adds no authority beyond the existing SessionEnvironment contract.
//! ACP process-launching role of a realized Session environment.

use async_trait::async_trait;
use awaken_agent_channel::AgentChannel;
use awaken_provisioning_contract as pc;

use crate::agent_view::{AgentFilesystemView, AgentPathView};

/// Where an ACP Agent process is launched. Consumers: the ACP channel source,
/// Session MCP attachment.
#[async_trait]
pub trait AgentProcessEnvironment: Send + Sync {
    /// Whether the environment is a container.
    fn is_container(&self) -> bool;

    /// The deployment-selected in-sandbox helper shared with the Session
    /// Hand, when the environment has one.
    fn channel_helper(&self) -> Option<String>;

    /// Fixed leading arguments placed before the helper role name (empty for a
    /// standalone `awaken-sandbox` binary; `["__sandbox"]` when invoking
    /// `awaken` in embedded multi-call self-reexec mode).
    fn channel_helper_prefix_args(&self) -> Vec<String> {
        Vec::new()
    }

    /// Whether a child runs as the trusted host user and can consume that
    /// user's PATH/HOME-owned CLI identity.
    fn supports_host_identity(&self) -> bool;

    /// The config home path the Agent process sees.
    fn config_home(&self) -> String;

    /// The jail-relative path the config home is materialized at.
    fn config_home_logical(&self) -> String;

    /// The workspace path the Agent process sees.
    fn workspace_cwd(&self) -> String;

    /// The Agent's filesystem view as an ACP process, derived from the one
    /// validated working directory: sandbox-absolute paths below the
    /// workspace. A tier whose process sees host paths states its own view.
    fn filesystem_view(&self, working_directory: Option<&str>) -> AgentFilesystemView {
        let workspace = self.workspace_cwd();
        let (protocol_cwd, command_cwd) = working_directory.map_or_else(
            || (workspace.clone(), workspace),
            |relative| {
                let logical = format!(
                    "{}/{}",
                    pc::WorkspaceLayout::ROOT.trim_end_matches('/'),
                    relative
                );
                (logical.clone(), logical)
            },
        );
        AgentFilesystemView {
            protocol_cwd,
            command_cwd,
            prompt_paths: AgentPathView::sandbox_absolute(),
        }
    }

    /// Write `contents` at a logical path inside the environment.
    async fn materialize_inline(
        &self,
        logical: &str,
        contents: &[u8],
    ) -> Result<(), pc::SandboxError>;

    /// Launch the Agent process and open its channel.
    async fn spawn_agent(
        &self,
        command: pc::Command,
    ) -> Result<(Box<dyn pc::ProcessHandle>, Box<dyn AgentChannel>), pc::SandboxError>;
}
