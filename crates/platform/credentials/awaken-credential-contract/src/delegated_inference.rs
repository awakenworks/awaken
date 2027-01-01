// @formal surface requirement=runtime.permission.authority_never_widens
// @formal reason: Typed proof stamped exclusively by the LLM Gateway delegated-inference guard;
// @formal reason: carries no secret bytes and never authorizes management or session routes.
//! Secret-free proof for scoped, ephemeral delegated inference tokens (`aw_inf_`).

/// Complete proof stamped onto request extensions by the LLM Gateway delegated-token
/// edge after verifying a short-lived `aw_inf_` token.
///
/// The proof is valid ONLY on stateless LLM Gateway routes (`/v1/messages`,
/// `/v1/messages/count_tokens`, `/v1/openai/*`, `/v1/chat/completions`,
/// `/v1/responses`). Management, vault, agent, file, and session guards must
/// ignore it and require their own credentials.
#[derive(Debug, Clone)]
pub struct DelegatedInferenceAccess {
    /// Stable identifier of the delegated token record (never the secret).
    pub token_id: String,
    /// Authoritative Workspace bound to the delegated token.
    pub workspace_id: String,
    /// Optional Session that originated the delegated inference token.
    pub session_id: Option<String>,
    /// Optional Run that originated the delegated inference token.
    pub run_id: Option<String>,
    /// Optional allowlist of canonical model IDs this token may invoke.
    /// `None` permits any Workspace-authorized stateless LLM model.
    pub allowed_models: Option<Vec<String>>,
    /// Expiration timestamp in Unix milliseconds.
    pub expires_at_unix_ms: u64,
}

impl PartialEq for DelegatedInferenceAccess {
    fn eq(&self, other: &Self) -> bool {
        self.token_id == other.token_id
            && self.workspace_id == other.workspace_id
            && self.session_id == other.session_id
            && self.run_id == other.run_id
            && self.allowed_models == other.allowed_models
            && self.expires_at_unix_ms == other.expires_at_unix_ms
    }
}

impl Eq for DelegatedInferenceAccess {}

impl DelegatedInferenceAccess {
    /// Whether this delegated token permits invoking `model_id`.
    #[must_use]
    pub fn permits_model(&self, model_id: &str) -> bool {
        match self.allowed_models.as_deref() {
            None => true,
            Some(allowed) => allowed.iter().any(|entry| entry == model_id),
        }
    }
}
