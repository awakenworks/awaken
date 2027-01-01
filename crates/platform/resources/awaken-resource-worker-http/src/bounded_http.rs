// @formal surface requirement=worker.remote_execution.remote_protocol
// @formal reason: Bounded-body and idempotent-retry transport helper for authenticated Worker resource reads; claim authority remains on the Coordinator boundary.
//! Bounded-body and idempotent-retry transport helpers for Worker resource-plane reads.

use awaken_worker_transport_security::WorkerUpstream;

pub(crate) const MAX_FILE_CONTENT_BYTES: usize = 128 * 1024 * 1024;
pub(crate) const MAX_SKILL_BUNDLE_BYTES: usize = 32 * 1024 * 1024;
pub(crate) const MAX_REPOSITORY_BINDING_BYTES: usize = 2 * 1024 * 1024;
const MAX_IDEMPOTENT_READ_ATTEMPTS: usize = 2;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum WorkerReadStatusClass {
    Success,
    RetryableTransient,
    TerminalClientOrPolicy,
}

pub(crate) const fn classify_worker_read_status(status: u16) -> WorkerReadStatusClass {
    match status {
        200..=299 => WorkerReadStatusClass::Success,
        429 | 500..=599 => WorkerReadStatusClass::RetryableTransient,
        _ => WorkerReadStatusClass::TerminalClientOrPolicy,
    }
}

pub(crate) struct BoundedWorkerResponse {
    pub(crate) status: http::StatusCode,
    pub(crate) headers: http::HeaderMap,
    pub(crate) body: Vec<u8>,
}

/// Execute an idempotent Worker read POST against the authenticated Coordinator
/// upstream with a strict response-body byte ceiling, retrying once on transport
/// errors, transient 429/5xx statuses, or mid-body truncation.
/// Authoritative 2xx / 4xx responses (including 404) are returned immediately,
/// and oversized bodies fail closed without retrying.
pub(crate) async fn send_idempotent_worker_post_bounded<B: serde::Serialize>(
    upstream: &WorkerUpstream,
    path: &str,
    body: &B,
    max_bytes: usize,
    label: &str,
) -> Result<BoundedWorkerResponse, String> {
    let mut last_error = None;
    for attempt in 0..MAX_IDEMPOTENT_READ_ATTEMPTS {
        let request = upstream
            .http_client()
            .post(format!("{}{path}", upstream.base_url()))
            .json(body);
        let request = upstream.authorize_request("POST", path, request)?;
        let mut response = match request.send().await {
            Ok(response) => response,
            Err(error) => {
                last_error = Some(error.to_string());
                if attempt + 1 < MAX_IDEMPOTENT_READ_ATTEMPTS {
                    continue;
                }
                break;
            }
        };
        let status = response.status();
        if classify_worker_read_status(status.as_u16()) == WorkerReadStatusClass::RetryableTransient
            && attempt + 1 < MAX_IDEMPOTENT_READ_ATTEMPTS
        {
            continue;
        }
        let headers = response.headers().clone();
        if status != http::StatusCode::OK {
            return Ok(BoundedWorkerResponse {
                status,
                headers,
                body: Vec::new(),
            });
        }
        if let Some(len) = response.content_length()
            && len > max_bytes as u64
        {
            return Err(format!("{label} exceeded {max_bytes} byte limit"));
        }
        let mut bytes = Vec::new();
        let mut body_truncated = false;
        loop {
            match response.chunk().await {
                Ok(Some(chunk)) => {
                    if bytes.len().saturating_add(chunk.len()) > max_bytes {
                        return Err(format!("{label} exceeded {max_bytes} byte limit"));
                    }
                    bytes.extend_from_slice(&chunk);
                }
                Ok(None) => break,
                Err(error) => {
                    last_error = Some(format!("{label} body read failed: {error}"));
                    body_truncated = true;
                    break;
                }
            }
        }
        if body_truncated {
            if attempt + 1 < MAX_IDEMPOTENT_READ_ATTEMPTS {
                continue;
            }
            break;
        }
        return Ok(BoundedWorkerResponse {
            status,
            headers,
            body: bytes,
        });
    }
    Err(last_error.unwrap_or_else(|| format!("request to {path} failed")))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

    #[tokio::test]
    async fn idempotent_worker_read_retries_transient_503_and_bounds_body_size() {
        // 1. 503 on attempt 1 -> retries and succeeds on attempt 2.
        let hits = Arc::new(AtomicUsize::new(0));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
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
                            let body = b"hello-bounded";
                            let resp = format!(
                                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                                body.len()
                            );
                            let _ = socket.write_all(resp.as_bytes()).await;
                            let _ = socket.write_all(body).await;
                        }
                    });
                }
            }
        });
        let upstream = WorkerUpstream::new(url);
        let resp = send_idempotent_worker_post_bounded(
            &upstream,
            "/probe",
            &serde_json::json!({}),
            64,
            "probe",
        )
        .await
        .expect("transient 503 must recover on retry");
        assert_eq!(resp.status, http::StatusCode::OK);
        assert_eq!(resp.body, b"hello-bounded");
        assert_eq!(hits.load(Ordering::SeqCst), 2);
        server.abort();

        // 2. 404 returns immediately without retrying.
        let not_found_hits = Arc::new(AtomicUsize::new(0));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let server = tokio::spawn({
            let not_found_hits = Arc::clone(&not_found_hits);
            async move {
                if let Ok((mut socket, _)) = listener.accept().await {
                    not_found_hits.fetch_add(1, Ordering::SeqCst);
                    let mut buf = vec![0_u8; 4096];
                    let _ = socket.read(&mut buf).await;
                    let _ = socket
                        .write_all(b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
                        .await;
                }
            }
        });
        let upstream = WorkerUpstream::new(url);
        let resp = send_idempotent_worker_post_bounded(
            &upstream,
            "/probe",
            &serde_json::json!({}),
            64,
            "probe",
        )
        .await
        .unwrap();
        assert_eq!(resp.status, http::StatusCode::NOT_FOUND);
        assert_eq!(not_found_hits.load(Ordering::SeqCst), 1);
        server.abort();

        // 3. Oversized body fails closed without retrying.
        let oversized_hits = Arc::new(AtomicUsize::new(0));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let server = tokio::spawn({
            let oversized_hits = Arc::clone(&oversized_hits);
            async move {
                if let Ok((mut socket, _)) = listener.accept().await {
                    oversized_hits.fetch_add(1, Ordering::SeqCst);
                    let mut buf = vec![0_u8; 4096];
                    let _ = socket.read(&mut buf).await;
                    let body = vec![b'z'; 512];
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        body.len()
                    );
                    let _ = socket.write_all(resp.as_bytes()).await;
                    let _ = socket.write_all(&body).await;
                }
            }
        });
        let upstream = WorkerUpstream::new(url);
        let err = send_idempotent_worker_post_bounded(
            &upstream,
            "/probe",
            &serde_json::json!({}),
            64,
            "probe",
        )
        .await
        .err()
        .expect("oversized body must fail closed");
        assert!(err.contains("byte limit"));
        assert_eq!(oversized_hits.load(Ordering::SeqCst), 1);
        server.abort();
    }
}
