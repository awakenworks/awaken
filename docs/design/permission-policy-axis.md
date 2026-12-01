# Permission Policy Axis

Permission is its own runtime-facing axis. It decides whether a specific
operation may happen after the model has selected an action and before execution
or resume consumes authority.

Visibility, compatibility, health, and selection are not
authorization. They can narrow what is possible, but only the permission path can
allow a protected operation.

## Permission Flow

```text
resolved descriptor
  -> model-visible tool list
  -> model tool call
  -> normalized ToolCall
  -> ToolPermissionPolicy verdict
  -> PermissionGate / ToolGateHook
  -> GateOutcome
  -> execute, block, require confirmation, set result, or schedule
  -> staged audit/effect
  -> commit
```

The permission decision must happen for each protected invocation. A cached or
configured policy may provide the answer, but the runtime path still observes an
explicit `ToolPermissionVerdict`. Only `Allow` reaches execution;
`RequireConfirmation` commits the ordinary closed wait/resume authority. The
gate-only `SetResult` and `Schedule` outcomes do not enlarge the policy verdict
vocabulary.

The original approval ticket remains consumed on recovery. The Run's current
restriction is checked before preparing the tool domain and again before a
foreground invocation, after acquiring any concurrency permit. A refusal at
the latter boundary makes no external call and supplies no successful result
for an earlier uncertain attempt. Ownership fencing still applies immediately
before entry. External services own authorization at their own effect boundary.

## Decision Types

| Policy verdict | Gate outcome | Runtime behavior |
|---|---|---|
| `ToolPermissionVerdict::Allow` | `GateOutcome::Allow` | execute through the selected tool/backend port |
| `ToolPermissionVerdict::Deny { reason }` | `GateOutcome::Block { reason }` | skip execution and return the typed blocked result |
| `ToolPermissionVerdict::RequireConfirmation { correlation_id }` | `GateOutcome::RequireConfirmation { correlation_id }` | commit a closed permission wait and require a typed resume decision |

`GateOutcome::SetResult` and `GateOutcome::Schedule` are final-gate outcomes,
not additional `ToolPermissionVerdict` variants. A narrower credential/resource
scope therefore maps to `Deny` or `RequireConfirmation`; it does not create a
parallel permission control path.

No decision grants unrelated authority. Permission for a tool call does not grant
credential write, config publication, provider selection, or admin action.

## Policy Inputs

The per-evaluation `ToolPermissionPolicy` input is exactly the normalized
`ToolCall` (`tool_id`, `call_id`, and arguments). The concrete policy object may
already own its configured rules and its unmatched default. It receives no Run,
Thread, backend,
credential, resource, or adapter identity. A final `ToolGateHook` separately
receives the same `ToolCall` plus the Run's read-only `Store`; that hook may
further restrict an allowed call but cannot widen the permission verdict.

Forbidden inputs are:

- raw public DTOs;
- route-local auth objects in runtime core;
- secret material;
- local absolute paths as authority;
- provider health as an authorization grant.

Typed MCP toolsets keep their source default and exact overrides until the
concrete tool invocation is known. `AgentBindings::tool_policy` resolves the
matching source and calls `ToolsetPolicy::policy_for`: an exact override replaces
the source default. `RuleBasedToolPermissionPolicy` inserts only that resolved
exact decision into its ordinary rule fold. A disabled source default must not
be flattened into a wildcard deny that also matches explicitly enabled tools.
An explicit authored deny rule always wins: there is one ambient posture (the
unmatched `default_behavior`, which a toolset's own default compiles into) and
no second axis that can short-circuit the rule scan ahead of a deny. Closed
Agent-tool membership continues to be projected by the host from its canonical
roster. A leaf backend's own session modes and config options are relayed
opaquely and never reach this evaluator.

## The `auto` Policy

`auto` is a *deferral*, not a decision: the author asks the platform to judge
each call. It therefore never enters the rule vocabulary (a rule states a
decision) and is resolved in one fixed position:

1. a matching `deny` rule — absolute;
2. otherwise the most specific matching authored rule;
3. otherwise, if the call's authored policy is `auto`, the injected
   `AutoPermissionEvaluator` — `Allow`, `Deny`, or `Indeterminate`, the last of
   which is the same ask an `always_ask` policy produces;
4. otherwise the ambient `default_behavior`.

An evaluator only fills a silence; it can never overrule an instruction the
author stated. Two host defaults are consequently withheld from members the
author deferred: the perception baseline emits no `allow` for them, and the
ask-by-default for controlled modifications does not rewrite them. Either one
would let a host default answer before the evaluator and make `auto`
decorative for that member.

Membership decides where the deferral is recorded. The closed Agent toolset is
expanded per member by the roster-aware host, so its `auto` members are named
to the policy up front (`with_deferred_members`). An open MCP toolset is not
expanded — its membership is whatever the server reports and may grow later —
so its default stays a live per-call lookup (`with_mcp_toolsets`). Both paths
reach the same evaluator with the same precedence.

The evaluator is injected at the composition root. The runtime tier ships
`ObservingToolEvaluator`, which allows a call only when its tool is named as
observing and otherwise reaches no conclusion; it never denies, because a
name-based classifier cannot support the claim "too risky for anyone to
approve". A deployment that can assess risk injects an evaluator that does.
The Managed wire reports the gate's recorded decision (`evaluated_permission`)
for every governed call; it is never inferred from the presence of a result.
Native `PermissionGate` and ACP consume the same `EffectiveToolAuthorization`;
neither backend owns a second evaluator or approval state.

## Permission Policy Role Catalog

| Name | Kind | Owns | Uses | Must Not Own | Failure Mode | Guardrail/Test |
|---|---|---|---|---|---|---|
| `ToolCall` | value object | normalized data for one authorization decision | tool id, call id, arguments | public DTOs, secrets, local paths | policy sees unstable or privileged input | G9, G21; tool normalization tests |
| `ToolPermissionPolicy` | policy | one `ToolPermissionVerdict` for a normalized call | configured rules and mode | descriptor visibility, backend selection, Run state, execution | selection or health becomes authorization | G9, G21; no-hidden-grant tests |
| `ToolPermissionVerdict` | closed value | `Allow`, `Deny`, or `RequireConfirmation` with its payload | policy output | gate-only outcomes, resume decisions, public error schema | denied or pending work is ambiguous | G21, G26; verdict-to-gate tests |
| `ToolGateHook` | runtime hook | final `GateOutcome` for a tool call | normalized call and read-only Run `Store` | descriptor resolution, direct commit | tool executes without the gate chain | G9, G21; no-bypass tests |
| `ResumeTicket` | closed value | exact confirmation correlation and `AwaitTarget::ToolCall { reason: ToolAwaitReason::Permission, call_id, tool }` | shared `ResumeValidator` | a second ticket type, public session state, config writes | a decision resumes the wrong call | G5, G21; resume correlation tests |
| `PermissionDecision` | closed resume value | the later operator `Allow` or `Deny` answer | `ResumeResult::Permission` | policy evaluation, tool results, free-form input | an untyped input approves a tool | G5, G21; result-kind validation tests |
| `AuditDraft` | staged fact/effect | reviewable record of the gate outcome | normalized call and gate decision | durable write outside commit | authorization cannot be explained later | G1, G21; audit commit tests |

## First Vertical Slice

1. Normalize one protected invocation as a `ToolCall`.
2. Return `Allow`, `Deny`, or `RequireConfirmation` from a
   `ToolPermissionPolicy`.
3. Project the verdict once to `GateOutcome` and gate execution through
   `ToolGateHook`.
4. Commit confirmation as a closed `ResumeTicket`, then accept only
   `ResumeResult::Permission(PermissionDecision::Allow | PermissionDecision::Deny)`.
5. Stage audit output through the normal commit path.
6. Prove visibility, health, and selection cannot grant permission.

## Guardrails

G1, G5, G8, G9, G21, and G26 in [INVARIANTS](../INVARIANTS.md).
