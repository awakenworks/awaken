//! The routing concern: the axum routers and handlers for every Managed Agents
//! surface. Handlers only decode DTOs (from `types`), call the backing state, and
//! encode responses — no runtime or protocol logic.
//!
//! One submodule per surface. Each handler decodes wire DTOs and delegates to the
//! injected application owner; protocol modules do not own business stores:
//! - [`sessions`] — the core session/events/threads/resources surface, plus the
//!   shared HTTP plumbing ([`ManagedJson`], [`error_response`]) the others reuse.
//! - [`agents_registry`], [`deployments`], [`environments`], [`user_profiles`],
//!   [`vaults`] — the management-plane resource CRUD surfaces.

use crate::types::ErrorResponse;
use axum::{
    Json,
    http::{HeaderMap, StatusCode, header},
};
use sha2::{Digest, Sha256};

pub(crate) mod agents_registry;
pub(crate) mod deployments;
pub(crate) mod dreams;
pub(crate) mod environments;
mod extractors;
pub(crate) mod sessions;
pub(crate) mod tunnels;
pub(crate) mod user_profiles;
pub(crate) mod vaults;

// The session surface defines the shared error-envelope conventions; re-export the
// plumbing so sibling resource routers answer bad bodies and domain errors alike.
pub use dreams::dreams_router;
pub(crate) use extractors::{ManagedJson, ManagedMultipart, ManagedQuery};
pub use sessions::{
    cancel_profiled_session_run, close_event_admission, create_profiled_session,
    enforce_managed_beta, get_profiled_session_run_events, get_profiled_session_run_reply_receipt,
    get_resource_manifest, get_session_content_capture, get_session_event_batch_receipt,
    get_session_execution_evidence, list_thread_messages, profiled_session_run_operator_router,
    release_profiled_session, replace_resource_manifest, resume_profiled_session_run, router,
    run_evidence_at, session_timeline, submit_profiled_session_run,
};
pub use tunnels::tunnels_router;

/// Domain-separated opaque identity used when a wire secret must select a
/// durable owner without persisting or logging the secret itself.
fn sha256_identity(domain: &str, parts: &[&str]) -> String {
    let mut digest = Sha256::new();
    digest.update(domain.len().to_be_bytes());
    digest.update(domain.as_bytes());
    for part in parts {
        digest.update(part.len().to_be_bytes());
        digest.update(part.as_bytes());
    }
    format!("{:x}", digest.finalize())
}

fn parse_if_match(
    headers: &HeaderMap,
    representation: &str,
) -> Result<Option<u64>, (StatusCode, Json<ErrorResponse>)> {
    parse_quoted_if_match(headers, representation)?
        .map(|value| {
            value.parse::<u64>().map_err(|_| {
                invalid_if_match(format!(
                    "If-Match must be `*` or a quoted {representation} revision"
                ))
            })
        })
        .transpose()
}

fn invalid_if_match(message: String) -> (StatusCode, Json<ErrorResponse>) {
    (
        StatusCode::BAD_REQUEST,
        Json(ErrorResponse::new("invalid_request_error", message)),
    )
}

/// Shared header parser for numeric revisions and opaque Resource-manifest ETags.
/// The owning application validates the meaning of a successfully parsed value.
fn parse_quoted_if_match(
    headers: &HeaderMap,
    representation: &str,
) -> Result<Option<String>, (StatusCode, Json<ErrorResponse>)> {
    headers
        .get(header::IF_MATCH)
        .map(|value| {
            let raw = value.to_str().map_err(|_| {
                invalid_if_match(format!(
                    "If-Match must be a quoted {representation} revision"
                ))
            })?;
            if raw == "*" {
                return Ok(None);
            }
            raw.strip_prefix('"')
                .and_then(|value| value.strip_suffix('"'))
                .filter(|value| {
                    value
                        .bytes()
                        .all(|byte| byte == b'!' || (b'#'..=b'~').contains(&byte))
                })
                .map(|value| Some(value.to_string()))
                .ok_or_else(|| {
                    invalid_if_match(format!(
                        "If-Match must be `*` or a quoted {representation} revision"
                    ))
                })
        })
        .transpose()
        .map(Option::flatten)
}

#[cfg(test)]
mod if_match_tests {
    use super::*;

    #[test]
    fn one_header_parser_preserves_numeric_and_opaque_preconditions() {
        // Cause/effect decision table: C1 absent/wildcard, numeric quoted,
        // opaque quoted or malformed header; C2 numeric or opaque consumer.
        // R1 absent/wildcard -> None for both; R2 quoted number -> same exact
        // string and numeric revision; R3 opaque/empty quoted -> opaque value
        // only, numeric refuses; R4 unquoted/weak/list/invalid bytes -> refusal.
        // Application owners still validate the parsed precondition; no header
        // shape grants an unconditional mutation or duplicates a CAS owner.
        for value in [None, Some("*")] {
            let mut headers = HeaderMap::new();
            if let Some(value) = value {
                headers.insert(header::IF_MATCH, value.parse().unwrap());
            }
            assert_eq!(parse_if_match(&headers, "Session").unwrap(), None, "R1");
            assert_eq!(
                parse_quoted_if_match(&headers, "Resource manifest").unwrap(),
                None,
                "R1"
            );
        }
        for value in ["\"7\"", "\"007\""] {
            let mut headers = HeaderMap::new();
            headers.insert(header::IF_MATCH, value.parse().unwrap());
            assert_eq!(parse_if_match(&headers, "Session").unwrap(), Some(7), "R2");
            assert_eq!(
                parse_quoted_if_match(&headers, "Resource manifest").unwrap(),
                Some(value.trim_matches('"').into()),
                "R2"
            );
        }
        for value in ["\"sha256:original-selection\"", "\"\""] {
            let mut headers = HeaderMap::new();
            headers.insert(header::IF_MATCH, value.parse().unwrap());
            assert!(parse_if_match(&headers, "Session").is_err(), "R3");
            assert_eq!(
                parse_quoted_if_match(&headers, "Resource manifest").unwrap(),
                Some(value.trim_matches('"').into()),
                "R3"
            );
        }
        for value in [
            "7",
            "W/\"7\"",
            "\"7\", \"8\"",
            "\"bad space\"",
            "\"bad\tvalue\"",
        ] {
            let mut headers = HeaderMap::new();
            headers.insert(header::IF_MATCH, value.parse().unwrap());
            assert!(parse_if_match(&headers, "Session").is_err(), "R4");
            assert!(
                parse_quoted_if_match(&headers, "Resource manifest").is_err(),
                "R4"
            );
        }
        let mut invalid = HeaderMap::new();
        invalid.insert(
            header::IF_MATCH,
            axum::http::HeaderValue::from_bytes(&[0xff]).unwrap(),
        );
        assert!(
            parse_quoted_if_match(&invalid, "Resource manifest").is_err(),
            "R4"
        );
    }
}
