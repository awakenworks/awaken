// @formal surface requirement=resource.files.resource_lifecycle
// @formal reason: This source implements the repository-controlled files product boundary and is
// @formal reason: classified against its product requirement; this link is not a formal-proof claim.
//! `WorkspaceBlobCache` — a workspace-scoped, content-addressed LRU in front of a
//! [`BlobSource`] (awaken-next `WorkspaceBlobCache` parity). The cache key is
//! `(workspace_id, content_id)`, so one tenant's cached bytes can **never** be served
//! to another tenant even if a content id collides — cross-tenant collision
//! isolation. Bounded: past `capacity`, the least-recently-used entry is evicted.
//!
//! It is a transparent decorator: the sandbox providers keep consuming the neutral
//! `BlobSource` port; the cache slots in behind it (dependency-inverted).

use std::collections::HashMap;
use std::sync::Arc;

use awaken_sync::LeafLock;

use async_trait::async_trait;
use awaken_provisioning_contract::BlobSource;

type Key = (String, String);

#[derive(Debug)]
struct LruNode {
    key: Key,
    value: Arc<[u8]>,
    prev: Option<usize>,
    next: Option<usize>,
}

/// The shared LRU store; multiple per-workspace caches can point at one instance so a
/// fleet shares a single bounded cache while staying tenant-isolated by key.
/// Backed by a safe slab doubly-linked list + HashMap for strict O(1) get/insert/evict.
#[derive(Debug)]
pub struct BlobLru {
    index: HashMap<Key, usize>,
    nodes: Vec<Option<LruNode>>,
    free: Vec<usize>,
    /// Oldest (least-recently-used) node index.
    head: Option<usize>,
    /// Newest (most-recently-used) node index.
    tail: Option<usize>,
    capacity: usize,
}

impl BlobLru {
    /// A bounded LRU holding at most `capacity` blobs (min 1).
    #[must_use]
    pub fn new(capacity: usize) -> Self {
        Self {
            index: HashMap::new(),
            nodes: Vec::new(),
            free: Vec::new(),
            head: None,
            tail: None,
            capacity: capacity.max(1),
        }
    }

    fn detach(&mut self, idx: usize) {
        let (prev, next) = {
            let node = self.nodes[idx].as_ref().expect("live LRU node");
            (node.prev, node.next)
        };
        match prev {
            Some(p) => self.nodes[p].as_mut().expect("prev node").next = next,
            None => self.head = next,
        }
        match next {
            Some(n) => self.nodes[n].as_mut().expect("next node").prev = prev,
            None => self.tail = prev,
        }
        let node = self.nodes[idx].as_mut().expect("live LRU node");
        node.prev = None;
        node.next = None;
    }

    fn push_tail(&mut self, idx: usize) {
        let old_tail = self.tail;
        if let Some(t) = old_tail {
            self.nodes[t].as_mut().expect("tail node").next = Some(idx);
        } else {
            self.head = Some(idx);
        }
        let node = self.nodes[idx].as_mut().expect("live LRU node");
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

    fn get(&mut self, key: &Key) -> Option<Arc<[u8]>> {
        let &idx = self.index.get(key)?;
        self.move_to_tail(idx);
        Some(Arc::clone(&self.nodes[idx].as_ref()?.value))
    }

    fn insert(&mut self, key: Key, bytes: Arc<[u8]>) {
        if let Some(&idx) = self.index.get(&key) {
            self.nodes[idx].as_mut().expect("live LRU node").value = bytes;
            self.move_to_tail(idx);
            return;
        }
        while self.index.len() >= self.capacity {
            let Some(oldest_idx) = self.head else {
                break;
            };
            self.detach(oldest_idx);
            if let Some(evicted) = self.nodes[oldest_idx].take() {
                self.index.remove(&evicted.key);
                self.free.push(oldest_idx);
            }
        }
        let node = LruNode {
            key: key.clone(),
            value: bytes,
            prev: None,
            next: None,
        };
        let idx = if let Some(slot) = self.free.pop() {
            self.nodes[slot] = Some(node);
            slot
        } else {
            let slot = self.nodes.len();
            self.nodes.push(Some(node));
            slot
        };
        self.push_tail(idx);
        self.index.insert(key, idx);
    }
}

/// A workspace-scoped view over a shared [`BlobLru`], fronting an inner [`BlobSource`].
pub struct WorkspaceBlobCache {
    workspace_id: String,
    inner: Arc<dyn BlobSource>,
    lru: Arc<LeafLock<BlobLru>>,
}

impl WorkspaceBlobCache {
    /// A cache for `workspace_id` with its own bounded LRU of `capacity` blobs.
    #[must_use]
    pub fn new(
        workspace_id: impl Into<String>,
        inner: Arc<dyn BlobSource>,
        capacity: usize,
    ) -> Self {
        Self::with_shared(
            workspace_id,
            inner,
            Arc::new(LeafLock::new(BlobLru::new(capacity))),
        )
    }

    /// A cache for `workspace_id` over an already-shared LRU (a fleet-wide cache).
    #[must_use]
    pub fn with_shared(
        workspace_id: impl Into<String>,
        inner: Arc<dyn BlobSource>,
        lru: Arc<LeafLock<BlobLru>>,
    ) -> Self {
        Self {
            workspace_id: workspace_id.into(),
            inner,
            lru,
        }
    }
    /// Fetch the blob as a shared `Arc<[u8]>` without copying cached bytes.
    pub async fn get_shared(&self, id: &str) -> Option<Arc<[u8]>> {
        let key = (self.workspace_id.clone(), id.to_string());
        if let Some(shared) = self.lru.lock().get(&key) {
            return Some(shared);
        }
        // Miss: fetch from the backing store and cache under the tenant-scoped key.
        let bytes = self.inner.get(id).await?;
        let shared: Arc<[u8]> = Arc::from(bytes);
        self.lru.lock().insert(key, Arc::clone(&shared));
        Some(shared)
    }
}

#[async_trait]
impl BlobSource for WorkspaceBlobCache {
    async fn get(&self, id: &str) -> Option<Vec<u8>> {
        let key = (self.workspace_id.clone(), id.to_string());
        if let Some(shared) = self.lru.lock().get(&key) {
            // Clone outside the mutex lock to minimize contention.
            return Some(shared.as_ref().to_vec());
        }
        // Miss: fetch from the backing store and cache under the tenant-scoped key.
        let bytes = self.inner.get(id).await?;
        let shared: Arc<[u8]> = Arc::from(bytes.as_slice());
        self.lru.lock().insert(key, shared);
        Some(bytes)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    /// An inner store that counts fetches, so we can assert the cache elides them.
    struct CountingStore {
        bytes: Vec<u8>,
        calls: Arc<AtomicUsize>,
    }
    #[async_trait]
    impl BlobSource for CountingStore {
        async fn get(&self, _id: &str) -> Option<Vec<u8>> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            Some(self.bytes.clone())
        }
    }

    #[tokio::test]
    async fn a_repeated_get_hits_the_cache_not_the_store() {
        let calls = Arc::new(AtomicUsize::new(0));
        let inner = Arc::new(CountingStore {
            bytes: b"blob".to_vec(),
            calls: calls.clone(),
        });
        let cache = WorkspaceBlobCache::new("ws", inner, 8);
        assert_eq!(cache.get("x").await.unwrap(), b"blob");
        assert_eq!(cache.get("x").await.unwrap(), b"blob");
        assert_eq!(
            calls.load(Ordering::SeqCst),
            1,
            "second get served from cache"
        );
    }

    #[tokio::test]
    async fn the_same_id_in_two_workspaces_never_shares_bytes() {
        let calls = Arc::new(AtomicUsize::new(0));
        let inner: Arc<dyn BlobSource> = Arc::new(CountingStore {
            bytes: b"shared-hash-bytes".to_vec(),
            calls: calls.clone(),
        });
        let lru = Arc::new(LeafLock::new(BlobLru::new(8)));
        let ws_a = WorkspaceBlobCache::with_shared("ws-a", inner.clone(), lru.clone());
        let ws_b = WorkspaceBlobCache::with_shared("ws-b", inner, lru);

        ws_a.get("x").await.unwrap();
        ws_b.get("x").await.unwrap(); // different tenant → separate key → separate fetch
        assert_eq!(
            calls.load(Ordering::SeqCst),
            2,
            "a tenant's cached blob is never served to another tenant"
        );
    }

    #[tokio::test]
    async fn the_lru_evicts_the_oldest_past_capacity() {
        let calls = Arc::new(AtomicUsize::new(0));
        let inner = Arc::new(CountingStore {
            bytes: b"b".to_vec(),
            calls: calls.clone(),
        });
        let cache = WorkspaceBlobCache::new("ws", inner, 2);
        cache.get("a").await; // [a]
        cache.get("b").await; // [a,b]
        cache.get("c").await; // evicts a → [b,c]
        assert_eq!(calls.load(Ordering::SeqCst), 3);
        cache.get("a").await; // a was evicted → refetch
        assert_eq!(calls.load(Ordering::SeqCst), 4);
        cache.get("c").await; // c still cached → no fetch
        assert_eq!(calls.load(Ordering::SeqCst), 4);
    }
}
