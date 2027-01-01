// @formal surface exclude=test_only
// @formal owner crates/platform/protocols/awaken-protocol-managed/src/state/session_update.rs
// @formal reason: cfg(test) only; verifies failure classes and permanent versus transient effects at the application boundary.
use super::*;
use awaken_session_application::SessionUpdateError as U;
use awaken_session_execution_contract::{
    SessionRealizationControlFailure as C, SessionRealizationDriveError as D,
};
use axum::http::StatusCode;

#[test]
fn update_and_realization_http_classes_are_cause_based() {
    // U1 absent =>404, U2 CAS/identity =>409, U3 caller invalid =>400,
    // U4 temporary authority outage =>503, U5 durable state invalid =>500.
    // Test the actual update adapter followed by the public HTTP projection.
    for (error, expected) in [
        (U::NotFound, StatusCode::NOT_FOUND),
        (U::NotIdle, StatusCode::BAD_REQUEST),
        (U::Terminal, StatusCode::BAD_REQUEST),
        (
            U::Realization(D::DidNotConverge),
            StatusCode::SERVICE_UNAVAILABLE,
        ),
        (U::Conflict, StatusCode::CONFLICT),
        (U::IdempotencyMismatch, StatusCode::CONFLICT),
        (
            U::Unavailable("same detail".into()),
            StatusCode::SERVICE_UNAVAILABLE,
        ),
        (
            U::Rejected(
                awaken_session_application::SessionMutationError::Internal("same detail".into())
                    .into(),
            ),
            StatusCode::INTERNAL_SERVER_ERROR,
        ),
        (
            U::Realization(D::Control(C::NotFound)),
            StatusCode::NOT_FOUND,
        ),
        (
            U::Realization(D::Control(C::NotReady)),
            StatusCode::SERVICE_UNAVAILABLE,
        ),
        (U::Realization(D::Control(C::Retired)), StatusCode::CONFLICT),
        (
            U::Realization(D::Control(C::Terminal)),
            StatusCode::CONFLICT,
        ),
        (
            U::Realization(D::Control(C::StaleOwnership)),
            StatusCode::CONFLICT,
        ),
        (
            U::Realization(D::Control(C::Conflict)),
            StatusCode::CONFLICT,
        ),
        (
            U::Realization(D::Control(C::Invalid("same detail".into()))),
            StatusCode::BAD_REQUEST,
        ),
        (
            U::Realization(D::Control(C::Unavailable("same detail".into()))),
            StatusCode::SERVICE_UNAVAILABLE,
        ),
        (
            U::Realization(D::Control(C::Internal("same detail".into()))),
            StatusCode::INTERNAL_SERVER_ERROR,
        ),
    ] {
        let projected = ManagedState::map_update_error(error);
        if let StateError::Run(run) = &projected
            && expected == StatusCode::INTERNAL_SERVER_ERROR
        {
            assert!(
                !run.is_unclassified_internal(),
                "known corruption cannot enter effect retry budget"
            );
        }
        let (status, _) = crate::routes::sessions::error_response(projected);
        assert_eq!(status, expected);
    }

    // Sibling terminal vs conflict/not-idle classification assertions:
    // Terminal errors never instruct the client to interrupt a nonexistent
    // active run or retry a stale revision.
    let (not_idle_status, not_idle_body) =
        crate::routes::sessions::error_response(ManagedState::map_update_error(U::NotIdle));
    assert_eq!(not_idle_status, StatusCode::BAD_REQUEST);
    assert_eq!(
        not_idle_body.error.message,
        "session updates require an idle session; interrupt the active run first"
    );

    let (terminal_status, terminal_body) =
        crate::routes::sessions::error_response(ManagedState::map_update_error(U::Terminal));
    assert_eq!(terminal_status, StatusCode::BAD_REQUEST);
    assert_eq!(terminal_body.error.kind, "invalid_request_error");
    assert_eq!(
        terminal_body.error.code.as_deref(),
        Some("session_terminal")
    );
    assert_eq!(
        terminal_body.error.message,
        "terminated or archived session cannot be updated"
    );
    assert!(!terminal_body.error.message.contains("interrupt"));

    let (realization_term_status, realization_term_body) = crate::routes::sessions::error_response(
        ManagedState::map_update_error(U::Realization(D::Control(C::Terminal))),
    );
    assert_eq!(realization_term_status, StatusCode::CONFLICT);
    assert_eq!(
        realization_term_body.error.code.as_deref(),
        Some("session_terminal")
    );
    assert!(
        !realization_term_body
            .error
            .message
            .contains("read the latest revision"),
        "terminal realization failure must not tell caller to retry"
    );

    let (res_term_status, res_term_body) =
        crate::routes::sessions::error_response(ManagedState::map_resource_manifest_error(
            awaken_session_application::SessionResourceManifestError::Terminal,
        ));
    assert_eq!(res_term_status, StatusCode::CONFLICT);
    assert_eq!(
        res_term_body.error.code.as_deref(),
        Some("session_terminal")
    );
    assert!(
        !res_term_body
            .error
            .message
            .contains("read the latest revision"),
        "terminal resource mutation must not tell caller to retry"
    );
}

#[tokio::test]
async fn update_session_state_x_mutation_decision_table() {
    // Full decision table over (session_state x mutation):
    //   session_state in {Preparing (unstarted), Preparing (started), Idle,
    //                     Running, Terminated, ActivationFailed, Archived}
    //   mutation      in {title_only, metadata, agent_update}
    //
    // | State               | title_only | metadata | agent_update | HTTP | error.code       |
    // |---------------------|------------|----------|--------------|------|------------------|
    // | Preparing(unstarted)| 200 OK     | 200 OK   | 200 OK       | 200  | none             |
    // | Preparing(started)  | 400 NotIdle| 400      | 400          | 400  | invalid_request  |
    // | Idle                | 200 OK     | 200 OK   | 200 OK       | 200  | none             |
    // | Running             | 400 NotIdle| 400      | 400          | 400  | invalid_request  |
    // | Terminated          | 400 Term   | 400 Term | 400 Term     | 400  | session_terminal |
    // | ActivationFailed    | 400 Term   | 400 Term | 400 Term     | 400  | session_terminal |
    // | Archived            | 400 Term   | 400 Term | 400 Term     | 400  | session_terminal |
    use awaken_session_configuration_contract::SessionToolConfiguration;
    use awaken_session_contract::{
        IdempotencyRecord, PersistedSession, SessionDisposition, SessionExecutionState,
        SessionFieldUpdate, SessionRepository as _, SessionRepositoryReads as _,
    };
    use awaken_session_types::SessionId;
    use std::collections::BTreeMap;
    use std::sync::Arc;

    #[derive(Clone, Copy, Debug)]
    enum StateFixture {
        PreparingUnstarted,
        PreparingStarted,
        Idle,
        Running,
        Terminated,
        ActivationFailed,
        Archived,
    }

    #[derive(Clone, Copy, Debug)]
    enum MutationFixture {
        TitleOnly,
        Metadata,
        AgentUpdate,
    }

    let states = [
        StateFixture::PreparingUnstarted,
        StateFixture::PreparingStarted,
        StateFixture::Idle,
        StateFixture::Running,
        StateFixture::Terminated,
        StateFixture::ActivationFailed,
        StateFixture::Archived,
    ];
    let mutations = [
        MutationFixture::TitleOnly,
        MutationFixture::Metadata,
        MutationFixture::AgentUpdate,
    ];

    let clock = awaken_time::system_clock();
    let repo = Arc::new(crate::state::test_support::ephemeral_session_repo().await);
    let fake = crate::state::test_support::RehydrateFake {
        tool_replacements: Some(Default::default()),
        ..Default::default()
    };
    let runtime = Arc::new(fake);
    let env_fixture = awaken_protocol_managed_testkit::environment_fixture(clock.clone());
    let state = crate::state::test_support::managed_state_from_parts(
        runtime.clone(),
        Some(runtime),
        repo.clone(),
        env_fixture.execution,
        clock,
        Arc::new(awaken_ext_builtin_tools::WebToolConfigurationCompiler),
    );

    let seed_session = |id: &str, fixture: StateFixture| -> PersistedSession {
        let exec = match fixture {
            StateFixture::PreparingUnstarted | StateFixture::PreparingStarted => {
                SessionExecutionState::Preparing
            }
            StateFixture::Idle | StateFixture::Archived => SessionExecutionState::Idle,
            StateFixture::Running => SessionExecutionState::Running,
            StateFixture::Terminated => SessionExecutionState::Terminated,
            StateFixture::ActivationFailed => SessionExecutionState::ActivationFailed,
        };
        let persisted = awaken_protocol_managed_testkit::sample_persisted(id);
        let baseline = persisted.frozen_baseline().unwrap().clone();
        let mcp = if matches!(fixture, StateFixture::PreparingUnstarted) {
            Default::default()
        } else {
            persisted.mcp
        };
        // Ensure a fresh frozen baseline with empty materialization so
        // PreparingUnstarted is genuinely unstarted (no Active/Realizing MCP
        // attachments or realization lease) and PreparingStarted is
        // distinguished purely by having a realization lease.
        let mut initial_cfg = awaken_session_application::agent_configuration_from_profile(
            &baseline.agent_id,
            Default::default(),
        );
        initial_cfg.model.model_id = baseline.model.clone();
        if initial_cfg.version == 0 {
            initial_cfg.version = 1;
        }
        let mut root = PersistedSession::frozen_with_budget(
            id,
            baseline,
            persisted.resources,
            mcp,
            persisted.title,
            persisted.metadata,
            persisted.tools,
            persisted.budget,
        );
        let mut agg = awaken_session_contract::SessionAggregate::try_from(root)
            .expect("valid fresh session aggregate");
        agg.record_initial_agent_configuration(Box::new(initial_cfg))
            .expect("record initial agent configuration");
        root = agg.into_snapshot();
        root.execution = exec;
        root.created_at_unix_ms = Some(1_000);
        root.updated_at_unix_ms = Some(1_000);
        match fixture {
            StateFixture::PreparingUnstarted => {
                assert!(
                    awaken_session_contract::session_is_unstarted_preparation(&root),
                    "PreparingUnstarted fixture must satisfy session_is_unstarted_preparation"
                );
            }
            StateFixture::PreparingStarted => {
                root.realization = Some(
                    awaken_session_configuration_contract::resource::SessionRealizationLease {
                        owner: "worker-a".into(),
                        runtime_incarnation: "worker-a:1".into(),
                        epoch: 1,
                        expires_at_unix_ms: u64::MAX,
                    },
                );
            }
            StateFixture::Archived => {
                root.disposition = SessionDisposition::Archived {
                    archived_at: "2026-09-07T00:00:00Z".into(),
                    archived_at_unix_ms: Some(2_000),
                };
            }
            _ => {}
        }
        root
    };

    for (s_idx, state_fixture) in states.into_iter().enumerate() {
        for (m_idx, mutation_fixture) in mutations.into_iter().enumerate() {
            let id = format!("sesn_dt_u_{s_idx}_{m_idx}");
            let seeded = seed_session(&id, state_fixture);
            repo.create(
                awaken_tenancy::DEFAULT_WORKSPACE_ID,
                seeded.clone(),
                IdempotencyRecord {
                    key: format!("seed:{id}"),
                    payload_hash: format!("hash:{id}"),
                },
                Vec::new(),
            )
            .await
            .expect("seed durable session");
            let before = repo.get(&SessionId::from(&id)).await.unwrap();

            let mut cmd = awaken_session_application::SessionUpdateCommand {
                title: None,
                metadata: None,
                budget: None,
                tools: None,
                mcp_update: None,
                idempotency_key: None,
                request_fingerprint: awaken_agent_contract::stable_fingerprint(&(
                    &id, s_idx, m_idx,
                )),
                if_match: None,
            };
            match mutation_fixture {
                MutationFixture::TitleOnly => {
                    cmd.title = Some(SessionFieldUpdate::Replace("Renamed Session".into()));
                }
                MutationFixture::Metadata => {
                    cmd.metadata = Some(awaken_session_application::SessionMetadataUpdate::Patch(
                        BTreeMap::from([("env".into(), Some("staging".into()))]),
                    ));
                }
                MutationFixture::AgentUpdate => {
                    cmd.tools = Some(SessionToolConfiguration {
                        toolsets: Vec::new(),
                        client_tools: vec![awaken_agent_contract::ClientToolDescriptor {
                            name: "dt_tool".into(),
                            description: "decision table tool".into(),
                            input_schema: serde_json::json!({"type": "object"}),
                        }],
                    });
                }
            }

            let result = state.update_session(&id, cmd).await;
            let row = format!("{state_fixture:?} x {mutation_fixture:?}");
            match state_fixture {
                StateFixture::PreparingUnstarted | StateFixture::Idle => {
                    let (updated, rev) =
                        result.unwrap_or_else(|e| panic!("{row} should succeed: {e}"));
                    assert!(rev.0 > before.revision.0, "{row} advanced revision");
                    match mutation_fixture {
                        MutationFixture::TitleOnly => {
                            assert_eq!(updated.title.as_deref(), Some("Renamed Session"), "{row}");
                        }
                        MutationFixture::Metadata => {
                            assert_eq!(
                                updated.metadata.get("env").map(String::as_str),
                                Some("staging"),
                                "{row}"
                            );
                        }
                        MutationFixture::AgentUpdate => {
                            assert!(
                                repo.get(&SessionId::from(&id))
                                    .await
                                    .unwrap()
                                    .tools
                                    .client_tools
                                    .iter()
                                    .any(|t| t.name == "dt_tool"),
                                "{row}"
                            );
                        }
                    }
                }
                StateFixture::PreparingStarted | StateFixture::Running => {
                    let err = result.expect_err(&format!("{row} must reject non-idle"));
                    let (status, body) = crate::routes::sessions::error_response(err);
                    assert_eq!(status, StatusCode::BAD_REQUEST, "{row}");
                    assert_eq!(body.error.kind, "invalid_request_error", "{row}");
                    assert_eq!(
                        body.error.message,
                        "session updates require an idle session; interrupt the active run first",
                        "{row}"
                    );
                    assert_ne!(
                        body.error.code.as_deref(),
                        Some("session_terminal"),
                        "{row} must not classify live active session as terminal"
                    );
                    assert_eq!(
                        repo.get(&SessionId::from(&id)).await.unwrap(),
                        before,
                        "{row} zero durable mutation"
                    );
                }
                StateFixture::Terminated
                | StateFixture::ActivationFailed
                | StateFixture::Archived => {
                    let err = result.expect_err(&format!("{row} must reject terminal"));
                    let (status, body) = crate::routes::sessions::error_response(err);
                    assert_eq!(status, StatusCode::BAD_REQUEST, "{row}");
                    assert_eq!(body.error.kind, "invalid_request_error", "{row}");
                    assert_eq!(
                        body.error.code.as_deref(),
                        Some("session_terminal"),
                        "{row}"
                    );
                    assert_eq!(
                        body.error.message, "terminated or archived session cannot be updated",
                        "{row}"
                    );
                    assert!(
                        !body.error.message.contains("interrupt the active run"),
                        "{row} must never mislead caller to interrupt a nonexistent run"
                    );
                    assert_eq!(
                        repo.get(&SessionId::from(&id)).await.unwrap(),
                        before,
                        "{row} zero durable mutation"
                    );
                }
            }
        }
    }
}
