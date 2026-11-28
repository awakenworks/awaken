// @formal surface requirement=runtime.permission.authority_never_widens
// @formal reason: This source implements the repository-controlled permission product boundary and is
// @formal reason: classified against its product requirement; this link is not a formal-proof claim.
//! Durable SandboxExecutionPolicy versions.

mod expanded_schema;

#[cfg(any(test, feature = "test-support"))]
use std::collections::BTreeMap;

mod migration_profiles;

use async_trait::async_trait;
use awaken_provisioning_contract::{
    SandboxExecutionPolicy, SandboxExecutionPolicyError, SandboxExecutionPolicyRef,
    SandboxExecutionPolicyStore, SandboxExecutionPolicyVersion,
};
use awaken_scoped_migration::sqlite::SqliteMigrationRunner;
use awaken_scoped_migration::{Migration, MigrationBundle, MigrationError};
use awaken_sqlite_pool::EmbeddedPool;
use awaken_sqlite_pool::EmbeddedSqlite;
#[cfg(any(test, feature = "test-support"))]
use awaken_sync::InvariantLock;
use sqlx::{PgPool, Row};

const NS: &str = "sandbox_execution_policy";
const BUNDLE_ID: &str = "awaken.sandbox_execution_policy";
const CONVERGED_BUNDLE_ID: &str = "awaken.sandbox_execution_policy.converged";

/// The single portable schema authority shared by the SQLite and Postgres adapters.
fn sandbox_policy_bundle() -> Result<MigrationBundle, MigrationError> {
    MigrationBundle::new(
        BUNDLE_ID,
        vec![Migration::new(
            1,
            "current and immutable sandbox execution policy versions",
            "CREATE TABLE {prefix}_version (policy_id TEXT NOT NULL, version BIGINT NOT NULL, policy_json TEXT NOT NULL, PRIMARY KEY(policy_id, version)); \
             CREATE TABLE {prefix}_current (policy_id TEXT PRIMARY KEY, version BIGINT NOT NULL)",
        )?],
    )
}

fn selected_sandbox_policy_bundle(
    v1_checksum: Option<&str>,
) -> Result<MigrationBundle, MigrationError> {
    if v1_checksum == Some(expanded_schema::V1_CHECKSUM) {
        expanded_schema::bundle()
    } else {
        sandbox_policy_bundle()
    }
}

fn converged_sandbox_policy_bundle() -> Result<MigrationBundle, MigrationError> {
    MigrationBundle::new(
        CONVERGED_BUNDLE_ID,
        vec![Migration::new(
            1,
            "seal the converged sandbox policy migration history",
            "SELECT 1",
        )?],
    )
}

fn validate(policy: &SandboxExecutionPolicy) -> Result<(), SandboxExecutionPolicyError> {
    policy.validate()?;
    if policy.config.network.is_some() {
        return Err(SandboxExecutionPolicyError::Invalid(
            "network belongs to the Environment contract".into(),
        ));
    }
    policy
        .idle_retention
        .validate()
        .map_err(|message| SandboxExecutionPolicyError::Invalid(message.into()))?;
    Ok(())
}

#[cfg(any(test, feature = "test-support"))]
#[derive(Default)]
struct InMemoryState {
    policies: BTreeMap<String, BTreeMap<u64, SandboxExecutionPolicy>>,
    current: BTreeMap<String, u64>,
}

#[cfg(any(test, feature = "test-support"))]
#[derive(Default)]
pub struct InMemorySandboxExecutionPolicyStore(InvariantLock<InMemoryState>);

#[cfg(any(test, feature = "test-support"))]
impl InMemorySandboxExecutionPolicyStore {
    /// One mutex keeps the version map and the current pointer consistent, so
    /// a poisoned state is refused as a store failure.
    fn state(
        &self,
    ) -> Result<std::sync::MutexGuard<'_, InMemoryState>, SandboxExecutionPolicyError> {
        self.0
            .lock()
            .map_err(|poisoned| SandboxExecutionPolicyError::StoreFailed(poisoned.to_string()))
    }
}

#[async_trait]
#[cfg(any(test, feature = "test-support"))]
impl SandboxExecutionPolicyStore for InMemorySandboxExecutionPolicyStore {
    async fn create(
        &self,
        policy: SandboxExecutionPolicy,
    ) -> Result<(), SandboxExecutionPolicyError> {
        validate(&policy)?;
        if policy.version != SandboxExecutionPolicyVersion::INITIAL {
            return Err(SandboxExecutionPolicyError::VersionConflict);
        }
        let mut state = self.state()?;
        if state.current.contains_key(&policy.id.0) {
            return Err(SandboxExecutionPolicyError::VersionConflict);
        }
        state
            .current
            .insert(policy.id.0.clone(), policy.version.get());
        state
            .policies
            .entry(policy.id.0.clone())
            .or_default()
            .insert(policy.version.get(), policy);
        Ok(())
    }

    async fn publish(
        &self,
        expected_current: SandboxExecutionPolicyVersion,
        policy: SandboxExecutionPolicy,
    ) -> Result<(), SandboxExecutionPolicyError> {
        validate(&policy)?;
        let mut state = self.state()?;
        if state.current.get(&policy.id.0).copied() != Some(expected_current.get())
            || policy.version != expected_current.checked_next()?
        {
            return Err(SandboxExecutionPolicyError::VersionConflict);
        }
        state
            .current
            .insert(policy.id.0.clone(), policy.version.get());
        state
            .policies
            .entry(policy.id.0.clone())
            .or_default()
            .insert(policy.version.get(), policy);
        Ok(())
    }

    async fn get_exact(
        &self,
        reference: &SandboxExecutionPolicyRef,
    ) -> Result<SandboxExecutionPolicy, SandboxExecutionPolicyError> {
        self.state()?
            .policies
            .get(&reference.id.0)
            .and_then(|versions| versions.get(&reference.version.get()))
            .cloned()
            .ok_or(SandboxExecutionPolicyError::NotFound)
    }
}

pub struct SqliteSandboxExecutionPolicyStore {
    pool: EmbeddedPool,
}

pub struct PostgresSandboxExecutionPolicyStore {
    pool: PgPool,
}

impl PostgresSandboxExecutionPolicyStore {
    pub async fn connect(url: &str) -> Result<Self, String> {
        let pool = awaken_sql_storage::postgres_pool_options()
            .connect(url)
            .await
            .map_err(|error| error.to_string())?;
        Self::with_pool(pool).await
    }

    /// Wrap a pool and apply the canonical sandbox-policy migration bundle.
    pub async fn with_pool(pool: PgPool) -> Result<Self, String> {
        let (published, converged) = selected_bundles(&pool).await?;
        let runner = awaken_scoped_migration::postgres::PostgresMigrationRunner::with_prefix(
            pool.clone(),
            NS,
        )
        .map_err(|error| error.to_string())?;
        runner
            .run_bundle(&published)
            .await
            .map_err(|error| error.to_string())?;
        runner
            .run_bundle(&converged)
            .await
            .map_err(|error| error.to_string())?;
        Ok(Self { pool })
    }

    /// Connect to an already-provisioned schema, verifying its scoped ledger
    /// without executing startup DDL.
    pub async fn connect_existing(url: &str) -> Result<Self, String> {
        let pool = awaken_sql_storage::postgres_pool_options()
            .connect(url)
            .await
            .map_err(|error| error.to_string())?;
        Self::with_existing_pool(pool).await
    }

    /// Wrap an existing pool after verifying its scoped migration ledger.
    pub async fn with_existing_pool(pool: PgPool) -> Result<Self, String> {
        let (published, converged) = selected_bundles(&pool).await?;
        let runner = awaken_scoped_migration::postgres::PostgresMigrationRunner::with_prefix(
            pool.clone(),
            NS,
        )
        .map_err(|error| error.to_string())?;
        runner
            .verify_bundle(&published)
            .await
            .map_err(|error| error.to_string())?;
        runner
            .verify_bundle(&converged)
            .await
            .map_err(|error| error.to_string())?;
        Ok(Self { pool })
    }
}

async fn selected_bundles(pool: &PgPool) -> Result<(MigrationBundle, MigrationBundle), String> {
    let ledger: Option<String> = sqlx::query_scalar("SELECT to_regclass($1)::text")
        .bind(format!("{NS}_schema_migrations"))
        .fetch_one(pool)
        .await
        .map_err(|error| error.to_string())?;
    let v1_checksum: Option<String> = if ledger.is_some() {
        sqlx::query_scalar(
            "SELECT checksum FROM sandbox_execution_policy_schema_migrations WHERE bundle_id = $1 AND version = 1"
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

fn postgres_bundles(
    v1_checksum: Option<&str>,
) -> Result<(MigrationBundle, MigrationBundle), MigrationError> {
    Ok((
        selected_sandbox_policy_bundle(v1_checksum)?,
        converged_sandbox_policy_bundle()?,
    ))
}

#[async_trait]
impl SandboxExecutionPolicyStore for PostgresSandboxExecutionPolicyStore {
    async fn create(
        &self,
        policy: SandboxExecutionPolicy,
    ) -> Result<(), SandboxExecutionPolicyError> {
        validate(&policy)?;
        if policy.version != SandboxExecutionPolicyVersion::INITIAL {
            return Err(SandboxExecutionPolicyError::VersionConflict);
        }
        let mut tx = self.pool.begin().await.map_err(store_failed)?;
        let json = serde_json::to_string(&policy).map_err(store_failed)?;
        sqlx::query("INSERT INTO sandbox_execution_policy_version(policy_id,version,policy_json) VALUES($1,$2,$3)")
            .bind(&policy.id.0)
            .bind(as_i64(policy.version.get())?)
            .bind(json)
            .execute(&mut *tx)
            .await
            .map_err(|_| SandboxExecutionPolicyError::VersionConflict)?;
        sqlx::query(
            "INSERT INTO sandbox_execution_policy_current(policy_id,version) VALUES($1,$2)",
        )
        .bind(&policy.id.0)
        .bind(as_i64(policy.version.get())?)
        .execute(&mut *tx)
        .await
        .map_err(|_| SandboxExecutionPolicyError::VersionConflict)?;
        tx.commit().await.map_err(store_failed)
    }

    async fn publish(
        &self,
        expected_current: SandboxExecutionPolicyVersion,
        policy: SandboxExecutionPolicy,
    ) -> Result<(), SandboxExecutionPolicyError> {
        validate(&policy)?;
        if policy.version != expected_current.checked_next()? {
            return Err(SandboxExecutionPolicyError::VersionConflict);
        }
        let mut tx = self.pool.begin().await.map_err(store_failed)?;
        let changed = sqlx::query("UPDATE sandbox_execution_policy_current SET version=$1 WHERE policy_id=$2 AND version=$3")
            .bind(as_i64(policy.version.get())?)
            .bind(&policy.id.0)
            .bind(as_i64(expected_current.get())?)
            .execute(&mut *tx)
            .await
            .map_err(store_failed)?
            .rows_affected();
        if changed != 1 {
            return Err(SandboxExecutionPolicyError::VersionConflict);
        }
        let json = serde_json::to_string(&policy).map_err(store_failed)?;
        sqlx::query("INSERT INTO sandbox_execution_policy_version(policy_id,version,policy_json) VALUES($1,$2,$3)")
            .bind(&policy.id.0)
            .bind(as_i64(policy.version.get())?)
            .bind(json)
            .execute(&mut *tx)
            .await
            .map_err(|_| SandboxExecutionPolicyError::VersionConflict)?;
        tx.commit().await.map_err(store_failed)
    }

    async fn get_exact(
        &self,
        reference: &SandboxExecutionPolicyRef,
    ) -> Result<SandboxExecutionPolicy, SandboxExecutionPolicyError> {
        let row = sqlx::query("SELECT policy_json FROM sandbox_execution_policy_version WHERE policy_id=$1 AND version=$2")
            .bind(&reference.id.0)
            .bind(as_i64(reference.version.get())?)
            .fetch_optional(&self.pool)
            .await
            .map_err(store_failed)?
            .ok_or(SandboxExecutionPolicyError::NotFound)?;
        serde_json::from_str(row.get::<String, _>(0).as_str()).map_err(store_failed)
    }
}

fn store_failed(error: impl std::fmt::Display) -> SandboxExecutionPolicyError {
    SandboxExecutionPolicyError::StoreFailed(error.to_string())
}

fn as_i64(value: u64) -> Result<i64, SandboxExecutionPolicyError> {
    i64::try_from(value).map_err(store_failed)
}

impl SqliteSandboxExecutionPolicyStore {
    pub async fn open(path: &str) -> Result<Self, String> {
        let pool = EmbeddedSqlite::file(path)
            .open()
            .await
            .map_err(|error| error.to_string())?;
        let ledger_exists: bool = sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = ?1)",
        )
        .bind(format!("{NS}_schema_migrations"))
        .fetch_one(&pool)
        .await
        .map_err(|error| error.to_string())?;
        let v1_checksum: Option<String> = if ledger_exists {
            sqlx::query_scalar(
                "SELECT checksum FROM sandbox_execution_policy_schema_migrations WHERE bundle_id = ?1 AND version = 1"
            )
            .bind(BUNDLE_ID)
            .fetch_optional(&pool)
            .await
            .map_err(|error| error.to_string())?
        } else {
            None
        };
        let published = selected_sandbox_policy_bundle(v1_checksum.as_deref())
            .map_err(|error| error.to_string())?;
        let converged = converged_sandbox_policy_bundle().map_err(|error| error.to_string())?;
        let runner = SqliteMigrationRunner::with_prefix(pool.sqlx().clone(), NS)
            .map_err(|error| error.to_string())?;
        awaken_sqlite_pool::held(runner.run_bundle(&published))
            .await
            .map_err(|error| error.to_string())?;
        awaken_sqlite_pool::held(runner.run_bundle(&converged))
            .await
            .map_err(|error| error.to_string())?;
        Ok(Self { pool })
    }
}

#[async_trait]
impl SandboxExecutionPolicyStore for SqliteSandboxExecutionPolicyStore {
    async fn create(
        &self,
        policy: SandboxExecutionPolicy,
    ) -> Result<(), SandboxExecutionPolicyError> {
        validate(&policy)?;
        if policy.version != SandboxExecutionPolicyVersion::INITIAL {
            return Err(SandboxExecutionPolicyError::VersionConflict);
        }
        let version = as_i64(policy.version.get())?;
        let mut tx = self
            .pool
            .begin_with("BEGIN IMMEDIATE")
            .await
            .map_err(store_failed)?;
        let json = serde_json::to_string(&policy).map_err(store_failed)?;
        sqlx::query(
            "INSERT INTO sandbox_execution_policy_version(policy_id,version,policy_json) VALUES(?1,?2,?3)",
        )
        .bind(&policy.id.0)
        .bind(version)
        .bind(json)
        .execute(&mut *tx)
        .await
        .map_err(|_| SandboxExecutionPolicyError::VersionConflict)?;
        sqlx::query(
            "INSERT INTO sandbox_execution_policy_current(policy_id,version) VALUES(?1,?2)",
        )
        .bind(&policy.id.0)
        .bind(version)
        .execute(&mut *tx)
        .await
        .map_err(|_| SandboxExecutionPolicyError::VersionConflict)?;
        tx.commit().await.map_err(store_failed)
    }

    async fn publish(
        &self,
        expected_current: SandboxExecutionPolicyVersion,
        policy: SandboxExecutionPolicy,
    ) -> Result<(), SandboxExecutionPolicyError> {
        validate(&policy)?;
        if policy.version != expected_current.checked_next()? {
            return Err(SandboxExecutionPolicyError::VersionConflict);
        }
        let version = as_i64(policy.version.get())?;
        let expected = as_i64(expected_current.get())?;
        let mut tx = self
            .pool
            .begin_with("BEGIN IMMEDIATE")
            .await
            .map_err(store_failed)?;
        let changed = sqlx::query(
            "UPDATE sandbox_execution_policy_current SET version=?1 WHERE policy_id=?2 AND version=?3",
        )
        .bind(version)
        .bind(&policy.id.0)
        .bind(expected)
        .execute(&mut *tx)
        .await
        .map_err(store_failed)?
        .rows_affected();
        if changed != 1 {
            return Err(SandboxExecutionPolicyError::VersionConflict);
        }
        let json = serde_json::to_string(&policy).map_err(store_failed)?;
        sqlx::query(
            "INSERT INTO sandbox_execution_policy_version(policy_id,version,policy_json) VALUES(?1,?2,?3)",
        )
        .bind(&policy.id.0)
        .bind(version)
        .bind(json)
        .execute(&mut *tx)
        .await
        .map_err(|_| SandboxExecutionPolicyError::VersionConflict)?;
        tx.commit().await.map_err(store_failed)
    }

    async fn get_exact(
        &self,
        reference: &SandboxExecutionPolicyRef,
    ) -> Result<SandboxExecutionPolicy, SandboxExecutionPolicyError> {
        let json: Option<String> = sqlx::query_scalar(
            "SELECT policy_json FROM sandbox_execution_policy_version WHERE policy_id=?1 AND version=?2",
        )
        .bind(&reference.id.0)
        .bind(as_i64(reference.version.get())?)
        .fetch_optional(&self.pool)
        .await
        .map_err(store_failed)?;
        serde_json::from_str(&json.ok_or(SandboxExecutionPolicyError::NotFound)?)
            .map_err(store_failed)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use awaken_provisioning_contract::{IsolationClass, SandboxExecutionPolicyId, SandboxOverride};
    use awaken_scoped_migration::{Dialect, MigrationError, plan};

    fn policy(id: &str, version: u64, isolation: IsolationClass) -> SandboxExecutionPolicy {
        SandboxExecutionPolicy {
            id: SandboxExecutionPolicyId(id.to_string()),
            version: SandboxExecutionPolicyVersion::new(version),
            config: SandboxOverride {
                isolation: Some(isolation),
                ..Default::default()
            },
            provisioning: Default::default(),
            idle_retention: Default::default(),
            disabled: false,
        }
    }

    async fn exact_version_decision_table(store: &dyn SandboxExecutionPolicyStore) {
        // Causal graph:
        // create v1 -> current v1; publish with current fence -> immutable v2
        // exact v1 remains readable after v2 exists; stale publish and missing
        // exact reads fail closed.
        //
        // | Rule | target exists | expected current | effect |
        // | P1   | v1            | -                | create |
        // | P2   | v2            | v1               | publish |
        // | P3   | v1            | -                | exact v1 readable |
        // | P4   | v3            | stale v1         | conflict |
        // | P5   | missing       | -                | not found |
        let v1 = policy("strict", 1, IsolationClass::Namespace);
        store.create(v1.clone()).await.expect("P1");
        let v2 = policy("strict", 2, IsolationClass::Container);
        store
            .publish(SandboxExecutionPolicyVersion::new(1), v2.clone())
            .await
            .expect("P2");
        let v1_ref = SandboxExecutionPolicyRef {
            id: v1.id.clone(),
            version: v1.version,
        };
        assert_eq!(store.get_exact(&v1_ref).await.unwrap(), v1);
        assert!(matches!(
            store
                .publish(
                    SandboxExecutionPolicyVersion::new(1),
                    policy("strict", 3, IsolationClass::Container)
                )
                .await,
            Err(SandboxExecutionPolicyError::VersionConflict)
        ));
        assert!(matches!(
            store
                .get_exact(&SandboxExecutionPolicyRef {
                    id: SandboxExecutionPolicyId("missing".into()),
                    version: SandboxExecutionPolicyVersion::new(1),
                })
                .await,
            Err(SandboxExecutionPolicyError::NotFound)
        ));
    }

    #[tokio::test]
    async fn in_memory_exact_version_rules() {
        exact_version_decision_table(&InMemorySandboxExecutionPolicyStore::default()).await;
    }

    #[tokio::test]
    async fn sqlite_exact_version_rules_and_restart() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("policy.db");
        let path = path.to_str().unwrap();
        let first = SqliteSandboxExecutionPolicyStore::open(path).await.unwrap();
        exact_version_decision_table(&first).await;
        drop(first);
        let restarted = SqliteSandboxExecutionPolicyStore::open(path).await.unwrap();
        let v1 = SandboxExecutionPolicyRef {
            id: SandboxExecutionPolicyId("strict".into()),
            version: SandboxExecutionPolicyVersion::new(1),
        };
        assert_eq!(
            restarted.get_exact(&v1).await.unwrap().config.isolation,
            Some(IsolationClass::Namespace)
        );
    }

    #[tokio::test]
    async fn sqlite_schema_has_one_scoped_migration_authority() {
        // Causal graph:
        // open -> run selected published bundle -> common convergence -> serve
        // reopen -> ledger verifies checksums -> no duplicate schema path
        // Environment binding -> remains in the Control Environment aggregate
        //
        // Decision table:
        // | first open | ledger current | expected effect                  |
        // | yes        | no             | apply exact current V1 baseline  |
        // | no         | yes            | apply zero pending migrations    |
        // | no         | checksum drift | fail closed                      |
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("policy-schema.db");
        let path = path.to_str().unwrap();
        let first = SqliteSandboxExecutionPolicyStore::open(path).await.unwrap();
        let applied: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM sandbox_execution_policy_schema_migrations WHERE bundle_id = 'awaken.sandbox_execution_policy'",
        )
        .fetch_one(&first.pool)
        .await
        .unwrap();
        assert_eq!(applied, 1);
        let converged: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM sandbox_execution_policy_schema_migrations WHERE bundle_id = 'awaken.sandbox_execution_policy.converged'",
        )
        .fetch_one(&first.pool)
        .await
        .unwrap();
        assert_eq!(converged, 1);
        let foreign_binding_table: Option<String> = sqlx::query_scalar(
            "SELECT name FROM sqlite_master WHERE type = 'table' AND name = 'sandbox_execution_policy_environment'",
        )
        .fetch_optional(&first.pool)
        .await
        .unwrap();
        assert_eq!(
            foreign_binding_table, None,
            "Environment-to-policy binding has one owner in EnvRegistry"
        );
        drop(first);
        let reopened = SqliteSandboxExecutionPolicyStore::open(path).await.unwrap();
        let applied_after_reopen: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM sandbox_execution_policy_schema_migrations WHERE bundle_id = 'awaken.sandbox_execution_policy'",
        )
        .fetch_one(&reopened.pool)
        .await
        .unwrap();
        assert_eq!(applied_after_reopen, 1);
        sqlx::query(
            "UPDATE sandbox_execution_policy_schema_migrations SET checksum = 'drifted' WHERE bundle_id = 'awaken.sandbox_execution_policy' AND version = 1",
        )
        .execute(&reopened.pool)
        .await
        .unwrap();
        drop(reopened);
        assert!(
            SqliteSandboxExecutionPolicyStore::open(path).await.is_err(),
            "checksum drift fails closed instead of being rewritten"
        );
    }

    #[tokio::test]
    async fn published_schema_histories_select_exact_v1_and_converge() {
        // Causes: H1 no/current receipt, H2 exact expanded V1 receipt, H3
        // unknown V1 receipt, H4 an expanded V3 environment table. Effects:
        // E1 compact selection, E2 exact V1..V3 selection, E3 checksum failure,
        // E4 common convergence while the foreign table remains inert.
        //
        // Decision table: H1 -> E1; H2+H4 -> E2+E4; H3 -> E3. Runtime policy
        // reads/writes use only version/current tables in every accepted rule.
        let compact = sandbox_policy_bundle().expect("compact");
        let expanded = expanded_schema::bundle().expect("expanded");
        let compact_v1 = compact.migrations()[0].checksum_for(Dialect::Sqlite);
        assert_eq!(
            selected_sandbox_policy_bundle(None).expect("H1 empty"),
            compact
        );
        assert_eq!(
            selected_sandbox_policy_bundle(Some(&compact_v1)).expect("H1 current"),
            compact
        );
        assert_eq!(
            selected_sandbox_policy_bundle(Some(expanded_schema::V1_CHECKSUM))
                .expect("H2 expanded"),
            expanded
        );

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("expanded-policy.db");
        let seed = EmbeddedSqlite::file(&path).open().await.unwrap();
        SqliteMigrationRunner::with_prefix(seed.sqlx().clone(), NS)
            .unwrap()
            .run_bundle(&expanded)
            .await
            .unwrap();
        sqlx::query(
            "INSERT INTO sandbox_execution_policy_environment(environment_id, policy_id, version) VALUES('legacy-env', 'legacy-policy', 1)",
        )
        .execute(&seed)
        .await
        .unwrap();
        seed.close().await;
        let migrated = SqliteSandboxExecutionPolicyStore::open(path.to_str().unwrap())
            .await
            .unwrap();
        let ledgers: (i64, i64) = sqlx::query_as(
            "SELECT \
               SUM(CASE WHEN bundle_id = 'awaken.sandbox_execution_policy' THEN 1 ELSE 0 END), \
               SUM(CASE WHEN bundle_id = 'awaken.sandbox_execution_policy.converged' THEN 1 ELSE 0 END) \
             FROM sandbox_execution_policy_schema_migrations",
        )
        .fetch_one(&migrated.pool)
        .await
        .unwrap();
        assert_eq!(ledgers, (3, 1), "H2+H4 -> E2+E4");
        let historical_rows: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM sandbox_execution_policy_environment")
                .fetch_one(&migrated.pool)
                .await
                .unwrap();
        assert_eq!(historical_rows, 1, "H4 remains inert and is not rewritten");

        let unknown = std::collections::BTreeMap::from([(1, "f".repeat(64))]);
        assert!(matches!(
            plan(
                &selected_sandbox_policy_bundle(Some(&"f".repeat(64)))
                    .expect("H3 selects compact for ordinary verification"),
                &unknown,
                Dialect::Sqlite,
            ),
            Err(MigrationError::ChecksumMismatch { version: 1, .. })
        ));
    }

    #[tokio::test]
    async fn postgres_verify_is_fail_closed_and_read_only() {
        use sqlx::Executor;
        use sqlx::postgres::PgPoolOptions;

        let Some(url) = awaken_reliability_testkit::postgres_fixture_url() else {
            return;
        };
        let admin = PgPool::connect(&url).await.unwrap();
        let _ = admin
            .execute("DROP SCHEMA IF EXISTS t_sandbox_policy CASCADE")
            .await;
        admin
            .execute("CREATE SCHEMA t_sandbox_policy")
            .await
            .unwrap();
        admin.close().await;
        let pool = PgPoolOptions::new()
            .after_connect(|connection, _| {
                Box::pin(async move {
                    connection
                        .execute("SET search_path = t_sandbox_policy")
                        .await?;
                    Ok(())
                })
            })
            .connect(&url)
            .await
            .unwrap();

        // Decision table:
        // | ledger state | operation | DDL allowed | result  |
        // | absent       | verify    | no          | failure |
        // | absent       | migrate   | yes         | success |
        // | current      | verify    | no          | success |
        assert!(
            PostgresSandboxExecutionPolicyStore::with_existing_pool(pool.clone())
                .await
                .is_err()
        );
        let ledger_after_verify: Option<String> = sqlx::query_scalar(
            "SELECT to_regclass('sandbox_execution_policy_schema_migrations')::text",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(
            ledger_after_verify, None,
            "verify must not create its ledger"
        );

        PostgresSandboxExecutionPolicyStore::with_pool(pool.clone())
            .await
            .unwrap();
        let store = PostgresSandboxExecutionPolicyStore::with_existing_pool(pool.clone())
            .await
            .unwrap();
        // P1-P5 are the same port laws as memory and SQLite. P6 reconnect
        // preserves the immutable old version and current head; migration-only
        // success cannot substitute for exercising these behavior rules.
        exact_version_decision_table(&store).await;
        drop(store);
        pool.close().await;
        let reopened_pool = PgPoolOptions::new()
            .after_connect(|connection, _| {
                Box::pin(async move {
                    connection
                        .execute("SET search_path = t_sandbox_policy")
                        .await?;
                    Ok(())
                })
            })
            .connect(&url)
            .await
            .expect("P6 reconnect");
        let reopened = PostgresSandboxExecutionPolicyStore::with_existing_pool(reopened_pool)
            .await
            .unwrap();
        assert_eq!(
            reopened
                .get_exact(&SandboxExecutionPolicyRef {
                    id: SandboxExecutionPolicyId("strict".into()),
                    version: SandboxExecutionPolicyVersion::new(1),
                })
                .await
                .unwrap(),
            policy("strict", 1, IsolationClass::Namespace),
            "P6 exact old frame"
        );
        assert_eq!(
            reopened
                .get_exact(&SandboxExecutionPolicyRef {
                    id: SandboxExecutionPolicyId("strict".into()),
                    version: SandboxExecutionPolicyVersion::new(2),
                })
                .await
                .unwrap()
                .version,
            SandboxExecutionPolicyVersion::new(2),
            "P6 current head"
        );
    }
}
