// @formal entrypoint memory_invalidation.listener_cleanup_is_owned_and_joined
//! The fuser-backed write-through memory filesystem (ADR-0053, D2/D3).
//!
//! A faithful port of awaken-next's `memoryd` FUSE, over an in-process
//! [`MemoryFilesystem`] instead of an HTTP client, and reporting the store's real
//! create/update timestamps in `getattr` (awaken-next reported `now()`).

use std::collections::HashMap;
use std::ffi::OsStr;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::thread::JoinHandle;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use awaken_sync::{InvariantLock, LeafLock};
use awaken_time::WallClock;

use awaken_resource_contract::{MemErr, Memory, MemoryFilesystem, MemoryGeneration};
use fuser::consts::FOPEN_DIRECT_IO;
use fuser::{
    BackgroundSession, FileAttr, FileType, Filesystem, MountOption, ReplyAttr, ReplyCreate,
    ReplyData, ReplyDirectory, ReplyEmpty, ReplyEntry, ReplyOpen, ReplyWrite, Request, TimeOrNow,
};
use libc::{EAGAIN, EEXIST, EINVAL, EIO, ENOENT, ENOSPC, ENOSYS, ENOTEMPTY, O_TRUNC};
use tokio::runtime::Runtime;
use tokio::sync::broadcast;

use crate::{FuseError, immediate_children};
use awaken_resource_contract::Invalidation;

/// Poll cadence for the peer-projection invalidation listener (ADR-0053 D5). An
/// invalidation only prompts a cache refetch, so sub-frame latency is unnecessary;
/// polling (rather than a blocking recv) lets the listener honour its stop flag
/// promptly at unmount without a second wakeup channel.
const INVALIDATION_POLL: Duration = Duration::from_millis(20);

const TTL: Duration = Duration::from_secs(1);
const ROOT_INO: u64 = 1;
const CONTENT_CACHE_CAPACITY: usize = 256;
const CONTENT_CACHE_TTL: Duration = Duration::from_secs(1);
const MAX_DIRTY_OPEN_FILES: usize = 128;
const DEFAULT_UNMOUNT_DRAIN_TIMEOUT: Duration = Duration::from_secs(5);

fn to_systime(nanos: u128) -> SystemTime {
    UNIX_EPOCH + Duration::from_nanos(u64::try_from(nanos).unwrap_or(u64::MAX))
}

/// A live mount: gracefully unmount via [`unmount`](Self::unmount) (draining open
/// fds up to a bounded timeout); dropping the handle also unmounts.
pub struct MemoryMountHandle {
    // `Option` so `unmount` can take the session by value (`join`) without moving out
    // of a `Drop` type; a still-`Some` session at drop unmounts via its own `Drop`.
    session: Option<BackgroundSession>,
    state: Arc<MountState>,
    drain_timeout: Duration,
    listener: Option<InvalidationListener>,
    #[cfg(test)]
    cache_witness: MountedCacheWitness,
}

/// Observe only the cache allocation moved into the real kernel session. Weak
/// ownership cannot extend the mount/listener lifetime or evict expired entries.
#[cfg(test)]
#[derive(Clone)]
pub(crate) struct MountedCacheWitness(std::sync::Weak<LeafLock<ContentLruCache>>);

#[cfg(test)]
impl MountedCacheWitness {
    pub(crate) fn contains_raw(&self, path: &str) -> bool {
        self.0
            .upgrade()
            .expect("real kernel cache remains mounted")
            .lock()
            .entries
            .contains_key(path)
    }

    pub(crate) fn is_live(&self) -> bool {
        self.0.upgrade().is_some()
    }
}

/// A background thread draining peer-projection invalidations into a mount's cache
/// (ADR-0053 D5). Stops when its flag is set (at unmount) or the bus closes.
struct InvalidationListener {
    stop: Arc<AtomicBool>,
    handle: Option<JoinHandle<()>>,
}

fn stop_and_join_owned_listener<T>(
    handle: &mut Option<T>,
    request_stop: impl FnOnce(),
    join: impl FnOnce(T),
) {
    request_stop();
    if let Some(handle) = handle.take() {
        join(handle);
    }
}

impl Drop for InvalidationListener {
    fn drop(&mut self) {
        // Own the thread from creation, before the fallible kernel mount. The
        // same destructor covers setup failure, explicit unmount and owner Drop;
        // dropping a bare JoinHandle would only detach the still-live subscriber.
        stop_and_join_owned_listener(
            &mut self.handle,
            || self.stop.store(true, Ordering::SeqCst),
            |handle| {
                let _ = handle.join();
            },
        );
    }
}

#[cfg(kani)]
/// @obligation memory_invalidation.listener_cleanup_is_owned_and_joined
#[kani::proof]
fn listener_cleanup_requests_stop_then_joins_the_owned_handle_exactly_once() {
    use std::cell::Cell;

    // This calls the exact production cleanup action with a symbolic owned
    // handle. std::thread::JoinHandle blocking and scheduler progress remain
    // outside this local ownership/order proof.
    let handle_present: bool = kani::any();
    let handle_id: u64 = kani::any();
    let mut handle = handle_present.then_some(handle_id);
    let phase = Cell::new(0_u8);
    let stop_calls = Cell::new(0_u8);
    let join_calls = Cell::new(0_u8);

    stop_and_join_owned_listener(
        &mut handle,
        || {
            assert_eq!(phase.get(), 0);
            stop_calls.set(1);
            phase.set(1);
        },
        |joined| {
            assert_eq!(phase.get(), 1);
            assert_eq!(joined, handle_id);
            join_calls.set(1);
            phase.set(2);
        },
    );
    assert!(handle.is_none());
    assert_eq!(stop_calls.get(), 1);
    assert_eq!(join_calls.get(), u8::from(handle_present));
    assert_eq!(phase.get(), if handle_present { 2 } else { 1 });

    phase.set(0);
    stop_and_join_owned_listener(
        &mut handle,
        || {
            assert_eq!(phase.get(), 0);
            stop_calls.set(2);
            phase.set(1);
        },
        |_| panic!("a consumed listener handle cannot be joined twice"),
    );
    assert!(handle.is_none());
    assert_eq!(stop_calls.get(), 2);
    assert_eq!(join_calls.get(), u8::from(handle_present));
    assert_eq!(phase.get(), 1);
}

/// Drain `rx`, dropping any invalidated path for `store_id` from `cache`, until
/// `stop` is set or the bus closes. Non-matching stores and lag are ignored (a
/// lagged listener has missed invalidations, so it clears the whole cache to be
/// safe rather than serve a possibly-stale entry).
fn run_invalidation_listener(
    cache: Arc<LeafLock<ContentLruCache>>,
    store_id: String,
    mut rx: broadcast::Receiver<Invalidation>,
    stop: Arc<AtomicBool>,
) {
    while !stop.load(Ordering::SeqCst) {
        match rx.try_recv() {
            Ok((store, path)) => {
                if store == store_id {
                    let mut cache = cache.lock();
                    if path == "/" {
                        cache.clear();
                    } else {
                        cache.remove_path(&path);
                    }
                }
            }
            #[expect(
                clippy::disallowed_methods,
                reason = "dedicated OS invalidation listener thread outside Tokio"
            )]
            Err(broadcast::error::TryRecvError::Empty) => std::thread::sleep(INVALIDATION_POLL),
            Err(broadcast::error::TryRecvError::Lagged(_)) => {
                cache.lock().clear();
            }
            Err(broadcast::error::TryRecvError::Closed) => break,
        }
    }
}

#[derive(Default)]
struct MountState {
    open_fds: AtomicUsize,
}

impl MemoryMountHandle {
    #[cfg(test)]
    pub(crate) fn cache_witness_for_test(&self) -> MountedCacheWitness {
        self.cache_witness.clone()
    }

    /// Unmount and wait for the background session to exit. Drains open fds up to
    /// the drain timeout so a close-flush in flight is not cut off; warns (never
    /// hangs) if fds remain.
    pub fn unmount(&mut self) {
        drop(self.listener.take());
        let deadline = awaken_time::mono::MonoDeadline::after(self.drain_timeout);
        while self.state.open_fds.load(Ordering::SeqCst) != 0 && !deadline.has_passed() {
            #[expect(
                clippy::disallowed_methods,
                reason = "synchronous FUSE unmount fd-drain wait (called from Drop)"
            )]
            std::thread::sleep(Duration::from_millis(10));
        }
        let remaining = self.state.open_fds.load(Ordering::SeqCst);
        if remaining != 0 {
            tracing::warn!(
                open_fds = remaining,
                drain_timeout_ms = self.drain_timeout.as_millis(),
                "memory FUSE unmount drain timeout elapsed with open file descriptors"
            );
        }
        if let Some(session) = self.session.take() {
            session.join();
        }
    }

    #[must_use]
    pub fn open_fd_count(&self) -> usize {
        self.state.open_fds.load(Ordering::SeqCst)
    }

    #[must_use]
    pub fn with_drain_timeout(mut self, timeout: Duration) -> Self {
        self.drain_timeout = timeout;
        self
    }
}

impl Drop for MemoryMountHandle {
    fn drop(&mut self) {
        // Dropping the handle (without an explicit unmount) still stops the listener
        // thread rather than leaving it polling a detached bus.
        drop(self.listener.take());
    }
}

/// Spawn a background mount of `store` at `mountpoint`, returning its handle.
/// Low-level independent kernel mount. It does not provide Resources API/cache
/// coherence; process compositions use the controlled `MemoryStoreMounter` source.
pub fn spawn_mount(
    fs: Arc<dyn MemoryFilesystem>,
    store_id: String,
    mountpoint: PathBuf,
    clock: &dyn WallClock,
) -> Result<MemoryMountHandle, FuseError> {
    spawn_mount_inner(fs, store_id, mountpoint, None, clock)
}

/// Like [`spawn_mount`], but the mount also drains `invalidations` and drops stale
/// paths from its cache so a write through a peer projection is reflected here.
/// Pass a [`LocalInvalidator`](awaken_resource_contract::LocalInvalidator) subscription for same-process
/// coherence; a distributed adapter can feed the same broadcast receiver.
pub(crate) fn spawn_mount_with_invalidations(
    fs: Arc<dyn MemoryFilesystem>,
    store_id: String,
    mountpoint: PathBuf,
    invalidations: broadcast::Receiver<Invalidation>,
    clock: &dyn WallClock,
) -> Result<MemoryMountHandle, FuseError> {
    spawn_mount_inner(fs, store_id, mountpoint, Some(invalidations), clock)
}

fn spawn_mount_inner(
    fs: Arc<dyn MemoryFilesystem>,
    store_id: String,
    mountpoint: PathBuf,
    invalidations: Option<broadcast::Receiver<Invalidation>>,
    clock: &dyn WallClock,
) -> Result<MemoryMountHandle, FuseError> {
    let state = Arc::new(MountState::default());
    let fuse = MemoryFuse::new_with_state(fs, store_id.clone(), state.clone(), clock)?;
    #[cfg(test)]
    let cache_witness = MountedCacheWitness(Arc::downgrade(&fuse.cache_handle()));
    // Capture a cache handle before `fuse` is moved into the kernel session.
    let listener = invalidations.map(|rx| {
        let cache = fuse.cache_handle();
        let stop = Arc::new(AtomicBool::new(false));
        let stop_thread = stop.clone();
        let handle = std::thread::spawn(move || {
            run_invalidation_listener(cache, store_id, rx, stop_thread);
        });
        InvalidationListener {
            stop,
            handle: Some(handle),
        }
    });
    let session = fuser::spawn_mount2(fuse, mountpoint, &mount_options()).map_err(FuseError::Io)?;
    Ok(MemoryMountHandle {
        session: Some(session),
        state,
        drain_timeout: DEFAULT_UNMOUNT_DRAIN_TIMEOUT,
        listener,
        #[cfg(test)]
        cache_witness,
    })
}

fn mount_options() -> Vec<MountOption> {
    vec![
        MountOption::FSName("awaken-memory".into()),
        MountOption::NoExec,
        MountOption::NoSuid,
        MountOption::NoDev,
    ]
}

/// The FUSE filesystem projecting one memory `store` over a [`MemoryFilesystem`].
pub struct MemoryFuse {
    fs: Arc<dyn MemoryFilesystem>,
    store_id: String,
    runtime: Runtime,
    mount_time: u128,
    inodes: InvariantLock<InodeTable>,
    content_cache: Arc<LeafLock<ContentLruCache>>,
    mount_state: Arc<MountState>,
}

#[derive(Default)]
struct InodeTable {
    next: u64,
    next_fh: u64,
    by_path: HashMap<String, u64>,
    by_ino: HashMap<u64, Node>,
    open_files: HashMap<u64, OpenFile>,
    dirty_count: usize,
    dirty_seq: u64,
}

#[derive(Clone)]
struct Node {
    path: String,
    kind: FileType,
    size: u64,
    created: u128,
    updated: u128,
}

#[derive(Clone)]
struct OpenFile {
    ino: u64,
    generation: MemoryGeneration,
    buffer: Vec<u8>,
    dirty: bool,
    last_dirty_seq: u64,
}

struct ContentLruNode {
    path: String,
    entry: CachedMemory,
    prev: Option<usize>,
    next: Option<usize>,
}

struct ContentLruCache {
    capacity: usize,
    entries: HashMap<String, usize>,
    nodes: Vec<Option<ContentLruNode>>,
    free: Vec<usize>,
    head: Option<usize>,
    tail: Option<usize>,
}

struct CachedMemory {
    memory: Memory,
    inserted_at: awaken_time::mono::Instant,
}

impl ContentLruCache {
    fn new(capacity: usize) -> Self {
        Self {
            capacity,
            entries: HashMap::new(),
            nodes: Vec::new(),
            free: Vec::new(),
            head: None,
            tail: None,
        }
    }

    fn detach(&mut self, idx: usize) {
        let (prev, next) = {
            let node = self.nodes[idx].as_ref().expect("live cache node");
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
        let node = self.nodes[idx].as_mut().expect("live cache node");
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
        let node = self.nodes[idx].as_mut().expect("live cache node");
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
            self.entries.remove(&node.path);
            self.free.push(idx);
        }
    }

    fn get(&mut self, path: &str) -> Option<Memory> {
        let &idx = self.entries.get(path)?;
        if self.nodes[idx].as_ref()?.entry.inserted_at.elapsed() > CONTENT_CACHE_TTL {
            self.remove_idx(idx);
            return None;
        }
        self.move_to_tail(idx);
        Some(self.nodes[idx].as_ref()?.entry.memory.clone())
    }

    fn put(&mut self, memory: Memory) {
        if self.capacity == 0 {
            return;
        }
        let path = memory.path.clone();
        let entry = CachedMemory {
            memory,
            inserted_at: awaken_time::mono::now(),
        };
        if let Some(&idx) = self.entries.get(&path) {
            self.nodes[idx].as_mut().expect("live cache node").entry = entry;
            self.move_to_tail(idx);
            return;
        }
        while self.entries.len() >= self.capacity {
            let Some(oldest) = self.head else {
                break;
            };
            self.remove_idx(oldest);
        }
        let node = ContentLruNode {
            path: path.clone(),
            entry,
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
        self.entries.insert(path, idx);
    }

    fn remove_path(&mut self, path: &str) {
        if let Some(&idx) = self.entries.get(path) {
            self.remove_idx(idx);
        }
    }

    fn clear(&mut self) {
        self.entries.clear();
        self.nodes.clear();
        self.free.clear();
        self.head = None;
        self.tail = None;
    }

    fn clear_path_prefix(&mut self, prefix: &str) {
        let to_remove: Vec<usize> = self
            .entries
            .iter()
            .filter(|(path, _)| path.starts_with(prefix))
            .map(|(_, &idx)| idx)
            .collect();
        for idx in to_remove {
            self.remove_idx(idx);
        }
    }
}

#[expect(
    clippy::disallowed_methods,
    reason = "kernel FUSE filesystem upcalls run synchronously on dedicated OS threads outside Tokio"
)]
impl MemoryFuse {
    /// Build a filesystem over `fs` for one `store_id` (no mount yet). `clock`
    /// stamps the mount instant: the synthetic root's times and the fallback
    /// for an entry whose store row records none.
    pub fn new(
        fs: Arc<dyn MemoryFilesystem>,
        store_id: String,
        clock: &dyn WallClock,
    ) -> Result<Self, FuseError> {
        Self::new_with_state(fs, store_id, Arc::new(MountState::default()), clock)
    }

    fn new_with_state(
        fs: Arc<dyn MemoryFilesystem>,
        store_id: String,
        mount_state: Arc<MountState>,
        clock: &dyn WallClock,
    ) -> Result<Self, FuseError> {
        let mount_time = clock.now().duration_since_epoch().as_nanos();
        let mut table = InodeTable {
            next: ROOT_INO + 1,
            next_fh: 1,
            ..InodeTable::default()
        };
        table.by_path.insert("/".into(), ROOT_INO);
        table.by_ino.insert(
            ROOT_INO,
            Node {
                path: "/".into(),
                kind: FileType::Directory,
                size: 0,
                created: mount_time,
                updated: mount_time,
            },
        );
        Ok(Self {
            fs,
            store_id,
            runtime: Runtime::new().map_err(FuseError::Io)?,
            mount_time,
            inodes: InvariantLock::new(table),
            content_cache: Arc::new(LeafLock::new(ContentLruCache::new(CONTENT_CACHE_CAPACITY))),
            mount_state,
        })
    }

    fn attr(ino: u64, node: &Node) -> FileAttr {
        let mtime = to_systime(node.updated);
        FileAttr {
            ino,
            size: node.size,
            blocks: node.size.div_ceil(512),
            atime: mtime,
            mtime,
            ctime: mtime,
            crtime: to_systime(node.created),
            kind: node.kind,
            perm: if node.kind == FileType::Directory {
                0o755
            } else {
                0o644
            },
            nlink: if node.kind == FileType::Directory {
                2
            } else {
                1
            },
            uid: 0,
            gid: 0,
            rdev: 0,
            flags: 0,
            blksize: 4096,
        }
    }

    fn intern(
        &self,
        path: String,
        kind: FileType,
        size: u64,
        created: u128,
        updated: u128,
    ) -> Result<(u64, Node), FuseError> {
        let mut table = self.inodes.lock()?;
        if let Some(ino) = table.by_path.get(&path).copied() {
            let node = table.by_ino.get_mut(&ino).expect("inode node");
            node.kind = kind;
            node.size = size;
            node.created = created;
            node.updated = updated;
            return Ok((ino, node.clone()));
        }
        let ino = table.next;
        table.next += 1;
        let node = Node {
            path: path.clone(),
            kind,
            size,
            created,
            updated,
        };
        table.by_path.insert(path, ino);
        table.by_ino.insert(ino, node.clone());
        Ok((ino, node))
    }

    fn intern_memory(&self, memory: &Memory) -> Result<(u64, Node), FuseError> {
        self.intern(
            memory.path.clone(),
            FileType::RegularFile,
            memory.content_size,
            memory.created_unix_nanos,
            memory.updated_unix_nanos,
        )
    }

    fn intern_dir(&self, path: &str) -> Result<(u64, Node), FuseError> {
        self.intern(
            path.to_string(),
            FileType::Directory,
            0,
            self.mount_time,
            self.mount_time,
        )
    }

    fn node(&self, ino: u64) -> Option<Node> {
        self.inodes.lock().ok()?.by_ino.get(&ino).cloned()
    }

    fn child_path(parent: &str, name: &OsStr) -> Option<String> {
        let name = name.to_str()?;
        if name.is_empty() || name.contains('/') || name == "." || name == ".." {
            return None;
        }
        Some(if parent == "/" {
            format!("/{name}")
        } else {
            format!("{}/{name}", parent.trim_end_matches('/'))
        })
    }

    fn lookup_path(&self, path: &str) -> Result<(u64, Node), FuseError> {
        if path == "/" {
            let root = self
                .node(ROOT_INO)
                .ok_or_else(|| FuseError::NotFound(format!("inode {ROOT_INO}")))?;
            return Ok((ROOT_INO, root));
        }
        if let Some(memory) = self.cache_get(path) {
            return self.intern_memory(&memory);
        }
        match self
            .runtime
            .block_on(self.fs.get_by_path(&self.store_id, path))
        {
            Ok(Some(memory)) => {
                self.cache_put(memory.clone());
                self.intern_memory(&memory)
            }
            Ok(None) => {
                // Not a file — a synthetic directory iff something lives under it.
                let prefix = format!("{}/", path.trim_end_matches('/'));
                let children = self
                    .runtime
                    .block_on(self.fs.list(&self.store_id, &prefix))?;
                if children.is_empty() {
                    Err(FuseError::NotFound(path.to_string()))
                } else {
                    self.intern_dir(path)
                }
            }
            Err(error) => Err(error.into()),
        }
    }

    fn path_for_ino(&self, ino: u64) -> Result<String, FuseError> {
        self.node(ino)
            .map(|node| node.path)
            .ok_or_else(|| FuseError::NotFound(format!("inode {ino}")))
    }

    fn allocate_fh(&self, open: OpenFile) -> Result<u64, FuseError> {
        let mut table = self.inodes.lock()?;
        let fh = table.next_fh;
        table.next_fh += 1;
        table.open_files.insert(fh, open);
        self.mount_state.open_fds.fetch_add(1, Ordering::SeqCst);
        Ok(fh)
    }

    /// A shared handle to the content cache, so a peer-projection invalidation listener
    /// can drop stale paths after the fuse is moved into the kernel session.
    fn cache_handle(&self) -> Arc<LeafLock<ContentLruCache>> {
        self.content_cache.clone()
    }

    fn cache_get(&self, path: &str) -> Option<Memory> {
        self.content_cache.lock().get(path)
    }

    fn cache_put(&self, memory: Memory) {
        self.content_cache.lock().put(memory);
    }

    fn cache_remove_path(&self, path: &str) {
        self.content_cache.lock().remove_path(path);
    }

    fn cache_clear_prefix(&self, prefix: &str) {
        self.content_cache.lock().clear_path_prefix(prefix);
    }

    fn open_file_for_path(&self, path: &str, flags: i32) -> Result<u64, FuseError> {
        let memory = match self.cache_get(path) {
            Some(memory) => memory,
            None => match self
                .runtime
                .block_on(self.fs.get_by_path(&self.store_id, path))?
            {
                Some(memory) => {
                    self.cache_put(memory.clone());
                    memory
                }
                None => return Err(FuseError::NotFound(path.to_string())),
            },
        };
        let (ino, _) = self.intern_memory(&memory)?;
        let mut buffer = memory.content.clone().unwrap_or_default().into_bytes();
        let truncate = flags & O_TRUNC != 0;
        if truncate {
            buffer.clear();
        }
        let fh = self.allocate_fh(OpenFile {
            ino,
            generation: memory.generation(),
            buffer,
            dirty: false,
            last_dirty_seq: 0,
        })?;
        if truncate && let Err(error) = self.mark_fh_dirty(fh) {
            self.remove_fh(fh);
            return Err(error);
        }
        Ok(fh)
    }

    fn create_file_for_path(&self, path: &str) -> Result<(u64, u64, Node), FuseError> {
        let memory = self
            .runtime
            .block_on(self.fs.create_as(&self.store_id, path, "", None))?;
        let (ino, node) = self.intern_memory(&memory)?;
        let fh = self.allocate_fh(OpenFile {
            ino,
            generation: memory.generation(),
            buffer: Vec::new(),
            dirty: false,
            last_dirty_seq: 0,
        })?;
        self.cache_put(memory);
        Ok((fh, ino, node))
    }

    fn getattr_node(&self, ino: u64, fh: Option<u64>) -> Result<Node, FuseError> {
        let table = self.inodes.lock()?;
        let mut node = table
            .by_ino
            .get(&ino)
            .cloned()
            .ok_or_else(|| FuseError::NotFound(format!("inode {ino}")))?;
        if let Some(fh) = fh
            && let Some(open) = table.open_files.get(&fh)
        {
            node.size = open.buffer.len() as u64;
            return Ok(node);
        }
        // A path-based `getattr` (without `fh`) can run between `write`/`setattr`
        // and `flush`. Report the most recently dirtied open handle's live buffer
        // length for this inode so the kernel never resets `i_size` back to the
        // pre-write size.
        if let Some(live_size) = table
            .open_files
            .values()
            .filter(|open| open.ino == ino && open.dirty)
            .max_by_key(|open| open.last_dirty_seq)
            .map(|open| open.buffer.len() as u64)
        {
            node.size = live_size;
        }
        Ok(node)
    }

    fn mark_fh_dirty(&self, fh: u64) -> Result<(), FuseError> {
        let mut table = self.inodes.lock()?;
        Self::dirty_open_file_mut(&mut table, fh).map(|_| ())
    }

    /// Resize the buffer of every write fd open for the memory at `path` to `size`,
    /// marking each dirty so the truncation rides that fd's flush rather than racing
    /// an independent store write (which would advance the sha out from under the
    /// open fd). Returns `true` if at least one fd was retargeted.
    fn truncate_open_writers(&self, path: &str, size: usize) -> Result<bool, FuseError> {
        let memory_id = self.cache_get(path).map(|memory| memory.id);
        let Some(memory_id) = memory_id else {
            return Ok(false);
        };
        let mut table = self.inodes.lock()?;
        let fhs: Vec<u64> = table
            .open_files
            .iter()
            .filter(|(_, open)| open.generation.memory_id() == memory_id)
            .map(|(fh, _)| *fh)
            .collect();
        if fhs.is_empty() {
            return Ok(false);
        }
        for fh in fhs {
            let open = Self::dirty_open_file_mut(&mut table, fh)?;
            open.buffer.resize(size, 0);
        }
        Ok(true)
    }

    /// The directory entries for `ino` (`.`, `..`, then each immediate child),
    /// interning each child. `NotFound` if `ino` is unknown or not a directory.
    fn readdir_entries(&self, ino: u64) -> Result<Vec<(u64, FileType, String)>, FuseError> {
        let node = self
            .node(ino)
            .filter(|n| n.kind == FileType::Directory)
            .ok_or_else(|| FuseError::NotFound(format!("dir inode {ino}")))?;
        let list_prefix = if node.path == "/" {
            "/".to_string()
        } else {
            format!("{}/", node.path.trim_end_matches('/'))
        };
        let memories = self
            .runtime
            .block_on(self.fs.list(&self.store_id, &list_prefix))?;
        let mut entries = vec![
            (ino, FileType::Directory, ".".to_string()),
            (ROOT_INO, FileType::Directory, "..".to_string()),
        ];
        let memories_by_path: HashMap<&str, _> =
            memories.iter().map(|m| (m.path.as_str(), m)).collect();
        for (name, is_dir) in immediate_children(&memories, &node.path) {
            let path = if node.path == "/" {
                format!("/{name}")
            } else {
                format!("{}/{name}", node.path.trim_end_matches('/'))
            };
            let (child_ino, child) = if is_dir {
                self.intern_dir(&path)
            } else {
                let mem = memories_by_path.get(path.as_str()).copied();
                let size = mem.map(|m| m.content_size).unwrap_or(0);
                let updated = mem.map(|m| m.updated_unix_nanos).unwrap_or(self.mount_time);
                self.intern(path, FileType::RegularFile, size, updated, updated)
            }?;
            entries.push((child_ino, child.kind, name));
        }
        Ok(entries)
    }

    /// Apply a `setattr` (only `size` is honored — see ADR-0053 D4). `size == None`
    /// is a metadata-only setattr (returns the current attr). With a size and an open
    /// `fh`, the truncation resizes that fd's buffer (rides its flush). With a size and
    /// no fh, it retargets any open writer, else updates the store directly. Returns
    /// the resulting node for the reply.
    fn apply_setattr(
        &self,
        ino: u64,
        size: Option<usize>,
        fh: Option<u64>,
    ) -> Result<Node, FuseError> {
        let node = self
            .node(ino)
            .ok_or_else(|| FuseError::NotFound(format!("inode {ino}")))?;
        let Some(size) = size else {
            return Ok(node);
        };
        if let Some(fh) = fh {
            let mut table = self.inodes.lock()?;
            Self::dirty_open_file_mut(&mut table, fh)?
                .buffer
                .resize(size, 0);
            let mut node = table
                .by_ino
                .get(&ino)
                .cloned()
                .ok_or_else(|| FuseError::NotFound(format!("inode {ino}")))?;
            node.size = size as u64;
            return Ok(node);
        }
        // No fh (a `truncate(path)` syscall): if a writer is open, the truncation
        // rides its buffer/flush; otherwise update the store directly.
        if self.truncate_open_writers(&node.path, size)? {
            let mut node = node;
            node.size = size as u64;
            return Ok(node);
        }
        let memory = self.runtime.block_on(async {
            let current = self
                .fs
                .get_by_path(&self.store_id, &node.path)
                .await?
                .ok_or_else(|| MemErr::NotFound(node.path.clone()))?;
            let mut bytes = current.content.clone().unwrap_or_default().into_bytes();
            bytes.resize(size, 0);
            let content = String::from_utf8(bytes).map_err(|e| MemErr::Storage(e.to_string()))?;
            self.fs
                .update_head_as(&self.store_id, &current.generation(), &content, None, None)
                .await
        })?;
        self.cache_put(memory.clone());
        Ok(self.intern_memory(&memory)?.1)
    }

    fn dirty_open_file_mut(table: &mut InodeTable, fh: u64) -> Result<&mut OpenFile, FuseError> {
        let already_dirty = table
            .open_files
            .get(&fh)
            .ok_or_else(|| FuseError::NotFound(format!("fh {fh}")))?
            .dirty;
        if !already_dirty {
            if table.dirty_count >= MAX_DIRTY_OPEN_FILES {
                return Err(FuseError::DirtyFileLimitExceeded);
            }
            table.dirty_count += 1;
        }
        table.dirty_seq = table.dirty_seq.saturating_add(1);
        let seq = table.dirty_seq;
        let open = table
            .open_files
            .get_mut(&fh)
            .ok_or_else(|| FuseError::NotFound(format!("fh {fh}")))?;
        open.dirty = true;
        open.last_dirty_seq = seq;
        Ok(open)
    }

    fn mark_fh_clean(table: &mut InodeTable, fh: u64) {
        if let Some(open) = table.open_files.get_mut(&fh)
            && open.dirty
        {
            open.dirty = false;
            table.dirty_count = table.dirty_count.saturating_sub(1);
        }
    }

    fn read_fh_bytes(&self, fh: u64, offset: i64, size: u32) -> Result<Vec<u8>, FuseError> {
        let table = self.inodes.lock()?;
        let open = table
            .open_files
            .get(&fh)
            .ok_or_else(|| FuseError::NotFound(format!("fh {fh}")))?;
        let start = usize::try_from(offset.max(0))
            .unwrap_or(0)
            .min(open.buffer.len());
        let end = start.saturating_add(size as usize).min(open.buffer.len());
        Ok(open.buffer[start..end].to_vec())
    }

    fn write_fh_bytes(&self, fh: u64, offset: i64, data: &[u8]) -> Result<(), FuseError> {
        let mut table = self.inodes.lock()?;
        let open = Self::dirty_open_file_mut(&mut table, fh)?;
        crate::splice_bytes_in_place(&mut open.buffer, offset, data)
    }

    fn flush_fh(&self, fh: u64) -> Result<(), FuseError> {
        let open = {
            let table = self.inodes.lock()?;
            table
                .open_files
                .get(&fh)
                .cloned()
                .ok_or_else(|| FuseError::NotFound(format!("fh {fh}")))?
        };
        if !open.dirty {
            return Ok(());
        }
        let content = String::from_utf8(open.buffer.clone()).map_err(FuseError::NonUtf8)?;
        let updated = match self.runtime.block_on(self.fs.update_head_as(
            &self.store_id,
            &open.generation,
            &content,
            None,
            None,
        )) {
            Ok(updated) => updated,
            Err(MemErr::Conflict { current }) => {
                tracing::warn!(
                    memory_id = %open.generation.memory_id(),
                    expected_version = open.generation.version(),
                    expected_sha256 = %open.generation.content_sha256(),
                    current_sha256 = %current.content_sha256,
                    current_content_size = current.content_size,
                    "memory FUSE fd flush conflict — buffer kept, EAGAIN surfaced"
                );
                return Err(FuseError::Mem(MemErr::Conflict { current }));
            }
            Err(error) => return Err(error.into()),
        };
        {
            let mut table = self.inodes.lock()?;
            if let Some(current) = table.open_files.get_mut(&fh) {
                current.generation = updated.generation();
            }
            Self::mark_fh_clean(&mut table, fh);
        }
        self.cache_put(updated.clone());
        self.intern_memory(&updated)?;
        Ok(())
    }

    fn remove_fh(&self, fh: u64) {
        let removed = {
            // Poisoned inode table: skip this best-effort release (fail closed).
            let Ok(mut table) = self.inodes.lock() else {
                return;
            };
            Self::mark_fh_clean(&mut table, fh);
            table.open_files.remove(&fh)
        };
        if removed.is_some() {
            self.mount_state.open_fds.fetch_sub(1, Ordering::SeqCst);
        }
    }

    fn rename_path(&self, old_path: &str, new_path: &str) -> Result<Memory, FuseError> {
        // This mount has no authenticated MemoryActor, like its create/update
        // paths. An OS uid is not a Resources principal: retain explicit None.
        let memory =
            self.runtime
                .block_on(self.fs.rename_as(&self.store_id, old_path, new_path, None))?;
        let generation = memory.generation();
        self.cache_remove_path(old_path);
        self.cache_put(memory.clone());
        let mut table = self.inodes.lock()?;
        if let Some(ino) = table.by_path.remove(old_path) {
            table.by_path.insert(memory.path.clone(), ino);
            if let Some(node) = table.by_ino.get_mut(&ino) {
                node.path = memory.path.clone();
                node.size = memory.content_size;
                node.updated = memory.updated_unix_nanos;
            }
        }
        // The FUSE rename and open-descriptor token update are one adapter
        // transition. An external rename cannot refresh this table, so its old
        // token conflicts at flush instead of bypassing generation.
        for open in table.open_files.values_mut() {
            if open.generation.memory_id() == generation.memory_id() {
                open.generation = generation.clone();
            }
        }
        Ok(memory)
    }

    fn errno(error: FuseError) -> i32 {
        match error {
            FuseError::NotFound(_) | FuseError::Mem(MemErr::NotFound(_)) => ENOENT,
            FuseError::Mem(MemErr::PathConflict(_)) => EEXIST,
            FuseError::Mem(MemErr::InvalidPath(_)) => EINVAL,
            FuseError::Mem(MemErr::AtCapacity) => ENOSPC,
            FuseError::DirtyFileLimitExceeded | FuseError::Mem(MemErr::Conflict { .. }) => EAGAIN,
            _ => EIO,
        }
    }
}

#[expect(
    clippy::disallowed_methods,
    reason = "fuser::Filesystem trait callbacks are synchronous kernel FUSE upcalls on dedicated OS threads"
)]
impl Filesystem for MemoryFuse {
    fn lookup(&mut self, _req: &Request<'_>, parent: u64, name: &OsStr, reply: ReplyEntry) {
        let Some(parent_node) = self.node(parent) else {
            reply.error(ENOENT);
            return;
        };
        let Some(path) = Self::child_path(&parent_node.path, name) else {
            reply.error(ENOENT);
            return;
        };
        match self.lookup_path(&path) {
            Ok((ino, node)) => reply.entry(&TTL, &Self::attr(ino, &node), 0),
            Err(error) => reply.error(Self::errno(error)),
        }
    }

    fn getattr(&mut self, _req: &Request<'_>, ino: u64, fh: Option<u64>, reply: ReplyAttr) {
        match self.getattr_node(ino, fh) {
            Ok(node) => reply.attr(&TTL, &Self::attr(ino, &node)),
            Err(error) => reply.error(Self::errno(error)),
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn setattr(
        &mut self,
        _req: &Request<'_>,
        ino: u64,
        _mode: Option<u32>,
        _uid: Option<u32>,
        _gid: Option<u32>,
        size: Option<u64>,
        _atime: Option<TimeOrNow>,
        _mtime: Option<TimeOrNow>,
        _ctime: Option<SystemTime>,
        fh: Option<u64>,
        _crtime: Option<SystemTime>,
        _chgtime: Option<SystemTime>,
        _bkuptime: Option<SystemTime>,
        _flags: Option<u32>,
        reply: ReplyAttr,
    ) {
        match self.apply_setattr(ino, size.map(|s| s as usize), fh) {
            Ok(node) => reply.attr(&TTL, &Self::attr(ino, &node)),
            Err(error) => reply.error(Self::errno(error)),
        }
    }

    fn open(&mut self, _req: &Request<'_>, ino: u64, flags: i32, reply: ReplyOpen) {
        let path = match self.path_for_ino(ino) {
            Ok(path) => path,
            Err(error) => {
                reply.error(Self::errno(error));
                return;
            }
        };
        match self.open_file_for_path(&path, flags) {
            Ok(fh) => reply.opened(fh, FOPEN_DIRECT_IO),
            Err(error) => reply.error(Self::errno(error)),
        }
    }

    fn readdir(
        &mut self,
        _req: &Request<'_>,
        ino: u64,
        _fh: u64,
        offset: i64,
        mut reply: ReplyDirectory,
    ) {
        let entries = match self.readdir_entries(ino) {
            Ok(entries) => entries,
            Err(error) => {
                reply.error(Self::errno(error));
                return;
            }
        };
        for (idx, (entry_ino, kind, name)) in
            entries.into_iter().enumerate().skip(offset.max(0) as usize)
        {
            if reply.add(entry_ino, (idx + 1) as i64, kind, name) {
                break;
            }
        }
        reply.ok();
    }

    #[allow(clippy::too_many_arguments)]
    fn read(
        &mut self,
        _req: &Request<'_>,
        _ino: u64,
        fh: u64,
        offset: i64,
        size: u32,
        _flags: i32,
        _lock_owner: Option<u64>,
        reply: ReplyData,
    ) {
        // A read always follows an `open` that handed back a nonzero fh, so we serve
        // from that fd's buffer; an unknown fh surfaces `ENOENT`.
        match self.read_fh_bytes(fh, offset, size) {
            Ok(bytes) => reply.data(&bytes),
            Err(error) => reply.error(Self::errno(error)),
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn create(
        &mut self,
        _req: &Request<'_>,
        parent: u64,
        name: &OsStr,
        _mode: u32,
        _umask: u32,
        _flags: i32,
        reply: ReplyCreate,
    ) {
        let Some(parent_node) = self.node(parent) else {
            reply.error(ENOENT);
            return;
        };
        let Some(path) = Self::child_path(&parent_node.path, name) else {
            reply.error(ENOENT);
            return;
        };
        match self.create_file_for_path(&path) {
            Ok((fh, ino, node)) => {
                reply.created(&TTL, &Self::attr(ino, &node), 0, fh, FOPEN_DIRECT_IO)
            }
            Err(error) => reply.error(Self::errno(error)),
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn write(
        &mut self,
        _req: &Request<'_>,
        _ino: u64,
        fh: u64,
        offset: i64,
        data: &[u8],
        _write_flags: u32,
        _flags: i32,
        _lock_owner: Option<u64>,
        reply: ReplyWrite,
    ) {
        // A write always follows an `open` that handed back a nonzero fh; it buffers
        // into that fd (flushed as one CAS write on close). An unknown fh → `ENOENT`.
        match self.write_fh_bytes(fh, offset, data) {
            Ok(()) => reply.written(data.len() as u32),
            Err(error) => reply.error(Self::errno(error)),
        }
    }

    fn flush(
        &mut self,
        _req: &Request<'_>,
        _ino: u64,
        fh: u64,
        _lock_owner: u64,
        reply: ReplyEmpty,
    ) {
        match self.flush_fh(fh) {
            Ok(()) => reply.ok(),
            Err(error) => reply.error(Self::errno(error)),
        }
    }

    fn fsync(
        &mut self,
        _req: &Request<'_>,
        _ino: u64,
        fh: u64,
        _datasync: bool,
        reply: ReplyEmpty,
    ) {
        match self.flush_fh(fh) {
            Ok(()) => reply.ok(),
            Err(error) => reply.error(Self::errno(error)),
        }
    }

    fn release(
        &mut self,
        _req: &Request<'_>,
        _ino: u64,
        fh: u64,
        _flags: i32,
        _lock_owner: Option<u64>,
        _flush: bool,
        reply: ReplyEmpty,
    ) {
        let result = self.flush_fh(fh);
        self.remove_fh(fh);
        match result {
            Ok(()) => reply.ok(),
            Err(error) => reply.error(Self::errno(error)),
        }
    }

    fn rename(
        &mut self,
        _req: &Request<'_>,
        parent: u64,
        name: &OsStr,
        newparent: u64,
        newname: &OsStr,
        flags: u32,
        reply: ReplyEmpty,
    ) {
        if flags != 0 {
            reply.error(ENOSYS);
            return;
        }
        let (Some(parent_node), Some(newparent_node)) = (self.node(parent), self.node(newparent))
        else {
            reply.error(ENOENT);
            return;
        };
        let (Some(old_path), Some(new_path)) = (
            Self::child_path(&parent_node.path, name),
            Self::child_path(&newparent_node.path, newname),
        ) else {
            reply.error(ENOENT);
            return;
        };
        match self.rename_path(&old_path, &new_path) {
            Ok(_) => reply.ok(),
            Err(error) => reply.error(Self::errno(error)),
        }
    }

    fn unlink(&mut self, _req: &Request<'_>, parent: u64, name: &OsStr, reply: ReplyEmpty) {
        let Some(parent_node) = self.node(parent) else {
            reply.error(ENOENT);
            return;
        };
        let Some(path) = Self::child_path(&parent_node.path, name) else {
            reply.error(ENOENT);
            return;
        };
        match self
            .runtime
            .block_on(self.fs.delete_by_path_as(&self.store_id, &path, None))
        {
            Ok(()) => {
                self.cache_remove_path(&path);
                reply.ok();
            }
            Err(error) => reply.error(Self::errno(error.into())),
        }
    }

    fn mkdir(
        &mut self,
        _req: &Request<'_>,
        parent: u64,
        name: &OsStr,
        _mode: u32,
        _umask: u32,
        reply: ReplyEntry,
    ) {
        let Some(parent_node) = self.node(parent) else {
            reply.error(ENOENT);
            return;
        };
        let Some(path) = Self::child_path(&parent_node.path, name) else {
            reply.error(ENOENT);
            return;
        };
        // Directories are synthetic (implied by memory paths); no store write.
        match self.intern_dir(&path) {
            Ok((ino, node)) => reply.entry(&TTL, &Self::attr(ino, &node), 0),
            Err(error) => reply.error(Self::errno(error)),
        }
    }

    fn rmdir(&mut self, _req: &Request<'_>, parent: u64, name: &OsStr, reply: ReplyEmpty) {
        let Some(parent_node) = self.node(parent) else {
            reply.error(ENOENT);
            return;
        };
        let Some(path) = Self::child_path(&parent_node.path, name) else {
            reply.error(ENOENT);
            return;
        };
        let prefix = format!("{}/", path.trim_end_matches('/'));
        match self.runtime.block_on(self.fs.list(&self.store_id, &prefix)) {
            Ok(children) if children.is_empty() => {
                self.cache_clear_prefix(&prefix);
                reply.ok();
            }
            Ok(_) => reply.error(ENOTEMPTY),
            Err(error) => reply.error(Self::errno(error.into())),
        }
    }
}

#[cfg(test)]
#[path = "fuse/tests.rs"]
mod tests;
