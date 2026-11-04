//! Actual process-paired model reads and budget completion, without inference.
use super::*;
use awaken_agent_contract::agent::message::{Id as MessageId, Message, Role};
use awaken_agent_contract::agent::run::EndCause;
use awaken_agent_contract::thread::commit::RunDisposition;
use awaken_agent_contract::thread::commit::operation::{
    CommitOperation, CommitOperationId, commit_payload_hash,
};
use awaken_agent_contract::thread::usage::{THREAD_USAGE_STATE_KEY, ThreadUsage};
use awaken_dispatch::{
    Claimed, ClaimedCommitCommand, DispatchCommitAuthority as _, DispatchOutcome,
    DispatchSettlement as _, SettleOutcome,
};
use awaken_session_execution_contract::RetainedSessionAgentCoordination as _;

pub(super) fn budget(limit: u64) -> awaken_session_contract::SessionBudgetState {
    // The same exact arithmetic as the original budget-tightening owner:
    // 10_000 input tokens cost one minor unit. This is an authored frozen price
    // snapshot, not a second pricing service or a provider billing assertion.
    awaken_session_contract::SessionBudgetState::active(
        limit,
        awaken_session_contract::ManagedListPriceSnapshot {
            snapshot_id: "pg-model-prices-v1".into(),
            version: 1,
            effective_at_unix_ms: 1,
            arithmetic_version: 1,
            model_rates: std::collections::BTreeMap::from([(
                "participant-model".into(),
                awaken_session_contract::ManagedTokenListRates {
                    input_micros_per_million: 1_000_000,
                    ..Default::default()
                },
            )]),
            runtime_rates: Default::default(),
            fingerprint: "pg-model-prices-v1".into(),
        },
    )
}

struct UsageCommit {
    ordinal: u64,
    version: u64,
    tokens: u64,
    ended: bool,
    messages: Vec<Message>,
}

async fn commit_usage(
    persistence: &awaken_coordinator::CoordinatorPersistence,
    claimed: &Claimed,
    plan: UsageCommit,
) -> u64 {
    let mut usage = ThreadUsage::default();
    usage.record(
        claimed.request.activation.effective_model_ref(),
        awaken_agent_contract::audit::model_request::TokenUsage {
            prompt_tokens: plan.tokens,
            ..Default::default()
        },
    );
    let run = claimed.request.run_id().clone();
    let commit = awaken_agent_contract::ThreadCommit::assemble(
        claimed.request.thread_id().clone(),
        if plan.ended {
            RunDisposition::ended(run.clone(), EndCause::NaturalEnd)
        } else {
            RunDisposition::running(run.clone())
        },
        true,
        plan.messages,
        vec![awaken_agent_contract::agent::state::Command::set(
            awaken_agent_contract::agent::state::Scope::Thread,
            awaken_agent_contract::agent::state::MergePolicy::Commutative,
            THREAD_USAGE_STATE_KEY,
            serde_json::to_value(usage).unwrap(),
        )],
        Vec::new(),
    );
    let receipt = stage(
        "model actual versioned usage commit",
        persistence
            .runtime_authority
            .clone()
            .run_commits()
            .commit_operation(ClaimedCommitCommand {
                claim: RunClaim::from(&claimed.lease),
                operation: CommitOperation {
                    operation_id: CommitOperationId::new(run, plan.ordinal),
                    expected_thread_version: plan.version,
                    payload_hash: commit_payload_hash(&commit).unwrap(),
                    commit,
                },
            }),
    )
    .await;
    receipt.thread_version
}

pub(super) async fn exercise(
    app: &awaken_session_application::SessionApplication,
    persistence: &awaken_coordinator::CoordinatorPersistence,
    control: &WorkerControlClient,
    client: &HttpDispatchQueue,
    identity: &awaken_worker_contract::WorkerIdentity,
    claimed: &Claimed,
    child: bool,
) {
    // Cause/effect table on the actual B same-allocation max1 composition:
    // M1 Running/usage10k + cap3 -> signed read+Root CAS complete, admit true.
    // M2 usage30k + real selected Root write + caller drop -> original Root
    // remains M1, retained scoped reader is closed, no reach transition.
    // M3 same tentative write + PG transaction abort -> release fails; no ACK
    // or completion.finish(), Root still M1. This is an actual aborted finish,
    // not a claim that an unknown COMMIT ACK was simulated.
    // M4 retry on current claim -> denial is committed despite outward false;
    // exact observation replay retains one Root revision/reach transition.
    // M5 Ended root + linked live child/current requester -> usage17k, once.
    // Constraints: no extra pool, physical/model effect, synthetic Ready,
    // alternative budget algorithm, notifier replacement or early callback.
    // Exact hint call counts belong to the original completion-owner tests;
    // these PG rows observe durable Root state and actual resource completion.
    if child {
        child_usage(app, persistence, control, client, identity, claimed).await;
        return;
    }
    let sid = SessionId::from(claimed.request.session_thread_id().0.clone());
    let thread = claimed.request.thread_id();
    let run = claimed.request.run_id();
    let root = app
        .prepare_session_persistence(None)
        .unwrap()
        .repository()
        .unwrap();
    let first = commit_usage(
        persistence,
        claimed,
        UsageCommit {
            ordinal: 0,
            version: 0,
            tokens: 10_000,
            ended: false,
            messages: Vec::new(),
        },
    )
    .await;
    assert!(
        stage(
            "M1 signed model admission reads and commits on cap1",
            control.admit_session_model_request(
                identity,
                &RunClaim::from(&claimed.lease),
                sid.as_str(),
                thread,
                run
            ),
        )
        .await
    );
    let before = stage("M1 committed budget observation", root.get(&sid)).await;
    assert_eq!(
        before.usage_cursor.by_model["participant-model"].input_tokens,
        10_000
    );
    assert!(before.budget.reach_transitions().is_empty());
    commit_usage(
        persistence,
        claimed,
        UsageCommit {
            ordinal: 1,
            version: first,
            tokens: 30_000,
            ended: false,
            messages: Vec::new(),
        },
    )
    .await;
    for poison in [false, true] {
        let claim = RunClaim::from(&claimed.lease);
        let guard = stage(
            "M2/M3 exact original model guard",
            persistence
                .runtime_authority
                .dispatch_store()
                .lock_commit_epoch(&claim),
        )
        .await
        .unwrap();
        let resource = guard.resource_handle().clone();
        let selected = app.prepare_session_persistence(resource.clone()).unwrap();
        let retained = selected.repository().unwrap();
        let completion = stage(
            "M2/M3 original retained budget CAS under same connection",
            app.coordination().admit_claimed_session_model_request(
                &sid,
                thread,
                run,
                selected,
                resource.clone(),
                None,
            ),
        )
        .await;
        let tentative = stage("M2/M3 actual tentative Root", retained.get(&sid)).await;
        assert_eq!(tentative.budget.reach_transitions().len(), 1);
        assert_eq!(
            tentative.usage_cursor.by_model["participant-model"].input_tokens,
            30_000
        );
        if poison {
            let resource = awaken_sql_storage::PgTransactionResource::from_optional(resource)
                .unwrap()
                .unwrap();
            {
                let mut connection = resource
                    .borrow_same_source(persistence.postgres_pool.as_ref().unwrap())
                    .await
                    .unwrap();
                assert!(
                    sqlx::query("SELECT 1 / 0")
                        .execute(&mut *connection)
                        .await
                        .is_err()
                );
            }
            assert!(
                guard.release_after(Ok::<_, ()>(completion)).await.is_err(),
                "M3 no false completion ACK"
            );
        } else {
            drop(completion);
            drop(guard);
        }
        assert!(
            retained.get(&sid).await.is_err(),
            "M2/M3 closed source cannot fallback"
        );
        let unchanged = stage("M2/M3 actual rollback Root", root.get(&sid)).await;
        assert_eq!(unchanged.revision, before.revision);
        assert_eq!(unchanged.usage_cursor, before.usage_cursor);
        assert!(unchanged.budget.reach_transitions().is_empty());
    }
    let mut denied_revision = None;
    for replay in [false, true] {
        assert!(
            !stage(
                "M4 signed denial completes actual Root write",
                control.admit_session_model_request(
                    identity,
                    &RunClaim::from(&claimed.lease),
                    sid.as_str(),
                    thread,
                    run
                ),
            )
            .await
        );
        let committed = stage("M4 committed denial/replay Root", root.get(&sid)).await;
        assert_eq!(committed.budget.reach_transitions().len(), 1);
        assert_eq!(
            committed.usage_cursor.by_model["participant-model"].input_tokens,
            30_000
        );
        // An exact cumulative observation has one receipt and one Root CAS;
        // replay does not use a later wall-time value as a second observation.
        if replay {
            assert_eq!(Some(committed.revision), denied_revision);
        } else {
            denied_revision = Some(committed.revision);
        }
    }
}

async fn child_usage(
    app: &awaken_session_application::SessionApplication,
    persistence: &awaken_coordinator::CoordinatorPersistence,
    control: &WorkerControlClient,
    client: &HttpDispatchQueue,
    identity: &awaken_worker_contract::WorkerIdentity,
    root_claimed: &Claimed,
) {
    let sid = SessionId::from(root_claimed.request.session_thread_id().0.clone());
    let child = awaken_agent_contract::agent::delegation::DelegationId::for_parent_call(
        root_claimed.request.run_id(),
        "pg-advisor-call",
    )
    .child_run_id();
    commit_usage(
        persistence,
        root_claimed,
        UsageCommit {
            ordinal: 0,
            version: 0,
            tokens: 10_000,
            ended: true,
            messages: vec![Message::new(
                MessageId::assistant(root_claimed.request.run_id(), 0),
                Role::Assistant,
                vec![
                    awaken_agent_contract::agent::content::ContentBlock::tool_use(
                        "pg-advisor-call",
                        awaken_runtime_contract::resolved::ADVISOR_TOOL_ID,
                        serde_json::json!({}),
                    ),
                ],
            )],
        },
    )
    .await;
    let dispatch = persistence.runtime_authority.dispatch_store();
    assert_eq!(
        stage(
            "M5 settle actually Ended primary dispatch",
            dispatch.settle(
                root_claimed.request.run_id(),
                root_claimed.lease.epoch(),
                DispatchOutcome::Done,
                &[],
            )
        )
        .await,
        SettleOutcome::Applied
    );
    let request = RunDispatch::new(RunActivation::new(
        child.clone(),
        ThreadId(child.0.clone()),
        root_claimed.request.activation.snapshot.clone(),
        Vec::new(),
    ))
    .for_session(ThreadId(sid.to_string()))
    .with_placement(awaken_dispatch::PlacementRequirements::remote_required())
    .with_worker_codec_requirements();
    stage("M5 original child enqueue", dispatch.enqueue(request)).await;
    // The existing identity's manifest is already registered; the same typed
    // claim endpoint selects the real remote child and issues original Work.
    let claimed = stage(
        "M5 actual child HTTP claim",
        client.claim(&identity.lease_owner(), 60_000, &Default::default()),
    )
    .await
    .unwrap();
    assert_eq!(claimed.request.run_id(), &child);
    assert!(claimed.session_work_authority.is_some());
    commit_usage(
        persistence,
        &claimed,
        UsageCommit {
            ordinal: 0,
            version: 0,
            tokens: 7_000,
            ended: false,
            messages: Vec::new(),
        },
    )
    .await;
    assert!(
        stage(
            "M5 signed live child model gate after root Ended",
            control.admit_session_model_request(
                identity,
                &RunClaim::from(&claimed.lease),
                sid.as_str(),
                claimed.request.thread_id(),
                &child,
            )
        )
        .await
    );
    let root = app
        .prepare_session_persistence(None)
        .unwrap()
        .repository()
        .unwrap();
    let observed = stage("M5 actual Root cumulative usage", root.get(&sid)).await;
    assert_eq!(
        observed.usage_cursor.by_model["participant-model"].input_tokens, 17_000,
        "linked current child counted once"
    );
}
