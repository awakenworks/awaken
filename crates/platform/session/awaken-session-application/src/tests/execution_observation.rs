use super::*;
use awaken_agent_contract::agent::message::{Id as MessageId, Message, Role};
use awaken_agent_contract::agent::run::{EndCause, Id as RunId, Record as RunRecord, RunState};
use awaken_agent_contract::agent::thread::Id as ThreadId;
use awaken_agent_contract::audit::kind::Kind as AuditKind;
use awaken_agent_contract::audit::model_request::{ModelRequestObservation, TokenUsage};
use awaken_agent_contract::audit::record::Record as AuditRecord;
use awaken_session_types::SessionId;

fn observed_session(id: &str) -> PersistedSession {
    let mut session = persisted(id, false, "idle");
    let environment = session
        .frozen_baseline()
        .expect("fixture baseline")
        .environment
        .clone();
    session.baseline = awaken_session_configuration_contract::SessionBaselineState::Frozen(
        awaken_session_configuration_contract::SessionBaseline::compile_with_execution_model_ref(
            awaken_session_configuration_contract::SessionBaselineInputs {
                environment,
                runtime_placement: SessionRuntimePlacement::Local,
                mcp_authoring: Default::default(),
                agent_id: "courseware-agent".into(),
                agent_revision: Some(17),
                model: "deepseek-v4-pro".into(),
                model_override: None,
                runtime: Some("acp:claude".into()),
                delegate_ids: Vec::new(),
                toolsets: Vec::new(),
                mounts: Vec::new(),
                env: Vec::new(),
                prompts: Vec::new(),
                transcript_prefix: None,
            },
            "deepseek-v4-pro-execution".into(),
        ),
    );
    session
}

fn profiled_observed_session(id: &str) -> PersistedSession {
    use awaken_session_configuration_contract::{
        ControlSessionCreationInputs, SessionCreationIntent,
    };
    let mut session = observed_session(id);
    let source = session.frozen_baseline().unwrap().clone();
    let compiled = SessionCreationIntent {
        control: ControlSessionCreationInputs {
            mutation_policy: crate::session_resource::SessionMutationPolicy::Frozen,
            application_origin: source.application_origin,
            environment: source.environment,
            runtime_placement: source.runtime_placement,
            agent_id: source.agent_id,
            agent_revision: source.agent_revision,
            inline_agent_publication: None,
            model: source.model,
            execution_model_ref: source.execution_model_ref,
            model_override: source.model_override,
            system_prompt: *source.system_prompt,
            runtime: source.runtime,
            mcp_authoring: source.mcp_authoring,
            delegate_ids: source.delegate_ids,
            toolsets: source.toolsets,
            mounts: source.mounts,
            env: source.env,
            prompts: source.prompts,
            transcript_prefix: source.transcript_prefix,
            resources: Default::default(),
            initial_mcp: Vec::new(),
        },
    }
    .finalize()
    .unwrap();
    session.baseline =
        awaken_session_configuration_contract::SessionBaselineState::Frozen(compiled.baseline);
    session
}

struct ObservedDispatchFeed {
    events: Vec<awaken_dispatch_contract::DispatchOperationalEvent>,
    calls: std::sync::atomic::AtomicUsize,
    unavailable: std::sync::atomic::AtomicBool,
}

#[async_trait::async_trait]
impl awaken_dispatch_contract::DispatchOperationalFeed for ObservedDispatchFeed {
    async fn events_after(
        &self,
        after: awaken_dispatch_contract::DispatchCursor,
        limit: usize,
        run: Option<&RunId>,
    ) -> Result<awaken_dispatch_contract::DispatchPage, awaken_dispatch_contract::DispatchError>
    {
        self.calls.fetch_add(1, Ordering::SeqCst);
        if self.unavailable.load(Ordering::SeqCst) {
            return Err(awaken_dispatch_contract::DispatchError::Unavailable(
                "test source outage".into(),
            ));
        }
        let events = self
            .events
            .iter()
            .filter(|event| event.cursor.0 > after.0)
            .filter(|event| run.is_none_or(|run| event.operation.run_id() == run))
            .take(limit)
            .cloned()
            .collect::<Vec<_>>();
        let next_cursor = events.last().map_or(after, |event| event.cursor);
        Ok(awaken_dispatch_contract::DispatchPage {
            events,
            next_cursor,
        })
    }
}

#[tokio::test]
async fn native_run_pages_need_no_managed_input_history_and_preserve_exact_cursors() {
    // Causes: C1 profiled owner/Run match; C2 Session has NO Managed input batch;
    // C3 another Run interleaves facts/output; C4 page limit/cursors; C5 Ended
    // truth is visible before the dispatch Done row. Effects: E1 exact Run data
    // is readable despite C2; E2 other Run facts/output never leak; E3 cursors
    // skip foreign dispatch facts before the limit and advance lifecycle cursors
    // across inspected foreign facts; E4 separate pages preserve the
    // original Done cursor; E5 zero limit preserves cursors without reading the
    // feed; E6 the query performs no Session write. Terminal projection belongs
    // to the Flow consumer and must wait for that Done fact.
    // R1=C1+C2+C3+limit1 => E1/E2/E3/E6; R2=R1+next => E4;
    // R3=R1+limit0 => E5/E6; R4=exact replay => byte-identical page.
    // C6 a report contains MaxTokens partials before its complete step; R5
    // C6+C3 -> the canonical full report, excluding earlier steps, foreign
    // partials and a later incomplete next step, on every page and exact replay.
    use awaken_dispatch_contract::{
        DispatchCursor, DispatchOperation, DispatchOperationalEvent, DispatchOutcome,
    };
    use awaken_worker_contract::RunClaim;
    let repository = Arc::new(
        awaken_session_store::SqliteManagedSessionRepository::open_in_memory()
            .await
            .unwrap(),
    );
    let session = profiled_observed_session("native-observed");
    assert!(
        session.event_batches.is_empty(),
        "C2 is the native admission gap"
    );
    create(repository.as_ref(), session).await;
    let runtime = Arc::new(RecordingAgentAdmissionRuntime::new([]));
    let run = RunId("native-a".into());
    let other = RunId("native-b".into());
    let ended = RunState::Ended(EndCause::Indeterminate);
    runtime.set_recovery_snapshot(
        "native-observed",
        &ThreadId("native-observed".into()),
        recovery_snapshot(
            "native-observed",
            vec![
                RunRecord {
                    id: run.clone(),
                    thread_id: ThreadId("native-observed".into()),
                    state: ended.clone(),
                },
                RunRecord {
                    id: other.clone(),
                    thread_id: ThreadId("native-observed".into()),
                    state: RunState::Ended(EndCause::NaturalEnd),
                },
            ],
            vec![
                Message::text(
                    MessageId::assistant(&run, 0),
                    Role::Assistant,
                    "earlier reasoning",
                ),
                Message::text(
                    MessageId::assistant_truncated(&run, 1, 0),
                    Role::Assistant,
                    "report first",
                ),
                Message::text(
                    MessageId::assistant_truncated(&other, 1, 0),
                    Role::Assistant,
                    "foreign partial",
                ),
                Message::text(
                    MessageId::assistant_truncated(&run, 1, 1),
                    Role::Assistant,
                    "report second",
                ),
                Message::text(
                    MessageId::assistant(&run, 1),
                    Role::Assistant,
                    "exact native output",
                ),
                Message::text(
                    MessageId::assistant_truncated(&run, 2, 0),
                    Role::Assistant,
                    "unfinished next step",
                ),
                Message::text(
                    MessageId::assistant(&other, 0),
                    Role::Assistant,
                    "foreign later output",
                ),
            ],
            vec![
                AuditRecord {
                    sequence: 1_000,
                    run_id: run.clone(),
                    kind: AuditKind::RunStateChanged,
                    payload: serde_json::json!({"state":ended}),
                },
                AuditRecord {
                    sequence: 2_000,
                    run_id: other.clone(),
                    kind: AuditKind::RunStateChanged,
                    payload: serde_json::json!({"state":RunState::Ended(EndCause::NaturalEnd)}),
                },
            ],
        ),
    );
    let claim = |id: &RunId| RunClaim {
        run_id: id.clone(),
        owner: "worker".into(),
        epoch: 3,
    };
    let feed = Arc::new(ObservedDispatchFeed {
        events: vec![
            DispatchOperationalEvent {
                cursor: DispatchCursor(7),
                recorded_at_ms: None,
                operation: DispatchOperation::Claimed { claim: claim(&run) },
            },
            DispatchOperationalEvent {
                cursor: DispatchCursor(8),
                recorded_at_ms: None,
                operation: DispatchOperation::Claimed {
                    claim: claim(&other),
                },
            },
            DispatchOperationalEvent {
                cursor: DispatchCursor(9),
                recorded_at_ms: None,
                operation: DispatchOperation::Settled {
                    claim: claim(&run),
                    outcome: DispatchOutcome::Done,
                },
            },
        ],
        calls: 0.into(),
        unavailable: false.into(),
    });
    let application = configured_application(
        runtime,
        SessionPersistence::new(repository.clone(), system_clock()),
        Arc::new(RecordingEnvironmentSource::default()),
        Default::default(),
        None,
        {
            let probe = Arc::new(crate::ExecutionObservationProbe::default());
            crate::SessionExecutionAdmission::new(feed.clone(), probe.clone(), probe)
        },
    );

    // The removed second-write operation is no longer a legal cause. The
    // complete constructor owns selection; its existing exact/foreign-instance
    // table rejects a different handle without calling either dependency.
    let selected: Arc<dyn awaken_dispatch_contract::DispatchOperationalFeed> = feed.clone();
    assert!(
        application
            .execution_admission()
            .verify_dispatch(&selected)
            .is_ok(),
        "the original feed was frozen at construction"
    );
    let id = SessionId::from("native-observed");
    let before = repository.get(&id).await.unwrap();
    let page = application
        .run_admissions
        .session_run_events_after(
            "workspace",
            &id,
            &run,
            DispatchCursor(0),
            awaken_agent_contract::RunLifecycleCursor(0),
            1,
            false,
        )
        .await
        .unwrap();
    assert_eq!(page.state, Some(ended), "E1/C5");
    assert_eq!(
        page.response, "report first\nreport second\nexact native output",
        "E2/R5"
    );
    assert_eq!(page.dispatch.events.len(), 1, "E2");
    assert_eq!(page.dispatch.events[0].cursor.0, 7);
    assert_eq!(page.dispatch.next_cursor.0, 7, "E3");
    assert_eq!(page.lifecycle.events.len(), 1, "E2");
    assert_eq!(page.lifecycle.events[0].cursor.0, 1_000);
    assert_eq!(page.lifecycle.next_cursor.0, 1_000, "E3");
    let replay = application
        .run_admissions
        .session_run_events_after(
            "workspace",
            &id,
            &run,
            DispatchCursor(0),
            awaken_agent_contract::RunLifecycleCursor(0),
            1,
            false,
        )
        .await
        .unwrap();
    assert_eq!(replay, page, "R4");
    let next = application
        .run_admissions
        .session_run_events_after(
            "workspace",
            &id,
            &run,
            page.dispatch.next_cursor,
            page.lifecycle.next_cursor,
            1,
            false,
        )
        .await
        .unwrap();
    assert_eq!(next.dispatch.events[0].cursor.0, 9, "E4");
    assert!(next.lifecycle.events.is_empty());
    assert_eq!(next.lifecycle.next_cursor.0, 2_000, "E3");
    let calls = feed.calls.load(Ordering::SeqCst);
    let empty = application
        .run_admissions
        .session_run_events_after(
            "workspace",
            &id,
            &run,
            next.dispatch.next_cursor,
            next.lifecycle.next_cursor,
            0,
            false,
        )
        .await
        .unwrap();
    assert!(
        empty.dispatch.events.is_empty() && empty.lifecycle.events.is_empty(),
        "E5"
    );
    assert_eq!(empty.dispatch.next_cursor, next.dispatch.next_cursor);
    assert_eq!(empty.lifecycle.next_cursor, next.lifecycle.next_cursor);
    assert_eq!(feed.calls.load(Ordering::SeqCst), calls, "E5");
    assert_eq!(repository.get(&id).await.unwrap(), before, "E6");
}

#[tokio::test]
async fn native_run_observation_refuses_foreign_scope_source_outage_and_invalid_page() {
    // R1 foreign owner => NotFound before feed; R2 historical Managed Root
    // => missing Run refused after the feed; R3 missing-feed construction is excluded;
    // R4 limit>1024 => Rejected before feed; R5 exact source outage => Unavailable;
    // R6 unknown Run => NotFound, with the original root unchanged.
    use awaken_dispatch_contract::DispatchCursor;
    let repository = Arc::new(
        awaken_session_store::SqliteManagedSessionRepository::open_in_memory()
            .await
            .unwrap(),
    );
    create(
        repository.as_ref(),
        profiled_observed_session("native-refusals"),
    )
    .await;
    create(repository.as_ref(), observed_session("managed-refusals")).await;
    let feed = Arc::new(ObservedDispatchFeed {
        events: Vec::new(),
        calls: 0.into(),
        unavailable: true.into(),
    });
    let application = configured_application(
        Arc::new(RecordingAgentAdmissionRuntime::new([])),
        SessionPersistence::new(repository, system_clock()),
        Arc::new(RecordingEnvironmentSource::default()),
        Default::default(),
        None,
        {
            let probe = Arc::new(crate::ExecutionObservationProbe::default());
            crate::SessionExecutionAdmission::new(feed.clone(), probe.clone(), probe)
        },
    );
    let id = SessionId::from("native-refusals");
    let run = RunId("missing".into());
    let read = |scope: &'static str, session: SessionId, limit| {
        let application = &application;
        let run = &run;
        async move {
            application
                .run_admissions
                .session_run_events_after(
                    scope,
                    &session,
                    run,
                    DispatchCursor(0),
                    awaken_agent_contract::RunLifecycleCursor(0),
                    limit,
                    false,
                )
                .await
        }
    };
    assert!(
        matches!(
            read("foreign", id.clone(), 1).await,
            Err(crate::SessionProjectionRecoveryError::NotFound)
        ),
        "R1"
    );
    assert_eq!(feed.calls.load(Ordering::SeqCst), 0, "R1 scope before feed");
    feed.unavailable.store(false, Ordering::SeqCst);
    assert!(
        matches!(
            read("workspace", SessionId::from("managed-refusals"), 1).await,
            Err(crate::SessionProjectionRecoveryError::NotFound)
        ),
        "R2"
    );
    feed.unavailable.store(true, Ordering::SeqCst);
    assert_eq!(
        feed.calls.load(Ordering::SeqCst),
        1,
        "R2 historical Managed read reaches the original feed"
    );
    // R3 used a fixture with no feed, then installed one after publication.
    // Complete construction now excludes that object (the constructor's
    // existing E0061 negative); R5 below still owns a real source outage.

    assert!(
        matches!(
            read("workspace", id.clone(), 1_025).await,
            Err(crate::SessionProjectionRecoveryError::Rejected(_))
        ),
        "R4"
    );

    assert_eq!(
        feed.calls.load(Ordering::SeqCst),
        1,
        "R4 invalid page adds no feed reads"
    );

    assert!(
        matches!(
            read("workspace", id.clone(), 1).await,
            Err(crate::SessionProjectionRecoveryError::Unavailable(_))
        ),
        "R5"
    );
    feed.unavailable.store(false, Ordering::SeqCst);
    assert!(
        matches!(
            read("workspace", id, 1).await,
            Err(crate::SessionProjectionRecoveryError::NotFound)
        ),
        "R6"
    );
}

#[tokio::test]
async fn native_run_reply_rejects_foreign_owner_and_nonprimary_or_unfenced_input() {
    // The authorization/admission graph is serial: owner -> profiled mode ->
    // primary target -> positive original version -> stable operation -> Runtime
    // ticket owner. R1 foreign owner and R2 Managed mode stop before Runtime;
    // R3 child, absent/zero version, empty operation or adjacent System reject
    // before activity transfer. E1 no root mutation or delivery on every row.
    use awaken_session_contract::{
        SessionThreadTarget, SessionThreadToolReply, SessionThreadToolReplyCommand,
    };
    let repository = Arc::new(
        awaken_session_store::SqliteManagedSessionRepository::open_in_memory()
            .await
            .unwrap(),
    );
    create(
        repository.as_ref(),
        profiled_observed_session("native-reply-owner"),
    )
    .await;
    create(repository.as_ref(), observed_session("managed-reply-owner")).await;
    let application = application_with_runtime(
        Arc::new(RecordingAgentAdmissionRuntime::new([])),
        repository.clone(),
        Arc::new(RecordingEnvironmentSource::default()),
    );
    let id = SessionId::from("native-reply-owner");
    let before = repository.get(&id).await.unwrap();
    let command = SessionThreadToolReplyCommand {
        session_id: id.clone(),
        tool_request_event_id: Some("reply-1".into()),
        expected_thread_version: Some(17),
        target: SessionThreadTarget::Primary,
        expected_run_id: RunId("run-1".into()),
        expected_correlation_id: "await-1".into(),
        tool_use_id: String::new(),
        reply: SessionThreadToolReply::Input("answer".into()),
        accompanying_system: None,
    };
    assert!(
        matches!(
            application
                .coordination
                .reply_profiled_session_run_for_owner("foreign", command.clone())
                .await,
            Err(crate::SessionProjectionRecoveryError::NotFound)
        ),
        "R1"
    );
    assert!(
        matches!(
            application
                .coordination
                .profiled_session_run_reply_receipt_for_owner("foreign", command.clone())
                .await,
            Err(crate::SessionProjectionRecoveryError::NotFound)
        ),
        "foreign receipt read"
    );
    assert!(
        matches!(
            application
                .coordination
                .cancel_profiled_session_run_for_owner("foreign", &id, &command.expected_run_id)
                .await,
            Err(crate::SessionProjectionRecoveryError::NotFound)
        ),
        "foreign exact cancellation"
    );
    let query_command = command.clone();
    let mut managed = command.clone();
    managed.session_id = SessionId::from("managed-reply-owner");
    assert!(
        matches!(
            application
                .coordination
                .reply_profiled_session_run_for_owner("workspace", managed.clone())
                .await,
            Err(crate::SessionProjectionRecoveryError::Rejected(_))
        ),
        "R2"
    );
    assert!(
        matches!(
            application
                .coordination
                .profiled_session_run_reply_receipt_for_owner("workspace", managed.clone())
                .await,
            Err(crate::SessionProjectionRecoveryError::Rejected(_))
        ),
        "Managed receipt read"
    );
    assert!(
        matches!(
            application
                .coordination
                .cancel_profiled_session_run_for_owner(
                    "workspace",
                    &managed.session_id,
                    &managed.expected_run_id
                )
                .await,
            Err(crate::SessionProjectionRecoveryError::Rejected(_))
        ),
        "Managed exact cancellation"
    );
    for invalid in [
        SessionThreadToolReplyCommand {
            target: SessionThreadTarget::Child(ThreadId("child".into())),
            ..command.clone()
        },
        SessionThreadToolReplyCommand {
            expected_thread_version: None,
            ..command.clone()
        },
        SessionThreadToolReplyCommand {
            expected_thread_version: Some(0),
            ..command.clone()
        },
        SessionThreadToolReplyCommand {
            tool_request_event_id: Some(" ".into()),
            ..command.clone()
        },
        SessionThreadToolReplyCommand {
            accompanying_system: Some(awaken_session_contract::SessionUserRunSystemInput {
                operation_id: "system".into(),
                content: vec![awaken_agent_contract::agent::content::ContentBlock::text(
                    "extra",
                )],
            }),
            ..command
        },
    ] {
        assert!(
            matches!(
                application
                    .coordination
                    .reply_profiled_session_run_for_owner("workspace", invalid.clone())
                    .await,
                Err(crate::SessionProjectionRecoveryError::Rejected(_))
            ),
            "R3"
        );
        assert!(
            matches!(
                application
                    .coordination
                    .profiled_session_run_reply_receipt_for_owner("workspace", invalid)
                    .await,
                Err(crate::SessionProjectionRecoveryError::Rejected(_))
            ),
            "same query admission boundary"
        );
    }
    assert!(
        application
            .coordination
            .profiled_session_run_reply_receipt_for_owner("workspace", query_command)
            .await
            .is_err(),
        "a provider without committed receipt reads fails closed"
    );
    assert_eq!(repository.get(&id).await.unwrap(), before, "E1");
}

fn bind_user_command(session: &mut PersistedSession, idempotency_key: &str) -> RunId {
    let mut batch = awaken_session_contract::SessionEventBatch::compile(
        &session.session_id,
        format!("batch:{idempotency_key}"),
        vec![awaken_session_contract::SessionEventInput::UserMessage {
            content: vec![awaken_agent_contract::agent::content::ContentBlock::text(
                "生成当前课件",
            )],
        }],
    )
    .expect("valid User Event batch");
    batch
        .bind_idempotency(idempotency_key, format!("fingerprint:{idempotency_key}"))
        .expect("valid idempotency coordinate");
    let run_id = match &batch.events[0].event {
        awaken_session_contract::SessionEventCommand::UserMessage { run_id, .. } => run_id.clone(),
        _ => unreachable!("fixture contains one User Message"),
    };
    session
        .install_initial_event_plan(awaken_session_contract::SessionInitialEventPlan { batch })
        .expect("install Event batch");
    run_id
}

#[tokio::test]
async fn native_run_claim_is_visible_before_the_first_commit_only_with_exact_admission_receipt() {
    // Causes: C1 no committed Thread prefix; C2 exact native admission/activity
    // receipt exists; C3 dispatch claim is visible; C4 another Run is requested.
    // Effects: E1 C1+C2+C3 returns that original claim with state/version NONE,
    // unchanged lifecycle cursor and no ticket/output/usage; E2 !C2 or C4 is
    // NotFound; E3 read/replay performs no Session write. This tests the existing
    // receipt owner; native reservation/admission tests own receipt creation.
    use awaken_dispatch_contract::{DispatchCursor, DispatchOperation, DispatchOperationalEvent};
    use awaken_worker_contract::RunClaim;
    let repository = Arc::new(
        awaken_session_store::SqliteManagedSessionRepository::open_in_memory()
            .await
            .unwrap(),
    );
    create(
        repository.as_ref(),
        profiled_observed_session("native-precommit"),
    )
    .await;
    let run = RunId("native-claimed".into());
    let feed = Arc::new(ObservedDispatchFeed {
        events: vec![DispatchOperationalEvent {
            cursor: DispatchCursor(7),
            recorded_at_ms: None,
            operation: DispatchOperation::Claimed {
                claim: RunClaim {
                    run_id: run.clone(),
                    owner: "worker".into(),
                    epoch: 3,
                },
            },
        }],
        calls: 0.into(),
        unavailable: false.into(),
    });
    let app = configured_application(
        Arc::new(RecordingAgentAdmissionRuntime::new([])),
        SessionPersistence::new(repository.clone(), system_clock()),
        Arc::new(RecordingEnvironmentSource::default()),
        Default::default(),
        None,
        {
            let probe = Arc::new(crate::ExecutionObservationProbe::default());
            crate::SessionExecutionAdmission::new(feed.clone(), probe.clone(), probe)
        },
    );
    let id = SessionId::from("native-precommit");

    drop(feed);
    assert!(
        matches!(
            app.run_admissions
                .session_run_events_after(
                    "workspace",
                    &id,
                    &run,
                    DispatchCursor(0),
                    awaken_agent_contract::RunLifecycleCursor(11),
                    2,
                    false,
                )
                .await,
            Err(crate::SessionProjectionRecoveryError::NotFound)
        ),
        "E2 no receipt"
    );
    app.activities
        .begin_activity_for_operation(
            &id,
            &awaken_session_execution_contract::session_run_activity_operation_id(&id, &run),
        )
        .await
        .unwrap();
    let before = repository.get(&id).await.unwrap();
    let page = app
        .run_admissions
        .session_run_events_after(
            "workspace",
            &id,
            &run,
            DispatchCursor(0),
            awaken_agent_contract::RunLifecycleCursor(11),
            2,
            false,
        )
        .await
        .unwrap();
    assert_eq!(page.dispatch.events[0].cursor.0, 7, "E1 original claim");
    assert_eq!(page.state, None, "E1 no fabricated Running truth");
    assert_eq!(page.thread_version, None);
    assert_eq!(page.lifecycle.next_cursor.0, 11);
    assert!(page.lifecycle.events.is_empty());
    assert!(page.current_request.is_none() && page.usage.is_none() && page.response.is_empty());
    let replay = app
        .run_admissions
        .session_run_events_after(
            "workspace",
            &id,
            &run,
            DispatchCursor(0),
            awaken_agent_contract::RunLifecycleCursor(11),
            2,
            false,
        )
        .await
        .unwrap();
    assert_eq!(page, replay, "E3 exact read replay");
    assert!(
        matches!(
            app.run_admissions
                .session_run_events_after(
                    "workspace",
                    &id,
                    &RunId("foreign".into()),
                    DispatchCursor(0),
                    awaken_agent_contract::RunLifecycleCursor(11),
                    2,
                    false,
                )
                .await,
            Err(crate::SessionProjectionRecoveryError::NotFound)
        ),
        "E2 foreign Run"
    );
    assert_eq!(repository.get(&id).await.unwrap(), before, "E3");
}

fn model_audit(sequence: u64, run_id: &RunId, is_error: bool, retry_count: u32) -> AuditRecord {
    AuditRecord {
        sequence,
        run_id: run_id.clone(),
        kind: AuditKind::ModelRequestCompleted,
        payload: serde_json::to_value(ModelRequestObservation {
            is_error,
            usage: TokenUsage::default(),
            retry_count,
        })
        .expect("model observation"),
    }
}

fn recovery_snapshot(
    session_id: &str,
    runs: Vec<RunRecord>,
    messages: Vec<Message>,
    events: Vec<AuditRecord>,
) -> awaken_agent_contract::thread::read::recovery::RunRecoverySnapshot {
    let latest_run_id = runs.last().map(|run| run.id.clone());
    awaken_agent_contract::thread::read::recovery::RunRecoverySnapshot {
        thread_id: ThreadId(session_id.into()),
        claimed_run_id: latest_run_id
            .clone()
            .unwrap_or_else(|| RunId("unclaimed".into())),
        runs,
        latest_run_id,
        message_commit_cursors: (1..=messages.len() as u64).collect(),
        messages,
        commit_timestamps: Default::default(),
        state: Vec::new(),
        state_commit_cursors: Vec::new(),
        events,
        resume_tickets: Vec::new(),
        thread_version: 4,
        store_cursor: 9,
        next_commit_ordinal: 2,
    }
}

#[tokio::test]
async fn current_await_cursor_is_opt_in_and_independent_of_page_and_prefix_versions() {
    // AV1 default read + limit0 -> no added occurrence classification/failure.
    // AV2 opt-in + original current Await -> full cursor even with no page
    // events. AV3 rescheduled/prefix17->22 -> same cursor. AV4 later Await with
    // reused ticket bytes -> new cursor. AV5 missing legacy facts -> None;
    // malformed ticket -> typed error only on opt-in. All reads leave root CAS
    // unchanged and never create a request, receipt, Session or Run.
    use awaken_agent_contract::agent::awaiting::{AwaitTarget, PauseReason, ResumeTicket};
    use awaken_agent_contract::thread::read::recovery::RunResumeTicket;
    let repository = Arc::new(
        awaken_session_store::SqliteManagedSessionRepository::open_in_memory()
            .await
            .unwrap(),
    );
    let id = SessionId::from("await-cursor-owner");
    create(repository.as_ref(), profiled_observed_session(id.as_str())).await;
    let runtime = Arc::new(RecordingAgentAdmissionRuntime::new([]));
    let run = RunId("await-cursor-run".into());
    let thread = ThreadId(id.to_string());
    let ticket = ResumeTicket::new(
        "reused-correlation",
        run.clone(),
        thread.clone(),
        "snapshot",
        "catalog",
        AwaitTarget::Pause(PauseReason::Manual),
    );
    let mut snapshot = recovery_snapshot(
        id.as_str(),
        vec![RunRecord {
            id: run.clone(),
            thread_id: thread.clone(),
            state: RunState::Awaiting,
        }],
        Vec::new(),
        vec![AuditRecord {
            sequence: 7002,
            run_id: run.clone(),
            kind: AuditKind::RunStateChanged,
            payload: serde_json::json!({"state":RunState::Awaiting}),
        }],
    );
    snapshot.resume_tickets.push(RunResumeTicket {
        run_id: run.clone(),
        ticket,
    });
    snapshot.thread_version = 17;
    let app = application_with_runtime(
        runtime.clone(),
        repository.clone(),
        Arc::new(RecordingEnvironmentSource::default()),
    );
    let before = repository.get(&id).await.unwrap();
    runtime.set_recovery_snapshot(id.as_str(), &thread, snapshot.clone());
    let page = app
        .run_admissions
        .session_run_events_after(
            "workspace",
            &id,
            &run,
            Default::default(),
            Default::default(),
            0,
            false,
        )
        .await
        .unwrap();
    assert!(page.current_request.is_none(), "AV1");
    let read = || async {
        app.run_admissions
            .session_run_events_after(
                "workspace",
                &id,
                &run,
                Default::default(),
                Default::default(),
                0,
                true,
            )
            .await
    };
    let page = read().await.unwrap();
    assert!(page.lifecycle.events.is_empty(), "AV2 limit0");
    assert_eq!(
        page.current_request
            .as_ref()
            .map(|request| request.awaiting_cursor),
        Some(awaken_agent_contract::RunLifecycleCursor(7002)),
        "AV2"
    );
    snapshot.thread_version = 22;
    snapshot.events.push(AuditRecord {
        sequence: 8000,
        run_id: run.clone(),
        kind: AuditKind::RunRescheduled,
        payload: serde_json::json!({"state":RunState::Awaiting,"claim_epoch":2}),
    });
    runtime.set_recovery_snapshot(id.as_str(), &thread, snapshot.clone());
    assert_eq!(
        read()
            .await
            .unwrap()
            .current_request
            .as_ref()
            .map(|request| request.awaiting_cursor),
        page.current_request
            .as_ref()
            .map(|request| request.awaiting_cursor),
        "AV3"
    );
    snapshot.events.push(AuditRecord {
        sequence: 9009,
        run_id: run.clone(),
        kind: AuditKind::RunStateChanged,
        payload: serde_json::json!({"state":RunState::Awaiting}),
    });
    runtime.set_recovery_snapshot(id.as_str(), &thread, snapshot.clone());
    assert_eq!(
        read()
            .await
            .unwrap()
            .current_request
            .as_ref()
            .map(|request| request.awaiting_cursor),
        Some(awaken_agent_contract::RunLifecycleCursor(9009)),
        "AV4"
    );
    snapshot.events.clear();
    runtime.set_recovery_snapshot(id.as_str(), &thread, snapshot.clone());
    assert!(
        read()
            .await
            .unwrap()
            .current_request
            .as_ref()
            .map(|request| request.awaiting_cursor)
            .is_none(),
        "AV5 legacy unknown"
    );
    snapshot.resume_tickets[0].ticket.thread_id = ThreadId("foreign".into());
    runtime.set_recovery_snapshot(id.as_str(), &thread, snapshot);
    assert!(read().await.is_err(), "AV5 malformed source");
    assert!(
        app.run_admissions
            .session_run_events_after(
                "workspace",
                &id,
                &run,
                Default::default(),
                Default::default(),
                0,
                false
            )
            .await
            .is_ok(),
        "AV1 old default error boundary"
    );
    assert_eq!(repository.get(&id).await.unwrap(), before);
}

#[tokio::test]
async fn update_history_uses_validated_root_prefix_after_replay_and_noop_checks() {
    // Cause/effect table: C1 a changed authoring field; C2 the Runtime prefix
    // belongs to this Session Thread; C3 an exact durable command receipt;
    // C4 an unchanged unkeyed command. U1=C1+!C2 => the canonical projection
    // fault, no root/receipt write. U2=C1+C2 => one retained fact with the
    // original source cursor. U3=C3+!C2 and U4=C4+!C2 => no new prefix read,
    // fact or revision: replay/no-op classification precedes source validation.
    let repo = Arc::new(
        awaken_session_store::SqliteManagedSessionRepository::open_in_memory()
            .await
            .unwrap(),
    );
    let id = SessionId::from("update-prefix-owner");
    let thread = ThreadId(id.as_str().into());
    create(repo.as_ref(), observed_session(id.as_str())).await;
    let runtime = Arc::new(RecordingAgentAdmissionRuntime::new([]));
    let app = application_with_runtime(
        runtime.clone(),
        repo.clone(),
        Arc::new(RecordingEnvironmentSource::default()),
    );
    let command = |key: Option<&str>| crate::SessionUpdateCommand {
        title: Some(crate::SessionFieldUpdate::Replace("accepted title".into())),
        metadata: None,
        budget: None,
        tools: None,
        mcp_update: None,
        idempotency_key: key.map(str::to_owned),
        request_fingerprint: "update-prefix-payload".into(),
        if_match: None,
    };
    let foreign = recovery_snapshot("foreign-thread", Vec::new(), Vec::new(), Vec::new());
    // Inject the same malformed read boundary as the projection-selector test;
    // the normal fixture setter intentionally permits exact Thread ids only.
    runtime
        .boundaries
        .0
        .lock()
        .unwrap()
        .insert((id.to_string(), thread.0.clone()), foreign.clone());
    let before = repo.get(&id).await.unwrap();
    let error = app
        .update_commands
        .update_session(&id, command(Some("prefix-update")))
        .await
        .unwrap_err();
    let crate::SessionUpdateError::Rejected(error) = error else {
        panic!("U1 expected canonical Runtime prefix rejection");
    };
    assert_eq!(
        error.kind,
        awaken_runtime_contract::runs::RunErrorKind::Internal,
        "U1"
    );
    assert_eq!(
        error.message, "Runtime returned a recovery snapshot for a different Session Thread",
        "U1"
    );
    assert_eq!(repo.get(&id).await.unwrap(), before, "U1 atomic refusal");
    let valid = recovery_snapshot(id.as_str(), Vec::new(), Vec::new(), Vec::new());
    runtime.set_recovery_snapshot(id.as_str(), &thread, valid.clone());
    let applied = app
        .update_commands
        .update_session(&id, command(Some("prefix-update")))
        .await
        .unwrap();
    assert!(applied.command_applied, "U2");
    let committed = repo.get(&id).await.unwrap();
    let history = awaken_session_contract::SessionUpdateHistory::for_session(&committed).unwrap();
    assert_eq!(history.facts().len(), 1, "U2");
    assert_eq!(
        history.facts()[0].observed_runtime().source_commit_cursor,
        valid.store_cursor,
        "U2 exact source"
    );
    runtime
        .boundaries
        .0
        .lock()
        .unwrap()
        .insert((id.to_string(), thread.0.clone()), foreign);
    for (rule, key) in [("U3", Some("prefix-update")), ("U4", None)] {
        let outcome = app
            .update_commands
            .update_session(&id, command(key))
            .await
            .unwrap();
        if key.is_some() {
            assert!(!outcome.command_applied, "{rule} exact receipt replay");
        }
        assert!(!outcome.changes.any(), "{rule}");
        assert_eq!(
            repo.get(&id).await.unwrap(),
            committed,
            "{rule} no new fact"
        );
    }
}

#[tokio::test]
async fn projection_selector_keeps_exact_parent_partition_and_session_unchanged() {
    // Causes: C1 explicit physical parent differs from logical child; C2 the
    // prefix retains older A/newer B; C3 selector None/exact A/absent; C4 the
    // same logical id is queried under another physical partition; C5 a damaged
    // source replies with another Thread, a blank/foreign selected owner or
    // equal/conflicting duplicate Run rows. Effects: E1 None keeps B, exact keeps
    // A plus all original history; E2 absent/foreign partition stays None, never
    // latest or child-owned storage; E3 wrong Thread rejects the whole prefix;
    // E4 all reads leave the SQL Root and Environment/Runtime effects untouched.
    // R1=C1+C2+None|A => E1/E4; R2=absent|C4 => E2/E4;
    // R3=C5+None|A => E3/E4. These values grant no cleanup or execution right.
    let repository = Arc::new(
        awaken_session_store::SqliteManagedSessionRepository::open_in_memory()
            .await
            .unwrap(),
    );
    let id = SessionId::from("projection-physical-parent");
    let child = ThreadId("projection-logical-child".into());
    create(repository.as_ref(), observed_session(id.as_str())).await;
    let runtime = Arc::new(RecordingAgentAdmissionRuntime::new([]));
    let environments = Arc::new(RecordingEnvironmentSource::default());
    let old = RunId("projection-old-run".into());
    let latest = RunId("projection-latest-run".into());
    let snapshot = recovery_snapshot(
        &child.0,
        vec![
            RunRecord {
                id: old.clone(),
                thread_id: child.clone(),
                state: RunState::Ended(EndCause::NaturalEnd),
            },
            RunRecord {
                id: latest.clone(),
                thread_id: child.clone(),
                state: RunState::Running,
            },
        ],
        vec![Message::text(
            MessageId::assistant(&old, 0),
            Role::Assistant,
            "retained old output",
        )],
        Vec::new(),
    );
    runtime.set_recovery_snapshot(id.as_str(), &child, snapshot.clone());
    let application =
        application_with_runtime(runtime.clone(), repository.clone(), environments.clone());
    let before = repository.get(&id).await.unwrap();
    let selected_latest = application
        .queries
        .projection_thread_snapshot(&id, &child.0, None)
        .await
        .unwrap()
        .unwrap();
    let selected_old = application
        .queries
        .projection_thread_snapshot(&id, &child.0, Some(&old))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        selected_latest.claimed_run_id, latest,
        "R1/E1 original None behavior"
    );
    assert_eq!(selected_old.claimed_run_id, old, "R1/E1 exact original Run");
    assert_eq!(
        selected_old.latest_run_id,
        Some(latest),
        "R1/E1 latest is not claimed fallback"
    );
    assert_eq!(selected_old.runs, snapshot.runs, "R1/E1 every Run retained");
    assert_eq!(
        selected_old.messages, snapshot.messages,
        "R1/E1 old transcript retained"
    );
    assert_eq!(
        selected_old.store_cursor, snapshot.store_cursor,
        "R1/E1 owned projection keeps the original prefix coordinate"
    );
    assert_eq!(
        selected_old.next_commit_ordinal, snapshot.next_commit_ordinal,
        "R1/E1 fallback never invents an ordinal for the selected Run"
    );
    assert!(
        application
            .queries
            .projection_thread_snapshot(&id, &child.0, Some(&RunId("absent".into())))
            .await
            .unwrap()
            .is_none(),
        "R2/E2 absent is not latest"
    );
    assert!(
        application
            .queries
            .projection_thread_snapshot(&SessionId::from(child.0.clone()), &child.0, Some(&old))
            .await
            .unwrap()
            .is_none(),
        "R2/E2 child id is not its physical owner"
    );

    runtime
        .boundaries
        .0
        .lock()
        .unwrap()
        .get_mut(&(id.to_string(), child.0.clone()))
        .unwrap()
        .thread_id = ThreadId("foreign-thread".into());
    for selector in [None, Some(&old)] {
        let error = application
            .queries
            .projection_thread_snapshot(&id, &child.0, selector)
            .await
            .unwrap_err();
        assert_eq!(
            error.kind,
            awaken_runtime_contract::runs::RunErrorKind::Internal,
            "R3/E3 whole foreign prefix refused"
        );
    }
    let mut wrong_run_owner = snapshot.clone();
    wrong_run_owner.runs[0].thread_id = ThreadId("foreign-run-thread".into());
    runtime.set_recovery_snapshot(id.as_str(), &child, wrong_run_owner);
    let error = application
        .queries
        .projection_thread_snapshot(&id, &child.0, Some(&old))
        .await
        .unwrap_err();
    assert_eq!(
        error.kind,
        awaken_runtime_contract::runs::RunErrorKind::Internal,
        "R3/E3 exact Run cannot come from a foreign logical Thread"
    );
    for conflicting in [false, true] {
        let mut duplicate = snapshot.clone();
        let mut row = duplicate.runs[0].clone();
        if conflicting {
            row.state = RunState::Awaiting;
        }
        duplicate.runs.push(row);
        runtime.set_recovery_snapshot(id.as_str(), &child, duplicate);
        let error = application
            .queries
            .projection_thread_snapshot(&id, &child.0, Some(&old))
            .await
            .unwrap_err();
        assert_eq!(
            error.kind,
            awaken_runtime_contract::runs::RunErrorKind::Internal,
            "R3/E3 equal/conflicting duplicates are never deduplicated"
        );
    }
    let mut blank_owner = snapshot.clone();
    blank_owner.runs[0].thread_id = ThreadId(" ".into());
    runtime.set_recovery_snapshot(id.as_str(), &child, blank_owner);
    assert_eq!(
        application
            .queries
            .projection_thread_snapshot(&id, &child.0, Some(&old))
            .await
            .unwrap_err()
            .kind,
        awaken_runtime_contract::runs::RunErrorKind::Internal,
        "R3/E3 blank selected owner"
    );
    assert_eq!(
        repository.get(&id).await.unwrap(),
        before,
        "R1-R3/E4 SQL Root unchanged"
    );
    assert_eq!(
        environments.dispatch_calls.load(Ordering::SeqCst),
        0,
        "E4 no Environment lookup/materialization"
    );
    assert!(
        environments.awakened.lock().unwrap().is_empty(),
        "E4 no Environment prepare"
    );
    assert!(
        runtime.installed_projections.lock().unwrap().is_empty(),
        "E4 no projection install"
    );
    assert!(
        runtime.interruptions.lock().unwrap().is_empty(),
        "E4 no child quiescence"
    );
    assert!(
        runtime.admissions.lock().unwrap().is_empty(),
        "E4 no Run admission"
    );
}

#[test]
fn user_run_retry_identity_has_one_aggregate_owner_and_fails_closed_on_ambiguity() {
    // Cause/effect decision table: C1 one admitted HTTP batch owns the Run and
    // a retry key => return that exact key; C2 one create-time batch owns the
    // Run without a retry key => return historical unknown; C3 two retained
    // batches claim the same Run => reject. Effects E1-E3 preserve the Session
    // root as the only mapping authority. Rules C1=>E1, C2=>E2, C3=>E3.
    let mut session = observed_session("session-keyed");
    let run_id = bind_user_command(&mut session, "command-keyed");
    assert_eq!(
        session.user_run_idempotency_key(&run_id).unwrap(),
        Some("command-keyed"),
        "C1/E1"
    );

    let mut initial = observed_session("session-initial");
    let batch = awaken_session_contract::SessionEventBatch::compile(
        &initial.session_id,
        "initial-batch",
        vec![awaken_session_contract::SessionEventInput::UserMessage {
            content: vec![awaken_agent_contract::agent::content::ContentBlock::text(
                "生成初始课件",
            )],
        }],
    )
    .expect("valid initial batch");
    let initial_run_id = match &batch.events[0].event {
        awaken_session_contract::SessionEventCommand::UserMessage { run_id, .. } => run_id.clone(),
        _ => unreachable!("fixture contains one User Message"),
    };
    initial
        .install_initial_event_plan(awaken_session_contract::SessionInitialEventPlan { batch })
        .expect("install initial batch");
    assert_eq!(
        initial.user_run_idempotency_key(&initial_run_id).unwrap(),
        None,
        "C2/E2"
    );

    session.event_batches.push(session.event_batches[0].clone());
    assert!(session.user_run_idempotency_key(&run_id).is_err(), "C3/E3");
}

#[tokio::test]
async fn execution_observation_joins_only_same_snapshot_run_and_model_facts() {
    // Cause/effect decision table:
    // R1 frozen Session + two Runs + matching model audits => exact selection,
    // Run state, sequence, error and retry count are projected.
    // R2 a non-model audit on a known Run => ignored.
    // R3 a model audit whose Run is absent => ignored.
    // R4 a committed Run without a model audit => retained with an empty list,
    // never promoted to executed. R5 two source messages reuse one batch-local
    // tool call id => retain both exact source/call coordinates. The projection
    // performs no write or recovery. R6 an original catalog capture names an
    // older Run: expose that exact reference, never substitute either current
    // observed Run. Session/Workspace access checks still precede catalog reads.
    let repository = Arc::new(
        awaken_session_store::SqliteManagedSessionRepository::open_in_memory()
            .await
            .expect("session repository"),
    );
    let mut session = observed_session("session-observed");
    let run_a = bind_user_command(&mut session, "command-observed");
    create(repository.as_ref(), session).await;
    let runtime = Arc::new(RecordingAgentAdmissionRuntime::new([]));
    let run_b = RunId("run-b".into());
    let unknown_run = RunId("run-unknown".into());
    runtime.set_recovery_snapshot(
        "session-observed",
        &ThreadId("session-observed".into()),
        recovery_snapshot(
            "session-observed",
            vec![
                RunRecord {
                    id: run_a.clone(),
                    thread_id: ThreadId("session-observed".into()),
                    state: RunState::Running,
                },
                RunRecord {
                    id: run_b.clone(),
                    thread_id: ThreadId("session-observed".into()),
                    state: RunState::Ended(EndCause::NaturalEnd),
                },
            ],
            vec![
                Message::new(
                    MessageId::assistant(&run_a, 0),
                    Role::Assistant,
                    vec![
                        awaken_agent_contract::agent::content::ContentBlock::ToolUse {
                            id: "tool-submit".into(),
                            name: "design_submit_artifact".into(),
                            input: serde_json::json!({}),
                        },
                    ],
                ),
                Message::new(
                    MessageId::assistant(&run_a, 1),
                    Role::Assistant,
                    vec![
                        awaken_agent_contract::agent::content::ContentBlock::ToolUse {
                            id: "tool-submit".into(),
                            name: "design_submit_artifact".into(),
                            input: serde_json::json!({ "revision": 2 }),
                        },
                    ],
                ),
                Message::new(
                    MessageId::assistant(&unknown_run, 0),
                    Role::Assistant,
                    vec![
                        awaken_agent_contract::agent::content::ContentBlock::ToolUse {
                            id: "tool-foreign".into(),
                            name: "design_submit_artifact".into(),
                            input: serde_json::json!({}),
                        },
                    ],
                ),
            ],
            vec![
                model_audit(3, &run_a, false, 1),
                AuditRecord {
                    sequence: 4,
                    run_id: run_a.clone(),
                    kind: AuditKind::StateChanged,
                    payload: serde_json::json!({ "commands": 1 }),
                },
                model_audit(5, &unknown_run, false, 0),
            ],
        ),
    );
    let mut application = application_with_runtime(
        runtime,
        repository.clone(),
        Arc::new(RecordingEnvironmentSource::default()),
    );
    use awaken_resource_contract::FileCatalog as _;
    let files = Arc::new(awaken_file_store::InMemoryFileStore::new());
    let mut capture = awaken_resource_contract::ReplaceArtifactCapture::new(
        "workspace".into(),
        "session-observed".into(),
        0,
        vec![],
    );
    capture.origin = Some(
        serde_json::from_value(serde_json::json!({
            "run_id":"original-artifact-run","owner":"original-worker","epoch":3,
        }))
        .unwrap(),
    );
    files.replace_artifact_capture(capture).await.unwrap();
    let original = files
        .artifact_capture("workspace", "session-observed")
        .await
        .unwrap();
    application
        .set_resource_reference_authority(Arc::new(RecordingReferenceIndex::default()), files);
    let before = repository
        .get(&SessionId::from("session-observed"))
        .await
        .expect("before projection");

    let observed = application
        .observations
        .session_execution_observation(
            "workspace",
            &SessionId::from("session-observed"),
            Default::default(),
        )
        .await
        .expect("R1-R4 projection");
    // R8 baseline inspection is exact; a missing immutable publication is
    // explicit absence and cannot fall through to today's current Agent.
    let configuration = observed.configuration.as_ref().expect("R8 baseline");
    assert_eq!(
        configuration.environment,
        before.frozen_baseline().unwrap().environment
    );
    assert_eq!(
        configuration.baseline_fingerprint,
        before.frozen_baseline().unwrap().fingerprint.0
    );
    assert!(
        configuration.publication.is_none(),
        "R8 no invented publication"
    );
    let first_tool_source = MessageId::assistant(&run_a, 0).0;
    let second_tool_source = MessageId::assistant(&run_a, 1).0;

    assert_eq!(
        observed.artifact_capture, original,
        "R6 original capture, no Run backfill"
    );
    assert_eq!(observed.session_revision, before.revision.0, "R1");
    assert_eq!(observed.agent_id, "courseware-agent", "R1");
    assert_eq!(observed.agent_revision, Some(17), "R1");
    assert_eq!(observed.model, "deepseek-v4-pro", "R1");
    assert_eq!(
        observed.execution_model_ref, "deepseek-v4-pro-execution",
        "R1"
    );
    assert_eq!(observed.backend_ref.as_deref(), Some("acp:claude"), "R1");
    assert_eq!(
        observed.runs,
        vec![
            SessionRunExecutionObservation {
                model_operations: Vec::new(),
                run_id: run_a,
                idempotency_key: Some("command-observed".into()),
                state: RunState::Running,
                tool_uses: vec![
                    crate::SessionToolUseObservation {
                        source_message_id: first_tool_source,
                        call_id: "tool-submit".into(),
                    },
                    crate::SessionToolUseObservation {
                        source_message_id: second_tool_source,
                        call_id: "tool-submit".into(),
                    },
                ],
                model_requests: vec![SessionModelRequestObservation {
                    sequence: 3,
                    is_error: false,
                    retry_count: 1,
                }],
            },
            SessionRunExecutionObservation {
                model_operations: Vec::new(),
                run_id: run_b,
                idempotency_key: None,
                state: RunState::Ended(EndCause::NaturalEnd),
                tool_uses: Vec::new(),
                model_requests: Vec::new(),
            },
        ],
        "R1-R5"
    );
    assert_eq!(
        repository
            .get(&SessionId::from("session-observed"))
            .await
            .expect("after projection"),
        before,
        "read-only projection"
    );
}

#[tokio::test]
async fn execution_observation_fails_closed_on_scope_or_corrupt_committed_evidence() {
    // Cause/effect decision table:
    // R5 a foreign Workspace reads an existing Session => NotFound.
    // R6 no committed Thread exists => valid frozen evidence with zero Runs.
    // R7 a malformed ModelRequestCompleted payload => typed internal rejection;
    // R8 duplicate tool-use identity in one source message => typed internal
    // rejection. The same batch-local call id in different messages is covered
    // as a valid case by R5 above.
    // Neither corrupt source can become fabricated successful evidence.
    let repository = Arc::new(
        awaken_session_store::SqliteManagedSessionRepository::open_in_memory()
            .await
            .expect("session repository"),
    );
    create(repository.as_ref(), observed_session("session-empty")).await;
    create(repository.as_ref(), observed_session("session-corrupt")).await;
    create(
        repository.as_ref(),
        observed_session("session-corrupt-tool"),
    )
    .await;
    let runtime = Arc::new(RecordingAgentAdmissionRuntime::new([]));
    let run_id = RunId("run-corrupt".into());
    runtime.set_recovery_snapshot(
        "session-corrupt",
        &ThreadId("session-corrupt".into()),
        recovery_snapshot(
            "session-corrupt",
            vec![RunRecord {
                id: run_id.clone(),
                thread_id: ThreadId("session-corrupt".into()),
                state: RunState::Running,
            }],
            Vec::new(),
            vec![AuditRecord {
                sequence: 1,
                run_id,
                kind: AuditKind::ModelRequestCompleted,
                payload: serde_json::json!({ "is_error": "not-a-boolean" }),
            }],
        ),
    );
    let tool_run_id = RunId("run-corrupt-tool".into());
    runtime.set_recovery_snapshot(
        "session-corrupt-tool",
        &ThreadId("session-corrupt-tool".into()),
        recovery_snapshot(
            "session-corrupt-tool",
            vec![RunRecord {
                id: tool_run_id.clone(),
                thread_id: ThreadId("session-corrupt-tool".into()),
                state: RunState::Running,
            }],
            vec![Message::new(
                MessageId::assistant(&tool_run_id, 0),
                Role::Assistant,
                vec![
                    awaken_agent_contract::agent::content::ContentBlock::ToolUse {
                        id: "tool-duplicate".into(),
                        name: "design_submit_artifact".into(),
                        input: serde_json::json!({}),
                    },
                    awaken_agent_contract::agent::content::ContentBlock::ToolUse {
                        id: "tool-duplicate".into(),
                        name: "design_submit_artifact".into(),
                        input: serde_json::json!({}),
                    },
                ],
            )],
            vec![model_audit(1, &tool_run_id, false, 0)],
        ),
    );
    let application = application_with_runtime(
        runtime,
        repository,
        Arc::new(RecordingEnvironmentSource::default()),
    );

    assert!(
        matches!(
            application
                .observations
                .session_execution_observation(
                    "foreign",
                    &SessionId::from("session-empty"),
                    Default::default()
                )
                .await,
            Err(SessionProjectionRecoveryError::NotFound)
        ),
        "R5"
    );
    assert!(
        application
            .observations
            .session_execution_observation(
                "workspace",
                &SessionId::from("session-empty"),
                Default::default()
            )
            .await
            .expect("R6")
            .runs
            .is_empty(),
        "R6"
    );
    let Err(SessionProjectionRecoveryError::Rejected(error)) = application
        .observations
        .session_execution_observation(
            "workspace",
            &SessionId::from("session-corrupt"),
            Default::default(),
        )
        .await
    else {
        panic!("R7 malformed audit must fail closed");
    };
    assert_eq!(
        error.kind,
        awaken_runtime_contract::runs::RunErrorKind::Internal,
        "R7"
    );
    let Err(SessionProjectionRecoveryError::Rejected(error)) = application
        .observations
        .session_execution_observation(
            "workspace",
            &SessionId::from("session-corrupt-tool"),
            Default::default(),
        )
        .await
    else {
        panic!("R8 duplicate tool identity must fail closed");
    };
    assert_eq!(
        error.kind,
        awaken_runtime_contract::runs::RunErrorKind::Internal,
        "R8"
    );
}

/// Scripted exact-Run control behind the original `StreamingRuns` role.
/// Every other streaming method keeps the neutral refusal.
#[derive(Default)]
struct ExactCancelControl {
    calls: Mutex<Vec<(String, String)>>,
    error: Mutex<Option<awaken_runtime_contract::runs::RunErrorKind>>,
    on_cancel: Mutex<Option<Arc<dyn Fn() + Send + Sync>>>,
}

#[async_trait::async_trait]
impl awaken_session_execution_contract::StreamingRuns for ExactCancelControl {
    async fn cancel_session_run(
        &self,
        session_id: &SessionId,
        run_id: &RunId,
    ) -> Result<(), RunError> {
        self.calls
            .lock()
            .unwrap()
            .push((session_id.to_string(), run_id.0.clone()));
        let callback = self.on_cancel.lock().unwrap().clone();
        if let Some(callback) = callback {
            callback();
        }
        match *self.error.lock().unwrap() {
            Some(kind) => Err(RunError {
                kind,
                ..RunError::bad_request("scripted control refusal")
            }),
            None => Ok(()),
        }
    }
    async fn run_attributed(
        &self,
        agent: &str,
        thread: &str,
        content: Vec<awaken_agent_contract::agent::content::ContentBlock>,
        data_subject_id: Option<String>,
    ) -> Result<awaken_runtime_contract::runs::StepOutcome, RunError> {
        awaken_session_execution_contract::StreamingRuns::run_attributed(
            &awaken_session_execution_contract::NeutralRuntime,
            agent,
            thread,
            content,
            data_subject_id,
        )
        .await
    }
    async fn run_streaming(
        &self,
        agent: &str,
        thread: &str,
        content: Vec<awaken_agent_contract::agent::content::ContentBlock>,
        sink: Arc<dyn awaken_agent_contract::stream::sink::Sink>,
    ) -> Result<awaken_runtime_contract::runs::StepOutcome, RunError> {
        awaken_session_execution_contract::StreamingRuns::run_streaming(
            &awaken_session_execution_contract::NeutralRuntime,
            agent,
            thread,
            content,
            sink,
        )
        .await
    }
    async fn run_streaming_attributed(
        &self,
        agent: &str,
        thread: &str,
        content: Vec<awaken_agent_contract::agent::content::ContentBlock>,
        data_subject_id: Option<String>,
        sink: Arc<dyn awaken_agent_contract::stream::sink::Sink>,
    ) -> Result<awaken_runtime_contract::runs::StepOutcome, RunError> {
        awaken_session_execution_contract::StreamingRuns::run_streaming_attributed(
            &awaken_session_execution_contract::NeutralRuntime,
            agent,
            thread,
            content,
            data_subject_id,
            sink,
        )
        .await
    }
    async fn interrupt(&self, _: &str) -> Result<(), RunError> {
        panic!("exact cancellation never lowers to a Thread interrupt")
    }
    async fn rebind_model(&self, _: &str, _: &str) -> Result<(), RunError> {
        panic!("unexpected model rebind")
    }
    async fn supports_mid_conversation_system(&self, _: &str) -> Result<bool, RunError> {
        panic!("unexpected capability probe")
    }
    async fn pending_tool(
        &self,
        _: &str,
    ) -> Result<Option<awaken_runtime_contract::runs::Pending>, RunError> {
        panic!("unexpected pending-tool read")
    }
}

fn cancel_fixture(
    repo: Arc<dyn crate::SessionStore>,
    runtime: Arc<RecordingAgentAdmissionRuntime>,
    control: Arc<ExactCancelControl>,
) -> SessionApplication {
    let mut selection =
        (*crate::SessionExecutionRoles::colocated(runtime, Arc::new(NoopMcpRealizer))).clone();
    selection.streaming_runs = control;
    let probe = Arc::new(crate::ExecutionObservationProbe::default());
    SessionApplicationBuilder::new(
        crate::SessionExecutionRoles::from(selection),
        SessionPersistence::new(repo, system_clock()),
        Arc::new(RecordingEnvironmentSource::default()),
        crate::SessionExecutionAdmission::new(probe.clone(), probe.clone(), probe),
        Arc::new(awaken_ext_builtin_tools::WebToolConfigurationCompiler),
    )
    .build()
    .expect("valid exact-cancel fixture")
}

async fn cancel_exact(
    app: &SessionApplication,
    scope: &str,
    session: &str,
    run: &str,
) -> Result<(), crate::SessionProjectionRecoveryError> {
    crate::ProfiledSessionReplies::cancel_profiled_session_run_for_owner(
        app.coordination().as_ref(),
        scope,
        &SessionId::from(session),
        &RunId(run.into()),
    )
    .await
}

fn seed_cancel_snapshot(runtime: &RecordingAgentAdmissionRuntime, session: &str, state: RunState) {
    runtime.set_recovery_snapshot(
        session,
        &ThreadId(session.into()),
        recovery_snapshot(
            session,
            vec![
                RunRecord {
                    id: RunId("target".into()),
                    thread_id: ThreadId(session.into()),
                    state,
                },
                RunRecord {
                    id: RunId("new-current".into()),
                    thread_id: ThreadId(session.into()),
                    state: RunState::Running,
                },
            ],
            Vec::new(),
            Vec::new(),
        ),
    );
}

#[tokio::test]
async fn operator_exact_ack_replay_rehints_original_root_and_materializes_first_gap_without_another_receipt()
 {
    // H1 original SQLite Root accepts one full operator/key then its process
    // signal is lost (a cold App over the SAME repo/queue has no hint). H2 exact
    // Profiled replay recovers the same opref/revision BEFORE mutable Thread
    // reads (cold Runtime initially has no target), and reuses original Notify.
    // H3 once the original read source is available, the existing reconcile
    // owner materializes that first gap into exact Inbox without marking Apply.
    // Thread data is this owner's controlled fixture, not physical/PG/provider
    // execution qualification. Real Root CAS, key receipt and queue paths run.
    use awaken_dispatch_contract::{SessionRunAdmissionReads as _, SessionRunReservations as _};
    use futures_util::FutureExt as _;
    let id = SessionId::from("operator-ack-recovery");
    let repo = Arc::new(
        awaken_session_store::SqliteManagedSessionRepository::open_in_memory()
            .await
            .unwrap(),
    );
    create(repo.as_ref(), profiled_observed_session(id.as_str())).await;
    let queue = Arc::new(awaken_dispatch::MemoryDispatchStore::new(system_clock()));
    let activation = awaken_runtime_contract::RunActivation::new(
        RunId("target".into()),
        ThreadId(id.to_string()),
        awaken_runtime_contract::ExecutableAgentSnapshot::builder("test-agent")
            .model(
                awaken_runtime_contract::ModelBinding::parse("test", "model", "native")
                    .expect("valid native fixture binding"),
            )
            .build(),
        vec![Message::text(
            MessageId("original-task".into()),
            Role::User,
            "original task",
        )],
    );
    let command = awaken_session_execution_contract::AdmitSessionRun {
        session_id: id.clone(),
        agent_id: "test-agent".into(),
        operation_id: "original-start".into(),
        run_id: activation.run_id.clone(),
        messages: activation.input.clone(),
        data_subject_id: None,
        traceparent: None,
        execution_requirements: Default::default(),
        replacement: Default::default(),
        private_task_input: None,
    };
    let request = awaken_dispatch_contract::RunDispatch::new(activation)
        .for_session(ThreadId(id.to_string()))
        .with_session_command_fingerprint(command.command_fingerprint())
        .with_placement(awaken_worker_contract::PlacementRequirements::remote_required())
        .with_worker_codec_requirements()
        .with_durable_operator_requirements();
    queue.reserve_session_run(request, 30_000).await.unwrap();
    let assemble = |runtime: Arc<RecordingAgentAdmissionRuntime>| {
        let probe = Arc::new(crate::ExecutionObservationProbe::default());
        configured_application(
            runtime,
            SessionPersistence::new(repo.clone(), system_clock()),
            Arc::new(RecordingEnvironmentSource::default()),
            Default::default(),
            None,
            crate::SessionExecutionAdmission::new(queue.clone(), probe.clone(), probe),
        )
    };
    let runtime = Arc::new(RecordingAgentAdmissionRuntime::new([]));
    seed_cancel_snapshot(&runtime, id.as_str(), RunState::Running);
    let app = assemble(runtime);
    let input = awaken_agent_contract::agent::operator_input::OperatorInput::Guidance {
        text: "preserve this exact guidance".into(),
    };
    let access = app.queries.authorize("workspace", &id).await.unwrap();
    let first = app
        .event_batches
        .submit_profiled_run_operator(
            &access,
            &RunId("target".into()),
            "client-key",
            input.clone(),
        )
        .await
        .unwrap();
    let before = serde_json::to_value(repo.get(&id).await.unwrap()).unwrap();
    drop(app);
    let cold_runtime = Arc::new(RecordingAgentAdmissionRuntime::new([]));
    let cold = assemble(cold_runtime.clone());
    assert!(
        cold.lifecycle().notified().now_or_never().is_none(),
        "H1 original process signal is absent"
    );
    let access = cold.queries.authorize("workspace", &id).await.unwrap();
    let replay = cold
        .event_batches
        .submit_profiled_run_operator(&access, &RunId("target".into()), "client-key", input)
        .await
        .unwrap();
    assert_eq!(replay, first, "H2 actual immutable Root operation ref");
    assert_eq!(
        serde_json::to_value(repo.get(&id).await.unwrap()).unwrap(),
        before,
        "H2 zero Root CAS/activity"
    );
    assert!(
        cold.lifecycle().notified().now_or_never().is_some(),
        "H2 same original Notify, no new notifier"
    );
    seed_cancel_snapshot(&cold_runtime, id.as_str(), RunState::Running);
    cold.event_batches
        .drive_session_event_batches(&id, None)
        .await
        .unwrap();
    let root = repo.get(&id).await.unwrap();
    let source = awaken_session_contract::accepted_session_operator_inputs(
        &id,
        &RunId("target".into()),
        &root.event_batches,
    )
    .unwrap()
    .remove(0);
    assert_eq!(source.message_id(), Some("client-key"));
    let observed = queue
        .observe_session_operator_input(&RunId("target".into()), &source.input().operation_id)
        .await
        .unwrap();
    assert_eq!(
        observed.materialized.len(),
        1,
        "H3 exact Inbox, not only Outbox"
    );
    assert!(
        !root.event_batches[0].events[0].processed,
        "H3 materialization is not Applied"
    );
}

#[tokio::test]
async fn profiled_exact_cancel_targets_old_run_and_preserves_ack_and_replay_laws() {
    // CX1 valid profiled primary membership while a newer Run is current ->
    // only the target id reaches the original control role; ack is not terminal.
    // CX2 exact Cancelled replay -> absorbed with no second effect. CX3 natural
    // terminal -> refusal, never rewritten as Cancelled or success. CX4 a
    // foreign or missing Session stops before control.
    let repo = Arc::new(
        awaken_session_store::SqliteManagedSessionRepository::open_in_memory()
            .await
            .unwrap(),
    );
    create(repo.as_ref(), profiled_observed_session("cancel-owner")).await;
    let runtime = Arc::new(RecordingAgentAdmissionRuntime::new([]));
    let control = Arc::new(ExactCancelControl::default());
    let app = cancel_fixture(repo.clone(), runtime.clone(), control.clone());
    let id = SessionId::from("cancel-owner");
    let target = RunId("target".into());
    seed_cancel_snapshot(&runtime, id.as_str(), RunState::Running);
    let before = repo.get(&id).await.unwrap();
    for (scope, session) in [("foreign", "cancel-owner"), ("workspace", "missing")] {
        assert!(
            matches!(
                cancel_exact(&app, scope, session, "target").await,
                Err(crate::SessionProjectionRecoveryError::NotFound)
            ),
            "CX4 {scope}/{session}"
        );
    }
    assert!(control.calls.lock().unwrap().is_empty(), "CX4 no effect");
    cancel_exact(&app, "workspace", "cancel-owner", "target")
        .await
        .unwrap();
    assert_eq!(
        *control.calls.lock().unwrap(),
        vec![(id.to_string(), "target".into())]
    );
    let page = app
        .run_admissions
        .session_run_events_after(
            "workspace",
            &id,
            &target,
            Default::default(),
            Default::default(),
            0,
            false,
        )
        .await
        .unwrap();
    assert_eq!(
        page.state,
        Some(RunState::Running),
        "CX1 ack never commits a terminal"
    );
    seed_cancel_snapshot(&runtime, id.as_str(), RunState::Ended(EndCause::Cancelled));
    cancel_exact(&app, "workspace", "cancel-owner", "target")
        .await
        .unwrap();
    assert_eq!(control.calls.lock().unwrap().len(), 1, "CX2");
    seed_cancel_snapshot(&runtime, id.as_str(), RunState::Ended(EndCause::NaturalEnd));
    assert!(
        matches!(
            cancel_exact(&app, "workspace", "cancel-owner", "target").await,
            Err(crate::SessionProjectionRecoveryError::Rejected(_))
        ),
        "CX3"
    );
    assert_eq!(control.calls.lock().unwrap().len(), 1);
    assert_eq!(
        repo.get(&id).await.unwrap(),
        before,
        "no Session/receipt/Run-state side store"
    );
}

#[tokio::test]
async fn profiled_exact_cancel_race_absorbs_only_the_exact_cancelled_postcondition() {
    // CX5 the target changes after the first read and control refuses: only
    // an exact committed Cancelled postcondition acknowledges a BadRequest or
    // Conflict refusal. A natural terminal, an unavailable reread, an absent
    // precommit Run, or an Unavailable/Internal control fault keeps the
    // original control error.
    use awaken_runtime_contract::runs::RunErrorKind as Kind;
    for (after, outage, control_error, expected) in [
        (Some(EndCause::Cancelled), false, Kind::Conflict, None),
        (Some(EndCause::Cancelled), false, Kind::BadRequest, None),
        (
            Some(EndCause::NaturalEnd),
            false,
            Kind::Conflict,
            Some(Kind::Conflict),
        ),
        (
            Some(EndCause::Cancelled),
            true,
            Kind::Conflict,
            Some(Kind::Conflict),
        ),
        (None, false, Kind::BadRequest, Some(Kind::BadRequest)),
        (
            Some(EndCause::Cancelled),
            false,
            Kind::Unavailable,
            Some(Kind::Unavailable),
        ),
        (
            Some(EndCause::Cancelled),
            false,
            Kind::Internal,
            Some(Kind::Internal),
        ),
    ] {
        let repo = Arc::new(
            awaken_session_store::SqliteManagedSessionRepository::open_in_memory()
                .await
                .unwrap(),
        );
        create(repo.as_ref(), profiled_observed_session("cancel-race")).await;
        let runtime = Arc::new(RecordingAgentAdmissionRuntime::new([]));
        if after.is_some() {
            seed_cancel_snapshot(&runtime, "cancel-race", RunState::Running);
        }
        let control = Arc::new(ExactCancelControl::default());
        *control.error.lock().unwrap() = Some(control_error);
        let update = runtime.clone();
        let committed = after.clone();
        *control.on_cancel.lock().unwrap() = Some(Arc::new(move || {
            if let Some(after) = committed.clone() {
                seed_cancel_snapshot(&update, "cancel-race", RunState::Ended(after));
            }
            update
                .exact_recovery_unavailable
                .store(outage, Ordering::SeqCst);
        }));
        let app = cancel_fixture(repo, runtime, control.clone());
        let result = cancel_exact(&app, "workspace", "cancel-race", "target").await;
        match expected {
            None => assert!(result.is_ok(), "{after:?} {control_error:?}"),
            Some(kind) => assert!(
                matches!(
                    &result,
                    Err(crate::SessionProjectionRecoveryError::Rejected(error)) if error.kind == kind
                ),
                "{after:?} outage={outage} {control_error:?}: {result:?}"
            ),
        }
        assert_eq!(
            *control.calls.lock().unwrap(),
            vec![("cancel-race".into(), "target".into())]
        );
    }
}

// New source capability is explicitly absent in this original read-only
// fixture. Ordinary observation tests retain their exact feed/counter behavior;
// an Operator cannot acquire materialization authority from a fake empty read.
#[cfg(test)]
#[async_trait::async_trait]
impl awaken_dispatch_contract::SessionRunAdmissionReads for ObservedDispatchFeed {
    async fn observe_session_operator_input(
        &self,
        _: &awaken_agent_contract::RunId,
        _: &str,
    ) -> Result<
        awaken_dispatch_contract::SessionOperatorInputObservation,
        awaken_dispatch_contract::DispatchError,
    > {
        Err(awaken_dispatch_contract::DispatchError::Rejected(
            "read-only fixture has no operator source".into(),
        ))
    }
    async fn observe_session_resume_input(
        &self,
        _: &awaken_agent_contract::RunId,
        _: &str,
        _: &str,
    ) -> Result<
        Option<awaken_dispatch_contract::SessionResumeInputObservation>,
        awaken_dispatch_contract::DispatchError,
    > {
        Err(awaken_dispatch_contract::DispatchError::Rejected(
            "read-only fixture has no delivery source".into(),
        ))
    }
    async fn observe_session_run_admission(
        &self,
        _: &awaken_agent_contract::RunId,
    ) -> Result<
        awaken_dispatch_contract::SessionRunAdmissionObservation,
        awaken_dispatch_contract::DispatchError,
    > {
        Err(awaken_dispatch_contract::DispatchError::Rejected(
            "read-only fixture has no frozen Run source".into(),
        ))
    }
}
#[cfg(test)]
#[async_trait::async_trait]
impl awaken_dispatch_contract::Outbox for ObservedDispatchFeed {
    async fn stage(
        &self,
        _: awaken_dispatch_contract::PendingInput,
    ) -> Result<bool, awaken_dispatch_contract::DispatchError> {
        Err(awaken_dispatch_contract::DispatchError::Rejected(
            "read-only fixture cannot stage accepted input".into(),
        ))
    }
    async fn relay(&self) -> Result<usize, awaken_dispatch_contract::DispatchError> {
        Err(awaken_dispatch_contract::DispatchError::Rejected(
            "read-only fixture cannot relay input".into(),
        ))
    }
}

#[tokio::test]
async fn execution_observation_retains_only_an_active_named_primary_admission_before_runtime_commit()
 {
    // DT-PRECOMMIT: P1 exact named primary admission + active epoch + complete
    // Root history, with no Runtime Run -> coordinate only, never Running.
    // P2 retired epoch; P3 child Thread; P4 unrelated named operation;
    // P5 multiple primary admissions; P6 anonymous/incomplete history;
    // P7 legacy absent history -> no guessed coordinate. P8 foreign Workspace
    // still fails at the original owner check. Every read leaves the Root exact.
    let repository = Arc::new(
        awaken_session_store::SqliteManagedSessionRepository::open_in_memory()
            .await
            .unwrap(),
    );
    let application = application_with_runtime(
        Arc::new(RecordingAgentAdmissionRuntime::new([])),
        repository.clone(),
        Arc::new(RecordingEnvironmentSource::default()),
    );
    for rule in [
        "primary",
        "retired",
        "child",
        "unrelated",
        "multiple",
        "anonymous",
        "legacy",
    ] {
        let id = format!("precommit-{rule}");
        let old = observed_session(&id);
        let mut session = if rule == "legacy" {
            old
        } else {
            PersistedSession::frozen_with_budget(
                id.as_str(),
                old.frozen_baseline().unwrap().clone(),
                old.resources,
                old.mcp,
                old.title,
                old.metadata,
                old.tools,
                old.budget,
            )
        };
        let run = RunId(format!("{id}-run"));
        let thread = ThreadId(if rule == "child" {
            format!("{id}-child")
        } else {
            id.clone()
        });
        let operation = if rule == "unrelated" {
            "another-activity-owner".into()
        } else {
            awaken_session_execution_contract::session_run_activity_operation_id(
                &session.session_id,
                &run,
            )
        };
        let mut aggregate = crate::mutation::aggregate_from_snapshot(session).unwrap();
        assert!(matches!(
            aggregate
                .activity()
                .open(None, true, false, 1, 0, Some((&operation, &thread, &run))),
            awaken_session_contract::SessionActivityAdmissionPlan::Open(_)
        ));
        if rule == "retired" {
            assert_eq!(aggregate.activity().settle_activity_epoch(1), Some(true));
        }
        if rule == "multiple" || rule == "anonymous" {
            let second = RunId(format!("{id}-second"));
            let second_operation =
                awaken_session_execution_contract::session_run_activity_operation_id(
                    &aggregate.session_id,
                    &second,
                );
            let source =
                (rule == "multiple").then_some((second_operation.as_str(), &thread, &second));
            assert!(matches!(
                aggregate.activity().open(None, true, false, 2, 0, source),
                awaken_session_contract::SessionActivityAdmissionPlan::Open(_)
            ));
        }
        session = aggregate.into_snapshot();
        create(repository.as_ref(), session.clone()).await;
        let before = repository.get(&SessionId::from(id.as_str())).await.unwrap();
        let observation = application
            .observations
            .session_execution_observation(
                "workspace",
                &SessionId::from(id.as_str()),
                Default::default(),
            )
            .await
            .unwrap();
        assert!(
            observation.runs.is_empty(),
            "{rule}: no synthetic Runtime Run"
        );
        assert_eq!(
            observation.primary_activity_run_id,
            (rule == "primary").then_some(run),
            "{rule}"
        );
        assert_eq!(
            repository.get(&SessionId::from(id.as_str())).await.unwrap(),
            before,
            "{rule}: read only"
        );
        assert!(
            matches!(
                application
                    .observations
                    .session_execution_observation(
                        "foreign",
                        &SessionId::from(id.as_str()),
                        Default::default()
                    )
                    .await,
                Err(SessionProjectionRecoveryError::NotFound)
            ),
            "{rule}: original owner authorization"
        );
    }
}
