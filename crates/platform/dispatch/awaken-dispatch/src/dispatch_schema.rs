// @formal surface requirement=dispatch.durable_ingress.claim_and_delivery
// @formal reason: This source implements the repository-controlled ingress product boundary and is
// @formal reason: classified against its product requirement; this link is not a formal-proof claim.
//! The durable dispatch schema, shared by the Postgres and SQLite backends.
//!
//! One [`MigrationBundle`] drives both runners. Portable migrations use the
//! migrator's dialect-neutral tokens; the final storage invariant uses the
//! migrator's explicit per-dialect escape hatch because SQLite cannot add a
//! table constraint after creation. The DDL itself is NOT encoded in this
//! source: every body is a `.sql` file under `migrations/`, embedded at build
//! time with `include_str!` and turned into a [`Migration`] here.
//!
//! Two tables back the two aggregates: `{prefix}_dispatch` is the run-dispatch
//! queue (one row per accepted run with its claim/lease state) and
//! `{prefix}_pending` is the thread's pending input; `{prefix}_outbox` stages
//! cross-thread deliveries. The remaining migrations index the claim/lease/pending
//! hot paths.

use awaken_scoped_migration::{Migration, MigrationBundle, MigrationError};

/// Bundle id for the durable dispatch schema. Scoped so it never collides with
/// the commit schema (`awaken.runtime_commit`) in a shared database.
pub(crate) const BUNDLE_ID: &str = "awaken.run_dispatch";

/// Once either published numbering stream reaches its terminal schema, every
/// future dispatch migration is appended here. The historical streams remain
/// immutable compatibility evidence; they are not parallel future writers.
#[cfg(feature = "durable")]
pub(crate) const CONVERGED_BUNDLE_ID: &str = "awaken.run_dispatch.converged";

/// The embedded migration files, in apply order. Each entry is
/// `(file_name, file_contents)`: the name yields the version, the contents yield
/// the description (first `-- comment` line) and the SQL body. `include_str!`
/// resolves relative to this source file, so the `.sql` files ship in the crate.
const FILES: &[(&str, &str)] = &[
    (
        "V0001__dispatch_queue.sql",
        include_str!("migrations/V0001__dispatch_queue.sql"),
    ),
    (
        "V0002__pending_input.sql",
        include_str!("migrations/V0002__pending_input.sql"),
    ),
    (
        "V0003__cross_thread_outbox.sql",
        include_str!("migrations/V0003__cross_thread_outbox.sql"),
    ),
    (
        "V0004__dispatch_claim_idx.sql",
        include_str!("migrations/V0004__dispatch_claim_idx.sql"),
    ),
    (
        "V0005__dispatch_lease_idx.sql",
        include_str!("migrations/V0005__dispatch_lease_idx.sql"),
    ),
    (
        "V0006__dispatch_owner_idx.sql",
        include_str!("migrations/V0006__dispatch_owner_idx.sql"),
    ),
    (
        "V0007__dispatch_thread_idx.sql",
        include_str!("migrations/V0007__dispatch_thread_idx.sql"),
    ),
    (
        "V0008__dispatch_dedupe_idx.sql",
        include_str!("migrations/V0008__dispatch_dedupe_idx.sql"),
    ),
    (
        "V0009__pending_run_idx.sql",
        include_str!("migrations/V0009__pending_run_idx.sql"),
    ),
    (
        "V0010__pending_thread_idx.sql",
        include_str!("migrations/V0010__pending_thread_idx.sql"),
    ),
    (
        "V0011__dispatch_sandbox_binding.sql",
        include_str!("migrations/V0011__dispatch_sandbox_binding.sql"),
    ),
    (
        "V0012__dispatch_one_running_per_thread.sql",
        include_str!("migrations/V0012__dispatch_one_running_per_thread.sql"),
    ),
    (
        "V0013__dispatch_lease_epoch.sql",
        include_str!("migrations/V0013__dispatch_lease_epoch.sql"),
    ),
    (
        "V0014__normalize_awaiting_state.sql",
        include_str!("migrations/V0014__normalize_awaiting_state.sql"),
    ),
    (
        "V0015__dispatch_worker_assignment.sql",
        include_str!("migrations/V0015__dispatch_worker_assignment.sql"),
    ),
    (
        "V0016__dispatch_completion.sql",
        include_str!("migrations/V0016__dispatch_completion.sql"),
    ),
    (
        "V0017__stream_checkpoint.sql",
        include_str!("migrations/V0017__stream_checkpoint.sql"),
    ),
    (
        "V0018__durable_cancellation_intent.sql",
        include_str!("migrations/V0018__durable_cancellation_intent.sql"),
    ),
    (
        "V0019__dispatch_operational_feed.sql",
        include_str!("migrations/V0019__dispatch_operational_feed.sql"),
    ),
    (
        "V0020__dispatch_attempt_credentials.sql",
        include_str!("migrations/V0020__dispatch_attempt_credentials.sql"),
    ),
    (
        "V0021__dispatch_operation_recorded_at.sql",
        include_str!("migrations/V0021__dispatch_operation_recorded_at.sql"),
    ),
    (
        "V0022__normalize_signed_millis.sql",
        include_str!("migrations/V0022__normalize_signed_millis.sql"),
    ),
];

const NONNEGATIVE_AUTHORITY_POSTGRES: &str =
    include_str!("migrations/V0023__nonnegative_authority.postgres.sql");
const NONNEGATIVE_AUTHORITY_SQLITE: &str =
    include_str!("migrations/V0023__nonnegative_authority.sqlite.sql");
const COMPLETION_FINGERPRINT: &str =
    include_str!("migrations/V0024__dispatch_completion_fingerprint.sql");
const COMPLETION_THREAD_AFFINITY: &str =
    include_str!("migrations/V0025__dispatch_completion_thread_affinity.sql");
const DISPATCH_RESERVATION_CLAIM: &str =
    include_str!("migrations/V0026__dispatch_reservation_claim.sql");
const PENDING_CONTEXT_MESSAGES: &str =
    include_str!("migrations/V0027__pending_context_messages.sql");
#[cfg(feature = "durable")]
const PHYSICAL_ATTEMPT_CLOSING: &str =
    include_str!("migrations/V0007__physical_attempt_closing.sql");
#[cfg(feature = "durable")]
const PHYSICAL_ATTEMPT_SLOT_POSTGRES: &str =
    include_str!("migrations/V0002__physical_attempt_slot.postgres.sql");
#[cfg(feature = "durable")]
const PHYSICAL_ATTEMPT_SLOT_SQLITE: &str =
    include_str!("migrations/V0002__physical_attempt_slot.sqlite.sql");

#[cfg(feature = "durable")]
const EXPANDED_V15_SQL: &str = include_str!("migrations/expanded/V0015__delegation_group.sql");
#[cfg(feature = "durable")]
const EXPANDED_V16_SQL: &str =
    include_str!("migrations/expanded/V0016__drop_legacy_delegation_group.sql");
#[cfg(feature = "durable")]
const EXPANDED_V15_CHECKSUM: &str =
    "7bd1db97f64a971e72ccc3505bedf1c8929577e6616eec092911e393cbb21e36";
#[cfg(feature = "durable")]
const EXPANDED_V16_CHECKSUM: &str =
    "b69507cd88429793df7d48d30bf84246ff61873687be7938cd737a602776db6b";
#[cfg(all(test, feature = "durable"))]
const COMPACT_V15_CHECKSUM: &str =
    "e835f0eaae0017589eda70e1f1049fc1d2e428e7ade63f42defdc2366c737a90";

#[cfg(feature = "durable")]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PublishedDispatchStream {
    Compact,
    Expanded,
}

/// Parse the version from a `Vnnnn__slug.sql` file name (`V0004__…` ⇒ 4). A name
/// that does not carry a positive version yields `0`, which [`Migration::new`]
/// rejects — so a mis-named file fails the bundle build loudly.
fn version_of(name: &str) -> i64 {
    name.trim_start_matches('V')
        .split("__")
        .next()
        .and_then(|digits| digits.parse::<i64>().ok())
        .unwrap_or(0)
}

/// The migration's description: the first `-- comment` line of the file, so the
/// human-readable summary lives with the DDL rather than in this source.
fn description_of(name: &str, contents: &str) -> String {
    contents
        .lines()
        .map(str::trim)
        .find_map(|line| line.strip_prefix("--").map(|rest| rest.trim().to_string()))
        .filter(|desc| !desc.is_empty())
        .unwrap_or_else(|| name.to_string())
}

fn portable_migration(
    version: i64,
    name: &str,
    contents: &str,
) -> Result<Migration, MigrationError> {
    Migration::new(version, description_of(name, contents), contents.trim())
}

/// Build the compact dispatch-schema history used by fresh databases and every
/// database that already recorded its V15 worker-assignment identity.
pub fn dispatch_bundle() -> Result<MigrationBundle, MigrationError> {
    let mut migrations = FILES
        .iter()
        .map(|(name, contents)| portable_migration(version_of(name), name, contents))
        .collect::<Result<Vec<_>, _>>()?;
    migrations.push(Migration::per_dialect(
        23,
        "enforce non-negative durable authority counters",
        NONNEGATIVE_AUTHORITY_POSTGRES.trim(),
        NONNEGATIVE_AUTHORITY_SQLITE.trim(),
    )?);
    migrations.push(Migration::new(
        24,
        "bind completion tombstones to canonical dispatch identity",
        COMPLETION_FINGERPRINT.trim(),
    )?);
    migrations.push(Migration::new(
        25,
        "retain completion Thread and parent Session affinity",
        COMPLETION_THREAD_AFFINITY.trim(),
    )?);
    migrations.push(Migration::new(
        26,
        "fence Session reservation recovery with ordinary Thread claims",
        DISPATCH_RESERVATION_CLAIM.trim(),
    )?);
    migrations.push(Migration::new(
        27,
        "retain stable context Messages on pending input",
        PENDING_CONTEXT_MESSAGES.trim(),
    )?);
    MigrationBundle::new(BUNDLE_ID, migrations)
}

/// Reconstruct the exact expanded V15..V24 stream that was already published
/// before compact numbering existed, then append each later schema effect once
/// at V25..V29. SQL bodies shared with the compact stream are referenced from
/// the same constants; only their immutable historical version identities vary.
#[cfg(feature = "durable")]
pub(crate) fn expanded_dispatch_bundle() -> Result<MigrationBundle, MigrationError> {
    let mut migrations = FILES
        .iter()
        .take(14)
        .map(|(name, contents)| portable_migration(version_of(name), name, contents))
        .collect::<Result<Vec<_>, _>>()?;
    migrations.push(Migration::published_legacy(
        15,
        description_of("V0015__delegation_group.sql", EXPANDED_V15_SQL),
        EXPANDED_V15_SQL.trim(),
        EXPANDED_V15_CHECKSUM,
    )?);
    migrations.push(Migration::published_legacy(
        16,
        description_of("V0016__drop_legacy_delegation_group.sql", EXPANDED_V16_SQL),
        EXPANDED_V16_SQL.trim(),
        EXPANDED_V16_CHECKSUM,
    )?);
    migrations.extend(
        FILES
            .iter()
            .skip(14)
            .map(|(name, contents)| portable_migration(version_of(name) + 2, name, contents))
            .collect::<Result<Vec<_>, _>>()?,
    );
    migrations.push(Migration::per_dialect(
        25,
        "enforce non-negative durable authority counters",
        NONNEGATIVE_AUTHORITY_POSTGRES.trim(),
        NONNEGATIVE_AUTHORITY_SQLITE.trim(),
    )?);
    migrations.push(Migration::new(
        26,
        "bind completion tombstones to canonical dispatch identity",
        COMPLETION_FINGERPRINT.trim(),
    )?);
    migrations.push(Migration::new(
        27,
        "retain completion Thread and parent Session affinity",
        COMPLETION_THREAD_AFFINITY.trim(),
    )?);
    migrations.push(Migration::new(
        28,
        "fence Session reservation recovery with ordinary Thread claims",
        DISPATCH_RESERVATION_CLAIM.trim(),
    )?);
    migrations.push(Migration::new(
        29,
        "retain stable context Messages on pending input",
        PENDING_CONTEXT_MESSAGES.trim(),
    )?);
    MigrationBundle::new(BUNDLE_ID, migrations)
}

#[cfg(feature = "durable")]
fn published_dispatch_stream(v15_checksum: Option<&str>) -> PublishedDispatchStream {
    if v15_checksum == Some(EXPANDED_V15_CHECKSUM) {
        PublishedDispatchStream::Expanded
    } else {
        PublishedDispatchStream::Compact
    }
}

/// Select one immutable published history from its V15 receipt. Prefixes below
/// V15 are common and safely continue on the compact stream; an unknown V15 is
/// deliberately sent to the compact bundle so the migration runner reports the
/// ordinary checksum mismatch without any special bypass.
#[cfg(feature = "durable")]
pub(crate) fn selected_dispatch_bundle(
    v15_checksum: Option<&str>,
) -> Result<MigrationBundle, MigrationError> {
    match published_dispatch_stream(v15_checksum) {
        PublishedDispatchStream::Compact => dispatch_bundle(),
        PublishedDispatchStream::Expanded => expanded_dispatch_bundle(),
    }
}

/// Two already-published V7 identities converged at the same schema. Preserve
/// their receipts; only the missing effect is appended at V8. All later
/// migrations have one numbering stream and one SQL owner.
#[cfg(feature = "durable")]
pub fn selected_converged_dispatch_bundle(
    v7_checksum: Option<&str>,
) -> Result<MigrationBundle, MigrationError> {
    let canonical = converged_dispatch_bundle()?;
    let index_sql = include_str!("migrations/V0008__dispatch_operation_run_sequence.sql");
    let published_index =
        portable_migration(7, "V0007__dispatch_operation_run_sequence.sql", index_sql)?;
    if v7_checksum
        != Some(
            published_index
                .checksum_for(awaken_scoped_migration::Dialect::Sqlite)
                .as_str(),
        )
    {
        // Unknown receipts deliberately reach ordinary checksum validation.
        return Ok(canonical);
    }
    let mut migrations = canonical.migrations().to_vec();
    migrations[6] = published_index;
    migrations[7] = Migration::new(
        8,
        "close physical entry before independent domain stop",
        PHYSICAL_ATTEMPT_CLOSING.trim(),
    )?;
    MigrationBundle::new(CONVERGED_BUNDLE_ID, migrations)
}

/// The sole append point after either immutable historical stream has reached
/// its terminal schema. V1 is a durable convergence receipt; new schema changes
/// start at V2 instead of extending both historical numberings.
#[cfg(feature = "durable")]
pub fn converged_dispatch_bundle() -> Result<MigrationBundle, MigrationError> {
    MigrationBundle::new(
        CONVERGED_BUNDLE_ID,
        vec![
            Migration::new(
                1,
                "seal the converged dispatch migration history",
                "SELECT 1",
            )?,
            Migration::per_dialect(
                2,
                "retain one exact physical executor until quiescence",
                PHYSICAL_ATTEMPT_SLOT_POSTGRES.trim(),
                PHYSICAL_ATTEMPT_SLOT_SQLITE.trim(),
            )?,
            portable_migration(
                3,
                "V0003__one_physical_attempt_per_thread.sql",
                include_str!("migrations/V0003__one_physical_attempt_per_thread.sql"),
            )?,
            portable_migration(
                4,
                "V0004__retired_attempt_epoch.sql",
                include_str!("migrations/V0004__retired_attempt_epoch.sql"),
            )?,
            portable_migration(
                5,
                "V0005__physical_attempt_binding.sql",
                include_str!("migrations/V0005__physical_attempt_binding.sql"),
            )?,
            portable_migration(
                6,
                "V0006__dispatch_resolution_retry.sql",
                include_str!("migrations/V0006__dispatch_resolution_retry.sql"),
            )?,
            Migration::new(
                7,
                "close physical entry before independent domain stop",
                PHYSICAL_ATTEMPT_CLOSING.trim(),
            )?,
            portable_migration(
                8,
                "V0008__dispatch_operation_run_sequence.sql",
                include_str!("migrations/V0008__dispatch_operation_run_sequence.sql"),
            )?,
            portable_migration(
                9,
                "V0009__dispatch_completion_cancellation.sql",
                include_str!("migrations/V0009__dispatch_completion_cancellation.sql"),
            )?,
            portable_migration(
                10,
                "V0010__dispatch_completion_task_source.sql",
                include_str!("migrations/V0010__dispatch_completion_task_source.sql"),
            )?,
            Migration::per_dialect(
                11,
                "retain admitted Session Run membership for diagnostic reads",
                include_str!("migrations/V0011__dispatch_session_membership.postgres.sql").trim(),
                include_str!("migrations/V0011__dispatch_session_membership.sqlite.sql").trim(),
            )?,
            Migration::per_dialect(
                12,
                "retain logical Worker claim requests",
                include_str!("migrations/V0012__dispatch_claim_request.postgres.sql").trim(),
                include_str!("migrations/V0012__dispatch_claim_request.sqlite.sql").trim(),
            )?,
            Migration::per_dialect(
                13,
                "index runnable Dispatch partitions by Session shard",
                include_str!("migrations/V0013__dispatch_candidate_shards.postgres.sql").trim(),
                include_str!("migrations/V0013__dispatch_candidate_shards.sqlite.sql").trim(),
            )?,
            Migration::per_dialect(
                14,
                "close pending Delivery and Operator payloads",
                include_str!("migrations/V0014__closed_pending_payload.postgres.sql"),
                include_str!("migrations/V0014__closed_pending_payload.sqlite.sql"),
            )?,
        ],
    )
}

/// The runtime table prefix, mirrored from `postgres::NS`/`sqlite::NS` so the
/// render test can assert the prefixing without reaching into a backend module.
#[cfg(all(test, feature = "durable"))]
const NS: &str = "runtime";

// These tests exercise published SQL lineages and actual SQLite migrations.
// They remain in the durable/default unit suite; a database-less Worker must
// not acquire SQLite solely to compile its otherwise store-neutral tests.
#[cfg(all(test, feature = "durable"))]
mod tests {
    use super::*;

    #[test]
    fn dispatch_bundle_lints_clean() {
        // Causes: C1 compact and expanded published bodies retain their exact
        // immutable identities; C2 shared SQL is referenced once; C3 only the
        // converged bundle may own future migrations. Effects: E1 every bundle
        // lints independently; E2 a changed legacy body/checksum, duplicate
        // version, or conditional new SQL fails before a runner executes it.
        // Decision rule D1=C1+C2+C3=>E1; D2=!C1|!C2|!C3=>E2.
        let compact = dispatch_bundle().expect("compact bundle builds");
        let expanded = expanded_dispatch_bundle().expect("expanded bundle builds");
        for bundle in [compact, expanded] {
            awaken_scoped_migration::lint(std::slice::from_ref(&bundle))
                .expect("dispatch bundle lints");
        }
        // The convergence ledger is deliberately a sequential continuation of
        // either historical ledger for this same bounded context, not an
        // independent component bundle. The generic linter cannot express an
        // inherited table owner, so this lint-only projection declares the one
        // inherited Dispatch tables and then validates the exact new bodies. Real
        // SQLite/Postgres migration tests below execute V2 after both histories.
        let converged = converged_dispatch_bundle().expect("converged bundle builds");
        let mut lineage = vec![
            Migration::new(
                1,
                "declare inherited dispatch table ownership for lint",
                "CREATE TABLE {prefix}_dispatch (run_id TEXT); \
                 CREATE TABLE {prefix}_dispatch_operation (run_id TEXT, sequence BIGINT); \
                 CREATE TABLE {prefix}_dispatch_completion (run_id TEXT); \
                 CREATE TABLE {prefix}_pending (message_id TEXT); \
                 CREATE TABLE {prefix}_outbox (message_id TEXT)",
            )
            .expect("lint owner marker"),
        ];
        lineage.extend(converged.migrations()[1..].iter().cloned());
        let lineage = MigrationBundle::new("awaken.run_dispatch.converged_lint", lineage)
            .expect("lint lineage builds");
        awaken_scoped_migration::lint(&[lineage]).expect("converged lineage lints");
    }

    #[tokio::test]
    async fn scoped_operation_index_upgrades_both_histories_without_rewriting_facts() {
        use awaken_scoped_migration::sqlite::SqliteMigrationRunner;
        use awaken_sqlite_pool::EmbeddedSqlite;

        // Migration decision table I1-I3. Causes: C1 compact/expanded published
        // history; C2 converged V6 already applied; C3 one original operation;
        // C4 repeated upgrade. I1=C1+C2+C3 => V7 closure, V8 index, V9 cancellation,
        // V10 retained Task source, and V11 diagnostic membership receipt apply,
        // preserving exact
        // sequence, payload and time. I2=I1+exact Run query => composite index
        // supplies ordered replay. I3=C4 => no new migration or fact mutation.
        // This asserts access to the one log, never another replay projection.
        for historical in [
            dispatch_bundle().unwrap(),
            expanded_dispatch_bundle().unwrap(),
        ] {
            let connection = EmbeddedSqlite::memory().open().await.unwrap();
            let runner = SqliteMigrationRunner::with_prefix(connection.sqlx().clone(), NS).unwrap();
            runner.run_bundle(&historical).await.unwrap();
            let full = converged_dispatch_bundle().unwrap();
            let previous =
                MigrationBundle::new(CONVERGED_BUNDLE_ID, full.migrations()[..6].to_vec()).unwrap();
            runner.run_bundle(&previous).await.unwrap();
            let operation =
                r#"{"type":"claimed","claim":{"run_id":"history","owner":"old","epoch":1}}"#;
            sqlx::query(
                "INSERT INTO runtime_dispatch_operation \
                 (sequence,run_id,operation,recorded_at_ms) VALUES (42,'history',?1,123)",
            )
            .bind(operation)
            .execute(&connection)
            .await
            .unwrap();
            let applied = runner.run_bundle(&full).await.unwrap();
            assert_eq!(
                applied.iter().map(|row| row.version).collect::<Vec<_>>(),
                [7, 8, 9, 10, 11, 12, 13, 14],
                "I1"
            );
            let observed: (i64, String, i64) = sqlx::query_as(
                "SELECT sequence,operation,recorded_at_ms FROM runtime_dispatch_operation",
            )
            .fetch_one(&connection)
            .await
            .unwrap();
            assert_eq!(observed, (42, operation.to_string(), 123), "I1");
            let plan: Vec<String> = sqlx::query(
                "EXPLAIN QUERY PLAN SELECT sequence,recorded_at_ms,operation \
                 FROM runtime_dispatch_operation WHERE sequence > ?1 AND run_id = ?3 \
                 ORDER BY sequence LIMIT ?2",
            )
            .bind(0_i64)
            .bind(1_i64)
            .bind("history")
            .fetch_all(&connection)
            .await
            .unwrap()
            .iter()
            .map(|row| sqlx::Row::get::<String, _>(row, 3))
            .collect();
            assert!(
                plan.iter()
                    .any(|row| row.contains("runtime_dispatch_operation_run_sequence")),
                "I2: {plan:?}"
            );
            assert!(runner.run_bundle(&full).await.unwrap().is_empty(), "I3");
        }
    }

    #[test]
    fn published_numbering_selection_completes_each_history_once() {
        use std::collections::BTreeMap;

        use awaken_scoped_migration::{Dialect, MigrationError, plan};

        /* Published-history cause/effect table:
         * | Rule | durable V15 receipt | durable prefix | selected history | effect |
         * | H1 | absent/common prefix | V0..V14 | compact | append compact suffix |
         * | H2 | compact checksum | V15..V27 | compact | append only missing suffix |
         * | H3 | expanded checksum | V15..V29 | expanded | append only missing suffix |
         * | H4 | unknown checksum | V15 | compact fail-closed | no migration |
         * Constraints: selection reads only the immutable receipt; SQL bodies
         * shared by both histories have one source; after either terminal, the
         * converged bundle is the sole future append point.
         */
        let compact = dispatch_bundle().expect("compact");
        let expanded = expanded_dispatch_bundle().expect("expanded");
        assert_eq!(
            compact
                .migrations()
                .iter()
                .map(|migration| migration.version())
                .collect::<Vec<_>>(),
            (1..=27).collect::<Vec<_>>(),
            "H1/H2 compact dense history"
        );
        assert_eq!(
            expanded
                .migrations()
                .iter()
                .map(|migration| migration.version())
                .collect::<Vec<_>>(),
            (1..=29).collect::<Vec<_>>(),
            "H3 expanded dense history"
        );
        assert_eq!(
            published_dispatch_stream(None),
            PublishedDispatchStream::Compact,
            "H1"
        );
        assert_eq!(
            published_dispatch_stream(Some(COMPACT_V15_CHECKSUM)),
            PublishedDispatchStream::Compact,
            "H2"
        );
        assert_eq!(
            published_dispatch_stream(Some(EXPANDED_V15_CHECKSUM)),
            PublishedDispatchStream::Expanded,
            "H3"
        );

        for (bundle, terminal) in [(&compact, 27usize), (&expanded, 29usize)] {
            for prefix in 0..=terminal {
                let applied = bundle
                    .migrations()
                    .iter()
                    .take(prefix)
                    .map(|migration| (migration.version(), migration.checksum_for(Dialect::Sqlite)))
                    .collect::<BTreeMap<_, _>>();
                assert_eq!(
                    plan(bundle, &applied, Dialect::Sqlite)
                        .expect("published prefix completes")
                        .len(),
                    terminal - prefix,
                    "H1-H3 prefix {prefix}"
                );
            }
        }

        let mut unknown = compact
            .migrations()
            .iter()
            .take(15)
            .map(|migration| (migration.version(), migration.checksum_for(Dialect::Sqlite)))
            .collect::<BTreeMap<_, _>>();
        unknown.insert(15, "f".repeat(64));
        assert!(
            matches!(
                plan(
                    &selected_dispatch_bundle(Some(&"f".repeat(64))).expect("H4 bundle"),
                    &unknown,
                    Dialect::Sqlite
                ),
                Err(MigrationError::ChecksumMismatch { version: 15, .. })
            ),
            "H4"
        );

        // H1-H4 with offline knowledge: the PostgreSQL release port projects
        // the same two bundles and rejects the unknown V15 hash. An isolated
        // anchor selects history but cannot prove an applied prefix.
        use awaken_scoped_migration::MigrationReleaseBaseline;
        let profile = crate::PostgresDispatchStore::postgres_migration_profiles;
        let baseline = |context: &str, version: i64, checksum: &str| -> MigrationReleaseBaseline {
            serde_json::from_value(serde_json::json!({
                "schema_version": 3,
                "contexts": [{
                    "context": context,
                    "known_receipts": [{"version": version, "checksum": checksum}]
                }]
            }))
            .unwrap()
        };
        let dialect = Dialect::Postgres;
        let converged = converged_dispatch_bundle()
            .unwrap()
            .current_release_profile(dialect)
            .unwrap();
        assert_eq!(
            profile(None).unwrap(),
            [
                compact.current_release_profile(dialect).unwrap(),
                converged.clone()
            ],
            "H1 offline"
        );
        for (checksum, bundle) in [
            (COMPACT_V15_CHECKSUM, &compact),
            (EXPANDED_V15_CHECKSUM, &expanded),
        ] {
            assert_eq!(
                profile(Some(&baseline(BUNDLE_ID, 15, checksum))).unwrap(),
                [
                    bundle.current_release_profile(dialect).unwrap(),
                    converged.clone()
                ],
                "H2/H3 offline exact history"
            );
        }
        assert!(matches!(
            profile(Some(&baseline(BUNDLE_ID, 15, &"f".repeat(64)))),
            Err(MigrationError::ChecksumMismatch { version: 15, .. })
        ));

        // K3a pre-fork knowledge still admits the normal default. K3b/K3c
        // later genuine receipts without their selector cannot infer a history.
        let checksum = |bundle: &MigrationBundle, version| {
            bundle
                .migrations()
                .iter()
                .find(|migration| migration.version() == version)
                .unwrap()
                .checksum_for(dialect)
        };
        let common = baseline(BUNDLE_ID, 14, &checksum(&compact, 14));
        assert_eq!(
            profile(Some(&common)).unwrap(),
            profile(None).unwrap(),
            "K3a"
        );
        let incomplete = baseline(BUNDLE_ID, 16, &checksum(&compact, 16));
        assert!(
            matches!(
                profile(Some(&incomplete)),
                Err(MigrationError::MissingReleaseBaselineAnchor { context, version: 15 })
                    if context == BUNDLE_ID
            ),
            "K3b missing published selector"
        );
        let live = converged_dispatch_bundle().unwrap();
        let incomplete = baseline(CONVERGED_BUNDLE_ID, 8, &checksum(&live, 8));
        assert!(
            matches!(
                profile(Some(&incomplete)),
                Err(MigrationError::MissingReleaseBaselineAnchor { context, version: 7 })
                    if context == CONVERGED_BUNDLE_ID
            ),
            "K3c missing convergence selector"
        );
    }

    #[tokio::test]
    async fn expanded_sqlite_history_reaches_the_converged_schema_and_reopens() {
        use awaken_scoped_migration::MigrationBundle;
        use awaken_scoped_migration::sqlite::SqliteMigrationRunner;
        use awaken_sqlite_pool::EmbeddedSqlite;

        /* Real-storage cause/effect table:
         * E1 exact expanded V1..V24 ledger -> append V25..V29 and converged
         * V1..V14 (including nullable Task source, diagnostic membership, claim
         * requests, Session-shard candidates and closed pending payload);
         * E2 completed expanded ledger -> reopen with zero writes;
         * E3 missing later columns/triggers before cutover -> one final schema
         * containing completion identity/affinity, reservation claim, pending
         * context in the single payload, and non-negative authority enforcement.
         * Rules S1=expanded-prefix=>E1+E3; S2=terminal=>E2.
         */
        let connection = EmbeddedSqlite::memory().open().await.expect("sqlite");
        let expanded = expanded_dispatch_bundle().expect("expanded");
        let published = MigrationBundle::new(BUNDLE_ID, expanded.migrations()[..24].to_vec())
            .expect("published expanded prefix");
        let runner =
            SqliteMigrationRunner::with_prefix(connection.sqlx().clone(), NS).expect("runner");
        runner
            .run_bundle(&published)
            .await
            .expect("seed expanded V1..V24");
        let selected = selected_dispatch_bundle(Some(EXPANDED_V15_CHECKSUM)).expect("S1 select");
        assert_eq!(
            runner
                .run_bundle(&selected)
                .await
                .expect("S1 finish")
                .iter()
                .map(|migration| migration.version)
                .collect::<Vec<_>>(),
            [25, 26, 27, 28, 29],
            "S1/E1"
        );
        assert_eq!(
            runner
                .run_bundle(&converged_dispatch_bundle().expect("converged"))
                .await
                .expect("S1 convergence")
                .iter()
                .map(|migration| migration.version)
                .collect::<Vec<_>>(),
            [1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14],
            "S1/E1"
        );
        for (table, column) in [
            ("runtime_dispatch_completion", "request_fingerprint"),
            ("runtime_dispatch_completion", "thread_id"),
            ("runtime_dispatch_completion", "cancel_requested"),
            ("runtime_pending", "payload"),
            ("runtime_dispatch", "active_attempt_epoch"),
            ("runtime_dispatch", "active_attempt_binding"),
            ("runtime_dispatch", "retry_not_before"),
        ] {
            let present = sqlx::query("SELECT name FROM pragma_table_info(?1)")
                .bind(table)
                .fetch_all(&connection)
                .await
                .expect("S1 inspect schema")
                .iter()
                .map(|row| sqlx::Row::get::<String, _>(row, 0))
                .any(|observed| observed == column);
            assert!(present, "S1/E3 {table}.{column}");
        }
        // E3 current V14 physically has only the closed payload; old opened
        // writers cannot retain a second correlation/result/context format.
        let old_columns: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM pragma_table_info('runtime_pending') WHERE name IN ('correlation_id','result','context_messages')").fetch_one(&connection).await.unwrap();
        assert_eq!(old_columns, 0, "S1/E3 no parallel legacy payload columns");
        let running_index: String = sqlx::query_scalar(
            "SELECT sql FROM sqlite_master WHERE type = 'index' AND name = 'runtime_dispatch_one_running_idx'",
        )
        .fetch_one(&connection)
        .await
        .expect("S1 inspect reservation claim fence");
        assert!(
            running_index.contains("reservation_running"),
            "S1/E3 reservation claim fence"
        );
        assert!(
            sqlx::query(
                "INSERT INTO runtime_dispatch (run_id, thread_id, request, status, attempt_count) VALUES ('negative', 'thread', '{}', 'pending', -1)",
            )
            .execute(&connection)
            .await
            .is_err(),
            "S1/E3 non-negative authority"
        );
        assert!(
            runner
                .run_bundle(&selected)
                .await
                .expect("S2 published")
                .is_empty()
                && runner
                    .run_bundle(&converged_dispatch_bundle().expect("converged"))
                    .await
                    .expect("S2 converged")
                    .is_empty(),
            "S2/E2"
        );
    }

    #[test]
    fn versions_parse_from_file_names() {
        // Causes: C1 the bundle contains the published migration filenames;
        // C2 a filename could be missing, duplicated, or out of order. Effects:
        // E1 C1 yields the exact dense V1..V27 ledger; E2 C2 is rejected by the
        // bundle constructor/lint. Constraint/Invariant: filename identity is
        // the migration version authority. Decision rule: this test covers the
        // valid dense-ledger rule; bundle lint covers each invalid construction.
        let bundle = dispatch_bundle().expect("bundle builds");
        // Decision table: D1 empty ledger -> exact dense V1..V27; D2 exact
        // prefix -> only its suffix; D3 duplicate/gap -> bundle rejection.
        let versions: Vec<i64> = bundle.migrations().iter().map(|m| m.version()).collect();
        assert_eq!(versions, (1..=27).collect::<Vec<_>>());
    }

    #[tokio::test]
    async fn retired_epoch_upgrade_preserves_occupied_history_and_retires_ambiguous_empty_slots() {
        use awaken_scoped_migration::sqlite::SqliteMigrationRunner;
        use awaken_sqlite_pool::EmbeddedSqlite;
        // M1 compact/expanded history + empty leased row => retire its epoch,
        // never infer stop. M2 occupied predecessor => preserve its exact pair
        // and allow its later ACK. M3 reopen => no repeat migration or reset.
        // B22 V4 -> V5 preserves occupied predecessor and leaves both empty
        // and historical occupied bindings absent; migration cannot invent stop
        // evidence or provider provenance for past execution.
        for history in [
            dispatch_bundle().unwrap(),
            expanded_dispatch_bundle().unwrap(),
        ] {
            let conn = EmbeddedSqlite::memory().open().await.unwrap();
            let runner = SqliteMigrationRunner::with_prefix(conn.sqlx().clone(), NS).unwrap();
            runner.run_bundle(&history).await.unwrap();
            let full = converged_dispatch_bundle().unwrap();
            let previous =
                MigrationBundle::new(CONVERGED_BUNDLE_ID, full.migrations()[..3].to_vec()).unwrap();
            runner.run_bundle(&previous).await.unwrap();
            sqlx::raw_sql("INSERT INTO runtime_dispatch (run_id, thread_id, request, status, lease_epoch, lease_owner, lease_until) VALUES ('empty', 't1', '{}', 'running', 3, 'a', 100), ('occupied', 't2', '{}', 'running', 3, 'b', 100); UPDATE runtime_dispatch SET active_attempt_owner = 'old', active_attempt_epoch = 2 WHERE run_id = 'occupied';").execute(&conn).await.unwrap();
            let v4 =
                MigrationBundle::new(CONVERGED_BUNDLE_ID, full.migrations()[..4].to_vec()).unwrap();
            runner.run_bundle(&v4).await.unwrap();
            runner.run_bundle(&full).await.unwrap();
            let bound: i64 = sqlx::query_scalar(
                "SELECT COUNT(*) FROM runtime_dispatch WHERE active_attempt_binding IS NOT NULL",
            )
            .fetch_one(&conn)
            .await
            .unwrap();
            assert_eq!(bound, 0, "B22 no backfill");
            let empty: i64 = sqlx::query_scalar(
                "SELECT retired_attempt_epoch FROM runtime_dispatch WHERE run_id = 'empty'",
            )
            .fetch_one(&conn)
            .await
            .unwrap();
            assert_eq!(empty, 3, "M1");
            let occupied: (i64, String, i64) = sqlx::query_as("SELECT retired_attempt_epoch, active_attempt_owner, active_attempt_epoch FROM runtime_dispatch WHERE run_id = 'occupied'").fetch_one(&conn).await.unwrap();
            assert_eq!(occupied, (0, "old".into(), 2), "M2");
            assert!(runner.run_bundle(&full).await.unwrap().is_empty(), "M3");
        }
    }

    #[tokio::test]
    async fn physical_thread_constraint_preserves_history_and_rejects_conflicting_upgrade() {
        use awaken_scoped_migration::sqlite::SqliteMigrationRunner;
        use awaken_sqlite_pool::EmbeddedSqlite;
        // Causes: C1 compact/expanded history; C2 clean/duplicate occupied
        // Thread at V2; C3 empty/occupied peer, same/different Thread at V3.
        // Effects: M1 clean history upgrades and reopens; M2 corrupt history
        // rejects V3 without deleting evidence or recording success; M3 V3
        // rejects a second owner regardless of status; M4 empty and unrelated
        // rows remain allowed. No data "repair" is hidden in this migration.
        for history in [
            dispatch_bundle().unwrap(),
            expanded_dispatch_bundle().unwrap(),
        ] {
            for conflicting in [false, true] {
                let conn = EmbeddedSqlite::memory().open().await.unwrap();
                let runner = SqliteMigrationRunner::with_prefix(conn.sqlx().clone(), NS).unwrap();
                runner.run_bundle(&history).await.unwrap();
                let full = converged_dispatch_bundle().unwrap();
                let old =
                    MigrationBundle::new(CONVERGED_BUNDLE_ID, full.migrations()[..2].to_vec())
                        .unwrap();
                runner.run_bundle(&old).await.unwrap();
                sqlx::raw_sql(
                    "INSERT INTO runtime_dispatch
                    (run_id, thread_id, request, status, active_attempt_owner, active_attempt_epoch)
                    VALUES ('a', 't', '{}', 'pending', 'a', 1);
                    INSERT INTO runtime_dispatch (run_id, thread_id, request, status)
                    VALUES ('b', 't', '{}', 'pending'), ('c', 'other', '{}', 'pending');",
                )
                .execute(&conn)
                .await
                .unwrap();
                if conflicting {
                    sqlx::query(
                        "UPDATE runtime_dispatch SET active_attempt_owner='b',
                        active_attempt_epoch=2 WHERE run_id='b'",
                    )
                    .execute(&conn)
                    .await
                    .unwrap();
                    assert!(runner.run_bundle(&full).await.is_err(), "M2");
                    let retained: i64 = sqlx::query_scalar(
                        "SELECT COUNT(*) FROM runtime_dispatch
                        WHERE active_attempt_owner IS NOT NULL",
                    )
                    .fetch_one(&conn)
                    .await
                    .unwrap();
                    assert_eq!(retained, 2, "M2 neither owner erased");
                    let applied: i64 = sqlx::query_scalar(
                        "SELECT MAX(version) FROM runtime_schema_migrations
                        WHERE bundle_id=?1",
                    )
                    .bind(CONVERGED_BUNDLE_ID)
                    .fetch_one(&conn)
                    .await
                    .unwrap();
                    assert_eq!(applied, 2, "M2 no success receipt");
                } else {
                    runner.run_bundle(&full).await.unwrap();
                    assert!(runner.run_bundle(&full).await.unwrap().is_empty(), "M1");
                    assert!(
                        sqlx::query(
                            "UPDATE runtime_dispatch SET active_attempt_owner='b',
                        active_attempt_epoch=2 WHERE run_id='b'",
                        )
                        .execute(&conn)
                        .await
                        .is_err(),
                        "M3"
                    );
                    assert_eq!(
                        sqlx::query(
                            "UPDATE runtime_dispatch SET active_attempt_owner='c',
                        active_attempt_epoch=1 WHERE run_id='c'",
                        )
                        .execute(&conn)
                        .await
                        .unwrap()
                        .rows_affected(),
                        1,
                        "M4"
                    );
                    sqlx::query(
                        "UPDATE runtime_dispatch SET active_attempt_owner=NULL,
                        active_attempt_epoch=NULL WHERE run_id='a'",
                    )
                    .execute(&conn)
                    .await
                    .unwrap();
                    assert_eq!(
                        sqlx::query(
                            "UPDATE runtime_dispatch SET active_attempt_owner='b',
                        active_attempt_epoch=2 WHERE run_id='b'",
                        )
                        .execute(&conn)
                        .await
                        .unwrap()
                        .rows_affected(),
                        1,
                        "M3 after release"
                    );
                }
            }
        }
    }

    #[tokio::test]
    async fn v22_normalizes_legacy_negative_millis_during_forward_migration() {
        use awaken_scoped_migration::MigrationBundle;
        use awaken_scoped_migration::sqlite::SqliteMigrationRunner;
        use awaken_sqlite_pool::EmbeddedSqlite;

        // CE-TM10 decision rules:
        // R1 published V1..V21 + non-negative millis -> V22 preserves the value;
        // R2 published V1..V21 + legacy negative millis -> V22 maps it to i64::MAX;
        // R3 current V1..V27 ledger -> reopening applies nothing.
        // Causes: C1 a pre-V22 row stores non-negative or legacy negative
        // milliseconds; C2 the current ledger is reopened. Effects: E1 preserve
        // valid time, E2 normalize invalid legacy time, E3 apply no migration on
        // reopen. Constraint/Invariant: a forward migration may repair legacy
        // sentinel values but never change already-valid time. Decision rule:
        // execute R1-R3 to cover both value classes and idempotent reopening.
        let conn = EmbeddedSqlite::memory().open().await.expect("open sqlite");
        let full = dispatch_bundle().expect("bundle builds");
        let published = MigrationBundle::new(BUNDLE_ID, full.migrations()[..21].to_vec())
            .expect("published bundle");
        let runner = SqliteMigrationRunner::with_prefix(conn.sqlx().clone(), NS).expect("runner");
        runner
            .run_bundle(&published)
            .await
            .expect("apply published prefix");

        sqlx::raw_sql(
            "INSERT INTO runtime_dispatch
                 (run_id, thread_id, request, status, lease_until, dead_lettered_at)
                 VALUES ('negative', 'thread', '{}', 'pending', -1, -2),
                        ('positive', 'thread', '{}', 'pending', 7, 8);
             INSERT INTO runtime_pending
                 (message_id, run_id, thread_id, correlation_id, result, available_at)
                 VALUES ('negative', 'negative', 'thread', 'c1', '{}', -3),
                        ('positive', 'positive', 'thread', 'c2', '{}', 9);
             INSERT INTO runtime_dispatch_operation (run_id, operation, recorded_at_ms)
                 VALUES ('negative', '{}', -4), ('positive', '{}', 10);",
        )
        .execute(&conn)
        .await
        .expect("seed legacy rows");

        let applied = runner.run_bundle(&full).await.expect("apply V22-V27");
        assert_eq!(
            applied
                .iter()
                .map(|migration| migration.version)
                .collect::<Vec<_>>(),
            [22, 23, 24, 25, 26, 27]
        );
        let maximum = i64::MAX;
        for (sql, expected) in [
            (
                "SELECT lease_until FROM runtime_dispatch WHERE run_id = 'negative'",
                maximum,
            ),
            (
                "SELECT dead_lettered_at FROM runtime_dispatch WHERE run_id = 'negative'",
                maximum,
            ),
            (
                "SELECT available_at FROM runtime_pending WHERE message_id = 'negative'",
                maximum,
            ),
            (
                "SELECT recorded_at_ms FROM runtime_dispatch_operation WHERE run_id = 'negative'",
                maximum,
            ),
            (
                "SELECT lease_until + dead_lettered_at FROM runtime_dispatch WHERE run_id = 'positive'",
                15,
            ),
        ] {
            assert_eq!(
                sqlx::query_scalar::<_, i64>(sql)
                    .fetch_one(&conn)
                    .await
                    .unwrap(),
                expected
            );
        }
        assert!(runner.run_bundle(&full).await.expect("reopen").is_empty());
    }

    #[tokio::test]
    async fn v23_rejects_negative_authority_on_insert_and_update() {
        use awaken_scoped_migration::sqlite::SqliteMigrationRunner;
        use awaken_sqlite_pool::EmbeddedSqlite;

        let conn = EmbeddedSqlite::memory().open().await.expect("open sqlite");
        let full = dispatch_bundle().expect("bundle builds");
        let runner = SqliteMigrationRunner::with_prefix(conn.sqlx().clone(), NS).expect("runner");
        runner.run_bundle(&full).await.expect("apply full bundle");

        let negative_dispatch = sqlx::query(
            "INSERT INTO runtime_dispatch
                 (run_id, thread_id, request, status, attempt_count)
             VALUES ('negative', 'thread', '{}', 'pending', -1)",
        )
        .execute(&conn)
        .await;
        assert!(negative_dispatch.is_err(), "negative insert must fail");

        sqlx::query(
            "INSERT INTO runtime_dispatch (run_id, thread_id, request, status)
             VALUES ('valid', 'thread', '{}', 'pending')",
        )
        .execute(&conn)
        .await
        .expect("seed valid dispatch");
        assert!(
            sqlx::query("UPDATE runtime_dispatch SET lease_epoch = -1 WHERE run_id = 'valid'")
                .execute(&conn)
                .await
                .is_err(),
            "negative update must fail"
        );

        let negative_pending = sqlx::query(
            "INSERT INTO runtime_pending
                 (message_id, run_id, thread_id, correlation_id, result, revision)
             VALUES ('negative', 'valid', 'thread', 'correlation', '{}', -1)",
        )
        .execute(&conn)
        .await;
        assert!(negative_pending.is_err(), "negative insert must fail");

        sqlx::query(
            "INSERT INTO runtime_pending
                 (message_id, run_id, thread_id, correlation_id, result)
             VALUES ('valid', 'valid', 'thread', 'correlation', '{}')",
        )
        .execute(&conn)
        .await
        .expect("seed valid pending input");
        assert!(
            sqlx::query("UPDATE runtime_pending SET revision = -1 WHERE message_id = 'valid'")
                .execute(&conn)
                .await
                .is_err(),
            "negative update must fail"
        );
    }

    #[tokio::test]
    async fn v23_fails_closed_and_rolls_back_for_corrupt_existing_rows() {
        use awaken_scoped_migration::MigrationBundle;
        use awaken_scoped_migration::sqlite::SqliteMigrationRunner;
        use awaken_sqlite_pool::EmbeddedSqlite;

        // Test design. Causes: C1 a pre-V23 authority row has a negative epoch;
        // C2 the V23 constraint migration runs. Effects: E1 the migration fails;
        // E2 its schema/data changes roll back atomically. Constraint/Invariant:
        // corrupt fencing authority must never be coerced into a valid epoch.
        // Decision rule: seed the invalid legacy partition, require failure, then
        // prove both the old ledger and row remain intact.
        let conn = EmbeddedSqlite::memory().open().await.expect("open sqlite");
        let full = dispatch_bundle().expect("bundle builds");
        let published = MigrationBundle::new(BUNDLE_ID, full.migrations()[..22].to_vec())
            .expect("published bundle");
        let runner = SqliteMigrationRunner::with_prefix(conn.sqlx().clone(), NS).expect("runner");
        runner
            .run_bundle(&published)
            .await
            .expect("apply published prefix");
        sqlx::query(
            "INSERT INTO runtime_dispatch
                 (run_id, thread_id, request, status, epoch)
             VALUES ('corrupt', 'thread', '{}', 'pending', -1)",
        )
        .execute(&conn)
        .await
        .expect("seed corrupt legacy row");

        assert!(
            runner.run_bundle(&full).await.is_err(),
            "migration must reject corrupt legacy authority"
        );

        sqlx::query("UPDATE runtime_dispatch SET epoch = 0 WHERE run_id = 'corrupt'")
            .execute(&conn)
            .await
            .expect("repair legacy row after rolled-back migration");
        let applied = runner
            .run_bundle(&full)
            .await
            .expect("apply invariant after repair");
        assert_eq!(
            applied
                .iter()
                .map(|migration| migration.version)
                .collect::<Vec<_>>(),
            [23, 24, 25, 26, 27]
        );
    }

    #[test]
    fn index_migrations_render_for_both_dialects() {
        use awaken_scoped_migration::Dialect;
        let bundle = dispatch_bundle().expect("bundle builds");

        let indexes: Vec<_> = bundle
            .migrations()
            .iter()
            .filter(|m| m.description().starts_with("index:"))
            .collect();
        assert_eq!(indexes.len(), 7, "seven claim/lease indexes");

        for migration in indexes {
            for dialect in [Dialect::Postgres, Dialect::Sqlite] {
                let sql = awaken_scoped_migration::render(migration.sql_for(dialect), dialect, NS);
                assert!(sql.contains("CREATE INDEX"), "{sql}");
                // Every index name and target table carries the runtime prefix so
                // co-located runtimes never collide, and no token survives.
                assert!(sql.contains(&format!("{NS}_")), "prefixed: {sql}");
                assert!(!sql.contains('{'), "no leftover token: {sql}");
            }
        }
    }

    #[test]
    fn reservation_repair_shares_the_existing_thread_claim_fence() {
        // Cause/effect decision table: C1=V26 rendered for Postgres/SQLite;
        // E1=the one existing per-Thread unique index fences both ordinary
        // `running` and repair `reservation_running`; E2=no second table or
        // parallel ownership index is introduced. R1=C1(Postgres)=>E1+E2;
        // R2=C1(SQLite)=>E1+E2.
        // Constraint/Invariant: ordinary execution and reservation repair share
        // one per-Thread ownership fence. Decision rule: render R1 and R2 and
        // require the shared predicate while forbidding another table.
        use awaken_scoped_migration::Dialect;
        let bundle = dispatch_bundle().expect("bundle builds");
        let migration = bundle
            .migrations()
            .iter()
            .find(|migration| migration.version() == 26)
            .expect("V26 exists");
        for dialect in [Dialect::Postgres, Dialect::Sqlite] {
            let sql = awaken_scoped_migration::render(migration.sql_for(dialect), dialect, NS);
            assert!(sql.contains("CREATE UNIQUE INDEX"), "R1-R2/E1: {sql}");
            assert!(
                sql.contains("status IN ('running', 'reservation_running')"),
                "R1-R2/E1: {sql}"
            );
            assert!(!sql.contains("CREATE TABLE"), "R1-R2/E2: {sql}");
        }
    }

    #[tokio::test]
    async fn task_source_upgrade_preserves_both_published_sqlite_histories_and_legacy_receipts() {
        use awaken_scoped_migration::sqlite::SqliteMigrationRunner;
        use awaken_sqlite_pool::EmbeddedSqlite;
        // U1 compact/expanded already-published stream + converged V9 => only
        // V10 appends its nullable source column. U2 old receipt/old checksums
        // remain byte-identical and source stays NULL, never fabricated. U3
        // V10 -> V12 appends receipts on SQLite without rewriting old
        // rows or adding the PostgreSQL diagnostic membership table. U4 reopen
        // is empty. V7/V8 identities are original inputs.
        for history in [
            dispatch_bundle().unwrap(),
            expanded_dispatch_bundle().unwrap(),
        ] {
            let conn = EmbeddedSqlite::memory().open().await.unwrap();
            let runner = SqliteMigrationRunner::with_prefix(conn.sqlx().clone(), NS).unwrap();
            runner.run_bundle(&history).await.unwrap();
            let full = converged_dispatch_bundle().unwrap();
            let v12 = MigrationBundle::new(CONVERGED_BUNDLE_ID, full.migrations()[..12].to_vec())
                .unwrap();
            let v9 =
                MigrationBundle::new(CONVERGED_BUNDLE_ID, full.migrations()[..9].to_vec()).unwrap();
            runner.run_bundle(&v9).await.unwrap();
            let v10 = MigrationBundle::new(CONVERGED_BUNDLE_ID, full.migrations()[..10].to_vec())
                .unwrap();
            sqlx::query("INSERT INTO runtime_dispatch_completion (run_id,request_fingerprint,thread_id,session_thread_id,cancel_requested) VALUES ('legacy-task-source','old-fingerprint','old-thread','old-session',1)").execute(&conn).await.unwrap();
            let before: Vec<(String,i64,String)> = sqlx::query_as("SELECT bundle_id,version,checksum FROM runtime_schema_migrations ORDER BY bundle_id,version").fetch_all(&conn).await.unwrap();
            assert_eq!(
                runner
                    .run_bundle(&v10)
                    .await
                    .unwrap()
                    .iter()
                    .map(|migration| migration.version)
                    .collect::<Vec<_>>(),
                [10],
                "U1 exactly appendV10"
            );
            let after: Vec<(String,i64,String)> = sqlx::query_as("SELECT bundle_id,version,checksum FROM runtime_schema_migrations ORDER BY bundle_id,version").fetch_all(&conn).await.unwrap();
            assert!(
                before.iter().all(|row| after.contains(row)),
                "U2 no historical checksum rewrite"
            );
            let row: (String,String,String,i64,Option<String>) = sqlx::query_as("SELECT request_fingerprint,thread_id,session_thread_id,cancel_requested,retained_request FROM runtime_dispatch_completion WHERE run_id='legacy-task-source'").fetch_one(&conn).await.unwrap();
            assert_eq!(
                row,
                (
                    "old-fingerprint".into(),
                    "old-thread".into(),
                    "old-session".into(),
                    1,
                    None
                ),
                "U2 no source backfill/receipt mutation"
            );
            assert_eq!(
                runner
                    .run_bundle(&v12)
                    .await
                    .unwrap()
                    .iter()
                    .map(|migration| migration.version)
                    .collect::<Vec<_>>(),
                [11, 12],
                "U3 follows the published V10 ledger in order"
            );
            let latest: Vec<(String,i64,String)> = sqlx::query_as("SELECT bundle_id,version,checksum FROM runtime_schema_migrations ORDER BY bundle_id,version").fetch_all(&conn).await.unwrap();
            assert!(
                after.iter().all(|row| latest.contains(row)),
                "U3 preserves the exact V10 ledger"
            );
            let retained: (String,String,String,i64,Option<String>) = sqlx::query_as("SELECT request_fingerprint,thread_id,session_thread_id,cancel_requested,retained_request FROM runtime_dispatch_completion WHERE run_id='legacy-task-source'").fetch_one(&conn).await.unwrap();
            assert_eq!(
                retained, row,
                "U3 preserves the original completion receipt"
            );
            let membership: i64 = sqlx::query_scalar(
                "SELECT COUNT(*) FROM sqlite_master WHERE name='runtime_dispatch_session_membership'",
            )
            .fetch_one(&conn)
            .await
            .unwrap();
            assert_eq!(membership, 0, "U3 SQLite V11 has no membership projection");
            let claim_requests: i64 = sqlx::query_scalar(
                "SELECT COUNT(*) FROM sqlite_master WHERE name='runtime_dispatch_claim_request'",
            )
            .fetch_one(&conn)
            .await
            .unwrap();
            assert_eq!(
                claim_requests, 0,
                "SQLite does not create a claim request store"
            );
            let v13 = MigrationBundle::new(CONVERGED_BUNDLE_ID, full.migrations()[..13].to_vec())
                .unwrap();
            assert_eq!(
                runner
                    .run_bundle(&v13)
                    .await
                    .unwrap()
                    .iter()
                    .map(|migration| migration.version)
                    .collect::<Vec<_>>(),
                [13],
                "U3 append Session-shard V13 after exact V12"
            );

            assert_eq!(
                runner
                    .run_bundle(&full)
                    .await
                    .unwrap()
                    .iter()
                    .map(|migration| migration.version)
                    .collect::<Vec<_>>(),
                [14],
                "U4 append closed input V14 after exact V13"
            );
            assert!(
                runner.run_bundle(&full).await.unwrap().is_empty(),
                "U4 reopen is stable"
            );
        }
    }

    #[tokio::test]
    async fn task_source_upgrade_preserves_both_published_postgres_histories_and_legacy_receipts() {
        use awaken_scoped_migration::postgres::PostgresMigrationRunner;
        let Some(url) = awaken_reliability_testkit::postgres_fixture_url() else {
            return;
        };
        let pool = awaken_reliability_testkit::postgres_fixture_pool(&url).await;
        // Same U1/U2/U4 table as SQLite, on the admitted real PG fixture. U3
        // additionally creates the PostgreSQL diagnostic membership table and
        // index without fabricating membership for historical receipts. Only
        // these exact per-test table prefixes are created/dropped; the original
        // published streams and their private migration ledgers are unchanged.
        for (prefix, history) in [
            ("tasksrc_compact", dispatch_bundle().unwrap()),
            ("tasksrc_expanded", expanded_dispatch_bundle().unwrap()),
        ] {
            let runner = PostgresMigrationRunner::with_prefix(pool.clone(), prefix).unwrap();
            runner.run_bundle(&history).await.unwrap();
            let full = converged_dispatch_bundle().unwrap();
            let v12 = MigrationBundle::new(CONVERGED_BUNDLE_ID, full.migrations()[..12].to_vec())
                .unwrap();
            let v9 =
                MigrationBundle::new(CONVERGED_BUNDLE_ID, full.migrations()[..9].to_vec()).unwrap();
            runner.run_bundle(&v9).await.unwrap();
            let v10 = MigrationBundle::new(CONVERGED_BUNDLE_ID, full.migrations()[..10].to_vec())
                .unwrap();
            // The only interpolated identifier is one of the two closed
            // per-test prefixes declared above, never a business value.
            sqlx::query(sqlx::AssertSqlSafe(format!(
                "INSERT INTO {prefix}_dispatch_completion (run_id,request_fingerprint,thread_id,session_thread_id,cancel_requested) VALUES ('legacy-task-source','old-fingerprint','old-thread','old-session',1)"
            )))
            .execute(&pool).await.unwrap();
            let history_sql = sqlx::SqlSafeStr::into_sql_str(sqlx::AssertSqlSafe(format!(
                "SELECT bundle_id,version,checksum FROM {prefix}_schema_migrations ORDER BY bundle_id,version"
            )));
            let before: Vec<(String, i64, String)> = sqlx::query_as(history_sql.clone())
                .fetch_all(&pool)
                .await
                .unwrap();
            assert_eq!(
                runner
                    .run_bundle(&v10)
                    .await
                    .unwrap()
                    .iter()
                    .map(|migration| migration.version)
                    .collect::<Vec<_>>(),
                [10],
                "U1 append onlyV10"
            );
            let after: Vec<(String, i64, String)> = sqlx::query_as(history_sql.clone())
                .fetch_all(&pool)
                .await
                .unwrap();
            assert!(
                before.iter().all(|row| after.contains(row)),
                "U2 published checksums intact"
            );
            let receipt_sql = sqlx::SqlSafeStr::into_sql_str(sqlx::AssertSqlSafe(format!(
                "SELECT request_fingerprint,thread_id,session_thread_id,cancel_requested,retained_request::TEXT FROM {prefix}_dispatch_completion WHERE run_id='legacy-task-source'"
            )));
            let row: (String, String, String, i64, Option<String>) =
                sqlx::query_as(receipt_sql.clone())
                    .fetch_one(&pool)
                    .await
                    .unwrap();
            assert_eq!(
                row,
                (
                    "old-fingerprint".into(),
                    "old-thread".into(),
                    "old-session".into(),
                    1,
                    None
                ),
                "U2 receipt intact/NULL source"
            );
            assert_eq!(
                runner
                    .run_bundle(&v12)
                    .await
                    .unwrap()
                    .iter()
                    .map(|migration| migration.version)
                    .collect::<Vec<_>>(),
                [11, 12],
                "U3 follows the published V10 ledger in order"
            );
            let latest: Vec<(String, i64, String)> =
                sqlx::query_as(history_sql).fetch_all(&pool).await.unwrap();
            assert!(
                after.iter().all(|row| latest.contains(row)),
                "U3 preserves the exact V10 ledger"
            );
            let retained: (String, String, String, i64, Option<String>) =
                sqlx::query_as(receipt_sql).fetch_one(&pool).await.unwrap();
            assert_eq!(
                retained, row,
                "U3 preserves the original completion receipt"
            );
            // As above, prefix is one of the two closed per-test identifiers.
            let memberships: i64 = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
                "SELECT COUNT(*) FROM {prefix}_dispatch_session_membership"
            )))
            .fetch_one(&pool)
            .await
            .unwrap();
            assert_eq!(memberships, 0, "U3 never invents historical membership");
            let index: Option<String> = sqlx::query_scalar("SELECT to_regclass($1)::text")
                .bind(format!("{prefix}_dispatch_membership_session"))
                .fetch_one(&pool)
                .await
                .unwrap();
            assert!(index.is_some(), "U3 indexed Session diagnostics exist");
            let claim_requests: i64 = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
                "SELECT COUNT(*) FROM {prefix}_dispatch_claim_request"
            )))
            .fetch_one(&pool)
            .await
            .unwrap();
            assert_eq!(
                claim_requests, 0,
                "V12 does not invent historical claim receipts"
            );
            let v13 = MigrationBundle::new(CONVERGED_BUNDLE_ID, full.migrations()[..13].to_vec())
                .unwrap();
            assert_eq!(
                runner
                    .run_bundle(&v13)
                    .await
                    .unwrap()
                    .iter()
                    .map(|migration| migration.version)
                    .collect::<Vec<_>>(),
                [13],
                "U3 append Session-shard V13 after original V12"
            );

            // U4/V14 the same actual PG owner also upgrades complete legacy
            // pending + Outbox inputs, including all ResumeResult variants,
            // ordered System context and a non-JS-safe unsigned integer.
            let results = [
                serde_json::json!("Continue"),
                serde_json::json!({"Input":"hello"}),
                serde_json::json!({"Permission":{"Allow":{"note":null}}}),
                serde_json::json!({"ToolResult":{"call_id":"c","content":[],"is_error":false,"state":[{"key":"large","scope":"Thread","merge":"Disjoint","action":{"Set":{"n":18446744073709551615_u64,"array":[3,1,2]}}}]}}),
            ];
            let ordered_context = serde_json::json!([{"id":"system-a","role":"System","content":[{"type":"text","text":"first"}]},{"id":"system-b","role":"System","content":[{"type":"text","text":"second"}]}]);
            let mut old_inputs = Vec::new();
            for (ordinal, result) in results.into_iter().enumerate() {
                let id = format!("old-input-{ordinal}");
                let context = if ordinal == 0 {
                    None
                } else {
                    Some(sqlx::types::Json(ordered_context.clone()))
                };
                sqlx::query(sqlx::AssertSqlSafe(format!("INSERT INTO {prefix}_pending (message_id,run_id,thread_id,correlation_id,result,context_messages,revision,available_at) VALUES ($1,'r','t','c',$2,$3,7,123)"))).bind(&id).bind(sqlx::types::Json(result.clone())).bind(context).execute(&pool).await.unwrap();
                let mut old = serde_json::json!({"message_id":id,"run_id":"r","thread_id":"t","correlation_id":"c","result":result,"available_at_ms":123});
                if ordinal > 0 {
                    old["context_messages"] = ordered_context.clone();
                }
                sqlx::query(sqlx::AssertSqlSafe(format!(
                    "INSERT INTO {prefix}_outbox (message_id,payload) VALUES ($1,$2)"
                )))
                .bind(&id)
                .bind(sqlx::types::Json(old))
                .execute(&pool)
                .await
                .unwrap();
                old_inputs.push((
                    id,
                    result,
                    if ordinal == 0 {
                        serde_json::json!([])
                    } else {
                        ordered_context.clone()
                    },
                ));
            }
            let before: Vec<(String,i64,String)> = sqlx::query_as(sqlx::AssertSqlSafe(format!("SELECT bundle_id,version,checksum FROM {prefix}_schema_migrations ORDER BY bundle_id,version"))).fetch_all(&pool).await.unwrap();
            assert_eq!(
                runner
                    .run_bundle(&full)
                    .await
                    .unwrap()
                    .iter()
                    .map(|migration| migration.version)
                    .collect::<Vec<_>>(),
                [14],
                "U4 append closed-input V14 after original V13"
            );
            for (id, result, context) in old_inputs {
                let (sqlx::types::Json(payload), revision, available): (
                    sqlx::types::Json<awaken_dispatch_contract::PendingInputPayload>,
                    i64,
                    i64,
                ) = sqlx::query_as(sqlx::AssertSqlSafe(format!(
                    "SELECT payload,revision,available_at FROM {prefix}_pending WHERE message_id=$1"
                )))
                .bind(&id)
                .fetch_one(&pool)
                .await
                .unwrap();
                let expected_raw = serde_json::json!({"kind":"delivery","correlation_id":"c","result":result,"context_messages":context});
                let sqlx::types::Json(raw): sqlx::types::Json<serde_json::Value> =
                    sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
                        "SELECT payload FROM {prefix}_pending WHERE message_id=$1"
                    )))
                    .bind(&id)
                    .fetch_one(&pool)
                    .await
                    .unwrap();
                // U4a DB wrapping preserves the original JSON null/key exactly
                // as jsonb semantics. U4b original PermissionDecision serde
                // intentionally omits None: compare typed equality separately,
                // never delete the raw note:null preservation assertion.
                assert_eq!(raw, expected_raw, "U4a raw result/numbers/context retained");
                let expected_typed: awaken_dispatch_contract::PendingInputPayload =
                    serde_json::from_value(expected_raw.clone()).unwrap();
                assert_eq!(
                    payload, expected_typed,
                    "U4b typed original delivery equivalent"
                );
                assert_eq!((revision, available), (7, 123));
                let sqlx::types::Json(input): sqlx::types::Json<
                    awaken_dispatch_contract::PendingInput,
                > = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
                    "SELECT payload FROM {prefix}_outbox WHERE message_id=$1"
                )))
                .bind(&id)
                .fetch_one(&pool)
                .await
                .unwrap();
                assert_eq!(input.payload, payload, "U4 whole Outbox");
                let sqlx::types::Json(raw_outbox): sqlx::types::Json<serde_json::Value> =
                    sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
                        "SELECT payload FROM {prefix}_outbox WHERE message_id=$1"
                    )))
                    .bind(&id)
                    .fetch_one(&pool)
                    .await
                    .unwrap();
                assert_eq!(
                    raw_outbox["payload"], expected_raw,
                    "U4a complete Outbox preserves raw null/key too"
                );
            }
            assert!(sqlx::query(sqlx::AssertSqlSafe(format!("INSERT INTO {prefix}_outbox (message_id,payload) VALUES ('old-writer',$1)"))).bind(sqlx::types::Json(serde_json::json!({"message_id":"old-writer","run_id":"r","thread_id":"t","correlation_id":"c","result":"Continue"}))).execute(&pool).await.is_err(), "U5 opened old Outbox writer refused");
            assert!(sqlx::query(sqlx::AssertSqlSafe(format!("INSERT INTO {prefix}_pending (message_id,run_id,thread_id,correlation_id,result) VALUES ('old-writer','r','t','c','\"Continue\"')"))).execute(&pool).await.is_err(), "U5 opened old pending writer refused");
            let after_closed: Vec<(String,i64,String)> = sqlx::query_as(sqlx::AssertSqlSafe(format!("SELECT bundle_id,version,checksum FROM {prefix}_schema_migrations ORDER BY bundle_id,version"))).fetch_all(&pool).await.unwrap();
            assert!(
                before.iter().all(|row| after_closed.contains(row)),
                "U4 closed input keeps V1..11 checksums"
            );
            assert!(
                runner.run_bundle(&full).await.unwrap().is_empty(),
                "U4 stable reopen"
            );
            let owned: Vec<String> = sqlx::query_scalar("SELECT tablename FROM pg_tables WHERE schemaname=current_schema() AND left(tablename, length($1))=$1").bind(format!("{prefix}_")).fetch_all(&pool).await.unwrap();
            for table in owned {
                // The bound catalog query limits cleanup to this test's
                // prefix; quote catalog identifiers including embedded quotes.
                sqlx::query(sqlx::AssertSqlSafe(format!(
                    "DROP TABLE \"{}\" CASCADE",
                    table.replace('"', "\"\"")
                )))
                .execute(&pool)
                .await
                .unwrap();
            }
        }
        // U6 explicit JSON null is not omitted context. A separate successful
        // invocation commits V1..13 first; the next invocation has only V14
        // pending. Its failure rolls back V14 format/receipt effects, never
        // the V13 shard-index effect or a previously committed ledger prefix.
        // U6 schema effect: failure after the pending-column rename/drop must
        // restore exactly the old physical columns and leave no new payload
        // column. Preserved rows/receipts alone cannot detect partial DDL.
        let prefix = "tasksrc_input_null";
        let runner = PostgresMigrationRunner::with_prefix(pool.clone(), prefix).unwrap();
        runner
            .run_bundle(&dispatch_bundle().unwrap())
            .await
            .unwrap();
        let full = converged_dispatch_bundle().unwrap();
        runner
            .run_bundle(
                &MigrationBundle::new(CONVERGED_BUNDLE_ID, full.migrations()[..13].to_vec())
                    .unwrap(),
            )
            .await
            .unwrap();
        // The prefix is this test's fixed identifier, not a business value.
        let ledger_sql = sqlx::SqlSafeStr::into_sql_str(sqlx::AssertSqlSafe(format!(
            "SELECT bundle_id,version,checksum FROM {prefix}_schema_migrations ORDER BY bundle_id,version"
        )));
        let before_v14_ledger: Vec<(String, i64, String)> = sqlx::query_as(ledger_sql.clone())
            .fetch_all(&pool)
            .await
            .unwrap();
        let committed_before_v14 = before_v14_ledger
            .iter()
            .filter_map(|(bundle, version, _)| (bundle == CONVERGED_BUNDLE_ID).then_some(*version))
            .max()
            .unwrap();
        assert_eq!(
            committed_before_v14, 13,
            "U6 prior invocation committed V13"
        );
        let bad = serde_json::json!({"message_id":"bad","run_id":"r","thread_id":"t","correlation_id":"c","result":"Continue","context_messages":null});
        sqlx::query(sqlx::AssertSqlSafe(format!(
            "INSERT INTO {prefix}_outbox(message_id,payload) VALUES ('bad',$1)"
        )))
        .bind(sqlx::types::Json(bad.clone()))
        .execute(&pool)
        .await
        .unwrap();
        assert!(
            runner.run_bundle(&full).await.is_err(),
            "U6 explicit null rollback"
        );
        let sqlx::types::Json(retained): sqlx::types::Json<serde_json::Value> =
            sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
                "SELECT payload FROM {prefix}_outbox WHERE message_id='bad'"
            )))
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(retained, bad, "U6 old bytes/semantic payload retained");
        let after_v14_ledger: Vec<(String, i64, String)> =
            sqlx::query_as(ledger_sql).fetch_all(&pool).await.unwrap();
        assert_eq!(
            after_v14_ledger, before_v14_ledger,
            "U6 failed V14 preserves every prior bundle/version/checksum"
        );
        assert!(
            after_v14_ledger
                .iter()
                .all(|(bundle, version, _)| bundle != CONVERGED_BUNDLE_ID || *version != 14),
            "U6 failed V14 records no receipt"
        );
        let pending_columns: Vec<String> = sqlx::query_scalar(
            "SELECT column_name FROM information_schema.columns \
             WHERE table_schema=current_schema() AND table_name=$1 \
             AND column_name IN ('correlation_id','result','context_messages','payload') \
             ORDER BY column_name",
        )
        .bind(format!("{prefix}_pending"))
        .fetch_all(&pool)
        .await
        .unwrap();
        assert_eq!(
            pending_columns,
            ["context_messages", "correlation_id", "result"],
            "U6 failed V14 restores the V13 pending schema without a payload column"
        );
        assert_eq!(
            sqlx::query_scalar::<_, i64>(sqlx::AssertSqlSafe(format!(
                "SELECT MAX(version) FROM {prefix}_schema_migrations WHERE bundle_id=$1"
            )))
            .bind(CONVERGED_BUNDLE_ID)
            .fetch_one(&pool)
            .await
            .unwrap(),
            committed_before_v14
        );
        let owned:Vec<String>=sqlx::query_scalar("SELECT tablename FROM pg_tables WHERE schemaname=current_schema() AND left(tablename,length($1))=$1").bind(format!("{prefix}_")).fetch_all(&pool).await.unwrap();
        for table in owned {
            sqlx::query(sqlx::AssertSqlSafe(format!("DROP TABLE {table} CASCADE")))
                .execute(&pool)
                .await
                .unwrap();
        }
        pool.close().await;
    }
    #[tokio::test]
    async fn closed_pending_payload_preserves_all_delivery_shapes_and_fences_old_opened_writers() {
        use awaken_dispatch_contract::{PendingInput, PendingInputPayload};
        use awaken_scoped_migration::sqlite::SqliteMigrationRunner;
        use awaken_sqlite_pool::EmbeddedSqlite;
        // V1 both immutable published streams + converged1..13 => append ONLY14;
        // V2 four original results, >2^53/u64 JSON numbers, ordered arrays and
        // System contexts retain typed equality. SQL NULL is missing context;
        // explicit JSON null is invalid and must roll DDL+ledger back. V3 old
        // already-open writer SQL/flat whole-Outbox is refused after migration;
        // V4 semantic corruption is refused by typed codec, not claimed SQL proof.
        for history in [
            dispatch_bundle().unwrap(),
            expanded_dispatch_bundle().unwrap(),
        ] {
            let db = EmbeddedSqlite::memory().open().await.unwrap();
            let runner = SqliteMigrationRunner::with_prefix(db.sqlx().clone(), NS).unwrap();
            runner.run_bundle(&history).await.unwrap();
            let full = converged_dispatch_bundle().unwrap();
            runner
                .run_bundle(
                    &MigrationBundle::new(CONVERGED_BUNDLE_ID, full.migrations()[..13].to_vec())
                        .unwrap(),
                )
                .await
                .unwrap();
            let results = [
                serde_json::json!("Continue"),
                serde_json::json!({"Input":"hello"}),
                serde_json::json!({"Permission":{"Deny":{"reason":"no"}}}),
                serde_json::json!({"ToolResult":{"call_id":"c","content":[],"is_error":false,"state":[{"key":"large","scope":"Thread","merge":"Disjoint","action":{"Set":{"n":18446744073709551615_u64,"array":[3,1,2]}}}]}}),
            ];
            let context = serde_json::json!([{"id":"system-a","role":"System","content":[{"type":"text","text":"first"}]},{"id":"system-b","role":"System","content":[{"type":"text","text":"second"}]}]);
            let mut expected = Vec::new();
            for (ordinal, result) in results.into_iter().enumerate() {
                let id = format!("delivery-{ordinal}");
                let context_json = if ordinal == 0 {
                    None
                } else {
                    Some(context.to_string())
                };
                sqlx::query("INSERT INTO runtime_pending (message_id,run_id,thread_id,correlation_id,result,context_messages,revision,available_at,created_at) VALUES (?1,'r','t','c',?2,?3,7,123,456)").bind(&id).bind(result.to_string()).bind(&context_json).execute(&db).await.unwrap();
                let old = serde_json::json!({"message_id":id,"run_id":"r","thread_id":"t","correlation_id":"c","available_at_ms":123,"result":result});
                let mut old = old;
                if ordinal > 0 {
                    old["context_messages"] = context.clone();
                }
                sqlx::query("INSERT INTO runtime_outbox (message_id,payload) VALUES (?1,?2)")
                    .bind(&id)
                    .bind(old.to_string())
                    .execute(&db)
                    .await
                    .unwrap();
                expected.push((
                    id,
                    result,
                    if ordinal == 0 {
                        serde_json::json!([])
                    } else {
                        context.clone()
                    },
                ));
            }
            let applied = runner.run_bundle(&full).await.unwrap();
            assert_eq!(
                applied.iter().map(|m| m.version).collect::<Vec<_>>(),
                [14],
                "V1"
            );
            for (id, result, context) in expected {
                let (payload,revision,available,created):(String,i64,i64,String) = sqlx::query_as("SELECT payload,revision,available_at,created_at FROM runtime_pending WHERE message_id=?1").bind(&id).fetch_one(&db).await.unwrap();
                let payload: PendingInputPayload = serde_json::from_str(&payload).unwrap();
                assert_eq!(
                    serde_json::to_value(&payload).unwrap(),
                    serde_json::json!({"kind":"delivery","correlation_id":"c","result":result,"context_messages":context}),
                    "V2"
                );
                // The original migration dialect owns created_at as SQLite TEXT.
                assert_eq!((revision, available, created), (7, 123, "456".into()));
                let outbox: String =
                    sqlx::query_scalar("SELECT payload FROM runtime_outbox WHERE message_id=?1")
                        .bind(&id)
                        .fetch_one(&db)
                        .await
                        .unwrap();
                let outbox: PendingInput = serde_json::from_str(&outbox).unwrap();
                assert_eq!(outbox.payload, payload, "V2 whole Outbox");
            }
            assert!(sqlx::query("INSERT INTO runtime_pending (message_id,run_id,thread_id,correlation_id,result) VALUES ('old','r','t','c','\"Continue\"')").execute(&db).await.is_err(),"V3 old pending writer");
            assert!(sqlx::query("INSERT INTO runtime_outbox (message_id,payload) VALUES ('old',?1)").bind(serde_json::json!({"message_id":"old","run_id":"r","thread_id":"t","correlation_id":"c","result":"Continue"}).to_string()).execute(&db).await.is_err(),"V3 old Outbox writer");
            assert!(runner.run_bundle(&full).await.unwrap().is_empty());
            let old_reader =
                MigrationBundle::new(CONVERGED_BUNDLE_ID, full.migrations()[..13].to_vec())
                    .unwrap();
            assert!(
                runner.run_bundle(&old_reader).await.is_err(),
                "V3 old reader refuses unknown V14 ledger"
            );
            let corrupt = serde_json::json!({"kind":"operator","position":{"admitted_revision":42,"event_ordinal":0},"input":{"kind":"pause","role":"System"}});
            // SQL accepts structurally representable future data; typed codec
            // still refuses semantic extras before any execution.
            assert!(
                serde_json::from_value::<PendingInputPayload>(corrupt).is_err(),
                "V4"
            );
        }
    }

    #[tokio::test]
    async fn closed_pending_payload_invalid_null_rolls_back_format_and_ledger() {
        use awaken_scoped_migration::sqlite::SqliteMigrationRunner;
        use awaken_sqlite_pool::EmbeddedSqlite;
        // N1 valid SQL NULL context => empty (covered above). N2 first commits
        // V1..13 in a successful invocation, then explicit JSON null makes the
        // next invocation's sole pending V14 fail. Old row/format and the exact
        // committed ledger remain; failure cannot roll back the earlier V13
        // receipt. No universal Serde-validation rollback is claimed.
        let db = EmbeddedSqlite::memory().open().await.unwrap();
        let runner = SqliteMigrationRunner::with_prefix(db.sqlx().clone(), NS).unwrap();
        runner
            .run_bundle(&dispatch_bundle().unwrap())
            .await
            .unwrap();
        let full = converged_dispatch_bundle().unwrap();
        runner
            .run_bundle(
                &MigrationBundle::new(CONVERGED_BUNDLE_ID, full.migrations()[..13].to_vec())
                    .unwrap(),
            )
            .await
            .unwrap();
        let ledger_sql = "SELECT bundle_id,version,checksum FROM runtime_schema_migrations ORDER BY bundle_id,version";
        let before_v14_ledger: Vec<(String, i64, String)> =
            sqlx::query_as(ledger_sql).fetch_all(&db).await.unwrap();
        let committed_before_v14 = before_v14_ledger
            .iter()
            .filter_map(|(bundle, version, _)| (bundle == CONVERGED_BUNDLE_ID).then_some(*version))
            .max()
            .unwrap();
        assert_eq!(
            committed_before_v14, 13,
            "N2 prior invocation committed V13"
        );
        let old=serde_json::json!({"message_id":"null","run_id":"r","thread_id":"t","correlation_id":"c","result":"Continue","context_messages":null}).to_string();
        sqlx::query("INSERT INTO runtime_outbox(message_id,payload) VALUES ('null',?1)")
            .bind(&old)
            .execute(&db)
            .await
            .unwrap();
        assert!(runner.run_bundle(&full).await.is_err());
        assert_eq!(
            sqlx::query_scalar::<_, String>(
                "SELECT payload FROM runtime_outbox WHERE message_id='null'"
            )
            .fetch_one(&db)
            .await
            .unwrap(),
            old
        );
        let after_v14_ledger: Vec<(String, i64, String)> =
            sqlx::query_as(ledger_sql).fetch_all(&db).await.unwrap();
        assert_eq!(
            after_v14_ledger, before_v14_ledger,
            "N2 failed V14 preserves every prior bundle/version/checksum"
        );
        assert!(
            after_v14_ledger
                .iter()
                .all(|(bundle, version, _)| bundle != CONVERGED_BUNDLE_ID || *version != 14),
            "N2 failed V14 records no receipt"
        );
        assert_eq!(
            sqlx::query_scalar::<_, i64>(
                "SELECT MAX(version) FROM runtime_schema_migrations WHERE bundle_id=?1"
            )
            .bind(CONVERGED_BUNDLE_ID)
            .fetch_one(&db)
            .await
            .unwrap(),
            committed_before_v14
        );
        assert!(
            sqlx::query("SELECT correlation_id,result FROM runtime_pending")
                .fetch_all(&db)
                .await
                .is_ok(),
            "N2 old shape rolled back"
        );
    }
}
