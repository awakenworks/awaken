// @formal surface obligation=session.owner_saved_atomically
// @formal reason: Ordinary and selected repository views reuse the same owner-only SQL;
// @formal reason: canonical mutation/receipt SQL remains in the original mutation owner.
//! The original owner lookup, without reading or decoding the Session root.
use super::PostgresManagedSessionRepository;
use crate::storage;
use awaken_session_contract::SessionRepositoryError;
use sqlx::Row as _;

impl PostgresManagedSessionRepository {
    pub(super) async fn owner_on<'e, E>(
        executor: E,
        session_id: &awaken_session_types::SessionId,
    ) -> Result<String, SessionRepositoryError>
    where
        E: sqlx::Executor<'e, Database = sqlx::Postgres>,
    {
        let row = sqlx::query("SELECT scope_id FROM managed_session WHERE session_id = $1")
            .bind(session_id.as_str())
            .fetch_optional(executor)
            .await
            .map_err(storage)?
            .ok_or(SessionRepositoryError::NotFound)?;
        row.try_get("scope_id").map_err(storage)
    }
}
