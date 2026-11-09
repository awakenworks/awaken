//! Real signed TCP transport: typed faults survive server status and client decode.
use super::*;
use awaken_session_execution_contract::{
    RenewSessionRealization, SessionRealizationControlDisposition as D,
    SessionRealizationControlFailure as C,
};

pub(super) fn assert_resume_guard_failure(
    rule: &str,
    status: reqwest::StatusCode,
    body: &serde_json::Value,
) {
    // E1 old initial-expiry/target identity causes remain Boundary400 without a
    // typed realization value. E2 fresh-Work preparation's cancel/occupied
    // causes retain their exact Control409 tags; no string is parsed as policy.
    match rule {
        "expired" | "foreign" => {
            assert_eq!(status, reqwest::StatusCode::BAD_REQUEST);
            assert!(body.get("realization_error").is_none(), "E1 Boundary shape");
            assert_eq!(
                body["error"],
                if rule == "expired" {
                    "Session resume claim lease has expired"
                } else {
                    "Session resume target does not match the claimed Run"
                }
            );
        }
        "cancelled" => {
            assert_eq!(status, reqwest::StatusCode::CONFLICT);
            assert_eq!(
                body["realization_error"],
                serde_json::json!({"kind":"stale_ownership"})
            );
        }
        "exact" | "other" => {
            assert_eq!(status, reqwest::StatusCode::CONFLICT);
            assert_eq!(
                body["realization_error"],
                serde_json::json!({"kind":"not_ready"})
            );
        }
        _ => unreachable!("closed claimed-preparation table"),
    }
}

pub(super) async fn assert_renewal_failure_classes(
    client: &WorkerControlClient,
    control: &RecordingSessionControl,
    identity: &WorkerIdentity,
    renewal: RenewSessionRealization,
) {
    // The unit HTTP table verifies golden status/envelopes; this complementary
    // socket test catches a client that flattens 400/404/409/500 into retryable
    // Unavailable. Every request is signed and passes the real lease fences.
    let before = control.renewals.lock().unwrap().len();
    let detail = "offline corrupt conflict not found";
    for (cause, disposition, owner_lost) in [
        (C::NotFound, D::Terminal, true),
        (C::NotReady, D::NotReady, false),
        (C::Retired, D::Terminal, true),
        (C::Terminal, D::Terminal, true),
        (C::StaleOwnership, D::Retryable, true),
        (C::Conflict, D::Retryable, false),
        (C::Invalid(detail.into()), D::Terminal, true),
        (C::Unavailable(detail.into()), D::Retryable, false),
        (C::Internal(detail.into()), D::Terminal, true),
    ] {
        *control.renewal_failure.lock().unwrap() = Some(cause.clone());
        let error = client
            .renew_session_realization(identity, renewal.clone())
            .await
            .unwrap_err();
        assert_eq!(error, cause, "exact typed cause over HTTP");
        assert_eq!(error.disposition(), disposition);
        assert_eq!(
            error.proves_current_realization_cannot_continue(),
            owner_lost
        );
    }
    *control.renewal_failure.lock().unwrap() = None;
    assert_eq!(
        control.renewals.lock().unwrap().len(),
        before + 9,
        "one Control call per request, no transport retry"
    );
}
