// @formal entrypoint worker.incarnation_generation_fences_stale_processes
#![cfg_attr(
    not(test),
    deny(
        clippy::cast_possible_wrap,
        clippy::cast_sign_loss,
        clippy::cast_possible_truncation
    )
)]
use async_trait::async_trait;
use awaken_scoped_migration::sqlite::SqliteMigrationRunner;
use awaken_sqlite_pool::EmbeddedPool;
use awaken_sqlite_pool::EmbeddedSqlite;
use awaken_sync::{LeafLock, LeafRwLock};
use awaken_time::mono::{Instant, now as mono_now};
use awaken_worker_contract::{
    RegisteredWorker, RegistryError, RegistryMutation, WorkerDirectory, WorkerHeartbeat,
    WorkerIdentity, WorkerObservationSource, WorkerProcessExit, WorkerRegistration,
};
use sqlx::Row;
use sqlx::sqlite::{SqliteConnection, SqliteRow};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, OnceLock, Weak};

use crate::codec::{EncodedWorkerRow, WORKER_COLUMNS, current_workers_query, decode, encode_json};
use crate::durable_i64;
use crate::schema::{BUNDLE_ID, NS, converged_registry_bundle, selected_registry_bundle};
use crate::transition;

/// Safety TTL for process-local `current(worker_id)` read caching. Every write
/// through any `SqliteWorkerDirectory` instance sharing the same database file
/// in this process immediately bumps the shared invalidation epoch; the TTL
/// bounds staleness even if an external OS process mutates the file.
const WORKER_CURRENT_CACHE_TTL_MS: u64 = 250;

/// Upper bound on cached `worker_id` entries per `SqliteWorkerDirectory`
/// instance so high-churn ephemeral worker IDs can never cause unbounded heap
/// growth even when no writes occur.
const MAX_WORKER_CACHE_ENTRIES: usize = 1024;

#[derive(Clone)]
struct CachedWorkerCurrent {
    revision: u64,
    cached_at: Instant,
    record: Option<RegisteredWorker>,
}

/// Pure freshness predicate for a cached `WorkerCurrentSource::current` entry.
/// Admits a cached record ONLY when its revision matches the live database revision
/// AND its age is strictly below the configured positive TTL.
#[must_use]
const fn worker_current_cache_entry_is_fresh(
    cached_revision: u64,
    live_revision: u64,
    age_ms: u64,
    ttl_ms: u64,
) -> bool {
    cached_revision == live_revision && ttl_ms > 0 && age_ms < ttl_ms
}

/// Pure admission predicate preventing a slow read that raced a concurrent
/// mutation from populating the cache with a superseded snapshot.
#[must_use]
const fn worker_current_cache_may_populate(started_revision: u64, finished_revision: u64) -> bool {
    started_revision == finished_revision
}

fn file_epoch_registry() -> &'static LeafLock<HashMap<PathBuf, Weak<AtomicU64>>> {
    static FILE_EPOCHS: OnceLock<LeafLock<HashMap<PathBuf, Weak<AtomicU64>>>> = OnceLock::new();
    FILE_EPOCHS.get_or_init(|| LeafLock::new(HashMap::new()))
}

fn shared_file_cache_epoch(path: &Path) -> (Option<PathBuf>, Arc<AtomicU64>) {
    let canonical = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    let mut guard = file_epoch_registry().lock();
    guard.retain(|_, weak| weak.strong_count() > 0);
    let epoch = if let Some(existing) = guard.get(&canonical).and_then(Weak::upgrade) {
        existing
    } else {
        let fresh = Arc::new(AtomicU64::new(0));
        guard.insert(canonical.clone(), Arc::downgrade(&fresh));
        fresh
    };
    (Some(canonical), epoch)
}

pub struct SqliteWorkerDirectory {
    pool: EmbeddedPool,
    cache_path: Option<PathBuf>,
    cache_epoch: Arc<AtomicU64>,
    current_cache: LeafRwLock<HashMap<String, CachedWorkerCurrent>>,
}

impl Drop for SqliteWorkerDirectory {
    fn drop(&mut self) {
        if let Some(path) = self.cache_path.take()
            && Arc::strong_count(&self.cache_epoch) == 1
        {
            let mut guard = file_epoch_registry().lock();
            guard.remove(&path);
            guard.retain(|_, weak| weak.strong_count() > 0);
        }
    }
}

impl SqliteWorkerDirectory {
    pub async fn open(path: impl AsRef<Path>) -> Result<Self, RegistryError> {
        let path = path.as_ref();
        let pool = EmbeddedSqlite::file(path).open().await.map_err(persist)?;
        let (cache_path, cache_epoch) = shared_file_cache_epoch(path);
        Self::from_pool(pool, cache_path, cache_epoch).await
    }

    #[cfg(any(test, feature = "test-support"))]
    pub async fn open_in_memory() -> Result<Self, RegistryError> {
        Self::from_pool(
            EmbeddedSqlite::memory().open().await.map_err(persist)?,
            None,
            Arc::new(AtomicU64::new(0)),
        )
        .await
    }

    async fn from_pool(
        pool: EmbeddedPool,
        cache_path: Option<PathBuf>,
        cache_epoch: Arc<AtomicU64>,
    ) -> Result<Self, RegistryError> {
        let ledger_exists: bool = sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = ?1)",
        )
        .bind(format!("{NS}_schema_migrations"))
        .fetch_one(&pool)
        .await
        .map_err(persist)?;
        let v1_checksum: Option<String> = if ledger_exists {
            sqlx::query_scalar("SELECT checksum FROM worker_registry_schema_migrations WHERE bundle_id = ?1 AND version = 1")
            .bind(BUNDLE_ID)
            .fetch_optional(&pool)
            .await
            .map_err(persist)?
        } else {
            None
        };
        let published = selected_registry_bundle(v1_checksum.as_deref()).map_err(persist)?;
        let converged = converged_registry_bundle().map_err(persist)?;
        let runner =
            SqliteMigrationRunner::with_prefix(pool.sqlx().clone(), NS).map_err(persist)?;
        awaken_sqlite_pool::held(runner.run_bundle(&published))
            .await
            .map_err(persist)?;
        awaken_sqlite_pool::held(runner.run_bundle(&converged))
            .await
            .map_err(persist)?;
        Ok(Self {
            pool,
            cache_path,
            cache_epoch,
            current_cache: LeafRwLock::new(HashMap::new()),
        })
    }

    fn invalidate_cache(&self) {
        self.cache_epoch.fetch_add(1, Ordering::Release);
        self.current_cache.write().clear();
    }

    async fn read(
        conn: &mut SqliteConnection,
        worker_id: &str,
    ) -> Result<Option<RegisteredWorker>, RegistryError> {
        // WORKER_COLUMNS is the fixed codec column list; identity is bound.
        let encoded = sqlx::query(sqlx::AssertSqlSafe(format!(
            "SELECT {WORKER_COLUMNS} FROM worker_registry_worker WHERE worker_id = ?1 ORDER BY generation DESC LIMIT 1"
        )))
        .bind(worker_id)
        .fetch_optional(&mut *conn)
        .await
        .map_err(persist)?
        .map(|row| encoded_row(&row))
        .transpose()
        .map_err(persist)?;
        encoded.map(decode).transpose()
    }

    async fn read_incarnation(
        conn: &mut SqliteConnection,
        identity: &WorkerIdentity,
    ) -> Result<Option<RegisteredWorker>, RegistryError> {
        let generation = durable_i64("generation", identity.generation)?;
        // Only the fixed codec column list is interpolated, never identity values.
        let encoded = sqlx::query(sqlx::AssertSqlSafe(format!(
            "SELECT {WORKER_COLUMNS} FROM worker_registry_worker WHERE worker_id = ?1 AND generation = ?2 AND incarnation_id = ?3"
        )))
        .bind(&identity.worker_id)
        .bind(generation)
        .bind(&identity.incarnation_id)
        .fetch_optional(&mut *conn)
        .await
        .map_err(persist)?
        .map(|row| encoded_row(&row))
        .transpose()
        .map_err(persist)?;
        encoded.map(decode).transpose()
    }

    async fn write(
        conn: &mut SqliteConnection,
        record: &RegisteredWorker,
    ) -> Result<(), RegistryError> {
        let generation = durable_i64("generation", record.snapshot.identity.generation)?;
        let expires_at_ms = durable_i64("expires_at_ms", record.snapshot.expires_at_ms)?;
        let in_flight = i64::from(record.snapshot.in_flight);
        sqlx::query(
            "INSERT INTO worker_registry_worker \
                (worker_id, incarnation_id, generation, state, manifest_json, \
                 capability_fingerprint, in_flight, warm_environment_shapes_json, \
                 credential_observations_json, acp_capability_observations_json, \
                 expires_at_ms, heartbeat_sequence, observation_sequence, registered_at_ms, \
                 heartbeat_at_ms, drain_deadline_ms, process_exit_json, create_ledger_json, \
                 source_retention_json) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17, ?18, ?19) \
             ON CONFLICT(worker_id, generation) DO UPDATE SET \
                state = excluded.state, manifest_json = excluded.manifest_json, \
                capability_fingerprint = excluded.capability_fingerprint, \
                in_flight = excluded.in_flight, \
                warm_environment_shapes_json = excluded.warm_environment_shapes_json, \
                credential_observations_json = excluded.credential_observations_json, \
                acp_capability_observations_json = excluded.acp_capability_observations_json, \
                expires_at_ms = excluded.expires_at_ms, \
                heartbeat_sequence = excluded.heartbeat_sequence, \
                observation_sequence = excluded.observation_sequence, \
                registered_at_ms = excluded.registered_at_ms, \
                heartbeat_at_ms = excluded.heartbeat_at_ms, \
                drain_deadline_ms = excluded.drain_deadline_ms, \
                process_exit_json = excluded.process_exit_json, \
                create_ledger_json = excluded.create_ledger_json, \
                source_retention_json = excluded.source_retention_json",
        )
        .bind(&record.snapshot.identity.worker_id)
        .bind(&record.snapshot.identity.incarnation_id)
        .bind(generation)
        .bind(transition::state_name(record.snapshot.state))
        .bind(encode_json("manifest_json", &record.snapshot.manifest)?)
        .bind(&record.snapshot.capability_fingerprint)
        .bind(in_flight)
        .bind(encode_json(
            "warm_environment_shapes_json",
            &record.snapshot.warm_environment_shapes,
        )?)
        .bind(encode_json(
            "credential_observations_json",
            &record.snapshot.credential_observations,
        )?)
        .bind(encode_json(
            "acp_capability_observations_json",
            &record.snapshot.acp_capability_observations,
        )?)
        .bind(expires_at_ms)
        .bind(durable_i64(
            "heartbeat_sequence",
            record.heartbeat_sequence,
        )?)
        .bind(durable_i64(
            "observation_sequence",
            record.observation_sequence,
        )?)
        .bind(durable_i64("registered_at_ms", record.registered_at_ms)?)
        .bind(durable_i64("heartbeat_at_ms", record.heartbeat_at_ms)?)
        .bind(
            record
                .drain_deadline_ms
                .map(|value| durable_i64("drain_deadline_ms", value))
                .transpose()?,
        )
        .bind(
            record
                .process_exit
                .as_ref()
                .map(|receipt| encode_json("process_exit_json", receipt))
                .transpose()?,
        )
        .bind(
            record
                .create_ledger
                .as_ref()
                .map(|ledger| encode_json("create_ledger_json", ledger))
                .transpose()?,
        )
        .bind(
            (!record.source_retention.is_empty())
                .then(|| encode_json("source_retention_json", &record.source_retention))
                .transpose()?,
        )
        .execute(&mut *conn)
        .await
        .map_err(persist)?;
        Ok(())
    }

    async fn mutate(
        &self,
        identity: &WorkerIdentity,
        decide: impl FnOnce(
            Option<&RegisteredWorker>,
        )
            -> Result<(Option<RegisteredWorker>, RegistryMutation), RegistryError>,
    ) -> Result<RegistryMutation, RegistryError> {
        let mut tx = self
            .pool
            .begin_with("BEGIN IMMEDIATE")
            .await
            .map_err(persist)?;
        let current = Self::read(&mut tx, &identity.worker_id).await?;
        let (next, outcome) = decide(current.as_ref())?;
        if let Some(next) = next {
            Self::write(&mut tx, &next).await?;
        }
        tx.commit().await.map_err(persist)?;
        self.invalidate_cache();
        Ok(outcome)
    }
}

fn persist(error: impl std::fmt::Display) -> RegistryError {
    RegistryError::Persistence(error.to_string())
}

#[async_trait]
impl WorkerObservationSource for SqliteWorkerDirectory {
    async fn list(&self) -> Result<Vec<RegisteredWorker>, RegistryError> {
        sqlx::query(current_workers_query())
            .fetch_all(&self.pool)
            .await
            .map_err(persist)?
            .iter()
            .map(|row| decode(encoded_row(row).map_err(persist)?))
            .collect()
    }
}

#[async_trait::async_trait]
impl awaken_worker_contract::WorkerCurrentSource for SqliteWorkerDirectory {
    async fn current(&self, worker_id: &str) -> Result<Option<RegisteredWorker>, RegistryError> {
        let started_revision = self.cache_epoch.load(Ordering::Acquire);
        {
            let cache = self.current_cache.read();
            if let Some(entry) = cache.get(worker_id) {
                let age_ms =
                    u64::try_from(entry.cached_at.elapsed().as_millis()).unwrap_or(u64::MAX);
                if worker_current_cache_entry_is_fresh(
                    entry.revision,
                    started_revision,
                    age_ms,
                    WORKER_CURRENT_CACHE_TTL_MS,
                ) {
                    return Ok(entry.record.clone());
                }
            }
        }
        // Pure SELECT executes directly on the WAL reader pool without
        // acquiring the writer connection.
        let encoded = sqlx::query(sqlx::AssertSqlSafe(format!(
            "SELECT {WORKER_COLUMNS} FROM worker_registry_worker WHERE worker_id = ?1 ORDER BY generation DESC LIMIT 1"
        )))
        .bind(worker_id)
        .fetch_optional(&self.pool)
        .await
        .map_err(persist)?
        .map(|row| encoded_row(&row))
        .transpose()
        .map_err(persist)?;
        let record = encoded.map(decode).transpose()?;
        let finished_revision = self.cache_epoch.load(Ordering::Acquire);
        if worker_current_cache_may_populate(started_revision, finished_revision) {
            let mut cache = self.current_cache.write();
            if cache.len() >= MAX_WORKER_CACHE_ENTRIES && !cache.contains_key(worker_id) {
                cache.retain(|_, entry| {
                    let age_ms =
                        u64::try_from(entry.cached_at.elapsed().as_millis()).unwrap_or(u64::MAX);
                    worker_current_cache_entry_is_fresh(
                        entry.revision,
                        finished_revision,
                        age_ms,
                        WORKER_CURRENT_CACHE_TTL_MS,
                    )
                });
                if cache.len() >= MAX_WORKER_CACHE_ENTRIES
                    && let Some(oldest_key) = cache
                        .iter()
                        .min_by_key(|(_, entry)| entry.cached_at)
                        .map(|(k, _)| k.clone())
                {
                    cache.remove(&oldest_key);
                }
            }
            cache.insert(
                worker_id.to_owned(),
                CachedWorkerCurrent {
                    revision: started_revision,
                    cached_at: mono_now(),
                    record: record.clone(),
                },
            );
        }
        Ok(record)
    }
}

#[async_trait::async_trait]
impl awaken_worker_contract::WorkerIncarnationSource for SqliteWorkerDirectory {
    async fn incarnation(
        &self,
        identity: &WorkerIdentity,
    ) -> Result<Option<RegisteredWorker>, RegistryError> {
        let generation = durable_i64("generation", identity.generation)?;
        let encoded = sqlx::query(sqlx::AssertSqlSafe(format!(
            "SELECT {WORKER_COLUMNS} FROM worker_registry_worker WHERE worker_id = ?1 AND generation = ?2 AND incarnation_id = ?3"
        )))
        .bind(&identity.worker_id)
        .bind(generation)
        .bind(&identity.incarnation_id)
        .fetch_optional(&self.pool)
        .await
        .map_err(persist)?
        .map(|row| encoded_row(&row))
        .transpose()
        .map_err(persist)?;
        encoded.map(decode).transpose()
    }
}

#[async_trait]
impl WorkerDirectory for SqliteWorkerDirectory {
    async fn lock_incarnation(
        &self,
        identity: &WorkerIdentity,
    ) -> Result<Option<awaken_worker_contract::WorkerIncarnationGuard>, RegistryError> {
        // The guard holds the store's one connection inside an open `BEGIN
        // IMMEDIATE` transaction until it is released: no other operation on
        // this store (or writer on the same file) runs meanwhile. Release and
        // every early return roll it back; dropping the guard drops the
        // transaction, which rolls back before the connection is reused.
        let mut tx = self
            .pool
            .begin_with("BEGIN IMMEDIATE")
            .await
            .map_err(persist)?;
        let current = match Self::read(&mut tx, &identity.worker_id).await {
            Ok(current) => current.filter(|r| r.snapshot.identity == *identity),
            Err(error) => {
                tx.rollback().await.map_err(persist)?;
                return Err(error);
            }
        };
        let Some(record) = current else {
            tx.rollback().await.map_err(persist)?;
            return Ok(None);
        };
        Ok(Some(
            awaken_worker_contract::WorkerIncarnationGuard::new_resource(
                record.snapshot,
                (tx, self.pool.clone()),
                |(tx, _pool)| async move { tx.rollback().await.map_err(|e| e.to_string()) },
            ),
        ))
    }
    async fn register(
        &self,
        registration: WorkerRegistration,
        now_ms: u64,
        ttl_ms: u64,
    ) -> Result<RegisteredWorker, RegistryError> {
        let worker_id = registration.worker_id.clone();
        let mut tx = self
            .pool
            .begin_with("BEGIN IMMEDIATE")
            .await
            .map_err(persist)?;
        let current = Self::read(&mut tx, &worker_id).await?;
        let (incarnation_seen, complete): (bool, bool) = sqlx::query_as(
            "SELECT EXISTS(SELECT 1 FROM worker_registry_worker WHERE worker_id=?1 AND incarnation_id=?2), \
             EXISTS(SELECT 1 FROM worker_registry_worker WHERE worker_id=?1 AND generation=1)",
        )
        .bind(&worker_id)
        .bind(&registration.incarnation_id)
        .fetch_one(&mut *tx)
        .await
        .map_err(persist)?;
        let history = transition::RegistrationHistory {
            incarnation_seen,
            complete,
        };
        let outcome =
            transition::register(current.as_ref(), history, registration, now_ms, ttl_ms)?;
        for row in &outcome.writes {
            Self::write(&mut tx, row).await?;
        }
        tx.commit().await.map_err(persist)?;
        self.invalidate_cache();
        Ok(outcome.current)
    }

    async fn heartbeat(
        &self,
        identity: &WorkerIdentity,
        heartbeat: WorkerHeartbeat,
        now_ms: u64,
        ttl_ms: u64,
    ) -> Result<RegistryMutation, RegistryError> {
        self.mutate(identity, |current| {
            transition::heartbeat(current, identity, heartbeat, now_ms, ttl_ms)
        })
        .await
    }

    async fn begin_drain(
        &self,
        identity: &WorkerIdentity,
        deadline_ms: u64,
    ) -> Result<RegistryMutation, RegistryError> {
        self.mutate(identity, |current| {
            Ok(transition::begin_drain(current, identity, deadline_ms))
        })
        .await
    }

    async fn mark_quiesced(
        &self,
        mut guard: awaken_worker_contract::WorkerIncarnationGuard,
        occupies_physical_slot: bool,
    ) -> Result<RegistryMutation, RegistryError> {
        let identity = guard.snapshot().identity.clone();
        // Decide inside the `BEGIN IMMEDIATE` transaction the guard holds, the
        // one physical admission installs its slot in.
        let Some((mut tx, pool)) =
            guard.take_resource::<(awaken_sqlite_pool::EmbeddedTransaction, EmbeddedPool)>()
        else {
            return Err(RegistryError::Persistence(
                "quiescence requires this Registry's own incarnation exclusion".into(),
            ));
        };
        if !self.pool.shares_database(&pool).map_err(persist)? {
            tx.rollback().await.map_err(persist)?;
            return Err(RegistryError::Persistence(
                "quiescence requires this Registry's own incarnation exclusion".into(),
            ));
        }
        let current = Self::read(&mut tx, &identity.worker_id).await?;
        let (next, outcome) =
            transition::quiesce(current.as_ref(), &identity, occupies_physical_slot);
        if let Some(next) = next {
            Self::write(&mut tx, &next).await?;
        }
        tx.commit().await.map_err(persist)?;
        self.invalidate_cache();
        Ok(outcome)
    }

    async fn deregister(
        &self,
        identity: &WorkerIdentity,
    ) -> Result<RegistryMutation, RegistryError> {
        self.mutate(identity, |current| {
            Ok(transition::deregister(current, identity))
        })
        .await
    }

    async fn expire_incarnation(
        &self,
        identity: &WorkerIdentity,
        now_ms: u64,
    ) -> Result<RegistryMutation, RegistryError> {
        durable_i64("now_ms", now_ms)?;
        self.mutate(identity, |current| {
            Ok(transition::expire(current, identity, now_ms))
        })
        .await
    }

    async fn record_process_exit(
        &self,
        identity: &WorkerIdentity,
        receipt: WorkerProcessExit,
    ) -> Result<RegistryMutation, RegistryError> {
        let mut tx = self
            .pool
            .begin_with("BEGIN IMMEDIATE")
            .await
            .map_err(persist)?;
        let record = Self::read_incarnation(&mut tx, identity).await?;
        let (next, outcome) = transition::record_process_exit(record.as_ref(), identity, receipt)?;
        if let Some(next) = next {
            Self::write(&mut tx, &next).await?;
        }
        tx.commit().await.map_err(persist)?;
        self.invalidate_cache();
        Ok(outcome)
    }
}

#[cfg(kani)]
mod cache_proofs {
    use super::{worker_current_cache_entry_is_fresh, worker_current_cache_may_populate};

    /// @obligation worker.incarnation_generation_fences_stale_processes
    #[kani::proof]
    fn worker_current_cache_rejects_stale_revision_raced_write_and_expired_ttl() {
        let cached_revision: u64 = kani::any();
        let live_revision: u64 = kani::any();
        let age_ms: u64 = kani::any();
        let ttl_ms: u64 = kani::any();
        let fresh =
            worker_current_cache_entry_is_fresh(cached_revision, live_revision, age_ms, ttl_ms);
        if cached_revision != live_revision || ttl_ms == 0 || age_ms >= ttl_ms {
            assert!(!fresh);
        } else {
            assert!(fresh);
        }

        let started_revision: u64 = kani::any();
        let finished_revision: u64 = kani::any();
        assert_eq!(
            worker_current_cache_may_populate(started_revision, finished_revision),
            started_revision == finished_revision
        );
    }
}

fn encoded_row(row: &SqliteRow) -> Result<EncodedWorkerRow, sqlx::Error> {
    Ok(EncodedWorkerRow {
        worker_id: row.try_get(0)?,
        incarnation_id: row.try_get(1)?,
        generation: row.try_get(2)?,
        state: row.try_get(3)?,
        manifest_json: row.try_get(4)?,
        capability_fingerprint: row.try_get(5)?,
        in_flight: row.try_get(6)?,
        warm_environment_shapes_json: row.try_get(7)?,
        credential_observations_json: row.try_get(8)?,
        acp_capability_observations_json: row.try_get(9)?,
        expires_at_ms: row.try_get(10)?,
        heartbeat_sequence: row.try_get(11)?,
        observation_sequence: row.try_get(12)?,
        registered_at_ms: row.try_get(13)?,
        heartbeat_at_ms: row.try_get(14)?,
        drain_deadline_ms: row.try_get(15)?,
        process_exit_json: row.try_get(16)?,
        create_ledger_json: row.try_get(17)?,
        source_retention_json: row.try_get(18)?,
    })
}

#[cfg(test)]
mod scheduler_isolation_tests {
    use super::*;
    use std::sync::Arc;
    use std::time::{Duration, Instant};

    /// Worker-registry scheduler-isolation cause/effect graph: C1 another owner
    /// holds the registry's one pooled connection; C2 two async observations
    /// contend on a two-worker Tokio runtime. Effects: E1 registry waiters
    /// queue on pool admission without occupying a runtime worker; E2 the
    /// heartbeat timer fires before the owner releases; E3 both observations
    /// complete after release. Decision rule W1=C1+C2=>E1+E2+E3. This
    /// adapter-level rule proves the registry goes through the canonical
    /// embedded SQLite pool rather than merely inheriting its connection PRAGMAs.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn connection_contention_cannot_starve_worker_heartbeat_timers() {
        let directory = Arc::new(
            SqliteWorkerDirectory::open_in_memory()
                .await
                .expect("directory"),
        );
        let held = directory.pool.acquire().await.expect("W1 connection held");

        let started = Instant::now();
        let timer = tokio::spawn(async move {
            // awaken-allow(wait): W1 measures the timer itself; its prompt firing proves runtime workers are not blocked.
            tokio::time::sleep(Duration::from_millis(10)).await;
            started.elapsed()
        });
        let left = tokio::spawn({
            let directory = Arc::clone(&directory);
            async move { directory.list().await }
        });
        let right = tokio::spawn({
            let directory = Arc::clone(&directory);
            async move { directory.list().await }
        });

        let elapsed = tokio::time::timeout(Duration::from_millis(100), timer)
            .await
            .expect("W1/E1-E2 heartbeat timer remains schedulable")
            .expect("W1 timer task");
        assert!(
            elapsed < Duration::from_millis(100),
            "W1/E2 timer fired after {elapsed:?}; registry blocked runtime workers"
        );
        assert!(
            !left.is_finished() && !right.is_finished(),
            "W1/E1 observations wait for the held connection"
        );

        drop(held);
        assert!(
            left.await
                .expect("left observation")
                .expect("W1/E3")
                .is_empty()
        );
        assert!(
            right
                .await
                .expect("right observation")
                .expect("W1/E3")
                .is_empty()
        );
    }

    #[test]
    fn worker_current_cache_predicates_follow_decision_table() {
        assert!(worker_current_cache_entry_is_fresh(5, 5, 0, 250));
        assert!(worker_current_cache_entry_is_fresh(5, 5, 249, 250));
        assert!(!worker_current_cache_entry_is_fresh(5, 5, 250, 250));
        assert!(!worker_current_cache_entry_is_fresh(4, 5, 0, 250));
        assert!(!worker_current_cache_entry_is_fresh(5, 5, 0, 0));
        assert!(worker_current_cache_may_populate(7, 7));
        assert!(!worker_current_cache_may_populate(7, 8));
    }

    #[tokio::test]
    async fn worker_current_cache_immediately_invalidates_across_same_file_peers() {
        use awaken_worker_contract::{WorkerCurrentSource, WorkerManifest, WorkerState};
        let dir = tempfile::tempdir().expect("tempdir");
        let db_path = dir.path().join("workers.sqlite");
        let peer_a = SqliteWorkerDirectory::open(&db_path).await.expect("peer a");
        let peer_b = SqliteWorkerDirectory::open(&db_path).await.expect("peer b");

        // Prime peer_b's cache with None.
        assert!(
            peer_b
                .current("worker-1")
                .await
                .expect("read none")
                .is_none()
        );

        // Register through peer_a -> must immediately invalidate peer_b's cache.
        let reg = WorkerRegistration {
            worker_id: "worker-1".to_string(),
            incarnation_id: "inc-1".to_string(),
            manifest: WorkerManifest {
                runtime_protocol: awaken_worker_contract::VersionRange::exact(
                    awaken_worker_contract::CURRENT_RUNTIME_PROTOCOL_VERSION,
                ),
                ..WorkerManifest::default()
            },
            create_ledger: None,
        };
        let registered = peer_a.register(reg, 1_000, 30_000).await.expect("register");
        let observed = peer_b
            .current("worker-1")
            .await
            .expect("peer b sees registration")
            .expect("registered row");
        assert_eq!(observed.snapshot.identity, registered.snapshot.identity);
        assert_eq!(observed.snapshot.state, WorkerState::Starting);

        // Drain through peer_a -> must immediately invalidate peer_b's cache.
        let _ = peer_a
            .begin_drain(&registered.snapshot.identity, 5_000)
            .await
            .expect("drain");
        let drained = peer_b
            .current("worker-1")
            .await
            .expect("peer b sees drain")
            .expect("drained row");
        assert_eq!(drained.snapshot.state, WorkerState::Draining);
    }

    #[tokio::test]
    async fn worker_current_cache_and_file_epoch_registry_have_zero_unbounded_leaks() {
        use awaken_worker_contract::WorkerCurrentSource;

        let dir = tempfile::tempdir().expect("tempdir");
        let db_path = dir.path().join("ephemeral-leak-check.sqlite");
        let canonical;
        {
            let store = SqliteWorkerDirectory::open(&db_path).await.expect("open");
            canonical = store.cache_path.clone().expect("canonical path");
            for i in 0..(MAX_WORKER_CACHE_ENTRIES + 256) {
                let _ = store
                    .current(&format!("ephemeral-worker-{i}"))
                    .await
                    .expect("read");
            }
            let cached_len = store.current_cache.read().len();
            assert!(
                cached_len <= MAX_WORKER_CACHE_ENTRIES,
                "current_cache exceeded cap: {cached_len} > {MAX_WORKER_CACHE_ENTRIES}"
            );
        }
        // After the last SqliteWorkerDirectory for `db_path` drops, its
        // FILE_EPOCHS entry must be reclaimed with zero leaked paths.
        let still_present = file_epoch_registry().lock().contains_key(&canonical);
        assert!(
            !still_present,
            "FILE_EPOCHS leaked dropped database path entry"
        );
    }
}
