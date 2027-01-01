import { describe, expect, it } from "vitest";
import type { SessionEvent } from "./api/types";
import {
  CONSOLE_CONTEXT_END,
  CONSOLE_CONTEXT_START,
  assistantDeploymentProposal,
  assistantDraftChange,
  assistantSkillProposal,
  wrapConsoleContextMessage,
} from "./assistant-events";
import { pairToolResults } from "./session-log";

const event = (value: Record<string, unknown>) => value as unknown as SessionEvent;
const call = event({ id: "call-1", type: "agent.tool_use", name: "admin_draft_agent", input: { id: "reviewer", instructions: "Review orders.", tool_ids: ["read"] }, processed_at: "2026-10-07T00:00:00Z" });
const receipt = event({ id: "result-1", type: "agent.tool_result", tool_use_id: "call-1", is_error: false, content: [], processed_at: "2026-10-07T00:00:01Z" });

describe("one Assistant authoring outcome projection", () => {
  it("rejects a legacy unknown-tool success envelope instead of inventing an authored Draft", () => {
    // Preserve the retired parallel projection's negative case under the
    // stronger canonical committed-pair rule. One result reader owns both.
    expect(assistantDraftChange(call, event({ ...receipt, content: [{ type: "text", text: "unknown tool: admin_draft_agent" }] }))).toBeUndefined();
  });
  // Causes: tool family/name, paired result identity, committed/error state,
  // target identity and full/patch payload. Effects: exact saved target+paths
  // or no result card/editor refresh. DT-A1 success -> both consumers use the
  // same change; A2 pending/error/orphan/other/malformed -> neither may claim
  // an authored Draft. SessionLog owns pairing; no prose-derived completion.
  it.each(["admin_draft_agent", "admin_patch_agent"])("projects the exact successful %s target", (name) => {
    const tool = event({ ...call, name });
    const results = pairToolResults([tool, receipt]);
    expect(assistantDraftChange(tool, results.get(tool.id))).toEqual({ id: "reviewer", paths: ["system", "tools"], tool: name });
  });

  it.each(["pending", "unprocessed", "failed", "foreign", "other-tool", "other-family", "missing-id", "blank-id", "other-result"])("refuses the %s branch", (rule) => {
    const tool = event({ ...call,
      ...(rule === "other-tool" ? { name: "admin_explain_console" } : {}),
      ...(rule === "other-family" ? { type: "agent.mcp_tool_use" } : {}),
      ...(rule === "missing-id" ? { input: {} } : {}),
      ...(rule === "blank-id" ? { input: { id: " " } } : {}),
    });
    const result = rule === "pending" ? undefined : event({ ...receipt,
      ...(rule === "unprocessed" ? { processed_at: null } : {}),
      ...(rule === "failed" ? { is_error: true } : {}),
      ...(rule === "foreign" ? { tool_use_id: "other-call" } : {}),
      ...(rule === "other-result" ? { type: "agent.mcp_tool_result" } : {}),
    });
    expect(assistantDraftChange(tool, result)).toBeUndefined();
  });

  it("keeps patch field ownership and plugin/resource paths", () => {
    // DT-A3 exact committed patch -> its own fields, not the tool envelope;
    // plugin subpaths preserve existing conflict routing; resources remain a
    // separate binding writer. Inputs are never modified by this projection.
    const patch = { instructions: "Keep human intent.", plugin_config: { memory: { enabled: true } }, resources: [] };
    const tool = event({ ...call, name: "admin_patch_agent", input: { id: "reviewer", patch } });
    expect(assistantDraftChange(tool, receipt)).toEqual({ id: "reviewer", paths: ["system", "plugin_config.memory", "resources"], tool: "admin_patch_agent" });
    expect(patch.instructions).toBe("Keep human intent.");
  });
});

describe("read-only Skill proposal projection", () => {
  const tool = event({ ...call, name: "admin_draft_skill" });
  const proposal = { kind: "skill_bundle_proposal", published: false, files: [{ path: "SKILL.md", content: "Instructions", executable: false }], bundle_sha256: `sha256:${"a".repeat(64)}` };
  // DT-SKILL-RECEIPT: exact committed successful tool pair + complete response
  // shape -> candidate for explicit human review, never a published version.
  // Pending, failed, foreign, prose-only, published or malformed -> no card.
  it("projects only the complete successful candidate", () => {
    expect(assistantSkillProposal(tool, event({ ...receipt, content: [{ type: "text", text: JSON.stringify(proposal) }] })))
      .toEqual({ files: proposal.files, bundleSha256: proposal.bundle_sha256 });
    expect(assistantSkillProposal(tool)).toBeUndefined();
    expect(assistantSkillProposal(tool, event({ ...receipt, is_error: true }))).toBeUndefined();
    expect(assistantSkillProposal(tool, event({ ...receipt, tool_use_id: "foreign" }))).toBeUndefined();
    expect(assistantSkillProposal(tool, event({ ...receipt, processed_at: null }))).toBeUndefined();
  });
  it.each(["saved it", { ...proposal, published: true }, { ...proposal, files: [] }, { ...proposal, bundle_sha256: "invented" }, { ...proposal, files: [{ path: "SKILL.md", content: null }] }])("rejects unsupported response %j", value => {
    expect(assistantSkillProposal(tool, event({ ...receipt, content: [{ type: "text", text: JSON.stringify(value) }] }))).toBeUndefined();
  });
});

describe("read-only Deployment proposal projection", () => {
  const tool = event({ ...call, name: "admin_preview_deployment" });
  const proposal = {
    kind: "deployment_proposal",
    created: false,
    admitted: true,
    name: "weekday-report",
    agent: "release-bot",
    environment_id: "env_default",
    schedule: { type: "cron", expression: "0 9 * * 1-5", timezone: "Asia/Shanghai" },
    message: "Generate daily release report.",
    next_runs: [{ utc_ms: 1700000000000, utc: "2026-12-18T01:00:00Z", local: "2026-12-18T09:00:00+08:00" }],
    warnings: [],
  };
  it("projects only a complete committed preview proposal", () => {
    expect(assistantDeploymentProposal(tool, event({ ...receipt, content: [{ type: "text", text: JSON.stringify(proposal) }] })))
      .toEqual({
        admitted: true,
        name: "weekday-report",
        agent: "release-bot",
        environmentId: "env_default",
        expression: "0 9 * * 1-5",
        timezone: "Asia/Shanghai",
        message: "Generate daily release report.",
        nextRuns: [{ utcMs: 1700000000000, utc: "2026-12-18T01:00:00Z", local: "2026-12-18T09:00:00+08:00" }],
        warnings: [],
      });
    expect(assistantDeploymentProposal(tool)).toBeUndefined();
    expect(assistantDeploymentProposal(tool, event({ ...receipt, is_error: true }))).toBeUndefined();
    expect(assistantDeploymentProposal(tool, event({ ...receipt, processed_at: null }))).toBeUndefined();
  });
  it.each([
    "created it",
    { ...proposal, created: true },
    { ...proposal, name: "  " },
    { ...proposal, schedule: { type: "interval", expression: "0 9 * * *", timezone: "UTC" } },
    { ...proposal, next_runs: [{ utc_ms: "bad" }] },
  ])("rejects unsupported deployment response %j", value => {
    expect(assistantDeploymentProposal(tool, event({ ...receipt, content: [{ type: "text", text: JSON.stringify(value) }] }))).toBeUndefined();
  });
});

describe("bounded console context wrapping", () => {
  it("places operator text first and wraps machine context in <console-context>", () => {
    expect(CONSOLE_CONTEXT_START).toBe("\n\n<console-context>");
    expect(CONSOLE_CONTEXT_END).toBe("</console-context>");
    const wrapped = wrapConsoleContextMessage(
      "  Draft a release reviewer  ",
      "Call admin_get_platform_capabilities first.",
    );
    expect(wrapped).toBe(
      "Draft a release reviewer\n\n<console-context>\nCall admin_get_platform_capabilities first.\n</console-context>",
    );
    expect(wrapped.startsWith("Draft a release reviewer")).toBe(true);
    expect(wrapped.endsWith(CONSOLE_CONTEXT_END)).toBe(true);
  });

  it("handles empty machine context or empty visible text cleanly", () => {
    expect(wrapConsoleContextMessage("Plain request", "   ")).toBe("Plain request");
    expect(wrapConsoleContextMessage("   ", "Machine instructions")).toBe(
      "<console-context>\nMachine instructions\n</console-context>",
    );
  });
});
