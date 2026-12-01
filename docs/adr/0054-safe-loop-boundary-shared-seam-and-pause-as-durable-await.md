# ADR-0054: The Safe Loop Boundary is a Shared Kernel Seam — Live-Inbox Drain and Operator Pause Reach Every Executor, and Pause is a Durable Await

- Status: Accepted
- Date: 2026-07-13
- Implemented: 2026-07-22 — the neutral boundary and `PauseSignal` live in
  `awaken-runtime-contract`; native and ACP attempts both evaluate it; durable
  worker contexts carry the live inbox and pause signal; manual pause and ACP
  tool permission commit ordinary resume tickets and re-enter through durable
  ingress. Unit, worker-recovery, and served-process E2E scenarios cover the
  fresh, pause, permission, resume, replacement, and stale-ticket paths.
- Amended: 2026-09-01 — Runtime `ActiveAttemptScope` is the sole LiveInbox
  lifecycle owner. It creates one fresh inbox only for an executor declaring
  `LiveInput::SafeBoundary`, registers it with the exact attempt generation, and
  closes it on return. Session and Worker contexts no longer retain or carry inbox
  entries across attempts; unconsumed live input is explicitly best-effort.
- Builds on: [ADR-0040](0040-server-durable-ingress-integration.md) (durable
  dispatch / lease-recovery: await = persisted, resumable); the live-inbox
  "drain-at-boundary → commit" discipline (`awaken-runtime-contract::live_inbox`);
  the ACP `RunExecutor` / `Supervisor` Run model (`awaken-run-executor-acp`,
  `awaken-protocol-acp`).

## Context

Two operator-facing capabilities are asymmetric across execution paths, and the
asymmetry has one root cause.

**The safe loop boundary is a native-engine-only concept.** The native engine
folds queued live input into the next Step at a *safe boundary* — the point in
its loop where the current Step produced no tool calls and the Run may either
continue, await, or end without violating the commit-at-boundary invariant. There,
and only there, it drains the run's `LiveInbox`, re-identifies each message with
the `{run_id}-inbox-{n}` id discipline, commits it into the transcript, and loops
(`awaken-runtime/src/engine/mod.rs`: boundary at the `calls.is_empty()` branch,
`drain_live_inbox`). The `drain_at_boundary()` API has exactly **one** consumer.

**LiveInbox is already backend-agnostic — the coupling is only in the wiring.**
`LiveInbox` lives in the neutral kernel (`awaken-runtime-contract::live_inbox`)
and imports only `Message`; it names no protocol, wire, or backend type.
`LiveInboxMessage { id, origin, message: Message }` carries a neutral `Message`,
and `MessageOrigin { Run, External }` is a pure provenance tag the runtime "takes
no position on". So a boundary drain that folds neutral messages is inherently
protocol-agnostic — which is precisely why one shared seam can serve every
executor, and why the gap below is a *missing wire*, not a protocol mismatch.

**The gap is broader than ACP — the whole durable path drops the inbox
(verified).** `RuntimeRunContext.live_inbox` is an `Option`, and the durable
execution context builder `request.rs::runtime_context` (used by the dispatch
worker for **every** durably-dispatched run — native *and* ACP) wires `reader`,
`stream_sink`, and `stream_checkpoint` but **never `live_inbox`**, so it defaults
to `None`. LiveInbox steer therefore works **only** on the direct-ingress native
path (`host.context()` wires the slot); it silently has no effect on any run the
worker drives. The ACP / external-CLI executor is doubly blind: `AcpRunExecutor::execute`
also performs a **single** `Supervisor::supervise` and touches the inbox not at
all (and creates, but never sends on, an `Injection` channel — mid-Run control
that cannot deliver a *prompt* into an opaque CLI).

**There is no operator pause.** `LiveCommand` has only `Cancel{run_id}` and
`Wake{run_id, reason}` (`awaken-runtime-contract/src/control.rs`). An operator
cannot suspend an in-flight run and resume it later. Naively adding an in-flight
"freeze" (keep the run alive in memory, holding its lease, suspended) would
introduce a *fourth* live run state that the lease / recovery / fencing model does
not have — and a lease-holding-but-frozen owner is exactly the slow-but-alive
anti-pattern the durable-dispatch fencing work exists to prevent.

Both problems act at the **same place** (the safe boundary), and the ACP path is
blind to that place. This ADR makes the boundary a first-class shared seam, routes
both paths through it, and models pause in the *existing* await vocabulary rather
than as a new live state.

## Decision

### D1: The safe loop boundary is a shared kernel policy, not native-engine code

Introduce `awaken-runtime-contract::boundary` — the crate both the native engine
(`awaken-runtime`) and the ACP executor (`awaken-run-executor-acp`) already depend
on. It owns one decision function:

```rust
pub enum BoundaryOutcome {
    Continue { fold: Vec<Message> },              // fold these into the next Step
    Await { fold: Vec<Message>, reason: AwaitReason }, // commit these, then await
    Idle,                                         // no input, no pause → run-end guard
}

pub fn evaluate_boundary(
    ctx: &RuntimeRunContext, run_id: &RunId, transcript: &[Message],
) -> BoundaryOutcome;
```

Priority: **pause preempts queued input preempts idle.** The inbox is *always*
drained first, and on a pause the drained messages ride out with
`Await { fold, .. }` to be committed before awaiting. A successful caller commit
therefore omits no queued input. `LiveInbox` remains explicitly process-local and
best-effort: a caller commit failure after the drain may lose that attempt-local
fold, and lossless delivery must use the existing durable Session event ingress.
The
re-identification helper (`{run_id}-inbox-{n}`) moves here from
`engine/mod.rs::drain_live_inbox`, so the discipline is defined **once**.

`evaluate_boundary` decides *and consumes the inbox*; it does **not** commit or
await — those are the caller's, because each executor has its own commit mechanism.
This side effect is the boundary's defined, deterministic semantic, documented as
such (it is not a pure query). It must not grow an acknowledgement store, remote
relay, or retry queue beside durable ingress merely to strengthen this best-effort
handle.

### D2: The durable execution context wires the inbox, and both executors route through the seam

**Prerequisite (broader than ACP).** `request.rs::runtime_context` (the durable
worker's context builder) must wire the host's `LiveInbox` slot into
`ctx.live_inbox`, exactly as the direct path does in `host.context()`. Until it
does, the boundary seam has nothing to drain on the durable path — so this fix
lands *first*, and it repairs steer for durably-dispatched **native** runs too,
not only ACP. Because `LiveInbox` is neutral (Context), this is pure plumbing —
no protocol type crosses into the worker.

- **Native engine**: the `calls.is_empty()` branch calls `evaluate_boundary` and
  handles the three arms. `Continue` is behaviour-identical to today's
  drain→commit→continue; `Await(ManualPause)` is new; `Idle` falls through to the
  existing run-end guard. No behaviour change on the existing inbox path.
- **ACP executor**: `execute` gains a **Run-boundary loop**. After a Run
  commits, it calls `evaluate_boundary`; on `Continue` it commits the fold, makes
  it the next Run's prompt, and **relaunches the CLI** (ACP already relaunches
  per Run); on `Await` it commits and awaits; on `Idle` it ends. This is the
  native `continue` loop, expressed for an opaque backend. Steer now works for
  external CLIs **by construction**, not by remembering to wire it twice.

The `Supervisor::Injection` channel is **not** used for steer: `Injection` is
mid-Run control (cancel); steer is "the next Run's input", which belongs at the
executor boundary, not inside a Run against an opaque CLI.

The inbox remains a **process-local attempt handle**. Wiring it into a durable
worker context means that a locally hosted durable attempt reaches the same
boundary; it does not make the handle remotely addressable. A Coordinator that
has delegated execution to another Worker must therefore report the live inbox
as inactive instead of accepting input into an unreachable local queue. The
existing Session event ingress is the durable fallback: it owns the message,
persists it once, and lets durable ingress schedule its consumption. Adding a
second remote live-inbox relay or another durable steer queue is forbidden.

### D3: Pause is a durable await at the next safe boundary — never an in-flight freeze

Add `LiveCommand::Pause{run_id}` (breaks two exhaustive `match`es on `LiveCommand`
in `runtime.rs` — add the arm). Delivered to an **active** run, it sets a
`PauseSignal` on the context (modelled on the existing `cancellation`
`CancellationToken` seam; a new `Option` field on `RuntimeRunContext` via a
`.with_pause` builder — non-breaking). At the next safe boundary,
`evaluate_boundary` returns `Await { reason: AwaitReason::ManualPause }`; the
executor commits, writes a `ManualPause` await ticket, **releases the lease**, and
exits the loop. Fail-closed: delivered to a run that is not active → `NoSubscriber`.

**Reuse, don't invent.** `AwaitReason::ManualPause` **already exists** (a
reserved, currently-unused variant in `agent/awaiting.rs`) — pause was pre-modelled
in the await vocabulary; we wire it, we do not add a variant. The closed
`ResumeTicket` data model already fits a pause explicitly through
`AwaitTarget::Pause(PauseReason::Manual)`; no call or tool payload can be attached.

**ACP must gain awaiting (new capability, not a conflict).** `AcpRunExecutor::execute`
today only ever returns `RunState::Ended`; it has no resume-ticket machinery (that
lives in the native engine). For an ACP run to honour `Await`, the executor needs a
closed pause-target `ResumeTicket` constructor and a `RunState::Awaiting` return —
the data model supports it, but the code path is new.

There is **no suspended-but-alive state.** The in-flight loop, at a boundary, only
ever *commit-awaits* or *commit-continues*. Because the runtime commits at every
boundary, a durable await loses nothing that matters; a frozen-in-memory run would
only add lease-holding fragility.

### D4: Resume acts on an aawaiting run, through the durable-ingress port

A paused run is **awaiting** (not in the active registry), so Resume is a **durable
re-admission**, not a live signal: it re-enqueues the aawaiting run and the dispatch
worker re-drives it (for ACP this is a fresh CLI launch continuing from committed
truth). **This is genuinely new machinery — `LiveCommand::Wake` cannot serve it.**
`Wake` is live-only (`live_control.rs`: `NotActive → NoSubscriber`), so it targets
an *active* run to nudge its boundary; an awaiting `ManualPause` run has no live
subscriber and would `NoSubscriber`. Resume therefore re-enqueues through the
durable ingress; a `ManualPause` await is one the worker does **not** auto-claim
(no pending input, no lease expiry), so it stays awaiting until an explicit Resume.
The operator-facing surface
still exposes a symmetric `pause` / `resume` verb pair; `LiveRunControlService`
**routes by aggregate state** — `Running` → signal, `Awaiting(ManualPause)` → durable
re-drive, otherwise fail-closed — the same live-vs-durable routing it already does
for cancel.

The exact Session reply also has an explicit message-free `Continue`. It lowers
to the existing `ResumeResult::Continue` for the same committed manual-pause
ticket, through the same admission, pending input and `ResumeApplied` receipt.
Neither a synthetic user message nor an empty text reply represents this action.
Native and ACP consume the ticket before the next external step without adding
user or tool content to the canonical Thread. An external adapter still owns
its provider protocol; these source tests do not qualify a real CLI's
message-free continuation. A public `Continue` cannot answer a tool/remote-input wait
or resume a budget pause: the existing Session budget controller alone admits
the latter. Explicit text resume retains its original meaning. These changes
require the matching executor/source cohort; an older executor is not silently
substituted with a text continuation.

### D5: Neutrality

Everything here is mechanical: the boundary folds input, awaits, or continues; a
`AwaitReason::ManualPause` is an await cause, not a governance verb. No product or
policy semantics enter the seam. The ACP CLI stays opaque — steer is injected only
as the next prompt and its content is never interpreted (anti-corruption).

### D6: ACP tool permission uses the same durable wait, not a held process

An ACP `session/request_permission` evaluated as `RequireConfirmation` is projected
to `AwaitReason::ToolPermission` with the policy correlation, ACP tool-call id, and
neutral `PendingTool`. The driver answers the opaque process's outstanding request
as cancelled, reaps that process, commits the ticket and negotiated ACP session id,
and releases the dispatch lease. It never holds a process or lease while waiting for
a person.

Resume validates the ordinary `ResumeCommand` against that committed ticket. A
replacement executor loads the durable ACP session id and sends one explicit
continuation invocation; a one-shot resolver applies the decision only to the exact held
tool-call id. Any different or later request returns to current policy. This is the
same at-least-once recovery posture as manual pause: opaque in-process ephemera is
not durable, while correlation, authority, transcript, and session identity are.

## Consequences

### 2026-09-13 amendment: provider-owned voice turns over MCP

Telephone media is external to Runtime. The telephone MCP service owns audio
framing, ASR hypotheses/revisions, end-of-turn detection, playback scheduling,
barge-in detection, and the record of what its media endpoint actually played.
Awaken must not run a second competing voice endpoint detector. The business
Agent owns response content and tool decisions; Flow owns Issue/Workflow and
human acceptance. MCP task status and progress remain execution observations,
not a carrier for a customer's speech.

The implementation reuses `awaken-ext-mcp`'s HTTP/SSE and stdio router,
`SessionRunBackgroundApplication` for source-labelled User input, and the
existing exact-Run durable cancellation path. It extends MCP with one explicit
application notification registration, retained behind the already-owned MCP
generation call fence. `mcp/input.rs` in Runtime Host is the application adapter;
it owns no task, dialogue history, durable queue, or independent Run loop.
Incoming messages cannot choose a Session, workspace, message role, or arbitrary
Run id from their payload. Connection ownership fixes the destination, while an
explicit cancellation rule can name only the response derived from an event of
another configured input method on that same server and Session.

An input subscription can outlive a same-owner lease extension. Delivery reads
the current Active projection and rechecks current root liveness; only a
monotonically extended expiry may differ from its bound generation reference.
Changed Session, attachment, content/version, owner incarnation, epoch, or a
regressed expiry remains a refusal. This reuses the canonical realization
renewal rule and does not reopen credentials or create another subscription.

Configuration lives under the exact dynamic plugin id, which must also be
selected in `plugins` so its executable configuration is publication-frozen:

```json
{
  "plugins": ["mcp:phone"],
  "plugin_config": {
    "mcp:phone": {
      "notifications": {
        "notifications/phone/input": {
          "event_id": "/id",
          "delivery": { "kind": "message", "text": "/text" },
          "when": { "/kind": "turn.completed" }
        },
        "notifications/phone/interrupt": {
          "event_id": "/id",
          "delivery": {
            "kind": "cancel_response",
            "input_method": "notifications/phone/input",
            "input_event_id": "/input_event_id"
          }
        }
      }
    }
  }
}
```

Those are authored application methods, not standard MCP notifications. The
closed standard-notification classifier remains unchanged. Only configured
application methods can enter the new sink; unknown methods are inert, standard
method overrides are rejected, malformed or oversized selected values are not
silently truncated into a customer statement. HTTP decodes UTF-8 only after line
assembly, never per arbitrary network frame.

Dynamic sequence:

1. A commissioned Agent calls the ordinary phone tool. The MCP service creates
   the call and emits a connected business event; tool completion and connection
   state must not be inferred from an Agent's narration.
2. The service keeps collecting audio and revising hypotheses. It sends a
   complete customer turn after provider endpointing; hypotheses are not model
   input. The Host validates the configured method, fields, source generation,
   and current root authority, then admits one deterministic Session Run.
3. The Agent responds through the phone tool. Model text, tool arguments,
   accepted text, synthesized audio, and actual playback are distinct evidence.
4. On barge-in the service stops/pauses playback locally, without waiting for an
   LLM, and invalidates the old response's delivery token. Every speech command
   carries the source turn identity; the service rejects a stale command before
   playback. The default opaque-model strategy lets the previous inference
   reach its terminal envelope and processes the next admitted complete turn.
   Explicit hard cancellation is a separate policy: its control notification
   identifies the earlier input whose exact Run must be cancelled. A late
   duplicate cannot cancel the newer response. Without a provider terminal
   receipt, hard cancellation remains Indeterminate and cannot be presented as
   successful conversational continuation. It is not the default turn detector.
5. A corrected complete turn creates a new input. Partial old tool JSON cannot
   execute; an already-dispatched remote tool remains governed by its original
   operation and receipt, never replayed merely because inference was cancelled.

Failure/recovery boundary: deterministic Session operation identity reuses the
existing admission receipt after admission. Raw notifications have no durable
acknowledgement and the present transport does not implement a provider replay
cursor. Bounded admission retries and diagnostic codes are not a guarantee that
pre-admission messages survive a process crash. A production telephone service
must expose replay/acknowledgement or a durable input subscription before lossless
recovery can be qualified. The first Host adapter requires a co-located Native
Session application; distributed Worker and opaque ACP delivery must not silently
accept this policy without an executable source-owned ingress.

The full sales acceptance remains an end-to-end gate, not a sum of independent
green component tests: one Flow Issue commissions the phone Agent; the provider
pushes all customer turns over MCP; provider receipts prove replies; a verified
second-channel join continues that same customer's work; a qualification crosses
the configured threshold; a real human assignment and explicit completion close
the accountable Issue. Tests must not substitute a customer Session HTTP POST,
a direct notification-handler invocation, or model text for any of these edges.

The `zhike_sales` provider-push tests own their cause/effect rules in test
comments. Deterministic inference barriers qualify interruptions at exact model
boundaries; real DeepSeek repeats qualify model decisions over that same MCP
path. Neither proves PCM/ASR accuracy, audible playback, real carriers, or the
Flow Issue gate. Provider qualification additionally requires Chinese telephone
audio with hesitation, corrections, digits/contact spelling, background noise,
backchannels and overlapping speech; measure false turn endings, false
interruptions, last-speech-to-playback and interrupt-to-stop latency, alongside
lost/duplicate messages, stale playback and wrong-customer effects. No observed
latency or success-rate claim may be made from text fixtures alone.

Conversational qualification is separate from deterministic transport tests.
`zhike_customers.rs` drives the SAME provider transport using a customer model
that sees only a private persona and actually delivered Agent speech. The sales
Agent does not receive that persona. Reproducible opening triggers cover explicit
contact refusal, immediate human requests, confidential budgets, channel-only
refusal, and skepticism; subsequent replies are generated from the conversation.
The correction case injects a revised budget only after the Agent elicits the
original amount. Silence is a valid customer response, not an artificial extra
turn after every farewell. Cause/effect assertions are attached to these cases;
model self-reported success is not an acceptance oracle. A small live corpus
establishes those observed transcripts, not a calibrated population success rate.

The shared sales instructions distinguish refusing a robot from refusing a
product, refusing chat from refusing all contact, and temporary phone refusal
from permission to continue calling. Unknown values remain unknown. Actual Flow
human assignment and persistent outreach suppression still need their own
owner-backed integration; recording booleans in a Mock assessment does not prove
either platform effect occurred.

Product factuality is a separate acceptance dimension. `zhike_grounding.rs`
creates an ordinary tool-free Judge Agent through Control/Session and reuses
`awaken-ext-goal`'s default Judge instructions and strict `parse_grade` contract.
Its only capability evidence is a fixed product card, and the deliverable is
actual Provider-recorded speech, not the sales Agent's own summary. Supported
high-level capabilities and explicitly unknown implementation details have a
positive live control; invented automatic task/reminder/no-miss claims have a
negative live control. A complete qualification object cannot compensate for a
`needs_revision` factuality result. Judge errors remain evaluation-unavailable,
not successful grading. This separate Session can still share a model's blind
spots; it is a calibrated diagnostic, not a substitute for independent human
review or real Provider/audio qualification.

- **Steer / redirect works for every locally reachable execution path** —
  direct-native, locally hosted durable-native, and locally hosted external-CLI —
  because all reach the one boundary seam over a neutral inbox. A remote Worker
  is not reachable through this process-local API; the adapter returns inactive
  and callers use durable Session event ingress without losing input.
- **Operators get pause / resume** without a new live run state: the Run aggregate
  stays `{Running, Awaiting, Ended}`; pause is a `Running → Awaiting` transition at a
  boundary, preserving the commit-at-boundary and lease/fencing invariants.
- **One definition of the boundary discipline** (drain + re-identify + decide),
  shared — a change to the invariant changes one place.
- **Pause / resume are asymmetric by design** (live port vs durable port), because
  the two verbs act on different aggregate states. This can surprise a caller
  expecting two symmetric `LiveCommand`s; mitigated by the one operator-facing verb
  pair with state-aware routing, and documented here.
- **ACP persistent-session mode**: a pause→await→resume relaunches the CLI, losing
  any in-CLI ephemeral state (committed truth is intact). This is the inherent
  at-least-once / await-recovery residual, consistent with the rest of the runtime.
- **ACP permission HITL is durable**: policy `Ask` no longer collapses to denial;
  process/worker replacement consumes the same committed `ResumeTicket`, with the
  decision scoped to the exact tool-call id.
- `evaluate_boundary` is a decide-and-consume function, not a pure query — a small,
  documented tension with intent-revealing purity, accepted for cohesion.

## Alternatives considered

- **Wire the inbox drain into the ACP executor directly, duplicating the native
  logic.** Rejected: re-creates the "remember to do it in both places" gap that
  caused this ADR; the invariant would live twice.
- **Steer via the `Supervisor::Injection` channel (mid-Run).** Rejected: an opaque
  CLI cannot take a new prompt mid-Run; steer is next-Run input, an executor-
  boundary concern.
- **Pause as an in-flight freeze (suspended-but-alive).** Rejected: introduces a
  fourth live state, holds the lease indefinitely, and fights the fencing model;
  yields no benefit over a durable await given commit-at-boundary.
- **Symmetric `LiveCommand::Pause` + `LiveCommand::Resume` both on the active
  registry.** Rejected: an awaiting (paused) run is not active, so `Resume` on the
  active registry would require keeping it alive — the rejected freeze.

## Migration (slices, each independently green, no stubs)

1. **Kernel seam** — `boundary.rs` (`BoundaryOutcome`, `evaluate_boundary`), move
   the re-identify helper in, add `PauseSignal` + `ctx.pause` builder. (No
   `AwaitReason` change — `ManualPause` already exists.) Kernel unit tests:
   three-arm decision, drain-first priority, pause preemption.
2. **Durable-context wiring (prerequisite, fixes native-durable steer too)** —
   `request.rs::runtime_context` wires the host `LiveInbox` slot into
   `ctx.live_inbox`. Test: a durably-dispatched **native** run drains an offered
   External message at the boundary.
3. **Native convergence** — the engine boundary calls `evaluate_boundary` (pure
   refactor). Guarded by the existing live-inbox tests.
4. **U1 — ACP boundary loop** — `execute` loops over Runs through the seam. New
   e2e: an External message offered to an ACP-fake run is delivered on the next
   Run; `acp_*` suites do not regress. (This is the operator-blocking slice.)
5. **U2 — Pause / Resume** — `LiveCommand::Pause` arm + `await(ManualPause)` + lease
   release; the ACP closed pause-target `ResumeTicket` constructor +
   `RunState::Awaiting`; durable `resume` re-enqueue; fail-closed `NoSubscriber`;
   k3d: pause then resume on another node.


## Amendment 2026-11-09: ACP commits Run entry before opening its channel

A hosted model capability is issued only for an exact live claim whose original
Run is committed Running. ACP previously opened its channel (and resolved that
capability) before its first ThreadCommit, so a fresh admitted Run was absent
from committed truth. A permission or manual-pause continuation similarly kept
its original Awaiting state until after channel entry. The existing hosted
liveness check remains authoritative.

The ACP executor now uses its existing commit path to enter Running before
session-home restoration or channel/model access. It first validates the
original capability ceiling, ownership, and any accepted resume ticket. An
already Running recovery does not synthesize another entry, an observed terminal
Run does not launch, and an unconsumed Awaiting ticket cannot enter ordinary
execution. Failure to commit prevents channel entry.

Native's existing ResumeCommit metadata and receipt-coherence rule move to the
existing ThreadCommit aggregate. Native and ACP use that one constructor to
consume the exact answered ticket and, for a named delivery, append ResumeApplied
in the same commit. Unnamed direct resumes still consume their exact ticket but
emit no named receipt. This adds no durable state, permission decision, queue,
receipt store, or product-specific model policy. The original input remains with
the ordinary message/terminal commit, and the existing claim/physical-attempt
recovery policy continues to decide whether an interrupted attempt may re-enter.

Static ownership is unchanged: Worker embeds the executor, Coordinator owns
ThreadCommit and its committed Run projection, and hosted model access reads
those facts together with Dispatch's exact claim. Dynamically, fresh entry or a
validated resume commits Running first, then obtains its current model capability,
opens ACP, and commits the next ordinary tool/wait/terminal boundary. The
source tests attach the cause/effect table to these entry and receipt cases;
real hosted SDK execution remains a separate required acceptance witness.


## Amendment: durable accepted input uses the same boundary policy

Durable Guidance/Pause inputs use the original Session-root admission and
Inbox/Outbox of [ADR-0010](0010-idempotent-pending-consumption.md#amendment-accepted-operator-prefix-and-atomic-application).
Their frozen Root order and full identity are distinct from the process-local
LiveInbox. They never pass through its best-effort id replacement or acquire a
new in-memory acknowledgement, counter, queue, or receipt owner.

One shared preparation consumes only the proven contiguous accepted prefix.
Contiguity means membership in that original Root sequence, not adjacent numeric
ordinals/revisions. It may contain several guidance inputs and a pause. The one
existing priority selector still decides Pause, Input, or Idle; a pause includes
every eligible guidance Message and its application audit in the same original
ThreadCommit. Native and ACP must make that commit succeed before entering the
next inference/CLI Step, and a frozen in-flight tool/permission is never edited.

Application evidence comes from the closed audit and its same-source message or
manual-Await commit coordinates, not from queue disappearance or narration.
Committed application suppresses replay; unavailable/malformed evidence remains
unknown. Pure preparation grants no capability: ordinary/direct SDK or remote
execution without the exact per-attempt durable reader remains unsupported.

The per-attempt async input port carries only the prefix produced by the existing
claim-bound recovery/read owner. It is not another query service, immutable
activation field, store or authority. The ordinary synchronous committed Thread
view remains a process-local view. Child/retry ingress clears the input handle
and installs it only for the actual current physical claim. A frozen Run that
requires this support may not execute with an absent reader.

A derived prefix status distinguishes positively observed NoPending from a
BlockedGap; absent/failed source reads never fabricate either success or an empty
input batch. Native observes durable input before the next inference, after
committing completed steps. ACP uses its existing owned commit/accumulator
retirement before reopening the next CLI step. This explicit observation scope
does not advance the old LiveInbox/PauseSignal completion boundary. Both scopes
use the one Pause > Input > Idle selector. Ready guidance before a gap may commit
once; the gap then defers through existing dispatch recovery rather than opening
another inference or a second scheduling loop.

Pending/unavailable reads with positively current ownership retain a typed
RuntimeDiagnostic and use the original claim deferral without spending retry
budget. Lost ownership uses the existing abandoned-attempt cause, not a defer or
terminal write against a replacement owner. Failed ownership observation also
abandons without claiming Run termination. Application Messages and audits still
share the original versioned ThreadCommit; an unfinished read never fabricates
OperatorInputApplied.

The capability vocabulary distinguishes Native's before-inference model-step
boundary from ACP's quiescent host-observed turn/handoff boundary. The latter
cannot promise observation before an opaque CLI's internal inference. Frozen
fallback candidates retain only their common guarantee; an unsupported candidate
makes operator intake unsupported. Neither a backend name, codec floor nor a
live CLI advertises an implementation. The actual ACP leaf declares only the
host-observed opaque Step guarantee; a canonical Worker advertises it together
with its installed claim-bound reader. Custom Native-shaped executors retain
the default Unsupported declaration. Exact activation capability reads follow
the original executor registry's frozen dispatch, never its Native default.

Before a durable ACP attempt opens a CLI, it folds the original accepted prefix
and commits through the same entry/ThreadCommit owner. Its first request uses
the original committed Thread plus fresh activation input through the shared
ID-partition/normalized-input owner. A Manual Continue or gap restart can thus
retain the initial task and already-applied guidance even before a CLI session
was ever created. This is request material, never another Thread append or a
delivery watermark. Unopted-in ACP requests retain their original prompt rule.
After an opaque turn is actually quiescent, or the original owned-tool recovery
has committed its result, the same boundary runs before a new CLI turn opens.
Ready messages/audit and usage buffers retire only on the original commit ACK;
unknown source defers after retaining completed work, without replaying an owned
tool or manufacturing a terminal outcome. It does not promise observation inside
an opaque CLI's inference loop or general exactly-once opaque tool execution.

Controlled SDK/protocol tests qualify these host seams separately from real
Claude/provider execution, which requires its own acceptance evidence.
