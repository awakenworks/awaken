// @formal surface requirement=product.admin_console.console_workflows
// @formal reason: SQLite durable compare-and-set persistence adapter for secret-free Workspace permission evaluation configurations.
use super::SqliteAdminStore;
use awaken_config_resolver::{
    PermissionStoreError, WorkspacePermissionConfiguration, WorkspacePermissionRepository,
    validate_permission_configuration_write, validate_stored_permission_configuration,
};

fn storage(error: impl std::fmt::Display) -> PermissionStoreError {
    PermissionStoreError::Storage(error.to_string())
}

#[async_trait::async_trait]
impl WorkspacePermissionRepository for SqliteAdminStore {
    async fn get_permission_configuration(
        &self,
        workspace: &str,
    ) -> Result<Option<WorkspacePermissionConfiguration>, PermissionStoreError> {
        let row: Option<(i64, String)> = sqlx::query_as(
            "SELECT revision,data FROM admin_permission_configuration WHERE workspace_id=?1",
        )
        .bind(workspace)
        .fetch_optional(&self.pool)
        .await
        .map_err(storage)?;
        row.map(|(revision, data)| {
            let revision = u64::try_from(revision).map_err(storage)?;
            let value: WorkspacePermissionConfiguration =
                serde_json::from_str(&data).map_err(storage)?;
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
        let data = serde_json::to_string(next).map_err(storage)?;
        let revision = i64::try_from(next.revision).map_err(storage)?;
        let expected = i64::try_from(expected).map_err(storage)?;
        let query = if expected == 0 {
            sqlx::query(
                "INSERT INTO admin_permission_configuration(workspace_id,revision,data) \
                 VALUES(?1,?2,?3) ON CONFLICT(workspace_id) DO NOTHING",
            )
            .bind(&next.workspace_id)
            .bind(revision)
            .bind(data)
        } else {
            sqlx::query(
                "UPDATE admin_permission_configuration SET revision=?2,data=?3 \
                 WHERE workspace_id=?1 AND revision=?4",
            )
            .bind(&next.workspace_id)
            .bind(revision)
            .bind(data)
            .bind(expected)
        };
        let changed = query.execute(&self.pool).await.map_err(storage)?;
        if changed.rows_affected() != 1 {
            return Err(PermissionStoreError::Conflict);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use awaken_runtime_contract::permission_evaluation::{
        AutoEvaluationConfig, AutoEvaluationMode, EvaluatorBackendConfig, EvaluatorBackendKind,
        PermissionConfiguration, SystemOneThresholds,
    };

    #[tokio::test]
    async fn sqlite_permission_configuration_cas_and_restart() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("permission.sqlite");
        let store = SqliteAdminStore::open(path.to_str().unwrap())
            .await
            .unwrap();
        let cfg = PermissionConfiguration {
            auto_evaluation: AutoEvaluationConfig {
                mode: AutoEvaluationMode::SystemOne,
                primary: Some(EvaluatorBackendConfig {
                    kind: EvaluatorBackendKind::SystemOne,
                    model_ref: "typesafe:jev-latest".into(),
                    timeout_ms: 1_500,
                    thresholds: SystemOneThresholds::default(),
                }),
                ..Default::default()
            },
        };
        let rev1 = WorkspacePermissionConfiguration::new("ws_a".into())
            .updated(0, cfg.clone())
            .unwrap();
        store.put_permission_configuration(0, &rev1).await.unwrap();
        assert_eq!(
            store.put_permission_configuration(0, &rev1).await,
            Err(PermissionStoreError::Conflict)
        );
        drop(store);

        let reopened = SqliteAdminStore::open(path.to_str().unwrap())
            .await
            .unwrap();
        let loaded = reopened
            .get_permission_configuration("ws_a")
            .await
            .unwrap()
            .expect("persisted row");
        assert_eq!(loaded.revision, 1);
        assert_eq!(loaded.config, cfg);
        assert!(
            reopened
                .get_permission_configuration("ws_b")
                .await
                .unwrap()
                .is_none()
        );
    }
}
