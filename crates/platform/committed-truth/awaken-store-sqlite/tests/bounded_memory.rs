//! Regression tests proving `SqliteCommitCoordinator` never hydrates
//! `runtime_message` / `runtime_state_command` / `runtime_event` into unbounded
//! process memory, enforces per-thread LRU bounds, preserves complete-prefix
//! correctness after eviction, and serves `list_events` directly from SQLite.

use awaken_agent_contract::agent::message::{Id as MessageId, Message, Role};
use awaken_agent_contract::agent::run::{EndCause, Id as RunId};
use awaken_agent_contract::agent::state::{Command as StateCommand, MergePolicy, Scope};
use awaken_agent_contract::agent::thread::Id as ThreadId;
use awaken_agent_contract::audit::draft::Draft as EventDraft;
use awaken_agent_contract::audit::kind::Kind as AuditKind;
use awaken_agent_contract::thread::commit::RunDisposition;
use awaken_agent_contract::thread::commit::coordinator::Coordinator;
use awaken_agent_contract::thread::commit::staged::ThreadCommit;
use awaken_agent_contract::thread::read::checkpoint::{CheckpointReader, EventScope};
use awaken_store_sqlite::SqliteCommitCoordinator;

fn commit_with_message(
    thread_id: &str,
    run_id: &str,
    text: &str,
    state_note: Option<&str>,
) -> ThreadCommit {
    let mut state = Vec::new();
    if let Some(note) = state_note {
        state.push(StateCommand::set(
            Scope::Run,
            MergePolicy::Disjoint,
            "note",
            serde_json::json!(note),
        ));
    }
    ThreadCommit {
        thread_id: ThreadId(thread_id.to_owned()),
        run: RunDisposition::ended(RunId(run_id.to_owned()), EndCause::NaturalEnd),
        messages: vec![Message::text(
            MessageId(format!("msg-{run_id}")),
            Role::User,
            text.to_owned(),
        )],
        state,
        events: vec![EventDraft {
            kind: AuditKind::RunStateChanged,
            payload: serde_json::json!({ "run": run_id }),
        }],
    }
}

#[tokio::test]
async fn open_does_not_hydrate_messages_and_cold_reads_work_on_current_thread_runtime() {
    let dir = tempfile::tempdir().expect("tempdir");
    let db_path = dir.path().join("bounded.db");
    let db_str = db_path.to_str().expect("utf8 path");

    {
        let writer = SqliteCommitCoordinator::open(db_str).await.expect("open");
        for i in 0..80usize {
            let tid = format!("thread-{i:03}");
            let rid = format!("run-{i:03}");
            let body = format!("payload-{i}-{}", "x".repeat(4096));
            writer
                .commit(commit_with_message(&tid, &rid, &body, Some(&tid)))
                .await
                .expect("commit");
        }
        // Cache is bounded strictly below 80 threads (default cap = 64).
        assert!(
            writer.cached_history_thread_count() <= 64,
            "expected <= 64 cached threads, got {}",
            writer.cached_history_thread_count()
        );
        writer.close().await;
    }

    // Reopen on a cold coordinator: zero message/state rows hydrated at open!
    let reader = SqliteCommitCoordinator::open(db_str).await.expect("reopen");
    assert_eq!(reader.cached_history_thread_count(), 0);
    assert_eq!(reader.cached_history_bytes(), 0);

    // Cold synchronous reads under current_thread runtime return exact durable history.
    let tid0 = ThreadId("thread-000".to_owned());
    let msgs0 = reader.committed_messages(&tid0);
    assert_eq!(msgs0.len(), 1);
    let state0 = reader.committed_state(&tid0);
    assert_eq!(state0.len(), 1);
    assert_eq!(reader.cached_history_thread_count(), 1);

    // Committing to an uncached historical thread must NEVER expose a partial tail.
    let tid_old = ThreadId("thread-005".to_owned());
    reader
        .commit(commit_with_message(
            "thread-005",
            "run-005-b",
            "second-turn-after-restart",
            Some("turn-2"),
        ))
        .await
        .expect("second commit");
    let msgs5 = reader.committed_messages(&tid_old);
    assert_eq!(
        msgs5.len(),
        2,
        "must return both pre-restart and post-restart messages, never a partial suffix"
    );
    assert_eq!(reader.committed_state(&tid_old).len(), 2);

    reader.close().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cold_reads_and_cross_process_list_events_work_on_multi_thread_runtime() {
    let dir = tempfile::tempdir().expect("tempdir");
    let db_path = dir.path().join("shared.db");
    let db_str = db_path.to_str().expect("utf8 path");

    let writer = SqliteCommitCoordinator::open(db_str)
        .await
        .expect("open writer");
    let peer = SqliteCommitCoordinator::open(db_str)
        .await
        .expect("open peer");

    writer
        .commit(commit_with_message(
            "t-alpha",
            "r-alpha",
            "hello",
            Some("s1"),
        ))
        .await
        .expect("commit alpha");
    writer
        .commit(commit_with_message("t-beta", "r-beta", "world", Some("s2")))
        .await
        .expect("commit beta");

    // Peer queries runtime_event directly from SQLite (no stale in-memory events vec).
    let all = peer
        .list_events(&EventScope::All, None, 10)
        .await
        .expect("list all");
    assert_eq!(all.len(), 2);
    let beta_only = peer
        .list_events(&EventScope::Thread(ThreadId("t-beta".to_owned())), None, 10)
        .await
        .expect("list beta");
    assert_eq!(beta_only.len(), 1);
    assert_eq!(beta_only[0].run_id, RunId("r-beta".to_owned()));

    // Peer also reads cold thread messages synchronously under multi_thread runtime.
    let peer_msgs = peer.committed_messages(&ThreadId("t-alpha".to_owned()));
    assert_eq!(peer_msgs.len(), 1);

    peer.close().await;
    writer.close().await;
}

#[tokio::test]
async fn evicted_thread_retains_complete_history_after_subsequent_commit() {
    let store = SqliteCommitCoordinator::open_in_memory()
        .await
        .expect("open in-memory");
    // Commit on thread-0 first, then push 70 distinct threads so thread-0 is evicted from LRU (cap=64).
    store
        .commit(commit_with_message(
            "thread-0",
            "run-0-a",
            "msg-1",
            Some("k1"),
        ))
        .await
        .expect("commit 0-a");
    for i in 1..=70usize {
        store
            .commit(commit_with_message(
                &format!("thread-{i}"),
                &format!("run-{i}"),
                "filler",
                None,
            ))
            .await
            .expect("commit filler");
    }
    assert!(store.cached_history_thread_count() <= 64);

    // Now commit a second message to evicted thread-0 and verify both messages return in order.
    store
        .commit(commit_with_message(
            "thread-0",
            "run-0-b",
            "msg-2",
            Some("k2"),
        ))
        .await
        .expect("commit 0-b");
    let msgs = store.committed_messages(&ThreadId("thread-0".to_owned()));
    assert_eq!(msgs.len(), 2);
    assert_eq!(
        store
            .committed_state(&ThreadId("thread-0".to_owned()))
            .len(),
        2
    );
    store.close().await;
}

/// Optional real-DB RSS & open-latency benchmark invoked manually via:
/// `AWAKEN_BENCH_SQLITE_DB=/tmp/copy.db cargo test -p awaken-store-sqlite --features test-support --test bounded_memory bench_real_db_open_rss -- --ignored --nocapture`
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore]
#[allow(clippy::disallowed_methods)]
async fn bench_real_db_open_rss() {
    let path = std::env::var("AWAKEN_BENCH_SQLITE_DB").expect("AWAKEN_BENCH_SQLITE_DB");
    let rss_kb = || -> u64 {
        std::fs::read_to_string("/proc/self/status")
            .ok()
            .and_then(|s| {
                s.lines()
                    .find(|l| l.starts_with("VmRSS:"))
                    .and_then(|l| l.split_whitespace().nth(1))
                    .and_then(|v| v.parse::<u64>().ok())
            })
            .unwrap_or(0)
    };
    let rss_before = rss_kb();
    let t0 = std::time::Instant::now();
    let store = SqliteCommitCoordinator::open(&path).await.expect("open db");
    let open_ms = t0.elapsed().as_secs_f64() * 1000.0;
    let rss_after = rss_kb();
    println!(
        "BENCH_REAL_DB: open_ms={open_ms:.2} rss_before_kb={rss_before} rss_after_kb={rss_after} delta_mb={:.2} commits={} cached_threads={} cached_bytes={}",
        (rss_after.saturating_sub(rss_before)) as f64 / 1024.0,
        store.commit_count(),
        store.cached_history_thread_count(),
        store.cached_history_bytes(),
    );
    assert_eq!(store.cached_history_thread_count(), 0);
    assert_eq!(store.cached_history_bytes(), 0);
    store.close().await;
}
