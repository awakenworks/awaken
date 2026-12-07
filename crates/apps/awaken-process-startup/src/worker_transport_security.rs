// @formal surface requirement=worker.remote_execution.remote_protocol
// @formal reason: This source implements the repository-controlled remote worker product boundary and is
// @formal reason: classified against its product requirement; this link is not a formal-proof claim.
//! Deployment assembly for the existing Worker transport and binding ports.
//!
//! These are startup-only DTOs. The authoritative authentication behavior
//! remains in `awaken-worker-transport-security`; Dispatch alone owns admission.

use std::path::Path;
use std::sync::Arc;

use crate::config::{OperatingMode, ResolvedDeployment};

pub(super) use crate::WorkerTransport;

#[cfg(test)]
pub(super) async fn select(
    deployment: &ResolvedDeployment,
    injected: Option<Arc<dyn awaken_worker_transport_security::WorkerRequestAuthenticator>>,
    clock: Arc<dyn awaken_time::WallClock>,
) -> Result<WorkerTransport, String> {
    select_with_override(deployment, injected, None, clock).await
}

pub(super) async fn select_with_override(
    deployment: &ResolvedDeployment,
    injected: Option<Arc<dyn awaken_worker_transport_security::WorkerRequestAuthenticator>>,
    transport_override: Option<WorkerTransport>,
    clock: Arc<dyn awaken_time::WallClock>,
) -> Result<WorkerTransport, String> {
    if let Some(policy) = &deployment.worker_kubernetes {
        policy.validate(
            deployment.role,
            deployment.mode,
            deployment.worker_trust_credentials_file.is_some(),
        )?;
        if injected.is_some() || transport_override.is_some() {
            return Err(
                "worker_kubernetes cannot be mixed with an injected Worker authenticator or transport override"
                    .into(),
            );
        }
        #[cfg(feature = "container-k8s")]
        {
            let client = awaken_worker_fleet_kubernetes::connect_control_client()
                .await
                .map_err(|error| error.to_string())?;
            return WorkerTransport::kubernetes(
                client,
                &policy.namespace,
                &deployment.runtime.sandbox.k8s_namespace,
                &policy.service_account,
                &policy.audience,
                &policy.provider_id,
                &policy.create_control_namespace,
            );
        }
        #[cfg(not(feature = "container-k8s"))]
        unreachable!("configuration validation rejects the missing feature");
    }
    if let Some(authenticator) = injected {
        if transport_override.is_some() {
            return Err(
                "injected Worker authenticator cannot be mixed with a transport override".into(),
            );
        }
        return Ok(WorkerTransport::unbound(authenticator));
    }
    if let Some(transport) = transport_override {
        if transport.is_local_process()
            && !awaken_worker_contract::local_process_exclusivity_admitted(
                deployment.role == crate::config::Role::AllInOne,
                deployment.runtime.dispatch_backend
                    == awaken_deployment_config::DispatchBackend::Sqlite,
                false,
                deployment.worker_kubernetes.is_some(),
            )
        {
            return Err(
                "local_process WorkerTransport is admitted only for single-host SQLite AllInOne deployments"
                    .into(),
            );
        }
        return Ok(transport);
    }
    Ok(WorkerTransport::unbound(authenticator(deployment, clock)?))
}

fn read_projected_file(path: &Path) -> Result<String, String> {
    std::fs::read_to_string(path).map_err(|error| {
        format!(
            "read Worker transport credential {}: {error}",
            path.display()
        )
    })
}

pub(crate) fn authenticator(
    deployment: &ResolvedDeployment,
    clock: Arc<dyn awaken_time::WallClock>,
) -> Result<Arc<dyn awaken_worker_transport_security::WorkerRequestAuthenticator>, String> {
    let Some(path) = deployment.worker_trust_credentials_file.as_deref() else {
        return match deployment.mode {
            OperatingMode::Local if listeners_are_loopback(deployment) => Ok(Arc::new(
                awaken_worker_transport_security::HeaderWorkerAuthenticator,
            )),
            OperatingMode::Local => Err(
                "bare Worker header authentication is limited to loopback listeners; configure worker_trust_credentials_file"
                    .to_owned(),
            ),
            OperatingMode::Server => Err(
                "server-mode Coordinator/AllInOne requires worker_trust_credentials_file"
                    .to_owned(),
            ),
        };
    };
    let credentials = awaken_worker_transport_security::parse_projected_signing_credentials(
        &read_projected_file(path)?,
    )?;
    let mut credentials = credentials.into_iter().map(Ok::<_, String>);
    let first = credentials
        .next()
        .ok_or_else(|| "Worker trust credentials must contain at least one entry".to_owned())??;
    let authenticator =
        awaken_worker_transport_security::SignedWorkerAuthenticator::new(first, clock);
    for credential in credentials {
        authenticator.enroll(credential?);
    }
    Ok(Arc::new(authenticator))
}

fn listeners_are_loopback(deployment: &ResolvedDeployment) -> bool {
    std::iter::once(Some(deployment.bind.as_str()))
        .chain(std::iter::once(deployment.internal_bind.as_deref()))
        .flatten()
        .all(|value| {
            value
                .parse::<std::net::SocketAddr>()
                .is_ok_and(|address| address.ip().is_loopback())
        })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config;

    #[tokio::test]
    async fn transport_selection_never_combines_foreign_authentication_with_pod_bindings() {
        // S1 explicit injected auth without Pod policy => original unbound
        // transport. S2 Pod policy plus injected auth => fail before kube client
        // discovery (even if the injector claims to authenticate Kubernetes).
        // This constructor is the production ProcessStartup entry, not a second
        // selection model. API/UID races are covered by kubernetes/tests.rs.
        let dir = tempfile::tempdir().unwrap();
        let mut deployment = config::local_test_deployment(dir.path().into());
        let injected = || {
            Some(
                Arc::new(awaken_worker_transport_security::HeaderWorkerAuthenticator)
                    as Arc<dyn awaken_worker_transport_security::WorkerRequestAuthenticator>,
            )
        };
        assert!(
            select(&deployment, injected(), awaken_time::system_clock())
                .await
                .unwrap()
                .binding_source()
                .is_none(),
            "S1"
        );
        deployment.mode = OperatingMode::Server;
        deployment.role = config::Role::Coordinator;
        deployment.worker_kubernetes = Some(config::KubernetesWorkerTransport {
            namespace: "workers".into(),
            service_account: "executor".into(),
            audience: "awaken-worker".into(),
            provider_id: "cluster".into(),
            create_control_namespace: "create-control".into(),
        });
        assert!(
            select(&deployment, injected(), awaken_time::system_clock())
                .await
                .is_err(),
            "S2"
        );
    }

    #[tokio::test]
    async fn coordinator_transport_posture_follows_the_deployment_decision_table() {
        // Causes: C1 operating mode Local/Server; C2 trust file absent/present;
        // C3 enrollment empty/valid; C4 every listener is loopback. Effects:
        // E1 Local may use the compatibility header only with C4; E2 Server
        // fails startup without trust; E3 empty trust fails;
        // E4 valid trust installs signed authentication and rejects a bare header.
        //
        // | Rule | C1     | C2      | C3    | Effect |
        // | R1   | Local  | absent  | loopback | E1  |
        // | R1b  | Local  | absent  | public/private network | startup denial |
        // | R2   | Server | absent  | -     | E2     |
        // | R3   | Server | present | empty | E3     |
        // | R4   | Server | present | valid | E4     |
        let dir = tempfile::tempdir().unwrap();
        let mut deployment = config::local_test_deployment(dir.path().to_path_buf());

        let local = authenticator(&deployment, awaken_time::system_clock())
            .expect("R1 local compatibility posture");
        let local_parts = axum::http::Request::builder()
            .uri("/v1/worker/register")
            .header(
                awaken_worker_transport_security::WORKER_ID_HEADER,
                "worker-local",
            )
            .body(())
            .unwrap()
            .into_parts()
            .0;
        assert!(local.authenticate(&local_parts).await.is_ok(), "R1");

        deployment.bind = "0.0.0.0:8080".into();
        assert!(
            authenticator(&deployment, awaken_time::system_clock())
                .err()
                .expect("R1b non-loopback error")
                .contains("limited to loopback"),
            "R1b"
        );
        deployment.bind = "127.0.0.1:8080".into();

        deployment.mode = OperatingMode::Server;
        assert!(
            authenticator(&deployment, awaken_time::system_clock())
                .err()
                .expect("R2 missing trust error")
                .contains("requires"),
            "R2"
        );

        let trust = dir.path().join("trust.json");
        std::fs::write(&trust, "[]").unwrap();
        deployment.worker_trust_credentials_file = Some(trust.clone());
        assert!(
            authenticator(&deployment, awaken_time::system_clock())
                .err()
                .expect("R3 empty trust error")
                .contains("at least one"),
            "R3"
        );

        std::fs::write(
            &trust,
            r#"[
              {"worker_id":"worker-a","key_id":"key-a","credential_id":"credential-a","secret_base64":"c2VjcmV0LWE="},
              {"worker_id":"worker-b","key_id":"key-b","credential_id":"credential-b","secret_base64":"c2VjcmV0LWI="}
            ]"#,
        )
        .unwrap();
        let signed =
            authenticator(&deployment, awaken_time::system_clock()).expect("R4 signed posture");
        assert!(signed.authenticate(&local_parts).await.is_err(), "R4");
    }
}
