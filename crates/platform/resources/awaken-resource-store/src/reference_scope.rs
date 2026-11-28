// @formal surface requirement=resource.files.resource_lifecycle
// @formal reason: The original independent reference owner keeps its SQL/lifecycle behavior;
// @formal reason: a single private view retains only the existing resource's technical liveness.
//! Explicit lifetime for independently allocated reference sources.

use awaken_resource_contract::{ResourcePurgeError, ResourceReferenceIndex};
use std::sync::Arc;

pub(crate) fn prepare<R: ResourceReferenceIndex + 'static>(
    original: Arc<R>,
    resource: Option<Arc<dyn std::any::Any + Send + Sync>>,
) -> Result<Arc<dyn ResourceReferenceIndex>, ResourcePurgeError> {
    if resource.is_none() {
        return Ok(original);
    }
    #[cfg(feature = "postgres")]
    {
        let resource = awaken_sql_storage::PgTransactionResource::from_optional(resource)
            .map_err(crate::storage)?
            .ok_or_else(|| crate::storage("missing retained reference scope"))?;
        Ok(Arc::new(IndependentReferences { original, resource }))
    }
    #[cfg(not(feature = "postgres"))]
    {
        let _ = resource;
        Err(crate::storage(
            "this reference backend cannot validate a retained resource",
        ))
    }
}

#[cfg(feature = "postgres")]
struct IndependentReferences<R: ?Sized> {
    original: Arc<R>,
    resource: Arc<awaken_sql_storage::PgTransactionResource>,
}

#[cfg(feature = "postgres")]
#[async_trait::async_trait]
impl<R: ResourceReferenceIndex + ?Sized + 'static> ResourceReferenceIndex
    for IndependentReferences<R>
{
    fn prepare_reference_index(
        self: Arc<Self>,
        resource: Option<Arc<dyn std::any::Any + Send + Sync>>,
    ) -> Result<Arc<dyn ResourceReferenceIndex>, ResourcePurgeError> {
        self.resource.ensure_open().map_err(crate::storage)?;
        if let Some(next) = awaken_sql_storage::PgTransactionResource::from_optional(resource)
            .map_err(crate::storage)?
            && !Arc::ptr_eq(&self.resource, &next)
        {
            return Err(crate::storage(
                awaken_sql_storage::PgTransactionResourceError::SourceMismatch,
            ));
        }
        Ok(self)
    }
    async fn add_reference(
        &self,
        record: awaken_resource_contract::ResourceReferenceRecord,
    ) -> Result<bool, ResourcePurgeError> {
        self.resource.ensure_open().map_err(crate::storage)?;
        self.original.add_reference(record).await
    }
    async fn remove_reference(
        &self,
        record: &awaken_resource_contract::ResourceReferenceRecord,
    ) -> Result<bool, ResourcePurgeError> {
        self.resource.ensure_open().map_err(crate::storage)?;
        self.original.remove_reference(record).await
    }
    async fn replace_references(
        &self,
        kind: awaken_resource_contract::ResourceReferenceKind,
        id: &str,
        records: Vec<awaken_resource_contract::ResourceReferenceRecord>,
    ) -> Result<(), ResourcePurgeError> {
        self.resource.ensure_open().map_err(crate::storage)?;
        self.original.replace_references(kind, id, records).await
    }
    async fn references(
        &self,
        target: &awaken_resource_contract::ResourceTarget,
    ) -> Result<Vec<awaken_resource_contract::ResourceReference>, ResourcePurgeError> {
        self.resource.ensure_open().map_err(crate::storage)?;
        self.original.references(target).await
    }
    async fn references_for_resource(
        &self,
        kind: awaken_resource_contract::ResourceKind,
        id: &str,
    ) -> Result<Vec<awaken_resource_contract::ResourceReferenceRecord>, ResourcePurgeError> {
        self.resource.ensure_open().map_err(crate::storage)?;
        self.original.references_for_resource(kind, id).await
    }
}
