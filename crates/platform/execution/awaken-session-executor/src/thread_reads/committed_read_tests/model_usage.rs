// @formal surface exclude=test_only
// @formal owner crates/platform/execution/awaken-session-executor/src/thread_reads.rs
// @formal owner crates/platform/execution/awaken-session-run-delivery/src/committed_reads/model_usage.rs
// @formal reason: thread_reads declares committed_read_tests under parent cfg(test), then reaches
// @formal reason: this Memory-backed usage test. It performs no inference, budget admission or PG
// @formal reason: qualification; production relationship reads stay in the named owners. No proof is claimed.
//! Original committed-read model usage composition, without executing inference.
use super::*;
use awaken_agent_contract::agent::run::EndCause;
use awaken_agent_contract::thread::read::recovery::RunRecoverySource as _;

// M0 the parent already gates this module with cfg(test). Repeat that compiler
// boundary on the fixture entry so its clock setup cannot become production
// code if the parent declaration moves; all M1-M3 test behavior stays unchanged.
#[cfg(test)]
#[tokio::test]
async fn model_usage_keeps_live_child_after_root_end_and_counts_current_child_once() {
    // Causes: C1 root absent/Ended; C2 current child has/has-not a committed
    // advisor relationship. Constraint: no relationship without a root fact.
    // M1 absent+unlinked -> observed root zero plus actual current child;
    // M2 Ended+unlinked -> root and current child both counted;
    // M3 Ended+linked -> same totals, not root+linked-child+current-child twice.
    // All facts are real original Memory commits behind the original adapter;
    // no inferred latest-live root, forged receipt, model, budget CAS or PG
    // qualification is supplied by this read-only decision table.
    for (root_present, linked) in [(false, false), (true, false), (true, true)] {
        let session = "model-usage-parent";
        let root_thread = ThreadId(session.into());
        let root_run = RunId("model-usage-root".into());
        let child_run = if linked {
            awaken_agent_contract::agent::delegation::DelegationId::for_parent_call(
                &root_run,
                "advisor-call",
            )
            .child_run_id()
        } else {
            RunId("model-usage-inflight-child".into())
        };
        let child_thread = ThreadId(child_run.0.clone());
        let store = Arc::new(awaken_store_inmem::MemoryCommitCoordinator::new(
            awaken_time::system_clock(),
        ));
        let state = |tokens| {
            let mut usage = awaken_agent_contract::thread::usage::ThreadUsage::default();
            usage.record(
                "observed-model",
                awaken_agent_contract::audit::model_request::TokenUsage {
                    prompt_tokens: tokens,
                    completion_tokens: 2,
                    ..Default::default()
                },
            );
            vec![StateCommand::set(
                Scope::Thread,
                MergePolicy::Commutative,
                awaken_agent_contract::thread::usage::THREAD_USAGE_STATE_KEY,
                serde_json::to_value(usage).unwrap(),
            )]
        };
        if root_present {
            let messages = if linked {
                vec![Message::new(
                    MessageId::assistant(&root_run, 0),
                    Role::Assistant,
                    vec![ContentBlock::tool_use(
                        "advisor-call",
                        awaken_runtime_contract::resolved::ADVISOR_TOOL_ID,
                        serde_json::json!({}),
                    )],
                )]
            } else {
                Vec::new()
            };
            store
                .commit(awaken_agent_contract::ThreadCommit::assemble(
                    root_thread,
                    RunDisposition::ended(root_run, EndCause::NaturalEnd),
                    true,
                    messages,
                    state(10),
                    Vec::new(),
                ))
                .await
                .unwrap();
        }
        store
            .commit(awaken_agent_contract::ThreadCommit::assemble(
                child_thread.clone(),
                RunDisposition::running(child_run.clone()),
                true,
                Vec::new(),
                state(7),
                Vec::new(),
            ))
            .await
            .unwrap();
        let authority = Arc::new(
            awaken_session_executor_testkit::volatile_reference_authority(
                awaken_time::system_clock(),
            )
            .with_commit(
                session,
                Arc::new(crate::LocalCommitAdapter::projected_shared(store.clone())),
            ),
        );
        let host = (crate::SessionExecutorBuilder::ephemeral(
            Arc::new(crate::host::MemoryHostModel),
            "stub",
        )
        .await
        .with_runtime_authority(authority)
        .unwrap())
        .build()
        .unwrap();
        let current = store
            .recovery_snapshot(&child_thread, &child_run)
            .await
            .unwrap();
        let observed = awaken_session_execution_contract::ThreadReads::session_model_request_usage(
            host.thread_reads.as_ref(),
            &awaken_session_types::SessionId::from(session),
            &current,
            None,
        )
        .await
        .unwrap();
        assert_eq!(
            observed.len(),
            2,
            "M1-M3 root plus one distinct current child"
        );
        assert_eq!(
            observed.iter().map(|usage| usage.input_tokens).sum::<u64>(),
            if root_present { 17 } else { 7 },
            "M1-M3 exact original usage"
        );
        assert_eq!(
            observed
                .iter()
                .map(|usage| usage.output_tokens)
                .sum::<u64>(),
            if root_present { 4 } else { 2 },
            "M1-M3 output usage"
        );
    }
}
