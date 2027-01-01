// @formal entrypoint remote_worker.claim_replay_501_liveness_and_404_safety
//! Production protocol kernel for replayable claim-endpoint status classification
//! and pending request-id disposition.

/// Authoritative classification of an HTTP response from
/// `/v1/worker/dispatch/claim_for_request` (or any replayable dispatch endpoint).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[must_use]
pub enum ClaimStatusDecision {
    /// 2xx response: decode body and release pending request id once decoded.
    Success,
    /// `501 Not Implemented` (store does not support replayable claims) or
    /// first-attempt fresh `404 Not Found` (legacy Coordinator with no prior
    /// ambiguous attempt): release pending request id and fall back to `/claim`.
    FallbackLegacy,
    /// `404 Not Found` after an ambiguous attempt or on a retained pending id:
    /// a mixed-version rolling-upgrade peer may already hold the claim receipt,
    /// so retry and retain the exact request id without calling `/claim`.
    RetryAmbiguousRouteMissing,
    /// 5xx transient server failure: retry and retain pending request id.
    RetryServerError,
    /// Authoritative client error (400/401/403/409, etc.): server rejected
    /// without creating a claim; fail immediately and release pending id.
    TerminalClientError,
}

/// Ownership disposition for an active `PendingClaims` request-id reservation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[must_use]
pub enum ClaimAttemptDisposition {
    /// Server authoritatively settled, rejected, or reported unsupported
    /// replayable claims; no uncertain claim receipt can exist.
    Release,
    /// Transport fault, 5xx, truncated response, or post-ambiguity 404 left
    /// the receipt uncertain; retain the exact request id for replay.
    RetainForReplay,
}

/// Classify a response HTTP status code for a replayable dispatch request.
pub const fn classify_claim_status_code(
    status_code: u16,
    claim_may_fallback: Option<bool>,
    attempt: usize,
) -> ClaimStatusDecision {
    if let Some(may_fallback) = claim_may_fallback {
        if status_code == 501 {
            return ClaimStatusDecision::FallbackLegacy;
        }
        if status_code == 404 {
            return if may_fallback && attempt == 1 {
                ClaimStatusDecision::FallbackLegacy
            } else {
                ClaimStatusDecision::RetryAmbiguousRouteMissing
            };
        }
    }
    if status_code >= 500 && status_code <= 599 {
        ClaimStatusDecision::RetryServerError
    } else if status_code >= 200 && status_code <= 299 {
        ClaimStatusDecision::Success
    } else {
        ClaimStatusDecision::TerminalClientError
    }
}

/// Map a classified status decision (assuming valid body decode on `Success`)
/// to whether the caller must release or retain the pending claim request id.
pub const fn claim_disposition_for_status(
    decision: ClaimStatusDecision,
) -> ClaimAttemptDisposition {
    match decision {
        ClaimStatusDecision::Success
        | ClaimStatusDecision::FallbackLegacy
        | ClaimStatusDecision::TerminalClientError => ClaimAttemptDisposition::Release,
        ClaimStatusDecision::RetryAmbiguousRouteMissing | ClaimStatusDecision::RetryServerError => {
            ClaimAttemptDisposition::RetainForReplay
        }
    }
}

#[cfg(kani)]
/// @obligation remote_worker.claim_replay_501_liveness_and_404_safety
#[kani::proof]
fn claim_replay_classification_preserves_404_safety_and_501_liveness() {
    let status_code: u16 = kani::any();
    kani::assume((100..=599).contains(&status_code));
    let fresh: bool = kani::any();
    let attempt: usize = kani::any();
    kani::assume((1..=3).contains(&attempt));

    let decision = classify_claim_status_code(status_code, Some(fresh), attempt);
    let disposition = claim_disposition_for_status(decision);

    // Liveness (501): an unsupported backing store NEVER traps a pending id,
    // regardless of whether prior transport attempts failed or fresh == false.
    if status_code == 501 {
        assert_eq!(decision, ClaimStatusDecision::FallbackLegacy);
        assert_eq!(disposition, ClaimAttemptDisposition::Release);
    }

    // Safety (404): a rolling-upgrade peer missing the route may fall back
    // ONLY on a fresh first attempt; every post-ambiguity 404 retains the id.
    if status_code == 404 {
        if fresh && attempt == 1 {
            assert_eq!(decision, ClaimStatusDecision::FallbackLegacy);
            assert_eq!(disposition, ClaimAttemptDisposition::Release);
        } else {
            assert_eq!(decision, ClaimStatusDecision::RetryAmbiguousRouteMissing);
            assert_eq!(disposition, ClaimAttemptDisposition::RetainForReplay);
        }
    }

    // Safety (5xx != 501): transient server errors always retain the id.
    if (500..=599).contains(&status_code) && status_code != 501 {
        assert_eq!(decision, ClaimStatusDecision::RetryServerError);
        assert_eq!(disposition, ClaimAttemptDisposition::RetainForReplay);
    }

    // Liveness (4xx != 404): authoritative client rejections release the id.
    if (400..=499).contains(&status_code) && status_code != 404 {
        assert_eq!(decision, ClaimStatusDecision::TerminalClientError);
        assert_eq!(disposition, ClaimAttemptDisposition::Release);
    }

    // Converse safety: legacy fallback is ONLY possible on 501 or fresh attempt-1 404.
    if decision == ClaimStatusDecision::FallbackLegacy {
        assert!(status_code == 501 || (status_code == 404 && fresh && attempt == 1));
    }
}

/// Outcome of one HTTP attempt to `/v1/worker/commit-claimed`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[must_use]
pub enum ClaimedCommitAttemptOutcome {
    /// 2xx response with a decoded `CommitReceipt`.
    Committed,
    /// Pre-send local authorization/encode error or authoritative non-retryable
    /// HTTP rejection (4xx or non-retryable 5xx code).
    DefinitiveRejection,
    /// Transport failure, retryable 5xx (`None | COMMIT_OUTCOME_UNKNOWN | "unavailable"`),
    /// or truncated/undecodable 2xx receipt body: the server may have committed.
    Ambiguous,
}

/// Decision produced by [`ClaimedCommitUncertaintyLatch::record_attempt`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[must_use]
pub enum ClaimedCommitLatchDecision {
    /// Receipt decoded cleanly; commit succeeded.
    Committed,
    /// No prior attempt was ambiguous and this attempt was definitively rejected.
    DefinitiveRejection,
    /// Attempt was ambiguous and budget remains; retry after backoff.
    RetryAfterBackoff,
    /// Uncertainty is latched (either retries exhausted or a later refusal
    /// arrived after an earlier ambiguous attempt); caller MUST return
    /// `OutcomeUnknown` and NEVER downgrade to a definitive refusal.
    OutcomeUnknown,
}

/// Monotonic uncertainty latch for [`ClaimedRunCommit`] HTTP retries.
///
/// Once ANY attempt crosses the wire with an ambiguous outcome (TCP reset,
/// retryable 5xx, or truncated 2xx receipt), `observed_ambiguity` latches to
/// `true` permanently for the remainder of the retry loop so a later refusal
/// can never misclassify an already-committed operation as unapplied.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct ClaimedCommitUncertaintyLatch {
    observed_ambiguity: bool,
}

impl ClaimedCommitUncertaintyLatch {
    #[must_use]
    pub const fn new() -> Self {
        Self {
            observed_ambiguity: false,
        }
    }

    #[must_use]
    pub const fn observed_ambiguity(&self) -> bool {
        self.observed_ambiguity
    }

    /// Advance the latch with the outcome of `attempt` (1-indexed) out of `max_attempts`.
    pub const fn record_attempt(
        &mut self,
        outcome: ClaimedCommitAttemptOutcome,
        attempt: usize,
        max_attempts: usize,
    ) -> ClaimedCommitLatchDecision {
        match outcome {
            ClaimedCommitAttemptOutcome::Committed => ClaimedCommitLatchDecision::Committed,
            ClaimedCommitAttemptOutcome::DefinitiveRejection => {
                if self.observed_ambiguity {
                    ClaimedCommitLatchDecision::OutcomeUnknown
                } else {
                    ClaimedCommitLatchDecision::DefinitiveRejection
                }
            }
            ClaimedCommitAttemptOutcome::Ambiguous => {
                self.observed_ambiguity = true;
                if attempt < max_attempts {
                    ClaimedCommitLatchDecision::RetryAfterBackoff
                } else {
                    ClaimedCommitLatchDecision::OutcomeUnknown
                }
            }
        }
    }
}

#[cfg(kani)]
/// @obligation remote_worker.claim_replay_501_liveness_and_404_safety
#[kani::proof]
fn claimed_commit_uncertainty_latch_never_downgrades_to_definitive_rejection() {
    let mut latch = ClaimedCommitUncertaintyLatch::new();
    let mut saw_ambiguity = false;
    let max_attempts: usize = 3;
    let mut attempt: usize = 1;
    while attempt <= max_attempts {
        let tag: u8 = kani::any();
        kani::assume(tag <= 2);
        let outcome = match tag {
            0 => ClaimedCommitAttemptOutcome::Committed,
            1 => ClaimedCommitAttemptOutcome::DefinitiveRejection,
            _ => ClaimedCommitAttemptOutcome::Ambiguous,
        };
        if matches!(outcome, ClaimedCommitAttemptOutcome::Ambiguous) {
            saw_ambiguity = true;
        }
        let decision = latch.record_attempt(outcome, attempt, max_attempts);
        assert_eq!(latch.observed_ambiguity(), saw_ambiguity);
        if saw_ambiguity {
            assert_ne!(decision, ClaimedCommitLatchDecision::DefinitiveRejection);
        }
        if !matches!(decision, ClaimedCommitLatchDecision::RetryAfterBackoff) {
            break;
        }
        attempt += 1;
    }
}
