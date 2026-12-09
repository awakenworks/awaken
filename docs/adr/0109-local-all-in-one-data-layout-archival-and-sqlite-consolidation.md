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
- `archive --output <path.zip> [--include-checkpoints] [--include-seal-key]`:
  takes hot-consistent SQLite snapshots via `VACUUM INTO`, bundles `skills/` and
  optional checkpoints with a SHA-256 `manifest.json`, and excludes
  `admin-token`, locks, `runtime/`, `sandboxes/`, and (by default)
  `control-seal.key`.
- `restore --input <path.zip> --data-dir <target>`: refuses non-empty targets,
  verifies every entry digest against `manifest.json`, and restores atomically.
- `prune [--dry-run] [--older-than-days <N>]`: reclaims expired or retired
  checkpoints, offline `runtime/auxiliary` and `runtime/acp-probe` leftovers,
  aged log files, and SQLite WAL tails without touching active `sandboxes/`.
- `migrate-layout --data-dir <dir>`: offline, lock-fenced Layout v1 to Layout v2
  migration with pre-flight integrity checks and WAL checkpointing.
- `export --output <path.zip> [--include-seal-key] [--json]`: creates a
  backend-neutral logical snapshot (`export-manifest.json`, typed JSONL tables
  per domain, and `FsSkillStore` aggregates) via read-only `VACUUM INTO`
  snapshots with SHA-256 digests, excluding `admin-token`, `sandboxes/`, and
  migration ledgers.
- `import --input <path.zip> (--data-dir <dir> | --database-url-file <path> | --config <path>) [--dry-run] [--json]`:
  verifies all SHA-256 digests and imports the portable logical snapshot into
  either pre-migrated empty PostgreSQL database(s) (zero DDL, exact
  `information_schema` type conversion, FK topological ordering, sequence
  advancement, and `FsSkillStore -> skill_store_aggregate` transfer inside
  atomic transactions) or an empty local Layout v2 SQLite target.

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
