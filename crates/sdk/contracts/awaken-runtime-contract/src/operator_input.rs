// @formal surface requirement=dispatch.durable_ingress.claim_and_delivery
// @formal reason: A narrow async port carries the original claim-bound prefix, not a second reader
// @formal reason: service or permission source. Tests distinguish positive empty data, blocked gaps,
// @formal reason: unknown reads and authority loss; backend/physical fidelity stays with ingress.
//! One physical attempt's projection of original durable operator input.

use crate::cancellation::{CancellationCause, abandoned_attempt};
use crate::diagnostic::{Error, RuntimeDiagnostic, RuntimeErrorKind};
use crate::runtime_context::{AttemptOwnershipError, RuntimeRunContext};
use awaken_agent_contract::agent::operator_input::{
    OperatorInputError, OperatorInputPrefix, ordered_operator_inputs,
};
use awaken_agent_contract::{RunId, ThreadId};

/// Read from the existing signed recovery/read owner, bound by ingress to the
/// exact claim and current physical attempt. The implementation joins the full
/// original Root, actual Inbox/Outbox and atomic committed application source.
/// It does not accept caller-supplied Root positions or create another queue.
#[async_trait::async_trait]
pub trait OperatorInputReader: Send + Sync {
    async fn read(
        &self,
        run_id: &RunId,
        thread_id: &ThreadId,
    ) -> Result<OperatorInputPrefix, OperatorInputReadError>;
}

/// Failed observation is not NoPending. A proven missing materialization gap
/// is Pending, never a new Run Await state or a terminal outcome.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum OperatorInputReadError {
    #[error("accepted operator input is waiting for its original materialization")]
    Pending,
    #[error("durable operator source is not installed for this frozen Run")]
    Unsupported,
    #[error("durable operator accepted prefix is invalid: {0}")]
    InvalidPrefix(#[source] OperatorInputError),
    #[error("registered transport did not issue original Session Work authority")]
    MissingWorkAuthority,
    #[error("existing physical attempt's original Work tenure is unknown")]
    UnknownWorkTenure,
    #[error("durable operator claim read failed: {0}")]
    ClaimReadFailed(String),
    #[error("durable operator bound Session source failed: {0}")]
    SessionSourceFailed(String),
    #[error("durable operator original Work authority read failed: {0}")]
    WorkAuthorityFailed(String),
    #[error("durable operator original Root read failed: {0}")]
    RootReadFailed(String),
    #[error("durable operator committed recovery read failed: {0}")]
    RecoveryReadFailed(String),
    #[error("durable operator claim-bound read release failed: {0}")]
    GuardReleaseFailed(String),
    #[error("durable operator original prefix observation failed: {0}")]
    PrefixObservationFailed(String),
    #[error("durable operator observation lost its exact physical attempt")]
    Fenced,
}

impl OperatorInputReadError {
    fn code(&self) -> &'static str {
        match self {
            Self::Pending => "operator_input_pending",
            Self::Unsupported => "operator_input_unsupported",
            Self::InvalidPrefix(_)
            | Self::MissingWorkAuthority
            | Self::UnknownWorkTenure
            | Self::ClaimReadFailed(_)
            | Self::SessionSourceFailed(_)
            | Self::WorkAuthorityFailed(_)
            | Self::RootReadFailed(_)
            | Self::RecoveryReadFailed(_)
            | Self::GuardReleaseFailed(_)
            | Self::PrefixObservationFailed(_) => "operator_input_unavailable",
            Self::Fenced => "operator_input_fenced",
        }
    }
}

/// Project one original observation. Absence of a handle preserves old direct
/// SDK behavior; it is not a durable-input capability. Required frozen support
/// must be checked and installed at the physical claim binding before execution.
pub async fn read_operator_prefix(
    context: &RuntimeRunContext,
    run_id: &RunId,
    thread_id: &ThreadId,
) -> Result<Option<OperatorInputPrefix>, Error> {
    let Some(reader) = &context.operator_input else {
        return Ok(None);
    };
    let prefix = match reader.read(run_id, thread_id).await {
        Ok(prefix) => prefix,
        Err(source) => return Err(operator_input_failure(context, source).await),
    };
    // Private prefix fields preserve the shared kernel's evidence joins, but a
    // caller could accidentally return a valid prefix for another Run. Reuse
    // the one full identity validator even when every input is already applied.
    if let Err(error) = ordered_operator_inputs(run_id, thread_id, prefix.accepted()) {
        return Err(
            operator_input_failure(context, OperatorInputReadError::InvalidPrefix(error)).await,
        );
    }
    Ok(Some(prefix))
}

/// Keep the original typed read cause for Dispatch's one release classifier.
/// Deferral is legal only while the original ownership port positively agrees.
/// Lost/unknown authority instead reuses abandonment and can neither requeue a
/// replacement claim nor fabricate its terminal outcome.
pub async fn operator_input_failure(
    context: &RuntimeRunContext,
    source: OperatorInputReadError,
) -> Error {
    if source == OperatorInputReadError::Fenced {
        return abandoned_attempt(CancellationCause::ClaimLost);
    }
    match &context.ownership {
        Some(ownership) => match ownership.verify_current().await {
            Ok(()) => {}
            Err(AttemptOwnershipError::Lost) => {
                return abandoned_attempt(CancellationCause::ClaimLost);
            }
            Err(AttemptOwnershipError::Unavailable(_)) => {
                return abandoned_attempt(CancellationCause::ProofExpired);
            }
        },
        None => return abandoned_attempt(CancellationCause::ProofExpired),
    }
    RuntimeDiagnostic::new(
        RuntimeErrorKind::Unavailable,
        source.code(),
        DeferredOperatorInput(source),
    )
    .into()
}

// Only the helper above constructs this classification after positive current
// ownership. Public read data or a matching diagnostic string cannot mint it.
#[derive(Debug, thiserror::Error)]
#[error("{0}")]
struct DeferredOperatorInput(#[source] OperatorInputReadError);

/// This recognizes an actual typed source, never a status/code/message guess.
/// Fenced is projected through the original abandoned-attempt path instead.
#[must_use]
pub fn operator_input_read_failure(error: &Error) -> Option<&OperatorInputReadError> {
    use std::error::Error as _;
    let Error::Diagnostic(diagnostic) = error else {
        return None;
    };
    diagnostic
        .source()?
        .downcast_ref::<DeferredOperatorInput>()
        .map(|source| &source.0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cancellation::abandoned_attempt_cause;
    use crate::runtime_context::AttemptOwnershipVerifier;
    use awaken_agent_contract::agent::operator_input::{
        OperatorInput, OperatorInputEnvelope, OperatorInputPosition, OperatorInputStatus,
        operator_input_prefix,
    };
    use std::sync::Arc;

    struct Ownership(u8);
    #[async_trait::async_trait]
    impl AttemptOwnershipVerifier for Ownership {
        async fn verify_current(&self) -> Result<(), AttemptOwnershipError> {
            match self.0 {
                0 => Ok(()),
                1 => Err(AttemptOwnershipError::Lost),
                _ => Err(AttemptOwnershipError::Unavailable("unknown".into())),
            }
        }
    }
    struct Source(Option<OperatorInputReadError>, Option<OperatorInputPrefix>);
    #[async_trait::async_trait]
    impl OperatorInputReader for Source {
        async fn read(
            &self,
            run: &RunId,
            thread: &ThreadId,
        ) -> Result<OperatorInputPrefix, OperatorInputReadError> {
            if let Some(error) = &self.0 {
                return Err(error.clone());
            }
            if let Some(prefix) = &self.1 {
                return Ok(prefix.clone());
            }
            Ok(operator_input_prefix(run, thread, &[], &[], &[], &[]).unwrap())
        }
    }

    // Independent P3/D1 source partitions and their existing public codes;
    // expected codes are literals, never derived from the enum's code method.
    fn read_failures() -> Vec<(OperatorInputReadError, &'static str)> {
        use OperatorInputReadError as E;
        vec![
            (E::Pending, "operator_input_pending"),
            (E::Unsupported, "operator_input_unsupported"),
            (
                E::InvalidPrefix(OperatorInputError::WrongTarget),
                "operator_input_unavailable",
            ),
            (E::MissingWorkAuthority, "operator_input_unavailable"),
            (E::UnknownWorkTenure, "operator_input_unavailable"),
            (
                E::ClaimReadFailed("claim".into()),
                "operator_input_unavailable",
            ),
            (
                E::SessionSourceFailed("source".into()),
                "operator_input_unavailable",
            ),
            (
                E::WorkAuthorityFailed("work".into()),
                "operator_input_unavailable",
            ),
            (
                E::RootReadFailed("root".into()),
                "operator_input_unavailable",
            ),
            (
                E::RecoveryReadFailed("recovery".into()),
                "operator_input_unavailable",
            ),
            (
                E::GuardReleaseFailed("release".into()),
                "operator_input_unavailable",
            ),
            (
                E::PrefixObservationFailed("prefix".into()),
                "operator_input_unavailable",
            ),
        ]
    }
    #[tokio::test]
    async fn positive_empty_source_is_distinct_from_absent_handle_and_failed_observation() {
        // P1 legacy no handle -> no opt-in, not a capability claim; P2 the
        // original read positively returns an empty accepted prefix -> NoPending.
        // P3 every typed failed/unsupported source is an error with its original
        // code/kind, never manufactured empty. P5 either foreign identity in a
        // real nonempty prefix preserves the canonical WrongTarget source.
        // This mock tests the SDK port contract, not storage/physical admission.
        let run = RunId("run".into());
        let thread = ThreadId("thread".into());
        let mut context = RuntimeRunContext::new();
        assert!(
            read_operator_prefix(&context, &run, &thread)
                .await
                .unwrap()
                .is_none()
        );
        context.operator_input = Some(Arc::new(Source(None, None)));
        let observed = read_operator_prefix(&context, &run, &thread)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(observed.status(), OperatorInputStatus::NoPending);
        assert!(
            context.for_child_run().operator_input.is_none(),
            "P4 child cannot inherit the parent claim reader"
        );
        context.ownership = Some(Arc::new(Ownership(0)));
        for (error, code) in read_failures() {
            context.operator_input = Some(Arc::new(Source(Some(error.clone()), None)));
            let actual = read_operator_prefix(&context, &run, &thread)
                .await
                .unwrap_err();
            assert_eq!(
                operator_input_read_failure(&actual),
                Some(&error),
                "P3 never fake NoPending"
            );
            assert_eq!(actual.kind(), RuntimeErrorKind::Unavailable, "P3");
            assert_eq!(actual.code(), code, "P3");
        }
        for foreign_run in [false, true] {
            let source_run = if foreign_run {
                RunId("foreign".into())
            } else {
                run.clone()
            };
            let source_thread = if foreign_run {
                thread.clone()
            } else {
                ThreadId("foreign".into())
            };
            let input = OperatorInputEnvelope {
                operation_id: "foreign-operation".into(),
                run_id: source_run.clone(),
                thread_id: source_thread.clone(),
                position: OperatorInputPosition {
                    admitted_revision: 1,
                    event_ordinal: 0,
                },
                input: OperatorInput::Guidance {
                    text: "foreign guidance".into(),
                },
            };
            let prefix =
                operator_input_prefix(&source_run, &source_thread, &[input], &[], &[], &[])
                    .unwrap();
            context.operator_input = Some(Arc::new(Source(None, Some(prefix))));
            let actual = read_operator_prefix(&context, &run, &thread)
                .await
                .unwrap_err();
            let source = operator_input_read_failure(&actual).expect("P5 typed read failure");
            assert_eq!(
                source,
                &OperatorInputReadError::InvalidPrefix(OperatorInputError::WrongTarget),
                "P5"
            );
            assert_eq!(
                std::error::Error::source(source)
                    .unwrap()
                    .downcast_ref::<OperatorInputError>(),
                Some(&OperatorInputError::WrongTarget),
                "P5 original domain cause"
            );
            assert_eq!(actual.kind(), RuntimeErrorKind::Unavailable, "P5");
            assert_eq!(actual.code(), "operator_input_unavailable", "P5");
            assert!(abandoned_attempt_cause(&actual).is_none(), "P5 not Fenced");
        }
    }
    #[tokio::test]
    async fn read_failure_defers_only_current_authority_and_preserves_fenced_abandonment() {
        // D1 all ten specific causes plus Pending/Unsupported + exact current
        // ownership -> typed original cause and unchanged code/kind (Dispatch
        // may defer without attempt cost). D2 lost ->
        // ClaimLost abandonment; D3 unknown/absent proof -> ProofExpired; D4
        // explicitly Fenced always abandons, even if another read said current.
        // Legacy display strings matching these codes never acquire the class.
        for (source, code) in read_failures() {
            for proof in [Some(0), Some(1), Some(2), None] {
                let mut context = RuntimeRunContext::new();
                context.ownership = proof
                    .map(|value| Arc::new(Ownership(value)) as Arc<dyn AttemptOwnershipVerifier>);
                let error = operator_input_failure(&context, source.clone()).await;
                if proof == Some(0) {
                    assert_eq!(operator_input_read_failure(&error), Some(&source), "D1");
                    assert!(abandoned_attempt_cause(&error).is_none());
                    assert_eq!(error.kind(), RuntimeErrorKind::Unavailable, "D1");
                    assert_eq!(error.code(), code, "D1");
                } else {
                    assert!(operator_input_read_failure(&error).is_none());
                    assert_eq!(
                        abandoned_attempt_cause(&error),
                        Some(if proof == Some(1) {
                            CancellationCause::ClaimLost
                        } else {
                            CancellationCause::ProofExpired
                        }),
                        "D2/D3"
                    );
                }
            }
        }
        for proof in [Some(0), Some(1), Some(2), None] {
            let mut context = RuntimeRunContext::new();
            context.ownership =
                proof.map(|value| Arc::new(Ownership(value)) as Arc<dyn AttemptOwnershipVerifier>);
            let error = operator_input_failure(&context, OperatorInputReadError::Fenced).await;
            assert_eq!(
                abandoned_attempt_cause(&error),
                Some(CancellationCause::ClaimLost),
                "D4"
            );
            assert!(
                operator_input_read_failure(&error).is_none(),
                "D4 never defer"
            );
        }
        assert!(
            operator_input_read_failure(&Error::Execution("operator_input_pending".into()))
                .is_none()
        );
    }
}
