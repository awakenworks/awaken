# ADR-0010: Idempotent Pending Consumption via Committed Correlation

- Status: Accepted
- Date: 2026-06-30
- Depends on: ADR-0006, ADR-0009

## Context

ADR-0009 shipped durable resume but named one deferred gap: a crash *strictly
between* the resume commit and the dispatch settle could drop or double-apply a
pending input, because consumption state lived in the dispatch queue while run
truth lived in the committed fact log — two stores, no shared transaction.

The reference (`awaken-worktrees/goal`) closes this with a
`PendingConsumptionStore` that freezes pending records inside the same database
transaction as the run record (atomic append+freeze). That couples the dispatch
store into the commit transaction and adds a `frozen` lifecycle column.

## Decision

Do not couple the stores. Make consumption *idempotent by deriving it from
committed truth*, which is exactly the authority G1/G13/G32 already establish.

### D1: Pending input is keyed to the ticket correlation it answers

`PendingInput` carries a `correlation_id` — the `ResumeTicket` correlation it
answers. The worker delivers an input only while the committed ticket still
carries that same correlation. A resume that committed advanced the run, so the
active ticket is gone (run ended) or carries a new correlation (a fresh await);
either way the old input no longer matches and is never re-applied. Input for a
superseded ticket is likewise dropped without delivery.

### D2: The queue stores no consumption flag; settle consumes by id

The `frozen` column is removed. `claim` hands the worker the run's current
pending input without mutating it; the worker runs the resume, then tells
`settle` exactly which `message_id`s it consumed. A crash before settle leaves
the input in place, and recovery re-derives the correct action from the
committed ticket: re-deliver if the resume never committed, drop if it did. No
cross-store transaction, no dual-write, no freeze lifecycle.

## Consequences

- Closes the crash-window gap named in ADR-0009 D4 without an atomic
  append+freeze: a committed resume is never re-applied, and an uncommitted one
  is safely re-delivered.
- Fixes a latent bug in the ADR-0009 slice: input was applied to whatever ticket
  was current, so a stale answer could resolve the wrong await. Correlation
  matching makes that unrepresentable.
- The dispatch queue holds strictly less state (no `frozen`), and the property is
  proven by a crash-injection test plus a stale-correlation test.
- Multi-writer exactly-once still relies on the single-owner lease; the
  correlation key is the crash-recovery guard, not a concurrency guard.

## Amendment: observe accepted replies before their resume commit

An exact reply can be durably staged in the original Outbox/Inbox while its
HTTP acknowledgement is lost. A later Thread-prefix version is not evidence
that this already accepted input vanished. Reply recovery therefore distinguishes
Fresh, Staged and Applied observations. Staged requires the original complete
payload and Dispatch Run/Thread/Session relation observed with both queue
locations in one storage snapshot; Applied still requires the committed
`ResumeApplied` fact. These are read classifications, not another persisted
delivery lifecycle. A relay may expose the same payload in both locations;
equal evidence is one accepted input, conflicting evidence is a refusal.

The existing read-only `SessionRunAdmissionReads` role supplies staged evidence.
It grants no writer, claim, consume or Workspace authority. Reply lowering and
full-payload comparison share the original producer law, including RemoteInput
result conversion and accompanying System input. A read failure or invalid
affinity is never an absent receipt. A finite Applied/Stage/Applied observation
closes the transition between the two stores without generic retries.

Later genuine Await occurrences may reuse correlation and call identities. Only
an exact operation audit is immediately absorbing; an earlier different-operation
audit still permits the original atomic stage observation. The shared recovery
snapshot's lifecycle classifier distinguishes a later Await from the contradictory
case where an applied operation still exposes its original Await. Its complete
event cursor retains intra-commit order; a reschedule is not another occurrence.

This refines D1's original changed-correlation assumption: a retained A input is
also consumed when the same installed recovery prefix proves its exact
ResumeApplied Run, correlation and operation id, even if a later B ticket reuses
the correlation. Worker admission and recovered-attempt selection use that one
read proof before any external execution. Ambiguous or malformed audits are not
consumption proof. Original settlement removes the consumed A id; receipt reads
never delete it. Until that settlement, the unchanged stage writer still rejects
a competing B input, so its pre-activity fence reports temporary unavailability
without a Root mutation. Once settlement removes A, B may be admitted normally.

Historical stages do not retain every lowering source. Input and Confirm have
target-independent complete-command lowering. Custom and Result may reuse the
current canonical ticket only at the identical expected Thread version, with
matching Run/correlation/call and complete producer payload. Missing version or
prefix advancement leaves the old target unknown and returns Unavailable while
retaining input/activity. Neither a later ticket with equal call coordinates nor
the pending result kind proves that old target. A Thread version counts commits
on one Thread; the global source cursor cannot substitute for that version.
Applied recovery uses its complete original audit independently of this limit.

Staged replay neither opens another Session activity nor stages the input again.
The original Worker/Dispatch/Session settlement still finishes its exact activity;
an acknowledgement never proves consumption or authorizes closing another epoch.
For a Session-owned stage, its retained request epoch must match the original
operation's Root activity receipt, rather than the current Session counter.
Missing or conflicting evidence is a typed failure without Root cleanup.
Fresh staging retains its original current-ticket/version/activity CAS. This
repair supports exact original-command retry within these proved evidence
partitions, not every historical lowering target and not a new independent
raw-caller-key conflict guarantee across future tickets. Future durable operator
inputs must capture necessary lowering provenance at original admission in the
same canonical path; this repair does not synthesize it for old rows.

## Amendment: closed delivery and operator input

The sole `PendingInput` codec distinguishes `Delivery` (the original correlated,
fresh or unbound resume result and accompanying context) from `Operator`
(ordinary nonblank guidance text or an empty-struct pause command). Guidance
uses the original plain-text Agent coordination rule without trimming stored
text; it does not change legacy `Delivery::Input("")` or ContentBlock semantics.
The lowest body owner shares its one check between wire and typed validation.
Operator input is
immutable. Its neutral producer position copies the first Session-root admitted
revision and immutable Event ordinal; a public caller cannot supply it. Neither
the position nor queue presence proves application or execution permission.

Only converged migration V12 changes stored input: it wraps the existing pending
columns and complete Outbox payload into this one closed representation. The
published migration histories, Root fingerprints, dispatch identity and existing
`ResumeApplied` facts remain unchanged. Original opened writers are fenced by
the new physical format as well as the Worker protocol floor; SQL format checks
do not replace the typed codec's semantic validation.

Awaiting eligibility considers due `Delivery` input, never Operator input. An
executor without durable operator consumption retains it explicitly instead of
converting it to a resume result or best-effort live input. Original Done cleanup
still owns pending deletion. A late Operator relay may suppress an orphan only
from positive exact Run/Thread/Session-affinity completion evidence; unknown
evidence retains its Outbox without blocking independent ordinary deliveries.
Completion is delivery truth, not a committed operator application receipt.

The original admission-read role exposes Outbox and actual Inbox evidence
separately for Operator materialization. Root ordering may advance past an early
operator after exact Inbox materialization or committed application, without
marking a merely materialized command processed. Multiple operators can therefore
fold at one real boundary in admitted revision/ordinal order, preserving the
shared pause-before-input policy. The initial codec/store slice did not install
that boundary reader, application audit, Root command or effect API; those must
use the same original owners before durable operator execution is advertised.


## Amendment: accepted operator prefix and atomic application

The original Session root retains the exact target Run and closed operator body.
Only the first accepted batch revision and its actual immutable Event ordinal
produce the neutral input position. The original ordered Root source establishes
membership and full-body equality; a caller-supplied number or a queue row does
not. Revisions and ordinals are not arithmetically dense: ordinary Events may
separate operators in a batch and unrelated Root CAS operations may intervene.

One pure prefix rule joins those accepted inputs to original Inbox and committed
application evidence. Outbox alone, absence, failed reads, or a missing audit does
not advance the prefix. Exact Inbox materialization or an actual matching
`OperatorInputApplied` fact permits materializing the next accepted operator,
without writing a processed marker or projection anchor for mere materialization.
A later materialized row cannot cross an earlier gap. Several eligible operators
may therefore reach the same real boundary; application does not serialize them
one per Step.

The shared boundary prepares every eligible guidance Message in original Root
order and preserves its original Session Event Message identity. All Messages
and closed application facts commit together through the existing ThreadCommit.
Pause participates in the existing pause-before-input-before-idle policy and
cannot discard valid guidance before or after it in that fold. A committed
application names the exact Run, Thread, operation, original position and body.
Its original read projection validates the same committed source rather than
inferring application from a message, queue completion, or an absent record.

Managed history reuses its existing inbound receipt and transcript deduplication
owners. Guidance projects as the existing User Message with the stable Session
Event identity; the later matching committed Message cannot add another public
input. Pause has no fabricated User Message or Interrupt echo: the actual manual
Await remains the lifecycle owner's fact. Neither intake visibility nor Inbox
materialization advances the Root processed marker. Resolution requires actual
application or the exact terminal-absence evidence described below. Admission
visibility, immutable ordering, timestamps and every
older command family's wire shape retain their existing rules.

A command accepted after an executor's final prefix read may lose the race to
that exact Run's terminal commit. Root processing retains its existing meaning
of a command being resolved: exact application resolves it as Applied, while a
complete consistent original Thread snapshot with the exact Run's committed
terminal and no matching application resolves it as NotApplied. The latter is
not proof that the model saw the guidance. Missing/failed/paged source reads,
queue Done, a closed Root, or a different child/Run cannot produce NotApplied.
The ordinary Root marker, anchor, receipt replay and settlement remain the one
resolution mechanism; no second completion marker is added. Generic terminal
cleanup alone cannot resolve an operator without its exact Thread evidence.

Positive admission also requires the original Run's frozen execution contract.
Its neutral `DurableInput` mode and common-boundary value rule belong to the
published AgentContract operator-input language. Runtime consumes that same
type for its engine ports; all consumers import its published owner directly,
without a cross-contract convenience re-export. Its inseparable requirement
description is also AgentContract data. The pure requirement/tag compiler and
execution-capability mapping live with the existing published `resolved::Backend`
parser; no second backend grammar or Agent-to-Runtime dependency is introduced.
The exact backend-specific durable-input capability must be requested at fresh
Run creation and matched by the original Worker eligibility owner. An old Run
without that requirement is Unsupported; intake never mutates its frozen
requirements. Recovery/replacement of that exact Run retain the same demand,
so codec-compatible Workers lacking the actual executor/reader
cannot claim it. Current Worker liveness or compatibility counts cannot supply
that contract. The capability label compiler itself advertises nothing.
This public intake is for exact primary Runs, not an entire delegation tree.
Children clear the parent's reader; only their own independently frozen positive
contract may install a new reader. Existing child enqueue paths are not patched
with new tags or caller intent on retry.

A caller selecting durable operator input explicitly requires the generic
`DURABLE_OPERATOR_INPUT_READER_CAPABILITY` through the existing registered-Worker
requirement set. Any nonempty caller requirement set still demands a registered
Worker and its original codec floor; an application protocol requirement alone
does not opt into durable operator input. Only explicit reader intent makes the
original reservation compiler freeze reader plus exact executor-boundary tags
from the complete selected model candidate set, retaining only their common
guarantee. This is an immutable execution demand, not an online-Worker guess or
an enable flag. Ordinary Local/direct and historical rows retain their original
posture and remain unsupported; no frozen requirement is patched retroactively.
An unsupported fallback does not stop the original task from running, but cannot
make its operator interface supported. Only actual reader/leaf installation may
advertise the corresponding tags. The codec floor remains independent.

This core is data and policy, not delivery authority. An executor/physical-attempt
reader must prove the full Root source, exact original claim and current physical
attempt before exposing these inputs. Until that actual source and Native/ACP
commit integration are installed, unsupported remains explicit and neither the
codec floor nor this pure kernel advertises durable operator execution.

## Amendment: exact profiled Run operator ingress

The existing Profiled Session Run family exposes
`POST /v1/awaken/sessions/{id}/runs/{run}/inputs` over the existing Session Event
batch owner. A closed request contains `message_id` (the caller's stable retry
key) and `input` (Guidance/Pause only). Root supplies the immutable operation
reference and position. Session ownership/profile policy remains authoritative;
no request field selects another Thread, scope, role or Root position.

The existing Root admission/fingerprint lookup runs before mutable Run state or
execution-support checks. A replay must match the complete original single
operator body and target, not merely a hash/key; it returns the same Root
operation reference. A fresh unsupported request performs no Root write.
The ACK contains Session, Run, caller message key and original Root operation id;
it proves intake only. The existing exact Run page projects subsequent
Pending/Applied/NotApplied from full Thread evidence. Caller key is not the Root
operation id and must not be substituted for it.

An exact validated intake replay also repeats the original harmless lifecycle
reconciliation hint. A crash between Root CAS and its first hint therefore does
not create another operation/activity or wait solely for a periodic sweep. The
original fresh append already owns its one post-CAS hint; there is no duplicate
notifier or request-local scheduler.

The same accepted-source projector retains each batch's optional original
idempotency key alongside its operation. The exact Run status page always
includes that nullable `message_id`, permitting recovery after a lost intake
ACK without a second receipt store or a body/UUID guess. Internal batches may
have no key; several operations in one batch share that original key. The key
does not determine application, ordering or permission.

The original signed Worker recovery request explicitly selects the operator
projection at the same URI. Its response carries the existing full snapshot
and transient accepted/queue evidence separately; it does not mutate the SDK
snapshot schema. The exact claim guard retains its actual physical binding and
its original backend's queue observation callback. SQLite uses its already-held
authority with the original unlocked SQL core; PostgreSQL borrows the guard's
existing transaction resource; Memory uses its existing state-only read. There
is no ordinary pool fallback beneath a held guard. The borrowed read cannot
outlive guard consumption. Unknown/open-slot/Work/source failures refuse rather
than manufacturing an empty accepted prefix.

Local raw claims have no HTTP-issued Work receipt. Before physical entry, the
same logical-claim guard selects the original Root/Work sources and performs
only the existing no-wake acquisition. Its private issuer captures the existing
receipt type/tenure for this attempt; missing Work is temporary unavailability,
not a new wake or a claim-loss assertion. Every later boundary compares that
original tenure. An already-entered same physical claim with unknown old tenure
cannot borrow a new epoch. Registered remote claims keep their original
transport receipt and never replace a missing one through this local path.

The route is bound to the actual Managed Event-batch/Profiled roles at
construction. Its handler is private and the public factory returns an already
state-bound router, preserving the existing source-pair proof. Original
management write/PDP/Session ownership gates apply; the protocol adapter owns no
queue, receipt store, scheduler or execution state.

Session execution admission retains one original Dispatch allocation through
its required operational-feed, admission-read and Outbox role combination.
The latter is explicitly a materialization right, not merely a read value:
only the complete accepted Root and shared first-gap rule select an immutable
input for stage/relay. It cannot create an operation, mark it processed or
replace physical/Thread evidence. Separate ports cannot be injected and then
synchronized; the original feed identity proof still checks this same allocation.

## References

- [INVARIANTS.md](../INVARIANTS.md) — G1, G13, G32 (committed truth is the one
  authority).
- ADR-0006 — the committed fact log and resume ticket this derives from.
- ADR-0009 — the durable ingress slice this hardens.
