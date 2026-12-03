# Marketing and product-proof coverage

[`catalog.mjs`](catalog.mjs) is the sole publication catalog and evidence
classification. Story modules own their task, operation, result and handoff.
This document maps capabilities to those existing owners; it does not maintain a
second planned/executable/published list or award acceptance from source code.

A current movie requires the original `release-manifest.json`, its exact clean
source revision, passed runtime checkpoints, matching media hashes, valid caption
clocks and decoded-frame review. A passing proof, settings tour or unexecuted
script is not an accepted marketing film. Historical receipts retain their own
source identity.

## Capability owners

| Capability | Existing executable owner | Required effect and boundary |
| --- | --- | --- |
| Attachment and clarification | [Customer follow-up](flows/00-awaken-agents-overview.mjs) | Upload notes on camera, read the actual file, resolve the conflicting date and retain an unsent email in the same conversation. |
| Detailed Agent configuration | [Build and correct a reviewer](flows/02-build-agent.mjs) | Correct instructions, invalidate the old Preview, rerun the same input, review and publish the exact version. Model policy, context, limits and delegation choices belong to this revision. |
| Official SDK and public protocols | [Anthropic SDK](flows/03-connect-anthropic-sdk.mjs), [Frontend & SDK shared Session](flows/22-connect-frontend-and-sdk.mjs), [protocol proof](proofs/17-frontend-protocols.mjs) | An SDK-created Session and Console retain one committed reply; AI SDK and AG-UI share one bound durable thread visible in Console. |
| Outbound MCP Server export | [MCP Server export](flows/23-export-agent-as-mcp-server.mjs), [MCP export proof](proofs/18-mcp-server-export.mjs) | Streamable HTTP `/v1/mcp` rejects unauthenticated callers, lists only allowlisted Awaken tools, and serves typed read-only guidance. |
| Embedded Rust SDK | [Embedded Rust SDK](flows/24-embedded-rust-sdk.mjs) | External `examples/sdk-consumer` compiles offline against `awaken-runtime` and sealed `awaken-provider-genai` and passes runtime contract tests without deploying the platform. |
| Human-controlled actions | [Protected action](flows/04-human-controlled-action.mjs), [Session control](flows/07-control-session.mjs) | Approve an exact operation or end the pending run; retain original evidence and reject late writes after archive. Controlled-model stories retain their catalog label. |
| Durable recovery | [Release restart](flows/05-survive-restart.mjs) | A new process resumes the same pending Session and approval, then exposes one downloadable draft. |
| Scheduled work | [Feedback brief](flows/06-scheduled-operation.mjs) | Run a real schedule over a disclosed fixed CSV and inspect grounded counts, impact and a proposed next action. Input does not refresh automatically. |
| Memory | [Fresh-Session recall](flows/08-durable-memory.mjs) | Save preferences through bound Memory, archive, then recall and apply them in an independent Session. |
| State Machine enforcement | [Read before write](flows/09-read-before-write.mjs) | Review and publish a policy; the real Runtime denies an unread write. An allowed tool does not bypass that policy. |
| Skill procedure reuse | [Customer-writing Skill](flows/10-release-control-skill.mjs) | Review and bind the existing Skill, publish, observe its actual read, then inspect a private-safe email. Natural-language Skill creation is not claimed by this story. |
| Account-bound MCP consumption | [Customer request lookup](flows/11-account-bound-mcp-read.mjs) | Select the account, approve the real read and retain the source with a useful customer-request answer. |
| Multi-Agent collaboration | [Specialist checks](flows/12-coordinate-specialists.mjs) | Publish two named specialists and explicit budgets; require both exact child identities and actual replies before the parent email qualifies. A send receipt is not completion; arbitrary nested specialist hierarchies are not claimed. |
| Resource provenance | [Inputs proof](proofs/11-resource-provenance.mjs) | Session Inputs and realization receipts retain the exact source ids, access modes and mount paths. Separate from assuming a configured resource was actually used. |
| Startup and service access | [Startup proof](proofs/07-all-in-one-startup.mjs), [access proof](proofs/16-access-boundary.mjs) | Clean installation and readiness; separately, issue/use/revoke/refuse the same credential. Neither is a business-outcome film. |
| Additional protocol and authoring contracts | [`PRODUCT_PROOFS`](catalog.mjs) and their [proof modules](proofs) | A2A discovery, MCP export, ACP execution, Assistant authoring and tool presentation retain their own prerequisites and executed receipts. A proof command cannot confer film acceptance. |

Proof commands for Memory, State Machine, Skill and Session control forward to
the public journey rather than copying its actions. Consuming an external MCP
service and exporting Awaken's MCP surface are distinct responsibilities. The
external-consumption film does not qualify outbound MCP export.

## Explicit remaining boundaries

Evals/Datasets, real sandbox-placement policy, data-subject erasure and a signed
Webhook receiver's useful downstream delivery need their own task-shaped film
and independent effect readback. A gated page or configuration control is not
coverage. Cloud team administration, billing and Developer Key lifecycle belong
to the composing Cloud product; standalone Agents evidence cannot replace its
current deployed acceptance. Deployment modes and every protocol/provider variant
are not implied by one filmed installation.

[VIDEO_STRATEGY.md](VIDEO_STRATEGY.md) owns editorial admission;
[README.md](README.md) owns commands and prerequisites. Current public artifacts
are determined only by the original accepted manifest and media review.


## 2026-11-05 continuity audit and conversation materials

The local main comparison was frozen at `81aef316f0041989b746dd1bcd85750cf405da70`.
Its six marketing stories remain in the publication catalog and retained video
library: the original task/output semantics are not dropped by reorganizing the
navigation. `PRODUCT_PROOFS` retains all16 original proof identities; protocol,
ACP, export and infrastructure proof evidence is not relabeled as a business film.

The November5 standalone collection adds a focused route into the product; it
does not replace the earlier Memory, Skill, account-bound MCP, multi-Agent,
scheduling, state-machine, approval or pending-operation recovery topics. The
new completed-history restart lesson is different from the earlier pending
approval restart and both must remain independently reachable. Workforce's
original20 topic identities and Cloud's three topic identities likewise retain
their own admitted exports, dates and evidence boundaries in the composing
learning gallery. A new UI movie never upgrades a historical sibling's source.

| Additional capability | Existing owner reused | Coverage requirement |
|---|---|---|
| Composer materials and conversation references | [Conversation materials](flows/21-conversation-materials.mjs), original Files and Managed message document/image sources | Create visible source discussion, upload notes on camera, explicitly select earlier messages, verify a useful combined answer, then remove the current input while preserving the submitted message's immutable File references and source link. The quote is a readonly snapshot, not automatic synchronization. |

The named `conversation-inputs` collection is only this additional task. The
original full-catalog gate still applies to every original topic; neither its
existence nor a focused capture claims that all historical movies were retaken.
Main's more recent credential-issuance UX can be borrowed without reverting the
persistent authoring conversation, focused editor, readable full-value review
or shared resource/authorization owners. Backend permission-policy changes must
retain their own integration and runtime evidence rather than copying new prose
into an older server and asserting that the authority changed.

The recording-only trajectory adapter now has a separate historical-rendering
proof. It preserves the actual UI protocol and feeds the first text-only Managed
conversation through the existing SessionLog; it is not another runtime or a
replacement for the task-shaped live films. The prior 43 cross-product topics
have no full archived stream in their admitted media directories. They remain
reachable with their original dates while fresh recordings acquire a reusable
private trace. Uploads, connector operations, publication, credential lifecycle,
pending-operation recovery and Cloud acceptance still require their own real
execution evidence.
