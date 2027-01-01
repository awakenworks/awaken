// @formal surface requirement=resource.skills.version_pinning
// @formal reason: This source implements the repository-controlled skills product boundary and is
// @formal reason: classified against its product requirement; this link is not a formal-proof claim.
//! The skills API (`/v1/skills`) over the host's durable delivered-skill catalog
//! (ADR-0036) plus the official `@anthropic-ai/sdk` `beta.skills.*` surface:
//! multipart create, retrieve, list, delete, and the `versions` subresource
//! (create / retrieve / list / delete / get-content).
//!
//! The SDK multipart upload feeds the runtime's delivered-skill catalog
//! ([`awaken_resource_contract::SkillStore`]), so an uploaded skill is offered on
//! selected threads and survives a restart. The SDK object, immutable versions,
//! and binary bundle share that one Workspace-scoped repository.

use awaken_time::WallClockExt as _;
use std::sync::Arc;

use crate::common::headers::ManagedCapability;
use crate::common::scope::RequiredWorkspaceScope;
use crate::resources::flavor::{
    ManagedResourceApiSurface, resource_api_surface, without_beta_selector,
};
use crate::routes::ManagedMultipart;
use crate::types::skill::{
    BetaSkill, BetaSkillListParams, BetaSkillVersion, BetaSkillVersionListParams, DeletedSkill,
    DeletedSkillObjectType, DeletedSkillVersion, DeletedSkillVersionObjectType,
    DeletedSkillVersionWire, DeletedSkillWire, LegacyDeletedSkill, LegacyDeletedSkillVersion,
    Skill, SkillListParams, SkillObjectType, SkillSource, SkillVersion as SkillVersionDto,
    SkillVersionListParams, SkillVersionObjectType, SkillVersionWire, SkillWire,
};
use crate::types::{PageCursor, PageQuery, paginate};
use awaken_resource_application::{
    CanonicalSkillBundle, MAX_SKILL_ARCHIVE_BYTES, MAX_SKILL_FILES, UploadedSkillBundleFile,
    canonicalize_skill_bundle, normalize_bundle_path,
};
use awaken_resource_contract::{
    ResourceKind, ResourceTarget, SkillDefinition, SkillStore, SkillStoreError, SkillVersion,
    skill_bundle_sha256, skill_catalog_id, skill_stem,
};
use axum::extract::{Path, RawQuery, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::IntoResponse;
use axum::routing::{get, post};
use axum::{Json, Router};

use super::managed_resource_error as err;

fn timestamp(nanos: u64) -> String {
    awaken_time::utc::epoch_millis_to_rfc3339(nanos / 1_000_000)
}

fn project_definition(
    definition: &SkillDefinition,
    latest: &SkillVersion,
    surface: ManagedResourceApiSurface,
) -> SkillWire {
    match surface {
        ManagedResourceApiSurface::CapabilityBeta => SkillWire::Beta(BetaSkill {
            id: definition.id.to_string(),
            kind: SkillObjectType::Skill,
            created_at: timestamp(definition.timestamps.created_unix_nanos),
            updated_at: timestamp(definition.timestamps.updated_unix_nanos),
            display_title: definition.display_title.clone(),
            latest_version: Some(definition.latest_version.to_string()),
            source: "custom",
        }),
        ManagedResourceApiSurface::QueryBeta | ManagedResourceApiSurface::Ga => {
            SkillWire::Ga(Skill {
                id: definition.id.to_string(),
                kind: SkillObjectType::Skill,
                created_at: timestamp(definition.timestamps.created_unix_nanos),
                updated_at: timestamp(definition.timestamps.updated_unix_nanos),
                display_name: definition
                    .display_title
                    .clone()
                    .unwrap_or_else(|| latest.name.clone()),
                latest_version_id: latest.id.to_string(),
                source: SkillSource::Custom,
            })
        }
    }
}

fn project_version(version: &SkillVersion, surface: ManagedResourceApiSurface) -> SkillVersionWire {
    match surface {
        ManagedResourceApiSurface::CapabilityBeta => SkillVersionWire::Beta(BetaSkillVersion {
            id: version.id.to_string(),
            kind: SkillVersionObjectType::SkillVersion,
            created_at: timestamp(version.created_unix_nanos),
            description: version.description.clone(),
            directory: version.directory.clone(),
            name: version.name.clone(),
            skill_id: version.skill_id.to_string(),
            version: version.version.to_string(),
        }),
        ManagedResourceApiSurface::QueryBeta | ManagedResourceApiSurface::Ga => {
            SkillVersionWire::Ga(SkillVersionDto {
                id: version.id.to_string(),
                kind: SkillVersionObjectType::SkillVersion,
                created_at: timestamp(version.created_unix_nanos),
                description: version.description.clone(),
                name: version.name.clone(),
                skill_id: version.skill_id.to_string(),
            })
        }
    }
}

/// Skills API state. The durable repository is the only resource truth; there is
/// deliberately no HTTP-local registry or authorization data here.
struct SkillsApi {
    store: Option<Arc<dyn SkillStore>>,
    purge: Arc<dyn awaken_resource_contract::ResourcePurgeScheduler>,
    /// The Resources context's clock: version creation and purge scheduling
    /// are stamped with it.
    clock: Arc<dyn awaken_time::WallClock>,
}

impl SkillsApi {
    async fn create(
        &self,
        definition: SkillDefinition,
        version: SkillVersion,
    ) -> Option<Result<(), SkillStoreError>> {
        Some(self.store.as_ref()?.create(definition, version).await)
    }

    async fn append_version(
        &self,
        workspace: &str,
        id: &str,
        version: SkillVersion,
    ) -> Option<Result<(), SkillStoreError>> {
        Some(
            self.store
                .as_ref()?
                .append_version(workspace, id, version)
                .await,
        )
    }

    async fn definition(
        &self,
        workspace: &str,
        id: &str,
    ) -> Option<Result<Option<SkillDefinition>, SkillStoreError>> {
        Some(self.store.as_ref()?.definition(workspace, id).await)
    }

    async fn definitions(&self, workspace: &str) -> Result<Vec<SkillDefinition>, SkillStoreError> {
        match &self.store {
            Some(store) => store.list_definitions(workspace).await,
            None => Ok(Vec::new()),
        }
    }

    async fn versions(
        &self,
        workspace: &str,
        id: &str,
    ) -> Option<Result<Vec<SkillVersion>, SkillStoreError>> {
        Some(self.store.as_ref()?.list_versions(workspace, id).await)
    }

    async fn delete(&self, workspace: &str, id: &str) -> Option<Result<bool, SkillStoreError>> {
        Some(self.store.as_ref()?.delete_skill(workspace, id).await)
    }

    async fn delete_version(
        &self,
        workspace: &str,
        id: &str,
        version: u64,
    ) -> Option<Result<bool, SkillStoreError>> {
        Some(
            self.store
                .as_ref()?
                .delete_version(workspace, id, version)
                .await,
        )
    }
}

/// Mount the skills API over the host's durable skill catalog.
pub fn skills_router(
    store: Option<Arc<dyn SkillStore>>,
    purge: Arc<dyn awaken_resource_contract::ResourcePurgeScheduler>,
    clock: Arc<dyn awaken_time::WallClock>,
) -> Router {
    let state = Arc::new(SkillsApi {
        store,
        purge,
        clock,
    });
    Router::new()
        .route("/v1/skills", post(create_skill).get(list_skills))
        .route("/v1/skills/{id}", get(retrieve_skill).delete(delete_skill))
        .route(
            "/v1/skills/{id}/versions",
            post(create_version).get(list_versions),
        )
        .route(
            "/v1/skills/{id}/versions/{version}",
            get(retrieve_version).delete(delete_version),
        )
        .route(
            "/v1/skills/{id}/versions/{version}/content",
            get(version_content),
        )
        .route(
            "/v1/skills/{id}/versions/{version}/files/{*path}",
            get(version_file),
        )
        .with_state(state)
}

/// Collect a multipart body without decoding file bytes. Non-file text fields are
/// read for `display_title`; bundle contents remain binary-safe end to end.
fn optional_multipart_text(value: String) -> Option<String> {
    (!value.is_empty()).then_some(value)
}

async fn read_multipart(
    mut multipart: ManagedMultipart,
) -> Result<(Option<String>, Vec<UploadedSkillBundleFile>), String> {
    let mut display_title = None;
    let mut executable_paths = None;
    let mut files = Vec::new();
    while let Some(field) = multipart
        .0
        .next_field()
        .await
        .map_err(|error| error.to_string())?
    {
        let name = field.name().map(str::to_string);
        let filename = field.file_name().map(str::to_string);
        if let Some(fname) = filename {
            let bytes = field.bytes().await.map_err(|error| error.to_string())?;
            if bytes.len() > MAX_SKILL_ARCHIVE_BYTES {
                return Err(format!(
                    "skill upload file exceeds {MAX_SKILL_ARCHIVE_BYTES} bytes"
                ));
            }
            files.push(UploadedSkillBundleFile {
                path: fname,
                content: bytes.to_vec(),
                executable: false,
            });
        } else if matches!(name.as_deref(), Some("display_title" | "display_name")) {
            if display_title.is_some() {
                return Err("display_name/display_title may be supplied only once".into());
            }
            let value = field.text().await.map_err(|error| error.to_string())?;
            display_title = optional_multipart_text(value);
        } else if name.as_deref() == Some("executable_paths") {
            if executable_paths.is_some() {
                return Err("executable_paths may be supplied only once".into());
            }
            let bytes = field.bytes().await.map_err(|error| error.to_string())?;
            if bytes.len() > 16 * 1024 {
                return Err("executable_paths metadata is too large".into());
            }
            let paths: Vec<String> = serde_json::from_slice(&bytes)
                .map_err(|error| format!("invalid executable_paths metadata: {error}"))?;
            if paths.len() > MAX_SKILL_FILES {
                return Err(format!(
                    "executable_paths exceeds {MAX_SKILL_FILES} entries"
                ));
            }
            executable_paths = Some(paths);
        }
    }
    if let Some(paths) = executable_paths {
        if files.len() == 1 && files[0].path.to_ascii_lowercase().ends_with(".zip") {
            return Err("executable_paths cannot override ZIP permissions".into());
        }
        for raw_path in paths {
            let path = normalize_bundle_path(&raw_path)?;
            let mut matched = false;
            for file in &mut files {
                if normalize_bundle_path(&file.path)? == path {
                    file.executable = true;
                    matched = true;
                }
            }
            if !matched {
                return Err(format!(
                    "executable path `{raw_path}` is absent from the uploaded bundle"
                ));
            }
        }
    }
    Ok((display_title, files))
}

fn bundle_skill_md(bundle: &CanonicalSkillBundle) -> Result<&str, String> {
    bundle
        .files
        .iter()
        .find(|file| file.path == "SKILL.md")
        .ok_or_else(|| "skill upload has no SKILL.md at the bundle root".to_string())
        .and_then(|file| {
            std::str::from_utf8(&file.content)
                .map_err(|_| "SKILL.md must be valid UTF-8".to_string())
        })
}

/// Build a version's projected metadata from the already parsed SKILL.md.
/// Delivery to the durable catalog is the caller's job —
/// the SDK path delivers under the skill's name, the legacy path under its id — so
/// a skill is stored under exactly one durable id (no double-write).
fn build_version(
    skill_id: &str,
    spec: &awaken_ext_skills::SkillSpec,
    ordinal: u64,
    bundle: CanonicalSkillBundle,
    created_unix_nanos: u64,
) -> SkillVersion {
    let files = bundle.files;
    SkillVersion {
        id: format!("skver_{}_{ordinal}", skill_stem(skill_id)).into(),
        skill_id: skill_id.into(),
        version: ordinal,
        name: spec.name.clone(),
        description: spec.description.clone(),
        directory: bundle
            .source_directory
            .unwrap_or_else(|| skill_stem(&spec.name)),
        bundle_sha256: skill_bundle_sha256(&files),
        files,
        created_unix_nanos,
    }
}

fn store_error(error: SkillStoreError) -> axum::response::Response {
    match error {
        SkillStoreError::AlreadyExists(_) | SkillStoreError::VersionConflict(_) => {
            err(StatusCode::CONFLICT, error.to_string())
        }
        SkillStoreError::NotFound(_) => err(StatusCode::NOT_FOUND, error.to_string()),
        SkillStoreError::InvalidDefinition { .. }
        | SkillStoreError::InvalidVersion { .. }
        | SkillStoreError::BundleMismatch { .. }
        | SkillStoreError::InvalidSelection { .. } => {
            err(StatusCode::BAD_REQUEST, error.to_string())
        }
        SkillStoreError::LifecycleConflict { .. } => err(StatusCode::CONFLICT, error.to_string()),
        SkillStoreError::Io { .. }
        | SkillStoreError::Indeterminate { .. }
        | SkillStoreError::AuthorityUnavailable { .. } => {
            err(StatusCode::SERVICE_UNAVAILABLE, error.to_string())
        }
        SkillStoreError::CorruptData { .. }
        | SkillStoreError::EncodingFailure { .. }
        | SkillStoreError::Reference(_) => {
            err(StatusCode::INTERNAL_SERVER_ERROR, error.to_string())
        }
    }
}

// ---- Skill routes ----------------------------------------------------------

/// `POST /v1/skills` — the SDK multipart upload of SKILL.md plus support files.
async fn create_skill(
    State(state): State<Arc<SkillsApi>>,
    RequiredWorkspaceScope(workspace): RequiredWorkspaceScope,
    headers: HeaderMap,
    RawQuery(raw): RawQuery,
    multipart: ManagedMultipart,
) -> axum::response::Response {
    let surface = match resource_api_surface(raw.as_deref(), &headers, ManagedCapability::Skills) {
        Ok(surface) => surface,
        Err(message) => return err(StatusCode::BAD_REQUEST, message),
    };
    let (display_title, files) = match read_multipart(multipart).await {
        Ok(upload) => upload,
        Err(error) => return err(StatusCode::BAD_REQUEST, error),
    };
    let bundle = match canonicalize_skill_bundle(files) {
        Ok(bundle) => bundle,
        Err(error) => return err(StatusCode::BAD_REQUEST, error),
    };
    let parsed = match bundle_skill_md(&bundle) {
        Ok(content) => awaken_ext_skills::parse_skill_md("skill", content),
        Err(error) => return err(StatusCode::BAD_REQUEST, error),
    };
    let id = skill_catalog_id(&parsed.name);
    let version = build_version(
        &id,
        &parsed,
        1,
        bundle,
        state.clock.now().as_unix_nanos_u64(),
    );
    let definition = SkillDefinition {
        id: id.clone().into(),
        workspace_id: workspace,
        display_title,
        latest_version: 1,
        last_version: 1,
        timestamps: awaken_resource_contract::ResourceTimestamps::created(
            version.created_unix_nanos,
        ),
    };
    let projected = project_definition(&definition, &version, surface);
    let Some(result) = state.create(definition.clone(), version).await else {
        return err(
            StatusCode::CONFLICT,
            "this server has no durable skill store",
        );
    };
    match result {
        Ok(()) => (StatusCode::OK, Json(projected)).into_response(),
        Err(error) => store_error(error),
    }
}

/// `GET /v1/skills` — the registered skills as a cursor page. Includes durable
/// delivered skills the in-memory registry does not track (e.g. after a restart,
/// when the registry is empty but the durable catalog persists), so a skill
/// uploaded before a restart still lists.
async fn list_skills(
    State(state): State<Arc<SkillsApi>>,
    RequiredWorkspaceScope(workspace): RequiredWorkspaceScope,
    headers: HeaderMap,
    RawQuery(raw): RawQuery,
) -> axum::response::Response {
    let surface = match resource_api_surface(raw.as_deref(), &headers, ManagedCapability::Skills) {
        Ok(surface) => surface,
        Err(message) => return err(StatusCode::BAD_REQUEST, message),
    };
    let (page, source) = match surface {
        ManagedResourceApiSurface::CapabilityBeta => {
            match serde_urlencoded::from_str::<BetaSkillListParams>(&without_beta_selector(
                raw.as_deref(),
            )) {
                Ok(query) => (
                    PageQuery {
                        page: query.page,
                        limit: query.limit.map(usize::from),
                    },
                    query.source,
                ),
                Err(error) => return err(StatusCode::BAD_REQUEST, error.to_string()),
            }
        }
        ManagedResourceApiSurface::QueryBeta | ManagedResourceApiSurface::Ga => {
            match serde_urlencoded::from_str::<SkillListParams>(&without_beta_selector(
                raw.as_deref(),
            )) {
                Ok(query) => (
                    PageQuery {
                        page: query.page,
                        limit: query.limit.map(usize::from),
                    },
                    query.source,
                ),
                Err(error) => return err(StatusCode::BAD_REQUEST, error.to_string()),
            }
        }
    };
    if source
        .as_deref()
        .is_some_and(|source| !matches!(source, "custom" | "anthropic"))
    {
        return err(
            StatusCode::BAD_REQUEST,
            "source must be `custom` or `anthropic`",
        );
    }
    let definitions = match state.definitions(&workspace).await {
        Ok(definitions) => definitions,
        Err(error) => return store_error(error),
    };
    if source.as_deref() == Some("anthropic") {
        return (
            StatusCode::OK,
            Json(PageCursor::<SkillWire>::single(Vec::new())),
        )
            .into_response();
    }
    let mut data = Vec::with_capacity(definitions.len());
    for definition in &definitions {
        let versions = match state.versions(&workspace, definition.id.as_str()).await {
            Some(Ok(versions)) => versions,
            Some(Err(error)) => return store_error(error),
            None => Vec::new(),
        };
        let Some(latest) = versions
            .iter()
            .find(|version| version.version == definition.latest_version)
        else {
            return err(
                StatusCode::INTERNAL_SERVER_ERROR,
                "skill latest version is missing",
            );
        };
        data.push(project_definition(definition, latest, surface));
    }
    (
        StatusCode::OK,
        Json(paginate(data, &page, |skill| match skill {
            SkillWire::Beta(skill) => skill.id.as_str(),
            SkillWire::Ga(skill) => skill.id.as_str(),
        })),
    )
        .into_response()
}

async fn retrieve_skill(
    State(state): State<Arc<SkillsApi>>,
    RequiredWorkspaceScope(workspace): RequiredWorkspaceScope,
    Path(id): Path<String>,
    headers: HeaderMap,
    RawQuery(raw): RawQuery,
) -> axum::response::Response {
    let surface = match resource_api_surface(raw.as_deref(), &headers, ManagedCapability::Skills) {
        Ok(surface) => surface,
        Err(message) => return err(StatusCode::BAD_REQUEST, message),
    };
    match state.definition(&workspace, &id).await {
        Some(Ok(Some(definition))) => match find_version(&state, &workspace, &id, "latest").await {
            Ok(Some(latest)) => (
                StatusCode::OK,
                Json(project_definition(&definition, &latest, surface)),
            )
                .into_response(),
            Ok(None) => err(
                StatusCode::INTERNAL_SERVER_ERROR,
                "skill latest version is missing",
            ),
            Err(error) => store_error(error),
        },
        Some(Err(error)) => store_error(error),
        None => err(StatusCode::NOT_FOUND, format!("skill `{id}` not found")),
        Some(Ok(None)) => err(StatusCode::NOT_FOUND, format!("skill `{id}` not found")),
    }
}

async fn delete_skill(
    State(state): State<Arc<SkillsApi>>,
    RequiredWorkspaceScope(workspace): RequiredWorkspaceScope,
    Path(id): Path<String>,
    headers: HeaderMap,
    RawQuery(raw): RawQuery,
) -> axum::response::Response {
    let surface = match resource_api_surface(raw.as_deref(), &headers, ManagedCapability::Skills) {
        Ok(surface) => surface,
        Err(message) => return err(StatusCode::BAD_REQUEST, message),
    };
    let definition = match state.definition(&workspace, &id).await {
        Some(Ok(Some(definition))) => definition,
        Some(Err(error)) => return store_error(error),
        Some(Ok(None)) | None => {
            return err(StatusCode::NOT_FOUND, format!("skill `{id}` not found"));
        }
    };
    let now = state.clock.now_ms();
    if let Err(error) = state
        .purge
        .schedule_purge(
            ResourceTarget::new(&workspace, ResourceKind::Skill, &id),
            Some(definition.latest_version),
            now,
            now,
        )
        .await
    {
        return err(StatusCode::INTERNAL_SERVER_ERROR, error.to_string());
    }
    match state.delete(&workspace, &id).await {
        Some(Ok(true)) => {
            (StatusCode::OK, Json(project_deleted_skill(id, surface))).into_response()
        }
        Some(Ok(false)) | None => err(StatusCode::NOT_FOUND, format!("skill `{id}` not found")),
        Some(Err(error)) => store_error(error),
    }
}

// ---- Version routes --------------------------------------------------------

async fn create_version(
    State(state): State<Arc<SkillsApi>>,
    RequiredWorkspaceScope(workspace): RequiredWorkspaceScope,
    Path(id): Path<String>,
    headers: HeaderMap,
    RawQuery(raw): RawQuery,
    multipart: ManagedMultipart,
) -> axum::response::Response {
    let surface = match resource_api_surface(raw.as_deref(), &headers, ManagedCapability::Skills) {
        Ok(surface) => surface,
        Err(message) => return err(StatusCode::BAD_REQUEST, message),
    };
    let definition = match state.definition(&workspace, &id).await {
        Some(Ok(Some(definition))) => definition,
        Some(Err(error)) => return store_error(error),
        Some(Ok(None)) | None => {
            return err(StatusCode::NOT_FOUND, format!("skill `{id}` not found"));
        }
    };
    if let Some(expected) = headers
        .get(axum::http::header::IF_MATCH)
        .and_then(|value| value.to_str().ok())
        .map(|value| value.trim_matches('"'))
        && expected != definition.latest_version.to_string()
    {
        return err(
            StatusCode::CONFLICT,
            format!(
                "skill `{id}` changed: expected version {expected}, latest is {}",
                definition.latest_version
            ),
        );
    }
    let (_title, files) = match read_multipart(multipart).await {
        Ok(upload) => upload,
        Err(error) => return err(StatusCode::BAD_REQUEST, error),
    };
    let bundle = match canonicalize_skill_bundle(files) {
        Ok(bundle) => bundle,
        Err(error) => return err(StatusCode::BAD_REQUEST, error),
    };
    let parsed = match bundle_skill_md(&bundle) {
        Ok(content) => awaken_ext_skills::parse_skill_md("skill", content),
        Err(error) => return err(StatusCode::BAD_REQUEST, error),
    };
    let next = match definition.checked_next_version() {
        Ok(next) => next,
        Err(error) => return store_error(error),
    };
    let version = build_version(
        &id,
        &parsed,
        next,
        bundle,
        state.clock.now().as_unix_nanos_u64(),
    );
    let projected = project_version(&version, surface);
    match state.append_version(&workspace, &id, version).await {
        Some(Ok(())) => (StatusCode::OK, Json(projected)).into_response(),
        Some(Err(error)) => store_error(error),
        None => err(
            StatusCode::CONFLICT,
            "this server has no durable skill store",
        ),
    }
}

async fn list_versions(
    State(state): State<Arc<SkillsApi>>,
    RequiredWorkspaceScope(workspace): RequiredWorkspaceScope,
    Path(id): Path<String>,
    headers: HeaderMap,
    RawQuery(raw): RawQuery,
) -> axum::response::Response {
    let surface = match resource_api_surface(raw.as_deref(), &headers, ManagedCapability::Skills) {
        Ok(surface) => surface,
        Err(message) => return err(StatusCode::BAD_REQUEST, message),
    };
    let page = match surface {
        ManagedResourceApiSurface::CapabilityBeta => {
            serde_urlencoded::from_str::<BetaSkillVersionListParams>(&without_beta_selector(
                raw.as_deref(),
            ))
            .map(|query| PageQuery {
                page: query.page,
                limit: query.limit.map(usize::from),
            })
        }
        ManagedResourceApiSurface::QueryBeta | ManagedResourceApiSurface::Ga => {
            serde_urlencoded::from_str::<SkillVersionListParams>(&without_beta_selector(
                raw.as_deref(),
            ))
            .map(|query| PageQuery {
                page: query.page,
                limit: query.limit.map(usize::from),
            })
        }
    };
    let page = match page {
        Ok(page) => page,
        Err(error) => return err(StatusCode::BAD_REQUEST, error.to_string()),
    };
    match state.versions(&workspace, &id).await {
        Some(Ok(versions)) if !versions.is_empty() => {
            let data: Vec<_> = versions
                .iter()
                .map(|version| project_version(version, surface))
                .collect();
            (
                StatusCode::OK,
                Json(paginate(data, &page, |version| match version {
                    SkillVersionWire::Beta(version) => version.id.as_str(),
                    SkillVersionWire::Ga(version) => version.id.as_str(),
                })),
            )
                .into_response()
        }
        Some(Err(error)) => store_error(error),
        Some(Ok(_)) | None => err(StatusCode::NOT_FOUND, format!("skill `{id}` not found")),
    }
}

async fn find_version(
    state: &SkillsApi,
    workspace: &str,
    skill_id: &str,
    reference: &str,
) -> Result<Option<SkillVersion>, SkillStoreError> {
    let versions = state
        .versions(workspace, skill_id)
        .await
        .unwrap_or_else(|| Ok(Vec::new()))?;
    if reference == "latest" {
        return Ok(versions.into_iter().last());
    }
    Ok(versions.into_iter().find(|version| {
        version.version.to_string() == reference || version.id.as_str() == reference
    }))
}

async fn retrieve_version(
    State(state): State<Arc<SkillsApi>>,
    RequiredWorkspaceScope(workspace): RequiredWorkspaceScope,
    Path((id, version)): Path<(String, String)>,
    headers: HeaderMap,
    RawQuery(raw): RawQuery,
) -> axum::response::Response {
    let surface = match resource_api_surface(raw.as_deref(), &headers, ManagedCapability::Skills) {
        Ok(surface) => surface,
        Err(message) => return err(StatusCode::BAD_REQUEST, message),
    };
    match find_version(&state, &workspace, &id, &version).await {
        Ok(Some(version)) => {
            (StatusCode::OK, Json(project_version(&version, surface))).into_response()
        }
        Ok(None) => err(StatusCode::NOT_FOUND, "skill version not found"),
        Err(error) => store_error(error),
    }
}

async fn delete_version(
    State(state): State<Arc<SkillsApi>>,
    RequiredWorkspaceScope(workspace): RequiredWorkspaceScope,
    Path((id, version)): Path<(String, String)>,
    headers: HeaderMap,
    RawQuery(raw): RawQuery,
) -> axum::response::Response {
    let surface = match resource_api_surface(raw.as_deref(), &headers, ManagedCapability::Skills) {
        Ok(surface) => surface,
        Err(message) => return err(StatusCode::BAD_REQUEST, message),
    };
    let found = match find_version(&state, &workspace, &id, &version).await {
        Ok(Some(version)) => version,
        Ok(None) => return err(StatusCode::NOT_FOUND, "skill version not found"),
        Err(error) => return store_error(error),
    };
    match state.delete_version(&workspace, &id, found.version).await {
        Some(Ok(true)) => (
            StatusCode::OK,
            Json(project_deleted_version(found.id.to_string(), surface)),
        )
            .into_response(),
        Some(Ok(false)) | None => err(StatusCode::NOT_FOUND, "skill version not found"),
        Some(Err(error)) => store_error(error),
    }
}

fn project_deleted_skill(id: String, surface: ManagedResourceApiSurface) -> DeletedSkillWire {
    match surface {
        ManagedResourceApiSurface::CapabilityBeta => DeletedSkillWire::Legacy(LegacyDeletedSkill {
            id,
            kind: DeletedSkillObjectType::SkillDeleted,
        }),
        ManagedResourceApiSurface::QueryBeta | ManagedResourceApiSurface::Ga => {
            DeletedSkillWire::Current(DeletedSkill {
                skill_id: id.clone(),
                id,
                kind: DeletedSkillObjectType::SkillDeleted,
            })
        }
    }
}

fn project_deleted_version(
    id: String,
    surface: ManagedResourceApiSurface,
) -> DeletedSkillVersionWire {
    match surface {
        ManagedResourceApiSurface::CapabilityBeta => {
            DeletedSkillVersionWire::Legacy(LegacyDeletedSkillVersion {
                id,
                kind: DeletedSkillVersionObjectType::SkillVersionDeleted,
            })
        }
        ManagedResourceApiSurface::QueryBeta | ManagedResourceApiSurface::Ga => {
            DeletedSkillVersionWire::Current(DeletedSkillVersion {
                skill_version_id: id.clone(),
                id,
                kind: DeletedSkillVersionObjectType::SkillVersionDeleted,
            })
        }
    }
}

fn crc32_ieee(bytes: &[u8]) -> u32 {
    let mut crc = 0xFFFF_FFFFu32;
    for &byte in bytes {
        crc ^= u32::from(byte);
        for _ in 0..8 {
            let mask = (crc & 1).wrapping_neg();
            crc = (crc >> 1) ^ (0xEDB8_8320 & mask);
        }
    }
    !crc
}

/// Build a standard stored (uncompressed) ZIP archive for a Skill version.
///
/// Matches Anthropic's `/v1/skills/:id/versions/:version/content` contract:
/// `@anthropic-ai/sdk` >= 1.25.0 parses Skill downloads with an in-process ZIP
/// reader (`readZip`), while older SDKs extract ZIP via `unzip`. Using stored
/// (method 0) entries keeps UTF-8 `SKILL.md` bytes directly inspectable and
/// preserves POSIX executable mode bits in the Unix external-attributes field.
fn version_archive(version: &SkillVersion) -> Result<Vec<u8>, String> {
    let wrapper = skill_stem(&version.name);
    let mut out = Vec::new();
    let mut central = Vec::new();
    let entry_count = u16::try_from(version.files.len())
        .map_err(|_| "build Skill version archive: too many files for ZIP".to_owned())?;

    for file in &version.files {
        let name = format!("{wrapper}/{}", file.path);
        let name_bytes = name.as_bytes();
        let name_len = u16::try_from(name_bytes.len())
            .map_err(|_| format!("build Skill version archive: path too long: {name}"))?;
        let data = file.content.as_slice();
        let data_len = u32::try_from(data.len())
            .map_err(|_| format!("build Skill version archive: file too large: {name}"))?;
        let local_offset = u32::try_from(out.len()).map_err(|_| {
            "build Skill version archive: archive exceeds 4GiB ZIP limit".to_owned()
        })?;
        let crc = crc32_ieee(data);
        let unix_mode: u32 = if file.executable { 0o100755 } else { 0o100644 };
        let external_attrs = unix_mode << 16;
        // UTF-8 filename flag (bit 11).
        let flags: u16 = 0x0800;

        // Local file header (PK\x03\x04)
        out.extend_from_slice(&0x0403_4b50u32.to_le_bytes());
        out.extend_from_slice(&20u16.to_le_bytes()); // version needed: 2.0
        out.extend_from_slice(&flags.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes()); // method: stored
        out.extend_from_slice(&0u16.to_le_bytes()); // mod time
        out.extend_from_slice(&0x0021u16.to_le_bytes()); // mod date (1980-01-01)
        out.extend_from_slice(&crc.to_le_bytes());
        out.extend_from_slice(&data_len.to_le_bytes());
        out.extend_from_slice(&data_len.to_le_bytes());
        out.extend_from_slice(&name_len.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes()); // extra len
        out.extend_from_slice(name_bytes);
        out.extend_from_slice(data);

        // Central directory header (PK\x01\x02)
        central.extend_from_slice(&0x0201_4b50u32.to_le_bytes());
        central.extend_from_slice(&0x0314u16.to_le_bytes()); // version made by: Unix (3) + 2.0 (20)
        central.extend_from_slice(&20u16.to_le_bytes()); // version needed: 2.0
        central.extend_from_slice(&flags.to_le_bytes());
        central.extend_from_slice(&0u16.to_le_bytes()); // method: stored
        central.extend_from_slice(&0u16.to_le_bytes()); // mod time
        central.extend_from_slice(&0x0021u16.to_le_bytes()); // mod date
        central.extend_from_slice(&crc.to_le_bytes());
        central.extend_from_slice(&data_len.to_le_bytes());
        central.extend_from_slice(&data_len.to_le_bytes());
        central.extend_from_slice(&name_len.to_le_bytes());
        central.extend_from_slice(&0u16.to_le_bytes()); // extra len
        central.extend_from_slice(&0u16.to_le_bytes()); // comment len
        central.extend_from_slice(&0u16.to_le_bytes()); // disk start
        central.extend_from_slice(&0u16.to_le_bytes()); // internal attrs
        central.extend_from_slice(&external_attrs.to_le_bytes());
        central.extend_from_slice(&local_offset.to_le_bytes());
        central.extend_from_slice(name_bytes);
    }

    let central_offset = u32::try_from(out.len())
        .map_err(|_| "build Skill version archive: archive exceeds 4GiB ZIP limit".to_owned())?;
    let central_size = u32::try_from(central.len())
        .map_err(|_| "build Skill version archive: central directory too large".to_owned())?;
    out.extend_from_slice(&central);

    // End of central directory record (PK\x05\x06)
    out.extend_from_slice(&0x0605_4b50u32.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes()); // disk number
    out.extend_from_slice(&0u16.to_le_bytes()); // start disk
    out.extend_from_slice(&entry_count.to_le_bytes());
    out.extend_from_slice(&entry_count.to_le_bytes());
    out.extend_from_slice(&central_size.to_le_bytes());
    out.extend_from_slice(&central_offset.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes()); // comment len
    Ok(out)
}

/// `GET /v1/skills/:id/versions/:version/content` — the immutable bundle as a
/// ZIP archive. The official `setupSkills` helper consumes this endpoint through
/// `skills.versions.download()` and requires a ZIP archive, not a bare SKILL.md.
async fn version_content(
    State(state): State<Arc<SkillsApi>>,
    RequiredWorkspaceScope(workspace): RequiredWorkspaceScope,
    Path((id, version)): Path<(String, String)>,
    headers: HeaderMap,
    RawQuery(raw): RawQuery,
) -> axum::response::Response {
    // SDK 0.105..0.121 sends the Skills beta header (`CapabilityBeta`),
    // 0.122..0.132 sends `?beta=true` (`QueryBeta`), and 1.18+/2.18+ dropped
    // `?beta=true` (`Ga`) on `beta.skills.versions.download`. All three enter
    // the same archive handler.
    if let Err(message) = resource_api_surface(raw.as_deref(), &headers, ManagedCapability::Skills)
    {
        return err(StatusCode::BAD_REQUEST, message);
    }
    match find_version(&state, &workspace, &id, &version).await {
        Ok(Some(version)) => match version_archive(&version) {
            Ok(content) => {
                let mut headers = HeaderMap::new();
                headers.insert(
                    header::CONTENT_TYPE,
                    HeaderValue::from_static("application/zip"),
                );
                headers.insert(
                    header::CONTENT_DISPOSITION,
                    HeaderValue::from_static("attachment; filename=skill.zip"),
                );
                (StatusCode::OK, headers, content).into_response()
            }
            Err(error) => err(StatusCode::INTERNAL_SERVER_ERROR, error),
        },
        Ok(None) => err(StatusCode::NOT_FOUND, "skill version not found"),
        Err(error) => store_error(error),
    }
}

/// Retrieve one support file from the immutable uploaded bundle. Traversal and
/// absolute paths are rejected by the same normalization used at ingestion.
async fn version_file(
    State(state): State<Arc<SkillsApi>>,
    RequiredWorkspaceScope(workspace): RequiredWorkspaceScope,
    Path((id, version, path)): Path<(String, String, String)>,
    headers: HeaderMap,
    RawQuery(raw): RawQuery,
) -> axum::response::Response {
    match resource_api_surface(raw.as_deref(), &headers, ManagedCapability::Skills) {
        Ok(ManagedResourceApiSurface::CapabilityBeta | ManagedResourceApiSurface::QueryBeta) => {}
        Ok(ManagedResourceApiSurface::Ga) => {
            return err(StatusCode::NOT_FOUND, "GA Skills has no file endpoint");
        }
        Err(message) => return err(StatusCode::BAD_REQUEST, message),
    }
    let normalized = match normalize_bundle_path(&path) {
        Ok(path) => path,
        Err(error) => return err(StatusCode::BAD_REQUEST, error),
    };
    match find_version(&state, &workspace, &id, &version).await {
        Ok(Some(version)) => match version.files.iter().find(|file| file.path == normalized) {
            Some(file) => (StatusCode::OK, file.content.clone()).into_response(),
            None => err(StatusCode::NOT_FOUND, "skill version file not found"),
        },
        Ok(None) => err(StatusCode::NOT_FOUND, "skill version not found"),
        Err(error) => store_error(error),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn skill_failure_status_depends_on_cause_not_backend_or_message() {
        // R1 caller invalid/missing => 400/404; R2 known conflict => 409;
        // R3 IO/indeterminate/missing authority => 503; R4 corrupted durable
        // data/encoding/reference refusal => 500. Identical diagnostics keep
        // cause classification independent of message text and substrate.
        for (cause, status) in [
            (
                SkillStoreError::InvalidSelection {
                    detail: "same".into(),
                },
                StatusCode::BAD_REQUEST,
            ),
            (
                SkillStoreError::InvalidDefinition {
                    detail: "same".into(),
                },
                StatusCode::BAD_REQUEST,
            ),
            (
                SkillStoreError::InvalidVersion {
                    detail: "same".into(),
                },
                StatusCode::BAD_REQUEST,
            ),
            (
                SkillStoreError::BundleMismatch {
                    detail: "same".into(),
                },
                StatusCode::BAD_REQUEST,
            ),
            (
                SkillStoreError::NotFound("same".into()),
                StatusCode::NOT_FOUND,
            ),
            (
                SkillStoreError::AlreadyExists("same".into()),
                StatusCode::CONFLICT,
            ),
            (
                SkillStoreError::VersionConflict("same".into()),
                StatusCode::CONFLICT,
            ),
            (
                SkillStoreError::LifecycleConflict {
                    detail: "same".into(),
                },
                StatusCode::CONFLICT,
            ),
            (
                SkillStoreError::from(std::io::Error::new(
                    std::io::ErrorKind::ConnectionReset,
                    "same",
                )),
                StatusCode::SERVICE_UNAVAILABLE,
            ),
            (
                SkillStoreError::Indeterminate {
                    detail: "same".into(),
                },
                StatusCode::SERVICE_UNAVAILABLE,
            ),
            (
                SkillStoreError::AuthorityUnavailable {
                    detail: "same".into(),
                },
                StatusCode::SERVICE_UNAVAILABLE,
            ),
            (
                SkillStoreError::CorruptData {
                    detail: "same".into(),
                },
                StatusCode::INTERNAL_SERVER_ERROR,
            ),
            (
                SkillStoreError::EncodingFailure {
                    detail: "same".into(),
                },
                StatusCode::INTERNAL_SERVER_ERROR,
            ),
            (
                SkillStoreError::Reference(
                    awaken_resource_contract::ResourcePurgeError::StaleClaim,
                ),
                StatusCode::INTERNAL_SERVER_ERROR,
            ),
        ] {
            assert_eq!(store_error(cause).status(), status);
        }
    }

    use awaken_runtime_contract::runs::scope::WorkspaceScope;
    use awaken_skill_store::InMemorySkillStore;
    use axum::body::Body;
    use axum::http::Request;
    use tower::ServiceExt;

    #[test]
    fn empty_skill_display_name_matches_python_multipart_omission() {
        // Metamorphic request relation derived from both official serializers:
        // TS emits a `display_name` text part containing `""`; Python omits the
        // part. Both must select the manifest-derived name, while non-empty
        // input remains an explicit override.
        assert_eq!(optional_multipart_text(String::new()), None);
        assert_eq!(
            optional_multipart_text("Managed Skill".into()).as_deref(),
            Some("Managed Skill")
        );
    }

    #[test]
    fn skill_and_version_dtos_emit_only_official_response_fields() {
        // Cause/effect decision table: S1 Skill projection -> seven official
        // fields; S2 Version projection -> eight official fields; S3 deletion ->
        // id/type only. Durable bundle hashes, file manifests, and executable
        // flags remain repository facts and do not become a parallel wire API.
        let definition = SkillDefinition {
            id: "skill_1".into(),
            workspace_id: "workspace".into(),
            display_title: Some("Skill".into()),
            latest_version: 2,
            last_version: 2,
            timestamps: awaken_resource_contract::ResourceTimestamps::created(1_000_000),
        };
        let version = SkillVersion {
            id: "skver_1".into(),
            skill_id: "skill_1".into(),
            version: 2,
            name: "skill".into(),
            description: "description".into(),
            directory: "skill".into(),
            bundle_sha256: "sha256:test".into(),
            files: Vec::new(),
            created_unix_nanos: 1_000_000,
        };
        let beta_skill = serde_json::to_value(project_definition(
            &definition,
            &version,
            ManagedResourceApiSurface::CapabilityBeta,
        ))
        .unwrap();
        assert_eq!(beta_skill.as_object().unwrap().len(), 7, "S1 beta");
        let ga_skill = serde_json::to_value(project_definition(
            &definition,
            &version,
            ManagedResourceApiSurface::Ga,
        ))
        .unwrap();
        assert_eq!(ga_skill.as_object().unwrap().len(), 7, "S1 GA");
        assert!(ga_skill["source"].is_object(), "S1 GA source object");
        assert_eq!(ga_skill["latest_version_id"], "skver_1", "S1 GA");

        let beta_version = serde_json::to_value(project_version(
            &version,
            ManagedResourceApiSurface::CapabilityBeta,
        ))
        .unwrap();
        assert_eq!(beta_version.as_object().unwrap().len(), 8, "S2 beta");
        let ga_version =
            serde_json::to_value(project_version(&version, ManagedResourceApiSurface::Ga)).unwrap();
        assert_eq!(ga_version.as_object().unwrap().len(), 6, "S2 GA");
        assert_eq!(
            serde_json::to_value(project_version(
                &version,
                ManagedResourceApiSurface::QueryBeta,
            ))
            .unwrap(),
            ga_version,
            "S2 post-GA Beta namespace shares the GA Skill DTO"
        );
        assert!(ga_version.get("directory").is_none(), "S2 no beta fields");
        assert!(ga_version.get("files").is_none(), "S2 no extension fields");
        let legacy_deleted = serde_json::to_value(project_deleted_skill(
            "skill_1".into(),
            ManagedResourceApiSurface::CapabilityBeta,
        ))
        .unwrap();
        assert_eq!(
            legacy_deleted.as_object().unwrap().len(),
            2,
            "S3 legacy capability beta"
        );
        assert!(
            legacy_deleted.get("skill_id").is_none(),
            "S3 legacy omits skill_id"
        );
        let deleted = serde_json::to_value(project_deleted_skill(
            "skill_1".into(),
            ManagedResourceApiSurface::QueryBeta,
        ))
        .unwrap();
        assert_eq!(deleted.as_object().unwrap().len(), 3, "S3 query beta");
        assert_eq!(deleted["skill_id"], "skill_1", "S3 query beta");
        let legacy_deleted_ver = serde_json::to_value(project_deleted_version(
            "1".into(),
            ManagedResourceApiSurface::CapabilityBeta,
        ))
        .unwrap();
        assert_eq!(
            legacy_deleted_ver.as_object().unwrap().len(),
            2,
            "S3 legacy version"
        );
        assert!(
            legacy_deleted_ver.get("skill_version_id").is_none(),
            "S3 legacy omits skill_version_id"
        );
        let deleted_ver = serde_json::to_value(project_deleted_version(
            "1".into(),
            ManagedResourceApiSurface::Ga,
        ))
        .unwrap();
        assert_eq!(deleted_ver.as_object().unwrap().len(), 3, "S3 GA version");
        assert_eq!(deleted_ver["skill_version_id"], "1", "S3 GA version");
    }

    async fn purge_scheduler() -> Arc<dyn awaken_resource_contract::ResourcePurgeScheduler> {
        Arc::new(awaken_resource_application::RepositoryPurgeScheduler::new(
            Arc::new(
                awaken_resource_store::SqliteResourceStore::in_memory()
                    .await
                    .expect("resource lifecycle"),
            ),
        ))
    }

    async fn get(router: &Router, uri: &str) -> (StatusCode, String) {
        let mut request = Request::builder().uri(uri).body(Body::empty()).unwrap();
        request
            .extensions_mut()
            .insert(WorkspaceScope("test".into()));
        let resp = router.clone().oneshot(request).await.unwrap();
        let status = resp.status();
        let bytes = axum::body::to_bytes(resp.into_body(), 1 << 20)
            .await
            .unwrap();
        (status, String::from_utf8_lossy(&bytes).to_string())
    }

    async fn get_in(router: &Router, uri: &str, workspace: &str) -> (StatusCode, String) {
        let mut request = Request::builder().uri(uri).body(Body::empty()).unwrap();
        request
            .extensions_mut()
            .insert(WorkspaceScope(workspace.to_string()));
        let resp = router.clone().oneshot(request).await.unwrap();
        let status = resp.status();
        let bytes = axum::body::to_bytes(resp.into_body(), 1 << 20)
            .await
            .unwrap();
        (status, String::from_utf8_lossy(&bytes).to_string())
    }

    async fn get_beta_in(router: &Router, uri: &str, workspace: &str) -> (StatusCode, String) {
        let separator = if uri.contains('?') { '&' } else { '?' };
        let mut request = Request::builder()
            .uri(format!("{uri}{separator}beta=true"))
            .header("anthropic-beta", ManagedCapability::Skills.beta())
            .body(Body::empty())
            .unwrap();
        request
            .extensions_mut()
            .insert(WorkspaceScope(workspace.to_string()));
        let resp = router.clone().oneshot(request).await.unwrap();
        let status = resp.status();
        let bytes = axum::body::to_bytes(resp.into_body(), 1 << 20)
            .await
            .unwrap();
        (status, String::from_utf8_lossy(&bytes).to_string())
    }

    async fn persist_directly(store: &dyn SkillStore, workspace: &str, id: &str, content: &str) {
        let bundle = canonicalize_skill_bundle(vec![UploadedSkillBundleFile {
            path: "SKILL.md".into(),
            content: content.as_bytes().to_vec(),
            executable: false,
        }])
        .unwrap();
        let version = build_version(
            id,
            &awaken_ext_skills::parse_skill_md("skill", content),
            1,
            bundle,
            awaken_time::system_clock().now().as_unix_nanos_u64(),
        );
        store
            .create(
                SkillDefinition {
                    id: id.into(),
                    workspace_id: workspace.into(),
                    display_title: None,
                    latest_version: 1,
                    last_version: 1,
                    timestamps: Default::default(),
                },
                version,
            )
            .await
            .unwrap();
    }

    /// Cause/effect graph: identical Skill ids in distinct Workspaces are
    /// distinct aggregates. A selected Workspace may read its value and list;
    /// another Workspace receives no identity or content disclosure.
    ///
    /// | Rule | Stored in A | Selected Workspace | Effect |
    /// |---|---|---|---|
    /// | S1 | yes | A | retrieve succeeds |
    /// | S2 | yes | B | retrieve 404; list omits id |
    #[tokio::test]
    async fn the_same_skill_id_is_isolated_by_workspace() {
        let store: Arc<dyn SkillStore> = Arc::new(InMemorySkillStore::new());
        persist_directly(
            store.as_ref(),
            "ws_a",
            "private",
            "---\nname: private\ndescription: a\n---\nsecret-a",
        )
        .await;
        let router = skills_router(
            Some(store),
            purge_scheduler().await,
            awaken_time::system_clock(),
        );
        let id = "private";
        assert_eq!(
            get_in(&router, &format!("/v1/skills/{id}"), "ws_a").await.0,
            StatusCode::OK
        );
        assert_eq!(
            get_in(&router, &format!("/v1/skills/{id}"), "ws_b").await.0,
            StatusCode::NOT_FOUND
        );
        assert!(
            !get_in(&router, "/v1/skills", "ws_b")
                .await
                .1
                .contains("private")
        );
    }

    /// Cause/effect graph: a Skill committed directly to the authoritative
    /// repository, without HTTP-local state, must remain retrievable/listable by
    /// the same stable id; an unknown id remains 404.
    ///
    /// | Rule | Durable aggregate | Requested id | Effect |
    /// |---|---|---|---|
    /// | D1 | present | exact/latest | metadata and content returned |
    /// | D2 | present | unknown | 404 |
    #[tokio::test]
    async fn a_durable_only_skill_resolves_by_its_catalog_id() {
        let store: Arc<dyn SkillStore> = Arc::new(InMemorySkillStore::new());
        let workspace = "test".to_string();
        // Deliver straight to the durable repository — the API reads the same truth.
        persist_directly(
            store.as_ref(),
            &workspace,
            "Greeter",
            "---\nname: Greeter\ndescription: hi\n---\nsay hello",
        )
        .await;
        let router = skills_router(
            Some(store),
            purge_scheduler().await,
            awaken_time::system_clock(),
        );
        let cid = "Greeter";

        // The advertised catalog id retrieves the skill via the durable fallback…
        let (status, _) = get_in(&router, &format!("/v1/skills/{cid}"), &workspace).await;
        assert_eq!(status, StatusCode::OK, "catalog id retrieves the skill");
        // …and `version: "latest"` downloads its content (what the worker fetches).
        let (status, body) = get_beta_in(
            &router,
            &format!("/v1/skills/{cid}/versions/latest/content"),
            &workspace,
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert!(
            body.contains("say hello"),
            "latest content downloads: {body}"
        );
        // The list surfaces the durable skill under its stable stem (the durability
        // contract). The tagged catalog id is what advertisement offers the worker,
        // and both forms resolve on retrieve/download (asserted above).
        let (_, list) = get_in(&router, "/v1/skills", &workspace).await;
        assert!(
            list.contains("Greeter"),
            "list surfaces the durable stem: {list}"
        );
        // An unknown id is a clean 404.
        let (status, _) = get(&router, "/v1/skills/skill_deadbeefdeadbeef").await;
        assert_eq!(status, StatusCode::NOT_FOUND);
    }
}
