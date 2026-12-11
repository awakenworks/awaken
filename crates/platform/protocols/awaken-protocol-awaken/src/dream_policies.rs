//! Awaken-only automatic Dream policy authoring. Anthropic's Managed Dream API
//! owns individual jobs; recurring policy is an Awaken control-plane extension.

use std::sync::Arc;

use crate::common::RequiredWorkspaceScope;
use awaken_session_dream_contract::{
    DreamPolicy, DreamPolicyApplication, DreamPolicyApplicationError, DreamPolicyConfig,
};
use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::routing::get;
use axum::{Json, Router};
use serde::Serialize;

pub fn dream_policy_router(application: Arc<dyn DreamPolicyApplication>) -> Router {
    Router::new()
        .route(
            "/v1/awaken/memory-stores/{id}/dream-policy",
            get(get_policy).put(put_policy),
        )
        .with_state(application)
}

#[derive(Debug, Serialize)]
struct DreamPolicyErrorBody {
    error: String,
}

type DreamPolicyRejection = (StatusCode, Json<DreamPolicyErrorBody>);

async fn get_policy(
    State(application): State<Arc<dyn DreamPolicyApplication>>,
    RequiredWorkspaceScope(workspace): RequiredWorkspaceScope,
    Path(memory_store_id): Path<String>,
) -> Result<Json<DreamPolicy>, DreamPolicyRejection> {
    application
        .policy(&workspace, &memory_store_id)
        .await
        .map(Json)
        .map_err(map_error)
}

async fn put_policy(
    State(application): State<Arc<dyn DreamPolicyApplication>>,
    RequiredWorkspaceScope(workspace): RequiredWorkspaceScope,
    Path(memory_store_id): Path<String>,
    Json(config): Json<DreamPolicyConfig>,
) -> Result<Json<DreamPolicy>, DreamPolicyRejection> {
    application
        .set_policy(&workspace, &memory_store_id, config)
        .await
        .map_err(map_error)?;
    application
        .policy(&workspace, &memory_store_id)
        .await
        .map(Json)
        .map_err(map_error)
}

fn map_error(error: DreamPolicyApplicationError) -> DreamPolicyRejection {
    let status = match &error {
        DreamPolicyApplicationError::BadRequest(_) => StatusCode::BAD_REQUEST,
        DreamPolicyApplicationError::NotFound => StatusCode::NOT_FOUND,
        DreamPolicyApplicationError::Conflict(_) => StatusCode::CONFLICT,
        DreamPolicyApplicationError::Unavailable(_) => StatusCode::SERVICE_UNAVAILABLE,
    };
    (
        status,
        Json(DreamPolicyErrorBody {
            error: error.to_string(),
        }),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use awaken_runtime_contract::runs::scope::WorkspaceScope;

    /// Exercise the extractor the way axum does, so absence is tested where it
    /// is actually decided rather than through a deleted helper function.
    async fn extract_scope(stamp: Option<&str>) -> Result<String, StatusCode> {
        use axum::extract::FromRequestParts;
        let mut parts = axum::http::Request::new(()).into_parts().0;
        if let Some(stamp) = stamp {
            parts.extensions.insert(WorkspaceScope(stamp.to_string()));
        }
        RequiredWorkspaceScope::from_request_parts(&mut parts, &())
            .await
            .map(|RequiredWorkspaceScope(scope)| scope)
            .map_err(|rejection| {
                use axum::response::IntoResponse;
                rejection.into_response().status()
            })
    }

    #[tokio::test]
    async fn workspace_scope_is_required_and_error_mapping_is_explicit() {
        assert_eq!(
            extract_scope(None).await.unwrap_err(),
            StatusCode::NOT_FOUND
        );
        assert_eq!(
            extract_scope(Some("")).await.unwrap_err(),
            StatusCode::NOT_FOUND
        );
        assert_eq!(
            extract_scope(Some("workspace-a")).await.unwrap(),
            "workspace-a"
        );

        assert_eq!(
            map_error(DreamPolicyApplicationError::BadRequest("bad".into())).0,
            StatusCode::BAD_REQUEST
        );
        assert_eq!(
            map_error(DreamPolicyApplicationError::NotFound).0,
            StatusCode::NOT_FOUND
        );
        assert_eq!(
            map_error(DreamPolicyApplicationError::Conflict("stale".into())).0,
            StatusCode::CONFLICT
        );
        assert_eq!(
            map_error(DreamPolicyApplicationError::Unavailable("offline".into())).0,
            StatusCode::SERVICE_UNAVAILABLE
        );
    }
}
