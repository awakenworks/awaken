// @formal evidence session.runtime_projection_distinguishes_pending_resolving_and_processed_tools_and_fails_closed
// @formal evidence session.runtime_projection_equal_source_and_content_is_a_read_without_cache_write_or_broadcast
// @formal evidence session.runtime_projection_failed_refresh_stutters_warm_state
// @formal evidence session.runtime_projection_historical_pending_precedes_terminal_projection
// @formal evidence session.runtime_projection_stale_writer_never_rolls_back_visible_result
// @formal evidence session.runtime_projection_success_advances_result_and_checkpoint_to_the_observed_source_prefix
// @formal evidence session_event_batch.exact_retry_replays_and_changed_retry_conflicts
// @formal evidence session_event_batch.idempotency_key_appends_at_most_once
// @formal evidence tool_result.pending_commit_coordinate_is_exact
// @formal evidence tool_result.terminal_run_rejects_late_result
// awaken-allow(file-limit-ceiling): 13018 (legacy oversized test file: split, never grow)
use awaken_session_contract::{LifecycleOutbox as _, SessionRepositoryReads};
use awaken_session_execution_contract::ThreadReads as _;
use awaken_session_types::SessionId;
mod activation_failure_time;
mod admission_boundaries;
mod assistant_identity_pages;
mod lifecycle_runtime;
mod outcome_preview_boundary;
mod terminal_reply_receipts;
use lifecycle_runtime::LifecycleRuntime;
mod budget_reach;
mod cancelled_model;
mod damaged_await_health;
mod hitl_frontier;
mod outcome_order;
mod pagination;
mod prefix_monotonicity;
mod refresh_failure;
mod replica_switch;
mod reply_coordinates;
mod sse_refresh;
mod timeline_scenarios;
mod tool_occurrences;
mod warm_cold_equivalence;

use super::*;
use crate::state::test_support::{RehydrateFake, ephemeral_session_repo};
use async_trait::async_trait;
use awaken_agent_contract::agent::awaiting::PermissionDecision;
use awaken_agent_contract::agent::message::{Id as MessageId, Message, Role};
use awaken_agent_contract::agent::run::{EndCause, Id as RunId, RunState};
use awaken_agent_contract::agent::thread::Id as ThreadId;
use awaken_agent_contract::{RunLifecycleCursor, RunLifecycleEvent, encode_run_lifecycle_cursor};
use awaken_managed_session_events::{
    budget_reach_close_cursor, budget_reach_projection_close_cursor,
    message_projection_ordinal_bound,
};
use awaken_runtime_contract::runs::{Pending, RunError};

use awaken_session_execution_contract::OutcomeIteration;
use awaken_session_execution_contract::SessionRuns;
use awaken_tool_contract::tool_batch::ToolBatch;
use axum::body::Body;
use axum::http::{Request, StatusCode};
use http_body_util::BodyExt;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use tower::ServiceExt as _;

#[tokio::test]
async fn indeterminate_root_projects_one_standard_error_across_warm_and_cold_reads() {
    // A7.4: committed Indeterminate, repeated warm read, cold reconstruction.
    // E1 one stable session.error unknown_error/terminal before terminal idle;
    // E2 identical event identity and payload, without resending the Run.
    // This closes the silent end_turn projection of a watchdog-abandoned model.
    let runtime = LifecycleRuntime::default();
    let repository = Arc::new(ephemeral_session_repo().await);
    let warm = {
        let session_fixture_runtime = runtime.clone();
        let session_fixture_clock = awaken_time::system_clock();
        crate::state::test_support::managed_state_from_parts(
            std::sync::Arc::new(session_fixture_runtime),
            None,
            repository.clone(),
            awaken_protocol_managed_testkit::environment_fixture(session_fixture_clock.clone())
                .execution,
            session_fixture_clock,
            std::sync::Arc::new(awaken_ext_builtin_tools::WebToolConfigurationCompiler),
        )
    };
    let session = warm
        .create_session(
            serde_json::from_value(serde_json::json!({
                "agent":"coder", "environment_id":"env_default"
            }))
            .unwrap(),
            awaken_tenancy::DEFAULT_WORKSPACE_ID,
        )
        .await
        .unwrap();
    warm.reconcile_session_realizations().await;
    let run = RunId("unconfirmed-model".into());
    let activity = warm
        .application
        .activities()
        .begin_activity(&SessionId::from(&session.id))
        .await
        .unwrap();
    runtime.lifecycle.lock().unwrap().extend([
        lifecycle(
            1,
            &session.id,
            &run,
            RunLifecycleEventKind::Running,
            RunState::Running,
        ),
        lifecycle(
            2,
            &session.id,
            &run,
            RunLifecycleEventKind::Failed,
            RunState::Ended(EndCause::Indeterminate),
        ),
    ]);
    warm.application
        .lifecycle()
        .settle_activity_observed(
            &SessionId::from(&session.id),
            activity.activity_epoch,
            Some(awaken_session_contract::SessionRuntimeIntervalObservation {
                activity_epoch: activity.activity_epoch,
                thread_id: ThreadId(session.id.clone()),
                run_id: run,
                lifecycle_cursor: lifecycle_cursor(2),
                source_commit_cursor: 2,
            }),
            None,
        )
        .await
        .unwrap();
    let cold = {
        let session_fixture_runtime = runtime;
        let session_fixture_clock = awaken_time::system_clock();
        crate::state::test_support::managed_state_from_parts(
            std::sync::Arc::new(session_fixture_runtime),
            None,
            repository,
            awaken_protocol_managed_testkit::environment_fixture(session_fixture_clock.clone())
                .execution,
            session_fixture_clock,
            std::sync::Arc::new(awaken_ext_builtin_tools::WebToolConfigurationCompiler),
        )
    };
    let mut previous = None;
    for state in [&warm, &warm, &cold] {
        state.refresh_committed_events(&session.id).await.unwrap();
        let events = state
            .list_events(&session.id, None, None, false)
            .unwrap()
            .data;
        let errors: Vec<_> = events
            .iter()
            .filter(|event| matches!(event.kind, OutboundKind::SessionError { .. }))
            .collect();
        assert_eq!(errors.len(), 1);
        let wire = serde_json::to_value(errors[0]).unwrap();
        assert_eq!(wire["error"]["type"], "unknown_error");
        assert_eq!(wire["error"]["retry_status"]["type"], "terminal");
        if let Some(previous) = &previous {
            assert_eq!(&wire, previous);
        }
        previous = Some(wire);
        let error_index = events
            .iter()
            .position(|event| matches!(event.kind, OutboundKind::SessionError { .. }))
            .unwrap();
        let idle_index = events
            .iter()
            .position(|event| matches!(event.kind, OutboundKind::SessionStatusIdle { .. }))
            .unwrap();
        assert!(error_index < idle_index);
    }
}

#[tokio::test]
async fn shared_history_page_preserves_filtered_cursor_contract_with_large_payloads() {
    // C1 ascending/descending; C2 filtered/unfiltered; C3 empty/known/unknown
    // cursor; C4 limit 0/1/2/50. E1 complete ordered traversal without repeats;
    // E2 next_page exists iff more matching records; E3 unknown OR filtered-out
    // cursor is an error; E4 primary Thread and Session use one projection.
    // P1=C1*C2*C4=>E1+E2; P2=unknown=>E3; P3=filtered-out=>E3; P4=>E4.
    // Large payloads complement the borrowed-allocation assertion in threads.rs.
    let state = ManagedState::new(LifecycleRuntime::default()).await;
    let session = state
        .create_session(
            serde_json::from_value(serde_json::json!({
                "agent": "coder", "environment_id": "env_default"
            }))
            .unwrap(),
            awaken_tenancy::DEFAULT_WORKSPACE_ID,
        )
        .await
        .unwrap();
    state.reconcile_session_realizations().await;
    state
        .publish_projection_update(&session.id, |record| {
            record.events = (0..12)
                .map(|i| Event {
                    id: format!("evt-{i}"),
                    processed_at: None,
                    kind: OutboundKind::AgentMessage {
                        content: vec![ContentBlock::text("x".repeat(64 * 1024))],
                    },
                })
                .collect();
            Ok(())
        })
        .unwrap();
    for descending in [false, true] {
        for filtered in [false, true] {
            for limit in [0, 1, 2, 50] {
                let include = |event: &Event| {
                    !filtered || event.id[4..].parse::<usize>().unwrap().is_multiple_of(2)
                };
                let mut expected: Vec<_> = (0..12)
                    .filter(|i| !filtered || i % 2 == 0)
                    .map(|i| format!("evt-{i}"))
                    .collect();
                if descending {
                    expected.reverse();
                }
                let mut cursor = None;
                let mut actual = Vec::new();
                for _ in 0..13 {
                    let page = state
                        .list_events_filtered(
                            &session.id,
                            cursor.as_deref(),
                            Some(limit),
                            descending,
                            include,
                        )
                        .unwrap();
                    actual.extend(page.data.iter().map(|event| event.id.clone()));
                    assert_eq!(page.next_page.is_some(), actual.len() < expected.len());
                    cursor = page.next_page;
                    if cursor.is_none() {
                        break;
                    }
                }
                assert_eq!(actual, expected, "P1 {descending}/{filtered}/{limit}");
                assert!(
                    state
                        .list_events_filtered(
                            &session.id,
                            Some("missing"),
                            Some(limit),
                            descending,
                            include
                        )
                        .is_err()
                );
                if filtered {
                    assert!(
                        state
                            .list_events_filtered(
                                &session.id,
                                Some("evt-1"),
                                Some(limit),
                                descending,
                                include
                            )
                            .is_err()
                    );
                }
            }
        }
    }
    let primary = super::super::threads::public_thread_id(&session.id, &session.id);
    let session_page = state
        .list_events(&session.id, Some("evt-3"), Some(2), false)
        .unwrap();
    let thread_page = state
        .list_thread_events(&session.id, &primary, Some("evt-3"), Some(2))
        .unwrap();
    assert_eq!(
        serde_json::to_value(session_page).unwrap(),
        serde_json::to_value(thread_page).unwrap()
    );
}

async fn persist_batch_projection_anchors(
    state: &ManagedState,
    session_id: &str,
    batch_id: &str,
    source_commit_cursors: &[u64],
) {
    let mut session = state
        .roles
        .roots
        .session(&SessionId::from(session_id))
        .await
        .expect("load Session root");
    let batch = session
        .event_batches
        .iter_mut()
        .find(|batch| batch.batch_id == batch_id)
        .expect("retained test batch");
    assert_eq!(batch.events.len(), source_commit_cursors.len());
    for (entry, source_commit_cursor) in batch
        .events
        .iter_mut()
        .zip(source_commit_cursors.iter().copied())
    {
        entry.projection_anchor = Some(awaken_session_contract::SessionEventProjectionAnchor {
            source_commit_cursor,
        });
        entry.processed = true;
    }
    let owner = state
        .application
        .mutations()
        .owner(&SessionId::from(session_id))
        .await
        .expect("owner");
    let _fixture = state
        .application
        .mutations()
        .commit_session_snapshot_with_outcome(
            &owner,
            awaken_session_contract::SessionAggregate::try_from(session)
                .expect("valid test snapshot"),
            &format!("test-projection-anchor-{batch_id}"),
            Vec::new(),
        )
        .await
        .expect("commit projection anchors");
}

#[test]
fn committed_message_ordinal_search_is_bounded_by_its_source_message() {
    // Cause/effect graph: C1 one Assistant Message contains thinking, visible
    // text, and two tool blocks; C2 its Session may already contain an
    // arbitrarily large unrelated Event prefix. Effects: E1 the canonical
    // encoder can emit at most content-block count + thinking + message; E2 the
    // canonical ordering search is independent of the Session Event count.
    // Decision table: R1(C1,!C2)->bound=6; R2(C1,C2)->the same bound=6. The
    // existing warm/cold canonical payload tests cover semantic equality; this
    // rule guards the complexity constraint that prevents list_events from
    // starving the Worker heartbeat while holding the Session projection lock.
    let message = Message::new(
        MessageId("bounded-ordinal-source".into()),
        Role::Assistant,
        vec![
            ContentBlock::Thinking {
                text: "reason".into(),
                signature: None,
            },
            ContentBlock::text("answer"),
            ContentBlock::ToolUse {
                id: "call-a".into(),
                name: "tool-a".into(),
                input: serde_json::json!({}),
            },
            ContentBlock::ToolUse {
                id: "call-b".into(),
                name: "tool-b".into(),
                input: serde_json::json!({}),
            },
        ],
    );

    let bound = message_projection_ordinal_bound(&message);
    let encoded = crate::project::project_messages(std::slice::from_ref(&message), None);
    assert_eq!(bound, 6, "R1/R2 E1+E2");
    assert!(
        encoded.len() <= bound,
        "R1/R2 canonical encoder respects E1"
    );
}

#[tokio::test]
async fn interrupt_freezes_a_committed_child_before_the_managed_projection_catches_up() {
    // Cause/effect graph: C1 the disposable Managed cache still contains only
    // the primary Thread; C2 committed Runtime truth already contains the child
    // relationship and Running Run; C3 a selector-free interrupt is admitted.
    // Effects: E1 C1 cannot hide C2; E2 the frozen command contains primary plus
    // that exact child once; E3 no projection refresh or second target ledger is
    // required. Decision table: IC1=C1+C2+C3=>E1+E2+E3. The real Advisor E2E
    // covers the same window while the provider request is in flight.
    let runtime = awaken_protocol_managed_testkit::CoordinatedRuntimeFake::default();
    runtime.defer_child_completion();
    let state = ManagedState::new(runtime.clone()).await;
    let session = state
        .create_session(
            serde_json::from_value(serde_json::json!({
                "agent":"coder", "environment_id":"env_default"
            }))
            .unwrap(),
            awaken_tenancy::DEFAULT_WORKSPACE_ID,
        )
        .await
        .expect("IC1 Session");
    SessionRuns::run(
        &runtime,
        "coder",
        &session.id,
        vec![ContentBlock::text("coordinate")],
    )
    .await
    .expect("IC1 committed child relationship");
    assert_eq!(
        state
            .list_threads(&session.id)
            .expect("IC1 stale list")
            .len(),
        1,
        "IC1/C1 only the primary projection is visible"
    );
    let (links, snapshots) = state
        .coordinated_projection_prefix(&session.id, None)
        .await
        .expect("IC1 committed coordinated prefix");
    let targets = ManagedState::interrupt_targets(&session.id, None, &links, &snapshots)
        .expect("IC1 frozen targets");
    assert_eq!(
        targets,
        vec![
            SessionThreadTarget::Primary,
            SessionThreadTarget::Child(ThreadId(
                awaken_protocol_managed_testkit::CoordinatedRuntimeFake::CHILD_THREAD_ID.into(),
            )),
        ],
        "IC1/E1-E3"
    );
}

#[test]
fn durable_inbound_projection_uses_only_session_root_provenance() {
    // Constraints/invariants: committed Session, Run, and transcript facts are the only durable
    // truth; live, warm, and cold projections may not diverge or mint a second lifecycle.
    // Decision rule: evaluate every labeled cause partition in this test; each matching rule
    // selects only its stated effect and preserves the authority constraint.
    /* Cause/effect graph. Causes: C1 a complete root-owned User/System
     * batch is retained; C2 each entry is queued/processed; C3 projection
     * is repeated after a cold rebuild. Effects: E1 every accepted DTO is
     * reconstructed in batch ordinal order; E2 `processed_at` follows only
     * the root marker; E3 ids are stable across C3. Decision table: R1
     * C1+queued=>pending-suffix+null; R2 mark exact entries=>E1+timestamp; R3 replay
     * unchanged root=>E3. Thread transcript roles/ids deliberately do not
     * reconstruct the original public DTO. */
    let session_id = "session-durable-input";
    let batch_id = "initial:create-key";
    let mut batch = awaken_session_contract::SessionEventBatch::compile(
        &awaken_session_types::SessionId::from(session_id),
        batch_id,
        vec![
            SessionEventInput::UserMessage {
                content: vec![ContentBlock::text("first")],
            },
            SessionEventInput::UserMessage {
                content: vec![ContentBlock::text("second")],
            },
            SessionEventInput::SystemMessage {
                content: vec![ContentBlock::text("context")],
            },
        ],
    )
    .expect("R1 accepted batch");
    let queued = durable_inbound_projections(session_id, std::slice::from_ref(&batch));
    assert!(
        queued.is_empty(),
        "R1 an unadmitted plan is not public history"
    );
    batch
        .anchor_admission_projection(awaken_session_contract::SessionEventProjectionAnchor {
            source_commit_cursor: 0,
        })
        .unwrap();
    let pending = inbound_projections(
        session_id,
        std::slice::from_ref(&batch),
        InboundProjectionView::DurableHistory,
    );
    assert_eq!(
        pending.len(),
        3,
        "R1 pending suffix retains every accepted DTO"
    );
    assert!(
        pending
            .iter()
            .all(|projection| projection.event.processed_at.is_none()),
        "R1 pending suffix preserves the unprocessed marker"
    );
    let operation_ids = batch
        .events
        .iter()
        .map(|entry| entry.event.operation_id().to_string())
        .collect::<Vec<_>>();
    for (ordinal, operation_id) in operation_ids.iter().enumerate() {
        batch
            .mark_processed(
                operation_id,
                awaken_session_contract::SessionEventProjectionAnchor {
                    source_commit_cursor: ordinal as u64 + 1,
                },
                1_700_000_000_000,
            )
            .expect("R2 exact marker");
    }
    let committed = durable_inbound_projections(session_id, &[batch.clone()]);
    assert_eq!(
        committed
            .iter()
            .map(|projection| projection.event.type_str())
            .collect::<Vec<_>>(),
        vec!["user.message", "user.message", "system.message"],
        "R4/E4"
    );
    assert!(
        committed
            .iter()
            .all(|projection| projection.event.processed_at.is_some()),
        "R1+R2/E2"
    );
    assert_eq!(
        committed[2].event.id,
        durable_inbound_event_id(session_id, &operation_ids[2]),
        "R2/E3"
    );
    assert_eq!(
        committed
            .iter()
            .map(|projection| projection.event.id.as_str())
            .collect::<Vec<_>>(),
        durable_inbound_projections(session_id, &[batch])
            .iter()
            .map(|projection| projection.event.id.as_str())
            .collect::<Vec<_>>(),
        "R3/E3"
    );
}

#[tokio::test]
async fn pending_tail_does_not_hide_processed_interrupt_history() {
    // Cause/effect graph: C1 a closed Runtime interval precedes admission; C2 a
    // User command is accepted and remains effect-pending; C3 a later Interrupt
    // is accepted and receives its effect anchor; C4 projection is warm or cold.
    // Effects: E1 C1 remains public instead of being blocked by C2; E2 both
    // receipts keep admission order, with processed_at only on C3; E3 the later
    // effect anchor does not relocate either receipt; E4 warm/cold agree.
    //
    // | Rule | C1 pending | C2 anchored | C3 | Expected |
    // |---|---|---|---|---|
    // | P1 | T | T | warm | E1 + E2 + E3 |
    // | P2 | T | T | cold | E1 + E2 + E3 + E4 |
    let runtime = LifecycleRuntime::default();
    let repository = Arc::new(ephemeral_session_repo().await);
    let warm = {
        let session_fixture_runtime = runtime.clone();
        let session_fixture_clock = awaken_time::system_clock();
        crate::state::test_support::managed_state_from_parts(
            std::sync::Arc::new(session_fixture_runtime),
            None,
            repository.clone(),
            awaken_protocol_managed_testkit::environment_fixture(session_fixture_clock.clone())
                .execution,
            session_fixture_clock,
            std::sync::Arc::new(awaken_ext_builtin_tools::WebToolConfigurationCompiler),
        )
    };
    let session = warm
        .create_session(
            serde_json::from_value(serde_json::json!({
                "agent":"coder", "environment_id":"env_default"
            }))
            .unwrap(),
            awaken_tenancy::DEFAULT_WORKSPACE_ID,
        )
        .await
        .unwrap();
    warm.reconcile_session_realizations().await;
    let prior_run = RunId("prior-runtime-history".into());
    let activity = warm
        .application
        .activities()
        .begin_activity(&SessionId::from(&session.id))
        .await
        .unwrap();
    runtime.lifecycle.lock().unwrap().extend([
        lifecycle(
            1,
            &session.id,
            &prior_run,
            RunLifecycleEventKind::Running,
            RunState::Running,
        ),
        lifecycle(
            2,
            &session.id,
            &prior_run,
            RunLifecycleEventKind::Completed,
            RunState::Ended(EndCause::NaturalEnd),
        ),
    ]);
    warm.application
        .lifecycle()
        .settle_activity_observed(
            &SessionId::from(&session.id),
            activity.activity_epoch,
            Some(awaken_session_contract::SessionRuntimeIntervalObservation {
                activity_epoch: activity.activity_epoch,
                thread_id: ThreadId(session.id.clone()),
                run_id: prior_run,
                lifecycle_cursor: lifecycle_cursor(2),
                source_commit_cursor: 2,
            }),
            None,
        )
        .await
        .unwrap();
    let user = warm
        .application
        .event_batches()
        .append_owned_session_event_batch(
            &awaken_session_application::SessionRootReads::authorize(
                &*warm.application.queries(),
                &warm.resolve_owner(&session.id).await.unwrap().unwrap(),
                &SessionId::from(&session.id),
            )
            .await
            .unwrap(),
            vec![SessionEventInput::UserMessage {
                content: vec![ContentBlock::text("queued")],
            }],
            None,
            None,
            None,
        )
        .await
        .unwrap()
        .into_batch()
        .expect("this fixture requires a retained Event batch");
    warm.refresh_committed_events(&session.id).await.unwrap();
    let issued_prefix = warm
        .list_events(&session.id, None, None, false)
        .unwrap()
        .data
        .into_iter()
        .map(|event| event.id)
        .collect::<Vec<_>>();
    assert_eq!(
        issued_prefix.last(),
        Some(&durable_inbound_event_id(
            &session.id,
            user.events[0].event.operation_id(),
        )),
        "P1/E1+E2 issued prefix ends at pending admission"
    );
    let interrupt = warm
        .application
        .event_batches()
        .append_owned_session_event_batch(
            &awaken_session_application::SessionRootReads::authorize(
                &*warm.application.queries(),
                &warm.resolve_owner(&session.id).await.unwrap().unwrap(),
                &SessionId::from(&session.id),
            )
            .await
            .unwrap(),
            vec![SessionEventInput::Interrupt(SessionEventInterrupt {
                requested_target: None,
                targets: vec![SessionThreadTarget::Primary],
            })],
            None,
            None,
            None,
        )
        .await
        .unwrap()
        .into_batch()
        .expect("this fixture requires a retained Event batch");
    persist_batch_projection_anchors(&warm, &session.id, &interrupt.batch_id, &[7]).await;

    warm.refresh_committed_events(&session.id).await.unwrap();
    let warm_events = warm
        .list_events(&session.id, None, None, false)
        .unwrap()
        .data;
    let user_index = warm_events
        .iter()
        .position(|event| event.type_str() == "user.message")
        .expect("P1/E2 User receipt");
    let interrupt_index = warm_events
        .iter()
        .position(|event| event.type_str() == "user.interrupt")
        .expect("P1/E2 Interrupt receipt");
    assert_eq!(
        warm_events
            .iter()
            .take(issued_prefix.len())
            .map(|event| event.id.as_str())
            .collect::<Vec<_>>(),
        issued_prefix.iter().map(String::as_str).collect::<Vec<_>>(),
        "P1/E3 later effect preserves every issued cursor"
    );
    assert!(user_index > 0, "P1/E1 Runtime prefix remains public");
    assert!(user_index < interrupt_index, "P1/E2+E3 admission order");
    assert!(
        warm_events[user_index].processed_at.is_none(),
        "P1/E2 pending marker"
    );
    assert!(
        warm_events[interrupt_index].processed_at.is_some(),
        "P1/E2 processed marker"
    );

    let cold = {
        let session_fixture_runtime = runtime;
        let session_fixture_clock = awaken_time::system_clock();
        crate::state::test_support::managed_state_from_parts(
            std::sync::Arc::new(session_fixture_runtime),
            None,
            repository,
            awaken_protocol_managed_testkit::environment_fixture(session_fixture_clock.clone())
                .execution,
            session_fixture_clock,
            std::sync::Arc::new(awaken_ext_builtin_tools::WebToolConfigurationCompiler),
        )
    };
    cold.refresh_committed_events(&session.id).await.unwrap();
    assert_eq!(
        cold.list_events(&session.id, None, None, false)
            .unwrap()
            .data,
        warm_events,
        "P2/E1+E2+E3+E4"
    );
}

struct AdvisorProfile;

fn native_test_agent_snapshot(
    agent_id: &str,
    model_ref: &str,
    backend_ref: &str,
    source_revision: u64,
) -> awaken_runtime_contract::ExecutableAgentSnapshot {
    let mut snapshot = awaken_runtime_contract::ExecutableAgentSnapshot::builder(agent_id)
        .model(awaken_runtime_contract::resolved::ModelBinding::new(
            agent_id,
            model_ref,
            backend_ref,
        ))
        .build();
    snapshot.metadata.source.revision = source_revision;
    snapshot
}

#[derive(Clone, Copy)]
enum FrozenTestToolFamily {
    Custom,
    AgentAlwaysAllow,
    AgentAlwaysAsk,
}

/// One config-plane fixture for tests that need to prove Managed tool-event
/// family selection. The Session/child Agent snapshots remain the only
/// classification input; Runtime capability fields are deliberately not a
/// parallel declaration source.
struct FrozenToolFamilyProfiles {
    profiles: std::collections::HashMap<
        String,
        awaken_executable_agent_contract::ExecutableAgentSessionProfile,
    >,
}

impl FrozenToolFamilyProfiles {
    fn native_roster(root_agent_id: &str, delegates: &[&str]) -> Self {
        let mut profiles = std::collections::HashMap::new();
        for agent_id in std::iter::once(root_agent_id).chain(delegates.iter().copied()) {
            let mut profile = awaken_executable_agent_contract::ExecutableAgentSessionProfile {
                name: Some(agent_id.to_string()),
                source_revision: 1,
                model: Some("test-model".into()),
                execution_model_ref: Some("test-model".into()),
                backend_ref: "native".into(),
                ..Default::default()
            };
            if agent_id == root_agent_id {
                profile.delegates = delegates
                    .iter()
                    .map(
                        |delegate| awaken_executable_agent_contract::ExecutableAgentDelegate {
                            agent_id: (*delegate).to_string(),
                            source_revision: Some(1),
                        },
                    )
                    .collect();
            }
            profiles.insert(agent_id.to_string(), profile);
        }
        Self { profiles }
    }

    fn uniform(
        root_agent_id: &str,
        delegates: &[&str],
        family: FrozenTestToolFamily,
        tool_name: &str,
    ) -> Self {
        let mut fixture = Self::native_roster(root_agent_id, delegates);
        for profile in fixture.profiles.values_mut() {
            match family {
                FrozenTestToolFamily::Custom => {
                    profile.client_tools = vec![awaken_agent_contract::ClientToolDescriptor {
                        name: tool_name.to_string(),
                        description: format!("test client tool {tool_name}"),
                        input_schema: serde_json::json!({"type":"object"}),
                    }];
                }
                FrozenTestToolFamily::AgentAlwaysAllow | FrozenTestToolFamily::AgentAlwaysAsk => {
                    profile.toolsets = vec![awaken_agent_contract::ToolsetPolicy {
                        source: awaken_agent_contract::ToolsetSource::Agent,
                        default: awaken_agent_contract::ToolExecutionPolicy {
                            enabled: true,
                            permission: match family {
                                FrozenTestToolFamily::AgentAlwaysAsk => {
                                    awaken_agent_contract::ToolPermissionRequirement::AlwaysAsk
                                }
                                FrozenTestToolFamily::AgentAlwaysAllow => {
                                    awaken_agent_contract::ToolPermissionRequirement::AlwaysAllow
                                }
                                FrozenTestToolFamily::Custom => unreachable!(),
                            },
                        },
                        overrides: Vec::new(),
                    }];
                }
            }
        }
        fixture
    }
}

impl awaken_executable_agent_contract::ExecutableAgentProfileSource for FrozenToolFamilyProfiles {
    fn session_profile_in(
        &self,
        _workspace_id: &str,
        agent_id: &str,
    ) -> Option<awaken_executable_agent_contract::ExecutableAgentSessionProfile> {
        self.profiles.get(agent_id).cloned()
    }

    fn session_profile_at_revision_in(
        &self,
        _workspace_id: &str,
        agent_id: &str,
        source_revision: u64,
    ) -> Option<awaken_executable_agent_contract::ExecutableAgentSessionProfile> {
        self.profiles
            .get(agent_id)
            .filter(|profile| profile.source_revision == source_revision)
            .cloned()
    }

    fn executable_snapshot_at_revision_in(
        &self,
        _workspace_id: &str,
        agent_id: &str,
        source_revision: u64,
    ) -> Option<awaken_runtime_contract::ExecutableAgentSnapshot> {
        let profile = self
            .profiles
            .get(agent_id)
            .filter(|profile| profile.source_revision == source_revision)?;
        Some(native_test_agent_snapshot(
            agent_id,
            profile.execution_model_ref.as_deref()?,
            &profile.backend_ref,
            source_revision,
        ))
    }
}

struct ThreadPriceProvider;

#[async_trait]
impl awaken_session_contract::ManagedListPriceProvider for ThreadPriceProvider {
    async fn resolve_snapshot(
        &self,
        request: awaken_session_contract::ManagedListPriceRequest,
    ) -> Result<
        awaken_session_contract::ManagedListPriceSnapshot,
        awaken_session_contract::ManagedListPriceError,
    > {
        let rate = awaken_session_contract::ManagedTokenListRates {
            input_micros_per_million: 10_000_000_000,
            output_micros_per_million: 10_000_000_000,
            cache_read_micros_per_million: 10_000_000_000,
            cache_creation_micros_per_million: 10_000_000_000,
        };
        let mut model_rates = request
            .model_refs()
            .into_iter()
            .map(|model| (model, rate))
            .collect::<std::collections::BTreeMap<_, _>>();
        model_rates.insert("served".into(), rate);
        Ok(awaken_session_contract::ManagedListPriceSnapshot {
            snapshot_id: "thread-price-test".into(),
            version: 1,
            effective_at_unix_ms: request.occurred_at_unix_ms(),
            arithmetic_version: 1,
            model_rates,
            runtime_rates: Default::default(),
            fingerprint: "thread-price-fingerprint".into(),
        })
    }
}

impl awaken_executable_agent_contract::ExecutableAgentProfileSource for AdvisorProfile {
    fn session_profile_in(
        &self,
        _workspace_id: &str,
        agent_id: &str,
    ) -> Option<awaken_executable_agent_contract::ExecutableAgentSessionProfile> {
        (agent_id == "coder").then(|| {
            awaken_executable_agent_contract::ExecutableAgentSessionProfile {
                name: Some("Coder".into()),
                source_revision: 1,
                model: Some("primary-model".into()),
                execution_model_ref: Some("primary-model".into()),
                backend_ref: "native".into(),
                advisor_model: Some("claude-opus-5".into()),
                ..Default::default()
            }
        })
    }

    fn executable_snapshot_at_revision_in(
        &self,
        workspace_id: &str,
        agent_id: &str,
        source_revision: u64,
    ) -> Option<awaken_runtime_contract::ExecutableAgentSnapshot> {
        let profile =
            self.session_profile_at_revision_in(workspace_id, agent_id, source_revision)?;
        Some(native_test_agent_snapshot(
            agent_id,
            profile.execution_model_ref.as_deref()?,
            &profile.backend_ref,
            source_revision,
        ))
    }
}

/// One Thread's exact committed lifecycle and its sole audited target join.
/// Test consumers use the same snapshot that the projection source would lend.
fn committed_await_evidence(
    snapshot: &awaken_agent_contract::thread::read::recovery::RunRecoverySnapshot,
) -> Result<
    (
        Vec<RunLifecycleEvent>,
        std::collections::HashMap<
            RunLifecycleCursor,
            awaken_agent_contract::agent::awaiting::AwaitTarget,
        >,
    ),
    StateError,
> {
    let lifecycle = snapshot
        .lifecycle_events_after(RunLifecycleCursor::default(), usize::MAX)
        .map_err(|error| StateError::Run(RunError::internal(error.to_string())))?
        .events;
    let targets = awaken_managed_session_events::audited_await_targets(&lifecycle, |thread_id| {
        (thread_id == snapshot.thread_id.0).then_some(snapshot)
    })
    .map_err(projection_error)?;
    Ok((lifecycle, targets))
}

fn committed_pause_health_from_snapshot(
    snapshot: &awaken_agent_contract::thread::read::recovery::RunRecoverySnapshot,
) -> Result<(), StateError> {
    let (lifecycle, targets) = committed_await_evidence(snapshot)?;
    awaken_managed_session_events::committed_pause_health(snapshot, &lifecycle, &targets)
        .map_err(projection_error)
}

/// The call a committed pause names in its exact audit after health passes.
fn audited_current_pause(
    snapshot: &awaken_agent_contract::thread::read::recovery::RunRecoverySnapshot,
) -> Option<String> {
    let (lifecycle, targets) = committed_await_evidence(snapshot).ok()?;
    awaken_managed_session_events::committed_pause_health(snapshot, &lifecycle, &targets).ok()?;
    lifecycle
        .iter()
        .rev()
        .find(|event| event.thread_id == snapshot.thread_id)
        .and_then(|event| targets.get(&event.cursor))
        .and_then(Pending::from_await_target)
        .map(|pending| pending.tool_use_id)
}

fn lifecycle_cursor(source_commit_cursor: u64) -> RunLifecycleCursor {
    encode_run_lifecycle_cursor(source_commit_cursor, 0)
        .expect("test lifecycle commit cursor must be representable")
}

fn lifecycle(
    source_commit_cursor: u64,
    thread: &str,
    run_id: &RunId,
    kind: RunLifecycleEventKind,
    state: RunState,
) -> RunLifecycleEvent {
    RunLifecycleEvent {
        cursor: lifecycle_cursor(source_commit_cursor),
        source_commit_cursor,
        thread_id: ThreadId(thread.into()),
        run_id: run_id.clone(),
        kind,
        state,
        await_reason: None,
    }
}

#[tokio::test]
async fn exact_event_batch_replay_precedes_cold_projection_recovery() {
    // Cause/effect graph: C1 a keyed Event batch is already retained in the
    // durable Session root; C2 the disposable Managed projection is absent;
    // C3 cold Runtime recovery is unavailable; C4 the same or a conflicting
    // request is retried. Effects: E1 same key+fingerprint returns the original
    // receipt without a recovery read, Runtime drive, cache publication, or root
    // mutation; E2 same key+different fingerprint returns the idempotency
    // conflict under the same zero-effect boundary. Decision rules:
    // IR1=C1+C2+C3+same(C4)=>E1; IR2=C1+C2+C3+different(C4)=>E2. New or
    // unkeyed requests remain owned by the ordinary cold-admission table.
    let runtime = LifecycleRuntime::default();
    let repository = Arc::new(ephemeral_session_repo().await);
    let state = Arc::new({
        let session_fixture_runtime = runtime.clone();
        let session_fixture_clock = awaken_time::system_clock();
        crate::state::test_support::managed_state_from_parts(
            std::sync::Arc::new(session_fixture_runtime),
            None,
            repository,
            awaken_protocol_managed_testkit::environment_fixture(session_fixture_clock.clone())
                .execution,
            session_fixture_clock,
            std::sync::Arc::new(awaken_ext_builtin_tools::WebToolConfigurationCompiler),
        )
    });
    let session = state
        .create_session(
            serde_json::from_value(serde_json::json!({
                "agent":"coder", "environment_id":"env_default"
            }))
            .unwrap(),
            awaken_tenancy::DEFAULT_WORKSPACE_ID,
        )
        .await
        .expect("IR1 Session");
    let request = SendEventsRequest {
        events: vec![InboundEvent::UserMessage {
            content: vec![ContentBlock::text("accepted before response loss")],
        }],
    };
    let data_subject_id = None::<String>;
    let key = "event-replay-before-cold-recovery";
    let fingerprint = awaken_agent_contract::stable_fingerprint(&(&request, &data_subject_id));
    let accepted = state
        .application
        .event_batches()
        .append_owned_session_event_batch(
            &awaken_session_application::SessionRootReads::authorize(
                &*state.application.queries(),
                &state.resolve_owner(&session.id).await.unwrap().unwrap(),
                &SessionId::from(&session.id),
            )
            .await
            .unwrap(),
            vec![SessionEventInput::UserMessage {
                content: vec![ContentBlock::text("accepted before response loss")],
            }],
            data_subject_id.clone(),
            None,
            Some((key.into(), fingerprint)),
        )
        .await
        .expect("IR1 durable root receipt")
        .into_batch()
        .expect("this fixture requires a retained Event batch");
    let revision = state
        .roles
        .roots
        .session(&SessionId::from(&session.id))
        .await
        .expect("IR1 root before retry")
        .revision;
    let expected = SendEventsResponse {
        data: accepted_inbound_receipts(&session.id, &accepted)
            .into_iter()
            .map(|projection| projection.event)
            .collect(),
    };

    state
        .sessions
        .lock()
        .unwrap_or_else(|poisoned| panic!("{poisoned}"))
        .remove(&session.id);
    runtime.reads.fail("recovery", true);
    let reads_before = runtime.reads.count("recovery");
    let replay = state
        .send_events_attributed(
            &session.id,
            request.clone(),
            data_subject_id.clone(),
            Some(key.into()),
        )
        .await
        .expect("IR1 exact root replay bypasses cold recovery");
    assert_eq!(
        serde_json::to_value(replay).unwrap(),
        serde_json::to_value(expected).unwrap(),
        "IR1/E1 exact receipt"
    );
    assert_eq!(
        runtime.reads.count("recovery"),
        reads_before,
        "IR1/E1 no cold Runtime read"
    );
    assert!(
        !state
            .sessions
            .lock()
            .unwrap_or_else(|poisoned| panic!("{poisoned}"))
            .contains_key(&session.id),
        "IR1/E1 no disposable cache publication"
    );
    let unchanged = state
        .roles
        .roots
        .session(&SessionId::from(&session.id))
        .await
        .expect("IR1 root after retry");
    assert_eq!(unchanged.revision, revision, "IR1/E1 no root mutation");
    assert_eq!(unchanged.event_batches.len(), 1, "IR1/E1 one batch");

    let conflict = state
        .send_events_attributed(
            &session.id,
            SendEventsRequest {
                events: vec![InboundEvent::UserMessage {
                    content: vec![ContentBlock::text("different intent")],
                }],
            },
            data_subject_id,
            Some(key.into()),
        )
        .await
        .expect_err("IR2 conflicting retry");
    assert!(
        matches!(conflict, StateError::IdempotencyMismatch),
        "IR2/E2"
    );
    assert_eq!(
        runtime.reads.count("recovery"),
        reads_before,
        "IR2/E2 conflict also precedes cold recovery"
    );

    // IR3-IR7 extend the SAME retry table with a controlled Absent->winner
    // window. C5 initial lookup misses; C6 ordinary cold recovery has entered
    // Runtime I/O; C7 another replica commits exact/changed/closed/no identity;
    // C8 that in-flight recovery then fails. Effects: the durable winner owns
    // exact receipt/conflict/closed, or no winner preserves the original error.
    // Pre-win I/O is expected; after releasing the failed read there may be no
    // additional Runtime read, drive, cache publication or root/outbox mutation.
    // Body and data-subject changes are independent fingerprint causes; trace
    // context is provenance and is not a new idempotency coordinate.
    let mut observations = Vec::new();
    for winner in [
        "exact",
        "changed-body",
        "changed-subject",
        "closed",
        "absent",
    ] {
        let runtime = LifecycleRuntime::default();
        let repository = Arc::new(ephemeral_session_repo().await);
        let state = Arc::new({
            let session_fixture_runtime = runtime.clone();
            let session_fixture_clock = awaken_time::system_clock();
            crate::state::test_support::managed_state_from_parts(
                std::sync::Arc::new(session_fixture_runtime),
                None,
                repository.clone(),
                awaken_protocol_managed_testkit::environment_fixture(session_fixture_clock.clone())
                    .execution,
                session_fixture_clock,
                std::sync::Arc::new(awaken_ext_builtin_tools::WebToolConfigurationCompiler),
            )
        });
        let session = state
            .create_session(
                serde_json::from_value(serde_json::json!({
                    "agent":"coder", "environment_id":"env_default"
                }))
                .unwrap(),
                awaken_tenancy::DEFAULT_WORKSPACE_ID,
            )
            .await
            .unwrap();
        state.reconcile_session_realizations().await;
        state
            .sessions
            .lock()
            .unwrap_or_else(|poisoned| panic!("{poisoned}"))
            .remove(&session.id);
        let request = SendEventsRequest {
            events: vec![InboundEvent::UserMessage {
                content: vec![ContentBlock::text("original intent")],
            }],
        };
        let subject = Some("original-subject".to_string());
        let (entered, release) = runtime.reads.pause_next("recovery");
        let pending = {
            let state = state.clone();
            let id = session.id.clone();
            let request = request.clone();
            let subject = subject.clone();
            tokio::spawn(async move {
                state
                    .send_events_attributed(&id, request, subject, Some("race-key".into()))
                    .await
            })
        };
        tokio::time::timeout(std::time::Duration::from_secs(10), entered.notified())
            .await
            .expect("IR3 recovery entered after absent lookup");
        let winner_request = if winner == "changed-body" {
            SendEventsRequest {
                events: vec![InboundEvent::UserMessage {
                    content: vec![ContentBlock::text("different intent")],
                }],
            }
        } else {
            request.clone()
        };
        let winner_subject = if winner == "changed-subject" {
            Some("different-subject".to_string())
        } else {
            subject.clone()
        };
        let subject_changed = winner_subject != subject;
        let fingerprint =
            awaken_agent_contract::stable_fingerprint(&(&winner_request, &winner_subject));
        let batch = if winner == "closed" {
            state
                .application
                .event_batches()
                .close_session_event_admission(
                    "default",
                    &SessionId::from(&session.id),
                    "race-key".into(),
                    fingerprint,
                )
                .await
                .unwrap();
            None
        } else if winner == "absent" {
            None
        } else {
            Some(
                state
                    .application
                    .event_batches()
                    .append_owned_session_event_batch(
                        &awaken_session_application::SessionRootReads::authorize(
                            &*state.application.queries(),
                            &state.resolve_owner(&session.id).await.unwrap().unwrap(),
                            &SessionId::from(&session.id),
                        )
                        .await
                        .unwrap(),
                        vec![SessionEventInput::UserMessage {
                            content: vec![ContentBlock::text(if winner == "changed-body" {
                                "different intent"
                            } else {
                                "original intent"
                            })],
                        }],
                        winner_subject,
                        Some("winner-provenance".into()),
                        Some(("race-key".into(), fingerprint)),
                    )
                    .await
                    .unwrap()
                    .into_batch()
                    .expect("this fixture requires a retained Event batch"),
            )
        };
        let root_before = repository.get(&SessionId::from(&session.id)).await.unwrap();
        let outbox_before = repository.pending_lifecycle().await.unwrap();
        let cache_before = state
            .sessions
            .lock()
            .unwrap_or_else(|poisoned| panic!("{poisoned}"))
            .get(&session.id)
            .cloned();
        let reads_before = runtime.reads.count("recovery");
        assert!(reads_before > 0, "IR3 pre-win recovery I/O is real");
        runtime.reads.fail("recovery", true);
        release.notify_one();
        let actual = tokio::time::timeout(std::time::Duration::from_secs(10), pending)
            .await
            .unwrap()
            .unwrap();
        let expected_receipt = batch.as_ref().map(|batch| SendEventsResponse {
            data: accepted_inbound_receipts(&session.id, batch)
                .into_iter()
                .map(|p| p.event)
                .collect(),
        });
        let (result, receipt, error) = match &actual {
            Ok(response) => (
                "exact",
                serde_json::to_string(response).unwrap(),
                "none".into(),
            ),
            Err(StateError::IdempotencyMismatch) => {
                ("conflict", "null".into(), "idempotency_conflict".into())
            }
            Err(StateError::Run(error)) if error.code == "event_admission_closed" => {
                ("closed", "null".into(), error.code.clone())
            }
            Err(StateError::Run(error)) => (
                "unavailable",
                "null".into(),
                format!("{:?}:{}:{}", error.kind, error.code, error.message),
            ),
            Err(error) => panic!("unexpected retry result: {error:?}"),
        };
        match winner {
            "exact" => {
                assert_eq!(
                    serde_json::to_value(
                        actual.expect("IR3 exact winner supersedes recovery failure")
                    )
                    .unwrap(),
                    serde_json::to_value(&expected_receipt).unwrap(),
                    "IR3 complete original receipt"
                );
            }
            "changed-body" | "changed-subject" => assert!(
                matches!(actual, Err(StateError::IdempotencyMismatch)),
                "IR4/IR5 changed winner conflicts: {actual:?}"
            ),
            "closed" => assert!(
                matches!(actual, Err(StateError::Run(ref error)) if error.code == "event_admission_closed"),
                "IR6 closed winner remains closed: {actual:?}"
            ),
            "absent" => assert!(
                matches!(actual, Err(StateError::Run(ref error)) if error.message == "scripted cold recovery snapshot failure" && error.code == "unavailable" && error.kind == awaken_runtime_contract::runs::RunErrorKind::Unavailable),
                "IR7 absent retains original failure: {actual:?}"
            ),
            _ => unreachable!(),
        }
        assert_eq!(
            repository.get(&SessionId::from(&session.id)).await.unwrap(),
            root_before,
            "IR3-IR7 full root frame"
        );
        assert_eq!(
            repository.pending_lifecycle().await.unwrap(),
            outbox_before,
            "IR3-IR7 outbox frame"
        );
        let cache_after = state
            .sessions
            .lock()
            .unwrap_or_else(|poisoned| panic!("{poisoned}"))
            .get(&session.id)
            .cloned();
        let cache_unchanged = match (&cache_before, &cache_after) {
            (None, None) => true,
            (Some(before), Some(after)) => {
                before.cache_revision == after.cache_revision
                    && before.same_projected_content(after).unwrap()
            }
            _ => false,
        };
        assert!(
            cache_unchanged,
            "IR3-IR7 complete cache content and publication frame"
        );
        assert_eq!(
            runtime.reads.count("recovery"),
            reads_before,
            "IR3-IR7 no post-win Runtime read or drive"
        );
        let retained = root_before
            .event_batches
            .iter()
            .find(|batch| batch.idempotency_key.as_deref() == Some("race-key"));
        let frame = |root: &awaken_session_contract::PersistedSession,
                     outbox: &[awaken_session_contract::ManagedLifecycleFact],
                     reads| {
            serde_json::json!({
                "root": serde_json::to_string(root).unwrap(), "outbox": serde_json::to_string(outbox).unwrap(), "reads": reads,
            })
        };
        observations.push(serde_json::json!({"rule": winner, "observation": {
            "present": retained.is_some(), "closed": retained.is_some_and(|batch| batch.admission_closed),
            "fingerprint": retained.and_then(|batch| batch.request_fingerprint.as_deref()).unwrap_or("none"),
            "requested": awaken_agent_contract::stable_fingerprint(&(&request, &subject)),
            "body_changed": serde_json::to_value(&winner_request).unwrap() != serde_json::to_value(&request).unwrap(),
            "subject_changed": subject_changed,
            "result": result, "receipt": receipt,
            "expected_receipt": serde_json::to_string(&expected_receipt).unwrap(),
            "error": error, "failure": "Unavailable:unavailable:scripted cold recovery snapshot failure",
            "before": frame(&root_before, &outbox_before, reads_before),
            "after": frame(&repository.get(&SessionId::from(session.id)).await.unwrap(), &repository.pending_lifecycle().await.unwrap(), runtime.reads.count("recovery")),
            "cache_unchanged": cache_unchanged,
        }}));
    }
    awaken_reliability_testkit::write_observation_trace(
        "event-batch-recovery-retry",
        "event-batch-retry",
        serde_json::Value::Array(observations),
    );
}

#[tokio::test]
async fn activation_failure_projects_only_the_exact_unowned_error() {
    // Cause/effect graph: C1 the Session is durably ActivationFailed; C2 its
    // realization failure has no Run source or names a root/child Run; C3 the
    // source terminal is absent, a root error, a child error, or a non-error;
    // C4 an unrelated historical root error exists; C5 the source terminal
    // arrives after a read, or both warm and cold project the settled prefix;
    // C6 later cleanup updates the Session after the observed failure time.
    // Effects: E1 an ownerless create/recovery failure projects the Session
    // realization error; E2 a sourced failure with no terminal publishes no
    // provisional error or parent terminal; E3 a root source error owns the
    // single public error; E4 a child or non-error source retains the Session
    // error alongside any distinct Run error; E5 the later settled candidate
    // publishes once and warm/cold ids and payloads agree; E6 every ready
    // failure retains its original observation time after cleanup. Exact typed
    // Run identity, never error text, is the ownership constraint.
    //
    // | Rule | Source | Source terminal | Other error | Effect |
    // |---|---|---|---|---|
    // | AF1 | none | n/a | no | E1 |
    // | AF2 | root | error | no | E3+E5 |
    // | AF3 | root | pending then natural | yes | E2 then E4+E5 |
    // | AF4 | root | pending then error | no | E2 then E3+E5 |
    // | AF5 | child | pending then error | no | E2 then E4 |
    // | AF6 | not failed | n/a | any | no activation fact |
    // | AF7 | none, empty cause | n/a | no | corrupt, no invented error |
    // | AF8 | any ready failure + C6 | settled/n/a | any | E6 |
    fn terminal_run(
        session_id: &str,
        run_id: &RunId,
        cursor: u64,
        terminal: RunState,
    ) -> Vec<RunLifecycleEvent> {
        let kind = if matches!(&terminal, RunState::Ended(EndCause::Error(_))) {
            RunLifecycleEventKind::Failed
        } else {
            RunLifecycleEventKind::Completed
        };
        vec![
            lifecycle(
                cursor,
                session_id,
                run_id,
                RunLifecycleEventKind::Running,
                RunState::Running,
            ),
            lifecycle(cursor + 1, session_id, run_id, kind, terminal),
        ]
    }
    let error_state = |message: &str| {
        RunState::Ended(EndCause::Error(
            awaken_agent_contract::agent::run::Failure::Inference {
                code: "realization_failed".into(),
                message: message.into(),
                retry_after_secs: None,
            },
        ))
    };
    async fn project(
        session_id: &str,
        source_run_id: Option<RunId>,
        initial_lifecycle: Vec<RunLifecycleEvent>,
        late_lifecycle: Vec<RunLifecycleEvent>,
        classified_code: Option<&str>,
    ) -> Vec<(String, String, Option<String>, serde_json::Value)> {
        let repository = Arc::new(ephemeral_session_repo().await);
        let mut persisted = crate::state::tests::sample_persisted(session_id);
        persisted.execution = awaken_session_contract::SessionExecutionState::ActivationFailed;
        // AF8 cleanup has a later root update time. The failure owns its
        // immutable observation and must keep it in every replica.
        // W3: the known time/source are recorded by the existing assignment
        // command, independently of the later root update observation.
        let mut aggregate = awaken_session_contract::SessionAggregate::try_from(persisted)
            .expect("valid failed Session fixture");
        aggregate.assignment().record_failure(
            if classified_code.is_some() {
                "mcp server `offline`: connection refused"
            } else {
                "broader Session realization failure"
            }
            .into(),
            classified_code.map(str::to_owned),
            100,
            source_run_id,
        );
        let mut persisted = aggregate.into_snapshot();
        persisted.updated_at_unix_ms = Some(900);
        crate::state::test_support::create_session_fixture(
            repository.as_ref(),
            awaken_tenancy::DEFAULT_WORKSPACE_ID,
            persisted,
        )
        .await;
        let runtime = RehydrateFake::default();
        runtime.lifecycle.lock().extend(initial_lifecycle);
        let warm = {
            let session_fixture_runtime = runtime.clone();
            let session_fixture_clock = awaken_time::system_clock();
            crate::state::test_support::managed_state_from_parts(
                std::sync::Arc::new(session_fixture_runtime),
                None,
                repository.clone(),
                awaken_protocol_managed_testkit::environment_fixture(session_fixture_clock.clone())
                    .execution,
                session_fixture_clock,
                std::sync::Arc::new(awaken_ext_builtin_tools::WebToolConfigurationCompiler),
            )
        };
        if !late_lifecycle.is_empty() {
            // AF3/AF4: the first source prefix cannot publish a parent error
            // or terminal that its later exact Run commit would reorder.
            let error = warm.refresh_committed_events(session_id).await.unwrap_err();
            assert!(
                error
                    .to_string()
                    .contains(crate::state::constants::COMMITTED_PREFIX_READ_CONFLICT),
                "E2 only the existing retryable prefix-read boundary is exposed: {error}"
            );
            assert!(
                !warm
                    .sessions
                    .lock()
                    .unwrap_or_else(|poisoned| panic!("{poisoned}"))
                    .get(session_id)
                    .unwrap()
                    .committed_projection_ready,
                "E2 no incomplete public candidate"
            );
            runtime.lifecycle.lock().extend(late_lifecycle);
        }
        warm.refresh_committed_events(session_id).await.unwrap();
        let observe = |state: &ManagedState| {
            state
                .list_events(session_id, None, None, false)
                .unwrap()
                .data
                .into_iter()
                .filter_map(|event| match event.kind {
                    OutboundKind::SessionError { error } => Some((
                        event.id,
                        error.message.clone(),
                        event.processed_at,
                        serde_json::to_value(error).unwrap(),
                    )),
                    _ => None,
                })
                .collect::<Vec<_>>()
        };
        for event in warm
            .list_events(session_id, None, None, false)
            .unwrap()
            .data
        {
            if matches!(&event.kind, OutboundKind::SessionError { error } if error.message == "broader Session realization failure")
            {
                assert_eq!(
                    event.processed_at.as_deref(),
                    Some("1970-01-01T00:00:00.1Z"),
                    "AF8 failure time, not cleanup time"
                );
            }
        }
        let projected = observe(&warm);
        let cold = {
            let session_fixture_runtime = runtime;
            let session_fixture_clock = awaken_time::system_clock();
            crate::state::test_support::managed_state_from_parts(
                std::sync::Arc::new(session_fixture_runtime),
                None,
                repository,
                awaken_protocol_managed_testkit::environment_fixture(session_fixture_clock.clone())
                    .execution,
                session_fixture_clock,
                std::sync::Arc::new(awaken_ext_builtin_tools::WebToolConfigurationCompiler),
            )
        };
        cold.refresh_committed_events(session_id).await.unwrap();
        assert_eq!(observe(&cold), projected, "E4 warm/cold parity");
        projected
    }

    assert_eq!(
        project("activation-ownerless", None, vec![], vec![], None).await[0].1,
        "broader Session realization failure",
        "AF1/E1"
    );
    let exact_run = RunId("activation-exact-run".into());
    let exact = project(
        "activation-exact",
        Some(exact_run.clone()),
        terminal_run(
            "activation-exact",
            &exact_run,
            1,
            error_state("precise Run lifecycle failure"),
        ),
        vec![],
        None,
    )
    .await;
    assert_eq!(
        exact
            .iter()
            .map(|(_, message, _, _)| message.as_str())
            .collect::<Vec<_>>(),
        vec!["precise Run lifecycle failure"],
        "AF2/E2"
    );
    let later_run = RunId("activation-later-run".into());
    let historical_run = RunId("activation-historical-run".into());
    let distinct = project(
        "activation-distinct",
        Some(later_run.clone()),
        terminal_run(
            "activation-distinct",
            &historical_run,
            1,
            error_state("historical Run failure"),
        ),
        terminal_run(
            "activation-distinct",
            &later_run,
            3,
            RunState::Ended(EndCause::NaturalEnd),
        ),
        None,
    )
    .await;
    assert_eq!(distinct.len(), 2, "AF3/E4");
    assert!(
        distinct
            .iter()
            .any(|(_, message, _, _)| message == "broader Session realization failure"),
        "AF3/E4 source Run ended without owning the Session failure"
    );
    assert!(
        distinct
            .iter()
            .any(|(_, message, _, _)| message == "historical Run failure"),
        "AF3/E4 distinct historical Run failure"
    );
    let late_run = RunId("activation-late-error".into());
    let late = project(
        "activation-late",
        Some(late_run.clone()),
        vec![],
        terminal_run(
            "activation-late",
            &late_run,
            1,
            error_state("late source Run failure"),
        ),
        None,
    )
    .await;
    assert_eq!(late.len(), 1, "AF4/E3 exactly one settled error");
    assert_eq!(late[0].1, "late source Run failure", "AF4/E5");

    // AF9: the exact root source uses the classified durable cause in its
    // original RootLifecycleError identity. A pending source must still wait;
    // the late and immediate prefixes agree with the same cold/warm result.
    // AF10: an unsourced classified failure uses the existing activation fact.
    let source = RunId("classified-source".into());
    let id = "activation-classified";
    let source_error = || {
        terminal_run(
            id,
            &source,
            1,
            error_state("Session realization is terminal"),
        )
    };
    let legacy = project(id, Some(source.clone()), source_error(), vec![], None).await;
    let classified = project(
        id,
        Some(source.clone()),
        source_error(),
        vec![],
        Some("mcp_connection_exhausted"),
    )
    .await;
    let delayed = project(
        id,
        Some(source.clone()),
        vec![],
        source_error(),
        Some("mcp_connection_exhausted"),
    )
    .await;
    assert_eq!(
        classified, delayed,
        "AF9 pending source emits no provisional error"
    );
    assert_eq!(classified.len(), 1, "AF9 exactly one public error");
    assert_eq!(
        classified[0].0, legacy[0].0,
        "AF9 unchanged RootLifecycleError identity"
    );
    assert_eq!(
        classified[0].3["type"], "mcp_connection_failed_error",
        "AF9"
    );
    assert_eq!(classified[0].3["mcp_server_name"], "offline", "AF9");
    assert_eq!(classified[0].3["retry_status"]["type"], "exhausted", "AF9");
    let unsourced = project(
        "activation-classified-unsourced",
        None,
        vec![],
        vec![],
        Some("mcp_connection_exhausted"),
    )
    .await;
    assert_eq!(unsourced.len(), 1, "AF10");
    assert_eq!(unsourced[0].3["mcp_server_name"], "offline", "AF10");

    let mut child_source = crate::state::tests::sample_persisted("activation-child");
    child_source.execution = awaken_session_contract::SessionExecutionState::ActivationFailed;
    let child_run = RunId("activation-child-run".into());
    // W3/AF5: the historical source exists but its failure time is unknown.
    let mut progress = serde_json::to_value(&child_source).unwrap();
    progress["realization_progress"]["last_error"] = "child-sourced Session failure".into();
    progress["realization_progress"]["failure_source_run_id"] =
        serde_json::to_value(&child_run).unwrap();
    child_source = serde_json::from_value(progress).unwrap();
    assert!(matches!(
        awaken_managed_session_events::activation_failure_projection(&child_source, &[]).unwrap(),
        awaken_managed_session_events::ActivationFailureProjection::AwaitingSourceRun
    ));
    assert!(matches!(
        awaken_managed_session_events::activation_failure_projection(
            &child_source,
            &terminal_run(
                "child-thread",
                &child_run,
                1,
                error_state("child Run failure"),
            ),
        )
        .unwrap(),
        awaken_managed_session_events::ActivationFailureProjection::Ready { error: Some(_) }
    ));
    // AF11: a child's terminal cannot replace the parent activation error;
    // its stored class remains on the parent's distinct activation fact.
    let mut classified_child = serde_json::to_value(&child_source).unwrap();
    classified_child["realization_progress"]["last_error_code"] = "mcp_connection_exhausted".into();
    let classified_child = serde_json::from_value(classified_child).unwrap();
    let projection = awaken_managed_session_events::activation_failure_projection(
        &classified_child,
        &terminal_run(
            "child-thread",
            &child_run,
            1,
            error_state("child Run failure"),
        ),
    )
    .unwrap();
    assert!(
        matches!(projection, awaken_managed_session_events::ActivationFailureProjection::Ready { error: Some(fact) }
        if matches!(&fact.kind, awaken_managed_session_events::SessionEventKind::ActivationFailed { code, .. } if code.as_deref() == Some("mcp_connection_exhausted"))),
        "AF11 parent cause retained"
    );
    let healthy = crate::state::tests::sample_persisted("activation-not-failed");
    assert!(matches!(
        awaken_managed_session_events::activation_failure_projection(&healthy, &[]).unwrap(),
        awaken_managed_session_events::ActivationFailureProjection::NotFailed
    ));
    let mut missing_cause = crate::state::tests::sample_persisted("activation-missing-cause");
    missing_cause.execution = awaken_session_contract::SessionExecutionState::ActivationFailed;
    // W5/AF7: the original default has no cause; keep this malformed row so
    // the projection, rather than an unrelated setup command, rejects it.
    assert!(missing_cause.realization_progress().last_error().is_none());
    assert!(
        awaken_managed_session_events::activation_failure_projection(&missing_cause, &[]).is_err(),
        "AF7 malformed ownerless failure remains closed"
    );

    // AF12: background Session preparation can fail without a source_run_id
    // while an already-admitted UserMessage Run is still queued or running.
    // Publishing ParentTerminal ActivationFailedError before that Run settles
    // (or before terminal cleanup fences Runtime writers) would insert
    // session.status_running before the issued session.error
    // (InsertedBeforeFrontier).
    let racing_session_id = "activation-ownerless-racing-user-run";
    let racing_run = RunId("activation-racing-user-run".into());
    let mut racing = crate::state::tests::sample_persisted(racing_session_id);
    racing.execution = awaken_session_contract::SessionExecutionState::ActivationFailed;
    let mut racing_agg = awaken_session_contract::SessionAggregate::try_from(racing).unwrap();
    racing_agg.assignment().record_failure(
        "background Session preparation failure".into(),
        None,
        100,
        None,
    );
    let mut racing = racing_agg.into_snapshot();
    racing
        .event_batches
        .push(awaken_session_contract::SessionEventBatch {
            batch_id: "batch-racing-1".into(),
            events: vec![awaken_session_contract::SessionEventEntry {
                event: awaken_session_contract::SessionEventCommand::UserMessage {
                    operation_id: "op-racing-1".into(),
                    run_id: racing_run.clone(),
                    content: vec![awaken_agent_contract::agent::content::ContentBlock::text(
                        "hello racing turn",
                    )],
                    data_subject_id: None,
                },
                processed: false,
                processed_at_unix_ms: None,
                projection_anchor: None,
                dispatch_settlement: None,
            }],
            admitted_revision: awaken_session_types::SessionRevision(1),
            admission_projection_anchor: Some(
                awaken_session_contract::SessionEventProjectionAnchor {
                    source_commit_cursor: 0,
                },
            ),
            idempotency_key: None,
            request_fingerprint: None,
            admission_closed: false,
            traceparent: None,
            wake_activity_epoch: None,
        });
    assert!(
        matches!(
            awaken_managed_session_events::activation_failure_projection(&racing, &[]).unwrap(),
            awaken_managed_session_events::ActivationFailureProjection::AwaitingSourceRun
        ),
        "AF12 pre-start admitted UserMessage awaits settlement before ParentTerminal"
    );
    let running_only = vec![lifecycle(
        1,
        racing_session_id,
        &racing_run,
        RunLifecycleEventKind::Running,
        RunState::Running,
    )];
    assert!(
        matches!(
            awaken_managed_session_events::activation_failure_projection(&racing, &running_only)
                .unwrap(),
            awaken_managed_session_events::ActivationFailureProjection::AwaitingSourceRun
        ),
        "AF12 in-flight Running event awaits terminal before ParentTerminal"
    );
    let racing_settled = terminal_run(
        racing_session_id,
        &racing_run,
        1,
        error_state("racing run failed"),
    );
    assert!(
        matches!(
            awaken_managed_session_events::activation_failure_projection(&racing, &racing_settled)
                .unwrap(),
            awaken_managed_session_events::ActivationFailureProjection::Ready { error: Some(_) }
        ),
        "AF12 becomes Ready once the racing UserMessage Run reaches Ended"
    );
}

#[tokio::test]
async fn recovery_pending_projection_enforces_one_current_run_ticket() {
    // Causes: the fixtures below establish `recovery pending projection enforces one current run
    // ticket` with the concrete inputs, state, dependencies, and failure triggers used by this
    // case.
    // Constraints/invariants: committed Session, Run, and transcript facts are the only durable
    // truth; live, warm, and cold projections may not diverge or mint a second lifecycle.
    // Decision rule: evaluate every labeled cause partition in this test; each matching rule
    // selects only its stated effect and preserves the authority constraint.
    // Cause/effect graph: C1=the latest Runtime Run has zero, one, or two
    // committed ResumeTickets; C2=the Awaiting audit retains the exact closed
    // target independently of the consumable ticket. Effects: E1=zero with no
    // target makes committed projection unhealthy and strict reply admission
    // rejects the damaged wait; E2=one projects that exact pending; E3=two fail
    // closed for replies, while list projection rebuilds the same pending from
    // C2. This records the separation between reply authority and historical/
    // public projection without hiding an unreconstructable damaged wait.
    // Decision table:
    // | Rule | Current-Run tickets | Effect |
    // | P1 | 0, no audit target | projection + strict reject E1 |
    // | P2 | 1 | E2 |
    // | P3 | 2, exact audit target | strict E3; exact rebuild |
    let runtime = LifecycleRuntime::default();
    let thread_id = "sthr-single-ticket";
    let run_id = RunId("run-single-ticket".into());
    runtime.lifecycle.lock().unwrap().push(lifecycle(
        1,
        thread_id,
        &run_id,
        RunLifecycleEventKind::Awaiting,
        RunState::Awaiting,
    ));

    let empty = runtime
        .session_thread_recovery_snapshot(&SessionId::from("sesn-single-ticket"), thread_id)
        .await
        .unwrap()
        .unwrap();
    assert!(
        committed_pause_health_from_snapshot(&empty).is_err(),
        "P1/E1 committed projection exposes unreconstructable damage"
    );
    assert!(
        ManagedState::pending_ticket_from_recovery_snapshot(&empty).is_err(),
        "P1 strict admission rejects an Awaiting Run without reply authority"
    );

    *runtime.pending.lock().unwrap() = Some(Pending {
        tool_use_id: "call-single-ticket".into(),
        name: "client_lookup".into(),
        input: serde_json::json!({}),
        client_executed: true,
    });
    let mut one = runtime
        .session_thread_recovery_snapshot(&SessionId::from("sesn-single-ticket"), thread_id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        audited_current_pause(&one).as_deref(),
        Some("call-single-ticket"),
        "P2/E2"
    );

    one.events
        .push(awaken_agent_contract::audit::record::Record {
            sequence: 1,
            run_id: run_id.clone(),
            kind: awaken_agent_contract::audit::kind::Kind::RunStateChanged,
            payload: serde_json::json!({
                "state": RunState::Awaiting,
                "await_target": one.resume_tickets[0].ticket.target().clone(),
            }),
        });
    one.resume_tickets.push(one.resume_tickets[0].clone());
    assert!(
        ManagedState::pending_ticket_from_recovery_snapshot(&one).is_err(),
        "P3/E3 strict reply admission"
    );
    assert_eq!(
        audited_current_pause(&one).as_deref(),
        Some("call-single-ticket"),
        "P3/C2 list projection reconstructs without choosing a duplicate ticket"
    );

    // Current-Run precedence table:
    // P4 explicit Ended/Running overrides even duplicate+foreign-owner rows.
    // P5 a latest Run named without its committed record is a damaged prefix
    // for every ticket shape (duplicate, foreign owner, exact, absent): the
    // recovery contract has no unknown-state current Run, so no ticket is
    // admitted from it and absence is not silently read as "no wait".
    let mut legacy = one.clone();
    legacy.resume_tickets[0].ticket.thread_id = ThreadId("foreign".into());
    for state in [RunState::Ended(EndCause::Cancelled), RunState::Running] {
        legacy
            .runs
            .iter_mut()
            .find(|run| run.id == run_id)
            .unwrap()
            .state = state;
        assert!(
            matches!(
                ManagedState::pending_ticket_from_recovery_snapshot(&legacy),
                Ok(None)
            ),
            "P4 terminal priority"
        );
    }
    legacy.runs.clear();
    let foreign = legacy.resume_tickets[0].clone();
    let exact = one.resume_tickets[0].clone();
    for (shape, tickets) in [
        ("duplicate+foreign", legacy.resume_tickets.clone()),
        ("foreign", vec![foreign]),
        ("exact", vec![exact]),
        ("absent", Vec::new()),
    ] {
        legacy.resume_tickets = tickets;
        assert!(
            ManagedState::pending_ticket_from_recovery_snapshot(&legacy)
                .is_err_and(|error| error.is_projection_recovery_required()),
            "P5 {shape}"
        );
    }
}

#[tokio::test]
async fn pure_interrupt_bypasses_only_damaged_reply_authority() {
    // Cause/effect graph: C1=the latest Run is durably Awaiting; C2=its active
    // ResumeTicket is isolated-missing; C3=RunStateChanged retains the exact
    // AwaitTarget or that historical target is also unavailable; C4=input is
    // Events GET, pure user.interrupt, an ordinary message/reply, or a mixed
    // interrupt batch. Effects: E0=no target makes Events GET explicitly
    // unhealthy instead of synthesizing a tool card; E1=list projection rebuilds
    // the pending payload only from an exact C3 target; E2=pure interrupt freezes
    // the canonical target from committed Run lifecycle/topology without reading
    // reply authority; E3=ordinary input remains fail-closed and cannot start a
    // competing Run; E4 Session GET still returns the root-owned nonterminal
    // aggregate needed to authorize that control.
    //
    // | Rule | Awaiting | Ticket | Audit target | Input | Effect |
    // | DI0 | yes | missing | missing | GET / pure interrupt | E0 + E2 + E4 |
    // | DI1 | yes | missing | exact | list | E1 |
    // | DI2 | yes | missing | exact | pure interrupt | E2 |
    // | DI3 | yes | missing | exact | user message/reply | E3 |
    // | DI4 | yes | missing | exact | interrupt + message | E3 |
    // Constraint: only the control command bypasses ticket correlation; mixed
    // batches and every reply still use strict ResumeTicket admission. The
    // existing non-2xx Events response is the Web projection-health seam; no
    // second pending store or browser-only damage flag is introduced.
    let runtime = LifecycleRuntime::default();
    let state = Arc::new(ManagedState::new(runtime.clone()).await);
    let session = state
        .create_session(
            serde_json::from_value(serde_json::json!({
                "agent":"coder", "environment_id":"env_default"
            }))
            .unwrap(),
            awaken_tenancy::DEFAULT_WORKSPACE_ID,
        )
        .await
        .expect("DI fixture Session");
    let run_id = RunId("run-damaged-interrupt".into());
    let call_id = "call-damaged-interrupt";
    runtime.lifecycle.lock().unwrap().push(lifecycle(
        1,
        &session.id,
        &run_id,
        RunLifecycleEventKind::Awaiting,
        RunState::Awaiting,
    ));

    let no_target = runtime
        .session_thread_recovery_snapshot(&SessionId::from(&session.id), &session.id)
        .await
        .unwrap()
        .unwrap();
    assert!(
        committed_pause_health_from_snapshot(&no_target).is_err(),
        "DI0/E0 no authority makes committed projection unhealthy"
    );
    // The ownership guard is fail-closed: an unstamped request is refused
    // before the handler, so this fixture supplies the edge stamp the
    // composition root would have installed.
    let app = crate::router(state.clone()).layer(axum::Extension(
        awaken_runtime_contract::runs::scope::WorkspaceScope(
            awaken_tenancy::DEFAULT_WORKSPACE_ID.to_string(),
        ),
    ));
    let response = app
        .clone()
        .oneshot(
            Request::get(format!("/v1/sessions/{}/events", session.id))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .expect("DI0 Events GET response");
    assert_eq!(response.status(), StatusCode::BAD_REQUEST, "DI0/E0");
    let body: serde_json::Value = serde_json::from_slice(
        &response
            .into_body()
            .collect()
            .await
            .expect("DI0 error body")
            .to_bytes(),
    )
    .expect("DI0 error envelope");
    assert!(
        body["error"]["message"]
            .as_str()
            .is_some_and(|message| message.contains("Awaiting Run without its answerable ticket")),
        "DI0/E0 route publishes the existing projection-health error seam: {body}"
    );
    let aggregate_response = app
        .oneshot(
            Request::get(format!("/v1/sessions/{}", session.id))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .expect("DI0 Session GET response");
    assert_eq!(aggregate_response.status(), StatusCode::OK, "DI0/E4");
    let aggregate: serde_json::Value = serde_json::from_slice(
        &aggregate_response
            .into_body()
            .collect()
            .await
            .expect("DI0 Session body")
            .to_bytes(),
    )
    .expect("DI0 Session envelope");
    assert_eq!(aggregate["status"], "idle", "DI0/E4 root aggregate truth");
    let no_target_interrupt = state
        .validate_event_batch(
            &session.id,
            &[InboundEvent::UserInterrupt {
                session_thread_id: None,
            }],
        )
        .await
        .expect("DI0 pure interrupt remains admissible without a visible tool card");
    assert!(
        matches!(
            no_target_interrupt.inputs.as_slice(),
            [SessionEventInput::Interrupt(SessionEventInterrupt { targets, .. })]
                if targets == &[SessionThreadTarget::Primary]
        ),
        "DI0/E2"
    );

    runtime
        .audit_events
        .lock()
        .unwrap()
        .push(awaken_agent_contract::audit::record::Record {
            sequence: lifecycle_cursor(1).0,
            run_id: run_id.clone(),
            kind: awaken_agent_contract::audit::kind::Kind::RunStateChanged,
            payload: serde_json::json!({
                "state": RunState::Awaiting,
                "await_target": awaken_agent_contract::agent::awaiting::AwaitTarget::RemoteInput {
                    reason: awaken_agent_contract::agent::awaiting::RemoteInputReason::UserInput,
                    call_id: call_id.to_string(),
                },
            }),
        });

    let snapshot = runtime
        .session_thread_recovery_snapshot(&SessionId::from(&session.id), &session.id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        audited_current_pause(&snapshot).as_deref(),
        Some(call_id),
        "DI1/E1"
    );
    state
        .refresh_committed_events(&session.id)
        .await
        .expect("DI1 list projection remains available");
    assert!(
        state
            .list_events(&session.id, None, None, false)
            .expect("DI1 public list does not inherit ticket corruption")
            .data
            .iter()
            .any(|event| {
                decode_managed_tool_event_id(&event.id)
                    .is_some_and(|identity| identity.call_id == call_id)
            }),
        "DI1/E1 public pending projection"
    );
    let interrupt = state
        .validate_event_batch(
            &session.id,
            &[InboundEvent::UserInterrupt {
                session_thread_id: None,
            }],
        )
        .await
        .expect("DI2 pure interrupt remains admissible");
    assert!(
        matches!(
            interrupt.inputs.as_slice(),
            [SessionEventInput::Interrupt(SessionEventInterrupt { targets, .. })]
                if targets == &[SessionThreadTarget::Primary]
        ),
        "DI2/E2"
    );
    assert!(
        state
            .validate_event_batch(
                &session.id,
                &[InboundEvent::UserMessage {
                    content: vec![ContentBlock::text("must not bypass the damaged wait")],
                }],
            )
            .await
            .is_err(),
        "DI3/E3"
    );
    assert!(
        state
            .validate_event_batch(
                &session.id,
                &[InboundEvent::UserCustomToolResult {
                    custom_tool_use_id: call_id.into(),
                    content: Some(vec![ContentBlock::text("must retain ticket correlation")]),
                    is_error: false,
                }],
            )
            .await
            .is_err(),
        "DI3/E3 reply"
    );
    assert!(
        state
            .validate_event_batch(
                &session.id,
                &[
                    InboundEvent::UserInterrupt {
                        session_thread_id: None,
                    },
                    InboundEvent::UserMessage {
                        content: vec![ContentBlock::text("mixed batches remain strict")],
                    },
                ],
            )
            .await
            .is_err(),
        "DI4/E3"
    );
}

#[tokio::test]
async fn pending_without_transcript_uses_awaiting_lifecycle_anchor() {
    // Synthetic pending projection cause/effect graph: C1 one Runtime
    // ResumeTicket exists; C2 its exact Run has a committed Awaiting lifecycle
    // fact and current Run record; C3 no ToolUse transcript message exists; C4
    // the same Run later completes and consumes its ticket. Effects: E1 publish
    // one qualified client-answerable tool event; E2 canonical ordering uses C2
    // and does not reject the event as unanchored; E3 C4 makes the old Awaiting
    // audit historical rather than damaged current truth. Decision rules:
    // S1=C1+C2+C3=>E1+E2; S2=S1+C4=>E3. The converse C1+!C2 remains covered by
    // the global unanchored-event fail-closed guard and acquires no guessed
    // cursor.
    let runtime = LifecycleRuntime::default();
    let state = ManagedState::new(runtime.clone())
        .await
        .with_config_source(Arc::new(FrozenToolFamilyProfiles::uniform(
            "coder",
            &[],
            FrozenTestToolFamily::Custom,
            "client_lookup",
        )));
    let session = state
        .create_session(
            serde_json::from_value(serde_json::json!({
                "agent":"coder", "environment_id":"env_default"
            }))
            .unwrap(),
            awaken_tenancy::DEFAULT_WORKSPACE_ID,
        )
        .await
        .unwrap();
    state.reconcile_session_realizations().await;
    let run_id = RunId("run-synthetic-pending".into());
    let call_id = "call-synthetic-pending";
    *runtime.pending.lock().unwrap() = Some(Pending {
        tool_use_id: call_id.into(),
        name: "agent_input".into(),
        input: serde_json::json!({"reason":"input_required"}),
        client_executed: true,
    });
    runtime.lifecycle.lock().unwrap().extend([
        lifecycle(
            10,
            &session.id,
            &run_id,
            RunLifecycleEventKind::Running,
            RunState::Running,
        ),
        lifecycle(
            20,
            &session.id,
            &run_id,
            RunLifecycleEventKind::Awaiting,
            RunState::Awaiting,
        ),
    ]);
    runtime
        .audit_events
        .lock()
        .unwrap()
        .push(awaken_agent_contract::audit::record::Record {
            sequence: lifecycle_cursor(20).0,
            run_id: run_id.clone(),
            kind: awaken_agent_contract::audit::kind::Kind::RunStateChanged,
            payload: serde_json::json!({
                "state": RunState::Awaiting,
                "await_target": awaken_agent_contract::agent::awaiting::AwaitTarget::RemoteInput {
                    reason: awaken_agent_contract::agent::awaiting::RemoteInputReason::UserInput,
                    call_id: call_id.to_string(),
                },
            }),
        });

    state.refresh_committed_events(&session.id).await.unwrap();
    let tools = state
        .list_events(&session.id, None, None, false)
        .unwrap()
        .data
        .into_iter()
        .filter(|event| event.type_str() == "agent.tool_use")
        .collect::<Vec<_>>();
    assert_eq!(tools.len(), 1, "S1/E1 one synthetic pending tool");
    let identity = decode_managed_tool_event_id(&tools[0].id).expect("S1/E2 qualified id");
    assert_eq!(identity.source_id, run_id.0, "S1/E2 Awaiting Run owner");
    assert_eq!(identity.call_id, call_id, "S1/E1 exact Runtime call");

    // S2: consuming the active ticket cannot erase the historical coordinate
    // of the already-public tool event. The Awaiting audit fact remains its one
    // anchor through resume and terminal projection.
    *runtime.pending.lock().unwrap() = None;
    runtime.lifecycle.lock().unwrap().extend([
        lifecycle(
            30,
            &session.id,
            &run_id,
            RunLifecycleEventKind::Resumed,
            RunState::Running,
        ),
        lifecycle(
            40,
            &session.id,
            &run_id,
            RunLifecycleEventKind::Completed,
            RunState::Ended(EndCause::NaturalEnd),
        ),
    ]);
    state.refresh_committed_events(&session.id).await.unwrap();
    assert_eq!(
        state
            .list_events(&session.id, None, None, false)
            .unwrap()
            .data
            .iter()
            .filter(|event| event.id == tools[0].id)
            .count(),
        1,
        "S2 historical Awaiting anchor retains one public tool event"
    );
}

#[tokio::test]
async fn root_projection_and_reply_admission_share_one_recovery_prefix() {
    // Cause/effect graph: C0 the frozen root Agent declares `client_lookup`
    // as a custom client tool; C1 the root recovery snapshot contains
    // transcript, Awaiting lifecycle watermark, and one ResumeTicket; C2
    // the legacy message/pending query ports also exist; C3 projection or
    // reply-batch admission reads root truth. Effects: E1 C0+C1+C3 projects
    // and resolves the exact qualified custom-tool Event; E2 C2 is never
    // consulted, preventing a commit between split reads from constructing
    // a nonexistent prefix. Decision table: S1=C0+C1+projection=>E1+E2;
    // S2=C0+C1+reply admission=>E1+E2.
    let runtime = LifecycleRuntime::default();
    let state = ManagedState::new(runtime.clone())
        .await
        .with_config_source(Arc::new(FrozenToolFamilyProfiles::uniform(
            "coder",
            &[],
            FrozenTestToolFamily::Custom,
            "client_lookup",
        )));
    let session = state
        .create_session(
            serde_json::from_value(serde_json::json!({
                "agent":"coder", "environment_id":"env_default"
            }))
            .unwrap(),
            awaken_tenancy::DEFAULT_WORKSPACE_ID,
        )
        .await
        .unwrap();
    state.reconcile_session_realizations().await;
    let run_id = RunId("run-root-one-prefix".into());
    let call_id = "call-root-one-prefix";
    runtime.push_committed_message(
        2,
        Message {
            id: MessageId("message-root-one-prefix".into()),
            role: Role::Assistant,
            content: vec![ContentBlock::tool_use(
                call_id,
                "client_lookup",
                serde_json::json!({"query":"one prefix"}),
            )],
        },
    );
    *runtime.pending.lock().unwrap() = Some(Pending {
        tool_use_id: call_id.into(),
        name: "client_lookup".into(),
        input: serde_json::json!({"query":"one prefix"}),
        client_executed: true,
    });
    runtime.lifecycle.lock().unwrap().extend([
        lifecycle(
            1,
            &session.id,
            &run_id,
            RunLifecycleEventKind::Running,
            RunState::Running,
        ),
        lifecycle(
            2,
            &session.id,
            &run_id,
            RunLifecycleEventKind::Awaiting,
            RunState::Awaiting,
        ),
    ]);

    let split_before = (
        runtime.split_message_reads.load(Ordering::SeqCst),
        runtime.split_pending_reads.load(Ordering::SeqCst),
    );
    let snapshots_before = runtime.reads.count("recovery");
    state.refresh_committed_events(&session.id).await.unwrap();
    assert_eq!(
        (
            runtime.split_message_reads.load(Ordering::SeqCst),
            runtime.split_pending_reads.load(Ordering::SeqCst),
        ),
        split_before,
        "S1/E2"
    );
    assert!(runtime.reads.count("recovery") > snapshots_before, "S1/E1");
    let public_event_id = state
        .list_events(&session.id, None, None, false)
        .unwrap()
        .data
        .into_iter()
        .find(|event| event.type_str() == "agent.custom_tool_use")
        .expect("S1/E1 projected custom tool Event")
        .id;

    let split_before = (
        runtime.split_message_reads.load(Ordering::SeqCst),
        runtime.split_pending_reads.load(Ordering::SeqCst),
    );
    let snapshots_before = runtime.reads.count("recovery");
    let validated = state
        .validate_event_batch(
            &session.id,
            &[InboundEvent::UserCustomToolResult {
                custom_tool_use_id: public_event_id,
                content: Some(vec![ContentBlock::text("resolved")]),
                is_error: false,
            }],
        )
        .await
        .unwrap();
    assert!(
        matches!(
            validated.inputs.first(),
            Some(SessionEventInput::ToolReply(reply))
                if reply.target == SessionThreadTarget::Primary
                    && reply.runtime_tool_use_id == call_id
        ),
        "S2/E1"
    );
    assert_eq!(
        (
            runtime.split_message_reads.load(Ordering::SeqCst),
            runtime.split_pending_reads.load(Ordering::SeqCst),
        ),
        split_before,
        "S2/E2"
    );
    assert!(runtime.reads.count("recovery") > snapshots_before, "S2/E1");
}

#[test]
fn tool_reply_target_resolution_decision_table() {
    // Resolver-kernel test: candidates are constructed directly to prove
    // exact identity consumption independently of today’s singular Runtime
    // ticket producer. The production constraint is tested immediately
    // above; this test is not a same-Thread multi-pending integration claim.
    // Cause/effect graph: C1=EventId is qualified or legacy; C2=its embedded
    // owner is primary/child; C3=the committed pending call and reply kind
    // match; C4=a legacy call/type pair has one or multiple pending owners;
    // C5=the qualified source coordinate is current or stale; C6=one owner
    // has one or multiple distinct pending calls; C7=the committed public
    // tool-use family is Agent/Custom/MCP. Effects:
    // E1=return one canonical primary/child target plus Runtime call id and
    // derive primary activity ownership from that same target;
    // E2=reject before persistence; E3=distinct calls on one owner resolve
    // independently in either order; E4=a duplicate call is rejected and a
    // partial reply leaves the other call unresolved. The qualified Event id
    // is the sole public routing authority; the current projected id fences
    // call reuse. Legacy raw ids are accepted only for upgrade recovery when
    // committed state proves one unique owner.
    // Decision table:
    // | Rule | Id | Owner | C3 | Legacy owners | Source | Effect |
    // | R1 | qualified | child | T | - | current | E1 child |
    // | R2 | qualified | root | T | - | current | E1 root |
    // | R3 | legacy | root/child | T | one | - | E1 owner |
    // | R4 | legacy | any | T | many | - | E2 |
    // | R5 | either | any | F | any | any | E2 |
    // | R10 | qualified | none | - | - | - | E2 no pending owner |
    // R10 rejects replies without a committed pending owner. Host config H5
    // proves real auto-deny emits no ticket; SDK A4 pins non-ask HTTP rejection.
    // | R6 | qualified | any | T | - | stale | E2 |
    // | R7 | qualified | same owner, two calls | T | - | current | E3 |
    // | R8 | qualified | same owner, duplicate/partial | T | - | current | E4 |
    // | R9 | qualified | any | reply family differs from C7 | - | current | E2 |
    let session_id = "sesn-route";
    let primary_thread_id = public_thread_id(session_id, session_id);
    let child_id = "sthr-route-child";
    let child_two_id = "sthr-route-child-two";
    let make = |target: SessionThreadTarget,
                public_thread_id: &str,
                source_id: &str,
                call_id: &str,
                client_executed: bool| PendingToolReplyCandidate {
        key: PendingToolReplyKey {
            target,
            expected_thread_version: 7,
            expected_run_id: RunId(format!("run-{call_id}")),
            expected_correlation_id: format!("correlation-{call_id}"),
            runtime_call_id: call_id.into(),
            client_executed,
        },
        answered_pending_commit_cursor: 41,
        projected_event_id: Some(managed_tool_event_id(public_thread_id, source_id, call_id)),
        projected_family: Some(if client_executed {
            ProjectedToolUseFamily::Custom
        } else {
            ProjectedToolUseFamily::Tool
        }),
    };
    let mut candidates = vec![
        make(
            SessionThreadTarget::Primary,
            &primary_thread_id,
            "root-source",
            "root-call",
            true,
        ),
        make(
            SessionThreadTarget::Primary,
            &primary_thread_id,
            "root-source-two",
            "root-call-two",
            true,
        ),
        make(
            SessionThreadTarget::Child(ThreadId(child_id.into())),
            child_id,
            "child-source",
            "child-call",
            true,
        ),
        make(
            SessionThreadTarget::Child(ThreadId(child_id.into())),
            child_id,
            "child-source-two",
            "child-call-two",
            true,
        ),
        make(
            SessionThreadTarget::Child(ThreadId("sthr-confirm".into())),
            "sthr-confirm",
            "confirm-source",
            "confirm-call",
            false,
        ),
        make(
            SessionThreadTarget::Child(ThreadId("sthr-ambiguous-one".into())),
            "sthr-ambiguous-one",
            "ambiguous-source-one",
            "ambiguous-call",
            true,
        ),
        make(
            SessionThreadTarget::Child(ThreadId(child_two_id.into())),
            child_two_id,
            "ambiguous-source-two",
            "ambiguous-call",
            true,
        ),
        make(
            SessionThreadTarget::Child(ThreadId("sthr-legacy-child".into())),
            "sthr-legacy-child",
            "legacy-source",
            "legacy-child-call",
            true,
        ),
    ];
    let mut generic_tool = make(
        SessionThreadTarget::Primary,
        &primary_thread_id,
        "generic-source",
        "generic-tool-call",
        true,
    );
    generic_tool.projected_family = Some(ProjectedToolUseFamily::Tool);
    candidates.push(generic_tool);
    let public_id = |call_id: &str| {
        candidates
            .iter()
            .find(|candidate| candidate.key.runtime_call_id == call_id)
            .and_then(|candidate| candidate.projected_event_id.as_deref())
            .expect("candidate has a projected id")
    };
    let child_public_id = public_id("child-call");
    let root_public_id = public_id("root-call");

    let resolved_child = ManagedState::resolve_tool_reply(
        session_id,
        child_public_id,
        ToolReplyFamily::CustomResult,
        &candidates,
    )
    .expect("R1/E1 qualified id routes to child");
    assert_eq!(
        resolved_child.key.target,
        SessionThreadTarget::Child(ThreadId(child_id.into())),
        "R1/E1"
    );
    assert!(
        matches!(resolved_child.key.target, SessionThreadTarget::Child(_)),
        "R1/E1 child owns its required-action activity"
    );
    assert_eq!(resolved_child.key.runtime_call_id, "child-call", "R1/E1");
    let root = ManagedState::resolve_tool_reply(
        session_id,
        root_public_id,
        ToolReplyFamily::CustomResult,
        &candidates,
    )
    .expect("R2/E1 qualified root");
    assert_eq!(root.key.target, SessionThreadTarget::Primary, "R2/E1");
    assert_eq!(
        root.key.target,
        SessionThreadTarget::Primary,
        "R2/E1 root activity"
    );
    let legacy_root = ManagedState::resolve_tool_reply(
        session_id,
        "root-call",
        ToolReplyFamily::CustomResult,
        &candidates,
    )
    .expect("R3/E1 unique legacy root");
    assert_eq!(
        legacy_root.key.target,
        SessionThreadTarget::Primary,
        "R3/E1"
    );
    let legacy_child = ManagedState::resolve_tool_reply(
        session_id,
        "legacy-child-call",
        ToolReplyFamily::CustomResult,
        &candidates,
    )
    .expect("R3/E1 unique legacy child");
    assert_eq!(
        legacy_child.key.target,
        SessionThreadTarget::Child(ThreadId("sthr-legacy-child".into())),
        "R3/E1"
    );
    assert!(
        ManagedState::resolve_tool_reply(
            session_id,
            "ambiguous-call",
            ToolReplyFamily::CustomResult,
            &candidates,
        )
        .is_err(),
        "R4/E2 legacy id cannot choose among owners"
    );
    assert!(
        ManagedState::resolve_tool_reply(
            session_id,
            child_public_id,
            ToolReplyFamily::Confirmation,
            &candidates,
        )
        .is_err(),
        "R5/E2 wrong reply kind"
    );
    let no_pending_owner = managed_tool_event_id(child_id, "child-source", "denied-call");
    let no_owner = ManagedState::resolve_tool_reply(
        session_id,
        &no_pending_owner,
        ToolReplyFamily::Confirmation,
        &candidates,
    );
    assert!(
        no_owner.is_err(),
        "R10/E2 no pending owner cannot be confirmed"
    );
    let stale_child_id = managed_tool_event_id(child_id, "stale-source", "child-call");
    assert!(
        ManagedState::resolve_tool_reply(
            session_id,
            &stale_child_id,
            ToolReplyFamily::CustomResult,
            &candidates,
        )
        .is_err(),
        "R6/E2 stale qualified source"
    );
    assert!(
        ManagedState::resolve_tool_reply(
            session_id,
            public_id("child-call"),
            ToolReplyFamily::ToolResult,
            &candidates,
        )
        .is_err(),
        "R9/E2 generic result cannot answer agent.custom_tool_use"
    );
    assert!(
        ManagedState::resolve_tool_reply(
            session_id,
            public_id("generic-tool-call"),
            ToolReplyFamily::CustomResult,
            &candidates,
        )
        .is_err(),
        "R9/E2 custom result cannot answer agent.tool_use"
    );
    let generic = ManagedState::resolve_tool_reply(
        session_id,
        public_id("generic-tool-call"),
        ToolReplyFamily::ToolResult,
        &candidates,
    )
    .expect("R9 matching agent.tool_use result");
    assert_eq!(generic.key.expected_run_id.0, "run-generic-tool-call");
    assert_eq!(
        generic.key.expected_correlation_id,
        "correlation-generic-tool-call"
    );

    for (owner, first_call, second_call) in [
        (SessionThreadTarget::Primary, "root-call", "root-call-two"),
        (
            SessionThreadTarget::Child(ThreadId(child_id.into())),
            "child-call",
            "child-call-two",
        ),
    ] {
        let owner_candidates = candidates
            .iter()
            .filter(|candidate| {
                candidate.key.target == owner
                    && matches!(
                        candidate.key.runtime_call_id.as_str(),
                        call if call == first_call || call == second_call
                    )
            })
            .cloned()
            .collect::<Vec<_>>();
        for order in [[first_call, second_call], [second_call, first_call]] {
            let mut unresolved = owner_candidates
                .iter()
                .map(|candidate| candidate.key.clone())
                .collect::<std::collections::HashSet<_>>();
            let first = ManagedState::resolve_tool_reply(
                session_id,
                public_id(order[0]),
                ToolReplyFamily::CustomResult,
                &owner_candidates,
            )
            .expect("R7/E3 first same-owner reply");
            ManagedState::consume_tool_reply_identity(&mut unresolved, &first)
                .expect("R7/E3 first identity");
            assert!(!unresolved.is_empty(), "R8/E4 partial remains unresolved");
            for followup in [
                InboundEvent::UserMessage {
                    content: vec![ContentBlock::text("continue")],
                },
                InboundEvent::SystemMessage {
                    content: vec![ContentBlock::text("context")],
                },
            ] {
                assert!(
                    ManagedState::unresolved_tool_replies_block_followup(&followup, &unresolved,),
                    "R8/E4 partial reply blocks user/system follow-up"
                );
            }
            assert!(
                ManagedState::consume_tool_reply_identity(&mut unresolved, &first).is_err(),
                "R8/E4 duplicate same-call reply"
            );
            let second = ManagedState::resolve_tool_reply(
                session_id,
                public_id(order[1]),
                ToolReplyFamily::CustomResult,
                &owner_candidates,
            )
            .expect("R7/E3 second same-owner reply");
            ManagedState::consume_tool_reply_identity(&mut unresolved, &second)
                .expect("R7/E3 second identity");
            assert!(unresolved.is_empty(), "R7/E3 both orders complete");
        }
    }
}

async fn pending_child_reply_fixture(
    label: &str,
    client_executed: bool,
    declared_custom: bool,
) -> (RehydrateFake, Arc<ManagedState>, String, String, String) {
    let runtime = RehydrateFake::default();
    let family = if declared_custom {
        FrozenTestToolFamily::Custom
    } else if client_executed {
        FrozenTestToolFamily::AgentAlwaysAllow
    } else {
        FrozenTestToolFamily::AgentAlwaysAsk
    };
    let tool_name = if declared_custom {
        "client_lookup"
    } else {
        "bash"
    };
    let state = Arc::new(
        ManagedState::new(runtime.clone())
            .await
            .with_config_source(Arc::new(FrozenToolFamilyProfiles::uniform(
                "coder",
                &["researcher"],
                family,
                tool_name,
            ))),
    );
    let session = state
        .create_session(
            serde_json::from_value(serde_json::json!({
                "agent":"coder", "environment_id":"env_default"
            }))
            .unwrap(),
            awaken_tenancy::DEFAULT_WORKSPACE_ID,
        )
        .await
        .unwrap();
    state.reconcile_session_realizations().await;
    let child_id = format!("sthr-route-{label}");
    let child_run = RunId(format!("run-route-{label}"));
    let call_id = format!("call-route-{label}");
    runtime.install_agent_coordination_prefix(
        &session.id,
        RunId("root".into()),
        0,
        &call_id,
        CoordinatedThreadLink {
            session_id: SessionId::from(&session.id),
            thread_id: ThreadId(child_id.clone()),
            target: CoordinatedThreadTarget::Agent {
                agent_id: "researcher".into(),
            },
            created_by_operation_id: ToolBatch::operation_id_for_step(
                &RunId("root".into()),
                0,
                &call_id,
            ),
            latest_run_id: Some(child_run.clone()),
        },
    );
    runtime.committed_by_thread.lock().insert(
        child_id.clone(),
        vec![Message::new(
            MessageId(format!("message-route-{label}")),
            Role::Assistant,
            vec![ContentBlock::tool_use(
                &call_id,
                tool_name,
                serde_json::json!({"label":label}),
            )],
        )],
    );
    // The ToolUse and Awaiting belong to the same committed Thread boundary.
    // Later lifecycle commits must not make the recovery fixture redate this
    // already-issued Message and change its public source identity.
    runtime
        .message_cursors_by_thread
        .lock()
        .insert(child_id.clone(), vec![2]);
    runtime.pending_by_thread.lock().insert(
        child_id.clone(),
        Pending {
            tool_use_id: call_id.clone(),
            name: tool_name.into(),
            input: serde_json::json!({"label":label}),
            client_executed,
        },
    );
    runtime.lifecycle.lock().extend([
        lifecycle(
            1,
            &child_id,
            &child_run,
            RunLifecycleEventKind::Running,
            RunState::Running,
        ),
        lifecycle(
            2,
            &child_id,
            &child_run,
            RunLifecycleEventKind::Awaiting,
            RunState::Awaiting,
        ),
    ]);
    state.refresh_committed_events(&session.id).await.unwrap();
    let public_event_id = state
        .list_thread_events(&session.id, &child_id, None, None)
        .unwrap()
        .data
        .into_iter()
        .find(|event| {
            matches!(
                event.kind,
                OutboundKind::AgentToolUse { .. }
                    | OutboundKind::AgentCustomToolUse { .. }
                    | OutboundKind::AgentMcpToolUse { .. }
            )
        })
        .expect("child pending tool is projected")
        .id;
    (runtime, state, session.id, child_id, public_event_id)
}

#[tokio::test]
async fn terminal_tool_reply_rejects_new_admission_but_replays_exact_receipt() {
    // Cause/effect table: C1 an exact reply to a current Awaiting child passes
    // strict admission and is retained under one request key; C2 that Run ends
    // (all eight closed terminal/failure classes); C3 its obsolete ticket is
    // absent or remains in the recovery fixture; C4 the reply has a new key or
    // the exact retained key/body. R1 Awaiting => exact positive admission.
    // R2 Ended + either C3 + new key => reject before a new root batch/Runtime
    // delivery. R3 Ended + either C3 + exact key/body => original receipt, no
    // recovery reads or Runtime delivery. For R2/R3 compare durable root,
    // transcript and recorded executor calls. The existing fixture supplies
    // committed snapshots; SQL atomicity and concurrent commits are outside
    // this protocol test (shared store conformance owns the commit fence).
    use awaken_agent_contract::agent::run::Failure;
    for cause in [
        EndCause::NaturalEnd,
        EndCause::MaxSteps,
        EndCause::Cancelled,
        EndCause::Stopped("policy".into()),
        EndCause::Error(Failure::Inference {
            code: "fault".into(),
            message: "failed".into(),
            retry_after_secs: None,
        }),
        EndCause::Error(Failure::CapabilityBound),
        EndCause::Error(Failure::StateConflict),
        EndCause::Indeterminate,
    ] {
        for residual in [false, true] {
            let (runtime, state, session_id, child_id, public_event_id) =
                pending_child_reply_fixture("terminal-result", true, false).await;
            let request = SendEventsRequest {
                events: vec![InboundEvent::UserToolResult {
                    tool_use_id: public_event_id,
                    content: Some(vec![ContentBlock::text("accepted result")]),
                    is_error: false,
                }],
            };
            let validated = state
                .validate_event_batch(&session_id, &request.events)
                .await
                .expect("R1 exact Awaiting reply is admissible");
            let fingerprint =
                awaken_agent_contract::stable_fingerprint(&(&request, &None::<String>));
            let retained = state
                .application
                .event_batches()
                .append_owned_session_event_batch(
                    &awaken_session_application::SessionRootReads::authorize(
                        &*state.application.queries(),
                        &state.resolve_owner(&session_id).await.unwrap().unwrap(),
                        &SessionId::from(&session_id),
                    )
                    .await
                    .unwrap(),
                    validated.inputs,
                    None,
                    None,
                    Some(("original".into(), fingerprint)),
                )
                .await
                .expect("R1 retain the exact accepted receipt")
                .into_batch()
                .expect("this fixture requires a retained Event batch");
            let expected = SendEventsResponse {
                data: accepted_inbound_receipts(&session_id, &retained)
                    .into_iter()
                    .map(|projection| projection.event)
                    .collect(),
            };
            let kind = match &cause {
                EndCause::Cancelled => RunLifecycleEventKind::Cancelled,
                EndCause::Error(_) | EndCause::Indeterminate => RunLifecycleEventKind::Failed,
                _ => RunLifecycleEventKind::Completed,
            };
            runtime.lifecycle.lock().push(lifecycle(
                3,
                &child_id,
                &RunId("run-route-terminal-result".into()),
                kind,
                RunState::Ended(cause.clone()),
            ));
            if !residual {
                runtime.pending_by_thread.lock().remove(&child_id);
            }
            let before = serde_json::to_value(
                state
                    .roles
                    .roots
                    .session(&SessionId::from(&session_id))
                    .await
                    .unwrap(),
            )
            .unwrap();
            let transcript = runtime.committed_by_thread.lock().clone();
            let deliveries = runtime.thread_tool_replies.lock().clone();
            assert!(
                state
                    .send_events_attributed(
                        &session_id,
                        request.clone(),
                        None,
                        Some("late-new".into()),
                    )
                    .await
                    .is_err(),
                "R2 new late result must be rejected"
            );
            assert_eq!(
                serde_json::to_value(
                    state
                        .roles
                        .roots
                        .session(&SessionId::from(&session_id))
                        .await
                        .unwrap()
                )
                .unwrap(),
                before,
                "R2 no root mutation"
            );
            let reads = runtime.reads.count("recovery");
            let replay = state
                .send_events_attributed(&session_id, request, None, Some("original".into()))
                .await
                .expect("R3 exact retained receipt remains replayable");
            assert_eq!(
                serde_json::to_value(replay).unwrap(),
                serde_json::to_value(expected).unwrap(),
                "R3 original receipt"
            );
            assert_eq!(
                runtime.reads.count("recovery"),
                reads,
                "R3 no recovery read"
            );
            assert_eq!(
                serde_json::to_value(
                    state
                        .roles
                        .roots
                        .session(&SessionId::from(session_id))
                        .await
                        .unwrap()
                )
                .unwrap(),
                before,
                "R3 no root mutation"
            );
            assert_eq!(
                *runtime.committed_by_thread.lock(),
                transcript,
                "R2/R3 no transcript mutation"
            );
            assert_eq!(
                *runtime.thread_tool_replies.lock(),
                deliveries,
                "R2/R3 no Runtime delivery"
            );
        }
    }
}

#[tokio::test]
async fn retained_unprocessed_tool_reply_queues_a_followup_user_message() {
    // Cause/effect graph: C1 Runtime still exposes one exact permission ticket;
    // C2 the Session root already retains the exact matching ToolReply; C3 that
    // receipt is unprocessed because delivery/recovery has not completed; C4 a
    // standalone UserMessage arrives. Effects: E1 C2 is classified as resolving,
    // not unresolved; E2 C4 is durably admissible behind C2; E3 a pending ticket
    // with no retained reply still blocks follow-up; E4 no second pending ledger
    // is introduced (the root entry's `processed` bit remains authoritative).
    //
    // | Rule | Runtime ticket | retained exact reply | processed | follow-up |
    // |---|---|---|---|---|
    // | AR1 | yes | no  | n/a   | reject (E3) |
    // | AR2 | yes | yes | false | queue (E1+E2+E4) |
    // | AR3 | yes | yes | true  | Runtime replay/projection owns closure |
    let (_runtime, state, session_id, _child_id, public_event_id) =
        pending_child_reply_fixture("retained-followup", false, false).await;
    assert!(
        state
            .validate_event_batch(
                &session_id,
                &[InboundEvent::UserMessage {
                    content: vec![ContentBlock::text("must not bypass approval")],
                }],
            )
            .await
            .is_err(),
        "AR1/E3"
    );
    let confirmation = InboundEvent::UserToolConfirmation {
        tool_use_id: public_event_id,
        result: ConfirmResult::Allow,
        deny_message: None,
    };
    let accepted_reply = state
        .validate_event_batch(&session_id, &[confirmation])
        .await
        .expect("AR2 exact confirmation");
    state
        .application
        .event_batches()
        .append_owned_session_event_batch(
            &awaken_session_application::SessionRootReads::authorize(
                &*state.application.queries(),
                &state.resolve_owner(&session_id).await.unwrap().unwrap(),
                &SessionId::from(&session_id),
            )
            .await
            .unwrap(),
            accepted_reply.inputs,
            None,
            None,
            None,
        )
        .await
        .expect("AR2 retain reply without driving it")
        .into_batch()
        .expect("this fixture requires a retained Event batch");

    let followup = state
        .validate_event_batch(
            &session_id,
            &[InboundEvent::UserMessage {
                content: vec![ContentBlock::text("continue after approval")],
            }],
        )
        .await
        .expect("AR2 retained reply admits a queued follow-up");
    assert_eq!(
        followup.drive,
        ValidatedEventBatchDrive::LifecycleQueue,
        "AR2/E2 retained resolving reply selects the existing durable queue"
    );
    assert!(
        matches!(
            followup.inputs.as_slice(),
            [SessionEventInput::UserMessage { .. }]
        ),
        "AR2/E2"
    );
    let retained = state
        .roles
        .roots
        .session(&SessionId::from(&session_id))
        .await
        .expect("AR3 retained Session root");
    let reply_batch = retained
        .event_batches
        .iter()
        .find(|batch| {
            batch
                .events
                .iter()
                .any(|entry| matches!(entry.event, SessionEventCommand::ToolReply { .. }))
        })
        .expect("AR3 retained reply batch");
    persist_batch_projection_anchors(&state, &session_id, &reply_batch.batch_id, &[1]).await;
    let ready = state
        .validate_event_batch(
            &session_id,
            &[InboundEvent::UserMessage {
                content: vec![ContentBlock::text("continue after processed approval")],
            }],
        )
        .await
        .expect("AR3 processed reply admits ready follow-up");
    assert_eq!(
        ready.drive,
        ValidatedEventBatchDrive::PreferredBatch,
        "AR3 processed reply preserves request-local ready path"
    );
}

#[tokio::test]
async fn qualified_event_id_routes_every_child_tool_reply_variant() {
    // Causes: the fixtures below establish `qualified event id routes every child tool reply
    // variant` with the concrete inputs, state, dependencies, and failure triggers used by this
    // case.
    // Constraints/invariants: committed Session, Run, and transcript facts are the only durable
    // truth; live, warm, and cold projections may not diverge or mint a second lifecycle.
    // Decision rule: evaluate every labeled cause partition in this test; each matching rule
    // selects only its stated effect and preserves the authority constraint.
    // Cause/effect graph: C0=the child Agent freezes an Agent toolset with
    // always-ask/always-allow policy or an exact custom client descriptor;
    // C1=a child has a committed permission/custom wait; C2=the pending
    // projection is permission, declared custom, or self-hosted
    // Agent-toolset; C3=the reply is the exact matching confirmation,
    // custom_tool_result, or tool_result family; C4=its qualified public
    // EventId embeds that child; C5=the reply is replayed after the
    // ticket is consumed; C6=the validation read may also observe unrelated
    // committed Runtime facts; C7=a primary-visible requires_action boundary
    // references the child Event id; C8=a child Agent-toolset Event is not
    // referenced. Effects: E1=all three variants deliver through the same
    // typed Thread-reply port with the Runtime call id and exact family;
    // E2=the canonical child id is echoed into parent/child projections;
    // E3=C5 is rejected before another matching receipt or delivery,
    // independently of C6; E4=C7 makes the exact child tool-use visible in
    // both primary list and live projection; E5=C8 remains child-private;
    // E6=a subsequently committed Runtime ToolResult is public only for the
    // server-executed confirmation path, because custom/generic client results
    // already have one exact public receipt.
    // Primary activity ownership is covered directly
    // by the resolver decision table above; total event count is not a reply
    // atomicity oracle because the sole committed projector remains live.
    // Decision table:
    // | Rule | Frozen family | Pending kind | Reply event | Qualified id | Replay | Runtime result | Effects |
    // | R1 | Agent/ask | permission | confirmation | T | F | public | E1,E2,E4,E6 |
    // | R2 | custom | client | custom result | T | F | suppressed duplicate | E1,E2,E4,E6 |
    // | R3 | Agent/allow | client | generic result | T | F | suppressed duplicate | E1,E2,E4,E6 |
    // | R4 | matching frozen family | matching prior kind | matching reply | T | T | any | E3 |
    // | R5 | Agent/allow | client | none | T | F | any | E5 |
    for (label, client_executed, declared_custom) in [
        ("confirmation", false, false),
        ("custom", true, true),
        ("generic", true, false),
    ] {
        let (runtime, state, session_id, child_id, public_event_id) =
            pending_child_reply_fixture(label, client_executed, declared_custom).await;
        let primary_event = state
            .list_events(&session_id, None, None, false)
            .unwrap()
            .data
            .into_iter()
            .find(|event| event.id == public_event_id)
            .expect("R1-R3/E4 primary list closes requires_action reference");
        assert!(
            matches!(
                &primary_event.kind,
                OutboundKind::AgentToolUse {
                    session_thread_id: Some(target),
                    ..
                }
                    | OutboundKind::AgentCustomToolUse {
                        session_thread_id: Some(target),
                        ..
                    }
                    | OutboundKind::AgentMcpToolUse {
                        session_thread_id: Some(target),
                        ..
                    }
                    if target == &child_id
            ),
            "R1-R3/E4 primary routing hint {label}"
        );
        let committed_event = {
            let sessions = state
                .sessions
                .lock()
                .unwrap_or_else(|poisoned| panic!("{poisoned}"));
            sessions[&session_id]
                .events
                .iter()
                .find(|event| event.id == public_event_id)
                .cloned()
                .expect("R1-R3 committed child event")
        };
        assert_eq!(
            state
                .project_committed_event_for_thread(&session_id, &session_id, committed_event,)
                .expect("R1-R3/E4 live projection closes the same reference")
                .id,
            public_event_id,
            "R1-R3/E4 list/live identity"
        );
        let inbound = match label {
            "confirmation" => InboundEvent::UserToolConfirmation {
                tool_use_id: public_event_id.clone(),
                result: ConfirmResult::Allow,
                deny_message: None,
            },
            "custom" => InboundEvent::UserCustomToolResult {
                custom_tool_use_id: public_event_id.clone(),
                content: Some(vec![ContentBlock::text("custom result")]),
                is_error: false,
            },
            "generic" => InboundEvent::UserToolResult {
                tool_use_id: public_event_id.clone(),
                content: Some(vec![ContentBlock::text("generic result")]),
                is_error: false,
            },
            _ => unreachable!(),
        };
        state
            .send_events(
                &session_id,
                SendEventsRequest {
                    events: vec![inbound.clone()],
                },
            )
            .await
            .unwrap();

        {
            let replies = runtime.thread_tool_replies.lock();
            assert_eq!(replies.len(), 1, "R1-R3/E1 {label}");
            assert_eq!(
                replies[0].target,
                SessionThreadTarget::Child(ThreadId(child_id.clone())),
                "R1-R3/E1"
            );
            assert_eq!(
                replies[0].tool_use_id,
                format!("call-route-{label}"),
                "R1-R3/E1"
            );
            match (&replies[0].reply, label) {
                (
                    SessionThreadToolReply::Confirm(PermissionDecision::Allow { note: None }),
                    "confirmation",
                )
                | (
                    SessionThreadToolReply::Custom {
                        is_error: false, ..
                    },
                    "custom",
                )
                | (
                    SessionThreadToolReply::Result {
                        is_error: false, ..
                    },
                    "generic",
                ) => {}
                other => panic!("R1-R3/E1 unexpected reply: {other:?}"),
            }
        }

        assert!(
            state
                .list_thread_events(&session_id, &child_id, None, None)
                .unwrap()
                .data
                .iter()
                .any(|event| match &event.kind {
                    OutboundKind::UserToolConfirmation {
                        session_thread_id: Some(target),
                        ..
                    }
                    | OutboundKind::UserCustomToolResult {
                        session_thread_id: Some(target),
                        ..
                    }
                    | OutboundKind::UserToolResult {
                        session_thread_id: Some(target),
                        ..
                    } => target == &child_id,
                    _ => false,
                }),
            "R1-R3/E2 {label}"
        );
        let receipt_type = match label {
            "confirmation" => "user.tool_confirmation",
            "custom" => "user.custom_tool_result",
            "generic" => "user.tool_result",
            _ => unreachable!(),
        };
        let receipt_count = state
            .list_events(&session_id, None, None, false)
            .unwrap()
            .data
            .iter()
            .filter(|event| event.type_str() == receipt_type)
            .count();
        assert!(
            state
                .send_events(
                    &session_id,
                    SendEventsRequest {
                        events: vec![inbound],
                    },
                )
                .await
                .is_err(),
            "R4/E3 {label}"
        );
        assert_eq!(
            state
                .list_events(&session_id, None, None, false)
                .unwrap()
                .data
                .iter()
                .filter(|event| event.type_str() == receipt_type)
                .count(),
            receipt_count,
            "R4/E3 no replay receipt {label}"
        );
        assert_eq!(
            runtime.thread_tool_replies.lock().len(),
            1,
            "R4/E3 one delivery {label}"
        );

        runtime.pending_by_thread.lock().remove(&child_id);
        runtime
            .committed_by_thread
            .lock()
            .get_mut(&child_id)
            .expect("R1-R3 child transcript")
            .push(Message::new(
                MessageId(format!("result-route-{label}")),
                Role::Tool,
                vec![ContentBlock::tool_result(
                    format!("call-route-{label}"),
                    vec![ContentBlock::text(format!("{label} result"))],
                )],
            ));
        runtime
            .message_cursors_by_thread
            .lock()
            .get_mut(&child_id)
            .expect("R1-R3 child Message cursors")
            .push(3);
        runtime.lifecycle.lock().extend([
            lifecycle(
                3,
                &child_id,
                &RunId(format!("run-route-{label}")),
                RunLifecycleEventKind::Resumed,
                RunState::Running,
            ),
            lifecycle(
                4,
                &child_id,
                &RunId(format!("run-route-{label}")),
                RunLifecycleEventKind::Completed,
                RunState::Ended(EndCause::NaturalEnd),
            ),
        ]);
        state.refresh_committed_events(&session_id).await.unwrap();
        let public_result_count = state
            .list_thread_events(&session_id, &child_id, None, None)
            .unwrap()
            .data
            .iter()
            .filter(|event| {
                matches!(
                    &event.kind,
                    OutboundKind::AgentToolResult { tool_use_id, .. }
                        if tool_use_id == &public_event_id
                )
            })
            .count();
        assert_eq!(
            public_result_count,
            usize::from(label == "confirmation"),
            "R1-R3/E6 {label}"
        );
    }

    let unreferenced = Event {
        id: "mtool_v1_unreferenced".into(),
        kind: OutboundKind::AgentToolUse {
            name: "internal_child_tool".into(),
            input: serde_json::json!({}),
            evaluated_permission: Some(EvaluatedPermission::Allow),
            evaluation: None,
            session_thread_id: None,
        },
        processed_at: Some(LEGACY_UNRECORDED_AT.into()),
    };
    assert!(
        ManagedState::project_event_for_thread(
            "session",
            "session",
            unreferenced,
            Some("sthr-child"),
            false,
        )
        .is_none(),
        "R5/E5 unreferenced child Agent tools remain private"
    );
}

#[tokio::test]
async fn legacy_tool_reply_id_routes_one_pending_owner() {
    // Cause/effect graph: C0=root and child freeze the same custom client
    // descriptor; C1=a pre-qualification reply carries only a Runtime call
    // id; C2=one child or both root+child currently expose the same
    // call/custom-result family.
    // Effects: E1=one owner is routed through the canonical child reply port;
    // E2=multiple owners are rejected before a receipt/delivery.
    // Decision table (C0 is true for every rule):
    // | Rule | Frozen family | Matching owners | Effect |
    // | L1 | custom | child only | E1 |
    // | L2 | custom | root + child | E2 |
    let (runtime, state, session_id, child_id, _) =
        pending_child_reply_fixture("legacy-unique", true, true).await;
    state
        .send_events(
            &session_id,
            SendEventsRequest {
                events: vec![InboundEvent::UserCustomToolResult {
                    custom_tool_use_id: "call-route-legacy-unique".into(),
                    content: Some(vec![ContentBlock::text("legacy result")]),
                    is_error: false,
                }],
            },
        )
        .await
        .expect("L1/E1 unique legacy child");
    assert_eq!(
        runtime.thread_tool_replies.lock()[0].target,
        SessionThreadTarget::Child(ThreadId(child_id)),
        "L1/E1"
    );
}

#[tokio::test]
async fn legacy_tool_reply_id_rejects_ambiguous_pending_owners() {
    // L2 from the legacy-id ownership decision table above is intentionally a
    // separate async fixture. Keeping both full ManagedState fixtures alive in
    // one test future exceeded the default libtest thread stack after runtime
    // profiles grew, even though neither production path recursed.
    let (runtime, state, session_id, _child_id, _) =
        pending_child_reply_fixture("legacy-ambiguous", true, true).await;
    *runtime.pending.lock() = Some(Pending {
        tool_use_id: "call-route-legacy-ambiguous".into(),
        name: "client_lookup".into(),
        input: serde_json::json!({"owner":"root"}),
        client_executed: true,
    });
    runtime
        .committed_by_thread
        .lock()
        .get_mut(&session_id)
        .expect("L2 canonical root transcript")
        .push(Message::new(
            MessageId("message-route-legacy-ambiguous-root".into()),
            Role::Assistant,
            vec![ContentBlock::tool_use(
                "call-route-legacy-ambiguous",
                "client_lookup",
                serde_json::json!({"owner":"root"}),
            )],
        ));
    runtime
        .message_cursors_by_thread
        .lock()
        .get_mut(&session_id)
        .expect("L2 canonical root transcript coordinates")
        .push(4);
    let root_run = RunId("run-route-legacy-ambiguous-root".into());
    runtime.lifecycle.lock().extend([
        lifecycle(
            3,
            &session_id,
            &root_run,
            RunLifecycleEventKind::Running,
            RunState::Running,
        ),
        lifecycle(
            4,
            &session_id,
            &root_run,
            RunLifecycleEventKind::Awaiting,
            RunState::Awaiting,
        ),
    ]);
    state.refresh_committed_events(&session_id).await.unwrap();
    let before = state
        .list_events(&session_id, None, None, false)
        .unwrap()
        .data
        .len();
    assert!(
        state
            .send_events(
                &session_id,
                SendEventsRequest {
                    events: vec![InboundEvent::UserCustomToolResult {
                        custom_tool_use_id: "call-route-legacy-ambiguous".into(),
                        content: Some(vec![ContentBlock::text("ambiguous")]),
                        is_error: false,
                    }],
                },
            )
            .await
            .is_err(),
        "L2/E2 legacy id cannot choose among owners"
    );
    assert_eq!(
        state
            .list_events(&session_id, None, None, false)
            .unwrap()
            .data
            .len(),
        before,
        "L2/E2 no receipt"
    );
    assert!(
        runtime.thread_tool_replies.lock().is_empty(),
        "L2/E2 no delivery"
    );
}

#[tokio::test]
async fn running_dto_and_aggregate_event_publish_as_one_candidate() {
    // Causes: the fixtures below establish `cached running dto` with the concrete inputs, state,
    // dependencies, and failure triggers used by this case.
    // Constraints/invariants: committed Session, Run, and transcript facts are the only durable
    // truth; live, warm, and cold projections may not diverge or mint a second lifecycle.
    // Decision rule: evaluate every labeled cause partition in this test; each matching rule
    // selects only its stated effect and preserves the authority constraint.
    // Cause/effect graph: C1 the canonical Session activity CAS has committed
    // Running; C2 the disposable Session DTO still reflects the previous
    // published candidate; C3 the latest committed root lifecycle fact is
    // Running; C4 a live subscriber is already attached; C5 the identical
    // committed prefix is refreshed again. Effects: E1 C1+C2+C3 append and
    // broadcast aggregate Running before primary Thread Running; E2 the
    // lifecycle cursor advances through C3; E3 C5 appends and broadcasts
    // nothing; E4 C5 does not advance the process-local cache CAS coordinate.
    // The DTO is current-state projection only and cannot prove an append-only
    // history edge already exists.
    //
    // | Rule | Session | DTO | Root lifecycle | Refresh | Effects |
    // |---|---|---|---|---|---|
    // | O1 | Running | previous | latest Running | first | E1,E2 |
    // | O2 | Running | Running | same prefix | repeat | E3,E4 |
    let runtime = LifecycleRuntime::default();
    let state = ManagedState::new(runtime.clone()).await;
    let session = state
        .create_session(
            serde_json::from_value(serde_json::json!({
                "agent":"coder", "environment_id":"env_default"
            }))
            .unwrap(),
            awaken_tenancy::DEFAULT_WORKSPACE_ID,
        )
        .await
        .unwrap();
    state.reconcile_session_realizations().await;
    let (snapshot, mut live) = state.stream_subscribe(&session.id).unwrap();
    assert!(snapshot.is_empty(), "O1 starts without event history");

    state
        .application
        .activities()
        .begin_activity(&SessionId::from(&session.id))
        .await
        .expect("O1/C1 commits aggregate Running");
    assert_eq!(
        state.get_session(&session.id).unwrap().status,
        SessionStatus::Idle,
        "O1/C2 root state cannot publish outside the canonical candidate"
    );
    runtime.lifecycle.lock().unwrap().push(lifecycle(
        1,
        &session.id,
        &RunId("run-order-window".into()),
        RunLifecycleEventKind::Running,
        RunState::Running,
    ));

    state.refresh_committed_events(&session.id).await.unwrap();
    let events = state
        .list_events(&session.id, None, None, false)
        .unwrap()
        .data;
    assert_eq!(
        events.iter().map(Event::type_str).collect::<Vec<_>>(),
        ["session.status_running", "session.thread_status_running"],
        "O1/E1 committed order"
    );
    let first_live = live.try_recv().expect("O1/E1 aggregate live event");
    let second_live = live.try_recv().expect("O1/E1 primary Thread live event");
    assert_eq!(
        [first_live.type_str(), second_live.type_str()],
        ["session.status_running", "session.thread_status_running"],
        "O1/E1 broadcast preserves committed order"
    );
    assert_eq!(
        state.lifecycle_cursor(&session.id).unwrap(),
        lifecycle_cursor(1),
        "O1/E2"
    );
    let first_cache_revision = state
        .sessions
        .lock()
        .unwrap_or_else(|poisoned| panic!("{poisoned}"))
        .get(&session.id)
        .unwrap()
        .cache_revision;

    state.refresh_committed_events(&session.id).await.unwrap();
    assert_eq!(
        state
            .list_events(&session.id, None, None, false)
            .unwrap()
            .data
            .len(),
        2,
        "O2/E3 no duplicate history"
    );
    assert_eq!(
        state
            .sessions
            .lock()
            .unwrap_or_else(|poisoned| panic!("{poisoned}"))
            .get(&session.id)
            .unwrap()
            .cache_revision,
        first_cache_revision,
        "O2/E4 stable refresh is a completed read, not a cache write"
    );
    assert!(
        matches!(
            live.try_recv(),
            Err(tokio::sync::broadcast::error::TryRecvError::Empty)
        ),
        "O2/E3 no duplicate broadcast"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn concurrent_stable_projection_readers_are_all_no_ops() {
    // Cause/effect graph: C1 sixteen readers observe the same cache revision;
    // C2 all durable Session/Thread source coordinates remain unchanged; C3 no
    // overlay mutation races the reads. Effects: E1 every refresh succeeds;
    // E2 cache revision and event history remain unchanged; E3 no reader can
    // exhaust the read budget because another read published an equal source.
    // Decision rule P1=C1+C2+C3=>E1+E2+E3. Source advance and overlay races are
    // covered by the adjacent reverse-writer and overlay-fence tests.
    let state = Arc::new(ManagedState::new(LifecycleRuntime::default()).await);
    let session = state
        .create_session(
            serde_json::from_value(serde_json::json!({
                "agent":"coder", "environment_id":"env_default"
            }))
            .unwrap(),
            awaken_tenancy::DEFAULT_WORKSPACE_ID,
        )
        .await
        .unwrap();
    state.reconcile_session_realizations().await;
    state.refresh_committed_events(&session.id).await.unwrap();
    let before = {
        let sessions = state
            .sessions
            .lock()
            .unwrap_or_else(|poisoned| panic!("{poisoned}"));
        let record = sessions.get(&session.id).unwrap();
        (record.cache_revision, record.events.clone())
    };

    let mut readers = tokio::task::JoinSet::new();
    for _ in 0..16 {
        let state = state.clone();
        let session_id = session.id.clone();
        readers.spawn(async move { state.refresh_committed_events(&session_id).await });
    }
    while let Some(result) = readers.join_next().await {
        result.expect("P1 reader task").expect("P1/E1+E3");
    }

    let after = {
        let sessions = state
            .sessions
            .lock()
            .unwrap_or_else(|poisoned| panic!("{poisoned}"));
        let record = sessions.get(&session.id).unwrap();
        (record.cache_revision, record.events.clone())
    };
    assert_eq!(after, before, "P1/E2 stable readers do not publish");
}

#[tokio::test]
async fn projection_read_budget_handles_commit_bursts_and_bounds_nonconvergence() {
    // Cause/effect graph: C1 stable prefix; C2 twelve successive committed
    // Thread advances, then stable; C3 sources never stabilize; C4 source I/O
    // fails; C5 source I/O stalls. All use a pre-existing coherent warm cache.
    // R1 C1 -> success, no publication/broadcast. R2 C2 -> retry beyond the old
    // four-attempt cutoff, then publish the exact stable version once. R3 C3 ->
    // bounded unavailable, warm cache unchanged. R4 C4 -> original error on the
    // first read (no retry). R5 C5 -> bounded unavailable, no partial publication.
    // Constraints: never skip prefix/CAS fences, retry writes, or leak payloads
    // into diagnostics. Adjacent source/overlay tests own mixed-field safety;
    // this test drives the actual async entrypoint and real snapshot port.
    // R6 drop the disposable cache, then repeat C2 with newer source versions:
    // cold recovery converges through the same owner and preserves exact history.
    use tracing::instrument::WithSubscriber;
    for case in ["stable", "burst", "continuous", "error", "stall"] {
        let runtime = LifecycleRuntime::default();
        let state = ManagedState::new(runtime.clone()).await;
        // This test counts the source reads of each refresh; the warm/cold
        // oracle would read the prefix a second time.
        state.disable_warm_cold_oracle();
        let session = state
            .create_session(
                serde_json::from_value(serde_json::json!({
                    "agent":"coder", "environment_id":"env_default"
                }))
                .unwrap(),
                awaken_tenancy::DEFAULT_WORKSPACE_ID,
            )
            .await
            .unwrap();
        state.reconcile_session_realizations().await;
        runtime.lifecycle.lock().unwrap().push(lifecycle(
            1,
            &session.id,
            &RunId("budget-read-run".into()),
            RunLifecycleEventKind::Running,
            RunState::Running,
        ));
        state.refresh_committed_events(&session.id).await.unwrap();
        let before = state
            .sessions
            .lock()
            .unwrap_or_else(|poisoned| panic!("{poisoned}"))
            .get(&session.id)
            .unwrap()
            .clone();
        let (_, mut live) = state.stream_subscribe(&session.id).unwrap();
        runtime.reads.reset();
        runtime.projection_version_changes.store(
            match case {
                "burst" => 12,
                "continuous" => usize::MAX,
                _ => 0,
            },
            Ordering::SeqCst,
        );
        runtime.reads.fail("recovery", case == "error");
        if case == "stall" {
            runtime.reads.pause_next("recovery");
        }
        let captured = awaken_reliability_testkit::events::CapturedEvents::default();
        let result = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            state
                .refresh_committed_events(&session.id)
                .with_subscriber(captured.clone()),
        )
        .await
        .expect("R3/R5 public read must terminate");
        let after = state
            .sessions
            .lock()
            .unwrap_or_else(|poisoned| panic!("{poisoned}"))
            .get(&session.id)
            .unwrap()
            .clone();
        let reads = runtime.reads.count("recovery");
        let diagnostics = captured.snapshot();
        // R1/R3/R4/R5 reuse the complete frame oracle; the subscription
        // independently detects forbidden publication side effects. R2/R6
        // retain the committed burst/cold-success expectations below.
        if case != "burst" {
            assert!(
                matches!(
                    live.try_recv(),
                    Err(tokio::sync::broadcast::error::TryRecvError::Empty)
                ),
                "{case}: unchanged/failed refresh must not broadcast"
            );
        }
        match case {
            "stable" => {
                result.unwrap();
                refresh_failure::assert_record_frame_eq(&after, &before);
                // R1 completion adds only phase timing, never a conflict or
                // public payload. R3-R5 retain their failure/cancellation
                // assertions; monotonic timing does not introduce awaits or
                // become a projection/ordering authority.
                assert_eq!(
                    diagnostics.len(),
                    2,
                    "R1 build and publication observations"
                );
                let timing = &diagnostics[0];
                let publication = &diagnostics[1];
                assert_eq!(
                    publication.get("message").map(String::as_str),
                    Some("Managed committed projection publication completed")
                );
                assert_eq!(publication.get("session_id"), Some(&session.id));
                assert_eq!(publication.len(), 4, "R1 publication timing has no payload");
                publication
                    .get("publication_ms")
                    .unwrap()
                    .parse::<u64>()
                    .unwrap();
                assert_eq!(
                    timing.get("message").map(String::as_str),
                    Some("Managed committed projection candidate completed")
                );
                assert_eq!(timing.get("session_id"), Some(&session.id));
                let phase_keys = [
                    "outcomes_ms",
                    "snapshots_ms",
                    "lifecycle_ms",
                    "usage_ms",
                    "selection_ms",
                    "validation_ms",
                    "reduction_ms",
                    "canonicalization_ms",
                    "elapsed_ms",
                ];
                assert_eq!(
                    timing.len(),
                    phase_keys.len() + 3,
                    "R1 diagnostics contain identity and timing only"
                );
                for key in phase_keys {
                    timing
                        .get(key)
                        .expect("R1 timing field")
                        .parse::<u64>()
                        .expect("R1 monotonic elapsed milliseconds");
                }
            }
            "burst" => {
                result.expect("R2 normal commit bursts must converge");
                assert!(reads > 8, "R2 regression needs more than four attempts");
                assert_eq!(after.checkpoint.source.root_thread_version, 13);
                assert_eq!(after.cache_revision, before.cache_revision + 1);
                assert!(diagnostics.iter().any(|fields| {
                    fields
                        .get("reason")
                        .is_some_and(|reason| reason == "root_thread_prefix")
                }));
                let expected_events = serde_json::to_value(&after.events).unwrap();
                state
                    .sessions
                    .lock()
                    .unwrap_or_else(|poisoned| panic!("{poisoned}"))
                    .remove(&session.id);
                runtime
                    .projection_version_changes
                    .store(reads + 12, Ordering::SeqCst);
                state
                    .refresh_committed_events(&session.id)
                    .await
                    .expect("R6 cold convergence");
                let sessions = state
                    .sessions
                    .lock()
                    .unwrap_or_else(|poisoned| panic!("{poisoned}"));
                let recovered = sessions.get(&session.id).unwrap();
                assert_eq!(
                    recovered.checkpoint.source.root_thread_version,
                    (reads + 13) as u64
                );
                assert_eq!(
                    serde_json::to_value(&recovered.events).unwrap(),
                    expected_events
                );
                assert!(runtime.reads.count("recovery") - reads > 8);
            }
            "error" => {
                assert!(
                    result
                        .unwrap_err()
                        .to_string()
                        .contains("scripted cold recovery snapshot failure")
                );
                assert_eq!(reads, 1, "R4 infrastructure errors are not retried");
                refresh_failure::assert_record_frame_eq(&after, &before);
            }
            _ => {
                assert!(
                    result.is_err(),
                    "R3/R5 never accept an unstable/stalled read"
                );
                refresh_failure::assert_record_frame_eq(&after, &before);
                assert!(diagnostics.iter().any(|fields| {
                    fields.get("message").is_some_and(|message| {
                        message == "Managed projection read budget exhausted"
                    })
                }));
                if case == "stall" {
                    assert_eq!(reads, 1);
                }
            }
        }
    }
}

#[tokio::test]
async fn cross_replica_pagination_never_rejects_a_cursor_using_an_older_prefix() {
    // Cause/effect graph: C1 two replicas share one durable Session/Runtime;
    // C2 B published an older complete prefix; C3 A issues a newer event cursor;
    // C4 B's next candidate sees stable/burst/continuous source changes;
    // C5 Session or primary Thread Events uses that cursor.
    // Decision table (each endpoint): R1 old known cursor + continuous churn ->
    // coherent prior page/200; R2 newer cursor + finite burst -> refresh/200 with
    // exact suffix; R3 newer cursor + continuous churn -> 503, never false 400;
    // R4 unknown cursor + stable complete refresh -> genuine 400. No read sends
    // a command or changes durable history. Existing full-frame tests own the
    // failure publication invariant; this test exercises both actual HTTP routes.
    // R1w whitespace around a known cursor follows the same canonical cursor
    // normalization before the prior-prefix availability check, even under churn.
    for thread in [false, true] {
        let runtime = LifecycleRuntime::default();
        let repository = Arc::new(ephemeral_session_repo().await);
        let lagging = Arc::new({
            let session_fixture_runtime = runtime.clone();
            let session_fixture_clock = awaken_time::system_clock();
            crate::state::test_support::managed_state_from_parts(
                std::sync::Arc::new(session_fixture_runtime),
                None,
                repository.clone(),
                awaken_protocol_managed_testkit::environment_fixture(session_fixture_clock.clone())
                    .execution,
                session_fixture_clock,
                std::sync::Arc::new(awaken_ext_builtin_tools::WebToolConfigurationCompiler),
            )
        });
        let leading = {
            let session_fixture_runtime = runtime.clone();
            let session_fixture_clock = awaken_time::system_clock();
            crate::state::test_support::managed_state_from_parts(
                std::sync::Arc::new(session_fixture_runtime),
                None,
                repository,
                awaken_protocol_managed_testkit::environment_fixture(session_fixture_clock.clone())
                    .execution,
                session_fixture_clock,
                std::sync::Arc::new(awaken_ext_builtin_tools::WebToolConfigurationCompiler),
            )
        };
        let session = lagging
            .create_session(
                serde_json::from_value(serde_json::json!({
                    "agent":"coder", "environment_id":"env_default"
                }))
                .unwrap(),
                awaken_tenancy::DEFAULT_WORKSPACE_ID,
            )
            .await
            .unwrap();
        lagging.reconcile_session_realizations().await;
        runtime.lifecycle.lock().unwrap().push(lifecycle(
            1,
            &session.id,
            &RunId("pagination-run".into()),
            RunLifecycleEventKind::Running,
            RunState::Running,
        ));
        lagging.refresh_committed_events(&session.id).await.unwrap();
        let old = lagging
            .sessions
            .lock()
            .unwrap_or_else(|poisoned| panic!("{poisoned}"))
            .get(&session.id)
            .unwrap()
            .clone();
        runtime.replace_committed_messages(vec![
            (
                2,
                Message::text(
                    MessageId("pagination-first".into()),
                    Role::Assistant,
                    "first",
                ),
            ),
            (
                3,
                Message::text(
                    MessageId("pagination-second".into()),
                    Role::Assistant,
                    "second",
                ),
            ),
        ]);
        leading.refresh_committed_events(&session.id).await.unwrap();
        let first = leading
            .list_events(&session.id, None, Some(1000), false)
            .unwrap();
        let messages = first
            .data
            .iter()
            .filter(|e| matches!(e.kind, OutboundKind::AgentMessage { .. }))
            .collect::<Vec<_>>();
        assert_eq!(messages.len(), 2);
        let newer_cursor = messages[0].id.clone();
        let suffix_id = messages[1].id.clone();
        let primary = leading.list_threads(&session.id).unwrap()[0].id.clone();
        let endpoint = if thread {
            format!("/v1/sessions/{}/threads/{primary}/events", session.id)
        } else {
            format!("/v1/sessions/{}/events", session.id)
        };
        let app = crate::router(lagging.clone()).layer(axum::Extension(
            awaken_runtime_contract::runs::scope::WorkspaceScope(
                awaken_tenancy::DEFAULT_WORKSPACE_ID.to_string(),
            ),
        ));
        let padded_old_cursor = format!("%20{}%20", old.events[0].id);
        for (rule, cursor, changes, expected) in [
            ("R1", old.events[0].id.as_str(), usize::MAX, StatusCode::OK),
            (
                "R1w",
                padded_old_cursor.as_str(),
                usize::MAX,
                StatusCode::OK,
            ),
            ("R2", newer_cursor.as_str(), 12, StatusCode::OK),
            (
                "R3",
                newer_cursor.as_str(),
                usize::MAX,
                StatusCode::SERVICE_UNAVAILABLE,
            ),
            ("R4", "never-issued", 0, StatusCode::BAD_REQUEST),
        ] {
            lagging
                .sessions
                .lock()
                .unwrap_or_else(|poisoned| panic!("{poisoned}"))
                .insert(session.id.clone(), old.clone());
            runtime.reads.reset();
            runtime
                .projection_version_changes
                .store(changes, Ordering::SeqCst);
            let response = app
                .clone()
                .oneshot(
                    Request::get(format!("{endpoint}?page={cursor}&limit=1000"))
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            let status = response.status();
            let body: serde_json::Value =
                serde_json::from_slice(&response.into_body().collect().await.unwrap().to_bytes())
                    .unwrap();
            assert_eq!(status, expected, "{rule} thread={thread}: {body}");
            if rule == "R2" {
                assert!(
                    body["data"]
                        .as_array()
                        .unwrap()
                        .iter()
                        .any(|e| e["id"] == suffix_id)
                );
                assert!(
                    runtime.reads.count("recovery") > 8,
                    "finite burst really retried"
                );
            }
        }
    }
}

#[tokio::test]
async fn read_only_observation_serves_the_last_complete_prefix_during_continuous_commits() {
    // Cause/effect graph: C1 the canonical reducer has published one complete
    // warm prefix; C2 a later root Thread commit advances between both reads of
    // every new candidate; C3 this caller is a read-only API observation.
    // Effects: E1 C1+C2+C3 returns the prior complete prefix without a 503;
    // E2 it performs one real refresh attempt, publishes/broadcasts nothing,
    // and leaves the entire warm frame unchanged. Cold reads and lifecycle
    // delivery keep the strict bounded-retry behavior in the adjacent budget
    // table, so this fallback cannot acknowledge an undelivered lifecycle fact.
    // C4 initial relations borrow the selected root and usage reuses those
    // relations; C5 the final fresh root has no coordinated children. E3 both
    // root observations remain, the final root is lent to its root-only
    // relationship projection, and a changed final version discards the
    // private candidate. A nonempty final relationship/child set selects the
    // separate trailing-root row tested by the closed predicate table below.
    // This catches both a lost reuse argument and reusing the initial root for
    // final validation instead of observing current truth.
    let runtime = LifecycleRuntime::default();
    let state = ManagedState::new(runtime.clone()).await;
    let session = state
        .create_session(
            serde_json::from_value(serde_json::json!({
                "agent":"coder", "environment_id":"env_default"
            }))
            .unwrap(),
            awaken_tenancy::DEFAULT_WORKSPACE_ID,
        )
        .await
        .unwrap();
    state.reconcile_session_realizations().await;
    runtime.lifecycle.lock().unwrap().push(lifecycle(
        1,
        &session.id,
        &RunId("observation-continuous-run".into()),
        RunLifecycleEventKind::Running,
        RunState::Running,
    ));
    state.refresh_committed_events(&session.id).await.unwrap();
    let before = state
        .sessions
        .lock()
        .unwrap_or_else(|poisoned| panic!("{poisoned}"))
        .get(&session.id)
        .unwrap()
        .clone();
    assert!(
        before.committed_projection_ready,
        "C1 requires a successfully published complete prefix"
    );
    let (_, mut live) = state.stream_subscribe(&session.id).unwrap();
    runtime.reads.reset();
    runtime.coordinated_roots.lock().unwrap().clear();
    runtime
        .projection_version_changes
        .store(usize::MAX, Ordering::SeqCst);

    state
        .refresh_committed_events_for_observation(&session.id, None)
        .await
        .expect("E1 warm observation must remain available while the tail advances");

    let after = state
        .sessions
        .lock()
        .unwrap_or_else(|poisoned| panic!("{poisoned}"))
        .get(&session.id)
        .unwrap()
        .clone();
    refresh_failure::assert_record_frame_eq(&after, &before);
    assert_eq!(
        runtime.reads.count("recovery"),
        2,
        "E2 one candidate reads the root prefix before and after its other sources"
    );
    let roots = runtime.coordinated_roots.lock().unwrap();
    assert_eq!(
        roots.len(),
        2,
        "E3 initial and final relation queries; usage reuses the initial set"
    );
    assert!(
        roots[0].is_some(),
        "E3 initial query borrows the observed root"
    );
    assert!(
        roots[1].is_some() && roots[1] != roots[0],
        "E3 final root-only validation borrows its distinct fresh read"
    );
    assert!(
        matches!(
            live.try_recv(),
            Err(tokio::sync::broadcast::error::TryRecvError::Empty)
        ),
        "E2 stale observation must not manufacture a publication"
    );
}

#[test]
fn coordinated_projection_validation_retains_only_required_trailing_root_reads() {
    // Causes: C1 final coordinated links are empty/nonempty; C2 final child
    // snapshots are empty/nonempty. Effects: E1 root-only validation reuses its
    // fresh selected root; E2 any coordinated evidence requires a trailing root
    // after child reads. The four Boolean rows close the decision table.
    for links in 0..=1 {
        for children in 0..=1 {
            assert_eq!(
                awaken_session_execution_contract::projection_validation_needs_trailing_root(
                    links, children
                ),
                links != 0 || children != 0,
                "C1={links} C2={children}"
            );
        }
    }
}

#[tokio::test]
async fn committed_completion_is_broadcast_and_indexed_once_without_payload_replacement() {
    // Cause/effect graph: C1 an issued id has no processing observation; C2 the
    // canonical candidate adds that observation; C3 the same candidate repeats;
    // C4 its payload or already-known observation changes. Effects: E1 C2
    // broadcasts and indexes the same id once; E2 C3 has no delivery or cache
    // change; E3 C4 rejects the whole candidate and preserves every frame field.
    // R1=C1+C2=>E1; R2=R1+C3=>E2; R3=R1+C4(each axis)=>E3.
    let state = ManagedState::new(LifecycleRuntime::default()).await;
    let session = state
        .create_session(
            serde_json::from_value(
                serde_json::json!({"agent":"coder", "environment_id":"env_default"}),
            )
            .unwrap(),
            awaken_tenancy::DEFAULT_WORKSPACE_ID,
        )
        .await
        .unwrap();
    state.reconcile_session_realizations().await;
    let id = "processing-observation";
    state
        .publish_projection_update(&session.id, |record| {
            record.append_event_once(Event {
                id: id.into(),
                kind: OutboundKind::AgentThinking {},
                processed_at: None,
            });
            Ok(())
        })
        .unwrap();
    let (_, mut receiver, issued_revision) =
        state.stream_projection_subscribe(&session.id).unwrap();
    let observation = "2026-09-27T00:00:00Z";
    let complete = |record: &mut SessionRecord| {
        record
            .events
            .iter_mut()
            .find(|event| event.id == id)
            .unwrap()
            .processed_at = Some(observation.into());
        Ok(())
    };
    state
        .publish_projection_update(&session.id, complete)
        .unwrap();
    let delivered = receiver
        .try_recv()
        .expect("R1 same-id completion broadcast");
    assert_eq!(delivered.id, id, "R1/E1");
    assert_eq!(
        delivered.processed_at.as_deref(),
        Some(observation),
        "R1/E1"
    );
    let page = state
        .stream_delivery_page(&session.id, (issued_revision, usize::MAX))
        .unwrap();
    assert_eq!(page.len(), 1, "R1 indexed behind former history cursor");
    assert_eq!(page[0].1, delivered, "R1 exact same canonical wire");
    let before = state
        .sessions
        .lock()
        .unwrap_or_else(|poisoned| panic!("{poisoned}"))
        .get(&session.id)
        .unwrap()
        .clone();
    state
        .publish_projection_update(&session.id, complete)
        .unwrap();
    assert!(
        matches!(
            receiver.try_recv(),
            Err(tokio::sync::broadcast::error::TryRecvError::Empty)
        ),
        "R2"
    );
    refresh_failure::assert_record_frame_eq(
        state
            .sessions
            .lock()
            .unwrap_or_else(|poisoned| panic!("{poisoned}"))
            .get(&session.id)
            .unwrap(),
        &before,
    );
    // R4 a delayed empty observation retains GET, CAS and delivery state;
    // suppressing a frame while installing its empty candidate would fail.
    state
        .publish_projection_update(&session.id, |record| {
            record
                .events
                .iter_mut()
                .find(|event| event.id == id)
                .unwrap()
                .processed_at = None;
            Ok(())
        })
        .unwrap();
    refresh_failure::assert_record_frame_eq(
        state
            .sessions
            .lock()
            .unwrap_or_else(|poisoned| panic!("{poisoned}"))
            .get(&session.id)
            .unwrap(),
        &before,
    );
    for change_payload in [false, true] {
        assert!(
            state
                .publish_projection_update(&session.id, |record| {
                    let event = record
                        .events
                        .iter_mut()
                        .find(|event| event.id == id)
                        .unwrap();
                    if change_payload {
                        event.kind = OutboundKind::SessionDeleted {};
                    } else {
                        event.processed_at = Some("2026-09-28T00:00:00Z".into());
                    }
                    Ok(())
                })
                .is_err(),
            "R3 axis={change_payload}"
        );
        refresh_failure::assert_record_frame_eq(
            state
                .sessions
                .lock()
                .unwrap_or_else(|poisoned| panic!("{poisoned}"))
                .get(&session.id)
                .unwrap(),
            &before,
        );
        assert!(
            matches!(
                receiver.try_recv(),
                Err(tokio::sync::broadcast::error::TryRecvError::Empty)
            ),
            "R3 no partial broadcast"
        );
    }
}

#[tokio::test]
async fn stale_session_root_cannot_roll_back_the_managed_cache() {
    // Cause/effect graph: C1 cache contains Session revision N; C2 a delayed
    // reader supplies revision N-1; C3 the exact revision N is replayed.
    // Effects: E1 C1+C2 preserves both DTO and cache CAS revision; E2 C1+C3 is
    // also a no-op. Decision rules R1=(older)->E1 and R2=(equal)->E2 cover every
    // non-newer root snapshot. A genuinely newer root is covered by the adjacent
    // running-projection test. Constraint: only monotonically newer Session root
    // truth may mutate the disposable cache.
    let state = ManagedState::new(LifecycleRuntime::default()).await;
    let session = state
        .create_session(
            serde_json::from_value(serde_json::json!({
                "agent":"coder", "environment_id":"env_default"
            }))
            .unwrap(),
            awaken_tenancy::DEFAULT_WORKSPACE_ID,
        )
        .await
        .unwrap();
    state.reconcile_session_realizations().await;
    let stale = state
        .roles
        .roots
        .session(&SessionId::from(&session.id))
        .await
        .unwrap();
    let current = state
        .application
        .activities()
        .begin_activity(&SessionId::from(&session.id))
        .await
        .expect("commit newer root");
    let projection_candidate = |persisted: &PersistedSession| {
        let sessions = state
            .sessions
            .lock()
            .unwrap_or_else(|poisoned| panic!("{poisoned}"));
        let record = sessions.get(&session.id).unwrap();
        let mut candidate = record.clone();
        ManagedState::apply_persisted_session(&mut candidate, persisted)
            .expect("valid projection fixture");
        (record.cache_revision, candidate)
    };
    let (base_revision, candidate) = projection_candidate(&current);
    let cache_before_newer = base_revision;
    assert!(
        state
            .publish_projection_candidate(&session.id, base_revision, candidate,)
            .unwrap(),
        "newer root publishes through the sole CAS owner"
    );
    let before = {
        let sessions = state
            .sessions
            .lock()
            .unwrap_or_else(|poisoned| panic!("{poisoned}"));
        let record = sessions.get(&session.id).unwrap();
        (
            record.cache_revision,
            record.checkpoint.source.session_revision,
            record.session.status,
        )
    };

    // R0 matching CAS + newer source commits exactly one actual cache step.
    // A ghost before/after receipt alone cannot prove the visible token moved.
    assert_eq!(
        before.0,
        cache_before_newer + 1,
        "R0 actual cache revision advances once"
    );

    let (base_revision, candidate) = projection_candidate(&stale);
    assert!(
        !state
            .publish_projection_candidate(&session.id, base_revision, candidate,)
            .unwrap(),
        "R1 stale source is rejected by the canonical publisher"
    );
    let after_older = {
        let sessions = state
            .sessions
            .lock()
            .unwrap_or_else(|poisoned| panic!("{poisoned}"));
        let record = sessions.get(&session.id).unwrap();
        (
            record.cache_revision,
            record.checkpoint.source.session_revision,
            record.session.status,
        )
    };
    assert_eq!(after_older, before, "R1/E1 older root is ignored");

    state.publish_persisted_session(&current).unwrap();
    let after_equal = {
        let sessions = state
            .sessions
            .lock()
            .unwrap_or_else(|poisoned| panic!("{poisoned}"));
        let record = sessions.get(&session.id).unwrap();
        (
            record.cache_revision,
            record.checkpoint.source.session_revision,
            record.session.status,
        )
    };
    assert_eq!(after_equal, before, "R2/E2 exact replay is ignored");
}

#[tokio::test]
async fn failed_committed_projection_does_not_poison_warm_recovery() {
    // Cause/effect graph: C1 one stable committed prefix contains a valid
    // assistant Message followed by a ToolResult whose ToolUse has not yet
    // entered that prefix; C2 projecting C1 performs earlier append/cursor/
    // message-consumption work before tool correlation detects the invalid
    // suffix; C3 a later stable prefix inserts the missing ToolUse before that
    // same result; C4 a live subscriber spans both refreshes. Effects: E1 C1+C2
    // returns the existing fail-closed error; E2 no staged Event, cursor, or
    // message-consumption or other field mutation reaches the warm SessionRecord
    // (complete frame including the CAS token), and C4 sees no broadcast;
    // E3 C3 recovers in the same process without restart and
    // emits the valid text/call/result exactly once; E4 replay is idempotent.
    // Constraint: durable Session, lifecycle, and transcript stores remain the
    // only authorities; the process cache is replaced only after the complete
    // projection and canonicalization succeed.
    //
    // | Rule | Prefix | Prior failed refresh | Repair | Effects |
    // |---|---|---|---|---|
    // | A1 | text + orphan result | no | no | E1,E2 |
    // | A2 | text + use + result | yes | yes | E3 |
    // | A3 | same valid prefix | recovered | unchanged | E4 |
    let runtime = LifecycleRuntime::default();
    let state = ManagedState::new(runtime.clone()).await;
    let session = state
        .create_session(
            serde_json::from_value(serde_json::json!({
                "agent":"coder", "environment_id":"env_default"
            }))
            .unwrap(),
            awaken_tenancy::DEFAULT_WORKSPACE_ID,
        )
        .await
        .unwrap();
    state.reconcile_session_realizations().await;
    state
        .application
        .activities()
        .begin_activity(&SessionId::from(&session.id))
        .await
        .expect("commit running Session activity");
    runtime.lifecycle.lock().unwrap().push(lifecycle(
        1,
        &session.id,
        &RunId("run-atomic-projection".into()),
        RunLifecycleEventKind::Running,
        RunState::Running,
    ));
    let visible = Message::text(
        MessageId("message-before-orphan-result".into()),
        Role::Assistant,
        "visible only after the complete prefix validates",
    );
    let result = Message::new(
        MessageId("message-orphan-result".into()),
        Role::Tool,
        vec![ContentBlock::ToolResult {
            tool_use_id: "call-atomic-projection".into(),
            content: vec![ContentBlock::text("recovered")],
            is_error: false,
        }],
    );
    runtime.replace_committed_messages(vec![(2, visible.clone()), (3, result.clone())]);
    let (_, mut live) = state.stream_subscribe(&session.id).unwrap();
    let before = state
        .sessions
        .lock()
        .unwrap_or_else(|poisoned| panic!("{poisoned}"))
        .get(&session.id)
        .unwrap()
        .clone();

    let error = state
        .refresh_committed_events(&session.id)
        .await
        .expect_err("A1/E1 orphan ToolResult fails closed");
    assert!(
        error
            .to_string()
            .contains("call-atomic-projection` has no preceding tool-use identity"),
        "A1/E1 preserves the actionable correlation failure: {error}"
    );
    refresh_failure::assert_record_frame_eq(
        state
            .sessions
            .lock()
            .unwrap_or_else(|poisoned| panic!("{poisoned}"))
            .get(&session.id)
            .unwrap(),
        &before,
    );
    assert!(
        matches!(
            live.try_recv(),
            Err(tokio::sync::broadcast::error::TryRecvError::Empty)
        ),
        "A1/E2 no failed projection is broadcast"
    );
    let warm_after_failure = state
        .sessions
        .lock()
        .unwrap_or_else(|poisoned| panic!("{poisoned}"))
        .get(&session.id)
        .unwrap()
        .clone();
    assert_eq!(
        warm_after_failure.cache_revision, before.cache_revision,
        "A1/E2 failed build cannot advance the live CAS coordinate"
    );
    assert!(
        warm_after_failure
            .same_projected_content(&before)
            .expect("A1 compare complete warm records"),
        "A1/E2 every visible result and checkpoint field stutters"
    );

    let tool_use = Message::new(
        MessageId("message-recovered-tool-use".into()),
        Role::Assistant,
        vec![ContentBlock::tool_use(
            "call-atomic-projection",
            "shell",
            serde_json::json!({"command":"true"}),
        )],
    );
    runtime.replace_committed_messages(vec![(2, visible), (3, tool_use), (4, result)]);
    state
        .refresh_committed_events(&session.id)
        .await
        .expect("A2/E3 repaired durable prefix recovers without restart");
    let recovered = state
        .list_events(&session.id, None, None, false)
        .unwrap()
        .data;
    for event_type in ["agent.message", "agent.tool_use", "agent.tool_result"] {
        assert_eq!(
            recovered
                .iter()
                .filter(|event| event.type_str() == event_type)
                .count(),
            1,
            "A2/E3 {event_type} recovered exactly once"
        );
    }
    let observed_revision = state
        .roles
        .roots
        .session(&SessionId::from(&session.id))
        .await
        .expect("A2 observed Session root")
        .revision;
    let recovered_source = state
        .sessions
        .lock()
        .unwrap_or_else(|poisoned| panic!("{poisoned}"))
        .get(&session.id)
        .unwrap()
        .checkpoint
        .source
        .clone();
    assert_eq!(
        recovered_source.session_revision, observed_revision,
        "A2/E3"
    );
    assert_eq!(recovered_source.root_thread_version, 1, "A2/E3");
    assert!(recovered_source.child_thread_versions.is_empty(), "A2/E3");
    assert_eq!(
        recovered_source.lifecycle_cursor,
        lifecycle_cursor(1),
        "A2/E3"
    );
    state
        .refresh_committed_events(&session.id)
        .await
        .expect("A3/E4 identical prefix replays");
    assert_eq!(
        state
            .list_events(&session.id, None, None, false)
            .unwrap()
            .data,
        recovered,
        "A3/E4 replay is idempotent"
    );
}

#[tokio::test]
async fn newer_same_run_terminal_replaces_deferred_scheduled_awaiting_reason() {
    // Cause/effect graph: C1 a root Run commits ScheduledAction Awaiting with an
    // answerable tool while its Session activity remains Running; C2 the Worker
    // autonomously resumes that same Run and commits NaturalEnd before the
    // aggregate activity settles; C3 the exact activity epoch then settles.
    // Effects: E1 C1 publishes the answerable tool and no aggregate idle; E2
    // C2's newer same-Run terminal supersedes the pause's reason but still
    // emits no early idle; E3 C3 emits exactly one aggregate idle with EndTurn
    // and no stale RequiresAction. The reason is decided from the committed
    // lifecycle walk, never held in the replica between refreshes. K1 committed Run lifecycle and pending truth are the sole
    // authority; K2 pending action and BudgetReached remain higher priority.
    //
    // | Rule | Root terminal | Same Run | Activity | Pending | Effect |
    // |---|---|---|---|---|---|
    // | S1 | Awaiting | n/a | Running | exact tool | E1 |
    // | S2 | NaturalEnd | yes | Running | none | E2 |
    // | S3 | already projected | yes | Idle | none | E3 |
    let runtime = LifecycleRuntime::default();
    let state = ManagedState::new(runtime.clone()).await;
    let session = state
        .create_session(
            serde_json::from_value(serde_json::json!({
                "agent":"coder", "environment_id":"env_default"
            }))
            .unwrap(),
            awaken_tenancy::DEFAULT_WORKSPACE_ID,
        )
        .await
        .unwrap();
    state.reconcile_session_realizations().await;
    let active = state
        .application
        .activities()
        .begin_activity(&SessionId::from(&session.id))
        .await
        .expect("S1 opens the authoritative Session activity");
    let run_id = RunId("run-scheduled-autonomous".into());
    let call_id = "scheduled-call";
    runtime.push_committed_message(
        1,
        Message::new(
            MessageId("scheduled-tool".into()),
            Role::Assistant,
            vec![ContentBlock::tool_use(
                call_id,
                "read",
                serde_json::json!({"path":"probe.txt"}),
            )],
        ),
    );
    *runtime.pending.lock().unwrap() = Some(Pending {
        tool_use_id: call_id.into(),
        name: "read".into(),
        input: serde_json::json!({"path":"probe.txt"}),
        client_executed: false,
    });
    let mut awaiting = lifecycle(
        1,
        &session.id,
        &run_id,
        RunLifecycleEventKind::Awaiting,
        RunState::Awaiting,
    );
    awaiting.await_reason =
        Some(awaken_agent_contract::agent::awaiting::AwaitReason::ScheduledAction);
    runtime.lifecycle.lock().unwrap().push(awaiting);

    state.refresh_committed_events(&session.id).await.unwrap();
    {
        let records = state
            .sessions
            .lock()
            .unwrap_or_else(|poisoned| panic!("{poisoned}"));
        let record = records.get(&session.id).unwrap();
        assert!(
            record
                .projected_tool_index_for(None)
                .sources
                .contains(&("scheduled-tool".into(), call_id.into())),
            "S1/E1 answerable public tool"
        );
        assert!(
            record
                .events
                .iter()
                .all(|event| event.type_str() != "session.status_idle"),
            "S1/E1 no early aggregate idle"
        );
    }

    *runtime.pending.lock().unwrap() = None;
    runtime.lifecycle.lock().unwrap().extend([
        lifecycle(
            2,
            &session.id,
            &run_id,
            RunLifecycleEventKind::Resumed,
            RunState::Running,
        ),
        lifecycle(
            3,
            &session.id,
            &run_id,
            RunLifecycleEventKind::Completed,
            RunState::Ended(EndCause::NaturalEnd),
        ),
    ]);
    state.refresh_committed_events(&session.id).await.unwrap();
    {
        let records = state
            .sessions
            .lock()
            .unwrap_or_else(|poisoned| panic!("{poisoned}"));
        let record = records.get(&session.id).unwrap();
        assert!(
            record
                .events
                .iter()
                .all(|event| event.type_str() != "session.status_idle"),
            "S2/E2 activity still fences aggregate idle"
        );
    }

    state
        .application
        .lifecycle()
        .settle_activity_observed(
            &awaken_session_types::SessionId::from(&session.id),
            active.activity_epoch,
            None,
            None,
        )
        .await
        .expect("S3 settles the exact activity epoch");
    state.refresh_committed_events(&session.id).await.unwrap();
    state.refresh_committed_events(&session.id).await.unwrap();
    let records = state
        .sessions
        .lock()
        .unwrap_or_else(|poisoned| panic!("{poisoned}"));
    let record = records.get(&session.id).unwrap();
    let idle_reasons = record
        .events
        .iter()
        .filter_map(|event| match &event.kind {
            OutboundKind::SessionStatusIdle { stop_reason, .. } => Some(stop_reason),
            _ => None,
        })
        .collect::<Vec<_>>();
    assert_eq!(idle_reasons, [&StopReason::EndTurn], "S2-S3/E2-E3");
}

#[tokio::test]
async fn recovered_terminal_brackets_output_in_warm_and_cold_projections() {
    // Causes: the fixtures below establish `recovered terminal brackets output in warm and cold
    // projections` with the concrete inputs, state, dependencies, and failure triggers used by this
    // case.
    // Constraints/invariants: committed Session, Run, and transcript facts are the only durable
    // truth; live, warm, and cold projections may not diverge or mint a second lifecycle.
    // Decision rule: evaluate every labeled cause partition in this test; each matching rule
    // selects only its stated effect and preserves the authority constraint.
    // Cause/effect graph: C1 the Session root retains the canonical User
    // Event and the committed Thread transcript carries its matching
    // operation identity plus assistant output; C2 Running is observed warm
    // before the same Run commits terminal; C3 the aggregate has already
    // returned to Idle before a cold peer's first protocol read; C4 the two
    // disposable projectors have different cache histories (warm issued prefix
    // versus fresh cold state); C5 either projector is refreshed again; C6 a page cursor from
    // the warm replica is resumed on the cold replica. Effects: E1 the
    // root-owned input precedes the reconstructed
    // Running edge; E2 Running precedes output; E3 terminal
    // Thread/usage/Idle close the interval; E4 replay adds nothing; E5 every
    // primary Thread lifecycle field uses the same stable public `sthr_` id
    // while Runtime recovery remains keyed by the Session id; E6 every full
    // `(type,id)` sequence and every continuation page is identical across
    // replicas despite C4. A transcript MessageId alone is deliberately not
    // User Event provenance.
    //
    // | Rule | Root prefix | Warm Running | Cold after terminal | Different cache | Cursor crosses replica | Effects |
    // | W1 | T | T | F | T | F | E1+E2+E5 |
    // | W2 | T | T | F | T | F | E3+E4 |
    // | C1 | T | F | T | T | F | E1-E5 |
    // | X1 | T | T | T | T | T | E6 |
    let runtime = LifecycleRuntime::default();
    let repository = Arc::new(ephemeral_session_repo().await);
    let warm = {
        let session_fixture_runtime = runtime.clone();
        let session_fixture_clock = awaken_time::system_clock();
        crate::state::test_support::managed_state_from_parts(
            std::sync::Arc::new(session_fixture_runtime),
            None,
            repository.clone(),
            awaken_protocol_managed_testkit::environment_fixture(session_fixture_clock.clone())
                .execution,
            session_fixture_clock,
            std::sync::Arc::new(awaken_ext_builtin_tools::WebToolConfigurationCompiler),
        )
    };
    let session = warm
        .create_session(
            serde_json::from_value(serde_json::json!({
                "agent":"coder", "environment_id":"env_default"
            }))
            .unwrap(),
            awaken_tenancy::DEFAULT_WORKSPACE_ID,
        )
        .await
        .unwrap();
    warm.reconcile_session_realizations().await;
    let active = warm
        .application
        .activities()
        .begin_activity(&SessionId::from(&session.id))
        .await
        .expect("C2 opens the durable aggregate interval");
    let retained = warm
        .application
        .event_batches()
        .append_owned_session_event_batch(
            &awaken_session_application::SessionRootReads::authorize(
                &*warm.application.queries(),
                &warm.resolve_owner(&session.id).await.unwrap().unwrap(),
                &SessionId::from(&session.id),
            )
            .await
            .unwrap(),
            vec![SessionEventInput::UserMessage {
                content: vec![ContentBlock::text("start")],
            }],
            None,
            None,
            None,
        )
        .await
        .expect("C1 retains the canonical User Event in the Session root")
        .into_batch()
        .expect("this fixture requires a retained Event batch");
    let operation_id = retained.events[0].event.operation_id().to_string();
    persist_batch_projection_anchors(&warm, &session.id, &retained.batch_id, &[1]).await;
    *runtime.messages.lock().unwrap() = vec![Message::new(
        MessageId::session_event_input(&session.id, &operation_id),
        Role::User,
        vec![ContentBlock::text("start")],
    )];
    *runtime.message_cursors.lock().unwrap() = vec![1];
    let run_id = RunId("recovered-run".into());
    runtime.lifecycle.lock().unwrap().push(lifecycle(
        1,
        &session.id,
        &run_id,
        RunLifecycleEventKind::Running,
        RunState::Running,
    ));
    warm.refresh_committed_events(&session.id).await.unwrap();

    runtime.messages.lock().unwrap().push(Message::text(
        MessageId("recovered-agent-output".into()),
        Role::Assistant,
        "done",
    ));
    runtime.message_cursors.lock().unwrap().push(2);
    runtime.lifecycle.lock().unwrap().push(lifecycle(
        2,
        &session.id,
        &run_id,
        RunLifecycleEventKind::Completed,
        RunState::Ended(EndCause::NaturalEnd),
    ));
    warm.application
        .lifecycle()
        .settle_activity_observed(
            &SessionId::from(&session.id),
            active.activity_epoch,
            Some(awaken_session_contract::SessionRuntimeIntervalObservation {
                activity_epoch: active.activity_epoch,
                thread_id: ThreadId(session.id.clone()),
                run_id,
                lifecycle_cursor: lifecycle_cursor(2),
                source_commit_cursor: 2,
            }),
            None,
        )
        .await
        .expect("C2 closes the durable aggregate interval");
    warm.refresh_committed_events(&session.id).await.unwrap();

    let expected = vec![
        "user.message",
        "session.status_running",
        "session.thread_status_running",
        "agent.message",
        "session.thread_status_idle",
        "session.usage",
        "session.status_idle",
    ];
    let cold = {
        let session_fixture_runtime = runtime.clone();
        let session_fixture_clock = awaken_time::system_clock();
        crate::state::test_support::managed_state_from_parts(
            std::sync::Arc::new(session_fixture_runtime),
            None,
            repository.clone(),
            awaken_protocol_managed_testkit::environment_fixture(session_fixture_clock.clone())
                .execution,
            session_fixture_clock,
            std::sync::Arc::new(awaken_ext_builtin_tools::WebToolConfigurationCompiler),
        )
    };
    cold.refresh_committed_events(&session.id).await.unwrap();
    let mut observations = Vec::new();
    for (rule, state) in [("W1-W2", &warm), ("C1-C2", &cold)] {
        state.refresh_committed_events(&session.id).await.unwrap();
        let primary_id = state
            .list_threads(&session.id)
            .expect("primary Thread")
            .into_iter()
            .find(|thread| thread.parent_thread_id.is_none())
            .map(|thread| thread.id)
            .expect("primary Thread projection");
        assert!(primary_id.starts_with("sthr_"), "{rule}/E5");
        assert_ne!(primary_id, session.id, "{rule}/E5");
        let first_events = state
            .list_events(&session.id, None, None, false)
            .unwrap()
            .data;
        let first = first_events
            .iter()
            .map(|event| event.type_str().to_string())
            .collect::<Vec<_>>();
        assert_eq!(first, expected, "{rule}/E1-E3");
        assert!(
            first_events
                .iter()
                .filter_map(|event| match &event.kind {
                    OutboundKind::SessionThreadStatusRunning {
                        session_thread_id, ..
                    }
                    | OutboundKind::SessionThreadStatusIdle {
                        session_thread_id, ..
                    } => Some(session_thread_id),
                    _ => None,
                })
                .all(|thread_id| thread_id == &primary_id),
            "{rule}/E5"
        );
        observations.push(
            first_events
                .iter()
                .map(|event| (event.type_str().to_string(), event.id.clone()))
                .collect::<Vec<_>>(),
        );
        state.refresh_committed_events(&session.id).await.unwrap();
        let replay = state
            .list_events(&session.id, None, None, false)
            .unwrap()
            .data
            .into_iter()
            .map(|event| event.type_str().to_string())
            .collect::<Vec<_>>();
        assert_eq!(replay, expected, "{rule}/E4");
    }
    assert_eq!(observations[0], observations[1], "X1/E6 full history");
    for (_, cursor) in observations[0].iter().take(observations[0].len() - 1) {
        let warm_page = warm
            .list_events(&session.id, Some(cursor), Some(2), false)
            .expect("X1 warm continuation");
        let cold_page = cold
            .list_events(&session.id, Some(cursor), Some(2), false)
            .expect("X1 cursor remains valid on cold peer");
        let warm_page_events = warm_page
            .data
            .iter()
            .map(|event| (event.type_str(), event.id.as_str()))
            .collect::<Vec<_>>();
        let cold_page_events = cold_page
            .data
            .iter()
            .map(|event| (event.type_str(), event.id.as_str()))
            .collect::<Vec<_>>();
        assert_eq!(
            cold_page_events, warm_page_events,
            "X1/E6 page after {cursor}"
        );
        assert_eq!(
            cold_page.next_page, warm_page.next_page,
            "X1/E6 next page after {cursor}"
        );
    }
}

#[tokio::test]
async fn terminal_only_recovery_brackets_primary_output_with_one_aggregate_running() {
    // Cause/effect graph: C1 a fast primary Run has already committed output
    // and Completed before the protocol's first read; C2 the recovery source
    // therefore exposes the terminal lifecycle fact but no opening fact; C3
    // the disposable projection is read repeatedly. Effects: E1 the terminal
    // cursor deterministically reconstructs aggregate Running, then primary
    // Thread Running; E2 both precede output and the closing Idle edge; E3 C3
    // never duplicates the fallback. Decision table: opening present is owned
    // by the adjacent warm/cold test; opening absent + terminal present =>
    // exactly one terminal-prefix aggregate bracket; neither fact => no bracket.
    let runtime = LifecycleRuntime::default();
    let state = ManagedState::new(runtime.clone()).await;
    let session = state
        .create_session(
            serde_json::from_value(serde_json::json!({
                "agent":"coder", "environment_id":"env_default"
            }))
            .unwrap(),
            awaken_tenancy::DEFAULT_WORKSPACE_ID,
        )
        .await
        .unwrap();
    state.reconcile_session_realizations().await;
    let run_id = RunId("terminal-only-recovery".into());
    runtime.messages.lock().unwrap().push(Message::text(
        MessageId("terminal-only-output".into()),
        Role::Assistant,
        "done",
    ));
    runtime.message_cursors.lock().unwrap().push(2);
    runtime.lifecycle.lock().unwrap().push(lifecycle(
        2,
        &session.id,
        &run_id,
        RunLifecycleEventKind::Completed,
        RunState::Ended(EndCause::NaturalEnd),
    ));

    state.refresh_committed_events(&session.id).await.unwrap();
    let first = state
        .list_events(&session.id, None, None, false)
        .unwrap()
        .data;
    let types = first.iter().map(Event::type_str).collect::<Vec<_>>();
    let aggregate = types
        .iter()
        .position(|kind| *kind == "session.status_running")
        .expect("E1 aggregate Running");
    let thread = types
        .iter()
        .position(|kind| *kind == "session.thread_status_running")
        .expect("E1 primary Thread Running");
    let output = types
        .iter()
        .position(|kind| *kind == "agent.message")
        .expect("E2 output");
    let idle = types
        .iter()
        .position(|kind| *kind == "session.status_idle")
        .expect("E2 aggregate Idle");
    assert!(
        aggregate < thread && thread < output && output < idle,
        "E1-E2"
    );
    assert_eq!(
        types
            .iter()
            .filter(|kind| **kind == "session.status_running")
            .count(),
        1,
        "E3"
    );

    state.refresh_committed_events(&session.id).await.unwrap();
    let replay = state
        .list_events(&session.id, None, None, false)
        .unwrap()
        .data;
    assert_eq!(
        serde_json::to_value(replay).unwrap(),
        serde_json::to_value(first).unwrap(),
        "E3"
    );
}

#[tokio::test]
async fn first_interval_lineage_preserves_the_issued_legacy_lifecycle_prefix() {
    // Cause/effect graph: C1 a pre-interval Session has one completed Run and
    // has already issued every legacy lifecycle-derived cursor; C2 the same Run
    // later opens, Resumes inside the first retained interval, and closes. E3 a
    // later warm refreshes read the same durable owners. Effects: E1
    // LifecyclePrefix Usage/Idle use the exact first terminal source; E2 the
    // first interval replaces only lifecycle events from its latest Resumed
    // opening, never the legacy Running; E3 every old cursor keeps the identical
    // prefix and the new interval is an append-only suffix; E4 replay is stable.
    // A cold peer cannot reconstruct pre-cutover aggregate brackets that old
    // writers never retained; the adjacent fresh-Session two-turn test owns the
    // cross-replica guarantee.
    //
    // | Rule | Interval phase | Immutable opening | Effect |
    // |---|---|---|---|
    // | L1 | absent | legacy terminal cursor 2 | E1 |
    // | L2 | begun, no Runtime opening | none | preserve the entire L1 prefix |
    // | L3 | Resumed at cursor 3 | exact cursor 3 | E2+E3 |
    // | L4 | closed at cursor 4, warm replay | exact cursors 3..4 | E3+E4 |
    //
    // This is the lineage cutover floor; no guessed revision or process-local
    // watermark participates.
    let runtime = LifecycleRuntime::default();
    let repository = Arc::new(ephemeral_session_repo().await);
    let state = {
        let session_fixture_runtime = runtime.clone();
        let session_fixture_clock = awaken_time::system_clock();
        crate::state::test_support::managed_state_from_parts(
            std::sync::Arc::new(session_fixture_runtime),
            None,
            repository.clone(),
            awaken_protocol_managed_testkit::environment_fixture(session_fixture_clock.clone())
                .execution,
            session_fixture_clock,
            std::sync::Arc::new(awaken_ext_builtin_tools::WebToolConfigurationCompiler),
        )
    };
    let session = state
        .create_session(
            serde_json::from_value(serde_json::json!({
                "agent":"coder", "environment_id":"env_default"
            }))
            .unwrap(),
            awaken_tenancy::DEFAULT_WORKSPACE_ID,
        )
        .await
        .unwrap();
    state.reconcile_session_realizations().await;
    let run_id = RunId("legacy-lineage-run".into());
    runtime.lifecycle.lock().unwrap().extend([
        lifecycle(
            1,
            &session.id,
            &run_id,
            RunLifecycleEventKind::Running,
            RunState::Running,
        ),
        lifecycle(
            2,
            &session.id,
            &run_id,
            RunLifecycleEventKind::Completed,
            RunState::Ended(EndCause::NaturalEnd),
        ),
    ]);
    state.refresh_committed_events(&session.id).await.unwrap();
    let legacy = state
        .list_events(&session.id, None, None, false)
        .unwrap()
        .data;
    assert!(
        legacy
            .iter()
            .any(|event| event.type_str() == "session.status_idle"),
        "L1/E1"
    );
    let legacy_cursors = legacy
        .iter()
        .map(|event| event.id.clone())
        .collect::<Vec<_>>();

    let active = state
        .application
        .activities()
        .begin_activity(&SessionId::from(&session.id))
        .await
        .unwrap();
    state.refresh_committed_events(&session.id).await.unwrap();
    let begun_without_opening = state
        .list_events(&session.id, None, None, false)
        .unwrap()
        .data;
    assert_eq!(
        serde_json::to_value(&begun_without_opening).unwrap(),
        serde_json::to_value(&legacy).unwrap(),
        "L2 withholds an unanchored first interval without replacing legacy ids"
    );

    runtime.lifecycle.lock().unwrap().push(lifecycle(
        3,
        &session.id,
        &run_id,
        RunLifecycleEventKind::Resumed,
        RunState::Running,
    ));
    state.refresh_committed_events(&session.id).await.unwrap();
    let resumed = state
        .list_events(&session.id, None, None, false)
        .unwrap()
        .data;
    assert_eq!(
        serde_json::to_value(&resumed[..legacy.len()]).unwrap(),
        serde_json::to_value(&legacy).unwrap(),
        "L3/E2 keeps every issued legacy event in place"
    );
    assert!(
        resumed.len() > legacy.len(),
        "L3/E3 appends the new opening"
    );

    runtime.lifecycle.lock().unwrap().push(lifecycle(
        4,
        &session.id,
        &run_id,
        RunLifecycleEventKind::Completed,
        RunState::Ended(EndCause::NaturalEnd),
    ));
    state
        .application
        .lifecycle()
        .settle_activity_observed(
            &SessionId::from(&session.id),
            active.activity_epoch,
            Some(awaken_session_contract::SessionRuntimeIntervalObservation {
                activity_epoch: active.activity_epoch,
                thread_id: ThreadId(session.id.clone()),
                run_id,
                lifecycle_cursor: lifecycle_cursor(4),
                source_commit_cursor: 4,
            }),
            None,
        )
        .await
        .unwrap();
    state.refresh_committed_events(&session.id).await.unwrap();
    let final_events = state
        .list_events(&session.id, None, None, false)
        .unwrap()
        .data;
    assert_eq!(
        serde_json::to_value(&final_events[..resumed.len()]).unwrap(),
        serde_json::to_value(&resumed).unwrap(),
        "L4/E3 closing the interval preserves the previously issued prefix"
    );
    assert!(
        final_events.len() > legacy.len(),
        "L4/E3 append-only suffix"
    );
    state.refresh_committed_events(&session.id).await.unwrap();
    let replayed = state.list_events(&session.id, None, None, false).unwrap();
    assert_eq!(
        serde_json::to_value(&replayed.data).unwrap(),
        serde_json::to_value(&final_events).unwrap(),
        "L4/E4 warm replay is idempotent"
    );
    for cursor in &legacy_cursors {
        let suffix = state
            .list_events(&session.id, Some(cursor), Some(2), false)
            .unwrap();
        assert!(
            suffix
                .data
                .iter()
                .any(|event| event.type_str() == "session.status_running")
                || suffix.next_page.is_some(),
            "L4/E3 later interval remains reachable after {cursor}"
        );
    }
}

#[tokio::test]
async fn two_closed_turns_have_one_canonical_payload_and_every_cross_replica_suffix() {
    // Cause/effect graph: C1 two ordinary batches admit overlapping root Runs
    // into one interval and a third batch owns the following interval; C2 both
    // intervals retain exact observations; C3 message and lifecycle facts expose backend-wide commit
    // cursors; C4 the warm projector saw each turn incrementally while an
    // independent cold projector starts after both; C5 every durable Event id is
    // reused as a cursor on the other replica. Effects: E1 each retained inbound
    // batch keeps its admission high-water and root-CAS ordinal; E2 commands
    // admitted before an interval precede its Session/Thread Running facts,
    // followed by output, Thread Idle and exact Usage/Session Idle; E3 full
    // serialized payloads and every suffix are byte-for-byte equal; E4 replay
    // adds nothing.
    //
    // | Rule | Turns | View | Cursor | Effects |
    // | R1 | two overlapping batches | warm incremental | none | E1+E2 |
    // | R2 | two intervals | warm replay | none | E1+E2+E4 |
    // | R3 | two intervals | cold rebuild | none | E1+E2+E3 |
    // | R4 | two intervals | warm -> cold | every prior id | E3 |
    //
    // Constraint: admitted_revision is written by the existing root CAS;
    // interval observations and message/lifecycle cursors remain existing
    // Runtime facts. The disposable Managed vector owns no persistence.
    let (runtime, repository, warm, session_id, first_visible_prefix, first_turn_cursor) =
        Box::pin(async move {
            let runtime = LifecycleRuntime::default();
            let repository = Arc::new(ephemeral_session_repo().await);
            let warm = {
                let session_fixture_runtime = runtime.clone();
                let session_fixture_clock = awaken_time::system_clock();
                crate::state::test_support::managed_state_from_parts(
                    std::sync::Arc::new(session_fixture_runtime),
                    None,
                    repository.clone(),
                    awaken_protocol_managed_testkit::environment_fixture(
                        session_fixture_clock.clone(),
                    )
                    .execution,
                    session_fixture_clock,
                    std::sync::Arc::new(awaken_ext_builtin_tools::WebToolConfigurationCompiler),
                )
            };
            let session = warm
                .create_session(
                    serde_json::from_value(serde_json::json!({
                        "agent":"coder", "environment_id":"env_default"
                    }))
                    .unwrap(),
                    awaken_tenancy::DEFAULT_WORKSPACE_ID,
                )
                .await
                .unwrap();
            warm.reconcile_session_realizations().await;

            let first_batch = warm
                .application
                .event_batches()
                .append_owned_session_event_batch(
                    &awaken_session_application::SessionRootReads::authorize(
                        &*warm.application.queries(),
                        &warm.resolve_owner(&session.id).await.unwrap().unwrap(),
                        &SessionId::from(&session.id),
                    )
                    .await
                    .unwrap(),
                    vec![SessionEventInput::UserMessage {
                        content: vec![ContentBlock::text("turn one")],
                    }],
                    None,
                    None,
                    None,
                )
                .await
                .unwrap()
                .into_batch()
                .expect("this fixture requires a retained Event batch");
            let first_activity = warm
                .application
                .activities()
                .begin_activity(&SessionId::from(&session.id))
                .await
                .unwrap();
            let SessionEventCommand::UserMessage {
                run_id: first_run, ..
            } = &first_batch.events[0].event
            else {
                unreachable!("first batch owns a User Run")
            };
            let first_run = first_run.clone();
            let overlapping_batch = warm
                .application
                .event_batches()
                .append_owned_session_event_batch(
                    &awaken_session_application::SessionRootReads::authorize(
                        &*warm.application.queries(),
                        &warm.resolve_owner(&session.id).await.unwrap().unwrap(),
                        &SessionId::from(&session.id),
                    )
                    .await
                    .unwrap(),
                    vec![SessionEventInput::UserMessage {
                        content: vec![ContentBlock::text("turn one overlap")],
                    }],
                    None,
                    None,
                    None,
                )
                .await
                .unwrap()
                .into_batch()
                .expect("this fixture requires a retained Event batch");
            let overlapping_activity = warm
                .application
                .activities()
                .begin_activity(&SessionId::from(&session.id))
                .await
                .unwrap();
            let SessionEventCommand::UserMessage {
                run_id: overlapping_run,
                ..
            } = &overlapping_batch.events[0].event
            else {
                unreachable!("overlapping batch owns a User Run")
            };
            let overlapping_run = overlapping_run.clone();
            runtime.lifecycle.lock().unwrap().extend([
                lifecycle(
                    10,
                    &session.id,
                    &first_run,
                    RunLifecycleEventKind::Running,
                    RunState::Running,
                ),
                lifecycle(
                    12,
                    &session.id,
                    &overlapping_run,
                    RunLifecycleEventKind::Running,
                    RunState::Running,
                ),
                lifecycle(
                    14,
                    &session.id,
                    &first_run,
                    RunLifecycleEventKind::Completed,
                    RunState::Ended(EndCause::NaturalEnd),
                ),
                lifecycle(
                    16,
                    &session.id,
                    &overlapping_run,
                    RunLifecycleEventKind::Completed,
                    RunState::Ended(EndCause::NaturalEnd),
                ),
            ]);
            *runtime.messages.lock().unwrap() = vec![
                Message::new(
                    MessageId::session_event_input(
                        &session.id,
                        first_batch.events[0].event.operation_id(),
                    ),
                    Role::User,
                    vec![ContentBlock::text("turn one")],
                ),
                Message::text(
                    MessageId("canonical-turn-one-output".into()),
                    Role::Assistant,
                    "one complete",
                ),
                Message::new(
                    MessageId::session_event_input(
                        &session.id,
                        overlapping_batch.events[0].event.operation_id(),
                    ),
                    Role::User,
                    vec![ContentBlock::text("turn one overlap")],
                ),
                Message::text(
                    MessageId("canonical-turn-one-overlap-output".into()),
                    Role::Assistant,
                    "overlap complete",
                ),
            ];
            *runtime.message_cursors.lock().unwrap() = vec![9, 11, 11, 13];
            persist_batch_projection_anchors(&warm, &session.id, &first_batch.batch_id, &[9]).await;
            persist_batch_projection_anchors(
                &warm,
                &session.id,
                &overlapping_batch.batch_id,
                &[11],
            )
            .await;
            warm.application
                .lifecycle()
                .settle_activity_observed(
                    &SessionId::from(&session.id),
                    first_activity.activity_epoch,
                    Some(awaken_session_contract::SessionRuntimeIntervalObservation {
                        activity_epoch: first_activity.activity_epoch,
                        thread_id: ThreadId(session.id.clone()),
                        run_id: first_run,
                        lifecycle_cursor: lifecycle_cursor(14),
                        source_commit_cursor: 14,
                    }),
                    None,
                )
                .await
                .unwrap();
            warm.application
                .lifecycle()
                .settle_activity_observed(
                    &SessionId::from(&session.id),
                    overlapping_activity.activity_epoch,
                    Some(awaken_session_contract::SessionRuntimeIntervalObservation {
                        activity_epoch: overlapping_activity.activity_epoch,
                        thread_id: ThreadId(session.id.clone()),
                        run_id: overlapping_run,
                        lifecycle_cursor: lifecycle_cursor(16),
                        source_commit_cursor: 16,
                    }),
                    None,
                )
                .await
                .unwrap();
            warm.refresh_committed_events(&session.id).await.unwrap();
            let first_visible_prefix = warm
                .list_events(&session.id, None, None, false)
                .unwrap()
                .data;
            let first_turn_cursor = first_visible_prefix
                .last()
                .expect("R1 first closed interval cursor")
                .id
                .clone();
            (
                runtime,
                repository,
                warm,
                session.id,
                first_visible_prefix,
                first_turn_cursor,
            )
        })
        .await;

    Box::pin(async move {
        let second_batch = warm
            .application
            .event_batches()
            .append_owned_session_event_batch(
                &awaken_session_application::SessionRootReads::authorize(
                    &*warm.application.queries(),
                    &warm.resolve_owner(&session_id).await.unwrap().unwrap(),
                    &SessionId::from(&session_id),
                )
                .await
                .unwrap(),
                vec![SessionEventInput::UserMessage {
                    content: vec![ContentBlock::text("turn two")],
                }],
                None,
                None,
                None,
            )
            .await
            .unwrap()
            .into_batch()
            .expect("this fixture requires a retained Event batch");
        let second_activity = warm
            .application
            .activities()
            .begin_activity(&SessionId::from(&session_id))
            .await
            .unwrap();
        let SessionEventCommand::UserMessage {
            run_id: second_run, ..
        } = &second_batch.events[0].event
        else {
            unreachable!("second batch owns a User Run")
        };
        let second_run = second_run.clone();
        runtime.lifecycle.lock().unwrap().extend([
            lifecycle(
                20,
                &session_id,
                &second_run,
                RunLifecycleEventKind::Running,
                RunState::Running,
            ),
            lifecycle(
                22,
                &session_id,
                &second_run,
                RunLifecycleEventKind::Completed,
                RunState::Ended(EndCause::NaturalEnd),
            ),
        ]);
        runtime.messages.lock().unwrap().extend([
            Message::new(
                MessageId::session_event_input(
                    &session_id,
                    second_batch.events[0].event.operation_id(),
                ),
                Role::User,
                vec![ContentBlock::text("turn two")],
            ),
            Message::text(
                MessageId("canonical-turn-two-output".into()),
                Role::Assistant,
                "two complete",
            ),
        ]);
        *runtime.message_cursors.lock().unwrap() = vec![9, 11, 11, 13, 19, 21];
        persist_batch_projection_anchors(&warm, &session_id, &second_batch.batch_id, &[19]).await;
        warm.application
            .lifecycle()
            .settle_activity_observed(
                &SessionId::from(&session_id),
                second_activity.activity_epoch,
                Some(awaken_session_contract::SessionRuntimeIntervalObservation {
                    activity_epoch: second_activity.activity_epoch,
                    thread_id: ThreadId(session_id.clone()),
                    run_id: second_run,
                    lifecycle_cursor: lifecycle_cursor(22),
                    source_commit_cursor: 22,
                }),
                None,
            )
            .await
            .unwrap();
        warm.refresh_committed_events(&session_id).await.unwrap();
        warm.refresh_committed_events(&session_id).await.unwrap();

        let cold = {
            let session_fixture_runtime = runtime;
            let session_fixture_clock = awaken_time::system_clock();
            crate::state::test_support::managed_state_from_parts(
                std::sync::Arc::new(session_fixture_runtime),
                None,
                repository,
                awaken_protocol_managed_testkit::environment_fixture(session_fixture_clock.clone())
                    .execution,
                session_fixture_clock,
                std::sync::Arc::new(awaken_ext_builtin_tools::WebToolConfigurationCompiler),
            )
        };
        cold.refresh_committed_events(&session_id).await.unwrap();
        let warm_events = warm
            .list_events(&session_id, None, None, false)
            .unwrap()
            .data;
        let cold_events = cold
            .list_events(&session_id, None, None, false)
            .unwrap()
            .data;
        assert_eq!(
            &warm_events[..first_visible_prefix.len()],
            first_visible_prefix.as_slice(),
            "R1-R2 first-visible prefix is immutable after a later turn"
        );
        assert!(
            !warm
                .list_events(&session_id, Some(&first_turn_cursor), None, false)
                .unwrap()
                .data
                .is_empty(),
            "R2 late turn remains in the suffix of an already-issued cursor"
        );
        assert_eq!(
            serde_json::to_value(&cold_events).unwrap(),
            serde_json::to_value(&warm_events).unwrap(),
            "R3/E3 full ordered payload"
        );
        assert_eq!(
            warm_events.iter().map(Event::type_str).collect::<Vec<_>>(),
            [
                "user.message",
                "user.message",
                "session.status_running",
                "session.thread_status_running",
                "agent.message",
                "session.thread_status_running",
                "agent.message",
                "session.thread_status_idle",
                // Class E: the first overlapping Run's terminal closed the
                // public Thread period; the second terminal owns its opening.
                "session.thread_status_running",
                "session.thread_status_idle",
                "session.usage",
                "session.status_idle",
                "user.message",
                "session.status_running",
                "session.thread_status_running",
                "agent.message",
                "session.thread_status_idle",
                "session.usage",
                "session.status_idle",
            ],
            "R1-R3/E1+E2"
        );
        for cursor in warm_events.iter().map(|event| event.id.as_str()) {
            let warm_suffix = warm
                .list_events(&session_id, Some(cursor), None, false)
                .unwrap();
            let cold_suffix = cold
                .list_events(&session_id, Some(cursor), None, false)
                .unwrap();
            assert_eq!(
                serde_json::to_value(cold_suffix).unwrap(),
                serde_json::to_value(warm_suffix).unwrap(),
                "R4/E3 suffix after {cursor}"
            );
        }
    })
    .await;
}

#[tokio::test]
async fn late_compaction_uses_its_state_commit_and_preserves_an_issued_prefix() {
    // Cause/effect graph: C1 a completed Run and its message are listable at
    // commits 10..20; C2 a compaction StateCommand becomes visible later at
    // commit 30; C3 a peer cold-rebuilds from the final facts. Effects: E1 the
    // pre-C2 payload is an immutable prefix; E2 the new marker is present in
    // every page after the already-issued tail cursor; E3 warm/cold ordered
    // payloads and suffixes are identical. Decision table: L1=C1=>E1 baseline;
    // L2=C1+C2=>E1+E2; L3=C1+C2+C3=>E3. Constraint: state_command's existing
    // commit_sequence is the only marker anchor; lifecycle opening is never a
    // fallback.
    let runtime = LifecycleRuntime::default();
    let repository = Arc::new(ephemeral_session_repo().await);
    let warm = {
        let session_fixture_runtime = runtime.clone();
        let session_fixture_clock = awaken_time::system_clock();
        crate::state::test_support::managed_state_from_parts(
            std::sync::Arc::new(session_fixture_runtime),
            None,
            repository.clone(),
            awaken_protocol_managed_testkit::environment_fixture(session_fixture_clock.clone())
                .execution,
            session_fixture_clock,
            std::sync::Arc::new(awaken_ext_builtin_tools::WebToolConfigurationCompiler),
        )
    };
    let session = warm
        .create_session(
            serde_json::from_value(serde_json::json!({
                "agent":"coder", "environment_id":"env_default"
            }))
            .unwrap(),
            awaken_tenancy::DEFAULT_WORKSPACE_ID,
        )
        .await
        .unwrap();
    warm.reconcile_session_realizations().await;
    let run_id = RunId("late-compaction-run".into());
    runtime.lifecycle.lock().unwrap().extend([
        lifecycle(
            10,
            &session.id,
            &run_id,
            RunLifecycleEventKind::Running,
            RunState::Running,
        ),
        lifecycle(
            20,
            &session.id,
            &run_id,
            RunLifecycleEventKind::Completed,
            RunState::Ended(EndCause::NaturalEnd),
        ),
    ]);
    runtime.messages.lock().unwrap().push(Message::text(
        MessageId("late-compaction-output".into()),
        Role::Assistant,
        "visible before compaction",
    ));
    runtime.message_cursors.lock().unwrap().push(19);
    warm.refresh_committed_events(&session.id).await.unwrap();
    let prefix = warm
        .list_events(&session.id, None, None, false)
        .unwrap()
        .data;
    let cursor = prefix.last().expect("L1 issued cursor").id.clone();

    runtime
        .state
        .lock()
        .unwrap()
        .push(awaken_runtime_contract::compaction::RunCompactionMarker::command(&run_id.0));
    runtime.state_cursors.lock().unwrap().push(30);
    warm.refresh_committed_events(&session.id).await.unwrap();
    let final_warm = warm
        .list_events(&session.id, None, None, false)
        .unwrap()
        .data;
    assert_eq!(&final_warm[..prefix.len()], prefix.as_slice(), "L2/E1");
    let warm_suffix = warm
        .list_events(&session.id, Some(&cursor), None, false)
        .unwrap();
    assert!(
        warm_suffix
            .data
            .iter()
            .any(|event| event.type_str() == "agent.thread_context_compacted"),
        "L2/E2 suffix: {warm_suffix:?}"
    );

    let cold = {
        let session_fixture_runtime = runtime;
        let session_fixture_clock = awaken_time::system_clock();
        crate::state::test_support::managed_state_from_parts(
            std::sync::Arc::new(session_fixture_runtime),
            None,
            repository,
            awaken_protocol_managed_testkit::environment_fixture(session_fixture_clock.clone())
                .execution,
            session_fixture_clock,
            std::sync::Arc::new(awaken_ext_builtin_tools::WebToolConfigurationCompiler),
        )
    };
    cold.refresh_committed_events(&session.id).await.unwrap();
    assert_eq!(
        cold.list_events(&session.id, None, None, false)
            .unwrap()
            .data,
        final_warm,
        "L3/E3 full order"
    );
    assert_eq!(
        cold.list_events(&session.id, Some(&cursor), None, false)
            .unwrap(),
        warm_suffix,
        "L3/E3 old cursor suffix"
    );
}

#[tokio::test]
async fn running_user_input_exposes_committed_output_before_completion_on_warm_and_cold_peers() {
    // Cause/effect table: V1 root admission is ordered, Runtime input/output are
    // committed, and the Run remains Running -> receipt plus stable Runtime
    // facts are public. V2 canonical application reconciliation records the
    // effect observation without moving the receipt or inventing a processed
    // timestamp. V3 cold peer + old receipt cursor -> identical full
    // history/suffix; repeated reconciliation is inert. Constraint: install no
    // test-only anchor; exercise the real application CAS and existing projector
    // together. Neither GET nor recovery executes a model or invents a Message.
    let runtime = LifecycleRuntime::default();
    let repository = Arc::new(ephemeral_session_repo().await);
    let warm = {
        let session_fixture_runtime = runtime.clone();
        let session_fixture_clock = awaken_time::system_clock();
        crate::state::test_support::managed_state_from_parts(
            std::sync::Arc::new(session_fixture_runtime),
            None,
            repository.clone(),
            awaken_protocol_managed_testkit::environment_fixture(session_fixture_clock.clone())
                .execution,
            session_fixture_clock,
            std::sync::Arc::new(awaken_ext_builtin_tools::WebToolConfigurationCompiler),
        )
    };
    let session = warm
        .create_session(
            serde_json::from_value(serde_json::json!({
                "agent":"coder", "environment_id":"env_default"
            }))
            .unwrap(),
            awaken_tenancy::DEFAULT_WORKSPACE_ID,
        )
        .await
        .unwrap();
    warm.reconcile_session_realizations().await;
    let batch = warm
        .application
        .event_batches()
        .append_owned_session_event_batch(
            &awaken_session_application::SessionRootReads::authorize(
                &*warm.application.queries(),
                &warm.resolve_owner(&session.id).await.unwrap().unwrap(),
                &SessionId::from(&session.id),
            )
            .await
            .unwrap(),
            vec![SessionEventInput::UserMessage {
                content: vec![ContentBlock::text("show the number line")],
            }],
            None,
            None,
            None,
        )
        .await
        .unwrap()
        .into_batch()
        .expect("this fixture requires a retained Event batch");
    warm.application
        .activities()
        .begin_activity(&SessionId::from(&session.id))
        .await
        .unwrap();
    let run_id = match &batch.events[0].event {
        awaken_session_contract::SessionEventCommand::UserMessage { run_id, .. } => run_id.clone(),
        _ => unreachable!(),
    };
    runtime.lifecycle.lock().unwrap().push(lifecycle(
        2,
        &session.id,
        &run_id,
        RunLifecycleEventKind::Running,
        RunState::Running,
    ));
    runtime.replace_committed_messages(vec![
        (
            1,
            Message::new(
                MessageId::session_event_input(&session.id, batch.events[0].event.operation_id()),
                Role::User,
                vec![ContentBlock::text("show the number line")],
            ),
        ),
        (
            3,
            Message::text(
                MessageId("running-output".into()),
                Role::Assistant,
                "Here is the interactive number line.",
            ),
        ),
    ]);
    warm.refresh_committed_events(&session.id).await.unwrap();
    let before = warm
        .list_events(&session.id, None, None, false)
        .unwrap()
        .data;
    assert!(
        before
            .iter()
            .any(|event| event.type_str() == "agent.message"),
        "V1 stable Runtime facts do not wait for effect completion"
    );
    let cursor = before
        .iter()
        .find(|event| event.type_str() == "user.message")
        .expect("V1 admitted User receipt")
        .id
        .clone();
    warm.application
        .event_batches()
        .drive_session_event_batches(&SessionId::from(&session.id), None)
        .await
        .unwrap();
    warm.refresh_committed_events(&session.id).await.unwrap();
    let visible = warm
        .list_events(&session.id, None, None, false)
        .unwrap()
        .data;
    assert_eq!(
        visible.iter().map(|event| &event.id).collect::<Vec<_>>(),
        before.iter().map(|event| &event.id).collect::<Vec<_>>(),
        "V2 effect observation cannot relocate an issued cursor"
    );
    assert!(
        visible
            .iter()
            .any(|event| event.type_str() == "agent.message"),
        "V2 committed output cannot await Run completion"
    );
    assert!(
        visible
            .iter()
            .find(|event| event.id == cursor)
            .unwrap()
            .processed_at
            .is_none(),
        "V2 processing remains pending"
    );
    let suffix = warm
        .list_events(&session.id, Some(&cursor), None, false)
        .unwrap();
    assert!(
        suffix
            .data
            .iter()
            .any(|event| event.type_str() == "agent.message"),
        "V2 old cursor observes new output"
    );
    let cold = {
        let session_fixture_runtime = runtime;
        let session_fixture_clock = awaken_time::system_clock();
        crate::state::test_support::managed_state_from_parts(
            std::sync::Arc::new(session_fixture_runtime),
            None,
            repository,
            awaken_protocol_managed_testkit::environment_fixture(session_fixture_clock.clone())
                .execution,
            session_fixture_clock,
            std::sync::Arc::new(awaken_ext_builtin_tools::WebToolConfigurationCompiler),
        )
    };
    cold.refresh_committed_events(&session.id).await.unwrap();
    assert_eq!(
        cold.list_events(&session.id, None, None, false)
            .unwrap()
            .data,
        visible,
        "V3"
    );
    assert_eq!(
        cold.list_events(&session.id, Some(&cursor), None, false)
            .unwrap(),
        suffix,
        "V3"
    );
    cold.application
        .event_batches()
        .drive_session_event_batches(&SessionId::from(&session.id), None)
        .await
        .unwrap();
    cold.refresh_committed_events(&session.id).await.unwrap();
    assert_eq!(
        cold.list_events(&session.id, None, None, false)
            .unwrap()
            .data,
        visible,
        "V3 idempotent"
    );
}

#[tokio::test]
async fn local_session_update_waits_for_its_accepted_input_predecessor() {
    // Cause/effect graph: C1 `/events` has returned an accepted User receipt but
    // its effect observation is not committed; C2 PATCH commits one retained
    // Root update fact; C3 the User effect and anchor later commit. E1 the update
    // is withheld while its retained predecessor is pending; E2 after C3 the
    // existing order stays User -> session.updated -> later Runtime facts.
    // S1=C1+C2=>E1; S2=C1+C2+C3=>E2. Explicit update predecessor ownership
    // moved from obsolete local hints to this SAME Root/receipt/real effect path.
    // Root batch count/revision/prefix is actual, never manufactured history.
    // WU2/WU9 extension design (normal execution pending): authored b/a MCP,
    // same-name Agent/Session precedence, normalized URL, no credential and
    // opaque secret refs must enter the original compiler, then the SAME first
    // persisted Root, warm and cold wire; helper-only comparisons prove nothing.
    // Recorded initial MCP must equal original configured_mcp_servers order;
    // the transient seed has none and cannot be serialized as historical proof.
    let runtime = LifecycleRuntime::default();
    let repository = Arc::new(ephemeral_session_repo().await);
    let state = {
        let session_fixture_runtime = runtime.clone();
        let session_fixture_clock = awaken_time::system_clock();
        crate::state::test_support::managed_state_from_parts(
            std::sync::Arc::new(session_fixture_runtime),
            None,
            repository.clone(),
            awaken_protocol_managed_testkit::environment_fixture(session_fixture_clock.clone())
                .execution,
            session_fixture_clock,
            std::sync::Arc::new(awaken_ext_builtin_tools::WebToolConfigurationCompiler),
        )
    };
    let session = state
        .create_session(
            serde_json::from_value(serde_json::json!({
                "agent":"coder", "environment_id":"env_default"
            }))
            .unwrap(),
            awaken_tenancy::DEFAULT_WORKSPACE_ID,
        )
        .await
        .unwrap();
    state.reconcile_session_realizations().await;
    let batch = state
        .application
        .event_batches()
        .append_owned_session_event_batch(
            &awaken_session_application::SessionRootReads::authorize(
                &*state.application.queries(),
                &state.resolve_owner(&session.id).await.unwrap().unwrap(),
                &SessionId::from(&session.id),
            )
            .await
            .unwrap(),
            vec![SessionEventInput::UserMessage {
                content: vec![ContentBlock::text("accepted")],
            }],
            None,
            None,
            None,
        )
        .await
        .unwrap()
        .into_batch()
        .expect("this fixture requires a retained Event batch");
    state
        .update_session(
            &session.id,
            awaken_session_application::SessionUpdateCommand {
                title: Some(awaken_session_contract::SessionFieldUpdate::Replace(
                    "renamed".into(),
                )),
                metadata: None,
                budget: None,
                tools: None,
                mcp_update: None,
                idempotency_key: None,
                request_fingerprint: awaken_agent_contract::stable_fingerprint(&(
                    "local-update-after-receipt",
                    &session.id,
                )),
                if_match: None,
            },
        )
        .await
        .unwrap();
    assert!(
        state
            .list_events(&session.id, None, None, false)
            .unwrap()
            .data
            .iter()
            .all(|event| event.type_str() != "session.updated"),
        "S1/E1"
    );

    let updated_root = state
        .roles
        .roots
        .session(&SessionId::from(&session.id))
        .await
        .unwrap();
    let history =
        awaken_session_contract::SessionUpdateHistory::for_session(&updated_root).unwrap();
    assert_eq!(history.facts().len(), 1, "S1 one actual retained update");
    let update = &history.facts()[0];
    assert_eq!(
        update.admitted_batch_count(),
        1,
        "S1 actual preceding batch"
    );
    assert_eq!(
        update.predecessor_operation_id(),
        Some(batch.events[0].event.operation_id()),
        "S1 exact retained predecessor"
    );
    assert_eq!(
        update.committed_revision(),
        updated_root.revision,
        "S1 same Root CAS"
    );
    // S1/S2 source rule: pending predecessor yields no marker; once anchored,
    // the marker borrows the exact fact from this same persisted Root. The
    // adapter must not reselect a current payload or clone a second authority.
    assert!(
        awaken_managed_session_events::derive_session_update_events(&updated_root)
            .unwrap()
            .is_empty(),
        "S1 pending update is not encoded prematurely"
    );

    let run_id = RunId("local-update-run".into());
    runtime.lifecycle.lock().unwrap().extend([
        lifecycle(
            20,
            &session.id,
            &run_id,
            RunLifecycleEventKind::Running,
            RunState::Running,
        ),
        lifecycle(
            22,
            &session.id,
            &run_id,
            RunLifecycleEventKind::Completed,
            RunState::Ended(EndCause::NaturalEnd),
        ),
    ]);
    runtime.messages.lock().unwrap().extend([
        Message::new(
            MessageId::session_event_input(&session.id, batch.events[0].event.operation_id()),
            Role::User,
            vec![ContentBlock::text("accepted")],
        ),
        Message::text(
            MessageId("local-update-output".into()),
            Role::Assistant,
            "done",
        ),
    ]);
    *runtime.message_cursors.lock().unwrap() = vec![19, 21];
    persist_batch_projection_anchors(&state, &session.id, &batch.batch_id, &[19]).await;
    state.refresh_committed_events(&session.id).await.unwrap();
    let types = state
        .list_events(&session.id, None, None, false)
        .unwrap()
        .data
        .iter()
        .map(Event::type_str)
        .collect::<Vec<_>>();
    let user = types
        .iter()
        .position(|event_type| *event_type == "user.message")
        .unwrap();
    let updated = types
        .iter()
        .position(|event_type| *event_type == "session.updated")
        .unwrap();
    let running = types
        .iter()
        .position(|event_type| *event_type == "session.status_running")
        .unwrap();
    assert_eq!((user + 1, updated + 1), (updated, running), "S2/E2");
    let anchored_root = state
        .roles
        .roots
        .session(&SessionId::from(&session.id))
        .await
        .unwrap();
    let derived =
        awaken_managed_session_events::derive_session_update_events(&anchored_root).unwrap();
    assert_eq!(derived.len(), 1, "S2 one marker and source");
    let retained =
        awaken_session_contract::SessionUpdateHistory::for_session(&anchored_root).unwrap();
    assert!(
        std::ptr::eq(derived[0].1, &retained.facts()[0]),
        "S2 original immutable payload reference"
    );
    assert_eq!(
        derived[0].0.key.provenance,
        awaken_managed_session_events::FactProvenance::SessionUpdate {
            revision: retained.facts()[0].committed_revision().0,
        },
        "S2 exact original revision"
    );
    // WU2: another Managed instance uses the same original repository and
    // Runtime inputs. Its cold projection must equal the full warm event DTOs.
    let cold = {
        let session_fixture_runtime = runtime;
        let session_fixture_clock = awaken_time::system_clock();
        crate::state::test_support::managed_state_from_parts(
            std::sync::Arc::new(session_fixture_runtime),
            None,
            repository,
            awaken_protocol_managed_testkit::environment_fixture(session_fixture_clock.clone())
                .execution,
            session_fixture_clock,
            std::sync::Arc::new(awaken_ext_builtin_tools::WebToolConfigurationCompiler),
        )
    };
    cold.refresh_committed_events(&session.id).await.unwrap();
    assert_eq!(
        serde_json::to_value(
            cold.list_events(&session.id, None, None, false)
                .unwrap()
                .data
        )
        .unwrap(),
        serde_json::to_value(
            state
                .list_events(&session.id, None, None, false)
                .unwrap()
                .data
        )
        .unwrap(),
        "WU2 exact cold/warm content and identity"
    );
}

#[tokio::test]
async fn r4_update_between_pending_message_and_interrupt_preserves_monotonic_frontier() {
    // R4 live ACK regression test (`EventDeliveryConflict::InsertedBeforeFrontier` 500):
    //   1. Batch 0 (`user.message`) is admitted (admission_projection_anchor=Some,
    //      entry.projection_anchor=None while execution is still pending).
    //   2. `update_session` (`session.updated`) commits at `admitted_batch_count=1`,
    //      withheld while Batch 0's entry.projection_anchor is None.
    //   3. Batch 1 (`user.interrupt`) is admitted at `batch_index=1` (after the update).
    //   4. `refresh_committed_events` runs BEFORE Batch 0's effect lands -> must withhold
    //      Batch 1 alongside the withheld update so Batch 1 does not publish ahead of it.
    //   5. Batch 0's effect lands (`persist_batch_projection_anchors`) -> next
    //      `refresh_committed_events` MUST succeed (0 InsertedBeforeFrontier 500s!) and
    //      publish exact monotonic order: user.message -> session.updated -> user.interrupt.
    let runtime = LifecycleRuntime::default();
    let repository = Arc::new(ephemeral_session_repo().await);
    let state = {
        let session_fixture_runtime = runtime.clone();
        let session_fixture_clock = awaken_time::system_clock();
        crate::state::test_support::managed_state_from_parts(
            std::sync::Arc::new(session_fixture_runtime),
            None,
            repository.clone(),
            awaken_protocol_managed_testkit::environment_fixture(session_fixture_clock.clone())
                .execution,
            session_fixture_clock,
            std::sync::Arc::new(awaken_ext_builtin_tools::WebToolConfigurationCompiler),
        )
    };
    let session = state
        .create_session(
            serde_json::from_value(serde_json::json!({
                "agent": "coder",
                "environment_id": "env_default"
            }))
            .unwrap(),
            awaken_tenancy::DEFAULT_WORKSPACE_ID,
        )
        .await
        .unwrap();
    state.reconcile_session_realizations().await;

    let owner = state.resolve_owner(&session.id).await.unwrap().unwrap();
    let access = awaken_session_application::SessionRootReads::authorize(
        &*state.application.queries(),
        &owner,
        &SessionId::from(&session.id),
    )
    .await
    .unwrap();
    let batch0 = state
        .application
        .event_batches()
        .append_owned_session_event_batch(
            &access,
            vec![SessionEventInput::UserMessage {
                content: vec![ContentBlock::text("r4-msg-1")],
            }],
            None,
            None,
            None,
        )
        .await
        .unwrap()
        .into_batch()
        .expect("batch0");

    state
        .update_session(
            &session.id,
            awaken_session_application::SessionUpdateCommand {
                title: Some(awaken_session_contract::SessionFieldUpdate::Replace(
                    "r4-title-1".into(),
                )),
                metadata: None,
                budget: None,
                tools: None,
                mcp_update: None,
                idempotency_key: None,
                request_fingerprint: awaken_agent_contract::stable_fingerprint(&(
                    "r4-title-1",
                    &session.id,
                )),
                if_match: None,
            },
        )
        .await
        .unwrap();

    let _batch1 = state
        .application
        .event_batches()
        .append_owned_session_event_batch(
            &access,
            vec![SessionEventInput::Interrupt(SessionEventInterrupt {
                requested_target: None,
                targets: vec![SessionThreadTarget::Primary],
            })],
            None,
            None,
            None,
        )
        .await
        .unwrap()
        .into_batch()
        .expect("batch1");

    // Step 4: refresh BEFORE batch0's entry.projection_anchor lands.
    state.refresh_committed_events(&session.id).await.unwrap();
    let types_before: Vec<&str> = state
        .list_events(&session.id, None, None, false)
        .unwrap()
        .data
        .iter()
        .map(Event::type_str)
        .collect();
    assert!(
        !types_before.contains(&"user.interrupt"),
        "R4 batch1 must wait behind withheld session.updated: {types_before:?}"
    );

    // Step 5: batch0 effect lands -> refresh MUST succeed without InsertedBeforeFrontier!
    let run_id = RunId("r4-run".into());
    runtime.lifecycle.lock().unwrap().extend([
        lifecycle(
            20,
            &session.id,
            &run_id,
            RunLifecycleEventKind::Running,
            RunState::Running,
        ),
        lifecycle(
            22,
            &session.id,
            &run_id,
            RunLifecycleEventKind::Completed,
            RunState::Ended(EndCause::NaturalEnd),
        ),
    ]);
    runtime.messages.lock().unwrap().extend([
        Message::new(
            MessageId::session_event_input(&session.id, batch0.events[0].event.operation_id()),
            Role::User,
            vec![ContentBlock::text("r4-msg-1")],
        ),
        Message::text(MessageId("r4-out".into()), Role::Assistant, "done"),
    ]);
    *runtime.message_cursors.lock().unwrap() = vec![19, 21];
    persist_batch_projection_anchors(&state, &session.id, &batch0.batch_id, &[19]).await;

    state
        .refresh_committed_events(&session.id)
        .await
        .expect("R4 refresh after batch0 anchors must never fail with InsertedBeforeFrontier");
    let types_after: Vec<&str> = state
        .list_events(&session.id, None, None, false)
        .unwrap()
        .data
        .iter()
        .map(Event::type_str)
        .collect();
    let pos_msg = types_after
        .iter()
        .position(|t| *t == "user.message")
        .expect("user.message");
    let pos_upd = types_after
        .iter()
        .position(|t| *t == "session.updated")
        .expect("session.updated");
    let pos_int = types_after
        .iter()
        .position(|t| *t == "user.interrupt")
        .expect("user.interrupt");
    assert!(
        pos_msg < pos_upd && pos_upd < pos_int,
        "R4 strict monotonic order user.message < session.updated < user.interrupt: {types_after:?}"
    );
}

#[tokio::test]
async fn r3_running_lifecycle_waits_behind_withheld_session_update_without_frontier_conflict() {
    // Reproduces the exact live ACK R2->R3 race:
    //   1. Batch 0 (user.message) commits with entry.projection_anchor = None.
    //   2. A concurrent title update (SessionUpdateFact) commits on the Idle root
    //      with predecessor = Batch 0 and observed_runtime.source_commit_cursor = 0.
    //   3. The Worker starts the Run and commits RunLifecycleEvent::Running (cursor=20)
    //      BEFORE Batch 0's entry.projection_anchor is persisted.
    //   4. A GET/POST triggers refresh_committed_events: session.status_running at
    //      (cursor=20, LIFECYCLE) MUST wait behind the withheld session.updated at
    //      (cursor=0, INBOUND_ADMISSION), otherwise anchoring Batch 0 later triggers
    //      EventDeliveryConflict::InsertedBeforeFrontier (HTTP 500).
    let runtime = LifecycleRuntime::default();
    let repository = Arc::new(ephemeral_session_repo().await);
    let state = {
        let session_fixture_runtime = runtime.clone();
        let session_fixture_clock = awaken_time::system_clock();
        crate::state::test_support::managed_state_from_parts(
            std::sync::Arc::new(session_fixture_runtime),
            None,
            repository.clone(),
            awaken_protocol_managed_testkit::environment_fixture(session_fixture_clock.clone())
                .execution,
            session_fixture_clock,
            std::sync::Arc::new(awaken_ext_builtin_tools::WebToolConfigurationCompiler),
        )
    };
    let session = state
        .create_session(
            serde_json::from_value(serde_json::json!({
                "agent": "coder",
                "environment_id": "env_default"
            }))
            .unwrap(),
            awaken_tenancy::DEFAULT_WORKSPACE_ID,
        )
        .await
        .unwrap();
    state.reconcile_session_realizations().await;

    let owner = state.resolve_owner(&session.id).await.unwrap().unwrap();
    let access = awaken_session_application::SessionRootReads::authorize(
        &*state.application.queries(),
        &owner,
        &SessionId::from(&session.id),
    )
    .await
    .unwrap();
    let batch0 = state
        .application
        .event_batches()
        .append_owned_session_event_batch(
            &access,
            vec![SessionEventInput::UserMessage {
                content: vec![ContentBlock::text("r3-msg-1")],
            }],
            None,
            None,
            None,
        )
        .await
        .unwrap()
        .into_batch()
        .expect("batch0");

    state
        .update_session(
            &session.id,
            awaken_session_application::SessionUpdateCommand {
                title: Some(awaken_session_contract::SessionFieldUpdate::Replace(
                    "r3-title-1".into(),
                )),
                metadata: None,
                budget: None,
                tools: None,
                mcp_update: None,
                idempotency_key: None,
                request_fingerprint: awaken_agent_contract::stable_fingerprint(&(
                    "r3-title-1",
                    &session.id,
                )),
                if_match: None,
            },
        )
        .await
        .unwrap();

    // Run starts and emits Running BEFORE batch0.entry.projection_anchor is persisted.
    let run_id = RunId("r3-run".into());
    runtime.lifecycle.lock().unwrap().push(lifecycle(
        20,
        &session.id,
        &run_id,
        RunLifecycleEventKind::Running,
        RunState::Running,
    ));

    state.refresh_committed_events(&session.id).await.unwrap();
    let types_before: Vec<&str> = state
        .list_events(&session.id, None, None, false)
        .unwrap()
        .data
        .iter()
        .map(Event::type_str)
        .collect();
    assert!(
        !types_before.contains(&"session.status_running"),
        "session.status_running must wait behind withheld session.updated: {types_before:?}"
    );

    // Now batch0's projection anchor lands and the Run completes.
    runtime.lifecycle.lock().unwrap().push(lifecycle(
        22,
        &session.id,
        &run_id,
        RunLifecycleEventKind::Completed,
        RunState::Ended(EndCause::NaturalEnd),
    ));
    runtime.messages.lock().unwrap().extend([
        Message::new(
            MessageId::session_event_input(&session.id, batch0.events[0].event.operation_id()),
            Role::User,
            vec![ContentBlock::text("r3-msg-1")],
        ),
        Message::text(MessageId("r3-out".into()), Role::Assistant, "ok"),
    ]);
    *runtime.message_cursors.lock().unwrap() = vec![19, 21];
    persist_batch_projection_anchors(&state, &session.id, &batch0.batch_id, &[19]).await;

    state
        .refresh_committed_events(&session.id)
        .await
        .expect("refresh after batch0 anchors must never fail with InsertedBeforeFrontier");
    let types_after: Vec<&str> = state
        .list_events(&session.id, None, None, false)
        .unwrap()
        .data
        .iter()
        .map(Event::type_str)
        .collect();
    let pos_upd = types_after
        .iter()
        .position(|t| *t == "session.updated")
        .expect("session.updated");
    let pos_run = types_after
        .iter()
        .position(|t| *t == "session.status_running")
        .expect("session.status_running");
    assert!(
        pos_upd < pos_run,
        "strict monotonic order session.updated < session.status_running: {types_after:?}"
    );
}

#[tokio::test]
async fn primary_reschedule_projects_one_complete_sequence_warm_and_after_restart() {
    // Causes: the fixtures below establish `primary reschedule` with the concrete inputs, state,
    // dependencies, and failure triggers used by this case.
    // Constraints/invariants: committed Session, Run, and transcript facts are the only durable
    // truth; live, warm, and cold projections may not diverge or mint a second lifecycle.
    // Decision rule: evaluate every labeled cause partition in this test; each matching rule
    // selects only its stated effect and preserves the authority constraint.
    // Cause/effect graph: C1 the root Run commits Running; C2 it commits a
    // claim-fenced Rescheduled transition; C3 the replacement commits output
    // and Completed; C4 the projector is live/warm, replayed, or rebuilt cold.
    // Effects: E1 C1 emits primary Running; E2 C2 emits primary Rescheduled
    // then replacement Running; E3 C3 emits primary Idle after output; E4
    // every view has the same ordered deterministic ids exactly once; E5 all
    // payloads use the listed public `sthr_` id while recovery reads the
    // internal Session key.
    //
    // | Rule | C1 | C2 | C3 | View | Effects |
    // | R1 | T | F | F | warm | E1,E5 |
    // | R2 | T | T | F | live/warm | E1,E2,E5 |
    // | R3 | T | T | T | warm/replay | E1-E5 |
    // | R4 | T | T | T | cold restart | E1-E5 |
    let runtime = LifecycleRuntime::default();
    let repository = Arc::new(ephemeral_session_repo().await);
    let warm = {
        let session_fixture_runtime = runtime.clone();
        let session_fixture_clock = awaken_time::system_clock();
        crate::state::test_support::managed_state_from_parts(
            std::sync::Arc::new(session_fixture_runtime),
            None,
            repository.clone(),
            awaken_protocol_managed_testkit::environment_fixture(session_fixture_clock.clone())
                .execution,
            session_fixture_clock,
            std::sync::Arc::new(awaken_ext_builtin_tools::WebToolConfigurationCompiler),
        )
    };
    let session = warm
        .create_session(
            serde_json::from_value(serde_json::json!({
                "agent":"coder", "environment_id":"env_default"
            }))
            .unwrap(),
            awaken_tenancy::DEFAULT_WORKSPACE_ID,
        )
        .await
        .unwrap();
    warm.reconcile_session_realizations().await;
    let active = warm
        .application
        .activities()
        .begin_activity(&SessionId::from(&session.id))
        .await
        .unwrap();
    let run_id = RunId("root-rescheduled-run".into());
    runtime.lifecycle.lock().unwrap().push(lifecycle(
        1,
        &session.id,
        &run_id,
        RunLifecycleEventKind::Running,
        RunState::Running,
    ));
    warm.refresh_committed_events(&session.id).await.unwrap();

    let (_snapshot, mut receiver) = warm.stream_subscribe(&session.id).unwrap();
    runtime.lifecycle.lock().unwrap().push(lifecycle(
        2,
        &session.id,
        &run_id,
        RunLifecycleEventKind::Rescheduled,
        RunState::Running,
    ));
    warm.refresh_committed_events(&session.id).await.unwrap();
    let live = std::iter::from_fn(|| receiver.try_recv().ok())
        .filter_map(|event| {
            matches!(
                event.kind,
                OutboundKind::SessionThreadStatusRescheduled { .. }
                    | OutboundKind::SessionThreadStatusRunning { .. }
            )
            .then(|| event.type_str())
        })
        .collect::<Vec<_>>();
    assert_eq!(
        live,
        vec![
            "session.thread_status_rescheduled",
            "session.thread_status_running"
        ],
        "R2/E2"
    );

    runtime.replace_committed_messages(vec![(
        3,
        Message::text(
            MessageId("root-rescheduled-output".into()),
            Role::Assistant,
            "done after retry",
        ),
    )]);
    runtime.lifecycle.lock().unwrap().push(lifecycle(
        3,
        &session.id,
        &run_id,
        RunLifecycleEventKind::Completed,
        RunState::Ended(EndCause::NaturalEnd),
    ));
    warm.application
        .lifecycle()
        .settle_activity_observed(
            &awaken_session_types::SessionId::from(&session.id),
            active.activity_epoch,
            None,
            None,
        )
        .await
        .unwrap();
    warm.refresh_committed_events(&session.id).await.unwrap();

    let status_projection = |state: &ManagedState| {
        let primary_id = state
            .list_threads(&session.id)
            .unwrap()
            .into_iter()
            .find(|thread| thread.parent_thread_id.is_none())
            .map(|thread| thread.id)
            .unwrap();
        let statuses = state
            .list_thread_events(&session.id, &primary_id, None, None)
            .unwrap()
            .data
            .into_iter()
            .filter_map(|event| {
                let session_thread_id = match &event.kind {
                    OutboundKind::SessionThreadStatusRunning {
                        session_thread_id, ..
                    }
                    | OutboundKind::SessionThreadStatusRescheduled {
                        session_thread_id, ..
                    }
                    | OutboundKind::SessionThreadStatusIdle {
                        session_thread_id, ..
                    } => session_thread_id.clone(),
                    _ => return None,
                };
                Some((event.type_str(), event.id, session_thread_id))
            })
            .collect::<Vec<_>>();
        (primary_id, statuses)
    };
    let (warm_primary, warm_statuses) = status_projection(&warm);
    assert!(warm_primary.starts_with("sthr_"), "R1-R3/E5");
    assert_eq!(
        warm_statuses
            .iter()
            .map(|(kind, _, _)| *kind)
            .collect::<Vec<_>>(),
        vec![
            "session.thread_status_running",
            "session.thread_status_rescheduled",
            "session.thread_status_running",
            "session.thread_status_idle",
        ],
        "R3/E1-E3"
    );
    assert!(
        warm_statuses
            .iter()
            .all(|(_, _, thread_id)| thread_id == &warm_primary),
        "R3/E5"
    );
    warm.refresh_committed_events(&session.id).await.unwrap();
    assert_eq!(status_projection(&warm).1, warm_statuses, "R3/E4 replay");

    let cold = {
        let session_fixture_runtime = runtime;
        let session_fixture_clock = awaken_time::system_clock();
        crate::state::test_support::managed_state_from_parts(
            std::sync::Arc::new(session_fixture_runtime),
            None,
            repository,
            awaken_protocol_managed_testkit::environment_fixture(session_fixture_clock.clone())
                .execution,
            session_fixture_clock,
            std::sync::Arc::new(awaken_ext_builtin_tools::WebToolConfigurationCompiler),
        )
    };
    cold.refresh_committed_events(&session.id).await.unwrap();
    let (cold_primary, cold_statuses) = status_projection(&cold);
    assert_eq!(cold_primary, warm_primary, "R4/E5");
    assert_eq!(cold_statuses, warm_statuses, "R4/E4");
}

#[tokio::test]
async fn ordinary_root_failure_keeps_its_event_id_and_cursor_across_restart() {
    // Causes: the fixtures below establish `ordinary root failure` with the concrete inputs,
    // state, dependencies, and failure triggers used by this case.
    // Constraints/invariants: committed Session, Run, and transcript facts are the only durable
    // truth; live, warm, and cold projections may not diverge or mint a second lifecycle.
    // Decision rule: evaluate every labeled cause partition in this test; each matching rule
    // selects only its stated effect and preserves the authority constraint.
    // Cause/effect graph: C1 a Session has no coordinated child link; C2 the
    // root commits a failed lifecycle boundary; C3 the disposable Managed
    // cache is rebuilt with empty process-local state; C4 a client reuses the warm
    // error-event cursor. Effects: E1 the root error is keyed by C2's durable
    // lifecycle cursor; E2 warm/cold error ids are identical; E3 C4 selects
    // the same following page rather than becoming an unknown cursor.
    // Decision table: R1(C1+C2,!C3)->E1; R2(C1+C2+C3)->E2;
    // R3(C1+C2+C3+C4)->E3. Ordinary and coordinated root lifecycle now share
    // one deterministic event-id owner; there is no process-local fallback.
    let runtime = RehydrateFake::default();
    let repo = Arc::new(ephemeral_session_repo().await);
    let state = {
        let session_fixture_runtime = runtime.clone();
        let session_fixture_clock = awaken_time::system_clock();
        crate::state::test_support::managed_state_from_parts(
            std::sync::Arc::new(session_fixture_runtime),
            None,
            repo.clone(),
            awaken_protocol_managed_testkit::environment_fixture(session_fixture_clock.clone())
                .execution,
            session_fixture_clock,
            std::sync::Arc::new(awaken_ext_builtin_tools::WebToolConfigurationCompiler),
        )
    };
    let session = state
        .create_session(
            serde_json::from_value(serde_json::json!({
                "agent":"coder", "environment_id":"env_default"
            }))
            .unwrap(),
            awaken_tenancy::DEFAULT_WORKSPACE_ID,
        )
        .await
        .unwrap();
    state.reconcile_session_realizations().await;
    let root_run = RunId("run-root-failure".into());
    runtime.lifecycle.lock().extend([
        lifecycle(
            1,
            &session.id,
            &root_run,
            RunLifecycleEventKind::Running,
            RunState::Running,
        ),
        lifecycle(
            2,
            &session.id,
            &root_run,
            RunLifecycleEventKind::Failed,
            RunState::Ended(EndCause::Error(
                awaken_agent_contract::agent::run::Failure::Inference {
                    code: "provider_unavailable".into(),
                    message: "ordinary root failed".into(),
                    retry_after_secs: None,
                },
            )),
        ),
    ]);

    // W25 removes the local event allocator entirely. C3 is the actual fresh
    // cache below; no unused test-only allocator stands in for a production cause.
    state.refresh_committed_events(&session.id).await.unwrap();
    let warm_events = state
        .list_events(&session.id, None, None, false)
        .unwrap()
        .data;
    let warm_error_id = warm_events
        .iter()
        .find(|event| event.type_str() == "session.error")
        .expect("R1 root failure event")
        .id
        .clone();
    assert!(
        warm_error_id.starts_with(MANAGED_MULTIAGENT_EVENT_ID_PREFIX),
        "R1/E1"
    );
    let warm_page = state
        .list_events(&session.id, Some(&warm_error_id), Some(3), false)
        .expect("R1 warm error cursor");

    let restarted = {
        let session_fixture_runtime = runtime;
        let session_fixture_clock = awaken_time::system_clock();
        crate::state::test_support::managed_state_from_parts(
            std::sync::Arc::new(session_fixture_runtime),
            None,
            repo,
            awaken_protocol_managed_testkit::environment_fixture(session_fixture_clock.clone())
                .execution,
            session_fixture_clock,
            std::sync::Arc::new(awaken_ext_builtin_tools::WebToolConfigurationCompiler),
        )
    };
    restarted.ensure_session(&session.id).await.unwrap();
    let cold_events = restarted
        .list_events(&session.id, None, None, false)
        .unwrap()
        .data;
    let cold_error_id = cold_events
        .iter()
        .find(|event| event.type_str() == "session.error")
        .expect("R2 cold root failure event")
        .id
        .clone();
    assert_eq!(cold_error_id, warm_error_id, "R2/E2");
    let cold_page = restarted
        .list_events(&session.id, Some(&warm_error_id), Some(3), false)
        .expect("R3 warm cursor remains valid cold");
    assert_eq!(
        cold_page
            .data
            .iter()
            .map(|event| (event.type_str(), event.id.as_str()))
            .collect::<Vec<_>>(),
        warm_page
            .data
            .iter()
            .map(|event| (event.type_str(), event.id.as_str()))
            .collect::<Vec<_>>(),
        "R3/E3"
    );
    assert_eq!(cold_page.next_page, warm_page.next_page, "R3/E3");
}

#[tokio::test]
async fn child_reschedule_projects_running_rescheduled_running_idle_live_warm_and_cold() {
    // Constraints/invariants: committed Session, Run, and transcript facts are the only durable
    // truth; live, warm, and cold projections may not diverge or mint a second lifecycle.
    // Decision rule: evaluate every labeled cause partition in this test; each matching rule
    // selects only its stated effect and preserves the authority constraint.
    // Causes: C1 a coordinated child is already Running; C2 its expired
    // dispatch is reclaimed and the claim-fenced RunRescheduled fact commits;
    // C3 the replacement attempt completes; C4 projection is consumed live,
    // refreshed repeatedly warm, or rebuilt cold. Effects: E1 C2 publishes
    // Rescheduled then replacement Running; E2 C3 closes Idle; E3 the final
    // child state is Idle; E4 every view preserves the same ordered ids once.
    //
    // | Rule | C1 | C2 | C3 | View | Effects |
    // |---|---|---|---|---|---|
    // | R1 | T | T | F | live | E1,E3(Running) |
    // | R2 | T | T | T | warm | E1,E2,E3,E4 |
    // | R3 | T | T | T | repeat warm | E4 |
    // | R4 | T | T | T | cold | E1-E4 |
    // Test-design note: the durable relationship link and lifecycle feed already
    // supply every cause above. A write-only latest-Run checkpoint cannot select
    // another effect, so R1-R4 are also the smallest systematic proof that live,
    // repeated warm, and cold projection converge without a parallel Run cache.
    let runtime = RehydrateFake::default();
    runtime.delegate_ids.lock().push("researcher".into());
    let repo = Arc::new(ephemeral_session_repo().await);
    let state = Arc::new({
        let session_fixture_runtime = runtime.clone();
        let session_fixture_clock = awaken_time::system_clock();
        crate::state::test_support::managed_state_from_parts(
            std::sync::Arc::new(session_fixture_runtime),
            None,
            repo.clone(),
            awaken_protocol_managed_testkit::environment_fixture(session_fixture_clock.clone())
                .execution,
            session_fixture_clock,
            std::sync::Arc::new(awaken_ext_builtin_tools::WebToolConfigurationCompiler),
        )
    });
    let session = state
        .create_session(
            serde_json::from_value(serde_json::json!({
                "agent":"coder", "environment_id":"env_default"
            }))
            .unwrap(),
            awaken_tenancy::DEFAULT_WORKSPACE_ID,
        )
        .await
        .expect("R1 Session");
    let child_id = "thread-rescheduled";
    let child_run = RunId("run-rescheduled".into());
    runtime.install_agent_coordination_prefix(
        &session.id,
        RunId("root".into()),
        0,
        "rescheduled-child",
        CoordinatedThreadLink {
            session_id: SessionId::from(&session.id),
            thread_id: ThreadId(child_id.into()),
            target: CoordinatedThreadTarget::Agent {
                agent_id: "researcher".into(),
            },
            created_by_operation_id: ToolBatch::operation_id_for_step(
                &RunId("root".into()),
                0,
                "rescheduled-child",
            ),
            latest_run_id: Some(child_run.clone()),
        },
    );
    runtime.lifecycle.lock().push(lifecycle(
        1,
        child_id,
        &child_run,
        RunLifecycleEventKind::Running,
        RunState::Running,
    ));
    state
        .refresh_committed_events(&session.id)
        .await
        .expect("R1 initial Running");
    let (_snapshot, mut receiver) = state
        .stream_subscribe(&session.id)
        .expect("R1 live subscription");

    runtime.lifecycle.lock().push(lifecycle(
        2,
        child_id,
        &child_run,
        RunLifecycleEventKind::Rescheduled,
        RunState::Running,
    ));
    state
        .refresh_committed_events(&session.id)
        .await
        .expect("R1 rescheduled projection");
    let live = std::iter::from_fn(|| receiver.try_recv().ok())
        .filter(|event| {
            matches!(
                &event.kind,
                OutboundKind::SessionThreadStatusRescheduled {
                    session_thread_id,
                    ..
                } | OutboundKind::SessionThreadStatusRunning {
                    session_thread_id,
                    ..
                } if session_thread_id == child_id
            )
        })
        .collect::<Vec<_>>();
    assert_eq!(
        live.iter().map(Event::type_str).collect::<Vec<_>>(),
        vec![
            "session.thread_status_rescheduled",
            "session.thread_status_running"
        ],
        "R1/E1"
    );
    assert_eq!(
        state.get_thread(&session.id, child_id).unwrap().status,
        SessionThreadStatus::Running,
        "R1/E3"
    );

    runtime.committed_by_thread.lock().insert(
        child_id.into(),
        vec![Message::text(
            MessageId::assistant(&child_run, 0),
            Role::Assistant,
            "recovered answer",
        )],
    );
    runtime.lifecycle.lock().push(lifecycle(
        3,
        child_id,
        &child_run,
        RunLifecycleEventKind::Completed,
        RunState::Ended(EndCause::NaturalEnd),
    ));
    state
        .refresh_committed_events(&session.id)
        .await
        .expect("R2 terminal projection");
    let selected = |events: &[Event]| {
        events
            .iter()
            .filter(|event| {
                matches!(
                    event.type_str(),
                    "session.thread_status_running"
                        | "session.thread_status_rescheduled"
                        | "session.thread_status_idle"
                )
            })
            .map(|event| (event.type_str(), event.id.clone()))
            .collect::<Vec<_>>()
    };
    let warm = selected(
        &state
            .list_thread_events(&session.id, child_id, None, None)
            .expect("R2 warm events")
            .data,
    );
    assert_eq!(
        warm.iter().map(|(kind, _)| *kind).collect::<Vec<_>>(),
        vec![
            "session.thread_status_running",
            "session.thread_status_rescheduled",
            "session.thread_status_running",
            "session.thread_status_idle",
        ],
        "R2/E1-E2"
    );
    assert_eq!(
        state.get_thread(&session.id, child_id).unwrap().status,
        SessionThreadStatus::Idle,
        "R2/E3"
    );
    state
        .refresh_committed_events(&session.id)
        .await
        .expect("R3 repeat warm");
    assert_eq!(
        selected(
            &state
                .list_thread_events(&session.id, child_id, None, None)
                .unwrap()
                .data
        ),
        warm,
        "R3/E4"
    );

    let restarted = {
        let session_fixture_runtime = runtime;
        let session_fixture_clock = awaken_time::system_clock();
        crate::state::test_support::managed_state_from_parts(
            std::sync::Arc::new(session_fixture_runtime),
            None,
            repo,
            awaken_protocol_managed_testkit::environment_fixture(session_fixture_clock.clone())
                .execution,
            session_fixture_clock,
            std::sync::Arc::new(awaken_ext_builtin_tools::WebToolConfigurationCompiler),
        )
    };
    restarted
        .ensure_session(&session.id)
        .await
        .expect("R4 cold rebuild");
    assert_eq!(
        selected(
            &restarted
                .list_thread_events(&session.id, child_id, None, None)
                .expect("R4 cold events")
                .data
        ),
        warm,
        "R4/E4"
    );
    assert_eq!(
        restarted.get_thread(&session.id, child_id).unwrap().status,
        SessionThreadStatus::Idle,
        "R4/E3"
    );
}

#[tokio::test]
async fn shared_budget_child_boundaries_project_with_terminal_priority_live_warm_and_cold() {
    // Causes: the fixtures below establish `shared budget child boundaries project with terminal
    // priority live warm and cold` with the concrete inputs, state, dependencies, and failure
    // triggers used by this case.
    // Constraints/invariants: committed Session, Run, and transcript facts are the only durable
    // truth; live, warm, and cold projections may not diverge or mint a second lifecycle.
    // Decision rule: evaluate every labeled cause partition in this test; each matching rule
    // selects only its stated effect and preserves the authority constraint.
    // Cause/effect graph: C1 the shared root budget is reached after three
    // ordinary children have already started; C2 their exact committed
    // boundaries are Completed, Awaiting with an answerable ticket, and
    // Failed; C3 projection is live, warm, or cold. Effects: E1 Completed
    // remains child Idle(end_turn)—crossing a cap never rewrites Run truth;
    // E2 Awaiting retains Idle(requires_action) and its exact public tool id;
    // E3 Failed remains error→Terminated; E4 requires_action outranks the
    // aggregate budget pause; E5 warm/cold identity is stable. Thread truth
    // comes only from lifecycle; generic cap-transition provenance owns the
    // later aggregate budget projection without rewriting any child.
    //
    // | Rule | Boundary | Budget | Pending | View | Effects |
    // |---|---|---|---|---|---|
    // | B1 | Completed | reached | no | live/warm | E1 |
    // | B2 | Awaiting | reached | yes | live/warm | E2+E4 |
    // | B3 | Failed | reached | no | live/warm | E3+E4 |
    // | B4 | B1-B3 | reached | as above | repeat/cold | E1-E5 |
    let runtime = RehydrateFake::default();
    runtime
        .delegate_ids
        .lock()
        .extend(["researcher".into(), "reviewer".into(), "critic".into()]);
    let repo = Arc::new(ephemeral_session_repo().await);
    let profiles = Arc::new(FrozenToolFamilyProfiles::native_roster(
        "coder",
        &["researcher", "reviewer", "critic"],
    ));
    let state = Arc::new(
        {
            let session_fixture_runtime = runtime.clone();
            let session_fixture_clock = awaken_time::system_clock();
            crate::state::test_support::managed_state_from_parts(
                std::sync::Arc::new(session_fixture_runtime),
                None,
                repo.clone(),
                awaken_protocol_managed_testkit::environment_fixture(session_fixture_clock.clone())
                    .execution,
                session_fixture_clock,
                std::sync::Arc::new(awaken_ext_builtin_tools::WebToolConfigurationCompiler),
            )
        }
        .with_config_source(profiles.clone())
        .with_managed_list_price_provider(Arc::new(ThreadPriceProvider)),
    );
    let session = state
        .create_session(
            serde_json::from_value(serde_json::json!({
                "agent":"coder",
                "environment_id":"env_default",
                "budget": {
                    "type":"limit",
                    "max_list_cost":{"amount":"1","currency":"USD"}
                }
            }))
            .unwrap(),
            awaken_tenancy::DEFAULT_WORKSPACE_ID,
        )
        .await
        .expect("B1 Session");
    let completed = (
        "thread-budget-completed",
        "researcher",
        RunId("run-budget-completed".into()),
    );
    let awaiting = (
        "thread-budget-awaiting",
        "reviewer",
        RunId("run-budget-awaiting".into()),
    );
    let failed = (
        "thread-budget-failed",
        "critic",
        RunId("run-budget-failed".into()),
    );
    for (ordinal, (thread_id, agent_id, run_id)) in
        [&completed, &awaiting, &failed].into_iter().enumerate()
    {
        let coordination_call_id = format!("budget-child-{ordinal}");
        runtime.install_agent_coordination_prefix(
            &session.id,
            RunId("root".into()),
            ordinal,
            &coordination_call_id,
            CoordinatedThreadLink {
                session_id: SessionId::from(&session.id),
                thread_id: ThreadId((*thread_id).into()),
                target: CoordinatedThreadTarget::Agent {
                    agent_id: (*agent_id).into(),
                },
                created_by_operation_id: ToolBatch::operation_id_for_step(
                    &RunId("root".into()),
                    ordinal,
                    &coordination_call_id,
                ),
                latest_run_id: Some(run_id.clone()),
            },
        );
        runtime.lifecycle.lock().push(lifecycle(
            ordinal as u64 + 1,
            thread_id,
            run_id,
            RunLifecycleEventKind::Running,
            RunState::Running,
        ));
    }
    state
        .refresh_committed_events(&session.id)
        .await
        .expect("B1-B3 Running prefix");
    let (_snapshot, mut receiver) = state
        .stream_subscribe(&session.id)
        .expect("B1-B3 live subscription");

    let awaiting_call = "budget-awaiting-call";
    runtime.committed_by_thread.lock().insert(
        awaiting.0.into(),
        vec![Message::new(
            MessageId("message-budget-awaiting".into()),
            Role::Assistant,
            vec![ContentBlock::tool_use(
                awaiting_call,
                "client_lookup",
                serde_json::json!({"query":"continue current Run"}),
            )],
        )],
    );
    runtime.pending_by_thread.lock().insert(
        awaiting.0.into(),
        Pending {
            tool_use_id: awaiting_call.into(),
            name: "client_lookup".into(),
            input: serde_json::json!({"query":"continue current Run"}),
            client_executed: true,
        },
    );
    runtime.lifecycle.lock().extend([
        lifecycle(
            4,
            completed.0,
            &completed.2,
            RunLifecycleEventKind::Completed,
            RunState::Ended(EndCause::NaturalEnd),
        ),
        lifecycle(
            5,
            awaiting.0,
            &awaiting.2,
            RunLifecycleEventKind::Awaiting,
            RunState::Awaiting,
        ),
        lifecycle(
            6,
            failed.0,
            &failed.2,
            RunLifecycleEventKind::Failed,
            RunState::Ended(EndCause::Error(
                awaken_agent_contract::agent::run::Failure::Inference {
                    code: "provider_error".into(),
                    message: "failed child wins over budget pause".into(),
                    retry_after_secs: None,
                },
            )),
        ),
    ]);

    let mut persisted = state
        .roles
        .roots
        .session(&SessionId::from(&session.id))
        .await
        .expect("B1-B3 persisted Session");
    let awaken_session_contract::SessionBudgetState::Active {
        max_list_cost_minor,
        consumed_numerator,
        ..
    } = &mut persisted.budget
    else {
        panic!("budgeted fixture must persist an active budget")
    };
    *consumed_numerator = u128::from(*max_list_cost_minor)
        * awaken_session_contract::SessionBudgetState::MICROS_PER_MINOR_USD
        * awaken_session_contract::SessionBudgetState::COST_DENOMINATOR;
    persisted
        .budget
        .record_reach_transition()
        .expect("B1-B3 valid transition")
        .expect("B1-B3 first transition");
    state
        .commit_session_snapshot(
            awaken_tenancy::DEFAULT_WORKSPACE_ID,
            persisted,
            "test-shared-budget-child-provenance",
            Vec::new(),
        )
        .await
        .expect("B1-B3 durable budget provenance");
    state
        .refresh_committed_events(&session.id)
        .await
        .expect("B1-B3 terminal projection");

    let live = std::iter::from_fn(|| receiver.try_recv().ok()).collect::<Vec<_>>();
    assert!(
        live.iter().any(|event| matches!(
            &event.kind,
            OutboundKind::SessionThreadStatusIdle {
                session_thread_id,
                stop_reason: StopReason::EndTurn,
                ..
            } if session_thread_id == completed.0
        )),
        "B1/E1 live"
    );
    assert!(
        live.iter().any(|event| matches!(
            &event.kind,
            OutboundKind::SessionThreadStatusIdle {
                session_thread_id,
                stop_reason: StopReason::RequiresAction { event_ids },
                ..
            } if session_thread_id == awaiting.0 && event_ids.len() == 1
        )),
        "B2/E2 live"
    );
    let live_error = live
        .iter()
        .position(|event| event.type_str() == "session.error")
        .expect("B3/E3 live error");
    let live_failed = live
        .iter()
        .position(|event| {
            matches!(
                &event.kind,
                OutboundKind::SessionThreadStatusTerminated {
                    session_thread_id,
                    ..
                } if session_thread_id == failed.0
            )
        })
        .expect("B3/E3 live termination");
    assert!(live_error < live_failed, "B3/E3 error precedes termination");
    assert!(
        live.iter().all(|event| !matches!(
            &event.kind,
            OutboundKind::SessionThreadStatusIdle {
                session_thread_id,
                ..
            } if session_thread_id == failed.0
        )),
        "B3/E3 Failed never becomes budget Idle"
    );
    assert!(
        live.iter().any(|event| matches!(
            &event.kind,
            OutboundKind::SessionStatusIdle {
                stop_reason: StopReason::RequiresAction { event_ids },
                ..
            } if event_ids.len() == 1
        )),
        "B2-B3/E4 aggregate requires_action priority"
    );

    let stable_projection = |state: &ManagedState| {
        state
            .list_events(&session.id, None, None, false)
            .expect("stable projection")
            .data
            .into_iter()
            .filter(|event| {
                event.id.starts_with(MANAGED_MULTIAGENT_EVENT_ID_PREFIX)
                    || decode_managed_tool_event_id(&event.id).is_some()
            })
            .map(|event| serde_json::to_value(event).unwrap())
            .collect::<Vec<_>>()
    };
    let warm = stable_projection(&state);
    let warm_count = warm.len();
    state
        .refresh_committed_events(&session.id)
        .await
        .expect("B4 repeat warm");
    assert_eq!(stable_projection(&state), warm, "B4/E5 warm idempotence");
    assert_eq!(stable_projection(&state).len(), warm_count, "B4/E5");

    let restarted = {
        let session_fixture_runtime = runtime;
        let session_fixture_clock = awaken_time::system_clock();
        crate::state::test_support::managed_state_from_parts(
            std::sync::Arc::new(session_fixture_runtime),
            None,
            repo,
            awaken_protocol_managed_testkit::environment_fixture(session_fixture_clock.clone())
                .execution,
            session_fixture_clock,
            std::sync::Arc::new(awaken_ext_builtin_tools::WebToolConfigurationCompiler),
        )
    }
    .with_config_source(profiles);
    restarted
        .ensure_session(&session.id)
        .await
        .expect("B4 cold rebuild");
    assert_eq!(stable_projection(&restarted), warm, "B4/E5 cold identity");
    assert_eq!(
        restarted
            .get_thread(&session.id, completed.0)
            .expect("B4 completed child")
            .status,
        SessionThreadStatus::Idle,
        "B4/E1"
    );
    assert_eq!(
        restarted
            .get_thread(&session.id, failed.0)
            .expect("B4 failed child")
            .status,
        SessionThreadStatus::Terminated,
        "B4/E3"
    );
}

#[tokio::test]
async fn ordinary_child_failure_is_error_then_terminated_live_warm_and_cold() {
    // Causes: the fixtures below establish `ordinary child failure` with the concrete inputs,
    // state, dependencies, and failure triggers used by this case.
    // Decision rule: evaluate every labeled cause partition in this test; each matching rule
    // selects only its stated effect and preserves the authority constraint.
    // Cause/effect graph: C1 an ordinary coordinated child has a committed
    // Running prefix; C2 its latest Run commits terminal Error/Failed; C3 an
    // assistant response exists at that failed boundary; C4 projection is
    // observed in the primary Session, child Thread, live feed, refreshed
    // warm, or rebuilt cold. Effects: E1 publish one child-owned
    // session.error followed by thread_status_terminated in both public
    // views; E2 never publish Idle or a normal thread_message_received
    // report; E3 the Thread remains Terminated; E4 warm/cold replay preserves
    // ids exactly. Constraint: primary visibility reuses the one committed
    // error Event; it must not mint an aggregate duplicate.
    //
    // | Rule | Child | Boundary | View | Effects |
    // |---|---|---|---|---|
    // | F1 | ordinary | Running | warm setup | no terminal |
    // | F2 | ordinary | Failed(Error) | primary+child+live | E1+E2+E3 |
    // | F3 | ordinary | same prefix | warm refresh | E1 once+E4 |
    // | F4 | ordinary | same prefix | cold rebuild | E1-E4 |
    let runtime = RehydrateFake::default();
    runtime.delegate_ids.lock().push("researcher".into());
    let repo = Arc::new(ephemeral_session_repo().await);
    let state = Arc::new({
        let session_fixture_runtime = runtime.clone();
        let session_fixture_clock = awaken_time::system_clock();
        crate::state::test_support::managed_state_from_parts(
            std::sync::Arc::new(session_fixture_runtime),
            None,
            repo.clone(),
            awaken_protocol_managed_testkit::environment_fixture(session_fixture_clock.clone())
                .execution,
            session_fixture_clock,
            std::sync::Arc::new(awaken_ext_builtin_tools::WebToolConfigurationCompiler),
        )
    });
    let session = state
        .create_session(
            serde_json::from_value(serde_json::json!({
                "agent":"coder", "environment_id":"env_default"
            }))
            .unwrap(),
            awaken_tenancy::DEFAULT_WORKSPACE_ID,
        )
        .await
        .expect("F1 Session");
    let child_id = "thread-terminal-failure";
    let child_run = RunId("run-terminal-failure".into());
    runtime.install_agent_coordination_prefix(
        &session.id,
        RunId("root".into()),
        0,
        "failed-child",
        awaken_session_execution_contract::CoordinatedThreadLink {
            session_id: SessionId::from(&session.id),
            thread_id: ThreadId(child_id.into()),
            target: awaken_session_execution_contract::CoordinatedThreadTarget::Agent {
                agent_id: "researcher".into(),
            },
            created_by_operation_id: ToolBatch::operation_id_for_step(
                &RunId("root".into()),
                0,
                "failed-child",
            ),
            latest_run_id: Some(child_run.clone()),
        },
    );
    runtime.lifecycle.lock().push(lifecycle(
        1,
        child_id,
        &child_run,
        RunLifecycleEventKind::Running,
        RunState::Running,
    ));
    state
        .refresh_committed_events(&session.id)
        .await
        .expect("F1 Running projection");
    assert_eq!(
        state
            .get_thread(&session.id, child_id)
            .expect("F1 child")
            .status,
        SessionThreadStatus::Running,
        "F1 setup"
    );

    let (_snapshot, mut receiver) = state
        .stream_subscribe(&session.id)
        .expect("F2 live subscription");
    runtime.committed_by_thread.lock().insert(
        child_id.into(),
        vec![Message::text(
            MessageId::assistant(&child_run, 0),
            Role::Assistant,
            "partial response must not become a successful report",
        )],
    );
    runtime.lifecycle.lock().push(lifecycle(
        2,
        child_id,
        &child_run,
        RunLifecycleEventKind::Failed,
        RunState::Ended(EndCause::Error(
            awaken_agent_contract::agent::run::Failure::Inference {
                code: "unauthorized".into(),
                message: "child provider rejected credentials".into(),
                retry_after_secs: None,
            },
        )),
    ));
    state
        .refresh_committed_events(&session.id)
        .await
        .expect("F2 Failed projection");
    let live = std::iter::from_fn(|| receiver.try_recv().ok()).collect::<Vec<_>>();
    let live_error = live
        .iter()
        .position(|event| event.type_str() == "session.error")
        .expect("F2/E1 live error");
    let live_terminated = live
        .iter()
        .position(|event| {
            matches!(
                &event.kind,
                OutboundKind::SessionThreadStatusTerminated {
                    session_thread_id,
                    ..
                } if session_thread_id == child_id
            )
        })
        .expect("F2/E1 live termination");
    assert!(
        live_error < live_terminated,
        "F2/E1 error precedes terminal"
    );
    assert!(
        live.iter().all(|event| !matches!(
            &event.kind,
            OutboundKind::SessionThreadStatusIdle {
                session_thread_id,
                ..
            } if session_thread_id == child_id
        )),
        "F2/E2 no false reusable Idle"
    );
    assert!(
        live.iter().all(|event| !matches!(
            &event.kind,
            OutboundKind::AgentThreadMessageReceived {
                from_session_thread_id,
                ..
            } if from_session_thread_id == child_id
        )),
        "F2/E2 failed response is not a normal report"
    );
    assert_eq!(
        state
            .get_thread(&session.id, child_id)
            .expect("F2 child")
            .status,
        SessionThreadStatus::Terminated,
        "F2/E3"
    );

    let warm = state
        .list_thread_events(&session.id, child_id, None, None)
        .expect("F3 warm events")
        .data;
    let selected = |events: &[Event]| {
        events
            .iter()
            .filter(|event| {
                matches!(
                    event.type_str(),
                    "session.error" | "session.thread_status_terminated"
                )
            })
            .map(|event| (event.type_str(), event.id.clone()))
            .collect::<Vec<_>>()
    };
    let warm_selected = selected(&warm);
    assert_eq!(warm_selected.len(), 2, "F3/E1 once each");
    let primary_warm = state
        .list_events(&session.id, None, None, false)
        .expect("F3 primary warm events")
        .data;
    assert_eq!(
        selected(&primary_warm),
        warm_selected,
        "F2-F3/E1 primary Session history retains the child error boundary"
    );
    state
        .refresh_committed_events(&session.id)
        .await
        .expect("F3 repeated refresh");
    assert_eq!(
        selected(
            &state
                .list_thread_events(&session.id, child_id, None, None)
                .expect("F3 repeated events")
                .data
        ),
        warm_selected,
        "F3/E4"
    );

    let restarted = {
        let session_fixture_runtime = runtime;
        let session_fixture_clock = awaken_time::system_clock();
        crate::state::test_support::managed_state_from_parts(
            std::sync::Arc::new(session_fixture_runtime),
            None,
            repo,
            awaken_protocol_managed_testkit::environment_fixture(session_fixture_clock.clone())
                .execution,
            session_fixture_clock,
            std::sync::Arc::new(awaken_ext_builtin_tools::WebToolConfigurationCompiler),
        )
    };
    restarted
        .ensure_session(&session.id)
        .await
        .expect("F4 cold rebuild");
    assert_eq!(
        restarted
            .get_thread(&session.id, child_id)
            .expect("F4 child")
            .status,
        SessionThreadStatus::Terminated,
        "F4/E3"
    );
    assert_eq!(
        selected(
            &restarted
                .list_thread_events(&session.id, child_id, None, None)
                .expect("F4 cold events")
                .data
        ),
        warm_selected,
        "F4/E4"
    );
    assert_eq!(
        selected(
            &restarted
                .list_events(&session.id, None, None, false)
                .expect("F4 primary cold events")
                .data
        ),
        warm_selected,
        "F4/E1-E4 primary cold history is causally complete"
    );
}

#[tokio::test]
async fn child_pending_tool_projects_and_replies_through_the_parent_partition() {
    // Causes: the fixtures below establish `child pending tool` with the concrete inputs, state,
    // dependencies, and failure triggers used by this case.
    // Constraints/invariants: committed Session, Run, and transcript facts are the only durable
    // truth; live, warm, and cold projections may not diverge or mint a second lifecycle.
    // Decision rule: evaluate every labeled cause partition in this test; each matching rule
    // selects only its stated effect and preserves the authority constraint.
    // Cause/effect graph: C0 the frozen researcher Agent declares
    // `client_lookup` as a custom client tool; C1 a real coordinated child
    // is Running; C2 the primary terminal arrives while C1 remains active;
    // C3 the child ToolUse Message becomes visible before either result or
    // ticket; C4 Awaiting then becomes visible before its exact client-executed
    // ticket; C5 that ticket catches up; C6 the client replies with the matching
    // qualified Event id; C7 the same reply is stale/duplicate; C8 its
    // validation read may also observe unrelated committed Runtime facts.
    // Effects: E1 primary idle is deferred; E2 C3 emits neither a premature
    // tool event nor terminal and retains the source occurrence; E3 C4 fails
    // the projection as damaged current truth while keeping lifecycle and
    // transcript behind the ticket fence; E4 C5 emits one
    // child-owned tool event, cross-posted to primary, and aggregate idle names
    // that exact id; E5 C6 uses the parent-partition typed reply port and the
    // child stream sees the input; E6 C7 is rejected before another matching
    // receipt or delivery, independently of C8. K1 ResumeTicket is the pending
    // authority; K2 root and child reuse the same occurrence classifier.
    // Total event count is not an atomicity oracle because the sole
    // committed projector remains live during validation.
    // Decision table:
    // | Rule | Message | Awaiting | Ticket | Reply | Duplicate | Effect |
    // | P1 | absent | no | no | no | no | E1 |
    // | P2 | present | no | no | no | no | E2 |
    // | P3 | present | yes | no | no | no | E3 |
    // | P4 | present | yes | exact | no | no | E4 |
    // | P5 | present | yes | exact | exact | no | E5 |
    // | P6 | present | yes | consumed | repeat | yes | E6 |
    let (runtime, state, session_id, child_id, call_id, public_call_id) = Box::pin(async {
        let runtime = RehydrateFake::default();
        let state = Arc::new(ManagedState::new(runtime.clone()).await.with_config_source(
            Arc::new(FrozenToolFamilyProfiles::uniform(
                "coder",
                &["researcher"],
                FrozenTestToolFamily::Custom,
                "client_lookup",
            )),
        ));
        let session = state
            .create_session(
                serde_json::from_value(serde_json::json!({
                    "agent":"coder", "environment_id":"env_default"
                }))
                .unwrap(),
                awaken_tenancy::DEFAULT_WORKSPACE_ID,
            )
            .await
            .unwrap();
        state.reconcile_session_realizations().await;
        let child_id = "sthr_pending_child";
        let child_run = RunId("run-pending-child".into());
        runtime.install_agent_coordination_prefix(
            &session.id,
            RunId("root".into()),
            0,
            "call-child",
            CoordinatedThreadLink {
                session_id: SessionId::from(&session.id),
                thread_id: ThreadId(child_id.into()),
                target: CoordinatedThreadTarget::Agent {
                    agent_id: "researcher".into(),
                },
                created_by_operation_id: ToolBatch::operation_id_for_step(
                    &RunId("root".into()),
                    0,
                    "call-child",
                ),
                latest_run_id: Some(child_run.clone()),
            },
        );
        let root_run = RunId("run-primary-with-active-child".into());
        runtime.lifecycle.lock().extend([
            lifecycle(
                1,
                child_id,
                &child_run,
                RunLifecycleEventKind::Running,
                RunState::Running,
            ),
            lifecycle(
                2,
                &session.id,
                &root_run,
                RunLifecycleEventKind::Running,
                RunState::Running,
            ),
            lifecycle(
                3,
                &session.id,
                &root_run,
                RunLifecycleEventKind::Completed,
                RunState::Ended(EndCause::NaturalEnd),
            ),
        ]);
        state.refresh_committed_events(&session.id).await.unwrap();
        assert!(
            !state
                .list_events(&session.id, None, None, false)
                .unwrap()
                .data
                .iter()
                .any(|event| event.type_str() == "session.status_idle"),
            "P1/E1"
        );

        let call_id = "call-child-client";
        runtime.committed_by_thread.lock().insert(
            child_id.into(),
            vec![Message::new(
                MessageId("child-client-tool".into()),
                Role::Assistant,
                vec![ContentBlock::tool_use(
                    call_id,
                    "client_lookup",
                    serde_json::json!({"query":"facts"}),
                )],
            )],
        );
        state.refresh_committed_events(&session.id).await.unwrap();
        assert_eq!(
            state.lifecycle_cursor(&session.id).unwrap(),
            lifecycle_cursor(3),
            "P2/E2 message-only prefix advances no lifecycle"
        );
        let message_first = state
            .list_thread_events(&session.id, child_id, None, None)
            .unwrap()
            .data;
        assert!(
            message_first.iter().all(|event| {
                !matches!(
                    event.type_str(),
                    "agent.custom_tool_use"
                        | "agent.tool_use"
                        | "agent.mcp_tool_use"
                        | "session.thread_status_idle"
                )
            }),
            "P2/E2 no premature tool or terminal"
        );
        runtime.lifecycle.lock().push(lifecycle(
            4,
            child_id,
            &child_run,
            RunLifecycleEventKind::Awaiting,
            RunState::Awaiting,
        ));
        let damaged = state
            .refresh_committed_events(&session.id)
            .await
            .expect_err("P3 Awaiting without its exact ticket is damaged");
        assert!(
            matches!(
                damaged,
                StateError::Run(ref error)
                    if error.code == "session_projection_recovery_required"
            ),
            "P3/E3"
        );

        assert_eq!(
            state.lifecycle_cursor(&session.id).unwrap(),
            lifecycle_cursor(3),
            "P3/E3 Awaiting remains behind the exact-ticket fence"
        );
        assert!(
            state
                .list_events(&session.id, None, None, false)
                .unwrap()
                .data
                .iter()
                .all(|event| event.type_str() != "agent.custom_tool_use"),
            "P3/E3 transcript cannot be marked/projected ahead of its ticket"
        );
        runtime.pending_by_thread.lock().insert(
            child_id.into(),
            Pending {
                tool_use_id: call_id.into(),
                name: "client_lookup".into(),
                input: serde_json::json!({"query":"facts"}),
                client_executed: true,
            },
        );
        state.refresh_committed_events(&session.id).await.unwrap();

        let primary =
            serde_json::to_value(state.list_events(&session.id, None, None, false).unwrap())
                .unwrap();
        let primary_tool = primary["data"]
            .as_array()
            .unwrap()
            .iter()
            .find(|event| {
                event["type"] == "agent.custom_tool_use" && event["session_thread_id"] == child_id
            })
            .expect("P4/E4 primary cross-post");
        let public_call_id = primary_tool["id"].as_str().unwrap().to_string();
        assert_eq!(primary_tool["type"], "agent.custom_tool_use", "P4/E4");
        assert_eq!(primary_tool["session_thread_id"], child_id, "P4/E4");
        assert_eq!(
            decode_managed_tool_event_id(&public_call_id)
                .expect("P4/E4 qualified id")
                .call_id,
            call_id,
            "P4/E4"
        );
        let aggregate_idle = primary["data"]
            .as_array()
            .unwrap()
            .iter()
            .rev()
            .find(|event| event["type"] == "session.status_idle")
            .expect("P4/E4 aggregate idle");
        assert_eq!(
            aggregate_idle["stop_reason"]["event_ids"],
            serde_json::json!([public_call_id.clone()]),
            "P4/E4"
        );
        let child = serde_json::to_value(
            state
                .list_thread_events(&session.id, child_id, None, None)
                .unwrap(),
        )
        .unwrap();
        let child_tool = child["data"]
            .as_array()
            .unwrap()
            .iter()
            .find(|event| event["id"] == public_call_id)
            .expect("P4/E4 child owner projection");
        assert!(
            child_tool.get("session_thread_id").is_none(),
            "P4/E4 child-local event needs no routing hint"
        );

        (
            runtime,
            state,
            session.id,
            child_id,
            call_id,
            public_call_id,
        )
    })
    .await;

    Box::pin(async {
        let reply = || SendEventsRequest {
            events: vec![InboundEvent::UserCustomToolResult {
                custom_tool_use_id: public_call_id.clone(),
                content: Some(vec![ContentBlock::text("found")]),
                is_error: false,
            }],
        };
        state.send_events(&session_id, reply()).await.unwrap();
        {
            let replies = runtime.thread_tool_replies.lock();
            assert_eq!(replies.len(), 1, "P5/E5");
            assert_eq!(replies[0].session_id, session_id, "P5/E5");
            assert_eq!(
                replies[0].target,
                SessionThreadTarget::Child(ThreadId(child_id.into())),
                "P5/E5"
            );
            assert_eq!(replies[0].tool_use_id, call_id, "P5/E5");
            assert!(
                matches!(
                    &replies[0].reply,
                    SessionThreadToolReply::Custom { content, is_error }
                        if !is_error && content == &vec![ContentBlock::text("found")]
                ),
                "P5/E5"
            );
        }
        assert!(
            state
                .list_thread_events(&session_id, child_id, None, None)
                .unwrap()
                .data
                .iter()
                .any(|event| matches!(
                    &event.kind,
                    OutboundKind::UserCustomToolResult {
                        session_thread_id: Some(target), ..
                    } if target == child_id
                )),
            "P5/E5"
        );

        let before = state
            .list_events(&session_id, None, None, false)
            .unwrap()
            .data
            .iter()
            .filter(|event| event.type_str() == "user.custom_tool_result")
            .count();
        assert!(
            state.send_events(&session_id, reply()).await.is_err(),
            "P6/E6"
        );
        assert_eq!(
            state
                .list_events(&session_id, None, None, false)
                .unwrap()
                .data
                .iter()
                .filter(|event| event.type_str() == "user.custom_tool_result")
                .count(),
            before,
            "P6/E6 no duplicate matching receipt"
        );
        assert_eq!(runtime.thread_tool_replies.lock().len(), 1, "P6/E6");
    })
    .await;
}

#[tokio::test]
async fn completed_tool_only_child_revisits_withheld_occurrences_before_results() {
    // Cause/effect graph: C1 a coordinated child commits one tool-only Assistant
    // Message with two ordered ToolUse occurrences; C2 its first Awaiting ticket
    // classifies only the first occurrence; C3 interruption later commits two
    // ordered error results and Completed, but no non-empty assistant report;
    // C4 the terminal prefix is refreshed warm, replayed, or rebuilt cold.
    // Effects: E1 C1+C2 emits exactly one ask and retains the source Message; E2
    // C3 falls through report classification, appends only the missing sibling
    // before both exact results, consumes the source, and emits no
    // thread_message_received; E3 C4 preserves the two stable occurrence ids and
    // result references without duplicates. K1 canonical non-empty
    // `session_agent_report_text` alone owns report continuation; K2 the shared
    // occurrence projector and append-only Event log own partial replay; K3
    // the sibling ToolUse becomes listable only at its own ToolResult commit,
    // so it appends after the already issued Awaiting/idle frontier; K4
    // ToolResult identity validation remains strict.
    //
    // | Rule | Ticket | Results | Report text | Projection | Effects |
    // |---|---|---|---|---|---|
    // | T1 | first exact | absent | empty | first warm | E1 |
    // | T2 | consumed | both exact | empty | warm/replay | E2,E3 |
    // | T3 | consumed | both exact | empty | cold full | E2,E3 |
    let runtime = RehydrateFake::default();
    let profiles = Arc::new(FrozenToolFamilyProfiles::uniform(
        "coder",
        &["researcher"],
        FrozenTestToolFamily::AgentAlwaysAsk,
        "write",
    ));
    let repo = Arc::new(ephemeral_session_repo().await);
    let warm = {
        let session_fixture_runtime = runtime.clone();
        let session_fixture_clock = awaken_time::system_clock();
        crate::state::test_support::managed_state_from_parts(
            std::sync::Arc::new(session_fixture_runtime),
            None,
            repo.clone(),
            awaken_protocol_managed_testkit::environment_fixture(session_fixture_clock.clone())
                .execution,
            session_fixture_clock,
            std::sync::Arc::new(awaken_ext_builtin_tools::WebToolConfigurationCompiler),
        )
    }
    .with_config_source(profiles.clone());
    let session = warm
        .create_session(
            serde_json::from_value(serde_json::json!({
                "agent":"coder", "environment_id":"env_default"
            }))
            .unwrap(),
            awaken_tenancy::DEFAULT_WORKSPACE_ID,
        )
        .await
        .unwrap();
    warm.reconcile_session_realizations().await;
    let child_id = "thread-tool-only-terminal";
    let child_run = RunId("run-tool-only-terminal".into());
    let first_call = "tool-only-first";
    let sibling_call = "tool-only-sibling";
    runtime.install_agent_coordination_prefix(
        &session.id,
        RunId("root".into()),
        0,
        "tool-only-terminal",
        CoordinatedThreadLink {
            session_id: SessionId::from(&session.id),
            thread_id: ThreadId(child_id.into()),
            target: CoordinatedThreadTarget::Agent {
                agent_id: "researcher".into(),
            },
            created_by_operation_id: ToolBatch::operation_id_for_step(
                &RunId("root".into()),
                0,
                "tool-only-terminal",
            ),
            latest_run_id: Some(child_run.clone()),
        },
    );
    let tool_message = Message::new(
        MessageId::assistant(&child_run, 0),
        Role::Assistant,
        vec![
            ContentBlock::tool_use(first_call, "write", serde_json::json!({"path":"first.txt"})),
            ContentBlock::tool_use(sibling_call, "bash", serde_json::json!({"command":"false"})),
        ],
    );
    runtime
        .committed_by_thread
        .lock()
        .insert(child_id.into(), vec![tool_message.clone()]);
    runtime
        .message_cursors_by_thread
        .lock()
        .insert(child_id.into(), vec![2]);
    runtime.pending_by_thread.lock().insert(
        child_id.into(),
        Pending {
            tool_use_id: first_call.into(),
            name: "write".into(),
            input: serde_json::json!({"path":"first.txt"}),
            client_executed: false,
        },
    );
    runtime.lifecycle.lock().extend([
        lifecycle(
            1,
            child_id,
            &child_run,
            RunLifecycleEventKind::Running,
            RunState::Running,
        ),
        lifecycle(
            2,
            child_id,
            &child_run,
            RunLifecycleEventKind::Awaiting,
            RunState::Awaiting,
        ),
    ]);

    warm.refresh_committed_events(&session.id).await.unwrap();
    let initial = warm
        .list_thread_events(&session.id, child_id, None, None)
        .unwrap()
        .data;
    let initial_tools = initial
        .iter()
        .filter(|event| event.type_str() == "agent.tool_use")
        .collect::<Vec<_>>();
    assert_eq!(initial_tools.len(), 1, "T1/E1 exact classified ask only");
    assert!(
        matches!(
            initial_tools[0].kind,
            OutboundKind::AgentToolUse {
                evaluated_permission: Some(EvaluatedPermission::Ask),
                ..
            }
        ),
        "T1/E1"
    );
    assert_eq!(
        decode_managed_tool_event_id(&initial_tools[0].id)
            .expect("T1/E1 source-qualified first ask")
            .call_id,
        first_call,
        "T1/E1"
    );
    assert!(
        !warm
            .sessions
            .lock()
            .unwrap_or_else(|poisoned| panic!("{poisoned}"))[&session.id]
            .message_was_projected(child_id, &tool_message.id.0),
        "T1/E1 withheld sibling retains the source"
    );

    runtime.committed_by_thread.lock().insert(
        child_id.into(),
        vec![
            tool_message.clone(),
            Message::new(
                MessageId("tool-only-first-result".into()),
                Role::Tool,
                vec![ContentBlock::tool_result_with_error(
                    first_call,
                    vec![ContentBlock::text("interrupted")],
                    true,
                )],
            ),
            Message::new(
                MessageId("tool-only-sibling-result".into()),
                Role::Tool,
                vec![ContentBlock::tool_result_with_error(
                    sibling_call,
                    vec![ContentBlock::text("interrupted")],
                    true,
                )],
            ),
        ],
    );
    // One immutable ToolUse commit precedes the later atomic interruption
    // result/terminal commit. Recovery must preserve all three coordinates.
    runtime
        .message_cursors_by_thread
        .lock()
        .insert(child_id.into(), vec![2, 3, 3]);
    runtime.pending_by_thread.lock().remove(child_id);
    runtime.lifecycle.lock().push(lifecycle(
        3,
        child_id,
        &child_run,
        RunLifecycleEventKind::Completed,
        RunState::Ended(EndCause::NaturalEnd),
    ));

    warm.refresh_committed_events(&session.id).await.unwrap();
    warm.refresh_committed_events(&session.id).await.unwrap();
    let warm_child = warm
        .list_thread_events(&session.id, child_id, None, None)
        .unwrap()
        .data;
    let warm_tools = warm_child
        .iter()
        .filter(|event| event.type_str() == "agent.tool_use")
        .collect::<Vec<_>>();
    let warm_results = warm_child
        .iter()
        .filter(|event| event.type_str() == "agent.tool_result")
        .collect::<Vec<_>>();
    assert_eq!(warm_tools.len(), 2, "T2/E2 both occurrences exactly once");
    assert_eq!(warm_results.len(), 2, "T2/E2 both results exactly once");
    assert_eq!(
        warm_tools
            .iter()
            .map(|event| {
                decode_managed_tool_event_id(&event.id)
                    .expect("T2/E2 source-qualified call")
                    .call_id
            })
            .collect::<Vec<_>>(),
        vec![first_call, sibling_call],
        "T2/E2 original ToolBatch order"
    );
    assert_eq!(
        warm_results
            .iter()
            .map(|event| match &event.kind {
                OutboundKind::AgentToolResult {
                    tool_use_id,
                    is_error,
                    ..
                } => (tool_use_id.as_str(), *is_error),
                _ => unreachable!(),
            })
            .collect::<Vec<_>>(),
        vec![
            (warm_tools[0].id.as_str(), Some(true)),
            (warm_tools[1].id.as_str(), Some(true)),
        ],
        "T2/E2 strict results reference their preceding public occurrences"
    );
    assert!(
        warm.sessions
            .lock()
            .unwrap_or_else(|poisoned| panic!("{poisoned}"))[&session.id]
            .message_was_projected(child_id, &tool_message.id.0),
        "T2/E2 fully classified source is consumed"
    );
    assert!(
        warm.list_events(&session.id, None, None, false)
            .unwrap()
            .data
            .iter()
            .all(|event| !matches!(event.kind, OutboundKind::AgentThreadMessageReceived { .. })),
        "T2/E2 empty tool-only output is not a coordination report"
    );

    let signature = |events: &[Event]| {
        events
            .iter()
            .filter_map(|event| match &event.kind {
                OutboundKind::AgentToolUse { .. } => {
                    Some((event.type_str(), event.id.clone(), None, None))
                }
                OutboundKind::AgentToolResult {
                    tool_use_id,
                    is_error,
                    ..
                } => Some((
                    event.type_str(),
                    event.id.clone(),
                    Some(tool_use_id.clone()),
                    *is_error,
                )),
                _ => None,
            })
            .collect::<Vec<_>>()
    };
    let warm_signature = signature(&warm_child);
    warm.refresh_committed_events(&session.id).await.unwrap();
    assert_eq!(
        signature(
            &warm
                .list_thread_events(&session.id, child_id, None, None)
                .unwrap()
                .data
        ),
        warm_signature,
        "T2/E3 warm replay"
    );

    let cold = {
        let session_fixture_runtime = runtime;
        let session_fixture_clock = awaken_time::system_clock();
        crate::state::test_support::managed_state_from_parts(
            std::sync::Arc::new(session_fixture_runtime),
            None,
            repo,
            awaken_protocol_managed_testkit::environment_fixture(session_fixture_clock.clone())
                .execution,
            session_fixture_clock,
            std::sync::Arc::new(awaken_ext_builtin_tools::WebToolConfigurationCompiler),
        )
    }
    .with_config_source(profiles);
    cold.ensure_session(&session.id).await.unwrap();
    let cold_child = cold
        .list_thread_events(&session.id, child_id, None, None)
        .unwrap()
        .data;
    assert_eq!(
        signature(&cold_child),
        warm_signature,
        "T3/E3 cold identity"
    );
    assert!(
        cold.sessions
            .lock()
            .unwrap_or_else(|poisoned| panic!("{poisoned}"))[&session.id]
            .message_was_projected(child_id, &tool_message.id.0),
        "T3/E2 cold source consumed"
    );
    assert!(
        cold.list_events(&session.id, None, None, false)
            .unwrap()
            .data
            .iter()
            .all(|event| !matches!(event.kind, OutboundKind::AgentThreadMessageReceived { .. })),
        "T3/E2 no cold empty report"
    );
}

#[tokio::test]
async fn batch_local_tool_ids_are_thread_qualified_stable_and_reply_reversible() {
    // Causes: the fixtures below establish `batch local tool ids` with the concrete inputs, state,
    // dependencies, and failure triggers used by this case.
    // Constraints/invariants: committed Session, Run, and transcript facts are the only durable
    // truth; live, warm, and cold projections may not diverge or mint a second lifecycle.
    // Decision rule: evaluate every labeled cause partition in this test; each matching rule
    // selects only its stated effect and preserves the authority constraint.
    // Cause/effect graph: C0 the frozen root/researcher/reviewer Agents all
    // declare `client_lookup` as the same-named custom client tool; C1 root
    // and two coordinated children reuse one Runtime call id; C2 both
    // children also reuse one provider MessageId; C3 all three are current
    // client-executed waits; C4 a fresh process rebuilds from the same
    // durable facts; C5 the client replies after that restart using child
    // A's public event id and omits the optional selector; C6 a warm
    // pagination cursor is reused cold.
    // Effects: E1
    // three distinct tool ids/owners plus distinct non-tool child event ids
    // and unique pagination cursors; E2 the aggregate requires_action lists
    // those exact ids; E3 a fresh process reconstructs every multiagent/tool
    // `(type,id)` in the same parent and child order; E4 C5 decodes only at
    // admission and delivers the original Runtime call id to child A,
    // without consuming root or child B; E5 C6 names the same next page.
    // Generic inbound/usage/preview ids are intentionally outside E3: their
    // owners expose no durable per-event coordinate and this test must not
    // disguise that limitation with a projector helper.
    // Decision table:
    // | Rule | C0 | C1 | C2 | C3 | C4 | C5 | C6 | Effects |
    // | Q1 | T | T | T | T | F | F | F | E1,E2 |
    // | Q2 | T | T | T | T | T | F | T | E1,E3,E5 |
    // | Q3 | T | T | T | T | T | T | T | E4 |
    let runtime = RehydrateFake::default();
    let profiles = Arc::new(FrozenToolFamilyProfiles::uniform(
        "coder",
        &["researcher", "reviewer"],
        FrozenTestToolFamily::Custom,
        "client_lookup",
    ));
    let repo = Arc::new(ephemeral_session_repo().await);
    let state = Arc::new(
        {
            let session_fixture_runtime = runtime.clone();
            let session_fixture_clock = awaken_time::system_clock();
            crate::state::test_support::managed_state_from_parts(
                std::sync::Arc::new(session_fixture_runtime),
                None,
                repo.clone(),
                awaken_protocol_managed_testkit::environment_fixture(session_fixture_clock.clone())
                    .execution,
                session_fixture_clock,
                std::sync::Arc::new(awaken_ext_builtin_tools::WebToolConfigurationCompiler),
            )
        }
        .with_config_source(profiles.clone()),
    );
    let session = state
        .create_session(
            serde_json::from_value(serde_json::json!({
                "agent":"coder", "environment_id":"env_default"
            }))
            .unwrap(),
            awaken_tenancy::DEFAULT_WORKSPACE_ID,
        )
        .await
        .unwrap();
    state.reconcile_session_realizations().await;
    let runtime_call_id = "batch-local-call";
    let root_run = RunId("run-qualified-root".into());
    let child_a = ("thread-qualified-a", "researcher", "run-qualified-a");
    let child_b = ("thread-qualified-b", "reviewer", "run-qualified-b");
    *runtime.committed.lock() = Some(vec![Message::new(
        MessageId("message-qualified-root".into()),
        Role::Assistant,
        vec![ContentBlock::tool_use(
            runtime_call_id,
            "client_lookup",
            serde_json::json!({"owner":"root"}),
        )],
    )]);
    *runtime.pending.lock() = Some(Pending {
        tool_use_id: runtime_call_id.into(),
        name: "client_lookup".into(),
        input: serde_json::json!({"owner":"root"}),
        client_executed: true,
    });
    runtime.lifecycle.lock().extend([
        lifecycle(
            1,
            &session.id,
            &root_run,
            RunLifecycleEventKind::Running,
            RunState::Running,
        ),
        lifecycle(
            2,
            &session.id,
            &root_run,
            RunLifecycleEventKind::Awaiting,
            RunState::Awaiting,
        ),
    ]);
    for (ordinal, (thread_id, agent_id, run_id)) in [child_a, child_b].into_iter().enumerate() {
        let run_id = RunId(run_id.into());
        runtime.install_agent_coordination_prefix(
            &session.id,
            RunId("root".into()),
            ordinal,
            &format!("spawn-{thread_id}"),
            CoordinatedThreadLink {
                session_id: SessionId::from(&session.id),
                thread_id: ThreadId(thread_id.into()),
                target: CoordinatedThreadTarget::Agent {
                    agent_id: agent_id.into(),
                },
                created_by_operation_id: ToolBatch::operation_id_for_step(
                    &RunId("root".into()),
                    ordinal,
                    &format!("spawn-{thread_id}"),
                ),
                latest_run_id: Some(run_id.clone()),
            },
        );
        runtime.committed_by_thread.lock().insert(
            thread_id.into(),
            vec![Message::new(
                MessageId("provider-reused-child-message".into()),
                Role::Assistant,
                vec![
                    ContentBlock::text(format!("answer from {thread_id}")),
                    ContentBlock::tool_use(
                        runtime_call_id,
                        "client_lookup",
                        serde_json::json!({"owner":thread_id}),
                    ),
                ],
            )],
        );
        runtime.pending_by_thread.lock().insert(
            thread_id.into(),
            Pending {
                tool_use_id: runtime_call_id.into(),
                name: "client_lookup".into(),
                input: serde_json::json!({"owner":thread_id}),
                client_executed: true,
            },
        );
        let cursor = 3 + ordinal as u64 * 2;
        runtime.lifecycle.lock().extend([
            lifecycle(
                cursor,
                thread_id,
                &run_id,
                RunLifecycleEventKind::Running,
                RunState::Running,
            ),
            lifecycle(
                cursor + 1,
                thread_id,
                &run_id,
                RunLifecycleEventKind::Awaiting,
                RunState::Awaiting,
            ),
        ]);
    }

    // Q7 root and child clocks differ: canonical ownership selects each
    // child's own commit time; cold reconstruction preserves the full metadata.
    for (thread, at) in [
        (&session.id[..], 1_800_000_000_000),
        (child_a.0, 1_800_000_001_000),
        (child_b.0, 1_800_000_002_000),
    ] {
        runtime.commit_times_by_thread.lock().insert(
            thread.to_string(),
            (1..100).map(|cursor| (cursor, at)).collect(),
        );
    }
    state.refresh_committed_events(&session.id).await.unwrap();
    let warm_thread_times = state
        .sessions
        .lock()
        .unwrap_or_else(|poisoned| panic!("{poisoned}"))
        .get(&session.id)
        .unwrap()
        .child_threads
        .iter()
        .map(|child| {
            (
                child.id.clone(),
                child.created_at.clone(),
                child.updated_at.clone(),
            )
        })
        .collect::<Vec<_>>();
    assert!(
        warm_thread_times
            .iter()
            .all(|(_, created, _)| created == "2027-01-15T08:00:00Z"),
        "Q7 root creation operation"
    );
    assert!(
        warm_thread_times
            .iter()
            .any(|(id, _, updated)| id == child_a.0 && updated == "2027-01-15T08:00:01Z"),
        "Q7 child A time"
    );
    assert!(
        warm_thread_times
            .iter()
            .any(|(id, _, updated)| id == child_b.0 && updated == "2027-01-15T08:00:02Z"),
        "Q7 child B time"
    );

    let primary_events = state
        .list_events(&session.id, None, None, false)
        .unwrap()
        .data;
    let tool_events = primary_events
        .iter()
        .filter(|event| event.type_str() == "agent.custom_tool_use")
        .collect::<Vec<_>>();
    assert_eq!(tool_events.len(), 3, "Q1/E1");
    let public_ids = tool_events
        .iter()
        .map(|event| event.id.clone())
        .collect::<std::collections::HashSet<_>>();
    assert_eq!(public_ids.len(), 3, "Q1/E1");
    assert_eq!(
        primary_events
            .iter()
            .map(|event| event.id.as_str())
            .collect::<std::collections::HashSet<_>>()
            .len(),
        primary_events.len(),
        "Q1/E1 pagination ids"
    );
    for event in &tool_events {
        assert_eq!(
            decode_managed_tool_event_id(&event.id)
                .expect("Q1/E1 qualified identity")
                .call_id,
            runtime_call_id,
            "Q1/E1"
        );
    }
    let requires_action = primary_events
        .iter()
        .rev()
        .find_map(|event| match &event.kind {
            OutboundKind::SessionStatusIdle {
                stop_reason: StopReason::RequiresAction { event_ids },
                ..
            } => Some(event_ids.clone()),
            _ => None,
        })
        .expect("Q1/E2 aggregate requires_action");
    assert_eq!(
        requires_action
            .iter()
            .cloned()
            .collect::<std::collections::HashSet<_>>(),
        public_ids,
        "Q1/E2"
    );

    let child_message_ids = [child_a.0, child_b.0].map(|thread_id| {
        state
            .list_thread_events(&session.id, thread_id, None, None)
            .unwrap()
            .data
            .into_iter()
            .find(|event| event.type_str() == "agent.message")
            .expect("Q1/E1 child message")
            .id
    });
    assert_ne!(child_message_ids[0], child_message_ids[1], "Q1/E1");

    let stable_signature = |events: &[Event]| {
        events
            .iter()
            .filter(|event| {
                event.id.starts_with(MANAGED_MULTIAGENT_EVENT_ID_PREFIX)
                    || decode_managed_tool_event_id(&event.id).is_some()
            })
            .map(|event| (event.type_str().to_string(), event.id.clone()))
            .collect::<Vec<_>>()
    };
    let warm_primary_signature = stable_signature(&primary_events);
    let warm_child_signatures = [child_a.0, child_b.0].map(|thread_id| {
        state
            .list_thread_events(&session.id, thread_id, None, None)
            .unwrap()
            .data
            .into_iter()
            .map(|event| (event.type_str().to_string(), event.id))
            .collect::<Vec<_>>()
    });
    let warm_cursor = primary_events
        .iter()
        .find(|event| event.type_str() == "session.thread_created")
        .expect("Q2/C6 stable parent cursor")
        .id
        .clone();
    let warm_page = state
        .list_events(&session.id, Some(&warm_cursor), Some(3), false)
        .expect("Q2/C6 warm page");
    let warm_page_signature = warm_page
        .data
        .iter()
        .map(|event| (event.type_str().to_string(), event.id.clone()))
        .collect::<Vec<_>>();
    let warm_next_page = warm_page.next_page.clone();

    let restarted = Arc::new(
        {
            let session_fixture_runtime = runtime.clone();
            let session_fixture_clock = awaken_time::system_clock();
            crate::state::test_support::managed_state_from_parts(
                std::sync::Arc::new(session_fixture_runtime),
                None,
                repo.clone(),
                awaken_protocol_managed_testkit::environment_fixture(session_fixture_clock.clone())
                    .execution,
                session_fixture_clock,
                std::sync::Arc::new(awaken_ext_builtin_tools::WebToolConfigurationCompiler),
            )
        }
        .with_config_source(profiles),
    );
    restarted.ensure_session(&session.id).await.unwrap();
    let recovered_ids = restarted
        .list_events(&session.id, None, None, false)
        .unwrap()
        .data
        .into_iter()
        .filter(|event| event.type_str() == "agent.custom_tool_use")
        .map(|event| event.id)
        .collect::<std::collections::HashSet<_>>();
    assert_eq!(recovered_ids, public_ids, "Q2/E3");
    let cold_thread_times = restarted
        .sessions
        .lock()
        .unwrap_or_else(|poisoned| panic!("{poisoned}"))
        .get(&session.id)
        .unwrap()
        .child_threads
        .iter()
        .map(|child| {
            (
                child.id.clone(),
                child.created_at.clone(),
                child.updated_at.clone(),
            )
        })
        .collect::<Vec<_>>();
    assert_eq!(cold_thread_times, warm_thread_times, "Q7 cold metadata");
    let cold_primary = restarted
        .list_events(&session.id, None, None, false)
        .unwrap()
        .data;
    assert_eq!(
        stable_signature(&cold_primary),
        warm_primary_signature,
        "Q2/E3 parent type/id/order"
    );
    for (index, thread_id) in [child_a.0, child_b.0].into_iter().enumerate() {
        let cold_child = restarted
            .list_thread_events(&session.id, thread_id, None, None)
            .unwrap()
            .data
            .into_iter()
            .map(|event| (event.type_str().to_string(), event.id))
            .collect::<Vec<_>>();
        assert_eq!(
            cold_child, warm_child_signatures[index],
            "Q2/E3 child type/id/order"
        );
    }
    let cold_page = restarted
        .list_events(&session.id, Some(&warm_cursor), Some(3), false)
        .expect("Q2/E5 warm cursor remains valid cold");
    assert_eq!(
        cold_page
            .data
            .iter()
            .map(|event| (event.type_str().to_string(), event.id.clone()))
            .collect::<Vec<_>>(),
        warm_page_signature,
        "Q2/E5"
    );
    assert_eq!(cold_page.next_page, warm_next_page, "Q2/E5");
    if let Some(cursor) = warm_next_page.as_deref() {
        restarted
            .list_events(&session.id, Some(cursor), Some(3), false)
            .expect("Q2/E5 old next-page cursor remains valid");
    }

    let child_a_public_id = restarted
        .list_thread_events(&session.id, child_a.0, None, None)
        .unwrap()
        .data
        .into_iter()
        .find(|event| event.type_str() == "agent.custom_tool_use")
        .expect("Q3 child A tool event")
        .id;
    restarted
        .send_events(
            &session.id,
            SendEventsRequest {
                events: vec![InboundEvent::UserCustomToolResult {
                    custom_tool_use_id: child_a_public_id,
                    content: Some(vec![ContentBlock::text("child A result")]),
                    is_error: false,
                }],
            },
        )
        .await
        .unwrap();
    let replies = runtime.thread_tool_replies.lock();
    assert_eq!(replies.len(), 1, "Q3/E4");
    assert_eq!(
        replies[0].target,
        SessionThreadTarget::Child(ThreadId(child_a.0.into())),
        "Q3/E4"
    );
    assert_eq!(replies[0].tool_use_id, runtime_call_id, "Q3/E4");
    assert!(
        runtime.pending_by_thread.lock().contains_key(child_b.0),
        "Q3/E4 child B remains pending"
    );
    assert!(
        runtime.pending.lock().is_some(),
        "Q3/E4 root remains pending"
    );
}

#[tokio::test]
async fn accepted_agent_cross_post_is_anchored_to_the_late_tool_result() {
    // Cause/effect graph: C1 a root send_message ToolUse is listable at
    // cursor 10 with no accepted link; C2 an accepted ToolResult and its
    // Runtime-owned link become visible at cursor 30; C3 a cold peer reads the
    // final facts. E1 C1 remains an immutable prefix; E2 thread-created and
    // message-sent first appear in the old-cursor suffix; E3 warm/cold full
    // order and suffix match. Decision table: A1=C1=>E1/no link events;
    // A2=C1+C2=>E1+E2; A3=C1+C2+C3=>E3. ToolUse is intent only: the existing
    // accepted ToolResult message commit is the immutable cross-post anchor.
    let repository = Arc::new(ephemeral_session_repo().await);
    let runtime = RehydrateFake::default();
    runtime.delegate_ids.lock().push("researcher".into());
    let profiles = Arc::new(FrozenToolFamilyProfiles::native_roster(
        "coder",
        &["researcher"],
    ));
    let warm = {
        let session_fixture_runtime = runtime.clone();
        let session_fixture_clock = awaken_time::system_clock();
        crate::state::test_support::managed_state_from_parts(
            std::sync::Arc::new(session_fixture_runtime),
            None,
            repository.clone(),
            awaken_protocol_managed_testkit::environment_fixture(session_fixture_clock.clone())
                .execution,
            session_fixture_clock,
            std::sync::Arc::new(awaken_ext_builtin_tools::WebToolConfigurationCompiler),
        )
    }
    .with_config_source(profiles.clone());
    let session = warm
        .create_session(
            serde_json::from_value(serde_json::json!({
                "agent":"coder", "environment_id":"env_default"
            }))
            .unwrap(),
            awaken_tenancy::DEFAULT_WORKSPACE_ID,
        )
        .await
        .unwrap();
    warm.reconcile_session_realizations().await;
    let root_run = RunId("late-accepted-root".into());
    let child_run = RunId("late-accepted-child".into());
    let child_id = "late-accepted-thread";
    let call_id = "late-accepted-call";
    let root_activity = warm
        .application
        .activities()
        .begin_activity(&SessionId::from(&session.id))
        .await
        .unwrap();
    let tool_use = Message::new(
        MessageId::assistant(&root_run, 0),
        Role::Assistant,
        vec![ContentBlock::tool_use(
            call_id,
            SEND_MESSAGE,
            serde_json::json!({
                "agent_id":"researcher",
                "message":"investigate"
            }),
        )],
    );
    *runtime.committed.lock() = Some(vec![tool_use.clone()]);
    runtime
        .message_cursors_by_thread
        .lock()
        .insert(session.id.clone(), vec![10]);
    runtime.lifecycle.lock().push(lifecycle(
        5,
        &session.id,
        &root_run,
        RunLifecycleEventKind::Running,
        RunState::Running,
    ));
    warm.refresh_committed_events(&session.id).await.unwrap();
    let prefix = warm
        .list_events(&session.id, None, None, false)
        .unwrap()
        .data;
    assert!(prefix.iter().all(|event| !matches!(
        event.type_str(),
        "session.thread_created" | "agent.thread_message_sent"
    )));
    let cursor = prefix.last().expect("A1 issued cursor").id.clone();

    let accepted = Message::new(
        MessageId("late-accepted-result".into()),
        Role::Tool,
        vec![ContentBlock::tool_result(
            call_id,
            vec![ContentBlock::text(
                serde_json::json!({
                    "accepted":true,
                    "session_thread_id":child_id
                })
                .to_string(),
            )],
        )],
    );
    *runtime.committed.lock() = Some(vec![tool_use, accepted]);
    runtime
        .message_cursors_by_thread
        .lock()
        .insert(session.id.clone(), vec![10, 30]);
    runtime.coordinated.lock().push(CoordinatedThreadLink {
        session_id: SessionId::from(&session.id),
        thread_id: ThreadId(child_id.into()),
        target: CoordinatedThreadTarget::Agent {
            agent_id: "researcher".into(),
        },
        created_by_operation_id: ToolBatch::operation_id_for_step(&root_run, 0, call_id),
        latest_run_id: Some(child_run.clone()),
    });
    let child_activity = warm
        .application
        .activities()
        .begin_activity(&SessionId::from(&session.id))
        .await
        .unwrap();
    runtime.lifecycle.lock().extend([
        lifecycle(
            31,
            child_id,
            &child_run,
            RunLifecycleEventKind::Running,
            RunState::Running,
        ),
        lifecycle(
            32,
            child_id,
            &child_run,
            RunLifecycleEventKind::Completed,
            RunState::Ended(EndCause::NaturalEnd),
        ),
        lifecycle(
            33,
            &session.id,
            &root_run,
            RunLifecycleEventKind::Completed,
            RunState::Ended(EndCause::NaturalEnd),
        ),
    ]);
    warm.application
        .lifecycle()
        .settle_activity_observed(
            &SessionId::from(&session.id),
            child_activity.activity_epoch,
            Some(awaken_session_contract::SessionRuntimeIntervalObservation {
                activity_epoch: child_activity.activity_epoch,
                thread_id: ThreadId(child_id.into()),
                run_id: child_run.clone(),
                lifecycle_cursor: lifecycle_cursor(32),
                source_commit_cursor: 32,
            }),
            None,
        )
        .await
        .unwrap();
    warm.application
        .lifecycle()
        .settle_activity_observed(
            &SessionId::from(&session.id),
            root_activity.activity_epoch,
            Some(awaken_session_contract::SessionRuntimeIntervalObservation {
                activity_epoch: root_activity.activity_epoch,
                thread_id: ThreadId(session.id.clone()),
                run_id: root_run.clone(),
                lifecycle_cursor: lifecycle_cursor(33),
                source_commit_cursor: 33,
            }),
            None,
        )
        .await
        .unwrap();
    warm.refresh_committed_events(&session.id).await.unwrap();
    let final_warm = warm
        .list_events(&session.id, None, None, false)
        .unwrap()
        .data;
    assert_eq!(&final_warm[..prefix.len()], prefix.as_slice(), "A2/E1");
    let warm_suffix = warm
        .list_events(&session.id, Some(&cursor), None, false)
        .unwrap();
    for event_type in ["session.thread_created", "agent.thread_message_sent"] {
        assert_eq!(
            warm_suffix
                .data
                .iter()
                .filter(|event| event.type_str() == event_type)
                .count(),
            1,
            "A2/E2 {event_type}"
        );
    }

    let cold = {
        let session_fixture_runtime = runtime;
        let session_fixture_clock = awaken_time::system_clock();
        crate::state::test_support::managed_state_from_parts(
            std::sync::Arc::new(session_fixture_runtime),
            None,
            repository,
            awaken_protocol_managed_testkit::environment_fixture(session_fixture_clock.clone())
                .execution,
            session_fixture_clock,
            std::sync::Arc::new(awaken_ext_builtin_tools::WebToolConfigurationCompiler),
        )
    }
    .with_config_source(profiles);
    cold.refresh_committed_events(&session.id).await.unwrap();
    assert_eq!(
        cold.list_events(&session.id, None, None, false)
            .unwrap()
            .data,
        final_warm,
        "A3/E3 full order"
    );
    assert_eq!(
        cold.list_events(&session.id, Some(&cursor), None, false)
            .unwrap(),
        warm_suffix,
        "A3/E3 old cursor suffix"
    );
}

#[tokio::test]
async fn child_message_projection_is_independent_of_refresh_batch_grouping() {
    // Causes: the fixtures below establish `child message projection` with the concrete inputs,
    // state, dependencies, and failure triggers used by this case.
    // Constraints/invariants: committed Session, Run, and transcript facts are the only durable
    // truth; live, warm, and cold projections may not diverge or mint a second lifecycle.
    // Decision rule: evaluate every labeled cause partition in this test; each matching rule
    // selects only its stated effect and preserves the authority constraint.
    // Cause/effect graph: C1 one append-only child transcript contains an
    // assistant thinking/message/MCP call, its later tool result, and a
    // second assistant report; C2 a warm projector first observes only the
    // ToolUse Message, with neither result nor ticket, and then the full
    // transcript; C3 a cold projector observes
    // the full transcript in one read; C4 MCP classification must cross the
    // Message boundary; C5 root and child committed usage snapshots differ;
    // C6 the Session owns one immutable price snapshot; C7 aggregate usage
    // contains root plus the ordinary child exactly once; C8 the terminal
    // aggregate is projected again warm and then rebuilt cold; C9 the first
    // committed Message retains its original cursor when later results and
    // lifecycle commits append.
    // Effects: E0 the C2 prefix emits its non-tool thinking/message exactly
    // once but no unclassified MCP call; E1 child `(type,id)` order is identical;
    // E2 primary multiagent/tool `(type,id)` order, including both reports,
    // is identical; E3 every child id is durable-derived and unique; E4 the
    // result references the same qualified tool id in both projections; E5
    // E5 primary/child usage stays attributed while Session total sums once;
    // E6 each Thread is priced and rounded independently from C6; E7 the
    // retrieved Session and its terminal `session.usage` both price C7 as 15
    // from C6 in warm, replay, and cold views. E7 instantiates pricing rule
    // R4 from the shared helper test: cumulative prefix + frozen creation
    // snapshot + replay must remain one pure stable value.
    //
    // Decision table:
    // K1 ToolResult is the only executed-call authority; K2 a source Message
    // remains revisitable until every ToolUse occurrence is classified.
    // | Rule | Transcript | Refresh grouping | MCP crosses Message | C5,C6 | Effect |
    // | B0 | call-only prefix | first warm read | pending | T | E0 |
    // | B1 | same + C9 | prefix then full | yes | T | E0,E1,E2,E3,E4,E5,E6,E7(R4 warm/replay) |
    // | B2 | same + C9 | full cold read | yes | T | E1,E2,E3,E4,E5,E6,E7(R4 cold) |
    let repo = Arc::new(ephemeral_session_repo().await);
    let runtime = RehydrateFake::default();
    runtime.delegate_ids.lock().push("researcher".into());
    let profiles = Arc::new(FrozenToolFamilyProfiles::native_roster(
        "coder",
        &["researcher"],
    ));
    let warm = {
        let session_fixture_runtime = runtime.clone();
        let session_fixture_clock = awaken_time::system_clock();
        crate::state::test_support::managed_state_from_parts(
            std::sync::Arc::new(session_fixture_runtime),
            None,
            repo.clone(),
            awaken_protocol_managed_testkit::environment_fixture(session_fixture_clock.clone())
                .execution,
            session_fixture_clock,
            std::sync::Arc::new(awaken_ext_builtin_tools::WebToolConfigurationCompiler),
        )
    }
    .with_config_source(profiles.clone())
    .with_managed_list_price_provider(Arc::new(ThreadPriceProvider));
    let session = warm
        .create_session(
            serde_json::from_value(serde_json::json!({
                "agent":"coder",
                "environment_id":"env_default",
                "budget": {
                    "type":"limit",
                    "max_list_cost":{"amount":"100","currency":"USD"}
                }
            }))
            .unwrap(),
            awaken_tenancy::DEFAULT_WORKSPACE_ID,
        )
        .await
        .unwrap();
    warm.reconcile_session_realizations().await;
    let child_id = "thread-batch-independent";
    let child_run = RunId("run-batch-independent".into());
    let parent_call_id = "batch-independent";
    runtime.install_agent_coordination_prefix(
        &session.id,
        RunId("root".into()),
        0,
        parent_call_id,
        CoordinatedThreadLink {
            session_id: SessionId::from(&session.id),
            thread_id: ThreadId(child_id.into()),
            target: CoordinatedThreadTarget::Agent {
                agent_id: "researcher".into(),
            },
            created_by_operation_id: ToolBatch::operation_id_for_step(
                &RunId("root".into()),
                0,
                "batch-independent",
            ),
            latest_run_id: Some(child_run.clone()),
        },
    );
    runtime.usage_by_thread.lock().extend([
        (
            session.id.clone(),
            awaken_session_contract::SessionUsage {
                input_tokens: 10,
                by_model: std::collections::BTreeMap::from([(
                    "served".into(),
                    awaken_session_contract::SessionModelUsage {
                        input_tokens: 10,
                        ..Default::default()
                    },
                )]),
                ..Default::default()
            },
        ),
        (
            child_id.into(),
            awaken_session_contract::SessionUsage {
                input_tokens: 5,
                by_model: std::collections::BTreeMap::from([(
                    "served".into(),
                    awaken_session_contract::SessionModelUsage {
                        input_tokens: 5,
                        ..Default::default()
                    },
                )]),
                ..Default::default()
            },
        ),
    ]);
    *runtime.committed.lock() = Some(vec![
        Message::new(
            MessageId("batch-independent-parent-call".into()),
            Role::Assistant,
            vec![ContentBlock::tool_use(
                parent_call_id,
                SEND_MESSAGE,
                serde_json::json!({
                    "agent_id":"researcher",
                    "message":"research durable identity"
                }),
            )],
        ),
        Message::new(
            MessageId("batch-independent-parent-result".into()),
            Role::Tool,
            vec![ContentBlock::tool_result(
                parent_call_id,
                vec![ContentBlock::text(
                    serde_json::json!({
                        "accepted":true,
                        "session_thread_id":child_id
                    })
                    .to_string(),
                )],
            )],
        ),
    ]);
    runtime.lifecycle.lock().push(lifecycle(
        1,
        child_id,
        &child_run,
        RunLifecycleEventKind::Running,
        RunState::Running,
    ));
    let mcp_call_id = "provider-batch-local-mcp";
    let first = Message::new(
        MessageId::assistant(&child_run, 0),
        Role::Assistant,
        vec![
            ContentBlock::thinking("private reasoning"),
            ContentBlock::text("first report"),
            ContentBlock::tool_use(
                mcp_call_id,
                "mcp__search__query",
                serde_json::json!({"q":"durable identity"}),
            ),
        ],
    );
    let result = Message::new(
        MessageId("batch-independent-message-2".into()),
        Role::Tool,
        vec![ContentBlock::tool_result(
            mcp_call_id,
            vec![ContentBlock::text("result")],
        )],
    );
    let second = Message::text(
        MessageId::assistant(&child_run, 1),
        Role::Assistant,
        "second report",
    );
    runtime
        .committed_by_thread
        .lock()
        .insert(child_id.into(), vec![first.clone()]);
    // ThreadCommit assigns a fixed cursor to each committed Message. The
    // fake's default cursor follows its latest lifecycle, which would
    // retroactively move `first` when a later child completion appears.
    runtime
        .message_cursors_by_thread
        .lock()
        .insert(child_id.into(), vec![1]);
    warm.refresh_committed_events(&session.id).await.unwrap();
    let prefix_events = warm
        .list_thread_events(&session.id, child_id, None, None)
        .unwrap()
        .data;
    assert!(
        prefix_events
            .iter()
            .all(|event| event.type_str() != "agent.mcp_tool_use"),
        "B0/E0 no ToolResult or ticket means no irreversible MCP classification"
    );
    assert_eq!(
        prefix_events
            .iter()
            .filter(|event| event.type_str() == "agent.thinking")
            .count(),
        1,
        "B0/E0 stable thinking"
    );
    assert_eq!(
        prefix_events
            .iter()
            .filter(|event| event.type_str() == "agent.message")
            .count(),
        1,
        "B0/E0 stable message"
    );
    runtime
        .committed_by_thread
        .lock()
        .insert(child_id.into(), vec![first, result, second]);
    runtime
        .message_cursors_by_thread
        .lock()
        .insert(child_id.into(), vec![1, 2, 2]);
    runtime.lifecycle.lock().push(lifecycle(
        2,
        child_id,
        &child_run,
        RunLifecycleEventKind::Completed,
        RunState::Ended(EndCause::NaturalEnd),
    ));
    warm.refresh_committed_events(&session.id).await.unwrap();
    warm.refresh_committed_events(&session.id).await.unwrap();

    let signature = |events: Vec<Event>| {
        events
            .into_iter()
            .map(|event| (event.type_str().to_string(), event.id))
            .collect::<Vec<_>>()
    };
    let warm_child_events = warm
        .list_thread_events(&session.id, child_id, None, None)
        .unwrap()
        .data;
    for kind in ["agent.thinking", "agent.message", "agent.mcp_tool_use"] {
        assert_eq!(
            warm_child_events
                .iter()
                .filter(|event| event.type_str() == kind)
                .count(),
            1,
            "B1/E0-E4 partial replay keeps {kind} exact-once"
        );
    }
    assert!(
        warm_child_events.iter().all(|event| {
            event.id.starts_with(MANAGED_MULTIAGENT_EVENT_ID_PREFIX)
                || decode_managed_tool_event_id(&event.id).is_some()
        }),
        "B1/E3"
    );
    assert_eq!(
        warm_child_events
            .iter()
            .map(|event| event.id.as_str())
            .collect::<std::collections::HashSet<_>>()
            .len(),
        warm_child_events.len(),
        "B1/E3"
    );
    let warm_mcp_use_id = warm_child_events
        .iter()
        .find(|event| event.type_str() == "agent.mcp_tool_use")
        .expect("B1/E4 MCP use")
        .id
        .clone();
    assert!(
        warm_child_events.iter().any(|event| {
            matches!(
                &event.kind,
                OutboundKind::AgentMcpToolResult { mcp_tool_use_id, .. }
                    if mcp_tool_use_id == &warm_mcp_use_id
            )
        }),
        "B1/E4"
    );
    let warm_child = signature(warm_child_events);
    let stable_primary_signature = |state: &ManagedState| {
        state
            .list_events(&session.id, None, None, false)
            .unwrap()
            .data
            .into_iter()
            .filter(|event| {
                event.id.starts_with(MANAGED_MULTIAGENT_EVENT_ID_PREFIX)
                    || decode_managed_tool_event_id(&event.id).is_some()
            })
            .map(|event| (event.type_str().to_string(), event.id))
            .collect::<Vec<_>>()
    };
    let warm_primary = stable_primary_signature(&warm);
    for expected in [
        "session.thread_created",
        "session.thread_status_running",
        "agent.thread_message_sent",
        "agent.thread_message_received",
        "session.thread_status_idle",
        "session.status_idle",
    ] {
        assert!(
            warm_primary.iter().any(|(kind, _)| kind == expected),
            "B1/E2 missing {expected}"
        );
    }
    let warm_threads = warm.list_threads(&session.id).unwrap();
    assert_eq!(
        warm_threads
            .iter()
            .find(|thread| thread.parent_thread_id.is_none())
            .and_then(|thread| thread.usage.as_ref())
            .and_then(|usage| usage.input_tokens),
        Some(10),
        "B1/C5/E5 primary attribution"
    );
    assert_eq!(
        warm_threads
            .iter()
            .find(|thread| thread.parent_thread_id.is_none())
            .and_then(|thread| thread.usage.as_ref())
            .and_then(|usage| usage.list_cost.as_ref())
            .map(|cost| cost.amount.as_str()),
        Some("10"),
        "B1/C6/E6 primary independent price"
    );
    assert_eq!(
        warm_threads
            .iter()
            .find(|thread| thread.id == child_id)
            .and_then(|thread| thread.usage.as_ref())
            .and_then(|usage| usage.input_tokens),
        Some(5),
        "B1/C5/E5 child attribution"
    );
    assert_eq!(
        warm_threads
            .iter()
            .find(|thread| thread.id == child_id)
            .and_then(|thread| thread.usage.as_ref())
            .and_then(|usage| usage.list_cost.as_ref())
            .map(|cost| cost.amount.as_str()),
        Some("5"),
        "B1/C6/E6 child independent price"
    );
    assert_eq!(
        warm.get_session(&session.id).unwrap().usage.input_tokens,
        Some(15),
        "B1/C5/E5 aggregate counts each Thread once"
    );
    assert_eq!(
        warm.get_session(&session.id)
            .unwrap()
            .usage
            .list_cost
            .map(|cost| cost.amount),
        Some("15".into()),
        "B1/C6-C8/E7,R4 aggregate retrieve price"
    );
    let warm_usage_costs = warm
        .list_events(&session.id, None, None, false)
        .unwrap()
        .data
        .into_iter()
        .filter_map(|event| match event.kind {
            OutboundKind::SessionUsage { usage, .. } => usage.list_cost.map(|cost| cost.amount),
            _ => None,
        })
        .collect::<Vec<_>>();
    assert_eq!(
        warm_usage_costs,
        vec!["15".to_string()],
        "B1/C6-C8/E7,R4 terminal usage is priced once across warm replay"
    );

    let cold = {
        let session_fixture_runtime = runtime;
        let session_fixture_clock = awaken_time::system_clock();
        crate::state::test_support::managed_state_from_parts(
            std::sync::Arc::new(session_fixture_runtime),
            None,
            repo,
            awaken_protocol_managed_testkit::environment_fixture(session_fixture_clock.clone())
                .execution,
            session_fixture_clock,
            std::sync::Arc::new(awaken_ext_builtin_tools::WebToolConfigurationCompiler),
        )
    }
    .with_config_source(profiles);
    cold.ensure_session(&session.id).await.unwrap();
    assert_eq!(
        signature(
            cold.list_thread_events(&session.id, child_id, None, None)
                .unwrap()
                .data,
        ),
        warm_child,
        "B1-B2/E1,E4"
    );
    assert_eq!(stable_primary_signature(&cold), warm_primary, "B1-B2/E2");
    assert_eq!(
        cold.get_thread(&session.id, child_id)
            .unwrap()
            .usage
            .and_then(|usage| usage.input_tokens),
        Some(5),
        "B2/C5/E5 cold child usage"
    );
    assert_eq!(
        cold.get_thread(&session.id, child_id)
            .unwrap()
            .usage
            .and_then(|usage| usage.list_cost)
            .map(|cost| cost.amount),
        Some("5".into()),
        "B2/C6/E6 cold child price"
    );
    assert_eq!(
        cold.get_session(&session.id)
            .unwrap()
            .usage
            .list_cost
            .map(|cost| cost.amount),
        Some("15".into()),
        "B2/C6-C8/E7,R4 cold aggregate retrieve price"
    );
    let cold_usage_costs = cold
        .list_events(&session.id, None, None, false)
        .unwrap()
        .data
        .into_iter()
        .filter_map(|event| match event.kind {
            OutboundKind::SessionUsage { usage, .. } => usage.list_cost.map(|cost| cost.amount),
            _ => None,
        })
        .collect::<Vec<_>>();
    assert_eq!(
        cold_usage_costs, warm_usage_costs,
        "B2/C6-C8/E7,R4 cold terminal usage matches warm replay"
    );
}

#[tokio::test]
async fn child_assistant_identity_rebuilds_from_committed_coordinates() {
    // Causes: the fixtures below establish `child assistant identity rebuilds from committed
    // coordinates` with the concrete inputs, state, dependencies, and failure triggers used by this
    // case.
    // Decision rule: evaluate every labeled cause partition in this test; each matching rule
    // selects only its stated effect and preserves the authority constraint.
    // Cause/effect graph: C1 a built-in Runtime ordinary assistant step
    // carries `(run,step)` in its canonical id and invokes a tool; C2 a
    // later complete step is the terminal report; C3 lifecycle names that
    // Run; C4 a cold projector has no live allocation record. Effects: E1
    // warm projection gives only C1 the deterministic response-0 preview
    // id; E2 C2 is received/sent rather than a duplicate `agent.message`;
    // E3 C4 rebuilds E1 exactly. Constraint: no preview receipt/cache is
    // persisted. Decision table: P1=C1+C2+C3 warm=>E1,E2;
    // P2=C1+C2+C3+C4 cold=>E3.
    let repo = Arc::new(ephemeral_session_repo().await);
    let runtime = RehydrateFake::default();
    runtime.delegate_ids.lock().push("researcher".into());
    let warm = {
        let session_fixture_runtime = runtime.clone();
        let session_fixture_clock = awaken_time::system_clock();
        crate::state::test_support::managed_state_from_parts(
            std::sync::Arc::new(session_fixture_runtime),
            None,
            repo.clone(),
            awaken_protocol_managed_testkit::environment_fixture(session_fixture_clock.clone())
                .execution,
            session_fixture_clock,
            std::sync::Arc::new(awaken_ext_builtin_tools::WebToolConfigurationCompiler),
        )
    };
    let session = warm
        .create_session(
            serde_json::from_value(serde_json::json!({
                "agent":"coder", "environment_id":"env_default"
            }))
            .unwrap(),
            awaken_tenancy::DEFAULT_WORKSPACE_ID,
        )
        .await
        .unwrap();
    warm.reconcile_session_realizations().await;
    let child_id = "thread-preview-identity";
    let child_run = RunId("run-preview-identity".into());
    runtime.install_agent_coordination_prefix(
        &session.id,
        RunId("root".into()),
        0,
        "preview",
        CoordinatedThreadLink {
            session_id: SessionId::from(&session.id),
            thread_id: ThreadId(child_id.into()),
            target: CoordinatedThreadTarget::Agent {
                agent_id: "researcher".into(),
            },
            created_by_operation_id: ToolBatch::operation_id_for_step(
                &RunId("root".into()),
                0,
                "preview",
            ),
            latest_run_id: Some(child_run.clone()),
        },
    );
    runtime.committed_by_thread.lock().insert(
        child_id.into(),
        vec![
            Message::new(
                MessageId::assistant(&child_run, 0),
                Role::Assistant,
                vec![
                    ContentBlock::text("previewable progress"),
                    ContentBlock::tool_use(
                        "preview-proof",
                        "read",
                        serde_json::json!({"path":"docs"}),
                    ),
                ],
            ),
            Message::text(
                MessageId::assistant(&child_run, 1),
                Role::Assistant,
                "terminal report",
            ),
        ],
    );
    runtime.lifecycle.lock().extend([
        lifecycle(
            1,
            child_id,
            &child_run,
            RunLifecycleEventKind::Running,
            RunState::Running,
        ),
        lifecycle(
            2,
            child_id,
            &child_run,
            RunLifecycleEventKind::Completed,
            RunState::Ended(EndCause::NaturalEnd),
        ),
    ]);

    warm.refresh_committed_events(&session.id).await.unwrap();
    let projected_id = |state: &ManagedState| {
        state
            .list_thread_events(&session.id, child_id, None, None)
            .unwrap()
            .data
            .into_iter()
            .find(|event| event.type_str() == "agent.message")
            .expect("child message")
            .id
    };
    let expected =
        managed_assistant_event_id(&session.id, child_id, &child_run.0, 0, 0, "agent.message");
    assert_eq!(projected_id(&warm), expected, "P1/E1");

    let cold = {
        let session_fixture_runtime = runtime;
        let session_fixture_clock = awaken_time::system_clock();
        crate::state::test_support::managed_state_from_parts(
            std::sync::Arc::new(session_fixture_runtime),
            None,
            repo,
            awaken_protocol_managed_testkit::environment_fixture(session_fixture_clock.clone())
                .execution,
            session_fixture_clock,
            std::sync::Arc::new(awaken_ext_builtin_tools::WebToolConfigurationCompiler),
        )
    };
    cold.refresh_committed_events(&session.id).await.unwrap();
    assert_eq!(projected_id(&cold), expected, "P2/E2");
}

#[tokio::test]
async fn root_assistant_identity_is_equal_warm_cold_and_active_active() {
    // Message-index regression causes: C1 one response has Thinking + text;
    // C2 partial/final/repeated reads reuse its Run/Step/response coordinates;
    // C3 root/child and warm/cold owners differ. Effects: E1 indexing once per
    // distinct event type must retain Thinking ordinal 0 and visible ordinal 1;
    // E2 exact ids, ordering and cross-replica cursor suffixes stay unchanged.
    // Rules M1=C1=>E1, M2=C2+C3=>E2. The adjacent tool/advisor and two-closed-
    // turn cases cover the disjoint tool and generic message id namespaces.
    // Causes: the fixtures below establish `root assistant identity` with the concrete inputs,
    // state, dependencies, and failure triggers used by this case.
    // Constraints/invariants: committed Session, Run, and transcript facts are the only durable
    // truth; live, warm, and cold projections may not diverge or mint a second lifecycle.
    // Decision rule: evaluate every labeled cause partition in this test; each matching rule
    // selects only its stated effect and preserves the authority constraint.
    // Cause/effect graph: C1 one root Run commits response 0 as a truncated
    // Thinking+Text Message, C2 response 1 as a second truncated Text, C3
    // the final Message for the same Step follows, C4 warm/cold/restarted
    // replicas read only committed Message ids plus Run records, C5 two
    // disposable projectors
    // are live over the same durable Session. Effects: E1 roles and response
    // ordinals have four distinct deterministic ids; E2 every C4/C5
    // view produce the exact same ids; E3 repeated refresh emits no duplicate.
    //
    // | Rule | Responses | Projection | Replica count | Effects |
    // |---|---|---|---|---|
    // | R1 | C1-C3 | first warm refresh | 1 | E1,E2 |
    // | R2 | C1-C3 | repeated warm | 1 | E2,E3 |
    // | R3 | C1-C3 | cold/restart | 1 | E2 |
    // | R4 | C1-C3 | cold | 2 active | E2,E3 |
    let repo = Arc::new(ephemeral_session_repo().await);
    let runtime = RehydrateFake::default();
    let warm = {
        let session_fixture_runtime = runtime.clone();
        let session_fixture_clock = awaken_time::system_clock();
        crate::state::test_support::managed_state_from_parts(
            std::sync::Arc::new(session_fixture_runtime),
            None,
            repo.clone(),
            awaken_protocol_managed_testkit::environment_fixture(session_fixture_clock.clone())
                .execution,
            session_fixture_clock,
            std::sync::Arc::new(awaken_ext_builtin_tools::WebToolConfigurationCompiler),
        )
    };
    let session = warm
        .create_session(
            serde_json::from_value(serde_json::json!({
                "agent":"coder", "environment_id":"env_default"
            }))
            .unwrap(),
            awaken_tenancy::DEFAULT_WORKSPACE_ID,
        )
        .await
        .unwrap();
    warm.reconcile_session_realizations().await;
    let root_run = RunId("run-root-response-identity".into());
    let messages = vec![
        Message::new(
            MessageId::assistant_truncated(&root_run, 4, 0),
            Role::Assistant,
            vec![
                ContentBlock::thinking("private partial"),
                ContentBlock::text("first partial"),
            ],
        ),
        Message::text(
            MessageId::assistant_truncated(&root_run, 4, 1),
            Role::Assistant,
            "second partial",
        ),
        Message::text(
            MessageId::assistant(&root_run, 4),
            Role::Assistant,
            "final response",
        ),
    ];
    runtime
        .committed_by_thread
        .lock()
        .insert(session.id.clone(), messages.clone());
    runtime.lifecycle.lock().extend([
        lifecycle(
            1,
            &session.id,
            &root_run,
            RunLifecycleEventKind::Running,
            RunState::Running,
        ),
        lifecycle(
            2,
            &session.id,
            &root_run,
            RunLifecycleEventKind::Completed,
            RunState::Ended(EndCause::NaturalEnd),
        ),
    ]);

    // T1 known commit time -> exact subsecond wire value in every replica;
    // T2 backwards wall clock between commits -> order remains commit order.
    runtime.commit_times_by_thread.lock().insert(
        session.id.clone(),
        [(1, 1_800_000_000_999), (2, 1_800_000_000_123)].into(),
    );
    warm.refresh_committed_events(&session.id).await.unwrap();
    let assistant_signature = |state: &ManagedState| {
        state
            .list_events(&session.id, None, None, false)
            .unwrap()
            .data
            .into_iter()
            .filter(|event| {
                matches!(
                    &event.kind,
                    OutboundKind::AgentThinking {} | OutboundKind::AgentMessage { .. }
                )
            })
            .map(|event| (event.type_str(), event.id))
            .collect::<Vec<_>>()
    };
    let expected = vec![
        (
            "agent.thinking",
            managed_assistant_event_id(
                &session.id,
                &session.id,
                &root_run.0,
                4,
                0,
                "agent.thinking",
            ),
        ),
        (
            "agent.message",
            managed_assistant_event_id(
                &session.id,
                &session.id,
                &root_run.0,
                4,
                0,
                "agent.message",
            ),
        ),
        (
            "agent.message",
            managed_assistant_event_id(
                &session.id,
                &session.id,
                &root_run.0,
                4,
                1,
                "agent.message",
            ),
        ),
        (
            "agent.message",
            managed_assistant_event_id(
                &session.id,
                &session.id,
                &root_run.0,
                4,
                2,
                "agent.message",
            ),
        ),
    ];
    assert_eq!(assistant_signature(&warm), expected, "R1/E1-E2");

    warm.refresh_committed_events(&session.id).await.unwrap();
    warm.refresh_committed_events(&session.id).await.unwrap();
    assert_eq!(assistant_signature(&warm), expected, "R2/E2-E3");

    let restarted = {
        let session_fixture_runtime = runtime.clone();
        let session_fixture_clock = awaken_time::system_clock();
        crate::state::test_support::managed_state_from_parts(
            std::sync::Arc::new(session_fixture_runtime),
            None,
            repo.clone(),
            awaken_protocol_managed_testkit::environment_fixture(session_fixture_clock.clone())
                .execution,
            session_fixture_clock,
            std::sync::Arc::new(awaken_ext_builtin_tools::WebToolConfigurationCompiler),
        )
    };
    restarted.ensure_session(&session.id).await.unwrap();
    assert_eq!(assistant_signature(&restarted), expected, "R3/E2");

    let wire = |state: &ManagedState| {
        serde_json::to_value(
            state
                .list_events(&session.id, None, None, false)
                .unwrap()
                .data,
        )
        .unwrap()
    };
    let timed = wire(&warm);
    assert!(
        timed
            .as_array()
            .unwrap()
            .iter()
            .any(|event| event["processed_at"] == "2027-01-15T08:00:00.123Z"),
        "T1"
    );
    assert_eq!(wire(&restarted), timed, "T1/T2 cold full payload");
    let peer = {
        let session_fixture_runtime = runtime;
        let session_fixture_clock = awaken_time::system_clock();
        crate::state::test_support::managed_state_from_parts(
            std::sync::Arc::new(session_fixture_runtime),
            None,
            repo,
            awaken_protocol_managed_testkit::environment_fixture(session_fixture_clock.clone())
                .execution,
            session_fixture_clock,
            std::sync::Arc::new(awaken_ext_builtin_tools::WebToolConfigurationCompiler),
        )
    };
    peer.ensure_session(&session.id).await.unwrap();
    peer.refresh_committed_events(&session.id).await.unwrap();
    assert_eq!(wire(&peer), timed, "T1/T2 peer full payload");
    assert_eq!(assistant_signature(&peer), expected, "R4/E2-E3");
    assert_eq!(assistant_signature(&restarted), expected, "R4/E2-E3");

    // M3 the id belongs to AgentMessage but the retained Event claims Thinking,
    // while both types occur elsewhere. Effect: reject the candidate without
    // changing the already visible frame. An index over all types must not
    // weaken the original per-Event type check or silently reclassify history.
    {
        let mut sessions = peer
            .sessions
            .lock()
            .unwrap_or_else(|poisoned| panic!("{poisoned}"));
        let record = sessions.get_mut(&session.id).unwrap();
        let message = record
            .events
            .iter_mut()
            .find(|event| event.id == expected[3].1)
            .unwrap();
        message.kind = OutboundKind::AgentThinking {};
    }
    let before = peer
        .sessions
        .lock()
        .unwrap_or_else(|poisoned| panic!("{poisoned}"))
        .get(&session.id)
        .unwrap()
        .clone();
    assert!(
        peer.refresh_committed_events(&session.id).await.is_err(),
        "M3 an Assistant id cannot authenticate a different event type"
    );
    let after = peer
        .sessions
        .lock()
        .unwrap_or_else(|poisoned| panic!("{poisoned}"))
        .get(&session.id)
        .unwrap()
        .clone();
    refresh_failure::assert_record_frame_eq(&after, &before);
}

#[tokio::test]
async fn advisor_link_projects_the_closed_union_and_self_terminal_lifecycle_warm_or_cold() {
    // Causes: the fixtures below establish `advisor link` with the concrete inputs, state,
    // dependencies, and failure triggers used by this case.
    // Constraints/invariants: committed Session, Run, and transcript facts are the only durable
    // truth; live, warm, and cold projections may not diverge or mint a second lifecycle.
    // Decision rule: evaluate every labeled cause partition in this test; each matching rule
    // selects only its stated effect and preserves the authority constraint.
    // Cause/effect graph: C1 the frozen coordinator roster contains one
    // advisor model; C2 the Runtime derives an Advisor target with a real
    // child Thread and ordinary Run; C3 that child transcript contains both
    // copied parent context and its canonical Run response while still
    // Running; C4 the parent Advisor ToolUse and its ToolResult become visible
    // in separate warm refreshes; C5 the advisor's one Run ends successfully;
    // C6 the disposable cache is lost; C7 the cold link omits its model
    // because the mutable catalog is absent; C8 root and advisor usage are
    // separately readable and the sole Session fold includes each once;
    // C9 the configured advisor family has client-redacted results.
    // Effects: E1 `thread.agent` is exactly `{type:"advisor",model}`; E2 the
    // primary emits created/running/received/idle/terminated once; E3 advisor
    // identity is never padded into a full Agent snapshot; E4 C5 emits one
    // self-terminal after idle without a generic archive fact; E5 cold
    // recovery reconstructs E1-E4 with identical event ids/order from the
    // same link/transcript/lifecycle facts; E6 C7 resolves
    // the unique advisor from the frozen Session profile; E7 advisor Thread
    // usage is non-null warm/cold and Session usage is root plus advisor
    // exactly once;
    // E8 every client event surface receives one redacted block while the
    // committed Runtime transcript retains plaintext; E9 C3 emits no advice
    // before C5, and C5 selects only the advisor Run response (never copied
    // context) as one receive.
    // Decision table:
    // | Rule | C1 | C2 | C3 | C4 | C5 | C6 | C7 | C8 | C9 | Effects |
    // | A1 | T | T | T | F | F | F | F | F | T | E1,E2,E3,E9(no receive) |
    // | A2 | T | T | T | T | F | F | F | F | T | E2 once; no tool/sent |
    // | A3 | T | T | T | T | T | F | F | T | T | E4,E7,E8,E9(receive) |
    // | A4 | T | T | T | F | T | T | T | T | T | E1,E3-E9 |
    let runtime = RehydrateFake::default();
    let state = ManagedState::new(runtime.clone())
        .await
        .with_config_source(Arc::new(AdvisorProfile));
    let session = state
        .create_session(
            serde_json::from_value(serde_json::json!({
                "agent":"coder", "environment_id":"env_default"
            }))
            .unwrap(),
            awaken_tenancy::DEFAULT_WORKSPACE_ID,
        )
        .await
        .unwrap();
    state.reconcile_session_realizations().await;
    let child_id = "sthr_advisor";
    let child_run = RunId("run-advisor".into());
    let root_run = RunId("advisor-root".into());
    runtime.usage_by_thread.lock().extend([
        (
            session.id.clone(),
            awaken_session_contract::SessionUsage {
                input_tokens: 12,
                ..Default::default()
            },
        ),
        (
            child_id.into(),
            awaken_session_contract::SessionUsage {
                input_tokens: 7,
                ..Default::default()
            },
        ),
    ]);
    runtime.coordinated.lock().push(CoordinatedThreadLink {
        session_id: SessionId::from(&session.id),
        thread_id: ThreadId(child_id.into()),
        target: CoordinatedThreadTarget::Advisor {
            model: "claude-opus-5".into(),
        },
        created_by_operation_id: ToolBatch::operation_id_for_step(&root_run, 0, "advisor-call"),
        latest_run_id: Some(child_run.clone()),
    });
    let advisor_call = Message::new(
        MessageId::assistant(&root_run, 0),
        Role::Assistant,
        vec![ContentBlock::tool_use(
            "advisor-call",
            awaken_runtime_contract::resolved::ADVISOR_TOOL_ID,
            serde_json::json!({}),
        )],
    );
    *runtime.committed.lock() = Some(vec![advisor_call.clone()]);
    runtime.committed_by_thread.lock().insert(
        child_id.into(),
        vec![
            Message::text(
                MessageId::assistant(&RunId("advisor-seed-parent-run".into()), 0),
                Role::Assistant,
                "copied root context",
            ),
            Message::text(
                MessageId::assistant(&child_run, 0),
                Role::Assistant,
                "independent advice",
            ),
        ],
    );
    runtime.lifecycle.lock().extend([
        lifecycle(
            1,
            &session.id,
            &root_run,
            RunLifecycleEventKind::Running,
            RunState::Running,
        ),
        lifecycle(
            2,
            child_id,
            &child_run,
            RunLifecycleEventKind::Running,
            RunState::Running,
        ),
    ]);

    state.refresh_committed_events(&session.id).await.unwrap();
    assert!(
        state
            .list_events(&session.id, None, None, false)
            .unwrap()
            .data
            .iter()
            .all(|event| !matches!(event.kind, OutboundKind::AgentThreadMessageReceived { .. })),
        "A1/C3/E9 Running holds seed and partial output"
    );
    runtime.lifecycle.lock().push(lifecycle(
        3,
        child_id,
        &child_run,
        RunLifecycleEventKind::Completed,
        RunState::Ended(EndCause::NaturalEnd),
    ));
    state.refresh_committed_events(&session.id).await.unwrap();
    *runtime.committed.lock() = Some(vec![
        advisor_call,
        Message::new(
            MessageId("advisor-parent-result".into()),
            Role::Tool,
            vec![ContentBlock::tool_result(
                "advisor-call",
                vec![ContentBlock::text("independent advice")],
            )],
        ),
    ]);
    state.refresh_committed_events(&session.id).await.unwrap();
    state.refresh_committed_events(&session.id).await.unwrap();
    let threads = state.list_threads(&session.id).unwrap();
    assert_eq!(threads.len(), 2, "A1/E1");
    let advisor = threads.iter().find(|thread| thread.id == child_id).unwrap();
    assert!(advisor.agent.as_agent().is_none(), "A1/E3");
    assert_eq!(advisor.status, SessionThreadStatus::Terminated, "A3/E4");
    assert_eq!(
        advisor.usage.as_ref().and_then(|usage| usage.input_tokens),
        Some(7),
        "A3/C8/E7 advisor accounting"
    );
    assert_eq!(
        state.get_session(&session.id).unwrap().usage.input_tokens,
        Some(19),
        "A3/C8/E7 Session fold is root 12 plus advisor 7 exactly once"
    );
    assert_eq!(
        serde_json::to_value(&advisor.agent).unwrap(),
        serde_json::json!({"type":"advisor","model":"claude-opus-5"}),
        "A1/E1"
    );
    let primary_events = state
        .list_events(&session.id, None, None, false)
        .unwrap()
        .data;
    let is_advisor_primary_event = |event: &Event| match &event.kind {
        OutboundKind::SessionThreadCreated {
            session_thread_id, ..
        }
        | OutboundKind::SessionThreadStatusRunning {
            session_thread_id, ..
        }
        | OutboundKind::SessionThreadStatusIdle {
            session_thread_id, ..
        }
        | OutboundKind::SessionThreadStatusTerminated {
            session_thread_id, ..
        } => session_thread_id == child_id,
        OutboundKind::AgentThreadMessageReceived {
            from_session_thread_id,
            ..
        } => from_session_thread_id == child_id,
        _ => false,
    };
    for expected in [
        "session.thread_created",
        "session.thread_status_running",
        "agent.thread_message_received",
        "session.thread_status_idle",
        "session.thread_status_terminated",
    ] {
        assert_eq!(
            primary_events
                .iter()
                .filter(|event| { event.type_str() == expected && is_advisor_primary_event(event) })
                .count(),
            1,
            "A1-A3/E2/E4: {expected}"
        );
    }
    assert!(
        primary_events.iter().all(|event| {
            !matches!(
                &event.kind,
                OutboundKind::AgentThreadMessageSent { .. }
                    | OutboundKind::AgentToolUse { .. }
                    | OutboundKind::AgentCustomToolUse { .. }
                    | OutboundKind::AgentMcpToolUse { .. }
                    | OutboundKind::AgentToolResult { .. }
                    | OutboundKind::AgentMcpToolResult { .. }
            )
        }),
        "A1-A3 official advisor consultations expose no sent/tool event"
    );
    assert!(
        serde_json::to_string(&primary_events)
            .unwrap()
            .contains("anthropic.advisor"),
        "A1/E2"
    );
    assert_eq!(
        primary_events.iter().find_map(|event| match &event.kind {
            OutboundKind::AgentThreadMessageReceived { content, .. } => Some(content),
            _ => None,
        }),
        Some(&vec![ContentBlock::Redacted]),
        "A1-A3/C9/E8 warm client projection"
    );
    let advisor_primary_signature = primary_events
        .iter()
        .filter(|event| is_advisor_primary_event(event))
        .map(|event| (event.type_str().to_string(), event.id.clone()))
        .collect::<Vec<_>>();
    assert_eq!(
        advisor_primary_signature
            .iter()
            .map(|(kind, _)| kind.as_str())
            .collect::<Vec<_>>(),
        vec![
            "session.thread_created",
            "session.thread_status_running",
            "agent.thread_message_received",
            "session.thread_status_idle",
            "session.thread_status_terminated",
        ],
        "A3/E2/E4 exact consultation lifecycle order"
    );
    let primary_json = serde_json::to_string(&primary_events).unwrap();
    assert!(!primary_json.contains("independent advice"), "A3/C9/E8");
    assert!(!primary_json.contains("copied root context"), "A3/E9");
    let committed_child_json =
        serde_json::to_string(runtime.committed_by_thread.lock().get(child_id).unwrap()).unwrap();
    assert!(
        committed_child_json.contains("independent advice")
            && committed_child_json.contains("copied root context"),
        "A3/E8 redaction does not mutate committed Runtime truth"
    );
    let child_event_signature = state
        .list_thread_events(&session.id, child_id, None, None)
        .unwrap()
        .data
        .into_iter()
        .map(|event| (event.type_str().to_string(), event.id))
        .collect::<Vec<_>>();
    assert_eq!(
        child_event_signature
            .iter()
            .map(|(kind, _)| kind.as_str())
            .collect::<Vec<_>>(),
        vec![
            "session.thread_status_running",
            "session.thread_status_idle",
            "session.thread_status_terminated",
        ],
        "A1-A3 advisor delivery is primary-only"
    );
    assert!(runtime.archive_commits.lock().is_empty(), "A3/E4");

    runtime.coordinated.lock()[0].target = CoordinatedThreadTarget::Advisor {
        model: String::new(),
    };
    state
        .sessions
        .lock()
        .unwrap_or_else(|poisoned| panic!("{poisoned}"))
        .remove(&session.id);
    state.ensure_session(&session.id).await.unwrap();
    let recovered = state.get_thread(&session.id, child_id).unwrap();
    assert_eq!(recovered.status, SessionThreadStatus::Terminated, "A4/E5");
    assert_eq!(
        recovered.usage.and_then(|usage| usage.input_tokens),
        Some(7),
        "A4/C8/E7 cold advisor accounting"
    );
    assert_eq!(
        state.get_session(&session.id).unwrap().usage.input_tokens,
        Some(19),
        "A4/C8/E7 cold Session fold preserves root 12 plus advisor 7"
    );
    assert_eq!(
        serde_json::to_value(&recovered.agent).unwrap(),
        serde_json::json!({"type":"advisor","model":"claude-opus-5"}),
        "A4/E1/E3/E5/E6"
    );
    assert_eq!(
        state
            .list_events(&session.id, None, None, false)
            .unwrap()
            .data
            .iter()
            .find_map(|event| match &event.kind {
                OutboundKind::AgentThreadMessageReceived { content, .. } => Some(content),
                _ => None,
            }),
        Some(&vec![ContentBlock::Redacted]),
        "A4/C9/E8 cold client projection"
    );
    let recovered_signature = state
        .list_thread_events(&session.id, child_id, None, None)
        .unwrap()
        .data
        .into_iter()
        .map(|event| (event.type_str().to_string(), event.id))
        .collect::<Vec<_>>();
    assert_eq!(
        recovered_signature, child_event_signature,
        "A4/E5 child type/id/order"
    );
    let recovered_primary = state
        .list_events(&session.id, None, None, false)
        .unwrap()
        .data
        .into_iter()
        .filter(|event| is_advisor_primary_event(event))
        .map(|event| (event.type_str().to_string(), event.id))
        .collect::<Vec<_>>();
    assert_eq!(
        recovered_primary, advisor_primary_signature,
        "A4/E5 primary type/id/order"
    );
}

#[tokio::test]
async fn advisor_failed_or_cancelled_terminal_never_delivers_partial_advice() {
    // Causes: the fixtures below establish `advisor failed or cancelled terminal` with the concrete
    // inputs, state, dependencies, and failure triggers used by this case.
    // Constraints/invariants: committed Session, Run, and transcript facts are the only durable
    // truth; live, warm, and cold projections may not diverge or mint a second lifecycle.
    // Decision rule: evaluate every labeled cause partition in this test; each matching rule
    // selects only its stated effect and preserves the authority constraint.
    // Cause/effect graph: C1 an advisor child has copied seed context plus
    // canonical partial assistant output; C2 its one Run ends Failed with a
    // provider detail; C3 instead it ends Cancelled (including a targeted
    // advisor interruption); C4 a cold projector rebuilds from the same
    // committed prefix. Effects: E1 neither terminal emits an advisor
    // receive or any transcript content; E2 Failed emits only the generic
    // advisor notice on the child surface; E3 both become idle then
    // self-terminated without terminating the primary Session; E4 cold and
    // warm projections agree. The shared interrupt-selector matrix owns
    // ordinary-target and global fanout; this test owns advisor projection.
    //
    // Decision table:
    // | Rule | partial | terminal  | cold | Effects       |
    // | T1   | yes     | Failed    | no   | E1,E2,E3      |
    // | T2   | yes     | Cancelled | no   | E1,E3         |
    // | T3   | yes     | either    | yes  | E1,E2?,E3,E4  |
    let runtime = RehydrateFake::default();
    let state = ManagedState::new(runtime.clone())
        .await
        .with_config_source(Arc::new(AdvisorProfile));
    let session = state
        .create_session(
            serde_json::from_value(serde_json::json!({
                "agent":"coder", "environment_id":"env_default"
            }))
            .unwrap(),
            awaken_tenancy::DEFAULT_WORKSPACE_ID,
        )
        .await
        .unwrap();
    state.reconcile_session_realizations().await;
    let failed_thread = "sthr_advisor_failed";
    let failed_run = RunId("run-advisor-failed".into());
    let cancelled_thread = "sthr_advisor_cancelled";
    let cancelled_run = RunId("run-advisor-cancelled".into());
    let root_run = RunId("advisor-terminal-root".into());
    runtime
        .run_ids_by_thread
        .lock()
        .insert(session.id.clone(), root_run.clone());
    runtime.committed_by_thread.lock().insert(
        session.id.clone(),
        ["advisor-failed-call", "advisor-cancelled-call"]
            .into_iter()
            .enumerate()
            .map(|(step, call_id)| {
                Message::new(
                    MessageId::assistant(&root_run, step),
                    Role::Assistant,
                    vec![ContentBlock::tool_use(
                        call_id,
                        awaken_runtime_contract::resolved::ADVISOR_TOOL_ID,
                        serde_json::json!({}),
                    )],
                )
            })
            .collect(),
    );
    runtime
        .message_cursors_by_thread
        .lock()
        .insert(session.id.clone(), vec![1, 2]);
    runtime.coordinated.lock().extend([
        CoordinatedThreadLink {
            session_id: SessionId::from(&session.id),
            thread_id: ThreadId(failed_thread.into()),
            target: CoordinatedThreadTarget::Advisor {
                model: "claude-opus-5".into(),
            },
            created_by_operation_id: ToolBatch::operation_id_for_step(
                &root_run,
                0,
                "advisor-failed-call",
            ),
            latest_run_id: Some(failed_run.clone()),
        },
        CoordinatedThreadLink {
            session_id: SessionId::from(&session.id),
            thread_id: ThreadId(cancelled_thread.into()),
            target: CoordinatedThreadTarget::Advisor {
                model: "claude-opus-5".into(),
            },
            created_by_operation_id: ToolBatch::operation_id_for_step(
                &root_run,
                1,
                "advisor-cancelled-call",
            ),
            latest_run_id: Some(cancelled_run.clone()),
        },
    ]);
    for (thread_id, run_id, secret) in [
        (failed_thread, &failed_run, "failed partial secret"),
        (cancelled_thread, &cancelled_run, "cancelled partial secret"),
    ] {
        runtime.committed_by_thread.lock().insert(
            thread_id.into(),
            vec![
                Message::text(
                    MessageId::assistant(&RunId(format!("seed:{thread_id}")), 0),
                    Role::Assistant,
                    format!("copied context for {thread_id}"),
                ),
                Message::text(MessageId::assistant(run_id, 0), Role::Assistant, secret),
            ],
        );
    }
    runtime.lifecycle.lock().extend([
        lifecycle(
            1,
            failed_thread,
            &failed_run,
            RunLifecycleEventKind::Running,
            RunState::Running,
        ),
        lifecycle(
            2,
            failed_thread,
            &failed_run,
            RunLifecycleEventKind::Failed,
            RunState::Ended(EndCause::Error(
                awaken_agent_contract::agent::run::Failure::Inference {
                    code: "unauthorized".into(),
                    message: "sensitive advisor provider detail".into(),
                    retry_after_secs: None,
                },
            )),
        ),
        lifecycle(
            3,
            cancelled_thread,
            &cancelled_run,
            RunLifecycleEventKind::Running,
            RunState::Running,
        ),
        lifecycle(
            4,
            cancelled_thread,
            &cancelled_run,
            RunLifecycleEventKind::Cancelled,
            RunState::Ended(EndCause::Cancelled),
        ),
    ]);

    let assert_projection = |state: &ManagedState, rule: &str| {
        let primary = state
            .list_events(&session.id, None, None, false)
            .unwrap()
            .data;
        assert!(
            primary.iter().all(|event| !matches!(
                &event.kind,
                OutboundKind::AgentThreadMessageReceived { .. }
                    | OutboundKind::SessionStatusTerminated { .. }
            )),
            "{rule}/E1/E3"
        );
        let failed = state
            .list_thread_events(&session.id, failed_thread, None, None)
            .unwrap()
            .data;
        let cancelled = state
            .list_thread_events(&session.id, cancelled_thread, None, None)
            .unwrap()
            .data;
        assert_eq!(
            failed.iter().find_map(|event| match &event.kind {
                OutboundKind::SessionError { error } => Some(error.message.as_str()),
                _ => None,
            }),
            Some(ADVISOR_FAILURE_NOTICE),
            "{rule}/E2"
        );
        for (events, terminal_rule) in [(&failed, "T1"), (&cancelled, "T2")] {
            assert_eq!(
                events
                    .iter()
                    .filter(|event| matches!(
                        event.type_str(),
                        "session.thread_status_idle" | "session.thread_status_terminated"
                    ))
                    .map(Event::type_str)
                    .collect::<Vec<_>>(),
                vec![
                    "session.thread_status_idle",
                    "session.thread_status_terminated"
                ],
                "{rule}/{terminal_rule}/E3"
            );
        }
        let public = format!(
            "{}{}{}",
            serde_json::to_string(&primary).unwrap(),
            serde_json::to_string(&failed).unwrap(),
            serde_json::to_string(&cancelled).unwrap()
        );
        for private in [
            "failed partial secret",
            "cancelled partial secret",
            "copied context",
            "sensitive advisor provider detail",
        ] {
            assert!(!public.contains(private), "{rule}/E1/E2: {private}");
        }
    };

    state.refresh_committed_events(&session.id).await.unwrap();
    assert_projection(&state, "T1-T2 warm");
    state
        .sessions
        .lock()
        .unwrap_or_else(|poisoned| panic!("{poisoned}"))
        .remove(&session.id);
    state.ensure_session(&session.id).await.unwrap();
    assert_projection(&state, "T3 cold");
}

#[tokio::test]
async fn lifecycle_scope_uses_the_root_fence_and_later_relationship_snapshot() {
    // Causes: the fixtures below establish `lifecycle scope` with the concrete inputs, state,
    // dependencies, and failure triggers used by this case.
    // Constraints/invariants: committed Session, Run, and transcript facts are the only durable
    // truth; live, warm, and cold projections may not diverge or mint a second lifecycle.
    // Decision rule: evaluate every labeled cause partition in this test; each matching rule
    // selects only its stated effect and preserves the authority constraint.
    // Cause/effect graph: C1 an unknown child lifecycle commit is newer than
    // the root recovery fence; C2 its coordinated link is not visible in the
    // later relationship read; C3 the root fence and link catch up; C4 an
    // root Run terminates; C5 a later unknown internal/other-Session lifecycle
    // is inside the root fence but remains absent from that relationship
    // snapshot. Effects: E1 C1+C2 exclude the unknown Thread and
    // create no false Thread; E2 C3 replays the same lifecycle into the real
    // advisor Thread; E3 C5 neither advances this Session's cursor nor creates
    // a public Thread; E4 C4 still
    // projects the root terminal bracket before C5; E5 aggregate Usage/Idle
    // identity remains owned by C4's terminal cursor, never by C5's unrelated
    // feed high-water. No Thread-id spelling or separate legacy-delegation
    // query participates.
    // Decision table:
    // | Rule | C1 | C2 | C3 | C4 | C5 | Effect |
    // | L1 | T | T | F | F | F | E1 |
    // | L2 | T | T | T | F | F | E2 |
    // | L3 | F | T | F | T | T | E3,E4,E5 |
    let runtime = RehydrateFake::default();
    let state = ManagedState::new(runtime.clone())
        .await
        .with_config_source(Arc::new(AdvisorProfile));
    let session = state
        .create_session(
            serde_json::from_value(serde_json::json!({
                "agent":"coder", "environment_id":"env_default"
            }))
            .unwrap(),
            awaken_tenancy::DEFAULT_WORKSPACE_ID,
        )
        .await
        .unwrap();
    state.reconcile_session_realizations().await;
    let advisor_thread_id = "run-advisor-race";
    let advisor_run = RunId(advisor_thread_id.into());
    let root_run = RunId("run-root-lifecycle-scope".into());
    runtime.lifecycle.lock().extend([
        lifecycle(
            1,
            &session.id,
            &root_run,
            RunLifecycleEventKind::Running,
            RunState::Running,
        ),
        lifecycle(
            2,
            advisor_thread_id,
            &advisor_run,
            RunLifecycleEventKind::Running,
            RunState::Running,
        ),
        lifecycle(
            3,
            advisor_thread_id,
            &advisor_run,
            RunLifecycleEventKind::Completed,
            RunState::Ended(EndCause::NaturalEnd),
        ),
    ]);
    runtime.committed_by_thread.lock().insert(
        session.id.clone(),
        vec![Message::new(
            MessageId::assistant(&root_run, 0),
            Role::Assistant,
            vec![ContentBlock::tool_use(
                "advisor-race",
                awaken_runtime_contract::resolved::ADVISOR_TOOL_ID,
                serde_json::json!({}),
            )],
        )],
    );
    runtime
        .message_cursors_by_thread
        .lock()
        .insert(session.id.clone(), vec![1]);
    *runtime.root_store_cursor_override.lock() = Some(1);

    state.refresh_committed_events(&session.id).await.unwrap();
    assert_eq!(
        state.lifecycle_cursor(&session.id).unwrap(),
        lifecycle_cursor(1),
        "L1/E1"
    );
    assert_eq!(state.list_threads(&session.id).unwrap().len(), 1, "L1/E1");

    *runtime.root_store_cursor_override.lock() = None;
    runtime.coordinated.lock().push(CoordinatedThreadLink {
        session_id: SessionId::from(&session.id),
        thread_id: ThreadId(advisor_thread_id.into()),
        target: CoordinatedThreadTarget::Advisor {
            model: "claude-opus-5".into(),
        },
        created_by_operation_id: ToolBatch::operation_id_for_step(&root_run, 0, "advisor-race"),
        latest_run_id: Some(advisor_run),
    });
    state.refresh_committed_events(&session.id).await.unwrap();
    assert_eq!(
        state.lifecycle_cursor(&session.id).unwrap(),
        lifecycle_cursor(3),
        "L2/E2"
    );
    assert_eq!(
        state
            .get_thread(&session.id, advisor_thread_id)
            .unwrap()
            .status,
        SessionThreadStatus::Terminated,
        "L2/E2"
    );

    let internal_run = RunId("run-internal-compactor".into());
    runtime.lifecycle.lock().extend([
        lifecycle(
            4,
            &session.id,
            &root_run,
            RunLifecycleEventKind::Completed,
            RunState::Ended(EndCause::NaturalEnd),
        ),
        lifecycle(
            5,
            "internal-auxiliary-thread",
            &internal_run,
            RunLifecycleEventKind::Completed,
            RunState::Ended(EndCause::NaturalEnd),
        ),
    ]);
    state.refresh_committed_events(&session.id).await.unwrap();
    assert_eq!(
        state.lifecycle_cursor(&session.id).unwrap(),
        lifecycle_cursor(4),
        "L3/E3/E4"
    );
    assert!(
        state
            .get_thread(&session.id, "internal-auxiliary-thread")
            .is_err(),
        "L3/E3"
    );
    let rendered = serde_json::to_string(
        &state
            .list_events(&session.id, None, None, false)
            .unwrap()
            .data,
    )
    .unwrap();
    assert!(rendered.contains("session.thread_status_idle"), "L3/E4");
    assert!(rendered.contains("session.status_idle"), "L3/E4");
    let terminal_cursor = lifecycle_cursor(4);
    let expected_usage_id = managed_multiagent_event_id(
        &session.id,
        &session.id,
        "aggregate-usage",
        ManagedMultiagentEventProvenance::LifecyclePrefix {
            cursor: terminal_cursor.0,
        },
    );
    let expected_idle_id = managed_multiagent_event_id(
        &session.id,
        &session.id,
        "aggregate-status-idle",
        ManagedMultiagentEventProvenance::LifecyclePrefix {
            cursor: terminal_cursor.0,
        },
    );
    let events = state
        .list_events(&session.id, None, None, false)
        .expect("L3 committed Session history")
        .data;
    assert!(
        events.iter().any(|event| event.id == expected_usage_id),
        "L3/E5 Usage uses the terminal cursor"
    );
    assert!(
        events.iter().any(|event| event.id == expected_idle_id),
        "L3/E5 Idle uses the terminal cursor"
    );
}

#[tokio::test]
async fn terminal_read_cannot_overtake_the_child_transcript_snapshot() {
    // Causes: the fixtures below establish `terminal read` with the concrete inputs, state,
    // dependencies, and failure triggers used by this case.
    // Constraints/invariants: committed Session, Run, and transcript facts are the only durable
    // truth; live, warm, and cold projections may not diverge or mint a second lifecycle.
    // Decision rule: evaluate every labeled cause partition in this test; each matching rule
    // selects only its stated effect and preserves the authority constraint.
    // Cause/effect graph: C1 a coordinated child is Running; C2 a refresh
    // takes the old child transcript snapshot; C3 the final assistant message
    // and Completed lifecycle commit immediately after that snapshot; C4 the
    // same public refresh retries after comparing the final child prefix; C5 recovery store cursors
    // count commits while lifecycle cursors use the independent event
    // sequence domain. Effects: E1 C2+C3 cannot emit idle or misclassify the
    // candidate as an ordinary message over the old transcript; E2 C4 emits
    // the terminal report as child-sent before idle exactly once, never as
    // `agent.message`; E3 C5 fences with the snapshot event cursor rather
    // than comparing incompatible numeric domains.
    // Decision table:
    // | Rule | C1 | C2 | C3 | C4 | C5 | Effect |
    // | S1 | T | T | T | F | T | discard mixed attempt |
    // | S2 | T | T | T | T | T | E1,E2,E3 |
    let runtime = RehydrateFake::default();
    runtime.delegate_ids.lock().push("researcher".into());
    let state = ManagedState::new(runtime.clone()).await;
    let session = state
        .create_session(
            serde_json::from_value(serde_json::json!({
                "agent":"coder", "environment_id":"env_default"
            }))
            .unwrap(),
            awaken_tenancy::DEFAULT_WORKSPACE_ID,
        )
        .await
        .unwrap();
    state.reconcile_session_realizations().await;
    let child_id = "thread-terminal-skew";
    let child_run = RunId("run-terminal-skew".into());
    let root_run = RunId("run-terminal-skew-root".into());
    runtime.lifecycle.lock().push(lifecycle(
        1,
        &session.id,
        &root_run,
        RunLifecycleEventKind::Running,
        RunState::Running,
    ));
    runtime.committed_by_thread.lock().insert(
        session.id.clone(),
        vec![
            Message::new(
                MessageId::assistant(&root_run, 0),
                Role::Assistant,
                vec![
                    ContentBlock::ToolUse {
                        id: "terminal-skew".into(),
                        name: SEND_MESSAGE.into(),
                        input: serde_json::json!({"agent_id":"researcher"}),
                    },
                    ContentBlock::ToolUse {
                        id: "terminal-skew-b".into(),
                        name: SEND_MESSAGE.into(),
                        input: serde_json::json!({"agent_id":"researcher"}),
                    },
                ],
            ),
            Message::new(
                MessageId::tool_result("terminal-skew"),
                Role::Tool,
                vec![
                    ContentBlock::ToolResult {
                        tool_use_id: "terminal-skew".into(),
                        content: vec![ContentBlock::text(
                            serde_json::json!({
                                "accepted": true,
                                "session_thread_id": child_id
                            })
                            .to_string(),
                        )],
                        is_error: false,
                    },
                    ContentBlock::ToolResult {
                        tool_use_id: "terminal-skew-b".into(),
                        content: vec![ContentBlock::text(
                            serde_json::json!({
                                "accepted": true,
                                "session_thread_id": "thread-terminal-skew-b"
                            })
                            .to_string(),
                        )],
                        is_error: false,
                    },
                ],
            ),
        ],
    );
    runtime
        .message_cursors_by_thread
        .lock()
        .insert(session.id.clone(), vec![1, 2]);
    runtime.coordinated.lock().push(CoordinatedThreadLink {
        session_id: SessionId::from(&session.id),
        thread_id: ThreadId(child_id.into()),
        target: CoordinatedThreadTarget::Agent {
            agent_id: "researcher".into(),
        },
        created_by_operation_id: ToolBatch::operation_id_for_step(&root_run, 0, "terminal-skew"),
        latest_run_id: Some(child_run.clone()),
    });
    runtime.coordinated.lock().push(CoordinatedThreadLink {
        session_id: SessionId::from(&session.id),
        thread_id: ThreadId("thread-terminal-skew-b".into()),
        target: CoordinatedThreadTarget::Agent {
            agent_id: "researcher".into(),
        },
        created_by_operation_id: ToolBatch::operation_id_for_step(&root_run, 0, "terminal-skew-b"),
        latest_run_id: Some(RunId("run-terminal-skew-b".into())),
    });
    runtime.lifecycle.lock().push(lifecycle(
        3,
        child_id,
        &child_run,
        RunLifecycleEventKind::Running,
        RunState::Running,
    ));
    state.refresh_committed_events(&session.id).await.unwrap();
    let issued_prefix = state
        .list_events(&session.id, None, None, false)
        .unwrap()
        .data
        .into_iter()
        .map(|event| event.id)
        .collect::<Vec<_>>();

    *runtime.child_commit_after_history_snapshot.lock() = Some((
        child_id.into(),
        vec![Message::text(
            MessageId::assistant(&child_run, 0),
            Role::Assistant,
            "final child answer",
        )],
        vec![
            lifecycle(
                8,
                child_id,
                &child_run,
                RunLifecycleEventKind::Completed,
                RunState::Ended(EndCause::NaturalEnd),
            ),
            lifecycle(
                9,
                "thread-terminal-skew-b",
                &RunId("run-terminal-skew-b".into()),
                RunLifecycleEventKind::Completed,
                RunState::Ended(EndCause::NaturalEnd),
            ),
        ],
    ));
    let reads_before = runtime
        .order
        .lock()
        .iter()
        .filter(|read| **read == "child_snapshot")
        .count();
    state.refresh_committed_events(&session.id).await.unwrap();
    let reads_after = runtime
        .order
        .lock()
        .iter()
        .filter(|read| **read == "child_snapshot")
        .count();
    assert!(
        reads_after >= reads_before + 8,
        "S1 mixed child prefix is discarded and retried"
    );
    assert_eq!(
        state
            .list_events(&session.id, None, None, false)
            .unwrap()
            .data
            .iter()
            .take(issued_prefix.len())
            .map(|event| event.id.clone())
            .collect::<Vec<_>>(),
        issued_prefix,
        "S1 issued prefix remains immutable"
    );
    assert_eq!(
        state
            .get_thread(&session.id, "thread-terminal-skew-b")
            .unwrap()
            .status,
        SessionThreadStatus::Idle,
        "S2 child B commit is published only with child A"
    );
    let child_events = state
        .list_thread_events(&session.id, child_id, None, None)
        .unwrap()
        .data;
    let report_position = child_events
        .iter()
        .position(|event| matches!(event.kind, OutboundKind::AgentThreadMessageSent { .. }))
        .expect("S2/E2 terminal report");
    let idle_position = child_events
        .iter()
        .position(|event| event.type_str() == "session.thread_status_idle")
        .expect("S2/E2 terminal idle");
    assert!(report_position < idle_position, "S2/E2");
    assert_eq!(
        child_events
            .iter()
            .filter(|event| matches!(event.kind, OutboundKind::AgentThreadMessageSent { .. }))
            .count(),
        1,
        "S2/E2 one report"
    );
    assert!(
        child_events
            .iter()
            .all(|event| !matches!(event.kind, OutboundKind::AgentMessage { .. })),
        "S2/E2 report is not duplicated as a message"
    );
    state.refresh_committed_events(&session.id).await.unwrap();
    assert_eq!(
        state
            .list_thread_events(&session.id, child_id, None, None)
            .unwrap()
            .data,
        child_events,
        "S2/E2 stable replay"
    );
    let warm_history = state
        .list_events(&session.id, None, None, false)
        .unwrap()
        .data;
    state
        .sessions
        .lock()
        .unwrap_or_else(|poisoned| panic!("{poisoned}"))
        .remove(&session.id);
    state.ensure_session(&session.id).await.unwrap();
    let cold_history = state
        .list_events(&session.id, None, None, false)
        .unwrap()
        .data;
    assert_eq!(cold_history, warm_history, "S2 warm/cold full order");
    for cursor in &issued_prefix {
        let position = warm_history
            .iter()
            .position(|event| &event.id == cursor)
            .expect("issued cursor remains in warm history");
        assert_eq!(
            state
                .list_events(&session.id, Some(cursor), None, false)
                .unwrap()
                .data,
            warm_history[position + 1..],
            "S2 cold suffix after {cursor}"
        );
    }
}

#[tokio::test]
async fn cold_historical_awaiting_never_fabricates_empty_requires_action() {
    // Causes: the fixtures below establish `cold historical awaiting never fabricates empty` with
    // the concrete inputs, state, dependencies, and failure triggers used by this case.
    // Constraints/invariants: committed Session, Run, and transcript facts are the only durable
    // truth; live, warm, and cold projections may not diverge or mint a second lifecycle.
    // Decision rule: evaluate every labeled cause partition in this test; each matching rule
    // selects only its stated effect and preserves the authority constraint.
    // Cause/effect graph: C1 a child committed Awaiting with an answerable
    // ticket; C2 that same Run later resumed/completed and consumed the
    // ticket; C3 Managed starts cold with the full lifecycle but only the
    // current recovery snapshot. Effects: E1 consume the durable lifecycle
    // through Completed; E2 project the current EndTurn idle; E3 omit the
    // unreconstructable historical Awaiting instead of publishing the false
    // `requires_action([])` state. Durable historical ticket correlation is
    // deliberately not replaced by a Managed side registry.
    //
    // | Rule | Historical await | Current ticket | Later terminal | Effect |
    // |---|---|---|---|---|
    // | H1 | yes | absent | Completed | E1,E2,E3 |
    let repo = Arc::new(ephemeral_session_repo().await);
    let runtime = RehydrateFake::default();
    runtime.delegate_ids.lock().push("researcher".into());
    let original = {
        let session_fixture_runtime = runtime.clone();
        let session_fixture_clock = awaken_time::system_clock();
        crate::state::test_support::managed_state_from_parts(
            std::sync::Arc::new(session_fixture_runtime),
            None,
            repo.clone(),
            awaken_protocol_managed_testkit::environment_fixture(session_fixture_clock.clone())
                .execution,
            session_fixture_clock,
            std::sync::Arc::new(awaken_ext_builtin_tools::WebToolConfigurationCompiler),
        )
    };
    let session = original
        .create_session(
            serde_json::from_value(serde_json::json!({
                "agent":"coder", "environment_id":"env_default"
            }))
            .unwrap(),
            awaken_tenancy::DEFAULT_WORKSPACE_ID,
        )
        .await
        .unwrap();
    original.reconcile_session_realizations().await;
    drop(original);

    let child_id = "thread-historical-await";
    let child_run = RunId("run-historical-await".into());
    runtime.install_agent_coordination_prefix(
        &session.id,
        RunId("root".into()),
        0,
        "historical-await",
        CoordinatedThreadLink {
            session_id: SessionId::from(&session.id),
            thread_id: ThreadId(child_id.into()),
            target: CoordinatedThreadTarget::Agent {
                agent_id: "researcher".into(),
            },
            created_by_operation_id: ToolBatch::operation_id_for_step(
                &RunId("root".into()),
                0,
                "historical-await",
            ),
            latest_run_id: Some(child_run.clone()),
        },
    );
    runtime.committed_by_thread.lock().insert(
        child_id.into(),
        vec![
            Message::new(
                MessageId("historical-await-tool".into()),
                Role::Assistant,
                vec![ContentBlock::tool_use(
                    "historical-call",
                    "client_lookup",
                    serde_json::json!({"query":"old"}),
                )],
            ),
            Message::new(
                MessageId("historical-await-result".into()),
                Role::Tool,
                vec![ContentBlock::ToolResult {
                    tool_use_id: "historical-call".into(),
                    content: vec![ContentBlock::text("resolved")],
                    is_error: false,
                }],
            ),
            Message::text(
                MessageId("historical-await-final".into()),
                Role::Assistant,
                "completed",
            ),
        ],
    );
    runtime.lifecycle.lock().extend([
        lifecycle(
            1,
            child_id,
            &child_run,
            RunLifecycleEventKind::Running,
            RunState::Running,
        ),
        lifecycle(
            2,
            child_id,
            &child_run,
            RunLifecycleEventKind::Awaiting,
            RunState::Awaiting,
        ),
        lifecycle(
            3,
            child_id,
            &child_run,
            RunLifecycleEventKind::Resumed,
            RunState::Running,
        ),
        lifecycle(
            4,
            child_id,
            &child_run,
            RunLifecycleEventKind::Completed,
            RunState::Ended(EndCause::NaturalEnd),
        ),
    ]);

    let restarted = {
        let session_fixture_runtime = runtime;
        let session_fixture_clock = awaken_time::system_clock();
        crate::state::test_support::managed_state_from_parts(
            std::sync::Arc::new(session_fixture_runtime),
            None,
            repo,
            awaken_protocol_managed_testkit::environment_fixture(session_fixture_clock.clone())
                .execution,
            session_fixture_clock,
            std::sync::Arc::new(awaken_ext_builtin_tools::WebToolConfigurationCompiler),
        )
    };
    restarted.ensure_session(&session.id).await.unwrap();
    assert_eq!(
        restarted.lifecycle_cursor(&session.id).unwrap(),
        lifecycle_cursor(4),
        "H1/E1"
    );
    let child_events = restarted
        .list_thread_events(&session.id, child_id, None, None)
        .unwrap()
        .data;
    let reasons = child_events
        .iter()
        .filter_map(|event| match &event.kind {
            OutboundKind::SessionThreadStatusIdle { stop_reason, .. } => Some(stop_reason),
            _ => None,
        })
        .collect::<Vec<_>>();
    assert_eq!(reasons, vec![&StopReason::EndTurn], "H1/E2-E3");
}

#[tokio::test]
async fn synthetic_pending_tool_uses_the_awaiting_commit_as_its_projection_anchor() {
    // Cause/effect graph: C1 a committed remote Awaiting lifecycle owns one
    // exact pending ticket; C2 its ToolUse transcript message has not committed;
    // C3 the projection is read warm and then rebuilt cold. Effects: E1 publish
    // one source-qualified answerable tool event; E2 order it at the Awaiting
    // commit before both requires_action idle edges; E3 warm/cold reads retain
    // the same public id without a missing-anchor failure or duplicate. The
    // lifecycle feed remains the sole commit-coordinate owner; no synthetic
    // cursor or parallel pending ledger is introduced.
    //
    // | Rule | Awaiting | ticket | transcript | cache | Effects |
    // |---|---|---|---|---|---|
    // | S1 | exact | exact | absent | warm | E1+E2 |
    // | S2 | exact | exact | absent | cold | E1+E2+E3 |
    // | S3 | exact | absent | absent | any | withhold (neighboring fence test) |
    let runtime = LifecycleRuntime::default();
    let state = ManagedState::new(runtime.clone())
        .await
        .with_config_source(Arc::new(FrozenToolFamilyProfiles::uniform(
            "coder",
            &[],
            FrozenTestToolFamily::Custom,
            "agent_input",
        )));
    let session = state
        .create_session(
            serde_json::from_value(serde_json::json!({
                "agent":"coder", "environment_id":"env_default"
            }))
            .unwrap(),
            awaken_tenancy::DEFAULT_WORKSPACE_ID,
        )
        .await
        .unwrap();
    state.reconcile_session_realizations().await;
    let run = RunId("run-synthetic-pending".into());
    let call_id = "remote-input-task";
    *runtime.pending.lock().unwrap() = Some(Pending {
        tool_use_id: call_id.into(),
        name: "agent_input".into(),
        input: serde_json::json!({"prompt":"which file?"}),
        client_executed: true,
    });
    runtime.lifecycle.lock().unwrap().extend([
        lifecycle(
            10,
            &session.id,
            &run,
            RunLifecycleEventKind::Running,
            RunState::Running,
        ),
        lifecycle(
            20,
            &session.id,
            &run,
            RunLifecycleEventKind::Awaiting,
            RunState::Awaiting,
        ),
    ]);

    state.refresh_committed_events(&session.id).await.unwrap();
    let warm = state
        .list_events(&session.id, None, None, false)
        .unwrap()
        .data;
    let tool_index = warm
        .iter()
        .position(|event| matches!(event.kind, OutboundKind::AgentCustomToolUse { .. }))
        .expect("S1/E1 synthetic answerable tool");
    let tool_id = warm[tool_index].id.clone();
    let identity = decode_managed_tool_event_id(&tool_id).expect("S1/E1 qualified identity");
    assert_eq!(identity.source_id, run.0, "S1/E1 durable Run source");
    let idle_indices = warm
        .iter()
        .enumerate()
        .filter_map(|(index, event)| {
            matches!(
                event.kind,
                OutboundKind::SessionStatusIdle { .. }
                    | OutboundKind::SessionThreadStatusIdle { .. }
            )
            .then_some(index)
        })
        .collect::<Vec<_>>();
    assert_eq!(idle_indices.len(), 2, "S1/E2 exact idle pair");
    assert!(
        idle_indices.iter().all(|index| tool_index < *index),
        "S1/E2"
    );

    state
        .sessions
        .lock()
        .unwrap_or_else(|poisoned| panic!("{poisoned}"))
        .remove(&session.id);
    state.refresh_committed_events(&session.id).await.unwrap();
    let cold = state
        .list_events(&session.id, None, None, false)
        .unwrap()
        .data;
    assert_eq!(
        cold.iter().filter(|event| event.id == tool_id).count(),
        1,
        "S2/E3 stable cold identity"
    );
}

#[tokio::test]
async fn closed_permission_wait_retains_aliased_call_on_warm_and_cold_reads() {
    // Causes: H1 ToolUse uses a public alias, AwaitTarget its internal name;
    // H2 cancellation/failure clears the live ticket before the first read;
    // H3 a sibling intent has no result or ticket. Effects: the historical ask
    // retains its source-qualified identity and alias, H3 stays invisible,
    // and repeated/cold reads agree without fabricating a tool result.
    // Decision table: alias={same,different} x terminal={cancelled,error};
    // Cross with observed={before close,after close}: all eight rules require
    // one Ask and the real terminal, zero fabricated ToolResults.
    for alias in ["bash", "Bash"] {
        for failed in [false, true] {
            for observed_before_close in [false, true] {
                let runtime = LifecycleRuntime::default();
                let repository = Arc::new(ephemeral_session_repo().await);
                let warm = {
                    let session_fixture_runtime = runtime.clone();
                    let session_fixture_clock = awaken_time::system_clock();
                    crate::state::test_support::managed_state_from_parts(
                        std::sync::Arc::new(session_fixture_runtime),
                        None,
                        repository.clone(),
                        awaken_protocol_managed_testkit::environment_fixture(
                            session_fixture_clock.clone(),
                        )
                        .execution,
                        session_fixture_clock,
                        std::sync::Arc::new(awaken_ext_builtin_tools::WebToolConfigurationCompiler),
                    )
                };
                let session = warm
                    .create_session(
                        serde_json::from_value(serde_json::json!({
                            "agent":"coder", "environment_id":"env_default"
                        }))
                        .unwrap(),
                        awaken_tenancy::DEFAULT_WORKSPACE_ID,
                    )
                    .await
                    .unwrap();
                warm.reconcile_session_realizations().await;
                let run = RunId("closed-permission".into());
                let input = serde_json::json!({"command":"echo approved"});
                runtime.replace_committed_messages(vec![(
                    1,
                    Message::new(
                        MessageId(format!("{}-assistant-0", run.0)),
                        Role::Assistant,
                        vec![
                            ContentBlock::tool_use("approved", alias, input.clone()),
                            ContentBlock::tool_use("unclassified", alias, input.clone()),
                        ],
                    ),
                )]);
                let target = awaken_agent_contract::agent::awaiting::AwaitTarget::ToolCall {
                    reason: awaken_agent_contract::agent::awaiting::ToolAwaitReason::Permission,
                    call_id: "approved".into(),
                    tool: awaken_agent_contract::agent::awaiting::PendingTool {
                        tool_id: "bash".into(),
                        arguments: input,
                    },
                    authority:
                        awaken_agent_contract::agent::awaiting::ToolCallAuthority::RuntimeToolBatch,
                };
                let reason = target.reason();
                let draft: awaken_agent_contract::audit::draft::Draft =
                    awaken_agent_contract::audit::run_event::RunEvent::RunStateChanged {
                        state: RunState::Awaiting,
                        await_reason: Some(reason),
                        await_target: Some(target),
                    }
                    .into();
                runtime.audit_events.lock().unwrap().push(
                    awaken_agent_contract::audit::record::Record {
                        sequence: lifecycle_cursor(2).0,
                        run_id: run.clone(),
                        kind: draft.kind,
                        payload: draft.payload,
                    },
                );
                let mut awaiting = lifecycle(
                    2,
                    &session.id,
                    &run,
                    RunLifecycleEventKind::Awaiting,
                    RunState::Awaiting,
                );
                awaiting.await_reason = Some(reason);
                let terminal = if failed {
                    EndCause::Error(awaken_agent_contract::agent::run::Failure::StateConflict)
                } else {
                    EndCause::Cancelled
                };
                runtime.lifecycle.lock().unwrap().extend([
                    lifecycle(
                        1,
                        &session.id,
                        &run,
                        RunLifecycleEventKind::Running,
                        RunState::Running,
                    ),
                    awaiting,
                    lifecycle(
                        3,
                        &session.id,
                        &run,
                        if failed {
                            RunLifecycleEventKind::Failed
                        } else {
                            RunLifecycleEventKind::Cancelled
                        },
                        RunState::Ended(terminal),
                    ),
                ]);
                if observed_before_close {
                    let terminal = runtime.lifecycle.lock().unwrap().pop().unwrap();
                    *runtime.pending.lock().unwrap() = Some(Pending {
                        tool_use_id: "approved".into(),
                        name: "bash".into(),
                        input: serde_json::json!({"command":"echo approved"}),
                        client_executed: false,
                    });
                    warm.refresh_committed_events(&session.id).await.unwrap();
                    *runtime.pending.lock().unwrap() = None;
                    runtime.lifecycle.lock().unwrap().push(terminal);
                }
                let cold = {
                    let session_fixture_runtime = runtime;
                    let session_fixture_clock = awaken_time::system_clock();
                    crate::state::test_support::managed_state_from_parts(
                        std::sync::Arc::new(session_fixture_runtime),
                        None,
                        repository,
                        awaken_protocol_managed_testkit::environment_fixture(
                            session_fixture_clock.clone(),
                        )
                        .execution,
                        session_fixture_clock,
                        std::sync::Arc::new(awaken_ext_builtin_tools::WebToolConfigurationCompiler),
                    )
                };
                let mut prior = None;
                for state in [&warm, &warm, &cold] {
                    state.refresh_committed_events(&session.id).await.unwrap();
                    let events = state
                        .list_events(&session.id, None, None, false)
                        .unwrap()
                        .data;
                    let calls = events
                        .iter()
                        .filter(|event| matches!(event.kind, OutboundKind::AgentToolUse { .. }))
                        .collect::<Vec<_>>();
                    assert_eq!(calls.len(), 1, "H1-H3 {alias}/{failed}");
                    assert!(
                        matches!(&calls[0].kind, OutboundKind::AgentToolUse { name, evaluated_permission: Some(EvaluatedPermission::Ask), .. } if name == alias)
                    );
                    assert!(events.iter().any(|event| matches!(&event.kind,
                    OutboundKind::SessionThreadStatusIdle { stop_reason: StopReason::RequiresAction { event_ids }, .. }
                    if event_ids == &vec![calls[0].id.clone()])));
                    assert!(
                        !events
                            .iter()
                            .any(|event| event.kind.type_str().ends_with("tool_result")),
                        "no invented execution result"
                    );
                    // This Runtime-only fixture does not install Session activity
                    // settlement receipts. Compare the tool and Run history owned
                    // by this change; aggregate interval conformance has its own
                    // committed-activity fixtures below.
                    let history = events
                        .iter()
                        .filter(|event| {
                            matches!(
                                event.kind,
                                OutboundKind::AgentToolUse { .. }
                                    | OutboundKind::SessionThreadStatusIdle { .. }
                                    | OutboundKind::SessionError { .. }
                            )
                        })
                        .collect::<Vec<_>>();
                    let wire = serde_json::to_value(history).unwrap();
                    if let Some(prior) = &prior {
                        assert_eq!(prior, &wire);
                    }
                    prior = Some(wire);
                }
            }
        }
    }
}

#[tokio::test]
async fn closed_remote_wait_projects_its_answerable_event_before_terminal_history() {
    // Cause C1: a remote-input Awaiting fact commits without a ToolUse message.
    // Cause C2: cancellation closes the same Run before Managed first observes
    // either lifecycle fact. Effect E1: cold projection reconstructs one
    // source-qualified `agent_input` before the historical RequiresAction idle;
    // E2: the later cancellation still closes the interval as EndTurn; E3 a
    // cache loss rebuilds the same complete order and identities.
    //
    // | Rule | Awaiting observed first | later terminal | ToolUse message | Effect |
    // |---|---|---|---|---|
    // | H1 | no | yes | no | E1+E2+E3 |
    // | H2 | yes | any | no | existing synthetic-pending test |
    let runtime = LifecycleRuntime::default();
    let state = ManagedState::new(runtime.clone())
        .await
        .with_config_source(Arc::new(FrozenToolFamilyProfiles::uniform(
            "coder",
            &[],
            FrozenTestToolFamily::Custom,
            "agent_input",
        )));
    let session = state
        .create_session(
            serde_json::from_value(serde_json::json!({
                "agent":"coder", "environment_id":"env_default"
            }))
            .unwrap(),
            awaken_tenancy::DEFAULT_WORKSPACE_ID,
        )
        .await
        .unwrap();
    state.reconcile_session_realizations().await;
    let run = RunId("run-closed-remote-wait".into());
    let target = awaken_agent_contract::agent::awaiting::AwaitTarget::RemoteInput {
        reason: awaken_agent_contract::agent::awaiting::RemoteInputReason::UserInput,
        call_id: "closed-remote-task".into(),
    };
    let draft: awaken_agent_contract::audit::draft::Draft =
        awaken_agent_contract::audit::run_event::RunEvent::RunStateChanged {
            state: RunState::Awaiting,
            await_reason: Some(target.reason()),
            await_target: Some(target),
        }
        .into();
    runtime
        .audit_events
        .lock()
        .unwrap()
        .push(awaken_agent_contract::audit::record::Record {
            sequence: lifecycle_cursor(2).0,
            run_id: run.clone(),
            kind: draft.kind,
            payload: draft.payload,
        });
    let mut awaiting = lifecycle(
        2,
        &session.id,
        &run,
        RunLifecycleEventKind::Awaiting,
        RunState::Awaiting,
    );
    awaiting.await_reason = Some(awaken_agent_contract::agent::awaiting::AwaitReason::UserInput);
    runtime.lifecycle.lock().unwrap().extend([
        lifecycle(
            1,
            &session.id,
            &run,
            RunLifecycleEventKind::Running,
            RunState::Running,
        ),
        awaiting,
        lifecycle(
            3,
            &session.id,
            &run,
            RunLifecycleEventKind::Cancelled,
            RunState::Ended(EndCause::Cancelled),
        ),
    ]);

    state.refresh_committed_events(&session.id).await.unwrap();
    let events = state
        .list_events(&session.id, None, None, false)
        .unwrap()
        .data;
    let tool_position = events
        .iter()
        .position(|event| {
            matches!(
                &event.kind,
                OutboundKind::AgentCustomToolUse { name, .. } if name == "agent_input"
            )
        })
        .expect("H1/E1 historical answerable event");
    let tool_id = events[tool_position].id.clone();
    let awaiting_position = events
        .iter()
        .position(|event| {
            matches!(
                &event.kind,
                OutboundKind::SessionThreadStatusIdle {
                    stop_reason: StopReason::RequiresAction { event_ids },
                    ..
                } if event_ids == std::slice::from_ref(&tool_id)
            )
        })
        .expect("H1/E1 historical Awaiting refers to the qualified event");
    let terminal_position = events
        .iter()
        .position(|event| {
            matches!(
                event.kind,
                OutboundKind::SessionThreadStatusIdle {
                    stop_reason: StopReason::EndTurn,
                    ..
                }
            )
        })
        .expect("H1/E2 terminal interval closes");
    assert!(
        tool_position < awaiting_position && awaiting_position < terminal_position,
        "H1/E1-E2 causal order"
    );

    state
        .sessions
        .lock()
        .unwrap_or_else(|poisoned| panic!("{poisoned}"))
        .remove(&session.id);
    state.refresh_committed_events(&session.id).await.unwrap();
    assert_eq!(
        state
            .list_events(&session.id, None, None, false)
            .unwrap()
            .data,
        events,
        "H1/E3 cold rebuild"
    );
}

#[tokio::test]
async fn committed_lifecycle_closes_cross_protocol_managed_projection_once() {
    // Causes: the fixtures below establish `committed lifecycle` with the concrete inputs, state,
    // dependencies, and failure triggers used by this case.
    // Constraints/invariants: committed Session, Run, and transcript facts are the only durable
    // truth; live, warm, and cold projections may not diverge or mint a second lifecycle.
    // Decision rule: evaluate every labeled cause partition in this test; each matching rule
    // selects only its stated effect and preserves the authority constraint.
    // Cause/effect graph: C0 the frozen root Agent declares
    // `design_submit_artifact` as a custom client tool; C1 the Session cache
    // is warm; C2 a Run is committed through another protocol; C3 latest
    // lifecycle is Running; C4 latest lifecycle is Awaiting with its exact
    // pending ticket; C5 latest lifecycle is Ended; C6 the same read refresh
    // repeats; C7 a cold Awaiting transition is visible before its exact
    // ticket and the ticket later catches up; C8 the same Run resumes and
    // reaches a second Awaiting terminal. Effects: E1 Running alone
    // fabricates no terminal; E2 Awaiting appends one
    // running→requires_action bracket with the public call id; E3 Ended
    // appends one running→idle bracket; E4 repeated reads duplicate neither
    // messages nor terminals; E5 the lifecycle cursor fences projection;
    // E6 cold recovery freezes transcript and lifecycle until the ticket
    // classifies the call; E7 each reused-Run terminal occurrence has one
    // bracket; E8 C0 keeps every answerable call in the custom family.
    // Decision table:
    // | Rule | Cache | Latest | Repeat | Reused Run | Effect |
    // |---|---|---|---|---|---|
    // | R1 | warm | Running | no | no | E1,E5 |
    // | R2 | warm | Awaiting+ticket | yes | no | E2,E4,E5,E8 |
    // | R3 | warm | Ended | yes | no | E3,E4,E5 |
    // | R4 | warm | Awaiting+ticket | yes | yes | E2,E4,E5,E7,E8 |
    // | R5 | cold | Awaiting-ticket | no | no | E5,E6 |
    // | R6 | cold | Awaiting+ticket | yes | no | E2,E4,E5,E6,E8 |
    let runtime = LifecycleRuntime::default();
    let state = ManagedState::new(runtime.clone())
        .await
        .with_config_source(Arc::new(FrozenToolFamilyProfiles::uniform(
            "coder",
            &[],
            FrozenTestToolFamily::Custom,
            "design_submit_artifact",
        )));
    let request = serde_json::from_value(serde_json::json!({
        "agent":"coder", "environment_id":"env_default"
    }))
    .unwrap();
    let session = state
        .create_session(request, awaken_tenancy::DEFAULT_WORKSPACE_ID)
        .await
        .unwrap();
    state.reconcile_session_realizations().await;
    let thread = session.id;
    let first = Message::text(MessageId("cross-user".into()), Role::User, "build");
    runtime.push_committed_message(10, first);

    let run = RunId("run-cross-1".into());
    runtime.lifecycle.lock().unwrap().push(lifecycle(
        10,
        &thread,
        &run,
        RunLifecycleEventKind::Running,
        RunState::Running,
    ));
    state.refresh_committed_events(&thread).await.unwrap();
    assert_eq!(
        state.get_session(&thread).unwrap().status,
        SessionStatus::Idle,
        "R1"
    );
    let rendered =
        serde_json::to_string(&state.list_events(&thread, None, None, false).unwrap().data)
            .unwrap();
    assert!(!rendered.contains("session.status_idle"), "R1");

    let call_id = "call-cross-submit";
    runtime.push_committed_message(
        20,
        Message::new(
            MessageId("cross-tool".into()),
            Role::Assistant,
            vec![ContentBlock::tool_use(
                call_id,
                "design_submit_artifact",
                serde_json::json!({"manifest_path":"artifact-manifest.json"}),
            )],
        ),
    );
    *runtime.pending.lock().unwrap() = Some(Pending {
        tool_use_id: call_id.into(),
        name: "design_submit_artifact".into(),
        input: serde_json::json!({"manifest_path":"artifact-manifest.json"}),
        client_executed: true,
    });
    runtime.lifecycle.lock().unwrap().push(lifecycle(
        20,
        &thread,
        &run,
        RunLifecycleEventKind::Awaiting,
        RunState::Awaiting,
    ));
    state.refresh_committed_events(&thread).await.unwrap();
    state.refresh_committed_events(&thread).await.unwrap();
    let rendered =
        serde_json::to_string(&state.list_events(&thread, None, None, false).unwrap().data)
            .unwrap();
    assert_eq!(
        rendered.matches(call_id).count(),
        3,
        "R2: the custom_tool_use, primary Thread requires_action, and aggregate Session requires_action each carry the same public identity exactly once"
    );
    assert_eq!(rendered.matches("session.status_idle").count(), 1, "R2/E4");

    let second_run = RunId("run-cross-2".into());
    *runtime.pending.lock().unwrap() = None;
    runtime.lifecycle.lock().unwrap().extend([
        lifecycle(
            30,
            &thread,
            &second_run,
            RunLifecycleEventKind::Running,
            RunState::Running,
        ),
        lifecycle(
            40,
            &thread,
            &second_run,
            RunLifecycleEventKind::Completed,
            RunState::Ended(EndCause::NaturalEnd),
        ),
    ]);
    runtime.push_committed_message(
        40,
        Message::text(MessageId("cross-final".into()), Role::Assistant, "done"),
    );
    state.refresh_committed_events(&thread).await.unwrap();
    state.refresh_committed_events(&thread).await.unwrap();
    let rendered =
        serde_json::to_string(&state.list_events(&thread, None, None, false).unwrap().data)
            .unwrap();
    assert_eq!(rendered.matches("session.status_idle").count(), 2, "R3/E4");
    assert_eq!(rendered.matches("done").count(), 1, "R3/E4");

    let local_run = RunId("run-local-3".into());
    let local_message = Message::text(
        MessageId("local-final".into()),
        Role::Assistant,
        "local done",
    );
    runtime.lifecycle.lock().unwrap().extend([
        lifecycle(
            50,
            &thread,
            &local_run,
            RunLifecycleEventKind::Running,
            RunState::Running,
        ),
        lifecycle(
            60,
            &thread,
            &local_run,
            RunLifecycleEventKind::Completed,
            RunState::Ended(EndCause::NaturalEnd),
        ),
    ]);
    runtime.push_committed_message(60, local_message);
    state.refresh_committed_events(&thread).await.unwrap();
    state.refresh_committed_events(&thread).await.unwrap();
    let rendered =
        serde_json::to_string(&state.list_events(&thread, None, None, false).unwrap().data)
            .unwrap();
    assert_eq!(rendered.matches("session.status_idle").count(), 3, "R3/E4");
    assert_eq!(rendered.matches("local done").count(), 1, "R3/E4");

    let resumed_call_id = "call-local-resumed";
    let resumed_message = Message::new(
        MessageId("local-resumed-tool".into()),
        Role::Assistant,
        vec![ContentBlock::tool_use(
            resumed_call_id,
            "design_submit_artifact",
            serde_json::json!({"manifest_path":"artifact-manifest.json"}),
        )],
    );
    let resumed_pending = Pending {
        tool_use_id: resumed_call_id.into(),
        name: "design_submit_artifact".into(),
        input: serde_json::json!({"manifest_path":"artifact-manifest.json"}),
        client_executed: true,
    };
    // R4/C8 legacy-history partition: a later opening is consumed while the durable
    // aggregate is still Idle, then the terminal/ticket prefix catches up in a
    // later refresh. The terminal projector must recover the opening from the
    // complete accepted lifecycle prefix; the process-local cursor may not make
    // the second aggregate Running edge unconstructable.
    *runtime.pending.lock().unwrap() = None;
    runtime.lifecycle.lock().unwrap().push(lifecycle(
        70,
        &thread,
        &local_run,
        RunLifecycleEventKind::Running,
        RunState::Running,
    ));
    state.refresh_committed_events(&thread).await.unwrap();
    *runtime.pending.lock().unwrap() = Some(resumed_pending);
    runtime.push_committed_message(80, resumed_message);
    runtime.lifecycle.lock().unwrap().push(lifecycle(
        80,
        &thread,
        &local_run,
        RunLifecycleEventKind::Awaiting,
        RunState::Awaiting,
    ));
    state.refresh_committed_events(&thread).await.unwrap();
    state.refresh_committed_events(&thread).await.unwrap();
    let rendered =
        serde_json::to_string(&state.list_events(&thread, None, None, false).unwrap().data)
            .unwrap();
    assert_eq!(rendered.matches("session.status_idle").count(), 4, "R4/E7");
    assert_eq!(
        rendered.matches("session.status_running").count(),
        4,
        "R4/E7 every terminal bracket retains its exact opening across split refreshes"
    );
    assert_eq!(
        rendered.matches(resumed_call_id).count(),
        3,
        "R4/E2/E4: the custom_tool_use, primary Thread requires_action, and aggregate Session requires_action each carry the same public identity exactly once"
    );

    let cold_run = RunId("run-cold-4".into());
    let cold_call_id = "call-cold-submit";
    // A cold reader sees a longer committed prefix. Replacing older Messages
    // used to retract a published Message-qualified tool from durable truth.
    runtime.push_committed_message(
        100,
        Message::new(
            MessageId("cold-tool".into()),
            Role::Assistant,
            vec![ContentBlock::tool_use(
                cold_call_id,
                "design_submit_artifact",
                serde_json::json!({"manifest_path":"artifact-manifest.json"}),
            )],
        ),
    );
    let cold_pending = Pending {
        tool_use_id: cold_call_id.into(),
        name: "design_submit_artifact".into(),
        input: serde_json::json!({"manifest_path":"artifact-manifest.json"}),
        client_executed: true,
    };
    *runtime.pending.lock().unwrap() = None;
    runtime.lifecycle.lock().unwrap().extend([
        lifecycle(
            90,
            &thread,
            &cold_run,
            RunLifecycleEventKind::Running,
            RunState::Running,
        ),
        lifecycle(
            100,
            &thread,
            &cold_run,
            RunLifecycleEventKind::Awaiting,
            RunState::Awaiting,
        ),
    ]);
    state
        .sessions
        .lock()
        .unwrap_or_else(|poisoned| panic!("{poisoned}"))
        .remove(&thread);
    // A real atomic prefix includes the current Run record. Awaiting without
    // its answerable ticket is a recovery-required failure, not a valid partial
    // snapshot with its Run metadata omitted by a separate fixture feed.
    let error = state.refresh_committed_events(&thread).await.unwrap_err();
    assert!(
        error
            .to_string()
            .contains("Awaiting Run without its answerable ticket"),
        "R5/E6"
    );
    let before_ticket =
        serde_json::to_string(&state.list_events(&thread, None, None, false).unwrap().data)
            .unwrap();
    assert!(
        !before_ticket.contains(cold_call_id),
        "R5/E6 cold base record cannot consume the transcript first"
    );
    *runtime.pending.lock().unwrap() = Some(cold_pending);
    state.refresh_committed_events(&thread).await.unwrap();
    state.refresh_committed_events(&thread).await.unwrap();
    let rendered =
        serde_json::to_string(&state.list_events(&thread, None, None, false).unwrap().data)
            .unwrap();
    // Timeline class B/D: the cold rebuild keeps every earlier answerable
    // call (the first cross-protocol submit, the resumed local submit and
    // this cold submit), because each pause's target is in the audit of its
    // own Awaiting commit. The count used to be 1: the earlier calls were
    // classified only from live tickets that had since been consumed, so a
    // restarted replica retracted what a warm one had published.
    assert_eq!(
        rendered.matches("agent.custom_tool_use").count(),
        3,
        "R6/E6"
    );
    assert!(!rendered.contains("\"type\":\"agent.tool_use\""), "R6/E6");
    assert_eq!(
        rendered.matches(cold_call_id).count(),
        3,
        "R6/E2/E4: the custom_tool_use, primary Thread requires_action, and aggregate Session requires_action each carry the same public identity exactly once"
    );
}

#[tokio::test]
async fn committed_tool_occurrences_project_only_after_exact_disposition_evidence() {
    // Cause/effect graph: C1 a root Running snapshot exposes an Assistant
    // Message with stable text and two built-in ToolUse occurrences before any
    // result/ticket; C2 the first occurrence later owns the exact Awaiting
    // ResumeTicket while its sibling remains unclassified; C3 a cold projector
    // reads that same C2 prefix; C4 the first result and a resumed Awaiting ticket
    // for the sibling catch up; C5 a separate first read sees one ToolUse with
    // its matching ToolResult and Completed lifecycle together. Effects: E1 C1
    // emits stable non-tool content once but neither a tool nor terminal; E2 C2
    // emits exactly one ask event and both requires_action boundaries name its
    // exact source-qualified id without consuming the source Message; E3 C3
    // rebuilds the same public id and classification; E4 C4 emits only the
    // missing sibling ask plus the first result, never duplicate text/tool, then
    // consumes the now-classified source Message; E5 C5 emits one allow/result
    // pair and EndTurn, proving completed work cannot remain frozen.
    // The sibling's own Awaiting cursor, rather than the earlier first call's
    // Message/Awaiting cursor, places it after the already listable idle fact.
    // O6 repeats O2/O4 with the real committed AwaitTarget audit prefix.
    // Historical first-call evidence must not override the current sibling
    // ticket: both calls must remain Ask, including a cold read at O4.
    // K1 ResumeTicket and ToolResult are the only disposition authorities; K2
    // the append-only Event log is the partial-projection idempotency ledger; K3
    // root and child call the same occurrence classifier and existing encoder.
    //
    // | Rule | First result | First ticket | Sibling ticket | First read | Effect |
    // |---|---|---|---|---|---|
    // | O1 | no | no | no | warm | E1 |
    // | O2 | no | exact | no | warm | E2 |
    // | O3 | no | exact | no | cold | E3 |
    // | O4 | yes | consumed | exact | warm replay | E4 |
    // | O5 | yes | no | absent | cold/full | E5 |
    let repo = Arc::new(ephemeral_session_repo().await);
    let runtime = LifecycleRuntime::default();
    let profiles = Arc::new(FrozenToolFamilyProfiles::uniform(
        "coder",
        &[],
        FrozenTestToolFamily::AgentAlwaysAsk,
        "write",
    ));
    let state = {
        let session_fixture_runtime = runtime.clone();
        let session_fixture_clock = awaken_time::system_clock();
        crate::state::test_support::managed_state_from_parts(
            std::sync::Arc::new(session_fixture_runtime),
            None,
            repo.clone(),
            awaken_protocol_managed_testkit::environment_fixture(session_fixture_clock.clone())
                .execution,
            session_fixture_clock,
            std::sync::Arc::new(awaken_ext_builtin_tools::WebToolConfigurationCompiler),
        )
    }
    .with_config_source(profiles.clone());
    let session = state
        .create_session(
            serde_json::from_value(serde_json::json!({
                "agent":"coder", "environment_id":"env_default"
            }))
            .unwrap(),
            awaken_tenancy::DEFAULT_WORKSPACE_ID,
        )
        .await
        .unwrap();
    state.reconcile_session_realizations().await;
    let run = RunId("run-occurrence-evidence".into());
    let first_call = "call-occurrence-first";
    let sibling_call = "call-occurrence-sibling";
    let tool_message = Message::new(
        MessageId::assistant(&run, 0),
        Role::Assistant,
        vec![
            ContentBlock::text("two writes need evidence"),
            ContentBlock::tool_use(first_call, "write", serde_json::json!({"path":"first.txt"})),
            ContentBlock::tool_use(
                sibling_call,
                "write",
                serde_json::json!({"path":"second.txt"}),
            ),
        ],
    );
    runtime.replace_committed_messages(vec![(1, tool_message.clone())]);
    runtime.lifecycle.lock().unwrap().push(lifecycle(
        1,
        &session.id,
        &run,
        RunLifecycleEventKind::Running,
        RunState::Running,
    ));

    state.refresh_committed_events(&session.id).await.unwrap();
    state.refresh_committed_events(&session.id).await.unwrap();
    let message_first = state
        .list_events(&session.id, None, None, false)
        .unwrap()
        .data;
    assert_eq!(
        message_first
            .iter()
            .filter(|event| event.type_str() == "agent.message")
            .count(),
        1,
        "O1/E1 stable non-tool content"
    );
    assert!(
        message_first.iter().all(|event| {
            !matches!(
                event.type_str(),
                "agent.tool_use" | "session.thread_status_idle" | "session.status_idle"
            )
        }),
        "O1/E1 no inferred tool disposition or terminal"
    );
    assert!(
        !state
            .sessions
            .lock()
            .unwrap_or_else(|poisoned| panic!("{poisoned}"))[&session.id]
            .message_was_projected(&session.id, &tool_message.id.0),
        "O1/E1 source remains revisitable"
    );

    *runtime.pending.lock().unwrap() = Some(Pending {
        tool_use_id: first_call.into(),
        name: "write".into(),
        input: serde_json::json!({"path":"first.txt"}),
        client_executed: false,
    });
    runtime
        .audit_events
        .lock()
        .unwrap()
        .push(awaken_agent_contract::audit::record::Record {
            sequence: lifecycle_cursor(2).0,
            run_id: run.clone(),
            kind: awaken_agent_contract::audit::kind::Kind::RunStateChanged,
            payload: serde_json::json!({
                "state": RunState::Awaiting,
                "await_target": awaken_agent_contract::agent::awaiting::AwaitTarget::ToolCall {
                    authority: awaken_agent_contract::agent::awaiting::ToolCallAuthority::RuntimeToolBatch,
                    reason: awaken_agent_contract::agent::awaiting::ToolAwaitReason::Permission,
                    call_id: first_call.into(),
                    tool: awaken_agent_contract::agent::awaiting::PendingTool {
                        tool_id: "write".into(), arguments: serde_json::json!({"path":"first.txt"}),
                    },
                },
            }),
        });
    runtime.lifecycle.lock().unwrap().push(lifecycle(
        2,
        &session.id,
        &run,
        RunLifecycleEventKind::Awaiting,
        RunState::Awaiting,
    ));
    state.refresh_committed_events(&session.id).await.unwrap();
    state.refresh_committed_events(&session.id).await.unwrap();
    let awaiting = state
        .list_events(&session.id, None, None, false)
        .unwrap()
        .data;
    let asks = awaiting
        .iter()
        .filter(|event| {
            matches!(
                event.kind,
                OutboundKind::AgentToolUse {
                    evaluated_permission: Some(EvaluatedPermission::Ask),
                    ..
                }
            )
        })
        .collect::<Vec<_>>();
    assert_eq!(asks.len(), 1, "O2/E2 only ready occurrence");
    let first_public_id = asks[0].id.clone();
    assert_eq!(
        decode_managed_tool_event_id(&first_public_id)
            .expect("O2/E2 source-qualified id")
            .call_id,
        first_call,
        "O2/E2"
    );
    let requires_action_ids = awaiting
        .iter()
        .filter_map(|event| match &event.kind {
            OutboundKind::SessionThreadStatusIdle {
                stop_reason: StopReason::RequiresAction { event_ids },
                ..
            }
            | OutboundKind::SessionStatusIdle {
                stop_reason: StopReason::RequiresAction { event_ids },
                ..
            } => Some(event_ids.as_slice()),
            _ => None,
        })
        .collect::<Vec<_>>();
    assert_eq!(
        requires_action_ids,
        vec![
            &[first_public_id.clone()][..],
            &[first_public_id.clone()][..]
        ],
        "O2/E2 Thread and aggregate reference the exact answerable Event"
    );
    assert!(
        !state
            .sessions
            .lock()
            .unwrap_or_else(|poisoned| panic!("{poisoned}"))[&session.id]
            .message_was_projected(&session.id, &tool_message.id.0),
        "O2/E2 unresolved sibling retains the source Message"
    );

    let cold = {
        let session_fixture_runtime = runtime.clone();
        let session_fixture_clock = awaken_time::system_clock();
        crate::state::test_support::managed_state_from_parts(
            std::sync::Arc::new(session_fixture_runtime),
            None,
            repo.clone(),
            awaken_protocol_managed_testkit::environment_fixture(session_fixture_clock.clone())
                .execution,
            session_fixture_clock,
            std::sync::Arc::new(awaken_ext_builtin_tools::WebToolConfigurationCompiler),
        )
    }
    .with_config_source(profiles.clone());
    cold.ensure_session(&session.id).await.unwrap();
    let cold_asks = cold
        .list_events(&session.id, None, None, false)
        .unwrap()
        .data
        .into_iter()
        .filter(|event| {
            matches!(
                event.kind,
                OutboundKind::AgentToolUse {
                    evaluated_permission: Some(EvaluatedPermission::Ask),
                    ..
                }
            )
        })
        .collect::<Vec<_>>();
    assert_eq!(cold_asks.len(), 1, "O3/E3");
    assert_eq!(cold_asks[0].id, first_public_id, "O3/E3 stable id");

    runtime.replace_committed_messages(vec![
        (1, tool_message.clone()),
        (
            3,
            Message::new(
                MessageId("occurrence-first-result".into()),
                Role::Tool,
                vec![ContentBlock::tool_result(
                    first_call,
                    vec![ContentBlock::text("first complete")],
                )],
            ),
        ),
    ]);
    *runtime.pending.lock().unwrap() = Some(Pending {
        tool_use_id: sibling_call.into(),
        name: "write".into(),
        input: serde_json::json!({"path":"second.txt"}),
        client_executed: false,
    });
    runtime.audit_events.lock().unwrap().push(awaken_agent_contract::audit::record::Record {
        sequence: lifecycle_cursor(4).0,
        run_id: run.clone(),
        kind: awaken_agent_contract::audit::kind::Kind::RunStateChanged,
        payload: serde_json::json!({
            "state": RunState::Awaiting,
            "await_target": awaken_agent_contract::agent::awaiting::AwaitTarget::ToolCall {
                authority: awaken_agent_contract::agent::awaiting::ToolCallAuthority::RuntimeToolBatch,
                reason: awaken_agent_contract::agent::awaiting::ToolAwaitReason::Permission,
                call_id: sibling_call.into(),
                tool: awaken_agent_contract::agent::awaiting::PendingTool {
                    tool_id: "write".into(), arguments: serde_json::json!({"path":"second.txt"}),
                },
            },
        }),
    });
    runtime.lifecycle.lock().unwrap().extend([
        lifecycle(
            3,
            &session.id,
            &run,
            RunLifecycleEventKind::Resumed,
            RunState::Running,
        ),
        lifecycle(
            4,
            &session.id,
            &run,
            RunLifecycleEventKind::Awaiting,
            RunState::Awaiting,
        ),
    ]);
    state.refresh_committed_events(&session.id).await.unwrap();
    state.refresh_committed_events(&session.id).await.unwrap();
    let caught_up = state
        .list_events(&session.id, None, None, false)
        .unwrap()
        .data;
    let tool_events = caught_up
        .iter()
        .filter(|event| event.type_str() == "agent.tool_use")
        .collect::<Vec<_>>();
    assert_eq!(tool_events.len(), 2, "O4/E4 exact two occurrences");
    assert!(
        tool_events.iter().all(|event| matches!(
            event.kind,
            OutboundKind::AgentToolUse {
                evaluated_permission: Some(EvaluatedPermission::Ask),
                ..
            }
        )),
        "O6 current sibling ticket must not be masked by historical first-call evidence"
    );
    assert_eq!(
        caught_up
            .iter()
            .filter(|event| event.type_str() == "agent.message")
            .count(),
        1,
        "O4/E4 non-tool content remains exact-once"
    );
    assert_eq!(
        caught_up
            .iter()
            .filter(|event| event.type_str() == "agent.tool_result")
            .count(),
        1,
        "O4/E4 first result exact-once"
    );
    assert!(
        state
            .sessions
            .lock()
            .unwrap_or_else(|poisoned| panic!("{poisoned}"))[&session.id]
            .message_was_projected(&session.id, &tool_message.id.0),
        "O4/E4 fully classified source advances exactly once"
    );

    let cold_sibling = {
        let session_fixture_runtime = runtime.clone();
        let session_fixture_clock = awaken_time::system_clock();
        crate::state::test_support::managed_state_from_parts(
            std::sync::Arc::new(session_fixture_runtime),
            None,
            repo,
            awaken_protocol_managed_testkit::environment_fixture(session_fixture_clock.clone())
                .execution,
            session_fixture_clock,
            std::sync::Arc::new(awaken_ext_builtin_tools::WebToolConfigurationCompiler),
        )
    }
    .with_config_source(profiles.clone());
    cold_sibling.ensure_session(&session.id).await.unwrap();
    let cold_events = cold_sibling
        .list_events(&session.id, None, None, false)
        .unwrap()
        .data;
    assert_eq!(
        cold_events
            .iter()
            .filter(|event| matches!(
                event.kind,
                OutboundKind::AgentToolUse {
                    evaluated_permission: Some(EvaluatedPermission::Ask),
                    ..
                }
            ))
            .map(|event| &event.id)
            .collect::<std::collections::HashSet<_>>(),
        tool_events.iter().map(|event| &event.id).collect(),
        "O6 cold catch-up retains both original asks and exact identities"
    );

    let completed_runtime = LifecycleRuntime::default();
    let completed = ManagedState::new(completed_runtime.clone())
        .await
        .with_config_source(profiles);
    let completed_session = completed
        .create_session(
            serde_json::from_value(serde_json::json!({
                "agent":"coder", "environment_id":"env_default"
            }))
            .unwrap(),
            awaken_tenancy::DEFAULT_WORKSPACE_ID,
        )
        .await
        .unwrap();
    completed.reconcile_session_realizations().await;
    let completed_run = RunId("run-occurrence-completed".into());
    let completed_call = "call-occurrence-completed";
    completed_runtime.replace_committed_messages(vec![
        (
            2,
            Message::new(
                MessageId::assistant(&completed_run, 0),
                Role::Assistant,
                vec![ContentBlock::tool_use(
                    completed_call,
                    "write",
                    serde_json::json!({"path":"done.txt"}),
                )],
            ),
        ),
        (
            2,
            Message::new(
                MessageId("occurrence-completed-result".into()),
                Role::Tool,
                vec![ContentBlock::tool_result(
                    completed_call,
                    vec![ContentBlock::text("done")],
                )],
            ),
        ),
    ]);
    completed_runtime.lifecycle.lock().unwrap().extend([
        lifecycle(
            1,
            &completed_session.id,
            &completed_run,
            RunLifecycleEventKind::Running,
            RunState::Running,
        ),
        lifecycle(
            2,
            &completed_session.id,
            &completed_run,
            RunLifecycleEventKind::Completed,
            RunState::Ended(EndCause::NaturalEnd),
        ),
    ]);
    completed
        .refresh_committed_events(&completed_session.id)
        .await
        .unwrap();
    completed
        .refresh_committed_events(&completed_session.id)
        .await
        .unwrap();
    let completed_events = completed
        .list_events(&completed_session.id, None, None, false)
        .unwrap()
        .data;
    // O5/E5 asserts the occurrence, not a permission the transcript cannot
    // establish: once the disposition resolves, the call projects exactly once
    // and is no longer awaiting a decision. Whether it was permitted comes from
    // the recorded gate decision, which this fixture does not commit.
    assert_eq!(
        completed_events
            .iter()
            .filter(|event| matches!(
                event.kind,
                OutboundKind::AgentToolUse {
                    evaluated_permission: None,
                    ..
                }
            ))
            .count(),
        1,
        "O5/E5 resolved call projects once, no longer awaiting"
    );
    assert!(
        !completed_events.iter().any(|event| matches!(
            event.kind,
            OutboundKind::AgentToolUse {
                evaluated_permission: Some(EvaluatedPermission::Ask),
                ..
            }
        )),
        "O5/E5 a resolved call is not reported as awaiting a decision"
    );
    assert_eq!(
        completed_events
            .iter()
            .filter(|event| event.type_str() == "agent.tool_result")
            .count(),
        1,
        "O5/E5 matching result once"
    );
    assert!(
        completed_events.iter().any(|event| matches!(
            &event.kind,
            OutboundKind::SessionStatusIdle {
                stop_reason: StopReason::EndTurn,
                ..
            }
        )),
        "O5/E5 completed path reaches EndTurn"
    );
}

#[tokio::test]
async fn model_request_spans_are_paired_and_keep_required_zero_usage_on_error() {
    // Causes: the fixtures below establish `model request spans` with the concrete inputs, state,
    // dependencies, and failure triggers used by this case.
    // Constraints/invariants: committed Session, Run, and transcript facts are the only durable
    // truth; live, warm, and cold projections may not diverge or mint a second lifecycle.
    // Decision rule: evaluate every labeled cause partition in this test; each matching rule
    // selects only its stated effect and preserves the authority constraint.
    use awaken_agent_contract::agent::run::Record as RunRecord;
    use awaken_agent_contract::audit::kind::Kind as AuditKind;
    use awaken_agent_contract::audit::model_request::{ModelRequestObservation, TokenUsage};
    use awaken_agent_contract::audit::record::Record as AuditRecord;
    use awaken_agent_contract::thread::read::recovery::RunRecoverySnapshot;
    use awaken_runtime_contract::compaction::RunCompactionMarker;

    let state = ManagedState::new(LifecycleRuntime::default()).await;
    let session = state
        .create_session(
            serde_json::from_value(serde_json::json!({
                "agent": "coder",
                "environment_id": "env_default"
            }))
            .unwrap(),
            awaken_tenancy::DEFAULT_WORKSPACE_ID,
        )
        .await
        .unwrap();
    state.reconcile_session_realizations().await;
    // Cause/effect graph: C1 one successful committed model observation has
    // usage; C2 one failed observation has no usage; C3 the same recovery
    // prefix records compaction for this exact Run; C4 warm replay supplies
    // the identical prefix; C5 the same facts belong to a child Thread.
    // Effects: E1 each observation yields one stable
    // start/end pair; E2 all required zero-valued usage fields remain; E3
    // compaction is emitted once before spans; E4 replay adds nothing; E5
    // child facts appear only on that child stream.
    // Decision rules: R1=C1=>E1; R2=C2=>E1+E2;
    // R3=C3=>E3; R4=C1+C2+C3+C4=>E4; R5=C5=>E5.
    let run_id = RunId("run-model-observations".into());
    let thread_id = ThreadId(session.id.clone());
    let observations = [
        ModelRequestObservation {
            is_error: false,
            usage: TokenUsage {
                prompt_tokens: 11,
                completion_tokens: 7,
                cache_read_tokens: 3,
                cache_creation_tokens: 2,
            },
            retry_count: 0,
        },
        ModelRequestObservation {
            is_error: true,
            usage: TokenUsage::default(),
            retry_count: 1,
        },
    ];
    let snapshot = RunRecoverySnapshot {
        commit_timestamps: Default::default(),
        thread_id: thread_id.clone(),
        claimed_run_id: run_id.clone(),
        runs: vec![RunRecord {
            id: run_id.clone(),
            thread_id,
            state: RunState::Ended(EndCause::NaturalEnd),
        }],
        latest_run_id: Some(run_id.clone()),
        messages: Vec::new(),
        message_commit_cursors: Vec::new(),
        state: vec![RunCompactionMarker::command(&run_id.0)],
        state_commit_cursors: vec![40],
        events: observations
            .into_iter()
            .enumerate()
            .map(|(index, observation)| AuditRecord {
                sequence: index as u64 + 41,
                run_id: run_id.clone(),
                kind: AuditKind::ModelRequestCompleted,
                payload: serde_json::to_value(observation).unwrap(),
            })
            .collect(),
        resume_tickets: Vec::new(),
        thread_version: 1,
        store_cursor: 1,
        next_commit_ordinal: 1,
    };
    let child_events = {
        let mut sessions = state
            .sessions
            .lock()
            .unwrap_or_else(|poisoned| panic!("{poisoned}"));
        let record = sessions.get_mut(&session.id).unwrap();
        ManagedState::append_run_observation_projections(record, &session.id, &snapshot).unwrap();
        let once = record.events.len();
        ManagedState::append_run_observation_projections(record, &session.id, &snapshot).unwrap();
        assert_eq!(record.events.len(), once, "R4/E4");

        let child_id = "sthr_observation_child";
        let child_run_id = RunId("run-child-model-observations".into());
        let mut child_snapshot = snapshot.clone();
        child_snapshot.thread_id = ThreadId(child_id.into());
        child_snapshot.claimed_run_id = child_run_id.clone();
        child_snapshot.latest_run_id = Some(child_run_id.clone());
        child_snapshot.runs[0].id = child_run_id.clone();
        child_snapshot.runs[0].thread_id = ThreadId(child_id.into());
        child_snapshot.state = vec![RunCompactionMarker::command(&child_run_id.0)];
        for event in &mut child_snapshot.events {
            event.run_id = child_run_id.clone();
        }
        let child_start = record.events.len();
        ManagedState::append_run_observation_projections(record, child_id, &child_snapshot)
            .unwrap();
        record.events[child_start..]
            .iter()
            .cloned()
            .map(|event| {
                let owner = record.event_thread_owners.get(&event.id).cloned();
                (event, owner)
            })
            .collect::<Vec<_>>()
    };
    assert!(
        child_events.iter().all(|(event, owner)| {
            ManagedState::project_event_for_thread(
                &session.id,
                "sthr_observation_child",
                event.clone(),
                owner.as_deref(),
                false,
            )
            .is_some()
                && ManagedState::project_event_for_thread(
                    &session.id,
                    &session.id,
                    event.clone(),
                    owner.as_deref(),
                    false,
                )
                .is_none()
        }),
        "R5/E5"
    );

    let values = serde_json::to_value(
        state
            .list_events(&session.id, None, None, false)
            .unwrap()
            .data,
    )
    .unwrap();
    let events = values.as_array().unwrap();
    assert_eq!(
        events
            .iter()
            .filter(|event| event["type"] == "agent.thread_context_compacted")
            .count(),
        1,
        "R3/E3"
    );
    let starts = events
        .iter()
        .filter(|event| event["type"] == "span.model_request_start")
        .collect::<Vec<_>>();
    let ends = events
        .iter()
        .filter(|event| event["type"] == "span.model_request_end")
        .collect::<Vec<_>>();
    assert_eq!((starts.len(), ends.len()), (2, 2), "R1/R2 E1");
    for (start, end) in starts.iter().zip(&ends) {
        assert_eq!(end["model_request_start_id"], start["id"], "E1");
    }
    assert_eq!(ends[0]["is_error"], false);
    assert_eq!(ends[0]["model_usage"]["input_tokens"], 11);
    assert_eq!(ends[0]["model_usage"]["cache_creation_input_tokens"], 2);
    assert_eq!(ends[1]["is_error"], true);
    for field in [
        "input_tokens",
        "output_tokens",
        "cache_read_input_tokens",
        "cache_creation_input_tokens",
    ] {
        assert_eq!(
            ends[1]["model_usage"][field], 0,
            "R2/E2 {field} must be present"
        );
    }
}

fn retained_outcome_fixture(
    session_id: &str,
    batch_id: &str,
    max_iterations: u32,
) -> (awaken_session_contract::PersistedSession, String) {
    let mut persisted = crate::state::tests::sample_persisted(session_id);
    let mut batch = awaken_session_contract::SessionEventBatch::compile(
        &awaken_session_types::SessionId::from(session_id),
        batch_id,
        vec![SessionEventInput::DefineOutcome {
            description: "ship".into(),
            rubric: SessionOutcomeRubric::Text {
                content: "FINAL".into(),
            },
            max_iterations: Some(max_iterations),
        }],
    )
    .expect("retained Outcome command");
    batch.admitted_revision = awaken_session_types::SessionRevision(1);
    batch
        .anchor_admission_projection(awaken_session_contract::SessionEventProjectionAnchor {
            source_commit_cursor: 0,
        })
        .unwrap();
    batch.events[0].processed = true;
    let outcome_id = match &batch.events[0].event {
        SessionEventCommand::DefineOutcome { outcome_id, .. } => outcome_id.clone(),
        _ => unreachable!("compiled DefineOutcome"),
    };
    persisted.event_batches.push(batch);
    (persisted, outcome_id)
}

#[tokio::test]
async fn durable_outcome_projector_is_warm_cold_restart_and_active_active_stable() {
    // Causes: the fixtures below establish `durable outcome projector` with the concrete inputs,
    // state, dependencies, and failure triggers used by this case.
    // Constraints/invariants: committed Session, Run, and transcript facts are the only durable
    // truth; live, warm, and cold projections may not diverge or mint a second lifecycle.
    // Decision rule: evaluate every labeled cause partition in this test; each matching rule
    // selects only its stated effect and preserves the authority constraint.
    // Cause/effect graph: C1 retained root DefineOutcome exists; C2 its exact
    // Thread aggregate is nonterminal (query returns None); C3 it becomes
    // completed with two ordered evaluations and one already-committed
    // assistant message; C4 two refreshers observe C3 concurrently; C5 the
    // disposable Managed cache is replaced once/cold and again/restart.
    // Effects: E1 C2 emits no evaluation fact; E2 C3 emits exactly one
    // start/ongoing/end per iteration and the latest Session summary; E3 C4
    // duplicates nothing; E4 C5 rebuilds the same stable span ids/summary;
    // E5 the transcript projector emits C3's message exactly once and the
    // Outcome projector never copies report messages. Decision table:
    // P1=C1+C2=>E1; P2=C1+C3=>E2+E5; P3=C1+C3+C4=>E3;
    // P4=C1+C3+C5=>E4+E5.
    let session_id = "session-durable-outcome";
    let repository = Arc::new(ephemeral_session_repo().await);
    let runtime = RehydrateFake::default();
    let (persisted, outcome_id) =
        retained_outcome_fixture(session_id, "outcome-projector-batch", 2);
    crate::state::test_support::create_session_fixture(
        repository.as_ref(),
        awaken_tenancy::DEFAULT_WORKSPACE_ID,
        persisted,
    )
    .await;

    let warm = Arc::new({
        let session_fixture_runtime = runtime.clone();
        let session_fixture_clock = awaken_time::system_clock();
        crate::state::test_support::managed_state_from_parts(
            std::sync::Arc::new(session_fixture_runtime),
            None,
            repository.clone(),
            awaken_protocol_managed_testkit::environment_fixture(session_fixture_clock.clone())
                .execution,
            session_fixture_clock,
            std::sync::Arc::new(awaken_ext_builtin_tools::WebToolConfigurationCompiler),
        )
    });
    warm.refresh_committed_events(session_id).await.unwrap();
    assert!(
        warm.list_events(session_id, None, None, false)
            .unwrap()
            .data
            .iter()
            .all(|event| !event.type_str().starts_with("span.outcome_evaluation_")),
        "P1/E1"
    );

    let final_message = Message::text(
        MessageId("outcome-final-message".into()),
        Role::Assistant,
        "FINAL",
    );
    *runtime.committed.lock() = Some(vec![final_message.clone()]);
    runtime.outcome_projections.lock().insert(
        (session_id.into(), outcome_id.clone()),
        CommittedOutcomeProjection::Completed(OutcomeReport {
            iterations: vec![
                OutcomeIteration {
                    messages: Vec::new(),
                    outcome_id: outcome_id.clone(),
                    description: "ship".into(),
                    iteration: 0,
                    result: "needs_revision".into(),
                    explanation: "add FINAL".into(),
                    usage: None,
                },
                OutcomeIteration {
                    messages: vec![final_message],
                    outcome_id: outcome_id.clone(),
                    description: "ship".into(),
                    iteration: 1,
                    result: "satisfied".into(),
                    explanation: "done".into(),
                    usage: Some(awaken_agent_contract::audit::model_request::TokenUsage {
                        prompt_tokens: 120,
                        completion_tokens: 9,
                        cache_read_tokens: 4,
                        cache_creation_tokens: 0,
                    }),
                },
            ],
        }),
    );
    // P5 the two evaluation commits and a later unrelated commit have distinct,
    // nonmonotonic times. Latest evaluation completion belongs to cursor 20,
    // never the largest clock or newest unrelated cursor; replicas retain it.
    runtime
        .state_cursors_by_thread
        .lock()
        .insert(session_id.into(), vec![10, 20, 20, 20]);
    runtime
        .message_cursors_by_thread
        .lock()
        .insert(session_id.into(), vec![20]);
    *runtime.root_store_cursor_override.lock() = Some(30);
    runtime.commit_times_by_thread.lock().insert(
        session_id.into(),
        [
            (10, 1_900_000_000_123),
            (20, 1_800_000_000_123),
            (30, 2_000_000_000_123),
        ]
        .into(),
    );
    let (left, right) = tokio::join!(
        warm.refresh_committed_events(session_id),
        warm.refresh_committed_events(session_id)
    );
    left.unwrap();
    right.unwrap();

    let outcome_observation = |state: &ManagedState| {
        let events = state
            .list_events(session_id, None, None, false)
            .unwrap()
            .data;
        let span_ids = events
            .iter()
            .filter(|event| event.type_str().starts_with("span.outcome_evaluation_"))
            .map(|event| event.id.clone())
            .collect::<Vec<_>>();
        let message_count = events
            .iter()
            .filter(|event| matches!(event.kind, OutboundKind::AgentMessage { .. }))
            .count();
        let evaluations = state.get_session(session_id).unwrap().outcome_evaluations;
        (span_ids, message_count, evaluations)
    };
    let warm_observation = outcome_observation(&warm);
    assert_eq!(warm_observation.0.len(), 6, "P2-P3/E2-E3");
    // P6: a terminal report releases two iterations at one public commit.
    // Each iteration's start/ongoing/end remains adjacent even when the
    // evaluation commands have different earlier commit cursors.
    let span_sequence = warm
        .list_events(session_id, None, None, false)
        .unwrap()
        .data
        .into_iter()
        .filter(|event| event.type_str().starts_with("span.outcome_evaluation_"))
        .map(|event| event.type_str().to_owned())
        .collect::<Vec<_>>();
    assert_eq!(
        span_sequence,
        [
            "span.outcome_evaluation_start",
            "span.outcome_evaluation_ongoing",
            "span.outcome_evaluation_end",
            "span.outcome_evaluation_start",
            "span.outcome_evaluation_ongoing",
            "span.outcome_evaluation_end",
        ],
        "P6 chronological iteration trios"
    );
    assert_eq!(
        warm_observation
            .0
            .iter()
            .collect::<std::collections::HashSet<_>>()
            .len(),
        6,
        "P3/E3"
    );
    assert_eq!(warm_observation.1, 1, "P2-P3/E5");
    assert_eq!(warm_observation.2.len(), 1, "P2/E2");
    assert_eq!(warm_observation.2[0].iteration, 1, "P2/E2 latest");
    assert_eq!(
        warm_observation.2[0].completed_at.as_deref(),
        Some("2027-01-15T08:00:00.123Z"),
        "P5 owning evaluation commit time"
    );

    for label in ["cold", "restart"] {
        let rebuilt = {
            let session_fixture_runtime = runtime.clone();
            let session_fixture_clock = awaken_time::system_clock();
            crate::state::test_support::managed_state_from_parts(
                std::sync::Arc::new(session_fixture_runtime),
                None,
                repository.clone(),
                awaken_protocol_managed_testkit::environment_fixture(session_fixture_clock.clone())
                    .execution,
                session_fixture_clock,
                std::sync::Arc::new(awaken_ext_builtin_tools::WebToolConfigurationCompiler),
            )
        };
        rebuilt.refresh_committed_events(session_id).await.unwrap();
        let rebuilt_observation = outcome_observation(&rebuilt);
        assert_eq!(rebuilt_observation, warm_observation, "P4/E4-E5 {label}");
    }
}

#[tokio::test]
async fn errored_outcome_projection_is_visible_once_and_preserves_unrelated_root_errors() {
    // Causes: the fixtures below establish `errored outcome projection is visible once and` with
    // the concrete inputs, state, dependencies, and failure triggers used by this case.
    // Decision rule: evaluate every labeled cause partition in this test; each matching rule
    // selects only its stated effect and preserves the authority constraint.
    // Cause/effect graph: C1 a retained Outcome commits typed Errored;
    // C2 no ordinary failure lifecycle is yet visible; C3 the exact
    // `source_run_id` later appears as a root lifecycle failure; C4 warm
    // refreshers race and disposable state is rebuilt cold/restarted; C5 a
    // root failure has no committed Outcome. Effects: E1 C1 emits one
    // stable classified session.error in both Session and primary Thread;
    // E2 Errored emits no partial Outcome spans or summary; E3 C3 appends the
    // Run's own fault after E1 and leaves E1's id/payload unchanged (committed
    // public history only grows; the Outcome never retracts or absorbs a Run
    // fault); E4 C4 preserves the same ids/payloads and count; E5 C5 remains
    // the ordinary lifecycle projector's.
    //
    // | Rule | Outcome terminal | lifecycle relation | cache       | Effect |
    // | R1   | Errored          | absent             | warm        | E1+E2  |
    // | R2   | Errored          | exact source Run at later commits | warm/racing | E1-E3 |
    // | R3   | Errored          | exact source Run   | cold/restart| E1-E4  |
    // | R4   | none             | ordinary root Run  | warm        | E5      |
    // The terminal Outcome state is already at Thread commit cursor 1.
    // ThreadCommit stores assign every later commit a dense successor, so
    // the injected lifecycle below starts at 2 rather than retroactively
    // introducing another cursor-1 fact after the first public read.
    let session_id = "session-errored-outcome";
    let repository = Arc::new(ephemeral_session_repo().await);
    let runtime = RehydrateFake::default();
    let (persisted, outcome_id) = retained_outcome_fixture(session_id, "errored-outcome-batch", 1);
    crate::state::test_support::create_session_fixture(
        repository.as_ref(),
        awaken_tenancy::DEFAULT_WORKSPACE_ID,
        persisted,
    )
    .await;
    let source_run_id = RunId(format!("outcome/{outcome_id}/grader/0/run"));
    runtime.outcome_projections.lock().insert(
        (session_id.into(), outcome_id),
        CommittedOutcomeProjection::Errored(OutcomeFailure {
            code: "outcome_invalid_grader_output".into(),
            message: "Judge returned invalid JSON".into(),
            source_run_id: Some(source_run_id.clone()),
        }),
    );
    let warm = Arc::new({
        let session_fixture_runtime = runtime.clone();
        let session_fixture_clock = awaken_time::system_clock();
        crate::state::test_support::managed_state_from_parts(
            std::sync::Arc::new(session_fixture_runtime),
            None,
            repository.clone(),
            awaken_protocol_managed_testkit::environment_fixture(session_fixture_clock.clone())
                .execution,
            session_fixture_clock,
            std::sync::Arc::new(awaken_ext_builtin_tools::WebToolConfigurationCompiler),
        )
    });

    let observe = |state: &ManagedState| {
        let session_events = state
            .list_events(session_id, None, None, false)
            .unwrap()
            .data;
        let session_errors = session_events
            .iter()
            .filter_map(|event| match &event.kind {
                OutboundKind::SessionError { error } => Some((
                    event.id.clone(),
                    error.kind,
                    error.message.clone(),
                    serde_json::to_value(&error.retry_status).unwrap(),
                )),
                _ => None,
            })
            .collect::<Vec<_>>();
        let primary_id = public_thread_id(session_id, session_id);
        let primary_errors = state
            .list_thread_events(session_id, &primary_id, None, None)
            .unwrap()
            .data
            .into_iter()
            .filter_map(|event| match event.kind {
                OutboundKind::SessionError { error } => Some((
                    event.id,
                    error.kind,
                    error.message,
                    serde_json::to_value(error.retry_status).unwrap(),
                )),
                _ => None,
            })
            .collect::<Vec<_>>();
        let outcome_span_count = session_events
            .iter()
            .filter(|event| event.type_str().starts_with("span.outcome_evaluation_"))
            .count();
        let outcome_summary_count = state
            .get_session(session_id)
            .unwrap()
            .outcome_evaluations
            .len();
        (
            session_errors,
            primary_errors,
            outcome_span_count,
            outcome_summary_count,
        )
    };

    warm.refresh_committed_events(session_id).await.unwrap();
    let initial = observe(&warm);
    assert_eq!(initial.0.len(), 1, "R1/E1");
    assert_eq!(initial.0, initial.1, "R1/E1 Session/primary parity");
    assert_eq!(initial.0[0].1, "unknown_error", "R1/E1 classification");
    assert_eq!(initial.0[0].2, "Judge returned invalid JSON", "R1/E1");
    assert_eq!((initial.2, initial.3), (0, 0), "R1/E2");

    runtime.lifecycle.lock().extend([
        lifecycle(
            2,
            session_id,
            &source_run_id,
            RunLifecycleEventKind::Running,
            RunState::Running,
        ),
        lifecycle(
            3,
            session_id,
            &source_run_id,
            RunLifecycleEventKind::Failed,
            RunState::Ended(EndCause::Error(
                awaken_agent_contract::agent::run::Failure::Inference {
                    code: "provider_request_failed".into(),
                    message: "source Run failure".into(),
                    retry_after_secs: None,
                },
            )),
        ),
    ]);
    let (left, right) = tokio::join!(
        warm.refresh_committed_events(session_id),
        warm.refresh_committed_events(session_id)
    );
    left.unwrap();
    right.unwrap();
    let appended = observe(&warm);
    assert_eq!(appended.0.len(), 2, "R2/E3 the Run fault is appended");
    assert_eq!(
        appended.0[0], initial.0[0],
        "R2/E1 the Outcome error is unchanged"
    );
    assert_eq!(
        appended.0[1].2, "source Run failure",
        "R2/E3 the Run's own fault"
    );
    assert_eq!(appended.0, appended.1, "R2/E3 Session/primary parity");
    assert_eq!((appended.2, appended.3), (0, 0), "R2/E2");

    for label in ["cold", "restart"] {
        let rebuilt = {
            let session_fixture_runtime = runtime.clone();
            let session_fixture_clock = awaken_time::system_clock();
            crate::state::test_support::managed_state_from_parts(
                std::sync::Arc::new(session_fixture_runtime),
                None,
                repository.clone(),
                awaken_protocol_managed_testkit::environment_fixture(session_fixture_clock.clone())
                    .execution,
                session_fixture_clock,
                std::sync::Arc::new(awaken_ext_builtin_tools::WebToolConfigurationCompiler),
            )
        };
        rebuilt.refresh_committed_events(session_id).await.unwrap();
        assert_eq!(observe(&rebuilt), appended, "R3/E1-E4 {label}");
    }

    let ordinary_session_id = "session-ordinary-root-error";
    let ordinary_repository = Arc::new(ephemeral_session_repo().await);
    crate::state::test_support::create_session_fixture(
        ordinary_repository.as_ref(),
        awaken_tenancy::DEFAULT_WORKSPACE_ID,
        crate::state::tests::sample_persisted(ordinary_session_id),
    )
    .await;
    let ordinary_runtime = RehydrateFake::default();
    let ordinary_run_id = RunId("ordinary-root-run".into());
    ordinary_runtime.lifecycle.lock().extend([
        lifecycle(
            1,
            ordinary_session_id,
            &ordinary_run_id,
            RunLifecycleEventKind::Running,
            RunState::Running,
        ),
        lifecycle(
            2,
            ordinary_session_id,
            &ordinary_run_id,
            RunLifecycleEventKind::Failed,
            RunState::Ended(EndCause::Error(
                awaken_agent_contract::agent::run::Failure::Inference {
                    code: "provider_request_failed".into(),
                    message: "ordinary root failure".into(),
                    retry_after_secs: None,
                },
            )),
        ),
    ]);
    let ordinary = {
        let session_fixture_runtime = ordinary_runtime;
        let session_fixture_clock = awaken_time::system_clock();
        crate::state::test_support::managed_state_from_parts(
            std::sync::Arc::new(session_fixture_runtime),
            None,
            ordinary_repository,
            awaken_protocol_managed_testkit::environment_fixture(session_fixture_clock.clone())
                .execution,
            session_fixture_clock,
            std::sync::Arc::new(awaken_ext_builtin_tools::WebToolConfigurationCompiler),
        )
    };
    ordinary
        .refresh_committed_events(ordinary_session_id)
        .await
        .unwrap();
    let ordinary_errors = ordinary
        .list_events(ordinary_session_id, None, None, false)
        .unwrap()
        .data
        .into_iter()
        .filter_map(|event| match event.kind {
            OutboundKind::SessionError { error } => Some(error.message),
            _ => None,
        })
        .collect::<Vec<_>>();
    assert_eq!(ordinary_errors, vec!["ordinary root failure"], "R4/E5");
}

#[tokio::test]
async fn recovered_running_interval_refresh_preserves_unique_events_and_terminating_pages() {
    // Fault graph: C1 a retained interval closed at Awaiting; C2 recovery opens
    // another activity for the SAME Run; C3 Resumed is durable before its next
    // terminal; C4 repeated HTTP/SSE reads rebuild the warm projection.
    // R1 C1+C2 before C3 => preserve history; R2 C1+C2+C3+C4 => one opening id,
    // stable payload and terminating pagination in BOTH directions at 1/2/50.
    // R3 later terminal => append a distinct close and retain every issued id.
    // This reproduces Cowork's Worker restart between two Write approvals;
    // checking only the final reply missed duplicate ids/cyclic next_page.
    // R4 table: extra Running commits 0/1/3 x terminal Awaiting/Completed/
    // Cancelled/Failed x observation live/terminal-before-settle/closed x warm/
    // cold. Exact opening and every issued payload survive every combination;
    // each paging direction/limit must enumerate the same immutable identities.
    // R5 first interval with/without Running x every R4 rule: a terminal-only
    // opening remains issued after a later interval begins; cold replay cannot
    // borrow that later opening or lose the original aggregate/thread bracket.
    // The retained User/ToolReply anchors, exact Run state, live ResumeTicket,
    // historical AwaitTarget and committed ToolResult are all required causes;
    // omitting the ticket would withhold Awaiting and make this test vacuous.
    for first_has_running in [true, false] {
        for extra_running in [0, 1, 3] {
            for (terminal_kind, terminal_state) in [
                (RunLifecycleEventKind::Awaiting, RunState::Awaiting),
                (
                    RunLifecycleEventKind::Completed,
                    RunState::Ended(EndCause::NaturalEnd),
                ),
                (
                    RunLifecycleEventKind::Cancelled,
                    RunState::Ended(EndCause::Cancelled),
                ),
                (
                    RunLifecycleEventKind::Failed,
                    RunState::Ended(EndCause::Indeterminate),
                ),
            ] {
                let runtime = LifecycleRuntime::default();
                let repository = Arc::new(ephemeral_session_repo().await);
                let state = {
                    let session_fixture_runtime = runtime.clone();
                    let session_fixture_clock = awaken_time::system_clock();
                    crate::state::test_support::managed_state_from_parts(
                        std::sync::Arc::new(session_fixture_runtime),
                        None,
                        repository.clone(),
                        awaken_protocol_managed_testkit::environment_fixture(
                            session_fixture_clock.clone(),
                        )
                        .execution,
                        session_fixture_clock,
                        std::sync::Arc::new(awaken_ext_builtin_tools::WebToolConfigurationCompiler),
                    )
                };
                let session = state
                    .create_session(
                        serde_json::from_value(serde_json::json!({
                            "agent":"coder", "environment_id":"env_default"
                        }))
                        .unwrap(),
                        awaken_tenancy::DEFAULT_WORKSPACE_ID,
                    )
                    .await
                    .unwrap();
                state.reconcile_session_realizations().await;
                let retained = state
                    .application
                    .event_batches()
                    .append_owned_session_event_batch(
                        &awaken_session_application::SessionRootReads::authorize(
                            &*state.application.queries(),
                            &state.resolve_owner(&session.id).await.unwrap().unwrap(),
                            &SessionId::from(&session.id),
                        )
                        .await
                        .unwrap(),
                        vec![SessionEventInput::UserMessage {
                            content: vec![ContentBlock::text("start")],
                        }],
                        None,
                        None,
                        None,
                    )
                    .await
                    .unwrap()
                    .into_batch()
                    .expect("this fixture requires a retained Event batch");
                let run = match &retained.events[0].event {
                    SessionEventCommand::UserMessage { run_id, .. } => run_id.clone(),
                    _ => unreachable!(),
                };
                persist_batch_projection_anchors(&state, &session.id, &retained.batch_id, &[1])
                    .await;
                let first = state
                    .application
                    .activities()
                    .begin_activity(&SessionId::from(&session.id))
                    .await
                    .unwrap();
                if first_has_running {
                    runtime.lifecycle.lock().unwrap().push(lifecycle(
                        1,
                        &session.id,
                        &run,
                        RunLifecycleEventKind::Running,
                        RunState::Running,
                    ));
                }
                runtime.lifecycle.lock().unwrap().push(lifecycle(
                    2,
                    &session.id,
                    &run,
                    RunLifecycleEventKind::Awaiting,
                    RunState::Awaiting,
                ));
                *runtime.pending.lock().unwrap() = Some(Pending {
                    tool_use_id: "test-call".into(),
                    name: "write".into(),
                    input: serde_json::json!({"file_path":"first.txt","content":"first"}),
                    client_executed: false,
                });
                runtime.push_committed_message(
                    2,
                    Message::new(
                        MessageId::assistant(&run, 0),
                        Role::Assistant,
                        vec![ContentBlock::tool_use(
                            "test-call",
                            "write",
                            serde_json::json!({"file_path":"first.txt","content":"first"}),
                        )],
                    ),
                );
                runtime.audit_events.lock().unwrap().push(awaken_agent_contract::audit::record::Record {
                    sequence: lifecycle_cursor(2).0, run_id: run.clone(), kind: awaken_agent_contract::audit::kind::Kind::RunStateChanged,
                    payload: serde_json::json!({"state":"Awaiting","await_target":{"ToolCall":{
                        "reason":"Permission", "call_id":"test-call", "tool":{"tool_id":"write","arguments":{"file_path":"first.txt","content":"first"}}, "authority":"RuntimeToolBatch"
                    }}}),
                });
                state
                    .application
                    .lifecycle()
                    .settle_activity_observed(
                        &SessionId::from(&session.id),
                        first.activity_epoch,
                        Some(awaken_session_contract::SessionRuntimeIntervalObservation {
                            activity_epoch: first.activity_epoch,
                            thread_id: ThreadId(session.id.clone()),
                            run_id: run.clone(),
                            lifecycle_cursor: lifecycle_cursor(2),
                            source_commit_cursor: 2,
                        }),
                        None,
                    )
                    .await
                    .unwrap();
                state.refresh_committed_events(&session.id).await.unwrap();
                let first_issued = state
                    .list_events(&session.id, None, Some(1000), false)
                    .unwrap()
                    .data;
                assert_eq!(
                    first_issued
                        .iter()
                        .filter(|event| event.type_str() == "session.status_running")
                        .count(),
                    1,
                    "R5 first opening must be issued, first_has_running={first_has_running}"
                );
                let reply = state.application.event_batches().append_owned_session_event_batch( &awaken_session_application::SessionRootReads::authorize(     &*state.application.queries(),     &state.resolve_owner(&session.id).await.unwrap().unwrap(),     &SessionId::from(&session.id), ) .await .unwrap(),
                    vec![SessionEventInput::ToolReply(awaken_session_contract::SessionEventToolReply {
                        tool_request_event_id: first_issued.iter().find(|event| event.type_str() == "agent.tool_use").unwrap().id.clone(),
                        target: awaken_session_contract::SessionThreadTarget::Primary,
                        expected_run_id: run.clone(), expected_correlation_id: "ticket:test-call".into(),
                        expected_thread_version: Some(2), answered_pending_commit_cursor: Some(2),
                        runtime_tool_use_id: "test-call".into(),
                        reply: awaken_session_contract::SessionEventToolReplyKind::Confirmation { allow: true, deny_message: None },
                    })], None, None, None).await.unwrap().into_batch().expect("this fixture requires a retained Event batch");
                persist_batch_projection_anchors(&state, &session.id, &reply.batch_id, &[3]).await;
                let second = state
                    .application
                    .activities()
                    .begin_activity(&SessionId::from(&session.id))
                    .await
                    .unwrap();
                state.refresh_committed_events(&session.id).await.unwrap();
                *runtime.pending.lock().unwrap() = None;
                runtime.push_committed_message(
                    3,
                    Message::new(
                        MessageId("test-reply".into()),
                        Role::Tool,
                        vec![ContentBlock::tool_result(
                            "test-call",
                            vec![ContentBlock::text("ok")],
                        )],
                    ),
                );
                runtime.lifecycle.lock().unwrap().push(lifecycle(
                    3,
                    &session.id,
                    &run,
                    RunLifecycleEventKind::Resumed,
                    RunState::Running,
                ));
                // R4 the resumed Run can commit another Running transition before the
                // Session closes its interval. Every prefix issued before that observation
                // must survive terminal reduction and cold reconstruction byte-for-byte.
                state.refresh_committed_events(&session.id).await.unwrap();
                let issued = state
                    .list_events(&session.id, None, Some(1000), false)
                    .unwrap()
                    .data;
                let opening_id = managed_multiagent_event_id(
                    &session.id,
                    &session.id,
                    "aggregate-status-running",
                    ManagedMultiagentEventProvenance::Lifecycle {
                        cursor: lifecycle_cursor(3).0,
                    },
                );
                assert!(
                    issued.iter().any(|event| event.id == opening_id),
                    "R4 opening must actually be issued"
                );
                assert!(
                    state
                        .roles
                        .roots
                        .session(&SessionId::from(&session.id))
                        .await
                        .unwrap()
                        .running_interval
                        .is_some()
                );

                for offset in 0..extra_running {
                    runtime.lifecycle.lock().unwrap().push(lifecycle(
                        4 + offset,
                        &session.id,
                        &run,
                        RunLifecycleEventKind::Running,
                        RunState::Running,
                    ));
                }
                let terminal_cursor = 4 + extra_running;
                for terminal in 0..3 {
                    if terminal == 1 {
                        if terminal_kind == RunLifecycleEventKind::Awaiting {
                            runtime.audit_events.lock().unwrap().push(awaken_agent_contract::audit::record::Record {
                                sequence: lifecycle_cursor(terminal_cursor).0, run_id: run.clone(), kind: awaken_agent_contract::audit::kind::Kind::RunStateChanged,
                                payload: serde_json::json!({"state":"Awaiting","await_target":{"ToolCall":{
                                    "reason":"Permission", "call_id":"second-call", "tool":{"tool_id":"write","arguments":{"file_path":"second.txt","content":"second"}}, "authority":"RuntimeToolBatch"
                                }}}),
                            });
                            *runtime.pending.lock().unwrap() = Some(Pending {
                                tool_use_id: "second-call".into(),
                                name: "write".into(),
                                input: serde_json::json!({"file_path":"second.txt","content":"second"}),
                                client_executed: false,
                            });
                            runtime.push_committed_message(terminal_cursor, Message::new(MessageId::assistant(&run, 1), Role::Assistant,
                                vec![ContentBlock::tool_use("second-call", "write", serde_json::json!({"file_path":"second.txt","content":"second"}))]));
                        }
                        runtime.lifecycle.lock().unwrap().push(lifecycle(
                            terminal_cursor,
                            &session.id,
                            &run,
                            terminal_kind,
                            terminal_state.clone(),
                        ));
                    }
                    if terminal == 2 {
                        state
                            .application
                            .lifecycle()
                            .settle_activity_observed(
                                &SessionId::from(&session.id),
                                second.activity_epoch,
                                Some(awaken_session_contract::SessionRuntimeIntervalObservation {
                                    activity_epoch: second.activity_epoch,
                                    thread_id: ThreadId(session.id.clone()),
                                    run_id: run.clone(),
                                    lifecycle_cursor: lifecycle_cursor(terminal_cursor),
                                    source_commit_cursor: terminal_cursor,
                                }),
                                None,
                            )
                            .await
                            .unwrap();
                    }
                    state.refresh_committed_events(&session.id).await.unwrap();
                    let baseline = state
                        .list_events(&session.id, None, Some(1000), false)
                        .unwrap()
                        .data;
                    for event in first_issued.iter().chain(&issued) {
                        assert_eq!(
                            serde_json::to_value(
                                baseline.iter().find(|current| current.id == event.id)
                            )
                            .unwrap(),
                            serde_json::to_value(Some(event)).unwrap(),
                            "R4 issued event survives terminal={terminal}: {}",
                            event.id,
                        );
                    }
                    let cold = {
                        let session_fixture_runtime = runtime.clone();
                        let session_fixture_clock = awaken_time::system_clock();
                        crate::state::test_support::managed_state_from_parts(
                            std::sync::Arc::new(session_fixture_runtime),
                            None,
                            repository.clone(),
                            awaken_protocol_managed_testkit::environment_fixture(
                                session_fixture_clock.clone(),
                            )
                            .execution,
                            session_fixture_clock,
                            std::sync::Arc::new(
                                awaken_ext_builtin_tools::WebToolConfigurationCompiler,
                            ),
                        )
                    };
                    cold.refresh_committed_events(&session.id).await.unwrap();
                    assert_eq!(
                        cold.list_events(&session.id, None, Some(1000), false)
                            .unwrap()
                            .data,
                        baseline,
                        "R4 cold reconstruction preserves the warm prefix at terminal={terminal}",
                    );
                    for _ in 0..60 {
                        state.refresh_committed_events(&session.id).await.unwrap();
                    }
                    let actual = state
                        .list_events(&session.id, None, Some(1000), false)
                        .unwrap()
                        .data;
                    assert_eq!(
                        actual
                            .iter()
                            .map(|e| &e.id)
                            .collect::<std::collections::HashSet<_>>()
                            .len(),
                        actual.len(),
                        "R2/R3 unique event identities"
                    );
                    assert_eq!(
                        serde_json::to_value(&actual).unwrap(),
                        serde_json::to_value(&baseline).unwrap(),
                        "R2/R3 repeated projection is stable"
                    );
                    for descending in [false, true] {
                        for limit in [1, 2, 50] {
                            let mut cursor = None;
                            let mut seen = std::collections::HashSet::new();
                            loop {
                                let page = state
                                    .list_events(
                                        &session.id,
                                        cursor.as_deref(),
                                        Some(limit),
                                        descending,
                                    )
                                    .unwrap();
                                for event in page.data {
                                    assert!(seen.insert(event.id), "R2 cursor cannot cycle");
                                }
                                match page.next_page {
                                    Some(next) => cursor = Some(next),
                                    None => break,
                                }
                            }
                            assert_eq!(seen.len(), baseline.len(), "R2 all events reached");
                        }
                    }
                }
            }
        }
    }
}

#[tokio::test]
async fn recovered_terminal_errors_are_visible_once_without_releasing_active_session() {
    // C1 Run outcome unknown/error/cancelled/natural; C2 aggregate Running/Idle;
    // C3 warm/repeated/cold read. R1 unknown/error -> one stable error, R2
    // cancelled/natural -> none. R3 all -> preserve aggregate authority and
    // immutable event identity across reads; a logical error is no physical ACK.
    // The complete C1 x C2 table reuses the real committed projector. Claim-slot
    // settlement and exact late ACK are covered by lease_semantics, not mocked
    // as successful cleanup here.
    for execution in [
        awaken_session_contract::SessionExecutionState::Running,
        awaken_session_contract::SessionExecutionState::Idle,
    ] {
        for (cause, has_error) in [
            (EndCause::Indeterminate, true),
            (
                EndCause::Error(awaken_agent_contract::agent::run::Failure::StateConflict),
                true,
            ),
            (EndCause::Cancelled, false),
            (EndCause::NaturalEnd, false),
        ] {
            let session_id = "uncertain-terminal";
            let repository = Arc::new(ephemeral_session_repo().await);
            let mut persisted = crate::state::tests::sample_persisted(session_id);
            persisted.execution = execution;
            crate::state::test_support::create_session_fixture(
                repository.as_ref(),
                awaken_tenancy::DEFAULT_WORKSPACE_ID,
                persisted,
            )
            .await;
            let runtime = RehydrateFake::default();
            let run_id = RunId("uncertain-run".into());
            runtime.lifecycle.lock().extend([
                lifecycle(
                    1,
                    session_id,
                    &run_id,
                    RunLifecycleEventKind::Running,
                    RunState::Running,
                ),
                lifecycle(
                    2,
                    session_id,
                    &run_id,
                    RunLifecycleEventKind::Failed,
                    RunState::Ended(cause.clone()),
                ),
            ]);
            let warm = {
                let session_fixture_runtime = runtime.clone();
                let session_fixture_clock = awaken_time::system_clock();
                crate::state::test_support::managed_state_from_parts(
                    std::sync::Arc::new(session_fixture_runtime),
                    None,
                    repository.clone(),
                    awaken_protocol_managed_testkit::environment_fixture(
                        session_fixture_clock.clone(),
                    )
                    .execution,
                    session_fixture_clock,
                    std::sync::Arc::new(awaken_ext_builtin_tools::WebToolConfigurationCompiler),
                )
            };
            let observe = |state: &ManagedState| {
                state
                    .list_events(session_id, None, None, false)
                    .unwrap()
                    .data
                    .into_iter()
                    .filter_map(|event| match event.kind {
                        OutboundKind::SessionError { error } => {
                            Some((event.id, error.message, event.processed_at))
                        }
                        _ => None,
                    })
                    .collect::<Vec<_>>()
            };
            warm.refresh_committed_events(session_id).await.unwrap();
            let original = observe(&warm);
            assert_eq!(
                original.len(),
                usize::from(has_error),
                "{cause:?}/{execution:?}"
            );
            if cause == EndCause::Indeterminate {
                assert!(original[0].1.contains("result is unknown"));
            }
            warm.refresh_committed_events(session_id).await.unwrap();
            assert_eq!(observe(&warm), original);
            let cold = {
                let session_fixture_runtime = runtime;
                let session_fixture_clock = awaken_time::system_clock();
                crate::state::test_support::managed_state_from_parts(
                    std::sync::Arc::new(session_fixture_runtime),
                    None,
                    repository,
                    awaken_protocol_managed_testkit::environment_fixture(
                        session_fixture_clock.clone(),
                    )
                    .execution,
                    session_fixture_clock,
                    std::sync::Arc::new(awaken_ext_builtin_tools::WebToolConfigurationCompiler),
                )
            };
            cold.refresh_committed_events(session_id).await.unwrap();
            assert_eq!(observe(&cold), original);
            assert_eq!(
                cold.roles
                    .roots
                    .session(&SessionId::from(session_id))
                    .await
                    .unwrap()
                    .execution,
                execution
            );
        }
    }
}
