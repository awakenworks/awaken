// @formal surface requirement=session.lifecycle.session_state
// @formal reason: Thin Session creation adapter for Awaken-native client-token issuance; it lowers
// @formal reason: into the sole SessionApplication::create_requested_session and replay authority
// @formal reason: without creating a second Session owner.
//! Awaken-native client Session creation with optional Environment inheritance.

use std::collections::BTreeMap;

use super::sessions::{ManagedCreateProtocol, session_from_persisted_root};
use super::{ManagedState, SessionRecord, StateError};
use crate::types::resource::{ResourceAccess, ResourceInput};
use crate::types::{BudgetLimit, ConfirmResult, Event, InboundEvent, Session};
use awaken_runtime_contract::runs::RunError;

/// Awaken-native Session creation input shared by `POST /v1/awaken/client-tokens`
/// and `POST /v1/awaken/client-sessions`.
///
/// Leaving `environment_id` as `None` inherits the published Agent's pinned
/// Environment (or the platform default when the Agent binds none), so callers
/// never need to know internal Environment ids.
#[derive(Debug, Clone, Default)]
pub struct ClientSessionCreate {
    pub agent_id: String,
    pub agent_version: Option<u64>,
    pub environment_id: Option<String>,
    pub title: Option<String>,
    pub metadata: BTreeMap<String, String>,
    pub resources: Vec<ResourceInput>,
    pub vault_ids: Vec<String>,
    pub read_only: bool,
    pub budget: Option<BudgetLimit>,
    pub initial_events: Vec<InboundEvent>,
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
    let resource_fps: Vec<String> = request
        .resources
        .iter()
        .map(ResourceInput::idempotency_fingerprint)
        .collect();
    let initial_events_json: Vec<String> = request
        .initial_events
        .iter()
        .map(|ev| serde_json::to_string(ev).unwrap_or_default())
        .collect();
    awaken_agent_contract::stable_fingerprint(&(
        "awaken-client-session-v1",
        &request.agent_id,
        request.agent_version,
        &request.environment_id,
        &request.title,
        &request.metadata,
        resource_fps,
        &request.vault_ids,
        request.read_only,
        &request.budget,
        initial_events_json,
    ))
}

fn validate_client_metadata(metadata: &BTreeMap<String, String>) -> Result<(), StateError> {
    if metadata.len() > 16
        || metadata
            .iter()
            .any(|(key, value)| key.chars().count() > 64 || value.chars().count() > 512)
    {
        return Err(StateError::Run(RunError::bad_request(
            "metadata supports at most 16 pairs with 64-character keys and 512-character values",
        )));
    }
    Ok(())
}

/// Create one canonical Managed Session for an Awaken client-session or
/// client-token request, reusing the single `SessionApplication::create_requested_session`
/// path and optional owner-scoped idempotency replay.
pub async fn create_client_session(
    state: &ManagedState,
    owner_scope: &str,
    request: ClientSessionCreate,
    idempotency_key: Option<&str>,
) -> Result<Session, StateError> {
    if request.agent_id.trim().is_empty() {
        return Err(StateError::Run(RunError::bad_request(
            "agent.id must not be empty",
        )));
    }
    if request
        .environment_id
        .as_deref()
        .is_some_and(|id| id.trim().is_empty())
    {
        return Err(StateError::Run(RunError::bad_request(
            "environment_id must not be empty",
        )));
    }
    validate_client_metadata(&request.metadata)?;
    if request.initial_events.iter().any(|event| {
        !matches!(
            event,
            InboundEvent::UserMessage { .. } | InboundEvent::UserDefineOutcome { .. }
        )
    }) {
        return Err(StateError::Run(RunError::bad_request(
            "initial_events accepts only user.message and user.define_outcome",
        )));
    }
    if request.vault_ids.iter().any(|id| id.trim().is_empty()) {
        return Err(StateError::Run(RunError::bad_request(
            "vault_ids entries must not be empty",
        )));
    }
    if request.read_only {
        if !request.vault_ids.is_empty() {
            return Err(StateError::Run(RunError::bad_request(
                "read_only session cannot attach vault_ids",
            )));
        }
        for resource in &request.resources {
            if let ResourceInput::MemoryStore { access, .. } = resource
                && *access != Some(ResourceAccess::ReadOnly)
            {
                return Err(StateError::Run(RunError::bad_request(
                    "read_only session cannot mount a writable memory_store; set access to read_only",
                )));
            }
        }
    }
    if !request.vault_ids.is_empty()
        && let Some(vault_id) = state
            .roles
            .credentials
            .missing_vault(owner_scope, &request.vault_ids)
            .await
            .map_err(StateError::Run)?
    {
        return Err(StateError::VaultNotFound(vault_id));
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

    let (tools_override, skills_override, mcp_override) = if request.read_only {
        (
            Some(awaken_session_application::SessionToolsOverride {
                configuration: awaken_session_configuration_contract::SessionToolConfiguration {
                    toolsets: Vec::new(),
                    client_tools: Vec::new(),
                },
                clears_all: true,
            }),
            Some(Vec::new()),
            Some(Vec::new()),
        )
    } else {
        (None, None, None)
    };
    let inputs = request
        .resources
        .iter()
        .map(ResourceInput::to_input_request)
        .collect();
    let budget = request
        .budget
        .as_ref()
        .map(|limit| match limit.max_list_cost_minor() {
            Ok(minor) => awaken_session_application::SessionBudgetRequest::MaxListCostMinor(minor),
            Err(message) => awaken_session_application::SessionBudgetRequest::Invalid(message),
        });
    let create_request = awaken_session_application::SessionCreateRequest {
        owner_scope: owner_scope.to_owned(),
        explicit_id,
        idempotency,
        agent_id: request.agent_id,
        agent_version: request.agent_version,
        model_override: None,
        system_override: None,
        tools_override,
        skills_override,
        mcp_override,
        environment_id: request.environment_id,
        inputs,
        vault_ids: request.vault_ids,
        title: request.title,
        metadata: request.metadata,
        context_seed: None,
        budget,
    };
    let protocol = ManagedCreateProtocol {
        state,
        model_override: None,
        initial_events: &request.initial_events,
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

async fn ensure_owned_session(
    state: &ManagedState,
    owner_scope: &str,
    session_id: &str,
) -> Result<(), StateError> {
    let owner = state.resolve_owner(session_id).await?;
    if owner.as_deref() != Some(owner_scope) {
        return Err(StateError::NotFound);
    }
    Ok(())
}

/// Bounded diagnostic trace window for one owned Client Session.
#[derive(Debug)]
pub struct ClientSessionTraceWindow {
    pub session: Session,
    pub events: Vec<Event>,
    pub truncated: bool,
    pub next_page: Option<String>,
}

/// List one bounded page of durable Sessions belonging to `owner_scope` through
/// the canonical [`awaken_session_contract::SessionPageQuery`] /
/// `SessionRepositoryReads::list_page` pushdown path.
pub async fn list_client_sessions_page(
    state: &ManagedState,
    owner_scope: &str,
    query: &awaken_session_contract::SessionPageQuery,
) -> Result<(Vec<Session>, bool), StateError> {
    let (items, _has_prev, has_next) =
        super::sessions::list_sessions_page_durable(state, owner_scope, query).await?;
    Ok((
        items.into_iter().map(|(session, _)| session).collect(),
        has_next,
    ))
}

/// Load one owned Session projection in O(1) without scanning historical events.
pub async fn get_client_session(
    state: &ManagedState,
    owner_scope: &str,
    session_id: &str,
) -> Result<Session, StateError> {
    ensure_owned_session(state, owner_scope, session_id).await?;
    state.ensure_session(session_id).await?;
    state.refresh_committed_projection(session_id).await?;
    state.get_session(session_id)
}

/// Load one owned Session and a bounded diagnostic window of committed events.
///
/// Callers needing full historical event traversal should paginate the
/// authoritative `GET /v1/sessions/{id}/events` endpoint instead.
pub async fn get_client_session_trace_window(
    state: &ManagedState,
    owner_scope: &str,
    session_id: &str,
    limit: usize,
) -> Result<ClientSessionTraceWindow, StateError> {
    ensure_owned_session(state, owner_scope, session_id).await?;
    state.ensure_session(session_id).await?;
    state.refresh_committed_projection(session_id).await?;
    let session = state.get_session(session_id)?;
    let bounded_limit = limit.clamp(1, 500);
    let page = state.list_events(session_id, None, Some(bounded_limit), false)?;
    let next_page = page.next_page.filter(|next| !next.is_empty());
    let truncated = next_page.is_some();
    Ok(ClientSessionTraceWindow {
        session,
        events: page.data,
        truncated,
        next_page,
    })
}

/// Patch `title` and/or `metadata` keys on an owned Session through the canonical
/// `SessionUpdateCommand` authority.
pub async fn update_client_session(
    state: &ManagedState,
    owner_scope: &str,
    session_id: &str,
    title: Option<Option<String>>,
    metadata_patch: Option<BTreeMap<String, Option<String>>>,
    idempotency_key: Option<String>,
) -> Result<Session, StateError> {
    ensure_owned_session(state, owner_scope, session_id).await?;
    state.ensure_session(session_id).await?;
    if let Some(patch) = &metadata_patch {
        for (key, value) in patch {
            if key.chars().count() > 64 || value.as_deref().is_some_and(|v| v.chars().count() > 512)
            {
                return Err(StateError::Run(RunError::bad_request(
                    "metadata keys must be <= 64 chars and values <= 512 chars",
                )));
            }
        }
    }
    let request_fingerprint = awaken_agent_contract::stable_fingerprint(&(
        "awaken-client-session-patch-v1",
        &title,
        &metadata_patch,
    ));
    let title_cmd = title.map(|value| match value {
        Some(value) => awaken_session_contract::SessionFieldUpdate::Replace(value),
        None => awaken_session_contract::SessionFieldUpdate::Clear,
    });
    let metadata_cmd = metadata_patch.map(awaken_session_application::SessionMetadataUpdate::Patch);
    let (session, _) = state
        .update_session(
            session_id,
            awaken_session_application::SessionUpdateCommand {
                title: title_cmd,
                metadata: metadata_cmd,
                budget: None,
                tools: None,
                mcp_update: None,
                idempotency_key,
                request_fingerprint,
                if_match: None,
            },
        )
        .await?;
    Ok(session)
}

/// Archive an owned Session via `ManagedState::archive_session`.
pub async fn archive_client_session(
    state: &ManagedState,
    owner_scope: &str,
    session_id: &str,
) -> Result<Session, StateError> {
    ensure_owned_session(state, owner_scope, session_id).await?;
    state.archive_session(session_id).await
}

/// Submit one `user.tool_confirmation` event on an owned Session.
pub async fn confirm_client_session_tool(
    state: &std::sync::Arc<ManagedState>,
    owner_scope: &str,
    session_id: &str,
    tool_use_id: String,
    result: ConfirmResult,
    deny_message: Option<String>,
) -> Result<Vec<Event>, StateError> {
    ensure_owned_session(state, owner_scope, session_id).await?;
    state.ensure_session(session_id).await?;
    let response = state
        .send_events(
            session_id,
            crate::types::SendEventsRequest {
                events: vec![InboundEvent::UserToolConfirmation {
                    tool_use_id,
                    result,
                    deny_message,
                }],
            },
        )
        .await?;
    Ok(response.data)
}
