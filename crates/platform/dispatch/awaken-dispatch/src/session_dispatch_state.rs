// @formal surface requirement=dispatch.durable_ingress.claim_and_delivery
// @formal reason: Pure, zero-IO single-Session Dispatch state machine and versioned snapshot codec;
// @formal reason: persistence adapters (SQL or cloud object storage) wrap this one transition authority.
//! Pure, zero-IO Dispatch state machine with versioned snapshot materialization.
//!
//! External persistence engines (such as cloud object storage) load a serialized
//! snapshot into [`SessionDispatchState`], execute any domain transition defined
//! on `awaken-dispatch-contract` ports (`DispatchEnqueue`, `DispatchClaims`,
//! `Inbox`, `DispatchOperationalFeed`, etc.), and atomically publish the
//! resulting snapshot alongside its derived [`DispatchPublicationMarker`]s,
//! [`DispatchIdentityRecord`]s, and conservative `next_claim_at` schedule bound.

pub use crate::claim_request::{
    CLAIM_RECEIPT_TTL_MS, CLAIM_REQUEST_CLOCK_SKEW_MS, ClaimReceiptRequest,
};
pub use crate::memory::SessionDispatchState;

/// Derived authority or writer-liveness marker produced by a [`SessionDispatchState`]
/// snapshot for external conditional-publication engines.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DispatchPublicationMarker {
    pub value: String,
    pub expires_ms: u64,
}

/// Immutable identity-routing record emitted when a [`SessionDispatchState`]
/// transition admits a new Run or pending input.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DispatchIdentityRecord {
    pub id: String,
    pub kind: String,
    pub payload: String,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        DispatchClaims as _, DispatchEnqueue as _, DispatchError, DispatchReads as _, Inbox as _,
        RunClaim, RunDispatch, SubmitOptions,
    };
    use awaken_agent_contract::agent::run::Id as RunId;
    use awaken_credential_contract::CredentialRealizationCapabilities;
    use awaken_dispatch_contract::{ClaimRequest, PendingInput, PendingInputPayload};
    use awaken_lease_testkit::ManualClock;
    use awaken_runtime_contract::resume::ResumeResult;
    use awaken_session_types::SessionPublicationCondition;
    use std::sync::Arc;

    fn sample_request(tag: &str) -> RunDispatch {
        RunDispatch::new(awaken_dispatch_testkit::worker_http::activation(tag))
    }

    #[tokio::test]
    async fn snapshot_round_trip_emits_markers_identity_records_and_next_claim_at() {
        let clock = Arc::new(ManualClock::new(10_000));
        let state = SessionDispatchState::from_snapshot(None, clock.clone()).unwrap();
        let before = state.snapshot().unwrap();
        assert_eq!(state.next_claim_at().unwrap(), None);
        assert!(state.publication_markers().unwrap().is_empty());

        // Enqueue a Run -> identity records contain run_accepted + thread_binding, due at 0.
        let req = sample_request("kernel-1");
        let run_id = req.run_id().clone();
        let thread_id = req.thread_id().clone();
        state
            .enqueue_with(req.clone(), SubmitOptions::default())
            .await
            .unwrap();
        let after_enqueue = state.snapshot().unwrap();
        assert_ne!(before, after_enqueue);
        assert_eq!(state.next_claim_at().unwrap(), Some(0));

        let records = state
            .identity_records_since(&before, "sesn_kernel_1")
            .unwrap();
        assert!(
            records
                .iter()
                .any(|r| r.id == format!("run:{}", run_id.0) && r.kind == "run_accepted")
        );
        assert!(
            records
                .iter()
                .any(|r| r.id == format!("thread:{}", thread_id.0) && r.kind == "thread_binding")
        );

        // Reload cold from snapshot -> claim -> publication markers carry commit + history-blocked.
        let reloaded =
            SessionDispatchState::from_snapshot(Some(&after_enqueue), clock.clone()).unwrap();
        let caps = CredentialRealizationCapabilities::default();
        let claimed = reloaded
            .claim("worker-a", 30_000, &caps)
            .await
            .unwrap()
            .expect("queued run must be claimable after snapshot round-trip");
        assert_eq!(claimed.request.run_id(), &run_id);
        assert_eq!(reloaded.next_claim_at().unwrap(), Some(40_000));

        let markers = reloaded.publication_markers().unwrap();
        assert!(markers.contains_key(&format!("history-blocked:{}", thread_id.0)));
        assert!(
            markers
                .keys()
                .any(|k| k.starts_with(&format!("commit:{}:worker-a:1:active", run_id.0)))
        );

        // Conditional claim authority matches live lease and fences stale epoch.
        let live_claim = RunClaim::from(&claimed.lease);
        let cond = SessionPublicationCondition::new("cond-1".into()).unwrap();
        let auth = reloaded
            .conditional_claim_authority(&live_claim, false, cond.clone())
            .unwrap();
        assert!(auth.is_some());
        let mut stale_claim = live_claim.clone();
        stale_claim.epoch = 99;
        assert!(
            reloaded
                .conditional_claim_authority(&stale_claim, false, cond)
                .unwrap()
                .is_none()
        );

        // Replayable claim receipt stays idempotent while lease is live and rejects target drift.
        let uuid7 =
            uuid::Uuid::new_v7(uuid::Timestamp::from_unix(uuid::NoContext, 10, 0)).to_string();
        let claim_req = ClaimRequest {
            request_id: uuid7.clone(),
            run_id: Some(run_id.clone()),
        };
        let receipt = ClaimReceiptRequest::new(&claim_req).expect("valid UUIDv7 claim request");
        assert!(receipt.live_at(10_000).unwrap());
        assert!(
            !receipt
                .live_at(10_000 + u64::try_from(CLAIM_RECEIPT_TTL_MS).unwrap() + 1)
                .unwrap()
        );

        reloaded
            .record_claim_request(uuid7.clone(), claim_req.clone(), claimed.clone(), 50_000, 0)
            .unwrap();
        let replayed = reloaded
            .requested_claim(&uuid7, &claim_req)
            .unwrap()
            .expect("recorded claim must replay")
            .expect("live lease must return claimed");
        assert_eq!(replayed.lease.epoch(), claimed.lease.epoch());

        let drifted = ClaimRequest {
            request_id: uuid7.clone(),
            run_id: Some(RunId("run_other".into())),
        };
        let drift_err = reloaded.requested_claim(&uuid7, &drifted).unwrap_err();
        assert!(matches!(drift_err, DispatchError::Conflict(_)));

        // Discovery snapshot merges two independent Session snapshots and refuses duplicate runs.
        let state_b = SessionDispatchState::from_snapshot(None, clock.clone()).unwrap();
        state_b
            .enqueue_with(sample_request("kernel-2"), SubmitOptions::default())
            .await
            .unwrap();
        let snap_b = state_b.snapshot().unwrap();

        let merged = SessionDispatchState::discovery_snapshot(
            &[Some(after_enqueue.as_str()), Some(snap_b.as_str())],
            clock.clone(),
        )
        .unwrap();
        assert_eq!(merged.list_dispatches().await.unwrap().len(), 2);

        let dup_err = SessionDispatchState::discovery_snapshot(
            &[Some(after_enqueue.as_str()), Some(after_enqueue.as_str())],
            clock.clone(),
        )
        .unwrap_err();
        assert!(matches!(dup_err, DispatchError::Rejected(_)));

        // Pending input emits input_binding identity record.
        let pre_input = reloaded.snapshot().unwrap();
        reloaded
            .append(PendingInput {
                message_id: "msg_kernel_1".into(),
                run_id: run_id.clone(),
                thread_id: thread_id.clone(),
                available_at_ms: None,
                payload: PendingInputPayload::delivery(
                    "corr_1".into(),
                    ResumeResult::Input("approved".into()),
                    Vec::new(),
                ),
            })
            .await
            .unwrap();
        let input_records = reloaded
            .identity_records_since(&pre_input, "sesn_kernel_1")
            .unwrap();
        assert!(
            input_records
                .iter()
                .any(|r| r.id == "input:msg_kernel_1" && r.kind == "input_binding")
        );

        // Exact operator input observation rejects foreign delivery evidence fail-closed.
        let obs_err = reloaded
            .exact_claim_operator_input(&live_claim, false, "msg_kernel_1")
            .unwrap_err();
        assert!(matches!(obs_err, DispatchError::Conflict(_)));
    }

    #[test]
    fn unsupported_snapshot_format_and_non_v7_claim_request_fail_closed() {
        let clock = Arc::new(ManualClock::new(10_000));
        let err =
            SessionDispatchState::from_snapshot(Some(r#"{"format":999}"#), clock).unwrap_err();
        assert!(matches!(err, DispatchError::Rejected(_)));

        let bad_req = ClaimRequest {
            request_id: "not-a-uuid-v7".into(),
            run_id: None,
        };
        assert!(matches!(
            ClaimReceiptRequest::new(&bad_req),
            Err(DispatchError::Rejected(_))
        ));
    }

    #[test]
    fn empty_snapshot_decodes_to_clean_state_and_rejects_corrupt_json() {
        let clock = Arc::new(ManualClock::new(10_000));
        let empty = SessionDispatchState::from_snapshot(None, clock.clone()).unwrap();
        assert_eq!(empty.next_claim_at().unwrap(), None);
        assert!(empty.publication_markers().unwrap().is_empty());

        let corrupt = SessionDispatchState::from_snapshot(Some("{not json"), clock).unwrap_err();
        assert!(matches!(corrupt, DispatchError::Unavailable(_)));
    }
}
