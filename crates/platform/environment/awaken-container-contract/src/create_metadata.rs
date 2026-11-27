// @formal surface obligation=sandbox.admission_never_weakens_isolation
// @formal reason: The original shared metadata field law is not UID, execution or cleanup authority.
//! Shared original-Create metadata encoding and its field-only law.

use awaken_agent_contract::{
    collision_resistant_fingerprint, collision_resistant_fingerprint_digest,
};
use serde_json::{Value, json};

use crate::CreateTicketRequest;

pub const ISOLATION_ID_ANNOTATION: &str = "awaken.dev/create-isolation-id";
pub const REQUEST_DIGEST_ANNOTATION: &str = "awaken.dev/create-request-digest";
pub const ISOLATION_LABEL: &str = "awaken.dev/create-isolation";
/// The original desired Kubernetes object's immutable realization digest.
pub const REALIZATION_DIGEST_ANNOTATION: &str = "awaken.dev/realization-digest";
/// Retains an original Pod until its exact Create result and terminal disposal
/// have been joined. The existing Pod-finalizer CAS helper owns release.
pub const ORIGINAL_GUARD_FINALIZER: &str = "awaken.dev/create-result-guard";

#[must_use]
pub fn create_request_digest(path: &str, body: &[u8]) -> String {
    let fingerprint =
        collision_resistant_fingerprint("k8s-create-request-v1", &[path.as_bytes(), body]);
    collision_resistant_fingerprint_digest(&fingerprint)
        .expect("canonical fingerprint has a digest")
        .to_owned()
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
pub enum AdmittedCreateStampError {
    #[error("historical Create has no provider-owned isolation identity")]
    MissingIsolationIdentity,
    #[error("{0}")]
    Invalid(&'static str),
}

/// Encode the identity of a Create that already won admission. The caller
/// owns validation, the ledger transition, and permission to send the POST.
pub fn stamp_admitted_create(
    body: &[u8],
    resource: &str,
    isolation_id: &str,
    request_digest: &str,
) -> Result<Vec<u8>, AdmittedCreateStampError> {
    use AdmittedCreateStampError::{Invalid, MissingIsolationIdentity};
    if isolation_id.is_empty() {
        return Err(MissingIsolationIdentity);
    }
    let mut object: Value =
        serde_json::from_slice(body).map_err(|_| Invalid("admitted Create bytes are invalid"))?;
    let metadata = object
        .get_mut("metadata")
        .and_then(Value::as_object_mut)
        .ok_or(Invalid("admitted Create metadata is missing"))?;
    let annotations = metadata.entry("annotations").or_insert_with(|| json!({}));
    let annotations = annotations
        .as_object_mut()
        .ok_or(Invalid("admitted Create annotations are invalid"))?;
    annotations.insert(ISOLATION_ID_ANNOTATION.into(), isolation_id.into());
    annotations.insert(REQUEST_DIGEST_ANNOTATION.into(), request_digest.into());
    // Only the Pod disposal owner releases the original-result guard.
    if resource == "pods" {
        let finalizers = metadata
            .entry("finalizers")
            .or_insert_with(|| json!([]))
            .as_array_mut()
            .ok_or(Invalid("admitted Create finalizers are invalid"))?;
        finalizers.push(ORIGINAL_GUARD_FINALIZER.into());
    }
    serde_json::to_vec(&object).map_err(|_| Invalid("admitted Create cannot be encoded"))
}

/// Original-request field law shared by typed ledger observations, provider
/// reservations and broker JSON results. UID admission, nonce presence and
/// isolation purpose remain with each caller; this grants no effect authority.
#[must_use]
pub fn original_request_metadata_matches(
    request: &CreateTicketRequest,
    nonce: &str,
    name: Option<&str>,
    namespace: Option<&str>,
    observed_nonce: Option<&str>,
    request_digest: Option<&str>,
    not_deleting: bool,
) -> bool {
    not_deleting
        && original_request_stamped_identity_matches(
            request,
            nonce,
            name,
            namespace,
            observed_nonce,
            request_digest,
        )
}

/// Match the original stamp independent of the Pod's lifecycle. The caller
/// owns UID and lifecycle checks, including any authorized deletion handoff.
#[must_use]
pub fn original_request_stamped_identity_matches(
    request: &CreateTicketRequest,
    nonce: &str,
    name: Option<&str>,
    namespace: Option<&str>,
    observed_nonce: Option<&str>,
    request_digest: Option<&str>,
) -> bool {
    name == Some(request.name.as_str())
        && namespace == Some(request.namespace.as_str())
        && observed_nonce == Some(nonce)
        && request_digest == Some(request.digest.as_str())
}
