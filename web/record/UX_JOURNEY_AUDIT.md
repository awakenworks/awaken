# End-to-end user journey and UX acceptance criteria

This checklist defines release requirements and the responsibilities that each
journey must expose. Execution outcomes belong to qualification records bound
to their actual source, build, platform and artifact; this document does not
certify a release candidate.

A capability is complete only when a person can understand the intent, perform
the operation, observe its committed effect, and recover from failure without
reading an opaque identifier. Browser, automated-contract, runtime/API and
source-responsibility observations retain their distinct scopes.

## Complete journey

| Stage | Human goal and primary UI | Backend owner/effect | Closure evidence |
| --- | --- | --- | --- |
| 1. Enter | Open Console, understand product and active tenant | suite navigation, local/cloud session, workspace context | readable Workspace, organization, and user; expired auth returns to sign-in |
| 2. Get ready | Overview readiness and next-best action | capabilities, executable models, Agent publications, Environments | each failed prerequisite links to its owning page |
| 3. Connect | Models & providers, Credentials | credential vault, provider connection, discovery, publication resolver | secret-free verified connection plus a real model test |
| 4. Build | Agent Quickstart and advanced Build sections | versioned config draft, validation, publication compiler | reviewed diff and published version readback |
| 5. Add knowledge | Skills, Files, Memory, MCP and Vault bindings | resource stores, version stores, realization manifest, secret materializer | bound version and realized Session Inputs agree |
| 6. Choose execution | Environments and Sandbox policy | environment registry, package/image plan, networking, placement | execution receipt identifies the selected Environment and boundary |
| 7. Run | Sessions and inline Agent test | managed Session application, Coordinator, Worker, model/ACP adapter | durable user and agent Events on the same Session |
| 8. Control | steer, approve/deny, interrupt, archive | event admission, permission evaluator, terminal lifecycle | committed control receipt; rejected unsafe or post-terminal work |
| 9. Observe | conversation, inputs, artifacts, integrations, trace, usage | event log, resource provenance, artifact store, observability | every displayed result links back to its Session and version |
| 10. Operate | Deployments, protocols, A2A, MCP export, Access | scheduler, Managed/AI SDK/AG-UI/A2A/MCP adapters, IAM | manual trigger/readback; token mint/revoke/deny; protocol points to same runtime |
| 11. Govern | Runtime secrets, least privilege, lifecycle notifications | Vault, token roles, signed Webhooks, user profiles, consent/erasure | secrets never echo; Webhook failures remain visible; destructive effects have durable receipts |
| 12. Recover | refresh, retry, resume, archive and failure diagnosis | durable stores, recovery scan, work lease/requeue, auth transition | refresh is safe; expired work is requeued; actionable failure state remains visible |

Anthropic's public Managed Agents vocabulary is used only for the audience-level
Agent → Environment → Session → Events journey. Awaken-specific Control,
Coordinator, Worker, publication, placement, and realization remain implementation
responsibilities and are not attributed to Anthropic.

## Coverage boundary

The main Console covers Agent authoring, Skills, Files, Memory/Dreams, Sessions,
Deployments, Artifacts, Environments, Models/providers, MCP overview, integration
protocols, signed Webhooks, A2A, Access, Vaults, Settings, and the Console Assistant. User Profiles,
consent/erasure, cloud Tunnels, aggregate audit, datasets, and Eval APIs are
backend or deployment-gated capabilities today. They must not be marketed as complete
Console journeys until a dedicated UI provides intent → operation → effect → readback.
The gated routes state this boundary instead of presenting a dead or simulated UI.

## 100 review points

### Entry, identity, tenancy and recovery

| # | Check |
| ---: | --- |
| 001 | Expired authentication clears cached product bearer |
| 002 | Any API 401 triggers one global sign-in transition |
| 003 | Refresh with an invalid session shows sign-in, not a raw error |
| 004 | Setup-token failure explains invalid, expired, and used states |
| 005 | Connection failure offers a bounded retry |
| 006 | Workspace primary label never exposes a long coordinate |
| 007 | Generated local Workspace renders as “Local Workspace” |
| 008 | Personal hosted scope renders as “Personal Workspace” |
| 009 | Organization is a readable name, not `org_*` |
| 010 | Current user is readable and account details are discoverable |

### Information architecture and navigation

| # | Check |
| ---: | --- |
| 011 | Navigation follows Control → Build → Run → Connect → Govern |
| 012 | Resource pages are grouped under Build without a duplicate route |
| 013 | Mobile replaces the dense sidebar with one grouped page selector |
| 014 | Current mobile page is selected after navigation |
| 015 | Search and sidebar share human-readable group names |
| 016 | Search matches English name, Chinese name, and workflow group |
| 017 | Empty search result explains what to try next |
| 018 | Every top-level route has one H1 and purpose statement |
| 019 | Every purpose statement includes a recommended next action |
| 020 | Unknown routes return to Overview rather than a blank shell |

### Visual hierarchy, color and typography

| # | Check |
| ---: | --- |
| 021 | Body copy is at least 14px and metadata at least 12px |
| 022 | Faint color is reserved for metadata, not required instructions |
| 023 | Dark theme is the branded default and persists |
| 024 | Light theme updates native control color scheme |
| 025 | Topbar SVGs are explicitly bounded to 16×16 |
| 026 | Accent, success, warning and danger are used semantically |
| 027 | Cards use consistent surface, border, radius and shadow tokens |
| 028 | Monospace is limited to identifiers, code, and technical evidence |
| 029 | Remote fonts cannot delay or disclose production page loads |
| 030 | Focus-visible styles remain visible in both themes |

### Responsive layout and touch

| # | Check |
| ---: | --- |
| 031 | All 17 top-level pages fit 390px without page overflow |
| 032 | All 17 top-level pages fit 768px without page overflow |
| 033 | All 17 top-level pages fit 1280px without page overflow |
| 034 | Wide tables scroll inside their card instead of clipping the page |
| 035 | Search input can shrink without wrapping labels |
| 036 | Topbar actions wrap as one deliberate mobile row |
| 037 | Mobile chrome actions have 40px touch targets |
| 038 | Mobile general actions have at least 36px height |
| 039 | Inline empty-state links are 32px, and 40px on phones |
| 040 | Floating Assistant cannot cover the last mobile action |

### Readiness and model connection

| # | Check |
| ---: | --- |
| 041 | Overview separates model, Agent publication, and Environment readiness |
| 042 | A blocked prerequisite links to the owning configuration page |
| 043 | Provider cards use display names as primary labels |
| 044 | Credential values never return in list/readback UI |
| 045 | Connect describes credential, endpoint, verification, and discovery |
| 046 | Provider verification failure preserves an actionable cause |
| 047 | Provider retry is bounded and cannot hang recording indefinitely |
| 048 | Only active executable models appear in Agent setup |
| 049 | Model test uses a fixed, reviewable prompt |
| 050 | Real-provider claims require actual response readback |

### Agent authoring and publication

| # | Check |
| ---: | --- |
| 051 | Quickstart precedes advanced options |
| 052 | Templates explain the behavior they add |
| 053 | Draft and published state are visually distinct |
| 054 | Validation errors identify the exact section |
| 055 | Review shows intended diff before publication |
| 056 | Publishing is the only activation authority |
| 057 | Existing Sessions remain pinned to their reviewed version |
| 058 | AI Assistant proposes a diff but cannot silently activate it |
| 059 | Collaboration editing starts from the Coordinator |
| 060 | Agent names are primary; IDs remain secondary evidence |

### Resources, Environments and runtime boundaries

| # | Check |
| ---: | --- |
| 061 | Files explains upload versus Agent binding |
| 062 | Artifacts explains output versus reusable input |
| 063 | Skills distinguishes instruction-only from Sandbox-required |
| 064 | Memory separates editable Store from Dream output |
| 065 | Resource version/provenance is inspectable from Session Inputs |
| 066 | Environment copy explains packages, network, limits, and timing |
| 067 | Clearing package configuration sends explicit null semantics |
| 068 | Default Environment is sufficient for the simple path |
| 069 | Vault display names are primary and credential targets secondary |
| 070 | Isolation claims require a runtime receipt, not configuration copy |

### Session execution, control and observation

| # | Check |
| ---: | --- |
| 071 | Session creation requires a published ready Agent |
| 072 | User and Agent Events persist on one Session identity |
| 073 | Streaming does not replace durable event readback |
| 074 | Human approval pauses before the protected effect |
| 075 | Denial records the reason and omits the unsafe effect |
| 076 | Interrupt produces a durable control receipt |
| 077 | Archive rejects later writes |
| 078 | Session tabs separate task, inputs, artifacts, integrations and trace |
| 079 | Child threads remain attributable to the owning Agent/version |
| 080 | Usage is shown as evidence, not confused with task progress |

### Operation, integrations and governance

| # | Check |
| ---: | --- |
| 081 | Deployment requires a published Agent and explicit schedule |
| 082 | “Run once” creates an independently inspectable Session |
| 083 | Pause/unpause/archive have distinct lifecycle meaning |
| 084 | Protocol overview chooses client type before connection steps |
| 085 | Each protocol owns its own credential and connection help |
| 086 | AI SDK and AG-UI use short-lived application tokens |
| 087 | A2A Card exposes the same published runtime truth |
| 088 | MCP export requires dedicated authentication |
| 089 | Service keys default to least privilege and show once |
| 090 | Revoked key is rejected on the same protected operation |

### Reliability, copy and release-video truth

| # | Check |
| ---: | --- |
| 091 | Work owner loss requeues rather than strands work |
| 092 | Expired Worker incarnation cannot revive by heartbeat |
| 093 | Session recovery scans preserve retryable and quarantined distinctions |
| 094 | Every page empty state supplies meaning and a next step |
| 095 | Destructive confirmations name the irreversible effect |
| 096 | English and Chinese copy express the same responsibility boundary |
| 097 | Frontend build precedes embedding in the release binary |
| 098 | Recording commands and network waits have hard timeouts |
| 099 | A publishable video proves intent → operation → effect → readback |
| 100 | Missing Docker/provider/deployment capability produces a diagnostic, never a stale MP4 |


## Release decision rule

A regression requires a source-bound diagnosis, review of affected sibling
surfaces and a causal test at the existing owner. Browser sizes and relevant
closed-loop recording chapters are selected from the affected behavior. A
successful build alone does not establish a user-journey qualification.
