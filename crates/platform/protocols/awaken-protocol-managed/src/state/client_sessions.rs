// @formal surface requirement=session.lifecycle.session_state
// @formal reason: Thin Session creation adapter for Awaken-native client-token issuance; it lowers
// @formal reason: into the sole SessionApplication::create_requested_session and replay authority
// @formal reason: without creating a second Session owner.
//! Awaken-native client Session creation with optional Environment inheritance.

use std::collections::BTreeMap;

use super::sessions::{ManagedCreateProtocol, session_from_persisted_root};
use super::{ManagedState, SessionRecord, StateError};
use crate::types::Session;
use awaken_runtime_contract::runs::RunError;

/// Minimal Awaken-native Session creation input for `POST /v1/awaken/client-tokens`.
///
/// Leaving `environment_id` as `None` inherits the published Agent's pinned
/// Environment (or the platform default when the Agent binds none), so callers
/// never need to know internal Environment ids.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClientSessionCreate {
    pub agent_id: String,
    pub agent_version: Option<u64>,
    pub environment_id: Option<String>,
    pub title: Option<String>,
    pub metadata: BTreeMap<String, String>,
}

fn client_session_id_from_idempotency(owner_scope: &str, idempotency_key: &str) -> String {
    format!(
        "sesn_{}",
        awaken_agent_contract::stable_fingerprint(&(
            "awaken-client-token-session-create-idempotency",
            owner_scope,
            idempotency_key,
        ))
    )
}

fn client_request_fingerprint(request: &ClientSessionCreate) -> String {
    awaken_agent_contract::stable_fingerprint(&(
        "awaken-client-session-v1",
        &request.agent_id,
        request.agent_version,
        &request.environment_id,
        &request.title,
        &request.metadata,
    ))
}

/// Create one canonical Managed Session for an Awaken client-token request,
/// reusing the single `SessionApplication::create_requested_session` path
/// and optional owner-scoped idempotency replay.
pub async fn create_client_session(
    state: &ManagedState,
    owner_scope: &str,
    request: ClientSessionCreate,
    idempotency_key: Option<&str>,
) -> Result<Session, StateError> {
    if request.agent_id.trim().is_empty() {
        return Err(StateError::Run(RunError::bad_request(
            "create_session.agent.id must not be empty",
        )));
    }
    if request
        .environment_id
        .as_deref()
        .is_some_and(|id| id.trim().is_empty())
    {
        return Err(StateError::Run(RunError::bad_request(
            "create_session.environment_id must not be empty",
        )));
    }
    let (explicit_id, idempotency) = if let Some(key) = idempotency_key {
        let session_id = match &state.private_binding {
            Some(binding) => format!(
                "sesn_{}",
                awaken_agent_contract::stable_fingerprint(&(
                    "awaken-client-token-private-session-create-idempotency",
                    binding,
                    key,
                ))
            ),
            None => client_session_id_from_idempotency(owner_scope, key),
        };
        let record = awaken_session_application::SessionCreateReceipt::ClientRequest
            .record(&session_id, client_request_fingerprint(&request));
        let replay = match &state.private_binding {
            Some(binding) => {
                state
                    .roles
                    .creation
                    .replay_private_session_create(
                        binding,
                        &awaken_session_types::SessionId::from(&session_id),
                        &record,
                    )
                    .await
            }
            None => {
                state
                    .roles
                    .creation
                    .replay_session_create(
                        owner_scope,
                        &awaken_session_types::SessionId::from(&session_id),
                        &record,
                    )
                    .await
            }
        }
        .map_err(ManagedState::map_create_replay_error)?;
        if replay.is_some() {
            return state.project_replayed_session(&session_id).await;
        }
        (Some(session_id), Some(record))
    } else {
        (None, None)
    };

    let create_request = awaken_session_application::SessionCreateRequest {
        owner_scope: owner_scope.to_owned(),
        explicit_id,
        idempotency,
        agent_id: request.agent_id,
        agent_version: request.agent_version,
        model_override: None,
        system_override: None,
        tools_override: None,
        skills_override: None,
        mcp_override: None,
        environment_id: request.environment_id,
        inputs: Vec::new(),
        vault_ids: Vec::new(),
        title: request.title,
        metadata: request.metadata,
        context_seed: None,
        budget: None,
    };
    let protocol = ManagedCreateProtocol {
        state,
        model_override: None,
        initial_events: &[],
    };
    let persisted = match &state.private_binding {
        Some(binding) => {
            Box::pin(state.roles.creation.create_requested_private_session(
                binding.clone(),
                create_request,
                &protocol,
            ))
            .await
        }
        None => {
            Box::pin(
                state
                    .roles
                    .creation
                    .create_requested_session(create_request, &protocol),
            )
            .await
        }
    }
    .map_err(ManagedState::map_create_request_error)?;

    let id = persisted.session_id.to_string();
    let baseline = persisted.frozen_baseline().ok_or_else(|| {
        StateError::Run(RunError::internal(
            "created Session root has no frozen baseline",
        ))
    })?;
    let agent_id = baseline.agent_id.clone();
    let configuration = awaken_session_contract::SessionUpdateHistory::agent_configuration(
        &persisted,
    )
    .ok_or_else(|| {
        StateError::Run(RunError::internal(
            "fresh Session has no accepted Agent configuration",
        ))
    })?;
    let session = session_from_persisted_root(&persisted, baseline, &configuration)?;
    let record = SessionRecord::new(
        owner_scope.to_owned(),
        agent_id,
        session,
        &persisted,
        Vec::new(),
    );
    let session = record.session_projection();
    {
        let mut sessions = state.sessions.lock()?;
        sessions.insert(id.clone(), record);
        super::managed_state::evict_disposable_sessions(
            &mut sessions,
            &state.live,
            Some(id.as_str()),
        );
    }
    Ok(session)
}
