// @formal surface requirement=session.lifecycle.session_state
// @formal reason: Pure collection-pagination query specification and canonical evaluator for SessionRepositoryReads::list_page; no mutation or durability authority lives here.
//! Collection pagination specification and canonical reference evaluator for
//! [`crate::SessionRepositoryReads::list_page`].

use std::cmp::Ordering;
use std::collections::BTreeSet;

use awaken_session_configuration_contract::resource::ResolvedInputSource;
use awaken_session_types::SessionId;

use crate::state::{
    PersistedSession, SessionPrivateBinding, SessionPublicStatus, SessionRepositoryError,
};

/// Epoch milliseconds for the historical unrecorded-time wire compatibility sentinel.
pub const LEGACY_UNRECORDED_EPOCH_MS: u64 = 1_767_225_600_000;
/// UTC nanoseconds corresponding to [`LEGACY_UNRECORDED_EPOCH_MS`].
pub const LEGACY_UNRECORDED_EPOCH_NANOS: i128 = 1_767_225_600_000_000_000;

/// RFC 3339 rendering for historical roots without a recorded creation instant.
#[must_use]
pub fn legacy_unrecorded_rfc3339() -> String {
    awaken_time::utc::epoch_millis_to_rfc3339(LEGACY_UNRECORDED_EPOCH_MS)
}

/// Effective creation epoch milliseconds for ordering and time-bound predicates.
#[must_use]
pub fn session_effective_created_at_ms(session: &PersistedSession) -> u64 {
    session
        .created_at_unix_ms
        .unwrap_or(LEGACY_UNRECORDED_EPOCH_MS)
}

/// Effective creation instant in UTC nanoseconds for exact comparison against
/// RFC 3339 sub-millisecond query bounds and cursors.
#[must_use]
pub fn session_effective_created_at_nanos(session: &PersistedSession) -> i128 {
    i128::from(session_effective_created_at_ms(session)) * 1_000_000
}

/// Canonical `(agent_id, agent_version)` pin extracted from a persisted Session root.
#[must_use]
pub fn session_agent_pin(session: &PersistedSession) -> (Option<&str>, Option<u64>) {
    if let Some(cfg) = session.initial_agent_configuration.as_deref() {
        (Some(cfg.agent_id.as_str()), Some(cfg.version))
    } else if let Some(baseline) = session.frozen_baseline() {
        (
            Some(baseline.agent_id.as_str()),
            Some(baseline.agent_revision.unwrap_or(1)),
        )
    } else {
        (None, None)
    }
}

/// Canonical Deployment identifier linked to a persisted Session root, if any.
#[must_use]
pub fn session_deployment_id(session: &PersistedSession) -> Option<&str> {
    session
        .metadata
        .get("awaken.deployment_id")
        .map(String::as_str)
}

/// Canonical set of distinct MemoryStore identifiers referenced by a persisted Session root.
#[must_use]
pub fn session_memory_store_ids(session: &PersistedSession) -> BTreeSet<&str> {
    session
        .resources
        .active
        .inputs()
        .iter()
        .filter_map(|input| match &input.source {
            ResolvedInputSource::MemoryStore {
                memory_store_id, ..
            } => Some(memory_store_id.as_str()),
            ResolvedInputSource::File { .. } | ResolvedInputSource::Repository { .. } => None,
        })
        .collect()
}

/// Lossless, injective single-column canonical key for a closed
/// [`SessionPrivateBinding`] value object.
///
/// Length-prefixed netstring framing ensures two distinct bindings never map
/// to the same key regardless of delimiter characters inside component IDs.
#[must_use]
pub fn private_binding_canonical_key(binding: &SessionPrivateBinding) -> String {
    let org = binding.org_id();
    let app = binding.application_id();
    let acct = binding.account_id();
    let ws = binding.workspace_id();
    let rev = binding.application_binding_revision();
    format!(
        "{}:{org},{}:{app},{}:{acct},{}:{ws},{rev}",
        org.len(),
        app.len(),
        acct.len(),
        ws.len(),
    )
}

/// Sort direction for [`SessionPageQuery`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum SessionPageOrder {
    Asc,
    #[default]
    Desc,
}

/// Cursor traversal direction for [`SessionPageCursor`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SessionPageCursorDirection {
    After,
    Before,
}

/// Opaque-cursor boundary decoded into comparable instant and Session identity.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SessionPageCursor {
    order: SessionPageOrder,
    direction: SessionPageCursorDirection,
    created_at: String,
    created_at_nanos: i128,
    session_id: SessionId,
}

impl SessionPageCursor {
    #[must_use]
    pub fn new(
        order: SessionPageOrder,
        direction: SessionPageCursorDirection,
        created_at: impl Into<String>,
        created_at_nanos: i128,
        session_id: SessionId,
    ) -> Self {
        Self {
            order,
            direction,
            created_at: created_at.into(),
            created_at_nanos,
            session_id,
        }
    }

    #[must_use]
    pub fn from_session(
        order: SessionPageOrder,
        direction: SessionPageCursorDirection,
        session: &PersistedSession,
    ) -> Self {
        let created_at = session
            .created_at_unix_ms
            .map(awaken_time::utc::epoch_millis_to_rfc3339)
            .unwrap_or_else(legacy_unrecorded_rfc3339);
        Self {
            order,
            direction,
            created_at,
            created_at_nanos: session_effective_created_at_nanos(session),
            session_id: session.session_id.clone(),
        }
    }

    #[must_use]
    pub const fn order(&self) -> SessionPageOrder {
        self.order
    }

    #[must_use]
    pub const fn direction(&self) -> SessionPageCursorDirection {
        self.direction
    }

    #[must_use]
    pub fn created_at(&self) -> &str {
        &self.created_at
    }

    #[must_use]
    pub const fn created_at_nanos(&self) -> i128 {
        self.created_at_nanos
    }

    #[must_use]
    pub fn session_id(&self) -> &SessionId {
        &self.session_id
    }
}

/// Bounded read-only query specification over visible Sessions within one Workspace.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SessionPageQuery {
    workspace_id: String,
    private_binding: Option<SessionPrivateBinding>,
    include_archived: bool,
    agent_id: Option<String>,
    agent_version: Option<u64>,
    deployment_id: Option<String>,
    memory_store_id: Option<String>,
    statuses: BTreeSet<SessionPublicStatus>,
    created_gt_nanos: Option<i128>,
    created_gte_nanos: Option<i128>,
    created_lt_nanos: Option<i128>,
    created_lte_nanos: Option<i128>,
    require_known_created_time: bool,
    order: SessionPageOrder,
    cursor: Option<SessionPageCursor>,
    limit: usize,
}

impl SessionPageQuery {
    #[must_use]
    pub fn for_workspace(workspace_id: impl Into<String>, limit: usize) -> Self {
        Self {
            workspace_id: workspace_id.into(),
            private_binding: None,
            include_archived: false,
            agent_id: None,
            agent_version: None,
            deployment_id: None,
            memory_store_id: None,
            statuses: BTreeSet::new(),
            created_gt_nanos: None,
            created_gte_nanos: None,
            created_lt_nanos: None,
            created_lte_nanos: None,
            require_known_created_time: false,
            order: SessionPageOrder::Desc,
            cursor: None,
            limit,
        }
    }

    #[must_use]
    pub fn with_private_binding(mut self, binding: Option<SessionPrivateBinding>) -> Self {
        self.private_binding = binding;
        self
    }

    #[must_use]
    pub const fn with_include_archived(mut self, include_archived: bool) -> Self {
        self.include_archived = include_archived;
        self
    }

    #[must_use]
    pub fn with_agent_id(mut self, agent_id: Option<String>) -> Self {
        self.agent_id = agent_id;
        self
    }

    #[must_use]
    pub const fn with_agent_version(mut self, agent_version: Option<u64>) -> Self {
        self.agent_version = agent_version;
        self
    }

    #[must_use]
    pub fn with_deployment_id(mut self, deployment_id: Option<String>) -> Self {
        self.deployment_id = deployment_id;
        self
    }

    #[must_use]
    pub fn with_memory_store_id(mut self, memory_store_id: Option<String>) -> Self {
        self.memory_store_id = memory_store_id;
        self
    }

    #[must_use]
    pub fn with_statuses(mut self, statuses: BTreeSet<SessionPublicStatus>) -> Self {
        self.statuses = statuses;
        self
    }

    #[must_use]
    pub fn with_status(mut self, status: SessionPublicStatus) -> Self {
        self.statuses.insert(status);
        self
    }

    #[must_use]
    pub const fn with_created_bounds(
        mut self,
        gt_nanos: Option<i128>,
        gte_nanos: Option<i128>,
        lt_nanos: Option<i128>,
        lte_nanos: Option<i128>,
    ) -> Self {
        self.created_gt_nanos = gt_nanos;
        self.created_gte_nanos = gte_nanos;
        self.created_lt_nanos = lt_nanos;
        self.created_lte_nanos = lte_nanos;
        self
    }

    #[must_use]
    pub const fn with_require_known_created_time(
        mut self,
        require_known_created_time: bool,
    ) -> Self {
        self.require_known_created_time = require_known_created_time;
        self
    }

    #[must_use]
    pub const fn with_order(mut self, order: SessionPageOrder) -> Self {
        self.order = order;
        self
    }

    #[must_use]
    pub fn with_cursor(mut self, cursor: Option<SessionPageCursor>) -> Self {
        self.cursor = cursor;
        self
    }

    #[must_use]
    pub fn workspace_id(&self) -> &str {
        &self.workspace_id
    }

    #[must_use]
    pub fn private_binding(&self) -> Option<&SessionPrivateBinding> {
        self.private_binding.as_ref()
    }

    #[must_use]
    pub const fn include_archived(&self) -> bool {
        self.include_archived
    }

    #[must_use]
    pub fn agent_id(&self) -> Option<&str> {
        self.agent_id.as_deref()
    }

    #[must_use]
    pub const fn agent_version(&self) -> Option<u64> {
        self.agent_version
    }

    #[must_use]
    pub fn deployment_id(&self) -> Option<&str> {
        self.deployment_id.as_deref()
    }

    #[must_use]
    pub fn memory_store_id(&self) -> Option<&str> {
        self.memory_store_id.as_deref()
    }

    #[must_use]
    pub fn statuses(&self) -> &BTreeSet<SessionPublicStatus> {
        &self.statuses
    }

    #[must_use]
    pub const fn created_gt_nanos(&self) -> Option<i128> {
        self.created_gt_nanos
    }

    #[must_use]
    pub const fn created_gte_nanos(&self) -> Option<i128> {
        self.created_gte_nanos
    }

    #[must_use]
    pub const fn created_lt_nanos(&self) -> Option<i128> {
        self.created_lt_nanos
    }

    #[must_use]
    pub const fn created_lte_nanos(&self) -> Option<i128> {
        self.created_lte_nanos
    }

    #[must_use]
    pub const fn require_known_created_time(&self) -> bool {
        self.require_known_created_time
    }

    #[must_use]
    pub const fn order(&self) -> SessionPageOrder {
        self.order
    }

    #[must_use]
    pub fn cursor(&self) -> Option<&SessionPageCursor> {
        self.cursor.as_ref()
    }

    #[must_use]
    pub const fn limit(&self) -> usize {
        self.limit
    }

    #[must_use]
    pub const fn has_time_predicate(&self) -> bool {
        self.created_gt_nanos.is_some()
            || self.created_gte_nanos.is_some()
            || self.created_lt_nanos.is_some()
            || self.created_lte_nanos.is_some()
    }
}

/// One bounded page of visible Session aggregate roots returned by
/// [`crate::SessionRepositoryReads::list_page`].
#[derive(Clone, Debug, Default)]
pub struct SessionPage {
    items: Vec<PersistedSession>,
    has_prev: bool,
    has_next: bool,
}

impl SessionPage {
    #[must_use]
    pub fn new(items: Vec<PersistedSession>, has_prev: bool, has_next: bool) -> Self {
        Self {
            items,
            has_prev,
            has_next,
        }
    }

    #[must_use]
    pub fn items(&self) -> &[PersistedSession] {
        &self.items
    }

    #[must_use]
    pub const fn has_prev(&self) -> bool {
        self.has_prev
    }

    #[must_use]
    pub const fn has_next(&self) -> bool {
        self.has_next
    }

    #[must_use]
    pub fn into_parts(self) -> (Vec<PersistedSession>, bool, bool) {
        (self.items, self.has_prev, self.has_next)
    }
}

/// Canonical reference evaluator for [`crate::SessionRepositoryReads::list_page`].
///
/// Every native backend (SQLite, PostgreSQL, or decoupled cloud repository)
/// must produce the exact same items, ordering, cursor boundaries, and V2
/// unknown-time rejection as this function.
pub fn evaluate_session_page(
    workspace_id: &str,
    sessions: impl IntoIterator<Item = PersistedSession>,
    query: &SessionPageQuery,
) -> Result<SessionPage, SessionRepositoryError> {
    if workspace_id != query.workspace_id() {
        return Ok(SessionPage::default());
    }
    if let Some(binding) = query.private_binding()
        && binding.workspace_id() != query.workspace_id()
    {
        return Ok(SessionPage::default());
    }
    if let Some(cursor) = query.cursor()
        && cursor.order() != query.order()
    {
        return Err(SessionRepositoryError::InvalidMutation(
            "session pagination cursor order does not match the requested order".into(),
        ));
    }

    let mut non_time_matched: Vec<PersistedSession> = sessions
        .into_iter()
        .filter(|session| !session.is_hidden() && matches_without_time(session, query))
        .collect();

    if query.require_known_created_time()
        && query.has_time_predicate()
        && non_time_matched
            .iter()
            .any(|session| session.created_at_unix_ms.is_none())
    {
        return Err(SessionRepositoryError::AuthorityUnavailable(
            "historical Session time is unknown; time-filtered results cannot be completed".into(),
        ));
    }

    non_time_matched.retain(|session| matches_time_bounds(session, query));
    non_time_matched.sort_by(|left, right| compare_ordered(left, right, query.order()));

    let limit = query.limit();
    if limit == 0 {
        return Ok(SessionPage::default());
    }

    let (slice_start, slice_end) = match query.cursor() {
        None => (0, non_time_matched.len().min(limit)),
        Some(cursor) => match cursor.direction() {
            SessionPageCursorDirection::After => {
                let first_after = non_time_matched
                    .iter()
                    .position(|session| {
                        compare_against_cursor(session, cursor) == Ordering::Greater
                    })
                    .unwrap_or(non_time_matched.len());
                (
                    first_after,
                    non_time_matched
                        .len()
                        .min(first_after.saturating_add(limit)),
                )
            }
            SessionPageCursorDirection::Before => {
                let end_before = non_time_matched
                    .iter()
                    .position(|session| compare_against_cursor(session, cursor) != Ordering::Less)
                    .unwrap_or(non_time_matched.len());
                (end_before.saturating_sub(limit), end_before)
            }
        },
    };

    let has_prev = slice_start > 0 && slice_start < slice_end;
    let has_next = slice_end < non_time_matched.len() && slice_start < slice_end;
    let items: Vec<PersistedSession> = non_time_matched
        .into_iter()
        .skip(slice_start)
        .take(slice_end.saturating_sub(slice_start))
        .collect();

    Ok(SessionPage::new(items, has_prev, has_next))
}

fn matches_without_time(session: &PersistedSession, query: &SessionPageQuery) -> bool {
    if SessionPrivateBinding::of(session) != query.private_binding() {
        return false;
    }
    if !query.include_archived() && session.archived_at().is_some() {
        return false;
    }
    if let Some(expected_agent) = query.agent_id() {
        let (agent_id, agent_version) = session_agent_pin(session);
        if agent_id != Some(expected_agent) {
            return false;
        }
        if let Some(expected_version) = query.agent_version()
            && agent_version != Some(expected_version)
        {
            return false;
        }
    }
    if let Some(expected_deployment) = query.deployment_id()
        && session_deployment_id(session) != Some(expected_deployment)
    {
        return false;
    }
    if let Some(expected_store) = query.memory_store_id()
        && !session_memory_store_ids(session).contains(expected_store)
    {
        return false;
    }
    if !query.statuses().is_empty() && !query.statuses().contains(&session.public_status()) {
        return false;
    }
    true
}

fn matches_time_bounds(session: &PersistedSession, query: &SessionPageQuery) -> bool {
    let created = session_effective_created_at_nanos(session);
    if query.created_gt_nanos().is_some_and(|gt| created <= gt) {
        return false;
    }
    if query.created_gte_nanos().is_some_and(|gte| created < gte) {
        return false;
    }
    if query.created_lt_nanos().is_some_and(|lt| created >= lt) {
        return false;
    }
    if query.created_lte_nanos().is_some_and(|lte| created > lte) {
        return false;
    }
    true
}

fn compare_ordered(
    left: &PersistedSession,
    right: &PersistedSession,
    order: SessionPageOrder,
) -> Ordering {
    let base = session_effective_created_at_nanos(left)
        .cmp(&session_effective_created_at_nanos(right))
        .then_with(|| left.session_id.as_str().cmp(right.session_id.as_str()));
    match order {
        SessionPageOrder::Asc => base,
        SessionPageOrder::Desc => base.reverse(),
    }
}

fn compare_against_cursor(session: &PersistedSession, cursor: &SessionPageCursor) -> Ordering {
    let base = session_effective_created_at_nanos(session)
        .cmp(&cursor.created_at_nanos())
        .then_with(|| {
            session
                .session_id
                .as_str()
                .cmp(cursor.session_id().as_str())
        });
    match cursor.order() {
        SessionPageOrder::Asc => base,
        SessionPageOrder::Desc => base.reverse(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::state::{PersistedSession, SessionDisposition, SessionExecutionState};
    use awaken_session_types::SessionRevision;

    fn sample_session(
        id: &str,
        created_at_unix_ms: Option<u64>,
        status: SessionExecutionState,
        archived_at: Option<&str>,
        agent: (&str, u64),
        deployment_id: Option<&str>,
        memory_store_ids: &[&str],
    ) -> PersistedSession {
        let (agent_id, agent_version) = agent;
        let holder = awaken_agent_contract::credential::PlaintextHolder::new(
            awaken_agent_contract::credential::PlaintextBoundary::Workload,
            "awaken.workload.acp",
        );
        let environment = awaken_session_configuration_contract::EnvironmentSnapshot {
            environment_id: "env-1".into(),
            revision: awaken_environment_contract::EnvironmentRevision(1),
            self_hosted: false,
            config_fingerprint: awaken_session_configuration_contract::EnvironmentFingerprint(
                "env-1".into(),
            ),
            sandbox: Default::default(),
            sandbox_provisioning: Default::default(),
            idle_retention: Default::default(),
            packages: Default::default(),
            prepared_image: None,
            network: awaken_session_configuration_contract::SessionNetworkPolicy::None,
            credential_realization: awaken_credential_contract::CredentialRealizationProfile {
                inference_holder: holder.clone(),
                mcp_holder: holder.clone(),
                resource_holder: holder,
            },
        };
        let baseline = awaken_session_configuration_contract::SessionBaseline::compile(
            awaken_session_configuration_contract::SessionBaselineInputs {
                environment,
                runtime_placement: awaken_session_types::SessionRuntimePlacement::Local,
                mcp_authoring: Default::default(),
                agent_id: agent_id.into(),
                agent_revision: Some(agent_version),
                model_override: None,
                model: "claude-sonnet-4".into(),
                runtime: None,
                delegate_ids: Vec::new(),
                toolsets: Vec::new(),
                mounts: Vec::new(),
                env: Vec::new(),
                prompts: Vec::new(),
                transcript_prefix: None,
            },
        );
        let inputs: Vec<serde_json::Value> = memory_store_ids
            .iter()
            .enumerate()
            .map(|(i, mid)| {
                serde_json::json!({
                    "binding_id": format!("mem-bind-{i}"),
                    "source": {
                        "kind": "memory_store",
                        "memory_store_id": mid,
                        "config": {
                            "memory_store_id": mid,
                            "version": 1,
                            "retention_policy": {}
                        }
                    },
                    "mount_path": format!("/memories/{mid}"),
                    "access": "read_write"
                })
            })
            .collect();
        let resources = crate::state::SessionResourceState::from_active(
            serde_json::from_value(serde_json::json!({ "inputs": inputs })).unwrap(),
        );
        let mut session = PersistedSession::frozen_with_budget(
            SessionId::from(id),
            baseline,
            resources,
            Default::default(),
            None,
            Default::default(),
            Default::default(),
            Default::default(),
        );
        session.revision = SessionRevision(1);
        session.created_at_unix_ms = created_at_unix_ms;
        session.updated_at_unix_ms = created_at_unix_ms;
        session.execution = status;
        if let Some(ts) = archived_at {
            session.disposition = SessionDisposition::Archived {
                archived_at: ts.into(),
                archived_at_unix_ms: created_at_unix_ms,
            };
        }
        if let Some(dep) = deployment_id {
            session
                .metadata
                .insert("awaken.deployment_id".into(), dep.into());
        }
        session
    }

    #[test]
    fn canonical_private_binding_key_is_injective() {
        let a = SessionPrivateBinding::new("a,b".into(), "c".into(), "d".into(), "ws".into(), 1)
            .unwrap();
        let b = SessionPrivateBinding::new("a".into(), "b,c".into(), "d".into(), "ws".into(), 1)
            .unwrap();
        let c = SessionPrivateBinding::new("a,b".into(), "c".into(), "d".into(), "ws".into(), 2)
            .unwrap();
        assert_ne!(
            private_binding_canonical_key(&a),
            private_binding_canonical_key(&b)
        );
        assert_ne!(
            private_binding_canonical_key(&a),
            private_binding_canonical_key(&c)
        );
    }

    #[test]
    fn filters_visibility_archive_agent_deployment_memory_and_status() {
        let active = sample_session(
            "sesn_a",
            Some(2_000),
            SessionExecutionState::Idle,
            None,
            ("agent-1", 2),
            Some("dep-1"),
            &["mem-1"],
        );
        let archived = sample_session(
            "sesn_b",
            Some(3_000),
            SessionExecutionState::Terminated,
            Some("2026-01-01T00:00:03Z"),
            ("agent-1", 2),
            Some("dep-1"),
            &["mem-1"],
        );
        let other_agent = sample_session(
            "sesn_c",
            Some(4_000),
            SessionExecutionState::Running,
            None,
            ("agent-2", 1),
            Some("dep-2"),
            &[],
        );

        let query = SessionPageQuery::for_workspace("ws-1", 20)
            .with_agent_id(Some("agent-1".into()))
            .with_agent_version(Some(2))
            .with_deployment_id(Some("dep-1".into()))
            .with_memory_store_id(Some("mem-1".into()))
            .with_status(SessionPublicStatus::Idle);
        let page = evaluate_session_page(
            "ws-1",
            vec![active.clone(), archived.clone(), other_agent.clone()],
            &query,
        )
        .expect("evaluate");
        assert_eq!(page.items().len(), 1);
        assert_eq!(page.items()[0].session_id.as_str(), "sesn_a");

        let with_archived = SessionPageQuery::for_workspace("ws-1", 20)
            .with_include_archived(true)
            .with_agent_id(Some("agent-1".into()));
        let page =
            evaluate_session_page("ws-1", vec![active, archived, other_agent], &with_archived)
                .expect("evaluate with archived");
        let ids: Vec<&str> = page.items().iter().map(|s| s.session_id.as_str()).collect();
        assert_eq!(ids, vec!["sesn_b", "sesn_a"]);
    }

    #[test]
    fn cursors_paginate_forward_and_backward_in_asc_and_desc() {
        let sessions = vec![
            sample_session(
                "sesn_1",
                Some(1_000),
                SessionExecutionState::Idle,
                None,
                ("a", 1),
                None,
                &[],
            ),
            sample_session(
                "sesn_2",
                Some(2_000),
                SessionExecutionState::Idle,
                None,
                ("a", 1),
                None,
                &[],
            ),
            sample_session(
                "sesn_3",
                Some(2_000),
                SessionExecutionState::Idle,
                None,
                ("a", 1),
                None,
                &[],
            ),
            sample_session(
                "sesn_4",
                Some(3_000),
                SessionExecutionState::Idle,
                None,
                ("a", 1),
                None,
                &[],
            ),
        ];

        let q1 = SessionPageQuery::for_workspace("ws-1", 2).with_order(SessionPageOrder::Desc);
        let p1 = evaluate_session_page("ws-1", sessions.clone(), &q1).unwrap();
        assert_eq!(
            p1.items()
                .iter()
                .map(|s| s.session_id.as_str())
                .collect::<Vec<_>>(),
            vec!["sesn_4", "sesn_3"]
        );
        assert!(!p1.has_prev());
        assert!(p1.has_next());

        let after = SessionPageCursor::from_session(
            SessionPageOrder::Desc,
            SessionPageCursorDirection::After,
            &p1.items()[1],
        );
        let q2 = q1.clone().with_cursor(Some(after));
        let p2 = evaluate_session_page("ws-1", sessions.clone(), &q2).unwrap();
        assert_eq!(
            p2.items()
                .iter()
                .map(|s| s.session_id.as_str())
                .collect::<Vec<_>>(),
            vec!["sesn_2", "sesn_1"]
        );
        assert!(p2.has_prev());
        assert!(!p2.has_next());

        let before = SessionPageCursor::from_session(
            SessionPageOrder::Desc,
            SessionPageCursorDirection::Before,
            &p2.items()[0],
        );
        let q3 = q1.with_cursor(Some(before));
        let p3 = evaluate_session_page("ws-1", sessions, &q3).unwrap();
        assert_eq!(
            p3.items()
                .iter()
                .map(|s| s.session_id.as_str())
                .collect::<Vec<_>>(),
            vec!["sesn_4", "sesn_3"]
        );
        assert!(!p3.has_prev());
        assert!(p3.has_next());
    }

    #[test]
    fn v2_time_filter_fails_closed_when_matched_session_has_unknown_created_time() {
        let legacy = sample_session(
            "sesn_legacy",
            None,
            SessionExecutionState::Idle,
            None,
            ("a", 1),
            None,
            &[],
        );
        let known = sample_session(
            "sesn_known",
            Some(5_000),
            SessionExecutionState::Idle,
            None,
            ("a", 1),
            None,
            &[],
        );
        let query = SessionPageQuery::for_workspace("ws-1", 10)
            .with_created_bounds(Some(1_000_000_000), None, None, None)
            .with_require_known_created_time(true);
        let err = evaluate_session_page("ws-1", vec![legacy, known], &query).unwrap_err();
        assert!(matches!(
            err,
            SessionRepositoryError::AuthorityUnavailable(_)
        ));
    }
}
