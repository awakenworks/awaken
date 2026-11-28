// @formal surface requirement=resource.files.resource_lifecycle
// @formal reason: Library-embedding PgTransactionResource artifact-effect rebinding;
// @formal reason: bypassed by WorkerClaimPersistence::Postgres in served binaries.
use std::sync::Arc;

use awaken_resource_contract::{ArtifactPublicationError, ArtifactPublisher};

use super::{ApplicationArtifactPublisher, ArtifactApplicationSource};

pub(super) fn prepare_artifact_effects<C: Send + Sync + 'static>(
    publisher: Arc<ApplicationArtifactPublisher>,
    resource: Option<Arc<dyn std::any::Any + Send + Sync>>,
) -> Result<Arc<dyn ArtifactPublisher<C>>, ArtifactPublicationError> {
    if resource.is_none() {
        return Ok(publisher);
    }
    let ArtifactApplicationSource::Ordinary(application) = &publisher.source else {
        return Err(ArtifactPublicationError::AuthorityUnavailable {
            detail: "a prepared artifact source cannot be rebound".into(),
        });
    };
    let effects = application
        .clone()
        .prepare_file_artifact_effects(resource)
        .map_err(ArtifactPublicationError::from)?;
    Ok(Arc::new(ApplicationArtifactPublisher {
        source: ArtifactApplicationSource::Prepared(effects),
    }))
}
