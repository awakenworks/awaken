// @formal entrypoint tool_result.only_matching_call_is_accepted
//! Resume command and the shared `ResumeValidator`.
//!
//! A awaiting run resumes only through a `ResumeCommand` that the runtime validates
//! against the committed `ResumeTicket`: correlation, run/thread, executable
//! snapshot, catalog fingerprint, and deadline must all match, or the resume
//! fails closed (G5/G28). The clock is supplied by the caller so the runtime
//! core stays deterministic and replayable.

use awaken_agent_contract::agent::awaiting::PermissionDecision;
use awaken_agent_contract::agent::awaiting::{
    AwaitTarget, PauseReason, ResumeTicket, ToolAwaitReason,
};
use awaken_agent_contract::agent::run::Id as RunId;
use awaken_agent_contract::agent::thread::Id as ThreadId;
use awaken_time::{Expiry, UtcTime};
use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::resolved::CatalogFingerprint;
use crate::snapshot::ExecutableAgentSnapshotId;
use awaken_tool_contract::tool::ToolOutput;

/// What a resume delivers back into the awaiting run.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum ResumeResult {
    /// Continue the same Run without injecting a user or tool message. This is
    /// accepted for a committed manual pause, or for `BudgetReached` after the
    /// Session authority has made model admission available again. Public
    /// Session replies cannot supply the budget controller's authority.
    Continue,
    /// A tool result for the call the run was awaiting on.
    ToolResult(ToolOutput),
    /// A permission decision for the pending operation.
    Permission(PermissionDecision),
    /// Free-form input delivered to the run (e.g. a user answer).
    Input(String),
}

impl ResumeResult {
    /// Approve the pending tool call.
    pub fn allow() -> Self {
        Self::Permission(PermissionDecision::Allow { note: None })
    }

    /// Reject the pending tool call, optionally with a reason for the model.
    pub fn deny(reason: Option<String>) -> Self {
        Self::Permission(PermissionDecision::Deny { reason })
    }

    /// Reject the pending tool call with a human-readable reason for the model.
    pub fn deny_with_reason(reason: impl Into<String>) -> Self {
        Self::deny(Some(reason.into()))
    }

    /// Reject the pending tool call without attaching an extra reason string.
    pub fn deny_silent() -> Self {
        Self::deny(None)
    }
}

/// Neutral resume input. Pure data so it can cross an ingress boundary, be
/// logged, and be validated before any execution.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ResumeCommand {
    pub correlation_id: String,
    pub run_id: RunId,
    pub thread_id: ThreadId,
    /// The awaiting run's executable snapshot identity — the same newtype the
    /// snapshot and resolution paths carry, so the resume's identity check is
    /// type-safe (a fingerprint can never be passed where a snapshot id is meant).
    pub snapshot_id: ExecutableAgentSnapshotId,
    pub catalog_fingerprint: CatalogFingerprint,
    pub result: ResumeResult,
    /// Stable durable-ingress operation that delivered this resume. Direct
    /// in-process callers omit it; durable workers bind the canonical
    /// PendingInput message id so ticket consumption has a replay receipt.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub operation_id: Option<String>,
    /// Stable context accepted atomically with this resume. Session tool
    /// replies use Role::System Messages only; the runtime validates that
    /// restriction and commits them immediately before the resumed result.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub context_messages: Vec<awaken_agent_contract::agent::message::Message>,
    /// Caller-supplied clock (epoch millis) used to enforce the ticket deadline.
    pub now_ms: u64,
}

impl ResumeCommand {
    /// Build the command from the committed ticket: every identity field comes
    /// from the ticket, so the caller supplies only the answer (`result`) and the
    /// clock (`now_ms`). Both the in-process driver and the durable worker use
    /// this — the ticket is the single source of the resume's identity.
    pub fn from_ticket(ticket: &ResumeTicket, result: ResumeResult, now_ms: u64) -> Self {
        Self {
            correlation_id: ticket.correlation_id.clone(),
            run_id: ticket.run_id.clone(),
            thread_id: ticket.thread_id.clone(),
            // The ticket stores these as plain strings (its crate sits below the
            // runtime-contract newtypes); wrap them at this one boundary.
            snapshot_id: ExecutableAgentSnapshotId(ticket.snapshot_id.clone()),
            catalog_fingerprint: CatalogFingerprint(ticket.catalog_fingerprint.clone()),
            result,
            operation_id: None,
            context_messages: Vec::new(),
            now_ms,
        }
    }

    /// Attach already-stable context frozen by durable ingress.
    #[must_use]
    pub fn with_context_messages(
        mut self,
        context_messages: Vec<awaken_agent_contract::agent::message::Message>,
    ) -> Self {
        self.context_messages = context_messages;
        self
    }

    /// Bind the durable-ingress identity receipted with ticket consumption.
    #[must_use]
    pub fn with_operation_id(mut self, operation_id: impl Into<String>) -> Self {
        self.operation_id = Some(operation_id.into());
        self
    }
}

#[derive(Debug, Error, PartialEq, Eq)]
pub enum ResumeError {
    #[error("run is not awaiting (no active ticket)")]
    NotWaiting,
    #[error("resume correlation does not match the ticket")]
    CorrelationMismatch,
    #[error("resume run id does not match the ticket")]
    RunMismatch,
    #[error("resume thread id does not match the ticket")]
    ThreadMismatch,
    #[error("resume snapshot id does not match the ticket")]
    SnapshotMismatch,
    #[error("resume catalog fingerprint does not match the ticket")]
    FingerprintMismatch,
    #[error("resume is past the ticket deadline")]
    Expired,
    #[error("resume result kind is incompatible with the committed wait reason")]
    ResultKindMismatch,
    #[error("tool result call id does not match the committed ticket")]
    ToolCallMismatch,
    #[error("resume context contains a non-System Message")]
    InvalidContextRole,
    #[error("resume context contains an incomplete or duplicate Message")]
    InvalidContextMessage,
}

impl ResumeError {
    pub fn code(&self) -> &'static str {
        match self {
            Self::NotWaiting => "run_not_awaiting",
            Self::CorrelationMismatch => "resume_correlation_mismatch",
            Self::RunMismatch => "resume_run_mismatch",
            Self::ThreadMismatch => "resume_thread_mismatch",
            Self::SnapshotMismatch => "resume_snapshot_mismatch",
            Self::FingerprintMismatch => "resume_fingerprint_mismatch",
            Self::Expired => "resume_expired",
            Self::ResultKindMismatch => "resume_result_kind_mismatch",
            Self::ToolCallMismatch => "resume_tool_call_mismatch",
            Self::InvalidContextRole => "resume_invalid_context_role",
            Self::InvalidContextMessage => "resume_invalid_context_message",
        }
    }
}

impl From<ResumeError> for crate::execution::Error {
    fn from(error: ResumeError) -> Self {
        use crate::diagnostic::{RuntimeDiagnostic, RuntimeErrorKind};
        let kind = match &error {
            ResumeError::NotWaiting | ResumeError::Expired => RuntimeErrorKind::Conflict,
            _ => RuntimeErrorKind::InvalidRequest,
        };
        RuntimeDiagnostic::new(kind, error.code(), error).into()
    }
}

/// Validate a resume against the committed ticket. Every identity must match and
/// the deadline (if any) must not have passed, or the resume fails closed.
pub fn validate_resume(ticket: &ResumeTicket, command: &ResumeCommand) -> Result<(), ResumeError> {
    if ticket.correlation_id != command.correlation_id {
        return Err(ResumeError::CorrelationMismatch);
    }
    if ticket.run_id != command.run_id {
        return Err(ResumeError::RunMismatch);
    }
    if ticket.thread_id != command.thread_id {
        return Err(ResumeError::ThreadMismatch);
    }
    // The ticket carries plain strings; compare against the newtype's inner value
    // at this layer boundary.
    if ticket.snapshot_id != command.snapshot_id.0 {
        return Err(ResumeError::SnapshotMismatch);
    }
    if ticket.catalog_fingerprint != command.catalog_fingerprint.0 {
        return Err(ResumeError::FingerprintMismatch);
    }
    if let Some(deadline) = ticket.deadline_ms
        && Expiry::from_epoch_ms(deadline).is_expired_at(UtcTime::from_epoch_ms(command.now_ms))
    {
        return Err(ResumeError::Expired);
    }
    let result_kind_matches = matches!(
        (ticket.target(), &command.result),
        (
            AwaitTarget::ToolCall {
                reason: ToolAwaitReason::Permission | ToolAwaitReason::ScheduledAction,
                ..
            },
            ResumeResult::Permission(_)
        ) | (
            AwaitTarget::ToolCall {
                reason: ToolAwaitReason::ClientExecution,
                ..
            },
            ResumeResult::ToolResult(_)
        ) | (
            AwaitTarget::ToolCall {
                reason: ToolAwaitReason::Delegation,
                ..
            },
            ResumeResult::Input(_) | ResumeResult::ToolResult(_) | ResumeResult::Permission(_)
        ) | (
            AwaitTarget::RemoteInput { .. }
                | AwaitTarget::Pause(PauseReason::Manual | PauseReason::RateLimit),
            ResumeResult::Input(_)
        ) | (
            AwaitTarget::Pause(PauseReason::Manual | PauseReason::BudgetReached),
            ResumeResult::Continue
        )
    );
    if !result_kind_matches {
        return Err(ResumeError::ResultKindMismatch);
    }
    if let (
        AwaitTarget::ToolCall {
            reason, call_id, ..
        },
        ResumeResult::ToolResult(output),
    ) = (ticket.target(), &command.result)
        && !matches!(reason, ToolAwaitReason::Delegation)
        && call_id != &output.call_id
    {
        return Err(ResumeError::ToolCallMismatch);
    }
    // An absent context needs no duplicate index or random hash seed. Keep
    // nonempty context validation in this same owner and in the same order.
    if !command.context_messages.is_empty() {
        let mut context_ids = std::collections::HashSet::new();
        for message in &command.context_messages {
            if message.role != awaken_agent_contract::agent::message::Role::System {
                return Err(ResumeError::InvalidContextRole);
            }
            if message.id.0.trim().is_empty()
                || message.content.is_empty()
                || !context_ids.insert(message.id.clone())
            {
                return Err(ResumeError::InvalidContextMessage);
            }
        }
    }
    Ok(())
}

/// Host-bound continuation of tools that Awaken itself exports. Selection is
/// derived from the actual Session export set, never from an alias or provider
/// name. External backends retain their own model loop and third-party clients.
#[async_trait::async_trait]
pub trait OwnedToolContinuation: Send + Sync {
    /// Classify one tool exported by the Host into the existing Runtime wait
    /// vocabulary. Absence means the external ACP adapter owns the call.
    fn tool_await_reason(&self, tool_id: &str) -> Option<ToolAwaitReason>;

    /// Review from the actual immutable Session export descriptor, captured at
    /// its original Requested boundary. None is unavailable, never a raw-input
    /// fallback or permission. It cannot reconstruct an older batch's review.
    fn tool_review(
        &self,
        call: &awaken_tool_contract::tool::ToolCall,
    ) -> Option<awaken_agent_contract::agent::awaiting::ToolApprovalReview>;

    /// Wait for a Host-exported tool to reach the MCP execution edge. Runtime
    /// executes ordinary tools; client tools retain their external-result wait.
    /// Implementations without exported tools retain an inert future.
    async fn next_tool_execution(&self) -> Option<awaken_tool_contract::tool::ToolCall> {
        std::future::pending().await
    }

    async fn resume(
        &self,
        activation: crate::activation::RunActivation,
        command: ResumeCommand,
        context: crate::RuntimeRunContext,
    ) -> crate::execution::Result<awaken_agent_contract::agent::run::RunState>;

    async fn recover(
        &self,
        activation: crate::activation::RunActivation,
        context: crate::RuntimeRunContext,
    ) -> crate::execution::Result<awaken_agent_contract::agent::run::RunState>;
}

#[cfg(any(test, kani))]
mod tests {
    use super::*;
    use awaken_agent_contract::agent::awaiting::{
        PauseReason, PendingTool, RemoteInputReason, ToolAwaitReason,
    };

    fn ticket_for(target: AwaitTarget) -> ResumeTicket {
        ResumeTicket::new(
            "c1",
            RunId("run-1".to_string()),
            ThreadId("thread-1".to_string()),
            "snap-1",
            "fp-1",
            target,
        )
        .with_deadline(Some(100))
    }

    fn tool_target(reason: ToolAwaitReason) -> AwaitTarget {
        AwaitTarget::ToolCall {
            reason,
            call_id: "call-1".into(),
            tool: PendingTool {
                tool_id: "tool-1".into(),
                arguments: serde_json::json!({}),
            },
            authority: awaken_agent_contract::agent::awaiting::ToolCallAuthority::RuntimeToolBatch,
        }
    }

    fn ticket() -> ResumeTicket {
        ticket_for(tool_target(ToolAwaitReason::Permission))
    }

    fn command() -> ResumeCommand {
        ResumeCommand {
            operation_id: None,
            correlation_id: "c1".to_string(),
            run_id: RunId("run-1".to_string()),
            thread_id: ThreadId("thread-1".to_string()),
            snapshot_id: ExecutableAgentSnapshotId("snap-1".to_string()),
            catalog_fingerprint: CatalogFingerprint("fp-1".to_string()),
            result: ResumeResult::allow(),
            context_messages: Vec::new(),
            now_ms: 50,
        }
    }

    #[test]
    fn matching_resume_is_accepted() {
        assert!(validate_resume(&ticket(), &command()).is_ok());
    }

    #[test]
    fn permission_decision_wire_shape_preserves_only_legal_states() {
        // Partition the closed decision set across allow/deny and absent/present
        // explanations. Serde must round-trip every partition without recreating
        // the former bool/Option product.
        let cases = [
            ResumeResult::allow(),
            ResumeResult::Permission(PermissionDecision::Allow {
                note: Some("reviewed".into()),
            }),
            ResumeResult::deny(None),
            ResumeResult::deny(Some("operator policy".into())),
        ];
        for expected in cases {
            let encoded = serde_json::to_value(&expected).expect("serialize decision");
            let decoded: ResumeResult =
                serde_json::from_value(encoded).expect("deserialize decision");
            assert_eq!(decoded, expected);
        }
    }

    #[test]
    fn result_kind_and_tool_identity_follow_the_closed_target() {
        // Cause/effect graph: C1 the committed target is an ordinary Permission
        // or ClientExecution ticket versus a parent Delegation ticket; C2 the
        // Delegation result is Input, Permission, child ToolResult, or Continue;
        // C3 a ToolResult id names this ticket or the delegated child's ticket.
        // Effects: E1 ordinary targets retain their exact result/call-id checks;
        // E2 a Delegation carries its typed child answer unchanged for validation
        // against the child's committed ticket; E3 unsupported pairings reject.
        // Constraints/invariants: the parent ticket authenticates the delegation
        // relationship, never reclassifies the child's answer; the child resume
        // validator remains the sole owner of that answer's kind and call id.
        // Decision rules: D1 Delegation+Input=>E2; D2 Delegation+Permission=>E2;
        // D3 Delegation+child ToolResult=>E2; D4 Delegation+Continue=>E3; ordinary
        // Permission/ClientExecution cases remain E1.
        let input = ResumeCommand {
            result: ResumeResult::Input("not an approval".into()),
            ..command()
        };
        assert_eq!(
            validate_resume(&ticket(), &input),
            Err(ResumeError::ResultKindMismatch)
        );

        let client = ticket_for(tool_target(ToolAwaitReason::ClientExecution));
        let wrong_call = ResumeCommand::from_ticket(
            &client,
            ResumeResult::ToolResult(ToolOutput::ok("other-call", "done")),
            50,
        );
        assert_eq!(
            validate_resume(&client, &wrong_call),
            Err(ResumeError::ToolCallMismatch)
        );
        let legal = [
            (
                ticket_for(tool_target(ToolAwaitReason::ScheduledAction)),
                ResumeResult::allow(),
            ),
            (
                client,
                ResumeResult::ToolResult(ToolOutput::ok("call-1", "done")),
            ),
            (
                ticket_for(tool_target(ToolAwaitReason::Delegation)),
                ResumeResult::Input("answer".into()),
            ),
            (
                ticket_for(tool_target(ToolAwaitReason::Delegation)),
                ResumeResult::allow(),
            ),
            (
                ticket_for(tool_target(ToolAwaitReason::Delegation)),
                ResumeResult::ToolResult(ToolOutput::ok("child-call", "done")),
            ),
            (
                ticket_for(AwaitTarget::RemoteInput {
                    reason: RemoteInputReason::UserInput,
                    call_id: "remote".into(),
                }),
                ResumeResult::Input("answer".into()),
            ),
            (
                ticket_for(AwaitTarget::Pause(PauseReason::Manual)),
                ResumeResult::Input("continue".into()),
            ),
        ];
        for (ticket, result) in legal {
            let command = ResumeCommand::from_ticket(&ticket, result, 50);
            assert_eq!(validate_resume(&ticket, &command), Ok(()));
        }
        let delegation = ticket_for(tool_target(ToolAwaitReason::Delegation));
        assert_eq!(
            validate_resume(
                &delegation,
                &ResumeCommand::from_ticket(&delegation, ResumeResult::Continue, 50)
            ),
            Err(ResumeError::ResultKindMismatch)
        );
    }

    #[test]
    fn message_free_continue_answers_only_manual_or_budget_pauses() {
        // Cause/effect graph: C1 the committed reason is Manual, BudgetReached,
        // or an externally answerable wait; C2 delivery is Continue or input.
        // E1 an exact Manual/BudgetReached+Continue passes the shared validator;
        // E2 other Continue pairings and BudgetReached+Input fail closed.
        // Session public admission separately restricts Continue to Manual;
        // the existing budget controller owns admission for BudgetReached.
        //
        // | Rule | Ticket | Result | Effect |
        // |---|---|---|---|
        // | B1 | BudgetReached | Continue | E1 accept |
        // | B2 | BudgetReached | Input | E2 reject |
        // | B3 | ToolPermission | Continue | E2 reject |
        // | B4 | Manual | Continue | E1 accept |
        // | B5 | RateLimit/remote/tool/delegation | Continue | E2 reject |
        // The complete binding table below also crosses every immutable
        // identity, expiry and call mismatch with these result-kind rules.
        let budget_ticket = ticket_for(AwaitTarget::Pause(PauseReason::BudgetReached));
        let continue_command =
            ResumeCommand::from_ticket(&budget_ticket, ResumeResult::Continue, 50);
        assert!(
            validate_resume(&budget_ticket, &continue_command).is_ok(),
            "B1/E1"
        );
        assert_eq!(
            validate_resume(
                &budget_ticket,
                &ResumeCommand::from_ticket(
                    &budget_ticket,
                    ResumeResult::Input("wrong".into()),
                    50,
                ),
            ),
            Err(ResumeError::ResultKindMismatch),
            "B2/E2"
        );
        assert_eq!(
            validate_resume(
                &ticket(),
                &ResumeCommand::from_ticket(&ticket(), ResumeResult::Continue, 50),
            ),
            Err(ResumeError::ResultKindMismatch),
            "B3/E2"
        );
        let manual = ticket_for(AwaitTarget::Pause(PauseReason::Manual));
        assert_eq!(
            validate_resume(
                &manual,
                &ResumeCommand::from_ticket(&manual, ResumeResult::Continue, 50),
            ),
            Ok(()),
            "B4/E1"
        );
        let rate_limit = ticket_for(AwaitTarget::Pause(PauseReason::RateLimit));
        assert_eq!(
            validate_resume(
                &rate_limit,
                &ResumeCommand::from_ticket(&rate_limit, ResumeResult::Continue, 50),
            ),
            Err(ResumeError::ResultKindMismatch),
            "B5/E2"
        );
    }

    #[test]
    fn from_ticket_copies_identity_and_validates() {
        // Built from the ticket + an answer, it validates against that same ticket.
        let cmd = ResumeCommand::from_ticket(&ticket(), ResumeResult::allow(), 50);
        assert_eq!(cmd.correlation_id, "c1");
        assert_eq!(cmd.snapshot_id.0, "snap-1");
        assert_eq!(cmd.result, ResumeResult::allow());
        assert!(validate_resume(&ticket(), &cmd).is_ok());
    }

    #[test]
    fn durable_operation_identity_is_optional_on_old_wires_and_exact_on_new_wires() {
        // Cause/effect graph: C1 legacy serialized command omits operation_id;
        // C2 durable ingress supplies O1; C3 ticket validation reads immutable
        // resume coordinates. Effects: E1 legacy decodes None and remains valid;
        // E2 O1 round-trips byte-for-value; E3 operation identity does not widen
        // ticket authorization. Runtime uses it only to commit the replay receipt.
        //
        // | Rule | operation_id | Effect |
        // |---|---|---|
        // | O1 | omitted | None + valid |
        // | O2 | O1 | exact round-trip + valid |
        let mut legacy = serde_json::to_value(command()).expect("serialize command");
        legacy
            .as_object_mut()
            .expect("command object")
            .remove("operation_id");
        let legacy: ResumeCommand = serde_json::from_value(legacy).expect("legacy command");
        assert_eq!(legacy.operation_id, None, "O1/E1");
        assert!(validate_resume(&ticket(), &legacy).is_ok(), "O1/E1");

        let current = command().with_operation_id("delivery-o1");
        let current: ResumeCommand = serde_json::from_value(
            serde_json::to_value(&current).expect("serialize current command"),
        )
        .expect("deserialize current command");
        assert_eq!(
            current.operation_id.as_deref(),
            Some("delivery-o1"),
            "O2/E2"
        );
        assert!(validate_resume(&ticket(), &current).is_ok(), "O2/E3");
    }

    #[test]
    fn each_mismatch_fails_closed() {
        // Test design — Causes: each immutable ResumeTicket identity axis or its
        // deadline is changed independently. Effects: validation returns the
        // corresponding typed mismatch. Constraints/invariants: no nearby ticket
        // can authorize another Run/Thread/snapshot/catalog/correlation. Decision
        // rule M1-M6: mutate one axis=>its exact error and no accepted resume.
        let cases = [
            (
                ResumeCommand {
                    correlation_id: "x".into(),
                    ..command()
                },
                ResumeError::CorrelationMismatch,
            ),
            (
                ResumeCommand {
                    run_id: RunId("x".into()),
                    ..command()
                },
                ResumeError::RunMismatch,
            ),
            (
                ResumeCommand {
                    thread_id: ThreadId("x".into()),
                    ..command()
                },
                ResumeError::ThreadMismatch,
            ),
            (
                ResumeCommand {
                    snapshot_id: ExecutableAgentSnapshotId("x".into()),
                    ..command()
                },
                ResumeError::SnapshotMismatch,
            ),
            (
                ResumeCommand {
                    catalog_fingerprint: CatalogFingerprint("x".into()),
                    ..command()
                },
                ResumeError::FingerprintMismatch,
            ),
            (
                ResumeCommand {
                    context_messages: Vec::new(),
                    now_ms: 999,
                    ..command()
                },
                ResumeError::Expired,
            ),
        ];
        for (cmd, expected) in cases {
            assert_eq!(validate_resume(&ticket(), &cmd), Err(expected));
        }
    }

    #[test]
    fn no_deadline_never_expires() {
        // Test design — Causes: a ticket deliberately has no deadline and now is
        // u64::MAX. Effects: validation still accepts the otherwise exact command.
        // Constraints/invariants: absence means unbounded, not deadline zero.
        // Decision rule D1: None deadline+exact identity=>not Expired.
        let mut t = ticket();
        t.deadline_ms = None;
        let cmd = ResumeCommand {
            context_messages: Vec::new(),
            now_ms: u64::MAX,
            ..command()
        };
        assert!(validate_resume(&t, &cmd).is_ok());
    }

    #[test]
    fn resume_context_is_backward_compatible_and_system_only() {
        use awaken_agent_contract::agent::content::ContentBlock;
        use awaken_agent_contract::agent::message::{Id as MessageId, Message, Role};

        // Cause/effect graph: C1 context is omitted/System/non-System; C2 ids
        // and content are complete/duplicate. Effects: E1 legacy omission
        // decodes empty; E2 one stable System is accepted; E3 any other role or
        // incomplete/duplicate Message fails before Runtime execution.
        //
        // | Rule | Context | Complete/unique | Effect |
        // |---|---|---|---|
        // | C1 | omitted | - | E1 empty/accept |
        // | C2 | System | yes | E2 accept |
        // | C3 | non-System | yes | E3 role error |
        // | C4 | System | no | E3 message error |
        // Constraints/invariants: compatibility defaults only omission; accepted
        // context is complete, unique, System-role data with stable ids.
        // C1 exercises the empty-context fast path; C2-C4 force the same
        // nonempty validator to accept or return its original typed errors.
        let mut legacy = serde_json::to_value(command()).expect("serialize command");
        legacy
            .as_object_mut()
            .expect("object")
            .remove("context_messages");
        let legacy: ResumeCommand = serde_json::from_value(legacy).expect("C1");
        assert!(legacy.context_messages.is_empty(), "C1/E1");
        assert!(validate_resume(&ticket(), &legacy).is_ok(), "C1/E1");

        let system = Message::new(
            MessageId("system-1".into()),
            Role::System,
            vec![ContentBlock::text("context")],
        );
        let valid = command().with_context_messages(vec![system.clone()]);
        assert!(validate_resume(&ticket(), &valid).is_ok(), "C2/E2");

        let mut wrong_role = system.clone();
        wrong_role.role = Role::User;
        assert_eq!(
            validate_resume(
                &ticket(),
                &command().with_context_messages(vec![wrong_role])
            ),
            Err(ResumeError::InvalidContextRole),
            "C3/E3"
        );
        assert_eq!(
            validate_resume(
                &ticket(),
                &command().with_context_messages(vec![system.clone(), system])
            ),
            Err(ResumeError::InvalidContextMessage),
            "C4/E3"
        );
    }
    // Causes: all nine closed targets x five delivered result variants; every
    // combination of the five immutable identity mismatches; exact/foreign tool
    // call bytes; absent/present deadline and caller time. Effects are the FIRST typed
    // mismatch, Expired, ResultKindMismatch, ToolCallMismatch, or acceptance.
    // R1-R5 identity errors precede R6 expiry; R7 kind precedes R8 call identity.
    // R9 Delegation forwards the typed child answer for the child's own ticket;
    // it never equates the child's call with the parent delegation call.
    // The numeric masks below are an independent decision table, not the
    // production match expression. All fixtures use the existing ticket and
    // from_ticket owners, real Strings/Vecs/Drop, and empty optional context.
    // Call identity has six ASCII bytes; the oracle combines each byte XOR,
    // independently of the production String equality implementation.
    fn check_resume_decision_table(
        target: u8,
        result: u8,
        mismatches: u8,
        call_bytes: [u8; 6],
        deadline: Option<u64>,
        now_ms: u64,
    ) {
        const RESULT_MASKS: [u8; 9] = [12, 2, 12, 30, 16, 16, 17, 16, 1];
        assert!(target < 9 && result < 5 && mismatches < 32);
        assert!(call_bytes.iter().all(|byte| *byte < 128));
        let mut call_difference = 0;
        for (index, byte) in call_bytes.iter().enumerate() {
            call_difference |= byte ^ b"call-1"[index];
        }
        let matching_call = call_difference == 0;
        let target_value = match target {
            0 => tool_target(ToolAwaitReason::Permission),
            1 => tool_target(ToolAwaitReason::ClientExecution),
            2 => tool_target(ToolAwaitReason::ScheduledAction),
            3 => tool_target(ToolAwaitReason::Delegation),
            4 | 5 => AwaitTarget::RemoteInput {
                reason: if target == 4 {
                    RemoteInputReason::UserInput
                } else {
                    RemoteInputReason::ExternalEvent
                },
                call_id: "remote".into(),
            },
            6 => AwaitTarget::Pause(PauseReason::Manual),
            7 => AwaitTarget::Pause(PauseReason::RateLimit),
            _ => AwaitTarget::Pause(PauseReason::BudgetReached),
        };
        let ticket = ticket_for(target_value).with_deadline(deadline);
        let result_value = match result {
            0 => ResumeResult::Continue,
            1 => ResumeResult::ToolResult(ToolOutput {
                call_id: String::from_utf8(call_bytes.to_vec()).expect("ASCII call fixture"),
                content: Vec::new(),
                is_error: false,
                state: Vec::new(),
            }),
            2 => ResumeResult::allow(),
            3 => ResumeResult::deny(None),
            _ => ResumeResult::Input(String::new()),
        };
        let mut command = ResumeCommand::from_ticket(&ticket, result_value, now_ms);
        if mismatches & 1 != 0 {
            command.correlation_id = "xx".into();
        }
        if mismatches & 2 != 0 {
            command.run_id = RunId("xxxxx".into());
        }
        if mismatches & 4 != 0 {
            command.thread_id = ThreadId("xxxxxxxx".into());
        }
        if mismatches & 8 != 0 {
            command.snapshot_id = ExecutableAgentSnapshotId("xxxxxx".into());
        }
        if mismatches & 16 != 0 {
            command.catalog_fingerprint = CatalogFingerprint("xxxx".into());
        }
        let expected = if mismatches != 0 {
            Err(match mismatches.trailing_zeros() {
                0 => ResumeError::CorrelationMismatch,
                1 => ResumeError::RunMismatch,
                2 => ResumeError::ThreadMismatch,
                3 => ResumeError::SnapshotMismatch,
                _ => ResumeError::FingerprintMismatch,
            })
        } else if deadline.is_some_and(|limit| now_ms >= limit) {
            Err(ResumeError::Expired)
        } else if RESULT_MASKS[usize::from(target)] & (1 << result) == 0 {
            Err(ResumeError::ResultKindMismatch)
        } else if target == 1 && result == 1 && !matching_call {
            Err(ResumeError::ToolCallMismatch)
        } else {
            Ok(())
        };
        assert_eq!(validate_resume(&ticket, &command), expected);
    }

    #[test]
    fn resume_validation_complete_binding_decision_table() {
        // Cartesian R1-R9 rows combine every identity mismatch with 64 call
        // byte-position mismatch masks and the original foreign fixture. Each
        // position can fail alone or together, so length/prefix/suffix-only
        // comparisons cannot pass. The exact call remains a positive witness.
        // Clock rows exercise None, inclusive boundary, immediate expiry and
        // both u64 endpoints; Kani partitions identity, deadline/kind and all
        // 128^6 ASCII calls without claiming their full symbolic cross product.
        let mut call_ids: Vec<[u8; 6]> = (0..64)
            .map(|mask| {
                let mut bytes = *b"call-1";
                for (index, byte) in bytes.iter_mut().enumerate() {
                    *byte ^= ((mask >> index) & 1) as u8;
                }
                bytes
            })
            .collect();
        call_ids.push(*b"other!");
        let clocks = [
            (None, 0),
            (None, u64::MAX),
            (Some(0), 0),
            (Some(0), 1),
            (Some(100), 99),
            (Some(100), 100),
            (Some(100), 101),
            (Some(u64::MAX), u64::MAX),
        ];
        let mut rows = 0;
        for target in 0..9 {
            for result in 0..5 {
                for mismatches in 0..32 {
                    for &call_bytes in &call_ids {
                        for (deadline, now_ms) in clocks {
                            check_resume_decision_table(
                                target, result, mismatches, call_bytes, deadline, now_ms,
                            );
                            rows += 1;
                        }
                    }
                }
            }
        }
        assert_eq!(rows, 748_800);
    }

    #[cfg(kani)]
    /// @obligation tool_result.only_matching_call_is_accepted
    /// @kani profile=resume-validator-empty-object-v1
    #[kani::proof]
    #[kani::unwind(16)]
    fn resume_validator_preserves_complete_binding_decision_table() {
        // The same R1-R9 oracle and production validator serve three disjoint
        // cause/effect partitions; the native Cartesian table owns their full
        // cross product. I1: every target/result and all 32 identity masks at
        // an expired boundary => first immutable mismatch wins, then expiry.
        // I2: exact identities/call with every target/result and absent/live/
        // exact-boundary deadlines => expiry precedes result-kind admission.
        // I3: a ClientExecution or Delegation ToolResult with all six ASCII
        // call bytes => exact client call matches, while Delegation forwards
        // the typed child answer. Optional context remains empty; other
        // identity strings are fixed equal-length exact/foreign fixtures.
        // This proves validation only; ticket acquisition, child dispatch,
        // consumption, commit and SQL/transport remain separate boundaries.
        check_resume_decision_table(
            kani::any::<u8>() % 9,
            kani::any::<u8>() % 5,
            kani::any::<u8>() % 32,
            *b"call-1",
            Some(0),
            0,
        );
        check_resume_decision_table(
            kani::any::<u8>() % 9,
            kani::any::<u8>() % 5,
            0,
            *b"call-1",
            kani::any::<bool>().then_some(50),
            if kani::any::<bool>() { 49 } else { 50 },
        );
        check_resume_decision_table(
            if kani::any::<bool>() { 1 } else { 3 },
            1,
            0,
            kani::any::<[u8; 6]>().map(|byte| byte % 128),
            None,
            0,
        );
    }
}
