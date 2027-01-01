//! Replay of a failed Session's terminal history across later ordinary release.

use super::*;

#[test]
fn unsourced_failure_waits_for_accepted_user_work_before_publishing_parent_error() {
    // Causes: C1 an unsourced ActivationFailed root; C2 an accepted User batch
    // is absent/pending/processed; C3 its activity is open/closed. Effects:
    // E1 pending work withholds the parent terminal (no public prefix to move);
    // E2 the closed batch/activity publishes the original classified cause.
    // | Rule | Batch | Activity | Projection |
    // | R1 | absent | closed | parent error |
    // | R2 | pending | closed | await |
    // | R3 | processed | open | await |
    // | R4 | processed | closed | parent error |
    let id = "unsourced-accepted-work";
    let mut root = crate::state::tests::sample_persisted(id);
    root.execution = awaken_session_contract::SessionExecutionState::ActivationFailed;
    let mut encoded = serde_json::to_value(&root).unwrap();
    encoded["realization_progress"]["last_error"] = "MCP authentication refused".into();
    encoded["realization_progress"]["last_error_code"] = "mcp_authentication_failed".into();
    root = serde_json::from_value(encoded).unwrap();
    let project = |root: &awaken_session_contract::PersistedSession| {
        awaken_managed_session_events::activation_failure_projection(root, &[]).unwrap()
    };
    assert!(
        matches!(
            project(&root),
            awaken_managed_session_events::ActivationFailureProjection::Ready { error: Some(_) }
        ),
        "R1/E2"
    );
    let mut batch = awaken_session_contract::SessionEventBatch::compile(
        &SessionId::from(id),
        "accepted-before-failure",
        vec![SessionEventInput::UserMessage {
            content: vec![ContentBlock::text("task")],
        }],
    )
    .unwrap();
    batch.admitted_revision = awaken_session_types::SessionRevision(1);
    root.event_batches.push(batch);
    assert!(
        matches!(
            project(&root),
            awaken_managed_session_events::ActivationFailureProjection::AwaitingSourceRun
        ),
        "R2/E1"
    );
    root.event_batches[0].events[0].processed = true;
    root.active_activity_epochs.insert(1);
    assert!(
        matches!(
            project(&root),
            awaken_managed_session_events::ActivationFailureProjection::AwaitingSourceRun
        ),
        "R3/E1"
    );
    root.active_activity_epochs.clear();
    assert!(
        matches!(
            project(&root),
            awaken_managed_session_events::ActivationFailureProjection::Ready { error: Some(_) }
        ),
        "R4/E2"
    );
}

#[tokio::test]
async fn failed_terminal_times_survive_archive_and_cold_reconstruction() {
    // Causes: C1 durable ActivationFailed; C2 failure time known/unknown;
    // C3 source Run error with commit time 200, or no source; C4 terminal
    // history read before ordinary release archives the root at a later time;
    // C5 a second replica reads before release or cold-rebuilds after it.
    // Effects: E1 both parent terminal events use only C2 (unknown stays null);
    // E2 release and replay succeed; E3 exact complete event DTOs remain equal
    // in warm, second-replica and cold reads. Run error keeps its commit time.
    // Rules: R1=C1+known+C3+C4+C5=>E1+E2+E3;
    // R2=C1+unknown+C3+C4+C5=>E1(null)+E2+E3. Cross each rule with source/no
    // source. Existing normal-archive and delivery tests own nonfailed archive
    // times and rejection of genuinely conflicting known observations.
    for failure_time in [Some(100), None] {
        for sourced in [true, false] {
            let id = format!("failed-time-{failure_time:?}-{sourced}");
            let repository = Arc::new(ephemeral_session_repo().await);
            let mut persisted = crate::state::tests::sample_persisted(&id);
            persisted.execution = awaken_session_contract::SessionExecutionState::ActivationFailed;
            let source_run_id = sourced.then(|| RunId("failed-time-run".into()));
            if let Some(now) = failure_time {
                // W3/R1: the existing assignment command owns known failure
                // time and the exact optional source; release time is distinct.
                let mut aggregate = awaken_session_contract::SessionAggregate::try_from(persisted)
                    .expect("valid failed Session fixture");
                aggregate.assignment().record_failure(
                    "activation failed".into(),
                    None,
                    now,
                    source_run_id.clone(),
                );
                persisted = aggregate.into_snapshot();
            } else {
                // W3/R2: legacy decoding preserves unknown time. Calling the
                // record command would fabricate an observation for this row.
                let mut progress = serde_json::to_value(&persisted).unwrap();
                progress["realization_progress"]["last_error"] = "activation failed".into();
                if let Some(run) = &source_run_id {
                    progress["realization_progress"]["failure_source_run_id"] =
                        serde_json::to_value(run).unwrap();
                }
                persisted = serde_json::from_value(progress).unwrap();
            }
            let runtime = RehydrateFake::default();
            if let Some(run) = source_run_id {
                runtime.lifecycle.lock().push(lifecycle(
                    1,
                    &id,
                    &run,
                    RunLifecycleEventKind::Failed,
                    RunState::Ended(EndCause::Error(
                        awaken_agent_contract::agent::run::Failure::Inference {
                            code: "dispatch_resolution_failed".into(),
                            message: "stream ended without exit status".into(),
                            retry_after_secs: None,
                        },
                    )),
                ));
                runtime
                    .commit_times_by_thread
                    .lock()
                    .insert(id.clone(), std::collections::BTreeMap::from([(1, 200)]));
            }
            crate::state::test_support::create_session_fixture(
                repository.as_ref(),
                awaken_tenancy::DEFAULT_WORKSPACE_ID,
                persisted,
            )
            .await;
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
            let replica = {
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
            warm.refresh_committed_events(&id).await.unwrap();
            replica.refresh_committed_events(&id).await.unwrap();
            let events =
                |state: &ManagedState| state.list_events(&id, None, None, false).unwrap().data;
            let before = events(&warm);
            warm.release_profiled_session_without_publication(&id)
                .await
                .expect("E2 ordinary release must replay terminal history");
            warm.release_profiled_session_without_publication(&id)
                .await
                .expect("E2 exact replay");
            let terminals = before
                .iter()
                .filter(|event| {
                    matches!(
                        event.kind,
                        OutboundKind::SessionThreadStatusTerminated { .. }
                            | OutboundKind::SessionStatusTerminated { .. }
                    )
                })
                .collect::<Vec<_>>();
            assert_eq!(terminals.len(), 2, "E1 both parent terminal events");
            for event in terminals {
                assert_eq!(
                    event.processed_at,
                    failure_time.map(awaken_time::utc::epoch_millis_to_rfc3339),
                    "E1 failure owns terminal time, sourced={sourced}"
                );
            }
            replica.refresh_committed_events(&id).await.unwrap();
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
            cold.refresh_committed_events(&id).await.unwrap();
            for state in [&warm, &replica, &cold] {
                assert_eq!(events(state), before, "E3 complete DTOs survive release");
            }
        }
    }
}
