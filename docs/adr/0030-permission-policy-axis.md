# ADR-0030: The Permission Policy Axis

- Status: Accepted
- Date: 2026-06-30
- Depends on: ADR-0016, ADR-0020
- Amended by: [ADR-0079](0079-one-tool-authorization-vocabulary-and-opaque-backend-configuration.md)
  (one authoring vocabulary: per-toolset default plus per-tool overrides; the
  permission `mode` is retired from authoring)
- Amended: 2026-10-09 (names and references: the resume-ticket machinery is
  ADR-0003, not ADR-0016)

## Context

Permission is the *only* authorization path (G21): visibility, selection,
capability, and health narrow what is possible but never grant
(`permission-policy-axis.md`, G9). The ports existed — `ToolPermissionPolicy`,
`ToolPermissionVerdict`, and `ToolGateHook` — but nothing implemented them, so
authorization was a test stub. This builds the axis: a policy-backed gate, the
confirmation→resume loop, and committed audit. The concrete rule *policy*
(patterns and their unmatched default) is an extension, not runtime core.

## Decision

### D1: A policy-backed gate maps the decision to a gate outcome

`PermissionGate` is the `ToolGateHook` the engine calls per protected tool call.
It asks an injected `Arc<dyn ToolPermissionPolicy>` and maps the policy verdict
to a `GateOutcome`:

| `ToolPermissionVerdict` | `GateOutcome` | Runtime behavior |
|---|---|---|
| `Allow` | `Allow` | execute the tool |
| `Deny { reason }` | `Block { reason }` | feed a typed denied result to the model |
| `RequireConfirmation { correlation_id }` | `RequireConfirmation { correlation_id }` | await on a confirmation ticket |

The gate is the single authorization choke point; a tool never executes without a
decision passing through it (G21, no-bypass).

### D2: A confirmation wait reuses ResumeTicket

A `RequireConfirmation` verdict awaits on a `ResumeTicket` whose closed target is
`AwaitTarget::ToolCall { reason: ToolAwaitReason::Permission, call_id, tool }`
(ADR-0016's machinery), not a new ticket type. The operator's later allow/deny
arrives as
`ResumeResult::Permission(PermissionDecision::Allow | PermissionDecision::Deny)`,
validated against the committed ticket by the shared `ResumeValidator`; `Allow`
runs the committed pending tool, `Deny` does not. The
confirmation→approve→resume loop is the existing wait/resume capability, one
await reason among several.

### D3: Three policy verdicts, not five — set_result and require_scope fold in

`ToolPermissionVerdict` stays `Allow | Deny | RequireConfirmation` — the
irreducible policy outcomes (proceed / refuse / suspend-for-external-input). The
design's other two named decisions are not separate control flow:
- **set_result** (policy supplies a substitute result) is the gate's existing
  `GateOutcome::SetResult` — a result-transport detail at the gate, not a policy
  control-flow variant.
- **require_scope** (a credential grant is needed) is a `RequireConfirmation`
  verdict whose ticket waits for a grant rather than a yes/no, or a `Deny` for
  fail-fast — the same await/resume path, not a new variant.

Keeping the enum minimal avoids redundant authorization paths.

### D4: Audit is a committed event, never a side write

Each gate decision stages a `PermissionDecided` event (tool id, call id, decision,
`decided_by` — who decided — and, when an authored policy decided, the closed
`policy` it came from: `always_allow` | `always_ask` | `auto` | `rule`, plus for
`auto` the `reason_code`: `high_risk` on a refusal, `indeterminate` on an ask,
none on an allow) into the attempt's checkpoint, committed through the one finish
boundary with the run's other facts (G1).

`decided_by` is a closed vocabulary, one label per real decider, and every row
written now carries it:

| `decided_by` | who decided | `policy` / `reason_code` |
|---|---|---|
| `policy` | the authored permission policy (a disabled tool or a matched deny rule is still the authored `rule`) | present / `auto` grounds only |
| `run_narrowing` | a per-Run narrowing of the configured authority (a tool-free Run, a per-Run `DenyAllTools`) | absent |
| `plugin_gate` | a tool gate that is not an authored policy (a state-machine precondition, the skill `allowed_tools` intersection) | absent |

The producer side is one closed `GateAuthority` (`Policy(PermissionBasis)` |
`RunNarrowing` | `PluginGate`) on every `GateDecision`, and a
`RulingAuthority` (`Policy` | `RunNarrowing`) on every `ToolPermissionRuling`;
there is no unattributed constructor, and all three audit fields are lowered
from that one value, so they cannot disagree. An allow a later gate merely
passes through keeps the earlier authority. There is no "absent gate" label:
with neither a host gate, a per-Run policy, nor an active per-Run capability
restriction installed nothing is audited. A capability denial is attributed to
`run_narrowing` even when no host gate is installed.

`reason_code` is an open registry, as the SDK declares it: a reader keeps a code
it has no name for rather than failing or dropping it. `decided_by`, `policy` and
`reason_code` are additive: rows written before they existed still decode (a row
without `decided_by` is read as unattributed), and an unknown `decided_by` or
`policy` label is refused by the typed decoder rather than read as another
member. Managed projects `policy`/`reason_code` as the SDK's per-call
`evaluation` beside the flat `evaluated_permission`; the SDK object has only
policy vocabulary, so a row whose `decided_by` is not `policy` projects the flat
decision alone and no wire field is invented for its decider. Authorization is therefore explainable from committed
truth, not a durable write outside the commit path. No gate means no protected
call and no audit.

### D5: Approval and tool execution state share the ThreadCommit boundary

An approval wait is represented twice inside the same runtime-truth aggregate:

- `RunDisposition::Awaiting(ResumeTicket)` with an
  `AwaitTarget::ToolCall { reason: ToolAwaitReason::Permission, ... }` owns the
  resumable Run lifecycle;
- the Run-scoped `ActiveToolBatch` state cell owns the corresponding tool call as
  `ToolCallPhase::Awaiting { wait: ToolWait { kind:
  ToolWaitKind::ToolPermission, correlation_id } }`.

Both are state carried by `ThreadCommit`; there is no `ToolStore`, tool table, or
second repository. A permission ticket accepts only
`ResumeResult::Permission(PermissionDecision)`; free-form input or a tool result
cannot approve a tool. Before an approved tool is entered, one commit atomically
clears the ticket, moves the Run to `Running`, moves the call to
`Executing { attempt }`, and records `PermissionConfirmed { result: allow }`.
Failure or fencing of that commit prevents executor entry. Denial completes the
call with a blocked result and records `PermissionConfirmed { result: deny }`,
without entering the executor. The person's answer is its own fact, not a second
`PermissionDecided`: the decision states what the gate concluded on which basis
(D4), and the confirmation states how the wait that decision opened was answered.
Both Native and model-free tool resumes require the original commit port before
execution-domain preparation. A read-only continuation cannot consume a ticket,
accept a result, or enter a tool using a merely local Executing transition.

This is intentionally Run-scoped state stored in the thread commit log, not
Thread-scoped domain state: the embedded `run_id` prevents an older Run's active
batch from being rehydrated into a later Run on the same thread.

Native's first Running commit also records the activation's tool-capability
ceiling in that same Run-scoped state log. ACP records the same input at its
original atomic Step boundary before a Runtime-owned continuation. An opaque
ACP/A2A backend without a proven NoTools execution profile refuses the restricted
entry before launch/send. Every recovery intersects the validated
original ceiling with the current attempt's restrictions before inference or
tool entry. A missing legacy ceiling remains unknown: recovery removes tool
authority rather than backfilling a newly configured value. Already committed
tool/child results remain consumable; neither an old confirmation nor a
replay-safe policy grants a new effect past a current Run restriction.
Fixed `DenyAllTools` also declares that same whole-Run ceiling, so its binding
removes client and provider-native surfaces before requests are built. Per-call
verdicts continue to own ordinary authorization; a declared ceiling cannot grant.

## Consequences

- Authorization is real and uniform: every protected tool call passes a
  policy-backed gate, and the decision is committed for review.
- The ask path reuses the resume-ticket/resume machinery unchanged.
- Approval is a typed lifecycle command, never an ordinary agent message; its
  decision and tool transition are durable before any external effect.
- Tool-call recovery adds no persistence authority: all durable state remains in
  the existing `ThreadCommit` aggregate.
- The policy-verdict enum is three-valued; richer needs map onto the gate's
  `SetResult` or confirmation ticket, not new variants.
- The concrete rule policy (Claude-Code-style patterns) lives in
  `awaken-ext-permission`; the runtime owns only the gate, the ticket reuse, and
  the audit.

## References

- [INVARIANTS.md](../INVARIANTS.md) — G1, G5, G9, G21, G26.
- [permission-policy-axis.md](../design/permission-policy-axis.md) — the axis spec.
- ADR-0016 — the resume-ticket/resume machinery this confirmation wait reuses.

## Amendment 2026-10-09: names and references

- D2 and the References credit ADR-0016 for the `ResumeTicket` / resume machinery.
  ADR-0016 is durable cancellation and does not define it. The resume-ticket
  mechanism was selected in [ADR-0003](0003-deferred-work-mechanism-selection.md)
  (committed `ResumeTicket`); the type is `crates/sdk/contracts/awaken-agent-contract/src/agent/awaiting.rs:228`.
  The "Depends on: ADR-0016" header line should be read as ADR-0003.
- D4's `auto` policy exists in code as `AgentToolPermissionPolicy::Auto`
  (`crates/platform/session/awaken-session-configuration-contract/src/agent_config.rs:75`).
  ADR-0079 governs how authored policies compile; this ADR keeps only the gate,
  the confirmation wait, and the audit.

## Amendment 2026-11-09: current tool review is a committed presentation

The existing schema-sensitive projection kernel lives in
`awaken-tool-contract::sensitive`. MCP's original public paths directly
re-export it. Runtime, MCP, logs and UI therefore share the same three-marker
rule; this is not a general PII detector or a second permission policy.

At the original Requested ToolBatch boundary, Runtime captures a public review
of each uniquely resolved executable descriptor's arguments, after static and
dynamic descriptors have converged. The original raw call remains unchanged.
Review values are immutable children of that same batch, not another catalog,
ledger or execution snapshot. Missing legacy metadata remains unavailable;
current tool configuration cannot reconstruct an older proposal.
The single captured argument representation is pretty-encoded JSON text after
the canonical schema redaction. Browser display does not parse and re-encode
that text, so integers outside JavaScript's exact range remain inspectable.
ACP's Runtime-owned Host/client continuation captures through the same helper
using its actual frozen export descriptors, not a new catalog or an inferred
operation kind. Re-entering an existing batch retains its original capture,
including explicit absence on legacy rows.

ACP's attempt executor instead retains the typed permission request's
human-facing operation, content, locations and offered decision scope in its
original committed ticket. It also captures the same non-null normalized input
already published by the original ToolUse, as exact `reported_input_json` text.
Every explicit non-null value, including `{}`, `[]` and `""`, is retained.
The existing JSON codec sorts object keys recursively before that one capture;
an input key-order change cannot become a different operation under
`preserve_order`. Arrays, numeric values and text remain unchanged.
This is labelled Agent-reported input; it is not schema-redacted or a claim of
execution-schema validation. Private snapshot/catalog/context, raw output and
transport extension metadata are excluded. Agent-authored titles are labelled
as such; paths and terminal references are inert display data. The original ACP
option selector and exact call/argument resume fence still own the decision.
The resumed bool decision cannot select a different remembered scope. Its
original chosen option id, name and once/always scope must match the new
protocol offer. Changed or absent details produce wire cancellation, not base
auto-Allow or a remembered rejection. This is a narrowing of the original
executor decision; the neutral three-valued policy lattice is unchanged.
Opaque ACP may omit raw input while supplying a typed Diff or path. Equality
of two raw Null values cannot identify that operation. The existing resumed
decision retains one complete captured Operation, rather than a parallel
selected-option copy, and requires equality of its typed content, locations,
kind, title and offered choices. A regenerated wire call id is allowed; a
changed visible operation requires a new decision. The original ticket and
command identities remain unchanged, and no display fingerprint is introduced.
The original wire option selector refuses an ambiguous chosen option id, even
when duplicate rows are equal. Captured offered choices reuse that selector.
An immediate authored-policy Allow audit/observer records the policy decision;
it is not evidence that the protocol selected an offered choice. A resumed
human decision with changed, missing or ambiguous presentation cancels before
its grant observer. This amendment does not change the policy kernel or move
observer authority into a second option-selection service.

Both sources join only through the current committed Run/Thread/call/correlation
and the original ToolBatch wait validator. Review is display data, never a
reply capability. Native's explicit review selector requires the original read
and response/write grants through the existing request policy/PDP chain. Flow
independently enforces its original `run.steer` chain at its selected public
projection. CapturePolicy remains the telemetry/evaluation recording policy.
An unavailable review cannot authorize Approve; an explicit refusal still uses
the original current ticket and command. No new permission, queue or store is
introduced.
The actual Message source is retained even when review is unavailable, so a
positively identified current request can still be refused. Normalized Null
without typed details remains unknown. Legacy missing capture is never filled
from later history or configuration. The ticket codec checks reported input
against its original call; the current-prefix selector checks that same call
against its actual committed ToolUse. Existing read permissions already expose
that ToolUse input; current review additionally requires the response grant.

The review's original Message source is explicit. Runtime's retained-only
operation-source proof requires aligned Message/state commit coordinates and a
unique retained batch; its existing legacy transcript-coordinate fallback is
not review evidence. ACP retains the actual Message selected by its original
pending-tool producer in the same ticket commit. Managed alone encodes those
coordinates as its public tool Event id. The original Awaiting lifecycle cursor
distinguishes later requests even if a Run reuses call/correlation strings;
Thread version remains a response fence rather than a UI request identity.
