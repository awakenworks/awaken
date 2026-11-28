// @formal surface requirement=credential.lifecycle.credential_lifecycle
// @formal reason: The original exact-access kernel is shared by ordinary and selected read
// @formal reason: roles. The private view retains original owner Arcs and no write/rollout authority.
//! Pin-only access over the original metadata/material sources.
use super::VaultCredentialAccess;
use crate::{CredentialError, CredentialSource, ExactCredentialAccessRequest};
use crate::{CredentialSourceRead, SecretRead};
use awaken_agent_contract::credential::CredentialAccess;
use awaken_credential_contract::{
    CredentialMaterialDelivery, CredentialSourceId, SessionCredentialAccessRequest,
};
use awaken_time::WallClock;
use std::sync::Arc;

pub(super) fn prepare(
    access: Arc<VaultCredentialAccess>,
    resource: Option<Arc<dyn std::any::Any + Send + Sync>>,
) -> Result<Arc<dyn awaken_credential_contract::SessionCredentialPinSource>, String> {
    let repository = access
        .repository
        .clone()
        .prepare_source_read(resource.clone())
        .map_err(|error| error.to_string())?;
    // No delivery means no material read in the original compiler. Do not add
    // an unused source preparation requirement to that secret-free branch.
    let secrets = if access.material_delivery.is_some() {
        Some(
            access
                .secrets
                .clone()
                .prepare_secret_read(resource)
                .map_err(|error| error.to_string())?,
        )
    } else {
        None
    };
    Ok(Arc::new(PinRead {
        repository,
        secrets,
        clock: access.clock.clone(),
        material_delivery: access.material_delivery.clone(),
    }))
}

struct PinRead {
    repository: Arc<dyn CredentialSourceRead>,
    secrets: Option<Arc<dyn SecretRead>>,
    clock: Arc<dyn WallClock>,
    material_delivery: Option<CredentialMaterialDelivery>,
}

pub(super) async fn exact_access<'r>(
    repository: &dyn CredentialSourceRead,
    secrets: Option<&dyn SecretRead>,
    clock: &dyn WallClock,
    delivery: Option<&CredentialMaterialDelivery>,
    source_id: &CredentialSourceId,
    request: impl FnOnce(u64) -> ExactCredentialAccessRequest<'r>,
) -> Result<(CredentialSource, CredentialAccess), CredentialError> {
    let now_unix_ms = crate::repo::credential_material_now_unix_ms(clock)?;
    let source = repository.get(source_id).await?;
    let access = crate::publish_exact_credential_access(
        &source,
        request(now_unix_ms),
        secrets.zip(delivery),
    )
    .await?;
    Ok((source, access))
}

pub(super) async fn pin_access(
    repository: &dyn CredentialSourceRead,
    secrets: Option<&dyn SecretRead>,
    clock: &dyn WallClock,
    delivery: Option<&CredentialMaterialDelivery>,
    source_id: &CredentialSourceId,
    workspace_id: &str,
    request: SessionCredentialAccessRequest,
) -> Result<CredentialAccess, CredentialError> {
    let SessionCredentialAccessRequest {
        target,
        usage,
        policy,
        selected_holder,
        binding,
    } = request;
    exact_access(
        repository,
        secrets,
        clock,
        delivery,
        source_id,
        |now_unix_ms| ExactCredentialAccessRequest {
            workspace_id: Some(workspace_id),
            target: Some(target),
            usage,
            policy,
            selected_holder: &selected_holder,
            binding: &binding,
            now_unix_ms,
        },
    )
    .await
    .map(|(_, access)| access)
}

#[async_trait::async_trait]
impl awaken_credential_contract::SessionCredentialPinSource for PinRead {
    async fn credential_access_for_source(
        &self,
        source_id: &CredentialSourceId,
        workspace_id: &str,
        request: SessionCredentialAccessRequest,
    ) -> Result<CredentialAccess, String> {
        pin_access(
            self.repository.as_ref(),
            self.secrets.as_deref(),
            self.clock.as_ref(),
            self.material_delivery.as_ref(),
            source_id,
            workspace_id,
            request,
        )
        .await
        .map_err(|error| error.to_string())
    }
}
