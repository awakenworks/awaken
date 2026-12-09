//! Remote HTTPS Git Smart-HTTP backend (`github_repository`, `gitlab_repository`,
//! or any standard Smart-HTTP Git server).
//!
//! Injects outbound authorization headers resolved by the host/gateway outside
//! the sandbox, forbids retries on `git-receive-pack`, and parses `report-status`
//! to emit authoritative [`PushReceipt`]s.

use async_trait::async_trait;

use crate::backend::{
    GitProxyError, GitService, GitSmartHttpBackend, GitStreamResponse, GitTarget, PushReceipt,
    receipts_from_report_status,
};
use crate::pkt_line::GitReceivePackCommand;

/// Smart-HTTP backend forwarding to remote HTTPS Git providers via `reqwest`.
#[derive(Clone)]
pub struct RemoteHttpGitBackend {
    client: reqwest::Client,
}

type RemoteTargetRef<'a> = (&'a str, &'a [(String, String)]);

impl RemoteHttpGitBackend {
    #[must_use]
    pub fn new(client: reqwest::Client) -> Self {
        Self { client }
    }

    /// Construct a default `reqwest::Client` via [`awaken_outbound_http::rustls_client_builder`]
    /// without automatic redirects so outbound credentials cannot leak across redirect hops.
    pub fn with_default_client() -> Result<Self, GitProxyError> {
        let client = awaken_outbound_http::rustls_client_builder(
            awaken_outbound_http::TransportDeadline::streaming(std::time::Duration::from_secs(120)),
        )
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .map_err(|e| GitProxyError::Upstream(format!("failed to build HTTP client: {e}")))?;
        Ok(Self { client })
    }

    fn remote_target(target: &GitTarget) -> Result<RemoteTargetRef<'_>, GitProxyError> {
        match target {
            GitTarget::RemoteHttp { base_url, headers } => Ok((base_url.as_str(), headers)),
            GitTarget::LocalBare { .. } => Err(GitProxyError::BadRequest(
                "RemoteHttpGitBackend cannot serve LocalBare targets".into(),
            )),
        }
    }
}

#[async_trait]
impl GitSmartHttpBackend for RemoteHttpGitBackend {
    async fn info_refs(
        &self,
        target: &GitTarget,
        service: GitService,
    ) -> Result<GitStreamResponse, GitProxyError> {
        let (base_url, headers) = Self::remote_target(target)?;
        let url = format!(
            "{}/info/refs?service={}",
            base_url.trim_end_matches('/'),
            service.as_str()
        );
        let mut req = self.client.get(&url);
        for (name, value) in headers {
            req = req.header(name, value);
        }
        let resp = req
            .send()
            .await
            .map_err(|e| GitProxyError::Upstream(format!("git info/refs failed: {e}")))?;
        let status = resp.status().as_u16();
        let content_type = resp
            .headers()
            .get(reqwest::header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .map(str::to_owned)
            .unwrap_or_else(|| format!("application/x-{}-advertisement", service.as_str()));
        let body = resp
            .bytes()
            .await
            .map_err(|e| GitProxyError::Upstream(format!("git info/refs body failed: {e}")))?
            .to_vec();
        Ok(GitStreamResponse {
            status,
            content_type,
            body,
        })
    }

    async fn upload_pack(
        &self,
        target: &GitTarget,
        request_body: Vec<u8>,
        content_type: Option<&str>,
    ) -> Result<GitStreamResponse, GitProxyError> {
        let (base_url, headers) = Self::remote_target(target)?;
        let url = format!("{}/git-upload-pack", base_url.trim_end_matches('/'));
        let mut req = self
            .client
            .post(&url)
            .header(
                reqwest::header::CONTENT_TYPE,
                content_type.unwrap_or("application/x-git-upload-pack-request"),
            )
            .body(request_body);
        for (name, value) in headers {
            req = req.header(name, value);
        }
        let resp = req
            .send()
            .await
            .map_err(|e| GitProxyError::Upstream(format!("git-upload-pack failed: {e}")))?;
        let status = resp.status().as_u16();
        let content_type = resp
            .headers()
            .get(reqwest::header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("application/x-git-upload-pack-result")
            .to_owned();
        let body = resp
            .bytes()
            .await
            .map_err(|e| GitProxyError::Upstream(format!("git-upload-pack body failed: {e}")))?
            .to_vec();
        Ok(GitStreamResponse {
            status,
            content_type,
            body,
        })
    }

    async fn receive_pack(
        &self,
        target: &GitTarget,
        repo_ref: &str,
        commands: &[GitReceivePackCommand],
        request_body: Vec<u8>,
        content_type: Option<&str>,
    ) -> Result<(GitStreamResponse, Vec<PushReceipt>), GitProxyError> {
        let (base_url, headers) = Self::remote_target(target)?;
        let url = format!("{}/git-receive-pack", base_url.trim_end_matches('/'));
        let mut req = self
            .client
            .post(&url)
            .header(
                reqwest::header::CONTENT_TYPE,
                content_type.unwrap_or("application/x-git-receive-pack-request"),
            )
            .body(request_body);
        for (name, value) in headers {
            req = req.header(name, value);
        }
        // Push is non-idempotent: single upstream attempt, never retry/failover.
        let resp = req
            .send()
            .await
            .map_err(|e| GitProxyError::Upstream(format!("git-receive-pack failed: {e}")))?;
        let status = resp.status().as_u16();
        let content_type = resp
            .headers()
            .get(reqwest::header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("application/x-git-receive-pack-result")
            .to_owned();
        let body = resp
            .bytes()
            .await
            .map_err(|e| GitProxyError::Upstream(format!("git-receive-pack body failed: {e}")))?
            .to_vec();
        let receipts = if status == 200 {
            receipts_from_report_status(repo_ref, commands, &body)
        } else {
            Vec::new()
        };
        Ok((
            GitStreamResponse {
                status,
                content_type,
                body,
            },
            receipts,
        ))
    }
}
