// @formal surface requirement=credential.plaintext_boundary.exact_holder
// @formal reason: The existing process-selected A2A resolver retains publication security checks and
// @formal reason: delegates exact claim/holder materialization to the same credential owner; this
// @formal reason: composition adds no permission, credential state, or transport-delivery proof.
//! The product process's publication-pinned outbound A2A attempt installation.

/// Build the production A2A attempt adapter behind the runtime's neutral port.
/// Delegates to [`awaken_worker::a2a_attempt_executor`] so colocated CLI and
/// standalone worker processes share one publication-pinned implementation.
pub fn a2a_attempt_executor(
    credentials: Option<awaken_credential_materializer::PinnedCredentialMaterializer>,
) -> awaken_session_executor::RemoteAttemptInstallation {
    awaken_worker::a2a_attempt_executor(credentials)
}
