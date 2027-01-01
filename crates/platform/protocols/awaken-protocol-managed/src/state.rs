//! Adapter state: the session store, id minting, and the `SessionRuns` port.
//!
//! The adapter drives one runtime seam and owns no kernel construction. The
//! server implements [`SessionRuns`] over the runtime; tests implement it with
//! a fake. Public ids (`sesn_*`, `evt_*`) are minted here; tool-use ids are stable
//! Thread/source-qualified encodings that a user reply can safely echo and the
//! command boundary can reverse to the Runtime's batch-local call id.

use std::sync::Arc;

use tokio::sync::broadcast;

use awaken_agent_contract::agent::content::ContentBlock;
use awaken_agent_contract::page::paginate_by_id;

use crate::project::{
    self, ProjectedEvent, decode_managed_tool_event_id, managed_tool_event_id,
    project_messages_with_mcp_ids,
};
use crate::types::{
    ConfirmResult, Event, InboundEvent, ListEventsResponse, ModelConfig, ModelOverride,
    OutboundKind, OutcomeRubric, SendEventsRequest, SendEventsResponse, Session, SessionAgent,
    SessionCreateParams, SessionError, SessionStats, SessionStatus, SessionThread,
    SessionThreadAgent, SessionThreadStatus, StopReason, Usage,
};
use awaken_session_contract::PersistedSession;
#[cfg(test)]
use awaken_session_contract::SessionDisposition;
#[cfg(test)]
use awaken_session_contract::SessionRepository;
#[cfg(test)]
use awaken_session_contract::{ManagedLifecycleFact, SessionExecutionState};

mod application;
pub(crate) use application::agent_mcp_candidate;
mod client_sessions;
pub use client_sessions::{
    ClientSessionCreate, ClientSessionTraceWindow, archive_client_session,
    confirm_client_session_tool, create_client_session, get_client_session,
    get_client_session_trace_window, list_client_sessions_page, update_client_session,
};
mod constants;
mod deployment_sessions;
mod error;
mod events;
pub use events::SessionEventSubscription;
pub(crate) use events::{
    CommittedEventDelivery, ProjectionObservationDecision, StreamReplay,
    managed_assistant_event_id, preview_was_closed,
};
mod helpers;
mod managed_state;
mod private_request;
pub(crate) use private_request::authorize_session;
pub use private_request::{
    AdmittedPrivateSessionRequest, ManagedRequestState, admitted_private_session_view,
};
mod realization;
mod rehydration;
mod resource;
mod resources;
mod session_create_idempotency;
pub use session_create_idempotency::managed_session_id_from_idempotency;
mod session_mcp_projection;
mod session_record;
mod session_service;
mod session_update;
mod sse_refresh;
pub(crate) use sse_refresh::SessionSseRefresh;
mod sessions;
pub(crate) use sessions::list_sessions_page_durable;
#[cfg(test)]
pub(crate) mod test_support;
mod threads;
pub(crate) use threads::{internal_thread_id, public_thread_id};
mod work_dispatch;
pub(crate) mod work_session_access;

pub use error::StateError;
pub use managed_state::ManagedState;
pub(crate) use managed_state::SessionApplicationRoles;

use awaken_runtime_contract::runs::RunError;
#[cfg(test)]
use awaken_runtime_contract::runs::StepOutcome;
use awaken_session_configuration_contract::AgentCapabilities;
use awaken_session_contract::SessionUsage;
use awaken_session_execution_contract::CommittedOutcomeProjection;
#[cfg(test)]
use awaken_session_execution_contract::SessionRuns;
#[cfg(test)]
use awaken_session_execution_contract::{OutcomeDrive, OutcomeFailure, OutcomeReport};
pub use constants::COMMITTED_PREFIX_READ_CONFLICT;
pub(crate) use constants::LEGACY_UNRECORDED_AT;
pub(crate) use helpers::{
    durable_inbound_event_id, is_transient_event_id, rubric_text, session_thread_usage_value,
    session_usage_value,
};
pub(crate) use resource::{resolved_resource_dto, resource_binding_id};
use session_record::{
    ProjectionPublishDecision, RootTimeEvidence, SessionRecord, ThreadTimeEvidence,
    decide_projection_publish,
};
pub(crate) use session_record::{
    RootTimeEvidence as SessionRootTimeEvidence, ThreadTimeEvidence as SessionThreadTimeEvidence,
};

#[cfg(test)]
mod tests;

pub(crate) use resources::observe_resource_manifest;
