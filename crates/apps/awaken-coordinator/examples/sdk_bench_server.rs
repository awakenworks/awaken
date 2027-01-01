//! Layer-1 Apples-to-Apples Rust SDK Benchmark Server using real `awaken-runtime`.
//!
//! Exposes the exact same `/healthz` and `POST /run { session_id, prompt }` HTTP
//! contract as the Python LangChain Deep Agents, Node Mastra, and Node Pi Agent
//! benchmark harnesses so Rust vs Python vs Node.js agent runtimes can be compared
//! head-to-head in identical headless form across:
//!   - `BENCH_STORE=inmem`  (MemoryCommitCoordinator — pure in-memory parity)
//!   - `BENCH_STORE=fs`     (FsCommitCoordinator — local append-log file parity)
//!   - `BENCH_STORE=sqlite` (SqliteCommitCoordinator — WAL SQLite parity)
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;

#[global_allocator]
static GLOBAL: mimalloc::MiMalloc = mimalloc::MiMalloc;

use async_trait::async_trait;
use awaken_agent_contract::agent::content::{ContentBlock, extract_text};
use awaken_agent_contract::agent::message::Role;
use awaken_agent_contract::agent::thread::Id as ThreadId;
use awaken_agent_contract::thread::read::committed_thread_view::CommittedThreadView;
use awaken_runtime::Runtime;
use awaken_runtime_contract::llm::{
    AssistantOutput, ChatRequest, ChatResponse, Error as LlmError, LlmExecutor,
};
use awaken_runtime_contract::resolved::{ModelBinding, ToolDescriptor};
use awaken_runtime_contract::resume::ResumeResult;
use awaken_runtime_contract::runtime_context::RuntimeRunContext;
use awaken_runtime_contract::snapshot::ExecutableAgentSnapshot;
use awaken_store_fs::FsCommitCoordinator;
use awaken_store_inmem::MemoryCommitCoordinator;
use awaken_store_sqlite::SqliteCommitCoordinator;
use awaken_tool_contract::tool::{RawTool, ToolCall, ToolError, ToolOutput};
use axum::extract::State;
use axum::routing::{get, post};
use axum::{Json, Router};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::sync::Mutex;

struct MockOpenAiLlm {
    client: reqwest::Client,
    endpoint: String,
}

#[async_trait]
impl LlmExecutor for MockOpenAiLlm {
    async fn infer(&self, request: ChatRequest) -> Result<ChatResponse, LlmError> {
        let mut messages: Vec<Value> = Vec::with_capacity(request.messages.len());
        for msg in &request.messages {
            let mut text_parts = Vec::new();
            let mut tool_calls = Vec::new();
            let mut tool_results = Vec::new();
            for block in &msg.content {
                match block {
                    ContentBlock::Text { text } => text_parts.push(text.as_str()),
                    ContentBlock::ToolUse { id, name, input } => {
                        tool_calls.push(json!({
                            "id": id,
                            "type": "function",
                            "function": { "name": name, "arguments": input.to_string() }
                        }));
                    }
                    ContentBlock::ToolResult {
                        tool_use_id,
                        content,
                        ..
                    } => {
                        tool_results.push((tool_use_id.as_str(), extract_text(content)));
                    }
                    _ => {}
                }
            }
            if !tool_results.is_empty() {
                for (cid, content) in tool_results {
                    messages.push(json!({
                        "role": "tool",
                        "tool_call_id": cid,
                        "content": content,
                    }));
                }
            } else if !tool_calls.is_empty() {
                messages.push(json!({
                    "role": "assistant",
                    "content": text_parts.join("\n"),
                    "tool_calls": tool_calls,
                }));
            } else {
                let role = match msg.role {
                    Role::User => "user",
                    Role::Assistant => "assistant",
                    Role::Tool => "tool",
                    Role::System => "system",
                };
                messages.push(json!({
                    "role": role,
                    "content": text_parts.join("\n"),
                }));
            }
        }

        let resp = self
            .client
            .post(&self.endpoint)
            .json(&json!({
                "model": "bench-model",
                "messages": messages,
                "stream": false,
            }))
            .send()
            .await
            .map_err(|e| LlmError::Provider(e.to_string()))?;
        let body: Value = resp
            .json()
            .await
            .map_err(|e| LlmError::Provider(e.to_string()))?;
        let choice = &body["choices"][0]["message"];
        let mut blocks = Vec::new();
        if let Some(calls) = choice["tool_calls"].as_array() {
            for c in calls {
                let id = c["id"].as_str().unwrap_or("call_1").to_owned();
                let name = c["function"]["name"].as_str().unwrap_or("read").to_owned();
                let args_str = c["function"]["arguments"].as_str().unwrap_or("{}");
                let input: Value = serde_json::from_str(args_str).unwrap_or_else(|_| json!({}));
                blocks.push(ContentBlock::ToolUse { id, name, input });
            }
        }
        if let Some(text) = choice["content"].as_str()
            && !text.is_empty()
        {
            blocks.push(ContentBlock::text(text));
        }
        if blocks.is_empty() {
            blocks.push(ContentBlock::text(""));
        }
        Ok(ChatResponse {
            output: AssistantOutput { blocks },
            usage: None,
            stop_reason: None,
        })
    }
}

struct ReadFileTool;

#[async_trait]
impl RawTool for ReadFileTool {
    fn id(&self) -> &str {
        "read"
    }

    async fn invoke(&self, call: ToolCall) -> Result<ToolOutput, ToolError> {
        let path = call.arguments["path"].as_str().unwrap_or("");
        let content = tokio::fs::read_to_string(path)
            .await
            .unwrap_or_else(|_| "Policy STAY-180: max USD 180/night.".to_owned());
        Ok(ToolOutput::ok(call.call_id, content))
    }
}

enum StoreBackend {
    InMem(Arc<MemoryCommitCoordinator>),
    Fs {
        root: PathBuf,
        clock: Arc<dyn awaken_time::WallClock>,
        cache: Mutex<HashMap<String, Arc<FsCommitCoordinator>>>,
    },
    Sqlite(Arc<SqliteCommitCoordinator>),
}

struct AppState {
    runtime: Arc<Runtime>,
    snapshot: ExecutableAgentSnapshot,
    store: StoreBackend,
}

#[derive(Deserialize)]
struct RunReq {
    session_id: String,
    prompt: String,
}

#[derive(Serialize)]
struct RunResp {
    ok: bool,
    output: String,
    messages: usize,
}

async fn healthz() -> Json<Value> {
    Json(json!({ "ok": true }))
}

async fn run_turn(State(state): State<Arc<AppState>>, Json(req): Json<RunReq>) -> Json<RunResp> {
    let tid = ThreadId(req.session_id.clone());
    let (ctx, reader): (RuntimeRunContext, Arc<dyn CommittedThreadView>) = match &state.store {
        StoreBackend::InMem(s) => (
            RuntimeRunContext::new()
                .with_commit(s.clone())
                .with_reader(s.clone()),
            s.clone(),
        ),
        StoreBackend::Sqlite(s) => (
            RuntimeRunContext::new()
                .with_commit(s.clone())
                .with_reader(s.clone()),
            s.clone(),
        ),
        StoreBackend::Fs { root, clock, cache } => {
            let store = {
                let mut guard = cache.lock().await;
                if let Some(existing) = guard.get(&req.session_id) {
                    existing.clone()
                } else {
                    let dir = root.join(&req.session_id);
                    let opened = Arc::new(
                        FsCommitCoordinator::open(&dir, clock.clone())
                            .await
                            .expect("open fs commit"),
                    );
                    guard.insert(req.session_id.clone(), opened.clone());
                    opened
                }
            };
            (
                RuntimeRunContext::new()
                    .with_commit(store.clone())
                    .with_reader(store.clone()),
                store,
            )
        }
    };

    let res = state
        .runtime
        .run_to_completion(
            &state.snapshot,
            &req.session_id,
            req.prompt.as_str(),
            ctx,
            |_| ResumeResult::allow(),
        )
        .await;

    match res {
        Ok(_) => {
            let msgs = reader.committed_messages(&tid);
            let output = msgs
                .iter()
                .rev()
                .find(|m| matches!(m.role, Role::Assistant))
                .map(|m| {
                    m.content
                        .iter()
                        .filter_map(|b| match b {
                            ContentBlock::Text { text } => Some(text.as_str()),
                            _ => None,
                        })
                        .collect::<Vec<_>>()
                        .join("")
                })
                .unwrap_or_default();
            Json(RunResp {
                ok: output.contains("BENCH_OK"),
                output,
                messages: msgs.len(),
            })
        }
        Err(err) => Json(RunResp {
            ok: false,
            output: err.to_string(),
            messages: 0,
        }),
    }
}

#[tokio::main]
async fn main() {
    let port: u16 = std::env::var("BENCH_PORT")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(18080);
    let mock_url =
        std::env::var("MOCK_LLM_URL").unwrap_or_else(|_| "http://127.0.0.1:19999".to_owned());
    let mode = std::env::var("BENCH_STORE").unwrap_or_else(|_| "inmem".to_owned());

    let clock = awaken_time::system_clock();
    let client = awaken_outbound_http::rustls_client_builder(
        awaken_outbound_http::TransportDeadline::total(std::time::Duration::from_secs(30)),
    )
    .no_proxy()
    .build()
    .expect("http client");

    let llm = Arc::new(MockOpenAiLlm {
        client,
        endpoint: format!("{}/v1/chat/completions", mock_url.trim_end_matches('/')),
    });
    let runtime = Arc::new(
        Runtime::new()
            .with_clock(clock.clone())
            .with_llm(llm)
            .with_tool(Arc::new(ReadFileTool)),
    );
    let snapshot = ExecutableAgentSnapshot::builder("bench-agent")
        .model(ModelBinding::parse("bench", "bench-model", "local").expect("bench model binding"))
        .tool(ToolDescriptor::pinned(
            "bench",
            "read",
            "Read a local policy file",
            json!({
                "type": "object",
                "properties": { "path": { "type": "string" } },
                "required": ["path"]
            }),
        ))
        .max_steps(4)
        .build();

    let _tmp_guard;
    let store = match mode.as_str() {
        "fs" => {
            let dir = tempfile::tempdir().expect("fs bench tempdir");
            let root = dir.path().to_path_buf();
            _tmp_guard = Some(dir);
            StoreBackend::Fs {
                root,
                clock,
                cache: Mutex::new(HashMap::new()),
            }
        }
        "sqlite" => {
            let dir = tempfile::tempdir().expect("sqlite bench tempdir");
            let db = dir.path().join("sdk-bench.db");
            _tmp_guard = Some(dir);
            let sq = SqliteCommitCoordinator::open(&db.to_string_lossy())
                .await
                .expect("open sqlite");
            StoreBackend::Sqlite(Arc::new(sq))
        }
        _ => {
            _tmp_guard = None;
            StoreBackend::InMem(Arc::new(MemoryCommitCoordinator::new(clock)))
        }
    };

    let state = Arc::new(AppState {
        runtime,
        snapshot,
        store,
    });
    let app = Router::new()
        .route("/healthz", get(healthz))
        .route("/run", post(run_turn))
        .with_state(state);

    let listener = tokio::net::TcpListener::bind(("127.0.0.1", port))
        .await
        .expect("bind");
    axum::serve(listener, app).await.expect("serve");
}
