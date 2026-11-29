// @formal surface requirement=worker.remote_execution.remote_protocol
// @formal reason: The exact Session publication is a read-only input to the existing claim-bound recovery; this observation grants no realization or physical execution authority.
//! Read the canonical publication for a predecessor's accepted remote operation.

use super::SessionQueries;
use crate::SessionRootReads as _;
use awaken_session_execution_contract::SessionRealizationControlFailure;

impl SessionQueries {
    /// Observe the managed Session's exact root before either planning a
    /// realization or comparing the already-frozen outbound publication.
    pub(crate) async fn load_realization_root(
        &self,
        session_id: &awaken_session_types::SessionId,
    ) -> Result<(String, awaken_session_contract::PersistedSession), SessionRealizationControlFailure>
    {
        use tracing::Instrument as _;
        let owner_scope = self
            .owner(session_id)
            .instrument(tracing::info_span!("session.realization.owner_lookup"))
            .await
            .map_err(SessionRealizationControlFailure::from)?;
        let session = self
            .session(session_id)
            .instrument(tracing::info_span!("session.realization.root_load"))
            .await
            .map_err(crate::SessionMutationError::from)?;
        Ok((owner_scope, session))
    }

    pub(crate) async fn observe_remote_reattachment(
        &self,
        session_id: &awaken_session_types::SessionId,
        work: Option<&awaken_session_application_contract::SessionWorkAuthorityReceipt>,
        activation: &awaken_runtime_contract::RunActivation,
        workspace: Option<&str>,
    ) -> Result<bool, SessionRealizationControlFailure> {
        let (owner_scope, session) = self.load_realization_root(session_id).await?;
        if session.is_terminal()
            || workspace.is_some_and(|workspace| workspace != owner_scope)
            || !matches!(
                session.environment,
                awaken_session_contract::SessionEnvironmentState::Unmaterialized
            )
            || !session
                .environment_materialization()
                .is_some_and(awaken_session_contract::SessionEnvironmentMaterialization::is_empty)
            || !session.mcp.attachments.is_empty()
        {
            return Ok(false);
        }
        let (active_revision, active_resources) = session.resources.active_generation();
        let (desired_revision, desired_resources) = session.resources.desired_generation();
        if active_revision != desired_revision
            || active_resources != &Default::default()
            || desired_resources != &Default::default()
        {
            return Ok(false);
        }
        // The read-only query uses the frozen pin and the existing executable
        // catalog. It does not retain resources, refresh credentials, or begin
        // a realization while the predecessor's attempt is occupied.
        let projection = self
            .frozen_session_projection(owner_scope, &session, false)
            .await
            .map_err(|error| SessionRealizationControlFailure::Unavailable(error.to_string()))?;
        let environment = &projection.baseline.environment;
        if work.is_some_and(|work| {
            !work.binds_realization(
                session_id.as_str(),
                work.worker_owner(),
                environment.self_hosted,
                &environment.environment_id,
            )
        }) {
            return Ok(false);
        }
        Ok(projection.agent_publication.is_some_and(|publication| {
            same_remote_reattachment_publication(&publication, activation)
        }))
    }
}

/// Session tool/admission projection can rehash the Run's execution clone.
/// Publication provenance and the exact selected remote candidate are invariant.
fn same_remote_reattachment_publication(
    publication: &awaken_runtime_contract::ExecutableAgentSnapshot,
    activation: &awaken_runtime_contract::RunActivation,
) -> bool {
    let snapshot = &activation.snapshot;
    let candidate = &snapshot.resolved_spec.model_binding;
    publication.id == snapshot.id
        && publication.root_agent_id == snapshot.root_agent_id
        && publication.metadata.source == snapshot.metadata.source
        && publication.metadata.publication_version == snapshot.metadata.publication_version
        && publication.metadata.resolution == snapshot.metadata.resolution
        && (!publication.metadata.is_legacy_default()
            || publication.fingerprint == snapshot.fingerprint)
        && !awaken_session_execution_contract::requires_local_environment(
            &publication.resolved_spec,
        )
        && publication
            .resolved_spec
            .execution_candidates(activation.model_ref_override.as_deref())
            .contains(&candidate)
}

#[cfg(test)]
mod remote_reattachment_publication_tests {
    use super::same_remote_reattachment_publication;
    use awaken_runtime_contract::{ExecutableAgentSnapshot, ModelBinding, RunActivation};

    #[test]
    fn remote_reattachment_uses_frozen_publication_provenance_and_candidate() {
        // R1 same origin and exact candidate + a derived fingerprint: accept.
        // R2–R4 same remote endpoint + foreign id, source, or version: refuse.
        // R5 legacy without provenance: only an exact fingerprint is admissible.
        let legacy = ExecutableAgentSnapshot::builder("agent")
            .model(
                ModelBinding::parse("remote", "a2a", "a2a:http://localhost:8000")
                    .expect("valid remote fixture binding"),
            )
            .build();
        let mut publication = legacy.clone();
        publication.metadata.source.agent_id = publication.root_agent_id.clone();
        publication.metadata.source.revision = 1;
        publication.metadata.publication_version.0 = "version-1".into();
        let mut activation = RunActivation::new(
            awaken_agent_contract::RunId("run".into()),
            awaken_agent_contract::ThreadId("thread".into()),
            publication.clone(),
            Vec::new(),
        );
        activation.snapshot.fingerprint.0 = "derived-run-projection".into();
        assert!(
            same_remote_reattachment_publication(&publication, &activation),
            "R1"
        );
        for (rule, mutation) in [("R2", 0), ("R3", 1), ("R4", 2)] {
            let mut other = activation.clone();
            match mutation {
                0 => other.snapshot.id.0.push('2'),
                1 => other.snapshot.metadata.source.revision += 1,
                _ => other.snapshot.metadata.publication_version.0.push('2'),
            }
            assert!(
                !same_remote_reattachment_publication(&publication, &other),
                "{rule}"
            );
        }
        activation.snapshot = legacy.clone();
        assert!(
            same_remote_reattachment_publication(&legacy, &activation),
            "R5 exact"
        );
        activation.snapshot.fingerprint.0.push('2');
        assert!(
            !same_remote_reattachment_publication(&legacy, &activation),
            "R5 foreign"
        );
    }
}
