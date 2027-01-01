//! T33-C03 (cross-adapter consistency), ACP row: the shared injected upstream
//! fault (see `awaken-runtime/tests/cross_adapter_fault_local.rs`) projected by
//! the production ACP chain -- the raw transport error is classified by
//! `awaken_protocol_acp::classify_error` at the Prompt stage and becomes the
//! committed Run terminal through this crate's `failure_cause`.
//!
//! | fault | raw ACP error | Native authority (local row) | ACP (ADR-0103) |
//! |---|---|---|---|
//! | F1 | `overloaded_error`, retry-after 7s | `Error(Inference{"overloaded"})`, retryable | same, hint in the message |
//! | Q1 | provider `session_limit`, retry-after 30s | `rate_limited` with its reset hint | same |
//! | F2 | `server disconnected` mid-prompt (outcome unknown) | `Indeterminate` | `Indeterminate` |
//! | R1 | refusal | `Stopped` | `Stopped` |
//! | T1 | wall-clock deadline | `Stopped` | `Stopped` |
//!
//! Oracles: O0 authority, uncertainty and retry hint are preserved; O1 no
//! adapter turns the fault into a successful end.
//! Negative control (executed): the same checker rejects a silent-success
//! mutant of the real ACP projection.

use awaken_agent_contract::agent::run::{EndCause, Failure};
use awaken_protocol_acp::{RawAcpError, Stage, classify_error, deadline_exceeded, refusal};

use crate::failure_cause;

const UPSTREAM_DETAIL: &str = "upstream 529 overloaded_error (retry-after 7s)";

/// The production ACP chain from a raw transport error to the Run terminal.
fn project(raw: &RawAcpError) -> EndCause {
    failure_cause(&classify_error(Stage::Prompt, raw))
}

fn f1_overloaded() -> RawAcpError {
    RawAcpError {
        message: UPSTREAM_DETAIL.to_string(),
        kind: Some("overloaded_error".to_string()),
        code: None,
        retry_after_secs: Some(7),
    }
}

fn q1_quota() -> RawAcpError {
    RawAcpError {
        message: "session_limit reached for this account".to_string(),
        kind: Some("session_limit".to_string()),
        code: None,
        retry_after_secs: Some(30),
    }
}

fn f2_unknown_outcome() -> RawAcpError {
    RawAcpError::message("server disconnected while the prompt was in flight")
}

/// O1: the projected terminal is never a successful end.
fn success_violation(row: &str, cause: &EndCause) -> Option<String> {
    matches!(cause, EndCause::NaturalEnd)
        .then(|| format!("O1 {row}: the fault surfaced as success: {cause:?}"))
}

#[test]
fn acp_projection_never_downgrades_an_upstream_fault_to_success() {
    for (row, raw) in [("F1", f1_overloaded()), ("Q1", q1_quota())] {
        let cause = project(&raw);
        assert_eq!(success_violation(row, &cause), None, "{row}");
        let EndCause::Error(failure) = &cause else {
            panic!("{row}: an upstream fault ends the Run in error, not {cause:?}");
        };
        assert!(
            failure.message().contains(&raw.message),
            "{row}: the provider's own account survives: {}",
            failure.message()
        );
    }
    // F2: an unknown outcome is never success either.
    assert_eq!(
        success_violation("F2", &project(&f2_unknown_outcome())),
        None
    );
    // R1/T1: the authorities ACP does keep distinct from failure.
    assert_eq!(
        failure_cause(&refusal("policy")),
        EndCause::Stopped("agent refused".to_string()),
        "R1"
    );
    assert_eq!(
        failure_cause(&deadline_exceeded(60)),
        EndCause::Stopped("Step deadline exceeded".to_string()),
        "T1"
    );
}

#[test]
fn acp_success_checker_rejects_a_silent_success_mutant_of_the_real_projection() {
    let real = project(&f1_overloaded());
    assert_eq!(
        success_violation("F1", &real),
        None,
        "the real projection passes"
    );
    let mutant = EndCause::NaturalEnd;
    assert_ne!(mutant, real, "the mutant changes the projection");
    assert!(
        success_violation("F1 mutant", &mutant).is_some_and(|v| v.starts_with("O1")),
        "NC: a silently successful adapter is detected"
    );
}

#[test]
fn acp_projection_keeps_the_native_authority_uncertainty_and_retry_hint() {
    // F1: the same overloaded fault keeps the Native authority.
    match project(&f1_overloaded()) {
        EndCause::Error(Failure::Inference { code, .. }) => {
            assert_eq!(code, "overloaded", "F1 O0 authority");
        }
        other => panic!("F1 O0: expected the overloaded authority, got {other:?}"),
    }
    // Q1: a quota keeps the rate-limit authority and its reset hint.
    match project(&q1_quota()) {
        EndCause::Error(failure) => {
            assert_eq!(failure.code(), "rate_limited", "Q1 O0 authority");
            assert_eq!(
                failure.retry_after_secs(),
                Some(30),
                "Q1 O0 structured retry_after_secs reaches the terminal"
            );
            assert!(
                failure.message().contains("30"),
                "Q1 O0 the retry hint reaches the terminal: {}",
                failure.message()
            );
        }
        other => panic!("Q1 O0: expected the rate-limit authority, got {other:?}"),
    }
    // F2: an in-flight drop whose effect is unknown stays uncertain.
    assert_eq!(
        project(&f2_unknown_outcome()),
        EndCause::Indeterminate,
        "F2 O0 an unknown outcome is not a certain failure"
    );
}

#[test]
fn streamed_agy_quota_is_a_usage_limit_with_reset_hint() {
    // Film #67: a recognized standalone quota banner must project directly to
    // the typed `usage_limit` terminal error (mapping to Flow ProviderUsageLimit
    // rather than generic ServiceUnreachable), preserving the reset hint.
    let banner = "⚠ Individual quota reached. Please upgrade your subscription to increase your limits. Resets in 166h39m54s.";
    let failure = awaken_protocol_acp::streamed_hard_limit(banner).unwrap();
    let cause = failure_cause(&failure);
    assert_eq!(success_violation("AGY-quota", &cause), None);
    match cause {
        EndCause::Error(Failure::Inference {
            code,
            message,
            retry_after_secs,
        }) => {
            assert_eq!(code, "usage_limit");
            assert_eq!(retry_after_secs, Some(599_994));
            assert!(message.contains("retry after 599994s"));
        }
        other => panic!("expected usage_limit terminal, got {other:?}"),
    }
}

#[test]
fn acp_model_unsupported_option_rejected_and_login_required_project_to_exact_codes() {
    use awaken_protocol_acp::{RawAcpError, Stage, classify_error};
    for (row, stage, raw, expected_code) in [
        (
            "Codex-unsupported-model",
            Stage::Prompt,
            RawAcpError::message(
                "The 'gpt-6.2-sol' model is not supported when using Codex with a ChatGPT account.",
            ),
            "model_not_found",
        ),
        (
            "AGY-unknown-model",
            Stage::NewSession,
            RawAcpError {
                message:
                    "malformed agent frame: {\"code\":-32602,\"message\":\"Unknown model ID\"}"
                        .into(),
                kind: None,
                code: Some(-32602),
                retry_after_secs: None,
            },
            "model_not_found",
        ),
        (
            "Unadvertised-option",
            Stage::NewSession,
            RawAcpError::message(
                "malformed agent frame: configured ACP session option `fast-mode` was not advertised",
            ),
            "binding_rejected",
        ),
        (
            "Login-required",
            Stage::NewSession,
            RawAcpError::message("please run /login to re-authenticate"),
            "login_required",
        ),
        (
            "Subscription-disabled",
            Stage::NewSession,
            RawAcpError::message(
                "oauth_org_not_allowed: organization has disabled claude subscription access",
            ),
            "unauthorized",
        ),
        (
            "Auth-invalid-key",
            Stage::NewSession,
            RawAcpError {
                message: "HTTP 401 unauthorized: invalid api key".into(),
                kind: None,
                code: Some(401),
                retry_after_secs: None,
            },
            "unauthorized",
        ),
    ] {
        let failure = classify_error(stage, &raw);
        let cause = failure_cause(&failure);
        assert_eq!(success_violation(row, &cause), None, "{row}");
        match cause {
            EndCause::Error(Failure::Inference { code, .. }) => {
                assert_eq!(code, expected_code, "{row}");
            }
            other => panic!("{row}: expected Inference `{expected_code}`, got {other:?}"),
        }
    }
}

#[test]
fn streamed_upstream_error_banner_projects_to_provider_error_not_natural_end() {
    for (row, banner, expected_code) in [
        (
            "S1-404",
            "⚠ NOT_FOUND (code 404): Requested entity was not found.",
            "provider_error",
        ),
        (
            "S2-503",
            "⚠ UNAVAILABLE (code 503): Service temporarily unavailable",
            "provider_error",
        ),
        (
            "S3-529",
            "⚠ OVERLOADED (code 529): Model overloaded",
            "overloaded",
        ),
        (
            "S4-401",
            "⚠ UNAUTHENTICATED (code 401): Invalid credentials",
            "unauthorized",
        ),
        (
            "S5-403",
            "⚠ PERMISSION_DENIED (code 403): Access denied",
            "unauthorized",
        ),
    ] {
        let failure = awaken_protocol_acp::streamed_provider_error(banner)
            .unwrap_or_else(|| panic!("{row}: standalone banner must be classified"));
        let cause = failure_cause(&failure);
        assert_eq!(success_violation(row, &cause), None, "{row}");
        match cause {
            EndCause::Error(Failure::Inference {
                code,
                message,
                retry_after_secs,
            }) => {
                assert_eq!(code, expected_code, "{row}");
                assert_eq!(retry_after_secs, None, "{row}");
                assert!(message.contains(banner), "{row}: {message}");
            }
            other => panic!("{row}: expected Inference error `{expected_code}`, got {other:?}"),
        }
    }
}
