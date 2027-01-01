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

const INFO_REFS_MAX_BODY_BYTES: usize = 16 * 1024 * 1024;
const PACK_MAX_BODY_BYTES: usize = 256 * 1024 * 1024;
const INFO_REFS_MAX_ATTEMPTS: usize = 2;

/// Smart-HTTP backend forwarding to remote HTTPS Git providers via `reqwest`.
#[derive(Clone)]
pub struct RemoteHttpGitBackend {
    client: reqwest::Client,
    info_refs_max_body_bytes: usize,
    pack_max_body_bytes: usize,
}

type RemoteTargetRef<'a> = (&'a str, &'a [(String, String)]);

impl RemoteHttpGitBackend {
    #[must_use]
    pub fn new(client: reqwest::Client) -> Self {
        Self {
            client,
            info_refs_max_body_bytes: INFO_REFS_MAX_BODY_BYTES,
            pack_max_body_bytes: PACK_MAX_BODY_BYTES,
        }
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
        Ok(Self::new(client))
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

async fn read_bounded_body(
    mut resp: reqwest::Response,
    max_bytes: usize,
    operation: &str,
) -> Result<Vec<u8>, GitProxyError> {
    if let Some(len) = resp.content_length()
        && len > max_bytes as u64
    {
        return Err(GitProxyError::Upstream(format!(
            "{operation} response body exceeded {max_bytes} byte limit"
        )));
    }
    let mut body = Vec::new();
    while let Some(chunk) = resp
        .chunk()
        .await
        .map_err(|e| GitProxyError::Upstream(format!("{operation} body failed: {e}")))?
    {
        if body.len().saturating_add(chunk.len()) > max_bytes {
            return Err(GitProxyError::Upstream(format!(
                "{operation} response body exceeded {max_bytes} byte limit"
            )));
        }
        body.extend_from_slice(&chunk);
    }
    Ok(body)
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
        // `info/refs` is an idempotent read-only discovery endpoint; bound retries
        // strictly to transport errors or transient 429/5xx responses.
        let mut last_error = None;
        for attempt in 0..INFO_REFS_MAX_ATTEMPTS {
            let mut req = self.client.get(&url);
            for (name, value) in headers {
                req = req.header(name, value);
            }
            let resp = match req.send().await {
                Ok(resp) => resp,
                Err(e) => {
                    last_error = Some(GitProxyError::Upstream(format!(
                        "git info/refs failed: {e}"
                    )));
                    if attempt + 1 < INFO_REFS_MAX_ATTEMPTS {
                        continue;
                    }
                    break;
                }
            };
            let status = resp.status().as_u16();
            if (status == 429 || status >= 500) && attempt + 1 < INFO_REFS_MAX_ATTEMPTS {
                continue;
            }
            let content_type = resp
                .headers()
                .get(reqwest::header::CONTENT_TYPE)
                .and_then(|v| v.to_str().ok())
                .map(str::to_owned)
                .unwrap_or_else(|| format!("application/x-{}-advertisement", service.as_str()));
            let body = match read_bounded_body(resp, self.info_refs_max_body_bytes, "git info/refs")
                .await
            {
                Ok(body) => body,
                Err(error) => {
                    last_error = Some(error);
                    if attempt + 1 < INFO_REFS_MAX_ATTEMPTS
                        && !matches!(last_error.as_ref(), Some(GitProxyError::Upstream(msg)) if msg.contains("byte limit"))
                    {
                        continue;
                    }
                    break;
                }
            };
            return Ok(GitStreamResponse {
                status,
                content_type,
                body,
            });
        }
        Err(last_error.unwrap_or_else(|| GitProxyError::Upstream("git info/refs failed".into())))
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
        let body = read_bounded_body(resp, self.pack_max_body_bytes, "git-upload-pack").await?;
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
        let body = read_bounded_body(resp, self.pack_max_body_bytes, "git-receive-pack").await?;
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

    #[tokio::test]
    async fn real_tcp_fault_matrix_retries_idempotent_info_refs_and_never_retries_receive_pack() {
        // 1. info_refs: 503 on attempt 1 -> retries and succeeds on attempt 2.
        let hits = Arc::new(AtomicUsize::new(0));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base_url = format!("http://{}", listener.local_addr().unwrap());
        let server = tokio::spawn({
            let hits = Arc::clone(&hits);
            async move {
                loop {
                    let Ok((mut socket, _)) = listener.accept().await else {
                        break;
                    };
                    let ordinal = hits.fetch_add(1, Ordering::SeqCst);
                    tokio::spawn(async move {
                        let mut buf = vec![0_u8; 4096];
                        let _ = socket.read(&mut buf).await;
                        if ordinal == 0 {
                            let _ = socket
                                .write_all(b"HTTP/1.1 503 Service Unavailable\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
                                .await;
                        } else {
                            let body = b"001e# service=git-upload-pack\n0000";
                            let resp = format!(
                                "HTTP/1.1 200 OK\r\nContent-Type: application/x-git-upload-pack-advertisement\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                                body.len()
                            );
                            let _ = socket.write_all(resp.as_bytes()).await;
                            let _ = socket.write_all(body).await;
                        }
                    });
                }
            }
        });
        let backend = RemoteHttpGitBackend::with_default_client().unwrap();
        let target = GitTarget::RemoteHttp {
            base_url,
            headers: Vec::new(),
        };
        let resp = backend
            .info_refs(&target, GitService::UploadPack)
            .await
            .expect("transient 503 on idempotent info/refs must recover on retry");
        assert_eq!(resp.status, 200);
        assert_eq!(hits.load(Ordering::SeqCst), 2);
        server.abort();

        // 2. info_refs: oversized body fails closed without retrying.
        let oversized_hits = Arc::new(AtomicUsize::new(0));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base_url = format!("http://{}", listener.local_addr().unwrap());
        let server = tokio::spawn({
            let oversized_hits = Arc::clone(&oversized_hits);
            async move {
                if let Ok((mut socket, _)) = listener.accept().await {
                    oversized_hits.fetch_add(1, Ordering::SeqCst);
                    let mut buf = vec![0_u8; 4096];
                    let _ = socket.read(&mut buf).await;
                    let body = vec![b'x'; 512];
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        body.len()
                    );
                    let _ = socket.write_all(resp.as_bytes()).await;
                    let _ = socket.write_all(&body).await;
                }
            }
        });
        let mut bounded_backend = RemoteHttpGitBackend::with_default_client().unwrap();
        bounded_backend.info_refs_max_body_bytes = 64;
        let err = bounded_backend
            .info_refs(
                &GitTarget::RemoteHttp {
                    base_url,
                    headers: Vec::new(),
                },
                GitService::UploadPack,
            )
            .await
            .expect_err("oversized info/refs body must fail closed");
        assert!(err.to_string().contains("byte limit"));
        assert_eq!(oversized_hits.load(Ordering::SeqCst), 1);
        server.abort();

        // 3. receive_pack: 200 OK truncated mid-body MUST fail closed on single attempt
        //    (never retry a push and never emit partial/false success receipts).
        let push_hits = Arc::new(AtomicUsize::new(0));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base_url = format!("http://{}", listener.local_addr().unwrap());
        let server = tokio::spawn({
            let push_hits = Arc::clone(&push_hits);
            async move {
                loop {
                    let Ok((mut socket, _)) = listener.accept().await else {
                        break;
                    };
                    push_hits.fetch_add(1, Ordering::SeqCst);
                    let mut buf = vec![0_u8; 4096];
                    let _ = socket.read(&mut buf).await;
                    let _ = socket
                        .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 500\r\nConnection: close\r\n\r\n000eunpack ok\n")
                        .await;
                    // Close early before promised Content-Length.
                }
            }
        });
        let err = backend
            .receive_pack(
                &GitTarget::RemoteHttp {
                    base_url,
                    headers: Vec::new(),
                },
                "origin",
                &[],
                b"0000".to_vec(),
                None,
            )
            .await
            .expect_err("truncated 200 receive-pack body must fail closed");
        assert!(matches!(err, GitProxyError::Upstream(_)));
        assert_eq!(
            push_hits.load(Ordering::SeqCst),
            1,
            "non-idempotent git-receive-pack must never retry"
        );
        server.abort();
    }
}
