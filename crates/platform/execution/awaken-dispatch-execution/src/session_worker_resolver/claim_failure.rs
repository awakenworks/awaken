// @formal entrypoint session_realization.control_failure_disposition_and_current_owner_loss_are_total_exact_and_terminal_absorbing
//! Project canonical Session realization failures into Worker claim outcomes.

use super::execution_error;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SessionRealizationWorkerEffect {
    /// Keep the claim parked while the Session Work slot is occupied.
    Defer,
    /// Relinquish the claim through the failed-attempt path, which spends one
    /// attempt of the dispatch retry budget (ADR-0015).
    Relinquish,
    /// Settle the still-current claim with an absorbing Run failure.
    Absorb,
}

pub const fn session_realization_worker_effect(
    disposition: awaken_session_execution_contract::SessionRealizationControlDisposition,
) -> SessionRealizationWorkerEffect {
    match disposition {
        awaken_session_execution_contract::SessionRealizationControlDisposition::NotReady => {
            SessionRealizationWorkerEffect::Defer
        }
        awaken_session_execution_contract::SessionRealizationControlDisposition::Retryable => {
            SessionRealizationWorkerEffect::Relinquish
        }
        awaken_session_execution_contract::SessionRealizationControlDisposition::Terminal => {
            SessionRealizationWorkerEffect::Absorb
        }
    }
}

/// Project one admission or realization failure onto the claim outcome its
/// disposition names. The realization driver projects the same disposition
/// through [`map_session_realization_drive_error`], so both paths agree.
pub fn map_admission_error(error: impl Into<crate::AdmissionError>) -> crate::Error {
    let error = error.into();
    let disposition = error.claim_disposition();
    match error {
        crate::AdmissionError::Run(error) => {
            claim_runtime_outcome(disposition, classified_run_error(error), None)
        }
        error => claim_outcome(disposition, error.to_string(), None),
    }
}

fn classified_run_error(
    error: awaken_runtime_contract::runs::RunError,
) -> awaken_runtime_contract::execution::Error {
    use awaken_runtime_contract::diagnostic::{RuntimeDiagnostic, RuntimeErrorKind};
    use awaken_runtime_contract::runs::RunErrorKind;
    let kind = match error.kind {
        RunErrorKind::BadRequest => RuntimeErrorKind::InvalidRequest,
        RunErrorKind::Conflict => RuntimeErrorKind::Conflict,
        RunErrorKind::Unavailable => RuntimeErrorKind::Unavailable,
        RunErrorKind::Internal => RuntimeErrorKind::Internal,
    };
    RuntimeDiagnostic::new(kind, error.code.clone(), error).into()
}

/// The claim outcome of one disposition, carrying the operator message. A
/// deferral keeps `retry_after`, the waited-on owner's bound on when to look
/// again; a failed or absorbed attempt has no use for it.
pub fn claim_outcome(
    disposition: awaken_session_execution_contract::SessionRealizationControlDisposition,
    message: String,
    retry_after: Option<std::time::Duration>,
) -> crate::Error {
    claim_runtime_outcome(
        disposition,
        awaken_runtime_contract::execution::Error::Execution(message),
        retry_after,
    )
}

fn claim_runtime_outcome(
    disposition: awaken_session_execution_contract::SessionRealizationControlDisposition,
    error: awaken_runtime_contract::execution::Error,
    retry_after: Option<std::time::Duration>,
) -> crate::Error {
    match session_realization_worker_effect(disposition) {
        SessionRealizationWorkerEffect::Defer => {
            crate::Error::ResolutionNotReady(crate::NotReady::after(error.to_string(), retry_after))
        }
        SessionRealizationWorkerEffect::Relinquish => crate::Error::Execution(error),
        SessionRealizationWorkerEffect::Absorb => crate::Error::TerminalResolution(error),
    }
}

pub fn map_session_realization_drive_error(
    error: awaken_session_execution_contract::SessionRealizationDriveError,
) -> crate::Error {
    use awaken_session_execution_contract::SessionRealizationDriveError as Drive;
    // An effect and a Control failure share one Worker projection; a
    // capacity refusal is NotReady, the request-local deferral (ADR-0092).
    match error {
        Drive::Effect(error) => {
            let disposition =
                awaken_session_execution_contract::effect_failure_disposition(error.run_error());
            let retry_after = error.retry_after();
            claim_runtime_outcome(disposition, classified_run_error(error.into()), retry_after)
        }
        Drive::Control(
            control @ awaken_session_execution_contract::SessionRealizationControlFailure::Unavailable(_),
        ) => claim_runtime_outcome(
            control.disposition(),
            classified_run_error(control.into()),
            None,
        ),
        Drive::Control(control) => claim_outcome(control.disposition(), control.to_string(), None),
        retryable @ Drive::DidNotConverge => execution_error(retryable.to_string()),
    }
}

/// When a deferred claim is due again: the pool's backoff, shortened to the
/// waited-on owner's hint, so a deferral never sleeps past either.
#[must_use]
pub(crate) fn deferral_retry_after(
    backoff: std::time::Duration,
    hint: Option<std::time::Duration>,
) -> std::time::Duration {
    hint.map_or(backoff, |hint| hint.min(backoff))
}

#[cfg(kani)]
/// @obligation session_realization.control_failure_disposition_and_current_owner_loss_are_total_exact_and_terminal_absorbing
#[kani::proof]
fn a_deferral_is_due_no_later_than_its_owners_hint_or_the_backoff() {
    let backoff = std::time::Duration::from_millis(kani::any::<u64>());
    let hinted: bool = kani::any();
    let hint = hinted.then(|| std::time::Duration::from_millis(kani::any::<u64>()));
    let due = deferral_retry_after(backoff, hint);
    assert!(due <= backoff);
    match hint {
        // A provision deferred before its deadline is observed again no later
        // than that deadline.
        Some(hint) => assert!(due <= hint && (due == hint || due == backoff)),
        None => assert_eq!(due, backoff),
    }
}

#[cfg(test)]
mod retry_hint_tests {
    use super::*;
    use awaken_runtime_contract::runs::RunError;
    use awaken_session_execution_contract::{
        ENVIRONMENT_PROVISIONING_CODE, SessionRealizationDriveError,
        SessionRealizationEffectFailure,
    };
    use std::time::Duration;

    #[test]
    fn live_realization_owner_defers_the_claim_without_spending_its_budget() {
        // Causes: C1 Control reports an occupied Work slot or another live
        // realization owner; C2 a conflict or unavailable dependency; C3 a
        // terminal Session. Effects: E1 release by Defer (attempt_count stays
        // unchanged even across repeated probes), E2 release by Retry (one
        // failed attempt), E3 settle as TerminalResolution before execution.
        //
        // | Rule | Cause | Claim outcome | Release |
        // | D1 | NotReady/stale owner | ResolutionNotReady | Defer |
        // | D2 | conflict/unavailable | Execution | Retry |
        // | D3 | terminal | TerminalResolution | no release |
        use awaken_session_execution_contract::SessionRealizationControlFailure as F;
        for (rule, failure, expected) in [
            ("D1 slot", F::NotReady, "defer"),
            ("D1 owner", F::StaleOwnership, "defer"),
            ("D2 conflict", F::Conflict, "retry"),
            ("D2 unavailable", F::Unavailable("offline".into()), "retry"),
            ("D3 terminal", F::Terminal, "terminal"),
        ] {
            let outcome =
                crate::session_worker_resolver::claimed_session::map_claimed_session_control_error(
                    "run-a",
                    failure.into(),
                );
            match expected {
                "defer" => {
                    assert!(
                        matches!(outcome, crate::Error::ResolutionNotReady(_)),
                        "{rule}"
                    );
                    assert_eq!(
                        outcome.claim_release(),
                        crate::error::ClaimRelease::Defer,
                        "{rule}"
                    );
                }
                "retry" => {
                    assert!(matches!(outcome, crate::Error::Execution(_)), "{rule}");
                    assert_eq!(
                        outcome.claim_release(),
                        crate::error::ClaimRelease::Retry,
                        "{rule}"
                    );
                }
                "terminal" => assert!(outcome.is_terminal_resolution(), "{rule}"),
                _ => unreachable!(),
            }
        }
    }

    #[test]
    fn classified_admission_failures_keep_the_original_code_and_disposition() {
        // Causes: A1 classified MCP authentication refusal, A2 classified
        // connection outage, A3 an owner-defined code unknown to dispatch.
        // Effects: preserve the exact neutral code and message; A1/A3 remain
        // absorbing and A2 remains retryable. Dispatch must not parse a message
        // or maintain another list of MCP/owner codes. The terminal commit's
        // projection is checked separately by the claimed-resolution tests.
        let cases = [
            (
                RunError::classified("mcp_authentication_failed", "original refusal"),
                true,
            ),
            (
                RunError::unavailable_classified("mcp_connection_failed", "original refusal"),
                false,
            ),
            (
                RunError::classified("future_owner_rejection", "original refusal"),
                true,
            ),
        ];
        for (source, terminal) in cases {
            let code = source.code.clone();
            let error = map_admission_error(crate::AdmissionError::Run(source));
            assert_eq!(error.is_terminal_resolution(), terminal, "{code}");
            let cause = match error {
                crate::Error::Execution(cause) | crate::Error::TerminalResolution(cause) => cause,
                actual => panic!("{code} had wrong claim outcome {actual:?}"),
            };
            assert_eq!(
                cause.code(),
                code,
                "classification survives Session admission"
            );
            assert!(cause.to_string().contains("original refusal"));
        }
    }

    #[test]
    fn only_driver_deferrals_retain_a_provider_retry_hint() {
        // W1-W4 decision table. C1 original class is NotReady/Retryable/Terminal;
        // C2 hint is absent/zero/positive (including a misleading hint on a
        // failure); C3 pool backoff is shorter or longer than a real hint.
        // W1 NotReady => Defer and exact hint; W2 Retryable => failed-attempt
        // Retry with no hint delay; W3 Terminal => absorbing resolution;
        // W4 deferred wait stays <= original hint and existing pool backoff.
        let rows = [
            (
                (|| RunError::unavailable_classified(ENVIRONMENT_PROVISIONING_CODE, "original"))
                    as fn() -> RunError,
                "defer",
            ),
            (|| RunError::unavailable("original"), "retry"),
            (|| RunError::conflict("original"), "retry"),
            (|| RunError::classified("permanent", "original"), "absorb"),
        ];
        for (error, class) in rows {
            for hint in [None, Some(Duration::ZERO), Some(Duration::from_secs(6))] {
                let projected =
                    map_session_realization_drive_error(SessionRealizationDriveError::Effect(
                        SessionRealizationEffectFailure::new(error(), hint),
                    ));
                match (class, projected) {
                    ("defer", crate::Error::ResolutionNotReady(wait)) => {
                        assert_eq!(wait.retry_after(), hint, "W1");
                        for backoff in [Duration::from_secs(2), Duration::from_secs(10)] {
                            let due = deferral_retry_after(backoff, wait.retry_after());
                            assert!(due <= backoff, "W4");
                            if let Some(hint) = hint {
                                assert!(due <= hint, "W4");
                            }
                        }
                    }
                    ("retry", error @ crate::Error::Execution(_)) => assert_eq!(
                        error.claim_release(),
                        crate::error::ClaimRelease::Retry,
                        "W2 spends an attempt"
                    ),
                    ("absorb", error @ crate::Error::TerminalResolution(_)) => assert!(
                        error.is_terminal_resolution(),
                        "W3 absorbs before execution"
                    ),
                    (class, actual) => panic!("{class} had wrong projection {actual:?}"),
                }
            }
        }
    }

    #[test]
    fn control_unavailable_preserves_unavailable_diagnostic_for_materialization_backoff() {
        // Sibling fix verification: SessionRealizationControlFailure::Unavailable
        // on both the driver path (`Drive::Control`) and claimed resume path
        // (`map_claimed_session_control_error`) preserves RuntimeErrorKind::Unavailable
        // so `claim_retry_backoff` routes it to the bounded 15s..600s schedule
        // instead of burning attempts in milliseconds.
        use awaken_agent_contract::agent::run::Id as RunId;
        use awaken_session_execution_contract::SessionRealizationControlFailure as C;

        let drive_err = map_session_realization_drive_error(SessionRealizationDriveError::Control(
            C::Unavailable("coordinator overloaded".into()),
        ));
        let claimed_err =
            crate::session_worker_resolver::claimed_session::map_claimed_session_control_error(
                "run-u",
                C::Unavailable("coordinator overloaded".into()).into(),
            );
        let conflict_err =
            crate::session_worker_resolver::claimed_session::map_claimed_session_control_error(
                "run-c",
                C::Conflict.into(),
            );
        let claim = crate::RunClaim {
            run_id: RunId("run-u".into()),
            owner: "worker-a".into(),
            epoch: 1,
        };
        assert_eq!(
            crate::pool::claim_retry_backoff(&drive_err, &claim),
            Duration::from_secs(15),
            "Drive::Control(Unavailable) uses transient 15s base backoff"
        );
        assert_eq!(
            crate::pool::claim_retry_backoff(&claimed_err, &claim),
            Duration::from_secs(15),
            "claimed Control::Unavailable uses transient 15s base backoff"
        );
        assert_eq!(
            crate::pool::claim_retry_backoff(&conflict_err, &claim),
            Duration::from_millis(250),
            "CAS Conflict retains prompt 250ms retry"
        );
    }
}

#[cfg(test)]
mod exhaustive {
    use super::*;
    use awaken_session_execution_contract::SessionRealizationControlDisposition;

    const fn listed_disposition(disposition: SessionRealizationControlDisposition) -> usize {
        match disposition {
            SessionRealizationControlDisposition::NotReady => 0,
            SessionRealizationControlDisposition::Retryable => 1,
            SessionRealizationControlDisposition::Terminal => 2,
        }
    }
    const EVERY_DISPOSITION: [SessionRealizationControlDisposition; 3] = [
        SessionRealizationControlDisposition::NotReady,
        SessionRealizationControlDisposition::Retryable,
        SessionRealizationControlDisposition::Terminal,
    ];

    #[test]
    fn every_list_names_each_variant_once_in_match_order() {
        for (index, value) in EVERY_DISPOSITION.into_iter().enumerate() {
            assert_eq!(listed_disposition(value), index);
        }
    }

    /// @exhaustive SessionRealizationControlDisposition(3) = 3
    /// @obligation session_realization.control_failure_disposition_and_current_owner_loss_are_total_exact_and_terminal_absorbing
    #[test]
    fn session_realization_control_disposition_projects_exact_worker_effect() {
        for disposition in EVERY_DISPOSITION {
            let expected = match disposition {
                SessionRealizationControlDisposition::NotReady => {
                    SessionRealizationWorkerEffect::Defer
                }
                SessionRealizationControlDisposition::Retryable => {
                    SessionRealizationWorkerEffect::Relinquish
                }
                SessionRealizationControlDisposition::Terminal => {
                    SessionRealizationWorkerEffect::Absorb
                }
            };
            assert_eq!(session_realization_worker_effect(disposition), expected);
        }
    }
}
