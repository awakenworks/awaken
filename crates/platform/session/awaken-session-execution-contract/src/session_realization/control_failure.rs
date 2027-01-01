// @formal entrypoint session_realization.control_failure_disposition_and_current_owner_loss_are_total_exact_and_terminal_absorbing
//! Closed failure classification at the Session realization Control boundary.
//!
//! Keeping the wire error and its one effect policy together prevents embedded,
//! HTTP, and remote Worker adapters from growing parallel retry decisions.

#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize, thiserror::Error)]
#[serde(tag = "kind", content = "detail", rename_all = "snake_case")]
pub enum SessionRealizationControlFailure {
    #[error("Session was not found")]
    NotFound,
    #[error("Session is not ready for this realization phase")]
    NotReady,
    #[error("Session realization retired after its driving work settled")]
    Retired,
    #[error("Session realization is terminal")]
    Terminal,
    #[error("Session realization ownership is stale")]
    StaleOwnership,
    #[error("Session changed concurrently")]
    Conflict,
    #[error("Session realization command is invalid: {0}")]
    Invalid(String),
    #[error("Session realization service is unavailable: {0}")]
    Unavailable(String),
    #[error("Session realization durable state is invalid: {0}")]
    Internal(String),
}

/// Stable code preserving a Control deferral through the neutral Run boundary.
pub const SESSION_REALIZATION_NOT_READY_CODE: &str = "session_realization_not_ready";
/// Exact stale realization lease: the physical claimant stops, while its Run
/// waits for the current lease holder without losing a failed-attempt budget.
pub(crate) const SESSION_REALIZATION_STALE_OWNERSHIP_CODE: &str =
    "session_realization_stale_ownership";

/// Stable effect class for one Control failure at a Worker/Run boundary.
///
/// The Session contract owns this classification so HTTP, embedded, and remote
/// Workers cannot independently reinterpret the same durable state.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SessionRealizationControlDisposition {
    NotReady,
    Retryable,
    Terminal,
}

impl SessionRealizationControlFailure {
    #[must_use]
    pub const fn disposition(&self) -> SessionRealizationControlDisposition {
        match self {
            // A different live owner has the lease. No new physical attempt
            // began, so waiting for that owner must not spend the Run budget.
            Self::NotReady | Self::StaleOwnership => SessionRealizationControlDisposition::NotReady,
            Self::Conflict | Self::Unavailable(_) => {
                SessionRealizationControlDisposition::Retryable
            }
            Self::NotFound
            | Self::Retired
            | Self::Terminal
            | Self::Invalid(_)
            | Self::Internal(_) => SessionRealizationControlDisposition::Terminal,
        }
    }

    /// Whether this reply conclusively denies the caller's exact current
    /// realization owner/fence. A retryable Run may be relinquished and
    /// executed by a newer owner, while the stale physical projection itself
    /// must stop immediately. NotReady, Conflict, and Unavailable do not prove
    /// that fact; their prior unexpired lease remains authoritative.
    #[must_use]
    pub const fn proves_current_realization_cannot_continue(&self) -> bool {
        matches!(
            self,
            Self::NotFound
                | Self::Retired
                | Self::Terminal
                | Self::StaleOwnership
                | Self::Invalid(_)
                | Self::Internal(_)
        )
    }
}

/// Project one Control cause into a neutral Run fault without changing its
/// effect disposition. HTTP adapters retain the typed Control value for their
/// status/envelope; callers never need to parse its presentation string.
///
/// ```
/// use awaken_session_execution_contract::{SessionRealizationControlFailure as C, effect_failure_disposition};
/// use awaken_runtime_contract::runs::{RunError, RunErrorClassification};
/// let missing: RunError = C::NotFound.into();
/// assert_eq!(missing.classification(), RunErrorClassification::NotFound);
/// let corrupt = C::Internal("damaged row".into());
/// let expected = corrupt.disposition();
/// let run: RunError = corrupt.into();
/// assert_eq!(effect_failure_disposition(&run), expected);
/// assert!(!run.is_unclassified_internal());
/// ```
impl From<SessionRealizationControlFailure> for awaken_runtime_contract::runs::RunError {
    fn from(error: SessionRealizationControlFailure) -> Self {
        use SessionRealizationControlFailure as C;
        match error {
            C::NotReady => {
                Self::unavailable_classified(SESSION_REALIZATION_NOT_READY_CODE, error.to_string())
            }
            C::StaleOwnership => Self::conflict_classified(
                SESSION_REALIZATION_STALE_OWNERSHIP_CODE,
                error.to_string(),
            ),
            C::Conflict => Self::conflict(error.to_string()),
            C::NotFound => Self::bad_request_classified("not_found", error.to_string()),
            C::Retired => Self::bad_request(error.to_string()),
            C::Terminal => Self::conflict_classified(
                "session_terminal",
                "terminated or archived session cannot be realized",
            ),
            C::Invalid(message) => Self::bad_request(message),
            C::Unavailable(_) => Self::unavailable(error.to_string()),
            C::Internal(message) => Self::classified("session_realization_invalid", message),
        }
    }
}

/// The one Control projection of a Session realization lease-generation
/// integrity failure: the durable root is untrustworthy, so the refusal is
/// `Internal` (terminal, never retried) and carries the stable
/// `lease_generation_integrity_violated` code in its detail.
impl From<awaken_lease_contract::fence::EpochIntegrityViolation>
    for SessionRealizationControlFailure
{
    fn from(violation: awaken_lease_contract::fence::EpochIntegrityViolation) -> Self {
        Self::Internal(format!("Session realization lease: {violation}"))
    }
}

/// The one Control projection of an Environment decision's refusal: a terminal
/// Session is terminal, a lost lease is stale ownership, movement the Session
/// may still make is not ready, and every causal refusal is invalid.
/// The aggregate's begin refusals keep the control failure each carried when
/// the application decided them: the Environment gate's own mapping, a stale
/// owner, an invalid claim, a lease-integrity failure as its one permanent
/// projection, and command failures as unavailable.
impl From<awaken_session_contract::SessionRealizationBeginRejection>
    for SessionRealizationControlFailure
{
    fn from(rejection: awaken_session_contract::SessionRealizationBeginRejection) -> Self {
        use awaken_session_contract::SessionRealizationBeginRejection as Rejection;
        match rejection {
            Rejection::Environment(rejection) => rejection.into(),
            Rejection::StaleOwnership => Self::StaleOwnership,
            Rejection::ResourceWorkspaceMismatch | Rejection::ResourceGenerationNotRetained => {
                Self::Invalid(rejection.to_string())
            }
            Rejection::LeaseIntegrity(violation) => violation.into(),
            Rejection::Assignment(
                awaken_session_contract::SessionAggregateCommandError::PreparationNotReady,
            ) => Self::NotReady,
            Rejection::Resources(_) | Rejection::Mcp(_) | Rejection::Assignment(_) => {
                Self::Unavailable(rejection.to_string())
            }
        }
    }
}

impl From<awaken_session_contract::SessionEnvironmentRejection>
    for SessionRealizationControlFailure
{
    fn from(rejection: awaken_session_contract::SessionEnvironmentRejection) -> Self {
        use awaken_session_contract::SessionEnvironmentRejection as Rejection;
        match rejection {
            Rejection::Terminal => Self::Terminal,
            Rejection::LeaseNotCurrent => Self::StaleOwnership,
            Rejection::NotTerminal
            | Rejection::ContinuationInProgress
            | Rejection::ActivitiesOpen
            | Rejection::WrongStep
            | Rejection::CheckpointLive
            | Rejection::MaterializationPending
            | Rejection::MemoryEvidenceUnproven => Self::NotReady,
            Rejection::NotGenerated
            | Rejection::RequiresResident
            | Rejection::InvalidTransition
            | Rejection::GenerationExpired
            | Rejection::InconsistentEvidence
            | Rejection::RebuildSourceUnavailable => Self::Invalid(rejection.to_string()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn realization_control_failures_round_trip_without_semantic_loss() {
        // Cause/effect graph: C1 transient backpressure or a foreign live
        // owner, C2 retryable conflict/dependency failure, and C3 an
        // absent/terminal/invalid aggregate. E1 defers without spending the
        // Run budget; E2 spends one failed attempt; E3 absorbs the Run.
        // Every cause also round-trips over the existing typed transport.
        //
        // | Rule | cause | disposition | current owner disproved |
        // | T1 | not ready | NotReady | no |
        // | T1b | stale owner | NotReady | yes |
        // | T2b | conflict/unavailable | Retryable | no |
        // | T3 | not found/retired/terminal/invalid/internal | Terminal | yes |
        for (rule, failure, disposition, owner_disproved) in [
            (
                "T3 not found",
                SessionRealizationControlFailure::NotFound,
                SessionRealizationControlDisposition::Terminal,
                true,
            ),
            (
                "T1 not ready",
                SessionRealizationControlFailure::NotReady,
                SessionRealizationControlDisposition::NotReady,
                false,
            ),
            (
                "T3 retired",
                SessionRealizationControlFailure::Retired,
                SessionRealizationControlDisposition::Terminal,
                true,
            ),
            (
                "T3 terminal",
                SessionRealizationControlFailure::Terminal,
                SessionRealizationControlDisposition::Terminal,
                true,
            ),
            (
                "T1b stale owner",
                SessionRealizationControlFailure::StaleOwnership,
                SessionRealizationControlDisposition::NotReady,
                true,
            ),
            (
                "T2b conflict",
                SessionRealizationControlFailure::Conflict,
                SessionRealizationControlDisposition::Retryable,
                false,
            ),
            (
                "T3 invalid",
                SessionRealizationControlFailure::Invalid("bad target".into()),
                SessionRealizationControlDisposition::Terminal,
                true,
            ),
            (
                "T2b unavailable",
                SessionRealizationControlFailure::Unavailable("control offline".into()),
                SessionRealizationControlDisposition::Retryable,
                false,
            ),
            (
                "T3 corrupt durable state",
                SessionRealizationControlFailure::Internal("control offline".into()),
                SessionRealizationControlDisposition::Terminal,
                true,
            ),
        ] {
            let wire = serde_json::to_value(&failure).expect(rule);
            let decoded: SessionRealizationControlFailure =
                serde_json::from_value(wire).expect(rule);
            assert_eq!(decoded, failure, "{rule}");
            assert_eq!(decoded.disposition(), disposition, "{rule}");
            let direct: awaken_runtime_contract::runs::RunError = decoded.clone().into();
            let run: awaken_runtime_contract::runs::RunError =
                super::super::SessionRealizationDriveError::Control(decoded.clone()).into();
            assert_eq!(
                (&run.kind, &run.code, &run.message),
                (&direct.kind, &direct.code, &direct.message),
                "{rule} Drive adapter"
            );
            assert_eq!(
                super::super::effect_failure_disposition(&run),
                disposition,
                "{rule} neutral Run projection"
            );
            assert!(!run.is_unclassified_internal(), "{rule} known cause");
            assert_eq!(
                decoded.proves_current_realization_cannot_continue(),
                owner_disproved,
                "{rule}"
            );
        }
    }

    #[test]
    fn terminal_wire_keeps_the_legacy_unit_decoder_contract() {
        // C1 existing unit Terminal -> the exact old JSON and decoder work.
        // C2 adding a detail object would make the old decoder fail. This
        // negative control is why the durable cause is projected from the
        // Session root instead of extending this Worker wire variant.
        #[derive(Debug, PartialEq, serde::Deserialize)]
        #[serde(tag = "kind", content = "detail", rename_all = "snake_case")]
        enum LegacyFailure {
            Terminal,
        }
        let wire = serde_json::to_value(SessionRealizationControlFailure::Terminal).unwrap();
        assert_eq!(
            wire,
            serde_json::json!({"kind":"terminal"}),
            "C1 unchanged wire"
        );
        assert_eq!(
            serde_json::from_value::<LegacyFailure>(wire).unwrap(),
            LegacyFailure::Terminal,
            "C1 old decoder"
        );
        assert!(serde_json::from_value::<LegacyFailure>(serde_json::json!({
            "kind":"terminal", "detail":{"code":"mcp_connection_exhausted", "message":"server offline"}
        })).is_err(), "C2 a payload on the old unit variant is incompatible");
    }

    #[test]
    fn environment_rejections_project_onto_one_control_failure() {
        // Decision table R1-R4: R1 a terminal Session => Terminal; R2 a lost
        // realization lease => StaleOwnership; R3 movement the Session may
        // still make (another step, open activities, a live checkpoint, a
        // pending materialization or Memory evidence) => NotReady; R4 a causal
        // refusal => Invalid carrying the rejection.
        use awaken_session_contract::SessionEnvironmentRejection as X;
        for (rule, rejection, expected) in [
            (
                "R1",
                X::Terminal,
                SessionRealizationControlFailure::Terminal,
            ),
            (
                "R2",
                X::LeaseNotCurrent,
                SessionRealizationControlFailure::StaleOwnership,
            ),
            (
                "R3",
                X::NotTerminal,
                SessionRealizationControlFailure::NotReady,
            ),
            (
                "R3",
                X::ContinuationInProgress,
                SessionRealizationControlFailure::NotReady,
            ),
            (
                "R3",
                X::ActivitiesOpen,
                SessionRealizationControlFailure::NotReady,
            ),
            (
                "R3",
                X::WrongStep,
                SessionRealizationControlFailure::NotReady,
            ),
            (
                "R3",
                X::CheckpointLive,
                SessionRealizationControlFailure::NotReady,
            ),
            (
                "R3",
                X::MaterializationPending,
                SessionRealizationControlFailure::NotReady,
            ),
            (
                "R3",
                X::MemoryEvidenceUnproven,
                SessionRealizationControlFailure::NotReady,
            ),
        ] {
            assert_eq!(
                SessionRealizationControlFailure::from(rejection),
                expected,
                "{rule}"
            );
        }
        for rejection in [
            X::NotGenerated,
            X::RequiresResident,
            X::InvalidTransition,
            X::GenerationExpired,
            X::InconsistentEvidence,
            X::RebuildSourceUnavailable,
        ] {
            assert_eq!(
                SessionRealizationControlFailure::from(rejection),
                SessionRealizationControlFailure::Invalid(rejection.to_string()),
                "R4 {rejection:?}"
            );
        }
    }

    #[test]
    fn begin_rejections_keep_the_failure_the_application_returned() {
        // R1 the Environment gate keeps its own projection; R2 a live foreign
        // owner => StaleOwnership (deferred until replacement); R3 an invalid
        // claim keeps its exact message; R4 a failed command => Unavailable
        // carrying the command's own message; R5 a lease-generation integrity
        // failure => Internal: terminal for every Worker and its Run
        // projection, never retried, with the stable integrity code.
        use awaken_session_contract::SessionEnvironmentRejection as X;
        use awaken_session_contract::SessionRealizationBeginRejection as B;
        let resources = awaken_session_contract::ResourceActivationError::Terminal;
        let mcp = awaken_session_configuration_contract::mcp::McpAttachmentError::InvalidTransition;
        let assignment =
            awaken_session_contract::SessionAggregateCommandError::InvalidLeaseGeneration;
        for (rule, rejection, expected) in [
            (
                "R1",
                B::Environment(X::Terminal),
                SessionRealizationControlFailure::Terminal,
            ),
            (
                "R1",
                B::Environment(X::ContinuationInProgress),
                SessionRealizationControlFailure::NotReady,
            ),
            (
                "R2",
                B::StaleOwnership,
                SessionRealizationControlFailure::StaleOwnership,
            ),
            (
                "R3",
                B::ResourceWorkspaceMismatch,
                SessionRealizationControlFailure::Invalid(
                    "claimed Resource Workspace does not match the Session".into(),
                ),
            ),
            (
                "R3",
                B::ResourceGenerationNotRetained,
                SessionRealizationControlFailure::Invalid(
                    "claimed Resource generation is neither active nor pending".into(),
                ),
            ),
            (
                "R5",
                B::LeaseIntegrity(awaken_lease_contract::fence::EpochIntegrityViolation::Exhausted),
                SessionRealizationControlFailure::Internal(
                    "Session realization lease: lease_generation_integrity_violated: \
                     the persisted lease epoch has no successor"
                        .into(),
                ),
            ),
            (
                "R5",
                B::LeaseIntegrity(
                    awaken_lease_contract::fence::EpochIntegrityViolation::ZeroGranted,
                ),
                SessionRealizationControlFailure::Internal(
                    "Session realization lease: lease_generation_integrity_violated: \
                     a granted lease carries epoch 0"
                        .into(),
                ),
            ),
            (
                "R4",
                B::Resources(resources.clone()),
                SessionRealizationControlFailure::Unavailable(resources.to_string()),
            ),
            (
                "R4",
                B::Mcp(mcp.clone()),
                SessionRealizationControlFailure::Unavailable(mcp.to_string()),
            ),
            (
                "R4",
                B::Assignment(assignment.clone()),
                SessionRealizationControlFailure::Unavailable(assignment.to_string()),
            ),
        ] {
            assert_eq!(
                SessionRealizationControlFailure::from(rejection),
                expected,
                "{rule}"
            );
            if rule == "R5" {
                assert_eq!(
                    expected.disposition(),
                    SessionRealizationControlDisposition::Terminal,
                    "R5 never retried"
                );
                assert!(expected.proves_current_realization_cannot_continue(), "R5");
                let run: awaken_runtime_contract::runs::RunError = expected.into();
                assert_eq!(
                    crate::effect_failure_disposition(&run),
                    SessionRealizationControlDisposition::Terminal,
                    "R5 Run projection never retried"
                );
                assert!(!run.is_unclassified_internal(), "R5");
                assert!(
                    run.message
                        .contains(awaken_lease_contract::fence::EpochIntegrityViolation::CODE),
                    "R5 greppable"
                );
            }
        }
    }
}

#[cfg(test)]
mod exhaustive {
    use super::*;

    /// The harness's selector domain: each closed variant once, its string
    /// payload (where it has one) empty. The disposition reads only the variant.
    fn failure(selector: u8) -> SessionRealizationControlFailure {
        match selector {
            0 => SessionRealizationControlFailure::NotFound,
            1 => SessionRealizationControlFailure::NotReady,
            2 => SessionRealizationControlFailure::Retired,
            3 => SessionRealizationControlFailure::Terminal,
            4 => SessionRealizationControlFailure::StaleOwnership,
            5 => SessionRealizationControlFailure::Conflict,
            6 => SessionRealizationControlFailure::Invalid(String::new()),
            7 => SessionRealizationControlFailure::Unavailable(String::new()),
            _ => SessionRealizationControlFailure::Internal(String::new()),
        }
    }

    fn listed_failure(failure: &SessionRealizationControlFailure) -> u8 {
        match failure {
            SessionRealizationControlFailure::NotFound => 0,
            SessionRealizationControlFailure::NotReady => 1,
            SessionRealizationControlFailure::Retired => 2,
            SessionRealizationControlFailure::Terminal => 3,
            SessionRealizationControlFailure::StaleOwnership => 4,
            SessionRealizationControlFailure::Conflict => 5,
            SessionRealizationControlFailure::Invalid(_) => 6,
            SessionRealizationControlFailure::Unavailable(_) => 7,
            SessionRealizationControlFailure::Internal(_) => 8,
        }
    }

    #[test]
    fn every_control_failure_variant_is_listed() {
        for selector in 0_u8..9 {
            assert_eq!(listed_failure(&failure(selector)), selector);
        }
    }

    /// @exhaustive SessionRealizationControlFailure(9) = 9
    /// @obligation session_realization.control_failure_disposition_and_current_owner_loss_are_total_exact_and_terminal_absorbing
    #[test]
    fn session_realization_control_failure_disposition_is_total_exact_and_fail_closed() {
        for selector in 0_u8..9 {
            // The oracle is derived from the variant selector, not from
            // `failure.disposition()`: changing the production table cannot
            // change the expected result at the same time.
            // C1 NotReady or a live foreign owner keeps the claim budget;
            // C2 conflict/unavailable spends it; C3 all other causes absorb.
            let expected = match selector {
                1 | 4 => SessionRealizationControlDisposition::NotReady,
                5 | 7 => SessionRealizationControlDisposition::Retryable,
                _ => SessionRealizationControlDisposition::Terminal,
            };
            assert_eq!(failure(selector).disposition(), expected, "{selector}");
        }
    }

    /// @exhaustive SessionRealizationControlFailure(9) = 9
    /// @obligation session_realization.control_failure_disposition_and_current_owner_loss_are_total_exact_and_terminal_absorbing
    #[test]
    fn realization_ownership_loss_proof_is_total_and_exact() {
        for selector in 0_u8..9 {
            assert_eq!(
                failure(selector).proves_current_realization_cannot_continue(),
                matches!(selector, 0 | 2 | 3 | 4 | 6 | 8),
                "{selector}"
            );
        }
    }
}
