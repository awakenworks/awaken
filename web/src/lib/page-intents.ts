// @formal surface requirement=product.admin_console.console_workflows
// @formal reason: Page intent decoding controls console workflow presentation and remains browser-owned.
import { text as uiText } from "../i18n";
import { NAV } from "./navigation/paths";

export interface PageIntent {
  readonly title: string;
  readonly description: string;
  readonly outcome: string;
}

export const TOP_LEVEL_PAGE_INTENTS: Record<string, PageIntent> = {
  overview: {
    get title() { return uiText("Set up, run, and verify an Agent"); },
    get description() { return uiText("Use the readiness checks and five-step journey to move from a connected model to a verified Session and a runnable application integration."); },
    get outcome() { return uiText("Start with the first readiness item that needs attention."); },
  },
  quickstart: {
    get title() { return uiText("Start a new Agent"); },
    get description() { return uiText("Describe the Agent you want, or pick a starting point. You land in the editor with a draft; nothing runs or is published until you review it."); },
    get outcome() { return uiText("Pick the starting point closest to the work, then finish naming, model, environment, and the first task."); },
  },
  agents: {
    get title() { return uiText("Create, adopt, or connect an Agent"); },
    get description() { return uiText("Run Agent applications behind one durable, self-hostable service. Each publication fixes the instructions, model, capabilities, resources, permissions, and execution policy used by new Sessions."); },
    get outcome() { return uiText("Start with the work the Agent must finish. Test the draft in Preview, then publish only the version your team has reviewed."); },
  },
  skills: {
    get title() { return uiText("Skills"); },
    get description() { return uiText("Publish reusable instructions and supporting files that Agents can load when a task needs them. The Sandbox badge tells you whether execution is required."); },
    get outcome() { return uiText("Create a simple instruction-only Skill, or import a complete Skill folder."); },
  },
  files: {
    get title() { return uiText("Files"); },
    get description() { return uiText("Upload reusable input files for this Workspace. To make a file available during a run, bind it to an Agent under Build → Knowledge."); },
    get outcome() { return uiText("Upload an input, then attach it to the Agent that needs it."); },
  },
  memory: {
    get title() { return uiText("Memory"); },
    get description() { return uiText("Manage durable Memory Stores and Dream consolidation runs. Stores keep editable content across Sessions; Dreams create separate outputs for review."); },
    get outcome() { return uiText("Open a Store to edit content, review history, run Dreams, or configure automation."); },
  },
  sessions: {
    get title() { return uiText("Sessions"); },
    get description() { return uiText("Give a published Agent real work, then keep its conversation, inputs, outputs, tool evidence, controls, and recovery state together in one durable Session."); },
    get outcome() { return uiText("Create a Session after its Agent and model show as ready."); },
  },
  deployments: {
    get title() { return uiText("Scheduled runs"); },
    get description() { return uiText("Turn recurring work into a standing operation. Every scheduled or manual trigger creates an inspectable Session with its own result and evidence."); },
    get outcome() { return uiText("Choose an Agent and schedule, then use Run once to verify the deployment."); },
  },
  artifacts: {
    get title() { return uiText("Artifacts"); },
    get description() { return uiText("Review and download files produced by Sessions. Artifacts are read-only outputs; reusable inputs belong under Files."); },
    get outcome() { return uiText("Open the producing Session when you need the conversation and execution context."); },
  },
  environments: {
    get title() { return uiText("Environments"); },
    get description() { return uiText("Control where Sessions run and which packages, network access, resource limits, and Sandbox timing they receive."); },
    get outcome() { return uiText("Use the local default for simple runs; create a dedicated Environment when isolation or packages differ."); },
  },
  models: {
    get title() { return uiText("Models"); },
    get description() { return uiText("Choose a model and its access source for your Agent."); },
    get outcome() { return uiText("Choose a source explicitly. Publication verifies its account and execution capabilities; selecting a model does not publish the Agent."); },
  },
  mcp: {
    get title() { return uiText("MCP servers"); },
    get description() { return uiText("Configure MCP servers, choose a credential account, and test the connection or a real Agent session."); },
    get outcome() { return uiText("Choose a server and account, check its connection, then use it in an Agent."); },
  },
  protocols: {
    get title() { return uiText("Developer integrations"); },
    get description() { return uiText("Choose how trusted services, applications, and other agents call the same published Agent runtime, with the correct token type for each client."); },
    get outcome() { return uiText("Prove the Agent in a Session first, then copy the integration pattern for your client."); },
  },
  webhooks: {
    get title() { return uiText("Webhooks"); },
    get description() { return uiText("Send signed lifecycle notifications from Awaken to a trusted backend. Each endpoint owns its event filters, one-time signing secret, and durable delivery state."); },
    get outcome() { return uiText("Create an endpoint, copy its secret once, verify a real delivery, and monitor failures here."); },
  },
  a2a: {
    get title() { return uiText("A2A federation"); },
    get description() { return uiText("Inspect this deployment's published Agent Card and the endpoints that let other A2A agents call it."); },
    get outcome() { return uiText("Load the public Agent Card and verify its advertised protocol and message endpoints."); },
  },
  access: {
    get title() { return uiText("Access keys"); },
    get description() { return uiText("Create and revoke Workspace-scoped service API keys for trusted backends. A new key is shown only once and must never be placed in browser code."); },
    get outcome() { return uiText("Create a dedicated expiring backend key, copy it once, then return to Developer integrations."); },
  },
  vaults: {
    get title() { return uiText("Runtime secrets"); },
    get description() { return uiText("Store credentials used by tools, MCP servers, and Sandbox processes. Model provider keys are managed separately under Models."); },
    get outcome() { return uiText("Create a clearly named Vault category, then add credentials of the matching runtime type."); },
  },
  permissions: {
    get title() { return uiText("Permissions"); },
    get description() { return uiText("Configure how Auto tool permissions are evaluated across this Workspace, add 0ms deterministic or AI semantic guardrails, set per-Session override ceilings, and simulate decisions before saving."); },
    get outcome() { return uiText("Choose an evaluation tier, add guardrails for sensitive commands or files, then test your draft in the dry-run simulator."); },
  },
  telemetry: {
    get title() { return uiText("Telemetry & privacy"); },
    get description() { return uiText("Tighten how much prompt, reply, and tool content is recorded for Runs in this Workspace, bounded monotonically by the deployment ceiling."); },
    get outcome() { return uiText("Keep Structured for operational metadata without raw prompts, or select Off for strict privacy compliance."); },
  },
};

const DYNAMIC_PAGE_INTENTS: Array<[RegExp, PageIntent]> = [
  [/^\/w\/[^/]+\/agents\/new$/, {
    get title() { return uiText("Create Agent"); },
    get description() { return uiText("Start with the outcome this Agent must deliver. Choose its model and Environment, test the complete draft without saving it, then add only the authority the work needs."); },
    get outcome() { return uiText("Preview the decision or artifact first. Publish only after the review matches the intended responsibility boundary."); },
  }],
  [/^\/w\/[^/]+\/agents\/[^/]+$/, {
    get title() { return uiText("Edit Agent"); },
    get description() { return uiText("Change the draft, validate it, test it, and publish only after the review shows the intended differences."); },
    get outcome() { return uiText("Draft edits do not change existing Sessions or the published version until you publish."); },
  }],
  [/^\/w\/[^/]+\/sessions\/[^/]+$/, {
    get title() { return uiText("Session details"); },
    get description() { return uiText("Continue or interrupt the run, then inspect the exact inputs, artifacts, integrations, and trace behind its conversation."); },
    get outcome() { return uiText("Use Chat for the task; use the other tabs when you need evidence or diagnosis."); },
  }],
  [/^\/w\/[^/]+\/memory\/dreams\/[^/]+$/, {
    get title() { return uiText("Dream details"); },
    get description() { return uiText("Review what a Dream used, what it produced, and how the output differs from its source before attaching that output to an Agent."); },
    get outcome() { return uiText("Open the output Store and review its content before choosing Use in Agent."); },
  }],
  [/^\/w\/[^/]+\/assistant$/, {
    get title() { return uiText("Ask the Console Assistant"); },
    get description() { return uiText("Ask about any Console concept or workflow, diagnose what blocks you, or describe an Agent or Environment you want configured."); },
    get outcome() { return uiText("Ask naturally; the Assistant uses the current page as context and keeps activation under your review."); },
  }],
  [/^\/w\/[^/]+\/credentials$/, {
    get title() { return uiText("Model credential sources"); },
    get description() { return uiText("Inspect model credential status without exposing secrets, or add a Claude Code setup token. Add provider API keys under Models."); },
    get outcome() { return uiText("Return to Models to review access or test a model."); },
  }],
  [/^\/w\/[^/]+\/dashboard$/, { get title() { return uiText("Run dashboard"); }, get description() { return uiText("Inspect aggregate run health when the deployment exposes this optional capability."); }, get outcome() { return uiText("Use Sessions for individual run evidence."); } }],
  [/^\/w\/[^/]+\/audit-log$/, { get title() { return uiText("Audit log"); }, get description() { return uiText("Review management changes when the deployment exposes the audit-log capability."); }, get outcome() { return uiText("Filter by actor and action in the dedicated UI when available."); } }],
  [/^\/w\/[^/]+\/datasets$/, { get title() { return uiText("Evaluation datasets"); }, get description() { return uiText("Manage reusable evaluation inputs when the deployment enables evaluation APIs."); }, get outcome() { return uiText("Create an Eval run from a reviewed dataset."); } }],
  [/^\/w\/[^/]+\/eval-runs$/, { get title() { return uiText("Evaluation runs"); }, get description() { return uiText("Compare Agent behavior against evaluation datasets when this optional capability is enabled."); }, get outcome() { return uiText("Open failed cases and return to the Agent draft to improve them."); } }],
];

export function pageIntentForPath(pathname: string): PageIntent | undefined {
  const dynamic = DYNAMIC_PAGE_INTENTS.find(([pattern]) => pattern.test(pathname));
  if (dynamic) return dynamic[1];
  const item = NAV.find((candidate) => new RegExp(`^${candidate.path.replace(":ws", "[^/]+")}$`).test(pathname));
  return item ? TOP_LEVEL_PAGE_INTENTS[item.key] : undefined;
}
