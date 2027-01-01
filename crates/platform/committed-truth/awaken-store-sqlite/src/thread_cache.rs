//! Bounded per-thread cache for the synchronous `CommittedThreadView` read port.
//!
//! `SqliteCommitCoordinator` never hydrates `runtime_message` or
//! `runtime_state_command` at startup and never accumulates unbounded history
//! across commits. Active threads live in an O(1) LRU cache capped by both
//! thread count and estimated byte size; cold or evicted threads are loaded on
//! demand from SQLite using the `runtime_message_thread_id` and
//! `runtime_state_command_thread_id` indexes.

use std::collections::HashMap;
use std::future::Future;

use awaken_agent_contract::agent::message::Message;
use awaken_agent_contract::agent::state::Command as StateCommand;
use awaken_agent_contract::agent::thread::Id as ThreadId;
use awaken_sqlite_pool::EmbeddedPool;

/// Maximum number of threads retained simultaneously in the process-local
/// committed history cache.
pub(crate) const DEFAULT_MAX_CACHED_THREADS: usize = 64;

/// Maximum approximate byte budget across all cached thread histories.
pub(crate) const DEFAULT_MAX_CACHED_BYTES: usize = 16 * 1024 * 1024;

/// Conservative per-entry struct overhead for byte budgeting.
const ENTRY_BASE_BYTES: usize = 256;

#[derive(Debug, Default)]
struct CachedThreadHistory {
    messages: Vec<Message>,
    state: Vec<StateCommand>,
    approx_bytes: usize,
    last_touch: u64,
}

/// Bounded LRU cache of complete per-thread committed message & state prefixes.
///
/// Invariant: every entry stored in `entries` is a **complete, exact committed
/// prefix** for its `ThreadId` as of the owning `Projection`'s sequence — never
/// a partial tail. Any thread whose estimated size exceeds `max_bytes` is
/// evicted rather than truncated or stored unbounded.
#[derive(Debug)]
pub(crate) struct ThreadHistoryCache {
    max_threads: usize,
    max_bytes: usize,
    total_bytes: usize,
    touch_clock: u64,
    entries: HashMap<ThreadId, CachedThreadHistory>,
}

impl Default for ThreadHistoryCache {
    fn default() -> Self {
        Self::with_limits(DEFAULT_MAX_CACHED_THREADS, DEFAULT_MAX_CACHED_BYTES)
    }
}

impl ThreadHistoryCache {
    pub(crate) fn with_limits(max_threads: usize, max_bytes: usize) -> Self {
        Self {
            max_threads: max_threads.max(1),
            max_bytes: max_bytes.max(ENTRY_BASE_BYTES),
            total_bytes: 0,
            touch_clock: 0,
            entries: HashMap::new(),
        }
    }

    pub(crate) fn cached_thread_count(&self) -> usize {
        self.entries.len()
    }

    pub(crate) fn cached_bytes(&self) -> usize {
        self.total_bytes
    }

    /// Look up cached messages for `thread_id`, updating its LRU recency.
    pub(crate) fn get_messages(&mut self, thread_id: &ThreadId) -> Option<Vec<Message>> {
        let tick = self.next_tick();
        let entry = self.entries.get_mut(thread_id)?;
        entry.last_touch = tick;
        Some(entry.messages.clone())
    }

    /// Look up cached state commands for `thread_id`, updating its LRU recency.
    pub(crate) fn get_state(&mut self, thread_id: &ThreadId) -> Option<Vec<StateCommand>> {
        let tick = self.next_tick();
        let entry = self.entries.get_mut(thread_id)?;
        entry.last_touch = tick;
        Some(entry.state.clone())
    }

    /// Install a complete committed history loaded from durable storage.
    pub(crate) fn insert_complete(
        &mut self,
        thread_id: ThreadId,
        messages: Vec<Message>,
        state: Vec<StateCommand>,
    ) {
        let approx_bytes = estimate_entry_bytes(&messages, &state);
        self.remove(&thread_id);
        if approx_bytes > self.max_bytes {
            return;
        }
        let tick = self.next_tick();
        self.total_bytes = self.total_bytes.saturating_add(approx_bytes);
        self.entries.insert(
            thread_id,
            CachedThreadHistory {
                messages,
                state,
                approx_bytes,
                last_touch: tick,
            },
        );
        self.evict_to_budget();
    }

    /// Advance a thread's cached history after a commit.
    ///
    /// If `thread_id` is already cached, appends the new messages/commands in
    /// lockstep. If `is_new_thread` is true (first commit on a previously empty
    /// thread), seeds the cache with this complete prefix. Otherwise leaves the
    /// thread uncached so the next read loads the complete history from SQLite
    /// rather than risking a partial suffix.
    pub(crate) fn record_commit(
        &mut self,
        thread_id: &ThreadId,
        is_new_thread: bool,
        messages: Vec<Message>,
        state: Vec<StateCommand>,
    ) {
        let delta_bytes = estimate_delta_bytes(&messages, &state);
        if self.entries.contains_key(thread_id) {
            let tick = self.next_tick();
            let exceeds = {
                let entry = self.entries.get_mut(thread_id).expect("checked key");
                entry.messages.extend(messages);
                entry.state.extend(state);
                entry.approx_bytes = entry.approx_bytes.saturating_add(delta_bytes);
                entry.last_touch = tick;
                self.total_bytes = self.total_bytes.saturating_add(delta_bytes);
                entry.approx_bytes > self.max_bytes
            };
            if exceeds {
                self.remove(thread_id);
            } else {
                self.evict_to_budget();
            }
        } else if is_new_thread {
            self.insert_complete(thread_id.clone(), messages, state);
        }
    }

    fn remove(&mut self, thread_id: &ThreadId) {
        if let Some(old) = self.entries.remove(thread_id) {
            self.total_bytes = self.total_bytes.saturating_sub(old.approx_bytes);
        }
    }

    fn evict_to_budget(&mut self) {
        while self.entries.len() > self.max_threads || self.total_bytes > self.max_bytes {
            let Some(victim) = self
                .entries
                .iter()
                .min_by_key(|(_, entry)| entry.last_touch)
                .map(|(tid, _)| tid.clone())
            else {
                break;
            };
            self.remove(&victim);
        }
    }

    fn next_tick(&mut self) -> u64 {
        self.touch_clock = self.touch_clock.saturating_add(1);
        self.touch_clock
    }
}

fn estimate_entry_bytes(messages: &[Message], state: &[StateCommand]) -> usize {
    ENTRY_BASE_BYTES.saturating_add(estimate_delta_bytes(messages, state))
}

fn estimate_delta_bytes(messages: &[Message], state: &[StateCommand]) -> usize {
    let msg_bytes: usize = messages
        .iter()
        .map(|m| serde_json::to_string(m).map_or(256, |s| s.len().saturating_mul(2) + 64))
        .sum();
    let state_bytes: usize = state
        .iter()
        .map(|c| serde_json::to_string(c).map_or(128, |s| s.len().saturating_mul(2) + 32))
        .sum();
    msg_bytes.saturating_add(state_bytes)
}

/// Load a single thread's complete committed messages and state commands from
/// SQLite using the `runtime_message_thread_id` and
/// `runtime_state_command_thread_id` indexes.
pub(crate) async fn load_thread_history(
    pool: &EmbeddedPool,
    is_in_memory: bool,
    thread_id: &ThreadId,
) -> Result<(Vec<Message>, Vec<StateCommand>), String> {
    let mut tx = pool.begin_read().await.map_err(|e| e.to_string())?;
    let msg_rows = sqlx::query_scalar::<_, String>(
        "SELECT data FROM runtime_message WHERE thread_id = ?1 ORDER BY id",
    )
    .bind(&thread_id.0)
    .fetch_all(&mut *tx)
    .await
    .map_err(|e| e.to_string())?;
    let mut messages = Vec::with_capacity(msg_rows.len());
    for data in msg_rows {
        if let Ok(message) = serde_json::from_str::<Message>(&data) {
            messages.push(message);
        }
    }

    let state_rows = sqlx::query_scalar::<_, String>(
        "SELECT data FROM runtime_state_command WHERE thread_id = ?1 ORDER BY id",
    )
    .bind(&thread_id.0)
    .fetch_all(&mut *tx)
    .await
    .map_err(|e| e.to_string())?;
    let mut state = Vec::with_capacity(state_rows.len());
    for data in state_rows {
        if let Ok(command) = serde_json::from_str::<StateCommand>(&data) {
            state.push(command);
        }
    }
    let _ = tx.rollback().await;
    // Allow sqlx's spawned `after_release` hook (only present on single-connection
    // `:memory:` pools, which have no separate WAL reader pool) to return the
    // connection on the helper `current_thread` runtime before it is dropped.
    if is_in_memory {
        crate::settle_pool_release(pool).await;
    }
    Ok((messages, state))
}

/// Bridge an async SQLite read from a synchronous `CommittedThreadView` method
/// without panicking on either `CurrentThread` or `MultiThread` Tokio runtimes.
///
/// `sqlx-sqlite` executes queries on its own dedicated worker thread and
/// communicates over runtime-agnostic channels, so running the future on a
/// scoped helper thread when called from a `CurrentThread` runtime is safe for
/// both file-backed and private `:memory:` pools.
#[expect(
    clippy::disallowed_methods,
    reason = "synchronous CommittedThreadView cold-read bridge backed by multi-connection WAL reader or settled :memory: pool"
)]
pub(crate) fn block_on_sqlite_read<F, T>(future: F) -> Result<T, String>
where
    F: Future<Output = Result<T, String>> + Send,
    T: Send,
{
    match tokio::runtime::Handle::try_current() {
        Ok(handle) if handle.runtime_flavor() == tokio::runtime::RuntimeFlavor::MultiThread => {
            tokio::task::block_in_place(|| handle.block_on(future))
        }
        _ => std::thread::scope(|scope| {
            scope
                .spawn(move || {
                    let rt = tokio::runtime::Builder::new_current_thread()
                        .enable_all()
                        .build()
                        .map_err(|e| e.to_string())?;
                    rt.block_on(future)
                })
                .join()
                .map_err(|_| "sqlite history reader thread panicked".to_owned())?
        }),
    }
}
