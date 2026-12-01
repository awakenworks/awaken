# ADR-0108: Bind Session Capabilities To The Exact Run Attempt

- Status: Accepted
- Date: 2026-10-28
- Amends: [ADR-0075](0075-unified-managed-session-worker-execution.md)
- Preserves: [ADR-0004](0004-plugin-factory-contributions-and-capability-bound.md)

## Context

A real parent/specialist Session exposed a false ownership rejection: fixed
coordination tools read the last claim installed in the shared Session slot,
which may legitimately belong to an overlapping child. That projection is not
an authority for the calling attempt. Model admission already bound each exact
claim through the durable execution context seam. Reading or synchronizing
another claim directory would duplicate the Dispatch authority.

The same assembly review found redundant static executors beside the semantic
Memory and Skill Session plugins for immutable publications. Generated direct
snapshots still need static binding; immutable publications need live Session
plugins without rewriting their frozen descriptors.

## Decision

### D1: Extend the existing attempt-context factory

The internal `ClaimedRunContextFactory` replaces the narrower model-gate
factory and migrates every caller. It binds the existing model gate and fixed
coordination executors to each exact attempt claim. It replaces only already
configured capabilities, never adds a primary tool to an unconfigured child.
No compatibility factory or mutable claim cache remains beside it.

| Responsibility | Owner | Composition |
|---|---|---|
| Run assignment and current owner/epoch | Dispatch | Existing immutable `RunClaim` per claimed attempt |
| Attempt wiring | `WorkerContext` | One factory over neutral `RuntimeRunContext` |
| Model admission and coordination adapters | Session executor | Bind that exact claim and primary Session identity |
| Tool contracts and operation coordinates | Builtin tools and Runtime | Existing schemas, recovery and runtime-owned source identity |
| Authorization and effects | Coordinator and Session application | Existing authenticated claim/source fence and idempotent commands |

Runtime remains ignorant of Dispatch claims. Local co-located commands retain
their original Session application boundary. Remote unclaimed tools fail closed;
they cannot borrow an installed claim or mint a successor from a requested id.

### D2: One Session tool projection

The existing `SessionToolPlugin` owns descriptor/executor identity validation
and mutually exclusive binding: generated snapshots get static executors;
immutable publications get one Session plugin. Memory and Skill callers reuse
that selection. Skill authorization gates and ACP exports are unchanged.
Fixed coordination uses the same plugin owner and the builtin descriptor
catalog; its old static executable copies are removed. Child and auxiliary
context composition removes the primary-only coordination plugin.

### D3: Preserve the command and lifetime boundaries

The sequence is claim -> build attempt context -> bind exact capabilities ->
original Session control transport -> Coordinator claim/Session/source fence ->
existing application command and receipt. A Session slot changing to another
valid Run does not invalidate the original attempt. A genuinely stale owner,
epoch, lease, foreign Session/source or child impersonation is still rejected
by the same authenticated Coordinator guard.

A cached coordination adapter keeps only a Weak Session owner. An active call
retains that original allocation until completion, error or cancellation;
idle capabilities cannot retain or resurrect it. This is lifetime protection,
not another ownership check or lease registry.

## Consequences

No durable schema, public wire contract, scheduler, permission owner or registry
is added. Internal callers migrate together; published Runtime SDK types do
not acquire a Dispatch dependency. Ordinary follow-up commands retain their
operation identities and replay behavior.

## Verification

Cause/effect rules remain attached to the owning tests: the minimal shared-slot
failure, real builtin tool invocation, per-attempt context, child and auxiliary
model requests, cached/active capability lifetimes, cancellation and signed HTTP
owner/epoch/source rejection. Semantic Memory read/write/CAS and cold rebuild,
and Brain-only Skill execution, run against both publication forms.
Source tests do not substitute for real-model recording, deployment acceptance,
physical-substrate gates or full workspace qualification.
