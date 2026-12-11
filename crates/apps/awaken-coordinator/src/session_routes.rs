// @formal surface requirement=protocol.adapters.adapter_projection
// @formal reason: Existing native scope/error or route assembly projection, without a second Session or authorization owner.
//! Assemble profiled and native Session read routes over their original owners.
use crate::{WorkerTransportBuildError, awaken_extensions, session_read_extensions};
use awaken_protocol_managed::ManagedState;
use awaken_session_application::SessionApplication;
use axum::Router;
use std::sync::Arc;
pub(super) fn session_extensions(
    managed: Arc<ManagedState>,
    sessions: Arc<SessionApplication>,
    dispatch: Arc<awaken_dispatch_erasure::AnyCoordinatorDispatch>,
    directory: Arc<dyn awaken_worker_registry::WorkerDirectory>,
    clock: Arc<dyn awaken_time::WallClock>,
) -> Result<Router, WorkerTransportBuildError> {
    let operator = awaken_protocol_managed::profiled_session_run_operator_router(
        managed.clone(),
        sessions.event_batches(),
    )
    .map_err(|error| WorkerTransportBuildError::Dispatch(error.into()))?;
    let session_extensions = awaken_extensions::profiled_session_router(
        awaken_protocol_managed::create_profiled_session,
    )
    .merge(awaken_extensions::profiled_session_run_router(
        awaken_protocol_managed::submit_profiled_session_run,
    ))
    .merge(awaken_extensions::profiled_session_run_events_router(
        awaken_protocol_managed::get_profiled_session_run_events,
    ))
    .merge(awaken_extensions::profiled_session_run_resume_router(
        awaken_protocol_managed::resume_profiled_session_run,
    ))
    .merge(
        awaken_extensions::profiled_session_run_reply_receipt_router(
            awaken_protocol_managed::get_profiled_session_run_reply_receipt,
        ),
    )
    .merge(awaken_extensions::session_event_batch_receipt_router(
        awaken_protocol_managed::get_session_event_batch_receipt,
    ))
    .merge(awaken_extensions::profiled_session_run_cancel_router(
        awaken_protocol_managed::cancel_profiled_session_run,
    ))
    .merge(awaken_extensions::profiled_session_release_router(
        awaken_protocol_managed::release_profiled_session,
    ))
    .merge(session_read_extensions())
    .with_state(managed)
    .merge(operator);
    let reads = crate::session_run_dispatch_reads(&sessions, dispatch, directory, clock.clone())
        .map_err(|error| WorkerTransportBuildError::Dispatch(error.into()))?;
    Ok(session_extensions
        .merge(awaken_protocol_awaken::session_run_dispatch_router(reads))
        .merge(crate::session_sandbox_control::router(sessions, clock)))
}

#[cfg(test)]
mod exact_cancel_tests {
    use super::*;
    use awaken_agent_contract::agent::run::{EndCause, Id as RunId, RunState};
    use awaken_agent_contract::{
        RunLifecycleCursor, RunLifecycleEvent, RunLifecycleEventKind, ThreadId,
    };
    use awaken_protocol_managed_testkit::{
        RehydrateFake, create_session_fixture, environment_fixture, sample_persisted,
    };
    use awaken_session_execution_contract::SessionExecutionRoles;
    use axum::{
        body::Body,
        http::{Request, StatusCode},
    };
    use tower::ServiceExt as _;

    struct Fixture {
        managed: Arc<ManagedState>,
        sessions: Arc<SessionApplication>,
        dispatch: Arc<awaken_dispatch_erasure::AnyCoordinatorDispatch>,
        directory: Arc<dyn awaken_worker_registry::WorkerDirectory>,
        clock: Arc<dyn awaken_time::WallClock>,
        repository: Arc<dyn awaken_session_application::SessionStore>,
        runtime: Arc<RehydrateFake>,
    }

    async fn fixture(cause: EndCause) -> Fixture {
        fixture_with_state(RunState::Ended(cause)).await
    }

    async fn fixture_with_state(state: RunState) -> Fixture {
        let clock: Arc<dyn awaken_time::WallClock> =
            Arc::new(awaken_lease_testkit::ManualClock::new(10));
        let directory: Arc<dyn awaken_worker_registry::WorkerDirectory> =
            Arc::new(awaken_worker_registry::MemoryWorkerDirectory::new());
        let dispatch = Arc::new(
            awaken_dispatch_erasure::AnyCoordinatorDispatch::from_durable_dispatch(Arc::new(
                awaken_dispatch::MemoryDispatchStore::new(clock.clone()),
            )),
        );
        let repo = awaken_protocol_managed_testkit::ephemeral_session_repository().await;
        let mut root = sample_persisted("exact-owner");
        let awaken_session_configuration_contract::SessionBaselineState::Frozen(ref mut baseline) =
            root.baseline
        else {
            panic!("frozen fixture")
        };
        baseline.mutation_policy =
            awaken_session_configuration_contract::resource::SessionMutationPolicy::Frozen;
        create_session_fixture(repo.as_ref(), "workspace", root).await;
        let runtime = Arc::new(RehydrateFake::default());
        runtime.lifecycle.lock().push(RunLifecycleEvent {
            cursor: RunLifecycleCursor(1000),
            source_commit_cursor: 1,
            thread_id: ThreadId("exact-owner".into()),
            run_id: RunId("target".into()),
            kind: match &state {
                RunState::Ended(EndCause::Cancelled) => RunLifecycleEventKind::Cancelled,
                RunState::Ended(_) => RunLifecycleEventKind::Completed,
                RunState::Running => RunLifecycleEventKind::Running,
                _ => panic!("fixture models only Running or Ended"),
            },
            state,
            await_reason: None,
        });
        let probe = Arc::new(awaken_session_application::ExecutionObservationProbe::default());
        let sessions = Arc::new(
            awaken_session_application::SessionApplicationBuilder::new(
                SessionExecutionRoles::colocated(runtime.clone(), runtime.clone()),
                awaken_session_application::SessionPersistence::new(repo.clone(), clock.clone()),
                environment_fixture(clock.clone()).execution,
                awaken_session_application::SessionExecutionAdmission::new(
                    dispatch.clone(),
                    directory.clone(),
                    probe,
                ),
                Arc::new(awaken_ext_builtin_tools::WebToolConfigurationCompiler),
            )
            .build()
            .unwrap(),
        );
        let managed = Arc::new(ManagedState::from_application(
            sessions.clone(),
            Default::default(),
        ));
        Fixture {
            managed,
            sessions,
            dispatch,
            directory,
            clock,
            repository: repo,
            runtime,
        }
    }

    impl Fixture {
        async fn reserve_operator_target(&self, durable: bool) {
            use awaken_dispatch_contract::SessionRunReservations as _;
            let activation = awaken_runtime_contract::RunActivation::new(
                RunId("target".into()),
                ThreadId("exact-owner".into()),
                awaken_runtime_contract::ExecutableAgentSnapshot::builder("test-agent")
                    .model(
                        awaken_runtime_contract::ModelBinding::parse("test", "model", "native")
                            .expect("valid Native fixture binding"),
                    )
                    .build(),
                vec![awaken_agent_contract::agent::message::Message::text(
                    awaken_agent_contract::agent::message::Id("original-task".into()),
                    awaken_agent_contract::agent::message::Role::User,
                    "original task",
                )],
            );
            let command = awaken_session_execution_contract::AdmitSessionRun {
                session_id: awaken_session_types::SessionId::from("exact-owner"),
                agent_id: activation.snapshot.root_agent_id.0.clone(),
                operation_id: "original-start".into(),
                run_id: activation.run_id.clone(),
                messages: activation.input.clone(),
                data_subject_id: None,
                traceparent: None,
                execution_requirements: Default::default(),
                replacement: Default::default(),
                private_task_input: None,
            };
            let mut request = awaken_dispatch_contract::RunDispatch::new(activation)
                .for_session(ThreadId("exact-owner".into()))
                .with_session_command_fingerprint(command.command_fingerprint())
                .with_placement(awaken_worker_contract::PlacementRequirements::remote_required())
                .with_worker_codec_requirements();
            if durable {
                request = request.with_durable_operator_requirements();
            }
            self.dispatch
                .reserve_session_run(request, 30_000)
                .await
                .unwrap();
        }

        async fn persisted_root(&self) -> awaken_session_contract::PersistedSession {
            awaken_session_contract::SessionRepositoryReads::get(
                self.repository.as_ref(),
                &awaken_session_types::SessionId::from("exact-owner"),
            )
            .await
            .unwrap()
        }

        async fn root(&self) -> serde_json::Value {
            serde_json::to_value(self.persisted_root().await).unwrap()
        }

        async fn operator_http(
            &self,
            scope: Option<&str>,
            run: &str,
            body: serde_json::Value,
        ) -> (StatusCode, serde_json::Value) {
            let mut request =
                Request::post(format!("/v1/awaken/sessions/exact-owner/runs/{run}/inputs"))
                    .header("content-type", "application/json")
                    .body(Body::from(serde_json::to_vec(&body).unwrap()))
                    .unwrap();
            if let Some(scope) = scope {
                request.extensions_mut().insert(
                    awaken_runtime_contract::runs::scope::WorkspaceScope(scope.into()),
                );
            }
            let response = self.router().oneshot(request).await.unwrap();
            let status = response.status();
            let bytes = axum::body::to_bytes(response.into_body(), 16_384)
                .await
                .unwrap();
            (status, serde_json::from_slice(&bytes).unwrap())
        }

        fn router(&self) -> Router {
            session_extensions(
                self.managed.clone(),
                self.sessions.clone(),
                self.dispatch.clone(),
                self.directory.clone(),
                self.clock.clone(),
            )
            .expect("one exact-cancel route assembly")
        }
    }

    #[tokio::test]
    async fn operator_mount_requires_actual_event_and_profiled_role_sources() {
        // OP1 same actual Event/Profiled roles -> bound router; OP2 foreign
        // Event handler source or equally typed foreign Profiled source ->
        // refuse before any request/effect. No neighboring App substitutes.
        let f = fixture(EndCause::Cancelled).await;
        let foreign = fixture(EndCause::Cancelled).await;
        assert!(
            awaken_protocol_managed::profiled_session_run_operator_router(
                f.managed.clone(),
                f.sessions.event_batches()
            )
            .is_ok()
        );
        assert!(
            awaken_protocol_managed::profiled_session_run_operator_router(
                foreign.managed,
                f.sessions.event_batches()
            )
            .is_err()
        );
        let foreign_profiled: Arc<dyn awaken_session_application::ProfiledSessionCommands> =
            foreign.sessions.run_admissions();
        assert!(
            f.sessions
                .event_batches()
                .verify_profiled_operator_source(&foreign_profiled)
                .is_err()
        );
    }

    #[tokio::test]
    async fn profiled_operator_http_preserves_real_root_receipts_and_complete_intent_replay() {
        // H1 exact frozen Native target + Guidance/Pause -> one real Root
        // operation each, four-coordinate intake receipt, no Applied claim.
        // H2 modeled response loss + terminal target -> exact same body/key recovers
        // the original receipt before mutable capability/liveness admission.
        // H3 changed text/kind under the same key -> conflict, zero Root write.
        // This drives the actual mounted HTTP handler/App/Root/Dispatch read;
        // RehydrateFake supplies Thread membership, not execution/provider proof.
        let f = fixture_with_state(RunState::Running).await;
        f.reserve_operator_target(true).await;
        let guidance = serde_json::json!({
            "message_id":"original-message",
            "input":{"kind":"guidance","text":"  Keep 9007199254740993.\n    Preserve indentation.\n "}
        });
        let pause = serde_json::json!({"message_id":"original-pause","input":{"kind":"pause"}});
        let mut receipts = Vec::new();
        for body in [&guidance, &pause] {
            let (status, receipt) = f
                .operator_http(Some("workspace"), "target", body.clone())
                .await;
            assert_eq!(status, StatusCode::OK, "H1 {receipt}");
            assert_eq!(receipt["session_id"], "exact-owner", "H1");
            assert_eq!(receipt["run_id"], "target", "H1");
            assert_eq!(receipt["message_id"], body["message_id"], "H1");
            assert_eq!(receipt.as_object().unwrap().len(), 4, "H1 intake only");
            let root = f.persisted_root().await;
            let accepted = awaken_session_contract::accepted_session_operator_inputs(
                &root.session_id,
                &RunId("target".into()),
                &root.event_batches,
            )
            .unwrap();
            let original = accepted
                .iter()
                .find(|source| source.message_id() == body["message_id"].as_str())
                .expect("H1 actual accepted Root member");
            assert_eq!(
                receipt["operation_id"],
                original.input().operation_id,
                "H1 actual Root reference"
            );
            assert_eq!(
                original.input().input,
                serde_json::from_value::<awaken_agent_contract::agent::operator_input::OperatorInput>(body["input"].clone()).unwrap(),
                "H1 exact original body, including whitespace"
            );
            receipts.push(receipt);
        }
        let retained = f.root().await;
        f.runtime.lifecycle.lock()[0].state = RunState::Ended(EndCause::NaturalEnd);
        f.runtime.lifecycle.lock()[0].kind = RunLifecycleEventKind::Completed;
        for (body, receipt) in [(&guidance, &receipts[0]), (&pause, &receipts[1])] {
            let (status, replay) = f
                .operator_http(Some("workspace"), "target", body.clone())
                .await;
            assert_eq!(status, StatusCode::OK, "H2 {replay}");
            assert_eq!(&replay, receipt, "H2 original immutable receipt");
            assert_eq!(f.root().await, retained, "H2 zero Root mutation");
        }
        for input in [
            serde_json::json!({"kind":"guidance","text":"changed"}),
            serde_json::json!({"kind":"pause"}),
        ] {
            let (status, problem) = f
                .operator_http(
                    Some("workspace"),
                    "target",
                    serde_json::json!({
                        "message_id":"original-message", "input":input,
                    }),
                )
                .await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "H3 {problem}");
            assert_eq!(
                problem["error"]["code"], "idempotency_conflict",
                "H3 classified original conflict"
            );
            assert_eq!(f.root().await, retained, "H3 zero Root mutation");
        }
    }

    #[tokio::test]
    async fn profiled_operator_http_refuses_scope_body_and_uninstalled_targets_without_root_writes()
    {
        // H4 missing/foreign Workspace or foreign Run -> no intake.
        // H5 malformed/empty/authority-bearing payload -> closed body refusal.
        // H6 an old frozen row without reader/leaf demand -> Unsupported.
        // Every refusal preserves the complete original Root. Scope validation
        // is real trusted-edge authorization; no body selector grants authority.
        let f = fixture_with_state(RunState::Running).await;
        f.reserve_operator_target(true).await;
        let before = f.root().await;
        let valid = serde_json::json!({"message_id":"new-message","input":{"kind":"pause"}});
        for (scope, run, body, status) in [
            (None, "target", valid.clone(), StatusCode::NOT_FOUND),
            (
                Some("foreign"),
                "target",
                valid.clone(),
                StatusCode::NOT_FOUND,
            ),
            (
                Some("workspace"),
                "foreign",
                valid.clone(),
                StatusCode::NOT_FOUND,
            ),
            (
                Some("workspace"),
                "target",
                serde_json::json!({"input":{"kind":"pause"}}),
                StatusCode::BAD_REQUEST,
            ),
            (
                Some("workspace"),
                "target",
                serde_json::json!({"message_id":" ","input":{"kind":"pause"}}),
                StatusCode::BAD_REQUEST,
            ),
            (
                Some("workspace"),
                "target",
                serde_json::json!({"message_id":"bad","input":{"kind":"guidance","text":" \n "}}),
                StatusCode::BAD_REQUEST,
            ),
            (
                Some("workspace"),
                "target",
                serde_json::json!({"message_id":"bad","input":{"kind":"pause","role":"system"}}),
                StatusCode::BAD_REQUEST,
            ),
            (
                Some("workspace"),
                "target",
                serde_json::json!({"message_id":"bad","input":{"kind":"pause"},"session_id":"other"}),
                StatusCode::BAD_REQUEST,
            ),
        ] {
            let (actual, problem) = f.operator_http(scope, run, body).await;
            assert_eq!(actual, status, "H4/H5 scope={scope:?} run={run}: {problem}");
            assert_eq!(f.root().await, before, "H4/H5 zero Root mutation");
        }
        let legacy = fixture_with_state(RunState::Running).await;
        legacy.reserve_operator_target(false).await;
        let before = legacy.root().await;
        let (status, problem) = legacy
            .operator_http(Some("workspace"), "target", valid)
            .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "H6 {problem}");
        assert_eq!(
            problem["error"]["code"], "durable_operator_input_unsupported",
            "H6"
        );
        assert_eq!(legacy.root().await, before, "H6 zero Root mutation");
    }

    #[tokio::test]
    async fn profiled_exact_cancel_http_preserves_scope_and_ack_laws() {
        // HTTP1 already-Cancelled exact primary -> coordinate-only ack, never a
        // synthetic terminal/status. HTTP2 missing/foreign scope or Session ->
        // 404. HTTP3 GET -> original 405. The single mounted route is main's
        // `cancel_profiled_session_run`; a second registration would panic.
        let f = fixture(EndCause::Cancelled).await;
        let router = f.router();
        for (method, path, scope, body, status) in [
            (
                "POST",
                "/v1/awaken/sessions/exact-owner/runs/target/cancel",
                Some("workspace"),
                "",
                StatusCode::OK,
            ),
            (
                "POST",
                "/v1/awaken/sessions/exact-owner/runs/target/cancel",
                None,
                "",
                StatusCode::NOT_FOUND,
            ),
            (
                "POST",
                "/v1/awaken/sessions/exact-owner/runs/target/cancel",
                Some("foreign"),
                "",
                StatusCode::NOT_FOUND,
            ),
            (
                "POST",
                "/v1/awaken/sessions/foreign-session/runs/target/cancel",
                Some("workspace"),
                "",
                StatusCode::NOT_FOUND,
            ),
            (
                "GET",
                "/v1/awaken/sessions/exact-owner/runs/target/cancel",
                Some("workspace"),
                "",
                StatusCode::METHOD_NOT_ALLOWED,
            ),
        ] {
            let mut request = Request::builder()
                .method(method)
                .uri(path)
                .body(Body::from(body))
                .unwrap();
            if let Some(scope) = scope {
                request.extensions_mut().insert(
                    awaken_runtime_contract::runs::scope::WorkspaceScope(scope.into()),
                );
            }
            let response = router.clone().oneshot(request).await.unwrap();
            assert_eq!(
                response.status(),
                status,
                "{method} {path} scope={scope:?} body={body}"
            );
            if status == StatusCode::OK {
                let bytes = axum::body::to_bytes(response.into_body(), 4096)
                    .await
                    .unwrap();
                assert_eq!(
                    serde_json::from_slice::<serde_json::Value>(&bytes).unwrap(),
                    serde_json::json!({"session_id":"exact-owner", "run_id":"target"})
                );
            }
        }
    }

    #[tokio::test]
    async fn profiled_cancel_http_does_not_claim_cancellation_of_a_natural_terminal() {
        // HTTP5 a natural terminal is positively known -> refuse; a terminal
        // is not evidence that the requested cancellation happened.
        let f = fixture(EndCause::NaturalEnd).await;
        let mut request = Request::post("/v1/awaken/sessions/exact-owner/runs/target/cancel")
            .body(Body::empty())
            .unwrap();
        request
            .extensions_mut()
            .insert(awaken_runtime_contract::runs::scope::WorkspaceScope(
                "workspace".into(),
            ));
        let response = f.router().oneshot(request).await.unwrap();
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    }
}
