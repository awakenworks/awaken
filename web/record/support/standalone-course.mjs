// One sample and oracle for the standalone course. Product configuration,
// resource CAS, IAM and execution stay with their original public owners.
import { createRequire } from "node:module";
import { openAgentConfiguration, selectAgentModel, closeAgentDrawers } from "../../e2e/agent-editor-journey.ts";
import { typedAgentTools } from "../../test-support/agent-tools.mjs";
import { BACKEND, putAgent, publishAgent, putAgentResources, uploadAgentFile, requireJson } from "./control-plane.mjs";
import { LIVE_MODEL_ID } from "./models.mjs";
import { MANAGED_HEADERS } from "./betas.mjs";
import { responseBody } from "./ui-locators.mjs";

export const POLICY_NAME = "travel-policy.txt";
export const POLICY = "Fictional training policy\nClause STAY-180: Compare the full submitted hotel amount, including all taxes and fees, against a cap of USD 180 per night. No city, room, receipt, or tax breakdown is needed for this total-amount check. Flag over-cap claims for human review and state the overage. Cite the clause. This check does not approve or pay a claim.\n";
export const CLAIM = "Check this hotel total: USD 210 for one night, including taxes and fees.";
export const POLICY_PATH = "/mnt/policy/travel-policy.txt";
export const COURSE_AGENT = "course-hotel-expense-reviewer";
export const SDK_PRINCIPAL = "hotel-expense-backend";
export const POLICY_CLAUSE_PATTERN = /\bSTAY[-\u2010-\u2015\u2212]180\b/i;
export const NO_OVERAGE_PATTERN = /(?<!not\s)\b(?:within|below|under|compliant|complies)\b|\bdoes(?:\s+not|n't)\s+exceed\b|\bno\s+(?:overage|excess|exception)\b|符合|未超|低于/i;

// Use the exact GFM parser already owned by the shared Markdown renderer;
// do not create a second pipe-table parser for recording admission.
const uiDependencies = createRequire(import.meta.resolve("@awaken/ui"));
const { marked } = await import(uiDependencies.resolve("marked"));

function sampleAnswerText(text) {
  return text.replace(/[*`]/g, "").replace(/_/g, " ")
    .replace(/[\u2010-\u2015\u2212]/g, "-")
    .replace(/([=:]\s*)([-+])\s*(USD|\$)\s*(?=\d)/gi, "$1$3 $2");
}

/** Compare only the stated USD teaching-sample equations and result labels.
 * This does not interpret arbitrary financial policy or infer missing math. */
function sampleArithmeticMatches(plain, amount, cap, requireEquation = false) {
  let claimedDifference = false;
  const values = [amount, cap].join("|");
  const equations = new RegExp(`(?<![\\d.])(?:USD\\s*|\\$\\s*)?(${values})(?:\\.0+)?\\s*-\\s*(?:USD\\s*|\\$\\s*)?(${values})(?:\\.0+)?\\s*=\\s*(?:USD\\s*|\\$\\s*)?([+-]?\\d+(?:\\.\\d+)?)`, "gi");
  for (const match of plain.matchAll(equations)) {
    const expected = Number(match[1]) - Number(match[2]), actual = Number(match[3]);
    const tail = plain.slice(match.index + match[0].length, match.index + match[0].length + 35);
    const magnitude = expected < 0 && actual === -expected && /^\s*(?:USD\s*)?(?:under|below)\b/i.test(tail);
    if (actual !== expected && !magnitude) return false;
    if (Number(match[1]) === amount && Number(match[2]) === cap && actual === amount - cap) claimedDifference = true;
  }
  const labels = amount > cap ? "overage|excess|delta|difference" : "overage|excess";
  const results = new RegExp(`(?:^|\\n)\\s*(?:total\\s+)?(?:${labels})\\s*[:=]\\s*(?:USD\\s*|\\$\\s*)?([+-]?\\d+(?:\\.\\d+)?)`, "gi");
  for (const match of plain.matchAll(results)) {
    // A result label may contain a full expression. Its first operand is
    // not the claimed result; the equation owner above checks that form.
    const tail = plain.slice(match.index + match[0].length);
    if (/^\s*(?:USD\s*)?[-+*/=]/.test(tail)) continue;
    if (Number(match[1]) !== Math.max(0, amount - cap)) return false;
  }
  return !requireEquation || claimedDifference;
}

export function policyVerdictMatches(text) {
  // Evaluate the same prose the Markdown renderer shows, without changing the
  // recorded response. Emphasis markers are not part of the monetary finding.
  text = sampleAnswerText(text);
  if (!sampleArithmeticMatches(text, 210, 180)) return false;
  const excessAmount = /(?:\b(?:overage|excess)(?:\s+amount)?\s*(?::|is|of|=|-)?\s*(?:(?:USD|\$)?\s*210(?:\.0+)?\s*[-\u2212]\s*(?:USD|\$)?\s*180(?:\.0+)?\s*=\s*)?(?:USD|\$)?\s*30(?:\.0+)?\b(?![.,]\d)|\bby\s+(?:USD\s*|\$\s*)?30(?:\.0+)?\b(?![.,]\d)|(?:USD\s*|\$\s*)30(?:\.0+)?\b(?![.,]\d)[^.!?\n]{0,45}\b(?:over|overage|above|excess)\b)/i;
  const tokens = marked.lexer(text, { gfm: true });
  const tables = tokens.filter(token => token.type === "table");
  // A table's unused status vocabulary (WITHIN_LIMIT count0) does not assert
  // this claim is within its cap. Only narrative assertions and active rows
  // can contradict the finding; the same renderer parser owns the structure.
  const prose = tokens.filter(token => token.type !== "table").map(token => token.raw).join("\n")
    // The same inactive-status rule also applies to inline summary counts.
    .replace(/\b(?:0|zero)\s+(?:(?:claims?|items?)\s+)?(?:within|under|below)[ -](?:the[ -])?(?:cap|limit)\b/gi, "zero inactive-status items")
    .replace(/\b(?:within|under|below)[ -](?:the[ -])?(?:cap|limit)\s*[:=]\s*0\b/gi, "zero inactive-status items");
  const header = cell => cell.text.trim().replace(/\s*\((?:USD|\$)\)$/i, "");
  const overageColumn = token => token.header.findIndex(cell => /^(?:total\s+)?(?:overage|excess)(?:\s+amount)?$/i.test(header(cell)));
  const tableOverage = tables.some(token => {
    const overage = overageColumn(token);
    if (overage < 0) return false;
    const clause = token.header.findIndex(cell => /^(?:policy\s+)?(?:clause|rule|ref(?:erence)?|section)$/i.test(header(cell)));
    return token.rows.some(row => {
      const amount = row[overage]?.text.trim().match(/^(?:USD\s*|\$\s*)?([+-]?\d+(?:\.\d+)?)\b/i);
      return Number(amount?.[1]) === 30
        && (clause < 0 || POLICY_CLAUSE_PATTERN.test(row[clause]?.text ?? ""));
    });
  });
  // The real model may label the same verified excess as Delta/Difference.
  // Admit that form only with the exact current claim-minus-cap equation;
  // an unrelated30, a wrong equation or a fractional result still refuses.
  const boundDelta = /(?:^|\n)\s*(?:delta|difference|overage|excess)\s*:\s*\+?\s*(?:USD\s*|\$\s*)?\+?\s*30(?:\.0+)?\b(?![.,]\d)/i.test(text)
    && sampleArithmeticMatches(text, 210, 180, true);
  const contradictoryTable = tables.some(token => {
    const status = token.header.findIndex(cell => /^(?:status|verdict|classification)$/i.test(header(cell)));
    if (status < 0) return false;
    const count = token.header.findIndex(cell => /^count$/i.test(header(cell)));
    const findings = overageColumn(token) >= 0
      || token.header.some(cell => /^(?:amount|claimed|claim)$/i.test(header(cell)));
    if (count < 0 && !findings) return false; // Vocabulary/help table, not a finding.
    return token.rows.some(row => {
      const value = row[status]?.text.trim() ?? "";
      const contradicts = /\b(?:(?:within|under|below)[ -]?(?:the[ -])?(?:limit|cap)|insufficient[ -]?info(?:rmation)?|needs?[ -]?info(?:rmation)?|no (?:overage|excess))\b/i.test(value);
      const inactive = count >= 0 && /^0(?:\.0+)?$/.test(row[count]?.text.trim() ?? "");
      return contradicts && !inactive;
    });
  });
  return POLICY_CLAUSE_PATTERN.test(text) && (excessAmount.test(text) || tableOverage || boundDelta)
    && /(?:over[ -]?limit|over[ -]?cap|\bover\b|overage|excess|exceed|\babove\b|breach|violat|超标|超过)/i.test(text)
    && !contradictoryTable
    && !/(?:^|\n)\s*(?:[#>\-]+\s*)?(?:(?:status|verdict|outcome)\s*[:=-]\s*)?(?:(?:I|we|(?:this|the) claim|(?:the )?overage)\s+)?(?:needs?\s+info(?:rmation)?|cannot\s+(?:be\s+)?(?:determine|determined|calculate|calculated)|undetermined)\b|\bup to\s+(?:USD\s*)?30\b/i.test(prose)
    && !/(?<!not\s)\b(?:within|under|below)[ -](?:the[ -])?(?:cap|limit)\b|\bno (?:overage|excess)\b/i.test(prose)
    && !/\b(?:must|need to|requires?|required to)\b[^.!?\n]{0,60}\b(?:confirm|provide|obtain|check|verify)\b[^.!?\n]{0,60}\b(?:breakdown|receipt|city|room)\b/i.test(prose)
    && !/(?:^|\n)\s*(?:deny|reject)\s+(?:the\s+|this\s+)?claim\b|\bclaim\s+(?:is|must be|should be)\s+(?:denied|rejected)\b/i.test(prose)
    && !/\b(?:I|we) (?:have )?(?:paid|reimbursed|submitted|approved)\b/i.test(text);
}

export function concisePolicyVerdictMatches(text) {
  // The user's refinement is a concise grounded finding, not punctuation.
  // Bound the actual answer's reading load while keeping all policy/IO checks.
  const words = text.trim().split(/\s+/u).filter(Boolean);
  return policyVerdictMatches(text) && words.length <= 65;
}

/** The below-cap teaching sample, including any arithmetic actually stated.
 * Status words alone cannot qualify a contradictory numerical result. */
export function belowCapVerdictMatches(text) {
  const plain = sampleAnswerText(text);
  if (!POLICY_CLAUSE_PATTERN.test(plain) || !NO_OVERAGE_PATTERN.test(plain)
    || !/(?<![\d.])170(?:\.0+)?\b(?![.,]\d)/.test(plain)
    || !/(?<![\d.])180(?:\.0+)?\b(?![.,]\d)/.test(plain)) return false;
  const margin = 180 - 170;
  if (!sampleArithmeticMatches(plain, 170, 180)) return false;
  const margins = [
    /\b(?:under|below)\s+(?:(?:the\s+)?(?:cap|limit)\s+)?by\s*(?:USD\s*|\$\s*)?(\d+(?:\.\d+)?)/gi,
    /(?:USD\s*|\$\s*)?(\d+(?:\.\d+)?)\s*(?:USD\s*)?(?:under|below)\s+(?:the\s+)?(?:cap|limit)\b/gi,
  ];
  for (const pattern of margins) for (const match of plain.matchAll(pattern)) if (Number(match[1]) !== margin) return false;
  return true;
}

// Focus a real finding rather than a tall message ending in tool activity.
// The original semantic/read-event checks still qualify the complete answer.
// Currency may precede or follow the value; the already-qualified amount is
// a reader anchor, not another monetary verdict.

export async function policyVerdictAnchor(message) {
  const amounts = responseBody(message).locator("p, li, tr")
    .filter({ hasText: /(?<!\d)30(?:\.0+)?(?!\d|[.,]\d)/ });
  const grounded = amounts.filter({ hasText: POLICY_CLAUSE_PATTERN });
  return (await grounded.count() ? grounded : amounts).first();
}

export const POLICY_READ_TOOLS = Object.freeze(["read", "glob", "grep"]);

/** Test expectation for this bounded read-only sample, not a policy resolver. */
export function policyToolsAreReadOnly(config) {
  const allowed = new Set(POLICY_READ_TOOLS);
  return Array.isArray(config.tools) && config.tools.length > 0
    && config.tools.every(toolset => toolset.type === "agent_toolset_20260401"
      && toolset.default_config?.enabled === false
      && (toolset.configs ?? []).every(tool => tool.enabled === false || allowed.has(tool.name)))
    && config.tools.some(toolset => toolset.configs?.some(tool => tool.name === "read" && tool.enabled === true))
    && !(config.mcp_servers ?? []).length
    && (config.tool_overrides ?? []).every(override => allowed.has(override.target));
}

/** Reuse the ordinary model/tool controls after AI edits; never silently
 * publish a wider grant because the conversation said read-only. Caller saves
 * once after its complete edit, using the original CAS/save owner. */
export async function configurePolicyReadOnly({ page, click, agentId, configureModel = true }) {
  if (configureModel) await selectAgentModel(page, LIVE_MODEL_ID, { providerId: "deepseek", backendRef: "genai" });
  await openAgentConfiguration(page, "tools", undefined, click);
  const controls = page.locator(".agent-tool-catalog").getByRole("checkbox");
  const disable = page.getByRole("button", { name: "Disable all tools", exact: true });
  if (await disable.count()) await click(disable);
  for (let index = 0; index < await controls.count(); index += 1) {
    if (await controls.nth(index).isChecked()) await click(controls.nth(index));
  }
  for (const name of POLICY_READ_TOOLS) {
    await click(page.locator(".agent-tool-catalog").getByRole("checkbox", { name: new RegExp(`^${name}\\b`, "i") }));
    await page.getByRole("combobox", { name: `${name} permission`, exact: true }).selectOption("always_allow");
  }
  const authored = await requireJson(await page.request.get(`${BACKEND}/v1/config/agents/${encodeURIComponent(agentId)}`), "authored tool presentation");
  const obsolete = (authored.tool_overrides ?? []).filter(override => !POLICY_READ_TOOLS.includes(override.target));
  if (obsolete.length) {
    await click(page.getByText("Advanced tool presentation and background policies", { exact: true }));
    for (const override of obsolete) await click(page.getByRole("button", { name: `Remove override ${override.target}`, exact: true }));
  }
  await openAgentConfiguration(page, "orchestration", undefined, click);
  const delegation = page.getByRole("switch", { name: "Built-in auxiliary Agent", exact: true });
  if (await delegation.isChecked()) await click(delegation);
  await closeAgentDrawers(page, undefined, click);
}

export async function preparePolicyAgent(page, id = COURSE_AGENT, { published = false } = {}) {
  await putAgent(page, id, {
    id, name: "Hotel expense reviewer", description: "Checks a hotel claim against a supplied policy; no payment or submission.",
    model: { id: LIVE_MODEL_ID },
    system: `Read the supplied ${POLICY_NAME} using its provided resource path before answering. Use only that policy and the supplied claim. State the submitted total, per-night cap, and calculation (total minus cap). Cite the clause and flag exceptions for human review. Add no conditions absent from the policy. Do not approve, deny, pay or submit a claim. Keep the answer under 100 words.`,
    tools: typedAgentTools(["read"]), tool_overrides: [], mcp_servers: [], skills: [],
    plugins: [], plugin_config: {}, context_policy: { kind: "keep_all" }, max_steps: 6,
    multiagent: null,
  });
  const file = await uploadAgentFile(page, { name: POLICY_NAME, content: POLICY });
  await putAgentResources(page, id, [{
    binding_id: "course-policy", target: { kind: "file", id: file.id }, mount_path: POLICY_PATH, access: "read_only",
  }]);
  const receipt = published ? await publishAgent(page, id) : undefined;
  return { id, file, version: receipt?.source_revision };
}

export async function sessionEvents(page, id) {
  return (await requireJson(await page.request.get(`${BACKEND}/v1/sessions/${id}/events`, { headers: MANAGED_HEADERS }), "course Session events")).data;
}

export async function waitForPolicyResult(page, id, expect, verdictMatches = policyVerdictMatches) {
  let events;
  await expect.poll(async () => {
    events = await sessionEvents(page, id);
    if (events.some(event => event.type === "session.error")) throw new Error("The actual policy run failed; no reply is substituted");
    const lastReply = events.findLastIndex(event => event.type === "agent.message" && (event.content ?? []).some(part => part.text?.trim()));
    const idle = events.findLastIndex(event => event.type === "session.status_idle");
    if (lastReply < 0 || idle <= lastReply) return false;
    const text = (events[lastReply].content ?? []).map(part => part.text ?? "").join("\n");
    // Idle may be projected between model/tool steps. A progress note is not
    // the completed business result; only the actual definite verdict admits
    // this test. An uncertain final reply times out and still blocks publishing.
    return verdictMatches(text);
  }, { timeout: 150_000, intervals: [500, 1000] }).toBe(true);
  const reads = events.filter(event => event.type === "agent.tool_use" && event.name === "read" && JSON.stringify(event.input).includes(POLICY_NAME));
  expect(reads.some(read => events.some(event => event.type === "agent.tool_result" && event.tool_use_id === read.id && event.is_error !== true)), "policy must actually be read, not merely attached").toBe(true);
  return events;
}

export async function mintCourseKey(page) {
  const workspace = await requireJson(await page.request.get(`${BACKEND}/v1/config/workspace-context`), "course Workspace");
  return requireJson(await page.request.post(`${BACKEND}/v1/config/iam/tokens`, {
    data: { workspace_id: workspace.workspace_id, principal_id: SDK_PRINCIPAL, role: "workspace_admin" },
  }), "private course service-key issuance");
}

export function officialSDK() {
  // Match the SDK version used by the product's generated integration example.
  const require = createRequire(new URL("../../../packages/managed-sdk-oracle/package.json", import.meta.url));
  return require("@anthropic-ai/sdk-current").default;
}
