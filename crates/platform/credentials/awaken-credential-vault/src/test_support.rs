// @formal surface requirement=credential.lifecycle.credential_lifecycle
// @formal reason: Test-support in-memory credential stores and fixture read helper;
// @formal reason: feature-gated behind #[cfg(any(test, feature = "test-support"))], never shipped.
use awaken_agent_contract::RedactedString;

use crate::{
    CredentialError, InMemorySealedBlobStore, InMemorySecretStore, SealedBlobRead, SealedBlobStore,
    SecretRead, SecretRef, SecretStore,
};

/// Explicit preparation law for the existing test-only unshared sources.
/// A fixture may retain its own Arc only when there is no resource; this is
/// not a trait default, an SDK read adapter, or a production-source fallback.
pub fn prepare_fixture_read<R: ?Sized>(
    source: std::sync::Arc<R>,
    resource: Option<std::sync::Arc<dyn std::any::Any + Send + Sync>>,
) -> Result<std::sync::Arc<R>, CredentialError> {
    if resource.is_some() {
        return Err(CredentialError::Storage(
            "this source does not support retained credential reads".into(),
        ));
    }
    Ok(source)
}

impl InMemorySealedBlobStore {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }
}

#[async_trait::async_trait]
impl SealedBlobRead for InMemorySealedBlobStore {
    async fn get_blob(&self, r: &SecretRef) -> Result<Vec<u8>, CredentialError> {
        self.blobs
            .lock()
            .get(&r.0)
            .and_then(Clone::clone)
            .ok_or_else(|| CredentialError::SecretNotFound(r.0.clone()))
    }
}

#[async_trait::async_trait]
impl SealedBlobStore for InMemorySealedBlobStore {
    fn prepare_blob_read(
        self: std::sync::Arc<Self>,
        resource: Option<std::sync::Arc<dyn std::any::Any + Send + Sync>>,
    ) -> Result<std::sync::Arc<dyn SealedBlobRead>, CredentialError> {
        Ok(prepare_fixture_read(self, resource)?)
    }

    async fn put_blob(&self, r: &SecretRef, blob: Vec<u8>) -> Result<(), CredentialError> {
        let mut blobs = self.blobs.lock();
        if blobs.get(&r.0).is_some_and(Option::is_none) {
            return Err(CredentialError::MutationConflict(
                "material reference is closed".into(),
            ));
        }
        blobs.insert(r.0.clone(), Some(blob));
        Ok(())
    }

    async fn delete_blob(&self, r: &SecretRef) -> Result<(), CredentialError> {
        self.blobs.lock().insert(r.0.clone(), None);
        Ok(())
    }

    async fn inventory_blobs(&self) -> Result<Vec<SecretRef>, CredentialError> {
        Ok(self
            .blobs
            .lock()
            .iter()
            .filter_map(|(key, value)| value.as_ref().map(|_| key.clone()))
            .map(SecretRef)
            .collect())
    }
}

impl InMemorySecretStore {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }
}

#[async_trait::async_trait]
impl SecretRead for InMemorySecretStore {
    async fn get(&self, r: &SecretRef) -> Result<RedactedString, CredentialError> {
        String::from_utf8(self.blobs.get_blob(r).await?)
            .map(RedactedString::new)
            .map_err(|_| CredentialError::Storage("in-memory material is not UTF-8".into()))
    }
}

#[async_trait::async_trait]
impl SecretStore for InMemorySecretStore {
    fn prepare_secret_read(
        self: std::sync::Arc<Self>,
        resource: Option<std::sync::Arc<dyn std::any::Any + Send + Sync>>,
    ) -> Result<std::sync::Arc<dyn SecretRead>, CredentialError> {
        Ok(prepare_fixture_read(self, resource)?)
    }

    async fn put(&self, r: &SecretRef, secret: RedactedString) -> Result<(), CredentialError> {
        self.blobs
            .put_blob(r, secret.expose_secret().as_bytes().to_vec())
            .await
    }

    async fn delete(&self, r: &SecretRef) -> Result<(), CredentialError> {
        self.blobs.delete_blob(r).await
    }

    async fn inventory(&self) -> Result<Vec<SecretRef>, CredentialError> {
        self.blobs.inventory_blobs().await
    }
}
