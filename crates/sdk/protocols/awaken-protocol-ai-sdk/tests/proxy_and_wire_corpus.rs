//! #5 Real TCP Programmable Fault Proxy (Anti-Buffering Headers, Live TTFB,
//! Abrupt Mid-Stream Drop/RST) & #8 Recorded Vercel AI SDK v6 Wire Corpus tests.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use awaken_agent_contract::agent::message::{Id, Message, Role};
use awaken_agent_contract::agent::run::EndCause;
use awaken_agent_contract::event::{AgentEvent, Delta};
use awaken_agent_contract::stream::Event;
use awaken_runtime_contract::runs::{Pending, RunError, RunResume, Runs, StepOutcome};
use serde_json::json;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::Notify;

struct StreamingFixtureRuntime {
    release_turn: Arc<Notify>,
    first_chunk_sent: Arc<Notify>,
    interrupted: Arc<AtomicBool>,
    interrupted_notify: Arc<Notify>,
}

#[async_trait::async_trait]
impl Runs for StreamingFixtureRuntime {
    async fn run(
        &self,
        _: &str,
        _: &str,
        _: Option<String>,
        _: Vec<Message>,
    ) -> Result<StepOutcome, RunError> {
        unreachable!()
    }

    async fn run_streaming(
        &self,
        _: &str,
        _: &str,
        _: Option<String>,
        _: Vec<Message>,
        sink: Arc<dyn awaken_agent_contract::stream::sink::Sink>,
    ) -> Result<StepOutcome, RunError> {
        let _ = sink
            .send(Event {
                run_id: awaken_agent_contract::agent::run::Id("r-tcp".into()),
                kind: AgentEvent::Delta(Delta::TextDelta {
                    delta: "live-chunk-1".into(),
                }),
            })
            .await;
        self.first_chunk_sent.notify_one();
        // Hold the turn open until either released or interrupted on TCP drop.
        tokio::select! {
            _ = self.release_turn.notified() => {}
            _ = self.interrupted_notify.notified() => {}
        }
        Ok(StepOutcome::ended(
            vec![Message::text(
                Id("a1".into()),
                Role::Assistant,
                "live-chunk-1",
            )],
            EndCause::NaturalEnd,
        ))
    }

    async fn resume(
        &self,
        _: &str,
        _: &str,
        _: &str,
        _: RunResume,
    ) -> Result<StepOutcome, RunError> {
        unreachable!()
    }

    async fn history(&self, _: &str) -> Result<Vec<Message>, RunError> {
        Ok(Vec::new())
    }

    async fn pending(&self, _: &str) -> Result<Option<Pending>, RunError> {
        Ok(None)
    }

    async fn interrupt(&self, _: &str) -> Result<(), RunError> {
        self.interrupted.store(true, Ordering::SeqCst);
        self.interrupted_notify.notify_waiters();
        Ok(())
    }

    fn model(&self) -> String {
        "tcp-streaming-fixture".into()
    }
}

#[tokio::test]
async fn real_tcp_sse_sets_anti_buffering_headers_and_streams_live_before_turn_ends() {
    // #5 Proxy Buffering & Live TTFB Oracle over REAL loopback TCP socket:
    // Verifies Nginx anti-buffering header `X-Accel-Buffering: no`,
    // `Cache-Control: no-cache, no-transform`, and that `live-chunk-1` arrives
    // over TCP BEFORE `release_turn` is notified (proving zero whole-turn buffering).
    let release_turn = Arc::new(Notify::new());
    let first_chunk_sent = Arc::new(Notify::new());
    let interrupted = Arc::new(AtomicBool::new(false));
    let interrupted_notify = Arc::new(Notify::new());

    let app = awaken_protocol_ai_sdk::router::router(
        Arc::new(StreamingFixtureRuntime {
            release_turn: release_turn.clone(),
            first_chunk_sent: first_chunk_sent.clone(),
            interrupted: interrupted.clone(),
            interrupted_notify: interrupted_notify.clone(),
        }),
        "ws-tcp".into(),
    );

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });

    let body = json!({
        "threadId": "t-tcp-live",
        "messages": [
            { "id": "u1", "role": "user", "parts": [{ "type": "text", "text": "hello" }] }
        ]
    })
    .to_string();
    let raw_req = format!(
        "POST /v1/ai-sdk/threads/t-tcp-live/runs HTTP/1.1\r\nHost: {addr}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
        body.len(),
        body
    );

    let mut client = TcpStream::connect(addr).await.unwrap();
    client.write_all(raw_req.as_bytes()).await.unwrap();

    // Read until both headers and first live chunk arrive WHILE turn is STILL held!
    let mut received = Vec::new();
    let mut buf = [0u8; 4096];
    let saw_live = tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            let n = client.read(&mut buf).await.unwrap();
            assert!(n > 0, "stream closed prematurely");
            received.extend_from_slice(&buf[..n]);
            let text = String::from_utf8_lossy(&received);
            if text.contains("live-chunk-1") {
                return text.into_owned();
            }
        }
    })
    .await
    .expect("live delta must flush over real TCP before turn completes");

    let lower = saw_live.to_ascii_lowercase();
    assert!(
        lower.contains("content-type: text/event-stream"),
        "missing SSE content-type: {saw_live}"
    );
    assert!(
        lower.contains("cache-control: no-cache, no-transform"),
        "missing Cache-Control anti-transform header: {saw_live}"
    );
    assert!(
        lower.contains("x-accel-buffering: no"),
        "missing Nginx X-Accel-Buffering: no anti-buffering header: {saw_live}"
    );

    // Now release turn and verify clean `[DONE]` termination.
    release_turn.notify_one();
    let mut tail = Vec::new();
    tokio::time::timeout(Duration::from_secs(2), client.read_to_end(&mut tail))
        .await
        .expect("stream closes cleanly after release")
        .unwrap();
    let full = format!("{saw_live}{}", String::from_utf8_lossy(&tail));
    assert!(full.contains("data: [DONE]"), "missing [DONE]: {full}");
    server.abort();
}

#[tokio::test]
async fn real_tcp_abrupt_drop_mid_stream_via_fault_proxy_interrupts_turn() {
    // #5 Programmable Fault Proxy mid-stream TCP abort:
    // Client connects through an in-process TCP fault proxy. Once the proxy
    // relays response headers + the first SSE chunk, the proxy abruptly drops
    // the upstream TCP connection mid-stream (simulating proxy timeout / RST).
    // Server must detect the dead socket and call `interrupt()` promptly.
    let release_turn = Arc::new(Notify::new());
    let first_chunk_sent = Arc::new(Notify::new());
    let interrupted = Arc::new(AtomicBool::new(false));
    let interrupted_notify = Arc::new(Notify::new());

    let app = awaken_protocol_ai_sdk::router::router(
        Arc::new(StreamingFixtureRuntime {
            release_turn: release_turn.clone(),
            first_chunk_sent: first_chunk_sent.clone(),
            interrupted: interrupted.clone(),
            interrupted_notify: interrupted_notify.clone(),
        }),
        "ws-proxy".into(),
    );

    let backend_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let backend_addr = backend_listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        let _ = axum::serve(backend_listener, app).await;
    });

    // Programmable fault proxy: forwards request, relays until `live-chunk-1`,
    // then abruptly kills the upstream TCP connection mid-stream!
    let proxy_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let proxy_addr = proxy_listener.local_addr().unwrap();
    let proxy = tokio::spawn(async move {
        let (mut downstream, _) = proxy_listener.accept().await.unwrap();
        let mut upstream = TcpStream::connect(backend_addr).await.unwrap();
        let mut req_buf = [0u8; 4096];
        let req_len = downstream.read(&mut req_buf).await.unwrap();
        upstream.write_all(&req_buf[..req_len]).await.unwrap();

        let mut acc = Vec::new();
        let mut resp_buf = [0u8; 4096];
        loop {
            let n = upstream.read(&mut resp_buf).await.unwrap();
            if n == 0 {
                break;
            }
            acc.extend_from_slice(&resp_buf[..n]);
            let _ = downstream.write_all(&resp_buf[..n]).await;
            if String::from_utf8_lossy(&acc).contains("live-chunk-1") {
                // Fault injection: abruptly sever both sockets mid-stream!
                drop(upstream);
                drop(downstream);
                break;
            }
        }
    });

    let body = json!({
        "threadId": "t-tcp-rst",
        "messages": [
            { "id": "u1", "role": "user", "parts": [{ "type": "text", "text": "stream" }] }
        ]
    })
    .to_string();
    let raw_req = format!(
        "POST /v1/ai-sdk/threads/t-tcp-rst/runs HTTP/1.1\r\nHost: {proxy_addr}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
        body.len(),
        body
    );

    let mut client = TcpStream::connect(proxy_addr).await.unwrap();
    client.write_all(raw_req.as_bytes()).await.unwrap();
    let mut tmp = Vec::new();
    let _ = client.read_to_end(&mut tmp).await;
    proxy.await.unwrap();

    // Server must detect the broken TCP peer and interrupt the held local turn.
    tokio::time::timeout(Duration::from_secs(2), interrupted_notify.notified())
        .await
        .expect("server must interrupt held local turn promptly on abrupt TCP drop");
    assert!(interrupted.load(Ordering::SeqCst));
    server.abort();
}
