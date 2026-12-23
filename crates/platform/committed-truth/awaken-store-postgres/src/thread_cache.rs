//! Bounded per-thread cache for `PostgresCommitCoordinator`'s process-local
//! `CommittedThreadView` compatibility projection.
//!
//! Prevents unbounded memory growth in long-running Control and Worker
//! processes that commit across many threads over their lifetime. Cross-replica
//! and cold reads always use the async `authoritative_*` SQL read ports.

use std::collections::HashMap;

use awaken_agent_contract::agent::message::Message;
use awaken_agent_contract::agent::state::Command as StateCommand;
use awaken_agent_contract::agent::thread::Id as ThreadId;

/// Maximum number of threads retained in the process-local compatibility view.
pub(crate) const DEFAULT_MAX_CACHED_THREADS: usize = 64;

/// Maximum approximate byte budget across all cached thread histories.
pub(crate) const DEFAULT_MAX_CACHED_BYTES: usize = 16 * 1024 * 1024;

const ENTRY_BASE_BYTES: usize = 256;

#[derive(Debug, Default)]
struct CachedThreadHistory {
    messages: Vec<Message>,
    state: Vec<StateCommand>,
    approx_bytes: usize,
    last_touch: u64,
}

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

    pub(crate) fn get_messages(&mut self, thread_id: &ThreadId) -> Vec<Message> {
        let tick = self.next_tick();
        self.entries
            .get_mut(thread_id)
            .map(|entry| {
                entry.last_touch = tick;
                entry.messages.clone()
            })
            .unwrap_or_default()
    }

    pub(crate) fn get_state(&mut self, thread_id: &ThreadId) -> Vec<StateCommand> {
        let tick = self.next_tick();
        self.entries
            .get_mut(thread_id)
            .map(|entry| {
                entry.last_touch = tick;
                entry.state.clone()
            })
            .unwrap_or_default()
    }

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

    pub(crate) fn append(
        &mut self,
        thread_id: &ThreadId,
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
        } else {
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

#[cfg(test)]
mod tests {
    use super::*;
    use awaken_agent_contract::agent::message::{Id as MessageId, Role};

    fn msg(id: &str, text: impl Into<String>) -> Message {
        Message::text(MessageId(id.into()), Role::User, text)
    }

    #[test]
    fn lru_evicts_by_thread_count_and_byte_budget() {
        let mut cache = ThreadHistoryCache::with_limits(2, 4096);
        let t1 = ThreadId("t1".into());
        let t2 = ThreadId("t2".into());
        let t3 = ThreadId("t3".into());
        cache.append(&t1, vec![msg("m1", "hello-1")], Vec::new());
        cache.append(&t2, vec![msg("m2", "hello-2")], Vec::new());
        // Touch t1 so t2 becomes LRU victim.
        assert_eq!(cache.get_messages(&t1).len(), 1);
        cache.append(&t3, vec![msg("m3", "hello-3")], Vec::new());

        assert_eq!(cache.cached_thread_count(), 2);
        assert!(cache.cached_bytes() <= 4096);
        assert_eq!(cache.get_messages(&t1).len(), 1);
        assert!(cache.get_messages(&t2).is_empty());
        assert_eq!(cache.get_messages(&t3).len(), 1);

        // Oversized append evicts the thread instead of exceeding byte cap.
        cache.append(&t1, vec![msg("m4", "z".repeat(5000))], Vec::new());
        assert!(cache.cached_bytes() <= 4096);
        assert!(cache.get_messages(&t1).is_empty());
    }
}
