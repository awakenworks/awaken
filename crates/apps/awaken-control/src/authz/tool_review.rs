// @formal surface requirement=runtime.permission.authority_never_widens
// @formal reason: The original request-policy owner conjunctively consumes the same
// @formal reason: principal, scope and PDP read/response decisions for a finite opt-in
// @formal reason: selector. Adjacent real-IAM and refusal tables cover its composition;
// @formal reason: this classification is not a new direct formal-proof claim.
//! The finite current-review selector over the original request policy/PDP.

use super::{
    ActionNamespace, AuthorizationDecision, ErrorResponse, IntoResponse, Json, Method, Request,
    Response, RouteAuthz, StatusCode, action_for, unscoped_forbidden,
};

#[derive(Debug, Clone, Copy)]
pub(super) struct ReviewActions {
    hosted: &'static str,
    embedded: &'static str,
}

/// Reuse each handler's closed, duplicate-rejecting query codec. This selector
/// never expands an unrelated route family or establishes Session ownership.
pub(super) fn review_actions(req: &Request) -> Result<Option<ReviewActions>, Box<Response>> {
    let selected = awaken_protocol_managed::awaken_extensions::current_tool_review_selected(
        req.method(),
        req.uri(),
    )
    .map_err(|_| {
        Box::new(
            (
                StatusCode::BAD_REQUEST,
                Json(ErrorResponse::new(
                    "invalid_request_error",
                    "invalid current tool review query",
                )),
            )
                .into_response(),
        )
    })?;
    if !selected {
        return Ok(None);
    }
    match action_for(&Method::POST, req.uri().path()) {
        Some(RouteAuthz::HostedRuntime {
            action,
            embedded_action,
            ..
        }) => Ok(Some(ReviewActions {
            hosted: action,
            embedded: embedded_action,
        })),
        _ => Err(Box::new(unscoped_forbidden(
            "current tool review has no response authorization policy",
        ))),
    }
}

/// Both guards lend their SAME authenticated principal/scope and original PDP.
/// No reconstructed Account or second authority is introduced for the extra
/// grant. Any refusal/approval/unavailability short-circuits before the handler.
pub(super) fn authorize_required<E>(
    read: &'static str,
    namespace: ActionNamespace,
    review: Option<ReviewActions>,
    mut authorize: impl FnMut(&'static str, ActionNamespace) -> Result<AuthorizationDecision, E>,
) -> Result<AuthorizationDecision, E> {
    let extra = review.map(|actions| match namespace {
        ActionNamespace::Workspace => actions.embedded,
        ActionNamespace::HostedRuntime => actions.hosted,
    });
    for action in std::iter::once(read).chain(extra) {
        let decision = authorize(action, namespace)?;
        if decision != AuthorizationDecision::Allow {
            return Ok(decision);
        }
    }
    Ok(AuthorizationDecision::Allow)
}

#[cfg(test)]
mod tests {
    use super::super::{BOOTSTRAP_WORKSPACE, Body, RUN_CREATE, RUN_READ, WORKSPACE_WRITE};
    use super::*;

    #[tokio::test(flavor = "multi_thread")]
    async fn existing_embedded_pdp_requires_both_read_and_response_before_review_data() {
        // H1 original read-only role + normal GET -> same200; H2 same identity
        // + review=true ->403 before echo/data; H3 existing admin read+write ->
        //200. H4 malformed selector ->400, never data. The same real embedded
        // IAM/token/guard fixture owns every row; no mocked permission answer.
        use super::super::tests::{call, fresh_iam, guarded_app, mint};
        let (_directory, iam) = fresh_iam();
        let reader = mint(
            &iam,
            "review-reader",
            BOOTSTRAP_WORKSPACE,
            "workspace_restricted_developer",
        );
        let writer = mint(
            &iam,
            "review-writer",
            BOOTSTRAP_WORKSPACE,
            "workspace_admin",
        );
        let app = guarded_app(iam);
        for path in [
            "/v1/awaken/sessions/s/execution-evidence",
            "/v1/awaken/sessions/s/runs/r/events",
        ] {
            assert_eq!(
                call(
                    &app,
                    "GET",
                    &format!("{path}?include_tool_review=bad"),
                    None,
                    None
                )
                .await
                .0,
                StatusCode::UNAUTHORIZED,
                "query syntax must not replace the original authentication verdict"
            );
            assert_eq!(
                call(&app, "GET", path, Some(&reader), None).await.0,
                StatusCode::OK
            );
            let selected = format!("{path}?include_tool_review=true");
            let (status, body) = call(&app, "GET", &selected, Some(&reader), None).await;
            assert_eq!(status, StatusCode::FORBIDDEN);
            assert!(body.get("ok").is_none());
            assert_eq!(
                call(&app, "GET", &selected, Some(&writer), None).await.0,
                StatusCode::OK
            );
            assert_eq!(
                call(
                    &app,
                    "GET",
                    &format!("{path}?include_tool_review=bad"),
                    Some(&writer),
                    None
                )
                .await
                .0,
                StatusCode::BAD_REQUEST
            );
        }
    }

    #[test]
    fn exact_review_selector_uses_the_handlers_closed_query_and_existing_actions() {
        // Q1 absent/false -> original read; Q2 encoded true on either exact
        // route -> original write too; Q3 duplicate/malformed/unknown ->400;
        // Q4 unrelated route cannot gain review from a substring or selector.
        for path in [
            "/v1/awaken/sessions/s/execution-evidence",
            "/v1/awaken/sessions/s/runs/r/events",
        ] {
            for suffix in ["", "?include_tool_review=false"] {
                let req = Request::get(format!("{path}{suffix}"))
                    .body(Body::empty())
                    .unwrap();
                assert!(review_actions(&req).unwrap().is_none());
            }
            let req = Request::get(format!("{path}?include_tool_review=%74rue"))
                .body(Body::empty())
                .unwrap();
            let selected = review_actions(&req).unwrap().unwrap();
            assert_eq!(selected.hosted, RUN_CREATE);
            assert_eq!(selected.embedded, WORKSPACE_WRITE);
            for query in [
                "include_tool_review=true&include_tool_review=false",
                "include_tool_review=1",
                "include_tool_review=true&unknown=true",
            ] {
                let req = Request::get(format!("{path}?{query}"))
                    .body(Body::empty())
                    .unwrap();
                assert_eq!(
                    review_actions(&req).unwrap_err().status(),
                    StatusCode::BAD_REQUEST
                );
            }
        }
        let req = Request::get("/v1/sessions/s?include_tool_review=true")
            .body(Body::empty())
            .unwrap();
        assert!(review_actions(&req).unwrap().is_none());
    }

    #[test]
    fn read_and_response_grants_are_conjunctive_and_errors_never_become_allow() {
        // A1 both allow -> handler; A2 either deny/approval -> refuse;
        // A3 unavailable -> original error. The same closure receives both
        // actions; this test grants nothing based on the read result alone.
        let review = Some(ReviewActions {
            hosted: RUN_CREATE,
            embedded: WORKSPACE_WRITE,
        });
        for read in [
            AuthorizationDecision::Allow,
            AuthorizationDecision::Deny,
            AuthorizationDecision::RequireApproval,
        ] {
            for write in [
                AuthorizationDecision::Allow,
                AuthorizationDecision::Deny,
                AuthorizationDecision::RequireApproval,
            ] {
                let mut seen = Vec::new();
                let decision = authorize_required(
                    RUN_READ,
                    ActionNamespace::HostedRuntime,
                    review,
                    |action, _| {
                        seen.push(action);
                        Ok::<_, ()>(if action == RUN_READ { read } else { write })
                    },
                )
                .unwrap();
                assert_eq!(
                    decision,
                    if read == AuthorizationDecision::Allow {
                        write
                    } else {
                        read
                    }
                );
                assert_eq!(
                    seen.len(),
                    if read == AuthorizationDecision::Allow {
                        2
                    } else {
                        1
                    }
                );
            }
        }
        assert_eq!(
            authorize_required(
                RUN_READ,
                ActionNamespace::HostedRuntime,
                review,
                |_, _| Err::<AuthorizationDecision, _>("unavailable")
            ),
            Err("unavailable")
        );
    }
}
