import { text as uiText } from "../i18n";
// Starter templates. These were private to the Quickstart step; the landing
// surface and the step now both read them, so the catalog lives here as data
// with no React dependency. A Starter seeds a draft — it never becomes a second
// configuration authority, and every field it writes stays editable afterwards.

import type { OutcomeDraft } from "./session-outcome";

export interface StarterTemplate {
  id: string;
  title: string;
  description: string;
  name: string;
  system: string;
  firstTask: string;
  requirement: string;
  /** Illustrative template output, never a current result or execution receipt. */
  exampleResult?: string;
  suggestedTools: string[];
  suggestedPlugins?: string[];
  /** A Starter whose value depends on a checked deliverable proposes one. It is
   * a suggestion for the optional first-run Outcome, never an implied one: the
   * operator still opts in before any `user.define_outcome` event is sent. */
  outcome?: {
    description: string;
    rubric: string;
    maxIterations: number;
  };
}

export const STARTERS: StarterTemplate[] = [
  {
    id: "task-assistant",
    get title() { return uiText("Task assistant"); },
    get description() { return uiText("Turn one clearly-scoped request into a checked result."); },
    name: "Task Assistant",
    system: "You are a focused task assistant. Clarify the intended outcome from available context, complete the work with the configured capabilities, verify the result, and report material limitations.",
    get firstTask() { return uiText("Use only this illustrative request queue:\nR1: A request needs an owner; none is supplied.\nR2: A delivery check requires a signed receipt; the receipt is missing.\nR3: An invoice check requires equal invoice and purchase-order amounts; both supplied amounts are 120.\nReturn a table with the request, whether the supplied information is sufficient, the evidence, and the next action. Separate the request with sufficient information from those awaiting input. Do not invent missing information or access external systems."); },
    get exampleResult() { return uiText("Three traceable rows: R1 needs an owner, R2 needs a receipt, and R3 has sufficient information for the amount check."); },
    get requirement() { return uiText("No Sandbox unless a selected Tool or Skill needs one"); },
    suggestedTools: [],
  },
  {
    id: "repository-change",
    get title() { return uiText("Repository change"); },
    get description() { return uiText("Inspect a repository, make a focused change, and run its checks."); },
    name: "Repository Change Agent",
    system: "You are a careful coding agent. Inspect the repository, make focused changes, and verify behavior before reporting completion.",
    get firstTask() { return uiText("Inspect the mounted repository, identify its verification commands, and report the smallest safe first change."); },
    get requirement() { return uiText("Requires a filesystem-capable Environment / Sandbox"); },
    suggestedTools: ["bash", "read", "write", "glob", "grep"],
  },
  {
    id: "evidence-brief",
    get title() { return uiText("Evidence brief"); },
    get description() { return uiText("Answer a decision question with traceable sources and uncertainty."); },
    name: "Evidence Brief Agent",
    system: "You are a research agent. Gather evidence, separate observation from inference, and produce a concise sourced synthesis.",
    get firstTask() { return uiText("Produce a short evidence brief on the supplied question, separating verified facts, inference, and open gaps."); },
    get requirement() { return uiText("Requires a web/search Tool, MCP server, or supplied Files"); },
    suggestedTools: ["web_search"],
    suggestedPlugins: ["web_search"],
    outcome: {
      get description() { return uiText("A brief that answers the supplied question, grounded in traceable sources, and closes by naming what remains uncertain."); },
      get rubric() { return uiText("- The brief answers the question that was actually asked.\n- Every non-obvious claim carries a source the reader can follow.\n- Observation is kept separate from inference.\n- Conflicting sources are surfaced with a reasoned judgement, not smoothed over.\n- It closes by naming the gaps and what remains uncertain."); },
      maxIterations: 3,
    },
  },
];

export function starterById(id: string | null | undefined): StarterTemplate | undefined {
  return id ? STARTERS.find((starter) => starter.id === id) : undefined;
}

/** A Starter may remove the machine-id chore from a blank draft, but it must
 * never overwrite an id the operator already chose. */
export function starterAgentId(currentId: string, starterId?: string): string {
  return currentId.trim() ? currentId : starterId ?? `agent-${crypto.randomUUID()}`;
}

/** Project a Starter's proposed Outcome into the authoring draft shape, in the
 * operator's language. Returns undefined for Starters that propose none. */
export function starterOutcomeDraft(
  starter: StarterTemplate,
  translate: (message: string) => string = uiText,
): OutcomeDraft | undefined {
  const proposal = starter.outcome;
  if (!proposal) return undefined;
  return {
    description: translate(proposal.description),
    rubric: translate(proposal.rubric),
    maxIterations: proposal.maxIterations,
  };
}
