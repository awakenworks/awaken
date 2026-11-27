// @formal entrypoint work.exact_boundary_reclaim
// @formal entrypoint work.lease_authority_snapshot_and_owner_mutations_are_atomic
// @formal entrypoint work.terminal_lease_clear
//! Portable work-queue schema, row codec, and lease-time normalization shared
//! by the SQLite and PostgreSQL adapters.

use std::collections::BTreeMap;

use awaken_executable_environment_contract::{
    WorkItem, WorkPayload, WorkState, next_heartbeat_receipt,
};
use awaken_scoped_migration::sqlite::SqliteMigrationRunner;
use awaken_scoped_migration::{Migration, MigrationBundle, MigrationError};
use awaken_sqlite_pool::EmbeddedPool;
use sqlx::postgres::PgPool;
use sqlx::sqlite::SqliteRow;

pub(super) const HEARTBEAT_TTL_SECONDS: u64 = 60;
pub(super) const NS: &str = "work_queue";
pub(super) const BUNDLE_ID: &str = "awaken.work_queue";
const CONVERGED_BUNDLE_ID: &str = "awaken.work_queue.converged";
const LEGACY_V1_CHECKSUM: &str = "e3ce97e39ea1c9e5b34a851c47ce237c4168778f8665342a116bde35f364c2f0";
const PUBLISHED_LEGACY_MIGRATION_COUNT: usize = 5;

/// Published Work history selected by the stored first receipt.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PublishedWorkStream {
    Current,
    Legacy,
}

/// Current Work history used by fresh and current-lineage databases.
pub fn work_bundle() -> Result<MigrationBundle, MigrationError> {
    MigrationBundle::new(
        BUNDLE_ID,
        vec![
            Migration::new(
                1,
                "current self-hosted work queue authority",
                "CREATE TABLE {prefix}_item (\
             work_id             TEXT PRIMARY KEY, \
             seq                 BIGINT NOT NULL CHECK (seq >= 0), \
             environment_id      TEXT NOT NULL CHECK (length(environment_id) > 0), \
             data_type           TEXT NOT NULL CHECK (data_type IN ('healthcheck', 'session')), \
             data_id             TEXT NOT NULL CHECK (length(data_id) > 0), \
             metadata_json       TEXT NOT NULL, \
             state               TEXT NOT NULL CHECK (state IN ('queued', 'starting', 'active', 'stopping', 'stopped')), \
             acknowledged_at     TEXT, \
             latest_heartbeat_at TEXT, \
             started_at          TEXT, \
             stop_requested_at   TEXT, \
             stopped_at          TEXT, \
             lease_owner         TEXT, \
             lease_epoch         BIGINT NOT NULL DEFAULT 0 CHECK (lease_epoch >= 0), \
             lease_expires_ms    BIGINT CHECK (lease_expires_ms IS NULL OR lease_expires_ms >= 0), \
             lease_refreshed_ms  BIGINT CHECK (lease_refreshed_ms IS NULL OR lease_refreshed_ms >= 0), \
             session_token_sha256 TEXT); \
             CREATE UNIQUE INDEX {prefix}_session_projection_unique \
             ON {prefix}_item (environment_id, data_type, data_id)",
            )?,
            observation_column(2)?,
            acknowledgement_column(3)?,
            stop_receipt_columns(4)?,
            preparation_hold_column(5)?,
        ],
    )
}

/// The durable acceptance instant, added to both published streams.
///
/// Rows written before this column existed never recorded when they were
/// accepted, so there is no earlier fact to recover. The migration writes the
/// only real one it has — the instant the column was added on this install —
/// instead of a constant that would claim every install accepted its Work on
/// the same day. New rows are stamped by the queue's injected clock inside the
/// enqueue transaction, and the database-side default is dropped where the
/// dialect allows it so a future insert cannot acquire a time by omission.
fn observation_column(version: i64) -> Result<Migration, MigrationError> {
    Migration::per_dialect(
        version,
        "record when the queue accepted each Work item",
        "ALTER TABLE {prefix}_item ADD COLUMN created_at TEXT NOT NULL \
         DEFAULT to_char(now() AT TIME ZONE 'UTC', 'YYYY-MM-DD\"T\"HH24:MI:SS.MS\"Z\"'); \
         ALTER TABLE {prefix}_item ALTER COLUMN created_at DROP DEFAULT",
        "ALTER TABLE {prefix}_item ADD COLUMN created_at TEXT NOT NULL DEFAULT ''; \
         UPDATE {prefix}_item SET created_at = strftime('%Y-%m-%dT%H:%M:%fZ', 'now') \
         WHERE created_at = ''",
    )
}

// Both published histories own the item table. Append the same receipt field
// to each history without changing either history's published checksums. NULL
// deliberately does not infer the authoring epoch of an old acknowledgement.
fn acknowledgement_column(version: i64) -> Result<Migration, MigrationError> {
    Migration::new(
        version,
        "bind acknowledgement receipts to their granted lease generation",
        "ALTER TABLE {prefix}_item ADD COLUMN ack_lease_epoch BIGINT \
         CHECK (ack_lease_epoch IS NULL OR ack_lease_epoch > 0)",
    )
}

fn stop_receipt_columns(version: i64) -> Result<Migration, MigrationError> {
    Migration::new(
        version,
        "retain the original stopped lease subject after releasing authority",
        "ALTER TABLE {prefix}_item ADD COLUMN stop_lease_owner TEXT; \
         ALTER TABLE {prefix}_item ADD COLUMN stop_lease_epoch BIGINT \
         CHECK ((stop_lease_owner IS NULL AND stop_lease_epoch IS NULL) OR \
                (stop_lease_owner IS NOT NULL AND stop_lease_epoch IS NOT NULL AND stop_lease_epoch > 0))",
    )
}

// The epoch a Run-free preparation's claim was granted (ADR-0106), appended to
// both published histories like the receipt fields above. It authorizes that
// preparation's hand-back only while it equals the current lease epoch; a Run
// acquiring the Work clears it. NULL on existing rows: no preparation holds them.
fn preparation_hold_column(version: i64) -> Result<Migration, MigrationError> {
    Migration::new(
        version,
        "record which lease epoch a Run-free preparation's claim holds",
        "ALTER TABLE {prefix}_item ADD COLUMN preparation_lease_epoch BIGINT \
         CHECK (preparation_lease_epoch IS NULL OR preparation_lease_epoch > 0)",
    )
}

fn legacy_work_bundle() -> Result<MigrationBundle, MigrationError> {
    const SQLITE_UPGRADE: &str = "ALTER TABLE {prefix}_item RENAME TO {prefix}_item_legacy; \
        CREATE TABLE {prefix}_item (\
            work_id TEXT PRIMARY KEY, \
            seq BIGINT NOT NULL CHECK (seq >= 0), \
            environment_id TEXT NOT NULL CHECK (length(environment_id) > 0), \
            data_type TEXT NOT NULL CHECK (data_type IN ('healthcheck', 'session')), \
            data_id TEXT NOT NULL CHECK (length(data_id) > 0), \
            metadata_json TEXT NOT NULL, \
            state TEXT NOT NULL CHECK (state IN ('queued', 'starting', 'active', 'stopping', 'stopped')), \
            acknowledged_at TEXT, latest_heartbeat_at TEXT, started_at TEXT, \
            stop_requested_at TEXT, stopped_at TEXT, lease_owner TEXT, \
            lease_epoch BIGINT NOT NULL DEFAULT 0 CHECK (lease_epoch >= 0), \
            lease_expires_ms BIGINT CHECK (lease_expires_ms IS NULL OR lease_expires_ms >= 0), \
            lease_refreshed_ms BIGINT CHECK (lease_refreshed_ms IS NULL OR lease_refreshed_ms >= 0), \
            session_token_sha256 TEXT); \
        INSERT INTO {prefix}_item SELECT * FROM {prefix}_item_legacy; \
        DROP TABLE {prefix}_item_legacy; \
        CREATE UNIQUE INDEX {prefix}_session_projection_unique \
            ON {prefix}_item (environment_id, data_type, data_id)";
    const POSTGRES_UPGRADE: &str = "ALTER TABLE {prefix}_item \
        ADD CONSTRAINT {prefix}_seq_nonnegative CHECK (seq >= 0), \
        ADD CONSTRAINT {prefix}_environment_nonempty CHECK (length(environment_id) > 0), \
        ADD CONSTRAINT {prefix}_data_type_known CHECK (data_type IN ('healthcheck', 'session')), \
        ADD CONSTRAINT {prefix}_data_id_nonempty CHECK (length(data_id) > 0), \
        ADD CONSTRAINT {prefix}_state_known CHECK (state IN ('queued', 'starting', 'active', 'stopping', 'stopped')), \
        ADD CONSTRAINT {prefix}_lease_epoch_nonnegative CHECK (lease_epoch >= 0), \
        ADD CONSTRAINT {prefix}_lease_expiry_nonnegative CHECK (lease_expires_ms IS NULL OR lease_expires_ms >= 0), \
        ADD CONSTRAINT {prefix}_lease_refresh_nonnegative CHECK (lease_refreshed_ms IS NULL OR lease_refreshed_ms >= 0)";
    let published = [
        (
            1,
            "self-hosted environment work queue: one row per work item",
            include_str!("migrations/expanded/V0001__work_item.sql").trim(),
            LEGACY_V1_CHECKSUM,
        ),
        (
            2,
            "persist work ownership, fencing epoch, and lease expiry",
            include_str!("migrations/expanded/V0002__lease_authority.sql").trim(),
            "1e673b1593b8f9ce63218217f78525068aaa515f7838faef9e1da8a810fe7a0f",
        ),
        (
            3,
            "persist the lease refresh clock independently of its requested ttl",
            include_str!("migrations/expanded/V0003__lease_refresh.sql").trim(),
            "9cc9aad143bd7734d4850fbdf72d02f2a5c875c9e068e6be5ee5a26372e8e325",
        ),
        (
            4,
            "one canonical work projection per Environment Session",
            include_str!("migrations/expanded/V0004__session_projection.sql").trim(),
            "e05e2a3dbf6e85329519de8271091d6770a5576a30f6a5631d94b252f6125c4b",
        ),
        (
            5,
            "bind a digest-only per-Session bearer to the current Work lease",
            include_str!("migrations/expanded/V0005__session_token.sql").trim(),
            "8dab9735b5dcd55c9cc6adbfc55522d66d813b18bdd3cdcf434c33792480c37e",
        ),
    ];
    assert_eq!(published.len(), PUBLISHED_LEGACY_MIGRATION_COUNT);
    let mut migrations = published
        .into_iter()
        .map(|(version, description, sql, checksum)| {
            Migration::published_legacy(version, description, sql, checksum)
        })
        .collect::<Result<Vec<_>, _>>()?;
    migrations.push(Migration::per_dialect(
        6,
        "converge the published Work queue into one constrained authority",
        POSTGRES_UPGRADE,
        SQLITE_UPGRADE,
    )?);
    migrations.push(observation_column(7)?);
    migrations.push(acknowledgement_column(8)?);
    migrations.push(stop_receipt_columns(9)?);
    migrations.push(preparation_hold_column(10)?);
    MigrationBundle::new(BUNDLE_ID, migrations)
}

/// Return the same immutable history used by PostgreSQL startup and migration.
pub fn selected_work_bundle(
    v1_checksum: Option<&str>,
) -> Result<(PublishedWorkStream, MigrationBundle), MigrationError> {
    if v1_checksum == Some(LEGACY_V1_CHECKSUM) {
        Ok((PublishedWorkStream::Legacy, legacy_work_bundle()?))
    } else {
        Ok((PublishedWorkStream::Current, work_bundle()?))
    }
}

pub(super) fn converged_work_bundle() -> Result<MigrationBundle, MigrationError> {
    MigrationBundle::new(
        CONVERGED_BUNDLE_ID,
        vec![
            Migration::new(
                1,
                "seal the converged Work queue migration history",
                "SELECT 1",
            )?,
            Migration::new(
                2,
                "retain exact Environment registration revision and queue operation",
                "CREATE TABLE {prefix}_environment_revision (\
                 environment_id TEXT PRIMARY KEY CHECK (length(environment_id) > 0), \
                 revision TEXT NOT NULL CHECK (length(revision) > 0), \
                 operation TEXT NOT NULL CHECK (operation IN ('register_healthcheck','register_cloud','withdraw')))",
            )?,
            // This stream creates only its own authority. A fresh generation
            // fences legacy numeric ids, including already-deleted history.
            // FIFO admission relative to old rows belongs to the queue transaction.
            Migration::per_dialect(
                3,
                "persist Work identity generation and allocation high-water mark",
                "CREATE TABLE {prefix}_identity_allocator (singleton INTEGER PRIMARY KEY CHECK (singleton = 1), generation_id TEXT NOT NULL CHECK (length(generation_id) = 32), next_sequence BIGINT NOT NULL CHECK (next_sequence >= 0)); INSERT INTO {prefix}_identity_allocator (singleton, generation_id, next_sequence) VALUES (1, replace(gen_random_uuid()::text, '-', ''), 0)",
                "CREATE TABLE {prefix}_identity_allocator (singleton INTEGER PRIMARY KEY CHECK (singleton = 1), generation_id TEXT NOT NULL CHECK (length(generation_id) = 32), next_sequence BIGINT NOT NULL CHECK (next_sequence >= 0)); INSERT INTO {prefix}_identity_allocator (singleton, generation_id, next_sequence) VALUES (1, lower(hex(randomblob(16))), 0)",
            )?,
        ],
    )
}

pub(super) async fn apply_sqlite_migrations(pool: &EmbeddedPool) -> Result<(), String> {
    let ledger_exists: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name=?1)",
    )
    .bind(format!("{NS}_schema_migrations"))
    .fetch_one(pool)
    .await
    .map_err(|error| error.to_string())?;
    let v1_checksum: Option<String> = if ledger_exists {
        sqlx::query_scalar(
            "SELECT checksum FROM work_queue_schema_migrations WHERE bundle_id=?1 AND version=1",
        )
        .bind(BUNDLE_ID)
        .fetch_optional(pool)
        .await
        .map_err(|error| error.to_string())?
    } else {
        None
    };
    let (_, published) =
        selected_work_bundle(v1_checksum.as_deref()).map_err(|error| error.to_string())?;
    let converged = converged_work_bundle().map_err(|error| error.to_string())?;
    let runner = SqliteMigrationRunner::with_prefix(pool.sqlx().clone(), NS)
        .map_err(|error| error.to_string())?;
    awaken_sqlite_pool::held(runner.run_bundle(&published))
        .await
        .map_err(|error| error.to_string())?;
    awaken_sqlite_pool::held(runner.run_bundle(&converged))
        .await
        .map_err(|error| error.to_string())?;
    crate::identity::verify_sqlite(pool).await
}

async fn selected_postgres_bundles(
    pool: &PgPool,
) -> Result<(MigrationBundle, MigrationBundle), String> {
    let ledger: Option<String> = sqlx::query_scalar("SELECT to_regclass($1)::text")
        .bind(format!("{NS}_schema_migrations"))
        .fetch_one(pool)
        .await
        .map_err(|error| error.to_string())?;
    let v1_checksum: Option<String> = if ledger.is_some() {
        sqlx::query_scalar(
            "SELECT checksum FROM work_queue_schema_migrations WHERE bundle_id=$1 AND version=1",
        )
        .bind(BUNDLE_ID)
        .fetch_optional(pool)
        .await
        .map_err(|error| error.to_string())?
    } else {
        None
    };
    postgres_bundles(v1_checksum.as_deref()).map_err(|error| error.to_string())
}

pub(super) fn postgres_bundles(
    v1_checksum: Option<&str>,
) -> Result<(MigrationBundle, MigrationBundle), MigrationError> {
    Ok((
        selected_work_bundle(v1_checksum)?.1,
        converged_work_bundle()?,
    ))
}

pub(super) async fn apply_postgres_migrations(pool: &PgPool) -> Result<(), String> {
    let (published, converged) = selected_postgres_bundles(pool).await?;
    let runner =
        awaken_scoped_migration::postgres::PostgresMigrationRunner::with_prefix(pool.clone(), NS)
            .map_err(|error| error.to_string())?;
    runner
        .run_bundle(&published)
        .await
        .map_err(|error| error.to_string())?;
    runner
        .run_bundle(&converged)
        .await
        .map_err(|error| error.to_string())?;
    crate::identity::verify_postgres(pool).await
}

pub(super) async fn verify_postgres_migrations(pool: &PgPool) -> Result<(), String> {
    let (published, converged) = selected_postgres_bundles(pool).await?;
    let runner =
        awaken_scoped_migration::postgres::PostgresMigrationRunner::with_prefix(pool.clone(), NS)
            .map_err(|error| error.to_string())?;
    runner
        .verify_bundle(&published)
        .await
        .map_err(|error| error.to_string())?;
    runner
        .verify_bundle(&converged)
        .await
        .map_err(|error| error.to_string())?;
    crate::identity::verify_postgres(pool).await
}

fn state_from_wire(state: &str) -> Result<WorkState, String> {
    WorkState::from_wire(state).ok_or_else(|| format!("unknown persisted work state `{state}`"))
}

fn data_of(data_type: &str, data_id: String) -> Result<WorkPayload, String> {
    match data_type {
        "healthcheck" => Ok(WorkPayload::HealthCheck { id: data_id }),
        "session" => Ok(WorkPayload::Session { id: data_id }),
        _ => Err(format!("unknown persisted work payload type `{data_type}`")),
    }
}

pub(super) const COLS: &str = "work_id, environment_id, data_type, data_id, metadata_json, state, \
     acknowledged_at, latest_heartbeat_at, started_at, stop_requested_at, stopped_at, created_at";

pub(super) fn metadata_str(metadata: &BTreeMap<String, String>) -> String {
    serde_json::to_string(metadata).expect("work metadata serializes")
}

pub(super) fn db_millis(now_ms: u64) -> i64 {
    i64::try_from(now_ms).unwrap_or(i64::MAX)
}

/// Shared refresh-age cutoff for both durable claim adapters. An absent age
/// or an age older than the clock's origin cannot select a refreshed lease.
pub(super) fn reclaim_cutoff(now_ms: u64, age_ms: Option<u64>) -> Option<i64> {
    age_ms
        .and_then(|age| now_ms.checked_sub(age))
        .map(db_millis)
}

pub(super) fn effective_ttl_seconds(desired: Option<u64>) -> u64 {
    desired.unwrap_or(HEARTBEAT_TTL_SECONDS).max(1)
}

pub(super) fn lease_expiry(now_ms: u64, ttl_seconds: u64) -> i64 {
    db_millis(now_ms.saturating_add(ttl_seconds.saturating_mul(1000)))
}

/// Produce the monotonic RFC-3339 compare token returned by the Managed API.
pub(crate) fn heartbeat_at(now_ms: u64, previous: Option<&str>) -> String {
    next_heartbeat_receipt(now_ms, previous)
}

pub(super) fn ack_next_state(current: &WorkItem) -> &'static str {
    current.state.after_ack().as_str()
}

#[allow(clippy::too_many_arguments)]
pub(super) fn build_item(
    id: String,
    environment_id: String,
    data_type: &str,
    data_id: String,
    metadata_json: &str,
    state: &str,
    acknowledged_at: Option<String>,
    latest_heartbeat_at: Option<String>,
    started_at: Option<String>,
    stop_requested_at: Option<String>,
    stopped_at: Option<String>,
    created_at: String,
) -> Result<WorkItem, String> {
    let metadata = serde_json::from_str(metadata_json)
        .map_err(|error| format!("invalid persisted work metadata: {error}"))?;
    Ok(WorkItem {
        id,
        environment_id,
        data: data_of(data_type, data_id)?,
        metadata,
        state: state_from_wire(state)?,
        created_at,
        acknowledged_at,
        latest_heartbeat_at,
        started_at,
        stop_requested_at,
        stopped_at,
    })
}

pub(super) fn row_to_item(row: &SqliteRow) -> Result<WorkItem, sqlx::Error> {
    use sqlx::Row;
    let metadata_json: String = row.try_get(4)?;
    build_item(
        row.try_get(0)?,
        row.try_get(1)?,
        &row.try_get::<String, _>(2)?,
        row.try_get(3)?,
        &metadata_json,
        &row.try_get::<String, _>(5)?,
        row.try_get(6)?,
        row.try_get(7)?,
        row.try_get(8)?,
        row.try_get(9)?,
        row.try_get(10)?,
        row.try_get(11)?,
    )
    .map_err(|error| {
        sqlx::Error::Decode(Box::new(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            error,
        )))
    })
}

#[cfg(any(test, kani))]
mod clock_proofs {
    use super::*;

    fn check_ttl_selection(now: u64, ttl: u64, requested: bool) {
        // Causes: requested/default TTL, zero TTL, full-width time against the
        // signed database ceiling. D1 absent request => 60 seconds; D2
        // explicit zero => one second; D3 positive request => unchanged.
        // D4/D5 for a bare reading: below i64::MAX exact, above clamped.
        let ceiling = i64::MAX as u128;
        let expected_ttl = if requested {
            if ttl == 0 { 1 } else { ttl }
        } else {
            60
        };
        assert_eq!(
            effective_ttl_seconds(requested.then_some(ttl)),
            expected_ttl
        );
        assert_eq!(db_millis(now) as u128, u128::from(now).min(ceiling));
    }

    fn check_lease_expiry(now: u64, ttl: u64) {
        // Causes: full-width time and TTL, multiplication/addition overflow,
        // and the signed database ceiling. D4 exact deadline below i64::MAX;
        // D5 larger mathematical result => i64::MAX, never wrap or go
        // negative. A u128 sum/product is independent of production
        // saturation and conversion. Zero TTL is one of the `u64` values.
        let ceiling = i64::MAX as u128;
        let exact = u128::from(now) + u128::from(ttl) * 1000;
        assert_eq!(lease_expiry(now, ttl) as u128, exact.min(ceiling));
    }

    /// The composed deadline every claim and heartbeat persists: the selected
    /// TTL through `lease_expiry`. The Kani harnesses prove the two halves
    /// separately; the composition is an instance of
    /// [`check_lease_expiry`], which holds for every `u64` TTL.
    #[cfg(test)]
    fn check_deadline(now: u64, ttl: u64, requested: bool) {
        check_ttl_selection(now, ttl, requested);
        check_lease_expiry(now, ttl);
        check_lease_expiry(now, effective_ttl_seconds(requested.then_some(ttl)));
    }

    fn check_cutoff(now: u64, age: Option<u64>) {
        // C1 age absent => no age-based reclaim; C2 age > now => none, without
        // unsigned underflow; C3 age <= now => exact difference, capped only
        // at the database ceiling. Equality is included: age == now => Some(0),
        // distinct from None, so a lease refreshed at zero is eligible.
        // Signed i128 subtraction owns the oracle, not checked_sub/db_millis.
        let expected = age.and_then(|age| {
            let difference = i128::from(now) - i128::from(age);
            (difference >= 0).then(|| difference.min(i128::from(i64::MAX)) as i64)
        });
        assert_eq!(reclaim_cutoff(now, age), expected);
    }

    #[cfg(kani)]
    /// @obligation work.exact_boundary_reclaim
    #[kani::proof]
    fn work_lease_ttl_selection_is_exact() {
        check_ttl_selection(kani::any(), kani::any(), kani::any());
    }

    /// `lease_expiry` is exact below the signed ceiling and clamps above it,
    /// for every `u64` time and TTL. The deadline a claim persists is
    /// `lease_expiry(now, effective_ttl_seconds(..))`; its selected TTL is one
    /// `u64`, so that composition is an instance of this proof (with
    /// `work_lease_ttl_selection_is_exact` fixing which TTL is selected) and
    /// needs no second `lease_expiry` evaluation here.
    #[cfg(kani)]
    /// @obligation work.exact_boundary_reclaim
    /// @kani tier=nightly
    #[kani::proof]
    fn work_lease_deadlines_clamp_without_wrapping() {
        let now: u64 = kani::any();
        let ttl: u64 = kani::any();
        check_lease_expiry(now, ttl);
        let exact = u128::from(now) + u128::from(ttl) * 1000;
        kani::cover!(exact < i64::MAX as u128, "D4 an exact deadline");
        kani::cover!(exact > i64::MAX as u128, "D5 a clamped deadline");
    }

    #[cfg(kani)]
    /// @obligation work.exact_boundary_reclaim
    #[kani::proof]
    fn work_reclaim_cutoff_is_exact_and_underflow_free() {
        check_cutoff(kani::any(), kani::any());
    }

    #[test]
    fn lease_deadline_boundary_table() {
        // D1-D5 boundary-value cross-product: both sides of the signed ceiling,
        // seconds-to-ms multiplication ceiling and unsigned addition ceiling.
        let ceiling = i64::MAX as u64;
        let values = [
            0,
            1,
            59,
            60,
            61,
            999,
            1000,
            ceiling / 1000,
            ceiling / 1000 + 1,
            ceiling - 1,
            ceiling,
            ceiling + 1,
            u64::MAX / 1000,
            u64::MAX / 1000 + 1,
            u64::MAX - 1,
            u64::MAX,
        ];
        for now in values {
            for ttl in values {
                for requested in [false, true] {
                    check_deadline(now, ttl, requested);
                }
            }
        }
    }

    #[test]
    fn reclaim_cutoff_boundary_table() {
        // C1-C3 cross-product includes absent, zero, equality, one-before/after,
        // signed saturation and u64::MAX. All C1-C3 effects are observable.
        let ceiling = i64::MAX as u64;
        let values = [
            0,
            1,
            2,
            ceiling - 1,
            ceiling,
            ceiling + 1,
            u64::MAX - 1,
            u64::MAX,
        ];
        for now in values {
            check_cutoff(now, None);
            for age in values {
                check_cutoff(now, Some(age));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use awaken_scoped_migration::{Dialect, MigrationBundle, MigrationError, plan};
    use awaken_sqlite_pool::EmbeddedSqlite;

    use super::*;

    fn legacy_v3() -> MigrationBundle {
        let legacy = legacy_work_bundle().expect("legacy bundle");
        MigrationBundle::new(BUNDLE_ID, legacy.migrations()[..3].to_vec())
            .expect("published V1..V3")
    }

    #[test]
    fn published_work_histories_select_exactly_and_converge_once() {
        // Causes: H1 no ledger; H2 current V1; H3 published legacy V1; H4
        // unknown V1. Effects: E1 current bundle; E2 legacy V1..V6; E3 exact
        // checksum rejection; E4 one shared future append stream.
        // Rules: H1|H2=>E1+E4; H3=>E2+E4; H4=>E3.
        let current = work_bundle().expect("current");
        let current_checksum = current.migrations()[0].checksum_for(Dialect::Sqlite);
        assert_eq!(
            selected_work_bundle(None).expect("H1").0,
            PublishedWorkStream::Current,
            "H1"
        );
        assert_eq!(
            selected_work_bundle(Some(&current_checksum)).expect("H2").0,
            PublishedWorkStream::Current,
            "H2"
        );
        let (stream, legacy) = selected_work_bundle(Some(LEGACY_V1_CHECKSUM)).expect("H3");
        assert_eq!(stream, PublishedWorkStream::Legacy, "H3");
        assert_eq!(legacy.migrations().last().unwrap().version(), 10, "E2");
        assert_eq!(
            legacy.migrations()[0].checksum_for(Dialect::Sqlite),
            LEGACY_V1_CHECKSUM,
            "published production receipt"
        );
        let unknown = BTreeMap::from([(1, "f".repeat(64))]);
        assert!(matches!(
            plan(
                &selected_work_bundle(Some(&"f".repeat(64)))
                    .expect("H4 selection")
                    .1,
                &unknown,
                Dialect::Sqlite,
            ),
            Err(MigrationError::ChecksumMismatch { version: 1, .. })
        ));
        awaken_scoped_migration::lint(std::slice::from_ref(&converged_work_bundle().expect("E4")))
            .expect("E4");
    }

    #[tokio::test]
    async fn sqlite_published_v3_converges_rows_and_constraints_atomically() {
        // Causes: M1 exact published V3; M2 duplicate Session projection; M3
        // valid durable fields. Effects: E1 earliest projection retained; E2
        // V6 and convergence receipts; E3 current CHECK constraints reject bad
        // writes. Rule W1=M1+M2+M3=>E1+E2+E3.
        let pool = EmbeddedSqlite::memory().open().await.expect("sqlite");
        let runner = SqliteMigrationRunner::with_prefix(pool.sqlx().clone(), NS).expect("runner");
        runner.run_bundle(&legacy_v3()).await.expect("M1");
        for (id, seq) in [("oldest", 0_i64), ("duplicate", 1_i64)] {
            sqlx::query(
                "INSERT INTO work_queue_item \
                 (work_id,seq,environment_id,data_type,data_id,metadata_json,state) \
                 VALUES (?1,?2,'env','session','session-a','{}','queued')",
            )
            .bind(id)
            .bind(seq)
            .execute(&pool)
            .await
            .expect("M2 seed");
        }
        let legacy = selected_work_bundle(Some(LEGACY_V1_CHECKSUM))
            .expect("legacy")
            .1;
        runner.run_bundle(&legacy).await.expect("V6");
        runner
            .run_bundle(&converged_work_bundle().expect("converged"))
            .await
            .expect("convergence");
        assert_eq!(
            sqlx::query_scalar::<_, String>("SELECT work_id FROM work_queue_item")
                .fetch_one(&pool)
                .await
                .unwrap(),
            "oldest",
            "E1"
        );
        assert_eq!(
            sqlx::query_scalar::<_, i64>(
                "SELECT COUNT(*) FROM work_queue_schema_migrations \
                 WHERE (bundle_id=?1 AND version=6) OR bundle_id=?2",
            )
            .bind(BUNDLE_ID)
            .bind(CONVERGED_BUNDLE_ID)
            .fetch_one(&pool)
            .await
            .unwrap(),
            4,
            "E2"
        );
        assert!(
            sqlx::query(
                "INSERT INTO work_queue_item \
                 (work_id,seq,environment_id,data_type,data_id,metadata_json,state,lease_epoch) \
                 VALUES ('bad',-1,'env','session','bad','{}','queued',0)",
            )
            .execute(&pool)
            .await
            .is_err(),
            "E3"
        );
    }

    #[tokio::test]
    async fn sqlite_invalid_legacy_row_keeps_the_v6_cutover_uncommitted() {
        // Causes: F1 exact legacy V3; F2 a negative durable sequence. Effects:
        // E1 V6 rejects; E2 the row and pre-cutover table remain readable; E3
        // no convergence receipt. Rule W2=F1+F2=>E1+E2+E3.
        let pool = EmbeddedSqlite::memory().open().await.expect("sqlite");
        let runner = SqliteMigrationRunner::with_prefix(pool.sqlx().clone(), NS).expect("runner");
        runner.run_bundle(&legacy_v3()).await.expect("F1");
        sqlx::query(
            "INSERT INTO work_queue_item \
             (work_id,seq,environment_id,data_type,data_id,metadata_json,state) \
             VALUES ('bad',-1,'env','session','bad','{}','queued')",
        )
        .execute(&pool)
        .await
        .expect("F2");
        let legacy = legacy_work_bundle().expect("legacy");
        assert!(runner.run_bundle(&legacy).await.is_err(), "E1");
        assert_eq!(
            sqlx::query_scalar::<_, i64>("SELECT seq FROM work_queue_item WHERE work_id='bad'")
                .fetch_one(&pool)
                .await
                .unwrap(),
            -1,
            "E2"
        );
        assert_eq!(
            sqlx::query_scalar::<_, i64>(
                "SELECT COUNT(*) FROM work_queue_schema_migrations \
                 WHERE bundle_id=?1 AND version=6",
            )
            .bind(BUNDLE_ID)
            .fetch_one(&pool)
            .await
            .unwrap(),
            0,
            "E3"
        );
    }

    #[tokio::test]
    async fn postgres_published_v3_converges_with_the_same_domain_effects() {
        use sqlx::Executor;
        use sqlx::postgres::PgPoolOptions;

        // Same W1 causes/effects as SQLite: exact V3 + duplicate valid Session
        // projections => earliest row, V6+convergence, and enforced constraints.
        // Backend DDL differs; the Work identity and terminal effects do not.
        let Some(url) = awaken_reliability_testkit::postgres_fixture_url() else {
            return;
        };
        let admin = awaken_reliability_testkit::postgres_fixture_pool(&url).await;
        admin
            .execute("DROP SCHEMA IF EXISTS t_work_queue_migration CASCADE")
            .await
            .expect("drop test schema");
        admin
            .execute("CREATE SCHEMA t_work_queue_migration")
            .await
            .expect("create test schema");
        admin.close().await;
        let pool = PgPoolOptions::new()
            .after_connect(|connection, _| {
                Box::pin(async move {
                    connection
                        .execute("SET search_path=t_work_queue_migration")
                        .await?;
                    Ok(())
                })
            })
            .connect(&url)
            .await
            .expect("test schema pool");
        let runner = awaken_scoped_migration::postgres::PostgresMigrationRunner::with_prefix(
            pool.clone(),
            NS,
        )
        .expect("runner");
        runner.run_bundle(&legacy_v3()).await.expect("published V3");
        for (id, seq) in [("oldest", 0_i64), ("duplicate", 1_i64)] {
            sqlx::query(
                "INSERT INTO work_queue_item \
                 (work_id,seq,environment_id,data_type,data_id,metadata_json,state) \
                 VALUES ($1,$2,'env','session','session-a','{}','queued')",
            )
            .bind(id)
            .bind(seq)
            .execute(&pool)
            .await
            .expect("legacy row");
        }
        runner
            .run_bundle(&legacy_work_bundle().expect("legacy"))
            .await
            .expect("V6");
        runner
            .run_bundle(&converged_work_bundle().expect("converged"))
            .await
            .expect("convergence");
        assert_eq!(
            sqlx::query_scalar::<_, String>("SELECT work_id FROM work_queue_item")
                .fetch_one(&pool)
                .await
                .unwrap(),
            "oldest",
            "W1/E1"
        );
        assert!(
            sqlx::query(
                "INSERT INTO work_queue_item \
                 (work_id,seq,environment_id,data_type,data_id,metadata_json,state,lease_epoch) \
                 VALUES ('bad',-1,'env','session','bad','{}','queued',0)",
            )
            .execute(&pool)
            .await
            .is_err(),
            "W1/E3"
        );
        pool.close().await;
    }
    #[tokio::test]
    async fn sqlite_both_published_histories_append_empty_registration_watermarks() {
        for legacy in [false, true] {
            let pool = EmbeddedSqlite::memory().open().await.unwrap();
            let runner = SqliteMigrationRunner::with_prefix(pool.sqlx().clone(), NS).unwrap();
            let published = if legacy {
                legacy_work_bundle().unwrap()
            } else {
                work_bundle().unwrap()
            };
            runner.run_bundle(&published).await.unwrap();
            let old_converged = MigrationBundle::new(
                CONVERGED_BUNDLE_ID,
                converged_work_bundle().unwrap().migrations()[..1].to_vec(),
            )
            .unwrap();
            runner.run_bundle(&old_converged).await.unwrap();
            sqlx::query("INSERT INTO work_queue_item(work_id,seq,environment_id,data_type,data_id,metadata_json,state,created_at) VALUES('legacy-health',0,'existing','healthcheck','legacy-health','{}','queued','2026-01-01T00:00:00Z')").execute(&pool).await.unwrap();
            apply_sqlite_migrations(&pool).await.unwrap();
            assert_eq!(
                sqlx::query_scalar::<_, i64>(
                    "SELECT COUNT(*) FROM work_queue_environment_revision"
                )
                .fetch_one(&pool)
                .await
                .unwrap(),
                0,
                "migration never invents an Environment revision"
            );
            assert_eq!(
                sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM work_queue_item")
                    .fetch_one(&pool)
                    .await
                    .unwrap(),
                1,
                "historical work remains intact until real All recovery"
            );
        }
    }

    #[cfg(not(feature = "loom"))]
    #[tokio::test]
    async fn postgres_both_published_histories_append_empty_registration_watermarks() {
        let Some(url) = awaken_reliability_testkit::postgres_fixture_url() else {
            return;
        };
        for legacy in [false, true] {
            let fixture = crate::work_postgres_fixture::WorkPostgresFixture::new(&url, 4).await;
            let pool = &fixture.pool;
            let runner = awaken_scoped_migration::postgres::PostgresMigrationRunner::with_prefix(
                pool.clone(),
                NS,
            )
            .unwrap();
            let published = if legacy {
                legacy_work_bundle().unwrap()
            } else {
                work_bundle().unwrap()
            };
            runner.run_bundle(&published).await.unwrap();
            let old_converged = MigrationBundle::new(
                CONVERGED_BUNDLE_ID,
                converged_work_bundle().unwrap().migrations()[..1].to_vec(),
            )
            .unwrap();
            runner.run_bundle(&old_converged).await.unwrap();
            sqlx::query("INSERT INTO work_queue_item(work_id,seq,environment_id,data_type,data_id,metadata_json,state,created_at) VALUES('legacy-health',0,'existing','healthcheck','legacy-health','{}','queued','2026-01-01T00:00:00Z')").execute(pool).await.unwrap();
            apply_postgres_migrations(pool).await.unwrap();
            verify_postgres_migrations(pool).await.unwrap();
            assert_eq!(
                sqlx::query_scalar::<_, i64>(
                    "SELECT COUNT(*) FROM work_queue_environment_revision"
                )
                .fetch_one(pool)
                .await
                .unwrap(),
                0
            );
            assert_eq!(
                sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM work_queue_item")
                    .fetch_one(pool)
                    .await
                    .unwrap(),
                1
            );
            fixture.cleanup().await;
        }
    }
}

#[cfg(all(test, not(feature = "loom")))]
#[path = "schema/identity_upgrade_tests.rs"]
mod identity_upgrade_tests;

#[cfg(all(test, not(feature = "loom")))]
#[path = "schema/ack_upgrade_tests.rs"]
mod ack_upgrade_tests;

#[cfg(all(test, not(feature = "loom")))]
#[path = "schema/stop_upgrade_tests.rs"]
mod stop_upgrade_tests;

#[cfg(all(test, not(feature = "loom")))]
#[path = "schema/identity_upgrade_file_tests.rs"]
mod identity_upgrade_file_tests;
