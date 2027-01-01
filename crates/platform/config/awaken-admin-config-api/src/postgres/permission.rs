// @formal surface requirement=product.admin_console.console_workflows
// @formal reason: PostgreSQL durable compare-and-set persistence adapter for secret-free Workspace permission evaluation configurations.
use super::PostgresAdminStore;
use awaken_config_resolver::{
    PermissionStoreError, WorkspacePermissionConfiguration, WorkspacePermissionRepository,
    validate_permission_configuration_write, validate_stored_permission_configuration,
};
use sqlx::Row;
use sqlx::types::Json;

fn storage(error: impl std::fmt::Display) -> PermissionStoreError {
    PermissionStoreError::Storage(error.to_string())
}

#[async_trait::async_trait]
impl WorkspacePermissionRepository for PostgresAdminStore {
    async fn get_permission_configuration(
        &self,
        workspace: &str,
    ) -> Result<Option<WorkspacePermissionConfiguration>, PermissionStoreError> {
        let row = sqlx::query(
            "SELECT revision,data FROM admin_permission_configuration WHERE workspace_id=$1",
        )
        .bind(workspace)
        .fetch_optional(&self.pool)
        .await
        .map_err(storage)?;
        row.map(|row| {
            let revision: i64 = row.try_get("revision").map_err(storage)?;
            let revision = u64::try_from(revision).map_err(storage)?;
            let Json(value): Json<WorkspacePermissionConfiguration> =
                row.try_get("data").map_err(storage)?;
            validate_stored_permission_configuration(workspace, revision, &value)?;
            Ok(value)
        })
        .transpose()
    }

    async fn put_permission_configuration(
        &self,
        expected: u64,
        next: &WorkspacePermissionConfiguration,
    ) -> Result<(), PermissionStoreError> {
        validate_permission_configuration_write(expected, next)?;
        let expected = i64::try_from(expected).map_err(storage)?;
        let revision = i64::try_from(next.revision).map_err(storage)?;
        let query = if expected == 0 {
            sqlx::query(
                "INSERT INTO admin_permission_configuration(workspace_id,revision,data) \
                 VALUES($1,$2,$3) ON CONFLICT(workspace_id) DO NOTHING",
            )
            .bind(&next.workspace_id)
            .bind(revision)
            .bind(Json(next))
        } else {
            sqlx::query(
                "UPDATE admin_permission_configuration SET revision=$2,data=$3 \
                 WHERE workspace_id=$1 AND revision=$4",
            )
            .bind(&next.workspace_id)
            .bind(revision)
            .bind(Json(next))
            .bind(expected)
        };
        let result = query.execute(&self.pool).await.map_err(storage)?;
        if result.rows_affected() != 1 {
            return Err(PermissionStoreError::Conflict);
        }
        Ok(())
    }
}
