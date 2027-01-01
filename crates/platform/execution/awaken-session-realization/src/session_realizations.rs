// @formal surface requirement=session.managed_worker.work_authority
// @formal reason: this view keeps Frozen inputs readonly and publishes resource
// @formal reason: requirements through the original installed Session lock and realization lease.
//! The realization executor's view of the Sessions installed in this process.
//!
//! The host keeps each installed Session as three layers under one lock:
//! frozen inputs, the realization layer and the run layer. The realization executor reaches
//! them only through [`SessionRealizations`]: the frozen inputs read-only, the
//! realization layer read/write, and of the run layer a narrow query plus two
//! named operations, each applied under the same lock as the realization edit
//! it accompanies.

use crate::realization_error::{RealizationError, RealizationLock};
use std::sync::Arc;

use crate::frozen_inputs::FrozenSessionInputs;
use awaken_runtime_contract::runs::DelegatedRun;

pub mod dispatch_operations;
use crate::realization_state::{SessionRealization, SessionRealizationAuthority};
pub use dispatch_operations::{
    InstalledDispatchInputs, InstalledProjection, claimed_realization_continuation,
};

/// An ephemeral selection of the existing allocation and closed authority.
/// It owns no new counter or admission law. Callers capture it while borrowing
/// the canonical Session mutation, and compare it again at exact completion.
pub struct SessionRealizationRevocationSelection {
    pub realization: Arc<tokio::sync::Mutex<()>>,
    pub lifecycle: Arc<tokio::sync::Mutex<()>>,
    authority: SessionRealizationAuthority,
}

impl SessionRealizationRevocationSelection {
    /// Close and select the original authority under its installed Session lock.
    pub fn close(
        realization: &mut SessionRealization,
        expected: Option<&awaken_session_configuration_contract::resource::SessionRealizationLease>,
    ) -> Option<Self> {
        realization
            .close_authority(expected)
            .then(|| Self::from_realization(realization))
    }

    /// Terminal absence closes this original physical root's generation,
    /// accepting only its monotonic lease renewal; ordinary exact-lease
    /// revocation keeps the strict [`Self::close`] policy. The installed Session owner calls
    /// this inside its canonical mutation, so the check, the closure and any
    /// Run controls it captures beside it observe one root.
    pub fn close_generation(
        realization: &mut SessionRealization,
        expected: &awaken_session_configuration_contract::resource::SessionRealizationLease,
        phase: &Arc<tokio::sync::Mutex<()>>,
    ) -> Option<Self> {
        if !Arc::ptr_eq(phase, &realization.execution().phase) {
            return None;
        }
        let current = match &realization.execution().authority {
            SessionRealizationAuthority::Live(proof) => &proof.lease,
            SessionRealizationAuthority::Closed(Some(lease)) => lease,
            SessionRealizationAuthority::Uninstalled
            | SessionRealizationAuthority::Closed(None) => return None,
        };
        if !awaken_session_configuration_contract::resource::realization_lease_generation_authorizes(
            current, expected,
        ) {
            return None;
        }
        SessionRealizationRevocationSelection::close(realization, None)
    }

    /// Capture this original allocation during an already-held mutation.
    /// The selection is cleanup identity, not proof of process death.
    pub fn from_realization(realization: &SessionRealization) -> Self {
        Self {
            realization: realization.execution().phase.clone(),
            lifecycle: realization.environment().lifecycle.clone(),
            authority: realization.execution().authority.clone(),
        }
    }

    /// Check the complete selected allocation and physical completion shape.
    /// This pure rule must be consumed inside the installed Session mutation;
    /// it grants neither disposal nor process-stop authority.
    pub fn matches_completion(
        &self,
        realization: &SessionRealization,
        expected_owner: &crate::environment_owner::SessionEnvironmentOwner,
        disposed: bool,
    ) -> bool {
        if !self.matches(realization) {
            return false;
        }
        use crate::environment_owner::{
            RetiringEnvironmentOwner, SessionEnvironmentOwner, SessionEnvironmentRestoration,
        };
        match (&realization.environment().owner, expected_owner) {
            (SessionEnvironmentOwner::Vacant, SessionEnvironmentOwner::Vacant) => true,
            (SessionEnvironmentOwner::Vacant, SessionEnvironmentOwner::Retiring(expected)) => {
                disposed && matches!(&expected.owned, RetiringEnvironmentOwner::Unbound(_))
            }
            (
                SessionEnvironmentOwner::Retiring(current),
                SessionEnvironmentOwner::Retiring(expected),
            ) => current.exact_matches(expected),
            (
                SessionEnvironmentOwner::Restoring(SessionEnvironmentRestoration::Awaiting {
                    request: current,
                }),
                SessionEnvironmentOwner::Restoring(SessionEnvironmentRestoration::Awaiting {
                    request: expected,
                }),
            ) => current == expected,
            _ => false,
        }
    }

    /// Require both original lock allocations and the original closed authority.
    pub fn matches(&self, realization: &SessionRealization) -> bool {
        Arc::ptr_eq(&self.realization, &realization.execution().phase)
            && Arc::ptr_eq(&self.lifecycle, &realization.environment().lifecycle)
            && self.authority == realization.execution().authority
    }
}

/// The one local Primary/delegated activity combination. Callers retain their
/// original installed-Session query adapter and already-held lifecycle scope; the delegated
/// future is polled only after Primary, even when Primary was active. This is
/// local activity, never a physical-stop proof or Environment authorization.
/// A failed installed-Session query (a poisoned registry) denies instead of reading as idle.
pub async fn primary_or_delegated_run_active<E>(
    thread: &str,
    mut active: impl FnMut(&str) -> Result<bool, E>,
    delegated: impl std::future::Future<Output = Result<Vec<DelegatedRun>, E>>,
) -> Result<bool, E> {
    let primary_active = active(thread)?;
    let delegated = delegated.await?;
    // Evaluate children even when Primary was active: read errors/poison and
    // the original status-before-query order must not be short-circuited.
    for run in &delegated {
        if run.status.occupies_parallel_slot() && active(&run.run_id.0)? {
            return Ok(true);
        }
    }
    Ok(primary_active)
}

/// What the realization executor may learn of a Session's run layer, and the only two
/// changes it may make to it.
pub trait SessionRunQuery {
    /// A run context is currently built for the Session.
    fn holds_context(&self) -> bool;
    /// The cached Runtime currently drives a physical Run (not merely a context).
    fn has_active_run(&self) -> bool;
    /// The Session's dispatch crosses the claimed Session realization boundary.
    fn session_dispatch(&self) -> bool;
    /// The durable dispatch claim the Session currently serves.
    fn dispatch_claim(&self) -> Option<&awaken_worker_contract::RunClaim>;
    /// The realization the run context was built on changed: drop the context
    /// so the next run rebuilds it.
    fn drop_context(&mut self);
    /// Mark the Session's dispatch as entered through the Session application.
    fn enter_session_dispatch(&mut self);
    fn install_dispatch_claim(&mut self, claim: awaken_worker_contract::RunClaim);
}

/// One installed Session as the realization executor sees it, borrowed under the lock.
pub struct SessionRealizationAccess<'a> {
    pub inputs: &'a Arc<FrozenSessionInputs>,
    pub realization: &'a mut SessionRealization,
    pub run: &'a mut dyn SessionRunQuery,
}

impl SessionRealizationAccess<'_> {
    /// Compare the held Host phase with this allocation under the registry lock.
    /// The caller selects the Session from the permit, or checks its ID first.
    pub fn realization_permit_matches(
        &self,
        permit: &awaken_session_execution_contract::SessionRealizationPermit,
    ) -> bool {
        permit.registered_identity_matches::<Option<Arc<tokio::sync::Mutex<()>>>>(|identity| {
            identity
                .as_ref()
                .is_some_and(|identity| Arc::ptr_eq(&self.realization.execution().phase, identity))
        })
    }

    /// The claim under which the realization now publishing an Environment
    /// may write the raw dispatch cache: the driving phase driver's own claim
    /// (none for a Run-free driver), otherwise the claim the installed Session
    /// serves. A claim left installed by a settled predecessor never fences
    /// a later driver's publication.
    pub fn driving_dispatch_claim(&self) -> Option<&awaken_worker_contract::RunClaim> {
        match &self.realization.execution().driver {
            Some(driver) => driver.claim(),
            None => self.run.dispatch_claim(),
        }
    }
}

/// Holds one phase driver's identity on the installed Session for the length
/// of its drive. Dropping it restores the driver it replaced, on the same
/// installed Session only.
#[must_use = "the driver identity lasts only while the scope is held"]
pub struct RealizationDriverScope {
    realizations: SessionRealizations,
    session: String,
    phase: Arc<tokio::sync::Mutex<()>>,
    replaced: Option<crate::realization_state::RealizationDriver>,
}

impl Drop for RealizationDriverScope {
    fn drop(&mut self) {
        let replaced = self.replaced.take();
        // An absent, replaced or poisoned installed Session carries no driver
        // of this scope; there is nothing to restore.
        let _ = self
            .realizations
            .modify_session(&self.session, |installed| {
                if Arc::ptr_eq(&self.phase, &installed.realization.execution().phase) {
                    installed.realization.replace_driver(replaced);
                }
            });
    }
}

/// Where the host keeps installed Sessions, as the realization executor reaches them.
pub trait SessionRealizationSource: Send + Sync {
    /// Existing registry operations; all keep the original installed Session owner/lock.
    fn session_ids(&self) -> Result<Vec<String>, RealizationLock>;
    fn remove_session(&self, session: &str) -> Result<bool, RealizationLock>;

    /// Enter the installed Session owner's canonical permit kernel. This is the
    /// same exclusion and replacement retry that Host admission uses. The
    /// permit opens the claimed install path, so it may install the Session.
    /// Its registered identity is the Host kernel's `Some(phase.clone())`,
    /// where `phase` is this allocation's realization mutex. Driver entry
    /// refuses other identities instead of accepting a local scheduling permit.
    fn acquire_realization<'a>(
        &'a self,
        session: &'a str,
        admit: &'a mut (dyn FnMut(SessionRealizationAccess<'_>) + Send),
    ) -> futures_util::future::BoxFuture<
        'a,
        Result<awaken_session_execution_contract::SessionRealizationPermit, RealizationLock>,
    >;

    /// The install path: install an empty Session when absent and leave an
    /// installed one unchanged. Only an install (frozen projection, claimed
    /// Resources, realization permit) calls it; reads, writes and lock
    /// acquisitions never install.
    fn install(&self, session: &str) -> Result<(), RealizationLock>;

    /// Visit one installed Session under the lock and report whether it was
    /// installed. An absent Session is never visited and never installed; a
    /// poisoned lock is reported, never unwound through.
    fn visit(
        &self,
        session: &str,
        visit: &mut dyn FnMut(SessionRealizationAccess<'_>),
    ) -> Result<bool, RealizationLock>;

    /// Complete only the captured allocation/authority and exact physical owner.
    /// The installed Session implementation performs the comparison and mutation
    /// together. Absence and a poisoned lock are false, never permission to
    /// select a later installed Session.
    fn finish_realization_revocation(
        &self,
        session: &str,
        selected: &SessionRealizationRevocationSelection,
        expected_owner: &crate::environment_owner::SessionEnvironmentOwner,
        disposed: bool,
    ) -> bool;

    /// Validate and retain an exact immutable publication under the same installed Session
    /// lock. This is the only publication write available to the selector;
    /// ordinary realization visitors still cannot mutate frozen inputs.
    /// Replace frozen inputs through their original installed Session owner. Installing
    /// frozen inputs is the install path: it alone installs an absent Session.
    fn replace_frozen(
        &self,
        session: &str,
        update: &mut dyn FnMut(&mut FrozenSessionInputs),
    ) -> Result<(), RealizationLock>;

    fn retain_publication(
        &self,
        session: &str,
        publication: Option<&awaken_runtime_contract::ExecutableAgentSnapshot>,
    ) -> Result<(), RealizationError>;

    /// Publish one completed requirements compilation under the original installed Session
    /// lock. Frozen inputs remain readonly to ordinary visit callbacks. An
    /// absent Session lost its realization: nothing is installed.
    fn publish_resource_requirements(
        &self,
        session: &str,
        workspace: &str,
        asserted: Option<&awaken_session_configuration_contract::resource::SessionRealizationLease>,
        compiled: crate::staged_resources::CompiledEffectiveInputs,
        versions: Vec<awaken_resource_contract::SkillVersion>,
        effect_key: String,
    ) -> Result<(), RealizationError>;
}

/// The realization executor's handle on installed Sessions (see the module docs).
#[derive(Clone)]
pub struct SessionRealizations(Arc<dyn SessionRealizationSource>);

impl SessionRealizations {
    /// This view never holds a second copy of the frozen inputs. This is the
    /// install path: the only view operation that installs an absent Session.
    pub fn replace_frozen_with(
        &self,
        session: &str,
        mut update: impl FnMut(&mut FrozenSessionInputs),
    ) -> Result<(), RealizationError> {
        Ok(self.0.replace_frozen(session, &mut update)?)
    }

    /// Install an absent Session (see [`SessionRealizationSource::install`]).
    pub fn install_session(&self, session: &str) -> Result<(), RealizationError> {
        Ok(self.0.install(session)?)
    }

    pub fn session_ids(&self) -> Result<Vec<String>, RealizationError> {
        Ok(self.0.session_ids()?)
    }

    pub fn remove_session(&self, session: &str) -> Result<bool, RealizationError> {
        Ok(self.0.remove_session(session)?)
    }

    /// Hold the Session's current realization allocation, revalidating any
    /// removal/recreation during the wait through the installed Session owner.
    pub async fn acquire_realization(
        &self,
        session: &str,
    ) -> Result<awaken_session_execution_contract::SessionRealizationPermit, RealizationError> {
        Ok(self.acquire_realization_with(session, |_| ()).await?.0)
    }

    /// Observe/admit through the installed Session owner's same acquire callback. Reading
    /// after acquiring a permit would leave a remove/recreate gap between the
    /// identity check and the observation; the original owner closes that gap.
    pub async fn acquire_realization_with<R: Send>(
        &self,
        session: &str,
        mut admit: impl FnMut(SessionRealizationAccess<'_>) -> R + Send,
    ) -> Result<
        (
            awaken_session_execution_contract::SessionRealizationPermit,
            R,
        ),
        RealizationError,
    > {
        let mut result = None;
        let permit = self
            .0
            .acquire_realization(session, &mut |installed| result = Some(admit(installed)))
            .await?;
        Ok((
            permit,
            result.expect("canonical permit acquisition admits its current installed Session"),
        ))
    }

    /// Apply the installed Session owner's exact post-I/O cleanup CAS.
    pub fn finish_realization_revocation(
        &self,
        session: &str,
        selected: &SessionRealizationRevocationSelection,
        expected_owner: &crate::environment_owner::SessionEnvironmentOwner,
        disposed: bool,
    ) -> bool {
        self.0
            .finish_realization_revocation(session, selected, expected_owner, disposed)
    }

    pub fn retain_publication(
        &self,
        session: &str,
        publication: Option<&awaken_runtime_contract::ExecutableAgentSnapshot>,
    ) -> Result<(), RealizationError> {
        self.0.retain_publication(session, publication)
    }

    pub fn publish_resource_requirements(
        &self,
        session: &str,
        workspace: &str,
        asserted: Option<&awaken_session_configuration_contract::resource::SessionRealizationLease>,
        compiled: crate::staged_resources::CompiledEffectiveInputs,
        versions: Vec<awaken_resource_contract::SkillVersion>,
        effect_key: String,
    ) -> Result<(), RealizationError> {
        self.0.publish_resource_requirements(
            session, workspace, asserted, compiled, versions, effect_key,
        )
    }

    pub fn new(source: Arc<dyn SessionRealizationSource>) -> Self {
        Self(source)
    }

    /// The installed Sessions this view reaches, for the execution authority's
    /// own visit under the same lock.
    pub(crate) fn source(&self) -> &Arc<dyn SessionRealizationSource> {
        &self.0
    }

    /// A weak handle: an authorization captured for a later effect must not
    /// keep the installed Sessions alive.
    pub(crate) fn downgrade(&self) -> std::sync::Weak<dyn SessionRealizationSource> {
        Arc::downgrade(&self.0)
    }

    /// Visit one installed Session. Absence is `Ok(None)`: no read, write or
    /// lock path installs a Session. A poisoned registry denies the visit.
    fn visit<R>(
        &self,
        session: &str,
        f: impl FnOnce(SessionRealizationAccess<'_>) -> R,
    ) -> Result<Option<R>, RealizationError> {
        let (mut f, mut result) = (Some(f), None);
        self.0.visit(session, &mut |access| {
            result = f.take().map(|f| f(access));
        })?;
        Ok(result)
    }

    /// Change one installed Session; an absent Session lost its realization.
    pub fn update_session<R>(
        &self,
        session: &str,
        f: impl FnOnce(SessionRealizationAccess<'_>) -> R,
    ) -> Result<R, RealizationError> {
        self.visit(session, f)?
            .ok_or_else(|| RealizationError::session_absent(session))
    }

    /// Change one Session only if it is installed.
    pub fn modify_session<R>(
        &self,
        session: &str,
        f: impl FnOnce(SessionRealizationAccess<'_>) -> R,
    ) -> Result<Option<R>, RealizationError> {
        self.visit(session, f)
    }

    pub fn close_mcp_realization_admission(
        &self,
        session: &str,
        fence: awaken_session_mcp::McpQuiescenceAdmissionFence,
    ) -> Result<bool, RealizationError> {
        Ok(self.update_session(session, |installed| {
            installed
                .realization
                .staging_mut()
                .mcp
                .close_admission(fence)
        })??)
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn mcp_realization_admitted(&self, session: &str) -> Result<bool, RealizationError> {
        Ok(self
            .modify_session(session, |installed| {
                installed.realization.staging().mcp.admits_realization()
            })?
            .unwrap_or(true))
    }

    /// Read the one current process-local projection of all frozen prompt
    /// inputs. The durable baseline/resource aggregates remain authoritative;
    /// executors call this at attempt time so late realization cannot leave a
    /// construction-time prompt snapshot behind.
    pub fn prompts(
        &self,
        session: &str,
        working_directory: Option<&str>,
        has_acp: bool,
        has_native: bool,
    ) -> Result<Vec<String>, RealizationError> {
        self.modify_session(session, |installed| {
            let mut prompts = installed.realization.staging().resources.prompts.clone();
            let delivery = installed.realization.staging().content_delivery.unwrap_or_default();
            let environment = installed.realization.environment().owner.resident();
            let path_view = match environment.as_deref() {
                Some(environment) => environment
                    .agent_tools()
                    .agent_prompt_path_view(working_directory, has_acp, has_native)
                    .map_err(|error| RealizationError::invalid_request(error.to_owned()))?,
                None => Default::default(),
            };
            prompts.extend(
                installed.realization.staging().resources
                    .resource_prompts
                    .iter()
                    .map(|prompt| prompt.render(delivery, path_view.clone())),
            );
            if let Some(baseline) = &installed.inputs.baseline {
                prompts.extend(baseline.prompts.iter()
                    .filter(|prompt| !awaken_session_configuration_contract::SessionContextSeed::is_seed_prompt(prompt))
                    .cloned());
            }
            if let Some(skill_prompt) = &installed.realization.staging().skill_prompt {
                prompts.push(
                    skill_prompt
                        .render(&path_view, environment.as_deref())
                        .map_err(RealizationError::invalid_request)?,
                );
            }
            Ok(prompts)
        })?
        .unwrap_or_else(|| Ok(Vec::new()))
    }

    /// Read the model-visible workspace and outputs anchor facts for this
    /// Session's resident Environment, if one has been realized. Pure tool
    /// sessions without a sandbox return `Ok(None)`.
    pub fn workspace_context(
        &self,
        session: &str,
        working_directory: Option<&str>,
        has_acp: bool,
        has_native: bool,
    ) -> Result<Option<awaken_session_environment_contract::AgentWorkspaceContext>, RealizationError>
    {
        self.modify_session(session, |installed| {
            let Some(environment) = installed.realization.environment().owner.resident() else {
                return Ok(None);
            };
            environment
                .agent_tools()
                .agent_workspace_context(working_directory, has_acp, has_native)
                .map_err(|error| RealizationError::invalid_request(error.to_owned()))
        })?
        .unwrap_or(Ok(None))
    }

    /// Hold one installed Session's Environment `lifecycle` lock.
    pub async fn lock_lifecycle(&self, session: &str) -> Result<LifecycleGuard, RealizationError> {
        let lifecycle = self.update_session(session, |installed| {
            installed.realization.environment().lifecycle.clone()
        })?;
        Ok(LifecycleGuard::new(session, lifecycle.lock_owned().await))
    }

    /// Hold the Environment `lifecycle` lock of a Session if it is installed.
    /// A read of an uninstalled Session has no lifecycle to serialize with and
    /// proceeds without one; it never installs the Session to lock it.
    pub async fn lock_lifecycle_if_installed(
        &self,
        session: &str,
    ) -> Result<Option<LifecycleGuard>, RealizationError> {
        let lifecycle = self.modify_session(session, |installed| {
            installed.realization.environment().lifecycle.clone()
        })?;
        Ok(match lifecycle {
            Some(lifecycle) => Some(LifecycleGuard::new(session, lifecycle.lock_owned().await)),
            None => None,
        })
    }

    /// Hold one installed Session's `resource_projection` lock.
    pub async fn lock_resource_projection(
        &self,
        session: &str,
    ) -> Result<ResourceProjectionGuard, RealizationError> {
        let projection = self.update_realization(session, |r| r.staging().projection.clone())?;
        Ok(ResourceProjectionGuard::new(
            session,
            projection.lock_owned().await,
        ))
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn realization_lock(
        &self,
        session: &str,
    ) -> Result<Arc<tokio::sync::Mutex<()>>, RealizationError> {
        self.update_session(session, |installed| {
            installed.realization.execution().phase.clone()
        })
    }

    /// The immutable Agent publication retained for one Session.
    pub fn published_snapshot(
        &self,
        session: &str,
    ) -> Result<Option<awaken_runtime_contract::ExecutableAgentSnapshot>, RealizationError> {
        Ok(self.frozen(session)?.published_snapshot.clone())
    }

    /// Exact registered ownership; an unknown Thread has no inherited Scope.
    pub fn registered_workspace(&self, session: &str) -> Result<Option<String>, RealizationError> {
        Ok(self.frozen(session)?.workspace.clone())
    }

    /// The credential profile remains a projection of the frozen Environment.
    pub fn credential_realization(
        &self,
        session: &str,
    ) -> Result<Option<awaken_credential_contract::CredentialRealizationProfile>, RealizationError>
    {
        Ok(self
            .frozen(session)?
            .environment_snapshot
            .as_ref()
            .map(|environment| environment.credential_realization.clone()))
    }

    /// Read registered ownership with the selected process fallback for flat protocols.
    pub fn workspace(&self, session: &str, fallback: &str) -> Result<String, RealizationError> {
        Ok(self
            .registered_workspace(session)?
            .unwrap_or_else(|| fallback.to_owned()))
    }

    /// The Session's current frozen inputs, taken out of the lock as one
    /// value. An unknown Session reads as the empty projection.
    pub fn frozen(&self, session: &str) -> Result<Arc<FrozenSessionInputs>, RealizationError> {
        Ok(self
            .modify_session(session, |installed| installed.inputs.clone())?
            .unwrap_or_default())
    }

    /// Read only the realization layer of one installed Session.
    /// The recorded end of the Worker incarnation a process-bound source ran
    /// in, as the Coordinator projected it, for exactly this handle (its
    /// frozen effect fence must name that incarnation). `None` is unrecorded:
    /// no projection, another handle, or an absent Session.
    pub fn recorded_source_end(
        &self,
        session: &str,
        handle: &awaken_provisioning_contract::SandboxHandle,
    ) -> Result<Option<awaken_session_execution_contract::RecordedProcessEnd>, RealizationError>
    {
        Ok(self
            .modify_session(session, |installed| {
                installed
                    .inputs
                    .bound_source_end
                    .as_ref()
                    .and_then(|end| end.end_for(handle))
            })?
            .flatten())
    }

    pub fn read_realization<R>(
        &self,
        session: &str,
        f: impl FnOnce(&SessionRealization) -> R,
    ) -> Result<Option<R>, RealizationError> {
        self.modify_session(session, |installed| f(installed.realization))
    }

    /// Change only the realization layer of an installed Session; an absent
    /// Session lost its realization.
    pub fn update_realization<R>(
        &self,
        session: &str,
        f: impl FnOnce(&mut SessionRealization) -> R,
    ) -> Result<R, RealizationError> {
        self.update_session(session, |installed| f(installed.realization))
    }

    /// Change only the realization layer of an existing installed Session.
    pub fn modify_realization<R>(
        &self,
        session: &str,
        f: impl FnOnce(&mut SessionRealization) -> R,
    ) -> Result<Option<R>, RealizationError> {
        self.modify_session(session, |installed| f(installed.realization))
    }

    /// Drop the Session's run context; see [`SessionRunQuery::drop_context`].
    /// An absent Session has no context to drop.
    pub fn drop_run_context(&self, session: &str) -> Result<(), RealizationError> {
        self.modify_session(session, |installed| installed.run.drop_context())?;
        Ok(())
    }

    /// Terminal disposal ends the run context and the Environment's Resource
    /// reconciliation together, under one lock. A Session already retired has
    /// nothing to end, and terminal cleanup never reinstalls it.
    pub fn end_terminal_disposal(&self, session: &str) -> Result<(), RealizationError> {
        self.modify_session(session, |installed| {
            installed.run.drop_context();
            installed.realization.set_resource_reconciliation(
                crate::staged_resources::EnvironmentResourceReconciliation::None,
            );
        })?;
        Ok(())
    }

    /// See [`SessionRunQuery::enter_session_dispatch`].
    pub fn enter_session_dispatch(&self, session: &str) -> Result<(), RealizationError> {
        self.update_session(session, |installed| installed.run.enter_session_dispatch())
    }

    /// Record the phase driver that holds this installed Session's permit,
    /// with its own claim (`None` for a Run-free preparation), until the
    /// returned scope drops. Raw dispatch-cache writes during the drive use
    /// only that claim (see [`SessionRealizationAccess::driving_dispatch_claim`]).
    pub fn enter_realization_driver(
        &self,
        permit: &awaken_session_execution_contract::SessionRealizationPermit,
        claim: Option<&awaken_worker_contract::RunClaim>,
    ) -> Result<RealizationDriverScope, RealizationError> {
        let session = permit.session_id().as_str();
        let driver = crate::realization_state::RealizationDriver::for_claim(claim);
        let (phase, replaced) = self
            .modify_session(session, |installed| {
                installed.realization_permit_matches(permit).then(|| {
                    (
                        installed.realization.execution().phase.clone(),
                        installed.realization.replace_driver(Some(driver)),
                    )
                })
            })?
            .flatten()
            .ok_or_else(|| {
                RealizationError::authority_lost(
                    crate::realization_error::AuthorityLoss::PermitStale,
                    "driver entry requires this installed Session's held phase permit",
                )
            })?;
        Ok(RealizationDriverScope {
            realizations: self.clone(),
            session: session.to_owned(),
            phase,
            replaced,
        })
    }

    /// See [`SessionRealizationAccess::driving_dispatch_claim`].
    pub fn driving_dispatch_claim(
        &self,
        session: &str,
    ) -> Result<Option<awaken_worker_contract::RunClaim>, RealizationError> {
        Ok(self
            .modify_session(session, |access| access.driving_dispatch_claim().cloned())?
            .flatten())
    }

    /// The durable dispatch claim the Session currently serves.
    pub fn dispatch_claim(
        &self,
        session: &str,
    ) -> Result<Option<awaken_worker_contract::RunClaim>, RealizationError> {
        Ok(self
            .modify_session(session, |access| access.run.dispatch_claim().cloned())?
            .flatten())
    }
}

/// The per-Session lock hierarchy, in the only order it may be acquired:
/// `realization` (the realization permit) -> `lifecycle` -> `resource_projection`.
/// A caller may acquire any suffix of that order but never reverse it. Each
/// lock is held through a guard; a function that requires a lock is named
/// `*_under_lifecycle` / `*_under_resource_projection` and takes the matching
/// held token, which only its guard can lend, so holding the lock is a checked
/// precondition rather than a comment.
#[derive(Debug)]
pub struct LifecycleGuard {
    session: String,
    _guard: tokio::sync::OwnedMutexGuard<()>,
}

impl LifecycleGuard {
    fn new(session: &str, guard: tokio::sync::OwnedMutexGuard<()>) -> Self {
        Self {
            session: session.to_owned(),
            _guard: guard,
        }
    }

    /// Lend the proof that this Session's `lifecycle` lock is held.
    pub fn held(&self) -> LifecycleHeld<'_> {
        LifecycleHeld {
            session: &self.session,
        }
    }
}

/// Proof that the caller holds one Session's `lifecycle` lock; only a
/// [`LifecycleGuard`] lends it, and it cannot outlive the guard.
#[derive(Clone, Copy)]
pub struct LifecycleHeld<'a> {
    session: &'a str,
}

impl LifecycleHeld<'_> {
    /// The Session whose lock is held.
    pub fn session(&self) -> &str {
        self.session
    }
}

/// One Session's held `resource_projection` lock: the innermost of the
/// hierarchy, so it may be taken under `lifecycle` or alone.
#[derive(Debug)]
pub struct ResourceProjectionGuard {
    session: String,
    _guard: tokio::sync::OwnedMutexGuard<()>,
}

impl ResourceProjectionGuard {
    fn new(session: &str, guard: tokio::sync::OwnedMutexGuard<()>) -> Self {
        Self {
            session: session.to_owned(),
            _guard: guard,
        }
    }

    /// Lend the proof that this Session's `resource_projection` lock is held.
    pub fn held(&self) -> ResourceProjectionHeld<'_> {
        ResourceProjectionHeld {
            session: &self.session,
        }
    }
}

/// Proof that the caller holds one Session's `resource_projection` lock.
#[derive(Clone, Copy)]
pub struct ResourceProjectionHeld<'a> {
    session: &'a str,
}

impl ResourceProjectionHeld<'_> {
    /// The Session whose lock is held.
    pub fn session(&self) -> &str {
        self.session
    }
}

#[cfg(test)]
mod tests;
