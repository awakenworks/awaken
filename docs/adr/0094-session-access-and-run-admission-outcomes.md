# ADR-0094: Session Access Is One Typed Verdict; Run Admission Outcomes Are Classified

- Status: Accepted
- Date: 2026-10-25
- Amended by: ADR-0102 (D3 splits determinate not-admitted from undecided)

## Context

The Session execution acceptance checklist recorded four product gaps that
share two causes.

1. **Ownership was decided in several places, and its result was not carried.**
   The Managed route checked the owner, `application_guard` resolved the
   application binding, and some application entrypoints checked again while
   others (the Event append) trusted their caller. Each check returned a
   different answer, and a check that passed handed on only a bare
   `session_id`. One owner-scoped admission also combined *authorize* and
   *create*: an unknown id created a Session, a foreign id answered
   "not found", so the two were distinguishable.
2. **A Run admission refusal had no durable classification.** The Run
   reservation precedes the Session activity CAS. When the CAS refused or
   failed, nothing recorded which, so reservation repair (`RecoverOrAdmit`)
   later admitted a Run whose caller had been told it was refused.

The application grant already makes the public application protocols safe:
`application_guard` maps every client thread alias through a server-issued
binding to an existing Managed Session and answers an unbound alias with the
same 403 whether or not a Session exists. The gaps are in the in-process
application API behind it.

## Decision

### D1 `SessionAccess` is the only owner-scoped input

`awaken-session-application` defines `SessionAccess { owner_scope, session_id }`
with private fields. It is minted only by `SessionRootReads::authorize`, which
reads the durable owner once:

| Durable owner | Verdict |
|---|---|
| equals the caller | `SessionAccess` |
| another Workspace | `NotFound` |
| none | `NotFound`, byte-equal to the foreign verdict |
| read fails | `Unavailable` |

Every owner-scoped command reachable outside the crate takes `&SessionAccess`:
`append_owned_session_event_batch` and its append-and-drive form (and the
`SessionEventBatches` role), `admit_owned_session_run`, `run_owned_session`,
`admit_profiled_session_run`, `resume_owned_session_run` and its streaming
form. The unscoped Event append is `pub(crate)` and serves only this crate's
reconcilers. Callers mint access at their trust boundary: the Managed route
from its authenticated Workspace, the owner-scoped Run application from the
Workspace `application_guard` stamped, and Coordinator jobs from the Workspace
of the job they own.

`close_session_event_admission` keeps `owner_scope` plus `session_id` because
it must also answer for a deleted Session from its tombstone; its live branch
uses the same `authorize` verdict.

### D2 Creation is explicit; the owner path never creates

`admit_owned_session_run` never creates a Session: a Session deleted after the
verdict answers like any missing Session. Only the single-tenant Run
application, which derives its own Workspace from the thread, keeps the
first-Run creation (`admit_or_create_session_run`, crate-private). The
application binding is the namespace of client thread aliases; no second
per-owner id scheme is introduced.

### D3 Run admission outcomes are classified

After the Run reservation is durable, the Session activity admission has four
outcomes (amended by ADR-0102 D2):

| Refusal | Durable effect | Caller answer | Reservation repair |
|---|---|---|---|
| budget boundary (definitive) | rejection receipt `managed:session-run-rejection:` in the root's idempotency index | `budget_reached` | `Rejected`, replayed by the caller's retry and cancellation alike |
| Session store refused before applying (`NotApplied`, determinate) | none | `session_run_not_admitted` (retry the same operation) | completes the admission exactly once, or deletes it on cancellation |
| Session store outage with unknown effect, or CAS conflict (undecided) | none | `session_run_admission_pending` (retry the same operation) | completes the admission exactly once, or deletes it on cancellation |

| other admission rule | none | its own class | its own class |

An undecided outcome is not a failure: the reservation repair owns its
settlement, and the same operation id is the only safe retry. A store reports
`NotApplied` only when it can prove nothing was applied; any doubt stays
`AuthorityUnavailable`, which is undecided. Not admitted still means the same
operation id, because repair may complete the durable reservation. A rejection
receipt is written only when the store is healthy; if it cannot be written the
refusal is reported as pending, which repair still settles.

A CAS lost only because the Session root advanced past the Runtime projection
that admission recovered (a finished Run's settlement landing between the next
send's projection read and its activity CAS) has applied nothing. The public
admission that recovered the projection decides it again: it recovers the
projection at the current root and retries the same operation, at most
`SUPERSEDED_PROJECTION_ATTEMPTS` times, before it answers
`session_run_admission_pending`. A prepared admission committing inside a
Dispatch admission guard cannot recover its projection there and keeps the
pending answer.

Both SQL adapters now report the existing `NotApplied` class when a failed
write has not invoked COMMIT. A COMMIT driver failure retains the existing
`AuthorityUnavailable` class. This describes one attempt, never proves an
earlier delivery absent and never authorizes quota release. The Managed error
envelope retains the existing stable Run code alongside status, type and message.

### D4 Aggregate admission applies the protocol's Thread rules

Every new Event batch passes `admit_event_batch_topology` before the root CAS:
an Interrupt names only a coordinated, still-interruptible child, and a tool
reply names the exact committed answerable ticket (current Awaiting Run,
correlation and call) of its target Thread. A new reply must carry its Thread
version and Awaiting commit; only retained legacy rows may lack them, and the
delivery fence keeps the version check.

A pure Interrupt on a budget-paused, inactive root is an accepted no-op only
after committed root/child snapshots prove no live Run and the existing full
prefix validator proves those observations remained current. Unknown or moving
sources cannot supply that result. This policy lives in the Event application;
the protocol only lowers targets and projects its result.

Every Event command uses the same canonical identity in the original Session
idempotency index. Its receipt distinguishes a retained Event batch from an
accepted no-op. Both compete with final close through the same transaction and
unique key. A no-op inserts only its receipt at the observed root revision;
it changes no root, timestamp, activity, outbox, dispatch or Run. Exact replay
returns that receipt before current budget policy, including after allowance
resumes. PostgreSQL rechecks the same receipt after acquiring its root lock
because concurrent no-ops deliberately do not advance the root revision.

The application result and Native `event_noop` close proof contain no batch or
executable event identity. Deletion retains the explicit known-empty no-op
proof through the existing owner-bound tombstone codec; legacy missing evidence
remains unknown. A no-op receipt cannot certify a root mutation or cleanup.

The new receipt-kind column is appended through the existing schema ledger;
historical rows default to their original root-mutation meaning. Event writers
must upgrade as one source/image cohort: mixed old/new Event writers are not a
supported deployment because old writers do not use the canonical Event key.

## Consequences

- A command cannot reach a Session its caller does not own without first
  holding a verdict, and the compiler enforces it outside the crate.
- Foreign and missing Sessions are one answer at the single place that decides.
- A refused Run is never admitted later; an undecided one is admitted at most
  once.
- Rejection receipts advance the root revision without a domain fact.
- Protocol adapters mint access instead of comparing owners themselves.

## Verification

The acceptance ledger binds the executed tests of T06-C01, T07-C01, T11-C02 and
T13-C03 in `docs/design/session-execution-test-acceptance/`.

## Profiled exact-Run cancellation acknowledgement

[ADR-0107](0107-exact-run-command-recovery.md) owns
`POST /v1/awaken/sessions/{id}/runs/{run}/cancel`: `SessionCoordination` checks
the original Workspace/private ownership and the `StreamingRuns` dispatch owner
verifies the row's immutable primary Session affinity. Before and after that
owner, the same Session/primary-Thread membership read used by native Run event
pages classifies committed Thread truth:

- an exact `Ended(Cancelled)` for the addressed Run acknowledges a replay
  without a second dispatch effect;
- a natural terminal is refused and never reported as a cancellation;
- a dispatch BadRequest or Conflict refusal becomes success only when a reread
  positively observes that same `Ended(Cancelled)` postcondition;
- absence, a precommit activity receipt or an unavailable read keeps the
  dispatch owner's original decision and error class.

The acknowledgement is not a terminal observation. It targets the addressed Run
even when another Run becomes current, never lowers to a Thread interrupt and
adds no queue, receipt table, durable schema or Run lifecycle transition. The
application decision table and the Coordinator route test cover these rows.

## Current approval review and access

`SessionAccess` proves durable Session ownership only. It does not prove the
caller's read or response policy grant. The opt-in `include_tool_review=true`
on existing Session execution and exact Run evidence reads therefore requires
both the original read action and that same route family's existing write/Run
create action. The original authenticated principal, acting chain and scope
feed the existing PDP; handlers do not re-authorize a reconstructed account.
Ordinary progress reads retain their permissions. A Work lease cannot
borrow this opt-in through the management guard's capability bypass.

The review is selected from the same committed prefix as its current ticket.
Only the original Runtime batch or ACP attempt-owned presentation may supply
it. Historical transcripts do not supply current approval identity or arguments.
The platform read contract deliberately breaks its former raw-ticket wire.
`SessionRunEventPage` always emits a single nullable `current_request` key and
never an executable `ResumeTicket`, private execution context, snapshot/catalog identity or
duplicate current-cursor/review fields. Closed old/new Page readers reject each
other; consumers upgrade as one pinned family without a raw fallback. Default
reads return null. The explicit selector returns current waiting metadata and
its optional captured safe presentation, all from that same committed prefix.
Text/manual-pause waits contain metadata only. Exact decimal Awaiting cursor
text preserves the original u64 coordinate before browser decoding; thread
version remains the numeric response fence and unsafe browser values refuse
response. Canonical Thread execution readers retain the complete effect ticket.
Opaque operation review may contain the exact normalized input already
published by its original ToolUse, captured once and explicitly labelled
Agent-reported. It is not a schema mask, private-ticket dump or later history
fallback; empty non-null values remain complete reported values. The original
source is retained independently of display availability for safe refusal.

The existing Session execution-evidence read wraps this same request for its
root and real coordinated children. Only Managed's existing codec derives the
public tool Event id from a proven original Message source. Default progress
does not add child-prefix IO. Native UI keeps its original basic progress query
and makes the privileged selection through that same query owner; denial or
read failure withdraws current controls without hiding ordinary viewer progress.
Old batch/ticket codecs that omit review can only lose presentation, never gain
execution or reconstruct it from mutable configuration.

The established Managed history/SSE projection remains governed by its original
Session history permissions and capture contract. Its historical tool events
are not current-approval authority. This amendment makes the two current read
surfaces safe; it does not assert that all historical tool inputs are scrubbed.
