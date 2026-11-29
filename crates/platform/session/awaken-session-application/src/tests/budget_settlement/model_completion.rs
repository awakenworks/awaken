//! The original retained model producer's one post-completion notification.
use super::super::{
    RecordingBoundaryBudgetRuntime, RecordingEnvironmentSource, application_with_runtime, create,
    persisted,
};
use super::*;
use awaken_agent_contract::agent::{run::RunState, thread::Id as ThreadId};
use awaken_session_application_contract::{LifecycleFactNotifier, SessionPersistenceSource as _};
use awaken_session_execution_contract::RetainedSessionAgentCoordination as _;
use std::sync::atomic::{AtomicUsize, Ordering};

#[derive(Default)]
struct Notifications(AtomicUsize);
impl LifecycleFactNotifier for Notifications {
    fn notify(&self) {
        self.0.fetch_add(1, Ordering::SeqCst);
    }
}

#[tokio::test]
async fn retained_model_completion_notifies_only_when_consumed_and_never_on_receipt_replay() {
    // Cause/effect table on the REAL application producer/budget CAS:
    // N1 usage reaches the frozen cap -> one durable Root transition, returns a
    // denial completion, notification remains 0 while caller owns that value.
    // N2 caller drops value -> 0; N3 consumes original finish(false) -> 1 even
    // though inference is denied. N4 exact budget receipt replay -> no further
    // Root transition or notification in either N2/N3 branch.
    // Ownership consumes the non-Clone value once. This component test does NOT
    // invent a guard-success driver: HTTP's original release_after -> finish
    // sequence owns release/error ordering; PG rows own actual outer rollback.
    // Here None is the explicit ordinary fixture source, whose SQLite commit
    // has already completed. No tentative PG or provider claim is made.
    for finish in [false, true] {
        let store = Arc::new(
            awaken_session_store::SqliteManagedSessionRepository::open_in_memory()
                .await
                .unwrap(),
        );
        let id = SessionId::from(format!("model-completion-{finish}"));
        let thread = ThreadId(id.to_string());
        let mut session = persisted(id.as_str(), false, "idle");
        session.budget = one_minor_budget();
        session
            .install_initial_event_plan(
                awaken_session_contract::SessionInitialEventPlan::compile(
                    &id,
                    format!("initial:{id}"),
                    vec![awaken_session_contract::SessionEventInput::UserMessage {
                        content: vec![awaken_agent_contract::agent::content::ContentBlock::text(
                            "pending model input",
                        )],
                    }],
                )
                .unwrap(),
            )
            .unwrap();
        // N5 starts after the ordinary realization ACK, as the existing Event
        // reconciler fixture does. The installed Root-owned wake is real: use
        // the public execution transition and validate the complete aggregate;
        // never invent an epoch or loosen the repository's activity law.
        session
            .transition_execution(awaken_session_contract::SessionExecutionState::Running)
            .expect("N5 legal post-ACK execution transition");
        awaken_session_contract::SessionAggregate::try_from(session.clone())
            .expect("N5 complete Root and wake activity are consistent before insertion");
        let run = match &session.event_batches[0].events[0].event {
            awaken_session_contract::SessionEventCommand::UserMessage { run_id, .. } => {
                run_id.clone()
            }
            _ => unreachable!("the original initial Event compiler emitted a User input"),
        };
        create(store.as_ref(), session).await;
        let runtime = Arc::new(RecordingBoundaryBudgetRuntime::new(Default::default()));
        runtime.commit_boundary(id.as_str(), &thread, &run, RunState::Running, "");
        runtime.set_root_usage(SessionUsage {
            input_tokens: 10_000,
            by_model: BTreeMap::from([(
                "model".into(),
                SessionModelUsage {
                    input_tokens: 10_000,
                    ..Default::default()
                },
            )]),
            ..Default::default()
        });
        let app = application_with_runtime(
            runtime,
            store.clone(),
            Arc::new(RecordingEnvironmentSource::default()),
        );
        let notifications = Arc::new(Notifications::default());
        app.lifecycle().set_notifier(notifications.clone()).unwrap();
        // N5 actual unanchored User input => reconciliation is needed. Its
        // existing lifecycle signal, independently of the fact notifier, must
        // remain pending before/dropped completion and wake only after finish.
        let lifecycle = app.lifecycle();
        let wake = lifecycle.notified();
        tokio::pin!(wake);
        let mut context = std::task::Context::from_waker(std::task::Waker::noop());
        assert!(
            std::future::Future::poll(wake.as_mut(), &mut context).is_pending(),
            "N5 no preexisting wake"
        );
        let completion = app
            .coordination()
            .admit_claimed_session_model_request(
                &id,
                &thread,
                &run,
                app.prepare_session_persistence(None).unwrap(),
                None,
                None,
            )
            .await
            .unwrap();
        let committed = store.get(&id).await.unwrap();
        assert!(!committed.budget.can_admit_model_request());
        assert_eq!(committed.budget.reach_transitions().len(), 1);
        assert_eq!(
            notifications.0.load(Ordering::SeqCst),
            0,
            "N1 producer emits no premature hint"
        );
        assert!(
            std::future::Future::poll(wake.as_mut(), &mut context).is_pending(),
            "N5 producer defers reconciliation too"
        );
        if finish {
            assert!(
                !completion.finish(),
                "N3 denial still consumes its committed hint"
            );
        } else {
            drop(completion);
        }
        assert_eq!(
            std::future::Future::poll(wake.as_mut(), &mut context).is_ready(),
            finish,
            "N5 finish wakes; drop is silent"
        );
        let expected = usize::from(finish);
        assert_eq!(notifications.0.load(Ordering::SeqCst), expected, "N2/N3");
        let replay = app
            .coordination()
            .admit_claimed_session_model_request(
                &id,
                &thread,
                &run,
                app.prepare_session_persistence(None).unwrap(),
                None,
                None,
            )
            .await
            .unwrap();
        assert!(!replay.finish(), "N4 exact durable denial");
        assert_eq!(
            notifications.0.load(Ordering::SeqCst),
            expected,
            "N4 replay cannot create a second hint"
        );
        assert_eq!(
            store.get(&id).await.unwrap(),
            committed,
            "N4 exact receipt is a Root stutter"
        );
    }
}
