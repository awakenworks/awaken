// @formal entrypoint dream.lifecycle_is_closed_exact_and_terminal_absorbing
// @formal entrypoint dream.public_terminal_requires_exact_session_and_artifact_cleanup_receipts
//! Neutral Coordinator Dream request and projection vocabulary.
//!
//! # Boundary
//!
//! Between the Dream application and its store (a separate aggregate and recovery protocol).
//!
//! Implemented by: `awaken-dream-application`, `awaken-session-store`.
//!
//! Called by: `awaken-config-service`, `awaken-coordinator`, `awaken-dream-application`,
//! `awaken-process-startup`, `awaken-protocol-awaken`, `awaken-protocol-managed`,
//! `awaken-session-store`, `awaken-store-conformance`.

use async_trait::async_trait;
use awaken_runtime_contract::agent_bindings::InferenceSpeed;
use awaken_session_types::{SessionContractErrorDetail, SessionId};
use serde::{Deserialize, Serialize};

/// Public authoring limits for the research-preview Dream API. The Managed
/// adapter, Awaken capability projection, and Console all consume this one
/// contract rather than copying model or validation lists.
pub const DREAM_MAX_INSTRUCTIONS_CHARS: usize = 4096;
pub const DREAM_MAX_SESSIONS: usize = 100;
/// Anthropic's built-in Dream model ids. Awaken also accepts the canonical
/// Managed model-reference syntax for connected third-party providers and
/// external runtimes; this list is an interoperability preset, not an allowlist.
pub const DREAM_SUPPORTED_MODELS: &[&str] = &[
    "claude-fable-5",
    "claude-opus-4-8",
    "claude-opus-4-7",
    "claude-sonnet-5",
    "claude-sonnet-4-6",
];

/// Typed durable Coordinator-owned Dream process. Execution usage deliberately
/// remains absent because the linked ordinary Session owns that fact.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct DreamProcessRecord {
    #[serde(alias = "id")]
    pub process_id: String,
    pub workspace_id: String,
    pub status: DreamStatus,
    pub source_memory_store_id: String,
    #[serde(default)]
    pub output_behavior: DreamOutputBehavior,
    pub session_ids: Vec<SessionId>,
    pub model: DreamModelConfig,
    pub request_guidance: Option<String>,
    pub agent_id: String,
    pub result_memory_store_id: Option<String>,
    pub session_id: Option<SessionId>,
    /// Files created by older Dream versions; retained for durable cleanup.
    #[serde(default)]
    pub transcript_file_ids: Vec<String>,
    #[serde(default)]
    pub cleanup_pending: bool,
    pub created_at: u64,
    pub ended_at: Option<u64>,
    pub archived_at: Option<u64>,
    pub error: Option<DreamProcessFailure>,
    #[serde(default)]
    pub policy_key: Option<(String, String)>,
}

#[derive(Deserialize)]
struct StoredDreamProcessRecord {
    #[serde(alias = "id")]
    process_id: String,
    workspace_id: String,
    status: DreamStatus,
    source_memory_store_id: String,
    #[serde(default)]
    output_behavior: DreamOutputBehavior,
    session_ids: Vec<SessionId>,
    model: DreamModelConfig,
    request_guidance: Option<String>,
    #[serde(default)]
    agent_id: Option<String>,
    #[serde(default)]
    agent_selection: Option<LegacyDreamAgentSelection>,
    result_memory_store_id: Option<String>,
    session_id: Option<SessionId>,
    #[serde(default)]
    transcript_file_ids: Vec<String>,
    #[serde(default)]
    cleanup_pending: bool,
    created_at: u64,
    ended_at: Option<u64>,
    archived_at: Option<u64>,
    error: Option<DreamProcessFailure>,
    #[serde(default)]
    policy_key: Option<(String, String)>,
}

#[derive(Deserialize)]
struct LegacyDreamAgentSelection {
    agent_id: String,
}

impl<'de> Deserialize<'de> for DreamProcessRecord {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        let stored = StoredDreamProcessRecord::deserialize(deserializer)?;
        let agent_id = stored
            .agent_id
            .or_else(|| stored.agent_selection.map(|legacy| legacy.agent_id))
            .ok_or_else(|| serde::de::Error::missing_field("agent_id"))?;
        Ok(Self {
            process_id: stored.process_id,
            workspace_id: stored.workspace_id,
            status: stored.status,
            source_memory_store_id: stored.source_memory_store_id,
            output_behavior: stored.output_behavior,
            session_ids: stored.session_ids,
            model: stored.model,
            request_guidance: stored.request_guidance,
            agent_id,
            result_memory_store_id: stored.result_memory_store_id,
            session_id: stored.session_id,
            transcript_file_ids: stored.transcript_file_ids,
            cleanup_pending: stored.cleanup_pending,
            created_at: stored.created_at,
            ended_at: stored.ended_at,
            archived_at: stored.archived_at,
            error: stored.error,
            policy_key: stored.policy_key,
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DreamProcessFailure {
    pub kind: String,
    pub message: String,
}

/// Typed durable automatic Dream policy and scheduling cursor.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DreamPolicyRecord {
    pub workspace_id: String,
    pub memory_store_id: String,
    pub config: DreamPolicyConfig,
    pub next_due_ms: u64,
    pub last_completed_cutoff_ms: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum DreamProcessStoreError {
    #[error("Dream process store failure: {0}")]
    Storage(SessionContractErrorDetail),
}

/// Coordinator persistence port for cross-Session Dream processes and the
/// atomic scheduled-occurrence claim. It is deliberately separate from Memory.
#[async_trait]
pub trait DreamProcessStore: Send + Sync {
    async fn dream_processes(&self) -> Result<Vec<DreamProcessRecord>, DreamProcessStoreError>;
    async fn compare_and_swap_dream_process(
        &self,
        expected: Option<&DreamProcessRecord>,
        record: DreamProcessRecord,
    ) -> Result<bool, DreamProcessStoreError>;
    async fn dream_policies(&self) -> Result<Vec<DreamPolicyRecord>, DreamProcessStoreError>;
    async fn compare_and_swap_dream_policy(
        &self,
        expected: Option<&DreamPolicyRecord>,
        record: DreamPolicyRecord,
    ) -> Result<bool, DreamProcessStoreError>;
    async fn claim_dream_policy(
        &self,
        expected_policy: &DreamPolicyRecord,
        policy: DreamPolicyRecord,
        process: DreamProcessRecord,
    ) -> Result<bool, DreamProcessStoreError>;
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum DreamInput {
    MemoryStore { memory_store_id: String },
    Sessions { session_ids: Vec<SessionId> },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct DreamOutput {
    pub memory_store_id: String,
    #[serde(rename = "type")]
    pub kind: &'static str,
}

/// Where a Dream writes its consolidated memories. Omitting this field keeps
/// the original Managed Agents behavior and creates a new output store.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum DreamOutputBehavior {
    #[default]
    CreateNew,
    UpdateExisting {
        memory_store_id: String,
    },
}

/// A Dream model uses the published inference-speed value directly.
///
/// S1 typed authoring accepts the canonical SDK value without a projection.
/// ```
/// use awaken_runtime_contract::agent_bindings::InferenceSpeed;
/// use awaken_session_dream_contract::DreamModelConfig;
/// let model = DreamModelConfig {
///     id: "claude-sonnet-5".into(),
///     speed: Some(InferenceSpeed::Standard),
/// };
/// let _: Option<InferenceSpeed> = model.speed;
/// ```
/// S2 the removed mirror has no compatibility export.
/// ```compile_fail
/// use awaken_session_dream_contract::DreamModelSpeed;
/// ```
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DreamModelConfig {
    pub id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub speed: Option<InferenceSpeed>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DreamPolicyConfig {
    pub enabled: bool,
    pub interval_seconds: u64,
    pub min_new_sessions: usize,
    pub max_sessions: usize,
    pub model: DreamModelConfig,
    pub instructions: Option<String>,
    /// Optional per-run USD minor-unit list-cost cap forwarded to the Dream's
    /// linked Session budget when present.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_list_cost_minor: Option<u64>,
    /// Optional per-run total token ceiling for unpriced/BYOK/self-hosted models.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_tokens_per_run: Option<u64>,
    /// Optional rolling 24-hour maximum automatic Dream invocations per store.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_runs_per_day: Option<u32>,
}

impl DreamPolicyConfig {
    /// Validate optional quota fields (fail-closed on zero limits).
    pub fn validate_quotas(&self) -> Result<(), String> {
        if self.max_list_cost_minor == Some(0) {
            return Err("dream policy max_list_cost_minor must be greater than zero".into());
        }
        if self.max_tokens_per_run == Some(0) {
            return Err("dream policy max_tokens_per_run must be greater than zero".into());
        }
        if self.max_runs_per_day == Some(0) {
            return Err("dream policy max_runs_per_day must be greater than zero".into());
        }
        Ok(())
    }

    /// Check whether one additional automatic Dream run is admitted within the
    /// rolling 24-hour quota window.
    pub fn admits_additional_daily_run(&self, runs_in_last_24h: u32) -> bool {
        match self.max_runs_per_day {
            Some(cap) => runs_in_last_24h < cap,
            None => true,
        }
    }
}

/// Awaken extension projection for the opt-in automatic policy of one
/// Workspace-owned MemoryStore. Absence projects the disabled effective default
/// without creating a durable row.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct DreamPolicy {
    #[serde(rename = "type")]
    pub object_type: &'static str,
    pub memory_store_id: String,
    #[serde(flatten)]
    pub config: DreamPolicyConfig,
    pub next_due_at: Option<String>,
    pub last_completed_cutoff_at: Option<String>,
}

/// Neutral application failure vocabulary consumed by protocol adapters.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum DreamPolicyApplicationError {
    #[error("{0}")]
    BadRequest(String),
    #[error("Dream policy was not found")]
    NotFound,
    #[error("{0}")]
    Conflict(String),
    #[error("{0}")]
    Unavailable(SessionContractErrorDetail),
}

/// Application port driven by the Awaken policy protocol adapter.
///
/// Workspace selection is resolved and authorized at the trusted process boundary; the
/// protocol adapter only forwards that opaque ownership coordinate.
#[async_trait]
pub trait DreamPolicyApplication: Send + Sync {
    async fn policy(
        &self,
        workspace_id: &str,
        memory_store_id: &str,
    ) -> Result<DreamPolicy, DreamPolicyApplicationError>;

    async fn set_policy(
        &self,
        workspace_id: &str,
        memory_store_id: &str,
        config: DreamPolicyConfig,
    ) -> Result<(), DreamPolicyApplicationError>;
}

impl Default for DreamPolicyConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            interval_seconds: 24 * 60 * 60,
            min_new_sessions: 5,
            max_sessions: 100,
            model: DreamModelConfig {
                id: "claude-sonnet-5".into(),
                speed: None,
            },
            instructions: None,
            max_list_cost_minor: None,
            max_tokens_per_run: None,
            max_runs_per_day: None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(untagged)]
pub enum DreamModelInput {
    Id(String),
    Config(DreamModelConfig),
}

impl DreamModelInput {
    #[must_use]
    pub fn into_config(self) -> DreamModelConfig {
        match self {
            Self::Id(id) => DreamModelConfig { id, speed: None },
            Self::Config(config) => config,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DreamStatus {
    Pending,
    Running,
    Completed,
    Failed,
    Canceled,
}

/// Closed process events accepted by the durable Dream lifecycle kernel.
///
/// External execution decides which event occurred, but only this table may
/// change durable status. In particular, terminal states have no outgoing
/// transition and therefore cannot be reopened by retries or cancellation
/// races.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DreamStatusEvent {
    Recover,
    Start,
    Complete,
    Fail,
    Cancel,
}

/// Closed admission result for the one durable Dream cleanup saga.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DreamCleanupAdmission {
    Invalid,
    Retry,
    Settled,
}

impl DreamStatus {
    #[must_use]
    pub const fn is_terminal(&self) -> bool {
        matches!(self, Self::Completed | Self::Failed | Self::Canceled)
    }

    /// Project durable Dream state without disclosing success or failure before
    /// the owning cleanup saga has committed. Cancellation remains immediately
    /// visible because the cancel command itself owns and reports cleanup.
    #[must_use]
    pub const fn public_projection(self, cleanup_pending: bool) -> Self {
        if cleanup_pending && matches!(self, Self::Completed | Self::Failed) {
            Self::Running
        } else {
            self
        }
    }

    /// Decide whether a terminal command must re-enter cleanup. This is kept on
    /// the status owner so API retries and startup recovery cannot grow
    /// independent interpretations of `cleanup_pending`.
    #[must_use]
    pub const fn cleanup_admission(self, cleanup_pending: bool) -> DreamCleanupAdmission {
        if !self.is_terminal() {
            DreamCleanupAdmission::Invalid
        } else if cleanup_pending {
            DreamCleanupAdmission::Retry
        } else {
            DreamCleanupAdmission::Settled
        }
    }

    /// Return the exact next durable state, or reject an invalid transition.
    #[must_use]
    pub const fn transition(self, event: DreamStatusEvent) -> Option<Self> {
        match (self, event) {
            (Self::Pending | Self::Running, DreamStatusEvent::Recover) => Some(Self::Pending),
            (Self::Pending, DreamStatusEvent::Start) => Some(Self::Running),
            (Self::Running, DreamStatusEvent::Complete) => Some(Self::Completed),
            (Self::Running, DreamStatusEvent::Fail) => Some(Self::Failed),
            (Self::Pending | Self::Running, DreamStatusEvent::Cancel) => Some(Self::Canceled),
            _ => None,
        }
    }
}

#[cfg(test)]
mod dream_status_exhaustive {
    use super::{DreamCleanupAdmission, DreamStatus, DreamStatusEvent};

    const EVERY_STATUS: [DreamStatus; 5] = [
        DreamStatus::Pending,
        DreamStatus::Running,
        DreamStatus::Completed,
        DreamStatus::Failed,
        DreamStatus::Canceled,
    ];

    const EVERY_EVENT: [DreamStatusEvent; 5] = [
        DreamStatusEvent::Recover,
        DreamStatusEvent::Start,
        DreamStatusEvent::Complete,
        DreamStatusEvent::Fail,
        DreamStatusEvent::Cancel,
    ];

    const fn listed_status(status: DreamStatus) -> usize {
        match status {
            DreamStatus::Pending => 0,
            DreamStatus::Running => 1,
            DreamStatus::Completed => 2,
            DreamStatus::Failed => 3,
            DreamStatus::Canceled => 4,
        }
    }

    const fn listed_event(event: DreamStatusEvent) -> usize {
        match event {
            DreamStatusEvent::Recover => 0,
            DreamStatusEvent::Start => 1,
            DreamStatusEvent::Complete => 2,
            DreamStatusEvent::Fail => 3,
            DreamStatusEvent::Cancel => 4,
        }
    }

    #[test]
    fn every_dream_status_and_event_is_listed() {
        for (index, status) in EVERY_STATUS.into_iter().enumerate() {
            assert_eq!(listed_status(status), index);
        }
        for (index, event) in EVERY_EVENT.into_iter().enumerate() {
            assert_eq!(listed_event(event), index);
        }
    }

    /// @exhaustive DreamStatus(5) x DreamStatusEvent(5) = 25
    /// @obligation dream.lifecycle_is_closed_exact_and_terminal_absorbing
    #[test]
    fn terminal_dream_statuses_are_absorbing() {
        for current in EVERY_STATUS {
            for event in EVERY_EVENT {
                if current.is_terminal() {
                    assert_eq!(current.transition(event), None);
                }
            }
        }
    }

    /// @exhaustive DreamStatus(5) = 5
    /// @obligation dream.lifecycle_is_closed_exact_and_terminal_absorbing
    #[test]
    fn dream_success_and_failure_require_a_running_process() {
        for current in EVERY_STATUS {
            for event in [DreamStatusEvent::Complete, DreamStatusEvent::Fail] {
                assert_eq!(
                    current.transition(event).is_some(),
                    current == DreamStatus::Running
                );
            }
        }
    }

    /// @exhaustive DreamStatus(5) = 5
    /// @obligation dream.lifecycle_is_closed_exact_and_terminal_absorbing
    #[test]
    fn dream_recovery_and_cancel_never_widen_terminal_authority() {
        for current in EVERY_STATUS {
            for event in [DreamStatusEvent::Recover, DreamStatusEvent::Cancel] {
                if let Some(next) = current.transition(event) {
                    assert!(!current.is_terminal());
                    assert!(matches!(next, DreamStatus::Pending | DreamStatus::Canceled));
                }
            }
        }
    }

    /// @exhaustive DreamStatus(5) x DreamStatusEvent(5) = 25
    /// @obligation dream.lifecycle_is_closed_exact_and_terminal_absorbing
    #[test]
    fn dream_transition_table_is_total_exact_and_closed() {
        let mut cases = 0;
        for current in EVERY_STATUS {
            for event in EVERY_EVENT {
                let next = current.transition(event);
                match (event, next) {
                    (DreamStatusEvent::Recover, Some(next)) => {
                        assert!(matches!(
                            current,
                            DreamStatus::Pending | DreamStatus::Running
                        ));
                        assert_eq!(next, DreamStatus::Pending);
                    }
                    (DreamStatusEvent::Start, Some(next)) => {
                        assert_eq!(current, DreamStatus::Pending);
                        assert_eq!(next, DreamStatus::Running);
                    }
                    (DreamStatusEvent::Complete, Some(next)) => {
                        assert_eq!(current, DreamStatus::Running);
                        assert_eq!(next, DreamStatus::Completed);
                    }
                    (DreamStatusEvent::Fail, Some(next)) => {
                        assert_eq!(current, DreamStatus::Running);
                        assert_eq!(next, DreamStatus::Failed);
                    }
                    (DreamStatusEvent::Cancel, Some(next)) => {
                        assert!(matches!(
                            current,
                            DreamStatus::Pending | DreamStatus::Running
                        ));
                        assert_eq!(next, DreamStatus::Canceled);
                    }
                    (_, None) => assert!(
                        current.is_terminal()
                            || matches!(
                                (current, event),
                                (
                                    DreamStatus::Pending,
                                    DreamStatusEvent::Complete | DreamStatusEvent::Fail
                                ) | (DreamStatus::Running, DreamStatusEvent::Start)
                            )
                    ),
                }
                cases += 1;
            }
        }
        assert_eq!(cases, 25);
    }

    /// @exhaustive DreamStatus(5) x bool(2) = 10
    /// @obligation dream.public_terminal_requires_exact_session_and_artifact_cleanup_receipts
    #[test]
    fn dream_public_terminal_requires_committed_cleanup() {
        for durable in EVERY_STATUS {
            for cleanup_pending in [false, true] {
                let public = durable.public_projection(cleanup_pending);
                if cleanup_pending
                    && matches!(durable, DreamStatus::Completed | DreamStatus::Failed)
                {
                    assert_eq!(public, DreamStatus::Running);
                    assert!(!public.is_terminal());
                } else {
                    assert_eq!(public, durable);
                }
                if matches!(public, DreamStatus::Completed | DreamStatus::Failed) {
                    assert!(!cleanup_pending);
                }
            }
        }
    }

    /// @exhaustive DreamStatus(5) x bool(2) = 10
    /// @obligation dream.public_terminal_requires_exact_session_and_artifact_cleanup_receipts
    #[test]
    fn dream_cleanup_admission_is_total_and_retries_every_pending_terminal() {
        // Causes: C1 every closed Dream status; C2 cleanup is pending/settled.
        // Effects: E1 nonterminal is invalid, E2 every pending terminal retries,
        // E3 every receipted terminal is settled.
        for current in EVERY_STATUS {
            for cleanup_pending in [false, true] {
                let admission = current.cleanup_admission(cleanup_pending);
                if !current.is_terminal() {
                    assert_eq!(admission, DreamCleanupAdmission::Invalid);
                } else if cleanup_pending {
                    assert_eq!(admission, DreamCleanupAdmission::Retry);
                } else {
                    assert_eq!(admission, DreamCleanupAdmission::Settled);
                }
            }
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct DreamUsage {
    pub cache_creation_input_tokens: u64,
    pub cache_read_input_tokens: u64,
    pub input_tokens: u64,
    pub output_tokens: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct DreamError {
    pub message: String,
    #[serde(rename = "type")]
    pub kind: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Dream {
    pub id: String,
    #[serde(rename = "type")]
    pub kind: &'static str,
    pub archived_at: Option<String>,
    pub created_at: String,
    pub ended_at: Option<String>,
    pub error: Option<DreamError>,
    pub inputs: Vec<DreamInput>,
    pub instructions: Option<String>,
    pub model: DreamModelConfig,
    pub output_behavior: DreamOutputBehavior,
    pub outputs: Vec<DreamOutput>,
    pub session_id: Option<SessionId>,
    pub status: DreamStatus,
    pub usage: DreamUsage,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DreamCreateParams {
    pub inputs: Vec<DreamInput>,
    pub model: DreamModelInput,
    #[serde(default)]
    pub instructions: Option<String>,
    #[serde(default)]
    pub output_behavior: DreamOutputBehavior,
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct DreamListParams {
    #[serde(rename = "created_at[gt]")]
    pub created_after: Option<String>,
    #[serde(rename = "created_at[lt]")]
    pub created_before: Option<String>,
    #[serde(default)]
    pub include_archived: bool,
    #[serde(default)]
    pub statuses: Vec<DreamStatus>,
    #[serde(default)]
    pub limit: Option<usize>,
    #[serde(default)]
    pub page: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct DreamPage {
    pub data: Vec<Dream>,
    pub next_page: Option<String>,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn record() -> DreamProcessRecord {
        DreamProcessRecord {
            process_id: "dream-1".into(),
            workspace_id: "workspace".into(),
            status: DreamStatus::Pending,
            source_memory_store_id: "memory".into(),
            output_behavior: DreamOutputBehavior::CreateNew,
            session_ids: vec!["session".into()],
            model: DreamModelConfig {
                id: "claude-sonnet-5".into(),
                speed: None,
            },
            request_guidance: None,
            agent_id: "awaken_builtin_dream_agent".into(),
            result_memory_store_id: None,
            session_id: None,
            transcript_file_ids: Vec::new(),
            cleanup_pending: false,
            created_at: 1,
            ended_at: None,
            archived_at: None,
            error: None,
            policy_key: None,
        }
    }

    #[test]
    fn dream_model_speed_is_the_existing_sdk_value_on_the_wire_and_in_stored_records() {
        // JSON is a dev-only test driver. Production serde/default/legacy laws
        // stay unchanged when its declaration leaves the normal graph.
        // Cause/effect table: S1 omitted or null -> canonical None + omitted
        // output; S2 standard/fast -> the SAME SDK value + exact original
        // literal; S3 an unknown literal or non-string -> serde rejection.
        // S1/S2 also round-trip the original durable-record fixture, preserving
        // its speed and all other fields. Constraint: fast remains representable
        // here; the application, before readiness/persistence, owns its refusal.
        for (rule, input, expected) in [
            ("S1 omitted", None, None),
            ("S1 null", Some(serde_json::Value::Null), None),
            (
                "S2 standard",
                Some(serde_json::json!("standard")),
                Some(InferenceSpeed::Standard),
            ),
            (
                "S2 fast",
                Some(serde_json::json!("fast")),
                Some(InferenceSpeed::Fast),
            ),
        ] {
            let mut wire = serde_json::json!({"id": "claude-sonnet-5"});
            if let Some(input) = input {
                wire["speed"] = input;
            }
            let model: DreamModelConfig = serde_json::from_value(wire).expect(rule);
            let typed: Option<InferenceSpeed> = model.speed;
            assert_eq!(typed, expected, "{rule} canonical value");
            let mut expected_wire = serde_json::json!({"id": "claude-sonnet-5"});
            if let Some(speed) = expected {
                expected_wire["speed"] = serde_json::to_value(speed).unwrap();
            }
            assert_eq!(
                serde_json::to_value(&model).unwrap(),
                expected_wire,
                "{rule}"
            );
            let mut original = record();
            original.model = model;
            let restored: DreamProcessRecord =
                serde_json::from_value(serde_json::to_value(&original).unwrap()).unwrap();
            assert_eq!(restored, original, "{rule} frozen durable value");
        }
        for invalid in [
            serde_json::json!("turbo"),
            serde_json::json!(0),
            serde_json::json!(true),
            serde_json::json!({}),
        ] {
            assert!(
                serde_json::from_value::<DreamModelConfig>(serde_json::json!({
                    "id": "claude-sonnet-5", "speed": invalid,
                }))
                .is_err(),
                "S3"
            );
        }
    }

    #[test]
    fn dream_agent_id_has_one_current_shape_and_reads_legacy_records() {
        // Cause/effect decision table: C1 current record -> E1 direct agent_id
        // only; C2 legacy agent_selection wrapper -> E2 decode to the same
        // canonical record; C3 neither form -> E3 reject corrupt persistence.
        let expected = record();
        let current = serde_json::to_value(&expected).expect("R1");
        assert_eq!(current["agent_id"], expected.agent_id, "R1");
        assert!(current.get("agent_selection").is_none(), "R1");

        let mut legacy = current.clone();
        legacy.as_object_mut().unwrap().remove("agent_id");
        legacy.as_object_mut().unwrap().remove("output_behavior");
        legacy["agent_selection"] = serde_json::json!({"agent_id": "awaken_builtin_dream_agent"});
        assert_eq!(
            serde_json::from_value::<DreamProcessRecord>(legacy).expect("R2"),
            expected,
            "R2"
        );

        let mut invalid = current;
        invalid.as_object_mut().unwrap().remove("agent_id");
        assert!(
            serde_json::from_value::<DreamProcessRecord>(invalid).is_err(),
            "R3"
        );
    }

    #[test]
    fn dream_status_transition_table_is_closed_and_terminal_absorbing() {
        use DreamStatusEvent::{Cancel, Complete, Fail, Recover, Start};

        assert_eq!(
            DreamStatus::Pending.transition(Recover),
            Some(DreamStatus::Pending)
        );
        assert_eq!(
            DreamStatus::Running.transition(Recover),
            Some(DreamStatus::Pending)
        );
        assert_eq!(
            DreamStatus::Pending.transition(Start),
            Some(DreamStatus::Running)
        );
        assert_eq!(
            DreamStatus::Running.transition(Complete),
            Some(DreamStatus::Completed)
        );
        assert_eq!(
            DreamStatus::Running.transition(Fail),
            Some(DreamStatus::Failed)
        );
        assert_eq!(
            DreamStatus::Pending.transition(Cancel),
            Some(DreamStatus::Canceled)
        );
        assert_eq!(
            DreamStatus::Running.transition(Cancel),
            Some(DreamStatus::Canceled)
        );

        for terminal in [
            DreamStatus::Completed,
            DreamStatus::Failed,
            DreamStatus::Canceled,
        ] {
            for event in [Recover, Start, Complete, Fail, Cancel] {
                assert_eq!(terminal.transition(event), None);
            }
        }
    }

    #[test]
    fn dream_public_projection_waits_for_cleanup_receipt() {
        // Cause/effect decision table: C1 Completed/Failed with cleanup pending
        // -> E1 public Running; C2 the same durable terminals after cleanup ->
        // E2 exact public terminal; C3 Pending/Running/Canceled in either cleanup
        // state -> E3 unchanged. Constraint: cleanup is an owner-saga receipt,
        // never a protocol-side status repair.
        for terminal in [DreamStatus::Completed, DreamStatus::Failed] {
            assert_eq!(terminal.public_projection(true), DreamStatus::Running, "R1");
            assert_eq!(terminal.public_projection(false), terminal, "R2");
        }
        for status in [
            DreamStatus::Pending,
            DreamStatus::Running,
            DreamStatus::Canceled,
        ] {
            assert_eq!(status.public_projection(true), status, "R3");
            assert_eq!(status.public_projection(false), status, "R3");
        }
    }

    #[test]
    fn dream_policy_quotas_validate_enforce_daily_cap_and_decode_legacy_json() {
        // Legacy JSON without optional quota fields decodes cleanly.
        let legacy = r#"{"enabled":true,"interval_seconds":3600,"min_new_sessions":2,"max_sessions":20,"model":{"id":"claude-sonnet-5"},"instructions":null}"#;
        let decoded: DreamPolicyConfig = serde_json::from_str(legacy).unwrap();
        assert_eq!(decoded.max_list_cost_minor, None);
        assert_eq!(decoded.max_tokens_per_run, None);
        assert_eq!(decoded.max_runs_per_day, None);
        assert!(decoded.validate_quotas().is_ok());
        assert!(decoded.admits_additional_daily_run(100));

        // Zero quotas fail closed.
        let zero_cost = DreamPolicyConfig {
            max_list_cost_minor: Some(0),
            ..decoded.clone()
        };
        assert!(zero_cost.validate_quotas().is_err());
        let zero_tokens = DreamPolicyConfig {
            max_tokens_per_run: Some(0),
            ..decoded.clone()
        };
        assert!(zero_tokens.validate_quotas().is_err());
        let zero_runs = DreamPolicyConfig {
            max_runs_per_day: Some(0),
            ..decoded.clone()
        };
        assert!(zero_runs.validate_quotas().is_err());

        // Daily run cap boundary: 0,1 admitted; 2 denied when max_runs_per_day=2.
        let capped = DreamPolicyConfig {
            max_list_cost_minor: Some(250),
            max_tokens_per_run: Some(500_000),
            max_runs_per_day: Some(2),
            ..decoded
        };
        assert!(capped.validate_quotas().is_ok());
        assert!(capped.admits_additional_daily_run(0));
        assert!(capped.admits_additional_daily_run(1));
        assert!(!capped.admits_additional_daily_run(2));
    }
}
