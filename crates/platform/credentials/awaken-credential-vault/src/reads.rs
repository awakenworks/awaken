// @formal surface requirement=credential.lifecycle.credential_lifecycle
// @formal reason: Read-only roles share the original metadata/material values. Selection is
// @formal reason: explicit on each full owner; these roles add no lifecycle or storage algorithm.
//! The existing exact-pin reads, without credential or material write authority.

use crate::{CredentialError, CredentialSource, SecretRef};
use awaken_agent_contract::RedactedString;
use awaken_credential_contract::CredentialSourceId;

#[async_trait::async_trait]
pub trait CredentialSourceRead: Send + Sync {
    async fn get(&self, id: &CredentialSourceId) -> Result<CredentialSource, CredentialError>;
}

#[async_trait::async_trait]
pub trait SecretRead: Send + Sync {
    async fn get(&self, reference: &SecretRef) -> Result<RedactedString, CredentialError>;
}

#[async_trait::async_trait]
pub trait SealedBlobRead: Send + Sync {
    async fn get_blob(&self, reference: &SecretRef) -> Result<Vec<u8>, CredentialError>;
}

#[cfg(any(test, feature = "test-support"))]
pub use crate::test_support::prepare_fixture_read;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{SealedBlobStore, SecretStore, repo::CredentialRepo};
    use std::sync::Arc;

    #[test]
    fn fixture_read_selection_preserves_identity_and_refuses_retained_authority() {
        // F1 ordinary source selection must retain the actual backend allocation
        // through each narrowed role. F2 a retained resource must be refused by
        // these explicitly unshared fixtures, rather than silently using them
        // as production participants. The generic helper has no read/write
        // bound and therefore cannot issue a backend call while selecting.
        let repository = Arc::new(crate::repo::InMemoryCredentialRepo::new());
        let expected: Arc<dyn CredentialSourceRead> = repository.clone();
        assert!(Arc::ptr_eq(
            &expected,
            &repository.clone().prepare_source_read(None).unwrap()
        ));
        assert!(repository.prepare_source_read(Some(Arc::new(()))).is_err());
        let secrets = Arc::new(crate::InMemorySecretStore::new());
        let expected: Arc<dyn SecretRead> = secrets.clone();
        assert!(Arc::ptr_eq(
            &expected,
            &secrets.clone().prepare_secret_read(None).unwrap()
        ));
        assert!(secrets.prepare_secret_read(Some(Arc::new(()))).is_err());
        let blobs = Arc::new(crate::InMemorySealedBlobStore::new());
        let expected: Arc<dyn SealedBlobRead> = blobs.clone();
        assert!(Arc::ptr_eq(
            &expected,
            &blobs.clone().prepare_blob_read(None).unwrap()
        ));
        assert!(blobs.prepare_blob_read(Some(Arc::new(()))).is_err());
    }
}
