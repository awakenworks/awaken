// @formal surface obligation=credential.visible_row_always_has_material
// @formal reason: Claimed-transaction AEAD secret read adapter; library-embedding
// @formal reason: PgTransactionResource path covered by credential store tests.
use std::sync::Arc;

use awaken_agent_contract::RedactedString;
use awaken_credential_vault::{CredentialError, SealedBlobRead, SecretRead, SecretRef};
use chacha20poly1305::ChaCha20Poly1305;

use super::open_material;

struct SealedMaterialRead {
    cipher: Arc<ChaCha20Poly1305>,
    blobs: Arc<dyn SealedBlobRead>,
}

#[async_trait::async_trait]
impl SecretRead for SealedMaterialRead {
    async fn get(&self, r: &SecretRef) -> Result<RedactedString, CredentialError> {
        let blob = self.blobs.get_blob(r).await?;
        open_material(&self.cipher, &blob)
    }
}

pub(super) fn prepare_sealed_secret_read(
    cipher: Arc<ChaCha20Poly1305>,
    blobs: Arc<dyn awaken_credential_vault::SealedBlobStore>,
    resource: Option<Arc<dyn std::any::Any + Send + Sync>>,
) -> Result<Arc<dyn SecretRead>, CredentialError> {
    let blobs = blobs.prepare_blob_read(resource)?;
    Ok(Arc::new(SealedMaterialRead { cipher, blobs }))
}
