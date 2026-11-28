// @formal surface requirement=resource.files.resource_lifecycle
// @formal reason: Selected views reuse the original FileApplication effect kernel and concrete
// @formal reason: source roles. This value owns no claim, store, receipt, lifecycle or retry authority.
//! The original File effects over their explicitly selected metadata/bytes/reference sources.

use super::{
    ArtifactCapture, ArtifactPublication, FileApplication, FileArtifactEffects, FileCatalog,
    FileRecord, FileStore, ReplaceArtifactCapture, ReplaceArtifactCaptureOutcome,
    ResourcePurgeError, ResourceReferenceIndex, file_catalog_error,
};
use std::sync::Arc;

pub(super) struct FileEffectSources<'a> {
    pub(super) catalog: &'a dyn FileCatalog,
    pub(super) store: &'a dyn FileStore,
    pub(super) references: &'a dyn ResourceReferenceIndex,
}

impl FileEffectSources<'_> {
    async fn capture(
        &self,
        workspace: &str,
        session: &str,
    ) -> Result<Option<ArtifactCapture>, ResourcePurgeError> {
        self.catalog
            .artifact_capture(workspace, session)
            .await
            .map_err(file_catalog_error)
    }

    async fn replace(
        &self,
        request: ReplaceArtifactCapture,
    ) -> Result<ReplaceArtifactCaptureOutcome, ResourcePurgeError> {
        self.catalog
            .replace_artifact_capture(request)
            .await
            .map_err(file_catalog_error)
    }
}

impl FileApplication {
    pub(super) fn file_effect_sources(&self) -> FileEffectSources<'_> {
        FileEffectSources {
            catalog: self.catalog.as_ref(),
            store: self.store.as_ref(),
            references: self.reclamation.as_ref(),
        }
    }
}

struct PreparedFileEffects {
    application: Arc<FileApplication>,
    catalog: Arc<dyn FileCatalog>,
    store: Arc<dyn FileStore>,
    references: Arc<dyn ResourceReferenceIndex>,
}

impl PreparedFileEffects {
    fn sources(&self) -> FileEffectSources<'_> {
        FileEffectSources {
            catalog: self.catalog.as_ref(),
            store: self.store.as_ref(),
            references: self.references.as_ref(),
        }
    }
}

pub(super) fn prepare(
    application: Arc<FileApplication>,
    resource: Option<Arc<dyn std::any::Any + Send + Sync>>,
) -> Result<Arc<dyn FileArtifactEffects>, ResourcePurgeError> {
    if resource.is_none() {
        return Ok(application);
    }
    // Complete all required source selections synchronously, before any effect.
    // Preparation may not open bytes, query metadata or acquire a second pool.
    let catalog = application
        .catalog
        .clone()
        .prepare_file_catalog(resource.clone())
        .map_err(file_catalog_error)?;
    let store = application
        .store
        .clone()
        .prepare_file_store(resource.clone())
        .map_err(ResourcePurgeError::from)?;
    let references: Arc<dyn ResourceReferenceIndex> = application.reclamation.clone();
    let references = references.prepare_reference_index(resource)?;
    Ok(Arc::new(PreparedFileEffects {
        application,
        catalog,
        store,
        references,
    }))
}

#[async_trait::async_trait]
impl FileArtifactEffects for FileApplication {
    async fn artifact_capture(
        &self,
        workspace: &str,
        session: &str,
    ) -> Result<Option<ArtifactCapture>, ResourcePurgeError> {
        self.file_effect_sources().capture(workspace, session).await
    }

    async fn replace_artifact_capture(
        &self,
        request: ReplaceArtifactCapture,
    ) -> Result<ReplaceArtifactCaptureOutcome, ResourcePurgeError> {
        self.file_effect_sources().replace(request).await
    }

    async fn create_artifact(
        &self,
        publication: &ArtifactPublication<()>,
    ) -> Result<FileRecord, ResourcePurgeError> {
        FileApplication::create_artifact(self, publication).await
    }
}

#[async_trait::async_trait]
impl FileArtifactEffects for PreparedFileEffects {
    async fn artifact_capture(
        &self,
        workspace: &str,
        session: &str,
    ) -> Result<Option<ArtifactCapture>, ResourcePurgeError> {
        self.sources().capture(workspace, session).await
    }

    async fn replace_artifact_capture(
        &self,
        request: ReplaceArtifactCapture,
    ) -> Result<ReplaceArtifactCaptureOutcome, ResourcePurgeError> {
        self.sources().replace(request).await
    }

    async fn create_artifact(
        &self,
        publication: &ArtifactPublication<()>,
    ) -> Result<FileRecord, ResourcePurgeError> {
        self.application
            .create_artifact_with_sources(self.sources(), publication)
            .await
    }
}
