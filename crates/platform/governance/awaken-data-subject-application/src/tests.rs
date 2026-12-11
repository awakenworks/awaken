// @formal evidence data_subject.stale_writer_never_applies
// @formal evidence erasure.accountability_stamp_follows_all_targets
// @formal evidence erasure.checkpoint_never_forgets_completed_targets
// @formal evidence erasure.completion_requires_accountability_stamp
// @formal evidence erasure.each_target_is_counted_once
use super::*;
use awaken_lease_testkit::ManualClock;
use std::sync::Mutex;

#[derive(Default)]
struct InMemoryDataSubjectRepo {
    subjects: Mutex<BTreeMap<String, DataSubject>>,
    erasures: Mutex<BTreeMap<String, ErasureProgress>>,
    subject_reads: std::sync::atomic::AtomicUsize,
    subject_cas: std::sync::atomic::AtomicUsize,
    progress_cas: std::sync::atomic::AtomicUsize,
}

impl InMemoryDataSubjectRepo {
    fn new() -> Self {
        Self::default()
    }
}

#[async_trait]
impl DataSubjectRepo for InMemoryDataSubjectRepo {
    async fn create(&self, subject: DataSubject) -> Result<(), DataSubjectError> {
        let mut subjects = self.subjects.lock().expect("test subjects");
        if subjects.contains_key(&subject.id.0) {
            return Err(DataSubjectError::AlreadyExists(subject.id.0));
        }
        subjects.insert(subject.id.0.clone(), subject);
        Ok(())
    }

    async fn compare_and_swap(
        &self,
        expected_revision: u64,
        subject: DataSubject,
    ) -> Result<(), DataSubjectError> {
        self.subject_cas
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let mut subjects = self.subjects.lock().expect("test subjects");
        match subjects.get(&subject.id.0) {
            Some(current) if subject.follows_revision(expected_revision, current.revision) => {
                subjects.insert(subject.id.0.clone(), subject);
                Ok(())
            }
            _ => Err(DataSubjectError::Conflict(subject.id.0)),
        }
    }

    async fn get(&self, id: &DataSubjectId) -> Result<DataSubject, DataSubjectError> {
        self.subject_reads
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        self.subjects
            .lock()
            .expect("test subjects")
            .get(&id.0)
            .cloned()
            .ok_or_else(|| DataSubjectError::NotFound(id.0.clone()))
    }

    async fn list(&self, org: &str) -> Result<Vec<DataSubject>, DataSubjectError> {
        Ok(self
            .subjects
            .lock()
            .expect("test subjects")
            .values()
            .filter(|subject| subject.org == org)
            .cloned()
            .collect())
    }
}

#[async_trait]
impl ErasureJobRepo for InMemoryDataSubjectRepo {
    async fn load(&self, id: &DataSubjectId) -> Result<Option<ErasureProgress>, DataSubjectError> {
        Ok(self
            .erasures
            .lock()
            .expect("test erasures")
            .get(&id.0)
            .cloned())
    }

    async fn compare_and_swap_progress(
        &self,
        id: &DataSubjectId,
        expected_revision: Option<u64>,
        progress: &ErasureProgress,
    ) -> Result<(), DataSubjectError> {
        self.progress_cas
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let mut erasures = self.erasures.lock().expect("test erasures");
        if !progress.follows(expected_revision, erasures.get(&id.0)) {
            return Err(DataSubjectError::Conflict(id.0.clone()));
        }
        erasures.insert(id.0.clone(), progress.clone());
        Ok(())
    }
}
use awaken_data_governance_contract::{DataSubjectConsentSource, DataSubjectResolver};

fn granted(purpose: Purpose) -> ConsentGrant {
    ConsentGrant {
        purpose,
        status: ConsentStatus::Granted,
        basis: LawfulBasis::Consent,
        granted_at: 1,
        version: "v1".into(),
    }
}

// DS3: a Pending (in-flight, not-yet-a-permit) grant ceils to Structured, the
// same as no grant at all — only an active `Granted` grant lifts to Full.
#[test]
fn consent_ceiling_pending_grant_is_structured() {
    let mut s = DataSubject::new(DataSubjectId("dsub_1".into()), "org_1", 0);
    s.upsert_consent(ConsentGrant {
        status: ConsentStatus::Pending,
        ..granted(Purpose::TelemetryContent)
    });
    assert_eq!(
        s.consent_ceiling(Purpose::TelemetryContent),
        ContentCapture::Structured
    );
}

// FAIL-CLOSED: if the aggregate is deserialized from a legacy/tampered blob
// that holds BOTH a Withdrawn and a Granted grant for one purpose (a state the
// writer never produces), the read must honour the withdrawal — otherwise a
// withdrawn subject leaks as `Full` (a GDPR breach). `consents` is a pub field,
// so we can construct that broken state directly, as a bad blob would.
#[test]
fn consent_ceiling_withdrawal_vetoes_a_stale_granted_duplicate() {
    let mut s = DataSubject::new(DataSubjectId("dsub_1".into()), "org_1", 0);
    s.consents.push(granted(Purpose::TelemetryContent));
    s.consents.push(ConsentGrant {
        status: ConsentStatus::Withdrawn,
        ..granted(Purpose::TelemetryContent)
    });
    assert_eq!(
        s.consent_ceiling(Purpose::TelemetryContent),
        ContentCapture::Structured,
        "a Withdrawn grant must veto a coexisting stale Granted grant"
    );
    // order-independent: withdrawal first, grant second, same verdict.
    let mut s2 = DataSubject::new(DataSubjectId("dsub_2".into()), "org_1", 0);
    s2.consents.push(ConsentGrant {
        status: ConsentStatus::Withdrawn,
        ..granted(Purpose::TelemetryContent)
    });
    s2.consents.push(granted(Purpose::TelemetryContent));
    assert_eq!(
        s2.consent_ceiling(Purpose::TelemetryContent),
        ContentCapture::Structured
    );
}

// upsert (b): at most one grant per purpose, even across several purposes —
// re-upserting one purpose supersedes only that purpose's grant.
#[test]
fn upsert_keeps_at_most_one_grant_per_purpose() {
    let mut s = DataSubject::new(DataSubjectId("dsub_1".into()), "org_1", 0);
    s.upsert_consent(granted(Purpose::TelemetryContent));
    s.upsert_consent(granted(Purpose::EvalRecording));
    assert_eq!(s.consents.len(), 2, "two distinct purposes coexist");
    // Re-upsert TelemetryContent as Withdrawn: supersedes only that purpose.
    s.upsert_consent(ConsentGrant {
        status: ConsentStatus::Withdrawn,
        ..granted(Purpose::TelemetryContent)
    });
    assert_eq!(s.consents.len(), 2, "still at most one per purpose");
    assert_eq!(
        s.consent_ceiling(Purpose::TelemetryContent),
        ContentCapture::Structured,
        "superseded to Withdrawn"
    );
    assert_eq!(
        s.consent_ceiling(Purpose::EvalRecording),
        ContentCapture::Full,
        "the other purpose is untouched"
    );
}

#[test]
fn consent_ceiling_is_full_only_with_an_active_grant() {
    let mut s = DataSubject::new(DataSubjectId("dsub_1".into()), "org_1", 0);
    assert_eq!(
        s.consent_ceiling(Purpose::TelemetryContent),
        ContentCapture::Structured
    );
    s.upsert_consent(granted(Purpose::TelemetryContent));
    assert_eq!(
        s.consent_ceiling(Purpose::TelemetryContent),
        ContentCapture::Full
    );
    // A different purpose is unaffected.
    assert_eq!(
        s.consent_ceiling(Purpose::EvalRecording),
        ContentCapture::Structured
    );
}

#[test]
fn mark_erased_withdraws_grants_but_keeps_them_as_audit() {
    let mut s = DataSubject::new(DataSubjectId("dsub_1".into()), "org_1", 0);
    s.upsert_consent(granted(Purpose::TelemetryContent));
    s.mark_erased(999);
    // The grant is RETAINED (accountability proof), just withdrawn.
    assert_eq!(s.consents.len(), 1);
    assert_eq!(s.consents[0].status, ConsentStatus::Withdrawn);
    assert_eq!(s.erased_at, Some(999));
    assert_eq!(
        s.consent_ceiling(Purpose::TelemetryContent),
        ContentCapture::Structured
    );
}

#[test]
fn upsert_supersedes_same_purpose_and_keeps_withdrawal() {
    let mut s = DataSubject::new(DataSubjectId("dsub_1".into()), "org_1", 0);
    s.upsert_consent(granted(Purpose::TelemetryContent));
    s.upsert_consent(ConsentGrant {
        status: ConsentStatus::Withdrawn,
        ..granted(Purpose::TelemetryContent)
    });
    assert_eq!(s.consents.len(), 1);
    assert_eq!(
        s.consent_ceiling(Purpose::TelemetryContent),
        ContentCapture::Structured
    );
}

// upsert transition (Pending → Granted): completing an in-flight enrollment
// supersedes the Pending grant and lifts the ceiling to Full.
#[test]
fn upsert_pending_then_granted_completes_enrollment() {
    let mut s = DataSubject::new(DataSubjectId("dsub_1".into()), "org_1", 0);
    s.upsert_consent(ConsentGrant {
        status: ConsentStatus::Pending,
        ..granted(Purpose::TelemetryContent)
    });
    assert_eq!(
        s.consent_ceiling(Purpose::TelemetryContent),
        ContentCapture::Structured,
        "Pending does not permit"
    );
    s.upsert_consent(granted(Purpose::TelemetryContent));
    assert_eq!(s.consents.len(), 1, "still at most one per purpose");
    assert_eq!(
        s.consent_ceiling(Purpose::TelemetryContent),
        ContentCapture::Full,
        "enrollment completed → Full"
    );
}

// upsert transition (Withdrawn → Granted): a re-consent after withdrawal
// supersedes the withdrawal and restores the Full ceiling.
#[test]
fn upsert_reconsent_after_withdrawal_restores_full() {
    let mut s = DataSubject::new(DataSubjectId("dsub_1".into()), "org_1", 0);
    s.upsert_consent(ConsentGrant {
        status: ConsentStatus::Withdrawn,
        ..granted(Purpose::TelemetryContent)
    });
    assert_eq!(
        s.consent_ceiling(Purpose::TelemetryContent),
        ContentCapture::Structured
    );
    // Re-consent with a fresh (newer) version.
    s.upsert_consent(ConsentGrant {
        version: "v2".into(),
        granted_at: 2,
        ..granted(Purpose::TelemetryContent)
    });
    assert_eq!(
        s.consents.len(),
        1,
        "withdrawal was superseded, not appended"
    );
    assert_eq!(s.consents[0].version, "v2");
    assert_eq!(
        s.consent_ceiling(Purpose::TelemetryContent),
        ContentCapture::Full
    );
}

// mark_erased on a subject with NO grants: stamps erased_at + updated_at and
// leaves the (empty) consent set as-is — no residue, and safe to call.
#[test]
fn mark_erased_without_consents_stamps_and_leaves_no_residue() {
    let mut s = DataSubject::new(DataSubjectId("dsub_1".into()), "org_1", 0);
    s.mark_erased(500);
    assert!(s.consents.is_empty(), "no grants to withdraw");
    assert_eq!(s.erased_at, Some(500));
    assert_eq!(s.updated_at, 500, "updated_at advances to erasure time");
}

// mark_erased withdraws grants of EVERY prior status (Granted and Pending
// alike) — erasure leaves no live-or-pending consent behind.
#[test]
fn mark_erased_withdraws_every_status_including_pending() {
    let mut s = DataSubject::new(DataSubjectId("dsub_1".into()), "org_1", 0);
    s.upsert_consent(granted(Purpose::TelemetryContent));
    s.upsert_consent(ConsentGrant {
        status: ConsentStatus::Pending,
        ..granted(Purpose::EvalRecording)
    });
    s.mark_erased(700);
    assert_eq!(s.consents.len(), 2, "both grants retained as audit proof");
    assert!(
        s.consents
            .iter()
            .all(|g| g.status == ConsentStatus::Withdrawn),
        "Granted AND Pending both flip to Withdrawn"
    );
    assert_eq!(s.updated_at, 700);
}

// mark_erased is idempotent: a second erasure keeps grants Withdrawn and just
// re-stamps the timestamps (no residue accumulates, no state flips back).
#[test]
fn mark_erased_is_idempotent() {
    let mut s = DataSubject::new(DataSubjectId("dsub_1".into()), "org_1", 0);
    s.upsert_consent(granted(Purpose::TelemetryContent));
    s.mark_erased(100);
    s.mark_erased(200);
    assert_eq!(s.consents.len(), 1);
    assert_eq!(s.consents[0].status, ConsentStatus::Withdrawn);
    assert_eq!(s.erased_at, Some(200), "re-stamped to the latest erasure");
    assert_eq!(s.updated_at, 200);
}

// DataSubject::new default state: no grants, created_at == updated_at, and
// neither the external id nor the erasure stamp is set.
#[test]
fn new_subject_defaults() {
    let s = DataSubject::new(DataSubjectId("dsub_1".into()), "org_1", 42);
    assert!(s.consents.is_empty());
    assert_eq!(s.created_at, 42);
    assert_eq!(s.updated_at, 42, "created == updated on a fresh subject");
    assert_eq!(s.erased_at, None);
    assert_eq!(s.external_id, None);
}

// Wire shapes: ConsentStatus / LawfulBasis are snake_case; LawfulBasis has a
// Consent default and legitimate_interest is the multi-word case.
#[test]
fn consent_status_and_lawful_basis_wire_are_snake_case() {
    assert_eq!(
        serde_json::to_string(&ConsentStatus::Withdrawn).unwrap(),
        "\"withdrawn\""
    );
    assert_eq!(
        serde_json::from_str::<ConsentStatus>("\"pending\"").unwrap(),
        ConsentStatus::Pending
    );
    assert_eq!(
        serde_json::to_string(&LawfulBasis::LegitimateInterest).unwrap(),
        "\"legitimate_interest\""
    );
    assert_eq!(LawfulBasis::default(), LawfulBasis::Consent);
}

// DataSubject serde: None external_id/erased_at are omitted from the wire, a
// grant round-trips, and a grant JSON lacking `basis` defaults to Consent.
#[test]
fn data_subject_serde_omits_absent_optionals_and_defaults_basis() {
    let mut s = DataSubject::new(DataSubjectId("dsub_1".into()), "org_1", 0);
    s.upsert_consent(granted(Purpose::TelemetryContent));
    let json = serde_json::to_string(&s).unwrap();
    assert!(!json.contains("external_id"), "None external_id omitted");
    assert!(!json.contains("erased_at"), "None erased_at omitted");
    // Full round-trip preserves the grant.
    let back: DataSubject = serde_json::from_str(&json).unwrap();
    assert_eq!(back, s);

    // A grant lacking `basis` deserializes to the Consent default.
    let grant: ConsentGrant = serde_json::from_str(
        r#"{"purpose":"telemetry_content","status":"granted","granted_at":1,"version":"v1"}"#,
    )
    .unwrap();
    assert_eq!(grant.basis, LawfulBasis::Consent);
}

// Error Display strings are the operator-facing wire text.
#[test]
fn data_subject_error_display_messages() {
    assert_eq!(
        DataSubjectError::NotFound("dsub_1".into()).to_string(),
        "data_subject not found: dsub_1"
    );
    assert_eq!(
        DataSubjectError::Storage("disk full".into()).to_string(),
        "storage: disk full"
    );
}

// Resolver erase with NO content erasers registered: still marks the subject
// erased (retained + stamped) and returns a zero-count receipt.
#[tokio::test]
async fn resolver_erase_without_erasers_stamps_subject_and_returns_zero() {
    let repo = std::sync::Arc::new(InMemoryDataSubjectRepo::new());
    let mut s = DataSubject::new(DataSubjectId("dsub_1".into()), "org_1", 0);
    s.upsert_consent(granted(Purpose::TelemetryContent));
    repo.create(s).await.unwrap();

    let resolver =
        RepoDataSubjectResolver::new(repo.clone(), repo.clone(), awaken_time::system_clock());
    let id = DataSubjectId("dsub_1".into());
    let receipt = resolver.erase(&id).await.unwrap();
    assert_eq!(receipt.records_removed, 0, "no erasers → nothing removed");

    let after = repo.get(&id).await.expect("subject retained");
    assert!(after.erased_at.is_some(), "still stamped without erasers");
    assert_eq!(after.consents[0].status, ConsentStatus::Withdrawn);
}

// Resolver erase of a subject UNKNOWN to the repo still fans content removal
// out to the erasers (fail-open on content) and does not error on the absent
// subject record.
#[tokio::test]
async fn resolver_erase_unknown_subject_counts_eraser_removals() {
    use awaken_data_governance_contract::ContentEraser;

    struct FakeEraser(usize);
    #[async_trait]
    impl ContentEraser for FakeEraser {
        async fn erase_subject(
            &self,
            _s: &DataSubjectId,
        ) -> Result<usize, awaken_data_governance_contract::ErasureError> {
            Ok(self.0)
        }
    }

    let repo = std::sync::Arc::new(InMemoryDataSubjectRepo::new());
    let resolver = RepoDataSubjectResolver::new(repo.clone(), repo, awaken_time::system_clock())
        .with_target(
            ErasureTarget::Coordinator,
            std::sync::Arc::new(FakeEraser(6)),
        );
    // Subject was never put(); erasers still remove its orphaned content.
    let receipt = resolver
        .erase(&DataSubjectId("orphan".into()))
        .await
        .unwrap();
    assert_eq!(
        receipt.records_removed, 6,
        "content erased even with no record"
    );
}

#[tokio::test]
async fn erasure_retry_resumes_after_the_last_durable_checkpoint() {
    use awaken_data_governance_contract::{ContentEraser, ErasureError};
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct CountingEraser {
        calls: std::sync::Arc<AtomicUsize>,
        removed: usize,
        fail_first: bool,
    }
    #[async_trait]
    impl ContentEraser for CountingEraser {
        async fn erase_subject(&self, _s: &DataSubjectId) -> Result<usize, ErasureError> {
            let call = self.calls.fetch_add(1, Ordering::SeqCst);
            if self.fail_first && call == 0 {
                Err(ErasureError("transient delete failure".into()))
            } else {
                Ok(self.removed)
            }
        }
    }

    // Causes: C1 Coordinator succeeds, C2 Resources fails before its
    // checkpoint, C3 the caller retries. Effects: E1 persist Coordinator's
    // stable target checkpoint and count, E2 surface the first failure, E3
    // skip Coordinator on retry, E4 retry Resources and return the sum.
    // Constraint: target identity is the bounded-context enum, never adapter
    // insertion order. Decision rule R1 = C1+C2+C3 -> E1+E2+E3+E4.
    let repo = std::sync::Arc::new(InMemoryDataSubjectRepo::new());
    let first_calls = std::sync::Arc::new(AtomicUsize::new(0));
    let second_calls = std::sync::Arc::new(AtomicUsize::new(0));
    let resolver =
        RepoDataSubjectResolver::new(repo.clone(), repo.clone(), awaken_time::system_clock())
            .with_target(
                ErasureTarget::Coordinator,
                std::sync::Arc::new(CountingEraser {
                    calls: first_calls.clone(),
                    removed: 2,
                    fail_first: false,
                }),
            )
            .with_target(
                ErasureTarget::Resources,
                std::sync::Arc::new(CountingEraser {
                    calls: second_calls.clone(),
                    removed: 3,
                    fail_first: true,
                }),
            );
    let subject = DataSubjectId("resume-me".into());

    assert!(resolver.erase(&subject).await.is_err());
    let receipt = resolver.erase(&subject).await.expect("retry resumes");
    assert_eq!(receipt.records_removed, 5);
    assert_eq!(first_calls.load(Ordering::SeqCst), 1);
    assert_eq!(second_calls.load(Ordering::SeqCst), 2);
    assert!(repo.load(&subject).await.unwrap().unwrap().complete);
}

#[tokio::test]
async fn concurrent_erasure_replays_effect_but_counts_one_checkpoint() {
    use awaken_data_governance_contract::{ContentEraser, ErasureError};
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct RacingIdempotentEraser {
        barrier: tokio::sync::Barrier,
        calls: AtomicUsize,
    }

    #[async_trait]
    impl ContentEraser for RacingIdempotentEraser {
        async fn erase_subject(&self, _: &DataSubjectId) -> Result<usize, ErasureError> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            self.barrier.wait().await;
            // A production eraser replays this subject's durable receipt.
            Ok(5)
        }
    }

    // Cause/effect graph: C1 two replicas load an absent checkpoint; C2 both
    // complete the same idempotent target effect before either checkpoint;
    // C3 both attempt create-CAS. Effects: E1 one checkpoint wins; E2 the
    // loser reloads instead of adding the receipt again; E3 both callers
    // receive the same terminal receipt; E4 revision/target set are monotonic.
    // Decision rule R1=C1+C2+C3 -> E1+E2+E3+E4. Physical effect replay is
    // allowed by the port contract; logical double count/regression is not.
    let repo = Arc::new(InMemoryDataSubjectRepo::new());
    let subject = DataSubjectId("concurrent-erasure".into());
    repo.create(DataSubject::new(subject.clone(), "org", 0))
        .await
        .unwrap();
    let eraser = Arc::new(RacingIdempotentEraser {
        barrier: tokio::sync::Barrier::new(2),
        calls: AtomicUsize::new(0),
    });
    let resolver =
        RepoDataSubjectResolver::new(repo.clone(), repo.clone(), awaken_time::system_clock())
            .with_target(ErasureTarget::Coordinator, eraser.clone());

    let (left, right) = tokio::join!(resolver.erase(&subject), resolver.erase(&subject));
    assert_eq!(left.unwrap().records_removed, 5, "E3");
    assert_eq!(right.unwrap().records_removed, 5, "E3");
    assert_eq!(eraser.calls.load(Ordering::SeqCst), 2, "C2 replay");
    let progress = repo.load(&subject).await.unwrap().unwrap();
    assert!(progress.complete, "E4");
    assert_eq!(progress.records_removed, 5, "E2");
    assert_eq!(
        progress.completed_targets,
        vec![ErasureTarget::Coordinator],
        "E4"
    );
}

#[tokio::test]
async fn resolver_reads_grant_and_erases() {
    let repo = std::sync::Arc::new(InMemoryDataSubjectRepo::new());
    let mut s = DataSubject::new(DataSubjectId("dsub_1".into()), "org_1", 0);
    s.upsert_consent(granted(Purpose::TelemetryContent));
    repo.create(s).await.unwrap();

    let resolver = RepoDataSubjectResolver::new(repo.clone(), repo, awaken_time::system_clock());
    let id = DataSubjectId("dsub_1".into());
    assert_eq!(
        resolver
            .consent_ceiling(&id, Purpose::TelemetryContent)
            .await,
        ContentCapture::Full
    );
    // Unknown subject → Structured.
    assert_eq!(
        resolver
            .consent_ceiling(&DataSubjectId("nope".into()), Purpose::TelemetryContent)
            .await,
        ContentCapture::Structured
    );
    // Erase removes the record → resolves back to Structured.
    resolver.erase(&id).await.unwrap();
    assert_eq!(
        resolver
            .consent_ceiling(&id, Purpose::TelemetryContent)
            .await,
        ContentCapture::Structured
    );
}

// FAIL-CLOSED: a backend erasure/accountability failure surfaces as an error, not
// a success receipt. GDPR Art. 17 erasure fans out to content erasers and writes an
// accountability stamp; `ContentEraser::erase_subject` and `erase` now return a
// `Result`, so a failing content DELETE and a failing accountability PUT each
// propagate — the caller can no longer mistake a total no-op for a real erasure.
#[tokio::test]
async fn resolver_erase_surfaces_backend_failures() {
    use awaken_data_governance_contract::{ContentEraser, ErasureError};

    // A content backend whose DELETE errored: it now reports the failure through
    // the `Result` channel instead of collapsing to an ambiguous `0`.
    struct FailingEraser;
    #[async_trait]
    impl ContentEraser for FailingEraser {
        async fn erase_subject(&self, _s: &DataSubjectId) -> Result<usize, ErasureError> {
            Err(ErasureError("content DELETE failed".into()))
        }
    }

    // A repo whose accountability write (`put`) always fails. `get` succeeds so the
    // resolver reaches the accountability-write branch.
    struct FailingPutRepo;
    #[async_trait]
    impl DataSubjectRepo for FailingPutRepo {
        async fn create(&self, _subject: DataSubject) -> Result<(), DataSubjectError> {
            Err(DataSubjectError::Storage("disk full".into()))
        }
        async fn compare_and_swap(
            &self,
            _expected_revision: u64,
            _subject: DataSubject,
        ) -> Result<(), DataSubjectError> {
            Err(DataSubjectError::Storage("disk full".into()))
        }
        async fn get(&self, id: &DataSubjectId) -> Result<DataSubject, DataSubjectError> {
            Ok(DataSubject::new(id.clone(), "org_1", 0))
        }
        async fn list(&self, _org: &str) -> Result<Vec<DataSubject>, DataSubjectError> {
            Ok(Vec::new())
        }
    }

    // (1) A failing content eraser surfaces before any accountability stamp — an
    // unerased subject must never be reported as erased.
    let jobs = std::sync::Arc::new(InMemoryDataSubjectRepo::new());
    let with_failing_eraser = RepoDataSubjectResolver::new(
        std::sync::Arc::new(FailingPutRepo),
        jobs.clone(),
        awaken_time::system_clock(),
    )
    .with_target(
        ErasureTarget::Coordinator,
        std::sync::Arc::new(FailingEraser),
    );
    let err = with_failing_eraser
        .erase(&DataSubjectId("dsub_1".into()))
        .await
        .expect_err("a failing content DELETE must surface, not return a success receipt");
    assert!(err.to_string().contains("content DELETE failed"));

    // (2) With content erasure clean but the accountability write failing, the
    // failed audit stamp still surfaces as an error (no success receipt).
    struct CleanEraser;
    #[async_trait]
    impl ContentEraser for CleanEraser {
        async fn erase_subject(&self, _s: &DataSubjectId) -> Result<usize, ErasureError> {
            Ok(0)
        }
    }
    let with_failing_put = RepoDataSubjectResolver::new(
        std::sync::Arc::new(FailingPutRepo),
        jobs,
        awaken_time::system_clock(),
    )
    .with_target(ErasureTarget::Coordinator, std::sync::Arc::new(CleanEraser));
    let err = with_failing_put
        .erase(&DataSubjectId("dsub_1".into()))
        .await
        .expect_err("a failing accountability write must surface as an error");
    assert!(err.to_string().contains("accountability write failed"));
}

#[tokio::test]
async fn erase_fans_out_and_sums_removed_counts() {
    use awaken_data_governance_contract::ContentEraser;

    struct FakeEraser(usize);
    #[async_trait]
    impl ContentEraser for FakeEraser {
        async fn erase_subject(
            &self,
            _s: &DataSubjectId,
        ) -> Result<usize, awaken_data_governance_contract::ErasureError> {
            Ok(self.0)
        }
    }

    // Causes: both targets are bound and succeed; the sum is ordinary, exactly
    // usize::MAX, or overflowing. R1/R2 -> exact terminal receipt and both
    // durable target checkpoints. R3 -> exact overflow error, retain only the
    // first durable count/target, and do not stamp accountability or completion.
    // This uses the real async resolver/Arc adapters and the existing repository
    // fixture, complementing the local progress decision table's symbolic inputs.
    for (first, second, expected) in [
        (2, 3, Some(5)),
        (usize::MAX, 0, Some(usize::MAX)),
        (usize::MAX, 1, None),
    ] {
        let repo = std::sync::Arc::new(InMemoryDataSubjectRepo::new());
        let id = DataSubjectId("dsub_1".into());
        repo.create(DataSubject::new(id.clone(), "org_1", 0))
            .await
            .unwrap();
        let resolver =
            RepoDataSubjectResolver::new(repo.clone(), repo.clone(), awaken_time::system_clock())
                .with_target(
                    ErasureTarget::Coordinator,
                    std::sync::Arc::new(FakeEraser(first)),
                )
                .with_target(
                    ErasureTarget::Resources,
                    std::sync::Arc::new(FakeEraser(second)),
                );
        let result = resolver.erase(&id).await;
        let progress = repo.load(&id).await.unwrap().unwrap();
        if let Some(total) = expected {
            assert_eq!(result.unwrap().records_removed, total);
            assert_eq!(progress.records_removed, total);
            assert_eq!(
                progress.completed_targets,
                vec![ErasureTarget::Coordinator, ErasureTarget::Resources]
            );
            assert!(progress.accountability_stamped && progress.complete);
            assert!(repo.get(&id).await.unwrap().erased_at.is_some());
        } else {
            assert_eq!(result.unwrap_err().0, "erasure receipt overflow");
            assert_eq!(
                progress,
                ErasureProgress {
                    revision: 0,
                    completed_targets: vec![ErasureTarget::Coordinator],
                    records_removed: first,
                    accountability_stamped: false,
                    complete: false,
                }
            );
            assert_eq!(repo.get(&id).await.unwrap().erased_at, None);
        }
    }
}

// E4: the resolver's erase fans the removal out across every eraser (sum),
// then RETAINS the subject record as accountability proof — stamping
// `erased_at`, withdrawing its grants, and so ceiling any purpose to Structured.
#[tokio::test]
async fn resolver_erase_fans_out_and_stamps_retained_subject() {
    use awaken_data_governance_contract::ContentEraser;

    struct FakeEraser(usize);
    #[async_trait]
    impl ContentEraser for FakeEraser {
        async fn erase_subject(
            &self,
            _s: &DataSubjectId,
        ) -> Result<usize, awaken_data_governance_contract::ErasureError> {
            Ok(self.0)
        }
    }

    let repo = std::sync::Arc::new(InMemoryDataSubjectRepo::new());
    let mut s = DataSubject::new(DataSubjectId("dsub_1".into()), "org_1", 0);
    s.upsert_consent(granted(Purpose::TelemetryContent));
    repo.create(s).await.unwrap();

    let resolver =
        RepoDataSubjectResolver::new(repo.clone(), repo.clone(), awaken_time::system_clock())
            .with_target(
                ErasureTarget::Coordinator,
                std::sync::Arc::new(FakeEraser(4)),
            )
            .with_target(ErasureTarget::Resources, std::sync::Arc::new(FakeEraser(3)));
    let id = DataSubjectId("dsub_1".into());

    let receipt = resolver.erase(&id).await.unwrap();
    assert_eq!(receipt.records_removed, 7, "fan-out sum across erasers");

    // Subject record is retained (Art. 5(2)/7(1)) with an erased_at stamp and
    // its grants withdrawn — not deleted.
    let after = repo.get(&id).await.expect("subject retained after erase");
    assert!(after.erased_at.is_some(), "erased_at stamped");
    assert_eq!(after.consents.len(), 1, "grant kept as audit proof");
    assert_eq!(after.consents[0].status, ConsentStatus::Withdrawn);

    // Any purpose now ceils to Structured (no live consent survives erasure).
    assert_eq!(
        resolver
            .consent_ceiling(&id, Purpose::TelemetryContent)
            .await,
        ContentCapture::Structured
    );
    assert_eq!(
        resolver.consent_ceiling(&id, Purpose::EvalRecording).await,
        ContentCapture::Structured
    );
}

#[tokio::test]
async fn profile_commands_are_org_fenced_and_patch_one_aggregate() {
    // Cause/effect graph: C1 org={owner,other}; C2 operation={create,get,
    // list,patch,no-op,consent}; C3 patch fields={metadata delete/upsert,
    // relationship,trust grant,name}. Effects: E1 create one durable subject;
    // E2 owner reads/lists it; E3 other org reads and writes see NotFound;
    // E4 all patches land on that subject and advance one revision; E5 a
    // no-op does not advance or create a parallel aggregate.
    // Decision table: R1 owner+create/get/list -> E1+E2; R2 other+get -> E3;
    // R3 other+consent -> E3+E5; R4 owner+mixed patch -> E4;
    // R5 owner+empty patch -> E5.
    // Constraints/invariants: organization fencing applies before every read or
    // mutation and all accepted changes share one aggregate/revision sequence.
    let repo = Arc::new(InMemoryDataSubjectRepo::new());
    let clock = Arc::new(ManualClock::new(100));
    let application = DataSubjectApplication::new(repo, vec![7; 32], clock.clone()).unwrap();
    let profile = application
        .create_user_profile(CreateUserProfileCommand {
            org: "org_a".into(),
            metadata: BTreeMap::from([("drop".into(), "1".into())]),
            relationship: UserProfileRelationship::External,
            access_type: None,
            external_id: Some("external-a".into()),
            external_user_onboarded_at: None,
            external_user_details: None,
            name: None,
            ..Default::default()
        })
        .await
        .unwrap();
    assert_eq!(
        application.list_user_profiles("org_a").await.unwrap().len(),
        1
    );
    assert!(matches!(
        application.get_user_profile("org_b", &profile.id).await,
        Err(DataSubjectApplicationError::NotFound)
    ));
    assert!(matches!(
        application
            .grant_consent_for_purpose(
                "org_b",
                &profile.id,
                Purpose::TelemetryContent,
                "test".into(),
            )
            .await,
        Err(DataSubjectApplicationError::NotFound)
    ));

    clock.set(200);
    let updated = application
        .update_user_profile(
            "org_a",
            &profile.id,
            UpdateUserProfileCommand {
                metadata: Some(BTreeMap::from([
                    ("drop".into(), String::new()),
                    ("keep".into(), "2".into()),
                ])),
                relationship: Some(UserProfileRelationship::Resold),
                access_type: None,
                trust_grants: Some(BTreeMap::from([(
                    "calendar".into(),
                    UserProfileTrustGrant {
                        status: UserProfileTrustGrantStatus::Pending,
                    },
                )])),
                external_id: None,
                external_user_onboarded_at: Some(150),
                external_user_details: None,
                name: Some(UserProfileFieldUpdate::Replace("Alice".into())),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert_eq!(updated.revision, 1, "R4");
    assert_eq!(updated.updated_at, 200);
    assert!(!updated.metadata.contains_key("drop"));
    assert_eq!(updated.metadata["keep"], "2");
    assert_eq!(updated.relationship, UserProfileRelationship::Resold);
    assert_eq!(updated.external_user_onboarded_at, Some(150));
    assert_eq!(updated.name.as_deref(), Some("Alice"));
    assert_eq!(
        updated.trust_grants["calendar"].status,
        UserProfileTrustGrantStatus::Pending
    );
    // External details: D1 a first patch materializes the record with the
    // stated fields and `None` elsewhere; D2 a later patch keeps unnamed
    // fields, clears an explicit Clear, replaces a Replace; D3 a patch that
    // changes nothing bumps no revision.
    let stated = application
        .update_user_profile(
            "org_a",
            &profile.id,
            UpdateUserProfileCommand {
                external_user_details: Some(ExternalUserDetailsUpdate {
                    account_status: Some(UserProfileFieldUpdate::Replace(
                        ExternalAccountStatus::Active,
                    )),
                    country: Some(UserProfileFieldUpdate::Replace("DE".into())),
                    reference_id: Some(UserProfileFieldUpdate::Replace("ref-1".into())),
                    ..Default::default()
                }),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    let details = stated
        .external_user_details
        .clone()
        .expect("D1 materialized");
    assert_eq!(
        details.account_status,
        Some(ExternalAccountStatus::Active),
        "D1"
    );
    assert_eq!(details.country.as_deref(), Some("DE"), "D1");
    assert_eq!(details.entity_type, None, "D1 unstated stays None");
    assert_eq!(stated.revision, 2, "D1");
    let patched = application
        .update_user_profile(
            "org_a",
            &profile.id,
            UpdateUserProfileCommand {
                external_user_details: Some(ExternalUserDetailsUpdate {
                    country: Some(UserProfileFieldUpdate::Clear),
                    entity_type: Some(UserProfileFieldUpdate::Replace(
                        ExternalEntityType::Business,
                    )),
                    onboarded_at: Some(300),
                    ..Default::default()
                }),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    let details = patched.external_user_details.clone().expect("D2");
    assert_eq!(
        details.account_status,
        Some(ExternalAccountStatus::Active),
        "D2 kept"
    );
    assert_eq!(details.country, None, "D2 cleared");
    assert_eq!(
        details.entity_type,
        Some(ExternalEntityType::Business),
        "D2 replaced"
    );
    assert_eq!(details.onboarded_at, Some(300), "D2");
    assert_eq!(details.reference_id.as_deref(), Some("ref-1"), "D2 kept");
    assert_eq!(patched.revision, 3, "D2");
    let same = application
        .update_user_profile(
            "org_a",
            &profile.id,
            UpdateUserProfileCommand {
                external_user_details: Some(ExternalUserDetailsUpdate {
                    onboarded_at: Some(300),
                    ..Default::default()
                }),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert_eq!(same.revision, 3, "D3 no change, no revision");
    let unchanged = application
        .update_user_profile("org_a", &profile.id, UpdateUserProfileCommand::default())
        .await
        .unwrap();
    assert_eq!(
        unchanged.revision, same.revision,
        "R5 an empty patch keeps the revision"
    );
}

#[tokio::test]
async fn enrollment_hmac_and_expiry_decision_table() {
    // Causes: C1 signature={exact,tampered}; C2 time={before, at, after expiry};
    // C3 subject={present,missing}; C4 action={inspect,accept,replay}.
    // Effects: E1 exact+live token exposes both purposes; E2 tampered/expired
    // fails closed; E3 missing cannot mint; E4 accept grants both purposes;
    // E5 replay is idempotent. Rules R1 exact+before+present -> E1+E4+E5;
    // R2 tampered -> E2; R3 after -> E2; R4 missing -> E3.
    // Constraints/invariants: the HMAC binds the exact subject and expiry;
    // replay cannot duplicate consent or advance the aggregate revision.
    let repo = Arc::new(InMemoryDataSubjectRepo::new());
    let clock = Arc::new(ManualClock::new(1_000));
    let application =
        DataSubjectApplication::new(repo, vec![9; 32], clock.clone()).expect("strong key");
    let profile = application
        .create_user_profile(CreateUserProfileCommand {
            org: "org".into(),
            metadata: BTreeMap::new(),
            relationship: UserProfileRelationship::External,
            access_type: None,
            external_id: None,
            external_user_onboarded_at: None,
            external_user_details: None,
            name: None,
            ..Default::default()
        })
        .await
        .unwrap();
    assert!(matches!(
        application.mint_enrollment("org", "missing").await,
        Err(DataSubjectApplicationError::NotFound)
    ));
    let ticket = application
        .mint_enrollment("org", &profile.id)
        .await
        .unwrap();
    let token = ticket.url.strip_prefix("/enroll/").unwrap();
    let inspected = application.inspect_enrollment(token).unwrap();
    assert_eq!(inspected.purposes.len(), 2, "R1");
    assert!(matches!(
        application.inspect_enrollment(&format!("{token}x")),
        Err(DataSubjectApplicationError::InvalidEnrollment)
    ));
    let accepted = application.accept_enrollment(token).await.unwrap();
    assert_eq!(accepted.grants.len(), 2);
    let revision = application
        .get_user_profile("org", &profile.id)
        .await
        .unwrap()
        .revision;
    application.accept_enrollment(token).await.unwrap();
    assert_eq!(
        application
            .get_user_profile("org", &profile.id)
            .await
            .unwrap()
            .revision,
        revision,
        "R1 replay"
    );
    // R3 at the boundary (the Expiry law): live one instant before the
    // token's expiry, rejected from its exact expiry instant on.
    let expires_at = u64::try_from(ticket.expires_at).expect("expiry is after the epoch");
    clock.set(expires_at - 1);
    assert!(application.inspect_enrollment(token).is_ok(), "R3 before");
    for now in [expires_at, expires_at + 1] {
        clock.set(now);
        assert!(
            matches!(
                application.inspect_enrollment(token),
                Err(DataSubjectApplicationError::InvalidEnrollment)
            ),
            "R3 at/after {now}"
        );
    }
}

#[tokio::test]
async fn storage_outage_never_masquerades_as_missing_consent() {
    struct FailingRepo;
    #[async_trait]
    impl DataSubjectRepo for FailingRepo {
        async fn create(&self, _: DataSubject) -> Result<(), DataSubjectError> {
            Err(DataSubjectError::Storage("offline".into()))
        }
        async fn compare_and_swap(&self, _: u64, _: DataSubject) -> Result<(), DataSubjectError> {
            Err(DataSubjectError::Storage("offline".into()))
        }
        async fn get(&self, _: &DataSubjectId) -> Result<DataSubject, DataSubjectError> {
            Err(DataSubjectError::Storage("offline".into()))
        }
        async fn list(&self, _: &str) -> Result<Vec<DataSubject>, DataSubjectError> {
            Err(DataSubjectError::Storage("offline".into()))
        }
    }

    // Causes: C1 read result={NotFound,Storage}; C2 decision asks for Full.
    // Effects: E1 NotFound safely caps to Structured; E2 Storage surfaces and
    // cannot be reported as a valid no-consent decision. R1 is covered by the
    // enrollment/profile tests; R2 C1=Storage+C2 -> E2 is exercised here.
    let application = DataSubjectApplication::new(
        Arc::new(FailingRepo),
        vec![3; 32],
        awaken_time::system_clock(),
    )
    .unwrap();
    assert!(matches!(
        application
            .capture_decision(
                "org",
                "id",
                ContentCapture::Full,
                &awaken_data_governance_contract::CapturePolicy::default(),
                "ws",
            )
            .await,
        Err(DataSubjectApplicationError::Repository(
            DataSubjectError::Storage(_)
        ))
    ));
}

#[tokio::test]
async fn stale_profile_writer_retries_without_losing_consent() {
    use std::sync::atomic::{AtomicBool, Ordering};

    struct InjectConsentConflict {
        inner: Arc<InMemoryDataSubjectRepo>,
        injected: AtomicBool,
    }

    #[async_trait]
    impl DataSubjectRepo for InjectConsentConflict {
        async fn create(&self, subject: DataSubject) -> Result<(), DataSubjectError> {
            self.inner.create(subject).await
        }
        async fn compare_and_swap(
            &self,
            expected_revision: u64,
            subject: DataSubject,
        ) -> Result<(), DataSubjectError> {
            if !self.injected.swap(true, Ordering::SeqCst) {
                let mut subjects = self.inner.subjects.lock().expect("test subjects");
                let current = subjects.get_mut(&subject.id.0).expect("subject exists");
                current.upsert_consent(granted(Purpose::TelemetryContent));
                current.revision = expected_revision
                    .checked_add(1)
                    .expect("injected revision remains representable");
                return Err(DataSubjectError::Conflict(subject.id.0));
            }
            self.inner
                .compare_and_swap(expected_revision, subject)
                .await
        }
        async fn get(&self, id: &DataSubjectId) -> Result<DataSubject, DataSubjectError> {
            self.inner.get(id).await
        }
        async fn list(&self, org: &str) -> Result<Vec<DataSubject>, DataSubjectError> {
            self.inner.list(org).await
        }
    }

    // Causes: C1 profile writer reads revision N; C2 consent writer commits
    // revision N+1; C3 profile CAS is stale. Effects: E1 stale CAS is rejected;
    // E2 application reloads; E3 final N+2 contains both consent and profile
    // patch. Decision rule R1=C1+C2+C3 -> E1+E2+E3 (lost update forbidden).
    // Constraints/invariants: compare-and-swap is the sole write fence and a
    // retry must merge against current truth rather than overwrite consent.
    let inner = Arc::new(InMemoryDataSubjectRepo::new());
    let repo = Arc::new(InjectConsentConflict {
        inner: inner.clone(),
        injected: AtomicBool::new(false),
    });
    let application =
        DataSubjectApplication::new(repo, vec![4; 32], awaken_time::system_clock()).unwrap();
    let profile = application
        .create_user_profile(CreateUserProfileCommand {
            org: "org".into(),
            metadata: BTreeMap::new(),
            relationship: UserProfileRelationship::External,
            access_type: None,
            external_id: None,
            external_user_onboarded_at: None,
            external_user_details: None,
            name: None,
            ..Default::default()
        })
        .await
        .unwrap();
    let updated = application
        .update_user_profile(
            "org",
            &profile.id,
            UpdateUserProfileCommand {
                name: Some(UserProfileFieldUpdate::Replace("preserved".into())),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert_eq!(updated.name.as_deref(), Some("preserved"));
    let aggregate = inner.get(&DataSubjectId(profile.id)).await.unwrap();
    assert_eq!(aggregate.consents.len(), 1, "E3");
    assert_eq!(aggregate.revision, 2, "E3");
}

#[tokio::test]
async fn revision_exhaustion_fails_instead_of_saturating() {
    // Causes: C1 stored revision=u64::MAX; C2 mutation changes a field.
    // Effects: E1 checked increment reports RevisionExhausted; E2 no CAS and
    // no silent saturated revision that would make future writers indistinguishable.
    // Decision rule R1=C1+C2 -> E1+E2.
    let repo = Arc::new(InMemoryDataSubjectRepo::new());
    let mut subject = DataSubject::new(DataSubjectId("uprof_max".into()), "org", 0);
    subject.revision = u64::MAX;
    repo.create(subject).await.unwrap();
    let application =
        DataSubjectApplication::new(repo, vec![5; 32], awaken_time::system_clock()).unwrap();
    assert!(matches!(
        application
            .update_user_profile(
                "org",
                "uprof_max",
                UpdateUserProfileCommand {
                    name: Some(UserProfileFieldUpdate::Replace("change".into())),
                    ..Default::default()
                }
            )
            .await,
        Err(DataSubjectApplicationError::Repository(
            DataSubjectError::RevisionExhausted(_)
        ))
    ));
}

#[tokio::test]
async fn organization_privacy_reuses_subject_inventory_and_resolver() {
    #[derive(Default)]
    struct RecordingResolver(Mutex<Vec<String>>);

    #[async_trait]
    impl DataSubjectConsentSource for RecordingResolver {
        async fn consent_ceiling(
            &self,
            _subject: &DataSubjectId,
            _purpose: Purpose,
        ) -> ContentCapture {
            ContentCapture::Structured
        }
    }

    #[async_trait]
    impl DataSubjectResolver for RecordingResolver {
        async fn erase(
            &self,
            subject: &DataSubjectId,
        ) -> Result<ErasureReceipt, awaken_data_governance_contract::ErasureError> {
            self.0.lock().unwrap().push(subject.0.clone());
            Ok(ErasureReceipt { records_removed: 1 })
        }
    }

    // Cause/effect decision table:
    // C1 organization has two subjects and one foreign subject -> E1 export
    // and erase include only the owned pair in stable id order; C2 exact owned
    // subject selector -> E2 one record; C3 foreign selector -> E3 fail closed;
    // C4 retry -> E4 delegates to the same idempotent subject resolver and
    // returns the same aggregate receipt, with no parallel erasure path.
    let repo = Arc::new(InMemoryDataSubjectRepo::new());
    for (id, org) in [
        ("subject-b", "org-a"),
        ("subject-a", "org-a"),
        ("foreign", "org-b"),
    ] {
        repo.create(DataSubject::new(DataSubjectId(id.into()), org, 1))
            .await
            .unwrap();
    }
    let subjects = Arc::new(RecordingResolver::default());
    let privacy = RepoOrganizationPrivacyResolver::new(repo, subjects.clone());

    let exported =
        awaken_data_governance_contract::OrganizationPrivacyResolver::export_organization(
            &privacy, "org-a", None,
        )
        .await
        .unwrap();
    assert_eq!(
        exported
            .records
            .iter()
            .map(|record| record.subject.0.as_str())
            .collect::<Vec<_>>(),
        ["subject-a", "subject-b"],
        "E1"
    );
    assert_eq!(
        awaken_data_governance_contract::OrganizationPrivacyResolver::export_organization(
            &privacy,
            "org-a",
            Some(&DataSubjectId("subject-a".into())),
        )
        .await
        .unwrap()
        .records
        .len(),
        1,
        "E2"
    );
    assert!(
        awaken_data_governance_contract::OrganizationPrivacyResolver::export_organization(
            &privacy,
            "org-a",
            Some(&DataSubjectId("foreign".into())),
        )
        .await
        .is_err(),
        "E3"
    );
    for _ in 0..2 {
        assert_eq!(
            awaken_data_governance_contract::OrganizationPrivacyResolver::erase_organization(
                &privacy, "org-a",
            )
            .await
            .unwrap()
            .records_removed,
            2,
            "E4"
        );
    }
    assert_eq!(
        *subjects.0.lock().unwrap(),
        ["subject-a", "subject-b", "subject-a", "subject-b"]
    );
}

#[tokio::test]
async fn restored_erasure_checkpoint_is_validated_before_replay_or_effects() {
    use awaken_data_governance_contract::ContentEraser;
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct ObservedEraser(Arc<AtomicUsize>);
    #[async_trait]
    impl ContentEraser for ObservedEraser {
        async fn erase_subject(
            &self,
            _: &DataSubjectId,
        ) -> Result<usize, awaken_data_governance_contract::ErasureError> {
            self.0.fetch_add(1, Ordering::SeqCst);
            Ok(7)
        }
    }

    // Cause/effect rules: R1 terminal without stamp -> error; R2 stamped or
    // terminal with a missing bound target -> error, including a newly bound
    // Resources adapter. R3 valid terminal -> exact durable receipt, no work;
    // R4 unstamped partial checkpoint -> resume its missing target then stamp and
    // complete. Decode real JSON (legacy omitted revision defaults to zero),
    // persist it through the existing repo, and call the real resolver twice.
    // R1/R2 preserve the complete checkpoint/subject and perform zero content
    // calls, accountability reads/writes or checkpoint CAS; no implicit repair.
    // R3 covers absent adapters as well as both completed targets. R4's retry
    // replays its new receipt without repeating any effect or CAS.
    let cases = [
        (
            r#"{"completed_targets":["coordinator","resources"],"records_removed":17,"accountability_stamped":false,"complete":true}"#,
            [true, true],
            false,
            false,
        ),
        (
            r#"{"completed_targets":["coordinator"],"records_removed":17,"accountability_stamped":true,"complete":true}"#,
            [true, true],
            false,
            false,
        ),
        (
            r#"{"completed_targets":["coordinator"],"records_removed":17,"accountability_stamped":true,"complete":false}"#,
            [true, true],
            false,
            false,
        ),
        (
            r#"{"completed_targets":[],"records_removed":17,"accountability_stamped":true,"complete":true}"#,
            [true, true],
            false,
            false,
        ),
        (
            r#"{"completed_targets":["coordinator"],"records_removed":17,"accountability_stamped":true,"complete":true}"#,
            [true, false],
            true,
            false,
        ),
        (
            r#"{"completed_targets":[],"records_removed":17,"accountability_stamped":true,"complete":true}"#,
            [false, false],
            true,
            false,
        ),
        (
            r#"{"completed_targets":["coordinator","resources"],"records_removed":17,"accountability_stamped":true,"complete":true}"#,
            [true, true],
            true,
            false,
        ),
        (
            r#"{"completed_targets":["coordinator"],"records_removed":17,"accountability_stamped":false,"complete":false}"#,
            [true, true],
            true,
            true,
        ),
    ];
    for (wire, enabled, valid, resumes) in cases {
        let progress: ErasureProgress = serde_json::from_str(wire).unwrap();
        assert_eq!(progress.revision, 0);
        let repo = Arc::new(InMemoryDataSubjectRepo::new());
        let id = DataSubjectId("restored-erasure".into());
        let subject = DataSubject::new(id.clone(), "org", 0);
        repo.create(subject.clone()).await.unwrap();
        repo.compare_and_swap_progress(&id, None, &progress)
            .await
            .unwrap();
        repo.progress_cas.store(0, Ordering::SeqCst);
        let effects = Arc::new(AtomicUsize::new(0));
        let mut resolver =
            RepoDataSubjectResolver::new(repo.clone(), repo.clone(), awaken_time::system_clock());
        for (target, bound) in [
            (ErasureTarget::Coordinator, enabled[0]),
            (ErasureTarget::Resources, enabled[1]),
        ] {
            if bound {
                resolver = resolver.with_target(target, Arc::new(ObservedEraser(effects.clone())));
            }
        }
        let mut first_subject = None;
        for _ in 0..2 {
            let result = resolver.erase(&id).await;
            if valid {
                assert_eq!(
                    result.unwrap().records_removed,
                    if resumes { 24 } else { 17 }
                );
            } else {
                assert_eq!(result.unwrap_err().0, "invalid erasure checkpoint");
            }
            assert_eq!(effects.load(Ordering::SeqCst), usize::from(resumes));
            assert_eq!(
                repo.subject_reads.load(Ordering::SeqCst),
                usize::from(resumes)
            );
            assert_eq!(
                repo.subject_cas.load(Ordering::SeqCst),
                usize::from(resumes)
            );
            assert_eq!(
                repo.progress_cas.load(Ordering::SeqCst),
                if resumes { 3 } else { 0 }
            );
            // Inspect the fixture's stored subject directly so the witness read
            // does not increment the resolver's subject-read counter. Assert the
            // full durable frame after each call, including the replay call.
            let observed_subject = repo.subjects.lock().unwrap().get(&id.0).unwrap().clone();
            let restored = repo.load(&id).await.unwrap().unwrap();
            if resumes {
                assert_eq!(
                    restored,
                    ErasureProgress {
                        revision: 3,
                        completed_targets: vec![
                            ErasureTarget::Coordinator,
                            ErasureTarget::Resources
                        ],
                        records_removed: 24,
                        accountability_stamped: true,
                        complete: true,
                    }
                );
                assert!(observed_subject.erased_at.is_some());
            } else {
                assert_eq!(restored, progress);
                assert_eq!(observed_subject, subject);
            }
            if let Some(first) = &first_subject {
                assert_eq!(&observed_subject, first);
            } else {
                first_subject = Some(observed_subject);
            }
        }
    }
}

#[tokio::test]
async fn erasure_and_profile_writes_stamp_one_timeline() {
    // Cause/effect decision table. One ManualClock is injected into both the
    // application and the erasure resolver over one repository, and is driven
    // to instants far from the host clock, so a value that matches can only
    // have come from the injected handle.
    // | Rule | Clock (ms)        | Command         | updated_at        | erased_at         |
    // | R1   | 4_000_000_000_000 | create profile  | 4_000_000_000_000 | None              |
    // | R2   | 4_000_000_005_000 | grant consent   | 4_000_000_005_000 | None              |
    // | R3   | 4_000_000_009_000 | erase profile   | 4_000_000_009_000 | 4_000_000_009_000 |
    // R3 is the defect this pins: the resolver stamped `erased_at` (and with it
    // `updated_at`) from the host clock, so the aggregate's two timestamps came
    // from two clocks and `updated_at` moved backwards past R2.
    let repo = Arc::new(InMemoryDataSubjectRepo::new());
    let clock = Arc::new(ManualClock::new(4_000_000_000_000));
    let application =
        DataSubjectApplication::new(repo.clone(), vec![8; 32], clock.clone()).expect("strong key");
    let resolver = RepoDataSubjectResolver::new(repo.clone(), repo.clone(), clock.clone());

    let profile = application
        .create_user_profile(CreateUserProfileCommand {
            org: "org".into(),
            metadata: BTreeMap::new(),
            relationship: UserProfileRelationship::External,
            access_type: None,
            external_id: None,
            external_user_onboarded_at: None,
            external_user_details: None,
            name: None,
            ..Default::default()
        })
        .await
        .expect("R1 create");
    let id = DataSubjectId(profile.id.clone());
    let stored = repo.get(&id).await.expect("R1 stored");
    assert_eq!(stored.updated_at, 4_000_000_000_000, "R1 updated_at");
    assert_eq!(stored.erased_at, None, "R1 erased_at");

    clock.set(4_000_000_005_000);
    application
        .grant_consent_for_purpose("org", &profile.id, Purpose::TelemetryContent, "v1".into())
        .await
        .expect("R2 consent");
    let stored = repo.get(&id).await.expect("R2 stored");
    assert_eq!(stored.updated_at, 4_000_000_005_000, "R2 updated_at");
    assert_eq!(
        stored.consents[0].granted_at, 4_000_000_005_000,
        "R2 granted_at"
    );
    assert_eq!(stored.erased_at, None, "R2 erased_at");

    clock.set(4_000_000_009_000);
    application
        .erase_user_profile("org", &profile.id, &resolver)
        .await
        .expect("R3 erase");
    let stored = repo.get(&id).await.expect("R3 retained");
    assert_eq!(stored.erased_at, Some(4_000_000_009_000), "R3 erased_at");
    assert_eq!(stored.updated_at, 4_000_000_009_000, "R3 updated_at");
    assert_eq!(
        stored.consents[0].status,
        ConsentStatus::Withdrawn,
        "R3 consent"
    );
}

#[tokio::test]
async fn capture_decision_read_equals_the_run_boundary_decision() {
    // Causes: C1 profile state in `org` (granted, ungranted, absent, granted
    // only in another org); C2 Workspace narrowing answer (unset, each level,
    // unreadable); C3 top ceiling; C4 requested level.
    // Effects: E1 for a profile of `org` the read equals the decision a Run
    // attributed to it makes through the same sources (consent from
    // `RepoDataSubjectResolver`, the Run's consent source); E2 an absent or
    // other-org profile reads as ungranted (`structured`), never another org's
    // grant; E3 an unreadable narrowing closes the read to `off`.
    use awaken_data_governance_contract::{
        CapturePolicy, CapturePolicySources, TelemetryNarrowing, TelemetryNarrowingSource,
        TelemetryPolicyError, decide_capture,
    };
    struct Fixed(Result<TelemetryNarrowing, TelemetryPolicyError>);
    #[async_trait]
    impl TelemetryNarrowingSource for Fixed {
        async fn workspace_narrowing(
            &self,
            _workspace: &str,
        ) -> Result<TelemetryNarrowing, TelemetryPolicyError> {
            self.0
        }
    }
    let repo = Arc::new(InMemoryDataSubjectRepo::new());
    let clock = Arc::new(ManualClock::new(1_000));
    let application =
        DataSubjectApplication::new(repo.clone(), vec![9; 32], clock.clone()).expect("strong key");
    let resolver = Arc::new(RepoDataSubjectResolver::new(
        repo.clone(),
        repo.clone(),
        clock,
    ));
    let create = |org: &str| CreateUserProfileCommand {
        org: org.into(),
        metadata: BTreeMap::new(),
        relationship: UserProfileRelationship::External,
        access_type: None,
        external_id: None,
        external_user_onboarded_at: None,
        external_user_details: None,
        name: None,
        ..Default::default()
    };
    let granted = application
        .create_user_profile(create("org"))
        .await
        .unwrap();
    application
        .grant_consent_for_purpose("org", &granted.id, Purpose::TelemetryContent, "v1".into())
        .await
        .unwrap();
    let ungranted = application
        .create_user_profile(create("org"))
        .await
        .unwrap();
    let foreign = application
        .create_user_profile(create("other"))
        .await
        .unwrap();
    application
        .grant_consent_for_purpose("other", &foreign.id, Purpose::TelemetryContent, "v1".into())
        .await
        .unwrap();

    let levels = [
        ContentCapture::Off,
        ContentCapture::Structured,
        ContentCapture::Full,
    ];
    let mut answers = vec![
        Ok(TelemetryNarrowing::default()),
        Err(TelemetryPolicyError::StoreUnavailable),
        Err(TelemetryPolicyError::AuthorityUnreachable),
    ];
    answers.extend(levels.map(|level| {
        Ok(TelemetryNarrowing {
            content_capture: Some(level),
        })
    }));
    for answer in answers {
        for top in levels {
            let policy = CapturePolicy::new(
                top,
                CapturePolicySources {
                    consent: resolver.clone(),
                    narrowing: Arc::new(Fixed(answer)),
                },
            );
            for requested in levels {
                for id in [&granted.id, &ungranted.id] {
                    let read = application
                        .capture_decision("org", id, requested, &policy, "ws")
                        .await
                        .unwrap();
                    let run = policy
                        .decide("ws", requested, Some(&DataSubjectId(id.clone())))
                        .await;
                    assert_eq!(read, run, "E1 {answer:?} {top:?} {requested:?}");
                }
                for id in ["dsub_absent", foreign.id.as_str()] {
                    let read = application
                        .capture_decision("org", id, requested, &policy, "ws")
                        .await
                        .unwrap();
                    let expected =
                        decide_capture(awaken_data_governance_contract::CapturePolicyInputs {
                            requested,
                            top,
                            workspace: answer,
                            consent: Some(ContentCapture::Structured),
                        });
                    assert_eq!(read, expected, "E2 {id}");
                }
                if answer.is_err() {
                    let read = application
                        .capture_decision("org", &granted.id, requested, &policy, "ws")
                        .await
                        .unwrap();
                    assert_eq!(read.effective, ContentCapture::Off, "E3");
                }
            }
        }
    }
}
