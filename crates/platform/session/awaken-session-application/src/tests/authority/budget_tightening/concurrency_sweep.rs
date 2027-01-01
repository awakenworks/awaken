//! First-call `SQLSTATE 40001` / `NotApplied` fault-injection sweep, seeded DST
//! multi-task concurrency simulation, and stateful `proptest` reference model
//! for Session budget admission, tightening, replay, and activity CAS verbs.

use super::*;
use crate::SessionRootCommit;
use awaken_reliability_testkit::{FirstFaultInjector, ScheduledFault, SeededFaultSchedule};
use awaken_session_contract::{SessionMutation, SessionMutationResult};
use awaken_session_types::SessionRevision;
use proptest::prelude::*;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

/// Test decorator that deterministically injects `NotApplied` (simulating a
/// PostgreSQL `SQLSTATE 40001` / `40P01` abort on `managed_session FOR UPDATE`)
/// on the first `N` commit attempts before delegating to the real Root CAS.
struct FirstNotAppliedCommit<'a> {
    app: &'a SessionApplication,
    injector: FirstFaultInjector,
}

impl<'a> FirstNotAppliedCommit<'a> {
    fn new(app: &'a SessionApplication, count: usize) -> Self {
        Self {
            app,
            injector: FirstFaultInjector::inject_first(count),
        }
    }
}

#[async_trait::async_trait]
impl SessionRootCommit for FirstNotAppliedCommit<'_> {
    async fn validate_claim(&self) -> Result<(), SessionMutationError> {
        self.app.mutations().validate_claim().await
    }

    async fn commit(
        &self,
        owner_scope: &str,
        mutation: SessionMutation,
    ) -> Result<SessionMutationResult, SessionMutationError> {
        if self.injector.should_inject() {
            return Err(SessionMutationError::NotApplied(
                "injected SQLSTATE 40001 serialization conflict".into(),
            ));
        }
        self.app.mutations().commit(owner_scope, mutation).await
    }

    async fn validate(
        &self,
        session_id: &SessionId,
        revision: SessionRevision,
    ) -> Result<bool, SessionMutationError> {
        self.app.mutations().validate(session_id, revision).await
    }
}

/// Deterministic seeded fault-injection decorator for DST multi-task runs.
struct SeededFaultCommit {
    app: Arc<SessionApplication>,
    schedule: Arc<SeededFaultSchedule>,
    injected_faults: AtomicUsize,
}

#[async_trait::async_trait]
impl SessionRootCommit for SeededFaultCommit {
    async fn validate_claim(&self) -> Result<(), SessionMutationError> {
        self.app.mutations().validate_claim().await
    }

    async fn commit(
        &self,
        owner_scope: &str,
        mutation: SessionMutation,
    ) -> Result<SessionMutationResult, SessionMutationError> {
        match self.schedule.next_fault() {
            ScheduledFault::Proceed => {}
            ScheduledFault::YieldThenProceed => tokio::task::yield_now().await,
            ScheduledFault::InjectSerializationConflict => {
                self.injected_faults.fetch_add(1, Ordering::Relaxed);
                tokio::task::yield_now().await;
                return Err(SessionMutationError::NotApplied(format!(
                    "seeded SQLSTATE 40001 (seed={})",
                    self.schedule.seed()
                )));
            }
            ScheduledFault::InjectDeadlock => {
                self.injected_faults.fetch_add(1, Ordering::Relaxed);
                tokio::task::yield_now().await;
                return Err(SessionMutationError::NotApplied(format!(
                    "seeded SQLSTATE 40P01 (seed={})",
                    self.schedule.seed()
                )));
            }
        }
        self.app.mutations().commit(owner_scope, mutation).await
    }

    async fn validate(
        &self,
        session_id: &SessionId,
        revision: SessionRevision,
    ) -> Result<bool, SessionMutationError> {
        self.app.mutations().validate(session_id, revision).await
    }
}

#[tokio::test]
async fn first_not_applied_sweep_covers_core_session_verbs() {
    // Fault-injection sweep: EVERY core Session CAS verb that can execute under
    // PostgreSQL REPEATABLE READ receives a guaranteed SQLSTATE 40001 NotApplied
    // on its first write and must retry cleanly without surfacing a failure.
    let sid_str = "sweep-first-40001";
    let (repo, runtime, app) = fixture(&[(sid_str, "idle")]).await;
    let sid = SessionId::from(sid_str);
    let thread = ThreadId(sid_str.into());
    let run = RunId(format!("{sid_str}-run"));

    // 1. reconcile_managed_budget_usage_with_commit
    let commit1 = FirstNotAppliedCommit::new(&app, 1);
    let settled = app
        .lifecycle()
        .reconcile_managed_budget_usage_with_commit(&sid, "sweep-op-1", usage(10_000), &commit1)
        .await
        .expect("reconcile_managed_budget_usage_with_commit must recover from first NotApplied");
    assert_eq!(commit1.injector.injected_count(), 1);
    assert_eq!(
        settled.session.usage_cursor.by_model["model"].input_tokens,
        10_000
    );

    // 2. admit_session_model_request_with_commit
    runtime.set_root_usage(usage(20_000));
    let commit2 = FirstNotAppliedCommit::new(&app, 1);
    let allowed = app
        .coordination
        .admit_session_model_request_with_commit(&sid, &thread, &run, &commit2)
        .await
        .expect("admit_session_model_request_with_commit must recover from first NotApplied");
    assert!(allowed);
    assert_eq!(commit2.injector.injected_count(), 1);
    assert_eq!(
        repo.get(&sid).await.unwrap().usage_cursor.by_model["model"].input_tokens,
        20_000
    );

    // 3. begin_activity_for_operation_with_policy_using preserves Q1 on direct
    //    NotApplied (pre-commit outage -> session_run_not_admitted immediately)
    //    while retrying Conflict (emitted by RootGate on REPEATABLE READ 40001).
    let commit3 = FirstNotAppliedCommit::new(&app, 1);
    let activity_op = awaken_session_execution_contract::session_run_activity_operation_id(
        &sid,
        &RunId("sweep-activity-run".into()),
    );
    let q1_err = app
        .activities
        .begin_activity_for_operation_with_policy_using(
            &sid,
            &activity_op,
            false,
            None,
            None,
            Some((&thread, &run)),
            &commit3,
        )
        .await
        .expect_err("begin_activity_for_operation must preserve Q1 NotApplied refusal");
    assert_eq!(commit3.injector.injected_count(), 1);
    assert!(matches!(q1_err, crate::SessionActivityError::NotApplied(_)));
    let (after_activity, epoch) = app
        .activities
        .begin_activity_for_operation_with_policy_using(
            &sid,
            &activity_op,
            false,
            None,
            None,
            Some((&thread, &run)),
            &commit3,
        )
        .await
        .expect("exact same-operation retry after Q1 NotApplied admits once");
    assert_eq!(after_activity.revision.0, epoch);
}

#[test]
fn seeded_dst_concurrent_parent_child_budget_and_not_applied_simulation() {
    // Deterministic Simulation Test (DST): single-threaded Tokio executor with
    // seeded interleaving yields + 40001/40P01 injection across concurrent
    // parent/child model admissions and dynamic budget tightening.
    // Reproduces identically via `AWAKEN_DST_SEED=<seed>`.
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();

    for seed in SeededFaultSchedule::seeds_from_env_or(16) {
        rt.block_on(async {
            let sid_str = format!("dst-session-{seed}");
            let (repo, runtime, app) = fixture(&[(sid_str.as_str(), "idle")]).await;
            let sid = SessionId::from(sid_str.as_str());
            let thread = ThreadId(sid_str.clone());
            let run = RunId(format!("{sid_str}-run"));

            let app = Arc::new(app);
            // Allow up to 1 consecutive fault so bounded ROOT_CAS_ATTEMPTS=3
            // always has headroom for both fault recovery and sibling CAS races.
            let schedule = Arc::new(SeededFaultSchedule::new(seed, 40, 25, 15, 1));
            let commit = Arc::new(SeededFaultCommit {
                app: app.clone(),
                schedule: schedule.clone(),
                injected_faults: AtomicUsize::new(0),
            });

            // Model real additive committed usage across concurrent parent and
            // child threads: each turn increases its own thread's committed
            // tokens, and the committed Session total is always monotonic
            // (`parent + child`) even as the two threads interleave.
            let committed_total = Arc::new(std::sync::atomic::AtomicU64::new(0));
            let app_a = app.coordination.clone();
            let app_b = app.coordination.clone();
            let runtime_a = runtime.clone();
            let runtime_b = runtime.clone();
            let total_a = committed_total.clone();
            let total_b = committed_total.clone();
            let commit_a = commit.clone();
            let commit_b = commit.clone();
            let sid_a = sid.clone();
            let sid_b = sid.clone();
            let thread_a = thread.clone();
            let thread_b = thread.clone();
            let run_a = run.clone();
            let run_b = run.clone();

            let task_a = tokio::spawn(async move {
                for step in 1..=3u64 {
                    let next = total_a.fetch_add(10_000, Ordering::SeqCst) + 10_000;
                    runtime_a.set_root_usage(usage(next));
                    tokio::task::yield_now().await;
                    app_a
                        .admit_session_model_request_with_commit(
                            &sid_a,
                            &thread_a,
                            &run_a,
                            commit_a.as_ref(),
                        )
                        .await
                        .unwrap_or_else(|err| {
                            panic!(
                                "AWAKEN_DST_SEED={seed} task_a turn {step} failed unexpectedly: {err}"
                            )
                        });
                }
            });

            let task_b = tokio::spawn(async move {
                for step in 1..=3u64 {
                    let next = total_b.fetch_add(10_000, Ordering::SeqCst) + 10_000;
                    runtime_b.set_root_usage(usage(next));
                    tokio::task::yield_now().await;
                    app_b
                        .admit_session_model_request_with_commit(
                            &sid_b,
                            &thread_b,
                            &run_b,
                            commit_b.as_ref(),
                        )
                        .await
                        .unwrap_or_else(|err| {
                            panic!(
                                "AWAKEN_DST_SEED={seed} task_b turn {step} failed unexpectedly: {err}"
                            )
                        });
                }
            });

            let (res_a, res_b) = tokio::join!(task_a, task_b);
            res_a.unwrap_or_else(|e| panic!("AWAKEN_DST_SEED={seed} task_a panicked: {e}"));
            res_b.unwrap_or_else(|e| panic!("AWAKEN_DST_SEED={seed} task_b panicked: {e}"));

            let final_root = repo.get(&sid).await.unwrap();
            let final_tokens = final_root.usage_cursor.by_model["model"].input_tokens;
            assert_eq!(
                final_tokens, 60_000,
                "AWAKEN_DST_SEED={seed}: final usage cursor must equal additive parent+child total"
            );
            assert!(
                final_root.budget.reach_transitions().len() <= 1,
                "AWAKEN_DST_SEED={seed}: budget reach transition may fire at most once"
            );
        });
    }
}

#[test]
fn stateful_proptest_session_budget_concurrency_preserves_monotonicity_and_cap() {
    // Stateful property-based test over Session budget concurrency.
    // Reference model tracks:
    //   - `total_tokens`: monotonically non-decreasing committed thread tokens
    //   - `committed_cursor`: highest cursor settled onto managed_session Root
    //   - `cap_minor`: current dynamic budget cap (10_000 tokens = 1 minor)
    //   - `last_settled`: optional `(op_id, tokens)` for idempotent replay
    #[derive(Clone, Debug)]
    enum Step {
        AdvanceUsage(u64),
        AdmitModelRequest,
        ConcurrentSiblingRaceDuringAdmit(u64),
        TightenBudget(u64),
        DirectUnseenRewind,
        ReplayLastSettled,
    }

    let step_strategy = prop_oneof![
        (1u64..=3u64).prop_map(|k| Step::AdvanceUsage(k * 10_000)),
        Just(Step::AdmitModelRequest),
        (1u64..=2u64).prop_map(|k| Step::ConcurrentSiblingRaceDuringAdmit(k * 10_000)),
        prop_oneof![Just(8u64), Just(5u64), Just(3u64)].prop_map(Step::TightenBudget),
        Just(Step::DirectUnseenRewind),
        Just(Step::ReplayLastSettled),
    ];

    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();

    proptest!(ProptestConfig::with_cases(24), |(steps in prop::collection::vec(step_strategy, 6..=14))| {
        rt.block_on(async {
            let sid_str = "pbt-budget-session";
            let (repo, runtime, app) = fixture(&[(sid_str, "idle")]).await;
            let sid = SessionId::from(sid_str);
            let thread = ThreadId(sid_str.into());
            let run = RunId(format!("{sid_str}-run"));

            let mut total_tokens: u64 = 0;
            let mut committed_cursor: u64 = 0;
            let mut cap_minor: u64 = CREATION_LIMIT_MINOR;
            let mut last_settled: Option<(String, u64)> = None;
            let mut op_seq: u64 = 0;

            for step in steps {
                match step {
                    Step::AdvanceUsage(delta) => {
                        total_tokens = total_tokens.saturating_add(delta);
                        runtime.set_root_usage(usage(total_tokens));
                    }
                    Step::AdmitModelRequest => {
                        let commit = FirstNotAppliedCommit::new(&app, 1);
                        let allowed = app
                            .coordination
                            .admit_session_model_request_with_commit(&sid, &thread, &run, &commit)
                            .await
                            .expect("admit_session_model_request never fails on transient NotApplied");
                        committed_cursor = committed_cursor.max(total_tokens);
                        let expected_allowed = (committed_cursor / 10_000) < cap_minor;
                        prop_assert_eq!(allowed, expected_allowed);
                    }
                    Step::ConcurrentSiblingRaceDuringAdmit(sibling_delta) => {
                        // A concurrent sibling advances committed usage and Root
                        // between this caller's initial read and its Root CAS.
                        let next_total = total_tokens.saturating_add(sibling_delta);
                        op_seq += 1;
                        let sibling_op = format!("pbt-sibling-{op_seq}");
                        struct SiblingRaceCommit<'a> {
                            app: &'a SessionApplication,
                            runtime: &'a RecordingBoundaryBudgetRuntime,
                            sid: SessionId,
                            next_total: u64,
                            sibling_op: String,
                            fired: AtomicUsize,
                        }
                        #[async_trait::async_trait]
                        impl SessionRootCommit for SiblingRaceCommit<'_> {
                            async fn validate_claim(&self) -> Result<(), SessionMutationError> {
                                self.app.mutations().validate_claim().await
                            }
                            async fn commit(
                                &self,
                                owner_scope: &str,
                                mutation: SessionMutation,
                            ) -> Result<SessionMutationResult, SessionMutationError> {
                                if self.fired.fetch_add(1, Ordering::SeqCst) == 0 {
                                    self.runtime.set_root_usage(usage(self.next_total));
                                    self.app
                                        .lifecycle()
                                        .reconcile_managed_budget_usage(
                                            &self.sid,
                                            &self.sibling_op,
                                            usage(self.next_total),
                                        )
                                        .await
                                        .expect("sibling commit succeeds");
                                }
                                self.app.mutations().commit(owner_scope, mutation).await
                            }
                            async fn validate(
                                &self,
                                session_id: &SessionId,
                                revision: SessionRevision,
                            ) -> Result<bool, SessionMutationError> {
                                self.app.mutations().validate(session_id, revision).await
                            }
                        }
                        let race_commit = SiblingRaceCommit {
                            app: &app,
                            runtime: runtime.as_ref(),
                            sid: sid.clone(),
                            next_total,
                            sibling_op: sibling_op.clone(),
                            fired: AtomicUsize::new(0),
                        };
                        let allowed = app
                            .coordination
                            .admit_session_model_request_with_commit(
                                &sid,
                                &thread,
                                &run,
                                &race_commit,
                            )
                            .await
                            .expect("concurrent sibling usage advance refreshes cleanly");
                        if race_commit.fired.load(Ordering::SeqCst) > 0 {
                            total_tokens = next_total;
                            last_settled = Some((sibling_op, next_total));
                        }
                        committed_cursor = committed_cursor.max(total_tokens);
                        let expected_allowed = (committed_cursor / 10_000) < cap_minor;
                        prop_assert_eq!(allowed, expected_allowed);
                    }
                    Step::TightenBudget(new_cap) => {
                        if new_cap < cap_minor {
                            op_seq += 1;
                            let key = format!("pbt-tighten-{op_seq}");
                            let cmd = SessionUpdateCommand {
                                title: None,
                                metadata: None,
                                budget: Some(SessionFieldUpdate::Replace(new_cap)),
                                tools: None,
                                mcp_update: None,
                                idempotency_key: Some(key.clone()),
                                request_fingerprint: awaken_agent_contract::stable_fingerprint(&(
                                    new_cap,
                                    key,
                                )),
                                if_match: None,
                            };
                            let _ = app.update_commands().update_session(&sid, cmd).await;
                            let current = repo.get(&sid).await.unwrap();
                            if let Some(applied_cap) = current.budget.max_list_cost_minor() {
                                cap_minor = applied_cap;
                            }
                        }
                    }
                    Step::DirectUnseenRewind => {
                        if committed_cursor >= 10_000 {
                            op_seq += 1;
                            let err = app
                                .lifecycle()
                                .reconcile_managed_budget_usage(
                                    &sid,
                                    &format!("pbt-unseen-rewind-{op_seq}"),
                                    usage(committed_cursor - 5_000),
                                )
                                .await
                                .unwrap_err();
                            prop_assert!(
                                matches!(err, SessionMutationError::StaleUsageObservation(_)),
                                "I2 direct unseen rewind must fail closed: {err:?}"
                            );
                        }
                    }
                    Step::ReplayLastSettled => {
                        if let Some((ref op_id, tokens)) = last_settled {
                            let before_rev = repo.get(&sid).await.unwrap().revision;
                            let replay = app
                                .lifecycle()
                                .reconcile_managed_budget_usage(&sid, op_id, usage(tokens))
                                .await
                                .expect("exact prior receipt replays cleanly even after later commits");
                            prop_assert!(!replay.reached_now);
                            prop_assert_eq!(repo.get(&sid).await.unwrap().revision, before_rev);
                        }
                    }
                }

                // Universal invariants after EVERY step:
                let current = repo.get(&sid).await.unwrap();
                let observed_tokens = current
                    .usage_cursor
                    .by_model
                    .get("model")
                    .map(|m| m.input_tokens)
                    .unwrap_or(0);
                prop_assert!(
                    observed_tokens >= committed_cursor,
                    "usage_cursor must never move backwards: observed={observed_tokens} < {committed_cursor}"
                );
                committed_cursor = observed_tokens;
                prop_assert!(
                    current.budget.reach_transitions().len() <= 1,
                    "budget reach transition must record at most once"
                );
            }
            Ok(())
        })?;
    });
}
