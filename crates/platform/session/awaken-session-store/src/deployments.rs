// @formal entrypoint deployment.cas_prevents_lost_update
// @formal entrypoint deployment.claim_and_run_commit_atomically
// @formal entrypoint deployment.scheduled_capacity_is_transactional
// @formal entrypoint deployment.stale_scheduler_cannot_claim_or_overwrite
//! SQLite/Postgres adapters for durable Managed Deployments.

use async_trait::async_trait;
use awaken_deployment_contract::{
    DeploymentLifecycleFact, DeploymentRecord, DeploymentRepository, DeploymentRepositoryError,
    DeploymentRunLease, DeploymentRunRecord, DeploymentRunView, DeploymentTrigger, DeploymentView,
    DeploymentWriteOutcome, MAX_DEPLOYMENT_REVISION, PendingRunLeaseOutcome,
    ScheduledRunClaimOutcome,
};
use awaken_lease_contract::fence::Epoch;
use sqlx::Row;

use crate::{PostgresManagedSessionRepository, SqliteManagedSessionRepository, lifecycle_str};
use awaken_session_contract::ManagedLifecycleFact;

/// The Session and Deployment aggregates share one transactional lifecycle
/// outbox. This store owns that table, so it is the one place a Deployment fact
/// becomes an outbox record; a Deployment fact never carries a runtime interval.
fn outbox_record(fact: &DeploymentLifecycleFact) -> String {
    lifecycle_str(&ManagedLifecycleFact {
        id: fact.id.clone(),
        object_id: fact.object_id.clone(),
        workspace_id: Some(fact.workspace_id.clone()),
        event_type: fact.event_type.clone(),
        timestamp: fact.timestamp,
        runtime_interval: None,
    })
}
fn storage(error: impl std::fmt::Display) -> DeploymentRepositoryError {
    DeploymentRepositoryError::Storage(error.to_string())
}

async fn sqlite_lifecycle(
    connection: &mut sqlx::SqliteConnection,
    fact: &DeploymentLifecycleFact,
) -> Result<(), DeploymentRepositoryError> {
    sqlx::query("INSERT OR IGNORE INTO managed_lifecycle_outbox (fact_id, data) VALUES (?1, ?2)")
        .bind(&fact.id)
        .bind(outbox_record(fact))
        .execute(connection)
        .await
        .map_err(storage)?;
    Ok(())
}

async fn postgres_lifecycle(
    connection: &mut sqlx::PgConnection,
    fact: &DeploymentLifecycleFact,
) -> Result<(), DeploymentRepositoryError> {
    sqlx::query(
        "INSERT INTO managed_lifecycle_outbox (fact_id, data) VALUES ($1, $2) \
         ON CONFLICT(fact_id) DO NOTHING",
    )
    .bind(&fact.id)
    .bind(outbox_record(fact))
    .execute(connection)
    .await
    .map_err(storage)?;
    Ok(())
}

struct StoredDeploymentRow {
    deployment_id: String,
    workspace_id: String,
    revision: u64,
    data: String,
}

impl StoredDeploymentRow {
    fn encode(view: DeploymentView) -> Result<Self, DeploymentRepositoryError> {
        Ok(Self {
            deployment_id: view.id,
            workspace_id: view.record.workspace_id.clone(),
            revision: view.record.revision,
            data: serde_json::to_string(&view.record).map_err(storage)?,
        })
    }

    fn decode(self) -> Result<DeploymentView, DeploymentRepositoryError> {
        let record: DeploymentRecord = serde_json::from_str(&self.data).map_err(storage)?;
        if record.workspace_id != self.workspace_id || record.revision != self.revision {
            return Err(storage(
                "Deployment indexed facts do not match its durable document",
            ));
        }
        Ok(DeploymentView {
            id: self.deployment_id,
            record,
        })
    }
}

struct StoredDeploymentRunRow {
    run_id: String,
    deployment_id: String,
    workspace_id: String,
    data: String,
}

impl StoredDeploymentRunRow {
    fn encode(view: DeploymentRunView) -> Result<Self, DeploymentRepositoryError> {
        Ok(Self {
            run_id: view.id,
            deployment_id: view.record.deployment_id.clone(),
            workspace_id: view.record.workspace_id.clone(),
            data: serde_json::to_string(&view.record).map_err(storage)?,
        })
    }

    fn decode(self) -> Result<DeploymentRunView, DeploymentRepositoryError> {
        let record: DeploymentRunRecord = serde_json::from_str(&self.data).map_err(storage)?;
        if record.deployment_id != self.deployment_id || record.workspace_id != self.workspace_id {
            return Err(storage(
                "DeploymentRun indexed facts do not match its durable document",
            ));
        }
        Ok(DeploymentRunView {
            id: self.run_id,
            record,
        })
    }
}

fn scheduled_live(data: &str) -> Result<bool, DeploymentRepositoryError> {
    let value: serde_json::Value = serde_json::from_str(data).map_err(storage)?;
    Ok(value
        .get("schedule")
        .is_some_and(|schedule| !schedule.is_null())
        && value
            .get("archived_at")
            .is_none_or(serde_json::Value::is_null))
}

fn db_revision(revision: u64) -> Result<i64, DeploymentRepositoryError> {
    i64::try_from(revision)
        .map_err(|_| DeploymentRepositoryError::Storage("Deployment revision exceeds i64".into()))
}

fn is_exact_revision_step(revision: u64, expected_revision: Option<u64>) -> bool {
    if revision > MAX_DEPLOYMENT_REVISION {
        return false;
    }
    match expected_revision {
        None => revision == 0,
        Some(expected) => expected.checked_add(1) == Some(revision),
    }
}

fn try_claim_pending_run_record(
    record: &mut DeploymentRunRecord,
    owner: &str,
    now_ms: u64,
    lease_until_ms: u64,
) -> Result<PendingRunLeaseOutcome, DeploymentRepositoryError> {
    if record.session_id.is_some() || record.error.is_some() {
        return Ok(PendingRunLeaseOutcome::NotPending);
    }
    if let Some(existing) = &record.launch_lease
        && existing.owner != owner
        && existing.is_live_at(now_ms)
    {
        return Ok(PendingRunLeaseOutcome::ActiveElsewhere);
    }
    let predecessor = record
        .launch_lease
        .as_ref()
        .map(|existing| existing.fencing_token);
    let fencing_token = Epoch::successor(predecessor)
        .map_err(|_| storage("DeploymentRun launch lease epoch exhausted"))?;
    record.launch_lease = Some(DeploymentRunLease {
        owner: owner.to_owned(),
        expires_at_ms: lease_until_ms,
        fencing_token,
    });
    Ok(PendingRunLeaseOutcome::Claimed { fencing_token })
}

fn try_release_pending_run_record(
    record: &mut DeploymentRunRecord,
    owner: &str,
    fencing_token: Epoch,
) -> bool {
    if record.session_id.is_some() || record.error.is_some() {
        return false;
    }
    if record
        .launch_lease
        .as_ref()
        .is_some_and(|lease| lease.owner == owner && lease.fencing_token == fencing_token)
    {
        record.launch_lease = None;
        return true;
    }
    false
}

fn can_finish_leased_run_record(
    pending: &DeploymentRunRecord,
    owner: &str,
    fencing_token: Epoch,
) -> bool {
    pending.session_id.is_none()
        && pending.error.is_none()
        && pending
            .launch_lease
            .as_ref()
            .is_some_and(|lease| lease.owner == owner && lease.fencing_token == fencing_token)
}

#[async_trait]
impl DeploymentRepository for SqliteManagedSessionRepository {
    async fn deployments(&self) -> Result<Vec<DeploymentView>, DeploymentRepositoryError> {
        sqlx::query_as::<_, (String, String, i64, String)>(
            "SELECT deployment_id, workspace_id, revision, data FROM managed_deployment \
             ORDER BY deployment_id",
        )
        .fetch_all(&self.pool)
        .await
        .map_err(storage)?
        .into_iter()
        .map(|(deployment_id, workspace_id, revision, data)| {
            StoredDeploymentRow {
                deployment_id,
                workspace_id,
                revision: revision.try_into().map_err(storage)?,
                data,
            }
            .decode()
        })
        .collect()
    }

    async fn deployment_runs(&self) -> Result<Vec<DeploymentRunView>, DeploymentRepositoryError> {
        sqlx::query_as::<_, (String, String, String, String)>(
            "SELECT run_id, deployment_id, workspace_id, data \
             FROM managed_deployment_run ORDER BY run_id",
        )
        .fetch_all(&self.pool)
        .await
        .map_err(storage)?
        .into_iter()
        .map(|(run_id, deployment_id, workspace_id, data)| {
            StoredDeploymentRunRow {
                run_id,
                deployment_id,
                workspace_id,
                data,
            }
            .decode()
        })
        .collect()
    }

    async fn write_deployment(
        &self,
        deployment: DeploymentView,
        expected_revision: Option<u64>,
        scheduled_limit: usize,
        lifecycle: Option<DeploymentLifecycleFact>,
    ) -> Result<DeploymentWriteOutcome, DeploymentRepositoryError> {
        let record = StoredDeploymentRow::encode(deployment)?;
        if !is_exact_revision_step(record.revision, expected_revision) {
            return Ok(DeploymentWriteOutcome::Conflict);
        }
        let mut tx = self
            .pool
            .begin_with("BEGIN IMMEDIATE")
            .await
            .map_err(storage)?;
        if scheduled_live(&record.data)? {
            let scheduled = sqlx::query_as::<_, (String, String)>(
                "SELECT deployment_id, data FROM managed_deployment",
            )
            .fetch_all(&mut *tx)
            .await
            .map_err(storage)?
            .into_iter()
            .filter(|(id, _)| id != &record.deployment_id)
            .map(|(_, data)| scheduled_live(&data))
            .collect::<Result<Vec<_>, _>>()?
            .into_iter()
            .filter(|scheduled| *scheduled)
            .count();
            if scheduled >= scheduled_limit {
                tx.rollback().await.map_err(storage)?;
                return Ok(DeploymentWriteOutcome::ScheduledCapacityReached);
            }
        }
        let revision = db_revision(record.revision)?;
        let affected = match expected_revision {
            None => sqlx::query(
                "INSERT OR IGNORE INTO managed_deployment \
                     (deployment_id, workspace_id, revision, data) VALUES (?1, ?2, ?3, ?4)",
            )
            .bind(&record.deployment_id)
            .bind(&record.workspace_id)
            .bind(revision)
            .bind(&record.data)
            .execute(&mut *tx)
            .await
            .map_err(storage)?
            .rows_affected(),
            Some(expected) => sqlx::query(
                "UPDATE managed_deployment SET workspace_id=?2, revision=?3, data=?4 \
                     WHERE deployment_id=?1 AND revision=?5",
            )
            .bind(&record.deployment_id)
            .bind(&record.workspace_id)
            .bind(revision)
            .bind(&record.data)
            .bind(db_revision(expected)?)
            .execute(&mut *tx)
            .await
            .map_err(storage)?
            .rows_affected(),
        };
        if affected == 0 {
            tx.rollback().await.map_err(storage)?;
            return Ok(DeploymentWriteOutcome::Conflict);
        }
        if let Some(fact) = lifecycle {
            sqlite_lifecycle(&mut tx, &fact).await?;
        }
        tx.commit().await.map_err(storage)?;
        Ok(DeploymentWriteOutcome::Applied)
    }

    async fn upsert_deployment_run(
        &self,
        run: DeploymentRunView,
        lifecycle: Option<DeploymentLifecycleFact>,
    ) -> Result<(), DeploymentRepositoryError> {
        let record = StoredDeploymentRunRow::encode(run)?;
        let mut tx = self.pool.begin().await.map_err(storage)?;
        sqlx::query(
            "INSERT INTO managed_deployment_run \
             (run_id, deployment_id, workspace_id, data) VALUES (?1, ?2, ?3, ?4) \
             ON CONFLICT(run_id) DO UPDATE SET data=excluded.data",
        )
        .bind(&record.run_id)
        .bind(&record.deployment_id)
        .bind(&record.workspace_id)
        .bind(&record.data)
        .execute(&mut *tx)
        .await
        .map_err(storage)?;
        if let Some(fact) = lifecycle {
            sqlite_lifecycle(&mut tx, &fact).await?;
        }
        tx.commit().await.map_err(storage)?;
        Ok(())
    }

    async fn finish_failed_scheduled_run(
        &self,
        run: DeploymentRunView,
        deployment: DeploymentView,
        expected_deployment_revision: u64,
        run_lifecycle: DeploymentLifecycleFact,
        pause_lifecycle: DeploymentLifecycleFact,
    ) -> Result<DeploymentWriteOutcome, DeploymentRepositoryError> {
        if !matches!(&run.record.trigger, DeploymentTrigger::Schedule { .. })
            || run.record.error.is_none()
            || run.record.session_id.is_some()
            || run.record.deployment_id != deployment.id
        {
            return Err(storage(
                "scheduled failure finish requires one failed Run and its Deployment",
            ));
        }
        let deployment = StoredDeploymentRow::encode(deployment)?;
        let run = StoredDeploymentRunRow::encode(run)?;
        if !is_exact_revision_step(deployment.revision, Some(expected_deployment_revision)) {
            return Ok(DeploymentWriteOutcome::Conflict);
        }
        let mut tx = self
            .pool
            .begin_with("BEGIN IMMEDIATE")
            .await
            .map_err(storage)?;
        let affected = sqlx::query(
            "UPDATE managed_deployment SET workspace_id=?2, revision=?3, data=?4 \
             WHERE deployment_id=?1 AND revision=?5",
        )
        .bind(&deployment.deployment_id)
        .bind(&deployment.workspace_id)
        .bind(db_revision(deployment.revision)?)
        .bind(&deployment.data)
        .bind(db_revision(expected_deployment_revision)?)
        .execute(&mut *tx)
        .await
        .map_err(storage)?
        .rows_affected();
        if affected != 1 {
            tx.rollback().await.map_err(storage)?;
            return Ok(DeploymentWriteOutcome::Conflict);
        }
        let pending: Option<String> = sqlx::query_scalar(
            "SELECT data FROM managed_deployment_run WHERE run_id=?1 AND deployment_id=?2 AND workspace_id=?3",
        )
        .bind(&run.run_id).bind(&run.deployment_id).bind(&run.workspace_id)
        .fetch_optional(&mut *tx).await.map_err(storage)?;
        let Some(pending) = pending else {
            tx.rollback().await.map_err(storage)?;
            return Ok(DeploymentWriteOutcome::Conflict);
        };
        let pending: DeploymentRunRecord = serde_json::from_str(&pending).map_err(storage)?;
        if pending.error.is_some() || pending.session_id.is_some() {
            tx.rollback().await.map_err(storage)?;
            return Ok(DeploymentWriteOutcome::Conflict);
        }
        sqlx::query("UPDATE managed_deployment_run SET data=?2 WHERE run_id=?1")
            .bind(&run.run_id)
            .bind(&run.data)
            .execute(&mut *tx)
            .await
            .map_err(storage)?;
        sqlite_lifecycle(&mut tx, &run_lifecycle).await?;
        sqlite_lifecycle(&mut tx, &pause_lifecycle).await?;
        tx.commit().await.map_err(storage)?;
        Ok(DeploymentWriteOutcome::Applied)
    }

    async fn claim_scheduled_run(
        &self,
        claim_id: &str,
        expected_deployment_revision: u64,
        deployment: DeploymentView,
        run: DeploymentRunView,
        lifecycle: DeploymentLifecycleFact,
    ) -> Result<ScheduledRunClaimOutcome, DeploymentRepositoryError> {
        let deployment = StoredDeploymentRow::encode(deployment)?;
        let run = StoredDeploymentRunRow::encode(run)?;
        if !is_exact_revision_step(deployment.revision, Some(expected_deployment_revision)) {
            return Ok(ScheduledRunClaimOutcome::StaleDeployment);
        }
        let mut tx = self
            .pool
            .begin_with("BEGIN IMMEDIATE")
            .await
            .map_err(storage)?;
        let current_revision: Option<i64> =
            sqlx::query_scalar("SELECT revision FROM managed_deployment WHERE deployment_id=?1")
                .bind(&deployment.deployment_id)
                .fetch_optional(&mut *tx)
                .await
                .map_err(storage)?;
        if current_revision != Some(db_revision(expected_deployment_revision)?) {
            tx.rollback().await.map_err(storage)?;
            return Ok(ScheduledRunClaimOutcome::StaleDeployment);
        }
        let existing: Option<String> =
            sqlx::query_scalar("SELECT run_id FROM managed_deployment_claim WHERE claim_id=?1")
                .bind(claim_id)
                .fetch_optional(&mut *tx)
                .await
                .map_err(storage)?;
        if existing.is_some() {
            tx.commit().await.map_err(storage)?;
            return Ok(ScheduledRunClaimOutcome::AlreadyClaimed);
        }
        sqlx::query(
            "INSERT INTO managed_deployment_run \
             (run_id, deployment_id, workspace_id, data) VALUES (?1, ?2, ?3, ?4)",
        )
        .bind(&run.run_id)
        .bind(&run.deployment_id)
        .bind(&run.workspace_id)
        .bind(&run.data)
        .execute(&mut *tx)
        .await
        .map_err(storage)?;
        sqlx::query("INSERT INTO managed_deployment_claim (claim_id, run_id) VALUES (?1, ?2)")
            .bind(claim_id)
            .bind(&run.run_id)
            .execute(&mut *tx)
            .await
            .map_err(storage)?;
        let affected = sqlx::query(
            "UPDATE managed_deployment SET workspace_id=?2, revision=?3, data=?4 \
             WHERE deployment_id=?1 AND revision=?5",
        )
        .bind(&deployment.deployment_id)
        .bind(&deployment.workspace_id)
        .bind(db_revision(deployment.revision)?)
        .bind(&deployment.data)
        .bind(db_revision(expected_deployment_revision)?)
        .execute(&mut *tx)
        .await
        .map_err(storage)?
        .rows_affected();
        if affected != 1 {
            tx.rollback().await.map_err(storage)?;
            return Ok(ScheduledRunClaimOutcome::StaleDeployment);
        }
        sqlite_lifecycle(&mut tx, &lifecycle).await?;
        tx.commit().await.map_err(storage)?;
        Ok(ScheduledRunClaimOutcome::Claimed)
    }

    async fn claim_pending_run_lease(
        &self,
        run_id: &str,
        owner: &str,
        now_ms: u64,
        lease_until_ms: u64,
    ) -> Result<PendingRunLeaseOutcome, DeploymentRepositoryError> {
        let mut tx = self
            .pool
            .begin_with("BEGIN IMMEDIATE")
            .await
            .map_err(storage)?;
        let Some(raw) = sqlx::query_scalar::<_, String>(
            "SELECT data FROM managed_deployment_run WHERE run_id=?1",
        )
        .bind(run_id)
        .fetch_optional(&mut *tx)
        .await
        .map_err(storage)?
        else {
            tx.rollback().await.map_err(storage)?;
            return Ok(PendingRunLeaseOutcome::NotPending);
        };
        let mut record: DeploymentRunRecord = serde_json::from_str(&raw).map_err(storage)?;
        let outcome = try_claim_pending_run_record(&mut record, owner, now_ms, lease_until_ms)?;
        if matches!(outcome, PendingRunLeaseOutcome::Claimed { .. }) {
            let encoded = serde_json::to_string(&record).map_err(storage)?;
            sqlx::query("UPDATE managed_deployment_run SET data=?2 WHERE run_id=?1")
                .bind(run_id)
                .bind(encoded)
                .execute(&mut *tx)
                .await
                .map_err(storage)?;
            tx.commit().await.map_err(storage)?;
        } else {
            tx.rollback().await.map_err(storage)?;
        }
        Ok(outcome)
    }

    async fn release_pending_run_lease(
        &self,
        run_id: &str,
        owner: &str,
        fencing_token: Epoch,
    ) -> Result<(), DeploymentRepositoryError> {
        let mut tx = self
            .pool
            .begin_with("BEGIN IMMEDIATE")
            .await
            .map_err(storage)?;
        let Some(raw) = sqlx::query_scalar::<_, String>(
            "SELECT data FROM managed_deployment_run WHERE run_id=?1",
        )
        .bind(run_id)
        .fetch_optional(&mut *tx)
        .await
        .map_err(storage)?
        else {
            tx.rollback().await.map_err(storage)?;
            return Ok(());
        };
        let mut record: DeploymentRunRecord = serde_json::from_str(&raw).map_err(storage)?;
        if try_release_pending_run_record(&mut record, owner, fencing_token) {
            let encoded = serde_json::to_string(&record).map_err(storage)?;
            sqlx::query("UPDATE managed_deployment_run SET data=?2 WHERE run_id=?1")
                .bind(run_id)
                .bind(encoded)
                .execute(&mut *tx)
                .await
                .map_err(storage)?;
            tx.commit().await.map_err(storage)?;
        } else {
            tx.rollback().await.map_err(storage)?;
        }
        Ok(())
    }

    async fn finish_leased_deployment_run(
        &self,
        mut run: DeploymentRunView,
        owner: &str,
        fencing_token: Epoch,
        lifecycle: Option<DeploymentLifecycleFact>,
    ) -> Result<DeploymentWriteOutcome, DeploymentRepositoryError> {
        run.record.launch_lease = None;
        let encoded = StoredDeploymentRunRow::encode(run)?;
        let mut tx = self
            .pool
            .begin_with("BEGIN IMMEDIATE")
            .await
            .map_err(storage)?;
        let Some(raw) = sqlx::query_scalar::<_, String>(
            "SELECT data FROM managed_deployment_run WHERE run_id=?1 AND deployment_id=?2 AND workspace_id=?3",
        )
        .bind(&encoded.run_id)
        .bind(&encoded.deployment_id)
        .bind(&encoded.workspace_id)
        .fetch_optional(&mut *tx)
        .await
        .map_err(storage)?
        else {
            tx.rollback().await.map_err(storage)?;
            return Ok(DeploymentWriteOutcome::Conflict);
        };
        let pending: DeploymentRunRecord = serde_json::from_str(&raw).map_err(storage)?;
        if !can_finish_leased_run_record(&pending, owner, fencing_token) {
            tx.rollback().await.map_err(storage)?;
            return Ok(DeploymentWriteOutcome::Conflict);
        }
        sqlx::query("UPDATE managed_deployment_run SET data=?2 WHERE run_id=?1")
            .bind(&encoded.run_id)
            .bind(&encoded.data)
            .execute(&mut *tx)
            .await
            .map_err(storage)?;
        if let Some(fact) = lifecycle {
            sqlite_lifecycle(&mut tx, &fact).await?;
        }
        tx.commit().await.map_err(storage)?;
        Ok(DeploymentWriteOutcome::Applied)
    }
}

#[async_trait]
impl DeploymentRepository for PostgresManagedSessionRepository {
    async fn deployments(&self) -> Result<Vec<DeploymentView>, DeploymentRepositoryError> {
        sqlx::query(
            "SELECT deployment_id, workspace_id, revision, data FROM managed_deployment \
             ORDER BY deployment_id",
        )
        .fetch_all(&self.pool)
        .await
        .map_err(storage)?
        .into_iter()
        .map(|row| {
            StoredDeploymentRow {
                deployment_id: row.try_get(0).map_err(storage)?,
                workspace_id: row.try_get(1).map_err(storage)?,
                revision: row
                    .try_get::<i64, _>(2)
                    .map_err(storage)?
                    .try_into()
                    .map_err(storage)?,
                data: row.try_get(3).map_err(storage)?,
            }
            .decode()
        })
        .collect()
    }

    async fn deployment_runs(&self) -> Result<Vec<DeploymentRunView>, DeploymentRepositoryError> {
        const PAGE_LIMIT: i64 = 64;
        let mut out = Vec::new();
        let mut after_run_id = String::new();
        loop {
            let rows = if after_run_id.is_empty() {
                sqlx::query(
                    "SELECT run_id, deployment_id, workspace_id, data \
                     FROM managed_deployment_run \
                     ORDER BY run_id \
                     LIMIT $1",
                )
                .bind(PAGE_LIMIT)
                .fetch_all(&self.pool)
                .await
                .map_err(storage)?
            } else {
                sqlx::query(
                    "SELECT run_id, deployment_id, workspace_id, data \
                     FROM managed_deployment_run \
                     WHERE run_id > $1 \
                     ORDER BY run_id \
                     LIMIT $2",
                )
                .bind(&after_run_id)
                .bind(PAGE_LIMIT)
                .fetch_all(&self.pool)
                .await
                .map_err(storage)?
            };
            let batch_len = rows.len();
            if batch_len == 0 {
                break;
            }
            for row in rows {
                let run_id: String = row.try_get(0).map_err(storage)?;
                after_run_id.clone_from(&run_id);
                out.push(
                    StoredDeploymentRunRow {
                        run_id,
                        deployment_id: row.try_get(1).map_err(storage)?,
                        workspace_id: row.try_get(2).map_err(storage)?,
                        data: row.try_get(3).map_err(storage)?,
                    }
                    .decode()?,
                );
            }
            if i64::try_from(batch_len).unwrap_or(i64::MAX) < PAGE_LIMIT {
                break;
            }
        }
        Ok(out)
    }

    async fn write_deployment(
        &self,
        deployment: DeploymentView,
        expected_revision: Option<u64>,
        scheduled_limit: usize,
        lifecycle: Option<DeploymentLifecycleFact>,
    ) -> Result<DeploymentWriteOutcome, DeploymentRepositoryError> {
        let record = StoredDeploymentRow::encode(deployment)?;
        if !is_exact_revision_step(record.revision, expected_revision) {
            return Ok(DeploymentWriteOutcome::Conflict);
        }
        let mut tx = self.pool.begin().await.map_err(storage)?;
        // One cooperative global transaction lock makes the organization-wide
        // scheduled limit linearizable without teaching the store the aggregate JSON.
        sqlx::query("SELECT pg_advisory_xact_lock($1)")
            .bind(0x4157_4b4e_4445_504c_i64)
            .execute(&mut *tx)
            .await
            .map_err(storage)?;
        if scheduled_live(&record.data)? {
            let rows = sqlx::query("SELECT deployment_id, data FROM managed_deployment")
                .fetch_all(&mut *tx)
                .await
                .map_err(storage)?;
            let scheduled = rows
                .into_iter()
                .map(|row| {
                    Ok((
                        row.try_get::<String, _>(0).map_err(storage)?,
                        row.try_get::<String, _>(1).map_err(storage)?,
                    ))
                })
                .collect::<Result<Vec<_>, DeploymentRepositoryError>>()?
                .into_iter()
                .filter(|(id, _)| id != &record.deployment_id)
                .map(|(_, data)| scheduled_live(&data))
                .collect::<Result<Vec<_>, _>>()?
                .into_iter()
                .filter(|scheduled| *scheduled)
                .count();
            if scheduled >= scheduled_limit {
                tx.rollback().await.map_err(storage)?;
                return Ok(DeploymentWriteOutcome::ScheduledCapacityReached);
            }
        }
        let affected = match expected_revision {
            None => sqlx::query(
                "INSERT INTO managed_deployment (deployment_id, workspace_id, revision, data) \
                 VALUES ($1, $2, $3, $4) ON CONFLICT(deployment_id) DO NOTHING",
            )
            .bind(&record.deployment_id)
            .bind(&record.workspace_id)
            .bind(db_revision(record.revision)?)
            .bind(&record.data)
            .execute(&mut *tx)
            .await
            .map_err(storage)?
            .rows_affected(),
            Some(expected) => sqlx::query(
                "UPDATE managed_deployment SET workspace_id=$2, revision=$3, data=$4 \
                 WHERE deployment_id=$1 AND revision=$5",
            )
            .bind(&record.deployment_id)
            .bind(&record.workspace_id)
            .bind(db_revision(record.revision)?)
            .bind(&record.data)
            .bind(db_revision(expected)?)
            .execute(&mut *tx)
            .await
            .map_err(storage)?
            .rows_affected(),
        };
        if affected == 0 {
            tx.rollback().await.map_err(storage)?;
            return Ok(DeploymentWriteOutcome::Conflict);
        }
        if let Some(fact) = lifecycle {
            postgres_lifecycle(&mut tx, &fact).await?;
        }
        tx.commit().await.map_err(storage)?;
        Ok(DeploymentWriteOutcome::Applied)
    }

    async fn upsert_deployment_run(
        &self,
        run: DeploymentRunView,
        lifecycle: Option<DeploymentLifecycleFact>,
    ) -> Result<(), DeploymentRepositoryError> {
        let record = StoredDeploymentRunRow::encode(run)?;
        let mut tx = self.pool.begin().await.map_err(storage)?;
        sqlx::query(
            "INSERT INTO managed_deployment_run (run_id, deployment_id, workspace_id, data) \
             VALUES ($1, $2, $3, $4) ON CONFLICT(run_id) DO UPDATE SET data=excluded.data",
        )
        .bind(record.run_id)
        .bind(record.deployment_id)
        .bind(record.workspace_id)
        .bind(record.data)
        .execute(&mut *tx)
        .await
        .map_err(storage)?;
        if let Some(fact) = lifecycle {
            postgres_lifecycle(&mut tx, &fact).await?;
        }
        tx.commit().await.map_err(storage)?;
        Ok(())
    }

    async fn finish_failed_scheduled_run(
        &self,
        run: DeploymentRunView,
        deployment: DeploymentView,
        expected_deployment_revision: u64,
        run_lifecycle: DeploymentLifecycleFact,
        pause_lifecycle: DeploymentLifecycleFact,
    ) -> Result<DeploymentWriteOutcome, DeploymentRepositoryError> {
        if !matches!(&run.record.trigger, DeploymentTrigger::Schedule { .. })
            || run.record.error.is_none()
            || run.record.session_id.is_some()
            || run.record.deployment_id != deployment.id
        {
            return Err(storage(
                "scheduled failure finish requires one failed Run and its Deployment",
            ));
        }
        let deployment = StoredDeploymentRow::encode(deployment)?;
        let run = StoredDeploymentRunRow::encode(run)?;
        if !is_exact_revision_step(deployment.revision, Some(expected_deployment_revision)) {
            return Ok(DeploymentWriteOutcome::Conflict);
        }
        let mut tx = self.pool.begin().await.map_err(storage)?;
        let affected = sqlx::query(
            "UPDATE managed_deployment SET workspace_id=$2, revision=$3, data=$4 \
             WHERE deployment_id=$1 AND revision=$5",
        )
        .bind(&deployment.deployment_id)
        .bind(&deployment.workspace_id)
        .bind(db_revision(deployment.revision)?)
        .bind(&deployment.data)
        .bind(db_revision(expected_deployment_revision)?)
        .execute(&mut *tx)
        .await
        .map_err(storage)?
        .rows_affected();
        if affected != 1 {
            tx.rollback().await.map_err(storage)?;
            return Ok(DeploymentWriteOutcome::Conflict);
        }
        let pending: Option<String> = sqlx::query_scalar(
            "SELECT data FROM managed_deployment_run WHERE run_id=$1 AND deployment_id=$2 AND workspace_id=$3 FOR UPDATE",
        )
        .bind(&run.run_id).bind(&run.deployment_id).bind(&run.workspace_id)
        .fetch_optional(&mut *tx).await.map_err(storage)?;
        let Some(pending) = pending else {
            tx.rollback().await.map_err(storage)?;
            return Ok(DeploymentWriteOutcome::Conflict);
        };
        let pending: DeploymentRunRecord = serde_json::from_str(&pending).map_err(storage)?;
        if pending.error.is_some() || pending.session_id.is_some() {
            tx.rollback().await.map_err(storage)?;
            return Ok(DeploymentWriteOutcome::Conflict);
        }
        sqlx::query("UPDATE managed_deployment_run SET data=$2 WHERE run_id=$1")
            .bind(&run.run_id)
            .bind(&run.data)
            .execute(&mut *tx)
            .await
            .map_err(storage)?;
        postgres_lifecycle(&mut tx, &run_lifecycle).await?;
        postgres_lifecycle(&mut tx, &pause_lifecycle).await?;
        tx.commit().await.map_err(storage)?;
        Ok(DeploymentWriteOutcome::Applied)
    }

    async fn claim_scheduled_run(
        &self,
        claim_id: &str,
        expected_deployment_revision: u64,
        deployment: DeploymentView,
        run: DeploymentRunView,
        lifecycle: DeploymentLifecycleFact,
    ) -> Result<ScheduledRunClaimOutcome, DeploymentRepositoryError> {
        let deployment = StoredDeploymentRow::encode(deployment)?;
        let run = StoredDeploymentRunRow::encode(run)?;
        if !is_exact_revision_step(deployment.revision, Some(expected_deployment_revision)) {
            return Ok(ScheduledRunClaimOutcome::StaleDeployment);
        }
        let mut tx = self.pool.begin().await.map_err(storage)?;
        let current_revision = sqlx::query(
            "SELECT revision FROM managed_deployment WHERE deployment_id=$1 FOR UPDATE",
        )
        .bind(&deployment.deployment_id)
        .fetch_optional(&mut *tx)
        .await
        .map_err(storage)?
        .map(|row| row.try_get::<i64, _>(0))
        .transpose()
        .map_err(storage)?;
        if current_revision != Some(db_revision(expected_deployment_revision)?) {
            tx.rollback().await.map_err(storage)?;
            return Ok(ScheduledRunClaimOutcome::StaleDeployment);
        }
        sqlx::query(
            "INSERT INTO managed_deployment_run (run_id, deployment_id, workspace_id, data) \
             VALUES ($1, $2, $3, $4)",
        )
        .bind(&run.run_id)
        .bind(run.deployment_id)
        .bind(run.workspace_id)
        .bind(run.data)
        .execute(&mut *tx)
        .await
        .map_err(storage)?;
        let inserted = sqlx::query(
            "INSERT INTO managed_deployment_claim (claim_id, run_id) VALUES ($1, $2) \
             ON CONFLICT(claim_id) DO NOTHING",
        )
        .bind(claim_id)
        .bind(run.run_id)
        .execute(&mut *tx)
        .await
        .map_err(storage)?
        .rows_affected()
            > 0;
        if !inserted {
            tx.rollback().await.map_err(storage)?;
            return Ok(ScheduledRunClaimOutcome::AlreadyClaimed);
        }
        postgres_lifecycle(&mut tx, &lifecycle).await?;
        let affected = sqlx::query(
            "UPDATE managed_deployment SET workspace_id=$2, revision=$3, data=$4 \
             WHERE deployment_id=$1 AND revision=$5",
        )
        .bind(deployment.deployment_id)
        .bind(deployment.workspace_id)
        .bind(db_revision(deployment.revision)?)
        .bind(deployment.data)
        .bind(db_revision(expected_deployment_revision)?)
        .execute(&mut *tx)
        .await
        .map_err(storage)?
        .rows_affected();
        if affected != 1 {
            tx.rollback().await.map_err(storage)?;
            return Ok(ScheduledRunClaimOutcome::StaleDeployment);
        }
        tx.commit().await.map_err(storage)?;
        Ok(ScheduledRunClaimOutcome::Claimed)
    }

    async fn claim_pending_run_lease(
        &self,
        run_id: &str,
        owner: &str,
        now_ms: u64,
        lease_until_ms: u64,
    ) -> Result<PendingRunLeaseOutcome, DeploymentRepositoryError> {
        let mut tx = self.pool.begin().await.map_err(storage)?;
        let Some(raw) = sqlx::query_scalar::<_, String>(
            "SELECT data FROM managed_deployment_run WHERE run_id=$1 FOR UPDATE",
        )
        .bind(run_id)
        .fetch_optional(&mut *tx)
        .await
        .map_err(storage)?
        else {
            tx.rollback().await.map_err(storage)?;
            return Ok(PendingRunLeaseOutcome::NotPending);
        };
        let mut record: DeploymentRunRecord = serde_json::from_str(&raw).map_err(storage)?;
        let outcome = try_claim_pending_run_record(&mut record, owner, now_ms, lease_until_ms)?;
        if matches!(outcome, PendingRunLeaseOutcome::Claimed { .. }) {
            let encoded = serde_json::to_string(&record).map_err(storage)?;
            sqlx::query("UPDATE managed_deployment_run SET data=$2 WHERE run_id=$1")
                .bind(run_id)
                .bind(encoded)
                .execute(&mut *tx)
                .await
                .map_err(storage)?;
            tx.commit().await.map_err(storage)?;
        } else {
            tx.rollback().await.map_err(storage)?;
        }
        Ok(outcome)
    }

    async fn release_pending_run_lease(
        &self,
        run_id: &str,
        owner: &str,
        fencing_token: Epoch,
    ) -> Result<(), DeploymentRepositoryError> {
        let mut tx = self.pool.begin().await.map_err(storage)?;
        let Some(raw) = sqlx::query_scalar::<_, String>(
            "SELECT data FROM managed_deployment_run WHERE run_id=$1 FOR UPDATE",
        )
        .bind(run_id)
        .fetch_optional(&mut *tx)
        .await
        .map_err(storage)?
        else {
            tx.rollback().await.map_err(storage)?;
            return Ok(());
        };
        let mut record: DeploymentRunRecord = serde_json::from_str(&raw).map_err(storage)?;
        if try_release_pending_run_record(&mut record, owner, fencing_token) {
            let encoded = serde_json::to_string(&record).map_err(storage)?;
            sqlx::query("UPDATE managed_deployment_run SET data=$2 WHERE run_id=$1")
                .bind(run_id)
                .bind(encoded)
                .execute(&mut *tx)
                .await
                .map_err(storage)?;
            tx.commit().await.map_err(storage)?;
        } else {
            tx.rollback().await.map_err(storage)?;
        }
        Ok(())
    }

    async fn finish_leased_deployment_run(
        &self,
        mut run: DeploymentRunView,
        owner: &str,
        fencing_token: Epoch,
        lifecycle: Option<DeploymentLifecycleFact>,
    ) -> Result<DeploymentWriteOutcome, DeploymentRepositoryError> {
        run.record.launch_lease = None;
        let encoded = StoredDeploymentRunRow::encode(run)?;
        let mut tx = self.pool.begin().await.map_err(storage)?;
        let Some(raw) = sqlx::query_scalar::<_, String>(
            "SELECT data FROM managed_deployment_run WHERE run_id=$1 AND deployment_id=$2 AND workspace_id=$3 FOR UPDATE",
        )
        .bind(&encoded.run_id)
        .bind(&encoded.deployment_id)
        .bind(&encoded.workspace_id)
        .fetch_optional(&mut *tx)
        .await
        .map_err(storage)?
        else {
            tx.rollback().await.map_err(storage)?;
            return Ok(DeploymentWriteOutcome::Conflict);
        };
        let pending: DeploymentRunRecord = serde_json::from_str(&raw).map_err(storage)?;
        if !can_finish_leased_run_record(&pending, owner, fencing_token) {
            tx.rollback().await.map_err(storage)?;
            return Ok(DeploymentWriteOutcome::Conflict);
        }
        sqlx::query("UPDATE managed_deployment_run SET data=$2 WHERE run_id=$1")
            .bind(&encoded.run_id)
            .bind(&encoded.data)
            .execute(&mut *tx)
            .await
            .map_err(storage)?;
        if let Some(fact) = lifecycle {
            postgres_lifecycle(&mut tx, &fact).await?;
        }
        tx.commit().await.map_err(storage)?;
        Ok(DeploymentWriteOutcome::Applied)
    }
}
