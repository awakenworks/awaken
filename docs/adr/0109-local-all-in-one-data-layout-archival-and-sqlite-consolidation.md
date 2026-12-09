# ADR-0109: Local All-in-One Four-Layer Data Layout, Archival, and SQLite Consolidation

- Status: Accepted
- Date: 2026-12-09
- Depends on: ADR-0072, ADR-0074

## Context

Local All-in-One installations (`awaken` / `awaken all-in-one`) historically placed
fourteen separate SQLite databases (up to forty-two files in WAL mode), secret
credentials (`control-seal.key`, `admin-token`), installation identity
(`platform-workspace-id`), active sandbox trees (`sandboxes/`), and rebuildable
runtime artifacts (`acp-wrappers/`, `acp-probe/`, `.awaken-instance.lock`) flat
inside one `<data_dir>` root. Meanwhile:

- ephemeral auxiliary sandboxes lacked startup crash-leftover reclamation after
  hard termination (`SIGKILL`/power loss);
- single-host All-in-One deployments had no local filesystem
  `SandboxCheckpointStore` implementation, preventing `checkpoint_and_release`
  idle retention without external S3 configuration;
- operators had no built-in hot-consistent backup, restore, or prune commands,
  making naive `tar ~/.awaken` copies vulnerable to SQLite WAL tearing and
  accidental bundling of `admin-token` or active sandboxes.

Splitting authoritative bindings into a separate "relations" database would
violate single-commit truth (`G13`), atomic zero-reference reclamation fences
(`G38`), and aggregate-owned binding authority (`ADR-0072 D3`). Conversely,
collapsing all fourteen SQLite databases into one file would create single-writer
lock contention between high-frequency dispatch/thread commits, session roots,
append-heavy captured content, and the separate IAM SQLite driver.

## Decision

### D1: Four-layer orthogonal storage model

Local All-in-One storage is organized into four orthogonal layers aligned by
authority, write concurrency, and rebuildability rather than by technical shape
("metadata vs. relations vs. runtime"):

1. **Definition & identity (`identity/`, `state/control.db`, `state/iam.db`)**:
   low-write transactional definitions, installation identity, and secret
   material. Each authoritative binding stays inside the owning aggregate's
   database transaction (`ADR-0072 D3`).
2. **Authoritative execution facts & resources (`state/sessions.db`,
   `state/runtime.db`, `state/resources.db`, `state/captures.db`,
   `state/skills/`)**: separated by SQLite write-lock contention and retention
   lifecycle.
3. **Cold archives (`archives/checkpoints/`, `archives/backups/`)**: immutable,
   content-verified continuation checkpoints and operator backup archives.
4. **Volatile runtime & rebuildable derived views (`sandboxes/`, `runtime/`,
   future `index/`)**: never included in backups; `runtime/auxiliary/` and
   `runtime/acp-probe/` are reclaimed on drop and swept on startup after
   acquiring `.awaken-instance.lock`; live `sandboxes/` remain strictly owned by
   `SessionCleanupOperation` (`G48`) and `reconcile_adoption` (`ADR-0074`).

### D2: Domain-aligned six-database SQLite consolidation (Layout v2) with v1 compatibility

`LocalDataLayout` in `awaken-process-startup` is the single local path authority,
versioned by `<data_dir>/layout.toml`:

- **Layout v2 (`version = 2`, default for new empty directories, explicit
  `data_layout = "v2"`, or migrated via `awaken data migrate-layout`)**:
  consolidates the six `EmbeddedPool` Control stores (`catalog`, `credential`,
  `config`, `admin`, `data_subject`, `environments` +
  `sandbox_execution_policy`, all already isolated by scoped migration prefixes)
  into `state/control.db`, keeps `state/iam.sqlite` isolated for
  `awaken-iam-host`, separates hot execution (`state/dispatch.db`), session
  roots (`state/sessions.db`), resources (`state/resources.db` + `state/skills/`),
  and GDPR-erasable captures (`state/captured_content.db`), places secrets under
  `identity/` (`platform-workspace-id`, `control-seal.key`, `admin-token`),
  checkpoints under `archives/checkpoints/`, and volatile state under `runtime/`.
- **Layout v1 (`version = 1`, auto-detected for existing flat installations or
  explicit `data_layout = "v1"`)**: preserves exact existing file paths when
  pre-existing v1 anchor files are detected, so existing installations continue
  unchanged without silent data movement until the operator runs
  `awaken data migrate-layout`.

### D3: Local filesystem `SandboxCheckpointStore` (`FsCheckpointStore`)

`awaken-execution-composition` provides `FsCheckpointStore` implementing the
canonical `SandboxCheckpointStore` contract over `<base>` (default
`<data_dir>/archives/checkpoints`), sharing the exact normalized key format
`v1/scopes/<sha256(ws)>/sessions/<sha256(session)>/sandboxes/<sha256(gen)>/checkpoints/<sha256(effect)>`
with `S3CheckpointStore`. Writes use atomic temporary-file `sync_all` + rename,
sidecar `.meta.json` digest/expiry/retirement records, idempotent conflict
detection, and read-time SHA-256 verification.

### D4: Built-in `awaken data` operational commands

`awaken data` provides four safe, local-first lifecycle operations over both
Layout v1 and Layout v2:

- `status [--json]`: reports layout version and per-domain disk usage, WAL size,
  active sandboxes, and local checkpoints.
- `archive --output <path.zip> [--include-checkpoints] [--include-seal-key] [--online]`:
  acquires the exclusive instance lock by default for a quiescent cross-database
  boundary (or accepts `--online` for point-in-time per-database `VACUUM INTO`
  snapshots), streams `.db` pages, `skills/`, and optional checkpoints with
  BLAKE3 digests into `manifest.json` using constant 64 KiB memory, and excludes
  `admin-token`, locks, `runtime/`, `sandboxes/`, and (by default)
  `control-seal.key`.
- `restore --input <path.zip> --data-dir <target>`: refuses non-empty targets,
  stream-verifies every entry size and BLAKE3 digest against `manifest.json`
  with zero target writes in Pass 1, and streams verified entries to disk in
  Pass 2.
- `prune [--dry-run] [--older-than-days <N>]`: reclaims expired or retired
  checkpoints, offline `runtime/auxiliary` and `runtime/acp-probe` leftovers,
  aged log files, and SQLite WAL tails without touching active `sandboxes/`.
- `migrate-layout --data-dir <dir>`: offline, lock-fenced Layout v1 to Layout v2
  migration with pre-flight integrity checks and WAL checkpointing.
- `export --output <path.zip> [--include-seal-key] [--include-checkpoints] [--online] [--json]`:
  acquires the exclusive instance lock by default for local SQLite sources (with
  explicit `--online` opt-in) and streams a backend-neutral logical snapshot
  (`export-manifest.json`, typed JSONL tables per domain, `FsSkillStore` /
  `PgSkillStore` aggregates, optional external `ObjectFileStore` blobs, and
  optional checkpoints) directly into a crash-safe atomic ZIP archive with
  constant memory, excluding `admin-token`, `sandboxes/`, and migration ledgers.
- `import --input <path.zip> (--data-dir <dir> | --database-url-file <path> | --config <path>) [--dry-run] [--json]`:
  stream-verifies all BLAKE3 digests in Pass 1 and imports in Pass 2 through
  bounded row streams (constant memory) into either pre-migrated empty
  PostgreSQL database(s) (+ optional `ObjectFileStore`, zero DDL, exact
  `information_schema` type conversion, FK topological ordering, sequence
  advancement, and `FsSkillStore -> skill_store_aggregate` transfer inside
  atomic transactions) or an empty local Layout v2 SQLite target.

## FMECA (Failure Mode, Effects, and Criticality Analysis)

Every destructive or cross-backend data lifecycle operation enforces explicit
failure-mode guards with stable machine-readable error prefixes:

| ID | Failure mode | Effect if unmitigated | Criticality | Mitigation & enforcer |
|---|---|---|---|---|
| **FM1** | Running `prune`, `migrate-layout`, `archive`, or local `export` while an Awaken server holds `.awaken-instance.lock` | Concurrent SQLite write corruption, deletion of active runtime files, or cross-DB skew across the 6 SQLite domain databases | Critical | Acquire exclusive OS file lock (`FileLockedInstanceAuthority`); fail closed with `instance_lock_held:`. `archive` and local `export` allow explicit opt-in `--online` for per-database `VACUUM INTO` snapshots with an explicit warning (tested by `fm1_active_instance_lock_refuses_prune_and_migrate_layout` and `fm1_export_refuses_running_instance_by_default_and_allows_explicit_online`). |
| **FM2** | Crash or corrupt V1 DB midway through `migrate-layout` | Half-moved directory neither valid V1 nor valid V2 (`ambiguous` startup refusal) | Critical | Stage all consolidated V2 DBs, standalone copies, and `skills/` inside `.v2-migrate-staging-<pid>/` with full `PRAGMA integrity_check` before moving anything; atomically commit `layout.toml` via temp+`sync_all`+rename before deleting V1 files (tested by `fm2_corrupt_v1_source_leaves_v1_directory_completely_untouched`). |
| **FM3** | Importing into `ResourceStoreBackend::PostgresObject` (PG metadata + S3/GCS `ObjectFileStore`) without uploading blobs | `file_store_file` rows point at missing objects, causing 404 on every File read | Critical | Detect `PostgresObject` and stream `file_store_blob` / `object_blobs` bytes through `FileStore::put` (BLAKE3 verified) BEFORE committing PG metadata; reverse export reads `ObjectFileStore` into `object_blobs` (tested by `fm3_object_file_store_*` and `live_postgres_bidirectional_transfer_with_object_file_store_and_fm5_fm7_guards`). |
| **FM4** | Migrating sealed credentials without pairing `control-seal.key` | Ciphertext rows import cleanly but fail AEAD decryption at runtime | High | Record non-secret `seal_key_fingerprint` (first 16 hex chars of SHA-256) and `has_sealed_credentials` in `export-manifest.json`; emit explicit warning when sealed credentials are transferred without key material (tested by `multi_domain_sqlite_export_and_import_preserves_catalog_aead_secrets_memory_files_skills_and_checkpoints`). |
| **FM5** | Exporting workspace A and importing into a PostgreSQL target bound to workspace B | Target refuses startup with `platform_workspace_mismatch` after import | High | Verify `awaken_installation_binding.platform_workspace_id` matches `export-manifest.json` before writing any row; fail closed with `workspace_identity_mismatch:` (tested by `fm5_verify_pg_workspace_binding_fails_closed_on_mismatch`). |
| **FM6** | Tampered zip archive, zip-slip `../` path, or malformed JSONL row | Silent data corruption or arbitrary file write outside target dir | High | Verify all manifest paths (`archive_unsafe_path:`) and SHA-256 digests (`export_digest_mismatch:`) across every table, skill, blob, checkpoint, and seal key before creating target files (tested by `fm6_*`). |
| **FM7** | Mid-import SQL constraint, type conversion, or non-empty target failure | Partially populated target database | High | Pre-flight empty-table check (`target_not_empty:`), full row type validation (`type_conversion_failed:`), FK topological ordering, `SET CONSTRAINTS ALL DEFERRED`, sequence advancement, and atomic single-transaction commit/rollback per database. |
| **FM8** | Crash during `FsCheckpointStore::put` or corrupted `.meta.json` / payload | Unusable checkpoint or silent stale read | Medium | Atomic temp+`sync_all`+rename writes, `sweep_stale_temps()` reclamation of `.tmp.*` leftovers, and fail-closed BLAKE3 verification on read (tested by `fm8_corrupt_sidecar_missing_payload_and_stale_tmp_are_handled_safely`). |
| **FM9** | New persistence table added without transfer classification or FM4 credential registration, or multi-GB archive causing OOM | Silent export/import schema drift, missed AEAD seal-key warning, or process OOM during migration | High | `p1_exhaustive_schema_classification_contract_covers_all_canonical_tables` (and live PG `information_schema.tables` assertion) fails CI if any canonical table is unclassified, domain-mismatched, or missing FM4 credential marking; `ExportArchiveWriter` + two-pass streaming `VerifiedExportArchive` bound export/import RAM to a 64 KiB I/O buffer / 64-row channel (tested by `p2_streaming_export_and_import_handles_large_batches_and_multi_megabyte_payloads`). |

## Consequences

- Local All-in-One installations gain hot-consistent backups, single-host
  `checkpoint_and_release` without S3, automatic crash-leftover cleanup for
  ephemeral auxiliary directories, and an explicit path from fourteen flat
  SQLite files to six contention-isolated domain databases.
- Open `awaken` remains strictly substrate-agnostic: `LocalDataLayout` aligns
  bounded-context boundaries and checkpoint key shapes with hosted S3/PostgreSQL
  deployments without importing closed object-engine sharding or reverse-index
  internals.
- Layout v1 remains supported indefinitely for existing installations until an
  operator explicitly runs `awaken data migrate-layout` or selects
  `data_layout = "v2"`.
