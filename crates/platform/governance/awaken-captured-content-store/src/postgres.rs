// @formal surface requirement=store.backends.schema_and_adapter_conformance
// @formal reason: This source implements the repository-controlled store product boundary and is
// @formal reason: classified against its product requirement; this link is not a formal-proof claim.
//! Coordinator Postgres captured-content store (feature `postgres`, ADR-0050 D7): the
//! network-DB sibling of
//! [`SqliteCapturedContentStore`](crate::SqliteCapturedContentStore). Rows are
//! subject-tagged so GDPR erasure is a keyed `DELETE`, a TTL sweep enforces storage
//! limitation, and an Art. 18 `restricted` flag exempts a row from both. Implements
//! [`CaptureSink`] (write) and [`ContentEraser`] (erase) over Coordinator's
//! `coordinator_data_capture` migration scope — the same portable bundle as sqlite.
#![cfg_attr(
    not(test),
    deny(
        clippy::cast_possible_wrap,
        clippy::cast_sign_loss,
        clippy::cast_possible_truncation
    )
)]

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use async_trait::async_trait;
use awaken_data_governance_contract::ContentEraser;
use awaken_runtime_contract::{CaptureError, CaptureSink, ContentKind, DataSubjectId, Purpose};
use sqlx::Row;
use sqlx::postgres::PgPool;

use crate::PgStoreError;
use crate::schema::{COORDINATOR_CAPTURE_PREFIX, coordinator_data_capture_bundle};

const NS: &str = COORDINATOR_CAPTURE_PREFIX;

async fn connect_migrated(url: &str) -> Result<PgPool, PgStoreError> {
    let pool = awaken_sql_storage::postgres_pool_options()
        .connect(url)
        .await
        .map_err(|error| PgStoreError::Connect(error.to_string()))?;
    pool_migrated(pool).await
}

async fn pool_migrated(pool: PgPool) -> Result<PgPool, PgStoreError> {
    let bundle = coordinator_data_capture_bundle()
        .map_err(|error| PgStoreError::Migrate(error.to_string()))?;
    awaken_scoped_migration::postgres::PostgresMigrationRunner::with_prefix(pool.clone(), NS)
        .map_err(|error| PgStoreError::Migrate(error.to_string()))?
        .run_bundle(&bundle)
        .await
        .map_err(|error| PgStoreError::Migrate(error.to_string()))?;
    Ok(pool)
}

/// A Postgres-backed captured-content store.
pub struct PgCapturedContentStore {
    pool: PgPool,
    seq: AtomicU64,
    /// The wall clock capture records and erasure fences are stamped with.
    clock: Arc<dyn awaken_time::WallClock>,
}

impl PgCapturedContentStore {
    /// Connect and apply the Coordinator capture migration under the
    /// `coordinator_data_capture` namespace.
    pub async fn connect(
        url: &str,
        clock: Arc<dyn awaken_time::WallClock>,
    ) -> Result<Self, PgStoreError> {
        Ok(Self {
            pool: connect_migrated(url).await?,
            seq: AtomicU64::new(0),
            clock,
        })
    }

    /// Build from an existing pool: apply the Coordinator capture migration.
    pub async fn with_pool(
        pool: PgPool,
        clock: Arc<dyn awaken_time::WallClock>,
    ) -> Result<Self, PgStoreError> {
        Ok(Self {
            pool: pool_migrated(pool).await?,
            seq: AtomicU64::new(0),
            clock,
        })
    }

    /// Connect to a schema owned by the deployment migration command.
    pub async fn connect_existing(
        url: &str,
        clock: Arc<dyn awaken_time::WallClock>,
    ) -> Result<Self, PgStoreError> {
        let pool = awaken_sql_storage::postgres_pool_options()
            .connect(url)
            .await
            .map_err(|error| PgStoreError::Connect(error.to_string()))?;
        Self::with_existing_pool(pool, clock).await
    }

    /// Verify the existing scoped ledger over the composition-owned pool.
    pub async fn with_existing_pool(
        pool: PgPool,
        clock: Arc<dyn awaken_time::WallClock>,
    ) -> Result<Self, PgStoreError> {
        let bundle = coordinator_data_capture_bundle()
            .map_err(|error| PgStoreError::Schema(error.to_string()))?;
        awaken_scoped_migration::postgres::PostgresMigrationRunner::with_prefix(pool.clone(), NS)
            .map_err(|error| PgStoreError::Schema(error.to_string()))?
            .verify_bundle(&bundle)
            .await
            .map_err(|error| PgStoreError::Schema(error.to_string()))?;
        Ok(Self {
            pool,
            seq: AtomicU64::new(0),
            clock,
        })
    }

    /// Insert a captured item at an explicit time; returns its `cap_…` id.
    pub async fn insert(
        &self,
        subject: &DataSubjectId,
        purpose: Purpose,
        content: &str,
        now: i64,
    ) -> String {
        self.try_insert(subject, purpose, content, now)
            .await
            .expect("insert captured content")
    }

    async fn try_insert(
        &self,
        subject: &DataSubjectId,
        purpose: Purpose,
        content: &str,
        now: i64,
    ) -> Result<String, CaptureError> {
        let n = self.seq.fetch_add(1, Ordering::SeqCst);
        let id = format!("cap_{now}_{n:016}");
        let purpose = serde_json::to_string(&purpose).unwrap_or_default();
        let mut tx = self
            .pool
            .begin()
            .await
            .map_err(|error| CaptureError::Store(error.to_string()))?;
        sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1, 0))")
            .bind(&subject.0)
            .execute(&mut *tx)
            .await
            .map_err(|error| CaptureError::Store(error.to_string()))?;
        let fenced: bool = sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM coordinator_data_capture_fence WHERE subject = $1)",
        )
        .bind(&subject.0)
        .fetch_one(&mut *tx)
        .await
        .map_err(|error| CaptureError::Store(error.to_string()))?;
        if fenced {
            return Err(CaptureError::SubjectErased);
        }
        sqlx::query("INSERT INTO coordinator_data_capture_captured (id, subject, purpose, recorded_at, content, restricted) \
             VALUES ($1, $2, $3, $4, $5, 0)")
        .bind(&id)
        .bind(&subject.0)
        .bind(&purpose)
        .bind(now)
        .bind(content)
        .execute(&mut *tx)
        .await
        .map_err(|error| CaptureError::Store(error.to_string()))?;
        tx.commit()
            .await
            .map_err(|error| CaptureError::Store(error.to_string()))?;
        Ok(id)
    }

    /// Restrict a subject's records (GDPR Art. 18); returns the number restricted.
    #[expect(
        clippy::cast_possible_truncation,
        reason = "a size or count conversion that predates the SQL-adapter cast rule (guard-consolidation R14)"
    )]
    pub async fn restrict(&self, subject: &DataSubjectId) -> usize {
        sqlx::query("UPDATE coordinator_data_capture_captured SET restricted = 1 WHERE subject = $1 AND restricted = 0")
        .bind(&subject.0)
        .execute(&self.pool)
        .await
        .map(|r| r.rows_affected() as usize)
        .unwrap_or(0)
    }

    /// Lift the restriction on a subject's records (Art. 18(3)); returns released.
    #[expect(
        clippy::cast_possible_truncation,
        reason = "a size or count conversion that predates the SQL-adapter cast rule (guard-consolidation R14)"
    )]
    pub async fn release(&self, subject: &DataSubjectId) -> usize {
        sqlx::query("UPDATE coordinator_data_capture_captured SET restricted = 0 WHERE subject = $1 AND restricted = 1")
        .bind(&subject.0)
        .execute(&self.pool)
        .await
        .map(|r| r.rows_affected() as usize)
        .unwrap_or(0)
    }

    /// Remove records older than `ttl_millis` as of `now`; returns count swept.
    /// Restricted (Art. 18) records are exempt.
    #[expect(
        clippy::cast_possible_truncation,
        reason = "a size or count conversion that predates the SQL-adapter cast rule (guard-consolidation R14)"
    )]
    pub async fn sweep_expired(&self, ttl_millis: i64, now: i64) -> usize {
        let cutoff_i128 = i128::from(now) - i128::from(ttl_millis);
        if cutoff_i128 < i128::from(i64::MIN) {
            return 0;
        }
        let cutoff = cutoff_i128.min(i128::from(i64::MAX)) as i64;
        sqlx::query(
            "DELETE FROM coordinator_data_capture_captured WHERE restricted = 0 AND recorded_at <= $1",
        )
        .bind(cutoff)
        .execute(&self.pool)
        .await
        .map(|r| r.rows_affected() as usize)
        .unwrap_or(0)
    }

    /// Current record count.
    #[expect(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        reason = "a size or count conversion that predates the SQL-adapter cast rule (guard-consolidation R14)"
    )]
    pub async fn len(&self) -> usize {
        sqlx::query("SELECT COUNT(*) AS n FROM coordinator_data_capture_captured")
            .fetch_one(&self.pool)
            .await
            .and_then(|row| row.try_get::<i64, _>("n"))
            .map(|n| n as usize)
            .unwrap_or(0)
    }

    /// Whether the capture repository currently contains no records.
    pub async fn is_empty(&self) -> bool {
        self.len().await == 0
    }
}

#[async_trait]
impl CaptureSink for PgCapturedContentStore {
    async fn record(
        &self,
        subject: &DataSubjectId,
        purpose: Purpose,
        _kind: ContentKind,
        content: &str,
    ) -> Result<(), CaptureError> {
        self.try_insert(
            subject,
            purpose,
            content,
            self.clock.now().as_epoch_ms_i64(),
        )
        .await?;
        Ok(())
    }
}

#[async_trait]
impl ContentEraser for PgCapturedContentStore {
    #[expect(
        clippy::cast_possible_truncation,
        clippy::cast_possible_wrap,
        reason = "a size or count conversion that predates the SQL-adapter cast rule (guard-consolidation R14)"
    )]
    async fn erase_subject(
        &self,
        subject: &DataSubjectId,
    ) -> Result<usize, awaken_data_governance_contract::ErasureError> {
        // Restricted (Art. 18) rows survive erasure until released. A DELETE that
        // errors is surfaced (fail-closed) rather than swallowed to a `0` count.
        let mut tx =
            self.pool.begin().await.map_err(|error| {
                awaken_data_governance_contract::ErasureError(error.to_string())
            })?;
        sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1, 0))")
            .bind(&subject.0)
            .execute(&mut *tx)
            .await
            .map_err(|error| awaken_data_governance_contract::ErasureError(error.to_string()))?;
        let previous: i64 = sqlx::query_scalar(
            "SELECT records_removed FROM coordinator_data_capture_fence WHERE subject = $1",
        )
        .bind(&subject.0)
        .fetch_optional(&mut *tx)
        .await
        .map_err(|error| awaken_data_governance_contract::ErasureError(error.to_string()))?
        .unwrap_or(0);
        let removed = sqlx::query(
            "DELETE FROM coordinator_data_capture_captured WHERE subject = $1 AND restricted = 0",
        )
        .bind(&subject.0)
        .execute(&mut *tx)
        .await
        .map(|r| r.rows_affected() as usize)
        .map_err(|e| awaken_data_governance_contract::ErasureError(e.to_string()))?;
        let receipt = previous.checked_add(removed as i64).ok_or_else(|| {
            awaken_data_governance_contract::ErasureError("erasure receipt overflow".into())
        })?;
        sqlx::query("INSERT INTO coordinator_data_capture_fence (subject, erased_at, records_removed) VALUES ($1, $2, $3) \
             ON CONFLICT(subject) DO UPDATE SET records_removed = excluded.records_removed")
        .bind(&subject.0)
        .bind(self.clock.now().as_epoch_ms_i64())
        .bind(receipt)
        .execute(&mut *tx)
        .await
        .map_err(|error| awaken_data_governance_contract::ErasureError(error.to_string()))?;
        tx.commit()
            .await
            .map_err(|error| awaken_data_governance_contract::ErasureError(error.to_string()))?;
        usize::try_from(receipt).map_err(|error| {
            awaken_data_governance_contract::ErasureError(format!(
                "invalid erasure receipt: {error}"
            ))
        })
    }
}
