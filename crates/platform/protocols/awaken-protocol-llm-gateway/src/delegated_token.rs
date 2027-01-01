// @formal surface requirement=runtime.permission.authority_never_widens
// @formal reason: Ephemeral delegated inference tokens (`aw_inf_`) authenticate only stateless LLM
// @formal reason: gateway requests, store only SHA-256 digests, and enforce Workspace/model/TTL bounds.
//! Scoped ephemeral delegated inference tokens (`aw_inf_`).
//!
//! Internal callers, sandboxes, and ACP harnesses must never receive a user's
//! long-lived Workspace API key. Instead, the platform mints a short-lived
//! `aw_inf_<id>.<secret>` token scoped strictly to `inference_only`, optionally
//! narrowed to a specific `allowed_models` set and bound to a Session/Run.

use std::collections::HashMap;
use std::sync::Arc;

use awaken_credential_contract::DelegatedInferenceAccess;
use awaken_runtime_contract::runs::scope::WorkspaceScope;
use awaken_sync::LeafLock;
use awaken_time::{WallClock, WallClockExt as _};
use axum::extract::{Request, State};
use axum::http::{HeaderMap, StatusCode};
use axum::middleware::Next;
use axum::response::Response;
use sha2::{Digest, Sha256};

use crate::types::{anthropic_error_response, next_request_id, openai_error_response};

/// Canonical prefix for scoped ephemeral delegated inference tokens.
pub const DELEGATED_INFERENCE_TOKEN_PREFIX: &str = "aw_inf_";

/// Parameters for minting one scoped ephemeral delegated inference token.
#[derive(Debug, Clone)]
pub struct DelegatedInferenceTokenSpec {
    pub workspace_id: String,
    pub session_id: Option<String>,
    pub run_id: Option<String>,
    pub allowed_models: Option<Vec<String>>,
    /// Positive lifetime in milliseconds from the store's clock.
    pub ttl_ms: u64,
}

/// Cleartext token returned exactly once when minted.
#[derive(Debug, Clone)]
pub struct IssuedDelegatedInferenceToken {
    pub token_id: String,
    pub cleartext: String,
    pub workspace_id: String,
    pub expires_at_unix_ms: u64,
}

/// Failure when verifying a presented `aw_inf_` token.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum DelegatedTokenError {
    #[error("invalid delegated inference token")]
    Invalid,
    #[error("delegated inference token is expired")]
    Expired,
    #[error("delegated inference token is revoked")]
    Revoked,
}

/// Verifier port for scoped ephemeral delegated inference tokens.
pub trait DelegatedInferenceTokenVerifier: Send + Sync {
    fn verify(&self, raw_token: &str) -> Result<DelegatedInferenceAccess, DelegatedTokenError>;
}

struct StoredDelegatedToken {
    token_id: String,
    secret_hash: [u8; 32],
    workspace_id: String,
    session_id: Option<String>,
    run_id: Option<String>,
    allowed_models: Option<Vec<String>>,
    expires_at_unix_ms: u64,
    revoked: bool,
}

/// Threshold above which expired delegated tokens are swept during minting.
const DELEGATED_TOKEN_SWEEP_THRESHOLD: usize = 256;

/// Hard upper bound on retained delegated tokens (evicting oldest expired or
/// revoked entries first if exceeded).
const MAX_STORED_DELEGATED_TOKENS: usize = 4096;

/// In-memory store for scoped ephemeral delegated inference tokens.
///
/// Stores only SHA-256 digests of token secrets and judges expiry strictly on
/// the injected [`WallClock`]. Expired tokens are swept once the table grows
/// past `DELEGATED_TOKEN_SWEEP_THRESHOLD`, keeping process memory bounded.
pub struct DelegatedInferenceTokenStore {
    clock: Arc<dyn WallClock>,
    tokens: LeafLock<HashMap<String, StoredDelegatedToken>>,
}

impl DelegatedInferenceTokenStore {
    #[must_use]
    pub fn new(clock: Arc<dyn WallClock>) -> Self {
        Self {
            clock,
            tokens: LeafLock::new(HashMap::new()),
        }
    }

    /// Number of delegated tokens currently held in memory.
    #[must_use]
    pub fn stored_token_count(&self) -> usize {
        self.tokens.lock().len()
    }

    /// Sweep expired delegated tokens at `now_ms`, and if still above
    /// `MAX_STORED_DELEGATED_TOKENS`, evict oldest revoked tokens first.
    fn sweep_expired_locked(guard: &mut HashMap<String, StoredDelegatedToken>, now_ms: u64) {
        if guard.len() < DELEGATED_TOKEN_SWEEP_THRESHOLD {
            return;
        }
        guard.retain(|_, entry| entry.expires_at_unix_ms > now_ms);
        if guard.len() >= MAX_STORED_DELEGATED_TOKENS {
            let excess = guard.len() + 1 - MAX_STORED_DELEGATED_TOKENS;
            let mut revoked: Vec<(u64, String)> = guard
                .iter()
                .filter(|(_, e)| e.revoked)
                .map(|(id, e)| (e.expires_at_unix_ms, id.clone()))
                .collect();
            revoked.sort_by(|a, b| a.0.cmp(&b.0).then(a.1.cmp(&b.1)));
            for (_, id) in revoked.into_iter().take(excess) {
                guard.remove(&id);
            }
        }
    }

    /// Mint a new ephemeral delegated inference token. Returns `None` if
    /// `workspace_id` is blank or `ttl_ms == 0`.
    pub fn mint(&self, spec: DelegatedInferenceTokenSpec) -> Option<IssuedDelegatedInferenceToken> {
        let workspace_id = spec.workspace_id.trim();
        if workspace_id.is_empty() || spec.ttl_ms == 0 {
            return None;
        }
        let token_id = format!("dinf_{}", uuid::Uuid::now_v7().simple());
        let secret = format!(
            "{}{}",
            uuid::Uuid::new_v4().simple(),
            uuid::Uuid::new_v4().simple()
        );
        let cleartext = format!("{DELEGATED_INFERENCE_TOKEN_PREFIX}{token_id}.{secret}");
        let secret_hash = sha256_bytes(secret.as_bytes());
        let now_ms = self.clock.now_ms();
        let expires_at_unix_ms = now_ms.saturating_add(spec.ttl_ms);

        let record = StoredDelegatedToken {
            token_id: token_id.clone(),
            secret_hash,
            workspace_id: workspace_id.to_string(),
            session_id: spec.session_id,
            run_id: spec.run_id,
            allowed_models: spec.allowed_models,
            expires_at_unix_ms,
            revoked: false,
        };
        let mut guard = self.tokens.lock();
        Self::sweep_expired_locked(&mut guard, now_ms);
        guard.insert(token_id.clone(), record);
        Some(IssuedDelegatedInferenceToken {
            token_id,
            cleartext,
            workspace_id: workspace_id.to_string(),
            expires_at_unix_ms,
        })
    }

    /// Explicitly revoke one delegated token by id. Returns `true` if found.
    pub fn revoke(&self, token_id: &str) -> bool {
        let mut guard = self.tokens.lock();
        if let Some(entry) = guard.get_mut(token_id) {
            entry.revoked = true;
            true
        } else {
            false
        }
    }

    /// Revoke every delegated token bound to `session_id` (for example on Session teardown).
    pub fn revoke_for_session(&self, session_id: &str) -> usize {
        let mut guard = self.tokens.lock();
        let mut revoked = 0;
        for entry in guard.values_mut() {
            if entry.session_id.as_deref() == Some(session_id) && !entry.revoked {
                entry.revoked = true;
                revoked += 1;
            }
        }
        revoked
    }
}

impl DelegatedInferenceTokenVerifier for DelegatedInferenceTokenStore {
    fn verify(&self, raw_token: &str) -> Result<DelegatedInferenceAccess, DelegatedTokenError> {
        let Some(rest) = raw_token.strip_prefix(DELEGATED_INFERENCE_TOKEN_PREFIX) else {
            return Err(DelegatedTokenError::Invalid);
        };
        let Some((token_id, secret)) = rest.split_once('.') else {
            return Err(DelegatedTokenError::Invalid);
        };
        if token_id.is_empty() || secret.is_empty() {
            return Err(DelegatedTokenError::Invalid);
        }
        let presented_hash = sha256_bytes(secret.as_bytes());
        let now_ms = self.clock.now_ms();
        let guard = self.tokens.lock();
        let Some(record) = guard.get(token_id) else {
            return Err(DelegatedTokenError::Invalid);
        };
        if !constant_time_eq(&record.secret_hash, &presented_hash) {
            return Err(DelegatedTokenError::Invalid);
        }
        if record.revoked {
            return Err(DelegatedTokenError::Revoked);
        }
        if now_ms >= record.expires_at_unix_ms {
            return Err(DelegatedTokenError::Expired);
        }
        Ok(DelegatedInferenceAccess {
            token_id: record.token_id.clone(),
            workspace_id: record.workspace_id.clone(),
            session_id: record.session_id.clone(),
            run_id: record.run_id.clone(),
            allowed_models: record.allowed_models.clone(),
            expires_at_unix_ms: record.expires_at_unix_ms,
        })
    }
}

/// Returns `true` when `path` is one of the canonical LLM Gateway routes where
/// a delegated `inference_only` token may operate.
#[must_use]
pub fn is_llm_gateway_route(path: &str) -> bool {
    matches!(
        path,
        "/v1/messages" | "/v1/messages/count_tokens" | "/v1/chat/completions" | "/v1/responses"
    ) || path == "/v1/openai"
        || path.starts_with("/v1/openai/")
}

/// Extract presented bearer or `x-api-key` credential following the fail-closed
/// management rule: an explicit `Authorization` header always wins even when malformed.
fn presented_credential(headers: &HeaderMap) -> Option<&str> {
    if headers.contains_key(axum::http::header::AUTHORIZATION) {
        let raw = headers
            .get(axum::http::header::AUTHORIZATION)?
            .to_str()
            .ok()?;
        let (scheme, token) = raw.split_once(' ')?;
        let token = token.trim();
        return (scheme.eq_ignore_ascii_case("bearer") && !token.is_empty()).then_some(token);
    }
    headers
        .get("x-api-key")
        .and_then(|value| value.to_str().ok())
        .map(str::trim)
        .filter(|value| !value.is_empty())
}

/// Outer middleware for the LLM Gateway router that verifies `aw_inf_`
/// ephemeral delegated inference tokens before generic management IAM runs.
///
/// Ordinary Workspace API keys (`sk-awaken-...`) pass through untouched to the
/// existing IAM guard. Invalid/expired/revoked `aw_inf_` tokens fail closed
/// immediately with `401`.
pub async fn delegated_inference_guard(
    State(verifier): State<Arc<dyn DelegatedInferenceTokenVerifier>>,
    mut req: Request,
    next: Next,
) -> Response {
    let Some(presented) = presented_credential(req.headers()) else {
        return next.run(req).await;
    };
    if !presented.starts_with(DELEGATED_INFERENCE_TOKEN_PREFIX) {
        return next.run(req).await;
    }
    let path = req.uri().path();
    let is_anthropic = path == "/v1/messages" || path == "/v1/messages/count_tokens";
    let request_id = next_request_id();
    if !is_llm_gateway_route(path) {
        let message = "delegated inference token is restricted to stateless LLM gateway routes";
        return if is_anthropic {
            anthropic_error_response(
                StatusCode::FORBIDDEN,
                "permission_error",
                message,
                &request_id,
            )
        } else {
            openai_error_response(
                StatusCode::FORBIDDEN,
                "permission_error",
                Some("insufficient_scope"),
                message,
                &request_id,
            )
        };
    }
    let access = match verifier.verify(presented) {
        Ok(access) => access,
        Err(error) => {
            return if is_anthropic {
                anthropic_error_response(
                    StatusCode::UNAUTHORIZED,
                    "authentication_error",
                    error.to_string(),
                    &request_id,
                )
            } else {
                openai_error_response(
                    StatusCode::UNAUTHORIZED,
                    "invalid_request_error",
                    Some("invalid_api_key"),
                    error.to_string(),
                    &request_id,
                )
            };
        }
    };
    req.extensions_mut()
        .insert(WorkspaceScope(access.workspace_id.clone()));
    req.extensions_mut().insert(access);
    next.run(req).await
}

fn sha256_bytes(input: &[u8]) -> [u8; 32] {
    let mut hasher = Sha256::new();
    hasher.update(input);
    let digest = hasher.finalize();
    let mut out = [0u8; 32];
    out.copy_from_slice(&digest);
    out
}

fn constant_time_eq(left: &[u8; 32], right: &[u8; 32]) -> bool {
    let mut diff = 0u8;
    for (a, b) in left.iter().zip(right.iter()) {
        diff |= a ^ b;
    }
    diff == 0
}

#[cfg(test)]
mod bounded_sweep_tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    struct SteppingClock(AtomicU64);
    impl WallClock for SteppingClock {
        fn now(&self) -> awaken_time::UtcTime {
            awaken_time::UtcTime::from_epoch_ms(self.0.load(Ordering::Relaxed))
        }
    }

    #[test]
    fn mint_sweeps_expired_tokens_once_threshold_is_reached() {
        let clock = Arc::new(SteppingClock(AtomicU64::new(1_000)));
        let store = DelegatedInferenceTokenStore::new(clock.clone());
        for i in 0..(DELEGATED_TOKEN_SWEEP_THRESHOLD + 20) {
            store
                .mint(DelegatedInferenceTokenSpec {
                    workspace_id: "ws-1".to_owned(),
                    session_id: Some(format!("sesn-{i}")),
                    run_id: None,
                    allowed_models: None,
                    ttl_ms: 500,
                })
                .expect("mint");
        }
        assert_eq!(
            store.stored_token_count(),
            DELEGATED_TOKEN_SWEEP_THRESHOLD + 20
        );

        // Advance past expiry and mint one fresh token: every expired entry is swept.
        clock.0.store(2_000, Ordering::Relaxed);
        let fresh = store
            .mint(DelegatedInferenceTokenSpec {
                workspace_id: "ws-1".to_owned(),
                session_id: Some("sesn-fresh".to_owned()),
                run_id: None,
                allowed_models: None,
                ttl_ms: 60_000,
            })
            .expect("mint fresh");
        assert_eq!(store.stored_token_count(), 1);
        assert!(store.verify(&fresh.cleartext).is_ok());
    }
}
