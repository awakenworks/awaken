// @formal evidence session_execution.one_physical_attempt_per_thread
#[cfg(test)]
mod tests {
    use super::super::*;
    use awaken_dispatch_contract::{
        DispatchAttemptControl, DispatchClaims, DispatchControlReads, DispatchEnqueue,
    };
    use awaken_dispatch_testkit::worker_http::activation;
    use awaken_lease_testkit::ManualClock;
    use awaken_time::WallClockExt as _;
    use awaken_worker_contract::{
        WorkerCurrentSource, WorkerDirectory, WorkerHeartbeat, WorkerRegistration,
    };
    use awaken_worker_registry::SqliteWorkerDirectory;
    use std::future::Future as _;
    use std::task::Poll;

    #[derive(Clone, Copy)]
    enum DatabasePair {
        SharedFile,
        SeparateFiles,
        SharedMemory,
    }

    struct Fixture {
        directory: tempfile::TempDir,
        store: SqliteDispatchStore,
        registry: Arc<SqliteWorkerDirectory>,
        clock: Arc<ManualClock>,
        database: String,
        identity: crate::WorkerIdentity,
        claim: RunClaim,
    }

    impl Fixture {
        async fn new() -> Self {
            Self::with_layout(DatabasePair::SharedFile).await
        }

        async fn with_layout(layout: DatabasePair) -> Self {
            let directory = tempfile::tempdir().unwrap();
            let database = match layout {
                DatabasePair::SharedMemory => format!(
                    "file:{}?mode=memory&cache=shared",
                    directory.path().join("shared").display()
                ),
                _ => directory
                    .path()
                    .join("process.db")
                    .to_string_lossy()
                    .into_owned(),
            };
            let registry_database = match layout {
                DatabasePair::SeparateFiles => directory
                    .path()
                    .join("registry.db")
                    .to_string_lossy()
                    .into_owned(),
                _ => database.clone(),
            };
            let clock = Arc::new(ManualClock::new(10_000_000));
            let store = SqliteDispatchStore::open(&database, clock.clone())
                .await
                .unwrap();
            let registry = Arc::new(
                SqliteWorkerDirectory::open(&registry_database)
                    .await
                    .unwrap(),
            );
            let manifest = awaken_dispatch_testkit::worker_http::current_dispatch_codec_manifest();
            let identity = registry
                .register(
                    WorkerRegistration {
                        worker_id: "worker".into(),
                        incarnation_id: "boot".into(),
                        manifest,
                        create_ledger: None,
                    },
                    10_000_000,
                    60_000,
                )
                .await
                .unwrap()
                .snapshot
                .identity;
            registry
                .heartbeat(
                    &identity,
                    WorkerHeartbeat {
                        sequence: 1,
                        ready: true,
                        in_flight: 0,
                        warm_environment_shapes: Default::default(),
                        credential_observations: Default::default(),
                        acp_capability_observations: Default::default(),
                        source_retention: Default::default(),
                    },
                    10_000_000,
                    60_000,
                )
                .await
                .unwrap();
            let snapshot = registry.current("worker").await.unwrap().unwrap().snapshot;
            let request = RunDispatch::new(activation("shared-admission"))
                .with_placement(crate::PlacementRequirements::remote_required())
                .with_worker_codec_requirements();
            let id = request.run_id().clone();
            store.enqueue(request).await.unwrap();
            let claim = RunClaim::from(
                &store
                    .claim_run_compatible(&id, &snapshot, 60_000)
                    .await
                    .unwrap()
                    .unwrap()
                    .lease,
            );
            Self {
                directory,
                store,
                registry,
                clock,
                database,
                identity,
                claim,
            }
        }

        async fn operations(&self) -> i64 {
            sqlx::query_scalar("SELECT COUNT(*) FROM runtime_dispatch_operation")
                .fetch_one(&self.store.pool)
                .await
                .unwrap()
        }

        async fn guard(&self) -> awaken_worker_contract::WorkerIncarnationGuard {
            self.registry
                .lock_incarnation(&self.identity)
                .await
                .unwrap()
                .unwrap()
        }
    }

    #[tokio::test]
    async fn shared_database_busy_dispatch_exclusion_rolls_back_without_waiting_or_effects() {
        // M1 same file + exact claim + occupied Dispatch authority -> transient
        // Unavailable, no slot/operation and original Registry released. M2
        // release + same claim -> one Applied; ACK loss + replay -> AlreadyApplied
        // with no additional operation. The original one-second refusal bound stays.
        let f = Fixture::new().await;
        let original_operations = f.operations().await;
        let guard = f.guard().await;
        let exclusion = f.store.authority.lock().await;
        let result = tokio::time::timeout(
            std::time::Duration::from_secs(1),
            f.store.admit_attempt_guarded(&f.claim, None, guard, false),
        )
        .await
        .expect("admission must not await a mutex behind its own database writer");
        assert!(
            matches!(result, Err(DispatchError::Unavailable(_))),
            "{result:?}"
        );
        drop(exclusion);
        assert!(
            f.store
                .load_physical_attempt(&f.claim.run_id)
                .await
                .unwrap()
                .is_none()
        );
        assert_eq!(f.operations().await, original_operations);
        // A new guard and the same original claim succeed after the rollback.
        assert_eq!(
            f.store
                .admit_attempt_guarded(&f.claim, None, f.guard().await, false)
                .await
                .unwrap(),
            AttemptAdmission::Applied
        );
        let admitted_operations = f.operations().await;
        assert_eq!(admitted_operations, original_operations + 1);
        // Lost acknowledgement: repeat the original claim, never install twice.
        assert_eq!(
            f.store
                .admit_attempt_guarded(&f.claim, None, f.guard().await, false)
                .await
                .unwrap(),
            AttemptAdmission::AlreadyApplied
        );
        assert_eq!(f.operations().await, admitted_operations);
    }

    #[tokio::test]
    async fn shared_database_slot_failure_rolls_back_operation_and_releases_original_registry() {
        // M3 real slot-update failure after operation staging -> both roll back,
        // no physical effect and original Registry released. Removing only the
        // injected trigger lets that unchanged claim install exactly once.
        let f = Fixture::new().await;
        let original_operations = f.operations().await;
        sqlx::query("CREATE TRIGGER fail_slot BEFORE UPDATE OF active_attempt_owner ON runtime_dispatch BEGIN SELECT RAISE(ABORT, 'injected slot failure'); END")
            .execute(&f.store.pool).await.unwrap();
        let result = f
            .store
            .admit_attempt_guarded(&f.claim, None, f.guard().await, false)
            .await;
        assert!(
            matches!(result, Err(DispatchError::Unavailable(_))),
            "{result:?}"
        );
        assert!(
            f.store
                .load_physical_attempt(&f.claim.run_id)
                .await
                .unwrap()
                .is_none()
        );
        assert_eq!(f.operations().await, original_operations);
        sqlx::query("DROP TRIGGER fail_slot")
            .execute(&f.store.pool)
            .await
            .unwrap();
        assert_eq!(
            f.store
                .admit_attempt_guarded(&f.claim, None, f.guard().await, false)
                .await
                .unwrap(),
            AttemptAdmission::Applied
        );
        assert_eq!(f.operations().await, original_operations + 1);
    }

    #[tokio::test]
    async fn same_file_authority_contention_refuses_before_inverting_database_order() {
        // L1 Registry holds real BEGIN IMMEDIATE; L2 original renew_lease owns
        // Dispatch authority/connection and waits at its original BEGIN. S1
        // guarded admission returns bounded transient source Unavailable, zero slot,
        // rolling Registry back. S2 the waiting renewal finishes and the same
        // original claim can admit. S3 an actual CommitEpochGuard still excludes
        // admission: it is never skipped to make progress. Real stores only.
        use awaken_dispatch_contract::{
            DispatchCommitAuthority as _, DispatchControlReads as _, DispatchExecution as _,
        };
        let Fixture {
            directory: _file_directory,
            store,
            registry: directory,
            identity,
            claim,
            ..
        } = Fixture::new().await;
        let target = claim.run_id.clone();
        // The only connection is idle before the one mutation is polled. Its
        // only await after owning that connection is its original BEGIN.
        tokio::time::timeout(std::time::Duration::from_secs(1), async {
            while store.pool.sqlx().num_idle() != 1 {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        let guard = directory
            .lock_incarnation(&identity)
            .await
            .unwrap()
            .unwrap();
        let mut writer = Box::pin(store.renew_lease(&claim, 60_000));
        tokio::time::timeout(
            std::time::Duration::from_secs(1),
            std::future::poll_fn(|cx| {
                assert!(
                    writer.as_mut().poll(cx).is_pending(),
                    "L2 writer cannot pass Registry"
                );
                if store.authority.try_lock().is_err() && store.pool.sqlx().num_idle() == 0 {
                    Poll::Ready(())
                } else {
                    cx.waker().wake_by_ref();
                    Poll::Pending
                }
            }),
        )
        .await
        .unwrap();
        let result = tokio::time::timeout(
            std::time::Duration::from_secs(2),
            store.admit_attempt_guarded(&claim, None, guard, false),
        )
        .await
        .unwrap();
        assert!(
            matches!(result, Err(DispatchError::Unavailable(_))),
            "S1 {result:?}"
        );
        assert_eq!(
            tokio::time::timeout(std::time::Duration::from_secs(2), &mut writer)
                .await
                .unwrap()
                .unwrap(),
            LeaseRenewalOutcome::Current,
            "S2 original renewal finishes"
        );
        drop(writer);
        assert!(
            store
                .load_physical_attempt(&target)
                .await
                .unwrap()
                .is_none(),
            "S1 no slot was written"
        );
        let guard = directory
            .lock_incarnation(&identity)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            store
                .admit_attempt_guarded(&claim, None, guard, false)
                .await
                .unwrap(),
            AttemptAdmission::Applied,
            "S2 same claim admits"
        );
        let commit = store.lock_commit_epoch(&claim).await.unwrap().unwrap();
        let registry = directory
            .lock_incarnation(&identity)
            .await
            .unwrap()
            .unwrap();
        assert!(
            matches!(
                store
                    .admit_attempt_guarded(&claim, None, registry, false)
                    .await,
                Err(DispatchError::Unavailable(_))
            ),
            "S3 original commit authority excludes admission"
        );
        assert!(
            store.authority.try_lock().is_err(),
            "S3 commit authority still held"
        );
        drop(commit);
        assert_eq!(
            store
                .load_physical_attempt(&target)
                .await
                .unwrap()
                .unwrap()
                .claim,
            claim,
            "S3 original physical slot remains"
        );
    }

    #[tokio::test]
    async fn different_file_waits_for_original_authority_and_unknown_refuses_despite_it() {
        // L4 different files + authority occupied -> admission stays pending,
        // retaining Registry. Releasing the original authority admits exactly
        // one slot. L5 unknown shared-memory identity + authority occupied ->
        // deterministic relationship rejection, never a misleading busy 409.
        use awaken_dispatch_contract::{DispatchCommitAuthority as _, DispatchControlReads as _};
        let Fixture {
            directory: _file_directory,
            store,
            registry: directory,
            identity,
            claim,
            ..
        } = Fixture::with_layout(DatabasePair::SeparateFiles).await;
        let authority = store.authority.lock().await;
        let guard = directory
            .lock_incarnation(&identity)
            .await
            .unwrap()
            .unwrap();
        let mut admission = Box::pin(store.admit_attempt_guarded(&claim, None, guard, false));
        assert!(
            tokio::time::timeout(std::time::Duration::from_millis(30), &mut admission)
                .await
                .is_err(),
            "L4 original authority wait"
        );
        drop(authority);
        assert_eq!(
            tokio::time::timeout(std::time::Duration::from_secs(5), &mut admission)
                .await
                .unwrap()
                .unwrap(),
            AttemptAdmission::Applied,
            "L4 progress"
        );
        drop(admission);
        assert!(
            store
                .load_physical_attempt(&claim.run_id)
                .await
                .unwrap()
                .is_some()
        );
        let commit = store.lock_commit_epoch(&claim).await.unwrap().unwrap();
        drop(commit);

        let Fixture {
            directory: _memory_directory,
            store,
            registry: directory,
            identity,
            claim,
            ..
        } = Fixture::with_layout(DatabasePair::SharedMemory).await;
        let authority = store.authority.lock().await;
        let guard = directory
            .lock_incarnation(&identity)
            .await
            .unwrap()
            .unwrap();
        let result = tokio::time::timeout(
            std::time::Duration::from_secs(2),
            store.admit_attempt_guarded(&claim, None, guard, false),
        )
        .await
        .unwrap();
        assert!(
            matches!(result, Err(DispatchError::Rejected(ref message)) if message.contains("database relationship")),
            "L5 {result:?}"
        );
        assert!(
            store.authority.try_lock().is_err(),
            "L5 original authority was not bypassed"
        );
        drop(authority);
        assert!(
            directory
                .current(&identity.worker_id)
                .await
                .unwrap()
                .is_some(),
            "L5 Registry released"
        );
        assert!(
            store
                .load_physical_attempt(&claim.run_id)
                .await
                .unwrap()
                .is_none(),
            "L5 no slot"
        );
    }

    #[tokio::test]
    async fn sqlite_same_file_guarded_admission_makes_progress() {
        // S1 two canonical SQLite stores share one persisted file; the Registry
        // guard already owns BEGIN IMMEDIATE. One admissible slot must progress
        // within five seconds, below both original pool/busy budgets. Setup and the
        // complete standing matrix are deliberately outside this single-operation
        // bound: their throughput is not the physical-slot liveness contract.
        let Fixture {
            directory: _file_directory,
            store,
            registry: directory,
            identity,
            claim,
            ..
        } = Fixture::new().await;
        let guard = directory
            .lock_incarnation(&identity)
            .await
            .unwrap()
            .unwrap();
        use awaken_dispatch_contract::DispatchAttemptControl as _;
        assert_eq!(
            tokio::time::timeout(
                std::time::Duration::from_secs(5),
                store.admit_attempt_guarded(&claim, None, guard, false)
            )
            .await
            .expect("same-file admission must progress without a second write transaction")
            .unwrap(),
            crate::AttemptAdmission::Applied
        );
    }

    #[tokio::test]
    async fn sqlite_same_file_guard_keeps_concurrent_closure_and_generation_history() {
        // S3 exact Registry guard held + peer closure -> peer cannot commit.
        // S4 same-tx physical admission -> one slot, then the exact closure proceeds.
        // S5 replacement -> generation advances; old incarnation cannot obtain a
        // guard or re-register. No early release, copied Registry or new identity.
        let Fixture {
            directory: _file_directory,
            store,
            registry: directory,
            identity,
            claim,
            clock,
            database,
        } = Fixture::new().await;
        let peer = Arc::new(SqliteWorkerDirectory::open(&database).await.unwrap());
        let guard = directory
            .lock_incarnation(&identity)
            .await
            .unwrap()
            .unwrap();
        let exact = identity.clone();
        let closing = tokio::spawn(async move { peer.deregister(&exact).await });
        let mut closing = Box::pin(closing);
        assert!(
            tokio::time::timeout(std::time::Duration::from_millis(30), &mut closing)
                .await
                .is_err(),
            "S3"
        );
        use awaken_dispatch_contract::DispatchAttemptControl as _;
        assert_eq!(
            tokio::time::timeout(
                std::time::Duration::from_secs(5),
                store.admit_attempt_guarded(&claim, None, guard, false)
            )
            .await
            .unwrap()
            .unwrap(),
            crate::AttemptAdmission::Applied,
            "S4"
        );
        assert_eq!(
            closing.await.unwrap().unwrap(),
            awaken_worker_contract::RegistryMutation::Applied
        );
        assert!(
            store
                .load_physical_attempt(&claim.run_id)
                .await
                .unwrap()
                .is_some()
        );
        let replacement = directory
            .register(
                WorkerRegistration {
                    worker_id: identity.worker_id.clone(),
                    incarnation_id: "replacement-boot".into(),
                    manifest: awaken_dispatch_testkit::worker_http::current_dispatch_codec_manifest(
                    ),
                    create_ledger: None,
                },
                clock.now_ms(),
                60_000,
            )
            .await
            .unwrap()
            .snapshot
            .identity;
        assert_eq!(replacement.generation, identity.generation + 1, "S5");
        assert!(
            directory
                .lock_incarnation(&identity)
                .await
                .unwrap()
                .is_none(),
            "S5"
        );
        assert!(
        matches!(
            directory
                .register(
                    WorkerRegistration {
                        worker_id: identity.worker_id,
                        incarnation_id: identity.incarnation_id,
                        manifest: awaken_dispatch_testkit::worker_http::current_dispatch_codec_manifest(),
                        create_ledger: None,
                    },
                    clock.now_ms(),
                    60_000
                )
                .await,
            Err(awaken_worker_contract::RegistryError::HistoricalIncarnation { .. })
        ),
        "S5"
    );
    }

    #[tokio::test]
    async fn sqlite_same_file_slot_error_rolls_back_and_releases_the_original_guard() {
        // S6 corrupt persisted slot binding -> the canonical SQL core refuses;
        // its carried transaction rolls back and releases the original one-connection
        // Registry. After fixture repair, the same original claim can admit once.
        // This is corruption injection in the existing schema, not production DDL.
        let Fixture {
            directory: _file_directory,
            store,
            registry: directory,
            identity,
            claim,
            ..
        } = Fixture::new().await;
        sqlx::query("UPDATE runtime_dispatch SET active_attempt_owner=?2, active_attempt_epoch=?3, active_attempt_binding='{}' WHERE run_id=?1")
        .bind(&claim.run_id.0)
        .bind(&claim.owner)
        .bind(i64::try_from(claim.epoch).unwrap())
        .execute(&store.pool)
        .await
        .unwrap();
        use awaken_dispatch_contract::DispatchAttemptControl as _;
        let guard = directory
            .lock_incarnation(&identity)
            .await
            .unwrap()
            .unwrap();
        assert!(
            store
                .admit_attempt_guarded(&claim, None, guard, false)
                .await
                .is_err(),
            "S6"
        );
        let current = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            directory.current(&identity.worker_id),
        )
        .await
        .unwrap()
        .unwrap()
        .unwrap();
        assert_eq!(
            current.snapshot.identity, identity,
            "S6 original Registry released"
        );
        sqlx::query("UPDATE runtime_dispatch SET active_attempt_owner=NULL, active_attempt_epoch=NULL, active_attempt_binding=NULL WHERE run_id=?1")
        .bind(&claim.run_id.0)
        .execute(&store.pool)
        .await
        .unwrap();
        let guard = directory
            .lock_incarnation(&identity)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            store
                .admit_attempt_guarded(&claim, None, guard, false)
                .await
                .unwrap(),
            crate::AttemptAdmission::Applied,
            "S6 repaired original claim"
        );
    }

    #[tokio::test]
    async fn sqlite_shared_uri_memory_refuses_unknown_pairing_without_a_second_writer() {
        // S7 URI-memory contents are truly shared across independent pools but
        // have no reliable file identity. Unknown must return before a second
        // writer, release the exact Registry guard, and install no physical slot.
        // It must not be guessed Different merely because the pools are distinct.
        let Fixture {
            directory: _file_directory,
            store,
            registry: directory,
            identity,
            claim,
            ..
        } = Fixture::with_layout(DatabasePair::SharedMemory).await;
        let guard = directory
            .lock_incarnation(&identity)
            .await
            .unwrap()
            .unwrap();
        use awaken_dispatch_contract::DispatchAttemptControl as _;
        let result = tokio::time::timeout(
            std::time::Duration::from_secs(2),
            store.admit_attempt_guarded(&claim, None, guard, false),
        )
        .await
        .unwrap();
        assert!(
            matches!(result, Err(crate::DispatchError::Rejected(ref message)) if message.contains("database relationship")),
            "S7 {result:?}"
        );
        assert!(
            directory
                .current(&identity.worker_id)
                .await
                .unwrap()
                .is_some(),
            "S7 original Registry released"
        );
        assert!(
            store
                .load_physical_attempt(&claim.run_id)
                .await
                .unwrap()
                .is_none(),
            "S7 no slot"
        );
    }
    #[tokio::test]
    async fn shared_database_commit_guard_and_registry_writer_allow_sdk_sql_after_busy_rollback() {
        use awaken_dispatch_contract::DispatchCommitAuthority as _;
        // L1: the real D commit guard precedes the original R writer. A real
        // same-file SDK commit is Pending behind that writer. Admission must
        // return Busy and roll back R, allowing SDK SQL to finish while D stays
        // held. Awaiting D from R would deadlock both operations. L2: releasing
        // D then admits the SAME claim exactly once. This is the original 5s
        // progress bound, not the retired shared-resource lock protocol.
        use awaken_agent_contract::thread::commit::{
            coordinator::Coordinator as _,
            staged::{RunDisposition, ThreadCommit},
        };
        use std::future::Future as _;

        let f = Fixture::new().await;
        let commits = awaken_store_sqlite::SqliteCommitCoordinator::open(
            f.directory.path().join("process.db").to_str().unwrap(),
        )
        .await
        .unwrap();
        let original_operations = f.operations().await;
        let held = f.store.lock_commit_epoch(&f.claim).await.unwrap().unwrap();
        let thread = held.observation().request.thread_id().clone();
        let guard = f.guard().await;
        let mut writing = Box::pin(commits.commit(ThreadCommit::assemble(
            thread.clone(),
            RunDisposition::running(f.claim.run_id.clone()),
            true,
            Vec::new(),
            Vec::new(),
            Vec::new(),
        )));
        std::future::poll_fn(|cx| {
            assert!(writing.as_mut().poll(cx).is_pending());
            std::task::Poll::Ready(())
        })
        .await;
        let (admission, written) = tokio::time::timeout(std::time::Duration::from_secs(5), async {
            tokio::join!(
                f.store.admit_attempt_guarded(&f.claim, None, guard, false),
                writing
            )
        })
        .await
        .expect("Busy admission must free its SQL writer for the guarded SDK commit");
        assert!(matches!(admission, Err(DispatchError::Unavailable(_))));
        assert_eq!(written.unwrap().sequence, 1);
        held.release().await.unwrap();
        assert_eq!(f.operations().await, original_operations);
        assert!(
            f.store
                .load_physical_attempt(&f.claim.run_id)
                .await
                .unwrap()
                .is_none()
        );
        let durable_commits: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM runtime_commit WHERE thread_id = ?1 AND run_id = ?2",
        )
        .bind(&thread.0)
        .bind(&f.claim.run_id.0)
        .fetch_one(&f.store.pool)
        .await
        .unwrap();
        assert_eq!(durable_commits, 1);
        assert_eq!(
            f.store
                .admit_attempt_guarded(&f.claim, None, f.guard().await, false)
                .await
                .unwrap(),
            AttemptAdmission::Applied
        );
        assert_eq!(f.operations().await, original_operations + 1);
    }

    #[tokio::test]
    async fn shared_database_rejected_identity_and_stale_claim_release_without_effects() {
        // I1 foreign claim owner / I2 foreign binding => the canonical identity
        // diagnostic, before SQL slot mutation; I3 matching incarnation but a
        // stale epoch => Fenced. All rows leave BOTH slot and operation table
        // unchanged, release R, and permit the original claim to succeed.
        // The standing × binding table separately covers all six time states.
        for rule in ["foreign-owner", "foreign-binding", "stale-epoch"] {
            let f = Fixture::new().await;
            let original_operations = f.operations().await;
            let mut attempted = f.claim.clone();
            if rule == "foreign-owner" {
                attempted.owner = "another-worker:1:boot".into();
            } else if rule == "stale-epoch" {
                attempted.epoch =
                    awaken_lease_contract::fence::Epoch::from_persisted(attempted.epoch)
                        .and_then(awaken_lease_contract::fence::Epoch::next)
                        .unwrap()
                        .get();
            }
            let binding = (rule == "foreign-binding").then(|| {
                AttemptExecutionBinding::new(
                    crate::WorkerIdentity::new("worker", "another-boot", 1),
                    "provider",
                    "execution",
                )
                .unwrap()
            });
            let result = tokio::time::timeout(
                std::time::Duration::from_secs(5),
                f.store
                    .admit_attempt_guarded(&attempted, binding.as_ref(), f.guard().await, false),
            )
            .await
            .expect("rejected admission must release its original transaction");
            if rule == "stale-epoch" {
                assert_eq!(result.unwrap(), AttemptAdmission::Fenced);
            } else {
                assert!(
                    matches!(result, Err(DispatchError::Rejected(ref message))
                    if message == "Registry guard does not match the physical attempt"),
                    "{rule}: {result:?}"
                );
            }
            assert!(
                f.store
                    .load_physical_attempt(&f.claim.run_id)
                    .await
                    .unwrap()
                    .is_none(),
                "{rule}"
            );
            assert_eq!(f.operations().await, original_operations, "{rule}");
            assert_eq!(
                tokio::time::timeout(std::time::Duration::from_secs(5), async {
                    f.store
                        .admit_attempt_guarded(&f.claim, None, f.guard().await, false)
                        .await
                })
                .await
                .unwrap()
                .unwrap(),
                AttemptAdmission::Applied,
                "{rule}"
            );
            assert_eq!(f.operations().await, original_operations + 1, "{rule}");
        }
    }

    #[tokio::test]
    async fn shared_database_handoff_replaces_only_predecessor_and_preserves_retry_binding() {
        use awaken_dispatch_contract::DispatchExecution as _;
        // H1 actual lease expiry + same-incarnation reclaim => a higher claim
        // epoch, while the old physical slot remains. Ordinary begin is Blocked;
        // H2 explicit guarded handoff returns Replaced: the new attempt inherits
        // predecessor responsibility exactly once;
        // H3 old finish is Fenced; H4 late None -> Some binding backfill conflicts
        // without another operation; exact None replay stays AlreadyApplied.
        // No executor runs here: this is port wiring, not physical-stop proof.
        let f = Fixture::new().await;
        assert_eq!(
            f.store
                .admit_attempt_guarded(&f.claim, None, f.guard().await, false)
                .await
                .unwrap(),
            AttemptAdmission::Applied
        );
        let predecessor = f
            .store
            .load_physical_attempt(&f.claim.run_id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            f.store.renew_lease(&f.claim, 0).await.unwrap(),
            LeaseRenewalOutcome::Current
        );
        f.clock.set(10_000_001);
        let worker = f
            .registry
            .current("worker")
            .await
            .unwrap()
            .unwrap()
            .snapshot;
        let current = RunClaim::from(
            &f.store
                .claim_run_compatible(&f.claim.run_id, &worker, 60_000)
                .await
                .unwrap()
                .unwrap()
                .lease,
        );
        assert!(current.epoch > f.claim.epoch);
        assert_eq!(current.owner, f.claim.owner);
        let before_handoff = f.operations().await;
        assert_eq!(
            f.store
                .admit_attempt_guarded(&current, None, f.guard().await, false)
                .await
                .unwrap(),
            AttemptAdmission::Blocked
        );
        assert_eq!(
            f.store
                .load_physical_attempt(&f.claim.run_id)
                .await
                .unwrap(),
            Some(predecessor)
        );
        assert_eq!(f.operations().await, before_handoff);
        assert_eq!(
            f.store
                .admit_attempt_guarded(&current, None, f.guard().await, true)
                .await
                .unwrap(),
            AttemptAdmission::Replaced
        );
        let installed = f
            .store
            .load_physical_attempt(&current.run_id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(installed.claim, current);
        assert!(installed.binding.is_none());
        assert_eq!(f.operations().await, before_handoff + 1);
        assert_eq!(
            f.store.finish_attempt(&f.claim, None).await.unwrap(),
            SettleOutcome::Fenced
        );
        let binding =
            AttemptExecutionBinding::new(f.identity.clone(), "provider", "execution").unwrap();
        let backfill = f
            .store
            .admit_attempt_guarded(&current, Some(&binding), f.guard().await, true)
            .await;
        assert!(
            matches!(backfill, Err(DispatchError::Conflict(_))),
            "{backfill:?}"
        );
        assert_eq!(
            f.store
                .load_physical_attempt(&current.run_id)
                .await
                .unwrap(),
            Some(installed)
        );
        assert_eq!(f.operations().await, before_handoff + 1);
        assert_eq!(
            f.store
                .admit_attempt_guarded(&current, None, f.guard().await, true)
                .await
                .unwrap(),
            AttemptAdmission::AlreadyApplied
        );
        assert_eq!(f.operations().await, before_handoff + 1);
    }

    #[tokio::test]
    async fn shared_database_unpolled_admission_cancellation_releases_original_registry() {
        // C1 R owns its original writer but admission has not been polled.
        // Cancelling that future drops the same transaction: no SQL effect and
        // the exact R guard can be reacquired before the same claim succeeds.
        // This makes no claim about cancellation of an already-dispatched
        // executor or physical quiescence; those have their own closure owner.
        let f = Fixture::new().await;
        let original_operations = f.operations().await;
        let admission = f
            .store
            .admit_attempt_guarded(&f.claim, None, f.guard().await, false);
        drop(admission);
        assert_eq!(f.operations().await, original_operations);
        assert!(
            f.store
                .load_physical_attempt(&f.claim.run_id)
                .await
                .unwrap()
                .is_none()
        );
        assert_eq!(
            tokio::time::timeout(std::time::Duration::from_secs(5), async {
                f.store
                    .admit_attempt_guarded(&f.claim, None, f.guard().await, false)
                    .await
            })
            .await
            .unwrap()
            .unwrap(),
            AttemptAdmission::Applied
        );
        assert_eq!(f.operations().await, original_operations + 1);
    }

    #[tokio::test]
    async fn known_database_stale_registry_fences_before_busy_dispatch() {
        // Merge decision table: exact identity + known Same/Different database
        // + expired Registry standing + held Dispatch exclusion -> Fenced,
        // not Busy and not a wait. Both cases roll back the original R, keep D
        // held and leave operation/physical-slot facts unchanged. The live/busy,
        // unknown/busy and standing-by-binding rows retain their original cases.
        use awaken_dispatch_contract::{DispatchCommitAuthority as _, DispatchControlReads as _};
        for layout in [DatabasePair::SharedFile, DatabasePair::SeparateFiles] {
            let f = Fixture::with_layout(layout).await;
            let before = f.operations().await;
            let held = f.store.lock_commit_epoch(&f.claim).await.unwrap().unwrap();
            f.clock.set(10_060_001);
            let guard = f.guard().await;
            let result = tokio::time::timeout(
                std::time::Duration::from_secs(5),
                f.store.admit_attempt_guarded(&f.claim, None, guard, false),
            )
            .await
            .expect("known stale Registry must not wait for Dispatch");
            assert_eq!(result.unwrap(), AttemptAdmission::Fenced);
            assert!(
                f.store.authority.try_lock().is_err(),
                "original D stays held"
            );
            tokio::time::timeout(
                std::time::Duration::from_secs(5),
                f.registry.current(&f.identity.worker_id),
            )
            .await
            .unwrap()
            .unwrap()
            .unwrap();
            held.release().await.unwrap();
            assert_eq!(f.operations().await, before);
            assert!(
                f.store
                    .load_physical_attempt(&f.claim.run_id)
                    .await
                    .unwrap()
                    .is_none()
            );
        }
    }
}
