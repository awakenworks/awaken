// @formal surface requirement=dispatch.durable_ingress.claim_and_delivery
// @formal reason: Concrete SQLite and PostgreSQL slot stores delegating concurrency and fencing
// @formal reason: admission to WorkspaceSlotLedger; this link is not a formal-proof claim.
//! Durable SQLite and PostgreSQL [`ExecutionSlotStore`] implementations.
//!
//! Every backend delegates admission, expiry, renewal, and release decisions to
//! the canonical open [`WorkspaceSlotLedger`] state machine in
//! `awaken-dispatch-contract` so Memory, SQLite, PostgreSQL, and Cloud object
//! stores obey identical concurrency and fencing laws.

use std::path::Path;
use std::sync::Arc;

use async_trait::async_trait;
use awaken_dispatch_contract::{
    ExecutionSlotStore, SlotAcquireOutcome, SlotAcquireRequest, SlotRenewOutcome, SlotStoreError,
    WorkspaceCapacityPolicy, WorkspaceSlotLedger, WorkspaceSlotSnapshot,
};
use awaken_lease_contract::fence::Epoch;
use awaken_scoped_migration::sqlite::SqliteMigrationRunner;
use awaken_sqlite_pool::{EmbeddedPool, EmbeddedSqlite};
use awaken_time::{WallClock, WallClockExt as _};
use sqlx::Row;
use sqlx::postgres::PgPool;

pub use crate::capacity_slots_schema::{
    SLOT_LEDGER_BUNDLE_ID, SLOT_LEDGER_NAMESPACE, execution_slot_bundle,
};

fn validate_workspace_id(workspace_id: &str) -> Result<(), SlotStoreError> {
    if workspace_id.trim().is_empty() {
        return Err(SlotStoreError::Invalid(
            awaken_dispatch_contract::CapacityError::InvalidRequest(
                "workspace_id must not be empty".into(),
            ),
        ));
    }
    Ok(())
}

fn unavailable(error: impl std::fmt::Display) -> SlotStoreError {
    SlotStoreError::TransientFailure(error.to_string())
}

fn decode_ledger(raw: &str) -> Result<WorkspaceSlotLedger, SlotStoreError> {
    serde_json::from_str(raw).map_err(|error| {
        SlotStoreError::CorruptedState(format!("corrupt execution slot ledger: {error}"))
    })
}

fn encode_ledger(ledger: &WorkspaceSlotLedger) -> Result<String, SlotStoreError> {
    serde_json::to_string(ledger).map_err(|error| {
        SlotStoreError::CorruptedState(format!("serialize execution slot ledger: {error}"))
    })
}

enum RunIndexMutation<'a> {
    None,
    Upsert(&'a str),
    Delete(&'a str),
}

/// Durable SQLite [`ExecutionSlotStore`] using `BEGIN IMMEDIATE` write locks.
pub struct SqliteExecutionSlotStore {
    pool: EmbeddedPool,
    clock: Arc<dyn WallClock>,
}

impl SqliteExecutionSlotStore {
    pub async fn open(
        path: impl AsRef<Path>,
        clock: Arc<dyn WallClock>,
    ) -> Result<Self, SlotStoreError> {
        let pool = EmbeddedSqlite::file(path)
            .open()
            .await
            .map_err(unavailable)?;
        Self::from_pool(pool, clock).await
    }

    pub async fn open_in_memory(clock: Arc<dyn WallClock>) -> Result<Self, SlotStoreError> {
        let pool = EmbeddedSqlite::memory().open().await.map_err(unavailable)?;
        Self::from_pool(pool, clock).await
    }

    pub async fn from_pool(
        pool: EmbeddedPool,
        clock: Arc<dyn WallClock>,
    ) -> Result<Self, SlotStoreError> {
        let bundle = execution_slot_bundle().map_err(unavailable)?;
        let runner = SqliteMigrationRunner::with_prefix(pool.sqlx().clone(), SLOT_LEDGER_NAMESPACE)
            .map_err(unavailable)?;
        awaken_sqlite_pool::held(runner.run_bundle(&bundle))
            .await
            .map_err(unavailable)?;
        Ok(Self { pool, clock })
    }

    async fn transact<'a, T, F>(&self, workspace_id: &str, mutate: F) -> Result<T, SlotStoreError>
    where
        F: FnOnce(
            &mut WorkspaceSlotLedger,
            u64,
        ) -> Result<(T, bool, RunIndexMutation<'a>), SlotStoreError>,
    {
        validate_workspace_id(workspace_id)?;
        let mut conn = self.pool.acquire().await.map_err(unavailable)?;
        sqlx::query("BEGIN IMMEDIATE")
            .execute(&mut *conn)
            .await
            .map_err(unavailable)?;
        let result = async {
            let existing: Option<String> = sqlx::query_scalar(
                "SELECT payload_json FROM execution_slot_ledger WHERE workspace_id = ?1",
            )
            .bind(workspace_id)
            .fetch_optional(&mut *conn)
            .await
            .map_err(unavailable)?;
            let mut ledger = match existing.as_deref() {
                Some(raw) => decode_ledger(raw)?,
                None => WorkspaceSlotLedger::default(),
            };
            let now_ms = self.clock.now_ms();
            let (output, dirty, index_mutation) = mutate(&mut ledger, now_ms)?;
            if dirty {
                let encoded = encode_ledger(&ledger)?;
                sqlx::query(
                    "INSERT INTO execution_slot_ledger (workspace_id, payload_json) \
                     VALUES (?1, ?2) \
                     ON CONFLICT(workspace_id) DO UPDATE SET payload_json = excluded.payload_json",
                )
                .bind(workspace_id)
                .bind(&encoded)
                .execute(&mut *conn)
                .await
                .map_err(unavailable)?;
            }
            match index_mutation {
                RunIndexMutation::None => {}
                RunIndexMutation::Upsert(run_id) => {
                    sqlx::query(
                        "INSERT INTO execution_slot_run_index (run_id, workspace_id) \
                         VALUES (?1, ?2) \
                         ON CONFLICT(run_id) DO UPDATE SET workspace_id = excluded.workspace_id",
                    )
                    .bind(run_id)
                    .bind(workspace_id)
                    .execute(&mut *conn)
                    .await
                    .map_err(unavailable)?;
                }
                RunIndexMutation::Delete(run_id) => {
                    sqlx::query("DELETE FROM execution_slot_run_index WHERE run_id = ?1")
                        .bind(run_id)
                        .execute(&mut *conn)
                        .await
                        .map_err(unavailable)?;
                }
            }
            Ok(output)
        }
        .await;

        match result {
            Ok(output) => {
                sqlx::query("COMMIT")
                    .execute(&mut *conn)
                    .await
                    .map_err(unavailable)?;
                Ok(output)
            }
            Err(error) => {
                let _ = sqlx::query("ROLLBACK").execute(&mut *conn).await;
                Err(error)
            }
        }
    }
}

#[async_trait]
impl ExecutionSlotStore for SqliteExecutionSlotStore {
    async fn try_acquire(
        &self,
        workspace_id: &str,
        request: &SlotAcquireRequest,
        policy: &WorkspaceCapacityPolicy,
    ) -> Result<SlotAcquireOutcome, SlotStoreError> {
        self.transact(workspace_id, |ledger, now_ms| {
            let before = ledger.clone();
            let outcome = ledger
                .try_acquire(request, policy, now_ms)
                .map_err(SlotStoreError::Invalid)?;
            let dirty = *ledger != before;
            let index_mutation = if outcome.is_granted() {
                RunIndexMutation::Upsert(&request.run_id)
            } else {
                RunIndexMutation::None
            };
            Ok((outcome, dirty, index_mutation))
        })
        .await
    }

    async fn renew(
        &self,
        workspace_id: &str,
        run_id: &str,
        attempt_epoch: Epoch,
        ttl_ms: u64,
    ) -> Result<SlotRenewOutcome, SlotStoreError> {
        self.transact(workspace_id, |ledger, now_ms| {
            let before = ledger.clone();
            let outcome = ledger.renew(run_id, attempt_epoch, ttl_ms, now_ms);
            let dirty = *ledger != before;
            Ok((outcome, dirty, RunIndexMutation::None))
        })
        .await
    }

    async fn release(
        &self,
        workspace_id: &str,
        run_id: &str,
        attempt_epoch: Epoch,
    ) -> Result<bool, SlotStoreError> {
        self.transact(workspace_id, |ledger, _now_ms| {
            let released = ledger.release(run_id, attempt_epoch);
            let index_mutation = if released {
                RunIndexMutation::Delete(run_id)
            } else {
                RunIndexMutation::None
            };
            Ok((released, released, index_mutation))
        })
        .await
    }

    async fn snapshot(&self, workspace_id: &str) -> Result<WorkspaceSlotSnapshot, SlotStoreError> {
        validate_workspace_id(workspace_id)?;
        let mut conn = self.pool.acquire().await.map_err(unavailable)?;
        let existing: Option<String> = sqlx::query_scalar(
            "SELECT payload_json FROM execution_slot_ledger WHERE workspace_id = ?1",
        )
        .bind(workspace_id)
        .fetch_optional(&mut *conn)
        .await
        .map_err(unavailable)?;
        let ledger = match existing.as_deref() {
            Some(raw) => decode_ledger(raw)?,
            None => WorkspaceSlotLedger::default(),
        };
        Ok(ledger.snapshot(workspace_id, self.clock.now_ms()))
    }

    async fn workspace_for_run(&self, run_id: &str) -> Result<Option<String>, SlotStoreError> {
        if run_id.trim().is_empty() {
            return Ok(None);
        }
        let mut conn = self.pool.acquire().await.map_err(unavailable)?;
        sqlx::query_scalar("SELECT workspace_id FROM execution_slot_run_index WHERE run_id = ?1")
            .bind(run_id)
            .fetch_optional(&mut *conn)
            .await
            .map_err(unavailable)
    }
}

/// Durable PostgreSQL [`ExecutionSlotStore`] serializing mutations per
/// `workspace_id` via row-level `FOR UPDATE` locks without cross-workspace
/// contention.
pub struct PostgresExecutionSlotStore {
    pool: PgPool,
    clock: Arc<dyn WallClock>,
}

impl PostgresExecutionSlotStore {
    pub async fn with_pool(
        pool: PgPool,
        clock: Arc<dyn WallClock>,
    ) -> Result<Self, SlotStoreError> {
        let bundle = execution_slot_bundle().map_err(unavailable)?;
        awaken_scoped_migration::postgres::PostgresMigrationRunner::with_prefix(
            pool.clone(),
            SLOT_LEDGER_NAMESPACE,
        )
        .map_err(unavailable)?
        .run_bundle(&bundle)
        .await
        .map_err(unavailable)?;
        Ok(Self { pool, clock })
    }

    pub fn with_existing_pool(pool: PgPool, clock: Arc<dyn WallClock>) -> Self {
        Self { pool, clock }
    }

    async fn transact<'a, T, F>(&self, workspace_id: &str, mutate: F) -> Result<T, SlotStoreError>
    where
        F: FnOnce(
            &mut WorkspaceSlotLedger,
            u64,
        ) -> Result<(T, bool, RunIndexMutation<'a>), SlotStoreError>,
    {
        validate_workspace_id(workspace_id)?;
        let mut tx = self.pool.begin().await.map_err(unavailable)?;
        let empty_json = encode_ledger(&WorkspaceSlotLedger::default())?;
        sqlx::query(
            "INSERT INTO execution_slot_ledger (workspace_id, payload_json) \
             VALUES ($1, $2) ON CONFLICT (workspace_id) DO NOTHING",
        )
        .bind(workspace_id)
        .bind(&empty_json)
        .execute(&mut *tx)
        .await
        .map_err(unavailable)?;

        let row = sqlx::query(
            "SELECT payload_json FROM execution_slot_ledger WHERE workspace_id = $1 FOR UPDATE",
        )
        .bind(workspace_id)
        .fetch_one(&mut *tx)
        .await
        .map_err(unavailable)?;
        let raw: String = row.try_get(0).map_err(unavailable)?;
        let mut ledger = decode_ledger(&raw)?;
        let now_ms = self.clock.now_ms();
        let (output, dirty, index_mutation) = mutate(&mut ledger, now_ms)?;
        if dirty {
            let encoded = encode_ledger(&ledger)?;
            sqlx::query(
                "UPDATE execution_slot_ledger SET payload_json = $2 WHERE workspace_id = $1",
            )
            .bind(workspace_id)
            .bind(&encoded)
            .execute(&mut *tx)
            .await
            .map_err(unavailable)?;
        }
        match index_mutation {
            RunIndexMutation::None => {}
            RunIndexMutation::Upsert(run_id) => {
                sqlx::query(
                    "INSERT INTO execution_slot_run_index (run_id, workspace_id) \
                     VALUES ($1, $2) \
                     ON CONFLICT (run_id) DO UPDATE SET workspace_id = EXCLUDED.workspace_id",
                )
                .bind(run_id)
                .bind(workspace_id)
                .execute(&mut *tx)
                .await
                .map_err(unavailable)?;
            }
            RunIndexMutation::Delete(run_id) => {
                sqlx::query("DELETE FROM execution_slot_run_index WHERE run_id = $1")
                    .bind(run_id)
                    .execute(&mut *tx)
                    .await
                    .map_err(unavailable)?;
            }
        }
        tx.commit().await.map_err(unavailable)?;
        Ok(output)
    }
}

#[async_trait]
impl ExecutionSlotStore for PostgresExecutionSlotStore {
    async fn try_acquire(
        &self,
        workspace_id: &str,
        request: &SlotAcquireRequest,
        policy: &WorkspaceCapacityPolicy,
    ) -> Result<SlotAcquireOutcome, SlotStoreError> {
        self.transact(workspace_id, |ledger, now_ms| {
            let before = ledger.clone();
            let outcome = ledger
                .try_acquire(request, policy, now_ms)
                .map_err(SlotStoreError::Invalid)?;
            let dirty = *ledger != before;
            let index_mutation = if outcome.is_granted() {
                RunIndexMutation::Upsert(&request.run_id)
            } else {
                RunIndexMutation::None
            };
            Ok((outcome, dirty, index_mutation))
        })
        .await
    }

    async fn renew(
        &self,
        workspace_id: &str,
        run_id: &str,
        attempt_epoch: Epoch,
        ttl_ms: u64,
    ) -> Result<SlotRenewOutcome, SlotStoreError> {
        self.transact(workspace_id, |ledger, now_ms| {
            let before = ledger.clone();
            let outcome = ledger.renew(run_id, attempt_epoch, ttl_ms, now_ms);
            let dirty = *ledger != before;
            Ok((outcome, dirty, RunIndexMutation::None))
        })
        .await
    }

    async fn release(
        &self,
        workspace_id: &str,
        run_id: &str,
        attempt_epoch: Epoch,
    ) -> Result<bool, SlotStoreError> {
        self.transact(workspace_id, |ledger, _now_ms| {
            let released = ledger.release(run_id, attempt_epoch);
            let index_mutation = if released {
                RunIndexMutation::Delete(run_id)
            } else {
                RunIndexMutation::None
            };
            Ok((released, released, index_mutation))
        })
        .await
    }

    async fn snapshot(&self, workspace_id: &str) -> Result<WorkspaceSlotSnapshot, SlotStoreError> {
        validate_workspace_id(workspace_id)?;
        let existing: Option<String> = sqlx::query_scalar(
            "SELECT payload_json FROM execution_slot_ledger WHERE workspace_id = $1",
        )
        .bind(workspace_id)
        .fetch_optional(&self.pool)
        .await
        .map_err(unavailable)?;
        let ledger = match existing.as_deref() {
            Some(raw) => decode_ledger(raw)?,
            None => WorkspaceSlotLedger::default(),
        };
        Ok(ledger.snapshot(workspace_id, self.clock.now_ms()))
    }

    async fn workspace_for_run(&self, run_id: &str) -> Result<Option<String>, SlotStoreError> {
        if run_id.trim().is_empty() {
            return Ok(None);
        }
        sqlx::query_scalar("SELECT workspace_id FROM execution_slot_run_index WHERE run_id = $1")
            .bind(run_id)
            .fetch_optional(&self.pool)
            .await
            .map_err(unavailable)
    }
}
