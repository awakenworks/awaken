# Observability, Eval, And Dataset Boundary

This document separates diagnostics, analytics, datasets, eval, and experiments
from runtime truth. These systems are important consumers of runtime facts, but
they must not become alternate commit paths.

## Data Classes

| Data class | Owner | Source | Runtime authority |
|---|---|---|---|
| trace span | observability adapter | runtime events, provider/tool timing, diagnostics | none; diagnostic only |
| metric | analytics sink | committed facts or live counters | none; aggregate only |
| dataset row | dataset builder | committed messages/events/facts plus redaction | none; training/eval input only |
| eval run | eval harness | runtime ports with controlled config/provider adapters | same as normal runtime execution |
| judge result | eval system | committed output and judge adapter | projection; not runtime truth |
| experiment route | config/product policy | pre-activation routing decision | selected config input only |

Runtime facts and commits are the source. Observability and eval outputs may
explain, score, or compare runs, but they do not rewrite run truth.

## Trace Rules

1. Trace ids may cross boundaries as correlation metadata.
2. Trace spans are not commit records.
3. A missing trace must not change runtime behavior.
4. Secret, credential, and raw resource payload redaction happens before analytics
   export.
5. Public protocol ids are adapter projections; traces may reference them only as
   correlation tags.

The existing JSON-lines trace exporter uses the OpenTelemetry batch processor
with at most 512 queued spans and batches of 128. File I/O runs on that SDK's
export thread, never synchronously when a request span ends. Overflow or export
failure loses diagnostic evidence only; it never changes admission or recovery.
The sink keeps the configured file and one `.1` rollover, each bounded to 8 MiB.
Rotation preserves whole JSON lines. A single oversized record is rejected;
oversized files retained by an older exporter are truncated before new writes.
Tests own the capacity decision table and drive the real SDK/exporter path.
Long-term trace retention belongs in the configured OTLP collector.

The Session application's existing repository commit boundary can emit an
opt-in, structure-only `awaken::sandbox_observation` diagnostic after an applied
root CAS. The observation carries the committed revision, logical execution,
Environment phase, existing idle/operation clock edges and frozen environment
and declared-package fingerprints. Replayed, rejected and failed commits emit
no new applied observation. This is a lossy diagnostic projection, not a new
lifecycle event, timer ledger, billing fact or public Managed DTO. Session ids
are correlation fields in diagnostics only. Raw bindings, package names,
prompts, metadata, filesystem paths and credentials are excluded. Capacity
collectors join these observations to infrastructure counters by the existing
Sandbox scope annotation and exact Pod UID; missing evidence stays unknown.

### Console inspection projection

The Console's Session workbench consumes the existing Managed Session, Thread,
event, resource and usage contracts. Chat, Activity and Artifacts are views of
that work; configuration, inputs, integrations and usage open on demand. The
existing Drawer and event inspector provide details without another execution
model. The same activity renderer serves parent and selected child history.

The existing SessionLog owns committed-event reconciliation, stream overlap,
command identity and admission. A history read follows every opaque cursor
before publishing its complete ascending observation. Failed or cyclic
continuation never becomes a successful prefix; retry repeats the read, not
the work. Cancellation and query keys retain the original scoped resource.
The existing cache health coordinate remains unread until a full observation;
a live frame cannot certify a missing prefix or clear an immutable conflict.
Visual disclosure of older activity bounds DOM size without truncating that
complete projection; an inspected old event stays reachable after closing its
inspector. Switching views retains the mounted conversation and unsent input.
The existing global Assistant has one entry in the top chrome, outside task
controls. It retains the same non-modal conversation and route-context owner.

Model requests group by exact start/end identity. Their public `processed_at`
values observe Thread commits, not provider start/end clocks; even a paired
request has unknown latency unless the owning contract records it explicitly.
Tool timing is the recorded call-to-result interval from the existing exact
pairing, including commit and approval waits, not isolated tool execution time.
Inter-event commit gaps remain separately labeled. Equal tool names from different
tool families or MCP servers do not share statistics. Missing timing or usage stays unknown; recorded zero stays
zero. Session cost remains the Session-owned figure, never a guessed sum of
child figures. Idle and terminated are lifecycle facts, not business verdicts.

URL selection keeps the Session, optional Thread and Event coordinates. Existing
Trace and collaboration links resolve into the same Activity view. An absent
child is not replaced by another thread, and inspection cannot invent retry or
delegation commands. Stop and approval continue through their existing owners.
Editing the current Agent draft does not rewrite this execution's frozen version.
The projection and browser decision tables cover paging, read recovery, selection,
scope, retained input and missing evidence; they are not provider or deployment
acceptance evidence.

## Eval Rules

Session renewal diagnostics reuse the existing observability SDK, HTTP root
span and W3C propagation. The Worker control client must propagate its current
trace without exporting request bodies or authorization headers. The existing
deadline decorator reports admission-queue versus admitted-request expiry,
using the same absolute monotonic budget and semaphore; diagnostics cannot
extend a lease, change retry classification or release a physical attempt.
The server's existing renewal handler owns authentication, Worker/Session
ownership checks and the Session root CAS. Stage spans belong at those existing
call boundaries, not in another renewal service. Session/Worker ids are trace
correlation fields, never unbounded metric labels. Missing traces preserve the
same result and authority behavior. A historical total-deadline error alone
cannot identify the failing server or database stage.

Eval execution uses the same runtime ports as production execution:

```text
eval scenario
  -> configured provider/tool adapters
  -> RunActivation
  -> runtime execution and commit
  -> committed facts/events
  -> dataset/eval projection
  -> judge or report
```

Mock providers, judge models, and experiment routers are adapters. They do not
create special runtime semantics.

## Dataset Rules

Dataset capture must name:

- source committed facts/events/messages;
- redaction policy;
- schema version;
- lineage to run/thread/config version;
- whether tool inputs/results are included;
- whether public protocol projection fields are included.

If a dataset row cannot be traced to committed runtime facts or an explicit
projection source, it is not admissible as a runtime-derived dataset.

### Recording trajectories and UI replay

Recording archives are fixture datasets derived from the existing authorized
Session/Run/Files projections. The original recording harness owns collection,
source/asset hashes and publication classification. SessionLog and the shared
Managed Session projection remain the only browser event reconciliation and
rendering path. A replay transport is a recording/test adapter, with no product
command, authentication, execution or recovery authority.

| Concern | Existing owner | Recording change |
|---|---|---|
| committed messages, tools and Run facts | Runtime and Session repositories | retain their original identities and lineage |
| full model-content policy and redaction | CapturePolicy/CaptureDecision and its sink | reuse unchanged; an archive cannot widen capture |
| visible HTTP/SSE observations | recording harness | retain permitted response bodies, actual chunks and relative timing in a private versioned trajectory |
| current UI rendering | SessionLog and Managed projection | feed original protocol frames through the same transport seam |
| film acceptance | original catalog, recorder and publisher | distinguish live operation from historical UI replay |

Collection records its API contract fingerprint, original product/recording
revision, source story, Session/Run coordinates and completeness. Authorization
headers, cookies, credential forms and secret-bearing responses are excluded.
Archives stay outside public media. Diagnostic text-length samples alone are
not a full streaming transcript. Original upstream model requests are included
only when the existing content-capture decision and sink actually retained them;
missing material remains missing and is never reconstructed as exact evidence.

The sequence is: real operation commits facts and emits its normal public
stream -> the recorder observes permitted projections -> the archive is sealed
-> a compatible current UI consumes historical responses and frames -> the same
media and manual-review owners qualify a visibly labelled replay. The replay
adapter admits only the recorded read observations and explicitly matched local
playback ingress. Unknown requests, incompatible contracts, incomplete data or
attempted external effects stop playback; they never fall through to a live
model, email, repository or other business system. It does not implement a second
business state machine or synthesize new Runtime commits.

UI-only layout and style work may reuse a compatible archive. Prompt, model,
tool, permission, protocol or business behavior changes need a fresh real run.
A replay proves historical-content rendering, not current model quality,
credential validity, external-operation success or production recovery.

## First Vertical Slice

1. Run one scenario through normal runtime ports.
2. Commit messages, events, and final run facts.
3. Export one trace and one dataset row from committed data.
4. Score the row with a judge adapter.
5. Prove deleting trace data does not change replayed runtime truth.

## Guardrails

G1, G10, G13, G23, G25, and G26 in [INVARIANTS](../INVARIANTS.md).
