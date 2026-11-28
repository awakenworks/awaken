// @formal surface requirement=resource.files.resource_lifecycle
// @formal reason: One lifetime view delegates to the original independently allocated File owner.
// @formal reason: Only PgTransactionResource supplies scope liveness; no bytes, catalog or flag is copied.
//! Retain the technical scope without changing an independent backend's behavior.

use crate::{
    ArtifactCapture, CreateFileRecordOutcome, FileCatalog, FileCatalogError, FileRecord, FileStore,
    FileStoreError, ReplaceArtifactCapture, ReplaceArtifactCaptureOutcome,
};
use async_trait::async_trait;
use awaken_sql_storage::{PgTransactionResource, PgTransactionResourceError};
use std::sync::Arc;

struct IndependentSource<R: ?Sized> {
    original: Arc<R>,
    resource: Arc<PgTransactionResource>,
}

impl<R: ?Sized> IndependentSource<R> {
    fn reprepare(
        &self,
        resource: Option<Arc<dyn std::any::Any + Send + Sync>>,
    ) -> Result<(), PgTransactionResourceError> {
        self.resource.ensure_open()?;
        if let Some(next) = PgTransactionResource::from_optional(resource)?
            && !Arc::ptr_eq(&self.resource, &next)
        {
            return Err(PgTransactionResourceError::SourceMismatch);
        }
        Ok(())
    }
}

fn scope(
    resource: Option<Arc<dyn std::any::Any + Send + Sync>>,
) -> Result<Arc<PgTransactionResource>, PgTransactionResourceError> {
    PgTransactionResource::from_optional(resource)?.ok_or(PgTransactionResourceError::Unsupported)
}
fn blob_error(error: PgTransactionResourceError) -> FileStoreError {
    FileStoreError::AuthorityUnavailable {
        detail: error.to_string(),
    }
}
fn catalog_error(error: PgTransactionResourceError) -> FileCatalogError {
    FileCatalogError::AuthorityUnavailable {
        detail: error.to_string(),
    }
}

pub(super) fn store<R: FileStore + 'static>(
    original: Arc<R>,
    resource: Option<Arc<dyn std::any::Any + Send + Sync>>,
) -> Result<Arc<dyn FileStore>, FileStoreError> {
    Ok(Arc::new(IndependentSource {
        original,
        resource: scope(resource).map_err(blob_error)?,
    }))
}
#[cfg(any(test, feature = "sqlite", feature = "test-support"))]
pub(super) fn catalog<R: FileCatalog + 'static>(
    original: Arc<R>,
    resource: Option<Arc<dyn std::any::Any + Send + Sync>>,
) -> Result<Arc<dyn FileCatalog>, FileCatalogError> {
    Ok(Arc::new(IndependentSource {
        original,
        resource: scope(resource).map_err(catalog_error)?,
    }))
}

#[async_trait]
impl<R: FileStore + ?Sized + 'static> FileStore for IndependentSource<R> {
    fn prepare_file_store(
        self: Arc<Self>,
        resource: Option<Arc<dyn std::any::Any + Send + Sync>>,
    ) -> Result<Arc<dyn FileStore>, FileStoreError> {
        self.reprepare(resource).map_err(blob_error)?;
        Ok(self)
    }
    async fn put(&self, bytes: &[u8]) -> Result<String, FileStoreError> {
        self.resource.ensure_open().map_err(blob_error)?;
        self.original.put(bytes).await
    }
    async fn get(&self, id: &str) -> Result<Option<Vec<u8>>, FileStoreError> {
        self.resource.ensure_open().map_err(blob_error)?;
        self.original.get(id).await
    }
    async fn list(&self) -> Result<Vec<String>, FileStoreError> {
        self.resource.ensure_open().map_err(blob_error)?;
        self.original.list().await
    }
    async fn delete(&self, id: &str) -> Result<bool, FileStoreError> {
        self.resource.ensure_open().map_err(blob_error)?;
        self.original.delete(id).await
    }
}

#[async_trait]
impl<R: FileCatalog + ?Sized + 'static> FileCatalog for IndependentSource<R> {
    fn prepare_file_catalog(
        self: Arc<Self>,
        resource: Option<Arc<dyn std::any::Any + Send + Sync>>,
    ) -> Result<Arc<dyn FileCatalog>, FileCatalogError> {
        self.reprepare(resource).map_err(catalog_error)?;
        Ok(self)
    }
    async fn artifact_capture(
        &self,
        workspace: &str,
        session: &str,
    ) -> Result<Option<ArtifactCapture>, FileCatalogError> {
        self.resource.ensure_open().map_err(catalog_error)?;
        self.original.artifact_capture(workspace, session).await
    }
    async fn replace_artifact_capture(
        &self,
        request: ReplaceArtifactCapture,
    ) -> Result<ReplaceArtifactCaptureOutcome, FileCatalogError> {
        self.resource.ensure_open().map_err(catalog_error)?;
        self.original.replace_artifact_capture(request).await
    }
    async fn create_file(
        &self,
        record: FileRecord,
    ) -> Result<CreateFileRecordOutcome, FileCatalogError> {
        self.resource.ensure_open().map_err(catalog_error)?;
        self.original.create_file(record).await
    }
    async fn get_file(
        &self,
        workspace: &str,
        file: &str,
        deleted: bool,
    ) -> Result<Option<FileRecord>, FileCatalogError> {
        self.resource.ensure_open().map_err(catalog_error)?;
        self.original.get_file(workspace, file, deleted).await
    }
    async fn list_files(
        &self,
        workspace: &str,
        scope: Option<&str>,
    ) -> Result<Vec<FileRecord>, FileCatalogError> {
        self.resource.ensure_open().map_err(catalog_error)?;
        self.original.list_files(workspace, scope).await
    }
    async fn list_files_including_deleted(
        &self,
        workspace: &str,
        scope: Option<&str>,
    ) -> Result<Vec<FileRecord>, FileCatalogError> {
        self.resource.ensure_open().map_err(catalog_error)?;
        self.original
            .list_files_including_deleted(workspace, scope)
            .await
    }
    async fn mark_file_deleted(
        &self,
        workspace: &str,
        file: &str,
    ) -> Result<Option<FileRecord>, FileCatalogError> {
        self.resource.ensure_open().map_err(catalog_error)?;
        self.original.mark_file_deleted(workspace, file).await
    }
    async fn active_size_bytes(&self, workspace: &str) -> Result<u64, FileCatalogError> {
        self.resource.ensure_open().map_err(catalog_error)?;
        self.original.active_size_bytes(workspace).await
    }
}
