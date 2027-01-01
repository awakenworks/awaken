// @formal surface requirement=runtime.permission.authority_never_widens
// @formal reason: Static owner: shared closed HTTP status classification for Coordinator's
// @formal reason: authenticated private service HTTP clients (control, worker observation, and
// @formal reason: data-subject erasure). Dynamic path: classifies every status code into a
// @formal reason: closed #[must_use] enum so 401 token rotation, optional 409 absence, terminal
// @formal reason: 4xx refusal, and transient 5xx/transport retry cannot silently diverge.
//! Shared closed status classification for internal authenticated HTTP boundaries.

pub(crate) use awaken_service_auth_contract::{
    InternalHttpStatusDecision, classify_internal_http_status,
};

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use awaken_agent_contract::ScopeId;
    use awaken_config_service::ManagementAuditRepository as _;
    use awaken_data_governance_contract::ContentEraser as _;
    use awaken_runtime_contract::DataSubjectId;
    use awaken_worker_registry::WorkerObservationSource as _;
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

    use super::*;
    use crate::control_service_boundary::HttpControlServiceClient;
    use crate::data_subject_boundary::HttpCoordinatorContentEraser;
    use crate::worker_observation_boundary::HttpWorkerObservationSource;

    #[test]
    fn exhaustive_status_classification_separates_auth_4xx_absence_and_5xx() {
        for status in 100_u16..=599 {
            for conflict_means_absent in [false, true] {
                let decision = classify_internal_http_status(status, conflict_means_absent);
                match status {
                    200..=299 => assert_eq!(decision, InternalHttpStatusDecision::Success),
                    401 => assert_eq!(decision, InternalHttpStatusDecision::Unauthorized),
                    409 if conflict_means_absent => {
                        assert_eq!(decision, InternalHttpStatusDecision::AbsentConflict)
                    }
                    400..=499 => {
                        assert_eq!(decision, InternalHttpStatusDecision::TerminalClientError)
                    }
                    _ => assert_eq!(decision, InternalHttpStatusDecision::RetryServerError),
                }
            }
        }
    }

    #[derive(Clone, Copy)]
    enum FaultMode {
        TcpDropThenOk,
        Truncated200ThenOk,
        UnauthorizedRotateThenOk,
        ServiceUnavailableThenOk,
        TerminalBadRequest,
    }

    struct RotatingTokenSource {
        reads: AtomicUsize,
        rotate_after_first_check: bool,
    }

    impl awaken_service_auth_contract::ServiceBearerTokenSource for RotatingTokenSource {
        fn current_token(&self) -> Result<Arc<str>, String> {
            let ordinal = self.reads.fetch_add(1, Ordering::SeqCst);
            if self.rotate_after_first_check && ordinal >= 2 {
                Ok(Arc::from("rotated-token"))
            } else {
                Ok(Arc::from("initial-token"))
            }
        }
    }

    async fn spawn_fault_server(
        mode: FaultMode,
        ok_body: &'static str,
    ) -> (String, Arc<AtomicUsize>, tokio::task::JoinHandle<()>) {
        let hits = Arc::new(AtomicUsize::new(0));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let handle = tokio::spawn({
            let hits = hits.clone();
            async move {
                loop {
                    let Ok((mut socket, _)) = listener.accept().await else {
                        break;
                    };
                    let hits = hits.clone();
                    tokio::spawn(async move {
                        let mut buf = vec![0_u8; 8192];
                        let n = socket.read(&mut buf).await.unwrap_or(0);
                        let req = String::from_utf8_lossy(&buf[..n]);
                        let attempt = hits.fetch_add(1, Ordering::SeqCst);
                        match (mode, attempt) {
                            (FaultMode::TcpDropThenOk, 0) => {
                                drop(socket);
                            }
                            (FaultMode::Truncated200ThenOk, 0) => {
                                let partial = "{\"Ok\":";
                                let resp = format!(
                                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                                    partial.len(),
                                    partial
                                );
                                let _ = socket.write_all(resp.as_bytes()).await;
                            }
                            (FaultMode::UnauthorizedRotateThenOk, 0) => {
                                let _ = socket
                                    .write_all(
                                        b"HTTP/1.1 401 Unauthorized\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                                    )
                                    .await;
                            }
                            (FaultMode::UnauthorizedRotateThenOk, _) => {
                                assert!(
                                    req.contains("authorization: Bearer rotated-token")
                                        || req.contains("Authorization: Bearer rotated-token"),
                                    "retry after 401 must present the rotated token; got {req}"
                                );
                                let resp = format!(
                                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                                    ok_body.len(),
                                    ok_body
                                );
                                let _ = socket.write_all(resp.as_bytes()).await;
                            }
                            (FaultMode::ServiceUnavailableThenOk, 0) => {
                                let _ = socket
                                    .write_all(
                                        b"HTTP/1.1 503 Service Unavailable\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                                    )
                                    .await;
                            }
                            (FaultMode::TerminalBadRequest, _) => {
                                let _ = socket
                                    .write_all(
                                        b"HTTP/1.1 400 Bad Request\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                                    )
                                    .await;
                            }
                            _ => {
                                let resp = format!(
                                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                                    ok_body.len(),
                                    ok_body
                                );
                                let _ = socket.write_all(resp.as_bytes()).await;
                            }
                        }
                    });
                }
            }
        });
        (url, hits, handle)
    }

    #[tokio::test]
    async fn control_service_boundary_recovers_from_tcp_drop_truncated_200_401_and_503() {
        for (mode, expected_ok, expected_hits) in [
            (FaultMode::TcpDropThenOk, true, 2),
            (FaultMode::Truncated200ThenOk, true, 2),
            (FaultMode::UnauthorizedRotateThenOk, true, 2),
            (FaultMode::ServiceUnavailableThenOk, true, 2),
            (FaultMode::TerminalBadRequest, false, 1),
        ] {
            let (url, hits, server) = spawn_fault_server(mode, r#"{"Ok":null}"#).await;
            let tokens = Arc::new(RotatingTokenSource {
                reads: AtomicUsize::new(0),
                rotate_after_first_check: matches!(mode, FaultMode::UnauthorizedRotateThenOk),
            });
            let client = HttpControlServiceClient::with_token_source(url, tokens).unwrap();
            let result = client
                .get(&ScopeId("ws-fault".into()), "tool", "call-1")
                .await;
            assert_eq!(result.is_ok(), expected_ok);
            assert_eq!(hits.load(Ordering::SeqCst), expected_hits);
            server.abort();
        }
    }

    #[tokio::test]
    async fn worker_observation_boundary_recovers_from_tcp_drop_401_and_503() {
        for (mode, expected_ok, expected_hits) in [
            (FaultMode::TcpDropThenOk, true, 2),
            (FaultMode::UnauthorizedRotateThenOk, true, 2),
            (FaultMode::ServiceUnavailableThenOk, true, 2),
            (FaultMode::TerminalBadRequest, false, 1),
        ] {
            let (url, hits, server) = spawn_fault_server(mode, r#"{"Ok":[]}"#).await;
            let tokens = Arc::new(RotatingTokenSource {
                reads: AtomicUsize::new(0),
                rotate_after_first_check: matches!(mode, FaultMode::UnauthorizedRotateThenOk),
            });
            let client = HttpWorkerObservationSource::with_token_source(url, tokens).unwrap();
            let result = client.list().await;
            assert_eq!(result.is_ok(), expected_ok);
            assert_eq!(hits.load(Ordering::SeqCst), expected_hits);
            server.abort();
        }
    }

    #[tokio::test]
    async fn data_subject_boundary_recovers_from_tcp_drop_401_and_503() {
        for (mode, expected_ok, expected_hits) in [
            (FaultMode::TcpDropThenOk, true, 2),
            (FaultMode::UnauthorizedRotateThenOk, true, 2),
            (FaultMode::ServiceUnavailableThenOk, true, 2),
            (FaultMode::TerminalBadRequest, false, 1),
        ] {
            let (url, hits, server) = spawn_fault_server(mode, r#"{"Ok":3}"#).await;
            let tokens = Arc::new(RotatingTokenSource {
                reads: AtomicUsize::new(0),
                rotate_after_first_check: matches!(mode, FaultMode::UnauthorizedRotateThenOk),
            });
            let client = HttpCoordinatorContentEraser::with_token_source(url, tokens).unwrap();
            let subject = DataSubjectId("dsub_fault_test".into());
            let result = client.erase_subject(&subject).await;
            assert_eq!(result.is_ok(), expected_ok);
            if expected_ok {
                assert_eq!(result.unwrap(), 3);
            }
            assert_eq!(hits.load(Ordering::SeqCst), expected_hits);
            server.abort();
        }
    }

    #[tokio::test]
    async fn credential_rollout_boundary_recovers_from_tcp_drop_401_and_503() {
        use crate::credential_rollout_delivery::HttpManagedCredentialRolloutTarget;
        use awaken_credential_contract::{
            CredentialSourceId, ManagedCredentialAdoptionProgress,
            ManagedCredentialRolloutTarget as _,
        };
        use awaken_credential_vault::repo::{ManagedCredentialOperation, ManagedCredentialRollout};

        let event = ManagedCredentialRollout {
            id: "rollout-fault".into(),
            workspace_id: "ws-fault".into(),
            vault_id: "vlt-1".into(),
            credential_id: "crd-1".into(),
            source_id: CredentialSourceId("cred-1".into()),
            source_version: 2,
            credential_revision: 2,
            operation: ManagedCredentialOperation::Update,
        };

        for (mode, expected_ok, expected_hits) in [
            (FaultMode::TcpDropThenOk, true, 2),
            (FaultMode::UnauthorizedRotateThenOk, true, 2),
            (FaultMode::ServiceUnavailableThenOk, true, 2),
            (FaultMode::TerminalBadRequest, false, 1),
        ] {
            let hits = Arc::new(AtomicUsize::new(0));
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let url = format!("http://{}", listener.local_addr().unwrap());
            let server = tokio::spawn({
                let hits = hits.clone();
                async move {
                    loop {
                        let Ok((mut socket, _)) = listener.accept().await else {
                            break;
                        };
                        let hits = hits.clone();
                        tokio::spawn(async move {
                            let mut buf = vec![0_u8; 8192];
                            let n = socket.read(&mut buf).await.unwrap_or(0);
                            let req = String::from_utf8_lossy(&buf[..n]);
                            let attempt = hits.fetch_add(1, Ordering::SeqCst);
                            match (mode, attempt) {
                                (FaultMode::TcpDropThenOk, 0) => drop(socket),
                                (FaultMode::UnauthorizedRotateThenOk, 0) => {
                                    let _ = socket
                                        .write_all(b"HTTP/1.1 401 Unauthorized\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
                                        .await;
                                }
                                (FaultMode::UnauthorizedRotateThenOk, _) => {
                                    assert!(
                                        req.contains("authorization: Bearer rotated-token")
                                            || req.contains("Authorization: Bearer rotated-token")
                                    );
                                    let _ = socket
                                        .write_all(
                                            b"HTTP/1.1 204 No Content\r\nConnection: close\r\n\r\n",
                                        )
                                        .await;
                                }
                                (FaultMode::ServiceUnavailableThenOk, 0) => {
                                    let _ = socket
                                        .write_all(b"HTTP/1.1 503 Service Unavailable\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
                                        .await;
                                }
                                (FaultMode::TerminalBadRequest, _) => {
                                    let _ = socket
                                        .write_all(b"HTTP/1.1 400 Bad Request\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
                                        .await;
                                }
                                _ => {
                                    let _ = socket
                                        .write_all(
                                            b"HTTP/1.1 204 No Content\r\nConnection: close\r\n\r\n",
                                        )
                                        .await;
                                }
                            }
                        });
                    }
                }
            });
            let tokens = Arc::new(RotatingTokenSource {
                reads: AtomicUsize::new(0),
                rotate_after_first_check: matches!(mode, FaultMode::UnauthorizedRotateThenOk),
            });
            let client =
                HttpManagedCredentialRolloutTarget::with_token_source(url, tokens).unwrap();
            let result = client.rollout(&event).await;
            assert_eq!(result.is_ok(), expected_ok);
            if expected_ok {
                assert_eq!(
                    result.unwrap(),
                    ManagedCredentialAdoptionProgress::Converged
                );
            }
            assert_eq!(hits.load(Ordering::SeqCst), expected_hits);
            server.abort();
        }
    }
}
