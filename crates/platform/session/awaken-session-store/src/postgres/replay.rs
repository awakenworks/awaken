// @formal surface requirement=store.backends.schema_and_adapter_conformance
// @formal reason: Retains exact Session revisions within the Session transaction and scopes their reads and deletion.
use awaken_scoped_migration::{Migration, MigrationBundle, MigrationError};
use awaken_session_contract::SessionUpdateHistory;
use sqlx::{PgConnection, Row};

use super::{
    EncodedSessionRow, PersistedSession, SessionRepositoryError, db_revision, decode, storage,
};

/// Operational target shared by the migration command and release composition.
pub const REPLAY_MIGRATION_TARGET: i64 = 4;
/// Schema window enforced by the running PostgreSQL Session repository.
pub const REPLAY_COMPATIBLE_VERSIONS: std::ops::RangeInclusive<i64> = 4..=4;

/// Complete immutable replay history used by migration, startup and release receipts.
pub fn replay_bundle() -> Result<MigrationBundle, String> {
    replay_bundle_definition().map_err(|error| error.to_string())
}

pub(super) fn replay_bundle_definition() -> Result<MigrationBundle, MigrationError> {
    let migration = Migration::new(
        1,
        "retain managed Session versions and replay points",
        include_str!("migrations/V0001__session_replay.sql").trim(),
    )?;
    let diagnostics = Migration::new(
        2,
        "record scoped Session diagnostic coordinates and cursor key",
        include_str!("migrations/V0002__session_diagnostics.sql").trim(),
    )?;
    let storage = Migration::new(
        3,
        "store managed Session historical components once per change",
        include_str!("migrations/V0003__session_revision_storage.sql").trim(),
    )?;
    let batch = Migration::new(
        4,
        "authenticate several Session component ranges in one traversal",
        include_str!("migrations/V0004__session_component_batch.sql").trim(),
    )?;
    MigrationBundle::new(
        "awaken.managed_session_replay_pg",
        vec![migration, diagnostics, storage, batch],
    )
}

pub(super) async fn insert_session_revision(
    tx: &mut PgConnection,
    owner: &str,
    session: &PersistedSession,
) -> Result<(), SessionRepositoryError> {
    let update = SessionUpdateHistory::for_session(session)
        .and_then(|history| history.facts().last())
        .filter(|fact| fact.committed_revision() == session.revision);
    let recorded_at = update
        .and_then(|fact| fact.recorded_at_unix_ms())
        .map(i64::try_from)
        .transpose()
        .map_err(storage)?;
    sqlx::query(
        "INSERT INTO managed_session_revision
        (scope_id, session_id, revision, aggregate_json, recorded_at_ms, configuration_changes)
        SELECT scope_id, session_id, revision, aggregate_json,
            COALESCE($4, FLOOR(EXTRACT(EPOCH FROM clock_timestamp()) * 1000)::bigint), $5
        FROM managed_session WHERE scope_id = $1 AND session_id = $2 AND revision = $3",
    )
    .bind(owner)
    .bind(session.session_id.as_str())
    .bind(db_revision(session.revision)?)
    .bind(recorded_at)
    .bind(update.map(|fact| sqlx::types::Json(fact.changes())))
    .execute(tx)
    .await
    .map_err(storage)
    .and_then(|result| {
        if result.rows_affected() == 1 {
            Ok(())
        } else {
            Err(super::corrupt(
                "Session revision did not match the committed root",
            ))
        }
    })?;
    Ok(())
}

pub async fn session_revision_at(
    tx: &mut PgConnection,
    owner: &str,
    session: &str,
    revision: i64,
) -> Result<Option<PersistedSession>, SessionRepositoryError> {
    let row = sqlx::query(
        "SELECT revision, managed_session_expand(session_id, revision, aggregate_json) AS aggregate_json
         FROM managed_session_revision WHERE scope_id = $1 AND session_id = $2 AND revision = $3",
    )
        .bind(owner)
        .bind(session)
        .bind(revision)
        .fetch_optional(tx)
        .await
        .map_err(storage)?;
    row.map(|row| {
        decode(EncodedSessionRow {
            revision: row.try_get("revision").map_err(storage)?,
            aggregate_json: row.try_get("aggregate_json").map_err(storage)?,
        })
        .map_err(super::corrupt)
    })
    .transpose()
}

/// Verify a named activity's original root coordinate without hydrating its
/// growing history. Historical dispatches with no receipt yield unknown.
pub async fn session_activity_revision(
    tx: &mut PgConnection,
    owner: &str,
    session: &str,
    thread: &str,
    run: &str,
    admitted_revision: awaken_session_types::SessionRevision,
) -> Result<Option<awaken_session_types::SessionRevision>, sqlx::Error> {
    let Ok(epoch_key) = i64::try_from(admitted_revision.0) else {
        return Ok(None);
    };
    let records: Option<
        sqlx::types::Json<Vec<awaken_session_contract::SessionRunActivityAdmissionRecord>>,
    > = sqlx::query_scalar(
        "SELECT managed_session_component_range(scope_id, session_id, revision, aggregate_json,
                1::smallint, 'run_activities', $3, $3)
             FROM managed_session_revision
             WHERE scope_id = $1 AND session_id = $2 AND revision = $3",
    )
    .bind(owner)
    .bind(session)
    .bind(epoch_key)
    .fetch_optional(tx)
    .await?;
    Ok(records
        .filter(|records| {
            matches!(&records.0[..], [record]
                if record.activity_epoch().get() == admitted_revision.0
                    && record.thread_id().0 == thread
                    && record.run_id().0 == run)
        })
        .map(|_| admitted_revision))
}

/// Fence activation and execution references against deletion of their owning Session.
pub async fn lock_session_for_run_archive(
    tx: &mut PgConnection,
    owner: &str,
    session: &str,
) -> Result<bool, sqlx::Error> {
    let installed: bool =
        sqlx::query_scalar("SELECT to_regclass('managed_session_revision') IS NOT NULL")
            .fetch_one(&mut *tx)
            .await?;
    if !installed {
        return Ok(false);
    }
    Ok(sqlx::query_scalar::<_, i64>("SELECT revision FROM managed_session WHERE scope_id = $1 AND session_id = $2 FOR KEY SHARE")
        .bind(owner).bind(session).fetch_optional(tx).await?.is_some())
}

/// Lock the Session root row (`FOR KEY SHARE`) and resolve the admitted activity
/// revision in a single round-trip when `schema_known_installed` is already true.
/// Returns `Ok(None)` when the Session or replay schema is absent, or
/// `Ok(Some(admitted_revision))` when locked.
pub async fn lock_session_and_activity_revision(
    tx: &mut PgConnection,
    owner: &str,
    session: &str,
    thread: &str,
    run: &str,
    activity_epoch: Option<awaken_session_types::SessionRevision>,
    schema_known_installed: bool,
) -> Result<Option<Option<awaken_session_types::SessionRevision>>, sqlx::Error> {
    if !schema_known_installed {
        let installed: bool =
            sqlx::query_scalar("SELECT to_regclass('managed_session_revision') IS NOT NULL")
                .fetch_one(&mut *tx)
                .await?;
        if !installed {
            return Ok(None);
        }
    }
    let epoch_key = activity_epoch.and_then(|rev| i64::try_from(rev.0).ok());
    let row: Option<(
        i64,
        Option<sqlx::types::Json<Vec<awaken_session_contract::SessionRunActivityAdmissionRecord>>>,
    )> = sqlx::query_as(
        "SELECT s.revision, \
                CASE WHEN $3::bigint IS NOT NULL THEN ( \
                    SELECT managed_session_component_range( \
                        r.scope_id, r.session_id, r.revision, r.aggregate_json, \
                        1::smallint, 'run_activities', $3, $3 \
                    ) \
                    FROM managed_session_revision r \
                    WHERE r.scope_id = s.scope_id AND r.session_id = s.session_id \
                      AND r.revision = $3 \
                ) END \
         FROM managed_session s \
         WHERE s.scope_id = $1 AND s.session_id = $2 FOR KEY SHARE",
    )
    .bind(owner)
    .bind(session)
    .bind(epoch_key)
    .fetch_optional(tx)
    .await?;
    let Some((_, records)) = row else {
        return Ok(None);
    };
    let admitted = activity_epoch.and_then(|rev| {
        records
            .filter(|records| {
                matches!(&records.0[..], [record]
                    if record.activity_epoch().get() == rev.0
                        && record.thread_id().0 == thread
                        && record.run_id().0 == run)
            })
            .map(|_| rev)
    });
    Ok(Some(admitted))
}

/// Request entry for [`lock_sessions_and_activity_revisions_batch`].
pub struct SessionArchiveLockInput<'a> {
    pub owner: &'a str,
    pub session: &'a str,
    pub thread: &'a str,
    pub run: &'a str,
    pub activity_epoch: Option<awaken_session_types::SessionRevision>,
}

/// Batch variant of [`lock_session_and_activity_revision`]: acquires
/// `FOR KEY SHARE` locks in deterministic `(scope_id, session_id)` order across
/// all requested Sessions and resolves each admitted activity revision in a
/// single SQL round-trip.
pub async fn lock_sessions_and_activity_revisions_batch(
    tx: &mut PgConnection,
    inputs: &[SessionArchiveLockInput<'_>],
    schema_known_installed: bool,
) -> Result<Vec<Option<Option<awaken_session_types::SessionRevision>>>, sqlx::Error> {
    if inputs.is_empty() {
        return Ok(Vec::new());
    }
    if !schema_known_installed {
        let installed: bool =
            sqlx::query_scalar("SELECT to_regclass('managed_session_revision') IS NOT NULL")
                .fetch_one(&mut *tx)
                .await?;
        if !installed {
            return Ok(vec![None; inputs.len()]);
        }
    }
    let owners: Vec<&str> = inputs.iter().map(|i| i.owner).collect();
    let sessions: Vec<&str> = inputs.iter().map(|i| i.session).collect();
    let epochs: Vec<Option<i64>> = inputs
        .iter()
        .map(|i| i.activity_epoch.and_then(|rev| i64::try_from(rev.0).ok()))
        .collect();
    let rows: Vec<(
        bool,
        Option<sqlx::types::Json<Vec<awaken_session_contract::SessionRunActivityAdmissionRecord>>>,
    )> = sqlx::query_as(
        "WITH locked AS MATERIALIZED ( \
             SELECT s.scope_id, s.session_id \
             FROM managed_session s \
             JOIN ( \
                 SELECT DISTINCT scope_id, session_id \
                 FROM UNNEST($1::text[], $2::text[]) AS t(scope_id, session_id) \
             ) req \
               ON s.scope_id = req.scope_id AND s.session_id = req.session_id \
             ORDER BY s.scope_id, s.session_id \
             FOR KEY SHARE OF s \
         ) \
         SELECT \
             (l.scope_id IS NOT NULL) AS session_locked, \
             CASE WHEN l.scope_id IS NOT NULL AND inp.epoch IS NOT NULL THEN ( \
                 SELECT managed_session_component_range( \
                     r.scope_id, r.session_id, r.revision, r.aggregate_json, \
                     1::smallint, 'run_activities', inp.epoch, inp.epoch \
                 ) \
                 FROM managed_session_revision r \
                 WHERE r.scope_id = inp.scope_id AND r.session_id = inp.session_id \
                   AND r.revision = inp.epoch \
             ) END AS records \
         FROM UNNEST($1::text[], $2::text[], $3::bigint[]) WITH ORDINALITY \
              AS inp(scope_id, session_id, epoch, idx) \
         LEFT JOIN locked l \
           ON l.scope_id = inp.scope_id AND l.session_id = inp.session_id \
         ORDER BY inp.idx",
    )
    .bind(&owners)
    .bind(&sessions)
    .bind(&epochs)
    .fetch_all(tx)
    .await?;
    let mut out = Vec::with_capacity(inputs.len());
    for (input, (locked, records)) in inputs.iter().zip(rows) {
        if !locked {
            out.push(None);
            continue;
        }
        let admitted = input.activity_epoch.and_then(|rev| {
            records
                .filter(|records| {
                    matches!(&records.0[..], [record]
                        if record.activity_epoch().get() == rev.0
                            && record.thread_id().0 == input.thread
                            && record.run_id().0 == input.run)
                })
                .map(|_| rev)
        });
        out.push(Some(admitted));
    }
    Ok(out)
}

pub(super) async fn delete_run_archives(
    tx: &mut PgConnection,
    owner: &str,
    session: &str,
) -> Result<(), SessionRepositoryError> {
    let installed: bool =
        sqlx::query_scalar("SELECT to_regclass('runtime_run_activation') IS NOT NULL")
            .fetch_one(&mut *tx)
            .await
            .map_err(storage)?;
    let has_membership: bool =
        sqlx::query_scalar("SELECT to_regclass('runtime_dispatch_session_membership') IS NOT NULL")
            .fetch_one(&mut *tx)
            .await
            .map_err(storage)?;
    if has_membership {
        sqlx::query("DELETE FROM runtime_dispatch_session_membership WHERE scope_id = $1 AND session_id = $2")
            .bind(owner).bind(session).execute(&mut *tx).await.map_err(storage)?;
    }
    let has_execution_segments: bool =
        sqlx::query_scalar("SELECT to_regclass('runtime_session_execution_segment') IS NOT NULL")
            .fetch_one(&mut *tx)
            .await
            .map_err(storage)?;
    if has_execution_segments {
        sqlx::query(
            "DELETE FROM runtime_session_execution_segment WHERE scope_id = $1 AND session_id = $2",
        )
        .bind(owner)
        .bind(session)
        .execute(&mut *tx)
        .await
        .map_err(storage)?;
    }
    if installed {
        sqlx::query("DELETE FROM runtime_run_activation WHERE scope_id = $1 AND session_id = $2")
            .bind(owner)
            .bind(session)
            .execute(tx)
            .await
            .map_err(storage)?;
    }
    Ok(())
}
