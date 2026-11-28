// @formal entrypoint resource_reclamation.physical_purge_requires_zero_references_leases_and_fence
// @formal entrypoint resource_reclamation.reference_and_lease_races_fail_closed
//! PostgreSQL resource-lifecycle adapter for multi-node compositions.
//!
//! Advisory transaction locks serialize reference creation with fence changes;
//! the durable fence row survives process loss while physical deletion is in
//! progress. Neither mechanism carries authentication or authorization data.
#![cfg_attr(
    not(test),
    deny(
        clippy::cast_possible_wrap,
        clippy::cast_sign_loss,
        clippy::cast_possible_truncation
    )
)]

mod claimed_resource;
mod migration_profiles;

use std::collections::BTreeSet;

use async_trait::async_trait;
use awaken_resource_contract::{
    AcquireResourceReclamationOutcome, PutResourcePurgeOutcome, ResourceKind, ResourcePurgeError,
    ResourcePurgeIntent, ResourcePurgeRepository, ResourceReclamationFence, ResourceReference,
    ResourceReferenceIndex, ResourceReferenceKind, ResourceReferenceRecord, ResourceTarget,
};
use awaken_sql_storage::{PgConnectionBorrow, PgTransactionResource};
use sqlx::postgres::PgPool;
use sqlx::{Connection as _, Postgres, Row, Transaction};
use std::sync::Arc;

use crate::schema::{NS, REGISTRY_NS, resource_reclamation_bundle, resource_registry_bundle};
use crate::{
    ReclamationAcquisitionPlan, decode_intent, encode_intent, kind_name, parse_reference_kind,
    plan_reclamation_acquisition, prepare_replacement, reference_kind_name,
    replacement_coordinates, status_name, storage, to_i64, validate_fence_request,
    validate_reference,
};

/// Multi-node durable resource lifecycle state.
pub struct PostgresResourceStore {
    pub(crate) pool: PgPool,
    // This private selected view is exposed only as ResourceReferenceIndex.
    claimed_resource: Option<Arc<PgTransactionResource>>,
}

impl PostgresResourceStore {
    /// Connect and apply the resource-lifecycle migration bundle.
    pub async fn connect(url: &str) -> Result<Self, ResourcePurgeError> {
        let pool = awaken_sql_storage::postgres_pool_options()
            .connect(url)
            .await
            .map_err(|error| storage(format!("connect: {error}")))?;
        let store = Self::with_pool(pool);
        store.ensure_schema().await?;
        Ok(store)
    }

    /// Connect to an already-migrated schema without executing DDL.
    pub async fn connect_existing(url: &str) -> Result<Self, ResourcePurgeError> {
        let pool = awaken_sql_storage::postgres_pool_options()
            .connect(url)
            .await
            .map_err(|error| storage(format!("connect: {error}")))?;
        Self::with_existing_pool(pool).await
    }

    /// Wrap a shared pool after verifying its externally-owned migration ledger.
    pub async fn with_existing_pool(pool: PgPool) -> Result<Self, ResourcePurgeError> {
        let lifecycle =
            resource_reclamation_bundle().map_err(|error| storage(error.to_string()))?;
        awaken_scoped_migration::postgres::PostgresMigrationRunner::with_prefix(pool.clone(), NS)
            .map_err(|error| storage(error.to_string()))?
            .verify_bundle(&lifecycle)
            .await
            .map_err(|error| storage(error.to_string()))?;
        let catalog = resource_registry_bundle().map_err(|error| storage(error.to_string()))?;
        awaken_scoped_migration::postgres::PostgresMigrationRunner::with_prefix(
            pool.clone(),
            REGISTRY_NS,
        )
        .map_err(|error| storage(error.to_string()))?
        .verify_bundle(&catalog)
        .await
        .map_err(|error| storage(error.to_string()))?;
        Ok(Self::with_pool(pool))
    }

    /// Wrap a shared pool without running migrations.
    #[must_use]
    pub fn with_pool(pool: PgPool) -> Self {
        Self {
            pool,
            claimed_resource: None,
        }
    }

    async fn reference_connection(
        &self,
    ) -> Result<
        sqlx::Either<sqlx::pool::PoolConnection<Postgres>, PgConnectionBorrow<'_>>,
        ResourcePurgeError,
    > {
        if let Some(resource) = &self.claimed_resource {
            return claimed_resource::borrow_claimed_reference_connection(self, resource).await;
        }
        self.pool
            .acquire()
            .await
            .map(sqlx::Either::Left)
            .map_err(storage)
    }

    fn reference_write_completed(
        connection: &mut sqlx::Either<sqlx::pool::PoolConnection<Postgres>, PgConnectionBorrow<'_>>,
        changed: bool,
    ) -> Result<(), ResourcePurgeError> {
        if changed && let sqlx::Either::Right(connection) = connection {
            connection.record_completed_write().map_err(storage)?;
        }
        Ok(())
    }

    /// Apply the namespaced migration bundle idempotently.
    pub async fn ensure_schema(&self) -> Result<(), ResourcePurgeError> {
        let lifecycle =
            resource_reclamation_bundle().map_err(|error| storage(error.to_string()))?;
        awaken_scoped_migration::postgres::PostgresMigrationRunner::with_prefix(
            self.pool.clone(),
            NS,
        )
        .map_err(|error| storage(error.to_string()))?
        .run_bundle(&lifecycle)
        .await
        .map_err(|error| storage(error.to_string()))?;
        let catalog = resource_registry_bundle().map_err(|error| storage(error.to_string()))?;
        awaken_scoped_migration::postgres::PostgresMigrationRunner::with_prefix(
            self.pool.clone(),
            REGISTRY_NS,
        )
        .map_err(|error| storage(error.to_string()))?
        .run_bundle(&catalog)
        .await
        .map(|_| ())
        .map_err(|error| storage(error.to_string()))
    }
}

async fn lock_identity(
    transaction: &mut Transaction<'_, Postgres>,
    kind: ResourceKind,
    resource_id: &str,
) -> Result<(), ResourcePurgeError> {
    let key = format!("{}\u{1f}{resource_id}", kind_name(kind));
    sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1, 0))")
        .bind(key)
        .execute(&mut **transaction)
        .await
        .map_err(|error| storage(error.to_string()))?;
    Ok(())
}

async fn fence_owner(
    transaction: &mut Transaction<'_, Postgres>,
    target: &ResourceTarget,
) -> Result<Option<String>, ResourcePurgeError> {
    sqlx::query(
        "SELECT intent_id FROM resource_lifecycle_reclamation_fences
         WHERE resource_kind = $1 AND resource_id = $2",
    )
    .bind(kind_name(target.kind))
    .bind(&target.resource_id)
    .fetch_optional(&mut **transaction)
    .await
    .map_err(|error| storage(error.to_string()))?
    .map(|row| {
        row.try_get("intent_id")
            .map_err(|error| storage(error.to_string()))
    })
    .transpose()
}

async fn ensure_unfenced(
    transaction: &mut Transaction<'_, Postgres>,
    target: &ResourceTarget,
) -> Result<(), ResourcePurgeError> {
    if fence_owner(transaction, target).await?.is_some() {
        Err(ResourcePurgeError::ReclamationFenced {
            kind: target.kind,
            resource_id: target.resource_id.clone(),
        })
    } else {
        Ok(())
    }
}

async fn references_for_identity(
    transaction: &mut Transaction<'_, Postgres>,
    kind: ResourceKind,
    resource_id: &str,
) -> Result<Vec<ResourceReferenceRecord>, ResourcePurgeError> {
    let rows = sqlx::query(
        "SELECT workspace_id, reference_kind, reference_id FROM resource_lifecycle_references
         WHERE resource_kind = $1 AND resource_id = $2
         ORDER BY workspace_id, reference_kind, reference_id",
    )
    .bind(kind_name(kind))
    .bind(resource_id)
    .fetch_all(&mut **transaction)
    .await
    .map_err(|error| storage(error.to_string()))?;
    rows.into_iter()
        .map(|row| {
            let workspace_id: String = row.try_get("workspace_id").map_err(storage)?;
            let reference_kind: String = row.try_get("reference_kind").map_err(storage)?;
            Ok(ResourceReferenceRecord {
                target: ResourceTarget::new(workspace_id, kind, resource_id),
                reference: ResourceReference {
                    kind: parse_reference_kind(&reference_kind)?,
                    reference_id: row.try_get("reference_id").map_err(storage)?,
                },
            })
        })
        .collect()
}

#[async_trait]
impl ResourceReclamationFence for PostgresResourceStore {
    async fn acquire_reclamation(
        &self,
        intent_id: &str,
        target: &ResourceTarget,
    ) -> Result<AcquireResourceReclamationOutcome, ResourcePurgeError> {
        validate_fence_request(intent_id, target)?;
        let mut transaction = self
            .pool
            .begin()
            .await
            .map_err(|error| storage(error.to_string()))?;
        lock_identity(&mut transaction, target.kind, &target.resource_id).await?;
        let existing = fence_owner(&mut transaction, target).await?;
        let blockers = if existing.is_none() {
            references_for_identity(&mut transaction, target.kind, &target.resource_id).await?
        } else {
            Vec::new()
        };
        match plan_reclamation_acquisition(existing.as_deref(), intent_id, blockers) {
            ReclamationAcquisitionPlan::Return(outcome) => return Ok(outcome),
            ReclamationAcquisitionPlan::InstallFence => {}
        }
        sqlx::query(
            "INSERT INTO resource_lifecycle_reclamation_fences
             (resource_kind, resource_id, intent_id) VALUES ($1, $2, $3)",
        )
        .bind(kind_name(target.kind))
        .bind(&target.resource_id)
        .bind(intent_id)
        .execute(&mut *transaction)
        .await
        .map_err(|error| storage(error.to_string()))?;
        // Recheck inside the same identity-locked transaction so a database
        // trigger or storage-local hook cannot add a reference after the first
        // scan and still let physical deletion proceed. Normal writers remain
        // serialized by `lock_identity` and the durable fence.
        let blockers =
            references_for_identity(&mut transaction, target.kind, &target.resource_id).await?;
        if !blockers.is_empty() {
            sqlx::query(
                "DELETE FROM resource_lifecycle_reclamation_fences
                 WHERE resource_kind = $1 AND resource_id = $2 AND intent_id = $3",
            )
            .bind(kind_name(target.kind))
            .bind(&target.resource_id)
            .bind(intent_id)
            .execute(&mut *transaction)
            .await
            .map_err(|error| storage(error.to_string()))?;
            transaction
                .commit()
                .await
                .map_err(|error| storage(error.to_string()))?;
            return Ok(AcquireResourceReclamationOutcome::Blocked(blockers));
        }
        transaction
            .commit()
            .await
            .map_err(|error| storage(error.to_string()))?;
        Ok(AcquireResourceReclamationOutcome::Acquired)
    }

    async fn release_reclamation(
        &self,
        intent_id: &str,
        target: &ResourceTarget,
    ) -> Result<bool, ResourcePurgeError> {
        validate_fence_request(intent_id, target)?;
        let mut transaction = self
            .pool
            .begin()
            .await
            .map_err(|error| storage(error.to_string()))?;
        lock_identity(&mut transaction, target.kind, &target.resource_id).await?;
        let changed = match fence_owner(&mut transaction, target).await? {
            Some(owner) if owner == intent_id => {
                sqlx::query(
                    "DELETE FROM resource_lifecycle_reclamation_fences
                 WHERE resource_kind = $1 AND resource_id = $2 AND intent_id = $3",
                )
                .bind(kind_name(target.kind))
                .bind(&target.resource_id)
                .bind(intent_id)
                .execute(&mut *transaction)
                .await
                .map_err(|error| storage(error.to_string()))?
                .rows_affected()
                    == 1
            }
            Some(_) => return Err(ResourcePurgeError::StaleReclamationFence),
            None => false,
        };
        transaction
            .commit()
            .await
            .map_err(|error| storage(error.to_string()))?;
        Ok(changed)
    }
}

#[async_trait]
impl ResourcePurgeRepository for PostgresResourceStore {
    async fn put(
        &self,
        intent: ResourcePurgeIntent,
    ) -> Result<PutResourcePurgeOutcome, ResourcePurgeError> {
        intent.validate()?;
        let data = encode_intent(&intent)?;
        let mut transaction = self
            .pool
            .begin()
            .await
            .map_err(|error| storage(error.to_string()))?;
        let inserted = sqlx::query(
            "INSERT INTO resource_lifecycle_purge_intents
             (intent_id, idempotency_key, revision, status, requested_at_unix_ms,
              not_before_unix_ms, lease_expires_at_unix_ms, data)
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8)
             ON CONFLICT DO NOTHING",
        )
        .bind(&intent.intent_id)
        .bind(&intent.idempotency_key)
        .bind(to_i64(intent.revision)?)
        .bind(status_name(intent.status))
        .bind(to_i64(intent.requested_at_unix_ms)?)
        .bind(to_i64(intent.not_before_unix_ms)?)
        .bind(intent.lease_expires_at_unix_ms.map(to_i64).transpose()?)
        .bind(data)
        .execute(&mut *transaction)
        .await
        .map_err(|error| storage(error.to_string()))?
        .rows_affected()
            == 1;
        if inserted {
            transaction
                .commit()
                .await
                .map_err(|error| storage(error.to_string()))?;
            return Ok(PutResourcePurgeOutcome::Inserted);
        }
        let row = sqlx::query(
            "SELECT data FROM resource_lifecycle_purge_intents
             WHERE intent_id = $1 OR idempotency_key = $2 LIMIT 1",
        )
        .bind(&intent.intent_id)
        .bind(&intent.idempotency_key)
        .fetch_one(&mut *transaction)
        .await
        .map_err(|error| storage(error.to_string()))?;
        let existing = decode_intent(row.try_get("data").map_err(storage)?)?;
        if existing.same_request(&intent) {
            Ok(PutResourcePurgeOutcome::Existing)
        } else {
            Err(ResourcePurgeError::IdempotencyConflict(
                intent.idempotency_key,
            ))
        }
    }

    async fn get(
        &self,
        intent_id: &str,
    ) -> Result<Option<ResourcePurgeIntent>, ResourcePurgeError> {
        sqlx::query("SELECT data FROM resource_lifecycle_purge_intents WHERE intent_id = $1")
            .bind(intent_id)
            .fetch_optional(&self.pool)
            .await
            .map_err(|error| storage(error.to_string()))?
            .map(|row| {
                let data: String = row.try_get("data").map_err(storage)?;
                decode_intent(&data)
            })
            .transpose()
    }

    async fn recoverable(
        &self,
        now_unix_ms: u64,
        limit: usize,
    ) -> Result<Vec<ResourcePurgeIntent>, ResourcePurgeError> {
        let rows = sqlx::query(
            "SELECT data FROM resource_lifecycle_purge_intents
             WHERE status NOT IN ('completed', 'terminal_failed')
               AND not_before_unix_ms <= $1
               AND (lease_expires_at_unix_ms IS NULL OR lease_expires_at_unix_ms <= $1)
             ORDER BY requested_at_unix_ms, intent_id LIMIT $2",
        )
        .bind(to_i64(now_unix_ms)?)
        .bind(to_i64(limit as u64)?)
        .fetch_all(&self.pool)
        .await
        .map_err(|error| storage(error.to_string()))?;
        rows.into_iter()
            .map(|row| {
                let data: String = row.try_get("data").map_err(storage)?;
                decode_intent(&data)
            })
            .collect()
    }

    async fn save(
        &self,
        expected_revision: u64,
        intent: ResourcePurgeIntent,
    ) -> Result<(), ResourcePurgeError> {
        intent.validate()?;
        let changed = sqlx::query(
            "UPDATE resource_lifecycle_purge_intents
             SET revision = $3, status = $4, lease_expires_at_unix_ms = $5, data = $6
             WHERE intent_id = $1 AND revision = $2",
        )
        .bind(&intent.intent_id)
        .bind(to_i64(expected_revision)?)
        .bind(to_i64(intent.revision)?)
        .bind(status_name(intent.status))
        .bind(intent.lease_expires_at_unix_ms.map(to_i64).transpose()?)
        .bind(encode_intent(&intent)?)
        .execute(&self.pool)
        .await
        .map_err(|error| storage(error.to_string()))?
        .rows_affected();
        if changed == 1 {
            Ok(())
        } else if self.get(&intent.intent_id).await?.is_some() {
            Err(ResourcePurgeError::RevisionConflict(intent.intent_id))
        } else {
            Err(ResourcePurgeError::NotFound(intent.intent_id))
        }
    }
}

#[async_trait]
impl ResourceReferenceIndex for PostgresResourceStore {
    fn prepare_reference_index(
        self: Arc<Self>,
        resource: Option<Arc<dyn std::any::Any + Send + Sync>>,
    ) -> Result<Arc<dyn ResourceReferenceIndex>, ResourcePurgeError> {
        if resource.is_none() && self.claimed_resource.is_none() {
            return Ok(self);
        }
        claimed_resource::prepare_claimed_reference_index(self, resource)
    }

    async fn add_reference(
        &self,
        record: ResourceReferenceRecord,
    ) -> Result<bool, ResourcePurgeError> {
        validate_reference(&record)?;
        let mut connection = self.reference_connection().await?;
        let mut transaction = connection
            .begin()
            .await
            .map_err(|error| storage(error.to_string()))?;
        lock_identity(
            &mut transaction,
            record.target.kind,
            &record.target.resource_id,
        )
        .await?;
        ensure_unfenced(&mut transaction, &record.target).await?;
        let changed = sqlx::query(
            "INSERT INTO resource_lifecycle_references
             (workspace_id, resource_kind, resource_id, reference_kind, reference_id)
             VALUES ($1, $2, $3, $4, $5) ON CONFLICT DO NOTHING",
        )
        .bind(&record.target.workspace_id)
        .bind(kind_name(record.target.kind))
        .bind(&record.target.resource_id)
        .bind(reference_kind_name(record.reference.kind))
        .bind(&record.reference.reference_id)
        .execute(&mut *transaction)
        .await
        .map_err(|error| storage(error.to_string()))?
        .rows_affected()
            == 1;
        transaction
            .commit()
            .await
            .map_err(|error| storage(error.to_string()))?;
        Self::reference_write_completed(&mut connection, changed)?;
        Ok(changed)
    }

    async fn remove_reference(
        &self,
        record: &ResourceReferenceRecord,
    ) -> Result<bool, ResourcePurgeError> {
        validate_reference(record)?;
        let mut connection = self.reference_connection().await?;
        let changed = sqlx::query(
            "DELETE FROM resource_lifecycle_references
             WHERE workspace_id = $1 AND resource_kind = $2 AND resource_id = $3
               AND reference_kind = $4 AND reference_id = $5",
        )
        .bind(&record.target.workspace_id)
        .bind(kind_name(record.target.kind))
        .bind(&record.target.resource_id)
        .bind(reference_kind_name(record.reference.kind))
        .bind(&record.reference.reference_id)
        .execute(&mut *connection)
        .await
        .map_err(|error| storage(error.to_string()))?
        .rows_affected()
            == 1;
        Self::reference_write_completed(&mut connection, changed)?;
        Ok(changed)
    }

    async fn replace_references(
        &self,
        kind: ResourceReferenceKind,
        reference_id: &str,
        records: Vec<ResourceReferenceRecord>,
    ) -> Result<(), ResourcePurgeError> {
        let records = prepare_replacement(kind, reference_id, records)?;
        let mut connection = self.reference_connection().await?;
        let mut transaction = connection
            .begin()
            .await
            .map_err(|error| storage(error.to_string()))?;
        let identities: BTreeSet<_> = records
            .iter()
            .map(|record| (record.target.kind, record.target.resource_id.as_str()))
            .collect();
        for (resource_kind, resource_id) in identities {
            lock_identity(&mut transaction, resource_kind, resource_id).await?;
            let target = records
                .iter()
                .find(|record| {
                    record.target.kind == resource_kind && record.target.resource_id == resource_id
                })
                .map(|record| &record.target)
                .expect("identity came from records");
            ensure_unfenced(&mut transaction, target).await?;
        }
        let existing = sqlx::query(
            "SELECT workspace_id, resource_kind, resource_id
             FROM resource_lifecycle_references
             WHERE reference_kind = $1 AND reference_id = $2",
        )
        .bind(reference_kind_name(kind))
        .bind(reference_id)
        .fetch_all(&mut *transaction)
        .await
        .map_err(|error| storage(error.to_string()))?
        .into_iter()
        .map(|row| {
            Ok((
                row.try_get("workspace_id").map_err(storage)?,
                row.try_get("resource_kind").map_err(storage)?,
                row.try_get("resource_id").map_err(storage)?,
            ))
        })
        .collect::<Result<BTreeSet<_>, ResourcePurgeError>>()?;
        if existing == replacement_coordinates(&records) {
            transaction
                .commit()
                .await
                .map_err(|error| storage(error.to_string()))?;
            return Ok(());
        }
        sqlx::query("DELETE FROM resource_lifecycle_references WHERE reference_kind = $1 AND reference_id = $2")
        .bind(reference_kind_name(kind))
        .bind(reference_id)
        .execute(&mut *transaction)
        .await
        .map_err(|error| storage(error.to_string()))?;
        for record in records {
            sqlx::query(
                "INSERT INTO resource_lifecycle_references
                 (workspace_id, resource_kind, resource_id, reference_kind, reference_id)
                 VALUES ($1, $2, $3, $4, $5)",
            )
            .bind(record.target.workspace_id)
            .bind(kind_name(record.target.kind))
            .bind(record.target.resource_id)
            .bind(reference_kind_name(record.reference.kind))
            .bind(record.reference.reference_id)
            .execute(&mut *transaction)
            .await
            .map_err(|error| storage(error.to_string()))?;
        }
        transaction
            .commit()
            .await
            .map_err(|error| storage(error.to_string()))?;
        Self::reference_write_completed(&mut connection, true)
    }

    async fn references(
        &self,
        target: &ResourceTarget,
    ) -> Result<Vec<ResourceReference>, ResourcePurgeError> {
        let mut connection = self.reference_connection().await?;
        let rows = sqlx::query(
            "SELECT reference_kind, reference_id FROM resource_lifecycle_references
             WHERE workspace_id = $1 AND resource_kind = $2 AND resource_id = $3
             ORDER BY reference_kind, reference_id",
        )
        .bind(&target.workspace_id)
        .bind(kind_name(target.kind))
        .bind(&target.resource_id)
        .fetch_all(&mut *connection)
        .await
        .map_err(|error| storage(error.to_string()))?;
        rows.into_iter()
            .map(|row| {
                let kind: String = row.try_get("reference_kind").map_err(storage)?;
                Ok(ResourceReference {
                    kind: parse_reference_kind(&kind)?,
                    reference_id: row.try_get("reference_id").map_err(storage)?,
                })
            })
            .collect()
    }

    async fn references_for_resource(
        &self,
        kind: ResourceKind,
        resource_id: &str,
    ) -> Result<Vec<ResourceReferenceRecord>, ResourcePurgeError> {
        let mut connection = self.reference_connection().await?;
        let mut transaction = connection
            .begin()
            .await
            .map_err(|error| storage(error.to_string()))?;
        references_for_identity(&mut transaction, kind, resource_id).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn reference(workspace: &str, resource_id: &str) -> ResourceReferenceRecord {
        ResourceReferenceRecord {
            target: ResourceTarget::new(workspace, ResourceKind::File, resource_id),
            reference: ResourceReference {
                kind: ResourceReferenceKind::WorkspaceOwnership,
                reference_id: format!("ownership-{workspace}"),
            },
        }
    }

    #[tokio::test]
    async fn live_postgres_verify_is_fail_closed_and_read_only() {
        use sqlx::Executor;
        use sqlx::postgres::PgPoolOptions;

        let Some(url) = awaken_reliability_testkit::postgres_fixture_url() else {
            return;
        };
        let admin = PgPool::connect(&url).await.unwrap();
        let _ = admin
            .execute("DROP SCHEMA IF EXISTS t_resource_verify CASCADE")
            .await;
        admin
            .execute("CREATE SCHEMA t_resource_verify")
            .await
            .unwrap();
        admin.close().await;
        let pool = PgPoolOptions::new()
            .after_connect(|connection, _| {
                Box::pin(async move {
                    connection
                        .execute("SET search_path = t_resource_verify")
                        .await?;
                    Ok(())
                })
            })
            .connect(&url)
            .await
            .unwrap();

        // Causal graph: application verify reads the ledger and either serves
        // or fails; only the migration phase may create the ledger and tables.
        // | ledger | operation | result  | schema write |
        // | absent | verify    | failure | none         |
        // | absent | migrate   | success | apply bundle |
        // | current| verify    | success | none         |
        assert!(
            PostgresResourceStore::with_existing_pool(pool.clone())
                .await
                .is_err()
        );
        let ledger_after_verify: Option<String> =
            sqlx::query_scalar("SELECT to_regclass('resource_lifecycle_schema_migrations')::text")
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(ledger_after_verify, None, "verify never creates its ledger");

        let migrated = PostgresResourceStore::with_pool(pool.clone());
        migrated.ensure_schema().await.unwrap();
        PostgresResourceStore::with_existing_pool(pool)
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn live_postgres_serializes_references_with_reclamation_fences() {
        let Some(url) = awaken_reliability_testkit::postgres_fixture_url() else {
            return;
        };
        let store = PostgresResourceStore::connect(&url).await.unwrap();
        let suffix = format!(
            "{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        );
        let resource_id = format!("resource-store-test-{suffix}");
        let intent_id = format!("intent-{suffix}");
        let a = reference("workspace-a", &resource_id);
        let b = reference("workspace-b", &resource_id);
        assert!(store.add_reference(a.clone()).await.unwrap());
        assert!(matches!(
            store
                .acquire_reclamation(&intent_id, &a.target)
                .await
                .unwrap(),
            AcquireResourceReclamationOutcome::Blocked(rows) if rows == vec![a.clone()]
        ));
        assert!(store.remove_reference(&a).await.unwrap());
        assert_eq!(
            store
                .acquire_reclamation(&intent_id, &a.target)
                .await
                .unwrap(),
            AcquireResourceReclamationOutcome::Acquired
        );
        assert!(matches!(
            store.add_reference(b.clone()).await,
            Err(ResourcePurgeError::ReclamationFenced { .. })
        ));
        assert!(
            store
                .release_reclamation(&intent_id, &a.target)
                .await
                .unwrap()
        );
        assert!(store.add_reference(b.clone()).await.unwrap());
        assert!(store.remove_reference(&b).await.unwrap());

        for ordinal in 0..16 {
            let race_id = format!("{resource_id}-race-{ordinal}");
            let race_intent = format!("{intent_id}-race-{ordinal}");
            let row = reference("workspace-race", &race_id);
            let (fence, reference_write) = tokio::join!(
                store.acquire_reclamation(&race_intent, &row.target),
                store.add_reference(row.clone())
            );
            match (fence.unwrap(), reference_write) {
                (
                    AcquireResourceReclamationOutcome::Acquired,
                    Err(ResourcePurgeError::ReclamationFenced { .. }),
                ) => {
                    assert!(
                        store
                            .release_reclamation(&race_intent, &row.target)
                            .await
                            .unwrap()
                    );
                }
                (AcquireResourceReclamationOutcome::Blocked(rows), Ok(true)) => {
                    assert_eq!(rows, vec![row.clone()]);
                    assert!(store.remove_reference(&row).await.unwrap());
                }
                other => panic!("reference/fence race admitted an invalid result: {other:?}"),
            }
        }
    }

    #[tokio::test]
    async fn live_postgres_identical_reference_replacement_is_a_storage_noop() {
        /* PostgreSQL replacement cause/effect graph: C1 one holder has an exact
         * durable set; C2 the caller repeats the normalized set; C3 no
         * reclamation fence conflicts. Effects: E1 the existing MVCC row keeps
         * its xmin/ctid identity; E2 reads retain the same safety edge. This is
         * the PostgreSQL realization of N1-N2 in the adapter conformance test,
         * not a second replacement policy.
         *
         * | Rule | requested set | fence | Effect |
         * |---|---|---|---|
         * | P1 | exact repeat | absent | E1 + E2 |
         */
        let Some(url) = awaken_reliability_testkit::postgres_fixture_url() else {
            return;
        };
        let store = PostgresResourceStore::connect(&url).await.unwrap();
        let suffix = format!(
            "{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        );
        let holder = format!("stable-session-{suffix}");
        let row = ResourceReferenceRecord {
            target: ResourceTarget::new("workspace-noop", ResourceKind::File, &suffix),
            reference: ResourceReference {
                kind: ResourceReferenceKind::SessionBinding,
                reference_id: holder.clone(),
            },
        };
        store
            .replace_references(
                ResourceReferenceKind::SessionBinding,
                &holder,
                vec![row.clone()],
            )
            .await
            .expect("P1 initial set");
        let identity_query = "SELECT xmin::text, ctid::text FROM resource_lifecycle_references
             WHERE reference_kind = $1 AND reference_id = $2";
        let before = sqlx::query_as::<_, (String, String)>(identity_query)
            .bind(reference_kind_name(ResourceReferenceKind::SessionBinding))
            .bind(&holder)
            .fetch_one(&store.pool)
            .await
            .unwrap();
        store
            .replace_references(
                ResourceReferenceKind::SessionBinding,
                &holder,
                vec![row.clone()],
            )
            .await
            .expect("P1 exact repeat");
        let after = sqlx::query_as::<_, (String, String)>(identity_query)
            .bind(reference_kind_name(ResourceReferenceKind::SessionBinding))
            .bind(&holder)
            .fetch_one(&store.pool)
            .await
            .unwrap();
        assert_eq!(after, before, "P1/E1");
        assert_eq!(
            store.references(&row.target).await.unwrap(),
            vec![row.reference],
            "P1/E2"
        );
    }

    #[tokio::test]
    async fn live_postgres_rehydrates_references_for_every_resource_kind() {
        // Test design — partition coverage over the complete ResourceKind enum:
        // for File, MemoryStore, Repository and Skill, Missing --add--> Referenced
        // --process restart--> Referenced. Identity queries must not alias kinds,
        // and each persisted row must round-trip with its exact target/reference.
        let Some(url) = awaken_reliability_testkit::postgres_fixture_url() else {
            return;
        };
        let suffix = format!(
            "{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        );
        let kinds = [
            ResourceKind::File,
            ResourceKind::MemoryStore,
            ResourceKind::Repository,
            ResourceKind::Skill,
        ];
        let rows = kinds
            .into_iter()
            .enumerate()
            .map(|(ordinal, kind)| ResourceReferenceRecord {
                target: ResourceTarget::new(
                    format!("workspace-{ordinal}"),
                    kind,
                    format!("all-kinds-{suffix}"),
                ),
                reference: ResourceReference {
                    kind: ResourceReferenceKind::LogicalLifecycle,
                    reference_id: format!("lifecycle-{ordinal}-{suffix}"),
                },
            })
            .collect::<Vec<_>>();

        {
            let store = PostgresResourceStore::connect(&url).await.unwrap();
            for row in &rows {
                assert!(store.add_reference(row.clone()).await.unwrap());
            }
        }
        let reopened = PostgresResourceStore::connect_existing(&url).await.unwrap();
        for row in rows {
            assert_eq!(
                reopened.references(&row.target).await.unwrap(),
                vec![row.reference.clone()]
            );
            assert_eq!(
                reopened
                    .references_for_resource(row.target.kind, &row.target.resource_id)
                    .await
                    .unwrap(),
                vec![row]
            );
        }
    }
    #[test]
    fn live_postgres_verify_is_fail_closed_and_read_only_fixture_admission() {
        awaken_reliability_testkit::assert_postgres_fixture_child_contract(
            "postgres::tests::live_postgres_verify_is_fail_closed_and_read_only",
        );
    }

    #[test]
    fn live_postgres_serializes_references_with_reclamation_fences_fixture_admission() {
        awaken_reliability_testkit::assert_postgres_fixture_child_contract(
            "postgres::tests::live_postgres_serializes_references_with_reclamation_fences",
        );
    }

    #[test]
    fn live_postgres_identical_reference_replacement_is_a_storage_noop_fixture_admission() {
        awaken_reliability_testkit::assert_postgres_fixture_child_contract(
            "postgres::tests::live_postgres_identical_reference_replacement_is_a_storage_noop",
        );
    }

    #[test]
    fn live_postgres_rehydrates_references_for_every_resource_kind_fixture_admission() {
        awaken_reliability_testkit::assert_postgres_fixture_child_contract(
            "postgres::tests::live_postgres_rehydrates_references_for_every_resource_kind",
        );
    }
}
