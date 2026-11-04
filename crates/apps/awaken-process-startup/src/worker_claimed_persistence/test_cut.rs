// @formal surface exclude=test_only
// @formal owner crates/apps/awaken-process-startup/src/worker_claimed_persistence/gate.rs
// @formal reason: A per-instance one-shot poll cut exposes an existing final-admission boundary; it authorizes nothing.
//! Controlled cuts only for this crate's original actual-HTTP fixtures.
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicUsize, Ordering};
use tokio::sync::{Notify, Semaphore};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum FinalAdmissionCutKind {
    AbsentActivityReceipt,
    PreparedResumeReadValidation,
    PreparedResumeRootCommit,
    /// After the typed settlement read returns its full prefix, before its
    /// read-only transaction finishes. Armed by [`SettlementReadFault`].
    SettlementAfterRead,
}

/// What the typed settlement read does after its real full-prefix read.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum SettlementReadFault {
    /// Unarmed: the original read finishes normally.
    None = 0,
    /// Hold the sole transaction connection until the request is aborted.
    Hold = 1,
    /// Lose the owned connection, so the original ROLLBACK reports failure.
    LoseConnection = 2,
}

pub(crate) struct FinalAdmissionTestCut {
    kind: FinalAdmissionCutKind,
    armed: AtomicBool,
    skip_matches: AtomicUsize,
    read_basis_moves: AtomicUsize,
    reached: Notify,
    proceed: Semaphore,
    settlement_fault: AtomicU8,
    settlement_reads: AtomicUsize,
    operator_reads: AtomicUsize,
}
impl FinalAdmissionTestCut {
    pub(crate) fn new(kind: FinalAdmissionCutKind) -> Self {
        Self::after_matching(kind, 0)
    }
    pub(crate) fn after_matching(kind: FinalAdmissionCutKind, skip: usize) -> Self {
        Self {
            kind,
            armed: AtomicBool::new(true),
            skip_matches: AtomicUsize::new(skip),
            read_basis_moves: AtomicUsize::new(0),
            reached: Notify::new(),
            proceed: Semaphore::new(0),
            settlement_fault: AtomicU8::new(SettlementReadFault::None as u8),
            settlement_reads: AtomicUsize::new(0),
            operator_reads: AtomicUsize::new(0),
        }
    }
    pub(super) async fn pause(&self, kind: FinalAdmissionCutKind) {
        if self.kind != kind {
            return;
        }
        if self
            .skip_matches
            .fetch_update(Ordering::AcqRel, Ordering::Acquire, |remaining| {
                remaining.checked_sub(1)
            })
            .is_ok()
        {
            return;
        }
        if self.armed.swap(false, Ordering::AcqRel) {
            // This point is before BEGIN/claim locking. The concurrent real
            // request or takeover must retain the original cap1 connection.
            self.reached.notify_one();
            self.proceed
                .acquire()
                .await
                .expect("the fixture keeps its gate")
                .forget();
        }
    }
    pub(crate) fn remaining_skips(&self) -> usize {
        self.skip_matches.load(Ordering::Acquire)
    }
    pub(super) fn observe_claim_result(
        &self,
        result: &Result<(), awaken_session_application::SessionMutationError>,
    ) {
        if matches!(
            result,
            Err(awaken_session_application::SessionMutationError::Conflict)
        ) {
            self.read_basis_moves.fetch_add(1, Ordering::SeqCst);
        }
    }
    pub(crate) fn observed_read_basis_moves(&self) -> usize {
        self.read_basis_moves.load(Ordering::SeqCst)
    }
    pub(crate) async fn reached(&self) {
        self.reached.notified().await;
    }
    pub(crate) fn release(&self) {
        self.proceed.add_permits(1);
    }
    pub(crate) fn arm_settlement(&self, fault: SettlementReadFault) {
        self.settlement_fault.store(fault as u8, Ordering::SeqCst);
    }
    /// Typed settlement reads that completed their real full-prefix read
    /// while a fault was armed.
    pub(crate) fn settlement_reads(&self) -> usize {
        self.settlement_reads.load(Ordering::SeqCst)
    }
    /// Operator-input reads whose own transaction committed.
    pub(crate) fn operator_reads(&self) -> usize {
        self.operator_reads.load(Ordering::SeqCst)
    }
    pub(super) async fn after_settlement_read(&self, connection: &mut sqlx::PgConnection) {
        if self.kind != FinalAdmissionCutKind::SettlementAfterRead {
            return;
        }
        match self.settlement_fault.load(Ordering::SeqCst) {
            1 => {
                self.settlement_reads.fetch_add(1, Ordering::SeqCst);
                self.reached.notify_one();
                std::future::pending::<()>().await;
            }
            2 => {
                self.settlement_reads.fetch_add(1, Ordering::SeqCst);
                // A statement error would only roll back the read; terminate
                // this owned backend so the original ROLLBACK itself fails.
                assert!(
                    sqlx::query("SELECT pg_terminate_backend(pg_backend_pid())")
                        .execute(connection)
                        .await
                        .is_err()
                );
            }
            _ => {}
        }
    }
    pub(super) fn observe_operator_read(&self) {
        self.operator_reads.fetch_add(1, Ordering::SeqCst);
    }
}
