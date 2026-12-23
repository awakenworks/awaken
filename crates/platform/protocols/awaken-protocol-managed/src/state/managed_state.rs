// @formal surface exclude=projection_state_holder
// @formal owner crates/platform/protocols/awaken-protocol-managed/src/state/rehydration.rs
// @formal reason: Declares disposable in-memory wire projection fields only; it implements no locking
// @formal reason: protocol or canonical Session transition.
//! Wire projection state for the Managed protocol adapter.

use std::collections::HashMap;
use std::sync::Arc;

use awaken_sync::{InvariantLock, LeafLock};
use tokio::sync::broadcast;

use awaken_session_application::{
    DeploymentSessionEnvironment, ProfiledSessionCommands, ProfiledSessionReplies,
    SessionApplication, SessionCreation, SessionCredentialCommands, SessionEventBatches,
    SessionObservation, SessionProjectionReads, SessionResourceCommands, SessionRootReads,
    SessionTermination, SessionUpdates,
};
use awaken_time::WallClock;

use crate::types::Event;

use super::SessionRecord;

/// The Session application roles this adapter calls, each held as its own
/// port. Product composition hands over the one canonical application and the
/// adapter keeps only these narrowed views of it.
#[derive(Clone)]
pub(crate) struct SessionApplicationRoles {
    pub(crate) creation: Arc<dyn SessionCreation>,
    pub(crate) credentials: Arc<dyn SessionCredentialCommands>,
    pub(crate) roots: Arc<dyn SessionRootReads>,
    pub(crate) projection: Arc<dyn SessionProjectionReads>,
    pub(crate) events: Arc<dyn SessionEventBatches>,
    pub(crate) profiled: Arc<dyn ProfiledSessionCommands>,
    pub(crate) profiled_replies: Arc<dyn ProfiledSessionReplies>,
    pub(crate) termination: Arc<dyn SessionTermination>,
    pub(crate) updates: Arc<dyn SessionUpdates>,
    pub(crate) resources: Arc<dyn SessionResourceCommands>,
    pub(crate) observation: Arc<dyn SessionObservation>,
    pub(crate) deployments: Arc<dyn DeploymentSessionEnvironment>,
    /// The application's injected clock, so wire observations share its time line.
    pub(crate) clock: Arc<dyn WallClock>,
}

impl SessionApplicationRoles {
    pub(super) fn of(application: &Arc<SessionApplication>) -> Self {
        Self {
            creation: application.creation_commands(),
            credentials: application.credentials(),
            roots: application.queries(),
            projection: application.queries(),
            events: application.event_batches(),
            profiled: application.run_admissions(),
            profiled_replies: application.coordination(),
            termination: application.termination_commands(),
            updates: application.update_commands(),
            resources: application.resource_manifests(),
            observation: application.observations(),
            deployments: application.creation_commands(),
            clock: application.clock(),
        }
    }
}

/// Disposable Managed wire projections over the canonical Session application.
#[derive(Clone)]
pub struct ManagedState {
    pub(crate) roles: SessionApplicationRoles,
    /// Selected only by trusted composition for one currently admitted request.
    pub(crate) private_binding: Option<awaken_session_contract::SessionPrivateBinding>,
    pub(crate) agent_definition_presentation:
        crate::event_presentation::AgentDefinitionPresentation,
    /// The fixture composition's own application, kept so tests can drive it
    /// directly and builders can finish configuring it before it is shared.
    #[cfg(any(test, feature = "test-support"))]
    pub(super) application: Arc<SessionApplication>,
    /// Disposable record→wire projection; durable truth lives in the application repository.
    pub(super) sessions: Arc<InvariantLock<HashMap<String, SessionRecord>>>,
    pub(crate) sse_refreshes: super::sse_refresh::SseRefreshes,
    /// Per-Session committed wire-event channels. Runtime live observations use
    /// the ThreadEventHub subscription and never enter this map.
    pub(super) live: Arc<LeafLock<HashMap<String, broadcast::Sender<Event>>>>,
    /// Current Workspace geography policy. Hosted composition supplies this
    /// authority; self-managed mode leaves it absent and retains local policy.
    pub(super) inference_geo_policy: Option<Arc<dyn crate::ManagedInferenceGeoPolicy>>,
    /// The Host's content-capture ceiling and policy sources, so the
    /// Session's `content_capture` projection reports the decision its Runs
    /// make (ADR-0050 D8).
    pub(crate) capture_policy: awaken_data_governance_contract::CapturePolicy,
    /// Whether every published refresh is checked against a cold rebuild of
    /// the same committed prefix. Only a test that counts source reads turns
    /// it off, because the check reads the prefix a second time.
    #[cfg(test)]
    pub(super) warm_cold_oracle: Arc<std::sync::atomic::AtomicBool>,
    /// One-shot test observation after the complete cold cache entry is visible.
    #[cfg(test)]
    pub(super) cold_publication_pause:
        Arc<std::sync::Mutex<Option<super::rehydration::ColdPublicationPause>>>,
}

/// Maximum number of disposable wire `SessionRecord` projections retained in
/// `ManagedState.sessions`. Durable truth always lives in the application
/// repository and cold reads transparently rehydrate evicted sessions.
pub(super) const MAX_CACHED_MANAGED_SESSIONS: usize = 256;

/// Pure eviction selector over cached disposable session metadata: prefers
/// oldest `Terminated` sessions before `Idle`, and never selects `Running`,
/// `Rescheduling`, `protect_id`, or any session with active SSE subscribers.
fn select_disposable_session_victims<'a>(
    entries: impl IntoIterator<Item = (&'a str, crate::types::SessionStatus, u64)>,
    live: &HashMap<String, broadcast::Sender<Event>>,
    protect_id: Option<&str>,
    total_len: usize,
    limit: usize,
) -> Vec<String> {
    if total_len <= limit {
        return Vec::new();
    }
    let excess = total_len - limit;
    let mut candidates: Vec<(u8, u64, String)> = entries
        .into_iter()
        .filter(|(id, _, _)| protect_id != Some(*id))
        .filter(|(id, _, _)| {
            live.get(*id)
                .is_none_or(|sender| sender.receiver_count() == 0)
        })
        .filter_map(|(id, status, recency)| {
            let priority = match status {
                crate::types::SessionStatus::Terminated => 0,
                crate::types::SessionStatus::Idle => 1,
                crate::types::SessionStatus::Running
                | crate::types::SessionStatus::Rescheduling => return None,
            };
            Some((priority, recency, id.to_owned()))
        })
        .collect();
    candidates.sort_by(|a, b| a.0.cmp(&b.0).then(a.1.cmp(&b.1)).then(a.2.cmp(&b.2)));
    candidates
        .into_iter()
        .take(excess)
        .map(|(_, _, id)| id)
        .collect()
}

/// Evict disposable cached `SessionRecord` entries above
/// `MAX_CACHED_MANAGED_SESSIONS`, preferring terminated sessions first and
/// never evicting `protect_id` or sessions with active SSE subscribers in
/// `live`.
///
/// Lock ordering: caller holds `sessions`, then acquires `live` (`LeafLock`),
/// matching `delete_session` and `broadcast_committed_delta`.
pub(super) fn evict_disposable_sessions(
    sessions: &mut HashMap<String, SessionRecord>,
    live: &awaken_sync::LeafLock<HashMap<String, broadcast::Sender<Event>>>,
    protect_id: Option<&str>,
) {
    if sessions.len() <= MAX_CACHED_MANAGED_SESSIONS {
        return;
    }
    let victims = {
        let live_guard = live.lock();
        select_disposable_session_victims(
            sessions.iter().map(|(id, record)| {
                let recency = record
                    .root_time
                    .updated_at_unix_ms
                    .or(record.root_time.created_at_unix_ms)
                    .unwrap_or(0);
                (id.as_str(), record.session.status, recency)
            }),
            &live_guard,
            protect_id,
            sessions.len(),
            MAX_CACHED_MANAGED_SESSIONS,
        )
    };
    for id in victims {
        sessions.remove(&id);
    }
}

impl ManagedState {
    pub(super) async fn authorize_inference_geo(
        &self,
        workspace_id: &str,
        inference_geo: Option<crate::types::ModelInferenceGeo>,
        checkpoint: crate::InferenceGeoCheckpoint,
    ) -> Result<(), super::StateError> {
        let Some(policy) = &self.inference_geo_policy else {
            return Ok(());
        };
        policy
            .authorize(workspace_id, inference_geo, checkpoint)
            .await
            .map_err(|error| match error {
                crate::InferenceGeoPolicyError::Denied { .. } => super::StateError::Run(
                    awaken_runtime_contract::runs::RunError::bad_request(error.to_string()),
                ),
                crate::InferenceGeoPolicyError::Unavailable(_) => super::StateError::Run(
                    awaken_runtime_contract::runs::RunError::unavailable(error.to_string()),
                ),
            })
    }
}

#[cfg(test)]
mod eviction_tests {
    use super::*;
    use crate::types::SessionStatus;

    #[test]
    fn evict_prefers_terminated_before_idle_and_protects_running_live_and_current() {
        let entries = [
            ("term-old", SessionStatus::Terminated, 10),
            ("term-live", SessionStatus::Terminated, 20),
            ("idle-old", SessionStatus::Idle, 30),
            ("running", SessionStatus::Running, 5),
            ("rescheduling", SessionStatus::Rescheduling, 6),
            ("protected", SessionStatus::Terminated, 1),
        ];

        // Hold an active SSE subscriber on `term-live` so it must NOT be evicted.
        let mut live = HashMap::new();
        let (tx, _rx) = broadcast::channel(8);
        live.insert("term-live".to_owned(), tx);

        let victims = select_disposable_session_victims(entries, &live, Some("protected"), 6, 4);
        assert_eq!(victims, vec!["term-old".to_owned(), "idle-old".to_owned()]);
    }

    #[test]
    fn evict_allows_eviction_after_last_sse_subscriber_drops() {
        let entries = [
            ("term-live", SessionStatus::Terminated, 20),
            ("running", SessionStatus::Running, 5),
        ];
        let mut live = HashMap::new();
        let (tx, rx) = broadcast::channel(8);
        live.insert("term-live".to_owned(), tx);
        assert!(select_disposable_session_victims(entries, &live, None, 2, 1).is_empty());

        drop(rx);
        assert_eq!(
            select_disposable_session_victims(entries, &live, None, 2, 1),
            vec!["term-live".to_owned()]
        );
    }
}
