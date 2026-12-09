// @formal surface requirement=credential.plaintext_boundary.exact_holder
// @formal reason: defines the Git Smart-HTTP grant authorization and backend ports that keep upstream repository credentials outside the sandbox
//! Provider-neutral Git Smart-HTTP authorization and backend traits shared
//! across `awaken`, `awaken-cloud`, and `awaken-flow`.

use std::path::PathBuf;
use std::sync::Arc;

use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::pkt_line::{GitReceivePackCommand, RefPushPolicy, RefPushRejection};

/// Read vs Write Git Smart-HTTP operation class.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GitOperation {
    Read,
    Write,
}

/// Git Smart-HTTP service name.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GitService {
    UploadPack,
    ReceivePack,
}

impl GitService {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::UploadPack => "git-upload-pack",
            Self::ReceivePack => "git-receive-pack",
        }
    }

    #[must_use]
    pub const fn operation(self) -> GitOperation {
        match self {
            Self::UploadPack => GitOperation::Read,
            Self::ReceivePack => GitOperation::Write,
        }
    }

    #[must_use]
    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "" | "git-upload-pack" => Some(Self::UploadPack),
            "git-receive-pack" => Some(Self::ReceivePack),
            _ => None,
        }
    }
}

/// Resolved backend target for one authorized Git Smart-HTTP request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GitTarget {
    /// Remote HTTPS Git repository (GitHub, GitLab, Gitea, etc.) with
    /// caller-supplied outbound auth headers injected outside the sandbox.
    RemoteHttp {
        base_url: String,
        headers: Vec<(String, String)>,
    },
    /// Whitelisted local bare Git repository on the host (zero external secrets).
    LocalBare { bare_repo: PathBuf },
}

/// Authoritative grant returned by [`GitGrantAuthorizer::authorize`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AuthorizedGitGrant {
    pub repo_ref: String,
    pub operation: GitOperation,
    pub target: GitTarget,
    pub ref_policy: RefPushPolicy,
    /// Optional correlation label (e.g. `work_unit_id` or `grant_id`) for
    /// push-receipt attribution.
    pub subject_label: Option<String>,
}

/// Unforgeable server-side receipt emitted only after a `git-receive-pack`
/// command is confirmed accepted (`unpack ok` + `ok <ref>`).
#[derive(Debug, Clone, Eq, Serialize, Deserialize)]
pub struct PushReceipt {
    pub repo_ref: String,
    pub ref_name: String,
    pub old_sha: String,
    pub new_sha: String,
}

impl PushReceipt {
    /// Canonical identity tuple for a confirmed ref update receipt.
    #[must_use]
    pub fn identity(&self) -> (&str, &str, &str, &str) {
        (
            self.repo_ref.as_str(),
            self.ref_name.as_str(),
            self.old_sha.as_str(),
            self.new_sha.as_str(),
        )
    }
}

impl PartialEq for PushReceipt {
    fn eq(&self, other: &Self) -> bool {
        self.identity() == other.identity()
    }
}

/// Wire response produced by a [`GitSmartHttpBackend`].
#[derive(Debug, Clone)]
pub struct GitStreamResponse {
    pub status: u16,
    pub content_type: String,
    pub body: Vec<u8>,
}

/// Error classes returned across the Git Smart-HTTP boundary.
#[derive(Debug, Error)]
pub enum GitProxyError {
    #[error("unauthorized: {0}")]
    Unauthorized(String),
    #[error("forbidden: {0}")]
    Forbidden(String),
    #[error("bad request: {0}")]
    BadRequest(String),
    #[error("not found: {0}")]
    NotFound(String),
    #[error("upstream error: {0}")]
    Upstream(String),
}

impl From<RefPushRejection> for GitProxyError {
    fn from(error: RefPushRejection) -> Self {
        Self::Forbidden(error.to_string())
    }
}

/// Verifies a short-lived capability token and resolves the exact repository
/// target and ref fence for a Git Smart-HTTP request.
#[async_trait]
pub trait GitGrantAuthorizer: Send + Sync {
    async fn authorize(
        &self,
        token: &str,
        repo_ref: &str,
        operation: GitOperation,
        receive_pack_commands: Option<&[GitReceivePackCommand]>,
    ) -> Result<AuthorizedGitGrant, GitProxyError>;
}

/// Executes Smart-HTTP protocol exchanges against a resolved [`GitTarget`].
#[async_trait]
pub trait GitSmartHttpBackend: Send + Sync {
    async fn info_refs(
        &self,
        target: &GitTarget,
        service: GitService,
    ) -> Result<GitStreamResponse, GitProxyError>;

    async fn upload_pack(
        &self,
        target: &GitTarget,
        request_body: Vec<u8>,
        content_type: Option<&str>,
    ) -> Result<GitStreamResponse, GitProxyError>;

    async fn receive_pack(
        &self,
        target: &GitTarget,
        repo_ref: &str,
        commands: &[GitReceivePackCommand],
        request_body: Vec<u8>,
        content_type: Option<&str>,
    ) -> Result<(GitStreamResponse, Vec<PushReceipt>), GitProxyError>;
}

/// Receives confirmed server-side push receipts after a `git-receive-pack` succeeds.
pub trait PushReceiptSink: Send + Sync {
    fn record_receipts(&self, grant: &AuthorizedGitGrant, receipts: &[PushReceipt]);
}

/// Dispatches `GitTarget::LocalBare` and `GitTarget::RemoteHttp` to their
/// respective backends so one router serves both local bare repos and GitHub.
pub struct CompositeGitSmartHttpBackend {
    local: Option<Arc<dyn GitSmartHttpBackend>>,
    remote: Option<Arc<dyn GitSmartHttpBackend>>,
}

impl CompositeGitSmartHttpBackend {
    #[must_use]
    pub fn new(
        local: Option<Arc<dyn GitSmartHttpBackend>>,
        remote: Option<Arc<dyn GitSmartHttpBackend>>,
    ) -> Self {
        Self { local, remote }
    }

    fn select(&self, target: &GitTarget) -> Result<&dyn GitSmartHttpBackend, GitProxyError> {
        match target {
            GitTarget::LocalBare { .. } => self.local.as_deref().ok_or_else(|| {
                GitProxyError::Forbidden("local bare git backend is disabled".into())
            }),
            GitTarget::RemoteHttp { .. } => self.remote.as_deref().ok_or_else(|| {
                GitProxyError::Forbidden("remote HTTP git backend is disabled".into())
            }),
        }
    }
}

#[async_trait]
impl GitSmartHttpBackend for CompositeGitSmartHttpBackend {
    async fn info_refs(
        &self,
        target: &GitTarget,
        service: GitService,
    ) -> Result<GitStreamResponse, GitProxyError> {
        self.select(target)?.info_refs(target, service).await
    }

    async fn upload_pack(
        &self,
        target: &GitTarget,
        request_body: Vec<u8>,
        content_type: Option<&str>,
    ) -> Result<GitStreamResponse, GitProxyError> {
        self.select(target)?
            .upload_pack(target, request_body, content_type)
            .await
    }

    async fn receive_pack(
        &self,
        target: &GitTarget,
        repo_ref: &str,
        commands: &[GitReceivePackCommand],
        request_body: Vec<u8>,
        content_type: Option<&str>,
    ) -> Result<(GitStreamResponse, Vec<PushReceipt>), GitProxyError> {
        self.select(target)?
            .receive_pack(target, repo_ref, commands, request_body, content_type)
            .await
    }
}

/// Build authoritative [`PushReceipt`]s by intersecting the requested
/// `git-receive-pack` commands with the upstream `report-status` acceptance list.
#[must_use]
pub fn receipts_from_report_status(
    repo_ref: &str,
    commands: &[GitReceivePackCommand],
    response_body: &[u8],
) -> Vec<PushReceipt> {
    let report = crate::pkt_line::parse_receive_pack_report_status(response_body);
    if !report.unpack_ok {
        return Vec::new();
    }
    commands
        .iter()
        .filter(|cmd| {
            report
                .accepted_refs
                .iter()
                .any(|accepted| accepted == &cmd.ref_name)
        })
        .map(|cmd| PushReceipt {
            repo_ref: repo_ref.to_owned(),
            ref_name: cmd.ref_name.clone(),
            old_sha: cmd.old_oid.clone(),
            new_sha: cmd.new_oid.clone(),
        })
        .collect()
}
