//! The original signed claim/Work/physical preparation floor on the current Main control owner.
use super::*;

fn preparation_counts(control: &RecordingSessionControl) -> (usize, usize) {
    (
        control.begins.lock().unwrap().len(),
        control.renewals.lock().unwrap().len(),
    )
}

pub(super) async fn verify_preparation_floor_over_signed_http(
    queue: &dyn awaken_dispatch_contract::DispatchClaims,
    signed: (&WorkerUpstream, &WorkerIdentity),
    directory: &TestWorkerDirectory,
    dispatch: &MemoryDispatchStore,
    clocks: (&ManualClock, &ManualClock),
    recorders: (&RecordingSessionControl, &RecordingSessionWorkAuthority),
    resources: &awaken_session_configuration_contract::resource::SessionResourceManifest,
) {
    use awaken_dispatch_contract::{
        DispatchAdministration as _, DispatchClaims as _, DispatchCommitAuthority as _,
        DispatchEnqueue as _, DispatchExecution as _,
    };
    use awaken_session_execution_contract::SessionRealizationControlDisposition;
    use awaken_time::WallClockExt as _;
    use awaken_worker_contract::WorkerCurrentSource as _;

    let (clock, dispatch_clock) = clocks;
    let (control, work) = recorders;
    let (upstream, identity) = signed;

    // Original signed caller, store, clocks, Work observer and Main control recorder:
    // C1 Ready/current Worker + exact fresh HTTP claim/Work; C2 None/Some; C3 row.
    // H1 cancelled->live successor: StaleOwnership; H2 exact occupied and H3
    // predecessor occupied after normal reclaim: NotReady; H4 expired exact row
    // and H5 foreign Session: original earlier denial. All ten cells must leave
    // actual begin/renew unchanged. All other preflight causes are satisfied:
    // None retains Main's borrowed begin gate; deleting the pre-renew canonical
    // gate lets Some mutate the renewal recorder and violates its zero-effect
    // oracle. Some setup uses that fresh Session's actual positive directive.
    // The retired retained-plan's lazy/drop/once completion laws are exercised
    // at the real Model completion producer/PG participants, not a fake wrapper.
    //
    // Constraint: Memory guarded_claim_row builds slot facts from paired equal
    // presence/match booleans, so Corrupt is not transport-constructible here.
    // Its private State and the fresh borrowed context lock cannot be poisoned
    // through this HTTP surface. Original adapter unit rows retain those exact
    // Corrupt/poison laws; they are not claimed as HTTP or PostgreSQL coverage.
    // Other IS reachable: public begin -> shorten lease -> expire -> reclaim;
    // its predecessor remains until the existing finish_attempt acknowledgment.
    let client = WorkerControlClient::new(upstream.clone());
    assert_eq!(clock.now_ms(), dispatch_clock.now_ms());
    assert!(!work.retired.load(Ordering::SeqCst));
    // T20 may have released the previous Work. None is available, not an
    // authorization: each fresh signed claim below must acquire its own receipt.
    for continuation_requested in [false, true] {
        for rule in ["cancelled", "exact", "other", "expired", "foreign"] {
            let current = directory
                .current(&identity.worker_id)
                .await
                .unwrap()
                .unwrap();
            assert_eq!(current.snapshot.identity, *identity);
            assert_eq!(current.snapshot.state, WorkerState::Ready);
            assert!(clock.now_ms() < current.snapshot.expires_at_ms);
            assert!(clock.now_ms() < OBSERVED_WORK_EXPIRY_MS);
            let tag = format!("prepare-floor-{rule}-{continuation_requested}");
            let mut input = activation();
            input.run_id = RunId(format!("run-{tag}"));
            input.thread_id = ThreadId(format!("thread-{tag}"));
            let mut request = standard_worker_dispatch(input);
            // Reuse T31's frozen resource envelope: Session-owned state needs
            // real Work, while this remains an ordinary executable Root. A
            // self-affinity Session Root without activity needs reservation.
            request.session_resources =
                Some(awaken_dispatch::SessionResourceEnvelope::at_revision(
                    resources.workspace_id.clone(),
                    resources.revision,
                    resources.encode_resources().unwrap(),
                ));
            assert!(request.requires_session_work_authority());
            assert_eq!(
                request.admission_shape(),
                awaken_dispatch_contract::DispatchAdmissionShape::OrdinaryRoot
            );
            let run = request.run_id().clone();
            let session = request.session_thread_id().0.clone();
            dispatch.enqueue(request).await.unwrap();
            let claimed = queue
                .claim_run(&run, &identity.lease_owner(), 30_000, &Default::default())
                .await
                .unwrap()
                .expect("H canonical fresh signed claim");
            let mut claim = awaken_dispatch::RunClaim::from(&claimed.lease);
            let receipt = claimed
                .session_work_authority
                .as_ref()
                .expect("H actual claimed Work receipt")
                .clone();
            assert_eq!(receipt.session_id().as_str(), session);
            assert_eq!(receipt.worker_owner(), identity.lease_owner());
            assert_eq!(
                work.owner.lock().unwrap().as_deref(),
                Some(identity.lease_owner().as_str()),
                "H actual signed claim owns this Work before the invalid transition"
            );
            let continuation = if continuation_requested {
                let before = preparation_counts(control);
                let value = client
                    .resume_session(identity, &claim, &session, Some(&receipt), None)
                    .await
                    .unwrap()
                    .expect("H positive setup for this Session");
                assert_eq!(preparation_counts(control), (before.0 + 1, before.1));
                assert_eq!(
                    value.authority.lease.runtime_incarnation,
                    identity.lease_owner()
                );
                Some(value.authority.lease)
            } else {
                None
            };
            let mut predecessor = None;
            match rule {
                "cancelled" => {
                    dispatch
                        .cancel(&run)
                        .await
                        .unwrap()
                        .expect("H1 cancellation recorded");
                    let successor = dispatch
                        .claim_run_compatible(&run, &current.snapshot, 30_000)
                        .await
                        .unwrap()
                        .expect("H1 cancellation is still deliverable");
                    let next = awaken_dispatch::RunClaim::from(&successor.lease);
                    assert!(next.epoch > claim.epoch, "H1 original lease was fenced");
                    claim = next;
                    // Same Session/Worker, fixed original Work grant remains current;
                    // cancellation is never presented as a new Work authorization.
                }
                "exact" | "other" => {
                    assert_eq!(
                        dispatch.begin_attempt(&claim, None).await.unwrap(),
                        AttemptAdmission::Applied
                    );
                    predecessor = Some(claim.clone());
                    if rule == "other" {
                        assert_eq!(
                            dispatch.renew_lease(&claim, 1).await.unwrap(),
                            awaken_dispatch::LeaseRenewalOutcome::Current
                        );
                        clock.advance(2);
                        dispatch_clock.advance(2);
                        let current = directory
                            .current(&identity.worker_id)
                            .await
                            .unwrap()
                            .unwrap();
                        let successor = dispatch
                            .claim_run_compatible(&run, &current.snapshot, 30_000)
                            .await
                            .unwrap()
                            .expect("H3 live successor claim");
                        let next = awaken_dispatch::RunClaim::from(&successor.lease);
                        let expected_epoch =
                            awaken_lease_contract::fence::Epoch::successor_of_granted(Some(
                                claim.epoch,
                            ))
                            .expect("H3 granted predecessor epoch")
                            .get();
                        assert_eq!(next.epoch, expected_epoch, "H3 exact successor");
                        claim = next;
                        assert_eq!(
                            dispatch.begin_attempt(&claim, None).await.unwrap(),
                            AttemptAdmission::Blocked,
                            "H3 predecessor did not become stopped on expiry"
                        );
                    }
                }
                "expired" => {
                    assert_eq!(
                        dispatch.renew_lease(&claim, 1).await.unwrap(),
                        awaken_dispatch::LeaseRenewalOutcome::Current
                    );
                    clock.advance(2);
                    dispatch_clock.advance(2);
                }
                "foreign" => {}
                _ => unreachable!("closed test table"),
            }
            let guard = dispatch
                .lock_commit_epoch(&claim)
                .await
                .unwrap()
                .expect("H exact row is observable");
            assert_eq!(guard.is_live_at(clock.now_ms()), rule != "expired");
            assert_eq!(guard.cancellation_requested(), rule == "cancelled");
            if matches!(rule, "exact" | "other") {
                assert!(!guard.permits_settlement(), "H2/H3 nonempty source");
            }
            guard.release().await.unwrap();
            let before = preparation_counts(control);
            let target = if rule == "foreign" {
                format!("foreign-{session}")
            } else {
                session
            };
            let error = client
                .resume_session(
                    identity,
                    &claim,
                    &target,
                    Some(&receipt),
                    continuation.as_ref(),
                )
                .await
                .expect_err("H invalid original claim facts refuse before control mutation");
            // A separate signed wire observation preserves the old Boundary400
            // envelope, distinct from the late typed cancel/physical refusal.
            let path = "/v1/worker/session/resume";
            let response = upstream
                .authorize(
                    "POST",
                    path,
                    upstream
                        .client()
                        .post(format!("{}{path}", upstream.base_url())),
                )
                .unwrap()
                .json(&serde_json::json!({
                    "identity": identity, "claim": claim, "session_id": target,
                    "session_work_authority": receipt, "continuation": continuation,
                }))
                .send()
                .await
                .unwrap();
            let status = response.status();
            let body: serde_json::Value = response.json().await.unwrap();
            super::error_classes::assert_resume_guard_failure(rule, status, &body);
            assert_eq!(
                preparation_counts(control),
                before,
                "H {rule} Some={continuation_requested}: no begin/renew"
            );
            if matches!(rule, "exact" | "other") {
                assert!(
                    error.is_not_ready(),
                    "H2/H3 original typed physical-slot refusal"
                );
            }
            if rule == "cancelled" {
                assert_eq!(
                    error.disposition(),
                    SessionRealizationControlDisposition::NotReady,
                    "H1 stale realization waits without spending the Run budget"
                );
            }
            // This is the fixture's original physical acknowledgment, after
            // rejection. It is not a Session control or completion effect.
            if let Some(predecessor) = predecessor {
                assert_eq!(
                    dispatch.finish_attempt(&predecessor, None).await.unwrap(),
                    SettleOutcome::Applied
                );
            }
            assert_eq!(clock.now_ms(), dispatch_clock.now_ms());
            assert!(clock.now_ms() < OBSERVED_WORK_EXPIRY_MS);
        }
    }
}
