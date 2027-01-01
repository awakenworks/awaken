// @formal surface requirement=session.lifecycle.session_state
// @formal reason: Pure in-memory reference evaluator for SessionRepositoryReads::list_page used as the conformance oracle; durable SQL backends execute catalog pushdown instead.
//! In-memory reference evaluator for [`crate::SessionRepositoryReads::list_page`].
//!
//! Production SQLite and PostgreSQL repositories execute catalog pushdown over
//! SQL. This module remains the executable specification and conformance oracle
//! that every backend must match bit-for-bit.

use std::cmp::Ordering;

use super::page_query::{
    SessionPage, SessionPageCursor, SessionPageCursorDirection, SessionPageOrder, SessionPageQuery,
    SessionPageSortField, session_agent_pin, session_deployment_id,
    session_effective_created_at_nanos, session_effective_updated_at_nanos,
    session_memory_store_ids, session_owner_tenant_id, session_owner_user_id,
};
use crate::state::{PersistedSession, SessionPrivateBinding, SessionRepositoryError};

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
    if let Some(cursor) = query.cursor() {
        if cursor.order() != query.order() {
            return Err(SessionRepositoryError::InvalidMutation(
                "session pagination cursor order does not match the requested order".into(),
            ));
        }
        if cursor.sort_field() != query.sort_field() {
            return Err(SessionRepositoryError::InvalidMutation(
                "session pagination cursor sort field does not match the requested sort field"
                    .into(),
            ));
        }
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
    non_time_matched
        .sort_by(|left, right| compare_ordered(left, right, query.sort_field(), query.order()));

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
    if let Some(expected_owner_user) = query.owner_user_id()
        && session_owner_user_id(session) != Some(expected_owner_user)
    {
        return false;
    }
    if let Some(expected_owner_tenant) = query.owner_tenant_id()
        && session_owner_tenant_id(session) != Some(expected_owner_tenant)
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

fn session_sort_nanos(session: &PersistedSession, sort_field: SessionPageSortField) -> i128 {
    match sort_field {
        SessionPageSortField::CreatedAt => session_effective_created_at_nanos(session),
        SessionPageSortField::UpdatedAt => session_effective_updated_at_nanos(session),
    }
}

fn compare_ordered(
    left: &PersistedSession,
    right: &PersistedSession,
    sort_field: SessionPageSortField,
    order: SessionPageOrder,
) -> Ordering {
    let base = session_sort_nanos(left, sort_field)
        .cmp(&session_sort_nanos(right, sort_field))
        .then_with(|| left.session_id.as_str().cmp(right.session_id.as_str()));
    match order {
        SessionPageOrder::Asc => base,
        SessionPageOrder::Desc => base.reverse(),
    }
}

fn compare_against_cursor(session: &PersistedSession, cursor: &SessionPageCursor) -> Ordering {
    let base = session_sort_nanos(session, cursor.sort_field())
        .cmp(&cursor.sort_at_nanos())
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
