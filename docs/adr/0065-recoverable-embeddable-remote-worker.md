# ADR-0065: Recoverable Embeddable Remote Worker

- Status: Accepted
- Date: 2026-07-23
- Current execution decision: [ADR-0075](0075-unified-managed-session-worker-execution.md)
- Amended by: ADR-0092 (a Kubernetes Worker's `max_concurrent` must be
  configured explicitly, never derived from its CPU count; a sandbox Kubernetes cannot
  place returns the claim as `CapacityUnavailable` without consuming its retry budget)

## Context

Remote execution must remain recoverable and embeddable without moving Control
truth into a Worker or creating a product-specific execution stack. ADR-0075
later narrowed the Session portion of this decision to frozen-truth-only Worker
realization.

## Decision

Awaken exposes one recoverable Worker runtime. Control owns registered Worker
identity, durable dispatch, exact claim/epoch authority, committed recovery
truth, idempotent commits, and completion. A Worker owns only its leased attempt
and local physical effects.

The runtime supports Native, ACP, and A2A attempts through one
`RunAttemptExecutor` registry. An embedding application may decorate that
neutral attempt boundary to adapt product envelopes and results. It cannot
replace Worker registration, dispatch, recovery, commit, Session realization,
or backend selection.

The validated registration manifest also owns the process execution capacity.
`WorkerNode` passes its positive `max_concurrent` with the existing dispatch
transport into the Host pool. A CPU quota bounds CPU consumption; it must not
silently replace an explicitly configured concurrency for I/O-bound Session
preparation. Unregistered local Hosts retain their CPU-derived default, and
Coordinator-only Hosts still create no execution pool. Registry placement and
the existing fixed-size pool enforce their original boundaries; this projection
adds no queue, scheduler, lease, or second capacity configuration.

Standalone bootstrap, embedded CLI Workers, examples and Scenario Host select
standard Session Resource support through
`WorkerNodeBuilder::with_remote_session_resource_support`. Registration then
supplies the exact Worker upstream identity to the existing HTTP Memory adapter
and Copy mounter; WorkerNode owns the other per-kind Resource clients. The CLI's
duplicate `registered_memory_mounter_factory` export is removed: callers migrate
to that builder method. The generic registration-bound factory injection remains
available for genuinely custom adapters, not as a standard parallel composition.
No registry, Memory store, lifecycle or timing protocol changes in this migration.

Container embeddings select deployment security and a provider decorator through
`WorkerNodeBuilder::prepare_session_environment_from_deployment_with_policy`.
The original preparation method delegates to that same implementation with the
default policy. The builder selects the single Kubernetes Create client before
provider construction and binds it to the registration receipt before Ready;
caller-supplied Create transports are rejected. Product decorators retain the
returned capacity, mounts and cache owner rather than constructing another
provider or registration lifecycle.

```text
Control                                      Worker
  register/heartbeat <-------------------------+
  enqueue -> claim ----------------------------> verify exact epoch
  committed recovery view --------------------> execute selected backend
  claimed idempotent commit <------------------ result/state
  settle + completion tombstone <-------------- terminal attempt
```

The following invariants remain authoritative:

- execution is at least once; committed logical operations are idempotent;
- a stale owner, epoch, or expired lease cannot perform effects or commit;
- Worker recovery reads committed truth and never reconstructs it from a
  process-local cache;
- a completion tombstone prevents Run resurrection;
- storage adapters implement the same logical coordinator protocol;
- Worker code has no direct access to Control persistence.

## 2026-08-31 amendment: registry proof and Run leases stay independent

### 2026-09-07 clarification: environment evidence is not heartbeat I/O

`WorkerSupervisor` runs registry renewal and sandbox evidence monitoring as two
single-flight futures under one incarnation supervisor. Neither future waits for
the other's remote request. Either terminal proof loss cancels the other future
and enters the existing irreversible local drain; no second registry, admission
state machine or recovery worker is introduced.

Initial sandbox evidence is mandatory before Ready and is bounded by the
registration-derived request budget. Its local validity window uses the same
conservative `AuthorityLeaseTiming` policy, frozen from the initial applied
heartbeat, independently of subsequent registry renewals. Evidence success is
anchored at probe request start, not response time. A probe timeout leaves that
deadline unchanged and retries only before expiry. Explicit provider errors
remain fail-closed: `SandboxError` currently does not distinguish transport
failure from a violated NetworkPolicy, so errors must not be guessed transient
from their message text. Actual evidence expiry still stops execution even if
registry renewal succeeds. This is bounded tolerance, not indefinite reuse of
cached security evidence.

The decision tables live beside Worker lifecycle and paused-time tests.
`WorkerAuthorityEvidence.tla` checks independence, absorbing expiry, and eventual
closure without successful probes under fair time advancement. The separate
`WorkerDrain.tla` remains the owner of local-fence-before-registry-drain ordering.
Neither model proves absence of OS scheduling pauses or instantaneous physical
cancellation of an external model request.

### Registry renewal protocol

Control returns the positive Worker-registry TTL in registration and every
applied heartbeat receipt. The Worker derives its cadence, request bound, retry
delay, and conservative proof deadline from that value. It does not duplicate a
deployment constant or treat one uncertain HTTP response as authoritative loss.

```text
applied heartbeat
  -> refresh local proof deadline
  -> keep claim admission open

transport error or timeout while prior proof remains
  -> suspend only new Pool claims
  -> retain in-flight Run execution and each exact RunClaim renewal
  -> retry with the next heartbeat sequence
  -> Applied resumes admission
  -> explicit registry rejection or proof expiry drains and cancels
```

The Pool has one admission state machine: `Open -> Suspended -> Open` is the
reversible uncertainty path, while either live state may enter the absorbing
`Draining` state. Suspension never cancels an in-flight Runtime token. Drain
does, after the existing bounded cleanup. Every Run continues to use the one
epoch-bearing `renew_lease` authority from ADR-0024; the removed owner-wide
renewal route is not a compatibility path.

Static ownership remains separated: `WorkerDirectory` owns the durable registry
lease, `DispatchQueue` owns exact Run leases, `DispatchPool` owns only local
claim admission, and `ThreadCommit` remains execution truth. Metrics expose
heartbeat outcome/duration, scheduling lag, proof time remaining, and bounded
loss cause without Worker, Run, prompt, or tenant labels.

Registry proof or Run-lease loss cancels the old Runtime token, but cancellation
is not physical quiescence until the owned executor Future returns. The signed
Worker transport begins and finishes the exact Dispatch attempt slot defined by
ADR-0024. A replacement Worker may acquire the new Run claim while it waits, but
cannot enter model, tool, or Sandbox execution through that Dispatch. If the
prior process vanished without an ACK, process/Pod termination proves only its
process-bound tool or Sandbox work stopped. An opaque remote model request also
requires an authoritative provider cancellation or terminal receipt when it can
continue external effects independently; registry TTL alone is insufficient.
Native response-only inference uses the same evidence rule from ADR-0024:
discarding a response prevents proposed tools from executing, but does not prove
provider computation or billing stopped. Cancellation retains the physical veto
even after the local executor returns; it does not permit an exact ACK. Hard
process loss likewise leaves the physical slot occupied unless the exact Run
committed a supported closed execution-surface marker before effects and every
participant allowed by that surface has durable terminal evidence.

All five Native phase-hook points also use the same `AttemptQuiescence`
return observer as model/tool invocation. Fresh, batch-recovered and resumed
`AfterTool` reuse their existing reaction collector with the same attempt context; a completed
tool cannot stand in for an unreturned hook. The five-point return/drop/unwind
matrix reproduced the missing veto before this wiring change. The existing
tool-dispatch cancellation branch already retained uncertainty and remains
unchanged. These are local observer tests, not independent termination receipts:
normal Hook return cannot prove a detached child or remote operation stopped,
and process loss still needs complete durable participant enrollment. The
existing SessionRunStopEvidence composition includes a distinct Hook participant
and rejects a complete assertion that omits its outstanding receipt.

Targeted crash recovery closes Registry authority through
`WorkerDirectory::expire_incarnation(identity, now_ms)`, not a read followed by
unconditional deregistration. The existing registry transaction checks the exact
incarnation and the current deadline using the same half-open lifetime as
heartbeat and replacement. A renewed live Worker is unchanged; an expired exact
Worker becomes Dead. Exact closed records acknowledge retries without mutation,
and a replacement cannot be affected by the predecessor's late request. The
unused broad expiry scan is removed rather than retained as another path.
Memory, SQLite and PostgreSQL reuse their existing mutation boundary and one
contract decision kernel; no schema, extra epoch, timer or recovery queue is
added. Kani covers the complete scalar decision, Loom races renewal/expiry/
replacement, and shared adapter traces include independent database connections.
This closes execution authority only: provider stop, remote-participant evidence
and Dispatch retirement still require their separate checks and composition.

Aborting or dropping the outer executor Future is not an ACK. The physical slot
remains occupied until the Future explicitly returns, and uncertain external
tool cancellation vetoes the ACK even after local return. No timeout or destructor
fabricates that terminal fact.

ACP retains the current `AgentSession` (process handle and duplex channel) in
its original executor scope after a bounded cleanup failure. The Step outcome
may commit once, but no next Step or queued steer is consumed while cleanup is
pending. That same scope retries the existing bounded Supervisor cleanup and
drains trailing output until the exact handle observes exit; only then can the
outer executor return and the existing Dispatch owner consider an ACK. An
agent-originated `Cancelled` or `TimedOut` frame is not a process exit receipt.
Dropping the scope before observation adds the monotonic quiescence veto;
recovering this process never clears an independent child or remote-effect veto.
This is live-owner recovery, not a detached cleanup service or a durable recovery
queue. A historical slot with no frozen execution binding and no surviving
observer remains unknown: current container inspection cannot reconstruct its
original whole-attempt evidence, and neither SQL edits nor late binding backfill
may release it. Cross-physical-host process loss, partition and reboot acceptance
requires dedicated hosts and provider evidence; local duplex, process or
container tests do not satisfy that qualification.

On graceful Worker shutdown, local admission closes before the configured drain.
If that budget expires (including a configured zero), the existing authority-loss
cleanup cancels the resident attempt through its installed claim and Runtime
signal, observes a bounded return window, then revokes only local Session
projections. The existing root authority closes synchronously before async
cleanup, and the originally selected closed revocation cohort is retained through
finalization. It must not call the Coordinator-only global queue operations:
Worker transport cannot list/requeue/cancel those rows, and local shutdown must
not become a new durable user cancellation authority. AllInOne must continue polling both HTTP surfaces
throughout that cleanup: keeping an unpolled listener bound cannot serve the
Worker's cancellation or exact return receipts. One shared shutdown composition
owns this dependency for signal, Worker completion and process-task failure.
Opaque work without return remains fenced after cleanup expires. Prompt SIGINT
and hard SIGKILL do not gain a physical completion guarantee from this policy.

A committed A2A `Accepted` operation supplies a narrower continuation proof.
When its complete Run-scoped `TaskReference` matches the immutable remote
endpoint, the A2A leaf classifies recovered execution as continuation-only: it
reattaches with `tasks/get` and cannot submit `message:send` again. The Worker
then asks the one Dispatch aggregate to atomically hand its physical slot from
the predecessor to the exact current claim. A `Prepared` operation has only the
pre-send identity and no accepted task; it therefore cannot hand off, resend, or
use an older predecessor task as completion evidence. Every other executor and
every incomplete/mismatched operation keeps the fail-closed quiescence rule.
Control still owns the slot, claim, and transaction; the Worker contributes only
the executor-specific proof.

When a crashed attempt still occupies its slot, ordinary Session resume
cannot begin credential preparation. The existing authenticated resume command
can instead observe eligibility for remote reattachment on that exact claim
and Work receipt. The Session publication query compares the pinned Agent
identity and selected remote candidate, and admits only a root with an
unmaterialized Environment, no Resources to materialize and no MCP attachments.
This observation grants no realization. The claiming Worker uses the shared
commit boundary to recover its exact Running attempt and still requires the
A2A adapter's committed `Accepted` proof before the existing slot handoff.
Reattachment cannot fall through to a fresh remote send, and consumes no
unrelated pending input. Ordinary Session and credential preparation still
require an empty slot.

Reattachment only reads the accepted task. A cancellation may send a new
remote command, so its predecessor slot must first be empty even when the
stored task reference is exact. An occupied uncertain predecessor retains
the slot and the cancellation records Indeterminate. Cancellation of an
already-quiesced Awaiting task still addresses its exact committed identity.

## 2026-08-12 amendment

The former late Worker-authored Session-input design is superseded. Managed
Agents already supplies custom/local Worker placement through the Environment
WorkQueue. ADR-0075 therefore makes the complete Session command a pre-creation
input and limits Worker Control to realization of frozen truth.

This ADR no longer owns Session authoring or placement. Its remaining scope is
Worker lifecycle, Run attempt fencing, recovery, execution, commit, and
embedding through the attempt decorator.

## Static ownership

### Pod-bound transport adapter (2026-09-09)

The optional `awaken-worker-transport-security/kubernetes` adapter implements the
existing request authenticator and authorizer ports. It is not a new Worker
registry, execution lease, or recovery controller. Standalone and embedded CLI
credential assembly now lower through `WorkerBootstrap::upstream`; transport
parsing and the finite remote-security selector remain transport-owned.
The existing shared outbound-HTTP adapter owns one process-level rustls
provider selection used before constructing Worker upstream, callback, and
Kubernetes clients; feature unification cannot create a competing implicit
selector. That selection, the ambient-proxy decision, and the request deadline
are now carried by the adapter's client types rather than repeated at each call
site: `InternalHttpClient` is the private control-plane channel that never
inherits `HTTP(S)_PROXY`, `ExternalHttpClient` reaches third parties and honours
a configured proxy except toward loopback, and `rustls_client_builder` takes a
`TransportDeadline` so an unbounded client cannot be expressed. A crate outside
the registered transport authorities may not declare `reqwest`/`rustls` or name
a bare client constructor: `deny.toml` `[bans]` admits each direct dependency
only from its listed wrappers, and `check_crate_boundaries.py` refuses a bare
constructor outside `TRANSPORT_CONSTRUCTION_EXEMPTIONS`.

Registered CA/mTLS, multipart and streaming adapters reuse the same private
channel builder from `awaken-outbound-http`; its blocking counterpart is an
explicit optional feature. Native owns provider selection, refusal of ambient
proxies and redirects, and bounded deadlines. A composing product adds only
its trust roots, identity, HTTPS requirement and wire payload. Blocking-client
construction/destruction remains with the composing plain-thread owner.
These builders and `InternalHttpClient` share one policy implementation rather
than synchronizing independent product factories.

Static boundary: a canonical `k8s:namespace:pod-name:pod-uid` Worker ID is only a
lookup coordinate. TokenReview against one configured API-server client,
ServiceAccount, namespace and explicit audience authenticates that coordinate.
The Registry remains authoritative for the registered incarnation/generation;
Dispatch remains authoritative for physical occupancy and its exact binding.
Tokens must be isolated from untrusted Sandbox workloads. The Pod token is not
a stop receipt, and neither its claims nor the caller's headers prove process
confinement or termination.

For Pod transport, the authenticated immutable UID also fixes the registration
incarnation. The process's proposed random nonce is not a second identity:
registration retries with different nonces lower to that same UID and the
existing Registry transaction returns the unchanged record, even after expiry
or closure. Registered requests and provider bindings require that incarnation;
the Registry continues to allocate and validate its own generation. Signed and
mTLS process transports keep their existing random-incarnation replacement.
This distinction prevents registration from reopening the same physical Pod
between exact Registry expiry and an independent Pod stop request. Historical
Pod records with another incarnation reject without mutation; deployment must
create a new Pod UID rather than upgrade the old physical domain in place.
The selected authenticator is exclusive for this domain; mixing alternative
registration authorities for the same Worker id is not a supported deployment.
The HTTP tests cross concurrent nonces, expired/closed retries, name reuse,
manifest drift and historical identities using the production client and
Memory/SQLite/PostgreSQL Registry adapters. The existing provider observation
model also rejects a nonce different from the authenticated Pod; this is not a
proof of full Dispatch recovery or remote termination.

Dynamic boundary: each request rereads the rotating projected token and obtains
a fresh TokenReview. Missing/duplicate headers, mismatched Pod UID or Worker
identity, revoked tokens, API errors and bounded review timeouts fail closed;
there is no cached-success or unsigned fallback. Only POST registration can use
an identity without the allocated incarnation. Production constructors require
HTTPS, reject redirects, and reject a configured CA bundle containing no valid
certificates. Local embedding remains an explicitly selected posture.

Production startup co-selects authentication, the execution-binding source and
independent stop source through one private transport assembly and trusted client.
The read-only `PodProcessObserver` is independent of Sandbox resource startup;
Coordinator observation cannot provision a Sandbox NetworkPolicy. Its Pod read
rechecks the authenticated UID so a same-name replacement between TokenReview
and binding cannot acquire the old Worker's authority. The existing handler
still performs Registry/claim checks before lookup and fresh checks before the
atomic Dispatch admission; no database lock spans Kubernetes IO.

New Pod admissions also require the deployment's process-evidence finalizer;
the frozen binding must retain that fact before effects. A historical unretained
binding cannot gain stop capability by observing a later finalizer.

The same provider also accepts a Deployment Pod whose `Always` restart policy
is frozen before effects, provided the evidence finalizer is already present.
ADR-0078's 2026-10-31 amendment refines the rule below: an incarnation is one
container instance, observed by exact container ID in `state` or `lastState`,
and a restarted container registers as a new incarnation of the same Worker. This does not treat a restartable Pod's natural exit as irreversible:
observation requires accepted deletion intent and exact runtime exit of the
entire frozen container set. A policy change, restart, replaced container or
lost status remains Unknown. Historical bindings without the new policy fact
retain their original `Never` interpretation; no binding or exit evidence is
backfilled. Conditional deletion, Registry exit persistence and Dispatch
retirement continue through the existing owners.

On `Blocked` admission, the same Coordinator application path checks the current
successor claim and reads the original physical slot. Only a different Worker
with a persisted binding can be considered. Exact `expire_incarnation` closes the
current Worker; a retry after replacement may continue only from that exact
historical incarnation in Quiesced/Dead state. The slot is reread before provider
IO. Live, absent or unbound subjects do not reach the stopper. Kubernetes validates the configured provider, immutable
Worker UID and frozen coordinate, then uses the existing conditional Pod stop.
Its credentials belong to Coordinator; the dead Worker's token is unnecessary.
Normal Worker admission retries drive this path, with bounded IO and no new
queue, timer, table or broad expiry scan. Concurrent/repeated requests target
only the same closed domain. A late local observation never clears a successor.

A `Blocked` physical admission never retains a Pool execution task while it
waits for that evidence. The Worker preserves the original physical slot,
durably defers only the replacement mutation claim behind the existing
`retry_not_before` field, and returns without entering Runtime. Cancellation
bypasses that deadline through the existing queue predicate. A later retry must
freshly claim and cross the same exact admission check; this prevents an
unprovable historical Run from consuming global model/tool/Sandbox concurrency
without weakening its no-replay fence or inventing a stop receipt.

Only a successfully closed local entry can park its Session Environment
Work. For an outbound A2A root, the exact committed Accepted task and frozen
remote-only Session publication prove the remaining uncertainty has no local
Environment effects. The original conditional Work release still compares the
observed occupied slot and current claim. Parking frees the Environment's Work
for another Session and retains the original physical attempt and Run outcome.

The Worker heartbeat's `in_flight` value crosses zero-to-one at that same
physical-admission boundary, immediately before Runtime can execute model, tool,
or Sandbox work. Queue claim, resolver work, Session-admission repair,
retry-exhaustion handling, and blocked predecessor observation keep their
existing control task and lease renewal but do not consume placement capacity.
The guard remains held through physical return/acknowledgement, so this is one
measurement of the existing execution boundary rather than a second scheduler.

The resulting `WorkerProcessStopStatus` is deliberately local-only and has no
Dispatch mutation capability. An Exited observation preserves the original
binding and provider evidence reference; blank references and cross-domain cached
receipts reject. The application commits one immutable, exact `WorkerProcessExit`
into the existing Registry incarnation history and verifies readback before it
asks the provider to release retained evidence. Store failure leaves the Pod
finalizer intact; release failure leaves Dispatch occupied; either retry reuses
the same receipt. A replacement or absent Pod cannot redirect finalizer removal.
Neither the closed command nor the observation is deserializable.
The same trusted `WorkerExecutionStopSource` has a separate, read-only
`observe_attempt_termination` method. Its default is Unknown, including for the
current Kubernetes adapter. The application constructs its private
`ClosedAttemptExecution` subject only after exact local exit, then rereads the
original slot. A complete assertion must bind the entire original
`PhysicalAttempt` (Run/owner/epoch and frozen provider/Worker binding), and its
evidence reference must be nonempty. This is an infrastructure trust boundary,
not a signature or an inference from the latest model/tool projection. The
provider must establish complete enrollment before effects and terminal/no-restart
facts for all participants, including SDK retries, hooks and independent work.
Legacy absence and incomplete coverage remain Unknown. Neither observation
subject nor complete assertion is deserializable from Worker/user JSON.

Only an exact complete assertion reaches the original `finish_attempt` transaction
and retired-epoch watermark. Provider IO holds no Dispatch transaction; an old
reply cannot clear a successor admitted during IO. The evidence query is read-only
because a concurrent durable handoff may already have transferred the remote
operation: this query cannot issue cancellation against a stale owner snapshot.
Remote stop remains the corresponding backend owner's protocol, not Coordinator
JSON or a new recovery queue. Response loss retries query the same frozen subject.
Local-only/Unknown observations retain occupancy; errors/deadlines fail closed.
Even successful retirement returns the original Blocked admission response so
the existing Worker retry must freshly authenticate and acquire its own slot.
Retirement neither grants the old Worker commit rights nor upgrades Runtime's
replay policy or journal evidence. Unknown model results and NeverReplay tools
still need their own supported recovery decisions.

The Kubernetes adapter now implements one deliberately closed Native profile:
`ModelOnlyV1`. A fresh Native Run with no model-visible tools, authored or
Session plugins, phase hooks, actions, guards, gates, constraints or dynamic
tools commits that Run-scoped marker through the existing ThreadCommit path
before the first model invocation. Recovery rejects a widened surface. After
independent exact Pod exit, the adapter reads the same committed Run view and
accepts complete termination only when the marker precedes every model record,
every recorded model operation is terminal or was not dispatched, commit
coordinates are aligned, and no ToolBatch exists. Empty model history is
meaningful only behind that pre-effect marker. Invalid, legacy, incomplete,
tool-bearing, plugin-bearing or unknown-model history remains Unknown.

This is production Native crash recovery for that closed model-only profile,
not a general provider cancellation protocol. It proves that no execution the
profile permits remains after the owning Pod exits; it does not prove remote
provider computation or billing stopped. Native with tools, Skills, Resources,
plugins or hooks, ACP, A2A and opaque remote operations retain their existing
evidence and handoff rules. The complete-assertion HTTP tests use the production
classifier or a trusted deterministic provider fixture, with Memory/SQLite/real
PostgreSQL Dispatch, response-loss deadlines, concurrent replies, successor
admission between replies, foreign receipts and invented Worker JSON.
The HTTP decision
matrix crosses Registry adapters and old-response races; production CLI tests
exercise the assembled stop source against a mock Kubernetes API. Neither is
the Native hard-crash k3d acceptance test.

Recorded model participants are now read from the existing ThreadCommit prefix
by ordinal and immutable binding, rather than only its latest-value projection.
The one read owner rejects rebinding, damaged/erased records and invalid commit
coordinates. It returns the latest observation of each recorded invocation;
duplicates do not create new identities and receipts beyond the selected prefix
cannot change it. Managed root/child cancellation diagnostics consume this same
inventory, so a later completed invocation cannot hide an older Unknown. Native
recovery now consumes the same fold before model, tool approval or delegation
effects, including logical cancel/stop and repeated tool interruption. Any
recorded Unknown retains the attempt veto; damaged history fails closed even if
the latest cell is valid. A late lower-ordinal receipt can resolve only its own
invocation and cannot rewind the allocator. Recovery reads one explicit committed
view; the validated Store flows through tool/delegation resume instead of being
rebuilt again from a potentially stale context reader. No second state log,
receipt table, or replay policy is added.

The production fold has a bounded two-record Kani harness covering subject
preservation, the all-records veto and maximum ordinal. Executable tests cover
1026 records, damage hidden by later writes, foreign Runs, delayed receipts,
Native/tool-batch resume with absent/current/stale context readers, and
warm/repeated/cold event projection. This is neither a
complete enrollment certificate nor a provider query: an empty inventory and
legacy unowned records cannot prove historical execution stopped. Dispatch
retirement is unchanged; Native replay admission is tightened to retain uncertainty
from every recorded invocation. The SessionRunStopEvidence composition still
owns the separate multi-Worker/epoch stop-and-retirement protocol: this read-path
change introduces no new distributed transition to model. These tests and the
bounded fold proof do not establish production enrollment or remote termination.

The gated CLI live test additionally composes the actual Kubernetes API's
Pod-bound TokenRequest/TokenReview, production Worker HTTP clients, and SQLite
Registry/Dispatch. Wrong audiences and copied tokens under another Pod UID
reject. Different process nonces retain the same authenticated incarnation.
After binding admission, the test stops its HTTP server, drops the store and
provider instances, removes the old token file, and reopens the same databases
with a newly assembled Coordinator adapter. The successor's ordinary blocked
admission closes the expired predecessor and requests its exact Pod stop.
Independent observation then returns the frozen local-process subject, while
Dispatch remains occupied because no remote-operation evidence was supplied.
This qualifies durable identity and independent stop composition. The separate
container live test injects actual CRI SIGKILL and checks partial-domain exit,
name reuse and stale deletion. The distributed k3d acceptance below owns the
real Native Runtime hard-crash and successor-settlement composition.

On 2026-09-09 both gated cases actually passed at `a62b3895b` on a disposable
rootful k3d 5.8.3 / k3s v1.31.5-k3s1 cluster: the container case executed
KPT1-KPT10 (including complete crash before stop), and the CLI case executed
L1-L5 above. Each Cargo invocation reported one passed test, not a skipped gate.
Qualification used the existing harness's capacity admission, absolute `8Gi`
eviction reserve, canonical Sandbox NetworkPolicy and offline image importer.
The fixture was `busybox:1.36`; no real model was called. Initial attempts
failed at disk admission and rootless cpuset bootstrap, and one targeted run
correctly rejected missing NetworkPolicy before the canonical setup was applied.
These results establish the two local identity/stop boundaries described above;
they do not by themselves establish the later closed-profile Native takeover.

On 2026-09-10 the full eleven-stage distributed k3d suite additionally passed
with a real Pod-bound Native Worker. It committed `ModelOnlyV1`, completed one
model request, then lost its finish acknowledgement and was hard-stopped through
CRI. A new Pod UID/incarnation recovered the same Run, the Session-boundary retry
invoked the single predecessor-stop application service, Kubernetes proved the
old retained Pod fully exited, the production classifier proved the committed
closed surface terminal, and the existing exact `finish_attempt` transition
retired only epoch 1. The successor settled the already committed result without
another provider request. The same run also passed PostgreSQL primary hard
failure/promotion and 48/48 concurrent public requests at concurrency 12. This
is executable local-k3d evidence, not a proof of Kubernetes control-plane,
container-runtime, database or remote-provider correctness.

Configuration is explicit and role-owned:

- A server-mode Coordinator compiled with `container-k8s` accepts the
  `[worker_kubernetes]` table with `namespace`, `service_account`, `audience`
  and `provider_id`. The authenticated Kubernetes client uses the deployment's
  kube configuration; the provider ID names that operator-controlled domain.
- A server-mode Worker uses `worker_kubernetes_identity_directory`, containing
  projected `namespace`, `name`, `uid` and the rotating `token`. Standalone and
  CLI Worker startup share the same resolver and HTTPS upstream constructor.
  Authored `worker_id`, if present, must exactly equal the projected coordinate;
  projection identity drift between resolution and upstream assembly rejects.
- Mixing Pod authentication with signing credentials or an injected Coordinator
  authenticator rejects. Missing build features, malformed policy and wrong-role
  configuration reject rather than silently selecting an unbound transport.

Kubernetes crash recovery is complete only for the closed `ModelOnlyV1` profile
and the non-restarting, retained, private-process Pod contract above. No
historical binding, tool/hook termination or opaque remote termination can be
inferred from successful caller authentication. Existing restartable or
privileged Worker Pod profiles do not meet that contract.

The attached tests own the cause/effect matrices for TokenReview, projection
rotation, transport posture and redirect/CA rejection. The existing Kani
transport selector covers 252 finite combinations, admitting exactly HTTPS with
signed or Pod-bound credential verification and exact identity. API-server
honesty, TLS internals, startup wiring and physical stop are outside that proof;
this stateless adapter does not add a parallel temporal recovery model.
The existing provider observation TLA+ model additionally separates TokenReview
from the subsequent Pod read, explores same-name replacement between them, and
checks that only matching identities can bind. Its finite model and semantic
mutants do not prove API-server honesty or Rust/Kubernetes refinement.

| Component | Owns | Must not own |
|---|---|---|
| Worker directory | Worker identity, incarnation, readiness, drain | Session desired state |
| Dispatch queue | Run attempt assignment and epoch | business outcome or Session placement |
| Recovery/commit services | committed attempt view and idempotent mutation | local executor handles |
| Worker runtime | local execution and non-authoritative cache | Control database or aggregate truth |
| Registered application | attempt envelope/result decoration | a second executor or realization path |

## Consequences

- A Run that awaited or lost its Worker can resume on another database-less
  Worker from committed truth.
- Response loss no longer turns a nonterminal commit retry into duplicate facts.
- SQLite keeps its simple single-writer cell. PostgreSQL can later remove the
  physical singleton without introducing direct Worker database writes.
- Embedding systems such as Flow supply only their attempt decorator; they do
  not own generic Session
  realization, registration, claim, lease, recovery, or settlement.
- Commit latency includes the Worker-to-Coordinator hop, and recovery adds a
  snapshot read after claim. Batching, deltas, and streaming may optimize those
  costs only after correctness is closed.
- A database transaction remains necessary but not sufficient: protocol-level
  identity, fencing, versioning, and consistent snapshot semantics are explicit.
- NATS, Kafka, and etcd may support wake, feed, or directory roles but do not
  replace the committed-truth store without a new adapter that satisfies the
  full coordinator and recovery contracts.

## Implementation Evidence

P0 and P1 are implemented by the public recovery projection, durable operation
receipts, injectable claimed-commit service, `WorkerNodeBuilder`, exact executor
registry inside the Session router, registered attempt-decorator factory,
frozen Session realization, neutral ownership verification, and the separated
lifecycle/dispatch feeds described in the detailed design.

The P2 active-active boundary is covered by a real PostgreSQL test that launches
two independent Coordinator processes over one schema and deliberately routes
registration-independent protocol calls across both. Coordinator A exits after
durably applying a claimed commit but before delivering its HTTP receipt;
Coordinator B returns the durable duplicate receipt, serves authoritative recovery,
and settles the same claim. The test asserts one receipt, one message, and one
completion tombstone and runs in `scripts/ci/pg_tests.sh`, which provisions an
ephemeral PostgreSQL instance so the case cannot silently self-skip.

## Rejected Alternatives

- **Workers write a shared SQLite/PostgreSQL database directly.** This bypasses
  the coordinator's claim fence and can leave another process's projection
  stale.
- **Use claim epoch as the commit idempotency key.** Reclaim changes the epoch
  for the same logical operation, so response-loss recovery could duplicate it.
- **Treat PostgreSQL transactions as the whole distributed protocol.** They do
  not define retry identity, external lease authority, or process-cache
  coherence.
- **Return an empty recovery view and interpret the claim as a fresh Run.** This
  loses Awaiting, historical context, delegation state, and cold-node recovery.
- **Put Flow envelopes and ACLs into Awaken.** Those are product semantics above
  the neutral Worker boundary.

## Amendment: Kubernetes drain and hard-crash evidence are distinct (2026-08-12)

Normal Kubernetes scale-in invokes the Worker's existing `/admin/drain` before
SIGTERM. The hook closes process-local claim admission. The Pod termination
grace must cover the configured in-flight drain, the bounded cancellation/return
observer used when that drain expires, and lifecycle publication/withdrawal;
covering only the first drain window can hard-kill the sole observer after it has
recorded an external operation as entered but before it records the return. The
hook is an HTTP lifecycle action rather than an in-image shell command, so a
distroless production image does not need curl, wget, or a shell.

A hard-crash conformance test must instead stop the exact CRI container process.
Deleting the Pod object first can withdraw networking while userspace briefly
retains its current claim, producing a real provider transport failure rather
than the intended crash-before-commit condition. The test observes an increased
container restart count, then requires lease expiry, a newly registered Worker
incarnation, recovery from committed truth, and one terminal response. This is a
test-injection distinction only; durable claim, commit, and settlement authority
remain unchanged.

Awaken remains embeddable without creating an application-specific Worker
protocol. The same Worker binary can execute locally or remotely, while
products keep their business aggregates and acceptance rules outside Awaken.

## Amendment: one registration-bound dependency assembly (2026-09-29)

The existing registration-time application factory is the single assembly
boundary for identity-bound dependencies. It receives the Coordinator-returned
`RegisteredWorkerContext` and constructs the attempt decorator, inference,
web-provider registry and checkpoint client from its exact upstream. The old
decorator-only constructor projects into this same factory; it does not run a
second initializer or maintain another identity cache.

Static dependencies and a registration factory are mutually exclusive sources
of one dependency value. A factory declares secret-free inference capabilities
and checkpoint presence for the existing manifest derivation; after registration,
the actual dependency output must match that declaration before Host creation or
Ready. Errors, unwind, missing dependencies or capability drift use the existing
bounded registration withdrawal. Backend selection, registry generations,
Dispatch claims and Session lifecycle remain unchanged.

## Amendment: closed-Worker evidence release fences late admission (2026-09-29)

Physical admission holds the existing Registry incarnation exclusion only across
its final authority check and Dispatch slot transaction, never across provider
I/O. Registry closure uses the same exclusion, so a request admitted before
closure is visible to the subsequent physical-slot check and a late request
cannot install a slot after it. The guard carries the exact snapshot and no new
state, lease or identity cache.

PostgreSQL passes the Registry's original advisory-lock transaction into the
paired Dispatch adapter, verifies their process-pool identity, and commits the
physical slot using that one connection. A single-connection process pool must
admit normally; two adapters cannot nest pool acquisition while holding an
incarnation lock. Different PostgreSQL pools fail closed. Memory and SQLite
retain their original exclusion through the narrow Dispatch completion task;
HTTP receipt loss cannot drop it ahead of a still-running SQLite transaction.
The [ADR-0087 same-database refinement](0087-sqlite-through-sqlx.md#guarded-admission-on-one-sqlite-database-2026-11-09)
passes the original SQLite Registry transaction into the one Dispatch slot core
when both stores observe the same database. Different files retain the original
two-transaction exclusion; unknown database relationships refuse. No Registry
history, slot rule or schema is copied or migrated.

Authenticated PostgreSQL Worker commits select the original Coordinator
`PostgresClaimedRunCommit` through one source-bound factory. The factory takes
the actual concrete Dispatch store and original commit writer, derives the
process pool only from Dispatch, and verifies that the commit writer shares
that same SQLx pool allocation. Equal URLs or connection options are not this
proof. External composition reuses this factory before erasing that same
Dispatch with its paired checkpoint; it cannot pass an unrelated pool or copy
the private writer. The original claim lock, Dispatch binding validation and
Thread history/version/receipt publication remain one PostgreSQL transaction.
Local files retain their original guarded commit path. Factory construction
adds no write, schema, service, receipt store or permission authority.

Guarded server admission is a required port on the existing
`ControlDispatchQueue` capability rung. Worker transport implements only the
ordinary claim-scoped `DispatchQueue` rung and cannot receive a Registry
transaction. Registry exclusion is a required `WorkerDirectory` port, not an
optional capability default. Adapter orchestration stays in run-ingress's
existing application; the contract contains only its seven-line port declaration
and neutral guard re-export. The contract-shape growth record covers those
necessary declarations instead of an orchestration body or a new facade crate.

Normal quiescence and failed startup may release the exact Worker Pod's evidence
finalizer only after the Registry incarnation is irreversibly closed and the
Dispatch authority proves that it owns no active physical slots. Unknown,
corrupt or occupied observations retain evidence. This metadata release creates
no process-exit receipt and grants no replay or physical retirement. Blocked
predecessors keep the existing independent stop, stored exit readback and
whole-attempt proof path. Both releases use the same Kubernetes finalizer CAS;
no Pod cleanup controller or second active-attempt inventory is added.

The Pod template does not install retention. After durable Worker registration,
the Coordinator retains the exact live UID before returning the Starting
receipt; physical binding still requires that retained metadata. A Pod that
never registers therefore cannot pin a rollout. A lost retention response or
failed dependency assembly leaves a discoverable Registry record. Withdrawal
and the original Dispatch maintenance loop retry the same closed-idle release,
including exact lease expiry, with bounded provider I/O. Retention creates no
historical process binding and never repairs a legacy occupied unbound slot.

WorkQueue ownership observation stays on its existing port and stored lease
owner. `has_owner_claims` is read-only and compares the complete
incarnation-qualified owner, across Environments and Work payloads. An expired
but unreleased claim still counts; querying neither reclaims nor releases it.
Storage failure is an error, never an empty observation. This narrow read is
not process-exit or physical-attempt evidence, and cannot retire another Worker
generation or authorize replay. The shared backend conformance suite owns the
decision cases; no second occupancy store or release-owned queue reader is added.
The PostgreSQL WorkQueue implementation now lives in its own source module,
but retains the same schema, migration scope, port and transaction owner. Its
new exact-owner read shares one statement with SQLite; the original backend
conformance suite still runs against both durable stores.

The same maintenance pass closes an exact expired Registry incarnation before
checking whether the selected provider owns its evidence. Provider ownership
limits retention/stop operations, not Registry lease semantics. An unsupported
historical identity can therefore lose stale Ready state without gaining an
exit receipt, binding or Dispatch retirement; its unknown physical attempt
remains occupied. A live lease remains unchanged and no provider operation is
issued for an unowned identity.

## Amendment: exact Worker-domain observation for transport cutover (2026-09-30)

A release crossing an incompatible Worker transport must observe the exact old
incarnation through Coordinator's existing service-authenticated, read-only
Worker observation boundary. Registry supplies the exact durable incarnation,
Dispatch supplies active physical slots, and the Environment application asks
the existing WorkQueue whether the complete incarnation-qualified owner still
holds any claim. The Dispatch occupancy scan is also the one used by closed-idle
evidence release; it cannot become a parallel release inventory. A missing
incarnation, unavailable store, inconsistent active slot, or nonempty occupancy
cannot be interpreted as safe absence. Observations carry no mutation capability
and do not substitute for a closed Registry lease or Kubernetes Pod termination.

The cutover closes old admission first and then samples this projection again
under the retained release barrier, along with exact Pod UID/image and release
phase facts. Only the release owner decides whether its already-frozen phase
may advance. It must keep an incompatible Phase A floor distinct from the
ordinary healthy rollback floor: after a forward-only boundary it cannot
compensate by reviving the invalid transport. A historical occupied slot with
no original execution binding remains unknown even if a newer incarnation has
no slots; no query, current-Pod inspection or phase transition may clear it or
replay its original Run.

## Amendment: Session affinity is part of Worker replacement evidence (2026-10-01)

Registry Dead with zero in-flight, an empty Dispatch physical slot, and no
WorkQueue claim do not prove a Worker has released Session realization
ownership. A Session root can retain an expired Pod-bound
`SessionRealizationLease` and unfinished terminal cleanup after the Worker Pod
has disappeared; another Worker is correctly forbidden to reopen that physical
source. The existing Coordinator Worker-domain read now composes a fourth
read-only authority: the Session repository's exact realization-owner query.
Its application owner classifies every matching root by verified terminal
cleanup, independent of lease expiry. A retained, incomplete root reports
occupied; an unavailable or corrupt query refuses the entire observation.

This is one additional field on the authenticated Domain DTO, not a Session
shadow store, cleanup receipt, or permission to reassign a lease. The release
owner must close new admission and recheck the exact old Pod domain before any
Worker PodTemplate replacement, including a Sandbox image or package registry
wave. The field alone does not make an uncoordinated release safe. Historical
sessions stranded by an earlier rollout retain their unknown physical effects;
the new query cannot backfill process-exit evidence or authorize replay.

## Amendment: live Session affinity remains indexed Worker demand (2026-10-06)

A live resident Session may hold a Pod-bound realization while its Dispatch is
delayed and has neither a claimable row nor a live lease. The Session aggregate's
verified unfinished-realization predicate now keeps that root in the existing
reconciliation index. The same predicate serves the exact Worker-domain read
above and the repository's distinct-owner capacity projection, replacing its
former terminal-only filter. Unbound terminal first placement remains included.
This is a read-only demand hint; it cannot reassign an expired lease or reopen a
foreign physical effect. Only verified terminal cleanup removes retained owner
demand. A scalar owner count does not prove which Pod a multi-replica deployment
may delete during scale-in, so that operation still requires exact Pod-domain
evidence before owner preservation can be claimed.

## Amendment: bounded Session Worker obligation reads (2026-10-06)

The Session root also owns an explicitly requested Run-free initial preparation
before any Worker or Run exists. Its unbound first-placement demand is projected
from that same root, while a preparation already assigned to an owner remains a
candidate for exact same-owner retry. These are different facts: a candidate
does not necessarily require an additional Worker replica.

The existing reconciliation row retains disposable, revision-bound flags for
preparation candidates, unbound first placement, and retained physical owner.
The Session store updates those fields in the root-CAS transaction and rebuilds
them during operational migration. Worker discovery reads only one candidate
page per poll and advances a disposable process-local keyset cursor; it still
reloads the current root, checks the registered Worker and
canonical placement requirements, and assigns through the existing CAS. A
capacity read aggregates the same index and cannot authorize any effect.

PostgreSQL Server startup continues its complete read-only root/index audit,
but keyset pages and per-root comparison bound process memory independently of
historical Session count. Audit duration still grows with the number and size
of roots; a production RTO claim requires an explicit million-root measurement.
No second Session queue, lease, registry, or recovery authority is introduced.

The global Environment phase count retains its complete canonical-root read.
SQLite and PostgreSQL stream the same query through one decoder and checked
counter instead of collecting every encoded root first. The counter is returned
only after the stream reaches EOF; a transport, identity, or codec failure on
any row rejects the entire observation. This bounds retained application rows
without weakening the final cutover barrier or changing its failure policy.

The same keyset reads select their SQL shape from cursor presence while keeping
the cursor value bound. A subsequent page uses an exclusive indexed key range;
it does not combine that range with a nullable-parameter OR. PostgreSQL's cached
generic plan must retain this index condition for recovery and startup audit,
and SQLite shares the recovery-query producer and the same range semantics.
The fixed page bound is emitted from the same repository constant as a SQL
literal, including recovery lookahead, so a cached generic plan can cost the
actual small page instead of estimating a parameterized fraction of the table.

SessionApplication now reduces the same recovery pages as they arrive instead
of retaining every complete aggregate until EOF. The sole scan loop still
checks cursor progress and deduplicates quarantine by Session identity. The
supervisor retains only identity/interest candidates; every effect reloads its
current root, including Work projection. Purge observation retains only exact
blocker identities, and final cutover validation retains counts. Reducers may
perform read-only catalog observations, but no external effect or published
result starts until a complete scan succeeds. A late-page outage or stalled
cursor discards the partial result. Candidate identities, blockers, and exact
quarantine diagnostics retain output-proportional memory; full aggregate
retention is limited to one repository page. This does not claim constant
memory for arbitrarily many active candidates or relax the complete purge and
cutover barriers.

## Amendment: retire closed-idle Kubernetes Worker Pods (2026-10-07)

Kubernetes registration selects the immutable Pod UID, so restarting a container
inside a closed Worker Pod cannot restore its admission. The existing closed-idle
maintenance and withdrawal operation now retires that exact Pod before releasing
its Worker evidence finalizer. Registry Quiesced/Dead and the complete Dispatch
physical-slot scan remain the sole admission conditions; occupied, inconsistent,
or unavailable observations issue no provider mutation.

The Kubernetes adapter reuses the existing UID/resourceVersion-conditional
deletion command and positive grace period. Accepted deletion is an intent, not
an exit receipt. A retry observes the original UID's deletion intent before
releasing only its Worker finalizer; missing or replaced Pods are already outside
that original domain and are never mutated. A previously released finalizer does
not prevent retirement of a proven closed-idle Pod. The Kubernetes Deployment
owns replacement and supplies a new UID; no new cleanup controller, registry,
attempt inventory, process-exit assertion, or replay permission is introduced.

## Amendment: bounded Session authority reads survive Coordinator drain (2026-10-29)

Worker preparation and source-retention qualification can authenticate an MCP
connection through its application owner. That owner reads the original Session
and execution selection back from Coordinator. Rejecting those bounded reads
while waiting for the Worker to retire creates a dependency cycle.

Reuse the existing Session query handlers, authorization, Workspace addressing,
request counter and drain exclusion. The process admission owner admits only
GET/HEAD of one Session root or its execution-evidence projection after drain;
mutations, new execution, event streams and unrelated public routes remain
closed. Permitted reads retain the same body-lifetime counter and authorization.
They create no execution, exit, source-retention or cleanup receipt. Readiness
continues to report draining. Deployment composition must retain authenticated
internal reachability to these queries while excluding drained Pods from public
serving. No second Session authority, credential issuer or recovery state is added.

## Amendment: every transport admits physically under Registry exclusion (2026-11-07)

The late-admission fence of 2026-09-29 is not a property of the bound transport. The
unbound transport (every non-Kubernetes deployment) freezes no execution binding but
installs its physical slot through the same `admit_attempt_guarded`, under the same
incarnation exclusion; the binding comparison applies only when a binding exists.
Without it a quiesce, deregistration, lease expiry or replacement landing between the
authority read and the slot write left an attempt owned by a closed incarnation that,
with no stop source, blocked its Run and Thread indefinitely. Every Dispatch adapter
fences the guarded incarnation by `standing(now).holds_authority()` on its own clock,
so a Ready incarnation whose lease ended (`expires_at_ms == now`) is fenced at the store,
not only at the HTTP boundary.

## 2026-11-04 amendment — public observation streams cannot hold surface stop open

The existing Worker-before-HTTP shutdown order is unchanged. Once that owner
releases the HTTP surfaces, the same surface-stop watch also ends admitted
public SSE response bodies. The existing active-response wrapper observes a
borrowed request extension; there is no second shutdown trigger, cancellation
controller or durable state. Ordinary finite responses still drain normally.

`/admin/drain` alone retains its original admission/readiness semantics and
does not end an admitted stream. Only final surface shutdown closes observation
transport, after Worker cleanup/return receipts. The response wrapper invokes no
Run stop or settlement command: durable execution and resumable event history
remain under their existing owners (ADR-0059). This applies to public-only and
co-located public/private deployments through the same surface lifecycle.


### Claimed PostgreSQL recovery participation (2026-11-09)

A claimed recovery read keeps the original signature/current-incarnation,
exact Dispatch claim and physical fence. It must also make progress when the
original composition shares one process pool with maximum one connection.
The guard retains the neutral transaction resource from
[ADR-0087](0087-sqlite-through-sqlx.md#amendment-2026-11-09-explicit-postgresql-transaction-participation),
with repeatable-read selected before the first claim query. The original
RuntimeAuthority/AuthorityCommits source selects the original committed store
before cold execution-view hydration. Snapshot SQL remains one implementation;
read views borrow the held connection only for the actual same pool allocation.
An independently allocated source keeps its original transaction, even at an
equal URL. Closed or missing required source evidence is an error, never an
unfenced pool fallback.

The original Session Repository and Work lease owners provide narrow scoped
views from their concrete openers before erasure. Required Session calls must
select the complete source pair before participant I/O; ordinary Runs may omit
Session participants. Prepared activity receives only a purpose-bound selected
repository value, with private fields and no CRUD methods on the transported
value. Lower Execution observers never name or invoke the repository port;
the one Session activity owner consumes it and reuses the original mutation
sequence and clock. Ordinary admission retains its original calling role;
claimed admission requires this nonoptional value and invokes the same core,
without a missing-source fallback. The application implements the existing
persistence-source calling role rather than exposing another service getter.
Session Work validates the root and renews the lease through its original ports,
clock and transition law. No database resource enters SDK models, transport
bodies or Session domain policy. No ambient transaction, new pool, registry,
Session service, queue, scheduler or receipt authority is introduced.

The process composition exposes `postgres_session_persistence_sources` for
embedders that already hold the selected concrete PostgreSQL Session repository
and Work queue Arcs. It combines the same two participant factories used by the
native process openers; it opens no store or pool and compares no URLs. The
original complete-pair selection, unknown/closed-resource refusal, actual pool
relation and guarded observation policy remain unchanged. Ordinary and claimed
calls still cross the same owner commit/release boundary below.

Original prepared activity still performs at most one successful root
replacement (positive activity or canonical budget refusal), and its lifecycle
facts remain empty. A scoped tentative root view suppresses only the existing
lossy Sandbox debug observation; it never says committed before real outer
commit. This conservative diagnostic suppression is selected by the concrete
source factory for a validated retained resource, including an independently
committing Root source in that guarded call. It is not inferred from a Thread
cursor or lifecycle state, and a consumer can only narrow it further. Normal
unguarded observations remain unchanged. Authoritative root,
receipt and lifecycle persistence is never suppressed. Other active observers
or wakes require their own real postcommit boundary and cannot be generalized
from this diagnostic exception.

Completed owner writes request actual outer commit independently of the
outward application Result. In particular, a completed negative receipt or a
root write followed by claim expiry remains recoverable through the original
receipt. Read-only completion rolls back and releases. No success, activation
or publication escapes before observable completion. Commit uncertainty returns
an error; cancellation drops tentative writes and closes all borrowed views.
Repeatable-read conflicts leave through the original typed defer path, without
an inner retry pretending to read a newer transaction prefix. Original prepared
callers share this boundary rather than adding another adoption authority.

Authenticated PostgreSQL Session realization uses the process-selected
`WorkerClaimPersistence` and existing `SessionRootCommit` gate. Cold executable
and credential preparation does not retain the Dispatch connection. Each Root
mutation and final result re-enters the original exact claim/Work/physical
boundary, validates the selected Root revision, and retains typed stale or
not-ready failures. Receipt replay and zero-delta results still validate that
same gate. Ordinary adoption of a credential refresh successor remains in the
existing Session realization owner; no selected read source can adopt a newer
pin or reinterpret claim permission.

Independent Dispatch backends keep the original `SessionRealizationControl`
calling role and exact guarded `begin_claimed_session_realization` boundary.
There is no separate retained-realization plan, calling rung or completion
protocol: every registered PostgreSQL HTTP resume selects the typed process
owner before that independent path. The retired experimental rung has no
independent production caller. Its ownership-only completion law belongs to
the existing `SessionModelAdmissionCompletion`; actual application and
PostgreSQL participant cases retain lazy/drop/error and known-completion
notification oracles.

SDK/in-process selected reads and prepared activity admission remain real,
independent callers. The original source pair prepares the existing activity
owner and the same selected `SessionRootCommit` capability on one mutation
allocation. `RetainedSessionAgentCoordination` carries this selected activity
operation, while ordinary and remote callers retain the base four-argument
activity role. Both call the same activity policy kernel. No missing or failed
selected source can fall back to the ordinary repository. Model admission
likewise validates the original gate before returning its non-Clone completion;
both reconciliation wakeups and lifecycle hints wait for known outer
completion, without retaining a transaction or choosing a newer Root.

Cold committed Session-archive reads reuse the process's already selected,
bounded dependency-read allocation (same primary/schema/checkout policy),
independently of an unrelated live claim holding the authority allocation.
The archive query is not a retained same-transaction prefix or permission to
execute: its caller still verifies the original complete dispatch, epoch and
admission fingerprint. Writer/claim operations and actual retained reads keep
the original authority connection; no read-pool selection can recover from a
closed, unknown or foreign retained source.

Checkpoint access retains that same boundary before SDK erasure. The original
Coordinator checkpoint binding (`CheckpointSource` and
`CheckpointSourcePreparation`) is defined by `awaken-dispatch-erasure` in the
Execution context, beside its existing erased roles. Dispatch keeps the
claim-fenced transport and checkpoint wire values. The binding carries its one
SDK Arc and synchronous source preparation; its ordinary getter projects that
same allocation. Backend callers use the existing Execution published binding
entrypoint. Higher-level composition projects that same SDK Arc into the
original HTTP checkpoint port. PostgreSQL HTTP operations use the existing
typed claim-persistence owner; Independent HTTP operations reject a retained
resource before SDK I/O rather than importing a second preparer path. The
existing Coordinator DispatchBinding and selected versioned writer remain
unchanged.
Worker lowering keeps this value alongside the original local claim authority,
and matches it against the Context's actual SDK Arc. An unmatched custom Context
is explicitly unshared and cannot silently use a retained PostgreSQL resource.
The SDK Context gains no guard, SQL or source-discovery API.

Local checkpoint operations retain their selected source. Authenticated HTTP
get/put/delete use the existing typed PostgreSQL owner or the original
Independent SDK port. Both reuse the original checkpoint SQL cores and observe
actual completion before returning. A stale claim is missing current authorization, not evidence
that the checkpoint row is absent; HTTP get fails through its existing invalid
request error, and the remote SDK adapter retains Unknown. Authorized absence
still returns null, while stale writes retain their existing fenced outcome.
No new checkpoint data model, receipt, queue, pool or runtime authority is added.

Run-fenced File artifact effects use that same resource before returning from
the original Local or authenticated HTTP owner. Capture reads, capture
replacement and per-File publication keep the claim guard throughout the
original FileApplication algorithm. Its metadata catalog, blob source and
reference-index writes select their original concrete sources before I/O;
actual same-pool PostgreSQL views borrow the retained connection, while
ordinary and independently allocated sources keep their existing behavior.
An unknown or closed resource is an error, never an ordinary-pool fallback.

The FileApplication's existing capture/create validation, quota, content-id,
idempotency, reference ordering and compensation rules remain one kernel.
Each original explicit SQL transaction completes its savepoint before
reporting a completed write to the existing outer owner. File and reference
writes therefore require real guard completion before a receipt or HTTP
success; dropping an open guard cannot roll them back after a reported 200.
Read-only completion rolls back, abort closes the views, and uncertain
completion returns the existing typed failure. No independent-source or
external blob operation gains a distributed transaction guarantee. Terminal
and checkpoint-release artifact effects retain their original Session-root
authorization and ordinary-source paths; they do not mint a Run guard.


Model-request admission uses that same owned query boundary. The existing
`LocalCommitAdapter::with_queries` and PostgreSQL query policy serve the six
authoritative queries plus recovery from the original claimed read source;
there is no second execution projection or LocalCommit implementation. Ordinary
openers retain their parent Session partition and published transcript error
classification. A retained-source opener rejects unknown, closed or unsupported
resources before nested pool I/O. Its snapshot and query SQL remain single
implementations in their original PostgreSQL store owner.

The existing exact-run ThreadReads method first returns the current prefix
through its owned-resource argument. The Session validates it and preserves the
original already-committed input wake before requesting the separate purpose
usage observation. A usage read failure must not suppress that earlier wake.
The same read owner derives relationship IDs with the existing pure
committed-coordination projection, without lifecycle enrichment or a new
relationship cache. Root usage, child de-duplication and original Clock remain
the existing Session accounting rule. A non-model boundary caller keeps its
original usage observation and is not turned into latest-live model admission.

Ordinary and claimed model admission share the original receipt-first budget
CAS core and immutable observation identity. The result retains both the
admission boolean and `reached_now`; the original budget fact hint occurs only
after known real outer completion, even when the resulting budget denies the
next request. A non-clone completion value captures no scoped repository or
resource. Drop, rollback or uncertain completion emits no false committed hint.
The original recovery wake for already committed input remains at its existing
causal point and is not deferred with the new budget write.


The registered server obtains the required
`RetainedSessionAgentCoordination: SessionAgentCoordination` rung from its one
existing coordination allocation and field. Ordinary and outbound consumers
retain the original role. Its claimed model method selects the original Root
mutation owner, Clock and sequence and invokes the same admission/budget core
as ordinary admission. There is no second coordination getter, service, source
registry or full LocalCommit implementation. The purpose usage result contains
only the existing observed per-Thread usage values; it cannot decide budget,
mutate Root or emit the original application wake.


Memory terminal settlement follows the existing local release-before-callback
law only after exact committed Ended truth and an empty physical slot. HTTP
and local callers retain one owned authoritative recovery snapshot and frozen
RunDispatch across observable guard release; observers share its immutable Arc.
MemoryTerminalObserver uses that snapshot's existing CommittedThreadView
implementation. Neither a later current projection nor another recovery read
may replace its transcript after release.

The one published Memory configuration/binding selection runs first. Absent,
disabled, readonly or proposal-producing extraction needs no commit opener and
no prefix. Enabled extraction requires the exact Run/Thread/state prefix or
returns a typed observer failure; missing proof never opens an ordinary reader
as fallback. The existing Memory binding, extractor/publication selection and
observer builder remain shared with ordinary Host execution. Only after
release may the original commit opener, bind_recovery, enqueue_terminal and
recovery trigger perform their existing I/O. Worker placement reuses the supplied
snapshot and removes its former second recovery read entirely.

The original extraction controller persists its stable terminal intent before
triggering recovery. Observer failure withholds Dispatch settlement. Claim
replacement still fences the final original epoch CAS, and redelivery retains
the original intent and first execution context. after_settle still means the
Dispatch CAS, not transaction commit. No additional intent, queue, background
registry, lifecycle or receipt authority is introduced.

Worker construction retains its original recovery source before erasure: direct
SDK construction is explicitly unshared, while the canonical bound Session
constructor retains its existing ClaimedRunRecoverySource capability. This is
one private source selection, not another SDK reader or projection. A remote
Worker supplies no local committed authority. Missing source on the bare
terminal-only path cannot manufacture a Memory prefix; disabled Memory may
still no-op and enabled Memory must refuse.
