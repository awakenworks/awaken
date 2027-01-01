//! The production-selected PostgreSQL writer and real Dispatch transitions.

use super::*;
use awaken_agent_contract::agent::message::{Id as MessageId, Role};
use awaken_agent_contract::agent::run::EndCause;
use awaken_agent_contract::thread::commit::RunDisposition;
use awaken_agent_contract::thread::commit::operation::{
    CommitOperation, CommitOperationId, commit_payload_hash,
};
use awaken_agent_contract::thread::commit::staged::ThreadCommit;
use awaken_agent_contract::thread::read::lifecycle::RunLifecycleEventKind;
use awaken_agent_contract::thread::read::transcript::TranscriptView;
use awaken_dispatch_contract::{
    ClaimedCommitCommand, DispatchClaims, DispatchCommitAuthority, DispatchEnqueue,
    DispatchExecution, DispatchSettlement, RunDispatch, SettleOutcome,
};
use awaken_dispatch_erasure::DispatchBinding;
use awaken_runtime_contract::runs::RunErrorKind;
use awaken_worker_contract::RunClaim;
use sqlx::PgPool;
use sqlx::postgres::PgPoolOptions;
use std::time::Duration;

// Keep the original pool cases when main relocates this enclosing module.
#[path = "../../runtime_authority_claimed_pool_tests.rs"]
mod pool_tests;

async fn fixture() -> Option<(String, Arc<DurableRuntimeAuthority>, PgPool)> {
    let url = awaken_reliability_testkit::postgres_fixture_url()?;
    // A single connection distinguishes one transaction from an outer claim
    // lock that waits for a second checkout from the same process pool.
    let pool = PgPoolOptions::new()
        .max_connections(1)
        .acquire_timeout(Duration::from_secs(5))
        .connect(&url)
        .await
        .unwrap();
    let authority = authority_for_pool(pool.clone()).await;
    Some((url, authority, pool))
}

async fn authority_for_pool(pool: PgPool) -> Arc<DurableRuntimeAuthority> {
    let mut storage = tests::test_storage();
    storage.store = StoreKind::Postgres;
    storage.dispatch_backend = DispatchBackend::Postgres;
    DurableRuntimeAuthority::open_with_postgres_pools(
        &storage,
        SchemaAccess::Migrate,
        Some(pool.clone()),
        Some(
            awaken_sql_storage::postgres_pool_options()
                .max_connections(1)
                .acquire_timeout(Duration::from_secs(5))
                .connect_with(pool.connect_options().as_ref().clone())
                .await
                .unwrap(),
        ),
        awaken_time::system_clock(),
    )
    .await
    .unwrap()
}

async fn initial_claim(authority: &DurableRuntimeAuthority) -> ClaimedCommitCommand {
    claim_dispatch(
        authority,
        RunDispatch::new(awaken_dispatch_testkit::worker_http::activation(
            "atomic-claim",
        )),
    )
    .await
}

#[tokio::test]
async fn selected_postgres_session_replay_keeps_a_child_before_the_parent_receipt_across_takeover()
{
    use awaken_agent_contract::{ExecutionScopeRef, ScopeId};
    use awaken_session_configuration_contract::{SessionBaseline, SessionBaselineInputs};
    use awaken_session_contract::{
        IdempotencyRecord, PersistedSession, SessionActivityAdmissionPlan, SessionAggregate,
        SessionMutationPayload, SessionRepository, SessionRepositoryReads,
    };
    use awaken_session_execution_contract::{
        coordinated_activation_input, coordinated_run_id, coordinated_thread_id,
    };
    use awaken_session_types::SessionId;
    use awaken_tool_contract::tool::{ToolCall, ToolOutput};
    use awaken_tool_contract::tool_batch::{ResourceOriginRef, ToolBatch, ToolExecutionDomain};

    let Some((url, authority, pool)) = fixture().await else {
        return;
    };
    let store = awaken_session_store::PostgresManagedSessionRepository::with_pool(pool.clone())
        .await
        .unwrap();
    let scope = "workspace-replay";
    let session = SessionId::from("session-replay");
    let root = ThreadId(session.to_string());
    let baseline = SessionBaseline::compile(SessionBaselineInputs {
        environment: awaken_session_configuration_contract::EnvironmentSnapshot {
            environment_id: "replay-environment".into(),
            revision: awaken_environment_contract::EnvironmentRevision(1),
            self_hosted: false,
            config_fingerprint: awaken_session_configuration_contract::EnvironmentFingerprint(
                "replay".into(),
            ),
            sandbox: Default::default(),
            sandbox_provisioning: Default::default(),
            idle_retention: Default::default(),
            packages: Default::default(),
            prepared_image: None,
            network: awaken_session_configuration_contract::SessionNetworkPolicy::Unrestricted,
            credential_realization:
                awaken_credential_contract::CredentialRealizationProfile::self_hosted_native(),
        },
        runtime_placement: awaken_session_types::SessionRuntimePlacement::Local,
        mcp_authoring: Default::default(),
        agent_id: "agent-parent".into(),
        agent_revision: None,
        model_override: None,
        toolsets: Vec::new(),
        model: "test".into(),
        runtime: None,
        delegate_ids: Vec::new(),
        mounts: Vec::new(),
        env: Vec::new(),
        prompts: Vec::new(),
        transcript_prefix: None,
    });
    let state = PersistedSession::frozen_with_budget(
        session.clone(),
        baseline,
        Default::default(),
        Default::default(),
        None,
        Default::default(),
        Default::default(),
        Default::default(),
    );
    let idempotency = SessionMutationPayload::default_create_idempotency(&state);
    store
        .create(scope, state, idempotency, Vec::new())
        .await
        .unwrap();
    // C1 original Session revision is backfilled before cutover. C2 a child
    // can commit independently of its parent's receipt. C3 a failed child
    // commit and takeover leave both old and new replay cuts exact. The
    // existing Run/Thread fixture checks these effects against compact SQL.
    assert_eq!(
        sqlx::query_scalar::<_, i64>("SELECT managed_session_compact_history($1, 1)")
            .bind(session.as_str())
            .fetch_one(&pool)
            .await
            .unwrap(),
        1
    );
    sqlx::query("SELECT managed_session_enable_compact_storage()")
        .execute(&pool)
        .await
        .unwrap();

    let mut parent = awaken_dispatch_testkit::worker_http::activation("parent");
    parent.thread_id = root.clone();
    let parent_run = parent.run_id.clone();
    let parent = claim_dispatch(
        &authority,
        RunDispatch::new(parent)
            .for_session(root.clone())
            .with_session_activity_epoch(1)
            .with_execution_scope(ExecutionScopeRef(ScopeId::from(scope))),
    )
    .await;
    let mut batch = ToolBatch::for_step(
        parent_run.clone(),
        0,
        [(
            ToolCall {
                call_id: "send".into(),
                tool_id: "send_message".into(),
                arguments: serde_json::json!({"agent_id": "agent-child", "message": "investigate"}),
            },
            Default::default(),
        )],
    )
    .unwrap();
    // C5 exercised tool scope is recovered from the committed execution
    // domain, even though the Session revision predates this commit.
    let tool_domain = ToolExecutionDomain::worker()
        .bind_resource_origin(Some(
            &ResourceOriginRef::new("fixture-sandbox-generation").unwrap(),
        ))
        .unwrap();
    batch
        .mark_executing_in_domain("send", Some(tool_domain))
        .unwrap();
    let operation_id = batch.operation_id("send");
    let child_thread = coordinated_thread_id(&session, &parent_run, &operation_id);
    let child_run = coordinated_run_id(&session, &child_thread, &parent_run, &operation_id);
    let writer = authority.clone().run_commits();
    let parent_commit = writer
        .commit_operation(replay_batch_commit(&parent.claim, &root, 0, 0, &batch))
        .await
        .unwrap();

    let service = crate::session_replay::PostgresSessionReplay::new(pool.clone());
    let before_child = service.capture_for(scope, &session).await.unwrap();
    let before = service
        .load_for(scope, &session, &before_child.id)
        .await
        .unwrap();
    assert_eq!(before.threads.len(), 1);
    assert_eq!(before.messages[0].target_first_commit, None);

    let mut child = awaken_dispatch_testkit::worker_http::activation("child");
    child.thread_id = child_thread.clone();
    child.run_id = child_run.clone();
    child.input = coordinated_activation_input(
        session.as_str(),
        &child_thread,
        &child_run,
        &operation_id,
        "investigate".into(),
    );
    child.delegation_origin = Some(awaken_dispatch_execution::coordinated_run_origin(
        session.as_str(),
        &operation_id,
        parent_run.clone(),
        "send".into(),
        "agent-parent".into(),
    ));
    // C4 the new context identifies the exact named receipt. The following
    // failed commit, retry, and successful takeover leave one segment while
    // the same Session context remains in use.
    let mut session_head = SessionAggregate::try_from(store.get(&session).await.unwrap()).unwrap();
    assert_eq!(
        session_head.activity().open(
            Some(2),
            true,
            false,
            1,
            0,
            Some(("child-admission", &child_thread, &child_run))
        ),
        SessionActivityAdmissionPlan::Open(2)
    );
    let mutation = session_head.compile_mutation(
        scope,
        IdempotencyRecord {
            key: "child-admission".into(),
            payload_hash: "same-child-admission".into(),
        },
        Vec::new(),
        1,
    );
    store.commit(scope, mutation).await.unwrap();
    let child = claim_dispatch(
        &authority,
        RunDispatch::new(child)
            .for_session(root.clone())
            .with_session_activity_epoch(2)
            .with_execution_scope(ExecutionScopeRef(ScopeId::from(scope))),
    )
    .await;
    use crate::session_replay::timeline::{run_evidence_at, timeline};
    let page_query = awaken_session_application::replay::TimelineQuery {
        from_ms: None,
        to_ms: None,
        thread_id: None,
        run_id: None,
        operation_id: None,
        source: None,
        limit: 1,
    };
    let queued = timeline(&service, scope, &session, &page_query, None)
        .await
        .unwrap();
    let parent_evidence = run_evidence_at(&service, scope, &session, &parent_run, &queued.snapshot)
        .await
        .unwrap()
        .runtime
        .unwrap();
    assert_eq!(
        parent_evidence.evidence.position,
        i64::try_from(parent_commit.commit_sequence).unwrap()
    );
    assert_eq!(
        parent_evidence.detail["tool_domains"][0]["sandbox_generation"],
        "fixture-sandbox-generation"
    );
    let child_evidence = run_evidence_at(&service, scope, &session, &child_run, &queued.snapshot)
        .await
        .unwrap();
    assert!(child_evidence.admission.is_some());
    assert!(child_evidence.activation.is_none());
    assert!(child_evidence.runtime.is_none());
    assert!(child_evidence.dispatch.is_some());
    assert_eq!(child_evidence.parent_run_id.as_ref(), Some(&parent_run));
    assert_eq!(child_evidence.messages.len(), 1);

    let mut child = child;
    child.operation.commit.messages.clear();
    child.operation.payload_hash = commit_payload_hash(&child.operation.commit).unwrap();
    sqlx::query("ALTER TABLE runtime_commit_receipt ADD CONSTRAINT reject_child_replay CHECK (false) NOT VALID")
        .execute(&pool).await.unwrap();
    assert!(
        writer
            .commit_operation(child.clone())
            .await
            .unwrap_err()
            .message
            .contains("reject_child_replay")
    );
    let uncommitted = service.capture_for(scope, &session).await.unwrap();
    let uncommitted = service
        .load_for(scope, &session, &uncommitted.id)
        .await
        .unwrap();
    assert_eq!(uncommitted.threads.len(), 1);
    assert_eq!(uncommitted.activations.len(), 1);
    sqlx::query("ALTER TABLE runtime_commit_receipt DROP CONSTRAINT reject_child_replay")
        .execute(&pool)
        .await
        .unwrap();
    let first = writer.commit_operation(child.clone()).await.unwrap();

    let gap = service.capture_for(scope, &session).await.unwrap();
    let frozen = service.load_for(scope, &session, &gap.id).await.unwrap();
    assert_eq!(frozen.threads.len(), 2);
    assert_eq!(frozen.messages.len(), 1);
    assert_eq!(
        frozen.messages[0].target_first_commit,
        Some(first.commit_sequence)
    );
    assert_eq!(frozen.messages[0].target_input_commit, None);
    assert!(matches!(
        frozen.messages[0].source,
        awaken_session_application::replay::ReplayAgentMessageSource::Send {
            receipt_at: None,
            ..
        }
    ));

    let dispatch = authority.dispatch_store();
    assert_eq!(
        dispatch.relinquish_claim(&child.claim).await.unwrap(),
        SettleOutcome::Applied
    );
    let successor = dispatch
        .claim("replay-successor", 60_000, &Default::default())
        .await
        .unwrap()
        .unwrap();
    let successor = RunClaim::from(&successor.lease);
    assert_eq!(
        writer
            .commit_operation(child.clone())
            .await
            .unwrap_err()
            .code,
        awaken_dispatch_contract::COMMIT_FENCED
    );
    let duplicate = writer
        .commit_operation(ClaimedCommitCommand {
            claim: successor.clone(),
            operation: child.operation,
        })
        .await
        .unwrap();
    assert!(duplicate.duplicate);
    assert_eq!(duplicate.commit_sequence, first.commit_sequence);

    // A terminal child keeps the original activation after Dispatch deletes
    // the active row. Its input and the root report use distinct commits.
    let mut child_input = coordinated_activation_input(
        session.as_str(),
        &child_thread,
        &child_run,
        &operation_id,
        "investigate".into(),
    );
    child_input.push(Message::text(
        MessageId::assistant(&child_run, 1),
        Role::Assistant,
        "done",
    ));
    let child_terminal = writer
        .commit_operation(replay_terminal_commit(
            &successor,
            &child_thread,
            1,
            1,
            child_input,
        ))
        .await
        .unwrap();
    assert_eq!(
        dispatch
            .settle(
                &child_run,
                successor.epoch,
                awaken_dispatch_contract::DispatchOutcome::Done,
                &[]
            )
            .await
            .unwrap(),
        SettleOutcome::Applied
    );
    use awaken_dispatch_contract::{SessionRunAdmissionObservation, SessionRunAdmissionReads};
    let SessionRunAdmissionObservation::Completed { completion, .. } = dispatch
        .observe_session_run_admission(&child_run)
        .await
        .unwrap()
    else {
        panic!("settled child retains completion evidence")
    };
    // A3: the original parent remains live while the child is terminal. Its
    // real guard fills this fixture's authority cap=1; the existing read cap=1
    // must still return the actual child archive within the original 5s bound.
    // This parent fence is occupancy evidence, not permission for a child read.
    let parent_guard = dispatch
        .lock_commit_epoch(&parent.claim)
        .await
        .unwrap()
        .expect("A3 original parent claim remains current");
    assert!(
        parent_guard.is_live_at(awaken_time::WallClockExt::now_ms(authority.clock.as_ref())),
        "A3 original parent lease remains live"
    );
    assert_eq!(
        pool.num_idle(),
        0,
        "A3 original authority allocation is occupied"
    );
    let activation = tokio::time::timeout(
        Duration::from_secs(5),
        authority.archived_run_activation(session.as_str(), &child_thread, &child_run),
    )
    .await
    .expect("A3 archive uses the existing dependency-read allocation")
    .unwrap()
    .unwrap();
    assert_eq!(
        completion.request_fingerprint,
        Some(activation.admission_fingerprint)
    );
    parent_guard.release().await.unwrap();
    let after_child = service.capture_for(scope, &session).await.unwrap();
    let before_receipt = service
        .load_for(scope, &session, &after_child.id)
        .await
        .unwrap();
    assert!(matches!(
        before_receipt.messages[0].source,
        awaken_session_application::replay::ReplayAgentMessageSource::Send {
            receipt_at: None,
            ..
        }
    ));
    assert_eq!(
        before_receipt.messages[0].target_input_commit,
        Some(child_terminal.commit_sequence)
    );

    let diagnostic_before = timeline(&service, scope, &session, &page_query, None)
        .await
        .unwrap();
    let old_child = run_evidence_at(
        &service,
        scope,
        &session,
        &child_run,
        &diagnostic_before.snapshot,
    )
    .await
    .unwrap();
    assert!(old_child.runtime.is_some());
    let context = &old_child.runtime.as_ref().unwrap().detail["session_execution"];
    assert_eq!(context["activity_epoch"], 2);
    assert_eq!(context["admitted_session_revision"], 2);
    assert_eq!(context["from_commit"], first.commit_sequence);
    let segment_count: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM runtime_session_execution_segment WHERE scope_id = $1 AND session_id = $2 AND run_id = $3",
    )
    .bind(scope)
    .bind(session.as_str())
    .bind(&child_run.0)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(segment_count, 1);
    assert!(old_child.activation.is_some());
    assert_eq!(old_child.messages, before_receipt.messages);

    let receipt = serde_json::to_string(&awaken_ext_builtin_tools::AgentMessageReceipt {
        accepted: true,
        session_thread_id: child_thread.0.clone(),
    })
    .unwrap();
    batch.complete(ToolOutput::ok("send", receipt)).unwrap();
    let parent_receipt = writer
        .commit_operation(replay_batch_commit(&parent.claim, &root, 1, 1, &batch))
        .await
        .unwrap();
    let after_receipt = service.capture_for(scope, &session).await.unwrap();
    let reopened =
        crate::session_replay::PostgresSessionReplay::new(PgPool::connect(&url).await.unwrap());
    let mut diagnostic_page = diagnostic_before.clone();
    let mut seen = std::collections::BTreeSet::new();
    loop {
        assert_eq!(diagnostic_page.snapshot, diagnostic_before.snapshot);
        for row in &diagnostic_page.entries {
            assert!(seen.insert((format!("{:?}", row.evidence.source), row.evidence.position)));
            assert!(
                !(row.evidence.source
                    == awaken_session_application::replay::EvidenceSource::Runtime
                    && row.evidence.position
                        == i64::try_from(parent_receipt.commit_sequence).unwrap())
            );
        }
        let Some(cursor) = diagnostic_page.next_cursor else {
            break;
        };
        diagnostic_page = timeline(&reopened, scope, &session, &page_query, Some(&cursor))
            .await
            .unwrap();
    }
    assert!(seen.len() > 3);
    assert_eq!(
        run_evidence_at(
            &reopened,
            scope,
            &session,
            &child_run,
            &diagnostic_before.snapshot
        )
        .await
        .unwrap(),
        old_child,
    );
    let diagnostic_after = timeline(&reopened, scope, &session, &page_query, None)
        .await
        .unwrap();
    let new_child = run_evidence_at(
        &reopened,
        scope,
        &session,
        &child_run,
        &diagnostic_after.snapshot,
    )
    .await
    .unwrap();
    assert!(matches!(
        new_child.messages[0].source,
        awaken_session_application::replay::ReplayAgentMessageSource::Send { receipt_at: Some(sequence), .. }
            if sequence == parent_receipt.commit_sequence
    ));
    assert!(matches!(
        run_evidence_at(
            &reopened,
            "foreign",
            &session,
            &child_run,
            &diagnostic_after.snapshot
        )
        .await,
        Err(awaken_session_application::replay::SessionReplayError::NotFound)
    ));
    let latest = reopened
        .load_for(scope, &session, &after_receipt.id)
        .await
        .unwrap();
    assert_eq!(latest.messages.len(), 1);
    assert!(
        matches!(latest.messages[0].source, awaken_session_application::replay::ReplayAgentMessageSource::Send { receipt_at: Some(sequence), .. } if sequence == parent_receipt.commit_sequence)
    );
    assert_eq!(latest.activations.len(), 2);

    writer
        .commit_operation(replay_terminal_commit(
            &parent.claim,
            &root,
            2,
            2,
            Vec::new(),
        ))
        .await
        .unwrap();
    assert_eq!(
        dispatch
            .settle(
                &parent_run,
                parent.claim.epoch,
                awaken_dispatch_contract::DispatchOutcome::Done,
                &[]
            )
            .await
            .unwrap(),
        SettleOutcome::Applied
    );
    let mut report = awaken_dispatch_testkit::worker_http::activation("report");
    report.thread_id = root.clone();
    report.run_id = awaken_session_execution_contract::agent_report_run_id(&session, &child_run);
    let report_input = Message::text(
        MessageId::agent_thread_report(&child_run),
        Role::User,
        format!(
            "Message from agent child (thread {}):\ndone",
            child_thread.0
        ),
    );
    report.input = vec![report_input.clone()];
    let mut report = claim_dispatch(
        &authority,
        RunDispatch::new(report)
            .for_session(root.clone())
            .with_session_activity_epoch(2)
            .with_execution_scope(ExecutionScopeRef(ScopeId::from(scope))),
    )
    .await;
    report.operation.expected_thread_version = 3;
    report.operation.commit.messages.clear();
    report.operation.payload_hash = commit_payload_hash(&report.operation.commit).unwrap();
    let report_started = writer.commit_operation(report.clone()).await.unwrap();
    let before_report_input = timeline(&service, scope, &session, &page_query, None)
        .await
        .unwrap();
    let parent_evidence = run_evidence_at(
        &service,
        scope,
        &session,
        &parent_run,
        &before_report_input.snapshot,
    )
    .await
    .unwrap();
    assert_eq!(parent_evidence.messages.len(), 2);
    assert_eq!(
        parent_evidence.messages[1].target_first_commit,
        Some(report_started.commit_sequence)
    );
    assert_eq!(parent_evidence.messages[1].target_input_commit, None);
    let report_commit = writer
        .commit_operation(replay_terminal_commit(
            &report.claim,
            &root,
            1,
            4,
            vec![report_input],
        ))
        .await
        .unwrap();
    let with_report = service.capture_for(scope, &session).await.unwrap();
    let with_report = service
        .load_for(scope, &session, &with_report.id)
        .await
        .unwrap();
    assert_eq!(with_report.messages.len(), 2);
    assert_eq!(
        with_report.messages[0].target_input_commit,
        Some(child_terminal.commit_sequence)
    );
    assert_eq!(
        with_report.messages[1].target_input_commit,
        Some(report_commit.commit_sequence)
    );
    assert_eq!(with_report.messages[1].source_run, child_run);
    assert_eq!(
        reopened.load_for(scope, &session, &gap.id).await.unwrap(),
        frozen
    );
    assert_eq!(
        reopened
            .load_for(scope, &session, &after_child.id)
            .await
            .unwrap(),
        before_receipt
    );
    assert_eq!(
        reopened
            .load_for(scope, &session, &before_child.id)
            .await
            .unwrap(),
        before
    );
    assert_eq!(
        reopened
            .load_for("foreign", &session, &gap.id)
            .await
            .unwrap_err(),
        awaken_session_application::replay::SessionReplayError::NotFound
    );
}

fn replay_terminal_commit(
    claim: &RunClaim,
    thread: &ThreadId,
    ordinal: u64,
    version: u64,
    messages: Vec<Message>,
) -> ClaimedCommitCommand {
    let commit = ThreadCommit::assemble(
        thread.clone(),
        RunDisposition::ended(claim.run_id.clone(), EndCause::NaturalEnd),
        true,
        messages,
        Vec::new(),
        Vec::new(),
    );
    ClaimedCommitCommand {
        claim: claim.clone(),
        operation: CommitOperation {
            operation_id: CommitOperationId {
                run_id: claim.run_id.clone(),
                ordinal,
            },
            expected_thread_version: version,
            payload_hash: commit_payload_hash(&commit).unwrap(),
            commit,
        },
    }
}

fn replay_batch_commit(
    claim: &RunClaim,
    thread: &ThreadId,
    ordinal: u64,
    version: u64,
    batch: &awaken_tool_contract::tool_batch::ToolBatch,
) -> ClaimedCommitCommand {
    use awaken_agent_contract::agent::state::StateKey as _;
    let commit = ThreadCommit::assemble(
        thread.clone(),
        RunDisposition::running(claim.run_id.clone()),
        ordinal == 0,
        Vec::new(),
        vec![awaken_tool_contract::tool_batch::ActiveToolBatch::write(
            &Some(batch.clone()),
        )],
        Vec::new(),
    );
    ClaimedCommitCommand {
        claim: claim.clone(),
        operation: CommitOperation {
            operation_id: CommitOperationId {
                run_id: claim.run_id.clone(),
                ordinal,
            },
            expected_thread_version: version,
            payload_hash: commit_payload_hash(&commit).unwrap(),
            commit,
        },
    }
}

async fn claim_dispatch(
    authority: &DurableRuntimeAuthority,
    request: RunDispatch,
) -> ClaimedCommitCommand {
    let operation = commit_operation_for(&request);
    let dispatch = authority.dispatch_store();
    dispatch.enqueue(request).await.unwrap();
    let claimed = dispatch
        .claim("previous-worker", 60_000, &Default::default())
        .await
        .unwrap()
        .unwrap();
    ClaimedCommitCommand {
        claim: RunClaim::from(&claimed.lease),
        operation,
    }
}

fn commit_operation_for(request: &RunDispatch) -> CommitOperation {
    let commit = ThreadCommit::assemble(
        request.thread_id().clone(),
        RunDisposition::running(request.run_id().clone()),
        true,
        vec![Message::text(
            MessageId("atomic-message".into()),
            Role::Assistant,
            "committed",
        )],
        vec![StateCommand::set(
            awaken_agent_contract::agent::state::Scope::Run,
            awaken_agent_contract::agent::state::MergePolicy::Disjoint,
            "step",
            serde_json::json!(1),
        )],
        Vec::new(),
    );
    CommitOperation {
        operation_id: CommitOperationId {
            run_id: request.run_id().clone(),
            ordinal: 0,
        },
        expected_thread_version: 0,
        payload_hash: commit_payload_hash(&commit).unwrap(),
        commit,
    }
}

async fn assert_commit_rows(pool: &PgPool, expected: i64) {
    for (table, statement) in [
        ("runtime_commit", "SELECT COUNT(*) FROM runtime_commit"),
        ("runtime_message", "SELECT COUNT(*) FROM runtime_message"),
        (
            "runtime_state_command",
            "SELECT COUNT(*) FROM runtime_state_command",
        ),
        ("runtime_event", "SELECT COUNT(*) FROM runtime_event"),
        (
            "runtime_run_record",
            "SELECT COUNT(*) FROM runtime_run_record",
        ),
        (
            "runtime_thread_version",
            "SELECT COUNT(*) FROM runtime_thread_version",
        ),
        (
            "runtime_commit_receipt",
            "SELECT COUNT(*) FROM runtime_commit_receipt",
        ),
    ] {
        let count: i64 = sqlx::query_scalar(statement).fetch_one(pool).await.unwrap();
        let expected = if table == "runtime_event" {
            expected * 2
        } else {
            expected
        };
        assert_eq!(count, expected, "{table}");
    }
}

#[cfg(test)]
#[tokio::test]
async fn selected_postgres_writer_rolls_back_late_failure_and_replays_on_one_connection() {
    let Some((_, authority, pool)) = fixture().await else {
        return;
    };
    let command = initial_claim(&authority).await;
    let writer = authority.clone().run_commits();

    // This is the last INSERT, after the commit, message, event and Run state.
    sqlx::query("ALTER TABLE runtime_commit_receipt ADD CONSTRAINT reject_receipt CHECK (false)")
        .execute(&pool)
        .await
        .unwrap();
    let error = writer.commit_operation(command.clone()).await.unwrap_err();
    assert!(error.message.contains("reject_receipt"), "{error}");
    assert_commit_rows(&pool, 0).await;
    let thread = &command.operation.commit.thread_id;
    let run = &command.claim.run_id;
    let recovery = authority.shared_recovery_source().unwrap();
    let empty = recovery.recovery_snapshot(thread, run).await.unwrap();
    assert!(empty.messages.is_empty());
    assert_eq!(empty.thread_version, 0);

    sqlx::query("ALTER TABLE runtime_commit_receipt DROP CONSTRAINT reject_receipt")
        .execute(&pool)
        .await
        .unwrap();
    let first = writer.commit_operation(command.clone()).await.unwrap();
    assert_eq!(first.thread_version, 1);
    let replay = writer.commit_operation(command.clone()).await.unwrap();
    assert!(replay.duplicate);
    assert_eq!(replay.commit_sequence, first.commit_sequence);
    assert_eq!(replay.thread_version, first.thread_version);
    let snapshot = recovery.recovery_snapshot(thread, run).await.unwrap();
    assert_eq!(snapshot.messages, command.operation.commit.messages);
    assert_eq!(snapshot.state, command.operation.commit.state);
    let page = authority
        .shared_lifecycle_feed()
        .unwrap()
        .events_after(RunLifecycleCursor(0), 10)
        .await
        .unwrap();
    assert_eq!(page.events.len(), 1);
    // The process-wide reader must not accumulate every Worker's transcript
    // in the synchronous projection reserved for local execution.
    assert_eq!(
        authority.postgres_commit.as_ref().unwrap().commit_count(),
        0
    );
    assert_commit_rows(&pool, 1).await;
}

async fn wait_for_blocker(pool: &PgPool, waiting: i32, blocker: i32) {
    tokio::time::timeout(Duration::from_secs(8), async {
        loop {
            let blocked: bool = sqlx::query_scalar("SELECT $2 = ANY(pg_blocking_pids($1))")
                .bind(waiting)
                .bind(blocker)
                .fetch_one(pool)
                .await
                .unwrap();
            if blocked {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("expected PostgreSQL lock ordering was not observed");
}

#[cfg(test)]
async fn pause_before_receipt(
    reader: &PgPool,
) -> (sqlx::Transaction<'static, sqlx::Postgres>, i32) {
    let mut blocker = reader.begin().await.unwrap();
    let blocker_pid: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
        .fetch_one(&mut *blocker)
        .await
        .unwrap();
    sqlx::query("SELECT pg_advisory_xact_lock($1)")
        .bind(i64::from(blocker_pid))
        .execute(&mut *blocker)
        .await
        .unwrap();
    // blocker_pid is the database-returned integer PID; no request value enters DDL.
    sqlx::query(sqlx::AssertSqlSafe(format!(
        "CREATE FUNCTION pause_receipt() RETURNS trigger LANGUAGE plpgsql AS \
         $$ BEGIN PERFORM pg_advisory_xact_lock({blocker_pid}); RETURN NEW; END $$"
    )))
    .execute(reader)
    .await
    .unwrap();
    sqlx::query(
        "CREATE TRIGGER pause_receipt BEFORE INSERT ON runtime_commit_receipt \
         FOR EACH ROW EXECUTE FUNCTION pause_receipt()",
    )
    .execute(reader)
    .await
    .unwrap();

    (blocker, blocker_pid)
}

#[tokio::test]
async fn selected_postgres_writer_serializes_commit_and_takeover() {
    let Some((url, authority, pool)) = fixture().await else {
        return;
    };
    let reader = PgPoolOptions::new()
        .max_connections(2)
        .connect(&url)
        .await
        .unwrap();
    let contender_pool = PgPoolOptions::new()
        .max_connections(1)
        .connect(&url)
        .await
        .unwrap();
    let contender =
        awaken_dispatch_store::with_existing_postgres_dispatch_pool(contender_pool.clone())
            .await
            .unwrap();
    let writer_pid: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
        .fetch_one(&pool)
        .await
        .unwrap();
    let contender_pid: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
        .fetch_one(&contender_pool)
        .await
        .unwrap();
    let command = initial_claim(&authority).await;
    let old_claim = command.claim.clone();
    let binding = DispatchBinding::coordinator(authority.clone());
    let writer = binding.local_run_commits().unwrap().clone();

    // Pause at the receipt INSERT, after the transaction has written the
    // result. Observe both actual PostgreSQL wait edges before unblocking it.
    let (blocker, blocker_pid) = pause_before_receipt(&reader).await;

    let applying = tokio::spawn({
        let writer = writer.clone();
        let command = command.clone();
        async move { writer.commit_operation(command).await }
    });
    wait_for_blocker(&reader, writer_pid, blocker_pid).await;
    let taking_over = tokio::spawn(async move {
        assert_eq!(
            contender.relinquish_claim(&old_claim).await.unwrap(),
            SettleOutcome::Applied
        );
        contender
            .claim("successor-worker", 60_000, &Default::default())
            .await
            .unwrap()
            .unwrap()
    });
    wait_for_blocker(&reader, contender_pid, writer_pid).await;
    assert_commit_rows(&reader, 0).await;
    blocker.commit().await.unwrap();
    let first = applying.await.unwrap().unwrap();
    let successor = RunClaim::from(&taking_over.await.unwrap().lease);
    assert!(successor.epoch > command.claim.epoch);

    // Once takeover wins, even an exact duplicate from the previous epoch is
    // fenced. The current claim can recover the original receipt.
    let error = writer.commit_operation(command.clone()).await.unwrap_err();
    assert_eq!(error.kind, RunErrorKind::BadRequest);
    assert_eq!(error.message, "run claim is stale");
    assert_eq!(error.code, awaken_dispatch_contract::COMMIT_FENCED);
    let replay = writer
        .commit_operation(ClaimedCommitCommand {
            claim: successor,
            operation: command.operation,
        })
        .await
        .unwrap();
    assert!(replay.duplicate);
    assert_eq!(replay.commit_sequence, first.commit_sequence);
    assert_commit_rows(&reader, 1).await;
}

#[cfg(test)]
#[tokio::test]
async fn selected_postgres_cold_reads_freeze_pages_and_resume_lifecycle_after_takeover() {
    // C1 committed prefix freezes end=2; C2 takeover and exact replay stutter;
    // C3 a later terminal append is outside that cut; C4 its message becomes
    // undecodable. R1 old/cold root pages still return only the frozen range;
    // R2 a full/fresh read that includes the poison must fail (independent
    // negative control); R3 restoring the owned tail exposes it only to a new
    // cut. No execution view is opened or paired writer reconstructed.
    let Some((url, authority, pool)) = fixture().await else {
        return;
    };
    let mut command = initial_claim(&authority).await;
    command.operation.commit.messages.push(Message::text(
        MessageId("second".into()),
        Role::Assistant,
        "frozen second",
    ));
    command.operation.payload_hash = commit_payload_hash(&command.operation.commit).unwrap();
    let thread = command.operation.commit.thread_id.clone();
    let run = command.claim.run_id.clone();
    let writer = authority.clone().run_commits();
    let first = writer.commit_operation(command.clone()).await.unwrap();

    use awaken_agent_contract::thread::read::recovery::LoadedRunRecovery;
    struct RecoveryOnlySink;
    #[async_trait::async_trait]
    impl awaken_agent_contract::stream::sink::Sink for RecoveryOnlySink {
        async fn send(
            &self,
            _: awaken_agent_contract::stream::event::Event,
        ) -> Result<(), awaken_agent_contract::stream::sink::Error> {
            unreachable!("recovery does not publish live progress");
        }
    }
    let persistence = awaken_dispatch_erasure::runtime_persistence_transport(
        authority.clone(),
        Arc::new(RecoveryOnlySink),
        Arc::new(awaken_session_application_contract::OrdinarySessionPersistence),
        Arc::new(awaken_dispatch_testkit::worker_dispatch::UnconfiguredCollaborators),
        awaken_time::system_clock(),
    );
    let LoadedRunRecovery::Full {
        prefix: Some(prefix),
        ..
    } = persistence
        .checkpoints
        .load_recovery(&command.claim, None, None)
        .await
        .unwrap()
    else {
        panic!("PostgreSQL recovery must provide an exact committed prefix");
    };
    let reused = persistence
        .checkpoints
        .load_recovery(&command.claim, None, Some(prefix))
        .await
        .unwrap();
    assert!(matches!(
        reused,
        LoadedRunRecovery::Reuse { reused } if reused.prefix == prefix && reused.run_id == run
    ));

    let mut stale_version = command.clone();
    stale_version.operation.operation_id.ordinal += 1;
    let failure = writer.commit_operation(stale_version).await.unwrap_err();
    assert_eq!(failure.kind, RunErrorKind::Conflict);
    assert_eq!(failure.code, awaken_dispatch_contract::COMMIT_CONFLICT);

    let mut reused_identity = command.clone();
    reused_identity
        .operation
        .commit
        .messages
        .push(Message::text(
            MessageId("changed".into()),
            Role::Assistant,
            "different payload",
        ));
    reused_identity.operation.payload_hash =
        commit_payload_hash(&reused_identity.operation.commit).unwrap();
    let failure = writer.commit_operation(reused_identity).await.unwrap_err();
    assert_eq!(
        failure.code,
        awaken_dispatch_contract::COMMIT_IDENTITY_MISMATCH
    );

    let mut request = TranscriptPageRequest {
        thread_id: thread.clone(),
        view: TranscriptView::RawCommitted,
        snapshot: None,
        start: 0,
        limit: std::num::NonZeroUsize::MIN,
    };
    let page = authority
        .read_transcript_page(&thread.0, &request)
        .await
        .unwrap();
    assert_eq!(page.messages, command.operation.commit.messages[..1]);
    assert_eq!(page.snapshot.end_seq, 2);
    request.start = page.next_start().unwrap();
    request.snapshot = Some(page.snapshot.clone());

    let lifecycle = authority.shared_lifecycle_feed().unwrap();
    let running = lifecycle
        .events_after(RunLifecycleCursor(0), 1)
        .await
        .unwrap();
    assert_eq!(running.events.len(), 1);
    assert_eq!(running.events[0].kind, RunLifecycleEventKind::Running);
    assert_eq!(
        running.events[0].source_commit_cursor,
        first.commit_sequence
    );

    let dispatch = authority.dispatch_store();
    assert_eq!(
        dispatch.relinquish_claim(&command.claim).await.unwrap(),
        SettleOutcome::Applied
    );
    let successor = dispatch
        .claim("replay-successor", 60_000, &Default::default())
        .await
        .unwrap()
        .unwrap();
    let claim = RunClaim::from(&successor.lease);
    assert!(claim.epoch > command.claim.epoch);
    assert!(writer.commit_operation(command.clone()).await.is_err());
    assert!(matches!(
        persistence
            .checkpoints
            .load_recovery(&command.claim, None, Some(prefix))
            .await,
        Err(awaken_dispatch_contract::DispatchError::Conflict(_))
    ));

    command.claim = claim.clone();
    let duplicate = writer.commit_operation(command.clone()).await.unwrap();
    assert!(duplicate.duplicate);
    assert_eq!(duplicate.commit_sequence, first.commit_sequence);
    let empty = lifecycle
        .events_after(running.next_cursor, 1)
        .await
        .unwrap();
    assert!(empty.events.is_empty());
    assert_eq!(empty.next_cursor, running.next_cursor);

    let commit = ThreadCommit::assemble(
        thread,
        RunDisposition::ended(run.clone(), EndCause::NaturalEnd),
        true,
        vec![Message::text(
            MessageId("third".into()),
            Role::Assistant,
            "new tail",
        )],
        Vec::new(),
        Vec::new(),
    );
    let terminal = ClaimedCommitCommand {
        claim,
        operation: CommitOperation {
            operation_id: CommitOperationId::new(run, 1),
            expected_thread_version: first.thread_version,
            payload_hash: commit_payload_hash(&commit).unwrap(),
            commit,
        },
    };
    let applied = writer.commit_operation(terminal).await.unwrap();

    let peer = PostgresCommitCoordinator::connect_existing(&url, 1)
        .await
        .unwrap();
    let frozen = peer.authoritative_transcript_page(&request).await.unwrap();
    assert_eq!(frozen.snapshot, page.snapshot);
    assert_eq!(frozen.messages, command.operation.commit.messages[1..]);
    assert_eq!(frozen.next_start(), None);

    let original_tail: sqlx::types::Json<serde_json::Value> = sqlx::query_scalar(
        "SELECT data FROM runtime_message WHERE thread_id=$1 ORDER BY id DESC LIMIT 1",
    )
    .bind(&request.thread_id.0)
    .fetch_one(&pool)
    .await
    .unwrap();
    let poisoned = sqlx::query(
        "UPDATE runtime_message SET data='null'::jsonb WHERE thread_id=$1 AND id=(SELECT MAX(id) FROM runtime_message WHERE thread_id=$1)",
    ).bind(&request.thread_id.0).execute(&pool).await.unwrap();
    assert_eq!(
        poisoned.rows_affected(),
        1,
        "C4 poison only the owned new tail"
    );
    assert!(
        peer.authoritative_committed_messages(&request.thread_id)
            .await
            .is_err(),
        "R2 poison defeats full decoding"
    );
    let cold = authority_for_pool(pool.clone()).await;
    let cold_frozen = cold
        .read_transcript_page(&request.thread_id.0, &request)
        .await
        .unwrap();
    assert_eq!(
        cold_frozen, frozen,
        "R1 cold SQL page never decodes the later tail"
    );
    assert!(
        cold.postgres_commit
            .as_ref()
            .unwrap()
            .committed_messages(&request.thread_id)
            .is_empty(),
        "R1 root does not hydrate execution history"
    );
    let mut includes_tail = request.clone();
    includes_tail.snapshot = None;
    includes_tail.start = 2;
    assert!(
        cold.read_transcript_page(&request.thread_id.0, &includes_tail)
            .await
            .is_err(),
        "R2 fresh range includes the poisoned tail"
    );
    let restored = sqlx::query(
        "UPDATE runtime_message SET data=$1 WHERE thread_id=$2 AND id=(SELECT MAX(id) FROM runtime_message WHERE thread_id=$2)",
    ).bind(original_tail).bind(&request.thread_id.0).execute(&pool).await.unwrap();
    assert_eq!(
        restored.rows_affected(),
        1,
        "R3 restore only the owned tail"
    );
    request.snapshot = None;
    request.start = 2;
    let latest = peer.authoritative_transcript_page(&request).await.unwrap();
    assert_eq!(latest.snapshot.end_seq, 3);
    assert_eq!(latest.messages[0].text_content(), "new tail");
    request.snapshot = Some(frozen.snapshot);
    request.view = TranscriptView::ContextEffective;
    assert!(peer.authoritative_transcript_page(&request).await.is_err());

    let replay = peer.events_after(running.next_cursor, 1).await.unwrap();
    assert_eq!(replay.events.len(), 1);
    assert_eq!(replay.events[0].kind, RunLifecycleEventKind::Completed);
    assert_eq!(
        replay.events[0].source_commit_cursor,
        applied.commit_sequence
    );
    let end = peer.events_after(replay.next_cursor, 1).await.unwrap();
    assert!(end.events.is_empty());
    assert_eq!(end.next_cursor, replay.next_cursor);
}

#[cfg(test)]
#[tokio::test]
async fn selected_postgres_writer_fences_after_waiting_for_a_new_epoch() {
    let Some((url, authority, pool)) = fixture().await else {
        return;
    };
    let command = initial_claim(&authority).await;
    let writer = authority.clone().run_commits();
    let writer_pid: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
        .fetch_one(&pool)
        .await
        .unwrap();
    let reader = PgPoolOptions::new()
        .max_connections(2)
        .connect(&url)
        .await
        .unwrap();
    let mut takeover = reader.begin().await.unwrap();
    let takeover_pid: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
        .fetch_one(&mut *takeover)
        .await
        .unwrap();
    // Freeze an exact successor's durable row update before it commits, so the
    // old request observes the new epoch only after waiting for that transaction.
    assert_eq!(sqlx::query(
        "UPDATE runtime_dispatch SET lease_epoch = lease_epoch + 1, lease_owner = $1 WHERE run_id = $2"
    ).bind("successor-worker").bind(&command.claim.run_id.0)
        .execute(&mut *takeover).await.unwrap().rows_affected(), 1);
    let applying = tokio::spawn(async move { writer.commit_operation(command).await });
    wait_for_blocker(&reader, writer_pid, takeover_pid).await;
    takeover.commit().await.unwrap();
    let error = applying.await.unwrap().unwrap_err();
    assert_eq!(error.kind, RunErrorKind::BadRequest);
    assert_eq!(error.message, "run claim is stale");
    assert_eq!(error.code, awaken_dispatch_contract::COMMIT_FENCED);
    assert_commit_rows(&reader, 0).await;
}

#[tokio::test]
async fn selected_postgres_writer_rolls_back_when_the_commit_connection_dies() {
    let Some((url, authority, pool)) = fixture().await else {
        return;
    };
    let reader = PgPoolOptions::new()
        .max_connections(2)
        .connect(&url)
        .await
        .unwrap();
    let command = initial_claim(&authority).await;
    let writer = authority.run_commits();
    let writer_pid: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
        .fetch_one(&pool)
        .await
        .unwrap();
    let (blocker, blocker_pid) = pause_before_receipt(&reader).await;
    let applying = tokio::spawn({
        let writer = writer.clone();
        let command = command.clone();
        async move { writer.commit_operation(command).await }
    });
    wait_for_blocker(&reader, writer_pid, blocker_pid).await;

    let terminated: bool = sqlx::query_scalar("SELECT pg_terminate_backend($1)")
        .bind(writer_pid)
        .fetch_one(&reader)
        .await
        .unwrap();
    assert!(terminated);
    assert!(
        tokio::time::timeout(Duration::from_secs(8), applying)
            .await
            .unwrap()
            .unwrap()
            .is_err()
    );
    blocker.commit().await.unwrap();
    assert_commit_rows(&reader, 0).await;
    let applied = writer.commit_operation(command).await.unwrap();
    assert!(!applied.duplicate);
    assert_commit_rows(&reader, 1).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn selected_local_writers_commit_child_history_in_the_parent_session() {
    for kind in [StoreKind::Fs, StoreKind::Sqlite] {
        let root = tempfile::tempdir().unwrap();
        let mut storage = tests::test_storage();
        storage.store = kind;
        storage.storage_dir = Some(root.path().to_path_buf());
        let authority = DurableRuntimeAuthority::open(
            &storage,
            SchemaAccess::Migrate,
            awaken_time::system_clock(),
        )
        .await
        .unwrap();
        let session = ThreadId("parent-session".into());
        let request = RunDispatch::new(awaken_dispatch_testkit::worker_http::activation("child"))
            .for_session(session.clone());
        let command = claim_dispatch(&authority, request).await;
        let thread = &command.operation.commit.thread_id;
        let opened = authority.open_commit(&session.0).await.unwrap();
        let writer = authority.clone().run_commits();

        let mut wrong_thread = command.clone();
        wrong_thread.operation.commit.thread_id = session;
        wrong_thread.operation.payload_hash =
            commit_payload_hash(&wrong_thread.operation.commit).unwrap();
        let error = writer.commit_operation(wrong_thread).await.unwrap_err();
        assert_eq!(error.kind, RunErrorKind::BadRequest);
        assert!(
            error
                .message
                .contains("does not match claimed dispatch thread")
        );

        let receipt = writer.commit_operation(command.clone()).await.unwrap();
        assert_eq!(receipt.thread_version, 1);
        let replay = writer.commit_operation(command.clone()).await.unwrap();
        assert!(replay.duplicate);
        assert_eq!(receipt.commit_sequence, replay.commit_sequence);
        let snapshot = opened
            .recovery_snapshot(thread, &command.claim.run_id)
            .await
            .unwrap();
        assert_eq!(snapshot.messages, command.operation.commit.messages);
        assert_eq!(
            opened
                .events_after(RunLifecycleCursor(0), 10)
                .await
                .unwrap()
                .events
                .len(),
            1
        );
        assert_eq!(snapshot.state, command.operation.commit.state);
        assert!(!authority.durable_thread_exists(&thread.0).await.unwrap());
        assert!(authority.shared_lifecycle_feed().is_none());
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn selected_postgres_process_dependency_reads_keep_the_original_claim_authority() {
    use awaken_agent_contract::thread::commit::coordinator::Coordinator as _;
    use awaken_dispatch_contract::{DispatchClaimOwnership as _, DispatchCommitAuthority as _};
    use awaken_time::WallClockExt as _;
    use sqlx::Executor as _;
    // P1/P2 normal migrate and verify startup share a bounded dependency-read
    // pool. Every authority slot is occupied by an actual CommitEpochGuard,
    // yet Registry roster/exact reads and cold Runtime recovery/projection
    // complete. P3 malformed committed input fails recovery while the original
    // guard still owns its slot; explicit release permits the next exact-claim
    // operation. SELECT-only recovery cannot wait on its own Dispatch row lock.
    let Some(url) = awaken_reliability_testkit::postgres_fixture_url() else {
        return;
    };
    let admin = awaken_reliability_testkit::postgres_fixture_pool(&url).await;
    admin
        .execute("DROP SCHEMA IF EXISTS t_coordinator_dependency_reads CASCADE")
        .await
        .unwrap();
    admin
        .execute("CREATE SCHEMA t_coordinator_dependency_reads")
        .await
        .unwrap();
    let separator = if url.contains('?') { '&' } else { '?' };
    let url = format!("{url}{separator}options=-c%20search_path%3Dt_coordinator_dependency_reads");
    for (capacity, verify) in [(1, false), (2, true)] {
        let mut storage = tests::test_storage();
        storage.store = StoreKind::Postgres;
        storage.dispatch_backend = DispatchBackend::Postgres;
        storage.database_url = Some(url.clone());
        storage.postgres_max_connections = std::num::NonZeroU32::new(capacity).unwrap();
        let clock = awaken_time::system_clock();
        let persistence = if verify {
            crate::coordinator_persistence::open_existing(&storage, clock.clone()).await
        } else {
            crate::coordinator_persistence::open(&storage, clock.clone()).await
        }
        .unwrap();
        let pool = persistence.postgres_pool.as_ref().unwrap();
        let seed = PostgresCommitCoordinator::with_existing_pool(pool.clone())
            .await
            .unwrap();
        let directory = &persistence.worker_directory;
        let registered = directory
            .register(
                awaken_worker_contract::WorkerRegistration {
                    worker_id: format!("pool-worker-{capacity}"),
                    incarnation_id: "boot".into(),
                    manifest: awaken_dispatch_testkit::worker_http::current_dispatch_codec_manifest(
                    ),
                    create_ledger: None,
                },
                clock.now_ms(),
                60_000,
            )
            .await
            .unwrap();
        let dispatch = persistence.runtime_authority.dispatch_store();
        let mut claims = Vec::new();
        let mut threads = Vec::new();
        let mut guards = Vec::new();
        for ordinal in 0..capacity {
            let request = RunDispatch::new(awaken_dispatch_testkit::worker_http::activation(
                &format!("pool-{capacity}-{ordinal}"),
            ));
            let thread = request.thread_id().clone();
            seed.commit(ThreadCommit::assemble(
                thread.clone(),
                RunDisposition::ended(
                    RunId(format!("history-{capacity}-{ordinal}")),
                    EndCause::NaturalEnd,
                ),
                true,
                vec![Message::text(
                    MessageId("pool-message".into()),
                    Role::Assistant,
                    "prefix",
                )],
                Vec::new(),
                Vec::new(),
            ))
            .await
            .unwrap();
            let run = request.run_id().clone();
            dispatch.enqueue(request).await.unwrap();
            let claimed = dispatch
                .claim_run(
                    &run,
                    &registered.snapshot.identity.lease_owner(),
                    60_000,
                    &Default::default(),
                )
                .await
                .unwrap()
                .unwrap();
            claims.push(RunClaim::from(&claimed.lease));
            threads.push(thread);
        }
        for claim in &claims {
            guards.push(dispatch.lock_commit_epoch(claim).await.unwrap().unwrap());
        }
        assert_eq!(
            pool.num_idle(),
            0,
            "P1 every original authority slot is guarded"
        );
        tokio::time::timeout(Duration::from_secs(5), async {
            assert!(
                directory.list().await.unwrap().contains(&registered),
                "P1 roster"
            );
            assert_eq!(
                directory
                    .current(&registered.snapshot.identity.worker_id)
                    .await
                    .unwrap(),
                Some(registered.clone()),
                "P1 current"
            );
            assert_eq!(
                directory
                    .incarnation(&registered.snapshot.identity)
                    .await
                    .unwrap(),
                Some(registered.clone()),
                "P1 exact incarnation"
            );
            for (thread, claim) in threads.iter().zip(&claims) {
                let recovery = persistence
                    .run_recovery
                    .as_ref()
                    .unwrap()
                    .recovery_snapshot(thread, &claim.run_id)
                    .await
                    .unwrap();
                assert_eq!(recovery.messages.len(), 1, "P2 cold prefix truth");
                let view = persistence
                    .runtime_authority
                    .open_commit(&thread.0)
                    .await
                    .unwrap();
                assert_eq!(
                    view.authoritative_committed_messages(thread).await.unwrap(),
                    recovery.messages,
                    "P2 derived projection read"
                );
                assert!(
                    persistence
                        .runtime_authority
                        .durable_thread_exists(&thread.0)
                        .await
                        .unwrap(),
                    "P2 authoritative collision read"
                );
            }
        })
        .await
        .expect("P1/P2 actual row guards cannot block their dependency observations");
        sqlx::query("UPDATE t_coordinator_dependency_reads.runtime_message SET data = 'null'::jsonb WHERE thread_id = $1")
            .bind(&threads[0].0).execute(&admin).await.unwrap();
        assert!(
            persistence
                .run_recovery
                .as_ref()
                .unwrap()
                .recovery_snapshot(&threads[0], &claims[0].run_id)
                .await
                .is_err(),
            "P3 malformed prefix fails closed"
        );
        for guard in guards {
            if verify {
                drop(guard);
            } else {
                guard.release().await.unwrap();
            }
        }
        for claim in &claims {
            assert!(
                tokio::time::timeout(Duration::from_secs(5), dispatch.claim_is_current(claim))
                    .await
                    .expect("P3 original authority slot released")
                    .unwrap()
            );
        }
    }
    admin
        .execute("DROP SCHEMA t_coordinator_dependency_reads CASCADE")
        .await
        .unwrap();
    admin.close().await;
}

#[tokio::test]
async fn selected_postgres_shares_s3_claimed_operation_laws() {
    let Some((_, authority, _)) = fixture().await else {
        return;
    };
    let command = initial_claim(&authority).await;
    let writer = authority.clone().run_commits();
    let recovery = authority.shared_recovery_source().unwrap();
    awaken_store_conformance::claimed_commit::exact_replay_and_rejections(
        writer.as_ref(),
        recovery.as_ref(),
        command,
    )
    .await;
}
#[tokio::test]
async fn selected_postgres_shares_s3_concurrent_operation_laws() {
    let Some((_, authority, _)) = fixture().await else {
        return;
    };
    let command = initial_claim(&authority).await;
    let writer = authority.clone().run_commits();
    let recovery = authority.shared_recovery_source().unwrap();
    awaken_store_conformance::claimed_commit::concurrent_operation_has_one_winner(
        writer.as_ref(),
        recovery.as_ref(),
        command,
    )
    .await;
}

async fn replacement_claim(authority: &DurableRuntimeAuthority, claim: &RunClaim) -> RunClaim {
    let dispatch = authority.dispatch_store();
    assert_eq!(
        dispatch.relinquish_claim(claim).await.unwrap(),
        SettleOutcome::Applied
    );
    RunClaim::from(
        &dispatch
            .claim("store-conformance-successor", 60_000, &Default::default())
            .await
            .unwrap()
            .unwrap()
            .lease,
    )
}

#[tokio::test]
async fn selected_postgres_shares_s3_takeover_laws() {
    let Some((_, authority, _)) = fixture().await else {
        return;
    };
    let stale = initial_claim(&authority).await;
    let mut current = stale.clone();
    current.claim = replacement_claim(&authority, &stale.claim).await;
    awaken_store_conformance::claimed_commit::stale_claim_cannot_publish(
        authority.clone().run_commits().as_ref(),
        authority.shared_recovery_source().unwrap().as_ref(),
        stale,
        current,
    )
    .await;
}

#[tokio::test]
async fn selected_postgres_shares_s3_lost_acknowledgement_laws() {
    let Some((_, authority, _)) = fixture().await else {
        return;
    };
    let command = initial_claim(&authority).await;
    let writer = authority.clone().run_commits();
    let trace = awaken_store_conformance::claimed_commit::lost_acknowledgement_and_takeover(
        writer.as_ref(),
        authority.shared_recovery_source().unwrap().as_ref(),
        command,
        async |command| {
            // Drop the reply after the production SQL transaction commits.
            assert!(!writer.commit_operation(command).await.unwrap().duplicate);
        },
        async |claim| replacement_claim(&authority, claim).await,
    )
    .await;
    awaken_reliability_testkit::write_observation_trace(
        "postgres-claimed-store",
        "claimed-store",
        serde_json::json!([{"rule": "lost-acknowledgement-takeover", "trace": trace}]),
    );
}

#[tokio::test]
async fn selected_postgres_shares_s3_control_checkpoint_preservation_law() {
    let Some((_, authority, _)) = fixture().await else {
        return;
    };
    let command = initial_claim(&authority).await;
    let checkpoint = authority
        .stream_checkpoint(&command.operation.commit.thread_id.0)
        .await
        .unwrap();
    awaken_store_conformance::claimed_commit::control_commit_preserves_interrupted_stream(
        &*authority.clone().run_commits(),
        &*checkpoint,
        command,
    )
    .await;
}

#[tokio::test]
async fn selected_postgres_writer_factory_binds_actual_store_and_rejects_equal_url_foreign_pool() {
    // P1 actual Dispatch plus cloned process pool writer -> accepted, one-slot
    // operation progresses. P2 independently connected equal-URL commit writer
    // -> misconfigured before effects. Equal options/DB content are not source
    // identity. P3 erasure retains that same Dispatch/checkpoint after binding.
    let Some((url, authority, pool)) = fixture().await else {
        return;
    };
    let dispatch = awaken_dispatch_store::PostgresDispatchStore::with_existing_pool(pool.clone())
        .await
        .unwrap();
    let commit = authority.postgres_commit.clone().unwrap();
    assert!(commit.uses_pool(&pool.clone()), "P1 clone identity");
    let writer = postgres_claimed_run_commits(&dispatch, commit.clone()).unwrap();
    let command = initial_claim(&authority).await;
    let receipt = tokio::time::timeout(
        Duration::from_secs(5),
        writer.commit_operation(command.clone()),
    )
    .await
    .unwrap()
    .unwrap();
    assert_eq!(receipt.thread_version, 1, "P1 one-slot progress");

    let foreign_pool = PgPoolOptions::new()
        .max_connections(1)
        .connect(&url)
        .await
        .unwrap();
    assert!(
        !commit.uses_pool(&foreign_pool),
        "P2 same URL is another pool"
    );
    let foreign_commit = Arc::new(
        PostgresCommitCoordinator::with_existing_pool(foreign_pool)
            .await
            .unwrap(),
    );
    assert!(
        matches!(
            postgres_claimed_run_commits(&dispatch, foreign_commit),
            Err(RuntimeAuthorityError::Misconfigured(_))
        ),
        "P2"
    );
    // P2b even the exact cloned connection options and equal capacity/timeout
    // create a distinct pool allocation. Settings equality cannot attest the
    // one process connection/transaction authority.
    let same_options_pool = PgPoolOptions::new()
        .max_connections(1)
        .acquire_timeout(Duration::from_secs(5))
        .connect_with((*pool.connect_options()).clone())
        .await
        .unwrap();
    assert!(
        !commit.uses_pool(&same_options_pool),
        "P2b distinct allocation"
    );
    let same_options_commit = Arc::new(
        PostgresCommitCoordinator::with_existing_pool(same_options_pool)
            .await
            .unwrap(),
    );
    assert!(
        matches!(
            postgres_claimed_run_commits(&dispatch, same_options_commit),
            Err(RuntimeAuthorityError::Misconfigured(_))
        ),
        "P2b identical settings do not grant the source pair"
    );
    let erased = awaken_dispatch_store::erase_postgres_dispatch_store(dispatch);
    assert!(
        erased.stream_checkpoint_source().is_some(),
        "P3 paired checkpoint"
    );
    use awaken_dispatch_contract::SessionRunAdmissionReads as _;
    assert!(
        matches!(
            erased
                .observe_session_run_admission(&command.claim.run_id)
                .await
                .unwrap(),
            awaken_dispatch_contract::SessionRunAdmissionObservation::Live(_)
        ),
        "P3 original dispatch"
    );
    assert_commit_rows(&pool, 1).await;
}

#[tokio::test]
async fn selected_postgres_claimed_recovery_reads_share_the_original_process_connection() {
    use awaken_coordinator_client::HttpDispatchQueue;
    use awaken_dispatch_contract::ClaimedCheckpointTransport as _;
    use awaken_dispatch_http::{
        RegisteredDispatchDependencies, WorkerDispatchService,
        dispatch_transport_router_with_service,
    };
    use awaken_dispatch_testkit::worker_dispatch::worker_dispatch_dependencies;
    use awaken_dispatch_testkit::worker_http::{current_dispatch_codec_manifest, ready_worker};

    // R1 an ordinary exact claim, the real one-slot PostgreSQL Dispatch/commit
    // source and the original authenticated HTTP recovery edge -> prefix zero,
    // without a nested checkout waiting on its own claim guard. R2 the original
    // writer commits once -> concurrent recovery reads preserve exact target,
    // messages/state/version and publish no extra rows. The testkit's current
    // Header-authenticated Worker is not cryptographic or PG Registry evidence;
    // this ordinary Run requires no Session Work, Root CAS or provider effect.
    let Some((_, authority, pool)) = fixture().await else {
        return;
    };
    let (directory, identity) = ready_worker("claimed-recovery-worker").await;
    let request = RunDispatch::new(awaken_dispatch_testkit::worker_http::activation(
        "claimed-recovery",
    ))
    .with_placement(awaken_dispatch::PlacementRequirements::remote_preferred())
    .with_worker_codec_requirements();
    assert!(!request.requires_session_work_authority());
    let operation = commit_operation_for(&request);
    authority.dispatch_store().enqueue(request).await.unwrap();
    let service = Arc::new(WorkerDispatchService::new(RegisteredDispatchDependencies {
        // Construction-only ABI migration: reuse the same original PG query
        // policy and the exact shared store Arc, without cold Thread hydration.
        // Pool/claim/prefix assertions and all five-second budgets are unchanged.
        recovery: Arc::new(LocalCommitAdapter::with_queries(
            authority.postgres_commit.clone().unwrap(),
            PostgresQueries::Ordinary,
        )),
        checkpoint: authority
            .dispatch_store()
            .stream_checkpoint_source()
            .expect("same original PG checkpoint source")
            .store(),
        ..worker_dispatch_dependencies(
            authority.dispatch_store(),
            directory,
            authority.clock.clone(),
        )
    }));
    let router = dispatch_transport_router_with_service(service);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        axum::serve(listener, router).await.unwrap();
    });
    // Keep the original listener's cleanup outside a child assertion task:
    // a failed causal baseline must not leave its owned HTTP service alive.
    let exercise = tokio::spawn(async move {
        let client = HttpDispatchQueue::new(format!("http://{address}"), identity.clone())
            .with_worker_manifest(current_dispatch_codec_manifest());
        let claimed = client
            .claim(&identity.lease_owner(), 60_000, &Default::default())
            .await
            .unwrap()
            .unwrap();
        let claim = RunClaim::from(&claimed.lease);
        let initial = tokio::time::timeout(
            Duration::from_secs(5),
            client.load_recovery_snapshot(&claim, None),
        )
        .await
        .expect("R1 original one-slot claimed recovery must not wait for its own guard")
        .unwrap();
        assert_eq!(initial.thread_id, operation.commit.thread_id, "R1");
        assert_eq!(initial.claimed_run_id, claim.run_id, "R1");
        assert_eq!(initial.thread_version, 0, "R1");
        assert!(initial.messages.is_empty(), "R1");
        assert!(initial.state.is_empty(), "R1");
        assert_commit_rows(&pool, 0).await;
        let command = ClaimedCommitCommand { claim, operation };
        authority
            .clone()
            .run_commits()
            .commit_operation(command.clone())
            .await
            .unwrap();
        let (first, second) = tokio::time::timeout(Duration::from_secs(5), async {
            tokio::try_join!(
                client.load_recovery_snapshot(&command.claim, None),
                client.load_recovery_snapshot(&command.claim, None),
            )
        })
        .await
        .expect("R2 concurrent original claimed reads must progress on one connection")
        .unwrap();
        for snapshot in [first, second] {
            assert_eq!(snapshot.thread_id, command.operation.commit.thread_id, "R2");
            assert_eq!(snapshot.claimed_run_id, command.claim.run_id, "R2");
            assert_eq!(snapshot.thread_version, 1, "R2");
            assert_eq!(snapshot.next_commit_ordinal, 1, "R2");
            assert_eq!(snapshot.messages, command.operation.commit.messages, "R2");
            assert_eq!(snapshot.state, command.operation.commit.state, "R2");
        }
        assert_commit_rows(&pool, 1).await;
    })
    .await;
    server.abort();
    let _ = server.await;
    exercise.unwrap();
}

#[tokio::test]
async fn selected_postgres_checkpoint_source_rejects_closed_foreign_unknown_and_aborted_scopes() {
    use awaken_agent_contract::observation::{Observed, UnknownCause};
    use awaken_agent_contract::stream::checkpoint::StreamCheckpoint;
    use awaken_dispatch_contract::CommitEpochGuard;
    use awaken_dispatch_erasure::CheckpointSource;

    // C1 actual paired PG allocation / equal-URL independent allocation /
    // unknown resource; C2 real guard open / completed / dropped before finish.
    // R1 paired+open completes the original write and exposes it only after
    // release; R2 retained view after completion is Unknown/error, never pool
    // fallback; R3 foreign/unknown selection refuses synchronously before SDK
    // I/O; R4 real write then caller abort rolls back, closes cloned views and
    // lets the original max1 pool progress. All positive work uses real claim
    // guards. The unknown-resource wrapper is only a negative source test: it
    // keeps the original guard held and delegates its exact completion.
    let Some((url, authority, _pool)) = fixture().await else {
        return;
    };
    let command = initial_claim(&authority).await;
    let dispatch = authority.dispatch_store();
    let paired = dispatch.stream_checkpoint_source().unwrap();
    let raw = paired.store();
    let frame = |text: &str| StreamCheckpoint {
        run_id: command.claim.run_id.0.clone(),
        thread_id: command.operation.commit.thread_id.0.clone(),
        model: "checkpoint-source-probe".into(),
        partial_text: text.into(),
        partial_tools: Vec::new(),
        retry_count: 0,
    };

    let guard = dispatch
        .lock_commit_epoch(&command.claim)
        .await
        .unwrap()
        .unwrap();
    let selected = paired.prepare(&guard).unwrap();
    tokio::time::timeout(Duration::from_secs(5), selected.put(frame("committed")))
        .await
        .expect("R1 original max1 write progress")
        .unwrap();
    guard.release().await.unwrap();
    assert_eq!(
        raw.get(&command.claim.run_id.0).await,
        Observed::Present(frame("committed"))
    );
    assert!(
        matches!(
            selected.get(&command.claim.run_id.0).await,
            Observed::Unknown(UnknownCause::Storage(_))
        ),
        "R2 closed read never means absent"
    );
    assert!(
        selected.put(frame("closed")).await.is_err(),
        "R2 cannot reopen closed resource"
    );

    // Same URL is deliberately not the original process pool allocation.
    let foreign_pool = PgPoolOptions::new()
        .max_connections(1)
        .connect(&url)
        .await
        .unwrap();
    let foreign = CheckpointSource::with_preparation(Arc::new(
        awaken_dispatch_store::PostgresStreamCheckpointStore::with_existing_pool(foreign_pool)
            .await
            .unwrap(),
    ));
    let guard = dispatch
        .lock_commit_epoch(&command.claim)
        .await
        .unwrap()
        .unwrap();
    assert!(
        foreign.prepare(&guard).is_err(),
        "R3 equal URL grants no borrowing"
    );
    guard.release().await.unwrap();

    let guard = dispatch
        .lock_commit_epoch(&command.claim)
        .await
        .unwrap()
        .unwrap();
    assert!(guard.permits_settlement());
    let observation = guard.observation().clone();
    let unknown = CommitEpochGuard::new_releasing_with_resource(
        Arc::new(()),
        async move { guard.release().await },
        observation,
    );
    assert!(
        paired.prepare(&unknown).is_err(),
        "R3 unknown is not independent"
    );
    unknown.release().await.unwrap();
    assert_eq!(
        raw.get(&command.claim.run_id.0).await,
        Observed::Present(frame("committed")),
        "R2/R3 no mutation"
    );

    let guard = dispatch
        .lock_commit_epoch(&command.claim)
        .await
        .unwrap()
        .unwrap();
    let aborted = paired.prepare(&guard).unwrap();
    aborted.put(frame("must-rollback")).await.unwrap();
    drop(guard);
    assert!(
        matches!(
            aborted.get(&command.claim.run_id.0).await,
            Observed::Unknown(UnknownCause::Storage(_))
        ),
        "R4 cloned view closes with its owner"
    );
    assert!(
        aborted.delete(&command.claim.run_id.0).await.is_err(),
        "R4 cannot mutate after abort"
    );
    assert_eq!(
        tokio::time::timeout(Duration::from_secs(5), raw.get(&command.claim.run_id.0))
            .await
            .expect("R4 original pool is usable after abort"),
        Observed::Present(frame("committed")),
        "R4 completed inner SQL is not an outer commit acknowledgement",
    );
}

#[tokio::test]
async fn selected_postgres_group_commit_coalesces_concurrent_claims_and_isolates_fenced_peers() {
    let Some((_, authority, pool)) = fixture().await else {
        return;
    };
    let writer = authority.clone().run_commits();

    let mut commands = Vec::with_capacity(16);
    for idx in 0..16_usize {
        let mut command = claim_dispatch(
            &authority,
            RunDispatch::new(awaken_dispatch_testkit::worker_http::activation(&format!(
                "group-commit-{idx:02}"
            ))),
        )
        .await;
        if idx == 5 {
            // Make claim #5 stale so it must be fenced without affecting the 15 healthy peers.
            command.claim.epoch += 99;
        }
        commands.push((idx, command));
    }

    let handles: Vec<_> = commands
        .into_iter()
        .map(|(idx, command)| {
            let writer = writer.clone();
            tokio::spawn(async move { (idx, writer.commit_operation(command).await) })
        })
        .collect();

    let mut committed_sequences = Vec::new();
    for handle in handles {
        let (idx, outcome) = handle.await.expect("join concurrent commit");
        if idx == 5 {
            let err = outcome.expect_err("stale claim must be fenced");
            assert_eq!(err.kind, RunErrorKind::BadRequest);
        } else {
            let receipt = outcome.expect("healthy concurrent claim must succeed");
            assert!(!receipt.duplicate);
            assert_eq!(receipt.thread_version, 1);
            committed_sequences.push(receipt.commit_sequence);
        }
    }

    committed_sequences.sort_unstable();
    let expected: Vec<u64> = (1..=15).collect();
    assert_eq!(
        committed_sequences, expected,
        "15 healthy concurrent commits must occupy exact gap-free dense sequences 1..=15"
    );
    assert_commit_rows(&pool, 15).await;
}

#[tokio::test]
async fn selected_postgres_archive_cache_skips_same_epoch_captures_resume_epoch_and_leaves_zero_orphans_on_delete()
 {
    use awaken_agent_contract::{ExecutionScopeRef, ScopeId};
    use awaken_session_configuration_contract::{SessionBaseline, SessionBaselineInputs};
    use awaken_session_contract::{PersistedSession, SessionMutationPayload, SessionRepository};
    use awaken_session_types::SessionId;

    let Some((_, authority, pool)) = fixture().await else {
        return;
    };
    let store = awaken_session_store::PostgresManagedSessionRepository::with_pool(pool.clone())
        .await
        .unwrap();
    let scope = "workspace-archive-cache";
    let session = SessionId::from("session-archive-cache");
    let thread = ThreadId(session.to_string());
    let baseline = SessionBaseline::compile(SessionBaselineInputs {
        environment: awaken_session_configuration_contract::EnvironmentSnapshot {
            environment_id: "archive-env".into(),
            revision: awaken_environment_contract::EnvironmentRevision(1),
            self_hosted: false,
            config_fingerprint: awaken_session_configuration_contract::EnvironmentFingerprint(
                "archive-fp".into(),
            ),
            sandbox: Default::default(),
            sandbox_provisioning: Default::default(),
            idle_retention: Default::default(),
            packages: Default::default(),
            prepared_image: None,
            network: awaken_session_configuration_contract::SessionNetworkPolicy::Unrestricted,
            credential_realization:
                awaken_credential_contract::CredentialRealizationProfile::self_hosted_native(),
        },
        runtime_placement: awaken_session_types::SessionRuntimePlacement::Local,
        mcp_authoring: Default::default(),
        agent_id: "agent-archive".into(),
        agent_revision: None,
        model_override: None,
        toolsets: Vec::new(),
        model: "test".into(),
        runtime: None,
        delegate_ids: Vec::new(),
        mounts: Vec::new(),
        env: Vec::new(),
        prompts: Vec::new(),
        transcript_prefix: None,
    });
    let state = PersistedSession::frozen_with_budget(
        session.clone(),
        baseline,
        Default::default(),
        Default::default(),
        None,
        Default::default(),
        Default::default(),
        Default::default(),
    );
    let idempotency = SessionMutationPayload::default_create_idempotency(&state);
    store
        .create(scope, state, idempotency, Vec::new())
        .await
        .unwrap();

    let mut activation = awaken_dispatch_testkit::worker_http::activation("archive-run");
    activation.thread_id = thread.clone();
    let run_id = activation.run_id.clone();
    let claimed = claim_dispatch(
        &authority,
        RunDispatch::new(activation)
            .for_session(thread.clone())
            .with_session_activity_epoch(1)
            .with_execution_scope(ExecutionScopeRef(ScopeId::from(scope))),
    )
    .await;
    let writer = authority.clone().run_commits();

    let build_step = |ordinal: u64, version: u64, text: &str| {
        let commit = ThreadCommit::assemble(
            thread.clone(),
            RunDisposition::running(run_id.clone()),
            ordinal == 0,
            vec![Message::text(
                MessageId(format!("msg-{ordinal}")),
                Role::Assistant,
                text,
            )],
            Vec::new(),
            Vec::new(),
        );
        ClaimedCommitCommand {
            claim: claimed.claim.clone(),
            operation: CommitOperation {
                operation_id: CommitOperationId {
                    run_id: run_id.clone(),
                    ordinal,
                },
                expected_thread_version: version,
                payload_hash: commit_payload_hash(&commit).unwrap(),
                commit,
            },
        }
    };

    // M3-1: ordinal 0 writes both activation and initial execution segment.
    writer
        .commit_operation(build_step(0, 0, "step-0"))
        .await
        .unwrap();
    let act_count: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM runtime_run_activation WHERE scope_id = $1 AND session_id = $2",
    )
    .bind(scope)
    .bind(session.as_str())
    .fetch_one(&pool)
    .await
    .unwrap();
    let seg_count: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM runtime_session_execution_segment WHERE scope_id = $1 AND session_id = $2",
    )
    .bind(scope)
    .bind(session.as_str())
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(act_count, 1);
    assert_eq!(seg_count, 1);

    // M3-2: ordinal 1 with identical session context hits archive cache (still 1 segment).
    writer
        .commit_operation(build_step(1, 1, "step-1"))
        .await
        .unwrap();
    let seg_after_hit: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM runtime_session_execution_segment WHERE scope_id = $1 AND session_id = $2",
    )
    .bind(scope)
    .bind(session.as_str())
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(seg_after_hit, 1);

    // M3-3: Session resume bumps session_activity_epoch from 1 -> 2 -> cache MISS -> 2nd segment.
    sqlx::query(
        "UPDATE runtime_dispatch \
         SET request = jsonb_set(request, '{session_activity_epoch}', '2'::jsonb) \
         WHERE run_id = $1",
    )
    .bind(&run_id.0)
    .execute(&pool)
    .await
    .unwrap();
    writer
        .commit_operation(build_step(2, 2, "step-2-resumed"))
        .await
        .unwrap();
    let seg_after_resume: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM runtime_session_execution_segment WHERE scope_id = $1 AND session_id = $2",
    )
    .bind(scope)
    .bind(session.as_str())
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(
        seg_after_resume, 2,
        "activity_epoch change must miss archive cache and record new execution segment"
    );

    // M3-4: Delete session and its archives, then commit ordinal 3 (same context -> cache HIT)
    // -> must leave ZERO orphan archive rows.
    sqlx::query(
        "DELETE FROM runtime_session_execution_segment WHERE scope_id = $1 AND session_id = $2",
    )
    .bind(scope)
    .bind(session.as_str())
    .execute(&pool)
    .await
    .unwrap();
    sqlx::query("DELETE FROM runtime_run_activation WHERE scope_id = $1 AND session_id = $2")
        .bind(scope)
        .bind(session.as_str())
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query("DELETE FROM managed_session WHERE scope_id = $1 AND session_id = $2")
        .bind(scope)
        .bind(session.as_str())
        .execute(&pool)
        .await
        .unwrap();

    writer
        .commit_operation(build_step(3, 3, "step-3-post-delete-hit"))
        .await
        .unwrap();
    let seg_post_delete_hit: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM runtime_session_execution_segment WHERE scope_id = $1 AND session_id = $2",
    )
    .bind(scope)
    .bind(session.as_str())
    .fetch_one(&pool)
    .await
    .unwrap();
    let act_post_delete_hit: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM runtime_run_activation WHERE scope_id = $1 AND session_id = $2",
    )
    .bind(scope)
    .bind(session.as_str())
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(
        seg_post_delete_hit, 0,
        "cache hit after delete must write zero orphans"
    );
    assert_eq!(
        act_post_delete_hit, 0,
        "cache hit after delete must write zero orphans"
    );

    // M3-5: Change epoch again after delete (cache MISS) -> lock_session_and_activity_revision
    // observes missing session and writes ZERO orphans.
    sqlx::query(
        "UPDATE runtime_dispatch \
         SET request = jsonb_set(request, '{session_activity_epoch}', '3'::jsonb) \
         WHERE run_id = $1",
    )
    .bind(&run_id.0)
    .execute(&pool)
    .await
    .unwrap();
    writer
        .commit_operation(build_step(4, 4, "step-4-post-delete-miss"))
        .await
        .unwrap();
    let seg_post_delete_miss: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM runtime_session_execution_segment WHERE scope_id = $1 AND session_id = $2",
    )
    .bind(scope)
    .bind(session.as_str())
    .fetch_one(&pool)
    .await
    .unwrap();
    let act_post_delete_miss: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM runtime_run_activation WHERE scope_id = $1 AND session_id = $2",
    )
    .bind(scope)
    .bind(session.as_str())
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(
        seg_post_delete_miss, 0,
        "cache miss after delete must write zero orphans"
    );
    assert_eq!(
        act_post_delete_miss, 0,
        "cache miss after delete must write zero orphans"
    );
}

#[tokio::test]
async fn selected_postgres_group_commit_handles_oversized_chunked_item_and_same_thread_cas_contention()
 {
    let Some((_, authority, pool)) = fixture().await else {
        return;
    };
    let writer = authority.clone().run_commits();

    // 12 normal distinct-thread commits.
    let mut tasks: Vec<(String, ClaimedCommitCommand)> = Vec::new();
    for idx in 0..12_usize {
        let cmd = claim_dispatch(
            &authority,
            RunDispatch::new(awaken_dispatch_testkit::worker_http::activation(&format!(
                "gc-norm-{idx:02}"
            ))),
        )
        .await;
        tasks.push((format!("norm-{idx:02}"), cmd));
    }

    // 1 oversized commit with 260 messages (> SINGLE_CTE_MAX_ITEMS = 256) that must
    // partition solo onto the chunked single-item path without starving normal peers.
    let oversized_base = claim_dispatch(
        &authority,
        RunDispatch::new(awaken_dispatch_testkit::worker_http::activation(
            "gc-oversized",
        )),
    )
    .await;
    let oversized_thread = oversized_base.operation.commit.thread_id.clone();
    let oversized_run = oversized_base.claim.run_id.clone();
    let oversized_messages: Vec<Message> = (0..260_usize)
        .map(|i| {
            Message::text(
                MessageId(format!("big-msg-{i:03}")),
                Role::Assistant,
                format!("payload-{i:03}"),
            )
        })
        .collect();
    let oversized_commit = ThreadCommit::assemble(
        oversized_thread.clone(),
        RunDisposition::running(oversized_run.clone()),
        true,
        oversized_messages,
        Vec::new(),
        Vec::new(),
    );
    let oversized_cmd = ClaimedCommitCommand {
        claim: oversized_base.claim.clone(),
        operation: CommitOperation {
            operation_id: CommitOperationId {
                run_id: oversized_run.clone(),
                ordinal: 0,
            },
            expected_thread_version: 0,
            payload_hash: commit_payload_hash(&oversized_commit).unwrap(),
            commit: oversized_commit,
        },
    };
    tasks.push(("oversized".into(), oversized_cmd));

    // 4 conflicting distinct-payload commits targeting the exact same claimed thread & ordinal=0
    // -> partition defers collisions into sequential batches -> exact 1 winner + 3 rejections.
    let race_base = claim_dispatch(
        &authority,
        RunDispatch::new(awaken_dispatch_testkit::worker_http::activation("gc-race")),
    )
    .await;
    let race_thread = race_base.operation.commit.thread_id.clone();
    let race_run = race_base.claim.run_id.clone();
    for racer in 0..4_usize {
        let race_commit = ThreadCommit::assemble(
            race_thread.clone(),
            RunDisposition::running(race_run.clone()),
            true,
            vec![Message::text(
                MessageId(format!("race-msg-{racer}")),
                Role::Assistant,
                format!("racer-body-{racer}"),
            )],
            Vec::new(),
            Vec::new(),
        );
        let race_cmd = ClaimedCommitCommand {
            claim: race_base.claim.clone(),
            operation: CommitOperation {
                operation_id: CommitOperationId {
                    run_id: race_run.clone(),
                    ordinal: 0,
                },
                expected_thread_version: 0,
                payload_hash: commit_payload_hash(&race_commit).unwrap(),
                commit: race_commit,
            },
        };
        tasks.push((format!("race-{racer}"), race_cmd));
    }

    let barrier = Arc::new(tokio::sync::Barrier::new(tasks.len()));
    let handles: Vec<_> = tasks
        .into_iter()
        .map(|(label, cmd)| {
            let writer = writer.clone();
            let barrier = Arc::clone(&barrier);
            tokio::spawn(async move {
                barrier.wait().await;
                (label, writer.commit_operation(cmd).await)
            })
        })
        .collect();

    let mut sequences = Vec::new();
    let mut race_winners = 0usize;
    let mut race_rejections = 0usize;
    for handle in handles {
        let (label, outcome) = handle.await.unwrap();
        if label.starts_with("race-") {
            match outcome {
                Ok(receipt) => {
                    assert!(!receipt.duplicate);
                    sequences.push(receipt.commit_sequence);
                    race_winners += 1;
                }
                Err(_) => race_rejections += 1,
            }
        } else {
            let receipt = outcome.unwrap_or_else(|e| panic!("{label} failed: {e:?}"));
            assert!(!receipt.duplicate);
            sequences.push(receipt.commit_sequence);
        }
    }

    assert_eq!(
        race_winners, 1,
        "exact 1 winner among 4 same-thread CAS racers"
    );
    assert_eq!(
        race_rejections, 3,
        "other 3 conflicting payloads must be rejected"
    );

    sequences.sort_unstable();
    let expected: Vec<u64> = (1..=14).collect();
    assert_eq!(
        sequences, expected,
        "12 normal + 1 oversized + 1 race winner must form strictly dense 1..=14"
    );

    let db_sequences: Vec<i64> =
        sqlx::query_scalar("SELECT sequence FROM runtime_commit ORDER BY sequence")
            .fetch_all(&pool)
            .await
            .unwrap();
    assert_eq!(db_sequences, (1..=14_i64).collect::<Vec<_>>());

    let oversized_msg_count: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM runtime_message WHERE thread_id = $1")
            .bind(&oversized_thread.0)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(
        oversized_msg_count, 260,
        "all 260 messages from oversized chunked commit must persist in order"
    );
}

#[path = "claimed_file_effects.rs"]
mod selected_postgres_claimed_file_effects;
