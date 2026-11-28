// @formal surface requirement=resource.files.resource_lifecycle
// @formal reason: Test-support in-memory FileStore and FileCatalog fixture double;
// @formal reason: feature-gated behind #[cfg(any(test, feature = "test-support"))], never shipped.
use async_trait::async_trait;

use crate::{
    ArtifactAssociationDecision, ArtifactCapture, CreateFileRecordOutcome, FileCatalog,
    FileCatalogError, FileRecord, FileStore, FileStoreError, InMemoryFileStore,
    ReplaceArtifactCapture, ReplaceArtifactCaptureOutcome, artifact_association_decision,
    content_id, prepare_independent_catalog, prepare_independent_store, same_harvest_identity,
    validate_record, verify_private_file_history,
};

#[async_trait]
impl FileCatalog for InMemoryFileStore {
    fn prepare_file_catalog(
        self: std::sync::Arc<Self>,
        resource: Option<std::sync::Arc<dyn std::any::Any + Send + Sync>>,
    ) -> Result<std::sync::Arc<dyn FileCatalog>, FileCatalogError> {
        prepare_independent_catalog(self, resource)
    }

    async fn artifact_capture(
        &self,
        workspace_id: &str,
        session_id: &str,
    ) -> Result<Option<ArtifactCapture>, FileCatalogError> {
        Ok(self
            .catalog
            .lock()
            .await
            .captures
            .get(&(workspace_id.into(), session_id.into()))
            .cloned())
    }

    async fn replace_artifact_capture(
        &self,
        request: ReplaceArtifactCapture,
    ) -> Result<ReplaceArtifactCaptureOutcome, FileCatalogError> {
        let mut catalog = self.catalog.lock().await;
        let key = (request.workspace_id.clone(), request.session_id.clone());
        let outcome = request.decide(catalog.captures.get(&key))?;
        if let ReplaceArtifactCaptureOutcome::Applied(capture) = &outcome {
            let records = capture
                .file_ids
                .iter()
                .filter_map(|id| catalog.files.get(id).cloned())
                .collect::<Vec<_>>();
            capture.verify_files(&records)?;
            catalog.captures.insert(key, capture.clone());
        }
        Ok(outcome)
    }

    async fn create_file(
        &self,
        record: FileRecord,
    ) -> Result<CreateFileRecordOutcome, FileCatalogError> {
        validate_record(&record)?;
        let mut catalog = self.catalog.lock().await;
        let files = &mut catalog.files;
        if let Some(key) = record.harvest_key.as_deref() {
            let matching = files
                .values()
                .filter(|candidate| {
                    candidate.workspace_id == record.workspace_id
                        && candidate.harvest_key.as_deref() == Some(key)
                })
                .cloned()
                .collect::<Vec<_>>();
            if let Some(existing) = verify_private_file_history(&matching, &record)? {
                return Ok(CreateFileRecordOutcome::Existing(existing));
            }
            if let Some(requested) = record.artifact_idempotency_scope.as_deref() {
                match artifact_association_decision(&matching, &record)? {
                    Some(ArtifactAssociationDecision::Existing(existing)) => {
                        return Ok(CreateFileRecordOutcome::Existing(existing));
                    }
                    Some(ArtifactAssociationDecision::Associate(target)) => {
                        let existing = files.get_mut(&target.id).ok_or_else(|| {
                            FileCatalogError::CorruptData {
                                detail: "artifact File disappeared during association".into(),
                            }
                        })?;
                        existing.artifact_idempotency_scope = Some(requested.to_string());
                        return Ok(CreateFileRecordOutcome::Existing(existing.clone()));
                    }
                    None if record.deleted => {
                        return Err(FileCatalogError::AssociationConflict {
                            detail: "terminal association cannot recreate a missing tombstone"
                                .into(),
                        });
                    }
                    None => {}
                }
            } else if let Some(existing) = matching.into_iter().find(|record| !record.deleted) {
                if !same_harvest_identity(&existing, &record) {
                    return Err(FileCatalogError::IdentityConflict {
                        detail: "artifact harvest key is bound to different File identity".into(),
                    });
                }
                return Ok(CreateFileRecordOutcome::Existing(existing));
            }
        }
        if files.contains_key(&record.id) {
            return Err(FileCatalogError::IdentityConflict {
                detail: format!("file id `{}` already exists", record.id),
            });
        }
        files.insert(record.id.clone(), record.clone());
        Ok(CreateFileRecordOutcome::Inserted(record))
    }

    async fn get_file(
        &self,
        workspace_id: &str,
        file_id: &str,
        include_deleted: bool,
    ) -> Result<Option<FileRecord>, FileCatalogError> {
        Ok(self
            .catalog
            .lock()
            .await
            .files
            .get(file_id)
            .filter(|record| {
                record.workspace_id == workspace_id && (include_deleted || !record.deleted)
            })
            .cloned())
    }

    async fn list_files(
        &self,
        workspace_id: &str,
        scope_id: Option<&str>,
    ) -> Result<Vec<FileRecord>, FileCatalogError> {
        let mut records = self
            .catalog
            .lock()
            .await
            .files
            .values()
            .filter(|record| {
                !record.deleted
                    && record.workspace_id == workspace_id
                    && scope_id.is_none_or(|scope| record.scope_id.as_deref() == Some(scope))
            })
            .cloned()
            .collect::<Vec<_>>();
        records.sort_by(|left, right| {
            right
                .created_at
                .cmp(&left.created_at)
                .then_with(|| right.id.cmp(&left.id))
        });
        Ok(records)
    }

    async fn list_files_including_deleted(
        &self,
        workspace_id: &str,
        scope_id: Option<&str>,
    ) -> Result<Vec<FileRecord>, FileCatalogError> {
        let mut records = self
            .catalog
            .lock()
            .await
            .files
            .values()
            .filter(|record| {
                record.workspace_id == workspace_id
                    && scope_id.is_none_or(|scope| record.scope_id.as_deref() == Some(scope))
            })
            .cloned()
            .collect::<Vec<_>>();
        records.sort_by(|left, right| {
            right
                .created_at
                .cmp(&left.created_at)
                .then_with(|| right.id.cmp(&left.id))
        });
        Ok(records)
    }

    async fn mark_file_deleted(
        &self,
        workspace_id: &str,
        file_id: &str,
    ) -> Result<Option<FileRecord>, FileCatalogError> {
        let mut catalog = self.catalog.lock().await;
        let files = &mut catalog.files;
        let Some(record) = files
            .get_mut(file_id)
            .filter(|record| record.workspace_id == workspace_id)
        else {
            return Ok(None);
        };
        record.deleted = true;
        Ok(Some(record.clone()))
    }

    async fn active_size_bytes(&self, workspace_id: &str) -> Result<u64, FileCatalogError> {
        Ok(self
            .catalog
            .lock()
            .await
            .files
            .values()
            .filter(|record| !record.deleted && record.workspace_id == workspace_id)
            .map(|record| record.size_bytes)
            .sum())
    }
}

impl InMemoryFileStore {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }
}

#[async_trait]
impl FileStore for InMemoryFileStore {
    fn prepare_file_store(
        self: std::sync::Arc<Self>,
        resource: Option<std::sync::Arc<dyn std::any::Any + Send + Sync>>,
    ) -> Result<std::sync::Arc<dyn FileStore>, FileStoreError> {
        prepare_independent_store(self, resource)
    }

    async fn put(&self, bytes: &[u8]) -> Result<String, FileStoreError> {
        let id = content_id(bytes);
        self.blobs.lock().await.insert(id.clone(), bytes.to_vec());
        Ok(id)
    }

    async fn get(&self, id: &str) -> Result<Option<Vec<u8>>, FileStoreError> {
        Ok(self.blobs.lock().await.get(id).cloned())
    }

    async fn list(&self) -> Result<Vec<String>, FileStoreError> {
        let mut ids: Vec<String> = self.blobs.lock().await.keys().cloned().collect();
        ids.sort();
        Ok(ids)
    }

    async fn delete(&self, id: &str) -> Result<bool, FileStoreError> {
        Ok(self.blobs.lock().await.remove(id).is_some())
    }
}
