// @formal surface requirement=session.lifecycle.session_state
// @formal reason: The Coordinator's projection of each Session's frozen root projection into the descriptors a
// @formal reason: dispatch envelope carries; it orders projections by the aggregate's receipt law and stages no
// @formal reason: Resource, Skill or MCP effect. Classification, not a formal-proof claim.
//! [`SessionProjections`]: the frozen dispatch projection of every Session
//! this Coordinator admits Runs for.
//!
//! The Session application owns each Session's frozen root projection. Before
//! a Run of the Session is admitted, it installs that projection here; Run
//! admission then lowers it into the descriptors a dispatch envelope carries:
//! the Resource manifest of the desired generation (whose Skill bindings pin
//! each bundle by its content digest), the Session runtime projection, and
//! the Session's effective Agent publication. Nothing is staged: the claiming
//! Worker's realization fetches every pinned Resource and Skill bundle from
//! the content-addressed store and refuses a missing or mismatched one.

use awaken_sync::InvariantLock;
use std::collections::HashMap;
use std::sync::Arc;

use awaken_dispatch_execution::AdmissionError;
use awaken_dispatch_execution::session_dispatch::{
    DispatchAdmissionReads, InstalledDispatchInputs,
};
use awaken_runtime_contract::resolved::ResolvedModelCandidate;
use awaken_runtime_contract::runs::RunError;
use awaken_runtime_contract::{ExecutableAgentSnapshot, PublishedAgentSnapshotSource};
use awaken_session_configuration_contract::resource::SessionResourceManifest;
use awaken_session_configuration_contract::{
    SessionBaseline, SessionRuntimeProjection, SessionToolConfiguration, environment_projection,
};
use awaken_session_execution_contract::{
    CanonicalSessionProjection, FrozenProjectionReceipt, FrozenSessionProjection,
};

use crate::DeliveryLock;

/// One Session's frozen projection as dispatch admission reads it.
#[derive(Clone, Debug)]
pub struct DispatchProjection {
    receipt: FrozenProjectionReceipt,
    workspace: String,
    baseline: SessionBaseline,
    publication: Option<ExecutableAgentSnapshot>,
    model_candidate: Option<ResolvedModelCandidate>,
    tools: SessionToolConfiguration,
    request_context: Vec<awaken_agent_contract::agent::message::Message>,
    manifest: SessionResourceManifest,
}

impl DispatchProjection {
    /// The Session's execution Workspace.
    #[must_use]
    pub fn workspace(&self) -> &str {
        &self.workspace
    }

    /// The Control-frozen baseline.
    #[must_use]
    pub fn baseline(&self) -> &SessionBaseline {
        &self.baseline
    }

    /// The Session's effective Agent publication, when its coordinates pin one.
    #[must_use]
    pub fn publication(&self) -> Option<&ExecutableAgentSnapshot> {
        self.publication.as_ref()
    }

    /// The exact model candidate the publication or model override selects.
    #[must_use]
    pub fn model_candidate(&self) -> Option<&ResolvedModelCandidate> {
        self.model_candidate.as_ref()
    }

    /// The Session's complete tool replacement.
    #[must_use]
    pub fn tools(&self) -> &SessionToolConfiguration {
        &self.tools
    }

    /// Request-only context materialized from the baseline's transcript prefix.
    #[must_use]
    pub fn request_context(&self) -> &[awaken_agent_contract::agent::message::Message] {
        &self.request_context
    }

    /// The Resource manifest of the desired generation a Run carries.
    #[must_use]
    pub fn manifest(&self) -> &SessionResourceManifest {
        &self.manifest
    }

    /// The runtime projection a Run carries. MCP attachments are staged by the
    /// claiming Worker's realization from the aggregate's realization
    /// directives, so the Coordinator stages none.
    #[must_use]
    pub fn runtime_projection(&self) -> SessionRuntimeProjection {
        SessionRuntimeProjection {
            environment: self.baseline.environment.clone(),
            tools: Some(self.tools.clone()),
            mcp_stages: Some(Vec::new()),
        }
    }
}

/// Maximum number of frozen Session dispatch projections retained simultaneously
/// in `SessionProjections.sessions` before LRU eviction sweeps oldest entries.
pub(crate) const MAX_CACHED_DISPATCH_PROJECTIONS: usize = 512;

/// Maximum number of auxiliary thread→workspace bindings retained before LRU
/// eviction sweeps oldest entries.
pub(crate) const MAX_THREAD_WORKSPACES: usize = 2048;

struct CachedDispatchEntry {
    projection: Arc<DispatchProjection>,
    last_touch: u64,
}

struct CachedWorkspaceEntry {
    workspace: String,
    session_id: Option<String>,
    last_touch: u64,
}

#[derive(Default)]
struct SessionProjectionTable {
    touch_clock: u64,
    entries: HashMap<String, CachedDispatchEntry>,
}

impl SessionProjectionTable {
    fn next_tick(&mut self) -> u64 {
        self.touch_clock = self.touch_clock.saturating_add(1);
        self.touch_clock
    }

    fn insert(&mut self, session: String, projection: Arc<DispatchProjection>) {
        let tick = self.next_tick();
        self.entries.insert(
            session.clone(),
            CachedDispatchEntry {
                projection,
                last_touch: tick,
            },
        );
        self.evict_to(MAX_CACHED_DISPATCH_PROJECTIONS, Some(&session));
    }

    fn evict_to(&mut self, limit: usize, protect: Option<&str>) {
        while self.entries.len() > limit {
            let Some(victim) = self
                .entries
                .iter()
                .filter(|(k, _)| protect != Some(k.as_str()))
                .min_by_key(|(_, e)| e.last_touch)
                .map(|(k, _)| k.clone())
            else {
                break;
            };
            self.entries.remove(&victim);
        }
    }
}

#[derive(Default)]
struct ThreadWorkspaceTable {
    touch_clock: u64,
    entries: HashMap<String, CachedWorkspaceEntry>,
}

impl ThreadWorkspaceTable {
    fn next_tick(&mut self) -> u64 {
        self.touch_clock = self.touch_clock.saturating_add(1);
        self.touch_clock
    }

    fn insert(&mut self, thread: String, workspace: String, session_id: Option<String>) {
        let tick = self.next_tick();
        self.entries.insert(
            thread.clone(),
            CachedWorkspaceEntry {
                workspace,
                session_id,
                last_touch: tick,
            },
        );
        while self.entries.len() > MAX_THREAD_WORKSPACES {
            let Some(victim) = self
                .entries
                .iter()
                .filter(|(k, _)| k.as_str() != thread.as_str())
                .min_by_key(|(_, e)| e.last_touch)
                .map(|(k, _)| k.clone())
            else {
                break;
            };
            self.entries.remove(&victim);
        }
    }

    fn forget_session(&mut self, session: &str) {
        self.entries.retain(|thread_id, entry| {
            thread_id != session && entry.session_id.as_deref() != Some(session)
        });
    }
}

/// The frozen dispatch projections of this process's Sessions. Consumers:
/// the Session application, which installs each projection before it admits
/// a Run, and Run admission, which reads them.
pub struct SessionProjections {
    local_workspace: String,
    publications: Option<Arc<dyn PublishedAgentSnapshotSource>>,
    sessions: InvariantLock<SessionProjectionTable>,
    /// The Workspace of each auxiliary Thread a Session's work runs on (an
    /// Outcome grader's), bound before its first Run.
    thread_workspaces: InvariantLock<ThreadWorkspaceTable>,
}

impl SessionProjections {
    /// Projections whose publications resolve from `publications`; a flat
    /// Thread with no projection runs in `local_workspace`.
    #[must_use]
    pub fn new(
        local_workspace: impl Into<String>,
        publications: Option<Arc<dyn PublishedAgentSnapshotSource>>,
    ) -> Self {
        Self {
            local_workspace: local_workspace.into(),
            publications,
            sessions: InvariantLock::default(),
            thread_workspaces: InvariantLock::default(),
        }
    }

    /// Install `projection` for `session`, replacing the held one only by
    /// the aggregate's receipt law.
    ///
    /// Decision table (causes → effect):
    /// | Rule | cause | effect |
    /// |---|---|---|
    /// | I1 | first projection with a pinned publication and a valid layout | installed: Workspace, desired manifest, runtime projection, effective publication |
    /// | I2 | the same projection again | an exact replay; the held projection stays |
    /// | I3 | an older revision | refused as stale (retryable) |
    /// | I4 | the same revision with other coordinates | refused as a conflict |
    /// | I5 | a newer revision with another baseline | refused: the baseline is frozen |
    /// | I6 | a newer revision with another publication | refused: the publication is immutable |
    /// | I7 | an empty baseline fingerprint | refused before anything is read |
    /// | I8 | a layout whose Repository nests in a mount | refused with the structural kernel's reason |
    /// | I9 | a pinned publication that is unavailable or mismatched | refused by the canonical selection |
    pub fn install(
        &self,
        session: &str,
        projection: FrozenSessionProjection,
    ) -> Result<(), RunError> {
        if projection.baseline.fingerprint.0.trim().is_empty() {
            return Err(RunError::internal(
                "frozen Session baseline fingerprint must not be empty",
            ));
        }
        let receipt = FrozenProjectionReceipt::from_projection(&projection)
            .map_err(|error| RunError::internal(error.to_string()))?;
        let held = self.projection(session)?;
        let replaces =
            FrozenProjectionReceipt::admit(held.as_ref().map(|held| &held.receipt), &receipt)?;
        if !replaces {
            return Ok(());
        }
        let (publication, model_candidate) =
            awaken_session_execution_contract::resolve_canonical_session_projection(
                self.publications.as_deref(),
                &projection.workspace_id,
                CanonicalSessionProjection::Baseline(&projection.baseline),
                projection.agent_publication.clone(),
                Some(projection.resources.skills()),
            )?;
        if let Some(held) = &held {
            if held.baseline.fingerprint != projection.baseline.fingerprint {
                return Err(RunError::internal(format!(
                    "thread {session} is already bound to a different frozen Session baseline"
                )));
            }
            if held.publication.is_some() && held.publication != publication {
                return Err(RunError::internal(
                    "Session cannot replace its immutable Agent publication",
                ));
            }
        }
        let environment =
            environment_projection::project_environment(&projection.baseline.environment);
        awaken_session_configuration_contract::sandbox_layout::validate_structural_sandbox_layout(
            session,
            projection
                .resources
                .inputs()
                .iter()
                .map(awaken_session_configuration_contract::managed_layout::resolved_input_layout_projection),
            &projection.baseline.mounts,
            &projection.baseline.env,
            Some(&environment),
        )
        .map_err(|error| RunError::bad_request(error.to_string()))?;
        let manifest = SessionResourceManifest::at_revision(
            projection.workspace_id.clone(),
            projection.resource_revision,
            projection.resources.clone(),
        );
        let installed = Arc::new(DispatchProjection {
            receipt,
            workspace: projection.workspace_id,
            baseline: projection.baseline,
            publication,
            model_candidate,
            tools: projection.tools,
            request_context: projection.request_context,
            manifest,
        });
        self.sessions
            .lock()
            .map_err(|_| DeliveryLock::SessionProjections)?
            .insert(session.to_owned(), installed);
        Ok(())
    }

    /// The projection installed for `session`, if any. A poisoned registry is
    /// refused, never read as an absent projection.
    pub fn projection(&self, session: &str) -> Result<Option<Arc<DispatchProjection>>, RunError> {
        let mut sessions = self
            .sessions
            .lock()
            .map_err(|_| DeliveryLock::SessionProjections)?;
        let tick = sessions.next_tick();
        Ok(sessions.entries.get_mut(session).map(|entry| {
            entry.last_touch = tick;
            Arc::clone(&entry.projection)
        }))
    }

    /// Number of frozen Session projections currently held in memory.
    pub fn cached_session_count(&self) -> Result<usize, RunError> {
        Ok(self
            .sessions
            .lock()
            .map_err(|_| DeliveryLock::SessionProjections)?
            .entries
            .len())
    }

    /// Number of auxiliary thread→workspace bindings currently held in memory.
    pub fn cached_thread_workspace_count(&self) -> Result<usize, RunError> {
        Ok(self
            .thread_workspaces
            .lock()
            .map_err(|_| DeliveryLock::SessionProjections)?
            .entries
            .len())
    }

    /// Bind auxiliary `thread` to `workspace`; a Thread already bound to
    /// another Workspace is refused.
    pub fn register_thread_workspace(&self, thread: &str, workspace: &str) -> Result<(), RunError> {
        self.register_session_thread_workspace(None, thread, workspace)
    }

    /// Bind auxiliary `thread` (optionally owned by `session_id`) to `workspace`
    /// so `forget(session_id)` reclaims the auxiliary thread mapping together
    /// with its parent Session projection.
    pub fn register_session_thread_workspace(
        &self,
        session_id: Option<&str>,
        thread: &str,
        workspace: &str,
    ) -> Result<(), RunError> {
        let mut bound = self
            .thread_workspaces
            .lock()
            .map_err(|_| DeliveryLock::SessionProjections)?;
        match bound.entries.get(thread) {
            Some(existing) if existing.workspace != workspace => Err(RunError::bad_request(
                format!("Thread {thread} is bound to another Workspace"),
            )),
            Some(_) => {
                let tick = bound.next_tick();
                if let Some(existing) = bound.entries.get_mut(thread) {
                    existing.last_touch = tick;
                    if existing.session_id.is_none() {
                        existing.session_id = session_id.map(str::to_owned);
                    }
                }
                Ok(())
            }
            None => {
                bound.insert(
                    thread.to_owned(),
                    workspace.to_owned(),
                    session_id.map(str::to_owned),
                );
                Ok(())
            }
        }
    }

    /// The Workspace auxiliary `thread` is bound to, if any.
    fn bound_thread_workspace(&self, thread: &str) -> Result<Option<String>, RunError> {
        let mut bound = self
            .thread_workspaces
            .lock()
            .map_err(|_| DeliveryLock::SessionProjections)?;
        let tick = bound.next_tick();
        Ok(bound.entries.get_mut(thread).map(|entry| {
            entry.last_touch = tick;
            entry.workspace.clone()
        }))
    }

    /// Replace the tool configuration of `session`'s held projection; the
    /// next projection the Session installs carries the same replacement.
    pub fn replace_tools(
        &self,
        session: &str,
        tools: SessionToolConfiguration,
    ) -> Result<(), RunError> {
        let mut sessions = self
            .sessions
            .lock()
            .map_err(|_| DeliveryLock::SessionProjections)?;
        if let Some(held) = sessions.entries.get_mut(session) {
            let mut replaced = held.projection.as_ref().clone();
            replaced.tools = tools;
            held.projection = Arc::new(replaced);
        }
        Ok(())
    }

    /// Forget `session`'s projection and any auxiliary thread workspace bindings
    /// owned by `session` (the Session ended).
    pub fn forget(&self, session: &str) -> Result<(), RunError> {
        self.sessions
            .lock()
            .map_err(|_| DeliveryLock::SessionProjections)?
            .entries
            .remove(session);
        self.thread_workspaces
            .lock()
            .map_err(|_| DeliveryLock::SessionProjections)?
            .forget_session(session);
        Ok(())
    }

    /// Forget one archived auxiliary child thread's workspace binding.
    pub fn forget_thread_workspace(&self, thread: &str) -> Result<(), RunError> {
        self.thread_workspaces
            .lock()
            .map_err(|_| DeliveryLock::SessionProjections)?
            .entries
            .remove(thread);
        Ok(())
    }

    fn admission_projection(
        &self,
        thread: &str,
    ) -> Result<Option<Arc<DispatchProjection>>, AdmissionError> {
        self.projection(thread).map_err(AdmissionError::Run)
    }
}

/// Dispatch admission reads the installed projection: an unknown Thread is a
/// flat-protocol Thread of the local Workspace with no Session inputs.
impl DispatchAdmissionReads for SessionProjections {
    fn execution_workspace(&self, thread: &str, fallback: &str) -> Result<String, AdmissionError> {
        Ok(self
            .registered_workspace(thread)?
            .unwrap_or_else(|| fallback.to_owned()))
    }

    fn registered_workspace(&self, thread: &str) -> Result<Option<String>, AdmissionError> {
        match self.admission_projection(thread)? {
            Some(projection) => Ok(Some(projection.workspace.clone())),
            None => self
                .bound_thread_workspace(thread)
                .map_err(AdmissionError::Run),
        }
    }

    fn credential_realization(
        &self,
        thread: &str,
    ) -> Result<Option<awaken_credential_contract::CredentialRealizationProfile>, AdmissionError>
    {
        Ok(self.admission_projection(thread)?.map(|projection| {
            projection
                .baseline
                .environment
                .credential_realization
                .clone()
        }))
    }

    fn installed_dispatch_inputs(
        &self,
        thread: &str,
    ) -> Result<InstalledDispatchInputs, AdmissionError> {
        Ok(match self.admission_projection(thread)? {
            Some(projection) => InstalledDispatchInputs {
                resources: Some(projection.manifest.clone()),
                runtime_projection: Some(projection.runtime_projection()),
                session_dispatch: true,
            },
            None => InstalledDispatchInputs::default(),
        })
    }
}

/// Coordinated Thread admission lowers over the installed projection: the
/// Coordinator holds no other Session input.
#[async_trait::async_trait]
impl crate::SessionLowering for SessionProjections {
    fn child_run_inputs(&self, session: &str) -> Result<crate::ChildRunInputs, RunError> {
        let projection = self.installed(session)?;
        Ok(crate::ChildRunInputs {
            baseline: projection.baseline().clone(),
            tools: Some(projection.tools().clone()),
            manifest: projection.manifest().clone(),
            coordinator_publication: projection.publication().cloned(),
        })
    }

    async fn continuation_snapshot(
        &self,
        session: &str,
    ) -> Result<ExecutableAgentSnapshot, RunError> {
        self.primary_snapshot(session)
    }

    async fn resume_snapshot(&self, session: &str) -> Result<ExecutableAgentSnapshot, RunError> {
        self.primary_snapshot(session)
    }

    fn model_ref_override(&self, session: &str) -> Result<Option<String>, RunError> {
        Ok(Some(
            self.installed(session)?
                .baseline()
                .execution_model_ref
                .clone(),
        ))
    }

    fn prepare(
        &self,
        activation: awaken_runtime_contract::RunActivation,
    ) -> awaken_dispatch_execution::session_dispatch::DispatchPreparation<'_> {
        awaken_dispatch_execution::session_dispatch::DispatchPreparation::new(
            activation,
            Box::new(self),
            self.local_workspace(),
            self.publications(),
            crate::RUN_PUBLICATIONS,
            false,
        )
    }
}

/// An advisor link is labelled with the advisor model the Session's effective
/// publication pins.
impl crate::AdvisorModelSource for SessionProjections {
    fn advisor_model(&self, session: &str) -> Result<Option<String>, RunError> {
        Ok(self.projection(session)?.and_then(|projection| {
            projection
                .publication()
                .and_then(|publication| {
                    publication
                        .resolved_spec
                        .plugin_config
                        .agent
                        .advisor
                        .as_ref()
                })
                .map(|advisor| advisor.model.clone())
        }))
    }
}

impl SessionProjections {
    /// The Workspace a flat-protocol Thread runs in.
    #[must_use]
    pub fn local_workspace(&self) -> &str {
        &self.local_workspace
    }

    /// The Agent publications projections resolve their pins from.
    #[must_use]
    pub fn publications(&self) -> Option<&dyn PublishedAgentSnapshotSource> {
        self.publications.as_deref()
    }

    /// The delegation roster of the Workspace default Agent.
    pub fn default_delegates(&self, workspace: &str) -> Result<Vec<String>, RunError> {
        default_agent_delegate_ids(self.publications.as_deref(), workspace)
    }

    /// The shared Agent publication source, for admission that freezes it.
    #[must_use]
    pub fn publication_source(&self) -> Option<Arc<dyn PublishedAgentSnapshotSource>> {
        self.publications.clone()
    }

    /// The installed projection of `session`; a Run of a Session whose
    /// projection is not installed yet is refused as retryable.
    pub fn installed(&self, session: &str) -> Result<Arc<DispatchProjection>, RunError> {
        self.projection(session)?.ok_or_else(|| {
            RunError::unavailable_classified(
                "session_projection_not_installed",
                format!("Session {session} has no installed frozen projection on this Coordinator"),
            )
        })
    }

    /// The snapshot a primary Run of `session` executes: its effective
    /// publication under its tool replacement and the Managed primary surface.
    pub fn primary_snapshot(&self, session: &str) -> Result<ExecutableAgentSnapshot, RunError> {
        let projection = self.installed(session)?;
        let publication = projection.publication().cloned().ok_or_else(|| {
            RunError::bad_request("a Worker-placed Session requires a pinned Agent publication")
        })?;
        crate::session_activation_snapshot(publication, Some(projection.tools()), true)
    }
}

/// Project the Workspace default Agent's delegation roster from its one
/// publication source. Coordinator and Worker capability views share this
/// lookup; an unavailable source must never look like an empty roster.
pub fn default_agent_delegate_ids(
    source: Option<&dyn PublishedAgentSnapshotSource>,
    workspace: &str,
) -> Result<Vec<String>, RunError> {
    let publication = source
        .map(|source| source.current(workspace, &awaken_runtime_contract::snapshot::AgentId("assistant".into())))
        .transpose()
        .map_err(|error| RunError::from(
            awaken_session_execution_contract::CanonicalPublicationError::PublicationSourceUnavailable(error)
        ))?
        .flatten();
    Ok(publication.map_or_else(Vec::new, |snapshot| {
        snapshot
            .resolved_spec
            .plugin_config
            .agent
            .delegates
            .into_iter()
            .map(|binding| binding.agent_id.0)
            .collect()
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{projection, publication};
    use awaken_runtime_contract::StaticPublishedAgentSnapshots;

    #[test]
    fn projection_installation_follows_its_decision_table() {
        let projections = SessionProjections::new("local", None);
        // D1: an unknown Thread is a flat Thread of the local Workspace.
        assert_eq!(
            projections.execution_workspace("session", "local").unwrap(),
            "local",
            "D1"
        );
        let unknown = projections.installed_dispatch_inputs("session").unwrap();
        assert!(
            unknown.resources.is_none()
                && unknown.runtime_projection.is_none()
                && !unknown.session_dispatch,
            "D1"
        );

        // I1: the first projection installs every dispatch descriptor.
        let published = publication("agent");
        projections
            .install(
                "session",
                projection(1, "provider/model", Some(published.clone())),
            )
            .expect("I1 install");
        let inputs = projections.installed_dispatch_inputs("session").unwrap();
        assert!(inputs.session_dispatch, "I1 Session dispatch");
        assert_eq!(
            inputs
                .resources
                .as_ref()
                .map(|manifest| manifest.workspace_id.as_str()),
            Some("workspace"),
            "I1 desired manifest"
        );
        let runtime = inputs.runtime_projection.expect("I1 runtime projection");
        assert_eq!(
            runtime.mcp_stages,
            Some(Vec::new()),
            "I1 no Coordinator MCP stage"
        );
        assert_eq!(
            runtime.tools,
            Some(SessionToolConfiguration::default()),
            "I1 tools"
        );
        let installed = projections
            .projection("session")
            .unwrap()
            .expect("I1 installed");
        assert_eq!(installed.publication(), Some(&published), "I1 publication");
        assert_eq!(
            installed.model_candidate(),
            Some(&published.resolved_spec.model_binding),
            "I1 candidate"
        );
        assert_eq!(
            projections
                .registered_workspace("session")
                .unwrap()
                .as_deref(),
            Some("workspace"),
            "I1 Workspace"
        );

        // I2: an exact replay keeps the held projection.
        projections
            .install(
                "session",
                projection(1, "provider/model", Some(published.clone())),
            )
            .expect("I2 replay");
        // I3: an older revision is a retryable stale read.
        let mut older = projection(0, "provider/model", Some(published.clone()));
        older.revision = awaken_session_types::SessionRevision(0);
        let stale = projections.install("session", older).expect_err("I3 stale");
        assert_eq!(stale.code, "session_projection_stale", "I3");
        // I4: the same revision with other coordinates conflicts.
        let mut conflicting = projection(1, "provider/model", Some(published.clone()));
        conflicting.resource_revision = 7;
        let conflict = projections
            .install("session", conflicting)
            .expect_err("I4 conflict");
        assert_eq!(
            conflict.code, "session_realization_invariant_violated",
            "I4"
        );
        // I5: a newer revision may not change the frozen baseline.
        let rebased = projections
            .install(
                "session",
                projection(2, "provider/other", Some(published.clone())),
            )
            .expect_err("I5 baseline");
        assert!(
            rebased
                .message
                .contains("different frozen Session baseline"),
            "I5"
        );
        // I6: a newer revision may not change the immutable publication.
        let mut replaced = publication("agent");
        replaced.fingerprint =
            awaken_runtime_contract::resolved::CatalogFingerprint("other".into());
        let immutable = projections
            .install("session", projection(2, "provider/model", Some(replaced)))
            .expect_err("I6 publication");
        assert!(
            immutable.message.contains("immutable Agent publication"),
            "I6"
        );

        // I7: an empty baseline fingerprint is refused before anything else.
        let mut unfingerprinted = projection(1, "provider/model", Some(published.clone()));
        unfingerprinted.baseline.fingerprint.0.clear();
        assert!(projections.install("empty", unfingerprinted).is_err(), "I7");
        assert!(
            projections.projection("empty").unwrap().is_none(),
            "I7 nothing installed"
        );

        // I8 is the structural kernel's own table
        // (`structural_layout_validation_follows_its_decision_table`); this
        // registry only routes the frozen layout through it.

        // I9: a pinned revision with no publication available is refused.
        let catalog = StaticPublishedAgentSnapshots::try_new([publication("agent")]).unwrap();
        let pinned = SessionProjections::new("local", Some(Arc::new(catalog)));
        let mut unavailable = projection(1, "provider/model", None);
        unavailable.baseline.agent_revision = Some(9);
        let refused = pinned.install("pinned", unavailable).expect_err("I9");
        assert_eq!(refused.code, "session_realization_invariant_violated", "I9");
    }

    #[tokio::test]
    async fn coordinated_admission_lowers_over_the_installed_projection_only() {
        use crate::SessionLowering as _;
        let projections = SessionProjections::new("local", None);
        // L1: a Session with no installed projection is a retryable refusal.
        let cold = projections.child_run_inputs("session").err().expect("L1");
        assert_eq!(cold.code, "session_projection_not_installed", "L1");
        assert!(
            projections.continuation_snapshot("session").await.is_err(),
            "L1"
        );

        // L2: an installed projection supplies the child inputs, the frozen
        // model and the primary snapshot from the same frozen projection.
        let published = publication("agent");
        projections
            .install(
                "session",
                projection(1, "provider/model", Some(published.clone())),
            )
            .expect("install");
        let inputs = projections.child_run_inputs("session").expect("L2 inputs");
        assert_eq!(inputs.baseline.agent_id, "agent", "L2 baseline");
        assert_eq!(inputs.manifest.workspace_id, "workspace", "L2 manifest");
        assert_eq!(
            inputs.coordinator_publication,
            Some(published.clone()),
            "L2 publication"
        );
        assert_eq!(
            projections.model_ref_override("session").expect("L2 model"),
            Some(inputs.baseline.execution_model_ref.clone()),
            "L2 frozen model"
        );
        assert_eq!(
            projections
                .continuation_snapshot("session")
                .await
                .expect("L2 snapshot"),
            crate::session_activation_snapshot(
                published,
                Some(&inputs.tools.unwrap_or_default()),
                true
            )
            .expect("L2 primary"),
            "L2 primary snapshot"
        );
    }
}

#[cfg(test)]
mod publication_failure_tests {
    use super::*;

    struct Publications(bool);
    impl PublishedAgentSnapshotSource for Publications {
        fn current(
            &self,
            _: &str,
            _: &awaken_runtime_contract::snapshot::AgentId,
        ) -> Result<
            Option<awaken_runtime_contract::ExecutableAgentSnapshot>,
            awaken_runtime_contract::AgentSnapshotError,
        > {
            if self.0 {
                Err(
                    awaken_runtime_contract::AgentSnapshotError::SourceUnavailable(
                        "store offline".into(),
                    ),
                )
            } else {
                Ok(None)
            }
        }
        fn exact(
            &self,
            _: &str,
            _: &awaken_runtime_contract::CatalogFingerprint,
        ) -> Result<
            Option<awaken_runtime_contract::ExecutableAgentSnapshot>,
            awaken_runtime_contract::AgentSnapshotError,
        > {
            unreachable!("a default roster resolves current exactly once")
        }
    }

    #[test]
    fn the_default_roster_distinguishes_an_absent_publication_from_a_failed_lookup() {
        // Cause/effect table: R1 no publication source -> empty roster;
        // R2 a readable source proves the default Agent absent -> empty;
        // R3 the same source cannot answer -> the original retryable lookup
        // error, never an empty roster that hides a configured delegate.
        assert!(
            default_agent_delegate_ids(None, "workspace")
                .unwrap()
                .is_empty(),
            "R1"
        );
        assert!(
            default_agent_delegate_ids(Some(&Publications(false)), "workspace")
                .unwrap()
                .is_empty(),
            "R2"
        );
        let failure =
            default_agent_delegate_ids(Some(&Publications(true)), "workspace").unwrap_err();
        assert_eq!(
            failure.code,
            awaken_session_execution_contract::SESSION_PUBLICATION_SOURCE_UNAVAILABLE_CODE,
            "R3"
        );
        assert_eq!(
            awaken_session_execution_contract::effect_failure_disposition(&failure),
            awaken_session_execution_contract::SessionRealizationControlDisposition::Retryable,
            "R3"
        );
    }

    #[test]
    fn session_projections_bounds_sessions_and_forgets_owned_auxiliary_threads() {
        use crate::test_support::projection;

        let projections = SessionProjections::new("local", None);

        // Install a session with two session-owned auxiliary threads and one unrelated thread.
        projections
            .install("session-owned", projection(1, "provider/model", None))
            .unwrap();
        projections
            .register_session_thread_workspace(Some("session-owned"), "aux-a", "workspace")
            .unwrap();
        projections
            .register_session_thread_workspace(Some("session-owned"), "aux-b", "workspace")
            .unwrap();
        projections
            .register_thread_workspace("aux-other", "workspace")
            .unwrap();

        // Terminal forget clears both the Session projection and its owned auxiliary threads.
        projections.forget("session-owned").unwrap();
        assert!(projections.projection("session-owned").unwrap().is_none());
        assert_eq!(projections.cached_thread_workspace_count().unwrap(), 1);
        assert_eq!(
            projections.registered_workspace("aux-a").unwrap(),
            None,
            "owned auxiliary thread a forgotten"
        );
        assert_eq!(
            projections.registered_workspace("aux-b").unwrap(),
            None,
            "owned auxiliary thread b forgotten"
        );
        assert_eq!(
            projections.registered_workspace("aux-other").unwrap(),
            Some("workspace".to_owned()),
            "unrelated auxiliary thread preserved"
        );

        // Forget individual child thread works too.
        projections.forget_thread_workspace("aux-other").unwrap();
        assert_eq!(projections.cached_thread_workspace_count().unwrap(), 0);

        // Installing beyond MAX_CACHED_DISPATCH_PROJECTIONS stays strictly bounded via LRU.
        for i in 0..(MAX_CACHED_DISPATCH_PROJECTIONS + 16) {
            projections
                .install(
                    &format!("sess-{i:04}"),
                    projection(1, "provider/model", None),
                )
                .unwrap();
        }
        assert_eq!(
            projections.cached_session_count().unwrap(),
            MAX_CACHED_DISPATCH_PROJECTIONS
        );
        assert!(
            projections.projection("sess-0000").unwrap().is_none(),
            "oldest untouched session evicted"
        );
        assert!(
            projections
                .projection(&format!("sess-{:04}", MAX_CACHED_DISPATCH_PROJECTIONS + 15))
                .unwrap()
                .is_some(),
            "newest session retained"
        );
    }
}
