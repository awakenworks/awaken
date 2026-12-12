//! Session baseline resolution obeys the dynamic default Environment projection.
use super::*;
use awaken_environment_contract::{DEFAULT_ENVIRONMENT_ID, EnvironmentRevision};
use awaken_executable_environment_contract::{
    EnvironmentImageBuildError, ExecutableEnvironmentRegistrationError,
    SessionEnvironmentProjectionSource,
};
use awaken_session_configuration_contract::{
    EnvironmentFingerprint, EnvironmentSnapshot, SessionNetworkPolicy,
};
use std::collections::HashMap;
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicBool, Ordering},
};

struct SwitchableDefaultProjection {
    default_id: Mutex<String>,
    fail_default_lookup: AtomicBool,
    snapshots: Mutex<HashMap<String, EnvironmentSnapshot>>,
}

impl SwitchableDefaultProjection {
    fn new() -> Self {
        let mut snapshots = HashMap::new();
        snapshots.insert(
            DEFAULT_ENVIRONMENT_ID.into(),
            snapshot_for(DEFAULT_ENVIRONMENT_ID, 1),
        );
        snapshots.insert("env_team".into(), snapshot_for("env_team", 1));
        Self {
            default_id: Mutex::new(DEFAULT_ENVIRONMENT_ID.into()),
            fail_default_lookup: AtomicBool::new(false),
            snapshots: Mutex::new(snapshots),
        }
    }

    fn set_default(&self, id: &str) {
        *self.default_id.lock().unwrap() = id.to_owned();
    }

    fn put_snapshot(&self, id: &str, revision: u64) {
        self.snapshots
            .lock()
            .unwrap()
            .insert(id.to_owned(), snapshot_for(id, revision));
    }
}

fn snapshot_for(id: &str, revision: u64) -> EnvironmentSnapshot {
    EnvironmentSnapshot {
        environment_id: id.to_owned(),
        revision: EnvironmentRevision(revision),
        self_hosted: false,
        config_fingerprint: EnvironmentFingerprint(format!("fp:{id}:v{revision}")),
        sandbox: Default::default(),
        sandbox_provisioning: SandboxProvisioning::Eager,
        idle_retention: Default::default(),
        packages: Default::default(),
        prepared_image: None,
        network: SessionNetworkPolicy::Unrestricted,
        credential_realization:
            awaken_credential_contract::CredentialRealizationProfile::self_hosted_native(),
    }
}

#[async_trait::async_trait]
impl SessionEnvironmentProjectionSource for SwitchableDefaultProjection {
    type Snapshot = EnvironmentSnapshot;

    async fn get(
        &self,
        _environment_id: &str,
    ) -> Result<Option<EnvItem>, ExecutableEnvironmentRegistrationError> {
        Ok(None)
    }

    async fn default_environment_id(
        &self,
    ) -> Result<String, ExecutableEnvironmentRegistrationError> {
        if self.fail_default_lookup.load(Ordering::SeqCst) {
            return Err(ExecutableEnvironmentRegistrationError::Unavailable(
                "injected default environment projection outage".into(),
            ));
        }
        Ok(self.default_id.lock().unwrap().clone())
    }

    async fn resolve_current_for_session(
        &self,
        environment_id: &str,
        _runtime: Option<&str>,
        _mcp_targets: &[McpTarget],
    ) -> Result<Option<ResolvedSessionEnvironment>, EnvironmentImageBuildError> {
        Ok(self
            .snapshots
            .lock()
            .unwrap()
            .get(environment_id)
            .cloned()
            .map(|snapshot| ResolvedSessionEnvironment { snapshot }))
    }

    async fn resolve_exact_for_session(
        &self,
        environment_id: &str,
        revision: u64,
        _runtime: Option<&str>,
        _mcp_targets: &[McpTarget],
    ) -> Result<Option<ResolvedSessionEnvironment>, EnvironmentImageBuildError> {
        Ok(self
            .snapshots
            .lock()
            .unwrap()
            .get(environment_id)
            .filter(|snapshot| snapshot.revision == EnvironmentRevision(revision))
            .cloned()
            .map(|snapshot| ResolvedSessionEnvironment { snapshot }))
    }
}

#[tokio::test]
async fn resolve_session_environment_follows_dynamic_default_and_fails_closed_on_outage() {
    let projection = Arc::new(SwitchableDefaultProjection::new());
    let work = Arc::new(RecordingEnvironmentSource::default());
    let repo = Arc::new(
        awaken_session_store::SqliteManagedSessionRepository::open_in_memory()
            .await
            .expect("in-memory session repo"),
    );
    let app = application(
        repo,
        SessionEnvironments {
            projection: projection.clone(),
            assignment: work.clone(),
            leases: work,
        },
    );
    let creation = app.creation_commands();

    // D1: omitted environment_id resolves to initial env_default.
    let initial = creation
        .resolve_session_environment(None, None, None, &[])
        .await
        .expect("D1 initial default");
    assert_eq!(initial.snapshot.environment_id, DEFAULT_ENVIRONMENT_ID);
    assert_eq!(initial.snapshot.revision, EnvironmentRevision(1));

    // D2: updating env_default advances the revision picked up by new Sessions.
    projection.put_snapshot(DEFAULT_ENVIRONMENT_ID, 2);
    let edited = creation
        .resolve_session_environment(None, None, None, &[])
        .await
        .expect("D2 edited default");
    assert_eq!(edited.snapshot.environment_id, DEFAULT_ENVIRONMENT_ID);
    assert_eq!(edited.snapshot.revision, EnvironmentRevision(2));

    // D3: switching active default causes omitted environment_id to resolve to env_team.
    projection.set_default("env_team");
    let switched = creation
        .resolve_session_environment(None, None, None, &[])
        .await
        .expect("D3 switched default");
    assert_eq!(switched.snapshot.environment_id, "env_team");

    // D4: explicit requested_environment_id still overrides the switched default.
    let explicit = creation
        .resolve_session_environment(Some(DEFAULT_ENVIRONMENT_ID), None, None, &[])
        .await
        .expect("D4 explicit override");
    assert_eq!(explicit.snapshot.environment_id, DEFAULT_ENVIRONMENT_ID);

    // D5: published agent environment binding takes precedence over the switched default.
    let published = awaken_executable_agent_contract::ExecutableAgentEnvironment {
        environment_id: DEFAULT_ENVIRONMENT_ID.into(),
        revision: 2,
    };
    let pinned = creation
        .resolve_session_environment(None, Some(&published), None, &[])
        .await
        .expect("D5 published binding");
    assert_eq!(pinned.snapshot.environment_id, DEFAULT_ENVIRONMENT_ID);
    assert_eq!(pinned.snapshot.revision, EnvironmentRevision(2));

    // D6: projection outage reading default_environment_id fails closed as unavailable.
    projection.fail_default_lookup.store(true, Ordering::SeqCst);
    let outage = creation
        .resolve_session_environment(None, None, None, &[])
        .await
        .err()
        .expect("D6 outage must fail closed");
    assert_eq!(
        outage.kind,
        awaken_runtime_contract::runs::RunErrorKind::Unavailable
    );

    // D7: switched default absent from executable projection fails closed as bad_request.
    projection
        .fail_default_lookup
        .store(false, Ordering::SeqCst);
    projection.set_default("env_removed");
    let missing = creation
        .resolve_session_environment(None, None, None, &[])
        .await
        .err()
        .expect("D7 missing default must fail closed");
    assert_eq!(
        missing.kind,
        awaken_runtime_contract::runs::RunErrorKind::BadRequest
    );
}
