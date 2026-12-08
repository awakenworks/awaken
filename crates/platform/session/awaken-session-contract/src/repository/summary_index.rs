// @formal surface requirement=session.lifecycle.session_state
// @formal reason: Neutral read-query port and pure reference evaluator for Session collection listing; no mutation or durability authority lives here.
//! Neutral read-query port for Session summary listing and pagination.
//!
//! `SessionSummaryIndex` isolates multi-dimensional collection queries
//! (`GET /v1/sessions`) from the strongly consistent safety/lifecycle scans on
//! [`SessionRepositoryReads::scan`]. SQL backends can satisfy this port directly
//! from their canonical `managed_session` table, while decoupled storage engines
//! can supply a dedicated derived projection index without scanning every
//! historical Session object.

use std::cmp::Ordering;
use std::collections::BTreeSet;

use async_trait::async_trait;
use awaken_session_configuration_contract::resource::ResolvedInputSource;
use awaken_session_types::{SessionId, SessionRevision};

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

/// Sort direction for [`SessionSummaryQuery`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum SessionSummaryOrder {
    Asc,
    #[default]
    Desc,
}

/// Cursor traversal direction for [`SessionSummaryCursor`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SessionSummaryCursorDirection {
    After,
    Before,
}

/// Opaque-cursor boundary decoded into comparable instant and Session identity.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SessionSummaryCursor {
    order: SessionSummaryOrder,
    direction: SessionSummaryCursorDirection,
    created_at: String,
    created_at_nanos: i128,
    session_id: SessionId,
}

impl SessionSummaryCursor {
    #[must_use]
    pub fn new(
        order: SessionSummaryOrder,
        direction: SessionSummaryCursorDirection,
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
    pub fn from_record(
        order: SessionSummaryOrder,
        direction: SessionSummaryCursorDirection,
        record: &SessionSummaryRecord,
    ) -> Self {
        Self {
            order,
            direction,
            created_at: record.created_at().to_string(),
            created_at_nanos: record.created_at_nanos(),
            session_id: record.session_id().clone(),
        }
    }

    #[must_use]
    pub const fn order(&self) -> SessionSummaryOrder {
        self.order
    }

    #[must_use]
    pub const fn direction(&self) -> SessionSummaryCursorDirection {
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

/// Bounded read-only query over visible Sessions within one Workspace scope.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SessionSummaryQuery {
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
    order: SessionSummaryOrder,
    cursor: Option<SessionSummaryCursor>,
    limit: usize,
}

impl SessionSummaryQuery {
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
            order: SessionSummaryOrder::Desc,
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
    pub const fn with_order(mut self, order: SessionSummaryOrder) -> Self {
        self.order = order;
        self
    }

    #[must_use]
    pub fn with_cursor(mut self, cursor: Option<SessionSummaryCursor>) -> Self {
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
    pub const fn order(&self) -> SessionSummaryOrder {
        self.order
    }

    #[must_use]
    pub fn cursor(&self) -> Option<&SessionSummaryCursor> {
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

/// One narrow summary entry returned by [`SessionSummaryIndex`].
#[derive(Clone, Debug)]
pub struct SessionSummaryRecord {
    session_id: SessionId,
    workspace_id: String,
    private_binding: Option<SessionPrivateBinding>,
    revision: SessionRevision,
    created_at: String,
    created_at_unix_ms: Option<u64>,
    updated_at_unix_ms: Option<u64>,
    archived_at: Option<String>,
    status: SessionPublicStatus,
    agent_id: Option<String>,
    agent_version: Option<u64>,
    deployment_id: Option<String>,
    memory_store_ids: Vec<String>,
    title: Option<String>,
    root: Option<PersistedSession>,
}

impl SessionSummaryRecord {
    /// Construct a narrow summary row directly (without an inline authoritative root).
    #[must_use]
    pub fn narrow(
        session_id: SessionId,
        workspace_id: impl Into<String>,
        revision: SessionRevision,
        created_at_unix_ms: Option<u64>,
        updated_at_unix_ms: Option<u64>,
        status: SessionPublicStatus,
    ) -> Self {
        let created_at = created_at_unix_ms
            .map(awaken_time::utc::epoch_millis_to_rfc3339)
            .unwrap_or_else(legacy_unrecorded_rfc3339);
        Self {
            session_id,
            workspace_id: workspace_id.into(),
            private_binding: None,
            revision,
            created_at,
            created_at_unix_ms,
            updated_at_unix_ms,
            archived_at: None,
            status,
            agent_id: None,
            agent_version: None,
            deployment_id: None,
            memory_store_ids: Vec::new(),
            title: None,
            root: None,
        }
    }

    /// Extract a summary record from one authoritative root. Hidden roots
    /// (`is_hidden() == true`) return `None`.
    #[must_use]
    pub fn from_persisted(workspace_id: &str, root: PersistedSession) -> Option<Self> {
        if root.is_hidden() {
            return None;
        }
        let created_at = root
            .created_at_unix_ms
            .map(awaken_time::utc::epoch_millis_to_rfc3339)
            .unwrap_or_else(legacy_unrecorded_rfc3339);
        let (agent_id, agent_version) =
            if let Some(cfg) = root.initial_agent_configuration.as_deref() {
                (Some(cfg.agent_id.clone()), Some(cfg.version))
            } else if let Some(baseline) = root.frozen_baseline() {
                (
                    Some(baseline.agent_id.clone()),
                    Some(baseline.agent_revision.unwrap_or(1)),
                )
            } else {
                (None, None)
            };
        let memory_store_ids = root
            .resources
            .active
            .inputs()
            .iter()
            .filter_map(|input| match &input.source {
                ResolvedInputSource::MemoryStore {
                    memory_store_id, ..
                } => Some(memory_store_id.as_str().to_string()),
                ResolvedInputSource::File { .. } | ResolvedInputSource::Repository { .. } => None,
            })
            .collect();
        Some(Self {
            session_id: root.session_id.clone(),
            workspace_id: workspace_id.to_string(),
            private_binding: SessionPrivateBinding::of(&root).cloned(),
            revision: root.revision,
            created_at,
            created_at_unix_ms: root.created_at_unix_ms,
            updated_at_unix_ms: root.updated_at_unix_ms,
            archived_at: root.archived_at().map(str::to_owned),
            status: root.public_status(),
            agent_id,
            agent_version,
            deployment_id: root.metadata.get("awaken.deployment_id").cloned(),
            memory_store_ids,
            title: root.title.clone(),
            root: Some(root),
        })
    }

    #[must_use]
    pub fn with_session_id(mut self, session_id: SessionId) -> Self {
        self.session_id = session_id;
        self
    }

    #[must_use]
    pub fn with_workspace_id(mut self, workspace_id: impl Into<String>) -> Self {
        self.workspace_id = workspace_id.into();
        self
    }

    #[must_use]
    pub fn with_private_binding(mut self, private_binding: Option<SessionPrivateBinding>) -> Self {
        self.private_binding = private_binding;
        self
    }

    #[must_use]
    pub fn with_created_at_unix_ms(mut self, created_at_unix_ms: Option<u64>) -> Self {
        self.created_at_unix_ms = created_at_unix_ms;
        self.created_at = created_at_unix_ms
            .map(awaken_time::utc::epoch_millis_to_rfc3339)
            .unwrap_or_else(legacy_unrecorded_rfc3339);
        self
    }

    #[must_use]
    pub fn with_archived_at(mut self, archived_at: Option<String>) -> Self {
        self.archived_at = archived_at;
        self
    }

    #[must_use]
    pub fn with_agent(mut self, agent_id: Option<String>, agent_version: Option<u64>) -> Self {
        self.agent_id = agent_id;
        self.agent_version = agent_version;
        self
    }

    #[must_use]
    pub fn with_deployment_id(mut self, deployment_id: Option<String>) -> Self {
        self.deployment_id = deployment_id;
        self
    }

    #[must_use]
    pub fn with_memory_store_ids(mut self, memory_store_ids: Vec<String>) -> Self {
        self.memory_store_ids = memory_store_ids;
        self
    }

    #[must_use]
    pub fn with_title(mut self, title: Option<String>) -> Self {
        self.title = title;
        self
    }

    #[must_use]
    pub fn session_id(&self) -> &SessionId {
        &self.session_id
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
    pub const fn revision(&self) -> SessionRevision {
        self.revision
    }

    #[must_use]
    pub fn created_at(&self) -> &str {
        &self.created_at
    }

    #[must_use]
    pub const fn created_at_unix_ms(&self) -> Option<u64> {
        self.created_at_unix_ms
    }

    #[must_use]
    pub const fn updated_at_unix_ms(&self) -> Option<u64> {
        self.updated_at_unix_ms
    }

    #[must_use]
    pub fn archived_at(&self) -> Option<&str> {
        self.archived_at.as_deref()
    }

    #[must_use]
    pub const fn status(&self) -> SessionPublicStatus {
        self.status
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
    pub fn memory_store_ids(&self) -> &[String] {
        &self.memory_store_ids
    }

    #[must_use]
    pub fn title(&self) -> Option<&str> {
        self.title.as_deref()
    }

    #[must_use]
    pub fn root(&self) -> Option<&PersistedSession> {
        self.root.as_ref()
    }

    #[must_use]
    pub fn into_root(self) -> (SessionId, Option<PersistedSession>) {
        (self.session_id, self.root)
    }

    #[must_use]
    pub fn created_at_nanos(&self) -> i128 {
        self.created_at_unix_ms
            .map(|ms| i128::from(ms) * 1_000_000)
            .or_else(|| awaken_time::utc::parse_rfc3339_utc_nanos(&self.created_at))
            .unwrap_or(LEGACY_UNRECORDED_EPOCH_NANOS)
    }

    /// Return a narrow summary copy without the inline authoritative root.
    #[must_use]
    pub fn into_narrow(mut self) -> Self {
        self.root = None;
        self
    }
}

/// One bounded page returned by [`SessionSummaryIndex::list_summaries`].
#[derive(Clone, Debug, Default)]
pub struct SessionSummaryPage {
    items: Vec<SessionSummaryRecord>,
    has_next: bool,
    has_prev: bool,
}

impl SessionSummaryPage {
    #[must_use]
    pub fn new(items: Vec<SessionSummaryRecord>, has_prev: bool, has_next: bool) -> Self {
        Self {
            items,
            has_next,
            has_prev,
        }
    }

    #[must_use]
    pub fn items(&self) -> &[SessionSummaryRecord] {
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
    pub fn into_parts(self) -> (Vec<SessionSummaryRecord>, bool, bool) {
        (self.items, self.has_prev, self.has_next)
    }
}

/// Read-only index port for filtered, cursor-paginated Session collection views.
#[async_trait]
pub trait SessionSummaryIndex: Send + Sync {
    async fn list_summaries(
        &self,
        query: &SessionSummaryQuery,
    ) -> Result<SessionSummaryPage, SessionRepositoryError>;
}

/// Canonical reference evaluator for [`SessionSummaryIndex`].
///
/// Stores that load workspace roots or narrow summary rows can delegate
/// filtering, V2 unknown-time enforcement, RFC3339 instant ordering, and
/// forward/backward cursor slicing to this single law so every backend agrees
/// identically.
pub fn evaluate_session_summaries(
    workspace_id: &str,
    roots: Vec<PersistedSession>,
    query: &SessionSummaryQuery,
) -> Result<SessionSummaryPage, SessionRepositoryError> {
    if workspace_id != query.workspace_id {
        return Ok(SessionSummaryPage::default());
    }
    let records = roots
        .into_iter()
        .filter_map(|root| SessionSummaryRecord::from_persisted(workspace_id, root))
        .collect();
    evaluate_summary_records(records, query)
}

/// Evaluate a [`SessionSummaryQuery`] over pre-extracted [`SessionSummaryRecord`]s.
pub fn evaluate_summary_records(
    mut records: Vec<SessionSummaryRecord>,
    query: &SessionSummaryQuery,
) -> Result<SessionSummaryPage, SessionRepositoryError> {
    if let Some(binding) = &query.private_binding
        && binding.workspace_id() != query.workspace_id
    {
        return Ok(SessionSummaryPage::default());
    }

    records.retain(|record| matches_without_time(record, query));

    if query.require_known_created_time
        && query.has_time_predicate()
        && records
            .iter()
            .any(|record| record.created_at_unix_ms.is_none())
    {
        return Err(SessionRepositoryError::AuthorityUnavailable(
            "historical Session time is unknown; time-filtered results cannot be completed".into(),
        ));
    }

    records.retain(|record| matches_time_bounds(record, query));
    records.sort_by(|left, right| compare_records(left, right, query.order));

    let (start, end) = match &query.cursor {
        None => (0, query.limit.min(records.len())),
        Some(cursor) => {
            if cursor.order != query.order {
                return Err(SessionRepositoryError::InvalidMutation(
                    "session pagination cursor order does not match the requested order".into(),
                ));
            }
            match cursor.direction {
                SessionSummaryCursorDirection::After => {
                    let start = records.partition_point(|record| {
                        compare_to_cursor(record, cursor, query.order) != Ordering::Greater
                    });
                    (start, start.saturating_add(query.limit).min(records.len()))
                }
                SessionSummaryCursorDirection::Before => {
                    let end = records.partition_point(|record| {
                        compare_to_cursor(record, cursor, query.order) == Ordering::Less
                    });
                    (end.saturating_sub(query.limit), end)
                }
            }
        }
    };

    let total = records.len();
    let items: Vec<SessionSummaryRecord> =
        records.into_iter().skip(start).take(end - start).collect();
    let has_prev = start > 0 && !items.is_empty();
    let has_next = end < total && !items.is_empty();
    Ok(SessionSummaryPage::new(items, has_prev, has_next))
}

fn matches_without_time(record: &SessionSummaryRecord, query: &SessionSummaryQuery) -> bool {
    if record.workspace_id != query.workspace_id {
        return false;
    }
    if let Some(binding) = &query.private_binding
        && record.private_binding.as_ref() != Some(binding)
    {
        return false;
    }
    if !query.include_archived && record.archived_at.is_some() {
        return false;
    }
    if let Some(agent_id) = &query.agent_id {
        if record.agent_id.as_deref() != Some(agent_id.as_str()) {
            return false;
        }
        if let Some(version) = query.agent_version
            && record.agent_version != Some(version)
        {
            return false;
        }
    }
    if let Some(deployment_id) = &query.deployment_id
        && record.deployment_id.as_deref() != Some(deployment_id.as_str())
    {
        return false;
    }
    if let Some(memory_store_id) = &query.memory_store_id
        && !record
            .memory_store_ids
            .iter()
            .any(|id| id == memory_store_id)
    {
        return false;
    }
    if !query.statuses.is_empty() && !query.statuses.contains(&record.status) {
        return false;
    }
    true
}

fn matches_time_bounds(record: &SessionSummaryRecord, query: &SessionSummaryQuery) -> bool {
    let created = record.created_at_nanos();
    query.created_gt_nanos.is_none_or(|bound| created > bound)
        && query.created_gte_nanos.is_none_or(|bound| created >= bound)
        && query.created_lt_nanos.is_none_or(|bound| created < bound)
        && query.created_lte_nanos.is_none_or(|bound| created <= bound)
}

fn compare_records(
    left: &SessionSummaryRecord,
    right: &SessionSummaryRecord,
    order: SessionSummaryOrder,
) -> Ordering {
    let result = left
        .created_at_nanos()
        .cmp(&right.created_at_nanos())
        .then_with(|| left.session_id.as_str().cmp(right.session_id.as_str()));
    match order {
        SessionSummaryOrder::Asc => result,
        SessionSummaryOrder::Desc => result.reverse(),
    }
}

fn compare_to_cursor(
    record: &SessionSummaryRecord,
    cursor: &SessionSummaryCursor,
    order: SessionSummaryOrder,
) -> Ordering {
    let result = record
        .created_at_nanos()
        .cmp(&cursor.created_at_nanos)
        .then_with(|| record.session_id.as_str().cmp(cursor.session_id.as_str()));
    match order {
        SessionSummaryOrder::Asc => result,
        SessionSummaryOrder::Desc => result.reverse(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn summary(
        id: &str,
        workspace_id: &str,
        created_at_unix_ms: Option<u64>,
        status: SessionPublicStatus,
    ) -> SessionSummaryRecord {
        SessionSummaryRecord::narrow(
            SessionId::from(id),
            workspace_id,
            SessionRevision(1),
            created_at_unix_ms,
            created_at_unix_ms,
            status,
        )
        .with_agent(Some("agent-a".into()), Some(1))
    }

    #[test]
    fn filters_all_dimensions_and_enforces_workspace_and_private_isolation() {
        let binding_alice = SessionPrivateBinding::new(
            "org-1".into(),
            "app-1".into(),
            "acct-alice".into(),
            "ws-1".into(),
            1,
        )
        .unwrap();
        let binding_bob = SessionPrivateBinding::new(
            "org-1".into(),
            "app-1".into(),
            "acct-bob".into(),
            "ws-1".into(),
            1,
        )
        .unwrap();

        let matching = summary(
            "s-1",
            "ws-1",
            Some(1_700_000_001_000),
            SessionPublicStatus::Running,
        )
        .with_agent(Some("agent-x".into()), Some(3))
        .with_deployment_id(Some("dep-1".into()))
        .with_memory_store_ids(vec!["mem-1".into()])
        .with_private_binding(Some(binding_alice.clone()));

        let archived = matching
            .clone()
            .with_session_id(SessionId::from("s-2"))
            .with_archived_at(Some(awaken_time::utc::epoch_millis_to_rfc3339(
                1_769_904_000_000,
            )));

        let wrong_bob = matching
            .clone()
            .with_session_id(SessionId::from("s-3"))
            .with_private_binding(Some(binding_bob));

        let wrong_ws = summary(
            "s-4",
            "ws-2",
            Some(1_700_000_001_000),
            SessionPublicStatus::Running,
        );

        let all = vec![matching, archived, wrong_bob, wrong_ws];

        let query = SessionSummaryQuery::for_workspace("ws-1", 20)
            .with_private_binding(Some(binding_alice.clone()))
            .with_agent_id(Some("agent-x".into()))
            .with_agent_version(Some(3))
            .with_deployment_id(Some("dep-1".into()))
            .with_memory_store_id(Some("mem-1".into()))
            .with_status(SessionPublicStatus::Running);

        let page = evaluate_summary_records(all.clone(), &query).unwrap();
        assert_eq!(
            page.items()
                .iter()
                .map(|r| r.session_id().as_str())
                .collect::<Vec<_>>(),
            vec!["s-1"],
            "R1+R2+R3+R4 active match only"
        );

        let page_with_archived =
            evaluate_summary_records(all.clone(), &query.with_include_archived(true)).unwrap();
        assert_eq!(
            page_with_archived
                .items()
                .iter()
                .map(|r| r.session_id().as_str())
                .collect::<Vec<_>>(),
            vec!["s-2", "s-1"],
            "R2 include_archived=true reveals archived row"
        );

        let mismatched = SessionSummaryQuery::for_workspace("ws-other", 20)
            .with_private_binding(Some(binding_alice));
        let empty = evaluate_summary_records(all, &mismatched).unwrap();
        assert!(
            empty.items().is_empty(),
            "R4 mismatched workspace fails closed"
        );
    }

    #[test]
    fn forward_and_backward_cursor_pagination_handles_asc_desc_and_instant_tiebreaks() {
        let records = vec![
            summary(
                "s-a",
                "ws-1",
                Some(1_700_000_001_000),
                SessionPublicStatus::Idle,
            ),
            summary(
                "s-b",
                "ws-1",
                Some(1_700_000_002_000),
                SessionPublicStatus::Idle,
            ),
            summary(
                "s-c",
                "ws-1",
                Some(1_700_000_002_000),
                SessionPublicStatus::Idle,
            ),
            summary(
                "s-d",
                "ws-1",
                Some(1_700_000_003_000),
                SessionPublicStatus::Idle,
            ),
            summary(
                "s-e",
                "ws-1",
                Some(1_700_000_004_000),
                SessionPublicStatus::Idle,
            ),
        ];

        let q1 =
            SessionSummaryQuery::for_workspace("ws-1", 2).with_order(SessionSummaryOrder::Desc);
        let p1 = evaluate_summary_records(records.clone(), &q1).unwrap();
        assert_eq!(
            p1.items()
                .iter()
                .map(|r| r.session_id().as_str())
                .collect::<Vec<_>>(),
            vec!["s-e", "s-d"]
        );
        assert!(!p1.has_prev() && p1.has_next());

        let c1 = SessionSummaryCursor::from_record(
            SessionSummaryOrder::Desc,
            SessionSummaryCursorDirection::After,
            p1.items().last().unwrap(),
        );
        let p2 =
            evaluate_summary_records(records.clone(), &q1.clone().with_cursor(Some(c1))).unwrap();
        assert_eq!(
            p2.items()
                .iter()
                .map(|r| r.session_id().as_str())
                .collect::<Vec<_>>(),
            vec!["s-c", "s-b"]
        );
        assert!(p2.has_prev() && p2.has_next());

        let c2 = SessionSummaryCursor::from_record(
            SessionSummaryOrder::Desc,
            SessionSummaryCursorDirection::After,
            p2.items().last().unwrap(),
        );
        let p3 =
            evaluate_summary_records(records.clone(), &q1.clone().with_cursor(Some(c2))).unwrap();
        assert_eq!(
            p3.items()
                .iter()
                .map(|r| r.session_id().as_str())
                .collect::<Vec<_>>(),
            vec!["s-a"]
        );
        assert!(p3.has_prev() && !p3.has_next());

        let back_cursor = SessionSummaryCursor::from_record(
            SessionSummaryOrder::Desc,
            SessionSummaryCursorDirection::Before,
            p2.items().first().unwrap(),
        );
        let back =
            evaluate_summary_records(records.clone(), &q1.with_cursor(Some(back_cursor))).unwrap();
        assert_eq!(
            back.items()
                .iter()
                .map(|r| r.session_id().as_str())
                .collect::<Vec<_>>(),
            vec!["s-e", "s-d"]
        );
        assert!(!back.has_prev() && back.has_next());

        let asc_q =
            SessionSummaryQuery::for_workspace("ws-1", 3).with_order(SessionSummaryOrder::Asc);
        let asc_p1 = evaluate_summary_records(records.clone(), &asc_q).unwrap();
        assert_eq!(
            asc_p1
                .items()
                .iter()
                .map(|r| r.session_id().as_str())
                .collect::<Vec<_>>(),
            vec!["s-a", "s-b", "s-c"]
        );

        let wrong_order_cursor = SessionSummaryCursor::from_record(
            SessionSummaryOrder::Desc,
            SessionSummaryCursorDirection::After,
            asc_p1.items().last().unwrap(),
        );
        let err = evaluate_summary_records(records, &asc_q.with_cursor(Some(wrong_order_cursor)))
            .expect_err("order mismatch must fail closed");
        assert!(matches!(err, SessionRepositoryError::InvalidMutation(_)));
    }

    #[test]
    fn v2_unknown_created_time_fails_closed_only_when_matching_non_time_filters() {
        let legacy = summary("s-legacy", "ws-1", None, SessionPublicStatus::Terminated);
        let modern = summary(
            "s-modern",
            "ws-1",
            Some(1_700_000_005_000),
            SessionPublicStatus::Idle,
        );
        let records = vec![legacy, modern];

        let query = SessionSummaryQuery::for_workspace("ws-1", 10)
            .with_require_known_created_time(true)
            .with_created_bounds(None, Some(1_700_000_000_000_i128 * 1_000_000), None, None);

        let err = evaluate_summary_records(records.clone(), &query)
            .expect_err("unknown created_at row matches non-time filters -> fail closed");
        assert!(matches!(
            err,
            SessionRepositoryError::AuthorityUnavailable(_)
        ));

        let filtered =
            evaluate_summary_records(records, &query.with_status(SessionPublicStatus::Idle))
                .expect("unknown-time Terminated row excluded by status=Idle");
        assert_eq!(
            filtered
                .items()
                .iter()
                .map(|r| r.session_id().as_str())
                .collect::<Vec<_>>(),
            vec!["s-modern"]
        );
    }
}
