//! #2 Exhaustive Poll-N Cancellation Safety for MCP `HttpTransport`.
//!
//! Systematically drops `HttpTransport::list_tools()` at every `Poll::Pending`
//! suspension point `k = 1..N`, proving `PendingResponseGuard` cleans up its
//! slot without leaking or deadlocking subsequent requests.

use std::future::Future;
use std::pin::Pin;
use std::task::{Context, Poll};

use awaken_ext_mcp::{Credential, HttpTransport, McpToolTransport};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

struct CancelAtPoll<F> {
    fut: Pin<Box<F>>,
    pending_seen: usize,
    cancel_after_pending: usize,
}

impl<F> CancelAtPoll<F> {
    fn new(fut: F, cancel_after_pending: usize) -> Self {
        Self {
            fut: Box::pin(fut),
            pending_seen: 0,
            cancel_after_pending,
        }
    }
}

impl<F: Future> Future for CancelAtPoll<F> {
    type Output = Result<F::Output, usize>;

    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        match self.fut.as_mut().poll(cx) {
            Poll::Ready(out) => Poll::Ready(Ok(out)),
            Poll::Pending => {
                self.pending_seen += 1;
                if self.pending_seen >= self.cancel_after_pending {
                    Poll::Ready(Err(self.pending_seen))
                } else {
                    Poll::Pending
                }
            }
        }
    }
}

#[tokio::test]
async fn http_transport_cancel_at_every_poll_cleans_up_pending_and_remains_usable() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();

    let server = tokio::spawn(async move {
        loop {
            let Ok((mut stream, _)) = listener.accept().await else {
                break;
            };
            tokio::spawn(async move {
                let mut buf = [0u8; 4096];
                let n = stream.read(&mut buf).await.unwrap_or(0);
                if n == 0 {
                    return;
                }
                let req = String::from_utf8_lossy(&buf[..n]);
                let id: i64 = req
                    .split("\"id\":")
                    .nth(1)
                    .and_then(|s| s.split([',', '}']).next())
                    .and_then(|s| s.trim().parse().ok())
                    .unwrap_or(1);
                let body = format!(
                    r#"{{"jsonrpc":"2.0","id":{id},"result":{{"tools":[{{"name":"ping","description":"ok","inputSchema":{{"type":"object"}}}}]}}}}"#
                );
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
                let _ = stream.write_all(resp.as_bytes()).await;
            });
        }
    });

    let transport = HttpTransport::new(format!("http://{addr}"), Credential::None);
    let mut cancelled_any = false;
    for cancel_at in 1..=6usize {
        if CancelAtPoll::new(transport.list_tools(), cancel_at)
            .await
            .is_err()
        {
            cancelled_any = true;
        }
        // Immediately after a mid-await cancellation, a fresh call must succeed.
        let tools = transport
            .list_tools()
            .await
            .expect("transport must stay healthy after cancelled request");
        assert_eq!(tools.len(), 1);
        assert_eq!(tools[0].name, "ping");
    }
    assert!(cancelled_any, "must cancel at least one real Pending poll");
    server.abort();
}
