// @formal surface requirement=worker.remote_execution.remote_protocol
// @formal reason: Retains bounded Worker-local history only as a hint for claim-authorized recovery.
//! Bounded Worker-local reuse of committed Thread bodies.

use std::collections::HashMap;
use std::io::{self, Write};
use std::sync::Arc;
use std::time::Duration;

use awaken_agent_contract::ThreadId;
use awaken_agent_contract::thread::read::recovery::{RunRecoverySnapshot, ThreadPrefixRef};
use awaken_dispatch_contract::Claimed;
use awaken_sync::InvariantLock;
use awaken_time::mono::{self, Instant};

use crate::RecoveryProjection;

const MAX_BYTES: usize = 32 * 1024 * 1024;
const MAX_THREADS: usize = 128;
const IDLE: Duration = Duration::from_secs(300);

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(crate) struct HistoryKey {
    pub scope: String,
    pub session: ThreadId,
    pub thread: ThreadId,
}

impl HistoryKey {
    pub(crate) fn for_claimed(claimed: &Claimed) -> Option<Self> {
        let request = &claimed.request;
        Some(Self {
            scope: request.execution_scope.as_ref()?.0.as_str().to_owned(),
            session: request.session_thread_id().clone(),
            thread: request.thread_id().clone(),
        })
    }
}

pub(crate) struct CachedThread {
    pub prefix: ThreadPrefixRef,
    pub snapshot: RunRecoverySnapshot,
}

struct EntryNode {
    key: HistoryKey,
    thread: Arc<CachedThread>,
    last_use: Instant,
    bytes: usize,
    prev: Option<usize>,
    next: Option<usize>,
}

#[derive(Default)]
struct LruState {
    index: HashMap<HistoryKey, usize>,
    nodes: Vec<Option<EntryNode>>,
    free: Vec<usize>,
    head: Option<usize>,
    tail: Option<usize>,
    total_bytes: usize,
}

impl LruState {
    fn detach(&mut self, idx: usize) {
        let (prev, next) = {
            let n = self.nodes[idx].as_ref().expect("live node");
            (n.prev, n.next)
        };
        match prev {
            Some(p) => self.nodes[p].as_mut().expect("prev").next = next,
            None => self.head = next,
        }
        match next {
            Some(n) => self.nodes[n].as_mut().expect("next").prev = prev,
            None => self.tail = prev,
        }
        let node = self.nodes[idx].as_mut().expect("live node");
        node.prev = None;
        node.next = None;
    }

    fn push_tail(&mut self, idx: usize) {
        let old_tail = self.tail;
        if let Some(t) = old_tail {
            self.nodes[t].as_mut().expect("tail").next = Some(idx);
        } else {
            self.head = Some(idx);
        }
        let node = self.nodes[idx].as_mut().expect("live node");
        node.prev = old_tail;
        node.next = None;
        self.tail = Some(idx);
    }

    fn move_to_tail(&mut self, idx: usize) {
        if self.tail == Some(idx) {
            return;
        }
        self.detach(idx);
        self.push_tail(idx);
    }

    fn remove_idx(&mut self, idx: usize) {
        self.detach(idx);
        if let Some(node) = self.nodes[idx].take() {
            self.index.remove(&node.key);
            self.total_bytes = self.total_bytes.saturating_sub(node.bytes);
            self.free.push(idx);
        }
    }

    /// Because nodes are ordered strictly by `last_use`, evicting idle entries
    /// only pops from `head` in O(expired) = O(1) amortized with a single clock read.
    fn evict_expired(&mut self, now: Instant) {
        while let Some(oldest) = self.head {
            let expired = self.nodes[oldest]
                .as_ref()
                .is_some_and(|n| now.saturating_duration_since(n.last_use) >= IDLE);
            if !expired {
                break;
            }
            self.remove_idx(oldest);
        }
    }
}

/// Process-local committed bodies, evictable between attempts in O(1).
#[derive(Default)]
pub struct RecoveryHistoryCache {
    entries: InvariantLock<LruState>,
}

impl RecoveryHistoryCache {
    pub(crate) fn get(&self, key: &HistoryKey) -> Option<Arc<CachedThread>> {
        let now = mono::now();
        let mut state = self.entries.lock().ok()?;
        state.evict_expired(now);
        let &idx = state.index.get(key)?;
        state.nodes[idx].as_mut()?.last_use = now;
        let thread = Arc::clone(&state.nodes[idx].as_ref()?.thread);
        state.move_to_tail(idx);
        Some(thread)
    }

    fn put(&self, key: HistoryKey, thread: CachedThread) {
        let mut counter = ByteCount(0);
        if serde_json::to_writer(&mut counter, &thread.snapshot).is_err() || counter.0 > MAX_BYTES {
            return;
        }
        let now = mono::now();
        let Ok(mut state) = self.entries.lock() else {
            return;
        };
        state.evict_expired(now);
        if let Some(&idx) = state.index.get(&key) {
            if state.nodes[idx]
                .as_ref()
                .is_some_and(|e| e.thread.prefix.last_commit > thread.prefix.last_commit)
            {
                return;
            }
            state.remove_idx(idx);
        }
        while state.index.len() >= MAX_THREADS
            || state.total_bytes.saturating_add(counter.0) > MAX_BYTES
        {
            let Some(oldest) = state.head else {
                break;
            };
            state.remove_idx(oldest);
        }
        let node = EntryNode {
            key: key.clone(),
            thread: Arc::new(thread),
            last_use: now,
            bytes: counter.0,
            prev: None,
            next: None,
        };
        let idx = if let Some(slot) = state.free.pop() {
            state.nodes[slot] = Some(node);
            slot
        } else {
            let slot = state.nodes.len();
            state.nodes.push(Some(node));
            slot
        };
        state.total_bytes = state.total_bytes.saturating_add(counter.0);
        state.push_tail(idx);
        state.index.insert(key, idx);
    }
}

pub(crate) struct RetainHistory<'a> {
    pub cache: &'a RecoveryHistoryCache,
    pub key: HistoryKey,
    pub projection: &'a RecoveryProjection,
    pub claim: awaken_worker_contract::RunClaim,
}

impl Drop for RetainHistory<'_> {
    fn drop(&mut self) {
        if let Some((prefix, snapshot)) = self.projection.cache_snapshot(&self.claim) {
            self.cache
                .put(self.key.clone(), CachedThread { prefix, snapshot });
        }
    }
}

struct ByteCount(usize);

impl Write for ByteCount {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.0 = self.0.saturating_add(bytes.len());
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}
