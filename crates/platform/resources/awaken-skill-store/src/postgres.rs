// @formal evidence skill.pinned_version_survives_retirement
//! Postgres [`SkillStore`] over the crate's `skill_store` migration scope — the
//! multi-node sibling of the sqlite backend, the same portable bundle.
#![cfg_attr(
    not(test),
    deny(
        clippy::cast_possible_wrap,
        clippy::cast_sign_loss,
        clippy::cast_possible_truncation
    )
)]

mod migration_profiles;

use awaken_scoped_migration::{MigrationBundle, MigrationError};
use sqlx::Row;
use sqlx::postgres::PgPool;

use crate::schema::{BUNDLE_ID, converged_skill_store_bundle, selected_skill_store_bundle};
use crate::{
    SkillAggregate, SkillDefinition, SkillStore, SkillStoreError, SkillVersion, append_to,
    decode_aggregate, encode_aggregate, remove_version_from,
};

const NS: &str = "skill_store";

/// Errors from connecting or migrating the Postgres store.
#[derive(Debug, thiserror::Error)]
pub enum PgStoreError {
    #[error("connect: {0}")]
    Connect(String),
    #[error("migrate: {0}")]
    Migrate(String),
}

/// Apply the `skill_store` scoped migration bundle to `pool` (idempotent).
async fn run_migrations(pool: &PgPool) -> Result<(), PgStoreError> {
    let (published, converged) = selected_bundles(pool).await?;
    let runner =
        awaken_scoped_migration::postgres::PostgresMigrationRunner::with_prefix(pool.clone(), NS)
            .map_err(|error| PgStoreError::Migrate(error.to_string()))?;
    runner
        .run_bundle(&published)
        .await
        .map_err(|error| PgStoreError::Migrate(error.to_string()))?;
    runner
        .run_bundle(&converged)
        .await
        .map_err(|error| PgStoreError::Migrate(error.to_string()))?;
    Ok(())
}

/// Verify the externally-owned `skill_store` bundle without executing DDL.
async fn verify_migrations(pool: &PgPool) -> Result<(), PgStoreError> {
    let (published, converged) = selected_bundles(pool).await?;
    let runner =
        awaken_scoped_migration::postgres::PostgresMigrationRunner::with_prefix(pool.clone(), NS)
            .map_err(|error| PgStoreError::Migrate(error.to_string()))?;
    runner
        .verify_bundle(&published)
        .await
        .map_err(|error| PgStoreError::Migrate(error.to_string()))?;
    runner
        .verify_bundle(&converged)
        .await
        .map_err(|error| PgStoreError::Migrate(error.to_string()))?;
    Ok(())
}

async fn selected_bundles(
    pool: &PgPool,
) -> Result<(MigrationBundle, MigrationBundle), PgStoreError> {
    let ledger: Option<String> = sqlx::query_scalar("SELECT to_regclass($1)::text")
        .bind(format!("{NS}_schema_migrations"))
        .fetch_one(pool)
        .await
        .map_err(|error| PgStoreError::Migrate(error.to_string()))?;
    let v1_checksum: Option<String> = if ledger.is_some() {
        sqlx::query_scalar("SELECT checksum FROM skill_store_schema_migrations WHERE bundle_id = $1 AND version = 1")
        .bind(BUNDLE_ID)
        .fetch_optional(pool)
        .await
        .map_err(|error| PgStoreError::Migrate(error.to_string()))?
    } else {
        None
    };
    postgres_bundles(v1_checksum.as_deref())
        .map_err(|error| PgStoreError::Migrate(error.to_string()))
}

fn postgres_bundles(
    v1_checksum: Option<&str>,
) -> Result<(MigrationBundle, MigrationBundle), MigrationError> {
    Ok((
        selected_skill_store_bundle(v1_checksum)?,
        converged_skill_store_bundle()?,
    ))
}

fn storage(err: impl std::fmt::Display) -> SkillStoreError {
    SkillStoreError::Indeterminate {
        detail: err.to_string(),
    }
}

/// A Postgres-backed [`SkillStore`].
pub struct PgSkillStore {
    pool: PgPool,
}

impl PgSkillStore {
    /// Connect and apply the skill-store migrations under the `skill_store`
    /// namespace (one-step convenience for a store-owned database).
    pub async fn connect(url: &str) -> Result<Self, PgStoreError> {
        let pool = awaken_sql_storage::postgres_pool_options()
            .connect(url)
            .await
            .map_err(|e| PgStoreError::Connect(e.to_string()))?;
        let store = Self::with_pool(pool);
        store.ensure_schema().await?;
        Ok(store)
    }

    /// Connect to an already-migrated schema without executing DDL.
    pub async fn connect_existing(url: &str) -> Result<Self, PgStoreError> {
        let pool = awaken_sql_storage::postgres_pool_options()
            .connect(url)
            .await
            .map_err(|error| PgStoreError::Connect(error.to_string()))?;
        Self::with_existing_pool(pool).await
    }

    /// Wrap an existing pool after verifying its scoped migration ledger.
    pub async fn with_existing_pool(pool: PgPool) -> Result<Self, PgStoreError> {
        verify_migrations(&pool).await?;
        Ok(Self { pool })
    }

    /// Wrap an existing pool **without migrating**. Call [`Self::ensure_schema`],
    /// or let a unified migration pipeline own the `skill_store` scope so this
    /// store reuses the caller's single database instead of a parallel schema.
    pub fn with_pool(pool: PgPool) -> Self {
        Self { pool }
    }

    /// Apply the `skill_store` scoped migration bundle (idempotent). Optional:
    /// skip it when the schema is owned externally.
    pub async fn ensure_schema(&self) -> Result<(), PgStoreError> {
        run_migrations(&self.pool).await
    }

    async fn workspace_snapshot(
        &self,
        workspace_id: &str,
    ) -> Result<Vec<SkillAggregate>, SkillStoreError> {
        const PAGE_SIZE: i64 = 32;
        let mut cursor = String::new();
        let mut aggregates = Vec::new();
        loop {
            // Keyset-paginate on `id COLLATE "C"` so a Workspace with large
            // Skill version bundles never inflates a pooled `sqlx` `PgStream`
            // read buffer to tens of MiB in one response.
            let rows = sqlx::query(
                "SELECT id, data FROM skill_store_aggregate \
                 WHERE workspace_id = $1 AND ($2 = '' OR id COLLATE \"C\" > $2 COLLATE \"C\") \
                 ORDER BY id COLLATE \"C\" \
                 LIMIT $3",
            )
            .bind(workspace_id)
            .bind(&cursor)
            .bind(PAGE_SIZE)
            .fetch_all(&self.pool)
            .await
            .map_err(storage)?;
            let batch_len = rows.len();
            if batch_len == 0 {
                break;
            }
            for row in rows {
                let id = row.try_get::<String, _>("id").map_err(storage)?;
                let data = row.try_get::<String, _>("data").map_err(storage)?;
                cursor = id.clone();
                let aggregate = decode_aggregate(data.as_bytes(), workspace_id, &id)?;
                if !aggregate.deleted {
                    aggregates.push(aggregate);
                }
            }
            if i64::try_from(batch_len).unwrap_or(i64::MAX) < PAGE_SIZE {
                break;
            }
        }
        Ok(aggregates)
    }
}

#[async_trait::async_trait]
impl SkillStore for PgSkillStore {
    async fn workspace_ids(&self) -> Result<Vec<String>, SkillStoreError> {
        sqlx::query_scalar::<_, String>(
            "SELECT DISTINCT workspace_id FROM skill_store_aggregate ORDER BY workspace_id",
        )
        .fetch_all(&self.pool)
        .await
        .map_err(storage)
    }

    async fn create(
        &self,
        definition: SkillDefinition,
        initial_version: SkillVersion,
    ) -> Result<(), SkillStoreError> {
        definition.validate_initial_version(&initial_version)?;
        let aggregate = SkillAggregate {
            definition,
            versions: std::collections::BTreeMap::from([(
                initial_version.version,
                initial_version,
            )]),
            retired_versions: Default::default(),
            deleted: false,
        };
        let data = encode_aggregate(&aggregate)?;
        sqlx::query(
            "INSERT INTO skill_store_aggregate (workspace_id, id, data) VALUES ($1, $2, $3)",
        )
        .bind(aggregate.definition.workspace_id.as_str())
        .bind(aggregate.definition.id.as_str())
        .bind(data)
        .execute(&self.pool)
        .await
        .map(|_| ())
        .map_err(|error| {
            if error
                .as_database_error()
                .and_then(|error| error.code())
                .as_deref()
                == Some("23505")
            {
                SkillStoreError::AlreadyExists(aggregate.definition.id.to_string())
            } else {
                storage(error)
            }
        })
    }

    async fn append_version(
        &self,
        workspace_id: &str,
        skill_id: &str,
        version: SkillVersion,
    ) -> Result<(), SkillStoreError> {
        let mut transaction = self.pool.begin().await.map_err(storage)?;
        let row = sqlx::query(
            "SELECT data FROM skill_store_aggregate WHERE workspace_id = $1 AND id = $2 FOR UPDATE",
        )
        .bind(workspace_id)
        .bind(skill_id)
        .fetch_optional(&mut *transaction)
        .await
        .map_err(storage)?
        .ok_or_else(|| SkillStoreError::NotFound(skill_id.into()))?;
        let data = row.try_get::<String, _>("data").map_err(storage)?;
        let mut aggregate = decode_aggregate(data.as_bytes(), workspace_id, skill_id)?;
        append_to(&mut aggregate, version)?;
        let data = encode_aggregate(&aggregate)?;
        sqlx::query(
            "UPDATE skill_store_aggregate SET data = $3 WHERE workspace_id = $1 AND id = $2",
        )
        .bind(workspace_id)
        .bind(skill_id)
        .bind(data)
        .execute(&mut *transaction)
        .await
        .map_err(storage)?;
        transaction.commit().await.map_err(storage)
    }

    async fn definition(
        &self,
        workspace_id: &str,
        skill_id: &str,
    ) -> Result<Option<SkillDefinition>, SkillStoreError> {
        Ok(self
            .load(workspace_id, skill_id)
            .await?
            .filter(|aggregate| !aggregate.deleted)
            .map(|aggregate| aggregate.definition))
    }

    async fn list_definitions(
        &self,
        workspace_id: &str,
    ) -> Result<Vec<SkillDefinition>, SkillStoreError> {
        Ok(self
            .workspace_snapshot(workspace_id)
            .await?
            .into_iter()
            .map(|aggregate| aggregate.definition)
            .collect())
    }

    async fn list_active_skill_ids(
        &self,
        workspace_id: &str,
    ) -> Result<Vec<String>, SkillStoreError> {
        const PAGE_SIZE: i64 = 256;
        let mut cursor = String::new();
        let mut ids = Vec::new();
        loop {
            let page: Vec<String> = sqlx::query_scalar(
                "SELECT id FROM skill_store_aggregate \
                 WHERE workspace_id = $1 \
                   AND ($2 = '' OR id COLLATE \"C\" > $2 COLLATE \"C\") \
                   AND COALESCE((data::jsonb->>'deleted')::boolean, false) = false \
                 ORDER BY id COLLATE \"C\" \
                 LIMIT $3",
            )
            .bind(workspace_id)
            .bind(&cursor)
            .bind(PAGE_SIZE)
            .fetch_all(&self.pool)
            .await
            .map_err(storage)?;
            let batch_len = page.len();
            if let Some(last) = page.last() {
                cursor = last.clone();
            }
            ids.extend(page);
            if i64::try_from(batch_len).unwrap_or(i64::MAX) < PAGE_SIZE {
                break;
            }
        }
        Ok(ids)
    }

    async fn snapshot_latest_versions(
        &self,
        workspace_id: &str,
    ) -> Result<Vec<SkillVersion>, SkillStoreError> {
        self.workspace_snapshot(workspace_id)
            .await?
            .into_iter()
            .map(|aggregate| {
                aggregate
                    .versions
                    .get(&aggregate.definition.latest_version)
                    .cloned()
                    .ok_or_else(|| storage("Skill latest version is missing"))
            })
            .collect()
    }

    async fn version(
        &self,
        workspace_id: &str,
        skill_id: &str,
        version: u64,
    ) -> Result<Option<SkillVersion>, SkillStoreError> {
        Ok(self
            .load(workspace_id, skill_id)
            .await?
            .and_then(|aggregate| aggregate.versions.get(&version).cloned()))
    }

    async fn list_versions(
        &self,
        workspace_id: &str,
        skill_id: &str,
    ) -> Result<Vec<SkillVersion>, SkillStoreError> {
        Ok(self
            .load(workspace_id, skill_id)
            .await?
            .filter(|aggregate| !aggregate.deleted)
            .map(|aggregate| {
                aggregate
                    .versions
                    .into_iter()
                    .filter(|(version, _)| !aggregate.retired_versions.contains(version))
                    .map(|(_, version)| version)
                    .collect()
            })
            .unwrap_or_default())
    }

    async fn delete_version(
        &self,
        workspace_id: &str,
        skill_id: &str,
        version: u64,
    ) -> Result<bool, SkillStoreError> {
        let mut transaction = self.pool.begin().await.map_err(storage)?;
        let Some(row) = sqlx::query(
            "SELECT data FROM skill_store_aggregate WHERE workspace_id = $1 AND id = $2 FOR UPDATE",
        )
        .bind(workspace_id)
        .bind(skill_id)
        .fetch_optional(&mut *transaction)
        .await
        .map_err(storage)?
        else {
            return Ok(false);
        };
        let data = row.try_get::<String, _>("data").map_err(storage)?;
        let mut aggregate = decode_aggregate(data.as_bytes(), workspace_id, skill_id)?;
        let removed = remove_version_from(
            &mut aggregate.definition,
            &aggregate.versions,
            &mut aggregate.retired_versions,
            aggregate.deleted,
            version,
        )?;
        if removed {
            let data = encode_aggregate(&aggregate)?;
            sqlx::query(
                "UPDATE skill_store_aggregate SET data = $3 WHERE workspace_id = $1 AND id = $2",
            )
            .bind(workspace_id)
            .bind(skill_id)
            .bind(data)
            .execute(&mut *transaction)
            .await
            .map_err(storage)?;
        }
        transaction.commit().await.map_err(storage)?;
        Ok(removed)
    }

    async fn delete_skill(
        &self,
        workspace_id: &str,
        skill_id: &str,
    ) -> Result<bool, SkillStoreError> {
        let Some(mut aggregate) = self.load(workspace_id, skill_id).await? else {
            return Ok(false);
        };
        if aggregate.deleted {
            return Ok(false);
        }
        aggregate.deleted = true;
        let data = encode_aggregate(&aggregate)?;
        sqlx::query(
            "UPDATE skill_store_aggregate SET data = $3 WHERE workspace_id = $1 AND id = $2",
        )
        .bind(workspace_id)
        .bind(skill_id)
        .bind(data)
        .execute(&self.pool)
        .await
        .map_err(storage)?;
        Ok(true)
    }

    async fn purge_skill(
        &self,
        workspace_id: &str,
        skill_id: &str,
    ) -> Result<u64, SkillStoreError> {
        let Some(aggregate) = self.load(workspace_id, skill_id).await? else {
            return Ok(0);
        };
        if !aggregate.deleted {
            return Err(SkillStoreError::LifecycleConflict {
                detail: "an active Skill cannot be physically reclaimed".into(),
            });
        }
        sqlx::query("DELETE FROM skill_store_aggregate WHERE workspace_id = $1 AND id = $2")
            .bind(workspace_id)
            .bind(skill_id)
            .execute(&self.pool)
            .await
            .map_err(storage)?;
        u64::try_from(aggregate.versions.len()).map_err(storage)
    }
}

impl PgSkillStore {
    async fn load(
        &self,
        workspace_id: &str,
        skill_id: &str,
    ) -> Result<Option<SkillAggregate>, SkillStoreError> {
        let row = sqlx::query(
            "SELECT data FROM skill_store_aggregate WHERE workspace_id = $1 AND id = $2",
        )
        .bind(workspace_id)
        .bind(skill_id)
        .fetch_optional(&self.pool)
        .await
        .map_err(storage)?;
        row.map(|row| {
            let data = row.try_get::<String, _>("data").map_err(storage)?;
            decode_aggregate(data.as_bytes(), workspace_id, skill_id)
        })
        .transpose()
    }
}
