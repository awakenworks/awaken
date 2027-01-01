// @formal surface requirement=runtime.permission.authority_never_widens
// @formal reason: This source implements the repository-controlled permission product boundary and is
// @formal reason: classified against its product requirement; this link is not a formal-proof claim.
use std::path::PathBuf;
use std::sync::Arc;

use awaken_agent_contract::{RedactedString, RedactedStringSource};
use awaken_iam_client::IamDecisionError;
use awaken_iam_contract::{
    AuthorizationDecision, AuthorizationRequest, PrincipalRef, ScopeRef, Timestamp, WorkspaceId,
};
use awaken_iam_host::{AuthReject, HostConfig, IamClient, IamGate, VerifiedBearer, connect_remote};
use awaken_sync::InvariantRwLock;

use super::off_event_loop;
use super::{ActionNamespace, qualified_action, rfc3339_at, unix_seconds_at};

mod agent_governance;
mod private_account;

pub(super) fn cloud_authorization_denial_detail(
    action: &awaken_iam_contract::ActionKey,
    workspace: &str,
) -> String {
    format!(
        "cloud IAM denied action '{}' at Workspace '{}'",
        action.0, workspace
    )
}

#[derive(Clone)]
struct RemoteGateConfig {
    base_url: String,
    audience: String,
    issuer: String,
    service_token: Option<String>,
    service_token_file: Option<PathBuf>,
}

struct RemoteGateState {
    gate: IamGate,
    current_gate: Option<IamGate>,
    /// Set only when the interactive token also carries PDP requests.
    user_carrier_token: Option<RedactedString>,
}

/// Remote awaken-iam relying-party adapter for both local Cloud login and a
/// hosted Management workload. User and workload credentials remain distinct:
/// the former authenticates the request, while the latter carries PDP calls.
pub struct RemoteManagementAuthz {
    gate: InvariantRwLock<RemoteGateState>,
    user_token_source: Option<Arc<RedactedStringSource>>,
    config: RemoteGateConfig,
    /// The process's one wall clock: the instant every presented credential is
    /// judged at.
    clock: Arc<dyn awaken_time::WallClock>,
}

/// Closed failure vocabulary for the synchronous remote-IAM authentication
/// boundary. Transport failure is distinct from a rejected credential so the
/// PEP can retain stable operator diagnostics without exposing IAM internals.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum RemoteAuthenticationFailure {
    Expired,
    Revoked,
    Invalid,
    Transport,
}

pub(super) async fn authenticate_off_event_loop(
    authz: Arc<RemoteManagementAuthz>,
    presented: Option<String>,
) -> Result<VerifiedBearer, RemoteAuthenticationFailure> {
    // Desktop OAuth refresh and remote token verification use synchronous IAM
    // transports. A stale cached token may refresh before authentication.
    match off_event_loop::run(move || authz.authenticate(presented)).await {
        Ok(Ok(authenticated)) => Ok(authenticated),
        Ok(Err(AuthReject::Expired)) => Err(RemoteAuthenticationFailure::Expired),
        Ok(Err(AuthReject::Revoked)) => Err(RemoteAuthenticationFailure::Revoked),
        Ok(Err(AuthReject::Invalid)) => Err(RemoteAuthenticationFailure::Invalid),
        Ok(Err(AuthReject::Unavailable)) => Err(RemoteAuthenticationFailure::Transport),
        Err(_) => Err(RemoteAuthenticationFailure::Transport),
    }
}

pub(super) const MANAGED_TUNNEL_SCOPE: &str = "workspace:manage_tunnels";

pub(super) fn is_managed_tunnel_workload(credential: &VerifiedBearer) -> bool {
    credential.access_token.as_ref().is_some_and(|claims| {
        claims.subject_kind == awaken_iam_host::AccessTokenSubjectKind::Service
            && claims
                .scope
                .iter()
                .any(|scope| scope == MANAGED_TUNNEL_SCOPE)
    })
}

/// Extract the authoritative workspace fence carried by a verified bearer
/// credential.
///
/// Fail-closed invariant (cross-tenant IDOR prevention):
/// - Introspected API keys carry their home workspace in `verified.workspace`.
/// - JWT access tokens (e.g. `FlowRuntime` service tokens or workspace-scoped
///   credentials) carry `workspace:<workspace_id>` in `claims.scope`. The
///   capability scope `workspace:manage_tunnels` is excluded because it names
///   a route capability rather than a workspace coordinate.
/// - Malformed (`workspace:` empty, whitespace, comma, or control characters),
///   conflicting multiple `workspace:<id>` claims, or any disagreement between
///   `verified.workspace` and a JWT `workspace:<id>` claim fail closed.
pub(super) fn bound_workspace_for_credential(
    verified: &VerifiedBearer,
) -> Result<Option<WorkspaceId>, AuthReject> {
    let mut jwt_workspace: Option<WorkspaceId> = None;
    if let Some(claims) = verified.access_token.as_ref() {
        for entry in &claims.scope {
            if entry == MANAGED_TUNNEL_SCOPE {
                continue;
            }
            let Some(workspace) = entry.strip_prefix("workspace:") else {
                continue;
            };
            if workspace.is_empty()
                || workspace
                    .chars()
                    .any(|ch| ch.is_whitespace() || ch == ',' || ch.is_control())
            {
                return Err(AuthReject::Invalid);
            }
            match &jwt_workspace {
                Some(existing) if existing.0 != workspace => return Err(AuthReject::Invalid),
                Some(_) => {}
                None => jwt_workspace = Some(WorkspaceId(workspace.to_owned())),
            }
        }
    }
    match (&verified.workspace, jwt_workspace) {
        (Some(api_ws), Some(jwt_ws)) if *api_ws != jwt_ws => Err(AuthReject::Invalid),
        (Some(ws), _) => Ok(Some(ws.clone())),
        (None, Some(ws)) => Ok(Some(ws)),
        (None, None) => Ok(None),
    }
}

impl RemoteManagementAuthz {
    /// Connect a local interactive process. Its request-time login is the
    /// default request bearer and, absent an explicit service credential, the
    /// PDP carrier. A changed carrier rebuilds the remote gate exactly once.
    pub fn connect_with_user_token_source(
        base_url: String,
        audience: String,
        issuer: String,
        user_token_source: Arc<RedactedStringSource>,
        service_token: Option<String>,
        clock: Arc<dyn awaken_time::WallClock>,
    ) -> Result<Arc<Self>, String> {
        let config = RemoteGateConfig {
            base_url,
            audience,
            issuer,
            service_token,
            service_token_file: None,
        };
        let user_token = resolve_user_token(user_token_source.as_ref())?;
        Self::connect_config(config, Some(user_token_source), Some(user_token), clock)
    }

    /// Connect hosted Management with its projected workload credential. User
    /// authentication must come from each request bearer.
    pub fn connect_with_projected_service_token(
        base_url: String,
        audience: String,
        issuer: String,
        service_token_file: PathBuf,
        clock: Arc<dyn awaken_time::WallClock>,
    ) -> Result<Arc<Self>, String> {
        Self::connect_config(
            RemoteGateConfig {
                base_url,
                audience,
                issuer,
                service_token: None,
                service_token_file: Some(service_token_file),
            },
            None,
            None,
            clock,
        )
    }

    fn connect_config(
        config: RemoteGateConfig,
        user_token_source: Option<Arc<RedactedStringSource>>,
        user_token: Option<RedactedString>,
        clock: Arc<dyn awaken_time::WallClock>,
    ) -> Result<Arc<Self>, String> {
        let user_is_carrier = config.service_token.is_none()
            && config.service_token_file.is_none()
            && user_token.is_some();
        let gate = build_gate(&config, user_token.as_ref())?;
        Ok(Arc::new(Self {
            gate: InvariantRwLock::new(RemoteGateState {
                gate,
                current_gate: None,
                user_carrier_token: if user_is_carrier { user_token } else { None },
            }),
            user_token_source,
            config,
            clock,
        }))
    }

    /// Return the current interactive Cloud credential only to trusted clients
    /// assembled in this process. Hosted Management has no cached user and
    /// therefore cannot accidentally broker inference as an end user.
    pub fn cloud_user_token(&self) -> Result<Option<RedactedString>, String> {
        self.user_token_source
            .as_deref()
            .map(resolve_user_token)
            .transpose()
    }

    pub(super) fn authenticate(
        &self,
        presented: Option<String>,
    ) -> Result<VerifiedBearer, AuthReject> {
        let sourced;
        let token = match presented.as_deref() {
            Some(token) => token,
            None => {
                sourced = self
                    .cloud_user_token()
                    .map_err(|_| AuthReject::Unavailable)?
                    .ok_or(AuthReject::Invalid)?;
                sourced.expose_secret()
            }
        };
        let mut verified = self
            .gate
            .read()
            .map_err(|_| AuthReject::Unavailable)?
            .gate
            .authenticate_verified(
                token,
                &Timestamp(rfc3339_at(self.clock.as_ref())),
                unix_seconds_at(self.clock.as_ref()),
            )?;
        // Generic Management has no current compound consent authority. Never
        // reinterpret a delegated credential as a direct request by its subject.
        if verified.actor.is_some() {
            return Err(AuthReject::Invalid);
        }
        // Project any JWT `workspace:<id>` scope onto `verified.workspace` at
        // the single authentication boundary so no downstream PEP can treat a
        // workspace-scoped Service/Account JWT as an unbound credential.
        verified.workspace = bound_workspace_for_credential(&verified)?;
        Ok(verified)
    }

    pub(super) fn authorize_action(
        &self,
        principal: PrincipalRef,
        action: &str,
        scope: ScopeRef,
        namespace: ActionNamespace,
    ) -> Result<AuthorizationDecision, IamDecisionError> {
        let gate = self
            .gate_for_authorization()
            .map_err(|_| IamDecisionError::Unavailable)?;
        IamClient::authorize_result(
            &gate,
            AuthorizationRequest::direct(principal, qualified_action(namespace, action), scope),
        )
    }

    fn gate_for_authorization(&self) -> Result<IamGate, String> {
        let source = {
            let state = self
                .gate
                .read()
                .map_err(|_| "Cloud IAM gate lock is poisoned".to_string())?;
            if state.user_carrier_token.is_none() {
                return Ok(state.gate.clone());
            }
            self.user_token_source
                .as_deref()
                .ok_or_else(|| "Cloud IAM user-token source is missing".to_string())?
        };
        let observed = resolve_user_token(source)?;
        {
            let state = self
                .gate
                .read()
                .map_err(|_| "Cloud IAM gate lock is poisoned".to_string())?;
            if state
                .user_carrier_token
                .as_ref()
                .is_some_and(|known| known.expose_secret() == observed.expose_secret())
            {
                return Ok(state.gate.clone());
            }
        }

        let mut state = self
            .gate
            .write()
            .map_err(|_| "Cloud IAM gate lock is poisoned".to_string())?;
        // Re-read after acquiring the write lock so concurrent rotations can
        // never overwrite a newer carrier with an earlier observation.
        let current = resolve_user_token(source)?;
        if state
            .user_carrier_token
            .as_ref()
            .is_some_and(|known| known.expose_secret() == current.expose_secret())
        {
            return Ok(state.gate.clone());
        }
        state.gate = build_gate(&self.config, Some(&current))?;
        state.current_gate = None;
        state.user_carrier_token = Some(current);
        Ok(state.gate.clone())
    }
}

fn resolve_user_token(source: &RedactedStringSource) -> Result<RedactedString, String> {
    let token = source()?;
    if token.is_empty() {
        return Err("Cloud user-token source returned an empty credential".into());
    }
    Ok(token)
}

fn build_gate(
    config: &RemoteGateConfig,
    user_token: Option<&RedactedString>,
) -> Result<IamGate, String> {
    build_remote_gate(config, user_token, false)
}

fn build_current_gate(
    config: &RemoteGateConfig,
    user_token: Option<&RedactedString>,
) -> Result<IamGate, String> {
    build_remote_gate(config, user_token, true)
}

fn build_remote_gate(
    config: &RemoteGateConfig,
    user_token: Option<&RedactedString>,
    single_attempt: bool,
) -> Result<IamGate, String> {
    let mut host = HostConfig::remote(config.base_url.clone())
        .with_audience(config.audience.clone())
        .with_issuer(config.issuer.clone());
    host.service_token = config
        .service_token
        .clone()
        .or_else(|| user_token.map(|token| token.expose_secret().to_owned()));
    host.service_token_file = config.service_token_file.clone();
    // JWKS establishment uses reqwest's blocking client. Keep that private
    // runtime off the async composition thread; request-time PDP calls are
    // already isolated by the management PEP.
    std::thread::spawn(move || {
        if single_attempt {
            awaken_iam_host::connect_remote_single_attempt(&host)
        } else {
            connect_remote(&host)
        }
    })
    .join()
    .map_err(|_| "cloud IAM connection worker panicked".to_string())?
    .map(|handle| handle.gate)
    .map_err(|error| error.to_string())
}

#[cfg(test)]
#[path = "remote_tests.rs"]
mod tests;
