// @formal entrypoint environment.registration_intent_is_atomic_recoverable_and_idempotent
//! Durable Control-owned Environment definition backends. Environment definitions and
//! exact revision history survive restart; Coordinator and Worker see only the
//! separately registered executable projection. SQLite and PostgreSQL share one
//! portable migration bundle.

use std::collections::BTreeMap;
use std::sync::Arc;

use async_trait::async_trait;
use awaken_environment_contract::{
    CreateEnvironmentCommand, CreateEnvironmentError, CreateEnvironmentOutcome,
    DefaultEnvironmentSelection, EnvItem, EnvUpdate, EnvironmentConfig,
    EnvironmentDefinitionQueries, EnvironmentDefinitionStore, EnvironmentRegistrationIntent,
    EnvironmentRegistrationIntentFilter, EnvironmentRegistrationOperation,
    EnvironmentRegistrationOutbox, EnvironmentRevision, EnvironmentSandboxPolicyRef,
    EnvironmentStoreError, SeedEnvironment,
};
use awaken_scoped_migration::sqlite::SqliteMigrationRunner;
use awaken_scoped_migration::{Migration, MigrationBundle, MigrationError};
use awaken_sqlite_pool::EmbeddedPool;
use awaken_sqlite_pool::EmbeddedSqlite;
use awaken_time::WallClock;
use awaken_time::WallClockExt;
#[cfg(test)]
use awaken_time::system_clock;
use sqlx::Row;
use sqlx::postgres::{PgPool, PgRow};
use sqlx::sqlite::{SqliteConnection, SqliteRow};

// The test-support reference backend lives here beside the durable siblings; the
// port and value objects stay inward in `awaken-environment-contract`.
#[cfg(any(test, feature = "test-support"))]
mod inmem;
mod postgres;
#[cfg(any(test, feature = "test-support"))]
pub use inmem::InMemoryEnvRegistry;
pub use postgres::PostgresEnvRegistry;

/// The store's table namespace / bundle prefix (`env_registry_env`).
const NS: &str = "env_registry";

fn environment_store(error: impl std::fmt::Display) -> EnvironmentStoreError {
    EnvironmentStoreError::Backend(error.to_string())
}

fn env_bundle() -> Result<MigrationBundle, MigrationError> {
    MigrationBundle::new(
        "awaken.env_registry",
        vec![
            Migration::new(
                1,
                "self-hosted environment registry: one row per environment",
                "CREATE TABLE {prefix}_env (\
             env_id        TEXT PRIMARY KEY, \
             seq           BIGINT NOT NULL, \
             name          TEXT NOT NULL, \
             description   TEXT NOT NULL, \
             metadata_json TEXT NOT NULL, \
             config_json   TEXT NOT NULL, \
             archived_at   TEXT)",
            )?,
            Migration::new(
                2,
                "monotonic environment revision",
                "ALTER TABLE {prefix}_env ADD COLUMN revision BIGINT NOT NULL DEFAULT 1",
            )?,
            Migration::new(
                3,
                "Anthropic Environment visibility scope",
                "ALTER TABLE {prefix}_env ADD COLUMN scope TEXT",
            )?,
            Migration::new(
                4,
                "idempotent Environment create commands",
                "CREATE TABLE {prefix}_create_command (\
                 command_id  TEXT PRIMARY KEY, \
                 fingerprint TEXT NOT NULL, \
                 env_id      TEXT NOT NULL UNIQUE REFERENCES {prefix}_env(env_id) ON DELETE CASCADE)",
            )?,
            Migration::new(
                5,
                "immutable authored Environment revision history",
                "CREATE TABLE {prefix}_revision (\
                 env_id        TEXT NOT NULL, \
                 revision      BIGINT NOT NULL, \
                 name          TEXT NOT NULL, \
                 description   TEXT NOT NULL, \
                 metadata_json TEXT NOT NULL, \
                 config_json   TEXT NOT NULL, \
                 archived_at   TEXT, \
                 scope         TEXT, \
                 PRIMARY KEY (env_id, revision))",
            )?,
            Migration::new(
                6,
                "seed Environment revision history from the current projection",
                "INSERT INTO {prefix}_revision \
                 (env_id, revision, name, description, metadata_json, config_json, archived_at, scope) \
                 SELECT env_id, revision, name, description, metadata_json, config_json, archived_at, scope \
                 FROM {prefix}_env",
            )?,
            Migration::new(
                7,
                "exact sandbox policy binding on the current Environment projection",
                "ALTER TABLE {prefix}_env ADD COLUMN sandbox_policy_json TEXT",
            )?,
            Migration::new(
                8,
                "exact sandbox policy binding in immutable Environment history",
                "ALTER TABLE {prefix}_revision ADD COLUMN sandbox_policy_json TEXT",
            )?,
            Migration::new(
                9,
                "transactional executable Environment registration outbox",
                "CREATE TABLE {prefix}_registration_intent (\
                 env_id    TEXT NOT NULL, \
                 revision  BIGINT NOT NULL, \
                 operation TEXT NOT NULL, \
                 delivered BIGINT NOT NULL DEFAULT 0, \
                 PRIMARY KEY (env_id, revision), \
                 FOREIGN KEY (env_id, revision) REFERENCES {prefix}_revision(env_id, revision))",
            )?,
            Migration::new(
                10,
                "seed registration intent log from immutable Environment history",
                "INSERT INTO {prefix}_registration_intent (env_id, revision, operation, delivered) \
                 SELECT env_id, revision, \
                 CASE WHEN archived_at IS NULL THEN 'register' ELSE 'withdraw' END, 0 \
                 FROM {prefix}_revision",
            )?,
            observation_columns(11, "env")?,
            observation_columns(12, "revision")?,
            Migration::new(
                13,
                "configurable default Environment pointer",
                "CREATE TABLE {prefix}_default_environment (\
                 slot       TEXT PRIMARY KEY, \
                 env_id     TEXT NOT NULL REFERENCES {prefix}_env(env_id), \
                 revision   BIGINT NOT NULL DEFAULT 1, \
                 updated_at TEXT NOT NULL)",
            )?,
        ],
    )
}

/// The durable acceptance and last-commit instants of one Environment.
///
/// Rows written before these columns existed never recorded either fact, so
/// there is nothing earlier to recover. The migration writes the only real
/// instant it has — when the columns were added on this install — rather than a
/// constant that would claim every install registered its Environments on the
/// same day. Afterwards the registry's injected clock stamps both inside the
/// transaction that commits the revision, and the database-side default is
/// dropped where the dialect allows it so an insert cannot acquire a time by
/// omission.
fn observation_columns(version: i64, table: &str) -> Result<Migration, MigrationError> {
    const PG_NOW: &str = "to_char(now() AT TIME ZONE 'UTC', 'YYYY-MM-DD\"T\"HH24:MI:SS.MS\"Z\"')";
    const SQLITE_NOW: &str = "strftime('%Y-%m-%dT%H:%M:%fZ', 'now')";
    Migration::per_dialect(
        version,
        format!("record when each Environment {table} row was committed"),
        format!(
            "ALTER TABLE {{prefix}}_{table} ADD COLUMN created_at TEXT NOT NULL DEFAULT {PG_NOW}, \
             ADD COLUMN updated_at TEXT NOT NULL DEFAULT {PG_NOW}; \
             ALTER TABLE {{prefix}}_{table} ALTER COLUMN created_at DROP DEFAULT, \
             ALTER COLUMN updated_at DROP DEFAULT"
        ),
        format!(
            "ALTER TABLE {{prefix}}_{table} ADD COLUMN created_at TEXT NOT NULL DEFAULT ''; \
             ALTER TABLE {{prefix}}_{table} ADD COLUMN updated_at TEXT NOT NULL DEFAULT ''; \
             UPDATE {{prefix}}_{table} SET created_at = {SQLITE_NOW}, updated_at = {SQLITE_NOW} \
             WHERE created_at = ''"
        ),
    )
}

/// The columns an env row projects to an [`EnvItem`], in `SELECT` order.
const COLS: &str = "env_id, name, description, metadata_json, config_json, archived_at, revision, scope, sandbox_policy_json, created_at, updated_at";

fn metadata_str(m: &BTreeMap<String, String>) -> Result<String, EnvironmentStoreError> {
    serde_json::to_string(m).map_err(environment_store)
}

fn config_str(c: &EnvironmentConfig) -> Result<String, EnvironmentStoreError> {
    serde_json::to_string(c).map_err(environment_store)
}

fn sandbox_policy_str(
    reference: &Option<EnvironmentSandboxPolicyRef>,
) -> Result<Option<String>, EnvironmentStoreError> {
    reference
        .as_ref()
        .map(|reference| serde_json::to_string(reference).map_err(environment_store))
        .transpose()
}

fn operation_str(operation: EnvironmentRegistrationOperation) -> &'static str {
    match operation {
        EnvironmentRegistrationOperation::Register => "register",
        EnvironmentRegistrationOperation::Withdraw => "withdraw",
    }
}

fn parse_operation(value: &str) -> Result<EnvironmentRegistrationOperation, String> {
    match value {
        "register" => Ok(EnvironmentRegistrationOperation::Register),
        "withdraw" => Ok(EnvironmentRegistrationOperation::Withdraw),
        other => Err(format!(
            "invalid Environment registration operation: {other}"
        )),
    }
}

/// Storage-shaped row shared by the SQLite and PostgreSQL adapters. Keeping the
/// row-to-domain translation here prevents either backend from becoming a second
/// interpretation of persisted Environment facts.
struct PersistedEnvRow {
    id: String,
    name: String,
    description: String,
    metadata_json: String,
    config_json: String,
    archived_at: Option<String>,
    revision: i64,
    scope: Option<String>,
    sandbox_policy_json: Option<String>,
    created_at: String,
    updated_at: String,
}

impl PersistedEnvRow {
    fn try_into_item(self) -> Result<EnvItem, EnvironmentStoreError> {
        let config: EnvironmentConfig =
            serde_json::from_str(&self.config_json).map_err(environment_store)?;
        config.validate()?;
        Ok(EnvItem {
            id: self.id,
            revision: EnvironmentRevision(u64::try_from(self.revision).map_err(|_| {
                EnvironmentStoreError::Backend("invalid persisted Environment revision".into())
            })?),
            name: self.name,
            description: decode_description(self.description)?,
            metadata: serde_json::from_str(&self.metadata_json).map_err(environment_store)?,
            scope: self.scope,
            config,
            sandbox_policy: self
                .sandbox_policy_json
                .map(|json| serde_json::from_str(&json).map_err(environment_store))
                .transpose()?,
            created_at: Some(self.created_at),
            updated_at: Some(self.updated_at),
            archived_at: self.archived_at,
        })
    }
}

const DESCRIPTION_CODEC_PREFIX: &str = "awaken-option-json:";

fn encode_description(description: &Option<String>) -> String {
    format!(
        "{DESCRIPTION_CODEC_PREFIX}{}",
        serde_json::to_string(description)
            .expect("Option<String> JSON serialization is infallible")
    )
}

fn decode_description(stored: String) -> Result<Option<String>, EnvironmentStoreError> {
    match stored.strip_prefix(DESCRIPTION_CODEC_PREFIX) {
        Some(encoded) => serde_json::from_str(encoded).map_err(environment_store),
        // Rows written before nullable SDK descriptions are literal strings;
        // retain even an empty string as an authored value.
        None => Ok(Some(stored)),
    }
}

fn sqlite_row(row: &SqliteRow) -> Result<PersistedEnvRow, sqlx::Error> {
    Ok(PersistedEnvRow {
        id: row.try_get(0)?,
        name: row.try_get(1)?,
        description: row.try_get(2)?,
        metadata_json: row.try_get(3)?,
        config_json: row.try_get(4)?,
        archived_at: row.try_get(5)?,
        revision: row.try_get(6)?,
        scope: row.try_get(7)?,
        sandbox_policy_json: row.try_get(8)?,
        created_at: row.try_get(9)?,
        updated_at: row.try_get(10)?,
    })
}

/// SQLite has no unsigned 64-bit column: revisions are stored as `BIGINT` and a
/// revision beyond `i64::MAX` is a store failure rather than a silent wrap.
fn sqlite_revision(revision: EnvironmentRevision) -> Result<i64, EnvironmentStoreError> {
    i64::try_from(revision.0).map_err(environment_store)
}

fn pg_row(row: &PgRow) -> Result<EnvItem, EnvironmentStoreError> {
    PersistedEnvRow {
        id: row.get("env_id"),
        name: row.get("name"),
        description: row.get("description"),
        metadata_json: row.get("metadata_json"),
        config_json: row.get("config_json"),
        archived_at: row.get("archived_at"),
        revision: row.get("revision"),
        scope: row.get("scope"),
        sandbox_policy_json: row.get("sandbox_policy_json"),
        created_at: row.get("created_at"),
        updated_at: row.get("updated_at"),
    }
    .try_into_item()
}

/// SQLite persistence for the environment registry.
pub struct SqliteEnvRegistry {
    pool: EmbeddedPool,
    /// The one source of every observation timestamp this registry writes.
    clock: Arc<dyn WallClock>,
}

impl SqliteEnvRegistry {
    pub async fn open(path: &str, clock: Arc<dyn WallClock>) -> Result<Self, String> {
        Self::from_pool(
            EmbeddedSqlite::file(path)
                .open()
                .await
                .map_err(|e| e.to_string())?,
            clock,
        )
        .await
    }

    #[cfg(any(test, feature = "test-support"))]
    pub async fn open_in_memory(clock: Arc<dyn WallClock>) -> Result<Self, String> {
        Self::from_pool(
            EmbeddedSqlite::memory()
                .open()
                .await
                .map_err(|e| e.to_string())?,
            clock,
        )
        .await
    }

    async fn from_pool(pool: EmbeddedPool, clock: Arc<dyn WallClock>) -> Result<Self, String> {
        let bundle = env_bundle().map_err(|e| e.to_string())?;
        SqliteMigrationRunner::with_prefix(pool.sqlx().clone(), NS)
            .map_err(|e| e.to_string())?
            .run_bundle(&bundle)
            .await
            .map_err(|e| e.to_string())?;
        Ok(Self { pool, clock })
    }

    async fn read(
        conn: &mut SqliteConnection,
        id: &str,
    ) -> Result<Option<EnvItem>, EnvironmentStoreError> {
        sqlx::query(
            // Only the fixed row-codec column list and schema namespace form SQL; values are bound.
            sqlx::AssertSqlSafe(format!(
                "SELECT {COLS} FROM env_registry_env WHERE env_id = ?1"
            )),
        )
        .bind(id)
        .fetch_optional(&mut *conn)
        .await
        .map_err(environment_store)?
        .map(|row| sqlite_row(&row).map_err(environment_store)?.try_into_item())
        .transpose()
    }

    async fn insert_revision(
        conn: &mut SqliteConnection,
        item: &EnvItem,
    ) -> Result<(), EnvironmentStoreError> {
        sqlx::query(
            "INSERT INTO env_registry_revision \
             (env_id, revision, name, description, metadata_json, config_json, archived_at, scope, sandbox_policy_json, created_at, updated_at) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)",
        )
        .bind(&item.id)
        .bind(sqlite_revision(item.revision)?)
        .bind(&item.name)
        .bind(encode_description(&item.description))
        .bind(metadata_str(&item.metadata)?)
        .bind(config_str(&item.config)?)
        .bind(&item.archived_at)
        .bind(&item.scope)
        .bind(sandbox_policy_str(&item.sandbox_policy)?)
        .bind(&item.created_at)
        .bind(&item.updated_at)
        .execute(&mut *conn)
        .await
        .map_err(environment_store)?;
        Ok(())
    }

    async fn insert_registration_intent(
        conn: &mut SqliteConnection,
        item: &EnvItem,
    ) -> Result<(), EnvironmentStoreError> {
        let intent = EnvironmentRegistrationIntent::for_item(item);
        sqlx::query(
            "INSERT INTO env_registry_registration_intent \
             (env_id, revision, operation, delivered) VALUES (?1, ?2, ?3, 0)",
        )
        .bind(&intent.environment_id)
        .bind(sqlite_revision(intent.revision)?)
        .bind(operation_str(intent.operation))
        .execute(&mut *conn)
        .await
        .map_err(environment_store)?;
        Ok(())
    }

    async fn list(
        &self,
        sql: sqlx::AssertSqlSafe<String>,
    ) -> Result<Vec<EnvItem>, EnvironmentStoreError> {
        sqlx::query(sql)
            .fetch_all(&self.pool)
            .await
            .map_err(environment_store)?
            .iter()
            .map(|row| sqlite_row(row).map_err(environment_store)?.try_into_item())
            .collect()
    }
}

#[async_trait]
impl EnvironmentDefinitionQueries for SqliteEnvRegistry {
    async fn list_active(&self) -> Result<Vec<EnvItem>, EnvironmentStoreError> {
        // COLS is the fixed row codec; no business input enters the SQL text.
        self.list(sqlx::AssertSqlSafe(format!(
            "SELECT {COLS} FROM env_registry_env WHERE archived_at IS NULL ORDER BY seq ASC"
        )))
        .await
    }

    async fn list_all(&self) -> Result<Vec<EnvItem>, EnvironmentStoreError> {
        // COLS is the fixed row codec; no business input enters the SQL text.
        self.list(sqlx::AssertSqlSafe(format!(
            "SELECT {COLS} FROM env_registry_env ORDER BY seq ASC"
        )))
        .await
    }

    async fn list_page(
        &self,
        query: &awaken_environment_contract::EnvironmentPageQuery,
    ) -> Result<awaken_environment_contract::EnvironmentPage, EnvironmentStoreError> {
        let limit = query
            .limit
            .clamp(1, awaken_environment_contract::MAX_ENVIRONMENT_PAGE_LIMIT);
        let fetch_limit = i64::try_from(limit.saturating_add(1)).map_err(environment_store)?;
        let cursor = query
            .after_id
            .as_deref()
            .map(str::trim)
            .filter(|v| !v.is_empty());
        let rows = if let Some(after_id) = cursor {
            let cursor_sql = if query.include_archived {
                "SELECT seq FROM env_registry_env WHERE env_id = ?1"
            } else {
                "SELECT seq FROM env_registry_env WHERE env_id = ?1 AND archived_at IS NULL"
            };
            let cursor_seq: Option<i64> = sqlx::query_scalar(cursor_sql)
                .bind(after_id)
                .fetch_optional(&self.pool)
                .await
                .map_err(environment_store)?;
            let Some(cursor_seq) = cursor_seq else {
                return Ok(awaken_environment_contract::EnvironmentPage {
                    items: Vec::new(),
                    next_page: None,
                });
            };
            let page_sql = if query.include_archived {
                format!(
                    "SELECT {COLS} FROM env_registry_env WHERE seq > ?1 ORDER BY seq ASC LIMIT ?2"
                )
            } else {
                format!(
                    "SELECT {COLS} FROM env_registry_env WHERE archived_at IS NULL AND seq > ?1 ORDER BY seq ASC LIMIT ?2"
                )
            };
            sqlx::query(sqlx::AssertSqlSafe(page_sql))
                .bind(cursor_seq)
                .bind(fetch_limit)
                .fetch_all(&self.pool)
                .await
                .map_err(environment_store)?
        } else {
            let page_sql = if query.include_archived {
                format!("SELECT {COLS} FROM env_registry_env ORDER BY seq ASC LIMIT ?1")
            } else {
                format!(
                    "SELECT {COLS} FROM env_registry_env WHERE archived_at IS NULL ORDER BY seq ASC LIMIT ?1"
                )
            };
            sqlx::query(sqlx::AssertSqlSafe(page_sql))
                .bind(fetch_limit)
                .fetch_all(&self.pool)
                .await
                .map_err(environment_store)?
        };
        let mut items: Vec<EnvItem> = rows
            .iter()
            .map(|row| sqlite_row(row).map_err(environment_store)?.try_into_item())
            .collect::<Result<_, _>>()?;
        let has_more = items.len() > limit;
        if has_more {
            items.truncate(limit);
        }
        let next_page = if has_more {
            items.last().map(|item| item.id.clone())
        } else {
            None
        };
        Ok(awaken_environment_contract::EnvironmentPage { items, next_page })
    }

    async fn get(&self, id: &str) -> Result<Option<EnvItem>, EnvironmentStoreError> {
        let mut tx = self.pool.begin().await.map_err(environment_store)?;
        Self::read(&mut tx, id).await
    }

    async fn get_revision(
        &self,
        id: &str,
        revision: EnvironmentRevision,
    ) -> Result<Option<EnvItem>, EnvironmentStoreError> {
        sqlx::query(
            // Only the fixed row-codec column list and schema namespace form SQL; values are bound.
            sqlx::AssertSqlSafe(format!(
                "SELECT {COLS} FROM env_registry_revision WHERE env_id = ?1 AND revision = ?2"
            )),
        )
        .bind(id)
        .bind(sqlite_revision(revision)?)
        .fetch_optional(&self.pool)
        .await
        .map_err(environment_store)?
        .map(|row| sqlite_row(&row).map_err(environment_store)?.try_into_item())
        .transpose()
    }

    async fn exists(&self, id: &str) -> Result<bool, EnvironmentStoreError> {
        Ok(self.get(id).await?.is_some())
    }

    async fn default_environment(
        &self,
    ) -> Result<Option<DefaultEnvironmentSelection>, EnvironmentStoreError> {
        let row: Option<(String, i64)> = sqlx::query_as(
            "SELECT env_id, revision FROM env_registry_default_environment WHERE slot = 'default'",
        )
        .fetch_optional(&self.pool)
        .await
        .map_err(environment_store)?;
        row.map(|(environment_id, revision)| {
            Ok(DefaultEnvironmentSelection {
                environment_id,
                revision: EnvironmentRevision(u64::try_from(revision).map_err(|_| {
                    EnvironmentStoreError::Backend("invalid default Environment revision".into())
                })?),
            })
        })
        .transpose()
    }
}

async fn committed_create_result(
    connection: &mut sqlx::SqliteConnection,
    command: &CreateEnvironmentCommand,
) -> Result<Option<EnvItem>, CreateEnvironmentError> {
    let store = |error: &dyn std::fmt::Display| CreateEnvironmentError::Store(error.to_string());
    let fingerprint = command.fingerprint();
    let replay: Option<(String, String)> = sqlx::query_as(
        "SELECT fingerprint, env_id FROM env_registry_create_command WHERE command_id = ?1",
    )
    .bind(&command.command_id)
    .fetch_optional(&mut *connection)
    .await
    .map_err(|error| store(&error))?;
    if let Some((existing_fingerprint, environment_id)) = replay {
        if existing_fingerprint != fingerprint {
            return Err(CreateEnvironmentError::IdempotencyConflict);
        }
        let row = sqlx::query(
            // Only the fixed row-codec column list and schema namespace form SQL; values are bound.
            sqlx::AssertSqlSafe(format!(
                "SELECT {COLS} FROM env_registry_revision WHERE env_id = ?1 AND revision = 1"
            )),
        )
        .bind(&environment_id)
        .fetch_optional(&mut *connection)
        .await
        .map_err(|error| store(&error))?
        .ok_or_else(|| CreateEnvironmentError::OriginalResultUnavailable {
            environment_id: environment_id.clone(),
        })?;
        let item = sqlite_row(&row)
            .map_err(|error| store(&error))?
            .try_into_item()
            .map_err(|error| store(&error))?;
        return Ok(Some(item));
    }
    Ok(None)
}

#[async_trait]
impl EnvironmentDefinitionStore for SqliteEnvRegistry {
    async fn find_create_result(
        &self,
        command: &CreateEnvironmentCommand,
    ) -> Result<Option<EnvItem>, CreateEnvironmentError> {
        // Reuse the immutable command decoder without acquiring a writer lock.
        let mut connection = self
            .pool
            .acquire()
            .await
            .map_err(|error| CreateEnvironmentError::Store(error.to_string()))?;
        committed_create_result(&mut connection, command).await
    }

    async fn create_once(
        &self,
        command: CreateEnvironmentCommand,
    ) -> Result<CreateEnvironmentOutcome, CreateEnvironmentError> {
        command.config.validate()?;
        let committed_at = self.clock.observed_at();
        let store =
            |error: &dyn std::fmt::Display| CreateEnvironmentError::Store(error.to_string());
        let mut tx = self
            .pool
            .begin_with("BEGIN IMMEDIATE")
            .await
            .map_err(|error| store(&error))?;
        let fingerprint = command.fingerprint();
        if let Some(item) = committed_create_result(&mut tx, &command).await? {
            return Ok(CreateEnvironmentOutcome::Replayed(item));
        }
        let next: i64 =
            sqlx::query_scalar("SELECT COALESCE(MAX(seq), -1) + 1 FROM env_registry_env")
                .fetch_one(&mut *tx)
                .await
                .map_err(|error| store(&error))?;
        let id = format!("env_{next:016}");
        sqlx::query(
            "INSERT INTO env_registry_env \
                (env_id, seq, name, description, metadata_json, config_json, scope, sandbox_policy_json, created_at, updated_at) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?9)",
        )
        .bind(&id)
        .bind(next)
        .bind(&command.name)
        .bind(encode_description(&command.description))
        .bind(metadata_str(&command.metadata).map_err(|error| store(&error))?)
        .bind(config_str(&command.config).map_err(|error| store(&error))?)
        .bind(&command.scope)
        .bind(sandbox_policy_str(&command.sandbox_policy).map_err(|error| store(&error))?)
        .bind(&committed_at)
        .execute(&mut *tx)
        .await
        .map_err(|error| store(&error))?;
        sqlx::query(
            "INSERT INTO env_registry_create_command (command_id, fingerprint, env_id) VALUES (?1, ?2, ?3)",
        )
        .bind(&command.command_id)
        .bind(&fingerprint)
        .bind(&id)
        .execute(&mut *tx)
        .await
        .map_err(|error| store(&error))?;
        let item = EnvItem {
            id: id.clone(),
            revision: EnvironmentRevision(1),
            name: command.name,
            description: command.description,
            metadata: command.metadata,
            scope: command.scope,
            config: command.config,
            sandbox_policy: command.sandbox_policy,
            created_at: Some(committed_at.clone()),
            updated_at: Some(committed_at),
            archived_at: None,
        };
        Self::insert_revision(&mut tx, &item)
            .await
            .map_err(|error| store(&error))?;
        Self::insert_registration_intent(&mut tx, &item)
            .await
            .map_err(|error| store(&error))?;
        tx.commit().await.map_err(|error| store(&error))?;
        Ok(CreateEnvironmentOutcome::Created(item))
    }

    async fn update(
        &self,
        id: &str,
        expected_revision: EnvironmentRevision,
        patch: EnvUpdate,
    ) -> Result<Option<EnvItem>, EnvironmentStoreError> {
        let committed_at = self.clock.observed_at();
        let mut tx = self
            .pool
            .begin_with("BEGIN IMMEDIATE")
            .await
            .map_err(environment_store)?;
        let Some(mut item) = Self::read(&mut tx, id).await? else {
            return Ok(None);
        };
        if item.archived_at.is_some() {
            return Ok(None);
        }
        if item.revision != expected_revision {
            return Err(EnvironmentStoreError::RevisionConflict);
        }
        if !item.apply(patch)? {
            return Ok(Some(item));
        }
        item.updated_at = Some(committed_at);
        sqlx::query(
            "UPDATE env_registry_env SET name = ?1, description = ?2, metadata_json = ?3, \
             config_json = ?4, revision = ?5, scope = ?6, sandbox_policy_json = ?7, \
             updated_at = ?9 WHERE env_id = ?8",
        )
        .bind(&item.name)
        .bind(encode_description(&item.description))
        .bind(metadata_str(&item.metadata)?)
        .bind(config_str(&item.config)?)
        .bind(sqlite_revision(item.revision)?)
        .bind(&item.scope)
        .bind(sandbox_policy_str(&item.sandbox_policy)?)
        .bind(id)
        .bind(&item.updated_at)
        .execute(&mut *tx)
        .await
        .map_err(environment_store)?;
        Self::insert_revision(&mut tx, &item).await?;
        Self::insert_registration_intent(&mut tx, &item).await?;
        tx.commit().await.map_err(environment_store)?;
        Ok(Some(item))
    }

    async fn archive(&self, id: &str) -> Result<Option<EnvItem>, EnvironmentStoreError> {
        let committed_at = self.clock.observed_at();
        let mut tx = self
            .pool
            .begin_with("BEGIN IMMEDIATE")
            .await
            .map_err(environment_store)?;
        let current_default: Option<String> = sqlx::query_scalar(
            "SELECT env_id FROM env_registry_default_environment WHERE slot = 'default'",
        )
        .fetch_optional(&mut *tx)
        .await
        .map_err(environment_store)?;
        if current_default.as_deref() == Some(id) {
            return Err(EnvironmentStoreError::DefaultEnvironmentProtected);
        }
        let Some(mut item) = Self::read(&mut tx, id).await? else {
            return Ok(None);
        };
        if item.archived_at.is_some() {
            return Ok(Some(item));
        }
        item.archived_at = Some(committed_at.clone());
        item.updated_at = Some(committed_at);
        item.revision = EnvironmentRevision(
            item.revision
                .0
                .checked_add(1)
                .ok_or(EnvironmentStoreError::RevisionExhausted)?,
        );
        sqlx::query(
            "UPDATE env_registry_env SET archived_at = ?1, revision = ?2, updated_at = ?1 \
             WHERE env_id = ?3",
        )
        .bind(&item.archived_at)
        .bind(sqlite_revision(item.revision)?)
        .bind(id)
        .execute(&mut *tx)
        .await
        .map_err(environment_store)?;
        Self::insert_revision(&mut tx, &item).await?;
        Self::insert_registration_intent(&mut tx, &item).await?;
        tx.commit().await.map_err(environment_store)?;
        Ok(Some(item))
    }

    async fn ensure_seeded(&self, seed: SeedEnvironment) -> Result<EnvItem, EnvironmentStoreError> {
        seed.config.validate()?;
        let committed_at = self.clock.observed_at();
        let mut tx = self
            .pool
            .begin_with("BEGIN IMMEDIATE")
            .await
            .map_err(environment_store)?;
        let item = if let Some(existing) = Self::read(&mut tx, &seed.id).await? {
            existing
        } else {
            let item = EnvItem {
                id: seed.id.clone(),
                revision: EnvironmentRevision(1),
                name: seed.name,
                description: seed.description,
                metadata: seed.metadata,
                scope: seed.scope,
                config: seed.config,
                sandbox_policy: seed.sandbox_policy,
                created_at: Some(committed_at.clone()),
                updated_at: Some(committed_at.clone()),
                archived_at: None,
            };
            sqlx::query(
                "INSERT INTO env_registry_env \
                    (env_id, seq, name, description, metadata_json, config_json, scope, sandbox_policy_json, created_at, updated_at) \
                 VALUES (?1, -1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?8)",
            )
            .bind(&item.id)
            .bind(&item.name)
            .bind(encode_description(&item.description))
            .bind(metadata_str(&item.metadata)?)
            .bind(config_str(&item.config)?)
            .bind(&item.scope)
            .bind(sandbox_policy_str(&item.sandbox_policy)?)
            .bind(&committed_at)
            .execute(&mut *tx)
            .await
            .map_err(environment_store)?;
            Self::insert_revision(&mut tx, &item).await?;
            Self::insert_registration_intent(&mut tx, &item).await?;
            item
        };
        if seed.set_as_default_if_unset && item.archived_at.is_none() {
            let current_default: Option<String> = sqlx::query_scalar(
                "SELECT env_id FROM env_registry_default_environment WHERE slot = 'default'",
            )
            .fetch_optional(&mut *tx)
            .await
            .map_err(environment_store)?;
            if current_default.is_none() {
                sqlx::query(
                    "INSERT INTO env_registry_default_environment (slot, env_id, revision, updated_at) \
                     VALUES ('default', ?1, 1, ?2)",
                )
                .bind(&item.id)
                .bind(&committed_at)
                .execute(&mut *tx)
                .await
                .map_err(environment_store)?;
            }
        }
        tx.commit().await.map_err(environment_store)?;
        Ok(item)
    }

    async fn set_default_environment(
        &self,
        environment_id: &str,
    ) -> Result<DefaultEnvironmentSelection, EnvironmentStoreError> {
        let committed_at = self.clock.observed_at();
        let mut tx = self
            .pool
            .begin_with("BEGIN IMMEDIATE")
            .await
            .map_err(environment_store)?;
        let item = Self::read(&mut tx, environment_id)
            .await?
            .ok_or(EnvironmentStoreError::DefaultEnvironmentNotFound)?;
        if item.archived_at.is_some() {
            return Err(EnvironmentStoreError::DefaultEnvironmentArchived);
        }
        let current: Option<(String, i64)> = sqlx::query_as(
            "SELECT env_id, revision FROM env_registry_default_environment WHERE slot = 'default'",
        )
        .fetch_optional(&mut *tx)
        .await
        .map_err(environment_store)?;
        let selection = match current {
            Some((existing_id, existing_rev)) if existing_id == environment_id => {
                DefaultEnvironmentSelection {
                    environment_id: existing_id,
                    revision: EnvironmentRevision(u64::try_from(existing_rev).map_err(|_| {
                        EnvironmentStoreError::Backend(
                            "invalid default Environment revision".into(),
                        )
                    })?),
                }
            }
            Some((_, existing_rev)) => {
                let current_rev = u64::try_from(existing_rev).map_err(|_| {
                    EnvironmentStoreError::Backend("invalid default Environment revision".into())
                })?;
                let next_rev = EnvironmentRevision(
                    current_rev
                        .checked_add(1)
                        .ok_or(EnvironmentStoreError::RevisionExhausted)?,
                );
                sqlx::query(
                    "UPDATE env_registry_default_environment \
                     SET env_id = ?1, revision = ?2, updated_at = ?3 WHERE slot = 'default'",
                )
                .bind(environment_id)
                .bind(sqlite_revision(next_rev)?)
                .bind(&committed_at)
                .execute(&mut *tx)
                .await
                .map_err(environment_store)?;
                DefaultEnvironmentSelection {
                    environment_id: environment_id.to_owned(),
                    revision: next_rev,
                }
            }
            None => {
                sqlx::query(
                    "INSERT INTO env_registry_default_environment (slot, env_id, revision, updated_at) \
                     VALUES ('default', ?1, 1, ?2)",
                )
                .bind(environment_id)
                .bind(&committed_at)
                .execute(&mut *tx)
                .await
                .map_err(environment_store)?;
                DefaultEnvironmentSelection {
                    environment_id: environment_id.to_owned(),
                    revision: EnvironmentRevision(1),
                }
            }
        };
        tx.commit().await.map_err(environment_store)?;
        Ok(selection)
    }
}

#[async_trait]
impl EnvironmentRegistrationOutbox for SqliteEnvRegistry {
    async fn registration_intent(
        &self,
        id: &str,
        revision: EnvironmentRevision,
    ) -> Result<Option<EnvironmentRegistrationIntent>, EnvironmentStoreError> {
        let row: Option<(String, i64)> = sqlx::query_as(
            "SELECT operation, delivered FROM env_registry_registration_intent \
             WHERE env_id = ?1 AND revision = ?2",
        )
        .bind(id)
        .bind(sqlite_revision(revision)?)
        .fetch_optional(&self.pool)
        .await
        .map_err(environment_store)?;
        row.map(|(operation, delivered)| {
            Ok(EnvironmentRegistrationIntent {
                environment_id: id.to_string(),
                revision,
                operation: parse_operation(&operation).map_err(EnvironmentStoreError::Backend)?,
                delivered: delivered != 0,
            })
        })
        .transpose()
    }

    async fn registration_intents(
        &self,
        filter: EnvironmentRegistrationIntentFilter,
    ) -> Result<Vec<EnvironmentRegistrationIntent>, EnvironmentStoreError> {
        let statement = match filter {
            EnvironmentRegistrationIntentFilter::Pending => {
                "SELECT env_id, revision, operation, delivered FROM env_registry_registration_intent WHERE delivered = 0 ORDER BY env_id, revision"
            }
            EnvironmentRegistrationIntentFilter::All => {
                "SELECT env_id, revision, operation, delivered FROM env_registry_registration_intent ORDER BY env_id, revision"
            }
        };
        let rows: Vec<(String, i64, String, i64)> = sqlx::query_as(statement)
            .fetch_all(&self.pool)
            .await
            .map_err(environment_store)?;
        rows.into_iter()
            .map(|(environment_id, revision, operation, delivered)| {
                Ok(EnvironmentRegistrationIntent {
                    environment_id,
                    revision: EnvironmentRevision(u64::try_from(revision).map_err(|_| {
                        EnvironmentStoreError::Backend(
                            "invalid Environment registration revision".into(),
                        )
                    })?),
                    operation: parse_operation(&operation)
                        .map_err(EnvironmentStoreError::Backend)?,
                    delivered: delivered != 0,
                })
            })
            .collect()
    }

    async fn mark_registration_intent_delivered(
        &self,
        intent: &EnvironmentRegistrationIntent,
    ) -> Result<bool, EnvironmentStoreError> {
        let changed = sqlx::query(
            "UPDATE env_registry_registration_intent SET delivered = 1 \
             WHERE env_id = ?1 AND revision = ?2 AND operation = ?3",
        )
        .bind(&intent.environment_id)
        .bind(sqlite_revision(intent.revision)?)
        .bind(operation_str(intent.operation))
        .execute(&self.pool)
        .await
        .map_err(environment_store)?
        .rows_affected();
        Ok(changed == 1)
    }
}

#[cfg(test)]
mod fixture_admission_tests;

#[cfg(test)]
mod migration_upgrade_tests;

#[cfg(test)]
mod tests {
    use super::*;
    use awaken_environment_contract::{EnvironmentStoreError, InvalidEnvironmentConfig};

    #[test]
    fn environment_schema_is_versioned_and_unconditional() {
        // Cause/effect rule: every Environment schema change is a positive,
        // checksum-tracked migration; conditional DDL or conflict-ignore SQL is
        // rejected before any adapter can apply it.
        let bundle = env_bundle().expect("Environment bundle");
        awaken_scoped_migration::lint(std::slice::from_ref(&bundle))
            .expect("deterministic Environment migrations");
    }

    #[tokio::test]
    async fn configurable_default_environment_and_archive_protection_parity() {
        async fn verify<R>(store: &R)
        where
            R: EnvironmentDefinitionQueries
                + EnvironmentDefinitionStore
                + EnvironmentRegistrationOutbox,
        {
            let seed = SeedEnvironment {
                id: awaken_environment_contract::DEFAULT_ENVIRONMENT_ID.into(),
                name: "Default".into(),
                description: Some("Default managed execution Environment".into()),
                metadata: Default::default(),
                scope: None,
                config: EnvironmentConfig::default(),
                sandbox_policy: None,
                set_as_default_if_unset: true,
            };
            let seeded = store.ensure_seeded(seed.clone()).await.unwrap();
            assert_eq!(
                seeded.id,
                awaken_environment_contract::DEFAULT_ENVIRONMENT_ID
            );
            assert!(!seeded.is_self_hosted());
            assert!(seeded.created_at.is_some());
            assert_eq!(
                store
                    .default_environment()
                    .await
                    .unwrap()
                    .unwrap()
                    .environment_id,
                awaken_environment_contract::DEFAULT_ENVIRONMENT_ID
            );
            // Active default cannot be archived.
            assert_eq!(
                store.archive(&seeded.id).await.unwrap_err(),
                EnvironmentStoreError::DefaultEnvironmentProtected
            );
            // Missing / archived targets cannot become default.
            assert_eq!(
                store
                    .set_default_environment("env_missing")
                    .await
                    .unwrap_err(),
                EnvironmentStoreError::DefaultEnvironmentNotFound
            );
            let other = store
                .create(
                    "custom".into(),
                    "custom cloud".into(),
                    Default::default(),
                    EnvironmentConfig::default(),
                )
                .await
                .unwrap();
            let switched = store.set_default_environment(&other.id).await.unwrap();
            assert_eq!(switched.environment_id, other.id);
            assert_eq!(switched.revision, EnvironmentRevision(2));
            // Idempotent re-select preserves revision.
            assert_eq!(
                store.set_default_environment(&other.id).await.unwrap(),
                switched
            );
            // Former default is now archivable; new default is protected.
            assert!(
                store
                    .archive(&seeded.id)
                    .await
                    .unwrap()
                    .unwrap()
                    .archived_at
                    .is_some()
            );
            assert_eq!(
                store.archive(&other.id).await.unwrap_err(),
                EnvironmentStoreError::DefaultEnvironmentProtected
            );
            // Archived environment cannot be set back as default.
            assert_eq!(
                store.set_default_environment(&seeded.id).await.unwrap_err(),
                EnvironmentStoreError::DefaultEnvironmentArchived
            );
        }

        let inmem = InMemoryEnvRegistry::new(system_clock());
        verify(&inmem).await;
        let sqlite = r().await;
        verify(&sqlite).await;
    }

    #[tokio::test]
    async fn ensure_seeded_is_idempotent_and_preserves_user_edits_and_switched_default_parity() {
        async fn verify<R>(store: &R)
        where
            R: EnvironmentDefinitionQueries
                + EnvironmentDefinitionStore
                + EnvironmentRegistrationOutbox,
        {
            let seed = SeedEnvironment {
                id: awaken_environment_contract::DEFAULT_ENVIRONMENT_ID.into(),
                name: "Default".into(),
                description: Some("Default managed execution Environment".into()),
                metadata: Default::default(),
                scope: None,
                config: EnvironmentConfig::default(),
                sandbox_policy: None,
                set_as_default_if_unset: true,
            };
            let first = store.ensure_seeded(seed.clone()).await.unwrap();
            assert_eq!(first.revision, EnvironmentRevision(1));
            assert_eq!(
                store
                    .registration_intents(EnvironmentRegistrationIntentFilter::All)
                    .await
                    .unwrap()
                    .len(),
                1
            );

            // Re-seeding with different defaults must be a pure no-op.
            let mut altered_seed = seed.clone();
            altered_seed.name = "Overwritten?".into();
            let second = store.ensure_seeded(altered_seed).await.unwrap();
            assert_eq!(second, first);
            assert_eq!(
                store
                    .registration_intents(EnvironmentRegistrationIntentFilter::All)
                    .await
                    .unwrap()
                    .len(),
                1
            );

            // User edits to env_default survive subsequent startup ensure_seeded calls.
            let edited = store
                .update(
                    &first.id,
                    first.revision,
                    EnvUpdate {
                        name: Some("Team Default".into()),
                        description: Some(
                            awaken_environment_contract::EnvironmentFieldUpdate::Replace(
                                "Edited by operator".into(),
                            ),
                        ),
                        ..Default::default()
                    },
                )
                .await
                .unwrap()
                .unwrap();
            assert_eq!(edited.revision, EnvironmentRevision(2));
            let after_reseed = store.ensure_seeded(seed.clone()).await.unwrap();
            assert_eq!(after_reseed.revision, EnvironmentRevision(2));
            assert_eq!(after_reseed.name, "Team Default");
            assert_eq!(
                after_reseed.description.as_deref(),
                Some("Edited by operator")
            );

            // Switching default and archiving env_default must NOT be reverted by re-seeding.
            let custom = store
                .create(
                    "custom".into(),
                    "custom cloud".into(),
                    Default::default(),
                    EnvironmentConfig::default(),
                )
                .await
                .unwrap();
            let switched = store.set_default_environment(&custom.id).await.unwrap();
            assert_eq!(switched.environment_id, custom.id);
            assert_eq!(switched.revision, EnvironmentRevision(2));
            let archived = store.archive(&first.id).await.unwrap().unwrap();
            assert!(archived.archived_at.is_some());

            let reseeded_archived = store.ensure_seeded(seed).await.unwrap();
            assert!(
                reseeded_archived.archived_at.is_some(),
                "ensure_seeded must not resurrect an archived env_default"
            );
            assert_eq!(
                store.default_environment().await.unwrap(),
                Some(switched),
                "ensure_seeded must preserve an already-configured default selection"
            );
        }

        let inmem = InMemoryEnvRegistry::new(system_clock());
        verify(&inmem).await;
        let sqlite = r().await;
        verify(&sqlite).await;
    }

    #[tokio::test]
    async fn sqlite_seeded_default_ordering_places_env_default_before_sequential_environments() {
        let store = r().await;
        let seeded = store
            .ensure_seeded(SeedEnvironment {
                id: awaken_environment_contract::DEFAULT_ENVIRONMENT_ID.into(),
                name: "Default".into(),
                description: None,
                metadata: Default::default(),
                scope: None,
                config: EnvironmentConfig::default(),
                sandbox_policy: None,
                set_as_default_if_unset: true,
            })
            .await
            .unwrap();
        let first = store
            .create(
                "first".into(),
                String::new(),
                Default::default(),
                EnvironmentConfig::default(),
            )
            .await
            .unwrap();
        let second = store
            .create(
                "second".into(),
                String::new(),
                Default::default(),
                EnvironmentConfig::default(),
            )
            .await
            .unwrap();
        let active_ids: Vec<String> = store
            .list_active()
            .await
            .unwrap()
            .into_iter()
            .map(|e| e.id)
            .collect();
        assert_eq!(active_ids, vec![seeded.id, first.id, second.id]);
    }

    #[test]
    fn nullable_description_codec_preserves_all_three_storage_generations() {
        // Cause/effect graph: C1=new null, C2=new empty string, C3=new ordinary
        // or prefix-looking string, C4=legacy literal. Effects: E1=None,
        // E2=Some(""), E3=byte-exact Some(value), E4=legacy Some(value).
        // Decision rules R1=C1->E1, R2=C2->E2, R3=C3->E3, R4=C4->E4.
        // The NOT NULL database columns remain the one durable authority; this
        // codec prevents a second nullable shadow column or destructive rewrite.
        for value in [
            None,
            Some(String::new()),
            Some("ordinary".into()),
            Some("awaken-option-json:null".into()),
        ] {
            assert_eq!(
                decode_description(encode_description(&value)).unwrap(),
                value,
                "R1-R3"
            );
        }
        assert_eq!(
            decode_description(String::new()).unwrap(),
            Some(String::new()),
            "R4"
        );
    }

    #[test]
    fn persisted_invalid_environment_fails_closed_on_rehydration() {
        // C1 legacy/corrupt storage contains a malformed package plan -> E1
        // rehydration returns the same typed domain error rather than admitting
        // an invalid aggregate through a read-side bypass.
        let row = PersistedEnvRow {
            id: "env_invalid".into(),
            name: "invalid".into(),
            description: encode_description(&None),
            metadata_json: "{}".into(),
            config_json: serde_json::json!({
                "type": "cloud",
                "networking": {
                    "type": "limited",
                    "allow_package_managers": false
                },
                "packages": { "npm": ["--invalid"] }
            })
            .to_string(),
            archived_at: None,
            revision: 1,
            scope: None,
            sandbox_policy_json: None,
            created_at: "2026-02-03T04:05:06.007Z".into(),
            updated_at: "2026-02-03T04:05:06.007Z".into(),
        };
        assert_eq!(
            row.try_into_item().unwrap_err(),
            EnvironmentStoreError::InvalidConfig(
                InvalidEnvironmentConfig::InvalidPackageRequirement { manager: "npm" }
            )
        );
    }

    #[tokio::test]
    async fn legacy_create_without_original_history_reports_identity_without_replaying_the_head() {
        // V4 retained command fingerprints before V5/V6 introduced history.
        // Upgrade a real V4 database whose head advanced: the original v1
        // cannot be reconstructed from v2, and retry must leave every fact intact.
        let pool = EmbeddedSqlite::memory().open().await.unwrap();
        let full = env_bundle().unwrap();
        let legacy =
            MigrationBundle::new(full.bundle_id(), full.migrations()[..4].to_vec()).unwrap();
        SqliteMigrationRunner::with_prefix(pool.sqlx().clone(), NS)
            .unwrap()
            .run_bundle(&legacy)
            .await
            .unwrap();
        let command = CreateEnvironmentCommand {
            command_id: "legacy-create".into(),
            name: "original".into(),
            description: None,
            metadata: Default::default(),
            scope: None,
            config: config(),
            sandbox_policy: None,
        };
        sqlx::query("INSERT INTO env_registry_env (env_id, seq, name, description, metadata_json, config_json, revision) VALUES ('env_legacy', 0, 'later', '', '{}', ?1, 2)")
            .bind(config_str(&command.config).unwrap()).execute(&pool).await.unwrap();
        sqlx::query("INSERT INTO env_registry_create_command (command_id, fingerprint, env_id) VALUES (?1, ?2, 'env_legacy')")
            .bind(&command.command_id).bind(command.fingerprint()).execute(&pool).await.unwrap();
        let registry = SqliteEnvRegistry::from_pool(pool, awaken_time::system_clock())
            .await
            .unwrap();
        let head = registry.get("env_legacy").await.unwrap().unwrap();
        let intents = registry
            .registration_intents(EnvironmentRegistrationIntentFilter::All)
            .await
            .unwrap();
        for _ in 0..2 {
            assert_eq!(
                registry.find_create_result(&command).await.unwrap_err(),
                CreateEnvironmentError::OriginalResultUnavailable {
                    environment_id: head.id.clone()
                },
                "read-only lookup cannot invent legacy revision one"
            );
            assert_eq!(
                registry.create_once(command.clone()).await.unwrap_err(),
                CreateEnvironmentError::OriginalResultUnavailable {
                    environment_id: head.id.clone()
                }
            );
            assert_eq!(
                registry.get("env_legacy").await.unwrap(),
                Some(head.clone())
            );
            assert!(
                registry
                    .get_revision("env_legacy", EnvironmentRevision(1))
                    .await
                    .unwrap()
                    .is_none()
            );
            assert_eq!(
                registry
                    .registration_intents(EnvironmentRegistrationIntentFilter::All)
                    .await
                    .unwrap(),
                intents
            );
        }
    }

    #[tokio::test]
    async fn migration_from_v8_seeds_exact_registration_history_once() {
        // FMECA: F1 upgrading an existing authority leaves old revisions without
        // intents (S9/O4/D7, RPN252); F2 the archived current row is expanded into
        // registrations instead of its terminal withdrawal (S10/O2/D5, RPN100);
        // F3 a restart duplicates seeded work (S6/O3/D3, RPN54). Mitigation is the
        // checksum-ledgered V9 table plus V10 history seed.
        // Cause/effect decision table:
        // | Rule | legacy history | terminal | migration run | effect |
        // | M1 | v1,v2 | no  | first  | two pending Register intents |
        // | M2 | v1..v3 | yes | first  | v3 is pending Withdraw |
        // | M3 | v1..v3 | yes | repeat | exactly the same three intents |
        let pool = EmbeddedSqlite::memory().open().await.unwrap();
        let full = env_bundle().unwrap();
        let legacy =
            MigrationBundle::new(full.bundle_id(), full.migrations()[..8].to_vec()).unwrap();
        let runner = SqliteMigrationRunner::with_prefix(pool.sqlx().clone(), NS).unwrap();
        runner.run_bundle(&legacy).await.unwrap();
        sqlx::raw_sql(
            r#"
                INSERT INTO env_registry_env
                    (env_id, seq, name, description, metadata_json, config_json,
                     archived_at, revision, scope, sandbox_policy_json)
                VALUES ('env_legacy', 0, 'legacy', '', '{}', '{"type":"self_hosted"}',
                        '2026-01-01T00:00:00Z', 3, NULL, NULL);
                INSERT INTO env_registry_revision
                    (env_id, revision, name, description, metadata_json, config_json,
                     archived_at, scope, sandbox_policy_json)
                VALUES
                    ('env_legacy', 1, 'v1', '', '{}', '{"type":"self_hosted"}', NULL, NULL, NULL),
                    ('env_legacy', 2, 'v2', '', '{}', '{"type":"self_hosted"}', NULL, NULL, NULL),
                    ('env_legacy', 3, 'v3', '', '{}', '{"type":"self_hosted"}',
                     '2026-01-01T00:00:00Z', NULL, NULL);
                "#,
        )
        .execute(&pool)
        .await
        .unwrap();
        let applied = runner.run_bundle(&full).await.unwrap();
        assert_eq!(
            applied
                .iter()
                .map(|migration| migration.version)
                .collect::<Vec<_>>(),
            [9, 10, 11, 12, 13],
            "M1/M2"
        );
        assert!(runner.run_bundle(&full).await.unwrap().is_empty(), "M3");
        // M4: rows that predate the observation columns carry the only real
        // instant available — when this install added them — never the empty
        // placeholder the ALTER needed and never a frozen literal.
        for table in ["env", "revision"] {
            let stamps: Vec<(String, String)> = sqlx::query_as(
                // Identifiers come only from the closed fixture table/column lists or integer schema coordinates.
                sqlx::AssertSqlSafe(format!(
                    "SELECT created_at, updated_at FROM env_registry_{table}"
                )),
            )
            .fetch_all(&pool)
            .await
            .unwrap();
            assert!(!stamps.is_empty(), "M4 {table} rows");
            for (created, updated) in stamps {
                assert_eq!(created, updated, "M4 {table} backfill is one reading");
                assert!(
                    awaken_time::utc::rfc3339_to_epoch_millis(&created)
                        .is_some_and(|millis| millis > 0),
                    "M4 {table} backfilled a real instant, got {created:?}"
                );
                assert_ne!(
                    created, "2026-01-01T00:00:00Z",
                    "M4 {table} not the frozen literal"
                );
            }
        }

        let registry = SqliteEnvRegistry::from_pool(pool, system_clock())
            .await
            .unwrap();
        let intents = registry
            .registration_intents(EnvironmentRegistrationIntentFilter::All)
            .await
            .unwrap();
        assert_eq!(intents.len(), 3, "M3");
        assert!(intents.iter().all(|intent| !intent.delivered), "M1-M3");
        assert_eq!(
            intents[0].operation,
            EnvironmentRegistrationOperation::Register,
            "M1"
        );
        assert_eq!(
            intents[1].operation,
            EnvironmentRegistrationOperation::Register,
            "M1"
        );
        assert_eq!(
            intents[2].operation,
            EnvironmentRegistrationOperation::Withdraw,
            "M2"
        );
    }

    #[tokio::test]
    async fn failed_intent_insert_rolls_back_the_whole_create_transaction() {
        // FMECA: the intent insert fails after current/revision/command writes
        // (S10/O3/D8, RPN240). Cause C1=injected final insert failure must imply
        // E1=typed store error and E2=zero current, revision, command, and intent
        // rows. This is the transaction-rollback rule the success conformance
        // cannot prove merely by observing paired rows.
        let registry = r().await;
        sqlx::raw_sql(
            "CREATE TRIGGER env_registry_fail_intent BEFORE INSERT \
             ON env_registry_registration_intent BEGIN \
             SELECT RAISE(ABORT, 'injected intent failure'); END;",
        )
        .execute(&registry.pool)
        .await
        .unwrap();
        let result = registry
            .create_once(CreateEnvironmentCommand {
                command_id: "rollback-create".into(),
                name: "rollback".into(),
                description: None,
                metadata: Default::default(),
                scope: None,
                config: config(),
                sandbox_policy: None,
            })
            .await;
        assert!(
            matches!(result, Err(CreateEnvironmentError::Store(_))),
            "E1"
        );
        for (rule, table) in [
            ("current", "env_registry_env"),
            ("revision", "env_registry_revision"),
            ("command", "env_registry_create_command"),
            ("intent", "env_registry_registration_intent"),
        ] {
            let count: i64 = sqlx::query_scalar(
                // Identifiers come only from the closed fixture table/column lists or integer schema coordinates.
                sqlx::AssertSqlSafe(format!("SELECT COUNT(*) FROM {table}")),
            )
            .fetch_one(&registry.pool)
            .await
            .unwrap();
            assert_eq!(count, 0, "E2/{rule}");
        }
    }

    fn config() -> EnvironmentConfig {
        EnvironmentConfig::SelfHosted
    }

    async fn r() -> SqliteEnvRegistry {
        SqliteEnvRegistry::open_in_memory(system_clock())
            .await
            .unwrap()
    }

    /// Failure-mode rule: losing the SQLite connection is an adapter error,
    /// never a process-wide panic and never an invented empty catalog.
    #[tokio::test]
    async fn sqlite_lock_failure_is_reported_by_every_read_boundary() {
        let registry = r().await;
        // The pool is the one route to the connection; closing it is the sqlx
        // counterpart of the poisoned connection lock.
        registry.pool.close().await;

        assert!(registry.list_active().await.is_err());
        assert!(registry.list_all().await.is_err());
        assert!(registry.get("env_missing").await.is_err());
        assert!(registry.exists("env_missing").await.is_err());
    }

    #[tokio::test]
    async fn corrupt_persisted_environment_is_never_silently_defaulted_or_panicked() {
        // Corruption decision table:
        // | persisted fact       | old behavior       | required observation |
        // | metadata_json        | invented `{}`      | typed store error    |
        // | config_json          | process panic      | typed store error    |
        // | sandbox_policy_json  | process panic      | typed store error    |
        // A storage adapter may decode domain values, but it must neither repair
        // authority data implicitly nor terminate the process when that data is bad.
        for column in ["metadata_json", "config_json", "sandbox_policy_json"] {
            let registry = r().await;
            let environment = registry
                .create(
                    format!("corrupt-{column}"),
                    String::new(),
                    BTreeMap::new(),
                    config(),
                )
                .await
                .expect("create Environment fixture");
            sqlx::query(
                // Identifiers come only from the closed fixture table/column lists or integer schema coordinates.
                sqlx::AssertSqlSafe(format!(
                    "UPDATE env_registry_env SET {column} = 'not-json' WHERE env_id = ?1"
                )),
            )
            .bind(&environment.id)
            .execute(&registry.pool)
            .await
            .expect("inject corrupt persisted value");

            assert!(registry.get(&environment.id).await.is_err(), "{column}");
            assert!(registry.list_all().await.is_err(), "{column}");
        }
    }

    #[tokio::test]
    async fn create_get_list_archive_survive_the_store() {
        let r = r().await;
        let e = r
            .create("prod".into(), "d".into(), BTreeMap::new(), config())
            .await
            .expect("create Environment");
        assert!(e.is_self_hosted());
        let got = r
            .get(&e.id)
            .await
            .expect("read Environment store operation")
            .expect("get");
        assert_eq!(got.name, "prod");
        assert_eq!(r.list_active().await.expect("list Environments").len(), 1);
        r.archive(&e.id)
            .await
            .expect("archive Environment store operation")
            .expect("archive");
        assert!(
            r.list_active().await.expect("list Environments").is_empty(),
            "archived drops from active"
        );
        assert!(
            r.get(&e.id).await.expect("read Environment").is_some(),
            "still retrievable"
        );
    }

    #[tokio::test]
    async fn update_patches_and_metadata_null_deletes() {
        let r = r().await;
        let e = r
            .create(
                "e".into(),
                String::new(),
                BTreeMap::from([("keep".into(), "1".into()), ("drop".into(), "2".into())]),
                config(),
            )
            .await
            .expect("create Environment");
        let up = r
            .update(
                &e.id,
                e.revision,
                EnvUpdate {
                    name: Some("renamed".into()),
                    metadata: Some(BTreeMap::from([("drop".into(), None)])),
                    ..Default::default()
                },
            )
            .await
            .expect("update Environment store operation")
            .expect("update");
        assert_eq!(up.name, "renamed");
        assert!(up.metadata.contains_key("keep"));
        assert!(!up.metadata.contains_key("drop"), "null deletes");
        // config preserved through the round-trip
        assert_eq!(up.config, config(), "config round-trips");
    }

    async fn registration_outbox_conformance<R>(registry: &R)
    where
        R: EnvironmentDefinitionQueries
            + EnvironmentDefinitionStore
            + EnvironmentRegistrationOutbox,
    {
        // The decision table is owned by the shared conformance suite (T20-C01)
        // so the backend rows and the negative-control wrappers run one table.
        awaken_store_conformance::env_registry::registration_outbox_decision_table(registry).await;
    }

    #[tokio::test]
    async fn every_registry_adapter_obeys_the_registration_outbox_decision_table() {
        // FMECA and mitigations for the Control authority boundary:
        // F1 revision commits without delivery intent (S9/O3/D7, RPN189) -> the
        // same DB transaction inserts both rows and the FK binds the exact pair;
        // F2 delivery succeeds but acknowledgement is lost (S5/O4/D2, RPN40) ->
        // the intent remains pending and the idempotent registrar is retried;
        // F3 archive is reconstructed as registration (S9/O2/D5, RPN90) -> the
        // immutable operation is stored with the terminal revision, never inferred
        // from a later current scan; F4 restart loses an in-memory projection
        // (S7/O3/D2, RPN42) -> `All` replays the same durable intent log; F5 an
        // identical update retry mints another revision (S6/O4/D3, RPN72) -> the
        // canonical patch reports no fact change and appends neither row.
        //
        // Cause/effect graph: C1=create; C2=update; C3=archive; C4=acknowledged;
        // C5=Pending filter; C6=All filter. Effects: E1=exact Register intent;
        // E2=exact Withdraw intent; E3=acknowledged work absent from Pending;
        // E4=all immutable intents remain recoverable.
        // | Rule | mutation | ack | filter  | effect |
        // | O1   | create   | no  | Pending | v1 Register (E1) |
        // | O2   | update   | yes | Pending | v1 only (E1,E3) |
        // | O2b  | same update | yes | All | still v1,v2 (no-op replay) |
        // | O3   | archive  | no  | Pending | v1 + v3 Withdraw (E2,E3) |
        // | O4   | all      | any | All     | v1,v2,v3 retained (E4) |
        registration_outbox_conformance(&r().await).await;
        registration_outbox_conformance(&InMemoryEnvRegistry::new(awaken_time::system_clock()))
            .await;
    }

    #[tokio::test]
    async fn file_open_and_pg_connect_entry_points() {
        let dir = tempfile::tempdir().expect("owned Environment SQLite directory");
        let path = dir.path().join("env.db");
        let r = SqliteEnvRegistry::open(path.to_str().unwrap(), system_clock())
            .await
            .expect("open file db");
        let e = r
            .create("e".into(), String::new(), BTreeMap::new(), config())
            .await
            .expect("create SQLite Environment");
        assert!(r.exists(&e.id).await.expect("read SQLite Environment"));
        r.pool.close().await;
        drop(r);
        dir.close()
            .expect("remove owned Environment SQLite directory");
        if let Some(url) = awaken_reliability_testkit::postgres_fixture_url() {
            let r = PostgresEnvRegistry::connect(&url, system_clock())
                .await
                .expect("configured PostgreSQL Environment must connect");
            let e = r
                .create("c".into(), String::new(), BTreeMap::new(), config())
                .await
                .expect("create PostgreSQL Environment");
            assert!(r.exists(&e.id).await.expect("read PostgreSQL Environment"));
            r.archive(&e.id)
                .await
                .expect("archive PostgreSQL Environment");
        }
    }

    /// Live PostgreSQL parity over the same bundle in isolated schemas.
    /// Missing optional configuration is explicit; configured failure is red.
    #[tokio::test]
    async fn postgres_parity_over_a_live_db() {
        use sqlx::Executor;

        let Some(url) = awaken_reliability_testkit::postgres_fixture_url() else {
            return;
        };
        let admin = awaken_sql_storage::postgres_pool_options()
            .max_connections(1)
            .acquire_timeout(std::time::Duration::from_secs(3))
            .connect(&url)
            .await
            .expect("configured PostgreSQL parity fixture must connect");
        // Harness rule PG-H: each run owns fresh nonce schemas and drops only
        // those, so parallel or repeated runs never delete another's schema.
        let nonce = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let owner = std::process::id();
        let parity_schema = format!("t_env_registry_{owner}_{nonce:x}");
        let instants_schema = format!("t_env_registry_instants_{owner}_{nonce:x}");
        for schema in [&parity_schema, &instants_schema] {
            admin
                .execute(
                    // Identifiers come only from the closed fixture table/column lists or integer schema coordinates.
                    sqlx::AssertSqlSafe(format!("CREATE SCHEMA {schema}")),
                )
                .await
                .expect("schema");
        }
        let scoped = |schema: &str| {
            url.parse::<sqlx::postgres::PgConnectOptions>()
                .expect("parse the configured parity fixture")
                .options([("search_path", schema)])
        };
        let instants_pool = awaken_sql_storage::postgres_pool_options()
            .max_connections(2)
            .acquire_timeout(std::time::Duration::from_secs(3))
            .connect_with(scoped(&instants_schema))
            .await
            .expect("instants schema pool");
        let pool = awaken_sql_storage::postgres_pool_options()
            .max_connections(2)
            .acquire_timeout(std::time::Duration::from_secs(3))
            .connect_with(scoped(&parity_schema))
            .await
            .expect("schema pool");
        // Observation parity first, on its own schema and its own hand-driven
        // clock: the Postgres adapter must write the same injected reading the
        // reference and SQLite siblings do (create -> both instants; update ->
        // only `updated_at`; archive -> `archived_at` == `updated_at`), and it
        // must persist them rather than recompute on read.
        {
            use awaken_lease_testkit::ManualClock;
            use awaken_time::utc::epoch_millis_to_rfc3339;

            const CREATED: u64 = 1_700_000_000_000;
            const UPDATED: u64 = CREATED + 4_000;
            const ARCHIVED: u64 = CREATED + 9_000;

            let clock = Arc::new(ManualClock::new(CREATED));
            let observed = PostgresEnvRegistry::with_pool(instants_pool.clone(), clock.clone())
                .await
                .expect("observation store");
            let item = observed
                .create(
                    "pg-instants".into(),
                    String::new(),
                    BTreeMap::new(),
                    EnvironmentConfig::SelfHosted,
                )
                .await
                .expect("pg create");
            assert_eq!(
                item.created_at,
                Some(epoch_millis_to_rfc3339(CREATED)),
                "pg create stamps the injected reading"
            );
            assert_eq!(item.updated_at, item.created_at, "pg create: one reading");
            clock.set(UPDATED);
            let updated = observed
                .update(
                    &item.id,
                    item.revision,
                    EnvUpdate {
                        name: Some("pg-renamed".into()),
                        ..Default::default()
                    },
                )
                .await
                .expect("pg update")
                .expect("pg updated record");
            assert_eq!(
                updated.created_at, item.created_at,
                "pg acceptance is fixed"
            );
            assert_eq!(
                updated.updated_at,
                Some(epoch_millis_to_rfc3339(UPDATED)),
                "pg update advances only the commit instant"
            );
            clock.set(ARCHIVED);
            let archived = observed
                .archive(&item.id)
                .await
                .expect("pg archive")
                .expect("pg archived record");
            let at_archive = Some(epoch_millis_to_rfc3339(ARCHIVED));
            assert_eq!(archived.archived_at, at_archive, "pg archive instant");
            assert_eq!(archived.updated_at, at_archive, "pg archive: one reading");
            // Round trip: a reader on a different clock sees the written values.
            let reread = PostgresEnvRegistry::with_pool(instants_pool.clone(), system_clock())
                .await
                .expect("reader store")
                .get(&item.id)
                .await
                .expect("pg reread")
                .expect("pg record survives");
            assert_eq!(reread.created_at, item.created_at, "pg round trip");
            assert_eq!(reread.updated_at, at_archive, "pg round trip");
        }

        let r = PostgresEnvRegistry::with_pool(pool, system_clock())
            .await
            .expect("store");

        // The shared cause/effect rules above run unchanged against PostgreSQL;
        // this is adapter parity, not a PostgreSQL-specific reinterpretation.
        registration_outbox_conformance(&r).await;

        // The same I1-I7 decision table owns operand admission, atomic rollback,
        // prepared-package persistence and fixture archival on all backends.
        awaken_store_conformance::env_registry::package_network_invariant_is_atomic(&r).await;

        // PostgreSQL transaction-failure parity for the SQLite rollback rule:
        // C1 the final intent insert raises -> E1 create fails and E2 every table
        // count remains at its pre-command value.
        let tables = [
            "env_registry_env",
            "env_registry_revision",
            "env_registry_create_command",
            "env_registry_registration_intent",
        ];
        let mut before = Vec::new();
        for table in &tables {
            before.push(
                sqlx::query_scalar::<_, i64>(
                    // Identifiers come only from the closed fixture table/column lists or integer schema coordinates.
                    sqlx::AssertSqlSafe(format!("SELECT COUNT(*) FROM {table}")),
                )
                .fetch_one(&r.pool)
                .await
                .unwrap(),
            );
        }
        sqlx::query(
            "CREATE FUNCTION env_registry_reject_intent() RETURNS trigger \
             LANGUAGE plpgsql AS $$ BEGIN RAISE EXCEPTION 'injected intent failure'; END $$",
        )
        .execute(&r.pool)
        .await
        .unwrap();
        sqlx::query(
            "CREATE TRIGGER env_registry_fail_intent BEFORE INSERT \
             ON env_registry_registration_intent FOR EACH ROW \
             EXECUTE FUNCTION env_registry_reject_intent()",
        )
        .execute(&r.pool)
        .await
        .unwrap();
        let failed = r
            .create_once(CreateEnvironmentCommand {
                command_id: "postgres-rollback".into(),
                name: "rollback".into(),
                description: None,
                metadata: Default::default(),
                scope: None,
                config: config(),
                sandbox_policy: None,
            })
            .await;
        assert!(
            matches!(failed, Err(CreateEnvironmentError::Store(_))),
            "E1"
        );
        for (index, table) in tables.iter().enumerate() {
            let after = sqlx::query_scalar::<_, i64>(
                // Identifiers come only from the closed fixture table/column lists or integer schema coordinates.
                sqlx::AssertSqlSafe(format!("SELECT COUNT(*) FROM {table}")),
            )
            .fetch_one(&r.pool)
            .await
            .unwrap();
            assert_eq!(after, before[index], "E2/{table}");
        }
        sqlx::query("DROP TRIGGER env_registry_fail_intent ON env_registry_registration_intent")
            .execute(&r.pool)
            .await
            .unwrap();
        sqlx::query("DROP FUNCTION env_registry_reject_intent()")
            .execute(&r.pool)
            .await
            .unwrap();

        let e = r
            .create("prod".into(), "d".into(), BTreeMap::new(), config())
            .await
            .expect("create Environment");
        assert!(r.exists(&e.id).await.expect("read Environment"));
        assert_eq!(
            r.get(&e.id)
                .await
                .expect("read Environment store operation")
                .expect("get")
                .name,
            "prod"
        );
        assert_eq!(r.list_active().await.expect("list Environments").len(), 1);
        let up = r
            .update(
                &e.id,
                e.revision,
                EnvUpdate {
                    name: Some("renamed".into()),
                    metadata: Some(BTreeMap::from([("t".into(), Some("x".into()))])),
                    ..Default::default()
                },
            )
            .await
            .expect("update Environment store operation")
            .expect("update");
        assert_eq!(up.name, "renamed");
        assert_eq!(up.config, config(), "config round-trips");
        assert_eq!(up.metadata.get("t").map(String::as_str), Some("x"));
        r.archive(&e.id)
            .await
            .expect("archive Environment store operation")
            .expect("archive");
        assert!(
            r.list_active().await.expect("list Environments").is_empty(),
            "archived drops from active"
        );
        assert!(
            r.get(&e.id).await.expect("read Environment").is_some(),
            "still retrievable"
        );
        assert!(
            r.get_revision(&e.id, EnvironmentRevision(1))
                .await
                .expect("read Environment revision")
                .is_some(),
            "terminal archive preserves exact history"
        );

        // An unavailable durable backend is observable as a store failure rather
        // than a false empty result or a panic.
        r.pool.close().await;
        assert!(r.list_active().await.is_err());
        assert!(r.get(&e.id).await.is_err());
        instants_pool.close().await;
        for schema in [&parity_schema, &instants_schema] {
            admin
                .execute(
                    // Identifiers come only from the closed fixture table/column lists or integer schema coordinates.
                    sqlx::AssertSqlSafe(format!("DROP SCHEMA {schema} CASCADE")),
                )
                .await
                .expect("drop only this run's schema");
        }
        admin.close().await;
    }

    #[tokio::test]
    async fn sqlite_list_page_keyset_paginates_active_archived_and_unknown_cursors() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("env.sqlite");
        let store = SqliteEnvRegistry::open(db_path.to_str().unwrap(), awaken_time::system_clock())
            .await
            .unwrap();
        let mut ids = Vec::new();
        for idx in 1..=5 {
            let outcome = store
                .create_once(CreateEnvironmentCommand {
                    command_id: format!("cmd-page-{idx}"),
                    name: format!("env-{idx}"),
                    description: None,
                    metadata: Default::default(),
                    scope: None,
                    config: config(),
                    sandbox_policy: None,
                })
                .await
                .unwrap();
            ids.push(outcome.item().id.clone());
        }
        // Archive the 3rd environment to exercise active vs include_archived filtering.
        store.archive(&ids[2]).await.unwrap();

        // Active keyset pages (limit = 2): [0, 1] -> next=ids[1], then [3, 4] -> next=None.
        let p1 = store
            .list_page(&awaken_environment_contract::EnvironmentPageQuery {
                include_archived: false,
                after_id: None,
                limit: 2,
            })
            .await
            .unwrap();
        assert_eq!(
            p1.items.iter().map(|i| i.id.as_str()).collect::<Vec<_>>(),
            vec![ids[0].as_str(), ids[1].as_str()]
        );
        assert_eq!(p1.next_page.as_deref(), Some(ids[1].as_str()));

        let p2 = store
            .list_page(&awaken_environment_contract::EnvironmentPageQuery {
                include_archived: false,
                after_id: p1.next_page.clone(),
                limit: 2,
            })
            .await
            .unwrap();
        assert_eq!(
            p2.items.iter().map(|i| i.id.as_str()).collect::<Vec<_>>(),
            vec![ids[3].as_str(), ids[4].as_str()]
        );
        assert_eq!(p2.next_page, None);

        // Archived cursor under include_archived=false yields an empty terminal page.
        let archived_cursor = store
            .list_page(&awaken_environment_contract::EnvironmentPageQuery {
                include_archived: false,
                after_id: Some(ids[2].clone()),
                limit: 2,
            })
            .await
            .unwrap();
        assert!(archived_cursor.items.is_empty());
        assert_eq!(archived_cursor.next_page, None);

        // Same cursor under include_archived=true resumes right after ids[2].
        let with_archived = store
            .list_page(&awaken_environment_contract::EnvironmentPageQuery {
                include_archived: true,
                after_id: Some(ids[2].clone()),
                limit: 2,
            })
            .await
            .unwrap();
        assert_eq!(
            with_archived
                .items
                .iter()
                .map(|i| i.id.as_str())
                .collect::<Vec<_>>(),
            vec![ids[3].as_str(), ids[4].as_str()]
        );
        assert_eq!(with_archived.next_page, None);

        // Unknown cursor yields an empty terminal page.
        let unknown = store
            .list_page(&awaken_environment_contract::EnvironmentPageQuery {
                include_archived: true,
                after_id: Some("env_does_not_exist".into()),
                limit: 2,
            })
            .await
            .unwrap();
        assert!(unknown.items.is_empty());
        assert_eq!(unknown.next_page, None);
    }
}
