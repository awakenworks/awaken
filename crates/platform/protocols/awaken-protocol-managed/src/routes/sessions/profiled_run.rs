// @formal surface requirement=protocol.adapters.adapter_projection
// @formal reason: The profiled Run adapter mints the Session access verdict from the authenticated
// @formal reason: Workspace and delegates admission and activation to SessionApplication. Existing
// @formal reason: adapter tests own executable route evidence; this classification does not claim a
// @formal reason: formal refinement of authentication or transport.
//! Private profiled-Session Run lowering over canonical Session admission.

use crate::common::scope::RequiredWorkspaceScope;
use std::sync::Arc;

use axum::Json;
use axum::extract::rejection::JsonRejection;
use axum::extract::{Path, Query, State};

use super::{WireErr, error_response, session_projection_error};
use crate::state::{ManagedState, StateError};
use awaken_runtime_contract::runs::RunError;

fn exact_receipt(
    session_id: &str,
    run_id: &awaken_agent_contract::agent::run::Id,
    admitted: &awaken_session_execution_contract::AdmittedSessionRun,
) -> Result<crate::awaken_extensions::ProfiledSessionRunReceipt, WireErr> {
    if admitted.session_id() != session_id || admitted.run_id() != run_id {
        return Err(error_response(StateError::Run(RunError::internal(
            "Session Run admission returned a mismatched identity",
        ))));
    }
    Ok(crate::awaken_extensions::ProfiledSessionRunReceipt {
        session_id: session_id.to_string(),
        run_id: run_id.clone(),
    })
}

/// Read the exact admitted native Run without consulting Managed input Events.
pub async fn get_profiled_session_run_events(
    State(state): State<Arc<ManagedState>>,
    Path((id, run_id)): Path<(String, String)>,
    RequiredWorkspaceScope(owner_scope): RequiredWorkspaceScope,
    Query(query): Query<crate::awaken_extensions::ProfiledSessionRunEventsQuery>,
) -> Result<Json<awaken_dispatch_contract::SessionRunEventPage>, WireErr> {
    state
        .roles
        .profiled
        .session_run_events_after(
            &owner_scope,
            &awaken_session_types::SessionId::from(id),
            &awaken_agent_contract::agent::run::Id(run_id),
            awaken_dispatch_contract::DispatchCursor(query.dispatch_after),
            awaken_agent_contract::RunLifecycleCursor(query.lifecycle_after),
            query.limit,
            query.include_tool_review,
        )
        .await
        .map(Json)
        .map_err(session_projection_error)
}

/// Bind the exact operator route to BOTH actual narrowed roles. Neither a
/// neighboring App nor an unchecked later with_state can replace that source.
pub fn profiled_session_run_operator_router(
    state: Arc<ManagedState>,
    commands: Arc<awaken_session_application::SessionEventBatchCommands>,
) -> Result<axum::Router<()>, &'static str> {
    let selected: Arc<dyn awaken_session_application::SessionEventBatches> = commands.clone();
    if !Arc::ptr_eq(&state.roles.events, &selected) {
        return Err("Managed Event commands differ from the selected application");
    }
    commands.verify_profiled_operator_source(&state.roles.profiled)?;
    Ok(
        crate::awaken_extensions::profiled_session_run_operator_declaration(
            submit_profiled_session_run_operator,
        )
        .with_state(state),
    )
}

async fn submit_profiled_session_run_operator(
    State(state): State<Arc<ManagedState>>,
    Path((id, run)): Path<(String, String)>,
    RequiredWorkspaceScope(owner_scope): RequiredWorkspaceScope,
    body: Result<Json<crate::awaken_extensions::ProfiledSessionRunOperatorInput>, JsonRejection>,
) -> Result<Json<crate::awaken_extensions::ProfiledSessionRunOperatorReceipt>, WireErr> {
    let Json(body) = body.map_err(|error| {
        error_response(StateError::Run(RunError::bad_request(
            crate::routes::extractors::managed_json_message(error.body_text()),
        )))
    })?;
    let session = awaken_session_types::SessionId::from(id.as_str());
    let run = awaken_agent_contract::RunId(run);
    let access = crate::state::authorize_session(&state, &owner_scope, &session)
        .await
        .map_err(|error| session_projection_error(error.into()))?;
    let admission = state
        .roles
        .events
        .submit_profiled_run_operator(&access, &run, &body.message_id, body.input)
        .await
        .map_err(session_projection_error)?;
    let awaken_session_contract::SessionEventAdmission::Accepted {
        operation_ids: Some(mut operations),
        ..
    } = admission
    else {
        return Err(error_response(StateError::Run(RunError::internal(
            "operator intake has no original Root operation reference",
        ))));
    };
    if operations.len() != 1 {
        return Err(error_response(StateError::Run(RunError::internal(
            "operator intake returned an ambiguous Root operation reference",
        ))));
    }
    Ok(Json(
        crate::awaken_extensions::ProfiledSessionRunOperatorReceipt {
            session_id: id,
            run_id: run,
            message_id: body.message_id,
            operation_id: operations.remove(0),
        },
    ))
}

/// Reuse Session reply admission, native ticket validation and durable receipt.
pub async fn resume_profiled_session_run(
    State(state): State<Arc<ManagedState>>,
    Path((id, run_id)): Path<(String, String)>,
    RequiredWorkspaceScope(owner_scope): RequiredWorkspaceScope,
    body: Result<Json<crate::awaken_extensions::ProfiledSessionRunResume>, JsonRejection>,
) -> Result<Json<crate::awaken_extensions::ProfiledSessionRunReceipt>, WireErr> {
    let Json(body) = body.map_err(|rejection| {
        error_response(StateError::Run(RunError::bad_request(
            crate::routes::extractors::managed_json_message(rejection.body_text()),
        )))
    })?;
    if body.call_id.as_ref().is_some_and(|id| id.trim().is_empty()) {
        return Err(error_response(StateError::Run(RunError::bad_request(
            "native reply call id is empty",
        ))));
    }
    let receipt = crate::awaken_extensions::ProfiledSessionRunReceipt {
        session_id: id.clone(),
        run_id: awaken_agent_contract::agent::run::Id(run_id),
    };
    let command = body.into_command(
        awaken_session_types::SessionId::from(id),
        receipt.run_id.clone(),
    );
    state
        .roles
        .profiled_replies
        .reply_profiled_session_run_for_owner(&owner_scope, command)
        .await
        .map_err(session_projection_error)?;
    Ok(Json(receipt))
}

/// Lower one private product-authored Run into the canonical Session Run
/// admission and activation state machine. The edge requires an existing
/// profiled aggregate first, so it cannot exercise the ordinary public
/// protocol's implicit Session-creation compatibility path.
pub async fn submit_profiled_session_run(
    State(state): State<Arc<ManagedState>>,
    Path(id): Path<String>,
    RequiredWorkspaceScope(owner_scope): RequiredWorkspaceScope,
    body: Result<Json<crate::awaken_extensions::ProfiledSessionRunSubmit>, JsonRejection>,
) -> Result<Json<crate::awaken_extensions::ProfiledSessionRunReceipt>, WireErr> {
    let Json(body) = body.map_err(|rejection| {
        error_response(StateError::Run(RunError::bad_request(
            crate::routes::extractors::managed_json_message(rejection.body_text()),
        )))
    })?;
    let run_id = body.run_id.clone();
    let access = crate::state::authorize_session(
        &state,
        &owner_scope,
        &awaken_session_types::SessionId::from(&id),
    )
    .await
    .map_err(|error| session_projection_error(error.into()))?;
    let admitted = Box::pin(state.roles.profiled.admit_profiled_session_run(
        &access,
        awaken_session_execution_contract::AdmitSessionRun {
            session_id: awaken_session_types::SessionId::from(&id),
            agent_id: body.agent_id,
            operation_id: body.operation_id,
            run_id: body.run_id,
            messages: body.messages,
            data_subject_id: None,
            traceparent: awaken_observability::current_traceparent(),
            execution_requirements: body.execution_requirements,
            replacement: awaken_session_types::SessionRunReplacement::PreservePrior,
            private_task_input: None,
        },
    ))
    .await
    .map_err(session_projection_error)?;
    let receipt = exact_receipt(&id, &run_id, &admitted)?;
    Box::pin(state.roles.profiled.activate_admitted_session_run(admitted))
        .await
        .map_err(|error| error_response(StateError::Run(error)))?;
    Ok(Json(receipt))
}

/// Observe the original reply receipt without admitting or executing a reply.
pub async fn get_profiled_session_run_reply_receipt(
    State(state): State<Arc<ManagedState>>,
    Path((id, run_id)): Path<(String, String)>,
    RequiredWorkspaceScope(owner_scope): RequiredWorkspaceScope,
    body: Result<Json<crate::awaken_extensions::ProfiledSessionRunResume>, JsonRejection>,
) -> Result<Json<crate::awaken_extensions::ProfiledSessionRunReplyReceipt>, WireErr> {
    let Json(body) = body.map_err(|rejection| {
        error_response(StateError::Run(RunError::bad_request(
            crate::routes::extractors::managed_json_message(rejection.body_text()),
        )))
    })?;
    if body.call_id.as_ref().is_some_and(|id| id.trim().is_empty()) {
        return Err(error_response(StateError::Run(RunError::bad_request(
            "native reply call id is empty",
        ))));
    }
    let command = body.into_command(
        awaken_session_types::SessionId::from(id),
        awaken_agent_contract::RunId(run_id),
    );
    let applied = state
        .roles
        .profiled_replies
        .profiled_session_run_reply_receipt_for_owner(&owner_scope, command)
        .await
        .map_err(session_projection_error)?;
    Ok(Json(
        crate::awaken_extensions::ProfiledSessionRunReplyReceipt { applied },
    ))
}

/// Request cancellation of the asserted Run through its original dispatch owner.
pub async fn cancel_profiled_session_run(
    State(state): State<Arc<ManagedState>>,
    Path((id, run_id)): Path<(String, String)>,
    RequiredWorkspaceScope(owner_scope): RequiredWorkspaceScope,
) -> Result<Json<crate::awaken_extensions::ProfiledSessionRunReceipt>, WireErr> {
    let session_id = awaken_session_types::SessionId::from(id.clone());
    let run_id = awaken_agent_contract::RunId(run_id);
    state
        .roles
        .profiled_replies
        .cancel_profiled_session_run_for_owner(&owner_scope, &session_id, &run_id)
        .await
        .map_err(session_projection_error)?;
    Ok(Json(crate::awaken_extensions::ProfiledSessionRunReceipt {
        session_id: id,
        run_id,
    }))
}

/// Observe an exact original Managed reply batch without driving its lifecycle.
pub async fn get_session_event_batch_receipt(
    State(state): State<Arc<ManagedState>>,
    Path(id): Path<String>,
    RequiredWorkspaceScope(owner_scope): RequiredWorkspaceScope,
    headers: axum::http::HeaderMap,
    body: Result<Json<crate::types::session::SendEventsRequest>, JsonRejection>,
) -> Result<Json<crate::awaken_extensions::SessionEventBatchReceipt>, WireErr> {
    let Json(body) = body.map_err(|rejection| {
        error_response(StateError::Run(RunError::bad_request(
            crate::routes::extractors::managed_json_message(rejection.body_text()),
        )))
    })?;
    let data_subject_id = super::event_data_subject(&headers)?;
    let key = super::parse_idempotency_key(&headers)?.ok_or_else(|| {
        error_response(StateError::Run(RunError::bad_request(
            "original Idempotency-Key is required",
        )))
    })?;
    let fingerprint = awaken_agent_contract::stable_fingerprint(&(&body, &data_subject_id));
    let applied = state
        .roles
        .events
        .session_event_batch_reply_receipt(
            &owner_scope,
            &awaken_session_types::SessionId::from(id),
            &key,
            &fingerprint,
        )
        .await
        .map_err(|error| error_response(StateError::Run(error)))?;
    Ok(Json(crate::awaken_extensions::SessionEventBatchReceipt {
        applied,
    }))
}

#[cfg(test)]
mod tests {
    use axum::http::StatusCode;

    use super::exact_receipt;
    use crate::routes::sessions::session_projection_error;
    use awaken_runtime_contract::runs::RunError;

    #[test]
    fn receipt_is_checked_before_activation_linkage() {
        // Causes: C1 admitted Session/Run equal the requested path/body; C2 one
        // coordinate differs. Effects: E1 C1 returns the exact minimal receipt;
        // E2 C2 is a typed 500 before the caller can pass admission to
        // activation. Rules R1=C1=>E1 and R8=C2=>E2.
        let run_id = awaken_agent_contract::agent::run::Id("run-1".into());
        let exact = awaken_session_execution_contract::AdmittedSessionRun::Completed {
            session_id: "session-1".into(),
            run_id: run_id.clone(),
        };
        assert_eq!(
            exact_receipt("session-1", &run_id, &exact).unwrap(),
            crate::awaken_extensions::ProfiledSessionRunReceipt {
                session_id: "session-1".into(),
                run_id: run_id.clone(),
            },
            "R1/E1"
        );
        let changed = awaken_session_execution_contract::AdmittedSessionRun::Completed {
            session_id: "other-session".into(),
            run_id: run_id.clone(),
        };
        let (status, _) = exact_receipt("session-1", &run_id, &changed).unwrap_err();
        assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR, "R8/E2 Session");
        let changed = awaken_session_execution_contract::AdmittedSessionRun::Completed {
            session_id: "session-1".into(),
            run_id: awaken_agent_contract::agent::run::Id("other-run".into()),
        };
        let (status, _) = exact_receipt("session-1", &run_id, &changed).unwrap_err();
        assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR, "R8/E2 Run");
    }

    #[test]
    fn projection_errors_preserve_the_existing_wire_classes() {
        // Causes: C1 no readable Session; C2 deterministic admission rejection;
        // C3 an internal admission invariant; C4 admission dependency outage;
        // C5 projection storage outage. Effects: E1 404/not_found_error; E2
        // 400/invalid_request_error; E3 500/api_error; E4/E5 503/api_error.
        // Decision rules M1=C1=>E1, M2=C2=>E2, M3=C3=>E3,
        // M4=C4=>E4, and M5=C5=>E5. The adapter reuses the standard Managed
        // error envelope; it owns no retry classifier or message parser.
        use awaken_session_application::SessionProjectionRecoveryError as Error;

        for (rule, error, expected_status, expected_kind) in [
            (
                "M1",
                Error::NotFound,
                StatusCode::NOT_FOUND,
                "not_found_error",
            ),
            (
                "M2",
                Error::Rejected(RunError::bad_request("rejected")),
                StatusCode::BAD_REQUEST,
                "invalid_request_error",
            ),
            (
                "M3",
                Error::Rejected(RunError::internal("invariant")),
                StatusCode::INTERNAL_SERVER_ERROR,
                "api_error",
            ),
            (
                "M4",
                Error::Rejected(RunError::unavailable("dependency")),
                StatusCode::SERVICE_UNAVAILABLE,
                "api_error",
            ),
            (
                "M5",
                Error::Unavailable("repository".into()),
                StatusCode::SERVICE_UNAVAILABLE,
                "api_error",
            ),
        ] {
            let (status, body) = session_projection_error(error);
            assert_eq!(status, expected_status, "{rule}");
            assert_eq!(body.0.error.kind, expected_kind, "{rule}");
        }
    }
}
