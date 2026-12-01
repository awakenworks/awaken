# ADR-0052: The Management Assistant is an Ordinary Agent in a Reserved Scope — Privilege via a Scope-Keyed Tool-Catalog Projection, Not a Special Agent Type

- Status: Accepted
- Date: 2026-07-11
- Implemented: `crates/platform/config/awaken-admin-assistant`; `ToolCatalogSource` / `ScopedToolCatalog`
  (`crates/platform/config/awaken-config-service/src/tool_catalog.rs:46,54`) wired at
  `crates/apps/awaken-control/src/component.rs:247`; `PublicationBindingReconciler`
  (`crates/platform/config/awaken-config-service/src/binding_resolver.rs:128`, implemented at `:176`)
- Amended: 2026-10-09 (reconciled with ADR-0061: the model catalog read is Workspace-scoped)
- Builds on:
  [ADR-0051](0051-tenancy-edge-aspect-one-opaque-scope-id.md)
  (tenancy is an edge aspect; one **opaque** `ScopeId` the core never interprets —
  this ADR reuses that type for a reserved **configuration namespace**, while keeping
  it distinct from the real execution Workspace, and leans on its **"model catalog is
  org/deployment-shared"** resolution for D5),
  [ADR-0047](0047-compaction-as-agent-run-and-the-context-plane-boundary.md)
  (a built-in agent — the compactor — is a **normal agent run at the same execution
  altitude**, not a privileged type; the management assistant follows the same rule),
  [ADR-0034](0034-runtime-axis-model-and-orthogonality.md)
  (protocol is a projection over the neutral core; here **tool-catalog visibility** is
  likewise a projection over the request's scope),
  [ADR-0031/0032](0032-runnable-config.md)
  (`AgentConfig --compile--> RunnableConfig`; the runtime consumes the compiled
  snapshot, not the source config)
- Relates to:
  [ADR-0043](0043-management-plane-config-credential-model-and-runtime-unaware-secret-seam.md)
  (server-owned management tools; authority lives behind the `ToolExecutor` gate, not
  on the descriptor),
  [ADR-0048](0048-iam-host-adoption-org-workspace-path-alignment-and-a2a-carve-out.md)
  D3 (management addressing via `/v1/workspaces/{ws}/…`; org resolved from the
  principal), D4 (org is cloud-only; self-hosted seeds one scope)

## Context

We want the platform equivalent of the "FAB" management assistant shipped elsewhere
in the product line (the `__admin_assistant` in `awaken-coordinator` on `origin/main` and
in the `goal` reimplementation — a right-hand-corner console helper that reads
platform capabilities, drafts and validates `AgentConfig`s, but never publishes and
never touches secrets). That crate does **not** exist on this `1.0.0-dev` branch, so
this is a **port onto this branch's architecture**, not a code move.

How the reference implementation does it, and why we should *not* copy it verbatim:

- It **hardcodes a parallel path**: `admin_assistant_agent()` synthesises an
  `AgentSpec` in Rust, binds management tools into a bespoke ephemeral
  `MapToolRegistry`, and streams a one-shot runtime that never enters the config
  store. The "specialness" is a second, private code path.
- This branch already carries a *different* bypass of its own: the built-in agents
  (`assistant`, `compactor`, `judge`, memory extractor/selector, native delegate) are
  each hardcoded as `RunnableConfig::builder(...)` in host/ext crates
  (`awaken-runtime-host/src/config.rs:182`, `awaken-ext-compact/src/agent.rs:23`, …),
  never expressed as an `AgentConfig`, never compiled or content-addressed. The
  config store serves only user configs.

The stakeholder requirement cuts against both bypasses: the management assistant must
be **authored and edited exactly like an ordinary platform agent**, must **carry
tools**, and must **auto-bind a model**. The organizing insight is therefore the
mirror of ADR-0051's: *privilege is a cross-cutting edge aspect, not a property of the
agent definition.* The assistant is an ordinary `AgentConfig`; what differs is the
**configuration namespace it lives in** and the **tools visible in that namespace** —
both resolved at the edge, both leaving the neutral core and its value objects
untouched. Its execution still belongs to a real Workspace.

Two facts about the current code make the mechanism concrete:

- The tool catalog is **global**: `advertised_tools()`
  (`awaken-runtime-host/src/config.rs:137`) takes no scope; `ConfigService.tools` is a
  single `Vec<ToolDescriptor>` and `installed` is keyed by `agent_id` only
  (`config_plane.rs:31-35`). `compile` lets any config name any tool in that global
  slice (`awaken-agent-config/src/compile.rs`), and errors `UnknownTool` on a
  name that is absent (`compile.rs:56`, fail-closed). There is **no per-scope
  visibility fence today**.
- The model catalog is **org/deployment-shared and readable from any scope**
  (ADR-0051's settled decision; `awaken-coordinator/src/resource_scope_fence.rs`).
  `compile` requires `model_binding` to be already filled (`compile.rs:82`, a plain
  clone with no default). There is **no auto-selection of a model today**.

## Decision

### D1: The management assistant is an ordinary `AgentConfig`, not a special agent type

It is authored, validated, compiled, content-addressed, published, and edited through
the **same** path as any platform agent (`ConfigService::validate/publish` →
`compile` → `RunnableConfig` → `AgentCatalog`). It is **not** an ephemeral synthesised
spec (reference impl) and **not** a `RunnableConfig::builder` hardcode (this branch's
built-ins). `AgentConfig` (`awaken-agent-config/src/config.rs`) and
`ToolDescriptor` (`awaken-runtime-contract/src/resolved.rs:183-192`) gain **no new
field** — no `origin`, no `kind`, no `audience`, no `locked`. Adding such a marker
would smear authorization onto model-facing value objects that ADR-0043 keeps
authorization-free ("authority lives behind the gate"). Privilege is expressed by
**where the config lives** and **what its scope can see** (D2, D3), not by a flag on
the definition.

Corollary: this agent's hardcoded bypass is retired in favour of the ordinary
path. The same invariant now applies to Dream, Compact, and Memory auxiliary
Agents: each has a stable ordinary Agent id, resolves a Workspace publication
first, freezes the complete executable snapshot, and uses only a built-in
fallback when no publication exists. Per-parent Memory/Compact plugin settings
may select a different auxiliary Agent id and override prompt text without
creating a private catalog or a special authoring contract.
Durable Memory extraction recovery accepts only that complete snapshot; it does
not reconstruct missing publication facts from partial persisted fields.

### D2: Its configuration home is a reserved `ScopeId`; execution uses a real Workspace

Because ADR-0051's `ScopeId` is opaque, the configuration repository can use one
reserved `ScopeId` as a platform-owned **authoring namespace** without introducing a
new Agent kind. We give the assistant this reserved configuration scope and address
its draft through the existing management rewrite —
`/v1/workspaces/{RESERVED}/config/agents/{id}` collapses to the flat config route via
`workspace_path.rs:36` and stamps the scope. This reuses the authoring, addressing,
and per-scope isolation machinery without inventing an Org-tier addressing surface.

The reserved value is **not** a resource, credential, or execution Workspace. At
publication the edge supplies two independent coordinates:

```text
configuration_scope = __admin       # draft/publication and tool visibility
execution_workspace = selected_ws   # installed lookup, resources and credentials
```

`ConfigPlane::publish_for_execution_workspace` reads and persists through the
scope-bound configuration repository, resolves the reserved tool-catalog projection,
and installs the immutable snapshot under `(execution_workspace, agent_id)`. Model
credential access is pinned for that same execution Workspace. Ordinary Agents use
the simpler path where both coordinates are equal. The installed catalog must never
be keyed by Agent id alone.

At HTTP composition, `WorkspaceScope` carries the authoring namespace and the
separate request-local `ExecutionWorkspace` carries the real publication target.
The local composition stamps its provisioned Workspace; an authenticated/cloud PEP
stamps the Workspace it already resolved and authorized. Workspace-path rewriting
may replace the authoring scope but preserves the execution target. Publishing from
the reserved namespace without an explicit `ExecutionWorkspace` fails closed;
`ConfigPlane::publish` likewise refuses the reserved namespace, so only the explicit
two-coordinate seam can install it.

This is bounded-context separation, not an authorization shortcut. The ingress PEP
still decides whether the principal may manage the reserved configuration namespace;
the configuration service receives only trusted coordinates. Resource stores and
credential adapters receive only the real execution Workspace and never receive
`__admin`, a principal, token, role, policy, or PDP decision. Self-hosted mode uses
its hidden default execution Workspace (ADR-0048 D4).

### D3: Tool visibility is a scope-keyed catalog **projection** — a `ToolCatalogSource` resolver

The management tools must be nameable **only** in the reserved scope. We express this
as a projection of the tool catalog over the request's scope, not as a field on the
tool and not as duplicated `ConfigService` instances:

```rust
// The consumer is ConfigService's compile-feed; named for that role.
trait ToolCatalogSource: Send + Sync {
    fn catalog_for(&self, scope: &ScopeId) -> Vec<ToolDescriptor>;
}

struct ScopedToolCatalog {
    global: Vec<ToolDescriptor>,   // advertised_tools() output — every scope sees this
    reserved_scope: ScopeId,
    admin: Vec<ToolDescriptor>,    // the six management descriptors (D4)
}
// catalog_for(s) = if s == reserved_scope { [global, admin].concat() } else { global }
```

- `ConfigService.tools: Vec<ToolDescriptor>` becomes `Arc<dyn ToolCatalogSource>`;
  `validate` (`config_plane.rs:72`) and `publish` (`config_plane.rs:88`) take the
  request `scope` (already stamped at the edge, `workspace_path.rs:64`) and call
  `compile(cfg, &catalog.catalog_for(scope))`.
- **The fence bites at compile time**, reusing the existing behavior: a config in a
  non-reserved scope that names a management tool hits `UnknownTool` (`compile.rs:56`)
  — fail-closed, and the tool's *existence* is not disclosed to tenants.
- `ToolDescriptor` stays pure: **visibility is catalog membership**, computed by the
  resolver per scope, not an attribute of the descriptor (consistent with D1). This is
  the same grain as ADR-0051's `ScopedConfig` decorator and ADR-0034's
  protocol-as-projection — "which tools exist for this scope" is now a function of the
  opaque scope.

**The runtime executor registry stays global.** Compile guarantees that only a
snapshot authored through the reserved configuration namespace can *name* the
management tools (an ordinary Workspace config never compiles such a snapshot). That
snapshot is installed in the explicit real execution Workspace; the reserved
namespace is not propagated into Runtime. The management `ToolExecutor`s additionally
check authority
themselves (they read only the org-shared, redacted view) as defense-in-depth. We do
**not** scope the runtime tool registry — the compile-time projection is the fence.

### D4: No sandbox — `Backend::Native`; safety lives in bounded tools behind the gate

The six management tools are bounded platform operations and never publish an Agent.
Capability/help/validation are read-only and redacted; draft mutations use the
ordinary config/environment application ports plus durable audit and idempotency. No
tool accepts arbitrary code, filesystem paths, or network destinations, so
the sandbox axis (`awaken-sandbox-local`, bwrap, `NetworkPolicy`) is a no-op for this
agent. It runs `Backend::Native` in-process. Safety is a property of the
`ToolExecutor` implementations (behind the ADR-0043 gate), not of a cage:

| Tool id | Function | Constraint |
| --- | --- | --- |
| `admin_get_platform_capabilities` | Redacted, scope-aware snapshot of the org's agents / models / providers / plugins / tools / MCP / skills | Read-only; keys/credentials/headers redacted; reads the org-shared view (D5 / ADR-0051), never crosses scope to read tenant detail |
| `admin_draft_agent` | Derive and persist an `AgentConfig` draft from operator intent | Never publishes; audited/idempotent write; output remains `published: false` |
| `admin_patch_agent` | Replace selected draft fields and validate | Never publishes; audited/idempotent write; size-bounded |
| `admin_validate_agent` | Validate a draft with the same server-side check as `/v1/config/agents/validate` | Read-only |
| `admin_draft_environment` | Author an execution-environment draft through the shared registry | Never activates a run; audited/idempotent application write |
| `admin_explain_console` | Return bounded in-console help | Read-only; no arbitrary document or network access |

There is deliberately **no publish tool** — publication remains a console action, not
an LLM tool call. The agent's system instructions are seeded in its `AgentConfig` like
any agent's; we do **not** add a locked-system-prompt / `policy_prompt`-overlay /
bespoke `AdminAssistantConfig` mechanism (reference-impl artifacts whose only purpose
was to protect a prompt that, given read-only tools, needs no protection). The org
admin authors it as an ordinary editable config.

### D5: The model is auto-bound by a first-offering resolver over the shared catalog; resolved at publish, re-resolved on catalog change

The assistant must not require an operator to hand-pick a model, yet must stay
editable. The model catalog is org/deployment-shared and visible from the reserved
scope (ADR-0051; `resource_scope_fence.rs`), so binding is possible; only the
auto-selection is missing.

- **Explicit binding mode, not a sentinel.** `model_binding` is not "empty means
  magic"; it is a two-variant value object that *names* the two intents:

  ```rust
  enum ModelBinding {
      Auto,               // resolve to a first-offering at publish (default)
      Pinned(ModelRef),   // operator's explicit choice — never overwritten
  }
  ```

  `Auto` is the default; an operator edit that picks a model produces `Pinned`. The
  variants give "auto by default, editable to override" in one field — no parallel
  config — while revealing the intent at the type level (no reader has to know that an
  absent value carries behavior). `compile` still requires a *concrete* model (it reads
  the resolved `RunnableConfig`, not this source field), so `Auto` must be resolved to a
  `Pinned`-equivalent before compile — which is exactly what the resolver does below.
- **Resolver.** For `ModelBinding::Auto`, a `ModelResolver` selects the **first
  provider-backed (non-scripted) offering** from the `ProviderCatalog`, reusing
  config-resolver's existing "first offering" semantics
  (`awaken-config-resolver/src/lib.rs:96,120`). The remaining provider-backed offerings
  fill `model_candidates` (`config.rs:46`), giving the engine's existing pool-failover
  (`awaken-runtime/src/engine/mod.rs:567,625`) something to fall back to at run time.
  `Pinned(m)` resolves to `m` untouched. If no provider-backed model exists, resolution
  fails **loud at publish** with a 409 ("configure and publish a model first").
- **Placement: publish-time.** Resolution runs in `ConfigService::publish` *before*
  `compile` (which requires a concrete binding, `compile.rs:82`), so the stored
  `RunnableConfig` is self-contained, content-addressed, reproducible, and fails at
  configuration time rather than at first use. This keeps the resolver entirely in the
  config plane and off the run/activation path.
- **Freshness: one explicit reconciler port, not a scattered hook.** The one place this
  design bends simple design is that an `Auto` binding resolved at publish can go stale
  when the model catalog changes. We converge that concern into a single named seam
  rather than an ad-hoc callback:

  ```rust
  // Catalog writes use the fixed configured set. Worker observation changes use
  // the all-scope branch. Both re-publish through the ordinary ConfigService
  // path; Pinned bindings are skipped (an operator pin is authoritative).
  trait PublicationBindingReconciler: Send + Sync {
      async fn reconcile(&self) -> Result<usize, String>;
      async fn reconcile_all(&self) -> Result<usize, String>;
  }
  ```

  ADR-0069 broadens this same port with an all-scope operation for Worker
  observation changes; it does not introduce an ACP-specific reconciler.

  This gives the staleness recovery **one testable home** with an explicit contract for
  *who triggers it* (authority-change event paths), *what it touches* (only
  policy-bound configs in the selected set or enumerated scope), and *how
  failure surfaces* (an error the caller logs/retries —
  a failed reconcile leaves the last good published binding in place, never a broken
  one). It is idempotent (re-resolving an already-current `Auto` is a no-op by content
  address) so a retry loop is safe. The bounded staleness window is the interval between
  the catalog write and a successful `reconcile`.

  Rejected alternative — run-time resolution (resolve `Auto` at each activation): it is
  "live/self-healing" but pushes resolution into the run path (which today assumes an
  already-concrete binding), fails at run time instead of publish, and yields
  non-reproducible artifacts. Only warranted under strict real-time model churn, which
  is not our posture.

### D6: Access control by `Authority::covers`; no reserved-id guard; audit every change

Tenants are kept out of the reserved scope by the **existing** ingress reconciliation:
`resolve_scope` + `Authority::covers` (`awaken-tenancy/src/lib.rs:178-202`) — a narrow
tenant token's authority does not cover the reserved scope, so it cannot select it via
path or domain (a narrow token cannot widen via path/domain, tested at
`tenancy/lib.rs:253-281`). No bespoke reserved-id blocklist is needed. Every management
tool invocation is already durable Runtime history (`ToolCall`/`ToolResult`). Mutating
tools additionally emit a secret-free change record (target `awaken::admin_audit`) and
atomically pair the business write with a Runtime-owned `run + step + call` operation
identity. Read-only capability/help/validate calls do not enter the config-store
idempotency path.

The durable identity is the exact `(scope, tool, call_id)` tuple. Neither tool
names (including `http:METHOD:path`) nor Runtime operation IDs exclude colons, so
delimiter concatenation is not an identity codec. Config-owned V11 migrates both
published schema histories from the record's coordinates, preserving content,
commit state and creation time. The original `awaken.config` bundle owns this
append; the existing convergence receipt remains only a seal. No legacy-key
dual read or parallel audit store survives migration. Database constraints bind
the tuple index to the record and reject malformed records/commit flags. Invalid
history fails migration and requires repair from authoritative evidence; it is
never guessed or silently converted to success. Upgrade Control writers together:
the old key layout is not a supported mixed-version write protocol.

The domain's `ManagementAuditRecord::admit_write` is the one business admission
decision. Adapters read the exact row under the existing transaction fence, decode
its closed state, and either reject, replay without writing, or atomically commit
config/effect-journal/audit. Begin uses unique-key conflict arbitration and typed
record equality in both backends. Kani proves the scalar admission classes;
backend tests and the AuditCommit model do not prove arbitrary SQL, network
effects, or cross-store atomicity.

Cross-store binding completion consumes `ManagementEffectReceipt`, minted only
from an exact positive-revision resource readback and carrying its Workspace and
complete effect. The SQL adapter compares the current journal payload and deletes
it within one transaction fence. Completion returns whether that exact row was
retired; missing or replaced work is a no-op, not a successful new completion.
This prevents a delayed reconciler from deleting a later effect sharing the same
Agent key. Enqueue cannot overwrite a different pending effect, and both adapters
use the same typed content/index decisions. There is no key-only completion port
or second resource queue. Database/target-repository durability remains explicit
TCB; the receipt is not a cryptographic proof of external storage behavior.

## Consequences

Positive:

- One authoring model. The management assistant is validated/compiled/edited by the
  same `ConfigService` path as any agent; the reference impl's ephemeral parallel path
  and this branch's `RunnableConfig::builder` bypass are both avoided for it.
- Neutral core and its value objects are untouched — no `origin`/`audience`/`locked`
  field; privilege is an edge projection (scope + tool catalog), consistent with
  ADR-0051 (tenancy) and ADR-0034 (protocol).
- No new tenancy tier and no new resource: the reserved value is a configuration
  namespace only. Runtime resources, credential access, and installed lookup use the
  explicit real Workspace selected at publication.
- No sandbox surface to build or reason about; safety is localized in six bounded
  tool executors behind the existing gate and audited application ports.
- Model binding is zero-touch for the operator yet fully editable, reproducible, and
  fails loud at configuration time. Its two intents are named at the type level
  (`ModelBinding::{Auto, Pinned}`), not encoded as a magic absent value.
- The one place the design bends (freshness of an `Auto` binding after a catalog
  change) is isolated behind a single named port (`PublicationBindingReconciler`) with an
  explicit trigger/scope/failure contract, rather than a diffuse hook — so the bend has
  one testable, reason-about-able home.

Costs (accepted):

- `ConfigService` gains a scope parameter on `validate`/`publish` and swaps its fixed
  `tools` vec for a `ToolCatalogSource`. This is the price of making tool visibility a
  function of scope; it is small and localized.
- The model-catalog write path must call `PublicationBindingReconciler::reconcile` to
  avoid a stale `Auto` binding — a bounded staleness window between the catalog write
  and a successful reconcile (accepted per D5; idempotent + `Pinned`-skipping, so a
  retry is safe; the run-time alternative was rejected).
- One reserved configuration-scope constant to seed and document, plus an explicit
  execution-Workspace argument at the exceptional Admin publication/reconcile seam.

## Alternatives considered

- **Copy the reference impl (hardcoded `AgentSpec` + ephemeral private registry).**
  Rejected: a second code path, not editable as an ordinary agent — contradicts the
  stakeholder requirement (D1).
- **Add `AgentConfig.origin` + `ToolDescriptor.audience` marker fields.** Rejected:
  smears authorization onto authz-free, model-facing value objects; `origin`
  (provenance) would be overloaded to drive editability, tool admission, and run authz
  at once (D1). Catalog membership (D3) expresses the same fence without a field.
- **Two `ConfigService` instances (management vs tenant), each with its own catalog.**
  Rejected: structural duplication (`installed` maps, routing-by-instance) where a
  scope-keyed resolver is one port and one place to reason about visibility (D3).
- **Scope the runtime tool-executor registry too.** Rejected as redundant: the
  compile-time projection already prevents any non-reserved snapshot from naming the
  tools; executor-level authority is kept only as defense-in-depth (D3).
- **Invent an Org-tier addressing/authz surface for the assistant.** Rejected:
  unnecessary given opaque `ScopeId` — a reserved scope addressed via the workspace
  rewrite is mechanically identical and far cheaper (D2).
- **Run-time model resolution.** Rejected for our posture (D5) — non-reproducible,
  fails late, touches the run path.
- **Give the agent a sandbox / dedicated OS workspace.** Rejected: wrong axis for a
  trusted, read-only, in-process agent (D4).

## Migration (slices, each independently green, no stubs)

- **S1** — New crate `crates/platform/config/awaken-admin-assistant`: the six `ToolExecutor`s
  (bounded / redacted / never-publish) and their six `ToolDescriptor`s, plus
  the seeded instruction text. Add the crate to `check_crate_boundaries.py`
  metadata-derived crate dependency rules.
- **S2** — `ToolCatalogSource` trait + `ScopedToolCatalog`; `ConfigService.tools` →
  `Arc<dyn ToolCatalogSource>`; thread `scope` into `validate`/`publish`
  (`config_plane.rs:72,88`); inject `ScopedToolCatalog { advertised_tools(...),
  reserved_scope, admin_descriptors() }` at assembly (`server-local/src/lib.rs:1321`).
  Test: reserved scope compiles a config naming the admin tools; a non-reserved scope
  with the same config gets `UnknownTool`.
- **S3** — Introduce `ModelBinding::{Auto, Pinned}`; seed the assistant as an ordinary
  `AgentConfig` (locked-free, instructions + `tool_ids` = the six tools +
  `ModelBinding::Auto`) in the reserved scope; publish it through the ordinary path so it
  lands in `AgentCatalog` as a compiled `RunnableConfig`; `Backend::Native`, no sandbox.
  Retire this agent's builder bypass. Test: `Pinned` survives publish untouched.
- **S4** — `ModelResolver` (first-offering for `Auto`, pass-through for `Pinned`,
  `model_candidates` fill) run in `publish` before `compile`; 409 when no provider-backed
  model exists. Then `PublicationBindingReconciler` called from the model-catalog write
  path: re-resolves `Auto` assistants, skips `Pinned`, idempotent by content address.
  Test: a catalog change re-publishes an `Auto` assistant to the new first-offering and
  leaves a `Pinned` one unchanged.
- **S5** — Reserved-scope access via `Authority::covers` (no bespoke guard);
  Runtime `ToolCall`/`ToolResult` history for every invocation,
  `awaken::admin_audit` plus atomic config-store identity for mutations; management
  `ToolExecutor` authority check as defense-in-depth.

## Amendment 2026-10-09: reconciled with ADR-0061

The Context and D5 say the model catalog is org/deployment-shared and readable from
any scope. [ADR-0061](0061-selectable-identity-and-platform-managed-resource-scopes.md) (2026-09-09 amendment) changed that: an endpoint may be owned
by one Workspace, and publication resolves models against
`ProviderCatalog::for_workspace` (`crates/apps/awaken-control/src/model_publication.rs:209`).
`Auto` resolution therefore sees the shared operator/brokered endpoints plus the
publication Workspace's own, never a sibling Workspace's. The rest of D5 (publish-time
resolution, the reconciler) is unchanged.

## Amendment 2026-10-09: names and references

- `enum ModelBinding { Auto, Pinned(ModelRef) }` (D5, S3) is implemented as
  `ModelSelection` (`crates/platform/config/awaken-agent-config/src/config.rs:30`), which also has
  `Profile`, `Target`, `BackendDefault` and `BackendExact` variants. `ModelBinding` is now
  the resolved concrete struct
  (`crates/sdk/contracts/awaken-runtime-contract/src/resolved/model_binding.rs:98`).
- `ModelResolver` (D5, S4) is `ModelPublicationResolver`
  (`crates/platform/config/awaken-config-service/src/binding_resolver.rs:115`).
- D3's "ADR-0051's `ScopedConfig` decorator": ADR-0051 named it `ScopedRepo`, and it was
  never built (see the ADR-0051 supersession note). The comparison is about grain only.
- `awaken-coordinator/src/resource_scope_fence.rs` (Context, D5) no longer exists; the
  catalog scope rule now lives in `ProviderCatalog::for_workspace`
  (`crates/platform/config/awaken-model-catalog/src/lib.rs:645`).
- The reserved scope is `RESERVED_ADMIN_SCOPE = "__admin"`
  (`crates/platform/config/awaken-config-service/src/tool_catalog.rs:23`).

## Amendment 2026-11-03: read-only Skill bundle proposals

The same ordinary Assistant gains `admin_draft_skill` as a seventh bounded tool.
It returns a complete candidate bundle through the existing committed tool result;
it does not create a Skill, append a version, activate a Session or publish an Agent.
The Resources-owned `SkillBundlePreparer` port delegates to the same canonical
ingestion used by multipart imports. Control consumes that port, never a concrete
resource store or a second validator. Candidates may contain unexecuted text files
and bundle-relative paths; the D4 prohibition still applies to host paths, arbitrary
network access and execution by the management tools.

The operator describes or adjusts the Skill in the same conversation, reviews its
files in the existing Skill editor, then explicitly saves an immutable version
through the original Skills API. Existing-version edits retain `If-Match`.
Testing binds that saved version to an ordinary Agent/Environment test; drafting
alone is not execution evidence. A failed preparation returns a concrete bundle
error and changes no catalog state. A failed/unknown save keeps the candidate for
review and uses the existing version/CAS result; no model tool retries publication.

The proposal receipt is the Runtime-owned tool-call/result pair. Browser state is
an ephemeral editing projection, not a mutable Skill Draft repository. Workspace
selection, reserved tool visibility, model binding, authorization, resource
publication and durable Session history keep their existing owners.

## Amendment 2026-11-04: first-use recovery binds the current publication

A registry point-read proves presence, not that an old Assistant publication
contains the installed management tools or current model access. Before a new
Assistant Session, the Console invokes the existing trusted-Workspace `ensure`
command, reads its ordinary publication, and freezes that exact Agent version,
Environment, title and Session-create identity. An unknown create retries that
request without another ensure or publication read. Existing Sessions keep their
immutable configuration and history; they are never upgraded by this operation.
Preparation failures preserve the unsent request. The help corpus describes the
current owning pages and the read-only Skill proposal, while save, publication
and execution retain their original authorities. This adds no launch endpoint,
publication path, Session registry or model-selection policy.
