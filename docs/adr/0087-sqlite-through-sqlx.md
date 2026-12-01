# ADR-0087: SQLite Through sqlx

- Status: Accepted
- Date: 2026-10-06
- Builds on: ADR-0081 contract layering and ratchet guardrails; ADR-0045 (the
  2026-09-06 amendment keeps database connections out of awaken-foundation's
  connection crates).
- Affects: awaken-foundation ADR-0005 (rusqlite range for
  `awaken-scoped-migration-sqlite`) and awaken-cloud, which links the same native
  SQLite library.
- Amends: ADR-0012 D2/D3 (SQLite adapters use sqlx, not rusqlite on blocking
  threads) and ADR-0008 D1 (`sqlx` is no longer named only by
  `awaken-store-postgres`) (recorded 2026-10-09)
- Amended: 2026-10-09 (names and references: the ADR-0045 citation)

## Context

Embedded process stores reach SQLite through rusqlite, a synchronous driver, while
the rest of the code base is asynchronous. Twenty-five crates depend on rusqlite.
Twenty of them already contain a second implementation of the same store on
PostgreSQL through sqlx, so most stores are maintained twice in two different
styles.

Bridging the synchronous driver into async code is the job of
`awaken-sqlite-runtime`. Each store holds one shared `rusqlite::Connection` behind a
fair one-permit semaphore, and every operation is moved onto a blocking thread.
The same crate also owns the embedded connection policy: a 30-second busy wait,
foreign keys enabled, and a process-serialized one-time switch to WAL. Schema
migrations go through awaken-foundation's `awaken-scoped-migration-sqlite`, which
takes a `&rusqlite::Connection`.

The synchronous driver leaks into port design. `WebhookStore` and
`DreamProcessStore` are synchronous ports because their SQLite adapters were
synchronous; their PostgreSQL adapters then need `block_on` bridges
(`awaken-store-runtime`) to implement them.

A Rust binary can link only one `libsqlite3-sys`. sqlx 0.8.6's SQLite driver
requires `libsqlite3-sys` 0.30.x, the version rusqlite 0.32 uses. This repository's
lockfile already resolves rusqlite 0.32.1, and awaken-cloud pins
`rusqlite = "=0.32.1"`.

## Decision

1. **All SQLite access goes through sqlx.** Store adapters open a `SqlitePool` and
   use async queries, so the SQLite and PostgreSQL implementations of a store have
   the same shape. No production or test code in this repository uses rusqlite
   once the migration below completes.

2. **Today's admission semantics are kept exactly.** Each store opens its pool with
   `max_connections(1)`. sqlx pool acquisition is first-come first-served, which
   matches the current single connection behind a fair one-permit semaphore.
   Transactions that today use `TransactionBehavior::Immediate` use
   `begin_with("BEGIN IMMEDIATE")`. Widening read concurrency under WAL is a later,
   separately measured change.

3. **One connection policy, one crate, one handle.** `awaken-sqlite-runtime` is
   rewritten on sqlx and renamed `awaken-sqlite-pool`. It owns only the embedded
   policy: the busy wait, foreign keys, and the serialized WAL switch, expressed
   as one `SqliteConnectOptions` constructor and one pool opener. The
   blocking-thread bridge and the shared-connection type are deleted. It stays in
   the `storage` bounded context. Stores hold its `EmbeddedPool` handle, not a bare
   `SqlitePool`. The handle is an sqlx executor with `begin`, `begin_with` and
   `acquire`, so store code reads like plain sqlx, and it carries the two
   guarantees below that a bare pool cannot.

4. **Synchronous ports become asynchronous.** `WebhookStore`, `DreamProcessStore`
   and the synchronous functions of `awaken-store-sqlite` become async. Their
   PostgreSQL adapters drop the matching `block_on` bridges from
   `awaken-store-runtime`. The coordinator's `runtime_authority` use of
   `block_on_ambient_runtime` (now a private helper of that module) is a
   deliberate cancellation-safety device and is outside this decision.

5. **Migrations move to foundation's sqlx backend.** awaken-foundation's
   `awaken-scoped-migration` gains a `sqlite` feature beside its existing
   `postgres` feature, with the same validation tests and a cross-driver test
   showing that a ledger written by either SQLite runner is accepted by the other
   (awaken-foundation ADR-0007, which partly reverses its ADR-0005 removal of the
   sqlx SQLite shell now that a consumer exists). Each store migrates through its
   own pool; there is no second driver or second connection to the same file.

6. **Version consequence, accepted.** While sqlx 0.8 is in use, any build graph
   that contains awaken's SQLite stores resolves `libsqlite3-sys` 0.30 and,
   therefore, rusqlite at most 0.32. awaken-cloud already pins 0.32.1.
   awaken-foundation's ADR-0005 range stays valid for graphs without awaken's
   stores. Moving past 0.30 waits for sqlx 0.9.

7. **No exceptions.** `awaken-eval` and the memoryd dev-dependency also move to
   sqlx. A single remaining rusqlite user would keep the version coupling of
   item 6 and a second connection style.

8. **Order.**
   - **Pool crate first.** `awaken-sqlite-pool` comes first, together with one small
     pilot store that fixes the adapter pattern and the conformance setup.
   - **Then the stores, smallest first.** Each crate is one commit with its
     existing SQLite tests and the shared `awaken-store-conformance` suites green.
   - **Dispatch and session last.** The dispatch and session stores
     (`awaken-run-ingress`, `awaken-work-store`, `awaken-session-store`) come
     last, because their claim and lease semantics carry the most behavior.
   - **Then the foundation switch.** Finally, migrations move to the foundation
     `sqlite` feature, and rusqlite and the `awaken-store-runtime` bridges are
     removed.

9. **A paused test clock stands still while SQLite works.** sqlx runs SQLite on
   its own thread, which a paused Tokio clock cannot see: the clock jumps to the
   next timer whenever the runtime looks idle, including sqlx's own 24-hour
   admission bound. The bridge's blocking task hid this, because a running
   blocking task stops that jump. `EmbeddedPool` keeps the guarantee by holding
   a blocking task for the span of each query, transaction and acquired
   connection, measured from the request. The span therefore also covers the
   wait for the one connection, which includes the moment sqlx spends returning
   the previous caller's connection. A hold per lent-out connection, from pool
   hooks, leaves that moment open and also leaks at runtime shutdown, so it was
   rejected. Migrations run on the underlying pool inside `held`. Only a
   current-thread runtime can pause its clock, so other runtimes skip the hold.

10. **A dropped store's file settles before it is inspected.** Dropping a
    synchronous connection closed it at once. sqlx closes a dropped pool's
    connection later, on its own thread, and the last close checkpoints the WAL
    into the main file. `EmbeddedSqlite::settled` waits until every pool this
    process dropped on a file has finished closing; pools still in use do not
    delay it. A guard kept in a collation tells the pool's connections apart from
    its handles, because SQLite releases a collation's state exactly when it
    closes the connection. Read-only inspections of a file, such as the Session
    store's existing-database probe, settle first.

## Guarded admission on one SQLite database (2026-11-09)

Two existing stores may use distinct embedded pools on the same database. A
Worker Registry `BEGIN IMMEDIATE` guard cannot remain held while Dispatch opens
a second write transaction on that database: the second writer waits for the
guard whose release itself waits for that writer. Pool admission and the SQLite
busy wait then expire without making progress. The exclusion must not be released
early to avoid this cycle.

Reuse remains bounded to the original owners:

- `awaken-sqlite-pool` owns a minimal Same/Different/Unknown relationship over its
  existing handles. Opening observes SQLite's actual main database filename once
  and retains a `same-file` handle for a file database. This reuses the existing
  cross-platform file-identity primitive, without another pool registry or public
  filename/id. File comparisons, including clones of one pool, recheck the
  current canonical filename against the retained native handle. Independent private
  `:memory:` pools are different; URI memory with no reliable cross-pool identity
  remains Unknown, including named/shared-cache forms.
- The existing `WorkerIncarnationGuard::new_resource`/`take_resource` mechanism
  carries SQLite's original `EmbeddedTransaction` and pool, as it already carries
  the PostgreSQL transaction. Registry, generation/history, and schema stay put.
- SQLite Dispatch owns one physical-slot SQL core. Same-database admission runs
  that core on the carried Registry transaction; different-database admission
  keeps the Registry transaction held around its original Dispatch transaction.
  Unknown relationships refuse rather than opening a potentially conflicting
  second writer. All paths keep the existing standing/claim/binding decisions.

The identity owner is `identity.rs`; `EmbeddedPool::database_relation` is its
only public relationship projection. It returns a typed Same/Different/Unknown
observation or a source error, without acquiring a database connection. A removed
or replaced filename, including a same-pool comparison, fails closed. Equal
native handles under different canonical journal names also fail closed; native
file equality alone does not admit a hard-link WAL topology. Valid relative,
absolute, lexical and symbolic aliases retain the same canonical identity.
Same original memory-pool handles remain usable even when URI memory cannot be
identified across independent pools. This bounded observation does not promise
continued SQLite IO through arbitrary concurrent rename or replacement.

The dynamic boundary is Registry exclusion, database relationship, Dispatch
authority, one physical-slot decision/write, then commit or rollback before
release. The store's original clock is read after transaction admission and the
carried transaction retains its original clock hold. Concurrent Worker closure
cannot pass the exclusion before the slot operation settles; no DDL, copied
Registry, new transaction executor, deadline extension, or retry policy is added.
This is a storage refinement of the existing transition law, not a new lifecycle
decision or a claim of formal verification of SQL.

Dispatch's process authority remains required for its multi-statement and
commit-epoch consistency. A same-database guarded admission never waits for that
authority while holding Registry's SQLite writer: an existing Dispatch mutation may already
hold the authority while waiting for that writer. Failed nonblocking acquisition
rolls back the original Registry transaction and returns the existing transient
source `Unavailable` before any slot write. HTTP preserves 503 and the Worker
uses its existing `FaultDeferred` shared error gate. An actual claim `Conflict`
remains HTTP 409 and request-local `ClaimDeferred`. Both already use
`ClaimRelease::Defer` and the original `defer_claim`, without spending a failed
attempt; no pool fault classifier, backoff or retry budget changes.
Different databases retain the original authority wait while holding Registry;
Unknown refuses deterministically even when Dispatch's authority is occupied.

## Consequences of moving off the bridge

- Cancelling a write before `COMMIT` now rolls it back. The bridge's detached
  blocking task finished the commit anyway.
- A panic no longer poisons the connection. The transaction is rolled back and
  the next caller gets a clean connection.
- rusqlite stays in the build graph through awaken-iam until that repository
  moves to the same sqlx migration runner. Its `libsqlite3-sys` is the one sqlx
  links (item 6).

## Alternatives

- **Keep rusqlite and the bridge.** Two implementation styles per store stay. The
  sync-in-async bridge keeps its own scheduling code. Ports keep being shaped by one
  driver.
- **`sqlx::Any` for one query set across both databases.** The SQL dialects differ
  in placeholders, upsert syntax, locking and time functions. A lowest-common-
  denominator layer would hide those differences instead of owning them. The two
  adapters stay separate but share shape.
- **Keep rusqlite only for migrations permanently.** This leaves the version
  coupling and a second connection stack for the same file. It is acceptable only
  as the interim state of item 5.
- **Raise the pool size immediately.** This changes admission order and lock
  contention at the same time as the driver. Keeping one connection per store makes
  the driver change behavior-neutral and measurable.

## Consequences

- The PostgreSQL and SQLite adapters of each store have the same async shape, so
  shared conformance tests exercise both through one interface.
- `awaken-sqlite-runtime` shrinks to a connection-policy crate. Its blocking bridge,
  the synchronous ports and the matching `block_on` bridges disappear.
- The plan's "delete `awaken-sqlite-runtime`" becomes "rename to
  `awaken-sqlite-pool`, policy only".
- Builds that include awaken's SQLite stores are capped at `libsqlite3-sys` 0.30
  until sqlx 0.9.
- The migration touches about 25 crates and about 30 000 lines that use SQLite. It
  runs crate by crate, and each step leaves the repository consistent.
- Removing rusqlite completely requires publishing a new awaken-foundation
  revision.

## Amendment 2026-10-09: names and references

- Header "ADR-0045 (the 2026-09-06 amendment keeps database connections out of
  awaken-foundation's connection crates)": that amendment of
  [ADR-0045](0045-connection-plan-and-network-topology.md) covers only the network channel
  factory and says nothing about databases. This ADR does not build on it; the
  embedded connection policy is owned by `awaken-sqlite-pool` (decision 3,
  `crates/platform/storage/awaken-sqlite-pool/Cargo.toml:2`).
- Earlier decisions this ADR changes: [ADR-0012](0012-sqlite-and-postgres-store-backends.md)
  D2/D3 named rusqlite with `spawn_blocking`; no manifest under `crates/` depends on rusqlite and
  `crates/platform/committed-truth/awaken-store-sqlite/Cargo.toml:24` uses sqlx.
  [ADR-0008](0008-durable-postgres-commit-backend.md) D1 allowed only
  `awaken-store-postgres` to name `sqlx`; 32 manifests name it today.


## Test design: guarded admission on a shared SQLite database

The regression pairs the real Registry and Dispatch adapters on one database
file, alongside the existing independent-database control. It checks the
original incarnation exclusion through the physical slot and operation commit.
Increasing the pool, admission deadline, or busy wait does not satisfy this
contract; releasing the Registry before the slot write must remain a negative
control.

| Cause | Required effect | Owning check |
| --- | --- | --- |
| Registry and Dispatch use separate pools on one file; the Worker stands Ready | Complete the shared standing transcript without acquiring a second writer | `guarded_admission_conformance::sqlite_shared_file_guarded_admission_follows_incarnation_standing` |
| Registry and Dispatch use independent databases | Preserve the existing standing transcript | `guarded_admission_conformance::sqlite_guarded_admission_follows_incarnation_standing` |
| The incarnation is closed, expired, foreign, or mismatches the binding | Install no physical slot or operation | Shared standing transcript |
| The Dispatch fenced-commit exclusion is busy | Return unavailable with zero effects, release the Registry transaction, then accept a fresh current attempt | `shared_database_busy_dispatch_exclusion_rolls_back_without_waiting_or_effects` |
| The slot update fails after staging its operation | Roll back both records and release the original Registry transaction | `shared_database_slot_failure_rolls_back_operation_and_releases_original_registry` |
| A successful acknowledgement is lost and the original claim repeats | Recover the original slot without another operation | The busy/replay regression above |
| Valid files differ, or private memory pools are independent | Preserve Different and the original independent-source path | `awaken-sqlite-pool` identity tests |
| URI-memory pools actually share contents but lack file provenance | Return Unknown and refuse before opening another writer, even when Dispatch authority is busy | `shared_uri_memory_is_unknown_across_pools_not_guessed_different` and `sqlite_shared_uri_memory_refuses_unknown_pairing_without_a_second_writer` |
| A retained file's path is replaced/removed, including its own pool clone, or another journal name aliases its inode | Return a typed source error instead of inferring transaction provenance from allocation or inode alone | `awaken-sqlite-pool` identity tests |
| An existing Dispatch writer waits behind Registry while holding its process authority | Fail bounded with Unavailable, roll Registry back, let the original writer finish, then admit the unchanged claim | `same_file_authority_contention_refuses_before_inverting_database_order` |
| Registry exclusion remains held while peer closure or generation replacement competes | Settle one slot before closure and preserve history rejection | `sqlite_same_file_guard_keeps_concurrent_closure_and_generation_history` |
| The HTTP caller drops while admission is in progress | Retain the existing completion-owner cancellation contract | Existing Dispatch HTTP completion/cancellation suite |

The main shared-file full standing matrix retains its original five-second
wrapper; the unique single-slot progress case retains its separate five-second
bound. The full matrix runs once. Unique contention, rollback, shared-memory and
generation-history leaves share the one canonical native Fixture and existing
`current_dispatch_codec_manifest`; they do not copy registration or capability
algorithms. The two file databases also retain their own standing transcript,
separate from the private-memory/file control.

Run the unchanged-adapter regression before the repair, retain the failure,
and require exact source restoration after controlled regressions. Verify the
same-file and independent-database controls, affected native suites, PostgreSQL
controls, API checks, and normal hooks. A composing Flow Studio source gate
separately qualifies its application and Worker lifecycle; a native owner
result is not that product qualification.

## Amendment 2026-11-09: explicit PostgreSQL transaction participation

The SQL storage owner may retain one neutral, explicitly passed PostgreSQL
transaction resource. It contains the actual pool allocation, connection and
technical completion state; it contains no Run, Session, claim, receipt or
domain policy. Pool clones share allocation identity; separately constructed
pools remain independent even with equal connection options or URLs.

Only the original transaction owner may complete or abort the resource.
Borrowed storage views cannot close it, acquire another connection after it
closes, or keep its transaction alive after owner cancellation. A completed
storage write requests the real outer commit; read-only completion rolls back
and releases its connection. Completion never reports success before SQLx's
actual commit or rollback returns. Commit uncertainty remains an error, not
proof of rollback. An aborted owner rolls back tentative writes even if a view
is still retained.

This is storage-owner connection access, not an SQL routing service, ambient
transaction, task-local executor, new pool, registry or store. Original stores
keep their SQL, decision kernels, clocks and postcommit effects. Integration
with a domain authority must separately preserve its completion/receipt laws;
the resource alone grants no domain authority. The original claimed-recovery
composition in ADR-0065 explicitly selects participation; unrelated callers
retain their existing transaction and completion owners.
### Claimed checkpoint participation

The original PostgreSQL checkpoint owner uses the neutral retained transaction
resource for its existing get/put/delete SQL cores. Its typed preparation pairs
the same actual checkpoint store with its source capability before erasure;
unknown, closed and foreign allocation resources fail before I/O. Each inner
operation releases its connection borrow and savepoint before outer completion.
Completed writes request the sole real outer commit; actual no-row deletion
remains an idempotent success without inventing a write. Get preserves
Present/Absent/Unknown, and an unknown read cannot become row absence.
