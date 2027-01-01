// @formal entrypoint resource_reclamation.continuation_claim_deletion_requires_exact_incarnation_fence
// @formal entrypoint sandbox_continuation.ephemeral_never_allocates_or_references_a_claim
//! Classification of one combined Pod/claim continuation observation before
//! the observer or the cleanup path interprets it.

use awaken_container_contract::RuntimeError;
use awaken_provisioning_contract::SandboxObservationPurpose;

use super::{backend, continuation};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ContinuationObservationDisposition {
    Live,
    RetainedOriginal,
    Disposing,
    Incompatible,
}

#[derive(Clone, Copy)]
pub(crate) struct ContinuationObservationEvidence<'a> {
    pub(crate) purpose: SandboxObservationPurpose,
    pub(crate) pod_present: bool,
    pub(crate) pod_deleting: bool,
    pub(crate) cleanup_gate_held: bool,
    pub(crate) original_guard_retained: bool,
    pub(crate) gc_independent: bool,
    pub(crate) expected_uid: Option<&'a str>,
    pub(crate) observed_uid: Option<&'a str>,
    pub(crate) observed_terminating: bool,
    pub(crate) effect_fenced: bool,
    pub(crate) effect_fenced_total_absence: bool,
}

/// Classify the one combined Pod/PVC continuation fact before either the
/// observer or cleanup path interprets it. The cleanup finalizer plus its
/// validated provenance annotation is the provider's durable physical
/// serialization gate; only the aggregate's typed authorization is evidence that
/// source-durability participants completed. A terminating exact claim is the
/// response-loss evidence after that gate was released. Neither a stable name
/// nor matching claim content is authority on its own.
pub(crate) fn continuation_observation_disposition(
    evidence: ContinuationObservationEvidence<'_>,
) -> Result<ContinuationObservationDisposition, RuntimeError> {
    let ContinuationObservationEvidence {
        purpose,
        pod_present,
        pod_deleting,
        cleanup_gate_held,
        original_guard_retained,
        gc_independent,
        expected_uid,
        observed_uid,
        observed_terminating,
        effect_fenced,
        effect_fenced_total_absence,
    } = evidence;
    if matches!(
        purpose,
        SandboxObservationPurpose::WorkerRetirement {
            source_prepared: false
        }
    ) {
        return if pod_present
            && original_guard_retained
            && gc_independent
            && expected_uid.is_some()
            && expected_uid == observed_uid
            && !observed_terminating
            && !cleanup_gate_held
        {
            Ok(ContinuationObservationDisposition::RetainedOriginal)
        } else {
            Ok(ContinuationObservationDisposition::Incompatible)
        };
    }
    if expected_uid != observed_uid {
        if !pod_present
            && expected_uid.is_some()
            && observed_uid.is_none()
            && effect_fenced_total_absence
        {
            return Ok(ContinuationObservationDisposition::Live);
        }
        return Ok(ContinuationObservationDisposition::Incompatible);
    }

    if !pod_present && expected_uid.is_some() {
        // The same exact live claim is recovery evidence, not completed cleanup.
        // Only the existing deletion admission owns the unsafe-live-claim rule.
        if purpose == SandboxObservationPurpose::Recovery && !observed_terminating {
            return Ok(ContinuationObservationDisposition::Live);
        }
        return if observed_terminating && effect_fenced {
            Ok(ContinuationObservationDisposition::Disposing)
        } else if effect_fenced
            && continuation::absent_pod_claim_admission(true, true, true, observed_terminating)
                == continuation::AbsentPodClaimAdmission::UnsafeLiveClaim
        {
            Err(backend(continuation::ORPHANED_LIVE_CLAIM_ERROR))
        } else {
            Ok(ContinuationObservationDisposition::Incompatible)
        };
    }

    if pod_present && cleanup_gate_held {
        return if effect_fenced && expected_uid.is_some() {
            Ok(ContinuationObservationDisposition::Disposing)
        } else {
            Err(backend(
                "Kubernetes continuation cleanup gate has no exact fenced claim authority",
            ))
        };
    }

    if pod_present && pod_deleting {
        // The original guard pins a Pod whose phase is already terminal, so an
        // external DELETE (eviction, Pod GC) changes no physical fact: Recovery
        // observes the same retained source TerminalCleanup does, and hands it
        // to the terminal owner instead of re-claiming an unresolved error.
        if matches!(
            purpose,
            SandboxObservationPurpose::Recovery | SandboxObservationPurpose::TerminalCleanup
        ) && original_guard_retained
            && !observed_terminating
            && effect_fenced
            && expected_uid.is_some()
        {
            // Retained source, not an acquired cleanup interlock or absence.
            return Ok(ContinuationObservationDisposition::RetainedOriginal);
        }
        // An ephemeral Pod binds no continuation PVC (`expected_uid` and
        // `observed_uid` are both `None`, no claim is terminating, and no
        // continuation cleanup gate is held). Its deletion cannot race with
        // continuation-claim cleanup, so Recovery and TerminalCleanup classify
        // it as Disposing and converge on exact Pod absence. WorkerRetirement
        // keeps its fail-closed semantics.
        if matches!(
            purpose,
            SandboxObservationPurpose::Recovery | SandboxObservationPurpose::TerminalCleanup
        ) && expected_uid.is_none()
            && observed_uid.is_none()
            && !observed_terminating
            && !cleanup_gate_held
        {
            return Ok(ContinuationObservationDisposition::Disposing);
        }
        return if observed_terminating && effect_fenced && expected_uid.is_some() {
            Ok(ContinuationObservationDisposition::Disposing)
        } else {
            Err(backend(
                "Kubernetes Sandbox Pod deletion is indeterminate before continuation cleanup",
            ))
        };
    }

    if observed_terminating {
        return Err(backend(
            "Kubernetes continuation PVC is terminating without exact cleanup evidence",
        ));
    }

    Ok(ContinuationObservationDisposition::Live)
}

/// Claim API access is owned only by an enabled continuation policy or an
/// already-persisted claim incarnation. A PVC-free deployment must not require
/// ambient PVC read permission merely to observe its ephemeral Pod.
pub(crate) fn continuation_claim_observation_required(
    continuation_configured: bool,
    exact_claim_expected: bool,
) -> bool {
    continuation_configured || exact_claim_expected
}

#[cfg(test)]
mod exhaustive {
    use super::*;

    /// @exhaustive claim uid(3) x bool(2) x bool(2) x bool(2) = 24
    /// @obligation resource_reclamation.continuation_claim_deletion_requires_exact_incarnation_fence
    #[test]
    fn absent_pod_observation_never_confuses_recovery_with_completed_cleanup() {
        // KCO2 proof calls the production classifier for both purposes over every
        // absent/exact/foreign claim, termination, fence and total-absence bit.
        // KPV5 checks purpose routing and API effects; this finite string quotient
        // proves classification, not API linearizability or external storage bytes.
        use ContinuationObservationDisposition::{Disposing, Incompatible, Live};
        use SandboxObservationPurpose::{Recovery, TerminalCleanup};
        for claim in 0_u8..3 {
            for terminating in [false, true] {
                for fenced in [false, true] {
                    for total_absence_reported in [false, true] {
                        let observed_uid = match claim {
                            0 => None,
                            1 => Some("p"),
                            _ => Some("q"),
                        };
                        let total_absence = total_absence_reported && fenced;
                        let evidence = ContinuationObservationEvidence {
                            purpose: Recovery,
                            pod_present: false,
                            pod_deleting: false,
                            cleanup_gate_held: false,
                            original_guard_retained: false,
                            gc_independent: false,
                            expected_uid: Some("p"),
                            observed_uid,
                            observed_terminating: terminating,
                            effect_fenced: fenced,
                            effect_fenced_total_absence: total_absence,
                        };
                        let recovery = continuation_observation_disposition(evidence);
                        let terminal =
                            continuation_observation_disposition(ContinuationObservationEvidence {
                                purpose: TerminalCleanup,
                                ..evidence
                            });
                        if claim == 1 && !terminating {
                            assert_eq!(recovery.unwrap(), Live);
                            assert!(!matches!(terminal, Ok(Live | Disposing)));
                        } else if claim == 1 && terminating && fenced {
                            assert_eq!(recovery.unwrap(), Disposing);
                            assert_eq!(terminal.unwrap(), Disposing);
                        } else if claim == 0 && total_absence {
                            assert_eq!(recovery.unwrap(), Live);
                            assert_eq!(terminal.unwrap(), Live);
                        } else {
                            assert_eq!(recovery.unwrap(), Incompatible);
                            assert_eq!(terminal.unwrap(), Incompatible);
                        }
                    }
                }
            }
        }
    }

    /// @exhaustive bool(2) x bool(2) = 4
    /// @obligation sandbox_continuation.ephemeral_never_allocates_or_references_a_claim
    #[test]
    fn disabled_continuation_has_no_claim_api_obligation_without_durable_evidence() {
        for continuation_configured in [false, true] {
            for exact_claim_expected in [false, true] {
                let required = continuation_claim_observation_required(
                    continuation_configured,
                    exact_claim_expected,
                );
                assert_eq!(required, continuation_configured || exact_claim_expected);
                if !continuation_configured && !exact_claim_expected {
                    assert!(!required);
                }
            }
        }
    }

    /// @exhaustive SandboxObservationPurpose(4) x expected_uid(2) x observed_uid(3) x pod_present(2) x pod_deleting(2) x cleanup_gate_held(2) x original_guard_retained(2) x gc_independent(2) x observed_terminating(2) x effect_fenced(2) x effect_fenced_total_absence(2) = 6144
    /// @obligation resource_reclamation.continuation_claim_deletion_requires_exact_incarnation_fence
    #[test]
    fn continuation_observation_disposition_exhaustive_cartesian_domain() {
        use ContinuationObservationDisposition::{Disposing, Incompatible, Live, RetainedOriginal};
        use SandboxObservationPurpose::{Recovery, TerminalCleanup, WorkerRetirement};

        let purposes = [
            Recovery,
            TerminalCleanup,
            WorkerRetirement {
                source_prepared: false,
            },
            WorkerRetirement {
                source_prepared: true,
            },
        ];
        let mut cases = 0_usize;

        for purpose in purposes {
            for expected_uid in [None, Some("p")] {
                for observed_uid in [None, Some("p"), Some("q")] {
                    for pod_present in [false, true] {
                        for pod_deleting in [false, true] {
                            for cleanup_gate_held in [false, true] {
                                for original_guard_retained in [false, true] {
                                    for gc_independent in [false, true] {
                                        for observed_terminating in [false, true] {
                                            for effect_fenced in [false, true] {
                                                for effect_fenced_total_absence in [false, true] {
                                                    cases += 1;
                                                    let evidence =
                                                        ContinuationObservationEvidence {
                                                            purpose,
                                                            pod_present,
                                                            pod_deleting,
                                                            cleanup_gate_held,
                                                            original_guard_retained,
                                                            gc_independent,
                                                            expected_uid,
                                                            observed_uid,
                                                            observed_terminating,
                                                            effect_fenced,
                                                            effect_fenced_total_absence,
                                                        };
                                                    let actual =
                                                        continuation_observation_disposition(
                                                            evidence,
                                                        );

                                                    // Independent oracle over the full 6,144-state domain.
                                                    let expected: Result<
                                                        ContinuationObservationDisposition,
                                                        &'static str,
                                                    > = if matches!(
                                                        purpose,
                                                        WorkerRetirement {
                                                            source_prepared: false
                                                        }
                                                    ) {
                                                        if pod_present
                                                            && original_guard_retained
                                                            && gc_independent
                                                            && expected_uid.is_some()
                                                            && expected_uid == observed_uid
                                                            && !observed_terminating
                                                            && !cleanup_gate_held
                                                        {
                                                            Ok(RetainedOriginal)
                                                        } else {
                                                            Ok(Incompatible)
                                                        }
                                                    } else if expected_uid != observed_uid {
                                                        if !pod_present
                                                            && expected_uid.is_some()
                                                            && observed_uid.is_none()
                                                            && effect_fenced_total_absence
                                                        {
                                                            Ok(Live)
                                                        } else {
                                                            Ok(Incompatible)
                                                        }
                                                    } else if !pod_present && expected_uid.is_some()
                                                    {
                                                        if purpose == Recovery
                                                            && !observed_terminating
                                                        {
                                                            Ok(Live)
                                                        } else if observed_terminating
                                                            && effect_fenced
                                                        {
                                                            Ok(Disposing)
                                                        } else if effect_fenced
                                                            && !observed_terminating
                                                        {
                                                            Err(continuation::ORPHANED_LIVE_CLAIM_ERROR)
                                                        } else {
                                                            Ok(Incompatible)
                                                        }
                                                    } else if pod_present && cleanup_gate_held {
                                                        if effect_fenced && expected_uid.is_some() {
                                                            Ok(Disposing)
                                                        } else {
                                                            Err(
                                                                "Kubernetes continuation cleanup gate has no exact fenced claim authority",
                                                            )
                                                        }
                                                    } else if pod_present && pod_deleting {
                                                        if matches!(
                                                            purpose,
                                                            Recovery | TerminalCleanup
                                                        ) && original_guard_retained
                                                            && !observed_terminating
                                                            && effect_fenced
                                                            && expected_uid.is_some()
                                                        {
                                                            Ok(RetainedOriginal)
                                                        } else if (matches!(
                                                            purpose,
                                                            Recovery | TerminalCleanup
                                                        ) && expected_uid.is_none()
                                                            && observed_uid.is_none()
                                                            && !observed_terminating)
                                                            || (observed_terminating
                                                                && effect_fenced
                                                                && expected_uid.is_some())
                                                        {
                                                            Ok(Disposing)
                                                        } else {
                                                            Err(
                                                                "Kubernetes Sandbox Pod deletion is indeterminate before continuation cleanup",
                                                            )
                                                        }
                                                    } else if observed_terminating {
                                                        Err(
                                                            "Kubernetes continuation PVC is terminating without exact cleanup evidence",
                                                        )
                                                    } else {
                                                        Ok(Live)
                                                    };

                                                    match (&actual, expected) {
                                                        (Ok(got), Ok(want)) => assert_eq!(
                                                            *got, want,
                                                            "row purpose={purpose:?} expected={expected_uid:?} observed={observed_uid:?} present={pod_present} deleting={pod_deleting} gate={cleanup_gate_held} guard={original_guard_retained} gc={gc_independent} term={observed_terminating} fenced={effect_fenced} total_abs={effect_fenced_total_absence}"
                                                        ),
                                                        (Err(got), Err(want)) => assert!(
                                                            got.to_string().contains(want),
                                                            "error mismatch: got `{got}`, want `{want}`"
                                                        ),
                                                        _ => panic!(
                                                            "disposition mismatch: got {actual:?}, want {expected:?} for purpose={purpose:?} expected={expected_uid:?} observed={observed_uid:?} present={pod_present} deleting={pod_deleting} gate={cleanup_gate_held} guard={original_guard_retained} gc={gc_independent} term={observed_terminating} fenced={effect_fenced} total_abs={effect_fenced_total_absence}"
                                                        ),
                                                    }

                                                    // Explicit safety invariants across every row:
                                                    // 1. Ephemeral deleting Pods converge cleanly under Recovery and TerminalCleanup.
                                                    if matches!(purpose, Recovery | TerminalCleanup)
                                                        && pod_present
                                                        && pod_deleting
                                                        && expected_uid.is_none()
                                                        && observed_uid.is_none()
                                                        && !observed_terminating
                                                        && !cleanup_gate_held
                                                    {
                                                        assert_eq!(
                                                            actual.as_ref().ok(),
                                                            Some(&Disposing)
                                                        );
                                                    }
                                                    // 2. WorkerRetirement{false} stays strictly fail-closed on ephemeral Pods.
                                                    if matches!(
                                                        purpose,
                                                        WorkerRetirement {
                                                            source_prepared: false
                                                        }
                                                    ) && expected_uid.is_none()
                                                    {
                                                        assert_eq!(
                                                            actual.as_ref().ok(),
                                                            Some(&Incompatible)
                                                        );
                                                    }
                                                    // 3. WorkerRetirement{true} never classifies an ephemeral deleting Pod as Disposing.
                                                    if matches!(
                                                        purpose,
                                                        WorkerRetirement {
                                                            source_prepared: true
                                                        }
                                                    ) && expected_uid.is_none()
                                                        && pod_present
                                                        && pod_deleting
                                                    {
                                                        assert_ne!(
                                                            actual.as_ref().ok(),
                                                            Some(&Disposing)
                                                        );
                                                    }
                                                    // 4. PVC-bearing deleting Pods without cleanup gate, terminating PVC, or fenced guard remain rejected.
                                                    if expected_uid.is_some()
                                                        && observed_uid == expected_uid
                                                        && pod_present
                                                        && pod_deleting
                                                        && !cleanup_gate_held
                                                        && !observed_terminating
                                                    {
                                                        assert_ne!(
                                                            actual.as_ref().ok(),
                                                            Some(&Disposing)
                                                        );
                                                    }
                                                    // 5. Ephemeral Pods with a stray PVC never become Live or Disposing.
                                                    if expected_uid.is_none()
                                                        && observed_uid.is_some()
                                                    {
                                                        assert_eq!(
                                                            actual.as_ref().ok(),
                                                            Some(&Incompatible)
                                                        );
                                                    }
                                                }
                                            }
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }
        assert_eq!(cases, 6_144);
    }
}
