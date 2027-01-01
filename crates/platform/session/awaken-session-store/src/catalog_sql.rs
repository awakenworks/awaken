// @formal surface requirement=store.backends.schema_and_adapter_conformance
// @formal reason: Derived catalog index and MemoryStore reference sync/pushdown shared by SQLite and PostgreSQL; reads authoritative PersistedSession rows via INNER JOIN without mutating Session authority or widening scope/visibility.
//! Derived catalog index (`managed_session_catalog`) and MemoryStore resource
//! reference index (`managed_session_memory_store_reference`) for
//! [`awaken_session_contract::SessionRepositoryReads::list_page`].

use awaken_session_contract::{
    PersistedSession, SessionPage, SessionPageCursorDirection, SessionPageOrder, SessionPageQuery,
    SessionPageSortField, SessionPrivateBinding, SessionPublicStatus, SessionRepositoryError,
    private_binding_canonical_key, session_agent_pin, session_deployment_id,
    session_effective_created_at_ms, session_effective_created_at_nanos,
    session_effective_updated_at_ms, session_effective_updated_at_nanos, session_memory_store_ids,
    session_owner_tenant_id, session_owner_user_id,
};
use sqlx::{Database, Encode, QueryBuilder, Row, Type};

use crate::{EncodedSessionRow, corrupt, decode, storage};

const NANOS_PER_MS: i128 = 1_000_000;

pub(crate) fn status_str(status: SessionPublicStatus) -> &'static str {
    match status {
        SessionPublicStatus::Idle => "idle",
        SessionPublicStatus::Running => "running",
        SessionPublicStatus::Rescheduling => "rescheduling",
        SessionPublicStatus::Terminated => "terminated",
    }
}

#[derive(Clone, Copy)]
enum CursorComparison {
    Greater,
    Less,
}

#[derive(Clone, Copy)]
enum BoundSatisfiability {
    AlwaysFalse,
    AlwaysTrue,
    Bound(i64),
}

fn clamp_gt_ms(bound_nanos: i128) -> BoundSatisfiability {
    let q = bound_nanos.div_euclid(NANOS_PER_MS);
    if q >= i128::from(i64::MAX) {
        BoundSatisfiability::AlwaysFalse
    } else if q < i128::from(i64::MIN) {
        BoundSatisfiability::AlwaysTrue
    } else {
        BoundSatisfiability::Bound(q as i64)
    }
}

fn clamp_gte_ms(bound_nanos: i128) -> BoundSatisfiability {
    let ceil_q = (bound_nanos + (NANOS_PER_MS - 1)).div_euclid(NANOS_PER_MS);
    if ceil_q > i128::from(i64::MAX) {
        BoundSatisfiability::AlwaysFalse
    } else if ceil_q <= i128::from(i64::MIN) {
        BoundSatisfiability::AlwaysTrue
    } else {
        BoundSatisfiability::Bound(ceil_q as i64)
    }
}

fn clamp_lt_ms(bound_nanos: i128) -> BoundSatisfiability {
    let ceil_q = (bound_nanos + (NANOS_PER_MS - 1)).div_euclid(NANOS_PER_MS);
    if ceil_q <= i128::from(i64::MIN) {
        BoundSatisfiability::AlwaysFalse
    } else if ceil_q > i128::from(i64::MAX) {
        BoundSatisfiability::AlwaysTrue
    } else {
        BoundSatisfiability::Bound(ceil_q as i64)
    }
}

fn clamp_lte_ms(bound_nanos: i128) -> BoundSatisfiability {
    let q = bound_nanos.div_euclid(NANOS_PER_MS);
    if q < i128::from(i64::MIN) {
        BoundSatisfiability::AlwaysFalse
    } else if q >= i128::from(i64::MAX) {
        BoundSatisfiability::AlwaysTrue
    } else {
        BoundSatisfiability::Bound(q as i64)
    }
}

fn push_non_time_filters<DB>(builder: &mut QueryBuilder<DB>, query: &SessionPageQuery) -> bool
where
    DB: Database,
    for<'q> &'q str: Encode<'q, DB> + Type<DB>,
    for<'q> String: Encode<'q, DB> + Type<DB>,
    for<'q> i64: Encode<'q, DB> + Type<DB>,
{
    builder
        .push("c.scope_id = ")
        .push_bind(query.workspace_id());
    match query.private_binding() {
        Some(binding) => {
            builder
                .push(" AND c.private_binding_key = ")
                .push_bind(private_binding_canonical_key(binding));
        }
        None => {
            builder.push(" AND c.private_binding_key IS NULL");
        }
    }
    if !query.include_archived() {
        builder.push(" AND c.is_archived = 0");
    }
    if let Some(agent_id) = query.agent_id() {
        builder.push(" AND c.agent_id = ").push_bind(agent_id);
        if let Some(version) = query.agent_version() {
            let Ok(version) = i64::try_from(version) else {
                return false;
            };
            builder.push(" AND c.agent_version = ").push_bind(version);
        }
    }
    if let Some(deployment_id) = query.deployment_id() {
        builder
            .push(" AND c.deployment_id = ")
            .push_bind(deployment_id);
    }
    if let Some(memory_store_id) = query.memory_store_id() {
        builder
            .push(" AND EXISTS (SELECT 1 FROM managed_session_memory_store_reference r WHERE r.session_id = c.session_id AND r.memory_store_id = ")
            .push_bind(memory_store_id)
            .push(")");
    }
    if let Some(owner_user_id) = query.owner_user_id() {
        builder
            .push(" AND c.owner_user_id = ")
            .push_bind(owner_user_id);
    }
    if let Some(owner_tenant_id) = query.owner_tenant_id() {
        builder
            .push(" AND c.owner_tenant_id = ")
            .push_bind(owner_tenant_id);
    }
    if !query.statuses().is_empty() {
        builder.push(" AND c.status IN (");
        let mut separated = builder.separated(", ");
        for status in query.statuses() {
            separated.push_bind(status_str(*status));
        }
        separated.push_unseparated(")");
    }
    true
}

fn push_time_filters<DB>(builder: &mut QueryBuilder<DB>, query: &SessionPageQuery) -> bool
where
    DB: Database,
    for<'q> i64: Encode<'q, DB> + Type<DB>,
{
    if let Some(bound) = query.created_gt_nanos() {
        match clamp_gt_ms(bound) {
            BoundSatisfiability::AlwaysFalse => return false,
            BoundSatisfiability::AlwaysTrue => {}
            BoundSatisfiability::Bound(ms) => {
                builder.push(" AND c.sort_created_at_ms > ").push_bind(ms);
            }
        }
    }
    if let Some(bound) = query.created_gte_nanos() {
        match clamp_gte_ms(bound) {
            BoundSatisfiability::AlwaysFalse => return false,
            BoundSatisfiability::AlwaysTrue => {}
            BoundSatisfiability::Bound(ms) => {
                builder.push(" AND c.sort_created_at_ms >= ").push_bind(ms);
            }
        }
    }
    if let Some(bound) = query.created_lt_nanos() {
        match clamp_lt_ms(bound) {
            BoundSatisfiability::AlwaysFalse => return false,
            BoundSatisfiability::AlwaysTrue => {}
            BoundSatisfiability::Bound(ms) => {
                builder.push(" AND c.sort_created_at_ms < ").push_bind(ms);
            }
        }
    }
    if let Some(bound) = query.created_lte_nanos() {
        match clamp_lte_ms(bound) {
            BoundSatisfiability::AlwaysFalse => return false,
            BoundSatisfiability::AlwaysTrue => {}
            BoundSatisfiability::Bound(ms) => {
                builder.push(" AND c.sort_created_at_ms <= ").push_bind(ms);
            }
        }
    }
    true
}

fn sort_column(sort_field: SessionPageSortField) -> &'static str {
    match sort_field {
        SessionPageSortField::CreatedAt => "c.sort_created_at_ms",
        SessionPageSortField::UpdatedAt => "c.sort_updated_at_ms",
    }
}

fn session_sort_nanos(session: &PersistedSession, sort_field: SessionPageSortField) -> i128 {
    match sort_field {
        SessionPageSortField::CreatedAt => session_effective_created_at_nanos(session),
        SessionPageSortField::UpdatedAt => session_effective_updated_at_nanos(session),
    }
}

fn push_tuple_bound<DB>(
    builder: &mut QueryBuilder<DB>,
    sort_field: SessionPageSortField,
    bound_nanos: i128,
    bound_id: &str,
    cmp: CursorComparison,
) -> bool
where
    DB: Database,
    for<'q> &'q str: Encode<'q, DB> + Type<DB>,
    for<'q> i64: Encode<'q, DB> + Type<DB>,
{
    let col = sort_column(sort_field);
    let q = bound_nanos.div_euclid(NANOS_PER_MS);
    let r = bound_nanos.rem_euclid(NANOS_PER_MS);
    match cmp {
        CursorComparison::Greater => {
            if q > i128::from(i64::MAX) || (q == i128::from(i64::MAX) && r > 0) {
                return false;
            }
            if q < i128::from(i64::MIN) {
                return true;
            }
            let ms = q as i64;
            if r == 0 {
                builder
                    .push(" AND (")
                    .push(col)
                    .push(", c.session_id) > (")
                    .push_bind(ms)
                    .push(", ")
                    .push_bind(bound_id)
                    .push(")");
            } else {
                builder.push(" AND ").push(col).push(" > ").push_bind(ms);
            }
            true
        }
        CursorComparison::Less => {
            if q < i128::from(i64::MIN) {
                return false;
            }
            if q > i128::from(i64::MAX) {
                return true;
            }
            let ms = q as i64;
            if r == 0 {
                builder
                    .push(" AND (")
                    .push(col)
                    .push(", c.session_id) < (")
                    .push_bind(ms)
                    .push(", ")
                    .push_bind(bound_id)
                    .push(")");
            } else {
                builder.push(" AND ").push(col).push(" <= ").push_bind(ms);
            }
            true
        }
    }
}

fn cursor_comparison(
    order: SessionPageOrder,
    direction: SessionPageCursorDirection,
) -> CursorComparison {
    match (order, direction) {
        (SessionPageOrder::Asc, SessionPageCursorDirection::After)
        | (SessionPageOrder::Desc, SessionPageCursorDirection::Before) => CursorComparison::Greater,
        (SessionPageOrder::Asc, SessionPageCursorDirection::Before)
        | (SessionPageOrder::Desc, SessionPageCursorDirection::After) => CursorComparison::Less,
    }
}

fn order_clause(
    sort_field: SessionPageSortField,
    order: SessionPageOrder,
    reversed: bool,
) -> &'static str {
    let asc = matches!(order, SessionPageOrder::Asc) ^ reversed;
    match (sort_field, asc) {
        (SessionPageSortField::CreatedAt, true) => {
            " ORDER BY c.sort_created_at_ms ASC, c.session_id ASC LIMIT "
        }
        (SessionPageSortField::CreatedAt, false) => {
            " ORDER BY c.sort_created_at_ms DESC, c.session_id DESC LIMIT "
        }
        (SessionPageSortField::UpdatedAt, true) => {
            " ORDER BY c.sort_updated_at_ms ASC, c.session_id ASC LIMIT "
        }
        (SessionPageSortField::UpdatedAt, false) => {
            " ORDER BY c.sort_updated_at_ms DESC, c.session_id DESC LIMIT "
        }
    }
}

fn validate_query(query: &SessionPageQuery) -> Result<bool, SessionRepositoryError> {
    if let Some(binding) = query.private_binding()
        && binding.workspace_id() != query.workspace_id()
    {
        return Ok(false);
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
    Ok(true)
}

#[derive(PartialEq, Eq)]
pub(crate) struct ExpectedCatalogRow<'a> {
    pub(crate) scope_id: &'a str,
    pub(crate) sort_created_at_ms: i64,
    pub(crate) sort_updated_at_ms: i64,
    pub(crate) created_at_known: i64,
    pub(crate) is_archived: i64,
    pub(crate) status: &'static str,
    pub(crate) agent_id: Option<&'a str>,
    pub(crate) agent_version: Option<i64>,
    pub(crate) deployment_id: Option<&'a str>,
    pub(crate) private_binding_key: Option<String>,
    pub(crate) owner_user_id: Option<&'a str>,
    pub(crate) owner_tenant_id: Option<&'a str>,
}

pub(crate) fn expected_catalog_row<'a>(
    owner_scope: &'a str,
    session: &'a PersistedSession,
) -> Result<Option<ExpectedCatalogRow<'a>>, SessionRepositoryError> {
    if session.is_hidden() {
        return Ok(None);
    }
    let sort_created_at_ms =
        i64::try_from(session_effective_created_at_ms(session)).unwrap_or(i64::MAX);
    let sort_updated_at_ms =
        i64::try_from(session_effective_updated_at_ms(session)).unwrap_or(i64::MAX);
    let created_at_known = i64::from(session.created_at_unix_ms.is_some());
    let is_archived = i64::from(session.archived_at().is_some());
    let (agent_id, agent_version) = session_agent_pin(session);
    let agent_version = agent_version
        .map(i64::try_from)
        .transpose()
        .map_err(corrupt)?;
    let deployment_id = session_deployment_id(session);
    let private_binding_key = SessionPrivateBinding::of(session).map(private_binding_canonical_key);
    let owner_user_id = session_owner_user_id(session);
    let owner_tenant_id = session_owner_tenant_id(session);
    Ok(Some(ExpectedCatalogRow {
        scope_id: owner_scope,
        sort_created_at_ms,
        sort_updated_at_ms,
        created_at_known,
        is_archived,
        status: status_str(session.public_status()),
        agent_id,
        agent_version,
        deployment_id,
        private_binding_key,
        owner_user_id,
        owner_tenant_id,
    }))
}

pub(crate) async fn sync_sqlite_with_previous(
    tx: &mut sqlx::SqliteConnection,
    owner_scope: &str,
    previous: Option<&PersistedSession>,
    session: &PersistedSession,
) -> Result<(), SessionRepositoryError> {
    let next_memory_stores = session_memory_store_ids(session);
    let memory_stores_unchanged =
        previous.is_some_and(|prev| session_memory_store_ids(prev) == next_memory_stores);
    if !memory_stores_unchanged {
        sqlx::query("DELETE FROM managed_session_memory_store_reference WHERE session_id = ?1")
            .bind(session.session_id.as_str())
            .execute(&mut *tx)
            .await
            .map_err(storage)?;
        for memory_store_id in next_memory_stores {
            sqlx::query(
                "INSERT INTO managed_session_memory_store_reference (session_id, memory_store_id) \
                 VALUES (?1, ?2)",
            )
            .bind(session.session_id.as_str())
            .bind(memory_store_id)
            .execute(&mut *tx)
            .await
            .map_err(storage)?;
        }
    }

    let expected = expected_catalog_row(owner_scope, session)?;
    if let Some(prev) = previous
        && expected_catalog_row(owner_scope, prev)? == expected
    {
        return Ok(());
    }
    let Some(row) = expected else {
        sqlx::query("DELETE FROM managed_session_catalog WHERE session_id = ?1")
            .bind(session.session_id.as_str())
            .execute(&mut *tx)
            .await
            .map_err(storage)?;
        return Ok(());
    };
    sqlx::query(
        "INSERT INTO managed_session_catalog (\
            session_id, scope_id, sort_created_at_ms, sort_updated_at_ms, created_at_known, \
            is_archived, status, agent_id, agent_version, deployment_id, private_binding_key, \
            owner_user_id, owner_tenant_id\
         ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13) \
         ON CONFLICT (session_id) DO UPDATE SET \
            scope_id = excluded.scope_id, \
            sort_created_at_ms = excluded.sort_created_at_ms, \
            sort_updated_at_ms = excluded.sort_updated_at_ms, \
            created_at_known = excluded.created_at_known, \
            is_archived = excluded.is_archived, \
            status = excluded.status, \
            agent_id = excluded.agent_id, \
            agent_version = excluded.agent_version, \
            deployment_id = excluded.deployment_id, \
            private_binding_key = excluded.private_binding_key, \
            owner_user_id = excluded.owner_user_id, \
            owner_tenant_id = excluded.owner_tenant_id",
    )
    .bind(session.session_id.as_str())
    .bind(row.scope_id)
    .bind(row.sort_created_at_ms)
    .bind(row.sort_updated_at_ms)
    .bind(row.created_at_known)
    .bind(row.is_archived)
    .bind(row.status)
    .bind(row.agent_id)
    .bind(row.agent_version)
    .bind(row.deployment_id)
    .bind(row.private_binding_key)
    .bind(row.owner_user_id)
    .bind(row.owner_tenant_id)
    .execute(&mut *tx)
    .await
    .map_err(storage)?;
    Ok(())
}

pub(crate) async fn sync_postgres_with_previous(
    tx: &mut sqlx::PgConnection,
    owner_scope: &str,
    previous: Option<&PersistedSession>,
    session: &PersistedSession,
) -> Result<(), SessionRepositoryError> {
    let next_memory_stores = session_memory_store_ids(session);
    let memory_stores_unchanged =
        previous.is_some_and(|prev| session_memory_store_ids(prev) == next_memory_stores);
    if !memory_stores_unchanged {
        sqlx::query("DELETE FROM managed_session_memory_store_reference WHERE session_id = $1")
            .bind(session.session_id.as_str())
            .execute(&mut *tx)
            .await
            .map_err(storage)?;
        for memory_store_id in next_memory_stores {
            sqlx::query(
                "INSERT INTO managed_session_memory_store_reference (session_id, memory_store_id) \
                 VALUES ($1, $2)",
            )
            .bind(session.session_id.as_str())
            .bind(memory_store_id)
            .execute(&mut *tx)
            .await
            .map_err(storage)?;
        }
    }

    let expected = expected_catalog_row(owner_scope, session)?;
    if let Some(prev) = previous
        && expected_catalog_row(owner_scope, prev)? == expected
    {
        return Ok(());
    }
    let Some(row) = expected else {
        sqlx::query("DELETE FROM managed_session_catalog WHERE session_id = $1")
            .bind(session.session_id.as_str())
            .execute(&mut *tx)
            .await
            .map_err(storage)?;
        return Ok(());
    };
    sqlx::query(
        "INSERT INTO managed_session_catalog (\
            session_id, scope_id, sort_created_at_ms, sort_updated_at_ms, created_at_known, \
            is_archived, status, agent_id, agent_version, deployment_id, private_binding_key, \
            owner_user_id, owner_tenant_id\
         ) VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13) \
         ON CONFLICT (session_id) DO UPDATE SET \
            scope_id = excluded.scope_id, \
            sort_created_at_ms = excluded.sort_created_at_ms, \
            sort_updated_at_ms = excluded.sort_updated_at_ms, \
            created_at_known = excluded.created_at_known, \
            is_archived = excluded.is_archived, \
            status = excluded.status, \
            agent_id = excluded.agent_id, \
            agent_version = excluded.agent_version, \
            deployment_id = excluded.deployment_id, \
            private_binding_key = excluded.private_binding_key, \
            owner_user_id = excluded.owner_user_id, \
            owner_tenant_id = excluded.owner_tenant_id",
    )
    .bind(session.session_id.as_str())
    .bind(row.scope_id)
    .bind(row.sort_created_at_ms)
    .bind(row.sort_updated_at_ms)
    .bind(row.created_at_known)
    .bind(row.is_archived)
    .bind(row.status)
    .bind(row.agent_id)
    .bind(row.agent_version)
    .bind(row.deployment_id)
    .bind(row.private_binding_key)
    .bind(row.owner_user_id)
    .bind(row.owner_tenant_id)
    .execute(&mut *tx)
    .await
    .map_err(storage)?;
    Ok(())
}

const SELECT_SQLITE_JOIN: &str = "SELECT m.aggregate_json, m.revision \
    FROM managed_session_catalog c \
    INNER JOIN managed_session m ON m.session_id = c.session_id \
    WHERE ";

const SELECT_POSTGRES_JOIN: &str = "SELECT \
    managed_session_expand(m.session_id, m.revision, m.aggregate_json) AS aggregate_json, \
    m.revision \
    FROM managed_session_catalog c \
    INNER JOIN managed_session m ON m.session_id = c.session_id \
    WHERE ";

pub(crate) async fn list_page_sqlite(
    pool: &awaken_sqlite_pool::EmbeddedPool,
    query: &SessionPageQuery,
) -> Result<SessionPage, SessionRepositoryError> {
    if !validate_query(query)? {
        return Ok(SessionPage::default());
    }
    if query.require_known_created_time() && query.has_time_predicate() {
        let mut check =
            QueryBuilder::<sqlx::Sqlite>::new("SELECT 1 FROM managed_session_catalog c WHERE ");
        if !push_non_time_filters(&mut check, query) {
            return Ok(SessionPage::default());
        }
        check.push(" AND c.created_at_known = 0 LIMIT 1");
        if check
            .build()
            .fetch_optional(pool)
            .await
            .map_err(storage)?
            .is_some()
        {
            return Err(SessionRepositoryError::AuthorityUnavailable(
                "historical Session time is unknown; time-filtered results cannot be completed"
                    .into(),
            ));
        }
    }
    if query.limit() == 0 {
        return Ok(SessionPage::default());
    }

    let is_before = query
        .cursor()
        .is_some_and(|c| c.direction() == SessionPageCursorDirection::Before);
    let fetch_limit = i64::try_from(query.limit().saturating_add(1)).unwrap_or(i64::MAX);

    let mut qb = QueryBuilder::<sqlx::Sqlite>::new(SELECT_SQLITE_JOIN);
    if !push_non_time_filters(&mut qb, query) || !push_time_filters(&mut qb, query) {
        return Ok(SessionPage::default());
    }
    if let Some(cursor) = query.cursor()
        && !push_tuple_bound(
            &mut qb,
            query.sort_field(),
            cursor.sort_at_nanos(),
            cursor.session_id().as_str(),
            cursor_comparison(query.order(), cursor.direction()),
        )
    {
        return Ok(SessionPage::default());
    }
    qb.push(order_clause(query.sort_field(), query.order(), is_before))
        .push_bind(fetch_limit);

    let raw_rows = qb.build().fetch_all(pool).await.map_err(storage)?;
    let has_more_in_scan_dir = raw_rows.len() > query.limit();
    let mut items: Vec<PersistedSession> = raw_rows
        .iter()
        .take(query.limit())
        .map(|row| {
            let aggregate_json: String = row.try_get("aggregate_json").map_err(storage)?;
            let revision: i64 = row.try_get("revision").map_err(storage)?;
            decode(EncodedSessionRow {
                aggregate_json,
                revision,
            })
            .map_err(corrupt)
        })
        .collect::<Result<_, _>>()?;
    if is_before {
        items.reverse();
    }

    let (has_prev, has_next) = if items.is_empty() {
        (false, false)
    } else if query.cursor().is_none() {
        (false, has_more_in_scan_dir)
    } else if is_before {
        let last = items.last().expect("non-empty items");
        let mut probe =
            QueryBuilder::<sqlx::Sqlite>::new("SELECT 1 FROM managed_session_catalog c WHERE ");
        let has_next = push_non_time_filters(&mut probe, query)
            && push_time_filters(&mut probe, query)
            && push_tuple_bound(
                &mut probe,
                query.sort_field(),
                session_sort_nanos(last, query.sort_field()),
                last.session_id.as_str(),
                cursor_comparison(query.order(), SessionPageCursorDirection::After),
            )
            && {
                probe.push(" LIMIT 1");
                probe
                    .build()
                    .fetch_optional(pool)
                    .await
                    .map_err(storage)?
                    .is_some()
            };
        (has_more_in_scan_dir, has_next)
    } else {
        let first = items.first().expect("non-empty items");
        let mut probe =
            QueryBuilder::<sqlx::Sqlite>::new("SELECT 1 FROM managed_session_catalog c WHERE ");
        let has_prev = push_non_time_filters(&mut probe, query)
            && push_time_filters(&mut probe, query)
            && push_tuple_bound(
                &mut probe,
                query.sort_field(),
                session_sort_nanos(first, query.sort_field()),
                first.session_id.as_str(),
                cursor_comparison(query.order(), SessionPageCursorDirection::Before),
            )
            && {
                probe.push(" LIMIT 1");
                probe
                    .build()
                    .fetch_optional(pool)
                    .await
                    .map_err(storage)?
                    .is_some()
            };
        (has_prev, has_more_in_scan_dir)
    };

    Ok(SessionPage::new(items, has_prev, has_next))
}

pub(crate) async fn list_page_postgres(
    pool: &sqlx::PgPool,
    query: &SessionPageQuery,
) -> Result<SessionPage, SessionRepositoryError> {
    if !validate_query(query)? {
        return Ok(SessionPage::default());
    }
    if query.require_known_created_time() && query.has_time_predicate() {
        let mut check =
            QueryBuilder::<sqlx::Postgres>::new("SELECT 1 FROM managed_session_catalog c WHERE ");
        if !push_non_time_filters(&mut check, query) {
            return Ok(SessionPage::default());
        }
        check.push(" AND c.created_at_known = 0 LIMIT 1");
        if check
            .build()
            .fetch_optional(pool)
            .await
            .map_err(storage)?
            .is_some()
        {
            return Err(SessionRepositoryError::AuthorityUnavailable(
                "historical Session time is unknown; time-filtered results cannot be completed"
                    .into(),
            ));
        }
    }
    if query.limit() == 0 {
        return Ok(SessionPage::default());
    }

    let is_before = query
        .cursor()
        .is_some_and(|c| c.direction() == SessionPageCursorDirection::Before);
    let fetch_limit = i64::try_from(query.limit().saturating_add(1)).unwrap_or(i64::MAX);

    let mut qb = QueryBuilder::<sqlx::Postgres>::new(SELECT_POSTGRES_JOIN);
    if !push_non_time_filters(&mut qb, query) || !push_time_filters(&mut qb, query) {
        return Ok(SessionPage::default());
    }
    if let Some(cursor) = query.cursor()
        && !push_tuple_bound(
            &mut qb,
            query.sort_field(),
            cursor.sort_at_nanos(),
            cursor.session_id().as_str(),
            cursor_comparison(query.order(), cursor.direction()),
        )
    {
        return Ok(SessionPage::default());
    }
    qb.push(order_clause(query.sort_field(), query.order(), is_before))
        .push_bind(fetch_limit);

    let raw_rows = qb.build().fetch_all(pool).await.map_err(storage)?;
    let has_more_in_scan_dir = raw_rows.len() > query.limit();
    let mut items: Vec<PersistedSession> = raw_rows
        .iter()
        .take(query.limit())
        .map(|row| {
            let aggregate_json: String = row.try_get("aggregate_json").map_err(storage)?;
            let revision: i64 = row.try_get("revision").map_err(storage)?;
            decode(EncodedSessionRow {
                aggregate_json,
                revision,
            })
            .map_err(corrupt)
        })
        .collect::<Result<_, _>>()?;
    if is_before {
        items.reverse();
    }

    let (has_prev, has_next) = if items.is_empty() {
        (false, false)
    } else if query.cursor().is_none() {
        (false, has_more_in_scan_dir)
    } else if is_before {
        let last = items.last().expect("non-empty items");
        let mut probe =
            QueryBuilder::<sqlx::Postgres>::new("SELECT 1 FROM managed_session_catalog c WHERE ");
        let has_next = push_non_time_filters(&mut probe, query)
            && push_time_filters(&mut probe, query)
            && push_tuple_bound(
                &mut probe,
                query.sort_field(),
                session_sort_nanos(last, query.sort_field()),
                last.session_id.as_str(),
                cursor_comparison(query.order(), SessionPageCursorDirection::After),
            )
            && {
                probe.push(" LIMIT 1");
                probe
                    .build()
                    .fetch_optional(pool)
                    .await
                    .map_err(storage)?
                    .is_some()
            };
        (has_more_in_scan_dir, has_next)
    } else {
        let first = items.first().expect("non-empty items");
        let mut probe =
            QueryBuilder::<sqlx::Postgres>::new("SELECT 1 FROM managed_session_catalog c WHERE ");
        let has_prev = push_non_time_filters(&mut probe, query)
            && push_time_filters(&mut probe, query)
            && push_tuple_bound(
                &mut probe,
                query.sort_field(),
                session_sort_nanos(first, query.sort_field()),
                first.session_id.as_str(),
                cursor_comparison(query.order(), SessionPageCursorDirection::Before),
            )
            && {
                probe.push(" LIMIT 1");
                probe
                    .build()
                    .fetch_optional(pool)
                    .await
                    .map_err(storage)?
                    .is_some()
            };
        (has_prev, has_more_in_scan_dir)
    };

    Ok(SessionPage::new(items, has_prev, has_next))
}
