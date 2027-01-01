// @formal surface exclude=projection_state_holder
// @formal owner crates/platform/protocols/awaken-protocol-managed/src/state/rehydration.rs
// @formal reason: Declares disposable in-memory wire projection fields only; it implements no locking
// @formal reason: protocol or canonical Session transition.
//! Wire projection state for the Managed protocol adapter.

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use awaken_sync::{InvariantLock, LeafLock, LockPoisoned};
use tokio::sync::broadcast;

use awaken_session_application::{
    DeploymentSessionEnvironment, ProfiledSessionCommands, ProfiledSessionReplies,
    SessionApplication, SessionCreation, SessionCredentialCommands, SessionEventBatches,
    SessionObservation, SessionProjectionReads, SessionResourceCommands, SessionRootReads,
    SessionTermination, SessionUpdates,
};
use awaken_time::WallClock;

use crate::types::Event;

use super::SessionRecord;

/// The Session application roles this adapter calls, each held as its own
/// port. Product composition hands over the one canonical application and the
/// adapter keeps only these narrowed views of it.
#[derive(Clone)]
pub(crate) struct SessionApplicationRoles {
    pub(crate) creation: Arc<dyn SessionCreation>,
    pub(crate) credentials: Arc<dyn SessionCredentialCommands>,
    pub(crate) roots: Arc<dyn SessionRootReads>,
    pub(crate) projection: Arc<dyn SessionProjectionReads>,
    pub(crate) events: Arc<dyn SessionEventBatches>,
    pub(crate) profiled: Arc<dyn ProfiledSessionCommands>,
    pub(crate) profiled_replies: Arc<dyn ProfiledSessionReplies>,
    pub(crate) termination: Arc<dyn SessionTermination>,
    pub(crate) updates: Arc<dyn SessionUpdates>,
    pub(crate) resources: Arc<dyn SessionResourceCommands>,
    pub(crate) observation: Arc<dyn SessionObservation>,
    pub(crate) deployments: Arc<dyn DeploymentSessionEnvironment>,
    /// The application's injected clock, so wire observations share its time line.
    pub(crate) clock: Arc<dyn WallClock>,
}

impl SessionApplicationRoles {
    pub(super) fn of(application: &Arc<SessionApplication>) -> Self {
        Self {
            creation: application.creation_commands(),
            credentials: application.credentials(),
            roots: application.queries(),
            projection: application.queries(),
            events: application.event_batches(),
            profiled: application.run_admissions(),
            profiled_replies: application.coordination(),
            termination: application.termination_commands(),
            updates: application.update_commands(),
            resources: application.resource_manifests(),
            observation: application.observations(),
            deployments: application.creation_commands(),
            clock: application.clock(),
        }
    }
}

/// Disposable Managed wire projections over the canonical Session application.
#[derive(Clone)]
pub struct ManagedState {
    pub(crate) roles: SessionApplicationRoles,
    /// Selected only by trusted composition for one currently admitted request.
    pub(crate) private_binding: Option<awaken_session_contract::SessionPrivateBinding>,
    pub(crate) agent_definition_presentation:
        crate::event_presentation::AgentDefinitionPresentation,
    /// The fixture composition's own application, kept so tests can drive it
    /// directly and builders can finish configuring it before it is shared.
    #[cfg(any(test, feature = "test-support"))]
    pub(super) application: Arc<SessionApplication>,
    /// Disposable record→wire projection; durable truth lives in the application repository.
    /// Sharded by `session_id` so concurrent sessions never serialize on a single global mutex.
    pub(super) sessions: Arc<ShardedSessionCache>,
    pub(crate) sse_refreshes: super::sse_refresh::SseRefreshes,
    /// Per-Session committed wire-event channels. Runtime live observations use
    /// the ThreadEventHub subscription and never enter this map.
    pub(super) live: Arc<LeafLock<HashMap<String, broadcast::Sender<Event>>>>,
    /// Current Workspace geography policy. Hosted composition supplies this
    /// authority; self-managed mode leaves it absent and retains local policy.
    pub(super) inference_geo_policy: Option<Arc<dyn crate::ManagedInferenceGeoPolicy>>,
    /// The Host's content-capture ceiling and policy sources, so the
    /// Session's `content_capture` projection reports the decision its Runs
    /// make (ADR-0050 D8).
    pub(crate) capture_policy: awaken_data_governance_contract::CapturePolicy,
    /// Whether every published refresh is checked against a cold rebuild of
    /// the same committed prefix. Only a test that counts source reads turns
    /// it off, because the check reads the prefix a second time.
    #[cfg(test)]
    pub(super) warm_cold_oracle: Arc<std::sync::atomic::AtomicBool>,
    /// One-shot test observation after the complete cold cache entry is visible.
    #[cfg(test)]
    pub(super) cold_publication_pause:
        Arc<std::sync::Mutex<Option<super::rehydration::ColdPublicationPause>>>,
}

/// Maximum number of disposable wire `SessionRecord` projections retained in
/// `ManagedState.sessions`. Durable truth always lives in the application
/// repository and cold reads transparently rehydrate evicted sessions.
pub(super) const MAX_CACHED_MANAGED_SESSIONS: usize = 256;

const SESSION_CACHE_SHARDS: usize = 16;

fn session_shard_index(session_id: &str) -> usize {
    // 64-bit FNV-1a: deterministic, allocation-free, and well-distributed across session IDs.
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for &byte in session_id.as_bytes() {
        hash ^= u64::from(byte);
        hash = hash.wrapping_mul(0x0100_0000_01b3);
    }
    ((hash ^ (hash >> 32)) as usize) & (SESSION_CACHE_SHARDS - 1)
}

/// Sharded in-memory cache of disposable `SessionRecord` wire projections.
///
/// Lock ordering:
/// - Single-session operations lock at most one shard (`shard(k)`), and may
///   then acquire `ManagedState::live` (`shard(k) -> live`).
/// - Cross-shard eviction locks shards strictly in ascending index order
///   `0..SESSION_CACHE_SHARDS` and only then acquires `live`, keeping a strict
///   total order `shard(0) < ... < shard(15) < live`.
pub(super) struct ShardedSessionCache {
    shards: [InvariantLock<HashMap<String, SessionRecord>>; SESSION_CACHE_SHARDS],
    len: AtomicUsize,
}

impl ShardedSessionCache {
    pub(super) fn new() -> Self {
        Self {
            shards: std::array::from_fn(|_| InvariantLock::new(HashMap::new())),
            len: AtomicUsize::new(0),
        }
    }

    pub(super) fn lock_shard(
        &self,
        session_id: &str,
    ) -> Result<std::sync::MutexGuard<'_, HashMap<String, SessionRecord>>, LockPoisoned> {
        self.shards[session_shard_index(session_id)].lock()
    }

    pub(super) fn insert(
        &self,
        session_id: String,
        record: SessionRecord,
    ) -> Result<(), LockPoisoned> {
        let mut shard = self.lock_shard(&session_id)?;
        if shard.insert(session_id, record).is_none() {
            self.len.fetch_add(1, Ordering::Relaxed);
        }
        Ok(())
    }

    pub(super) fn insert_if_absent(
        &self,
        session_id: String,
        record: SessionRecord,
    ) -> Result<(), LockPoisoned> {
        let mut shard = self.lock_shard(&session_id)?;
        if let std::collections::hash_map::Entry::Vacant(slot) = shard.entry(session_id) {
            slot.insert(record);
            self.len.fetch_add(1, Ordering::Relaxed);
        }
        Ok(())
    }

    pub(super) fn remove_from_locked_shard(
        &self,
        shard: &mut HashMap<String, SessionRecord>,
        session_id: &str,
    ) -> Option<SessionRecord> {
        let removed = shard.remove(session_id);
        if removed.is_some() {
            let _ = self
                .len
                .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |n| {
                    Some(n.saturating_sub(1))
                });
        }
        removed
    }

    pub(super) fn get_projection_and_time(
        &self,
        session_id: &str,
    ) -> Result<Option<(crate::types::Session, super::RootTimeEvidence)>, LockPoisoned> {
        let shard = self.lock_shard(session_id)?;
        Ok(shard
            .get(session_id)
            .map(|record| (record.session_projection(), record.root_time)))
    }

    pub(super) fn collect_mapped<T>(
        &self,
        mut f: impl FnMut(&SessionRecord) -> Option<T>,
    ) -> Result<Vec<T>, LockPoisoned> {
        let mut out = Vec::with_capacity(self.len.load(Ordering::Relaxed));
        for shard in &self.shards {
            let guard = shard.lock()?;
            for record in guard.values() {
                if let Some(item) = f(record) {
                    out.push(item);
                }
            }
        }
        Ok(out)
    }

    /// Evict disposable cached `SessionRecord` entries above
    /// `MAX_CACHED_MANAGED_SESSIONS`, preferring terminated sessions first and
    /// never evicting `protect_id` or sessions with active SSE subscribers in
    /// `live`.
    ///
    /// Caller MUST NOT hold any shard lock when calling this method so that
    /// shards are always acquired in ascending order `0..SESSION_CACHE_SHARDS`.
    pub(super) fn evict_disposable_sessions(
        &self,
        live: &LeafLock<HashMap<String, broadcast::Sender<Event>>>,
        protect_id: Option<&str>,
    ) {
        if self.len.load(Ordering::Relaxed) <= MAX_CACHED_MANAGED_SESSIONS {
            return;
        }
        let mut guards = Vec::with_capacity(SESSION_CACHE_SHARDS);
        for shard in &self.shards {
            let Ok(guard) = shard.lock() else {
                return;
            };
            guards.push(guard);
        }
        let total_len: usize = guards.iter().map(|g| g.len()).sum();
        self.len.store(total_len, Ordering::Relaxed);
        if total_len <= MAX_CACHED_MANAGED_SESSIONS {
            return;
        }
        let victims = {
            let live_guard = live.lock();
            select_disposable_session_victims(
                guards.iter().flat_map(|g| {
                    g.iter().map(|(id, record)| {
                        let recency = record
                            .root_time
                            .updated_at_unix_ms
                            .or(record.root_time.created_at_unix_ms)
                            .unwrap_or(0);
                        (id.as_str(), record.session.status, recency)
                    })
                }),
                &live_guard,
                protect_id,
                total_len,
                MAX_CACHED_MANAGED_SESSIONS,
            )
        };
        let mut removed = 0usize;
        for id in victims {
            if guards[session_shard_index(&id)].remove(&id).is_some() {
                removed += 1;
            }
        }
        self.len
            .store(total_len.saturating_sub(removed), Ordering::Relaxed);
    }

    /// Test-only whole-cache guard acquiring shards in ascending order so
    /// existing unit tests can inspect or mutate cache entries uniformly.
    #[cfg(test)]
    pub(super) fn lock(&self) -> Result<ShardedSessionCacheGuard<'_>, LockPoisoned> {
        let mut guards = Vec::with_capacity(SESSION_CACHE_SHARDS);
        for shard in &self.shards {
            guards.push(shard.lock()?);
        }
        Ok(ShardedSessionCacheGuard {
            guards,
            len: &self.len,
        })
    }
}

#[cfg(test)]
pub(super) struct ShardedSessionCacheGuard<'a> {
    guards: Vec<std::sync::MutexGuard<'a, HashMap<String, SessionRecord>>>,
    len: &'a AtomicUsize,
}

#[cfg(test)]
impl ShardedSessionCacheGuard<'_> {
    pub(super) fn get(&self, key: &str) -> Option<&SessionRecord> {
        self.guards[session_shard_index(key)].get(key)
    }

    pub(super) fn get_mut(&mut self, key: &str) -> Option<&mut SessionRecord> {
        self.guards[session_shard_index(key)].get_mut(key)
    }

    pub(super) fn contains_key(&self, key: &str) -> bool {
        self.guards[session_shard_index(key)].contains_key(key)
    }

    pub(super) fn insert(&mut self, key: String, value: SessionRecord) -> Option<SessionRecord> {
        let idx = session_shard_index(&key);
        let prev = self.guards[idx].insert(key, value);
        if prev.is_none() {
            self.len.fetch_add(1, Ordering::Relaxed);
        }
        prev
    }

    pub(super) fn remove(&mut self, key: &str) -> Option<SessionRecord> {
        let idx = session_shard_index(key);
        let prev = self.guards[idx].remove(key);
        if prev.is_some() {
            let _ = self
                .len
                .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |n| {
                    Some(n.saturating_sub(1))
                });
        }
        prev
    }

    pub(super) fn is_empty(&self) -> bool {
        self.guards.iter().all(|g| g.is_empty())
    }
}

#[cfg(test)]
impl std::ops::Index<&str> for ShardedSessionCacheGuard<'_> {
    type Output = SessionRecord;

    fn index(&self, key: &str) -> &Self::Output {
        self.get(key).expect("no entry found for key")
    }
}

#[cfg(test)]
impl std::ops::Index<&String> for ShardedSessionCacheGuard<'_> {
    type Output = SessionRecord;

    fn index(&self, key: &String) -> &Self::Output {
        self.get(key.as_str()).expect("no entry found for key")
    }
}

#[cfg(test)]
impl std::ops::IndexMut<&str> for ShardedSessionCacheGuard<'_> {
    fn index_mut(&mut self, key: &str) -> &mut Self::Output {
        self.get_mut(key).expect("no entry found for key")
    }
}

#[cfg(test)]
impl std::ops::IndexMut<&String> for ShardedSessionCacheGuard<'_> {
    fn index_mut(&mut self, key: &String) -> &mut Self::Output {
        self.get_mut(key.as_str()).expect("no entry found for key")
    }
}

/// Pure eviction selector over cached disposable session metadata: prefers
/// oldest `Terminated` sessions before `Idle`, and never selects `Running`,
/// `Rescheduling`, `protect_id`, or any session with active SSE subscribers.
fn select_disposable_session_victims<'a>(
    entries: impl IntoIterator<Item = (&'a str, crate::types::SessionStatus, u64)>,
    live: &HashMap<String, broadcast::Sender<Event>>,
    protect_id: Option<&str>,
    total_len: usize,
    limit: usize,
) -> Vec<String> {
    if total_len <= limit {
        return Vec::new();
    }
    let excess = total_len - limit;
    let mut candidates: Vec<(u8, u64, String)> = entries
        .into_iter()
        .filter(|(id, _, _)| protect_id != Some(*id))
        .filter(|(id, _, _)| {
            live.get(*id)
                .is_none_or(|sender| sender.receiver_count() == 0)
        })
        .filter_map(|(id, status, recency)| {
            let priority = match status {
                crate::types::SessionStatus::Terminated => 0,
                crate::types::SessionStatus::Idle => 1,
                crate::types::SessionStatus::Running
                | crate::types::SessionStatus::Rescheduling => return None,
            };
            Some((priority, recency, id.to_owned()))
        })
        .collect();
    candidates.sort_by(|a, b| a.0.cmp(&b.0).then(a.1.cmp(&b.1)).then(a.2.cmp(&b.2)));
    candidates
        .into_iter()
        .take(excess)
        .map(|(_, _, id)| id)
        .collect()
}

impl ManagedState {
    pub(super) async fn authorize_inference_geo(
        &self,
        workspace_id: &str,
        inference_geo: Option<crate::types::ModelInferenceGeo>,
        checkpoint: crate::InferenceGeoCheckpoint,
    ) -> Result<(), super::StateError> {
        let Some(policy) = &self.inference_geo_policy else {
            return Ok(());
        };
        policy
            .authorize(workspace_id, inference_geo, checkpoint)
            .await
            .map_err(|error| match error {
                crate::InferenceGeoPolicyError::Denied { .. } => super::StateError::Run(
                    awaken_runtime_contract::runs::RunError::bad_request(error.to_string()),
                ),
                crate::InferenceGeoPolicyError::Unavailable(_) => super::StateError::Run(
                    awaken_runtime_contract::runs::RunError::unavailable(error.to_string()),
                ),
            })
    }
}

#[cfg(test)]
mod eviction_tests {
    use super::*;
    use crate::types::SessionStatus;

    #[test]
    fn evict_prefers_terminated_before_idle_and_protects_running_live_and_current() {
        let entries = [
            ("term-old", SessionStatus::Terminated, 10),
            ("term-live", SessionStatus::Terminated, 20),
            ("idle-old", SessionStatus::Idle, 30),
            ("running", SessionStatus::Running, 5),
            ("rescheduling", SessionStatus::Rescheduling, 6),
            ("protected", SessionStatus::Terminated, 1),
        ];

        // Hold an active SSE subscriber on `term-live` so it must NOT be evicted.
        let mut live = HashMap::new();
        let (tx, _rx) = broadcast::channel(8);
        live.insert("term-live".to_owned(), tx);

        let victims = select_disposable_session_victims(entries, &live, Some("protected"), 6, 4);
        assert_eq!(victims, vec!["term-old".to_owned(), "idle-old".to_owned()]);
    }

    #[test]
    fn evict_allows_eviction_after_last_sse_subscriber_drops() {
        let entries = [
            ("term-live", SessionStatus::Terminated, 20),
            ("running", SessionStatus::Running, 5),
        ];
        let mut live = HashMap::new();
        let (tx, rx) = broadcast::channel(8);
        live.insert("term-live".to_owned(), tx);
        assert!(select_disposable_session_victims(entries, &live, None, 2, 1).is_empty());

        drop(rx);
        assert_eq!(
            select_disposable_session_victims(entries, &live, None, 2, 1),
            vec!["term-live".to_owned()]
        );
    }
}
