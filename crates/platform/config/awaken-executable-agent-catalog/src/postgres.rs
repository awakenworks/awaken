// @formal entrypoint executable_projection.concurrent_refresh_is_serialized_per_domain
// @formal entrypoint executable_projection.cursor_never_leads_installed_projection
// @formal entrypoint executable_projection.installed_projection_never_leads_authority
//! PostgreSQL durability adapter for executable Agent registration.
//!
//! The database stores the existing boundary commands. It does not reproduce
//! catalog transition rules: construction and every mutation replay commands
//! through [`ExecutableAgentCatalog`], the sole state machine.
#![cfg_attr(
    not(test),
    deny(
        clippy::cast_possible_wrap,
        clippy::cast_sign_loss,
        clippy::cast_possible_truncation
    )
)]

use std::sync::Arc;

use async_trait::async_trait;
use awaken_durable_projection::{
    ProjectionBatch, ProjectionLoadError, ProjectionLog, ProjectionRefreshDomain, Sequenced,
    load_full, load_refresh,
};
use awaken_executable_agent_contract::{
    ExecutableAgentRegistrar, ExecutableAgentRegistration, ExecutableAgentRegistrationError,
    ExecutableAgentRegistrationOutcome, ExecutableAgentWithdrawal,
    ExecutableAgentWithdrawalOutcome,
};
use sqlx::postgres::PgPool;

use crate::schema::{NS, executable_agent_catalog_bundle};
use crate::{
    DEFAULT_HISTORY_CACHE_CAPACITY, ExecutableAgentCatalog, HistoricalCatalogBacking,
    LocalExecutableAgentRegistrar, PublicationTimeEvidence,
};

const REGISTRATION_KIND: &str = "registration";
const WITHDRAWAL_KIND: &str = "withdrawal";
const PUBLICATION_TIME_KIND: &str = "publication_time";

#[derive(Clone, Debug, PartialEq)]
enum CatalogCommand {
    Registration(Box<ExecutableAgentRegistration>),
    Withdrawal(ExecutableAgentWithdrawal),
    PublicationTime(PublicationTimeEvidence),
}

impl CatalogCommand {
    fn identity(&self) -> (&str, &str, u64, &'static str) {
        match self {
            Self::Registration(command) => (
                &command.workspace_id,
                &command.agent_id,
                command.source_revision,
                REGISTRATION_KIND,
            ),
            Self::Withdrawal(command) => (
                &command.workspace_id,
                &command.agent_id,
                command.lifecycle_revision,
                WITHDRAWAL_KIND,
            ),
            Self::PublicationTime(command) => (
                &command.workspace_id,
                &command.agent_id,
                command.source_revision,
                PUBLICATION_TIME_KIND,
            ),
        }
    }

    fn encode(&self) -> Result<String, ExecutableAgentRegistrationError> {
        match self {
            Self::Registration(command) => serde_json::to_string(command),
            Self::Withdrawal(command) => serde_json::to_string(command),
            Self::PublicationTime(command) => serde_json::to_string(command),
        }
        .map_err(storage)
    }

    fn decode(
        workspace_id: &str,
        agent_id: &str,
        lifecycle_revision: i64,
        kind: &str,
        encoded: &str,
    ) -> Result<Self, ExecutableAgentRegistrationError> {
        let revision = u64::try_from(lifecycle_revision)
            .map_err(|_| storage("negative executable Agent lifecycle revision"))?;
        let command = match kind {
            REGISTRATION_KIND => Self::Registration(Box::new(
                serde_json::from_str(encoded).map_err(|error| corrupt(kind, error))?,
            )),
            WITHDRAWAL_KIND => Self::Withdrawal(
                serde_json::from_str(encoded).map_err(|error| corrupt(kind, error))?,
            ),
            PUBLICATION_TIME_KIND => Self::PublicationTime(
                serde_json::from_str(encoded).map_err(|error| corrupt(kind, error))?,
            ),
            other => return Err(storage(format!("unknown catalog command kind `{other}`"))),
        };
        let (stored_workspace, stored_agent, stored_revision, stored_kind) = command.identity();
        if stored_workspace != workspace_id
            || stored_agent != agent_id
            || stored_revision != revision
            || stored_kind != kind
        {
            return Err(storage(
                "catalog command columns do not match the serialized command",
            ));
        }
        Ok(command)
    }
}

fn storage(error: impl std::fmt::Display) -> ExecutableAgentRegistrationError {
    ExecutableAgentRegistrationError::Storage(error.to_string())
}

fn corrupt(kind: &str, error: impl std::fmt::Display) -> ExecutableAgentRegistrationError {
    storage(format!("decode persisted {kind} command: {error}"))
}

#[async_trait]
trait CatalogCommandLog:
    ProjectionLog<CatalogCommand, Error = ExecutableAgentRegistrationError>
    + HistoricalCatalogBacking
    + Send
    + Sync
{
    async fn append(
        &self,
        command: &CatalogCommand,
    ) -> Result<u64, ExecutableAgentRegistrationError>;
}

struct PostgresCatalogCommandLog {
    pool: PgPool,
}

#[async_trait]
impl CatalogCommandLog for PostgresCatalogCommandLog {
    async fn append(
        &self,
        command: &CatalogCommand,
    ) -> Result<u64, ExecutableAgentRegistrationError> {
        let (workspace_id, agent_id, revision, kind) = command.identity();
        let revision = i64::try_from(revision)
            .map_err(|_| storage("executable Agent lifecycle revision exceeds i64 storage"))?;
        let encoded = command.encode()?;
        let mut transaction = self.pool.begin().await.map_err(storage)?;
        let inserted: Option<i64> = sqlx::query_scalar(
            "INSERT INTO executable_agent_command \
                (workspace_id, agent_id, lifecycle_revision, command_kind, command_json) \
             VALUES ($1, $2, $3, $4, $5) \
             ON CONFLICT (workspace_id, agent_id, lifecycle_revision, command_kind) \
             DO NOTHING \
             RETURNING command_sequence",
        )
        .bind(workspace_id)
        .bind(agent_id)
        .bind(revision)
        .bind(kind)
        .bind(&encoded)
        .fetch_optional(&mut *transaction)
        .await
        .map_err(storage)?;
        let sequence = if let Some(sequence) = inserted {
            sequence
        } else {
            let (existing, sequence): (String, i64) = sqlx::query_as(
                "SELECT command_json, command_sequence FROM executable_agent_command \
                 WHERE workspace_id = $1 AND agent_id = $2 \
                   AND lifecycle_revision = $3 AND command_kind = $4",
            )
            .bind(workspace_id)
            .bind(agent_id)
            .bind(revision)
            .bind(kind)
            .fetch_one(&mut *transaction)
            .await
            .map_err(storage)?;
            if existing != encoded {
                return Err(ExecutableAgentRegistrationError::Conflict(format!(
                    "Workspace `{workspace_id}` Agent `{agent_id}` revision {revision} \
                     already has a different {kind} command"
                )));
            }
            sequence
        };
        transaction.commit().await.map_err(storage)?;
        u64::try_from(sequence).map_err(|_| storage("negative executable Agent command sequence"))
    }
}

#[async_trait]
impl ProjectionLog<CatalogCommand> for PostgresCatalogCommandLog {
    type Error = ExecutableAgentRegistrationError;

    async fn high_water(&self) -> Result<u64, Self::Error> {
        let high: i64 = sqlx::query_scalar(
            "SELECT COALESCE(MAX(command_sequence), 0) FROM executable_agent_command",
        )
        .fetch_one(&self.pool)
        .await
        .map_err(storage)?;
        u64::try_from(high).map_err(|_| storage("negative executable Agent high-water mark"))
    }

    async fn load_range(
        &self,
        after: u64,
        through: u64,
    ) -> Result<Vec<Sequenced<CatalogCommand>>, ExecutableAgentRegistrationError> {
        const LOAD_RANGE_BATCH_LIMIT: i64 = 64;
        let mut cursor = i64::try_from(after)
            .map_err(|_| storage("executable Agent command sequence exceeds i64 storage"))?;
        let through = i64::try_from(through)
            .map_err(|_| storage("executable Agent high-water mark exceeds i64 storage"))?;
        let mut out = Vec::new();
        while cursor < through {
            // Fetch bounded 64-row pages so sqlx's persistent per-connection
            // `PgStream` `BytesMut` read buffer never balloons to tens of MiB
            // when rehydrating thousands of historical Agent publications.
            let rows: Vec<(i64, String, String, i64, String, String)> = sqlx::query_as(
                "SELECT command_sequence, workspace_id, agent_id, lifecycle_revision, command_kind, command_json \
                 FROM executable_agent_command \
                 WHERE command_sequence > $1 AND command_sequence <= $2 \
                 ORDER BY command_sequence \
                 LIMIT $3",
            )
            .bind(cursor)
            .bind(through)
            .bind(LOAD_RANGE_BATCH_LIMIT)
            .fetch_all(&self.pool)
            .await
            .map_err(storage)?;
            if rows.is_empty() {
                break;
            }
            let batch_len = rows.len();
            for (sequence, workspace, agent, revision, kind, encoded) in rows {
                cursor = sequence;
                out.push(Sequenced {
                    sequence: u64::try_from(sequence)
                        .map_err(|_| storage("negative executable Agent command sequence"))?,
                    command: CatalogCommand::decode(&workspace, &agent, revision, &kind, &encoded)?,
                });
            }
            if i64::try_from(batch_len).unwrap_or(i64::MAX) < LOAD_RANGE_BATCH_LIMIT {
                break;
            }
        }
        Ok(out)
    }
}

#[async_trait]
impl HistoricalCatalogBacking for PostgresCatalogCommandLog {
    async fn load_registration(
        &self,
        workspace_id: &str,
        agent_id: &str,
        source_revision: u64,
    ) -> Result<Option<ExecutableAgentRegistration>, ExecutableAgentRegistrationError> {
        let revision = i64::try_from(source_revision)
            .map_err(|_| storage("executable Agent lifecycle revision exceeds i64 storage"))?;
        let encoded: Option<String> = sqlx::query_scalar(
            "SELECT command_json \
             FROM executable_agent_command \
             WHERE workspace_id = $1 AND agent_id = $2 \
               AND lifecycle_revision = $3 AND command_kind = $4",
        )
        .bind(workspace_id)
        .bind(agent_id)
        .bind(revision)
        .bind(REGISTRATION_KIND)
        .fetch_optional(&self.pool)
        .await
        .map_err(storage)?;
        let Some(encoded) = encoded else {
            return Ok(None);
        };
        match CatalogCommand::decode(
            workspace_id,
            agent_id,
            revision,
            REGISTRATION_KIND,
            &encoded,
        )? {
            CatalogCommand::Registration(registration) => Ok(Some(*registration)),
            _ => Err(storage("unexpected command kind for registration lookup")),
        }
    }
}

struct DurableRegistrar {
    catalog: Arc<ExecutableAgentCatalog>,
    local: LocalExecutableAgentRegistrar,
    log: Arc<dyn CatalogCommandLog>,
    refresh: ProjectionRefreshDomain,
}

impl DurableRegistrar {
    async fn hydrate(
        catalog: Arc<ExecutableAgentCatalog>,
        log: Arc<dyn CatalogCommandLog>,
    ) -> Result<Self, ExecutableAgentRegistrationError> {
        Self::hydrate_with_cache_capacity(catalog, log, DEFAULT_HISTORY_CACHE_CAPACITY).await
    }

    async fn hydrate_with_cache_capacity(
        catalog: Arc<ExecutableAgentCatalog>,
        log: Arc<dyn CatalogCommandLog>,
        history_cache_capacity: usize,
    ) -> Result<Self, ExecutableAgentRegistrationError> {
        let backing: Arc<dyn HistoricalCatalogBacking> = log.clone();
        catalog.enable_backed_history_cache(backing, history_cache_capacity)?;
        let (target, commands) = load_full(log.as_ref()).await.map_err(projection_load)?;
        let local = LocalExecutableAgentRegistrar::new(catalog.clone());
        replay_commands(&local, commands).await?;
        Ok(Self {
            catalog,
            local,
            log,
            refresh: ProjectionRefreshDomain::at(target.through()),
        })
    }

    async fn register(
        &self,
        registration: ExecutableAgentRegistration,
    ) -> Result<ExecutableAgentRegistrationOutcome, ExecutableAgentRegistrationError> {
        let _guard = self.refresh.lock().await;
        let expected = self.catalog.preview_registration(registration.clone())?;
        let prior = self
            .catalog
            .try_at_revision_async(
                &registration.workspace_id,
                &registration.agent_id,
                registration.source_revision,
            )
            .await?;
        let evidence = match (
            registration.publication_sequence,
            registration.published_at_unix_ms,
        ) {
            (Some(publication_sequence), Some(published_at_unix_ms)) => {
                Some(PublicationTimeEvidence {
                    workspace_id: registration.workspace_id.clone(),
                    agent_id: registration.agent_id.clone(),
                    source_revision: registration.source_revision,
                    fingerprint: registration.snapshot.fingerprint.0.clone(),
                    publication_sequence,
                    published_at_unix_ms,
                    publication_order_verified: registration.publication_order_verified,
                })
            }
            _ => None,
        };
        let time_amended = self.catalog.has_time_amendment(
            &registration.workspace_id,
            &registration.agent_id,
            registration.source_revision,
        )?;
        let needs_amendment = prior.as_ref().is_some_and(|prior| {
            let mut enriched = prior.clone();
            enriched.published_at_unix_ms = registration.published_at_unix_ms;
            enriched.publication_sequence = registration.publication_sequence;
            enriched.publication_order_verified = registration.publication_order_verified;
            (prior.published_at_unix_ms.is_none() && enriched == registration)
                || (prior == &registration && time_amended)
        });
        let command = match (needs_amendment, evidence) {
            (true, Some(evidence)) => CatalogCommand::PublicationTime(evidence),
            _ => CatalogCommand::Registration(Box::new(registration.clone())),
        };
        let _sequence = self.log.append(&command).await?;
        let actual = self.local.register(registration).await?;
        if actual != expected {
            return Err(storage("catalog changed while persisting registration"));
        }
        Ok(actual)
    }

    async fn refresh_projection(&self) -> Result<(), ExecutableAgentRegistrationError> {
        let guard = self.refresh.lock().await;
        match load_refresh(guard.cursor(), self.log.as_ref())
            .await
            .map_err(projection_load)?
        {
            ProjectionBatch::Current => Ok(()),
            ProjectionBatch::Incremental { target, commands } => {
                let refreshed = clone_catalog(&self.catalog)?;
                replay_commands(
                    &LocalExecutableAgentRegistrar::new(refreshed.clone()),
                    commands,
                )
                .await?;
                guard
                    .cursor()
                    .install_then_reconcile(target, || install_catalog(&self.catalog, &refreshed))
            }
            ProjectionBatch::FullReplay { target, commands } => {
                let refreshed = Arc::new(ExecutableAgentCatalog::new());
                let capacity = self
                    .catalog
                    .state
                    .read()
                    .map_err(|_| storage("executable Agent catalog lock poisoned"))?
                    .history_cache_limit
                    .unwrap_or(DEFAULT_HISTORY_CACHE_CAPACITY);
                let backing: Arc<dyn HistoricalCatalogBacking> = self.log.clone();
                refreshed.enable_backed_history_cache(backing, capacity)?;
                replay_commands(
                    &LocalExecutableAgentRegistrar::new(refreshed.clone()),
                    commands,
                )
                .await?;
                guard
                    .cursor()
                    .install_then_reconcile(target, || install_catalog(&self.catalog, &refreshed))
            }
        }
    }

    async fn withdraw(
        &self,
        withdrawal: ExecutableAgentWithdrawal,
    ) -> Result<ExecutableAgentWithdrawalOutcome, ExecutableAgentRegistrationError> {
        let _guard = self.refresh.lock().await;
        let expected = self.catalog.preview_withdrawal(withdrawal.clone())?;
        let _sequence = self
            .log
            .append(&CatalogCommand::Withdrawal(withdrawal.clone()))
            .await?;
        let actual = self.local.withdraw(withdrawal).await?;
        if actual != expected {
            return Err(storage("catalog changed while persisting withdrawal"));
        }
        Ok(actual)
    }
}

async fn replay_commands(
    local: &LocalExecutableAgentRegistrar,
    commands: Vec<Sequenced<CatalogCommand>>,
) -> Result<(), ExecutableAgentRegistrationError> {
    for command in commands {
        match command.command {
            CatalogCommand::Registration(command) => {
                local
                    .register(*command)
                    .await
                    .map_err(|error| storage(format!("replay persisted registration: {error}")))?;
            }
            CatalogCommand::Withdrawal(command) => {
                local
                    .withdraw(command)
                    .await
                    .map_err(|error| storage(format!("replay persisted withdrawal: {error}")))?;
            }
            CatalogCommand::PublicationTime(evidence) => {
                local
                    .catalog
                    .record_publication_time(evidence)
                    .map_err(|error| storage(format!("replay publication time: {error}")))?;
            }
        }
    }
    Ok(())
}

fn projection_load(
    error: ProjectionLoadError<ExecutableAgentRegistrationError>,
) -> ExecutableAgentRegistrationError {
    match error {
        ProjectionLoadError::Source(error) => error,
        ProjectionLoadError::Incomplete { through } => storage(format!(
            "executable Agent command replay did not reach durable high-water {through}"
        )),
    }
}

fn clone_catalog(
    source: &Arc<ExecutableAgentCatalog>,
) -> Result<Arc<ExecutableAgentCatalog>, ExecutableAgentRegistrationError> {
    let cloned = Arc::new(ExecutableAgentCatalog::new());
    *cloned
        .state
        .write()
        .map_err(|_| storage("cloned executable Agent catalog lock poisoned"))? = source
        .state
        .read()
        .map_err(|_| storage("executable Agent catalog lock poisoned"))?
        .clone_for_projection_transaction();
    Ok(cloned)
}

fn install_catalog(
    target: &Arc<ExecutableAgentCatalog>,
    refreshed: &Arc<ExecutableAgentCatalog>,
) -> Result<(), ExecutableAgentRegistrationError> {
    let state = std::mem::take(
        &mut *refreshed
            .state
            .write()
            .map_err(|_| storage("refreshed executable Agent catalog lock poisoned"))?,
    );
    *target
        .state
        .write()
        .map_err(|_| storage("executable Agent catalog lock poisoned"))? = state;
    target.clear_hot_decoded()?;
    Ok(())
}

/// Coordinator PostgreSQL adapter. It acknowledges a command only after the
/// exact command is durable, then applies it through the canonical catalog state
/// machine. A fresh catalog is rehydrated before this constructor returns.
#[derive(Clone)]
pub struct PostgresExecutableAgentRegistrar {
    inner: Arc<DurableRegistrar>,
}

impl PostgresExecutableAgentRegistrar {
    /// Advance this replica from the durable high-water mark, falling back to a
    /// complete replay if the cursor or incremental tail is inconsistent.
    /// Registration transition rules remain solely in `ExecutableAgentCatalog`.
    pub async fn refresh_projection(&self) -> Result<(), ExecutableAgentRegistrationError> {
        self.inner.refresh_projection().await
    }

    /// Connect and apply the scoped catalog migration.
    pub async fn connect(
        url: &str,
        catalog: Arc<ExecutableAgentCatalog>,
    ) -> Result<Self, ExecutableAgentRegistrationError> {
        let pool = awaken_sql_storage::postgres_pool_options()
            .connect(url)
            .await
            .map_err(storage)?;
        Self::with_pool(pool, catalog).await
    }

    /// Reuse a pool and apply the scoped catalog migration.
    pub async fn with_pool(
        pool: PgPool,
        catalog: Arc<ExecutableAgentCatalog>,
    ) -> Result<Self, ExecutableAgentRegistrationError> {
        let bundle = executable_agent_catalog_bundle().map_err(storage)?;
        awaken_scoped_migration::postgres::PostgresMigrationRunner::with_prefix(pool.clone(), NS)
            .map_err(storage)?
            .run_bundle(&bundle)
            .await
            .map_err(storage)?;
        Self::from_pool(pool, catalog).await
    }

    /// Connect to a schema prepared by the deployment migration command without
    /// issuing DDL at application startup.
    pub async fn connect_existing(
        url: &str,
        catalog: Arc<ExecutableAgentCatalog>,
    ) -> Result<Self, ExecutableAgentRegistrationError> {
        let pool = awaken_sql_storage::postgres_pool_options()
            .connect(url)
            .await
            .map_err(storage)?;
        Self::with_existing_pool(pool, catalog).await
    }

    /// Verify the existing scoped ledger over the composition-owned pool.
    pub async fn with_existing_pool(
        pool: PgPool,
        catalog: Arc<ExecutableAgentCatalog>,
    ) -> Result<Self, ExecutableAgentRegistrationError> {
        let bundle = executable_agent_catalog_bundle().map_err(storage)?;
        awaken_scoped_migration::postgres::PostgresMigrationRunner::with_prefix(pool.clone(), NS)
            .map_err(storage)?
            .verify_bundle(&bundle)
            .await
            .map_err(storage)?;
        Self::from_pool(pool, catalog).await
    }

    async fn from_pool(
        pool: PgPool,
        catalog: Arc<ExecutableAgentCatalog>,
    ) -> Result<Self, ExecutableAgentRegistrationError> {
        let log: Arc<dyn CatalogCommandLog> = Arc::new(PostgresCatalogCommandLog { pool });
        Ok(Self {
            inner: Arc::new(DurableRegistrar::hydrate(catalog, log).await?),
        })
    }
}

#[async_trait]
impl ExecutableAgentRegistrar for PostgresExecutableAgentRegistrar {
    async fn register(
        &self,
        registration: ExecutableAgentRegistration,
    ) -> Result<ExecutableAgentRegistrationOutcome, ExecutableAgentRegistrationError> {
        self.inner.register(registration).await
    }

    async fn withdraw(
        &self,
        withdrawal: ExecutableAgentWithdrawal,
    ) -> Result<ExecutableAgentWithdrawalOutcome, ExecutableAgentRegistrationError> {
        self.inner.withdraw(withdrawal).await
    }
}

#[cfg(test)]
mod tests {
    use awaken_executable_agent_contract::ExecutableAgentInventorySource;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex as StdMutex};
    use std::time::Duration;

    use super::*;
    use crate::test_support::registration as test_registration;
    use sqlx::Executor;
    use sqlx::postgres::PgPoolOptions;
    use tokio::sync::{Barrier, Notify};

    fn registration() -> ExecutableAgentRegistration {
        test_registration(7, "fp-a")
    }

    #[tokio::test]
    async fn install_error_precedes_agent_target_publication() {
        // Causes: C1 the target contains revision 7; C2 the replacement contains
        // revision 8; C3 the replacement read lock is poisoned before install.
        // Effects: R1 install returns Storage; R2 the target remains the exact
        // revision-7 projection. This binds install_then_reconcile's Err-means-
        // no-publication precondition to the real Agent catalog installer.
        let target = Arc::new(ExecutableAgentCatalog::new());
        LocalExecutableAgentRegistrar::new(target.clone())
            .register(registration())
            .await
            .unwrap();
        let refreshed = Arc::new(ExecutableAgentCatalog::new());
        LocalExecutableAgentRegistrar::new(refreshed.clone())
            .register(test_registration(8, "fp-b"))
            .await
            .unwrap();
        let poisoned = refreshed.clone();
        let _ = std::thread::spawn(move || {
            let _guard = poisoned
                .state
                .write()
                .unwrap_or_else(|poisoned| panic!("{poisoned}"));
            panic!("poison refreshed Agent catalog lock");
        })
        .join();

        assert!(
            matches!(
                install_catalog(&target, &refreshed),
                Err(ExecutableAgentRegistrationError::Storage(_))
            ),
            "R1"
        );
        assert_eq!(
            target
                .current("workspace-a", "agent-a")
                .unwrap()
                .snapshot
                .fingerprint
                .0,
            "fp-a",
            "R2"
        );
    }

    #[test]
    fn persisted_registration_replays_the_previous_tool_identity_wire() {
        // Cause/effect rules: R1 a persisted registration whose descriptor has
        // the former derived content_hash but no content_namespace recovers the
        // namespace and decodes through the canonical command; R2 an id/hash
        // mismatch is corrupt storage and never reaches catalog replay.
        let mut registration = registration();
        registration.snapshot.resolved_spec.tool_descriptors.push(
            awaken_runtime_contract::resolved::ToolDescriptor::pinned(
                "fixture",
                "fixture_tool",
                "run",
                serde_json::json!({}),
            ),
        );
        let mut wire = serde_json::to_value(&registration).expect("encode registration");
        let descriptor = wire
            .pointer_mut("/snapshot/resolved_spec/tool_descriptors/0")
            .and_then(serde_json::Value::as_object_mut)
            .expect("descriptor wire");
        descriptor.remove("content_namespace");
        descriptor.insert(
            "content_hash".into(),
            serde_json::json!("fixture:fixture_tool:0123456789abcdef"),
        );
        let encoded = serde_json::to_string(&wire).expect("encode legacy registration");
        assert!(matches!(
            CatalogCommand::decode("workspace-a", "agent-a", 7, REGISTRATION_KIND, &encoded),
            Ok(CatalogCommand::Registration(_))
        ));

        let descriptor = wire
            .pointer_mut("/snapshot/resolved_spec/tool_descriptors/0")
            .and_then(serde_json::Value::as_object_mut)
            .expect("descriptor wire");
        descriptor.insert(
            "content_hash".into(),
            serde_json::json!("fixture:other:0123456789abcdef"),
        );
        let encoded = serde_json::to_string(&wire).expect("encode corrupt registration");
        assert!(matches!(
            CatalogCommand::decode("workspace-a", "agent-a", 7, REGISTRATION_KIND, &encoded),
            Err(ExecutableAgentRegistrationError::Storage(_))
        ));
    }

    #[derive(Default)]
    struct MemoryCommandLog {
        commands: StdMutex<Vec<Sequenced<CatalogCommand>>>,
        fail_next_append: AtomicBool,
        drop_incremental_tail_once: AtomicBool,
        load_after_calls: StdMutex<Vec<u64>>,
        commit_after_next_high_water: StdMutex<Option<CatalogCommand>>,
        gate_next_high_water: AtomicBool,
        high_water_calls: AtomicUsize,
        backing_load_calls: AtomicUsize,
        high_water_entered: Notify,
        release_high_water: Notify,
    }

    #[async_trait]
    impl HistoricalCatalogBacking for MemoryCommandLog {
        async fn load_registration(
            &self,
            workspace_id: &str,
            agent_id: &str,
            source_revision: u64,
        ) -> Result<Option<ExecutableAgentRegistration>, ExecutableAgentRegistrationError> {
            self.backing_load_calls.fetch_add(1, Ordering::SeqCst);
            let commands = self.commands.lock().unwrap();
            for entry in commands.iter() {
                if let CatalogCommand::Registration(reg) = &entry.command
                    && reg.workspace_id == workspace_id
                    && reg.agent_id == agent_id
                    && reg.source_revision == source_revision
                {
                    return Ok(Some((**reg).clone()));
                }
            }
            Ok(None)
        }
    }

    #[async_trait]
    impl CatalogCommandLog for MemoryCommandLog {
        async fn append(
            &self,
            command: &CatalogCommand,
        ) -> Result<u64, ExecutableAgentRegistrationError> {
            if self.fail_next_append.swap(false, Ordering::SeqCst) {
                return Err(storage("injected append failure"));
            }
            let mut commands = self.commands.lock().unwrap();
            if let Some(existing) = commands
                .iter()
                .find(|existing| existing.command.identity() == command.identity())
            {
                return if existing.command == *command {
                    Ok(existing.sequence)
                } else {
                    Err(ExecutableAgentRegistrationError::Conflict(
                        "incompatible persisted command".into(),
                    ))
                };
            }
            let sequence = commands
                .last()
                .map_or(2, |command| command.sequence.saturating_add(2));
            commands.push(Sequenced {
                sequence,
                command: command.clone(),
            });
            Ok(sequence)
        }
    }

    #[async_trait]
    impl ProjectionLog<CatalogCommand> for MemoryCommandLog {
        type Error = ExecutableAgentRegistrationError;

        async fn high_water(&self) -> Result<u64, Self::Error> {
            self.high_water_calls.fetch_add(1, Ordering::SeqCst);
            if self.gate_next_high_water.swap(false, Ordering::SeqCst) {
                self.high_water_entered.notify_one();
                self.release_high_water.notified().await;
            }
            let mut commands = self.commands.lock().unwrap();
            let through = commands.last().map_or(0, |command| command.sequence);
            if let Some(command) = self.commit_after_next_high_water.lock().unwrap().take() {
                commands.push(Sequenced {
                    sequence: through.saturating_add(2),
                    command,
                });
            }
            Ok(through)
        }

        async fn load_range(
            &self,
            after: u64,
            through: u64,
        ) -> Result<Vec<Sequenced<CatalogCommand>>, ExecutableAgentRegistrationError> {
            self.load_after_calls.lock().unwrap().push(after);
            let mut commands = self
                .commands
                .lock()
                .unwrap()
                .iter()
                .filter(|command| command.sequence > after && command.sequence <= through)
                .cloned()
                .collect::<Vec<_>>();
            if after > 0
                && self
                    .drop_incremental_tail_once
                    .swap(false, Ordering::SeqCst)
            {
                commands.pop();
            }
            Ok(commands)
        }
    }

    async fn registrar(
        log: Arc<MemoryCommandLog>,
        catalog: Arc<ExecutableAgentCatalog>,
    ) -> DurableRegistrar {
        DurableRegistrar::hydrate(catalog, log).await.unwrap()
    }

    #[tokio::test]
    async fn backed_catalog_bounds_historical_cache_and_reloads_evicted_revisions_on_demand() {
        use awaken_executable_agent_contract::ExecutableAgentRegistrationSource;

        let log = Arc::new(MemoryCommandLog::default());
        let catalog = Arc::new(ExecutableAgentCatalog::new());
        let reg = DurableRegistrar::hydrate_with_cache_capacity(catalog.clone(), log.clone(), 4)
            .await
            .unwrap();

        // Register 12 historical revisions with legacy time enrichment on revision 1.
        let mut r1 = test_registration(1, "fp-1");
        r1.published_at_unix_ms = None;
        r1.publication_sequence = None;
        r1.publication_order_verified = false;
        reg.register(r1).await.unwrap();
        let mut r1_enriched = test_registration(1, "fp-1");
        r1_enriched.published_at_unix_ms = Some(1_700_000_000_001);
        r1_enriched.publication_sequence = Some(1);
        r1_enriched.publication_order_verified = true;
        reg.register(r1_enriched.clone()).await.unwrap();

        for rev in 2..=12u64 {
            let mut item = test_registration(rev, &format!("fp-{rev}"));
            item.published_at_unix_ms = Some(1_700_000_000_000 + rev);
            item.publication_sequence = Some(rev);
            item.publication_order_verified = true;
            reg.register(item).await.unwrap();
        }

        // Bounded cache never exceeds capacity 4 while metadata tracks all 12 revisions.
        {
            let state = catalog.read_state().unwrap();
            assert!(
                state.revisions.len() <= 4,
                "bounded historical cache must evict old blobs (got {})",
                state.revisions.len()
            );
            assert_eq!(state.revision_meta.len(), 12);
        }

        log.backing_load_calls.store(0, Ordering::SeqCst);

        // Nonexistent revision returns None with ZERO backing DB queries.
        assert_eq!(
            catalog
                .registration_at_revision("workspace-a", "agent-a", 999)
                .await
                .unwrap(),
            None
        );
        assert_eq!(log.backing_load_calls.load(Ordering::SeqCst), 0);

        // Current revision hits RAM with ZERO backing DB queries.
        assert_eq!(
            catalog
                .registration_at_revision("workspace-a", "agent-a", 12)
                .await
                .unwrap()
                .unwrap()
                .source_revision,
            12
        );
        assert_eq!(log.backing_load_calls.load(Ordering::SeqCst), 0);

        // Evicted revision 1 transparently reloads on-demand with its time amendment intact!
        let reloaded = catalog
            .registration_at_revision("workspace-a", "agent-a", 1)
            .await
            .unwrap()
            .expect("evicted rev 1 must reload on demand");
        assert_eq!(reloaded, r1_enriched);
        assert_eq!(log.backing_load_calls.load(Ordering::SeqCst), 1);

        // Second read of revision 1 hits the warmed cache with ZERO additional DB queries.
        let cached = catalog
            .registration_at_revision("workspace-a", "agent-a", 1)
            .await
            .unwrap()
            .expect("warmed rev 1");
        assert_eq!(cached, r1_enriched);
        assert_eq!(log.backing_load_calls.load(Ordering::SeqCst), 1);

        // Earliest model publication uses lightweight metadata with ZERO DB queries.
        let models = catalog
            .current_model_publications("workspace-a")
            .await
            .unwrap();
        assert_eq!(models.len(), 1);
        assert_eq!(
            models[0].first_published_at_unix_ms,
            Some(1_700_000_000_001)
        );
        assert_eq!(log.backing_load_calls.load(Ordering::SeqCst), 1);

        // Verify hot-decoded cache stays bounded when reading many distinct active Agents.
        let mut active_log = MemoryCommandLog::default();
        for idx in 1..=24u64 {
            let item = crate::test_support::registration_for_agent(
                &format!("agent-{idx}"),
                1,
                &format!("fp-active-{idx}"),
            );
            active_log.commands.get_mut().unwrap().push(Sequenced {
                sequence: idx,
                command: CatalogCommand::Registration(Box::new(item)),
            });
        }
        let active_catalog = Arc::new(ExecutableAgentCatalog::new());
        let _active_reg = DurableRegistrar::hydrate(active_catalog.clone(), Arc::new(active_log))
            .await
            .unwrap();
        {
            let state = active_catalog.read_state().unwrap();
            assert_eq!(state.current.len(), 24);
            assert!(
                state.revisions.len() <= DEFAULT_HISTORY_CACHE_CAPACITY,
                "default hydrate history cache must stay bounded at {} (got {})",
                DEFAULT_HISTORY_CACHE_CAPACITY,
                state.revisions.len()
            );
        }
        for idx in 1..=24u64 {
            let loaded = active_catalog
                .current("workspace-a", &format!("agent-{idx}"))
                .expect("compact current agent must decode");
            assert_eq!(loaded.agent_id, format!("agent-{idx}"));
        }
        assert!(
            active_catalog
                .hot_decoded
                .read()
                .map_err(|_| storage("hot_decoded poisoned"))
                .unwrap()
                .entries
                .len()
                <= crate::MAX_HOT_DECODED_CURRENT,
            "hot-decoded cache must remain bounded"
        );
    }

    #[tokio::test]
    async fn persistence_precedes_projection_and_failure_leaves_catalog_unchanged() {
        // Cause/effect table: P1 append succeeds -> durable command and current
        // projection; P2 append fails -> Storage and no projection mutation; P3
        // exact retry -> one command and AlreadyRegistered; P4 semantic conflict
        // -> no append and the prior current value remains authoritative.
        let log = Arc::new(MemoryCommandLog::default());
        let catalog = Arc::new(ExecutableAgentCatalog::new());
        let registrar = registrar(log.clone(), catalog.clone()).await;
        log.fail_next_append.store(true, Ordering::SeqCst);
        assert!(
            matches!(
                registrar.register(registration()).await,
                Err(ExecutableAgentRegistrationError::Storage(_))
            ),
            "P2"
        );
        assert!(catalog.current("workspace-a", "agent-a").is_none(), "P2");

        assert_eq!(
            registrar.register(registration()).await.unwrap(),
            ExecutableAgentRegistrationOutcome::RegisteredCurrent,
            "P1"
        );
        assert_eq!(log.commands.lock().unwrap().len(), 1, "P1");
        assert_eq!(
            registrar.register(registration()).await.unwrap(),
            ExecutableAgentRegistrationOutcome::AlreadyRegistered,
            "P3"
        );
        assert_eq!(log.commands.lock().unwrap().len(), 1, "P3");

        let mut conflict = registration();
        conflict.session_profile.system = Some("conflicting projection".into());
        assert!(
            matches!(
                registrar.register(conflict).await,
                Err(ExecutableAgentRegistrationError::Conflict(_))
            ),
            "P4"
        );
        assert_eq!(log.commands.lock().unwrap().len(), 1, "P4");
        assert_eq!(
            catalog.current("workspace-a", "agent-a").unwrap(),
            registration(),
            "P4"
        );
    }

    #[tokio::test]
    async fn restart_replays_registration_and_withdrawal_through_canonical_state_machine() {
        // Causes: registration followed by a higher lifecycle withdrawal, then
        // process restart. Effects: the rebuilt current pointer is unavailable,
        // exact immutable history remains readable, and another withdrawal is
        // idempotent without a duplicate durable command.
        let log = Arc::new(MemoryCommandLog::default());
        let first_catalog = Arc::new(ExecutableAgentCatalog::new());
        let first = registrar(log.clone(), first_catalog).await;
        first.register(registration()).await.unwrap();
        let withdrawal = ExecutableAgentWithdrawal {
            workspace_id: "workspace-a".into(),
            agent_id: "agent-a".into(),
            lifecycle_revision: 8,
        };
        first.withdraw(withdrawal.clone()).await.unwrap();
        assert_eq!(log.commands.lock().unwrap().len(), 2);

        let rebuilt = Arc::new(ExecutableAgentCatalog::new());
        let restarted = registrar(log.clone(), rebuilt.clone()).await;
        assert!(rebuilt.is_unavailable("workspace-a", "agent-a"));
        assert!(rebuilt.exact("workspace-a", "fp-a").is_some());
        assert_eq!(
            restarted.withdraw(withdrawal).await.unwrap(),
            ExecutableAgentWithdrawalOutcome::AlreadyWithdrawn
        );
        assert_eq!(log.commands.lock().unwrap().len(), 2);
    }

    #[tokio::test]
    async fn legacy_registration_time_is_appended_without_rewriting_its_command() {
        // Causes: L1 historical registration lacks time; L2 Control later
        // supplies the exact durable publication-row time; L3 replay and
        // restart; L4 a conflicting time is supplied. Effects: E1 preserve
        // the original command and append one evidence command; E2 restore
        // the first model time after restart; E3 reject conflict with no
        // further append. Rules L1+L2=>E1, L1+L2+L3=>E2, L4=>E3.
        let log = Arc::new(MemoryCommandLog::default());
        let catalog = Arc::new(ExecutableAgentCatalog::new());
        let first_registrar = registrar(log.clone(), catalog.clone()).await;
        let legacy = registration();
        first_registrar.register(legacy.clone()).await.unwrap();
        let original = log.commands.lock().unwrap()[0].command.clone();
        let mut enriched = legacy;
        enriched.publication_sequence = Some(1);
        enriched.published_at_unix_ms = Some(1_704_067_200_000);
        enriched.publication_order_verified = true;
        assert_eq!(
            first_registrar.register(enriched.clone()).await.unwrap(),
            ExecutableAgentRegistrationOutcome::AlreadyRegistered,
            "E1"
        );
        let commands = log.commands.lock().unwrap().clone();
        assert_eq!(commands.len(), 2, "E1");
        assert_eq!(commands[0].command, original, "E1");
        assert!(
            matches!(commands[1].command, CatalogCommand::PublicationTime(_)),
            "E1"
        );
        drop(commands);

        let rebuilt = Arc::new(ExecutableAgentCatalog::new());
        let restarted = registrar(log.clone(), rebuilt.clone()).await;
        assert_eq!(
            rebuilt
                .current_model_publications("workspace-a")
                .await
                .unwrap()[0]
                .first_published_at_unix_ms,
            enriched.published_at_unix_ms,
            "E2"
        );
        assert!(
            rebuilt
                .current("workspace-a", "agent-a")
                .unwrap()
                .publication_order_verified,
            "E2 replay preserves order proof"
        );
        assert_eq!(
            restarted.register(enriched.clone()).await.unwrap(),
            ExecutableAgentRegistrationOutcome::AlreadyRegistered,
            "E2"
        );
        assert_eq!(log.commands.lock().unwrap().len(), 2, "E2");
        enriched.published_at_unix_ms = Some(1_704_067_201_000);
        assert!(
            matches!(
                restarted.register(enriched).await,
                Err(ExecutableAgentRegistrationError::Conflict(_))
            ),
            "E3"
        );
        assert_eq!(log.commands.lock().unwrap().len(), 2, "E3");
    }

    #[tokio::test]
    async fn concurrent_agent_refreshes_are_serialized_by_the_domain_registrar() {
        // Causes: C1 one registrar has cursor 0 and authority sequence 2; C2 two
        // refresh tasks have both crossed their start barrier; C3 the first
        // high-water read is held pending. Effects: R1 exactly one source read
        // can enter while C3 holds; R2 release installs sequence 2 and advances
        // the cursor; R3 the waiting refresh then observes Current without a
        // second range replay, leaving the exact canonical Agent projection.
        // Rules: C1+C2+C3 => R1; release+C1 => R2; R2+waiting task => R3.
        let log = Arc::new(MemoryCommandLog::default());
        let catalog = Arc::new(ExecutableAgentCatalog::new());
        let registrar = Arc::new(registrar(log.clone(), catalog.clone()).await);
        log.append(&CatalogCommand::Registration(Box::new(registration())))
            .await
            .unwrap();
        log.high_water_calls.store(0, Ordering::SeqCst);
        log.load_after_calls.lock().unwrap().clear();
        log.gate_next_high_water.store(true, Ordering::SeqCst);

        let start = Arc::new(Barrier::new(3));
        let attempts = Arc::new(AtomicUsize::new(0));
        let mut refreshes = Vec::new();
        for _ in 0..2 {
            let registrar = registrar.clone();
            let start = start.clone();
            let attempts = attempts.clone();
            refreshes.push(tokio::spawn(async move {
                start.wait().await;
                attempts.fetch_add(1, Ordering::SeqCst);
                registrar.refresh_projection().await
            }));
        }
        start.wait().await;
        tokio::time::timeout(Duration::from_secs(5), async {
            while attempts.load(Ordering::SeqCst) != 2 {
                tokio::task::yield_now().await;
            }
            log.high_water_entered.notified().await;
        })
        .await
        .expect("both refresh tasks attempt and one reaches the source");
        tokio::task::yield_now().await;
        assert_eq!(log.high_water_calls.load(Ordering::SeqCst), 1, "R1");
        assert!(catalog.current("workspace-a", "agent-a").is_none(), "R1");

        log.release_high_water.notify_one();
        for refresh in refreshes {
            refresh.await.unwrap().unwrap();
        }
        assert_eq!(log.high_water_calls.load(Ordering::SeqCst), 2, "R2/R3");
        assert_eq!(*log.load_after_calls.lock().unwrap(), vec![0], "R3");
        assert_eq!(
            catalog
                .current("workspace-a", "agent-a")
                .unwrap()
                .snapshot
                .fingerprint
                .0,
            "fp-a",
            "R3"
        );
    }

    #[tokio::test]
    async fn agent_command_above_captured_high_water_waits_for_next_refresh() {
        // Causes: C1 the registrar starts at cursor 0 with revision 7 committed
        // at sequence 2; C2 revision 8 commits at sequence 4 after high_water
        // captures 2 but before load_range runs; C3 a second refresh observes 4.
        // Effects: R1 the first bounded load installs only revision 7 and leaves
        // cursor 2 while durable authority is already 4; R2 the second refresh
        // loads after 2 through 4 and installs revision 8 with cursor 4.
        // Rules: C1+C2 => R1; R1+C3 => R2. This binds the shared stable-range
        // contract to the canonical Agent replay/install path.
        let log = Arc::new(MemoryCommandLog::default());
        let catalog = Arc::new(ExecutableAgentCatalog::new());
        let registrar = registrar(log.clone(), catalog.clone()).await;
        log.load_after_calls.lock().unwrap().clear();
        log.append(&CatalogCommand::Registration(Box::new(registration())))
            .await
            .unwrap();
        *log.commit_after_next_high_water.lock().unwrap() = Some(CatalogCommand::Registration(
            Box::new(test_registration(8, "fp-b")),
        ));

        registrar.refresh_projection().await.unwrap();
        assert_eq!(registrar.refresh.applied(), 2, "R1");
        assert_eq!(
            log.commands.lock().unwrap().last().unwrap().sequence,
            4,
            "R1"
        );
        assert_eq!(*log.load_after_calls.lock().unwrap(), vec![0], "R1");
        assert_eq!(
            catalog
                .current("workspace-a", "agent-a")
                .unwrap()
                .snapshot
                .fingerprint
                .0,
            "fp-a",
            "R1"
        );

        registrar.refresh_projection().await.unwrap();
        assert_eq!(registrar.refresh.applied(), 4, "R2");
        assert_eq!(*log.load_after_calls.lock().unwrap(), vec![0, 2], "R2");
        assert_eq!(
            catalog
                .current("workspace-a", "agent-a")
                .unwrap()
                .snapshot
                .fingerprint
                .0,
            "fp-b",
            "R2"
        );
    }

    #[tokio::test]
    async fn active_active_peer_refreshes_the_durable_command_projection() {
        // Cause/effect decision table: A1 peers start empty; A2 authority advances
        // -> stale peer incrementally loads only commands above its durable cursor;
        // A3 unchanged high-water -> no command read; A4 an incomplete incremental
        // batch (the same effect as a missed/invalid change signal) -> full replay
        // from durable truth, never partial admission; A5 authority restored
        // behind the cursor -> replace from complete truth and lower the cursor
        // to that exact high-water. The memory sequence uses deliberate gaps to
        // prove identity values need not be contiguous.
        let log = Arc::new(MemoryCommandLog::default());
        let left_catalog = Arc::new(ExecutableAgentCatalog::new());
        let right_catalog = Arc::new(ExecutableAgentCatalog::new());
        let left = registrar(log.clone(), left_catalog.clone()).await;
        let right = registrar(log.clone(), right_catalog.clone()).await;
        assert!(
            left_catalog.current("workspace-a", "agent-a").is_none(),
            "A1"
        );
        assert!(
            right_catalog.current("workspace-a", "agent-a").is_none(),
            "A1"
        );

        left.register(registration()).await.unwrap();
        assert!(
            left_catalog.current("workspace-a", "agent-a").is_some(),
            "A2"
        );
        assert!(
            right_catalog.current("workspace-a", "agent-a").is_none(),
            "A2"
        );

        right.refresh_projection().await.unwrap();
        assert_eq!(
            right_catalog
                .current("workspace-a", "agent-a")
                .unwrap()
                .snapshot
                .fingerprint
                .0,
            "fp-a",
            "A3"
        );
        let reads_after_first_refresh = log.load_after_calls.lock().unwrap().len();
        right.refresh_projection().await.unwrap();
        assert_eq!(
            log.load_after_calls.lock().unwrap().len(),
            reads_after_first_refresh,
            "A3"
        );

        left.register(test_registration(8, "fp-b")).await.unwrap();
        right.refresh_projection().await.unwrap();
        assert_eq!(
            *log.load_after_calls.lock().unwrap().last().unwrap(),
            2,
            "A2"
        );
        assert_eq!(
            right_catalog
                .current("workspace-a", "agent-a")
                .unwrap()
                .snapshot
                .fingerprint
                .0,
            "fp-b",
            "A2"
        );

        left.register(test_registration(9, "fp-c")).await.unwrap();
        log.drop_incremental_tail_once.store(true, Ordering::SeqCst);
        right.refresh_projection().await.unwrap();
        {
            let calls = log.load_after_calls.lock().unwrap();
            assert_eq!(&calls[calls.len() - 2..], &[4, 0], "A4");
        }
        assert_eq!(
            right_catalog
                .current("workspace-a", "agent-a")
                .unwrap()
                .snapshot
                .fingerprint
                .0,
            "fp-c",
            "A4"
        );
        assert_eq!(log.commands.lock().unwrap().len(), 3, "A4");
        log.commands.lock().unwrap().truncate(1);
        right.refresh_projection().await.unwrap();
        assert_eq!(right.refresh.applied(), 2, "A5");
        assert_eq!(
            right_catalog
                .current("workspace-a", "agent-a")
                .unwrap()
                .snapshot
                .fingerprint
                .0,
            "fp-a",
            "A5"
        );
    }

    #[tokio::test]
    async fn postgres_adapter_migrates_persists_verifies_and_rehydrates() {
        // Cause/effect integration rule: a reachable PostgreSQL authority starts
        // with no catalog schema; migration + legacy registration persists its
        // original command, then exact time evidence appends a second command;
        // connect_existing performs no alternate migration path and a fresh
        // process projection rehydrates the exact current publication and time.
        const SCHEMA: &str = "t_executable_agent_catalog";
        let Some(database_url) = awaken_reliability_testkit::postgres_fixture_url() else {
            return;
        };
        let admin = PgPoolOptions::new()
            .acquire_timeout(std::time::Duration::from_secs(1))
            .connect(&database_url)
            .await
            .expect("configured executable Agent PostgreSQL fixture must connect");
        admin
            .execute("DROP SCHEMA IF EXISTS t_executable_agent_catalog CASCADE")
            .await
            .unwrap();
        admin
            .execute("CREATE SCHEMA t_executable_agent_catalog")
            .await
            .unwrap();
        let pool = PgPoolOptions::new()
            .after_connect(|connection, _| {
                Box::pin(async move {
                    sqlx::query("SELECT set_config('search_path', $1, false)")
                        .bind(SCHEMA)
                        .execute(connection)
                        .await?;
                    Ok(())
                })
            })
            .connect(&database_url)
            .await
            .unwrap();
        let first_catalog = Arc::new(ExecutableAgentCatalog::new());
        let first = PostgresExecutableAgentRegistrar::with_pool(pool.clone(), first_catalog)
            .await
            .unwrap();
        first.register(registration()).await.unwrap();
        let mut enriched = registration();
        enriched.publication_sequence = Some(1);
        enriched.published_at_unix_ms = Some(1_704_067_200_000);
        enriched.publication_order_verified = true;
        assert_eq!(
            first.register(enriched.clone()).await.unwrap(),
            ExecutableAgentRegistrationOutcome::AlreadyRegistered
        );
        let command_count: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM executable_agent_command")
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(command_count, 2, "old command and amendment");
        drop(first);

        let separator = if database_url.contains('?') { '&' } else { '?' };
        let scoped_url = format!("{database_url}{separator}options=-c%20search_path%3D{SCHEMA}");
        let rebuilt = Arc::new(ExecutableAgentCatalog::new());
        let restarted =
            PostgresExecutableAgentRegistrar::connect_existing(&scoped_url, rebuilt.clone())
                .await
                .unwrap();
        assert_eq!(
            rebuilt
                .current("workspace-a", "agent-a")
                .unwrap()
                .snapshot
                .fingerprint
                .0,
            "fp-a"
        );
        assert_eq!(
            rebuilt
                .current_model_publications("workspace-a")
                .await
                .unwrap()[0]
                .first_published_at_unix_ms,
            enriched.published_at_unix_ms,
            "durable first time after restart"
        );
        assert_eq!(
            restarted.register(enriched).await.unwrap(),
            ExecutableAgentRegistrationOutcome::AlreadyRegistered,
            "replayed amendment stays idempotent"
        );
        let replay_count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM executable_agent_command")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(replay_count, 2, "no parallel command after restart");

        pool.close().await;
        admin
            .execute("DROP SCHEMA IF EXISTS t_executable_agent_catalog CASCADE")
            .await
            .unwrap();
        admin.close().await;
    }
}
