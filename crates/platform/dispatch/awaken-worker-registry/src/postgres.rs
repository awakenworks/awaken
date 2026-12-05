// @formal entrypoint worker.incarnation_generation_fences_stale_processes
#![cfg_attr(
    not(test),
    deny(
        clippy::cast_possible_wrap,
        clippy::cast_sign_loss,
        clippy::cast_possible_truncation
    )
)]
mod migration_profiles;

use async_trait::async_trait;
use awaken_scoped_migration::{MigrationBundle, MigrationError};
use awaken_worker_contract::{
    RegisteredWorker, RegistryError, RegistryMutation, WorkerDirectory, WorkerHeartbeat,
    WorkerIdentity, WorkerObservationSource, WorkerProcessExit, WorkerRegistration,
};
use sqlx::postgres::{PgPool, PgPoolOptions};
use sqlx::{PgConnection, Row};

use crate::codec::{EncodedWorkerRow, WORKER_COLUMNS, current_workers_query, decode, encode_json};
use crate::durable_i64;
use crate::schema::{BUNDLE_ID, NS, converged_registry_bundle, selected_registry_bundle};
use crate::transition;

async fn selected_bundles(
    pool: &PgPool,
) -> Result<(MigrationBundle, MigrationBundle), RegistryError> {
    let ledger: Option<String> = sqlx::query_scalar("SELECT to_regclass($1)::text")
        .bind(format!("{NS}_schema_migrations"))
        .fetch_one(pool)
        .await
        .map_err(persist)?;
    let v1_checksum: Option<String> = if ledger.is_some() {
        sqlx::query_scalar("SELECT checksum FROM worker_registry_schema_migrations WHERE bundle_id = $1 AND version = 1")
        .bind(BUNDLE_ID)
        .fetch_optional(pool)
        .await
        .map_err(persist)?
    } else {
        None
    };
    postgres_bundles(v1_checksum.as_deref()).map_err(persist)
}

fn postgres_bundles(
    v1_checksum: Option<&str>,
) -> Result<(MigrationBundle, MigrationBundle), MigrationError> {
    Ok((
        selected_registry_bundle(v1_checksum)?,
        converged_registry_bundle()?,
    ))
}

pub struct PostgresWorkerDirectory {
    pool: PgPool,
    read_pool: PgPool,
}

enum Mutation {
    Heartbeat {
        heartbeat: WorkerHeartbeat,
        now_ms: u64,
        ttl_ms: u64,
    },
    BeginDrain {
        deadline_ms: u64,
    },
    Deregister,
    Expire {
        now_ms: u64,
    },
}

impl PostgresWorkerDirectory {
    fn pool_options(max_connections: u32) -> PgPoolOptions {
        awaken_sql_storage::postgres_pool_options().max_connections(max_connections)
    }

    pub async fn connect(url: &str, max_connections: u32) -> Result<Self, RegistryError> {
        let pool = Self::pool_options(max_connections)
            .connect(url)
            .await
            .map_err(persist)?;
        Self::with_pool(pool).await
    }

    /// Connect to a registry schema already applied by the deployment migration
    /// phase. This path verifies the ledger and never executes DDL.
    pub async fn connect_existing(url: &str, max_connections: u32) -> Result<Self, RegistryError> {
        let pool = Self::pool_options(max_connections)
            .connect(url)
            .await
            .map_err(persist)?;
        Self::with_existing_pool(pool).await
    }

    pub async fn with_pool(pool: PgPool) -> Result<Self, RegistryError> {
        Self::with_read_pool(pool.clone(), pool).await
    }

    /// Keep Registry mutations and admission guards on `pool`, while dependent
    /// observations use `read_pool`. Both bounded pools must select the same
    /// PostgreSQL primary and schema through the same connection configuration.
    /// A separate pool instance keeps reads available while guards retain slots.
    pub async fn with_read_pool(pool: PgPool, read_pool: PgPool) -> Result<Self, RegistryError> {
        let (published, converged) = selected_bundles(&pool).await?;
        let runner = awaken_scoped_migration::postgres::PostgresMigrationRunner::with_prefix(
            pool.clone(),
            NS,
        )
        .map_err(persist)?;
        runner.run_bundle(&published).await.map_err(persist)?;
        runner.run_bundle(&converged).await.map_err(persist)?;
        Ok(Self { pool, read_pool })
    }

    /// Wrap a shared pool after verifying its externally-owned migration ledger.
    pub async fn with_existing_pool(pool: PgPool) -> Result<Self, RegistryError> {
        Self::with_existing_read_pool(pool.clone(), pool).await
    }

    /// Select a separate bounded observation pool after externally applied
    /// migrations. Both pools must address the same primary and schema.
    pub async fn with_existing_read_pool(
        pool: PgPool,
        read_pool: PgPool,
    ) -> Result<Self, RegistryError> {
        let (published, converged) = selected_bundles(&pool).await?;
        let runner = awaken_scoped_migration::postgres::PostgresMigrationRunner::with_prefix(
            pool.clone(),
            NS,
        )
        .map_err(persist)?;
        runner.verify_bundle(&published).await.map_err(persist)?;
        runner.verify_bundle(&converged).await.map_err(persist)?;
        Ok(Self { pool, read_pool })
    }

    /// The original authority pool used by mutations and incarnation guards.
    #[must_use]
    pub fn pool(&self) -> PgPool {
        self.pool.clone()
    }

    async fn lock_slot(conn: &mut PgConnection, worker_id: &str) -> Result<(), RegistryError> {
        sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1, 0))")
            .bind(worker_id)
            .execute(conn)
            .await
            .map_err(persist)?;
        Ok(())
    }

    async fn read(
        conn: &mut PgConnection,
        worker_id: &str,
    ) -> Result<Option<RegisteredWorker>, RegistryError> {
        // WORKER_COLUMNS is the fixed codec column list; worker identity is bound.
        let row = sqlx::query(sqlx::AssertSqlSafe(format!(
            "SELECT {WORKER_COLUMNS} FROM worker_registry_worker WHERE worker_id = $1 ORDER BY generation DESC LIMIT 1 FOR UPDATE"
        )))
        .bind(worker_id)
        .fetch_optional(conn)
        .await
        .map_err(persist)?;
        row.map(|row| decode(encoded_row(&row))).transpose()
    }

    async fn read_incarnation(
        conn: &mut PgConnection,
        identity: &WorkerIdentity,
        for_update: bool,
    ) -> Result<Option<RegisteredWorker>, RegistryError> {
        let generation = durable_i64("generation", identity.generation)?;
        let suffix = if for_update { " FOR UPDATE" } else { "" };
        // The only fragments are fixed codec columns and the two literal lock
        // suffixes above. Every identity coordinate is a bind parameter.
        let row = sqlx::query(sqlx::AssertSqlSafe(format!(
            "SELECT {WORKER_COLUMNS} FROM worker_registry_worker WHERE worker_id = $1 AND generation = $2 AND incarnation_id = $3{suffix}"
        )))
        .bind(&identity.worker_id)
        .bind(generation)
        .bind(&identity.incarnation_id)
        .fetch_optional(conn)
        .await
        .map_err(persist)?;
        row.map(|row| decode(encoded_row(&row))).transpose()
    }

    async fn write(
        conn: &mut PgConnection,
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
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14, $15, $16, $17, $18, $19) \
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
        .execute(conn)
        .await
        .map_err(persist)?;
        Ok(())
    }

    async fn mutate(
        &self,
        identity: &WorkerIdentity,
        mutation: Mutation,
    ) -> Result<RegistryMutation, RegistryError> {
        let mut tx = self.pool.begin().await.map_err(persist)?;
        Self::lock_slot(&mut tx, &identity.worker_id).await?;
        let current = Self::read(&mut tx, &identity.worker_id).await?;
        let (next, outcome) = match mutation {
            Mutation::Heartbeat {
                heartbeat,
                now_ms,
                ttl_ms,
            } => transition::heartbeat(current.as_ref(), identity, heartbeat, now_ms, ttl_ms)?,
            Mutation::BeginDrain { deadline_ms } => {
                transition::begin_drain(current.as_ref(), identity, deadline_ms)
            }
            Mutation::Deregister => transition::deregister(current.as_ref(), identity),
            Mutation::Expire { now_ms } => transition::expire(current.as_ref(), identity, now_ms),
        };
        if let Some(next) = next {
            Self::write(&mut tx, &next).await?;
        }
        tx.commit().await.map_err(persist)?;
        Ok(outcome)
    }
}

fn persist(error: impl std::fmt::Display) -> RegistryError {
    RegistryError::Persistence(error.to_string())
}

#[async_trait]
impl WorkerObservationSource for PostgresWorkerDirectory {
    async fn list(&self) -> Result<Vec<RegisteredWorker>, RegistryError> {
        let rows = sqlx::query(current_workers_query())
            .fetch_all(&self.read_pool)
            .await
            .map_err(persist)?;
        rows.into_iter()
            .map(|row| decode(encoded_row(&row)))
            .collect()
    }
}

#[async_trait::async_trait]
impl awaken_worker_contract::WorkerCurrentSource for PostgresWorkerDirectory {
    async fn current(&self, worker_id: &str) -> Result<Option<RegisteredWorker>, RegistryError> {
        // WORKER_COLUMNS is repository-owned; worker_id remains a bound value.
        let row = sqlx::query(sqlx::AssertSqlSafe(format!(
            "SELECT {WORKER_COLUMNS} FROM worker_registry_worker WHERE worker_id = $1 ORDER BY generation DESC LIMIT 1"
        )))
        .bind(worker_id)
        .fetch_optional(&self.read_pool)
        .await
        .map_err(persist)?;
        row.map(|row| decode(encoded_row(&row))).transpose()
    }
}

#[async_trait::async_trait]
impl awaken_worker_contract::WorkerIncarnationSource for PostgresWorkerDirectory {
    async fn incarnation(
        &self,
        identity: &WorkerIdentity,
    ) -> Result<Option<RegisteredWorker>, RegistryError> {
        let mut conn = self.read_pool.acquire().await.map_err(persist)?;
        Self::read_incarnation(&mut conn, identity, false).await
    }
}

#[async_trait]
impl WorkerDirectory for PostgresWorkerDirectory {
    async fn lock_incarnation(
        &self,
        identity: &WorkerIdentity,
    ) -> Result<Option<awaken_worker_contract::WorkerIncarnationGuard>, RegistryError> {
        let mut tx = self.pool.begin().await.map_err(persist)?;
        Self::lock_slot(&mut tx, &identity.worker_id).await?;
        let current = Self::read(&mut tx, &identity.worker_id).await?;
        let Some(record) = current.filter(|r| r.snapshot.identity == *identity) else {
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
        let mut tx = self.pool.begin().await.map_err(persist)?;
        Self::lock_slot(&mut tx, &worker_id).await?;
        let current = Self::read(&mut tx, &worker_id).await?;
        let (incarnation_seen, complete): (bool, bool) = sqlx::query_as(
            "SELECT EXISTS(SELECT 1 FROM worker_registry_worker WHERE worker_id=$1 AND incarnation_id=$2), \
             EXISTS(SELECT 1 FROM worker_registry_worker WHERE worker_id=$1 AND generation=1)",
        ).bind(&worker_id).bind(&registration.incarnation_id)
            .fetch_one(&mut *tx).await.map_err(persist)?;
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
        Ok(outcome.current)
    }

    async fn heartbeat(
        &self,
        identity: &WorkerIdentity,
        heartbeat: WorkerHeartbeat,
        now_ms: u64,
        ttl_ms: u64,
    ) -> Result<RegistryMutation, RegistryError> {
        self.mutate(
            identity,
            Mutation::Heartbeat {
                heartbeat,
                now_ms,
                ttl_ms,
            },
        )
        .await
    }

    async fn begin_drain(
        &self,
        identity: &WorkerIdentity,
        deadline_ms: u64,
    ) -> Result<RegistryMutation, RegistryError> {
        self.mutate(identity, Mutation::BeginDrain { deadline_ms })
            .await
    }

    async fn mark_quiesced(
        &self,
        mut guard: awaken_worker_contract::WorkerIncarnationGuard,
        occupies_physical_slot: bool,
    ) -> Result<RegistryMutation, RegistryError> {
        let identity = guard.snapshot().identity.clone();
        // Decide inside the transaction that holds this Worker's slot lock,
        // the one physical admission installs its slot in.
        let Some((mut tx, pool)) =
            guard.take_resource::<(sqlx::Transaction<'static, sqlx::Postgres>, PgPool)>()
        else {
            return Err(RegistryError::Persistence(
                "quiescence requires this Registry's own incarnation exclusion".into(),
            ));
        };
        if !std::sync::Arc::ptr_eq(&pool.connect_options(), &self.pool.connect_options()) {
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
        Ok(outcome)
    }

    async fn deregister(
        &self,
        identity: &WorkerIdentity,
    ) -> Result<RegistryMutation, RegistryError> {
        self.mutate(identity, Mutation::Deregister).await
    }

    async fn expire_incarnation(
        &self,
        identity: &WorkerIdentity,
        now_ms: u64,
    ) -> Result<RegistryMutation, RegistryError> {
        durable_i64("now_ms", now_ms)?;
        self.mutate(identity, Mutation::Expire { now_ms }).await
    }

    async fn record_process_exit(
        &self,
        identity: &WorkerIdentity,
        receipt: WorkerProcessExit,
    ) -> Result<RegistryMutation, RegistryError> {
        receipt.validate()?;
        let mut tx = self.pool.begin().await.map_err(persist)?;
        Self::lock_slot(&mut tx, &identity.worker_id).await?;
        let record = Self::read_incarnation(&mut tx, identity, true).await?;
        let (next, outcome) = transition::record_process_exit(record.as_ref(), identity, receipt)?;
        if let Some(next) = next {
            Self::write(&mut tx, &next).await?;
        }
        tx.commit().await.map_err(persist)?;
        Ok(outcome)
    }
}

fn encoded_row(row: &sqlx::postgres::PgRow) -> EncodedWorkerRow {
    EncodedWorkerRow {
        worker_id: row.get("worker_id"),
        incarnation_id: row.get("incarnation_id"),
        generation: row.get("generation"),
        state: row.get("state"),
        manifest_json: row.get("manifest_json"),
        capability_fingerprint: row.get("capability_fingerprint"),
        in_flight: row.get("in_flight"),
        warm_environment_shapes_json: row.get("warm_environment_shapes_json"),
        credential_observations_json: row.get("credential_observations_json"),
        acp_capability_observations_json: row.get("acp_capability_observations_json"),
        expires_at_ms: row.get("expires_at_ms"),
        heartbeat_sequence: row.get("heartbeat_sequence"),
        observation_sequence: row.get("observation_sequence"),
        registered_at_ms: row.get("registered_at_ms"),
        heartbeat_at_ms: row.get("heartbeat_at_ms"),
        drain_deadline_ms: row.get("drain_deadline_ms"),
        process_exit_json: row.get("process_exit_json"),
        create_ledger_json: row.get("create_ledger_json"),
        source_retention_json: row.get("source_retention_json"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn connection_budget_is_the_explicit_composition_input() {
        // Cause/effect graph: C1=composition-resolved connection budget;
        // E1=the registry pool uses exactly C1. Decision table: R1 budget 1 ->
        // one connection; R2 production pressure budget 32 -> 32 connections.
        // There is deliberately no omitted/default rule: every production caller
        // must pass the same deployment policy used by sibling runtime stores.
        assert_eq!(
            PostgresWorkerDirectory::pool_options(1).get_max_connections(),
            1,
            "R1"
        );
        assert_eq!(
            PostgresWorkerDirectory::pool_options(32).get_max_connections(),
            32,
            "R2"
        );
    }
}
