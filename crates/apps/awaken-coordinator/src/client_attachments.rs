// @formal surface requirement=runtime.permission.authority_never_widens
// @formal reason: Protocol-neutral frontend attachment upload/rollback adapter over the sole
// @formal reason: FileApplicationService and ManagedState SessionResource ports. Authority comes
// @formal reason: strictly from application_guard's verified WorkspaceScope + ResolvedResourceId
// @formal reason: (requires opt-in `thread.attachments.upload` and exact thread_id binding).
//! Protocol-neutral frontend thread attachment endpoints (`/v1/client/threads/{thread_id}/attachments`).
//!
//! Mounted exclusively on the `application_router` behind `application_guard`
//! (same auth domain as `/v1/ai-sdk/*` and `/v1/ag-ui/*`, never under `/v1/awaken/*`):
//! - `POST   /v1/client/threads/{thread_id}/attachments` — upload to standard Files store and mount as `SessionResource::File`
//! - `DELETE /v1/client/threads/{thread_id}/attachments/{resource_id}` — detach resource from the bound Session (failed-send rollback)

use std::sync::Arc;

use awaken_protocol_managed::types::resource::{
    FileResourceKind, ResourceAddParams, SessionResource,
};
use awaken_protocol_managed::{ManagedState, StateError, parse_idempotency_key_header};
use awaken_resource_contract::{FileApplicationService, ResourcePurgeError};
use awaken_runtime_contract::runs::RunErrorKind;
use awaken_runtime_contract::runs::scope::ResolvedResourceId;
use axum::extract::{DefaultBodyLimit, Multipart, Path, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{delete, post};
use axum::{Extension, Json, Router};
use serde::{Deserialize, Serialize};

use crate::application_access::{RequiredWorkspaceScope, problem};

const MAX_ATTACHMENT_BODY_BYTES: usize = 32 * 1024 * 1024;
/// Maximum number of file resources mounted on a single Session via the
/// frontend attachment endpoint. Prevents a leaked short-lived token from
/// looping unbounded uploads into object storage and the sandbox.
pub const MAX_ATTACHMENTS_PER_SESSION: usize = 32;
/// Maximum cumulative attachment payload size (128 MiB) mounted on a single
/// Session via the frontend attachment endpoint.
pub const MAX_ATTACHMENT_TOTAL_BYTES_PER_SESSION: u64 = 128 * 1024 * 1024;
const UPLOADS_MOUNT_PREFIX: &str = "/mnt/session/uploads";
/// Bounded retry schedule when an item-level attachment attach/detach races
/// against asynchronous Worker resource realization or an OCC revision bump.
/// Terminal/archived Sessions are checked before sleeping so they fail closed
/// immediately without waiting.
const RESOURCE_CONFLICT_RETRY_DELAYS_MS: &[u64] = &[25, 50, 100, 150, 200, 250, 250, 250, 250, 250];

/// Per-Session quota limits enforced by `POST /v1/client/threads/{thread_id}/attachments`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AttachmentQuotaLimits {
    pub max_count: usize,
    pub max_total_bytes: u64,
}

impl Default for AttachmentQuotaLimits {
    fn default() -> Self {
        Self {
            max_count: MAX_ATTACHMENTS_PER_SESSION,
            max_total_bytes: MAX_ATTACHMENT_TOTAL_BYTES_PER_SESSION,
        }
    }
}

/// Neutral delivery hint derived from the uploaded media type so frontend
/// clients know whether to pass the file to the model directly or by mount path.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum AttachmentDelivery {
    Image,
    Document,
    Mounted,
}

/// Response body returned by `POST /v1/client/threads/{thread_id}/attachments`.
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct UploadedThreadAttachment {
    pub file_id: String,
    pub resource_id: String,
    pub mount_path: String,
    pub media_type: String,
    pub filename: String,
    pub delivery: AttachmentDelivery,
}

#[derive(Clone)]
struct ClientAttachmentsState {
    managed: Arc<ManagedState>,
    files: Arc<dyn FileApplicationService>,
    limits: AttachmentQuotaLimits,
}

/// Mount `/v1/client/threads/{thread_id}/attachments` and its rollback route
/// with the default per-Session count and cumulative byte limits.
/// Callers must wrap this router in `awaken_authz_enforce::application_guard`.
pub fn router(managed: Arc<ManagedState>, files: Arc<dyn FileApplicationService>) -> Router {
    router_with_limits(managed, files, AttachmentQuotaLimits::default())
}

/// Mount `/v1/client/threads/{thread_id}/attachments` with explicit per-Session
/// quota limits (useful for custom deployment budgets and deterministic tests).
pub fn router_with_limits(
    managed: Arc<ManagedState>,
    files: Arc<dyn FileApplicationService>,
    limits: AttachmentQuotaLimits,
) -> Router {
    Router::new()
        .route(
            "/v1/client/threads/{thread_id}/attachments",
            post(upload_attachment).layer(DefaultBodyLimit::max(MAX_ATTACHMENT_BODY_BYTES)),
        )
        .route(
            "/v1/client/threads/{thread_id}/attachments/{resource_id}",
            delete(delete_attachment),
        )
        .with_state(ClientAttachmentsState {
            managed,
            files,
            limits,
        })
}

struct ParsedAttachmentUpload {
    filename: String,
    media_type: String,
    bytes: Vec<u8>,
    requested_mount: Option<String>,
}

async fn parse_attachment_multipart(
    mut multipart: Multipart,
) -> Result<ParsedAttachmentUpload, Response> {
    let mut upload: Option<(String, String, Vec<u8>)> = None;
    let mut explicit_mount_path: Option<String> = None;

    while let Some(field) = multipart
        .next_field()
        .await
        .map_err(|error| problem(StatusCode::BAD_REQUEST, error.to_string()))?
    {
        match field.name() {
            Some("file") => {
                if upload.is_some() {
                    return Err(problem(
                        StatusCode::BAD_REQUEST,
                        "multipart request accepts only one `file` part",
                    ));
                }
                let filename = field.file_name().unwrap_or("upload").to_string();
                let media_type = field
                    .content_type()
                    .map(str::to_string)
                    .unwrap_or_else(|| "application/octet-stream".to_string());
                let bytes = field
                    .bytes()
                    .await
                    .map_err(|_| {
                        problem(
                            StatusCode::BAD_REQUEST,
                            "could not read multipart file payload",
                        )
                    })?
                    .to_vec();
                upload = Some((filename, media_type, bytes));
            }
            Some("mount_path") => {
                let raw = field.text().await.map_err(|_| {
                    problem(
                        StatusCode::BAD_REQUEST,
                        "mount_path must be valid UTF-8 text",
                    )
                })?;
                let trimmed = raw.trim();
                if !trimmed.is_empty() {
                    explicit_mount_path = Some(trimmed.to_owned());
                }
            }
            _ => {
                return Err(problem(
                    StatusCode::BAD_REQUEST,
                    "unsupported attachment multipart field; expected `file` and optional `mount_path`",
                ));
            }
        }
    }

    let (filename, media_type, bytes) = upload.ok_or_else(|| {
        problem(
            StatusCode::BAD_REQUEST,
            "multipart request has no `file` part",
        )
    })?;
    if !valid_filename(&filename) {
        return Err(problem(StatusCode::BAD_REQUEST, "filename is invalid"));
    }

    let requested_mount = match explicit_mount_path {
        Some(raw) => Some(
            normalize_explicit_mount_path(&raw)
                .map_err(|detail| problem(StatusCode::BAD_REQUEST, detail))?,
        ),
        None => None,
    };

    Ok(ParsedAttachmentUpload {
        filename,
        media_type,
        bytes,
        requested_mount,
    })
}

async fn mount_uploaded_attachment(
    state: &ClientAttachmentsState,
    workspace_id: &str,
    session_id: &str,
    file_id: &str,
    filename: &str,
    requested_mount: Option<&str>,
) -> Result<SessionResource, Response> {
    let mut attempt = 0usize;
    loop {
        let target_mount_path = match requested_mount {
            Some(path) => path.to_owned(),
            None => resolve_default_mount_path(&state.managed, session_id, file_id, filename).await,
        };

        match state
            .managed
            .create_resource(
                session_id,
                ResourceAddParams {
                    file_id: file_id.to_owned(),
                    kind: FileResourceKind::File,
                    mount_path: Some(target_mount_path),
                },
            )
            .await
        {
            Ok(resource) => return Ok(resource),
            Err(StateError::Conflict)
                if attempt < RESOURCE_CONFLICT_RETRY_DELAYS_MS.len()
                    && !is_terminal_session(&state.managed, workspace_id, session_id).await =>
            {
                tokio::time::sleep(std::time::Duration::from_millis(
                    RESOURCE_CONFLICT_RETRY_DELAYS_MS[attempt],
                ))
                .await;
                attempt += 1;
            }
            Err(error) => return Err(state_problem(error)),
        }
    }
}

async fn upload_attachment(
    State(state): State<ClientAttachmentsState>,
    RequiredWorkspaceScope(workspace_id): RequiredWorkspaceScope,
    resolved_session: Option<Extension<ResolvedResourceId>>,
    headers: HeaderMap,
    multipart: Multipart,
) -> Response {
    let Some(Extension(ResolvedResourceId(session_id))) = resolved_session else {
        return problem(
            StatusCode::FORBIDDEN,
            "missing bound session for thread attachment",
        );
    };
    let idempotency_key = match parse_idempotency_key_header(&headers) {
        Ok(key) => key,
        Err(detail) => return problem(StatusCode::BAD_REQUEST, detail),
    };
    let parsed = match parse_attachment_multipart(multipart).await {
        Ok(parsed) => parsed,
        Err(resp) => return resp,
    };

    let incoming_bytes = parsed.bytes.len() as u64;
    if incoming_bytes > state.limits.max_total_bytes {
        return problem(
            StatusCode::PAYLOAD_TOO_LARGE,
            format!(
                "attachment size ({incoming_bytes} bytes) exceeds per-session total limit ({} bytes)",
                state.limits.max_total_bytes
            ),
        );
    }

    // Without an Idempotency-Key this request can never replay an already-mounted
    // file, so enforce per-session quotas before persisting any blob.
    if idempotency_key.is_none()
        && let Err(resp) = enforce_session_attachment_quota(
            &state,
            &workspace_id,
            &session_id,
            None,
            incoming_bytes,
        )
        .await
    {
        return resp;
    }

    let record = match state
        .files
        .create_uploaded_file_with_expiry_and_idempotency(
            &workspace_id,
            parsed.filename,
            parsed.media_type,
            &parsed.bytes,
            None,
            idempotency_key.clone(),
        )
        .await
    {
        Ok(record) => record,
        Err(
            ResourcePurgeError::InvalidIntent { detail }
            | ResourcePurgeError::InvalidClaim { detail }
            | ResourcePurgeError::InvalidReference { detail }
            | ResourcePurgeError::ReceiptMismatch { detail }
            | ResourcePurgeError::LimitExceeded { detail },
        ) => return problem(StatusCode::BAD_REQUEST, detail),
        Err(ResourcePurgeError::IdempotencyConflict(_)) => {
            return problem(
                StatusCode::CONFLICT,
                "Idempotency-Key was already used for a different attachment upload",
            );
        }
        Err(error) => return problem(StatusCode::INTERNAL_SERVER_ERROR, error.to_string()),
    };

    // With an Idempotency-Key, check quotas after resolving `record.id` so a
    // replay of an already-mounted file succeeds while any new attachment at/over
    // the count or cumulative byte limit is rejected before mounting.
    if idempotency_key.is_some()
        && let Err(resp) = enforce_session_attachment_quota(
            &state,
            &workspace_id,
            &session_id,
            Some(&record.id),
            record.size_bytes,
        )
        .await
    {
        return resp;
    }

    let resource = match mount_uploaded_attachment(
        &state,
        &workspace_id,
        &session_id,
        &record.id,
        &record.filename,
        parsed.requested_mount.as_deref(),
    )
    .await
    {
        Ok(resource) => resource,
        Err(resp) => return resp,
    };

    let (resource_id, mounted_path) = match resource {
        SessionResource::File { id, mount_path, .. } => (id, mount_path),
        _ => {
            return problem(
                StatusCode::INTERNAL_SERVER_ERROR,
                "mounted attachment did not resolve to a file resource",
            );
        }
    };

    let delivery = classify_delivery(&record.mime_type);
    (
        StatusCode::CREATED,
        Json(UploadedThreadAttachment {
            file_id: record.id,
            resource_id,
            mount_path: mounted_path,
            media_type: record.mime_type,
            filename: record.filename,
            delivery,
        }),
    )
        .into_response()
}

async fn delete_attachment(
    State(state): State<ClientAttachmentsState>,
    RequiredWorkspaceScope(workspace_id): RequiredWorkspaceScope,
    resolved_session: Option<Extension<ResolvedResourceId>>,
    Path((_thread_id, resource_id)): Path<(String, String)>,
) -> Response {
    let Some(Extension(ResolvedResourceId(session_id))) = resolved_session else {
        return problem(
            StatusCode::FORBIDDEN,
            "missing bound session for thread attachment",
        );
    };
    if resource_id.trim().is_empty() {
        return problem(StatusCode::BAD_REQUEST, "resource_id must not be empty");
    }
    let mut attempt = 0usize;
    loop {
        match state
            .managed
            .delete_resource(&session_id, &resource_id)
            .await
        {
            Ok(()) => return StatusCode::NO_CONTENT.into_response(),
            Err(StateError::Conflict)
                if attempt < RESOURCE_CONFLICT_RETRY_DELAYS_MS.len()
                    && !is_terminal_session(&state.managed, &workspace_id, &session_id).await =>
            {
                tokio::time::sleep(std::time::Duration::from_millis(
                    RESOURCE_CONFLICT_RETRY_DELAYS_MS[attempt],
                ))
                .await;
                attempt += 1;
            }
            Err(error) => return state_problem(error),
        }
    }
}

async fn is_terminal_session(managed: &ManagedState, workspace_id: &str, session_id: &str) -> bool {
    match awaken_protocol_managed::get_client_session(managed, workspace_id, session_id).await {
        Ok(session) => {
            session.status == awaken_protocol_managed::types::SessionStatus::Terminated
                || session.archived_at.is_some()
        }
        Err(StateError::Archived) => true,
        Err(_) => false,
    }
}

/// Classify the attachment media type into its delivery mode:
/// - `"image"` for `image/png`, `image/jpeg`, `image/webp`, `image/gif`
/// - `"document"` for `application/pdf`, `text/plain`
/// - `"mounted"` for all other file types (spreadsheets, archives, code, audio, etc.)
pub(crate) fn classify_delivery(media_type: &str) -> AttachmentDelivery {
    let essence = media_type
        .split(';')
        .next()
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    match essence.as_str() {
        "image/png" | "image/jpeg" | "image/webp" | "image/gif" => AttachmentDelivery::Image,
        "application/pdf" | "text/plain" => AttachmentDelivery::Document,
        _ => AttachmentDelivery::Mounted,
    }
}

fn valid_filename(filename: &str) -> bool {
    let char_count = filename.chars().count();
    (1..=255).contains(&char_count)
        && !filename
            .chars()
            .any(|ch| ch.is_control() || "<>:\"|?*\\/".contains(ch))
}

fn safe_upload_name(filename: &str) -> String {
    let mut sanitized = String::with_capacity(filename.len());
    for ch in filename.chars() {
        if ch.is_ascii_alphanumeric() || matches!(ch, '.' | '-' | '_') {
            sanitized.push(ch);
        } else {
            sanitized.push('_');
        }
    }
    let trimmed = sanitized.trim_matches('.');
    if trimmed.is_empty() || trimmed == "." || trimmed == ".." {
        "upload".to_owned()
    } else {
        trimmed.chars().take(128).collect()
    }
}

fn normalize_explicit_mount_path(raw: &str) -> Result<String, &'static str> {
    if raw.len() > 512 || raw.chars().any(char::is_control) {
        return Err("mount_path is invalid");
    }
    if raw.split('/').any(|segment| segment == "..") {
        return Err("mount_path must not contain `..` path traversal");
    }
    if raw.starts_with('/') {
        Ok(raw.to_owned())
    } else {
        Ok(format!("{UPLOADS_MOUNT_PREFIX}/{raw}"))
    }
}

async fn resolve_default_mount_path(
    managed: &ManagedState,
    session_id: &str,
    file_id: &str,
    filename: &str,
) -> String {
    let safe_name = safe_upload_name(filename);
    let preferred = format!("{UPLOADS_MOUNT_PREFIX}/{safe_name}");
    if let Ok((_, existing)) = managed.list_resources(session_id).await {
        let preferred_norm = preferred.trim_start_matches('/');
        let conflict = existing.iter().any(|res| match res {
            SessionResource::File {
                file_id: existing_file_id,
                mount_path,
                ..
            } => {
                mount_path.trim_start_matches('/') == preferred_norm && existing_file_id != file_id
            }
            SessionResource::GithubRepository { mount_path, .. } => {
                mount_path.trim_start_matches('/') == preferred_norm
            }
            SessionResource::MemoryStore { .. } => false,
        });
        if conflict {
            let suffix = file_id
                .strip_prefix("file_")
                .unwrap_or(file_id)
                .chars()
                .take(8)
                .collect::<String>();
            return format!("{UPLOADS_MOUNT_PREFIX}/{suffix}-{safe_name}");
        }
    }
    preferred
}

#[allow(clippy::result_large_err)]
async fn enforce_session_attachment_quota(
    state: &ClientAttachmentsState,
    workspace_id: &str,
    session_id: &str,
    replayed_file_id: Option<&str>,
    incoming_bytes: u64,
) -> Result<(), Response> {
    let (_, existing) = state
        .managed
        .list_resources(session_id)
        .await
        .map_err(state_problem)?;

    let mut file_count: usize = 0;
    let mut total_bytes: u64 = 0;
    for res in &existing {
        if let SessionResource::File { file_id, .. } = res {
            if replayed_file_id == Some(file_id.as_str()) {
                return Ok(());
            }
            file_count += 1;
            let size = state
                .files
                .get(workspace_id, file_id)
                .await
                .map_err(|err| problem(StatusCode::INTERNAL_SERVER_ERROR, err.to_string()))?
                .map(|record| record.size_bytes)
                .unwrap_or(0);
            total_bytes = total_bytes.saturating_add(size);
        }
    }

    if file_count >= state.limits.max_count {
        return Err(problem(
            StatusCode::UNPROCESSABLE_ENTITY,
            format!(
                "session attachment count limit reached ({} / {})",
                file_count, state.limits.max_count
            ),
        ));
    }

    let projected_bytes = total_bytes.saturating_add(incoming_bytes);
    if projected_bytes > state.limits.max_total_bytes {
        return Err(problem(
            StatusCode::PAYLOAD_TOO_LARGE,
            format!(
                "session cumulative attachment size ({projected_bytes} bytes) exceeds limit ({} bytes)",
                state.limits.max_total_bytes
            ),
        ));
    }

    Ok(())
}

fn state_problem(error: StateError) -> Response {
    match error {
        StateError::NotFound => problem(StatusCode::NOT_FOUND, "Session or attachment not found"),
        StateError::VaultNotFound(vault) => {
            problem(StatusCode::NOT_FOUND, format!("vault `{vault}` not found"))
        }
        StateError::Archived
        | StateError::Conflict
        | StateError::IdempotencyMismatch
        | StateError::TerminalCreateConflict => problem(StatusCode::CONFLICT, error.to_string()),
        StateError::Run(run_error) => {
            let status = match run_error.kind {
                RunErrorKind::BadRequest => StatusCode::BAD_REQUEST,
                RunErrorKind::Conflict => StatusCode::CONFLICT,
                RunErrorKind::Unavailable => StatusCode::SERVICE_UNAVAILABLE,
                RunErrorKind::Internal => StatusCode::INTERNAL_SERVER_ERROR,
            };
            problem(status, run_error.message)
        }
        StateError::LiveInbox(detail) => problem(StatusCode::CONFLICT, detail.to_string()),
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use awaken_authz_enforce::ApplicationAccessAuthenticator;
    use awaken_protocol_managed_testkit::{RehydrateFake, environment_fixture};
    use awaken_session_execution_contract::SessionExecutionRoles;
    use axum::body::{Body, to_bytes};
    use axum::http::{Request, header};
    use serde_json::Value;
    use tower::ServiceExt as _;

    use crate::application_access::{
        CreateApplicationThreadBinding, CreateApplicationToken,
        THREAD_ATTACHMENTS_UPLOAD_OPERATION, issue_application_access,
    };
    use crate::application_access_store::ApplicationAccessStore;

    use super::*;

    fn multipart_body(
        boundary: &str,
        filename: &str,
        content_type: &str,
        content: &[u8],
        mount_path: Option<&str>,
    ) -> Vec<u8> {
        let mut out = Vec::new();
        out.extend_from_slice(
            format!(
                "--{boundary}\r\nContent-Disposition: form-data; name=\"file\"; filename=\"{filename}\"\r\nContent-Type: {content_type}\r\n\r\n"
            )
            .as_bytes(),
        );
        out.extend_from_slice(content);
        out.extend_from_slice(b"\r\n");
        if let Some(path) = mount_path {
            out.extend_from_slice(
                format!(
                    "--{boundary}\r\nContent-Disposition: form-data; name=\"mount_path\"\r\n\r\n{path}\r\n"
                )
                .as_bytes(),
            );
        }
        out.extend_from_slice(format!("--{boundary}--\r\n").as_bytes());
        out
    }

    async fn fixture() -> (
        Router,
        Arc<ApplicationAccessStore>,
        Arc<ManagedState>,
        Arc<dyn awaken_session_application::SessionStore>,
    ) {
        fixture_with_limits(AttachmentQuotaLimits::default()).await
    }

    async fn fixture_with_limits(
        limits: AttachmentQuotaLimits,
    ) -> (
        Router,
        Arc<ApplicationAccessStore>,
        Arc<ManagedState>,
        Arc<dyn awaken_session_application::SessionStore>,
    ) {
        let clock: Arc<dyn awaken_time::WallClock> =
            Arc::new(awaken_lease_testkit::ManualClock::new(1_700_000_000_000));
        let directory: Arc<dyn awaken_worker_registry::WorkerDirectory> =
            Arc::new(awaken_worker_registry::MemoryWorkerDirectory::new());
        let dispatch = Arc::new(
            awaken_dispatch_erasure::AnyCoordinatorDispatch::from_durable_dispatch(Arc::new(
                awaken_dispatch::MemoryDispatchStore::new(clock.clone()),
            )),
        );
        let repo = awaken_protocol_managed_testkit::ephemeral_session_repository().await;
        let runtime = Arc::new(RehydrateFake::default());
        let probe = Arc::new(awaken_session_application::ExecutionObservationProbe::default());
        let resources = awaken_resource_persistence::ephemeral(
            clock.clone(),
            Arc::new(awaken_resource_contract::LocalInvalidator::default()),
        )
        .await
        .expect("ephemeral resources");
        let resource_authorities = resources.authorities();
        let session_resources = awaken_session_application::SessionResources::catalog(
            resource_authorities.resource_registry(),
        )
        .with_retention(
            resource_authorities.reclamation(),
            resource_authorities.file_catalog(),
            resources.purge_scheduler(),
        );
        let sessions_app = Arc::new(
            awaken_session_application::SessionApplicationBuilder::new(
                SessionExecutionRoles::colocated(runtime.clone(), runtime.clone()),
                awaken_session_application::SessionPersistence::new(repo.clone(), clock.clone()),
                environment_fixture(clock.clone()).execution,
                awaken_session_application::SessionExecutionAdmission::new(
                    dispatch, directory, probe,
                ),
                Arc::new(awaken_ext_builtin_tools::WebToolConfigurationCompiler),
            )
            .resources(session_resources)
            .build()
            .expect("session application"),
        );
        let managed = Arc::new(ManagedState::from_application(
            sessions_app,
            Default::default(),
        ));
        let store = Arc::new(
            ApplicationAccessStore::open_in_memory(clock)
                .await
                .expect("in-memory application access store"),
        );
        let auth: Arc<dyn ApplicationAccessAuthenticator> = store.clone();
        let app = router_with_limits(managed.clone(), resources.files(), limits).layer(
            axum::middleware::from_fn_with_state(auth, awaken_authz_enforce::application_guard),
        );
        (app, store, managed, repo)
    }

    #[test]
    fn classify_delivery_maps_images_documents_and_mounted_files() {
        for image in [
            "image/png",
            "image/jpeg",
            "image/webp",
            "image/gif",
            "IMAGE/PNG; charset=binary",
        ] {
            assert_eq!(
                classify_delivery(image),
                AttachmentDelivery::Image,
                "{image}"
            );
        }
        for doc in ["application/pdf", "text/plain", "text/plain; charset=utf-8"] {
            assert_eq!(
                classify_delivery(doc),
                AttachmentDelivery::Document,
                "{doc}"
            );
        }
        for mounted in [
            "text/csv",
            "application/zip",
            "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet",
            "audio/webm",
            "application/octet-stream",
        ] {
            assert_eq!(
                classify_delivery(mounted),
                AttachmentDelivery::Mounted,
                "{mounted}"
            );
        }
    }

    #[tokio::test]
    async fn upload_mount_idempotency_and_rollback_enforce_aat_authz_end_to_end() {
        let (app, store, managed, repo) = fixture().await;
        let created_session = awaken_protocol_managed::create_client_session(
            managed.as_ref(),
            "ws_a",
            awaken_protocol_managed::ClientSessionCreate {
                agent_id: "coder".into(),
                title: Some("Attachment test".into()),
                ..Default::default()
            },
            None,
        )
        .await
        .expect("create client session");
        managed.reconcile_session_realizations().await;
        let session_id = created_session.id;

        // 1. Mint a token WITHOUT thread.attachments.upload -> rejected with 403.
        let basic_token = issue_application_access(
            store.as_ref(),
            repo.as_ref(),
            "ws_a",
            CreateApplicationToken {
                protocols: vec!["ai-sdk".into()],
                operations: vec!["thread.run".into(), "thread.messages.read".into()],
                thread_bindings: vec![CreateApplicationThreadBinding {
                    external_thread_id: "thr_attach".into(),
                    managed_session_id: session_id.clone(),
                }],
                expires_in_seconds: 300,
                allowed_origin: None,
            },
        )
        .await
        .unwrap();

        let boundary = "awaken-boundary";
        let body = multipart_body(boundary, "report.csv", "text/csv", b"a,b\n1,2\n", None);
        let denied = app
            .clone()
            .oneshot(
                Request::post("/v1/client/threads/thr_attach/attachments")
                    .header(
                        header::AUTHORIZATION,
                        format!("Bearer {}", basic_token.access_token),
                    )
                    .header(
                        header::CONTENT_TYPE,
                        format!("multipart/form-data; boundary={boundary}"),
                    )
                    .body(Body::from(body.clone()))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(denied.status(), StatusCode::FORBIDDEN);

        // 2. Missing bearer -> 401.
        let unauth = app
            .clone()
            .oneshot(
                Request::post("/v1/client/threads/thr_attach/attachments")
                    .header(
                        header::CONTENT_TYPE,
                        format!("multipart/form-data; boundary={boundary}"),
                    )
                    .body(Body::from(body.clone()))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(unauth.status(), StatusCode::UNAUTHORIZED);

        // 3. Mint an opt-in token WITH thread.attachments.upload.
        let upload_token = issue_application_access(
            store.as_ref(),
            repo.as_ref(),
            "ws_a",
            CreateApplicationToken {
                protocols: vec!["ai-sdk".into()],
                operations: vec![
                    "thread.run".into(),
                    "thread.messages.read".into(),
                    THREAD_ATTACHMENTS_UPLOAD_OPERATION.into(),
                ],
                thread_bindings: vec![CreateApplicationThreadBinding {
                    external_thread_id: "thr_attach".into(),
                    managed_session_id: session_id.clone(),
                }],
                expires_in_seconds: 300,
                allowed_origin: None,
            },
        )
        .await
        .unwrap();

        // Wrong thread_id -> 403.
        let wrong_thread = app
            .clone()
            .oneshot(
                Request::post("/v1/client/threads/other_thread/attachments")
                    .header(
                        header::AUTHORIZATION,
                        format!("Bearer {}", upload_token.access_token),
                    )
                    .header(
                        header::CONTENT_TYPE,
                        format!("multipart/form-data; boundary={boundary}"),
                    )
                    .body(Body::from(body.clone()))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(wrong_thread.status(), StatusCode::FORBIDDEN);

        // 4. Valid CSV upload with Idempotency-Key -> 201 Created, delivery="mounted", mounted at /mnt/session/uploads/report.csv.
        let uploaded = app
            .clone()
            .oneshot(
                Request::post("/v1/client/threads/thr_attach/attachments")
                    .header(
                        header::AUTHORIZATION,
                        format!("Bearer {}", upload_token.access_token),
                    )
                    .header("idempotency-key", "upload-csv-1")
                    .header(
                        header::CONTENT_TYPE,
                        format!("multipart/form-data; boundary={boundary}"),
                    )
                    .body(Body::from(body.clone()))
                    .unwrap(),
            )
            .await
            .unwrap();
        let uploaded_status = uploaded.status();
        let uploaded_bytes = to_bytes(uploaded.into_body(), 1024 * 64).await.unwrap();
        assert_eq!(
            uploaded_status,
            StatusCode::CREATED,
            "body: {}",
            String::from_utf8_lossy(&uploaded_bytes)
        );
        let receipt: UploadedThreadAttachment = serde_json::from_slice(&uploaded_bytes).unwrap();
        assert!(receipt.file_id.starts_with("file_"));
        assert!(!receipt.resource_id.is_empty());
        assert_eq!(receipt.mount_path, "/mnt/session/uploads/report.csv");
        assert_eq!(receipt.media_type, "text/csv");
        assert_eq!(receipt.filename, "report.csv");
        assert_eq!(receipt.delivery, AttachmentDelivery::Mounted);

        // Mounted as standard SessionResource::File on the bound session.
        let (_, listed) = managed.list_resources(&session_id).await.unwrap();
        assert_eq!(listed.len(), 1);
        assert!(matches!(
            &listed[0],
            SessionResource::File { id, file_id, mount_path, .. }
                if id == &receipt.resource_id
                    && file_id == &receipt.file_id
                    && mount_path == "/mnt/session/uploads/report.csv"
        ));

        // 5. Idempotency-Key replay returns the exact same file_id & resource_id.
        let replayed = app
            .clone()
            .oneshot(
                Request::post("/v1/client/threads/thr_attach/attachments")
                    .header(
                        header::AUTHORIZATION,
                        format!("Bearer {}", upload_token.access_token),
                    )
                    .header("idempotency-key", "upload-csv-1")
                    .header(
                        header::CONTENT_TYPE,
                        format!("multipart/form-data; boundary={boundary}"),
                    )
                    .body(Body::from(body))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(replayed.status(), StatusCode::CREATED);
        let replayed_receipt: UploadedThreadAttachment =
            serde_json::from_slice(&to_bytes(replayed.into_body(), 1024 * 64).await.unwrap())
                .unwrap();
        assert_eq!(replayed_receipt.file_id, receipt.file_id);
        assert_eq!(replayed_receipt.resource_id, receipt.resource_id);

        // 6. Upload PNG image with explicit mount_path -> delivery="image".
        let img_body = multipart_body(
            boundary,
            "chart.png",
            "image/png",
            b"\x89PNG\r\n\x1a\n",
            Some("/mnt/session/uploads/custom/chart.png"),
        );
        let img_resp = app
            .clone()
            .oneshot(
                Request::post("/v1/client/threads/thr_attach/attachments")
                    .header(
                        header::AUTHORIZATION,
                        format!("Bearer {}", upload_token.access_token),
                    )
                    .header(
                        header::CONTENT_TYPE,
                        format!("multipart/form-data; boundary={boundary}"),
                    )
                    .body(Body::from(img_body))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(img_resp.status(), StatusCode::CREATED);
        let img_json: Value =
            serde_json::from_slice(&to_bytes(img_resp.into_body(), 1024 * 64).await.unwrap())
                .unwrap();
        assert_eq!(img_json["delivery"], "image");
        assert_eq!(
            img_json["mount_path"],
            "/mnt/session/uploads/custom/chart.png"
        );

        // 7. DELETE rollback removes the CSV resource from the bound session.
        let deleted = app
            .clone()
            .oneshot(
                Request::delete(format!(
                    "/v1/client/threads/thr_attach/attachments/{}",
                    receipt.resource_id
                ))
                .header(
                    header::AUTHORIZATION,
                    format!("Bearer {}", upload_token.access_token),
                )
                .body(Body::empty())
                .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(deleted.status(), StatusCode::NO_CONTENT);

        let (_, remaining) = managed.list_resources(&session_id).await.unwrap();
        assert_eq!(remaining.len(), 1);
        assert_ne!(remaining[0].id(), Some(receipt.resource_id.as_str()));

        // Deleting a second time returns 404.
        let missing = app
            .oneshot(
                Request::delete(format!(
                    "/v1/client/threads/thr_attach/attachments/{}",
                    receipt.resource_id
                ))
                .header(
                    header::AUTHORIZATION,
                    format!("Bearer {}", upload_token.access_token),
                )
                .body(Body::empty())
                .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(missing.status(), StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn enforces_per_session_attachment_count_and_total_byte_limits_with_idempotent_replay_and_rollback()
     {
        // Tight per-session quota: max 2 attachments, max 100 bytes cumulative.
        let (app, store, managed, repo) = fixture_with_limits(AttachmentQuotaLimits {
            max_count: 2,
            max_total_bytes: 100,
        })
        .await;
        let created_session = awaken_protocol_managed::create_client_session(
            managed.as_ref(),
            "ws_a",
            awaken_protocol_managed::ClientSessionCreate {
                agent_id: "coder".into(),
                title: Some("Attachment quota test".into()),
                ..Default::default()
            },
            None,
        )
        .await
        .expect("create client session");
        managed.reconcile_session_realizations().await;
        let session_id = created_session.id;

        let upload_token = issue_application_access(
            store.as_ref(),
            repo.as_ref(),
            "ws_a",
            CreateApplicationToken {
                protocols: vec!["ai-sdk".into()],
                operations: vec![
                    "thread.run".into(),
                    "thread.messages.read".into(),
                    THREAD_ATTACHMENTS_UPLOAD_OPERATION.into(),
                ],
                thread_bindings: vec![CreateApplicationThreadBinding {
                    external_thread_id: "thr_quota".into(),
                    managed_session_id: session_id.clone(),
                }],
                expires_in_seconds: 300,
                allowed_origin: None,
            },
        )
        .await
        .unwrap();
        let auth_header = format!("Bearer {}", upload_token.access_token);
        let boundary = "awakenQuotaBoundary";

        let send_upload =
            |filename: &'static str, body_bytes: Vec<u8>, key: Option<&'static str>| {
                let app = app.clone();
                let auth_header = auth_header.clone();
                async move {
                    let body = multipart_body(boundary, filename, "text/plain", &body_bytes, None);
                    let mut builder = Request::post("/v1/client/threads/thr_quota/attachments")
                        .header(header::AUTHORIZATION, auth_header)
                        .header(
                            header::CONTENT_TYPE,
                            format!("multipart/form-data; boundary={boundary}"),
                        );
                    if let Some(k) = key {
                        builder = builder.header("Idempotency-Key", k);
                    }
                    app.oneshot(builder.body(Body::from(body)).unwrap())
                        .await
                        .unwrap()
                }
            };

        // 1. Upload #1 (60 bytes) succeeds.
        let r1 = send_upload("a.txt", vec![b'a'; 60], Some("quota-key-1")).await;
        assert_eq!(r1.status(), StatusCode::CREATED);
        let rec1: UploadedThreadAttachment =
            serde_json::from_slice(&to_bytes(r1.into_body(), 64 * 1024).await.unwrap()).unwrap();

        // 2. Upload #2 with 50 bytes pushes cumulative to 110 > 100 -> 413 Payload Too Large.
        let over_bytes = send_upload("too_big.txt", vec![b'b'; 50], Some("quota-key-big")).await;
        assert_eq!(over_bytes.status(), StatusCode::PAYLOAD_TOO_LARGE);

        // 3. Upload #2 with 40 bytes hits exact 100-byte & 2-count cap -> 201 Created.
        let r2 = send_upload("b.txt", vec![b'b'; 40], Some("quota-key-2")).await;
        assert_eq!(r2.status(), StatusCode::CREATED);

        // 4. Replaying quota-key-2 at the cap MUST still succeed idempotently.
        let replay = send_upload("b.txt", vec![b'b'; 40], Some("quota-key-2")).await;
        assert_eq!(replay.status(), StatusCode::CREATED);

        // 5. A 3rd distinct attachment (even 1 byte) fails count cap -> 422 Unprocessable Entity.
        let over_count = send_upload("c.txt", vec![b'c'; 1], Some("quota-key-3")).await;
        assert_eq!(over_count.status(), StatusCode::UNPROCESSABLE_ENTITY);

        // 6. Without an Idempotency-Key, count cap is also rejected before storing.
        let over_count_no_key = send_upload("d.txt", vec![b'd'; 1], None).await;
        assert_eq!(over_count_no_key.status(), StatusCode::UNPROCESSABLE_ENTITY);

        // 7. Detach attachment #1 (frees 1 slot + 60 bytes) -> new 50-byte upload succeeds!
        let del = app
            .clone()
            .oneshot(
                Request::delete(format!(
                    "/v1/client/threads/thr_quota/attachments/{}",
                    rec1.resource_id
                ))
                .header(header::AUTHORIZATION, &auth_header)
                .body(Body::empty())
                .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(del.status(), StatusCode::NO_CONTENT);

        let r3 = send_upload("c.txt", vec![b'c'; 50], Some("quota-key-3-retry")).await;
        assert_eq!(r3.status(), StatusCode::CREATED);
    }
}
