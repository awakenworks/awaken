//! Current request identity through the original permission wire and commit.
use super::permission_narrowing::FixedPolicy;
use super::permission_source::{PermissionPresentation, PermissionSource};
use super::*;
use awaken_agent_contract::thread::commit::staged::ResumeCommit;
use awaken_agent_contract::thread::read::recovery::RunRecoverySource;

fn source() -> Arc<PermissionSource> {
    Arc::new(PermissionSource {
        presentation: PermissionPresentation::RawOnly,
        omit_notifications: true,
        changed: false,
        settling_sibling: false,
        tool_name: "bash",
        opens: AtomicUsize::new(0),
        permission_replies: Default::default(),
        resumed_prompts: Default::default(),
        permission_events: Arc::new(tokio::sync::Notify::new()),
    })
}

fn executor(source: Arc<PermissionSource>) -> AcpRunExecutor {
    AcpRunExecutor::new(source).with_permission_policy(Arc::new(FixedPolicy(
        ToolPermissionVerdict::RequireConfirmation {
            correlation_id: "reused-correlation".into(),
        },
    )))
}

#[tokio::test]
async fn later_await_after_applied_completed_call_has_a_new_source_without_cli_notifications() {
    // Cause/effect table: S1 actual request A has no preceding CLI ToolCall
    // notification -> original answer_request ProjectCall creates source A;
    // S2 canonical begin_running records Applied(A), then original commit
    // accepts A's ToolResult/Running; S3 B reuses Run/call/correlation/raw input
    // with no CLI notification -> actual ProjectCall must create source B.
    // Effects: B's query cannot name A's Message/result; old facts are immutable.
    // Same-prefix reread of A remains the same source/occurrence (S4). This is
    // controlled ACP/Memory commit evidence, not a physical tool/provider run.
    let store = Arc::new(awaken_store_inmem::MemoryCommitCoordinator::new(
        awaken_time::system_clock(),
    ));
    let context = RuntimeRunContext::new()
        .with_commit(store.clone())
        .with_reader(store.clone());
    let original = activation();
    assert_eq!(
        executor(source())
            .execute(original.clone(), context.clone())
            .await
            .unwrap(),
        RunState::Awaiting
    );
    let ticket_a = store.resume_ticket(&original.run_id).unwrap();
    let prefix_a = store
        .recovery_snapshot(&original.thread_id, &original.run_id)
        .await
        .unwrap();
    let current_a =
        awaken_tool_contract::tool_batch::current_run_request(&prefix_a, &original.run_id, true)
            .unwrap()
            .unwrap();
    assert_eq!(
        awaken_tool_contract::tool_batch::current_run_request(&prefix_a, &original.run_id, true)
            .unwrap()
            .unwrap(),
        current_a,
        "S4 pure reread"
    );
    crate::commit::begin_running(
        &context,
        &original,
        Some(&ResumeCommit::new(Some("applied-A".into()), &ticket_a)),
    )
    .await
    .unwrap();
    crate::commit::commit(
        &context,
        vec![],
        None,
        &original.thread_id,
        RunDisposition::running(original.run_id.clone()),
        vec![Message::new(
            acp_tool_message_id(&original.run_id, "completed-A", 900),
            Role::Tool,
            vec![ContentBlock::tool_result_with_error(
                ticket_a.call_id().unwrap(),
                vec![ContentBlock::text("A completed")],
                false,
            )],
        )],
        vec![],
        None,
    )
    .await
    .unwrap();
    let completed = store
        .recovery_snapshot(&original.thread_id, &original.run_id)
        .await
        .unwrap();
    assert!(
        completed
            .applied_resume_operation(&original.run_id, &ticket_a.correlation_id, "applied-A")
            .unwrap()
            .is_some(),
        "S2 actual canonical receipt"
    );
    let before = store.committed_messages(&original.thread_id);
    let mut next = original.clone();
    next.input.clear();
    assert_eq!(
        executor(source()).execute(next, context).await.unwrap(),
        RunState::Awaiting
    );
    let ticket_b = store.resume_ticket(&original.run_id).unwrap();
    assert_eq!(ticket_b.call_id(), ticket_a.call_id());
    assert_eq!(ticket_b.correlation_id, ticket_a.correlation_id);
    assert_eq!(ticket_b.pending_tool(), ticket_a.pending_tool());
    let prefix_b = store
        .recovery_snapshot(&original.thread_id, &original.run_id)
        .await
        .unwrap();
    let current_b =
        awaken_tool_contract::tool_batch::current_run_request(&prefix_b, &original.run_id, true)
            .unwrap()
            .unwrap();
    assert_ne!(
        current_b.source_message_id, current_a.source_message_id,
        "S3 actual new request source"
    );
    assert_ne!(
        current_b.awaiting_cursor, current_a.awaiting_cursor,
        "S3 original occurrence changed"
    );
    assert_eq!(
        current_b.source_message_id.as_ref(),
        ticket_b.tool_review_source()
    );
    assert_eq!(
        &store.committed_messages(&original.thread_id)[..before.len()],
        before.as_slice(),
        "A and its result are never rewritten as B"
    );
}
