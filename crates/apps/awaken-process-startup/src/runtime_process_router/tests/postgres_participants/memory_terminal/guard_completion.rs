//! Fault-only cut at the selected typed claimed settlement read, after its real read.
use super::*;
use crate::worker_claimed_persistence::test_cut::{FinalAdmissionTestCut, SettlementReadFault};
use awaken_dispatch::SettleRequest;
use tower::ServiceExt as _;

/// The selected PostgreSQL claim owner is the only recovery path this fixture
/// exercises. Its existing controlled cut runs after the actual full-prefix
/// read and before the read's own transaction finishes; nothing is wrapped.
pub(in super::super) struct CompletionFaults {
    cut: Arc<FinalAdmissionTestCut>,
}

fn request(
    identity: &awaken_worker_contract::WorkerIdentity,
    claim: &RunClaim,
) -> axum::http::Request<axum::body::Body> {
    // Serialize the original public transport DTO, rather than a parallel
    // payload. This clone of the actual process router retains its original
    // authenticator, registered incarnation, claim/physical/Work source roles.
    let body = SettleRequest {
        identity: Some(identity.clone()),
        run_id: claim.run_id.0.clone(),
        epoch: claim.epoch,
        outcome: DispatchOutcome::Done,
        consumed: Vec::new(),
    };
    axum::http::Request::builder()
        .method("POST")
        .uri("/v1/worker/dispatch/settle")
        .header("content-type", "application/json")
        .header(
            awaken_worker_transport_security::WORKER_ID_HEADER,
            identity.worker_id.as_str(),
        )
        .body(axum::body::Body::from(serde_json::to_vec(&body).unwrap()))
        .unwrap()
}

impl CompletionFaults {
    pub(in super::super) fn new(cut: Arc<FinalAdmissionTestCut>) -> Self {
        Self { cut }
    }

    pub(in super::super) fn observe_phase(&self, pool: &sqlx::PgPool, phase: &str) {
        eprintln!(
            "PG participant {phase}: pool_size={} idle={} settlement_reads={} operator_reads={}",
            pool.size(),
            pool.num_idle(),
            self.cut.settlement_reads(),
            self.cut.operator_reads(),
        );
    }

    /// Operator-input reads whose own transaction committed on the typed owner.
    pub(in super::super) fn operator_reads(&self) -> usize {
        self.cut.operator_reads()
    }

    pub(in super::super) async fn exercise(&self, case: Exercise<'_>) {
        // MM5: real inner read succeeds while the sole PG transaction is held;
        // abort only that owned oneshot handler -> real Drop rollback, reusable
        // same pool, no additional Memory callback/intent over A.
        // MM6: exact same route/read, own connection loss before release ->
        // original unavailable HTTP response, same zero-effect invariant.
        // Finally the caller unblocks A's already-released original observer.
        let Exercise {
            router,
            identity,
            claim,
            probe,
            extractions,
            pool,
        } = case;
        let baseline = probe.entries.load(Ordering::SeqCst);
        assert_eq!(
            baseline, 1,
            "MM first real callback A is held before intent put"
        );
        let intent_id = format!(
            "memory-extraction:{}:{}",
            "pg-participant-session",
            claim.run_id.0.as_str()
        );
        self.cut.arm_settlement(SettlementReadFault::Hold);
        let mut aborted = tokio::spawn(router.clone().oneshot(request(identity, claim)));
        let arrived = tokio::time::timeout(Duration::from_secs(5), async {
            tokio::select! {
                () = self.cut.reached() => {}
                result = &mut aborted => panic!("MM5 refused before actual held-prefix fault: {result:?}"),
            }
        }).await;
        if arrived.is_err() {
            aborted.abort();
            let _ = aborted.await;
            panic!("MM5 same-connection held prefix was not reached");
        }
        aborted.abort();
        assert!(aborted.await.unwrap_err().is_cancelled());
        self.assert_closed_and_no_callback(probe, extractions, pool, &intent_id, baseline)
            .await;

        self.cut.arm_settlement(SettlementReadFault::LoseConnection);
        let response = stage("MM6 actual same-router completion failure", async {
            router.clone().oneshot(request(identity, claim)).await
        })
        .await;
        assert_eq!(
            response.status(),
            axum::http::StatusCode::SERVICE_UNAVAILABLE,
            "MM6 actual release failure, not arbitrary rejection"
        );
        assert_eq!(
            self.cut.settlement_reads(),
            2,
            "both requests completed the original full-prefix read"
        );
        self.assert_closed_and_no_callback(probe, extractions, pool, &intent_id, baseline)
            .await;
        self.cut.arm_settlement(SettlementReadFault::None);
    }

    async fn assert_closed_and_no_callback(
        &self,
        probe: &ReleaseProbe,
        extractions: &dyn MemoryExtractionRepository,
        pool: &sqlx::PgPool,
        intent_id: &str,
        baseline: usize,
    ) {
        // The aborted/failed transaction must be gone: the sole cap1 connection
        // is reusable and carries no leaked Repeatable Read transaction.
        let mut available = stage(
            "MM actual same-pool connection reusable after abort/release failure",
            pool.acquire(),
        )
        .await;
        let isolation: String = stage(
            "MM no leaked outer RR transaction",
            sqlx::query_scalar("SHOW transaction_isolation").fetch_one(&mut *available),
        )
        .await;
        assert_eq!(isolation, "read committed");
        drop(available);
        assert_eq!(probe.entries.load(Ordering::SeqCst), baseline);
        assert_eq!(probe.writes.load(Ordering::SeqCst), 0);
        assert!(
            stage(
                "MM no early real Memory intent",
                extractions.get_extraction(intent_id)
            )
            .await
            .is_none()
        );
    }
}

pub(in super::super) struct Exercise<'a> {
    pub router: &'a axum::Router,
    pub identity: &'a awaken_worker_contract::WorkerIdentity,
    pub claim: &'a RunClaim,
    pub probe: &'a ReleaseProbe,
    pub extractions: &'a dyn MemoryExtractionRepository,
    pub pool: &'a sqlx::PgPool,
}
