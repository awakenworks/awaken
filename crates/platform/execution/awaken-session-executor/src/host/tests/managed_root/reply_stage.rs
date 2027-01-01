//! Staged reply recovery through the original Session Root and Runtime owners.

use super::super::*;
use crate::host::worker_resolver::test_support::{
    deferred_environment, empty_frozen_projection_for_snapshot_at_placement,
};
use awaken_session_contract::SessionRepositoryReads as _;
use awaken_session_execution_contract::SessionAgentCoordination as _;

#[tokio::test]
async fn staged_reply_recovery_retains_then_settles_only_its_original_root_activity() {
    // RS1 fresh reply -> original Root activity transfer + one SQLite input.
    // RS2 lost stage ACK + prefix-only reschedule -> same immutable DTO observes
    // Staged, without another Root CAS, activity or input. RS3 real Runtime
    // ResumeApplied + Dispatch settlement -> only that original activity can be
    // settled by the existing lifecycle owner. RS4 another activity starts ->
    // old exact Applied replay neither reopens A nor closes the newer activity.
    // RS5 A Applied -> genuinely later B reuses corr/call, stages, then loses
    // ACK across another reschedule. The earlier A/different-operation audit
    // must not mask B's complete original stage; B's original version stays fixed.
    // RS6 another independent Root activity advances its current counter while
    // A is only Staged. Recovery compares A's original receipt/retained epoch,
    // and every A/B replay and settlement leaves that other activity intact.
    // The actual Root, audit, Dispatch queue and lifecycle CAS remain separate
    // consistency boundaries; an accepted input is not a completed activity.
    use awaken_agent_contract::agent::awaiting::{AwaitTarget, PauseReason};
    use awaken_agent_contract::thread::commit::coordinator::Coordinator as _;
    use awaken_agent_contract::thread::commit::staged::{RunDisposition, ThreadCommit};
    use awaken_dispatch::DispatchOutcome;

    let roots = ManagedSessionRootFixture::new().await;
    let dispatch = Arc::new(
        awaken_dispatch_store::open_sqlite_dispatch_store_in_memory(system_clock())
            .await
            .unwrap(),
    );
    let host = roots
        .configure(
            crate::SessionExecutorBuilder::ephemeral(Arc::new(MemoryHostModel), "stub")
                .await
                .with_ephemeral_dispatch(dispatch.clone()),
        )
        .build()
        .unwrap();
    let thread = ThreadId("root-staged-reply".into());
    let run = RunId("root-staged-run".into());
    let activation = test_activation(&thread.0, &run.0);
    let projection = empty_frozen_projection_for_snapshot_at_placement(
        "workspace",
        deferred_environment(),
        &activation.snapshot,
        awaken_session_types::SessionRuntimePlacement::Local,
    );
    roots
        .install_projection(&host, &thread.0, projection)
        .await
        .unwrap();
    let id = SessionId::from(thread.0.clone());
    let app = roots.application(&host);
    crate::test_application_bindings::select_coordination(&host, app.coordination()).unwrap();
    let ctx = host.run_assembly.ctx_for(&thread.0, None).await.unwrap();
    let root = roots.repository.get(&id).await.unwrap();
    assert!(root.resources.desired_generation().1.inputs().is_empty());
    // This fixture has no Resource or MCP generation to prepare. The original
    // Control activation validates its exact installed lease and empty claims;
    // the Resource-manifest helper is for an actually prepared nonempty stage.
    awaken_session_execution_contract::SessionRealizationControl::activate_session_realization(
        app.realizations().as_ref(),
        awaken_session_execution_contract::ActivateSessionRealization {
            session_id: id.clone(),
            lease: root.realization.clone().unwrap(),
            prepared_resource_revision: None,
            mcp_receipts: Vec::new(),
        },
    )
    .await
    .unwrap();
    awaken_session_execution_contract::SessionRealizationControl::acknowledge_session_realization(
        app.realizations().as_ref(),
        awaken_session_execution_contract::AcknowledgeSessionRealization {
            session_id: id.clone(),
            lease: root.realization.unwrap(),
            published: Vec::new(),
            drained: Vec::new(),
            continuation: None,
        },
    )
    .await
    .unwrap();
    let commit = host.thread_reads.commit_for_read(&thread.0).await.unwrap();
    commit
        .commit(ThreadCommit::assemble(
            thread.clone(),
            RunDisposition::running(run.clone()),
            true,
            Vec::new(),
            Vec::new(),
            Vec::new(),
        ))
        .await
        .unwrap();
    let (_, original_epoch) = app
        .activities()
        .begin_activity_for_operation(&id, "initial-run")
        .await
        .unwrap();
    let ticket = ResumeTicket::new(
        "root-staged-correlation",
        run.clone(),
        thread.clone(),
        "snapshot",
        "catalog",
        AwaitTarget::Pause(PauseReason::Manual),
    );
    commit
        .commit(ThreadCommit::assemble(
            thread.clone(),
            RunDisposition::awaiting(ticket.clone()),
            true,
            Vec::new(),
            Vec::new(),
            Vec::new(),
        ))
        .await
        .unwrap();
    let version = commit
        .recovery_snapshot(&thread, &run)
        .await
        .unwrap()
        .thread_version;
    dispatch
        .enqueue(
            RunDispatch::new(RunActivation::new(
                run.clone(),
                thread.clone(),
                ctx.config.clone(),
                Vec::new(),
            ))
            .for_session(thread.clone())
            .with_session_activity_epoch(original_epoch),
        )
        .await
        .unwrap();
    let claim = dispatch
        .claim_run(
            &run,
            "root-reply-worker",
            DEFAULT_LEASE_MS,
            &Default::default(),
        )
        .await
        .unwrap()
        .unwrap();
    dispatch
        .settle(&run, claim.lease.epoch(), DispatchOutcome::Awaiting, &[])
        .await
        .unwrap();
    let command = awaken_session_contract::SessionThreadToolReplyCommand {
        session_id: id.clone(),
        tool_request_event_id: Some("root-reply-operation".into()),
        expected_thread_version: Some(version),
        target: awaken_session_contract::SessionThreadTarget::Primary,
        expected_run_id: run.clone(),
        expected_correlation_id: ticket.correlation_id.clone(),
        tool_use_id: String::new(),
        reply: awaken_session_contract::SessionThreadToolReply::Input("answer".into()),
        accompanying_system: None,
    };
    let coordination = app.coordination();
    coordination
        .reply_session_thread_tool(command.clone())
        .await
        .unwrap();
    let staged_root = roots.repository.get(&id).await.unwrap();
    let reply_epoch = staged_root.activity_epoch;
    assert_ne!(reply_epoch, original_epoch, "RS1 activity transferred");
    assert_eq!(
        staged_root.active_activity_epochs,
        std::collections::BTreeSet::from([reply_epoch]),
        "RS1"
    );
    let pending = dispatch.list(&thread).await.unwrap();
    assert_eq!(pending.len(), 1, "RS1");
    let (staged_root, independent_epoch) = app
        .activities()
        .begin_activity_for_operation(&id, "independent-overlapping-activity")
        .await
        .unwrap();
    assert_ne!(
        staged_root.activity_epoch, reply_epoch,
        "RS6 current counter advanced"
    );
    assert_eq!(
        staged_root.active_activity_epochs,
        std::collections::BTreeSet::from([reply_epoch, independent_epoch]),
        "RS6"
    );
    commit
        .commit(ThreadCommit::rescheduled(
            thread.clone(),
            RunDisposition::awaiting(ticket.clone()),
            2,
        ))
        .await
        .unwrap();
    coordination
        .reply_session_thread_tool(command.clone())
        .await
        .unwrap();
    assert_eq!(roots.repository.get(&id).await.unwrap(), staged_root, "RS2");
    assert_eq!(dispatch.list(&thread).await.unwrap(), pending, "RS2");
    let mut conflicting = command.clone();
    conflicting.reply =
        awaken_session_contract::SessionThreadToolReply::Input("changed answer".into());
    assert_eq!(
        coordination
            .reply_session_thread_tool(conflicting)
            .await
            .unwrap_err()
            .kind,
        awaken_runtime_contract::runs::RunErrorKind::Conflict,
        "RS2 changed intent on the same occurrence fails before activity"
    );
    assert_eq!(
        roots.repository.get(&id).await.unwrap(),
        staged_root,
        "RS2 conflict Root unchanged"
    );
    let resumed = dispatch
        .claim_run(
            &run,
            "root-reply-worker",
            DEFAULT_LEASE_MS,
            &Default::default(),
        )
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        resumed.request.session_activity_epoch,
        Some(reply_epoch),
        "RS3"
    );
    commit
        .commit(ThreadCommit::assemble(
            thread.clone(),
            RunDisposition::running(run.clone()),
            true,
            Vec::new(),
            Vec::new(),
            vec![
                awaken_agent_contract::audit::run_event::RunEvent::ResumeApplied {
                    correlation_id: ticket.correlation_id.clone(),
                    operation_id: command.delivery_operation_id(),
                }
                .into(),
            ],
        ))
        .await
        .unwrap();
    commit
        .commit(ThreadCommit::assemble(
            thread.clone(),
            RunDisposition::awaiting(ticket.clone()),
            true,
            Vec::new(),
            Vec::new(),
            Vec::new(),
        ))
        .await
        .unwrap();
    let mut later = command.clone();
    later.tool_request_event_id = Some("later-reply-operation".into());
    later.expected_thread_version = Some(
        commit
            .recovery_snapshot(&thread, &run)
            .await
            .unwrap()
            .thread_version,
    );
    assert_eq!(
        coordination
            .reply_session_thread_tool(later.clone())
            .await
            .unwrap_err()
            .kind,
        awaken_runtime_contract::runs::RunErrorKind::Unavailable,
        "RS5 retained applied A blocks B until original settlement"
    );
    assert_eq!(
        roots.repository.get(&id).await.unwrap(),
        staged_root,
        "RS5 no premature B activity"
    );
    dispatch
        .settle(
            &run,
            resumed.lease.epoch(),
            DispatchOutcome::Awaiting,
            &[command.delivery_operation_id()],
        )
        .await
        .unwrap();
    let snapshot = commit.recovery_snapshot(&thread, &run).await.unwrap();
    let observation =
        awaken_session_contract::SessionRuntimeIntervalObservation::from_committed_boundary(
            reply_epoch,
            &thread,
            &run,
            &RunState::Awaiting,
            &snapshot,
        )
        .unwrap()
        .expect("RS3 actual committed next Await boundary after consuming A");
    let settled = app
        .lifecycle()
        .settle_activity_observed(&id, reply_epoch, Some(observation), Some(&snapshot))
        .await
        .unwrap();
    assert_eq!(
        settled.active_activity_epochs,
        std::collections::BTreeSet::from([independent_epoch]),
        "RS3/RS6 only A completed; unrelated activity remains"
    );
    assert!(
        dispatch.list(&thread).await.unwrap().is_empty(),
        "RS3 original input consumed"
    );
    coordination
        .reply_session_thread_tool(later.clone())
        .await
        .unwrap();
    let staged_later = roots.repository.get(&id).await.unwrap();
    let later_epoch = staged_later.activity_epoch;
    assert_ne!(
        later_epoch, reply_epoch,
        "RS5 later occurrence has its original activity"
    );
    commit
        .commit(ThreadCommit::rescheduled(
            thread.clone(),
            RunDisposition::awaiting(ticket.clone()),
            3,
        ))
        .await
        .unwrap();
    coordination
        .reply_session_thread_tool(later.clone())
        .await
        .expect("RS5 old A audit cannot hide B's original stage after response loss");
    assert_eq!(
        roots.repository.get(&id).await.unwrap(),
        staged_later,
        "RS5 no second activity"
    );
    let later_claim = dispatch
        .claim_run(
            &run,
            "root-reply-worker",
            DEFAULT_LEASE_MS,
            &Default::default(),
        )
        .await
        .unwrap()
        .unwrap();
    assert_eq!(later_claim.pending.len(), 1, "RS5 B delivered once");
    commit
        .commit(ThreadCommit::assemble(
            thread.clone(),
            RunDisposition::ended(run.clone(), EndCause::NaturalEnd),
            true,
            Vec::new(),
            Vec::new(),
            vec![
                awaken_agent_contract::audit::run_event::RunEvent::ResumeApplied {
                    correlation_id: ticket.correlation_id.clone(),
                    operation_id: later.delivery_operation_id(),
                }
                .into(),
            ],
        ))
        .await
        .unwrap();
    dispatch
        .settle(
            &run,
            later_claim.lease.epoch(),
            DispatchOutcome::Done,
            &[later.delivery_operation_id()],
        )
        .await
        .unwrap();
    let snapshot = commit.recovery_snapshot(&thread, &run).await.unwrap();
    let observation =
        awaken_session_contract::SessionRuntimeIntervalObservation::from_committed_boundary(
            later_epoch,
            &thread,
            &run,
            &RunState::Ended(EndCause::NaturalEnd),
            &snapshot,
        )
        .unwrap()
        .unwrap();
    let settled = app
        .lifecycle()
        .settle_activity_observed(&id, later_epoch, Some(observation), Some(&snapshot))
        .await
        .unwrap();
    assert_eq!(
        settled.active_activity_epochs,
        std::collections::BTreeSet::from([independent_epoch]),
        "RS5/RS6 only B completed; unrelated activity remains"
    );
    coordination
        .reply_session_thread_tool(command.clone())
        .await
        .unwrap();
    coordination
        .reply_session_thread_tool(later.clone())
        .await
        .unwrap();
    assert_eq!(
        roots.repository.get(&id).await.unwrap(),
        settled,
        "RS6 old applied replays never close independent activity"
    );
    let closed = app
        .lifecycle()
        .settle_activity_observed(&id, independent_epoch, None, None)
        .await
        .unwrap();
    assert!(
        closed.active_activity_epochs.is_empty(),
        "RS6 only original lifecycle explicitly closes it"
    );
    let (newer, newer_epoch) = app
        .activities()
        .begin_activity_for_operation(&id, "newer-activity")
        .await
        .unwrap();
    assert_ne!(newer_epoch, reply_epoch, "RS4");
    coordination
        .reply_session_thread_tool(command)
        .await
        .unwrap();
    coordination.reply_session_thread_tool(later).await.unwrap();
    assert_eq!(
        roots.repository.get(&id).await.unwrap(),
        newer,
        "RS4 no root write"
    );
    assert_eq!(
        newer.active_activity_epochs,
        std::collections::BTreeSet::from([newer_epoch]),
        "RS4 newer activity retained"
    );
    assert!(
        dispatch.list(&thread).await.unwrap().is_empty(),
        "RS4 no re-stage"
    );
}
