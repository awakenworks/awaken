# Protocol Adapter Boundaries

This document makes public protocol adapters explicit. A protocol adapter owns a
wire contract and anti-corruption mapping. It does not own runtime execution,
config authoring, admin operations, or credential lifecycle.

## Shared Runtime Oracle

Managed Agents, AI SDK, AG-UI, A2A, and internal/native HTTP are projections of
one neutral runtime; they are not independent execution implementations:

```text
provider / ACP / MCP / remote A2A execution
                    |
                    v
       neutral committed facts and deltas
                    |
          fold / lifecycle / retry
                    |
       +------------+-------------+----------+----------+
       v            v             v          v          v
    Managed      AI SDK         AG-UI       A2A       native
```

Committed runtime and Session facts are the behavioral oracle. Adapter tests may
normalize protocol-specific event ids, timestamps, framing, and field order, but
they must preserve terminal state, durable history, error classification, and
tool/result identity. Official SDKs validate public request and response shapes;
they are wire oracles and do not replace neutral-runtime, persistence, or
recovery evidence.

## Supported Public Surfaces

| Public surface | Adapter status | Shared runtime substrate | Must stay separate |
|---|---|---|---|
| `managed-agents-runtime-protocol` | runtime/session/custom-tool compatibility | `RunActivation`, explicit direct-attempt or durable-dispatch delivery, committed facts, wait/resume | Managed Agents management endpoints, config CRUD, admin tools |
| AG-UI | UI-oriented run/event protocol | `RunActivation`, committed event projection, tool-approval/result resumption via `role: "tool"` messages (per-run `tools` and `resume` arrays are rejected fail-closed) | Managed Agents DTOs, beta headers, event names |
| AI SDK / CopilotKit-style HTTP | model/run client compatibility | submit/cancel/stream through runtime ports | provider selection or runtime-internal errors |
| A2A | remote Agent Card, message/task, status, and artifact compatibility | remote attempt over ordinary `Run`/`Thread` truth | A2A task snapshots and JSON-RPC errors |
| Internal/native HTTP | server-owned runtime API | neutral submit/control/query ports | product-specific public status names |

For owner-scoped AI SDK and AG-UI Sessions, a closed SSE response detaches only
the live observer. Clients that intend to stop the durable Run must explicitly
`DELETE /v1/ai-sdk/threads/{thread}/runs` or
`DELETE /v1/ag-ui/threads/{thread}/runs` before aborting their stream. The
existing ApplicationAccess `thread.run` grant binds either command to the
exact managed Session; an HTTP abort alone is not a cancellation receipt.
Local, connection-bound adapters still interrupt on hang-up. A2A Task
publication and `tasks/cancel` retain their separate Task lifecycle contract.

Adapters may share mapping helpers only below the public DTO layer. Public event
names, request schemas, error schemas, headers, replay ids, and conformance
fixtures remain one adapter at a time.

For browser application credentials and the external-thread-to-Managed-Session
binding, [Application authentication](../application-authentication.md) owns the
single identity and permission contract. A presentation id in an AG-UI event
never selects Runtime or grants access to a Session.

## Adapter Contract

Every public adapter must name the following mapping before implementation:

| Mapping area | Adapter owns | Runtime-facing result |
|---|---|---|
| Request decode | public DTOs, headers, beta flags, route auth | rejected request or neutral command |
| Run submit | public run/session/thread ids and input shape | `RunActivation`, then either `DirectAttemptDriver` or durable `RunDispatch` selected by the host |
| Resume/control | public cancel, interrupt, decision, custom-tool result | `LiveRunControl` for the exact local attempt, or a durable dispatch/input command |
| Client-executed tools | public descriptor/result shape | per-run client tool descriptors or tool result |
| Stream output | public SSE/event framing | projection from live stream or committed records |
| Replay/history | public replay cursor and idempotency contract | committed facts/events plus protocol replay rows |
| Error mapping | public error code and message | neutral error classified by source domain |
| Unsupported API | explicit rejection for management/product endpoints | no runtime call |

Protocol extensions stay adapter-owned and must use the host protocol's
extension point. In particular, AI SDK pre-uploaded logical Files use the
closed `data-awaken-file` custom data part; standard `FileUIPart` keeps its
hosted/data-URL meaning. The adapter may emit only a neutral File identity, and
attempt-bound Workspace authorization/materialization remains downstream.

The adapter boundary is crossed only by neutral runtime values. Public DTO structs,
public event enums, route state, auth claims, tenant objects, beta-header flags,
and public error types must not enter runtime core.

## Runtime Flow

```text
public request
  -> adapter auth and DTO validation
  -> neutral submit/control/resume command
  -> DirectAttemptDriver or RunDispatch / LiveRunControl
  -> runtime execution and commit
  -> committed facts/events
  -> adapter projection
  -> public stream, replay, or response
```

Live stream delivery may be used for latency, but committed facts remain the
source of replayable public history. If a public event describes a durable wait,
tool result, message, terminal state, or outcome, it must be reconstructable from
committed runtime truth or protocol replay rows written with the same commit.

The dynamic lifecycle is therefore one state path with several wire views:

```text
create/bind -> queued -> running -> message/tool/retry/interrupt/failure
                                      |
                                      v
                          idle / awaiting / terminated
                                      |
                              list / replay / reconnect
```

Every adapter observes the live transition and its durable projection. On
reconnect, the normalized union of list and replay must be lossless and
deduplicated by stable event, task, message, or tool identity; an adapter may not
keep a second lifecycle log to repair divergence.

## Runtime-Only Managed Agents Compatibility

`managed-agents-runtime-protocol` means:

- session/thread runtime event ingress;
- run or message submission;
- SSE/history projection;
- cancel, interrupt, decision, and resume;
- `agent.custom_tool_use` / `user.custom_tool_result`;
- optional `agent.tool_use` / `user.tool_result` for a self-hosted runner slice.

It does not mean:

- agent definition CRUD;
- model/provider/tool catalog mutation;
- credential, vault, workspace, or account APIs;
- admin assistant tools;
- publish/version-switch/draft workflows;
- product billing, quota, or deployment management.

Unsupported management endpoints should fail before runtime ports are called.

## Conformance

Each public adapter needs adapter-owned conformance fixtures:

1. request-to-activation mapping;
2. committed facts to public event projection;
3. replay from committed facts and protocol replay cursor;
4. public error mapping for at least one runtime, config, permission, dispatch,
   and environment failure;
5. negative tests proving unsupported management endpoints do not call runtime or
   config write ports;
6. leak tests proving public DTO vocabulary does not appear in runtime contracts.

The corresponding executable test owns its causes, effects, constraints, and
decision rule in comments beside the case. Shared deterministic fixtures may
drive several adapter projections, but each public wire keeps one adapter-owned
request, event, replay, and error assertion. Fault/restart cases assert durable
history as well as the live response. Cross-protocol cases compare normalized
facts rather than protocol-specific frame layout.

Live-provider lanes are smoke evidence only. Authentication, quota, network, and
model-behavior failures are classified separately, and a provider pass cannot be
the sole evidence for local persistence, sandbox, lease, security, deployment,
or injected-fault behavior.

## First Vertical Slice

For a new adapter, implement only this first slice:

1. one submit endpoint that produces `RunActivation`;
2. one stream projection from committed events;
3. cancellation through `LiveRunControl` for a local active attempt or the durable dispatch control service;
4. one wait/resume fixture if the protocol supports client tools;
5. conformance snapshots for request, event, replay, and error mapping.

## Guardrails

G10, G19, and G26 in [INVARIANTS](../INVARIANTS.md).

## MCP HTTP relay responses

The direction-neutral `awaken-mcp-wire` crate owns MCP HTTP header vocabulary
and the response header projection shared by Worker and deployment transport
adapters. The relay preserves upstream session identity, protocol version,
content type, authentication challenge, retry and cache semantics. It never
forwards connection-level framing, cookies, or arbitrary upstream headers.
An upstream MCP session id remains upstream-owned transport data: no Awaken
Session, route mapping, or persistence authority is added for it.

The shared Host MCP fixture exercises both stateless and stateful upstreams.
A stateful upstream returns its session id at initialization and rejects
subsequent requests without that same id. This is required regression evidence
for transparent authenticated relay transport. Optional live-provider tests are
explicitly ignored in ordinary runs; selecting one for qualification requires
its credentials and fails when they are absent. Such a test alone does not
prove isolated ACP reachability or deployment-specific no-bypass networking.


### Hosted Environment authoring clients

Native Environment and sandbox-policy request DTOs remain owned by
`awaken-protocol-awaken`. Their existing server decoders are also serializable
public client contracts, so Hosted consumers reuse the exact types rather than
maintaining another JSON schema or registry. Policy creation still chooses the
initial version on the server; Environment creation atomically binds that exact
policy through the existing `EnvironmentApplication` command, receipt and
registration delivery. Workspace scope and stable command identities remain
explicit. Making the wire values reusable adds no authoring or execution authority.
### Scoped native dispatch observation

The lower Session application contract owns the neutral observable vocabulary
and scoped query port. Dispatch remains the sole owner of leases and physical
attempts. Its neutral
read role projects admission pending, admitted, recovery pending or unavailable
from the current row, exact physical identity and store-clock claim guard.
A second physical read fences a changed attempt; a Claimed/Running label alone
never means admitted. This is a read projection, not execution/stop permission.

The existing profiled Session owner and exact Run membership read run before
the new `/v1/awaken/sessions/{id}/runs/{run}/dispatch` projection. The Coordinator query composition binds the Session application's original
Run membership port and its verified canonical Dispatch source. The native protocol owns only scope/
path decoding, HTTP status and JSON projection. Native Coordinator composition mounts the same read for both
standalone and Cloud. Embedded and Hosted Flow consume this one projection;
neither persists another phase, polls Kubernetes or creates recovery authority.
Dependency failures stay unavailable; foreign coordinates reject before a phase
is returned. Existing Run event pages and their wire shape stay unchanged.
