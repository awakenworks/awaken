// @formal entrypoint environment.registration_intent_is_atomic_recoverable_and_idempotent
//! Coordinator-owned projection of Control's executable Environment revisions.

use std::collections::{BTreeMap, VecDeque};
use std::sync::{Arc, OnceLock, RwLockReadGuard};

use async_trait::async_trait;
use awaken_environment_contract::{
    DEFAULT_ENVIRONMENT_ID, DefaultEnvironmentSelection, EnvironmentRevision,
};
use awaken_executable_environment_contract::{
    ExecutableEnvironmentRegistrar, ExecutableEnvironmentRegistration,
    ExecutableEnvironmentRegistrationError, ExecutableEnvironmentRegistrationOutcome,
    ExecutableEnvironmentRegistrationSource, ExecutableEnvironmentWithdrawal,
    ExecutableEnvironmentWithdrawalOutcome,
};
use awaken_sync::InvariantRwLock;

mod http;
mod postgres;
mod schema;

pub use http::{
    EXECUTABLE_ENVIRONMENT_PUBLISH_PERMISSION, EXECUTABLE_ENVIRONMENT_REGISTER_PATH,
    EXECUTABLE_ENVIRONMENT_RESTORE_HISTORY_PATH, EXECUTABLE_ENVIRONMENT_SET_DEFAULT_PATH,
    EXECUTABLE_ENVIRONMENT_WITHDRAW_PATH, EXECUTABLE_ENVIRONMENT_WITHDRAW_PERMISSION,
    HttpExecutableEnvironmentRegistrar, executable_environment_registration_router,
    executable_environment_registration_router_with_authenticator,
};
pub use postgres::PostgresExecutableEnvironmentRegistrar;
pub use schema::executable_environment_catalog_bundle;

/// Default upper bound on cached historical environment snapshots kept in RAM
/// when a durable backing store is attached for on-demand cold lookups.
pub(crate) const DEFAULT_HISTORY_CACHE_CAPACITY: usize = 128;

#[async_trait]
pub(crate) trait HistoricalEnvironmentBacking: Send + Sync {
    async fn load_registration(
        &self,
        environment_id: &str,
        revision: EnvironmentRevision,
    ) -> Result<Option<ExecutableEnvironmentRegistration>, ExecutableEnvironmentRegistrationError>;
}

#[derive(Clone)]
struct CurrentEntry {
    lifecycle_revision: EnvironmentRevision,
    registration: Option<Arc<ExecutableEnvironmentRegistration>>,
}

#[derive(Clone, Default)]
struct CatalogState {
    current: BTreeMap<String, CurrentEntry>,
    revisions: BTreeMap<(String, EnvironmentRevision), Arc<ExecutableEnvironmentRegistration>>,
    revision_fingerprints: BTreeMap<(String, EnvironmentRevision), String>,
    history_cache_order: VecDeque<(String, EnvironmentRevision)>,
    history_cache_limit: Option<usize>,
    default_environment: Option<DefaultEnvironmentSelection>,
}

impl CatalogState {
    fn cache_revision(
        &mut self,
        key: (String, EnvironmentRevision),
        shared: Arc<ExecutableEnvironmentRegistration>,
    ) {
        self.revisions.insert(key.clone(), shared);
        if let Some(limit) = self.history_cache_limit {
            self.history_cache_order.push_back(key);
            while self.revisions.len() > limit {
                let Some(evicted) = self.history_cache_order.pop_front() else {
                    break;
                };
                self.revisions.remove(&evicted);
            }
            if self.history_cache_order.len() > limit.saturating_mul(2).max(16) {
                self.history_cache_order
                    .retain(|entry| self.revisions.contains_key(entry));
            }
        }
    }
}

#[derive(Default)]
pub struct ExecutableEnvironmentCatalog {
    state: InvariantRwLock<CatalogState>,
    historical_backing: OnceLock<Arc<dyn HistoricalEnvironmentBacking>>,
}

impl ExecutableEnvironmentCatalog {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    pub(crate) fn enable_backed_history_cache(
        &self,
        backing: Arc<dyn HistoricalEnvironmentBacking>,
        capacity: usize,
    ) -> Result<(), ExecutableEnvironmentRegistrationError> {
        let _ = self.historical_backing.set(backing);
        self.state
            .write()
            .map_err(|_| {
                ExecutableEnvironmentRegistrationError::Storage("catalog lock poisoned".into())
            })?
            .history_cache_limit = Some(capacity.max(1));
        Ok(())
    }

    /// Install one deployment-supplied immutable registration through the same
    /// state machine used by local and HTTP registrars. This synchronous seam is
    /// used while composing the seeded default `env_default` fact.
    pub fn install_seed(
        &self,
        registration: ExecutableEnvironmentRegistration,
    ) -> Result<ExecutableEnvironmentRegistrationOutcome, ExecutableEnvironmentRegistrationError>
    {
        let mut state = self.state.write().map_err(|_| {
            ExecutableEnvironmentRegistrationError::Storage("catalog lock poisoned".into())
        })?;
        Self::register_locked(&mut state, registration)
    }

    /// Read the currently projected default Environment identity.
    #[must_use]
    pub fn default_environment_id(&self) -> String {
        self.try_default_environment_id()
            .unwrap_or_else(|_| DEFAULT_ENVIRONMENT_ID.to_owned())
    }

    fn try_default_environment_id(&self) -> Result<String, ExecutableEnvironmentRegistrationError> {
        Ok(self
            .read_state()?
            .default_environment
            .as_ref()
            .map(|selection| selection.environment_id.clone())
            .unwrap_or_else(|| DEFAULT_ENVIRONMENT_ID.to_owned()))
    }

    /// Fail-closed: a poisoned catalog admits no current registration.
    pub fn current(&self, environment_id: &str) -> Option<ExecutableEnvironmentRegistration> {
        self.try_current(environment_id).ok().flatten()
    }

    /// Fail-closed: a poisoned catalog lists no current registration.
    pub fn current_all(&self) -> Vec<ExecutableEnvironmentRegistration> {
        self.try_current_all().unwrap_or_default()
    }

    /// Fail-closed: a poisoned catalog resolves no revision.
    pub fn at_revision(
        &self,
        environment_id: &str,
        revision: EnvironmentRevision,
    ) -> Option<ExecutableEnvironmentRegistration> {
        self.try_at_revision(environment_id, revision)
            .ok()
            .flatten()
    }

    fn read_state(
        &self,
    ) -> Result<RwLockReadGuard<'_, CatalogState>, ExecutableEnvironmentRegistrationError> {
        self.state.read().map_err(|_| {
            ExecutableEnvironmentRegistrationError::Storage("catalog lock poisoned".into())
        })
    }

    fn try_current(
        &self,
        environment_id: &str,
    ) -> Result<Option<ExecutableEnvironmentRegistration>, ExecutableEnvironmentRegistrationError>
    {
        Ok(self
            .read_state()?
            .current
            .get(environment_id)
            .and_then(|entry| entry.registration.as_deref().cloned()))
    }

    fn try_current_all(
        &self,
    ) -> Result<Vec<ExecutableEnvironmentRegistration>, ExecutableEnvironmentRegistrationError>
    {
        Ok(self
            .read_state()?
            .current
            .values()
            .filter_map(|entry| entry.registration.as_deref().cloned())
            .collect())
    }

    fn try_at_revision(
        &self,
        environment_id: &str,
        revision: EnvironmentRevision,
    ) -> Result<Option<ExecutableEnvironmentRegistration>, ExecutableEnvironmentRegistrationError>
    {
        let state = self.read_state()?;
        if let Some(entry) = state.current.get(environment_id)
            && let Some(current) = entry.registration.as_deref()
            && current.definition.revision == revision
        {
            return Ok(Some(current.clone()));
        }
        Ok(state
            .revisions
            .get(&(environment_id.to_string(), revision))
            .map(|entry| (**entry).clone()))
    }

    async fn try_at_revision_async(
        &self,
        environment_id: &str,
        revision: EnvironmentRevision,
    ) -> Result<Option<ExecutableEnvironmentRegistration>, ExecutableEnvironmentRegistrationError>
    {
        if let Some(hit) = self.try_at_revision(environment_id, revision)? {
            return Ok(Some(hit));
        }
        let key = (environment_id.to_string(), revision);
        if !self.read_state()?.revision_fingerprints.contains_key(&key) {
            return Ok(None);
        }
        let Some(backing) = self.historical_backing.get() else {
            return Ok(None);
        };
        let Some(loaded) = backing.load_registration(environment_id, revision).await? else {
            return Ok(None);
        };
        if let Ok(mut state) = self.state.write() {
            state.cache_revision(key, Arc::new(loaded.clone()));
        }
        Ok(Some(loaded))
    }

    /// Retain one immutable fact without granting current admission.
    fn retain_registration_locked(
        state: &mut CatalogState,
        registration: &ExecutableEnvironmentRegistration,
    ) -> Result<Arc<ExecutableEnvironmentRegistration>, ExecutableEnvironmentRegistrationError>
    {
        registration.validate()?;
        let key = (
            registration.definition.id.clone(),
            registration.definition.revision,
        );
        if let Some(existing) = state.revisions.get(&key) {
            if existing.as_ref() != registration {
                return Err(ExecutableEnvironmentRegistrationError::Conflict(format!(
                    "Environment `{}` revision {} already has fingerprint `{}`",
                    key.0, key.1.0, existing.fingerprint,
                )));
            }
            return Ok(Arc::clone(existing));
        }
        if let Some(existing_fp) = state.revision_fingerprints.get(&key) {
            if existing_fp != &registration.fingerprint {
                return Err(ExecutableEnvironmentRegistrationError::Conflict(format!(
                    "Environment `{}` revision {} already has fingerprint `{}`",
                    key.0, key.1.0, existing_fp,
                )));
            }
            return Ok(Arc::new(registration.clone()));
        }
        let shared = Arc::new(registration.clone());
        state
            .revision_fingerprints
            .insert(key.clone(), shared.fingerprint.clone());
        state.cache_revision(key, Arc::clone(&shared));
        Ok(shared)
    }

    fn register_locked(
        state: &mut CatalogState,
        registration: ExecutableEnvironmentRegistration,
    ) -> Result<ExecutableEnvironmentRegistrationOutcome, ExecutableEnvironmentRegistrationError>
    {
        let shared = Self::retain_registration_locked(state, &registration)?;
        let id = shared.definition.id.clone();
        let revision = shared.definition.revision;
        let advances = state
            .current
            .get(&id)
            .is_none_or(|current| revision > current.lifecycle_revision);
        if advances {
            state.current.insert(
                id,
                CurrentEntry {
                    lifecycle_revision: revision,
                    registration: Some(shared),
                },
            );
            Ok(ExecutableEnvironmentRegistrationOutcome::RegisteredCurrent)
        } else if state.current.get(&id).is_some_and(|current| {
            current.lifecycle_revision == revision
                && current.registration.as_deref() == Some(shared.as_ref())
        }) {
            Ok(ExecutableEnvironmentRegistrationOutcome::AlreadyRegistered)
        } else {
            Ok(ExecutableEnvironmentRegistrationOutcome::RegisteredHistorical)
        }
    }

    fn preview_historical_registration(
        &self,
        registration: &ExecutableEnvironmentRegistration,
    ) -> Result<(), ExecutableEnvironmentRegistrationError> {
        let mut state = self
            .state
            .read()
            .map_err(|_| {
                ExecutableEnvironmentRegistrationError::Storage("catalog lock poisoned".into())
            })?
            .clone();
        Self::retain_registration_locked(&mut state, registration).map(|_| ())
    }

    fn withdraw_locked(
        state: &mut CatalogState,
        withdrawal: ExecutableEnvironmentWithdrawal,
    ) -> Result<ExecutableEnvironmentWithdrawalOutcome, ExecutableEnvironmentRegistrationError>
    {
        withdrawal.validate()?;
        match state.current.get_mut(&withdrawal.environment_id) {
            Some(current) if withdrawal.lifecycle_revision < current.lifecycle_revision => {
                Ok(ExecutableEnvironmentWithdrawalOutcome::HistoricalNoop)
            }
            Some(current)
                if withdrawal.lifecycle_revision == current.lifecycle_revision
                    && current.registration.is_none() =>
            {
                Ok(ExecutableEnvironmentWithdrawalOutcome::AlreadyWithdrawn)
            }
            Some(current) => {
                current.lifecycle_revision = withdrawal.lifecycle_revision;
                current.registration = None;
                Ok(ExecutableEnvironmentWithdrawalOutcome::WithdrawnCurrent)
            }
            None => {
                state.current.insert(
                    withdrawal.environment_id,
                    CurrentEntry {
                        lifecycle_revision: withdrawal.lifecycle_revision,
                        registration: None,
                    },
                );
                Ok(ExecutableEnvironmentWithdrawalOutcome::WithdrawnCurrent)
            }
        }
    }

    fn preview_registration(
        &self,
        registration: ExecutableEnvironmentRegistration,
    ) -> Result<ExecutableEnvironmentRegistrationOutcome, ExecutableEnvironmentRegistrationError>
    {
        let mut state = self.read_state()?.clone();
        Self::register_locked(&mut state, registration)
    }

    fn preview_withdrawal(
        &self,
        withdrawal: ExecutableEnvironmentWithdrawal,
    ) -> Result<ExecutableEnvironmentWithdrawalOutcome, ExecutableEnvironmentRegistrationError>
    {
        let mut state = self.read_state()?.clone();
        Self::withdraw_locked(&mut state, withdrawal)
    }

    fn set_default_locked(
        state: &mut CatalogState,
        selection: DefaultEnvironmentSelection,
    ) -> Result<(), ExecutableEnvironmentRegistrationError> {
        if selection.environment_id.trim().is_empty() || selection.revision.0 == 0 {
            return Err(ExecutableEnvironmentRegistrationError::Invalid(
                "default Environment selection requires a non-empty id and non-zero revision"
                    .into(),
            ));
        }
        match &state.default_environment {
            Some(current) if selection.revision < current.revision => Ok(()),
            Some(current)
                if selection.revision == current.revision
                    && current.environment_id != selection.environment_id =>
            {
                Err(ExecutableEnvironmentRegistrationError::Conflict(format!(
                    "default Environment revision {} already points to `{}`",
                    selection.revision.0, current.environment_id
                )))
            }
            _ => {
                state.default_environment = Some(selection);
                Ok(())
            }
        }
    }

    fn preview_default_selection(
        &self,
        selection: DefaultEnvironmentSelection,
    ) -> Result<(), ExecutableEnvironmentRegistrationError> {
        let mut state = self.read_state()?.clone();
        Self::set_default_locked(&mut state, selection)
    }
}

#[async_trait]
impl awaken_executable_environment_contract::ExecutableEnvironmentLifecycleSource
    for ExecutableEnvironmentCatalog
{
    async fn current_lifecycle(
        &self,
        environment_id: &str,
    ) -> Result<
        Option<awaken_executable_environment_contract::ExecutableEnvironmentLifecycle>,
        ExecutableEnvironmentRegistrationError,
    > {
        use awaken_executable_environment_contract::ExecutableEnvironmentLifecycle;
        let state = self.state.read().map_err(|_| {
            ExecutableEnvironmentRegistrationError::Storage("catalog lock poisoned".into())
        })?;
        Ok(state.current.get(environment_id).map(|entry| {
            if entry.registration.is_some() {
                ExecutableEnvironmentLifecycle::Active
            } else {
                ExecutableEnvironmentLifecycle::Archived
            }
        }))
    }
}

#[async_trait]
impl ExecutableEnvironmentRegistrationSource for ExecutableEnvironmentCatalog {
    async fn current_registrations(
        &self,
    ) -> Result<Vec<ExecutableEnvironmentRegistration>, ExecutableEnvironmentRegistrationError>
    {
        self.try_current_all()
    }

    async fn current_registration(
        &self,
        environment_id: &str,
    ) -> Result<Option<ExecutableEnvironmentRegistration>, ExecutableEnvironmentRegistrationError>
    {
        self.try_current(environment_id)
    }

    async fn registration_at_revision(
        &self,
        environment_id: &str,
        revision: EnvironmentRevision,
    ) -> Result<Option<ExecutableEnvironmentRegistration>, ExecutableEnvironmentRegistrationError>
    {
        self.try_at_revision_async(environment_id, revision).await
    }

    async fn default_environment_id(
        &self,
    ) -> Result<String, ExecutableEnvironmentRegistrationError> {
        self.try_default_environment_id()
    }
}

#[derive(Clone)]
pub struct LocalExecutableEnvironmentRegistrar {
    catalog: Arc<ExecutableEnvironmentCatalog>,
}

impl LocalExecutableEnvironmentRegistrar {
    #[must_use]
    pub fn new(catalog: Arc<ExecutableEnvironmentCatalog>) -> Self {
        Self { catalog }
    }
}

#[async_trait]
impl ExecutableEnvironmentRegistrar for LocalExecutableEnvironmentRegistrar {
    async fn restore_historical_registration(
        &self,
        registration: ExecutableEnvironmentRegistration,
    ) -> Result<(), ExecutableEnvironmentRegistrationError> {
        let mut state = self.catalog.state.write().map_err(|_| {
            ExecutableEnvironmentRegistrationError::Storage("catalog lock poisoned".into())
        })?;
        ExecutableEnvironmentCatalog::retain_registration_locked(&mut state, &registration)
            .map(|_| ())
    }

    async fn register(
        &self,
        registration: ExecutableEnvironmentRegistration,
    ) -> Result<ExecutableEnvironmentRegistrationOutcome, ExecutableEnvironmentRegistrationError>
    {
        let mut state = self.catalog.state.write().map_err(|_| {
            ExecutableEnvironmentRegistrationError::Storage("catalog lock poisoned".into())
        })?;
        ExecutableEnvironmentCatalog::register_locked(&mut state, registration)
    }

    async fn withdraw(
        &self,
        withdrawal: ExecutableEnvironmentWithdrawal,
    ) -> Result<ExecutableEnvironmentWithdrawalOutcome, ExecutableEnvironmentRegistrationError>
    {
        let mut state = self.catalog.state.write().map_err(|_| {
            ExecutableEnvironmentRegistrationError::Storage("catalog lock poisoned".into())
        })?;
        ExecutableEnvironmentCatalog::withdraw_locked(&mut state, withdrawal)
    }

    async fn set_default_environment(
        &self,
        selection: DefaultEnvironmentSelection,
    ) -> Result<(), ExecutableEnvironmentRegistrationError> {
        let mut state = self.catalog.state.write().map_err(|_| {
            ExecutableEnvironmentRegistrationError::Storage("catalog lock poisoned".into())
        })?;
        ExecutableEnvironmentCatalog::set_default_locked(&mut state, selection)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use awaken_environment_contract::{EnvItem, EnvironmentConfig};

    fn registration(revision: u64, name: &str) -> ExecutableEnvironmentRegistration {
        ExecutableEnvironmentRegistration::new(
            EnvItem {
                id: "env-a".into(),
                revision: EnvironmentRevision(revision),
                name: name.into(),
                description: None,
                metadata: Default::default(),
                scope: None,
                config: EnvironmentConfig::SelfHosted,
                sandbox_policy: None,
                archived_at: None,
                created_at: Some("2026-02-03T04:05:06.007Z".into()),
                updated_at: Some("2026-02-03T04:05:06.007Z".into()),
            },
            None,
        )
    }

    #[tokio::test]
    async fn decision_table_preserves_exact_history_and_monotonic_current() {
        // Cause/effect design:
        // C1 first revision -> E1 becomes current;
        // C2 newer revision -> E2 becomes current and E1 stays exact-readable;
        // C3 replay same revision/facts -> E3 idempotent;
        // C4 same revision/different facts -> E4 conflict;
        // C5 withdrawal at current revision -> E5 current unavailable, history retained.
        let catalog = Arc::new(ExecutableEnvironmentCatalog::new());
        let registrar = LocalExecutableEnvironmentRegistrar::new(catalog.clone());
        assert_eq!(
            registrar.register(registration(1, "one")).await.unwrap(),
            ExecutableEnvironmentRegistrationOutcome::RegisteredCurrent,
            "E1"
        );
        assert_eq!(
            registrar.register(registration(2, "two")).await.unwrap(),
            ExecutableEnvironmentRegistrationOutcome::RegisteredCurrent,
            "E2"
        );
        assert_eq!(
            catalog
                .at_revision("env-a", EnvironmentRevision(1))
                .unwrap()
                .definition
                .name,
            "one",
            "E2"
        );
        assert_eq!(
            registrar.register(registration(2, "two")).await.unwrap(),
            ExecutableEnvironmentRegistrationOutcome::AlreadyRegistered,
            "E3"
        );
        assert!(
            registrar.register(registration(2, "other")).await.is_err(),
            "E4"
        );
        registrar
            .withdraw(ExecutableEnvironmentWithdrawal {
                environment_id: "env-a".into(),
                lifecycle_revision: EnvironmentRevision(2),
            })
            .await
            .unwrap();
        assert!(catalog.current("env-a").is_none(), "E5");
        assert!(
            catalog
                .at_revision("env-a", EnvironmentRevision(2))
                .is_some(),
            "E5"
        );
    }

    #[tokio::test]
    async fn out_of_order_and_concurrent_delivery_converge_monotonically() {
        // FMECA: F1 v2 arrives before v1 (S7/O5/D3, RPN105) and stale v1
        // replaces current; F2 two drainers deliver identical v3 concurrently
        // (S5/O4/D3, RPN60) and conflict; F3 a late registration at/below a
        // terminal lifecycle revision resurrects an archived Environment
        // (S10/O3/D5, RPN150). Mitigation is one locked monotonic lifecycle
        // state machine keyed by (Environment id, revision), with immutable
        // history and withdrawal as the current-availability deny overlay.
        //
        // Cause/effect decision table:
        // | Rule | incoming | current lifecycle | concurrent/equal | effect |
        // | O1 | register v2 | none | no | v2 current |
        // | O2 | register v1 | v2 active | no | v1 historical, v2 current |
        // | O3 | register v3 twice | v2 active | yes | one current + one replay |
        // | O4 | withdraw v4 | v3 active | no | no current, history retained |
        // | O5 | register v3/v4 | v4 withdrawn | no | history only, no resurrection |
        let catalog = Arc::new(ExecutableEnvironmentCatalog::new());
        let registrar = LocalExecutableEnvironmentRegistrar::new(catalog.clone());
        assert_eq!(
            registrar.register(registration(2, "two")).await.unwrap(),
            ExecutableEnvironmentRegistrationOutcome::RegisteredCurrent,
            "O1"
        );
        assert_eq!(
            registrar.register(registration(1, "one")).await.unwrap(),
            ExecutableEnvironmentRegistrationOutcome::RegisteredHistorical,
            "O2"
        );
        assert_eq!(
            catalog.current("env-a").unwrap().definition.revision.0,
            2,
            "O2"
        );
        assert!(
            catalog
                .at_revision("env-a", EnvironmentRevision(1))
                .is_some(),
            "O2"
        );
        assert_eq!(
            registrar.register(registration(1, "one")).await.unwrap(),
            ExecutableEnvironmentRegistrationOutcome::RegisteredHistorical,
            "O2 replay retains history without current admission"
        );

        let (left, right) = tokio::join!(
            registrar.register(registration(3, "three")),
            registrar.register(registration(3, "three"))
        );
        let outcomes = [left.unwrap(), right.unwrap()];
        assert!(
            outcomes.contains(&ExecutableEnvironmentRegistrationOutcome::RegisteredCurrent)
                && outcomes.contains(&ExecutableEnvironmentRegistrationOutcome::AlreadyRegistered),
            "O3"
        );
        assert_eq!(
            catalog.current("env-a").unwrap().definition.revision.0,
            3,
            "O3"
        );

        assert_eq!(
            registrar
                .withdraw(ExecutableEnvironmentWithdrawal {
                    environment_id: "env-a".into(),
                    lifecycle_revision: EnvironmentRevision(4),
                })
                .await
                .unwrap(),
            ExecutableEnvironmentWithdrawalOutcome::WithdrawnCurrent,
            "O4"
        );
        assert!(catalog.current("env-a").is_none(), "O4");
        assert_eq!(
            registrar
                .register(registration(4, "terminal-late"))
                .await
                .unwrap(),
            ExecutableEnvironmentRegistrationOutcome::RegisteredHistorical,
            "O5"
        );
        assert_eq!(
            registrar.register(registration(3, "three")).await.unwrap(),
            ExecutableEnvironmentRegistrationOutcome::RegisteredHistorical,
            "O5"
        );
        assert!(catalog.current("env-a").is_none(), "O5");
        assert!(
            catalog
                .at_revision("env-a", EnvironmentRevision(4))
                .is_some(),
            "O5 history"
        );
    }

    #[tokio::test]
    async fn history_restore_never_grants_current_but_exact_registration_can_promote() {
        // H1 empty catalog + history -> exact-readable, no admission.
        // H2 exact duplicate -> idempotent; H3 changed facts -> conflict.
        // H4 normal same revision after H1 -> current, not an early duplicate.
        // H5 newer withdrawal + more history -> terminal admission stays absent.
        let catalog = Arc::new(ExecutableEnvironmentCatalog::new());
        let registrar = LocalExecutableEnvironmentRegistrar::new(catalog.clone());
        let exact = registration(1, "frozen");
        registrar
            .restore_historical_registration(exact.clone())
            .await
            .unwrap();
        registrar
            .restore_historical_registration(exact.clone())
            .await
            .unwrap();
        assert_eq!(
            catalog.at_revision("env-a", EnvironmentRevision(1)),
            Some(exact.clone()),
            "H1/H2"
        );
        assert!(catalog.current("env-a").is_none(), "H1/H2");
        assert!(
            matches!(
                registrar
                    .restore_historical_registration(registration(1, "changed"))
                    .await,
                Err(ExecutableEnvironmentRegistrationError::Conflict(_))
            ),
            "H3"
        );
        assert_eq!(
            registrar.register(exact.clone()).await.unwrap(),
            ExecutableEnvironmentRegistrationOutcome::RegisteredCurrent,
            "H4"
        );
        assert_eq!(catalog.current("env-a"), Some(exact.clone()), "H4");
        registrar
            .withdraw(ExecutableEnvironmentWithdrawal {
                environment_id: "env-a".into(),
                lifecycle_revision: EnvironmentRevision(3),
            })
            .await
            .unwrap();
        registrar
            .restore_historical_registration(registration(2, "another-frozen"))
            .await
            .unwrap();
        assert!(catalog.current("env-a").is_none(), "H5");
        assert_eq!(
            catalog.at_revision("env-a", EnvironmentRevision(1)),
            Some(exact),
            "H5"
        );
    }

    #[tokio::test]
    async fn lifecycle_uses_only_the_same_current_catalog_fact() {
        use awaken_executable_environment_contract::{
            ExecutableEnvironmentLifecycle as Lifecycle, ExecutableEnvironmentLifecycleSource as _,
        };
        let catalog = Arc::new(ExecutableEnvironmentCatalog::new());
        let registrar = LocalExecutableEnvironmentRegistrar::new(catalog.clone());
        registrar
            .withdraw(ExecutableEnvironmentWithdrawal {
                environment_id: "withdraw-only".into(),
                lifecycle_revision: EnvironmentRevision(2),
            })
            .await
            .unwrap();
        assert_eq!(
            catalog.current_lifecycle("withdraw-only").await.unwrap(),
            Some(Lifecycle::Archived),
            "a committed withdrawal establishes identity before any history delivery"
        );
        assert!(
            catalog
                .registration_at_revision("withdraw-only", EnvironmentRevision(1))
                .await
                .unwrap()
                .is_none(),
            "withdrawal must not fabricate history"
        );
        assert_eq!(catalog.current_lifecycle("env-a").await.unwrap(), None);
        registrar
            .restore_historical_registration(registration(1, "history"))
            .await
            .unwrap();
        assert_eq!(
            catalog.current_lifecycle("env-a").await.unwrap(),
            None,
            "history alone is not Archived authority"
        );
        registrar
            .withdraw(ExecutableEnvironmentWithdrawal {
                environment_id: "env-a".into(),
                lifecycle_revision: EnvironmentRevision(2),
            })
            .await
            .unwrap();
        assert_eq!(
            catalog.current_lifecycle("env-a").await.unwrap(),
            Some(Lifecycle::Archived),
            "an authenticated current withdrawal is a lifecycle fact without prior active history"
        );
        assert!(
            catalog
                .current_registration("env-a")
                .await
                .unwrap()
                .is_none()
        );
        registrar
            .register(registration(1, "history"))
            .await
            .unwrap();
        assert_eq!(
            catalog.current_lifecycle("env-a").await.unwrap(),
            Some(Lifecycle::Archived)
        );
        registrar.register(registration(3, "newer")).await.unwrap();
        assert_eq!(
            catalog.current_lifecycle("env-a").await.unwrap(),
            Some(Lifecycle::Active)
        );
    }

    #[tokio::test]
    async fn default_environment_selection_enforces_monotonic_revisions_and_rejects_conflicts() {
        // Decision table:
        // D1 unset -> fallback DEFAULT_ENVIRONMENT_ID;
        // D2 empty/whitespace id or revision 0 -> Invalid, no mutation;
        // D3 higher revision -> advances default;
        // D4 stale lower revision -> no-op Ok, keeps newer default;
        // D5 exact replay same revision/id -> idempotent Ok;
        // D6 same revision/different id -> Conflict, keeps existing default.
        let catalog = Arc::new(ExecutableEnvironmentCatalog::new());
        let registrar = LocalExecutableEnvironmentRegistrar::new(catalog.clone());
        assert_eq!(catalog.default_environment_id(), DEFAULT_ENVIRONMENT_ID);

        for invalid in [
            DefaultEnvironmentSelection {
                environment_id: "".into(),
                revision: EnvironmentRevision(1),
            },
            DefaultEnvironmentSelection {
                environment_id: "   ".into(),
                revision: EnvironmentRevision(1),
            },
            DefaultEnvironmentSelection {
                environment_id: "env_b".into(),
                revision: EnvironmentRevision(0),
            },
        ] {
            assert!(
                matches!(
                    registrar.set_default_environment(invalid).await,
                    Err(ExecutableEnvironmentRegistrationError::Invalid(_))
                ),
                "D2 invalid selection must be rejected"
            );
        }
        assert_eq!(catalog.default_environment_id(), DEFAULT_ENVIRONMENT_ID);

        registrar
            .set_default_environment(DefaultEnvironmentSelection {
                environment_id: "env_b".into(),
                revision: EnvironmentRevision(2),
            })
            .await
            .unwrap();
        assert_eq!(catalog.default_environment_id(), "env_b", "D3");

        // Stale revision 1 arriving out of order must not roll back revision 2.
        registrar
            .set_default_environment(DefaultEnvironmentSelection {
                environment_id: "env_a".into(),
                revision: EnvironmentRevision(1),
            })
            .await
            .unwrap();
        assert_eq!(catalog.default_environment_id(), "env_b", "D4");

        // Exact replay is idempotent.
        registrar
            .set_default_environment(DefaultEnvironmentSelection {
                environment_id: "env_b".into(),
                revision: EnvironmentRevision(2),
            })
            .await
            .unwrap();
        assert_eq!(catalog.default_environment_id(), "env_b", "D5");

        // Conflicting target at the same revision fails closed.
        assert!(
            matches!(
                registrar
                    .set_default_environment(DefaultEnvironmentSelection {
                        environment_id: "env_conflict".into(),
                        revision: EnvironmentRevision(2),
                    })
                    .await,
                Err(ExecutableEnvironmentRegistrationError::Conflict(_))
            ),
            "D6"
        );
        assert_eq!(catalog.default_environment_id(), "env_b", "D6 unchanged");

        registrar
            .set_default_environment(DefaultEnvironmentSelection {
                environment_id: "env_c".into(),
                revision: EnvironmentRevision(3),
            })
            .await
            .unwrap();
        assert_eq!(catalog.default_environment_id(), "env_c", "D3 advance");
    }

    #[tokio::test]
    async fn current_revisions_and_catalog_clones_share_arc_registrations() {
        let catalog = Arc::new(ExecutableEnvironmentCatalog::new());
        let registrar = LocalExecutableEnvironmentRegistrar::new(catalog.clone());
        let r1 = registration(1, "env-one");
        registrar.register(r1.clone()).await.unwrap();

        let state = catalog.read_state().unwrap();
        let cur = state
            .current
            .get("env-a")
            .and_then(|e| e.registration.as_ref())
            .expect("current");
        let rev = state
            .revisions
            .get(&("env-a".to_owned(), EnvironmentRevision(1)))
            .expect("rev 1");
        assert!(
            Arc::ptr_eq(cur, rev),
            "current and revisions must share one Arc<ExecutableEnvironmentRegistration>"
        );
        let cloned = state.clone();
        let cloned_rev = cloned
            .revisions
            .get(&("env-a".to_owned(), EnvironmentRevision(1)))
            .expect("cloned rev 1");
        assert!(
            Arc::ptr_eq(rev, cloned_rev),
            "CatalogState::clone must share Arc without deep copy"
        );
    }
}
