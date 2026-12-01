# ADR-0071: Distributed Service Boundaries And Executable Agent Registration

- Status: Accepted
- Date: 2026-07-30
- Amended by: ADR-0072 (supersedes D6 only where it makes the mutable Environment definition and public CRUD Coordinator-owned)
- Amended: 2026-08-01 — static Environment ownership, Resources application
  composition, registration supervision, and durable projection high-water marks
- Amended: 2026-08-13 — projection degradation no longer removes a healthy
  serving process from Service endpoints; see Amendment A2
- Depends on: ADR-0031, ADR-0032, ADR-0038, ADR-0062, ADR-0063,
  ADR-0065, ADR-0066, ADR-0067
- Supersedes: ADR-0031 D1/D4 and ADR-0032 D1/D4 only where they require a
  process-local whole-catalog install as the publication-to-execution handoff

## Context

Before this ADR's first implementation slice, publication persisted a
`StoredPublication` and then wrote the same `ExecutableAgentSnapshot` into a
process-local catalog owned by Config Service. The Deployment adapter still
calls the ordinary Managed Session
creation command in the same process. Remote Workers already use authenticated,
claim-fenced dispatch and commit transports, but publication availability,
Deployment-to-Session launch, exact credential materialization, and per-kind
Resource access do not yet have equally explicit service boundaries.

The earlier documentation described a whole-catalog install protocol that no
longer exists in the workspace. Keeping that vocabulary would create a second,
fictional implementation path beside the actual per-Agent publication and
snapshot path.

Two alternatives were considered:

1. retain a whole-catalog install abstraction and adapt every service around it;
2. register each immutable executable Agent publication with the Coordinator and
   reuse the existing Session, dispatch, commit, credential, and Resource ports.

The second option matches the implemented aggregate boundaries, avoids a second
catalog authority, and supports both AllInOne and distributed deployment.

## Decision

### D1: Control publishes; Coordinator registers executable Agents

Control remains authoritative for Agent authoring, source revisions, compilation,
and durable `StoredPublication` history. After persistence, Control invokes one
`ExecutableAgentRegistrar::register` port with the existing immutable
`ExecutableAgentSnapshot` and its Workspace, Agent, source-revision, and
fingerprint identity.

The sole production publication write accepts that `StoredPublication` and
derives its transactional source fence from the artifact's own source revision.
Its exact durable receipt is rechecked before the registrar call; an absent,
stale, future, conflicting, or mismatched result cannot reach Coordinator. No
unfenced publication-write port or independent expected-revision input remains.

The Coordinator stores a rebuildable `ExecutableAgentCatalog` projection. A
registration is idempotent by `(workspace_id, agent_id, source_revision)`;
repeating the same fingerprint returns the existing result, while a different
fingerprint for the same identity fails closed. Older exact revisions remain
addressable and never move the current pointer backwards.

`register` is the boundary verb. `publish` remains the Control-domain action,
`projection` describes the derived data architecturally, and `upsert` may name
the repository operation. `install`, `project`, and `coordinate` are not aliases
for this boundary.

### D2: One port, local and remote adapters

AllInOne uses `LocalExecutableAgentRegistrar`. A split deployment uses
`HttpExecutableAgentRegistrar` and the authenticated
`executable_agent_registration_router`. These are transport adapters for the
same port and commands, not a second registration service or state machine.
Startup rehydration calls the same registrar; it does not maintain a second
warm-install path.

The private HTTP boundary requires a bearer token. Its client retries only
idempotent network, availability, and storage failures; validation,
authentication, and semantic conflicts return immediately.

Split Control and Coordinator bind this boundary to an explicit
`internal_bind`, separate from the public `bind`. The process assembly returns
distinct public and private Routers and never provides a merged compatibility
Router. Deployment adapters expose the internal port only through a dedicated
ClusterIP Service with no public ingress; NetworkPolicy restricts Coordinator's
private listener to Control/Management callers and Control's private listener
to Coordinator callers. Listener separation is the routing invariant, while
service authentication and NetworkPolicy are independent defense layers.

Publication success means the Coordinator acknowledged registration. A durable
publication may exist while registration is temporarily unavailable; that call
returns an availability failure and an idempotent retry registers the same
publication.

Unversioned named delegates authored in the native configuration plane are
resolved from that same scope's durable publications before validation, Preview,
or publication compilation. One Config Service resolver pins the highest
published source revision for the trusted execution Workspace; a newer unsaved
or unpublished draft is not a candidate. Explicit versions and the self/advisor
entries retain their existing meaning. Managed wire save-time normalization
still authors an explicit version before this compilation boundary.

The existing scope-bound registry exposes its publication collection through a
read adapter; it adds no table, cache, registration path or Runtime lookup.
Compilation stores the selected version in the ordinary executable snapshot,
then uses the original source CAS, durable receipt and registrar. Later delegate
publications cannot rewrite that snapshot or an existing Session. Missing,
disabled or foreign-Workspace unversioned targets fail before compilation;
publication-read failure is an unavailable dependency, never an empty catalog.

Control startup does not make process liveness depend on Coordinator
availability. The one `StaticRegistrationSupervisor` concurrently recovers Agent
and Environment registrations from their durable Control authorities, marks
readiness only after both succeed, and retries failures with bounded exponential
backoff. Its wake signal contains no work data and cannot become another outbox.

### D3: Coordinator owns Deployment and reuses the existing Session authority

`DeploymentApplication`, its public API, scheduler, repository, and lifecycle outbox are
owned by Coordinator beside Session. `DeploymentSessionLauncher` remains the one
in-process application port and carries the existing stable `deployment_run_id`.
Coordinator Session creation is idempotent by DeploymentRun identity, so recovery
after an interrupted call cannot create a second Session.

The earlier split placed the public Deployment API in Control while Coordinator
constructed a second Deployment aggregate over the same repository to run schedules.
That parallel aggregate and its private HTTP launch client/router/token are retired.
The public gateway routes Deployment APIs to Coordinator; AllInOne merges the same
local component.

### D4: Resource unification stops at the Session manifest

`InputBinding`, `ResolvedSessionResources`, and `SessionResourceManifest` remain
the common, secret-free Session input language. Materialization stays per kind:

- File uses immutable content retrieval and digest validation;
- Memory uses snapshot/read plus CAS write-back;
- Repository uses `RepositoryRealizer` and an exact credential binding;
- Skill uses an immutable versioned bundle source and remains a capability
  domain, not a generic mounted Resource lifecycle.

Distributed Workers use narrow per-kind clients. This decision adds no universal
`ResourceService`, `ResourceMaterializer`, Resource aggregate, or transport
framework. A Resource provider may be deployed separately when its data,
security, or scaling characteristics require it; Memory is the first natural
candidate.

### D5: Credential materialization stays exact and claim-fenced

The existing `CredentialMaterialResolver` contract remains authoritative. A
remote adapter carries the exact credential id, revision, access, target use,
Workspace, and allowed plaintext holder. The Session manifest never contains
plaintext. A Worker that loses its dispatch claim may not materialize, record a
receipt, or continue mutable Resource write-back.

### D6: Data ownership is enforced at composition time

Control owns Agent and Environment authoring, immutable revisions/publications,
sandbox-policy versions, IAM, credential mutation, and Data Subject
consent/accountability stores. Coordinator owns rebuildable executable Agent and
Environment projections, Deployment, DeploymentRun, Session, WorkQueue,
subject-tagged captured content, dispatch, and commit stores. Resources owns its
catalog, File/Memory/Skill data, references, purge intents, and reclamation
fences. Worker owns only ephemeral execution state and must not receive authority
database connections.

The process store bundle is split into optional Control and Coordinator groups.
Split Coordinator cannot configure or acquire Catalog, Credential, Config,
Admin, or the Control seal key; split Control cannot configure or acquire
Session/Deployment or Resources content stores. `ResourceAuthorities` owns the
existing `ResourceCatalog` implementation together with its per-kind ports, so
Coordinator may mount the component without borrowing Control's Admin store.

Coordinator-to-Control calls cross one authenticated application boundary:
`ManagementAuditRepository` preserves the existing audit state machine,
`SessionCredentialSource` returns only secret-free credential access pins, and
`LifecycleFactDelivery` delivers the existing durable lifecycle-outbox fact.
AllInOne injects local implementations of the same ports. The HTTP adapter owns
serialization, authentication, and bounded idempotent retry only; it owns no
business state. Authentication precedes handler dispatch, so a rejected request
cannot mutate an authority before returning 401.

Coordinator model discovery is derived from
`ExecutableAgentInventorySource`, the same current immutable registrations used
for Session resolution. It does not reopen Control's mutable model or credential
catalogs merely to populate `/v1/models`.

Environment is a static Control aggregate. `awaken-environment-contract` owns
`EnvItem`, exact revisions, the selected sandbox-policy reference, and the
`EnvironmentDefinitionQueries`, `EnvironmentDefinitionStore`, and
`EnvironmentRegistrationOutbox` roles over one physical authority backend. Public definition and policy routes plus the Admin Assistant call
the same `EnvironmentApplication`. `EnvironmentRegistrationDelivery` registers each committed revision through
`ExecutableEnvironmentRegistrar`; split deployment uses authenticated HTTP and
AllInOne uses a local adapter. Coordinator stores only the rebuildable exact/current
projection and WorkQueue, and converges the healthcheck after registration.
Archive/delete preserves terminal Control history, withdraws current executable
availability, and removes queued work. `environment_db` therefore belongs to the
Control store group; Coordinator rejects it before store acquisition.

Resources has one application composition. `ResourcesApplication` derives the
single `FileApplicationService` and purge scheduler from one canonical
`ResourceAuthorities`; the public File/Memory/Skill router and Runtime artifact
harvesting consume those same ports. Coordinator may co-deploy and mount this
component, but does not acquire its database authority. A separate Resources
process can be introduced only with authenticated claim/grant ports that preserve
the existing dispatch fence; sharing the Coordinator dispatch database is not an
acceptable split.

Data Subject is Control-owned; captured runtime content is Coordinator-owned.
Control builds the only `RepoDataSubjectResolver`, persists its erasure-process
checkpoints, and owns the public consent/erasure API. Coordinator installs its
own durable captured-content adapter into Runtime and reads consent once per
attributed Run through `DataSubjectConsentSource`. The reverse erasure command
uses the authenticated private Coordinator boundary and invokes the one
Coordinator erasure application, which fans out to captured telemetry and the
configured portable ACP session store. Each adapter persists an erasure fence
and stable receipt, preventing both late-write resurrection and receipt loss on
an ambiguous retry. AllInOne replaces both HTTP adapters with the same local
ports; neither role opens the other's database.

Control validates the one erasure checkpoint before replay or any effect:
completion requires its accountability stamp, and a stamped or completed
checkpoint must contain every currently bound target. Inconsistent decoded
checkpoints fail closed with an erasure error and remain unchanged. In particular,
binding an additional target can make an older terminal checkpoint ineligible for
replay; Control does not silently reopen or repair that checkpoint.

### D7: Projection freshness uses one durable high-water mechanism

The executable-Agent and executable-Environment command logs each append a
monotonic `command_sequence` through a deterministic versioned migration.
Coordinator replicas compare the durable maximum with their last applied cursor
at the application operation that first consumes an executable projection.
Equal cursors require no command load; an advanced authority loads only the
ordered tail. The contract-owned `ExecutableProjectionRefresh` concrete pair has
distinct typed Agent and Environment ports and no cache or cursor of its own. It
alone mints `ExecutableProjectionAdmission` after both ordered calls succeed;
Session, Deployment, and Coordinator inventory/warmup consumers enter through
that capability. The CLI only supplies the two durable domain adapters.

The shared `ProjectionRefreshDomain` owns one Tokio permit and cursor per domain.
It accepts non-contiguous database identity values but requires
the batch to reach the observed high-water. A missing or out-of-order tail, or an
authority high-water behind the local cursor, triggers complete replay through
the owning catalog state machine into a replacement projection. Managed create
and cold rehydration, Session profile creation/recovery/realization, Deployment
commands and scheduling, and Models/Dream/warmup source reads refresh before
their first catalog read, mutation, or external effect. Warm cached reads and
already-frozen hot execution do not refresh. Replay failure is unavailable and
fails before the owning effect. There is no URL predicate or HTTP middleware;
AllInOne supplies no refresh handle because registration and consumption share
the same catalog instances. Database notification may later be added only as a
hint; durable high-water comparison and full replay remain the correctness path.
Forward refresh installs the replacement before advancing its cursor. When a
restored authority is behind the private local cursor, the shared cursor owner
lowers the cursor before replacement, then restores the previous cursor if the
catalog install returns an error; this keeps the cursor from leading the visible
projection across both directions.

## Implementation Status

The decision, registration supervisor, and high-water refresh are implemented.
The canonical component inventory, request flows,
failure semantics, and verification matrix live in
[Configuration-To-Application And Request-To-Response Flows](../design/config-to-run-execution-flow.md).
Keeping that evidence in one owner prevents the ADR and implementation guide
from becoming competing status ledgers.

The enforced boundary is G45 in [INVARIANTS](../INVARIANTS.md). In addition to
the adapter decision tables, `scripts/ci/check_crate_boundaries.py` verifies
that production Worker code cannot link or acquire a Control, Coordinator,
Credential, or Resource authority store.
The same fitness rule also rejects Control/Coordinator cross-owned store fields,
unconditional Resources migration by a Control role, and a Resources component
that loses ownership of `ResourceCatalog`.

## Consequences

- The same application ports support AllInOne and distributed deployment.
- `StoredPublication` remains the single publication authority; Coordinator data
  is explicitly rebuildable.
- Control remains live but unready while either static registration domain is
  pending; lag and retry state are observable without another work store.
- Active-active Coordinator admission is constant-read when current and
  incremental when behind, with complete replay as the fail-safe.
- No whole-catalog installation track survives beside per-Agent registration.
- No Session-owned Environment definition contract or sandbox-policy binding
  table survives beside the Control aggregate.
- Deployment recovery, publication retries, claimed commits, and mutable Resource
  write-back have stable idempotency or fencing identities.
- Resource semantics remain type-specific instead of accumulating optional
  behavior in a generic service.
- HTTP and Runtime File commands share one Resources application path, and
  AllInOne does not reconstruct any of the four domain components.
- Split Coordinator no longer needs Control database credentials or the Control
  seal key; loss of the reverse Control boundary fails closed while durable
  Coordinator outbox/audit identities remain retryable.
- The service split requires boundary adapters, handlers, configuration checks,
  and tests, but no new domain model or general-purpose framework.

## Amendment A2 (2026-08-13): projection degradation preserves serving readiness

The original D2 readiness rule coupled the serving Endpoint set to recovery of
rebuildable Agent and Environment projections. That coupling is superseded.
`StaticRegistrationSupervisor` now keeps an otherwise healthy Control process
ready while it retries projection recovery with bounded exponential backoff.
Pending domains and consecutive failures are the authoritative degraded signal.

Recovery quarantines malformed historical publications individually, preserves
their immutable history for diagnosis, and continues registering valid rows.
Coordinator's existing projection remains last-known-good until an exact valid
registration succeeds. This does not add another recovery path or authority:
startup and retry still invoke the same registrar from the same durable Control
facts. The earlier Consequences statement that Control remains unready while a
static registration domain is pending is superseded by this amendment.

## Amendment 2026-11-09: model discovery preserves selectable publication identity

The public model directory must return identifiers accepted by the ordinary
Agent authoring path. Extracting only a publication's model name loses its
provider surface and executor, collapsing distinct bindings and returning an
ambiguous or wrong-runtime choice to an official SDK client.

Keep the executable catalog and durable publication history as the sole
availability/time authorities. The existing pure ModelSelection value and
Managed model-id codec move together into the existing Config registration
contract; Agent Config and Config Service re-export that one implementation.
The model directory renders the complete frozen provider/endpoint/executor
selection through this codec. It adds no model catalog, alias registry, default
source priority, mutable lookup, credential authority or new service.

Static ownership remains Config authoring/publication, Coordinator executable
availability, and the Models API's wire projection. Dynamically, a Workspace
read projects exact current bindings and their original durable publication
times, the SDK takes one returned ID, and ordinary Agent creation resolves it
through the same parser/resolver. Missing publication coordinates fail the
read rather than becoming an empty or guessed model. Non-model A2A entries do
not become local inference models. Cause/effect tests cover same-named routes,
Native/ACP distinctions, encoded qualifiers, malformed history and the actual
Models-to-Agent-create round trip without Workspace headers.

The same codec distinguishes backend-owned ACP exact models syntactically:
`model;executor=acp:cli;source=backend` is `BackendExact`; ordinary selectors
retain their existing catalog `Target` meaning, including a partial ACP target.
The explicit source qualifier cannot combine with provider axes. This preserves
the published provisioning meaning without trying one source and falling back
to another when discovery or credentials fail. Partial native targets remain
valid authoring intent: catalog ambiguity/not-found is reported as its original
cause rather than an invented missing-provider executable binding error.

## References

- [Architecture overview](../design/architecture-overview.md)
- [Configuration-to-response flows](../design/config-to-run-execution-flow.md)
- [Publication lifecycle](../design/config-publication-lifecycle.md)
- [Managed Deployments](../design/managed-deployments.md)
- [Resources, Memory, Files, and Skills](../design/resources-memory-files-skills.md)
- [Credentials and Vaults](../design/credentials-and-vaults.md)


## 2026-11-09 amendment: source-owned public model references

Executable registrations remain the Coordinator's sole current/history input
for the public Models directory and Dream readiness. Their immutable Provider
references are source-owned: versioned Config references and hosted route
publication references are different valid contracts. A generic registration
reader must not reinterpret every Provider reference as Config `id@version`.

Reuse the existing catalog, publication-time history, selection value and
Managed model-id codec. Modify their one projection to accept a pure source
projector, installed once through the existing Coordinator composition seams
before its first model read. The only new boundary is that stateless projector
port; it owns no registrations, catalog, model state, credentials or router.
Standalone composition uses the canonical Config/BackendOwned/Host projection.
A hosted product projects its own immutable routing references to its existing
logical Offering coordinate and delegates other source contracts to that same
canonical projection. The source owner must not expose private route ids or
query mutable route state while rendering a frozen registration.

The selected model-publication resolver exposes that same projector as a
borrowed, pure facet. Catalog and hosted/direct wrappers forward their existing
source owner; Config Service and its Plane add no projector field or store.
Config Service adapts the existing read role by delegation; Plane callers use
its original Service reference rather than another forwarding getter.
Directory, Managed Agent policy views and Config's Auto fallback share the one
project/render/parse grammar gate over the frozen primary candidate. A non-model
primary never takes a fallback model's ID. Profile, Target and Pinned authoring
intent retain their original Config projection. Current and historical source
errors remain explicit, and cold recovery never resolves a model again.

Current and historical registrations run through the same configured projector
under the catalog's existing read lock. Their canonical public IDs determine
reachability and first durable publication time. Invalid source metadata fails
the directory rather than becoming an empty result or a guessed priority. The
public ID is then parsed by the existing Managed codec and resolved by the
existing authoring/publication owner when a new Agent is created. Existing
snapshots and execution route/credential pins are never rewritten by discovery.

The existing refresh decorator must forward the selected catalog's complete
`current_model_publications` read under its refresh admission. Rebuilding it from
`current_registrations` would discard both source projection and historical
publication time. The contract's ephemeral-fixture default is not an alternative
production read path; Models and Dream consume the same delegated owner result.
