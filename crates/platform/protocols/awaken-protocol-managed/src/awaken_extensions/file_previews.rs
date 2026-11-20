// @formal surface requirement=resource.files.resource_lifecycle
// @formal reason: Route ownership only; the existing File application and Workspace policy own bytes and access.
//! Console input inspection, separate from the Anthropic Files surface.

use axum::Router;
use axum::handler::Handler;
use axum::routing::get;

/// The original File adapter supplies its scoped, bounded read handler. This
/// module owns only the Awaken namespace, exactly like Resource manifests.
pub fn file_preview_router<H, T, S>(handler: H) -> Router<S>
where
    H: Handler<T, S>,
    T: 'static,
    S: Clone + Send + Sync + 'static,
{
    Router::new().route("/v1/awaken/files/{id}/preview", get(handler))
}
