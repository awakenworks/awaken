import { createElement } from "react";
import { renderToStaticMarkup } from "react-dom/server";
import { describe, expect, it, vi } from "vitest";
import type { SessionExecutionEvidence } from "../../lib/session-execution-evidence";
import { executionEvidencePath } from "../../lib/session-execution-evidence";
import SessionExecutionDetails from "./SessionExecutionDetails";

vi.mock("react-router", () => ({ Link: ({ children }: { children: import("react").ReactNode }) => createElement("a", null, children) }));
const evidence: SessionExecutionEvidence = {
  session_id: "session-original", agent_id: "agent-original", agent_revision: 7,
  model: "selected-model", execution_model_ref: "original-route", backend_ref: "native",
  configuration: {
    baseline_fingerprint: "original-baseline", environment: { environment_id: "original-environment", revision: 4, network: { allowlist: ["source.example"] } },
    runtime_placement: "self_hosted", mutation_policy: "managed", model_override_inference: { temperature: 0.7 }, additional_instructions: ["Review release evidence"],
    environment_variables: [{ name: "API_KEY", source: "credential", value: "[REDACTED]" }], mounts: [],
    publication: { fingerprint: "original-publication", max_steps: 19, delegation_limits: { max_depth: 2 }, context_policy: { keep_last: 12 }, plugin_ids: ["memory"], plugin_config: { memory: { recall_enabled: true } }, inference: { temperature: 0.2 }, tool_presentation: {} },
  },
  runs: [{ run_id: "run-original", state: "running", model_requests: [], model_operations: [
    { ordinal: 1, provider: "provider-a", model: "attempt-model-a", backend: "native", phase: "entered" },
    { ordinal: 2, provider: "provider-b", model: "attempt-model-b", backend: "acp:codex", phase: "returned" },
  ] }],
};
const render = (value: SessionExecutionEvidence | undefined, options: { error?: Error; loading?: boolean } = {}) => renderToStaticMarkup(createElement(SessionExecutionDetails, { evidence: value, loading: options.loading ?? false, error: options.error ?? null, retry: vi.fn() }));

describe("original Session execution inspection", () => {
  it("projects exact frozen configuration and distinct Run attempts", () => {
    // DT1 complete original configuration + two attempt routes -> original
    // Environment/revision/plugin/limits and both routes. No mutable catalog
    // is accepted by the presenter; entry is explicitly not dispatch proof.
    const html = render(evidence);
    for (const text of ["original-environment", "original-publication", "0.7", "recall_enabled", "max_depth", "attempt-model-a", "attempt-model-b", "acp:codex", "Entered does not prove dispatch", "[REDACTED]"]) expect(html).toContain(text);
    expect(html).toContain("cannot be reliably joined to this Run");
    expect(html).not.toContain("connected successfully");
  });
  it("keeps missing historical snapshots and model routes explicit", () => {
    // DT2 legacy config absent + original Run without operation journal ->
    // explicit unavailable/unrecorded; selected model cannot fill that gap.
    const html = render({ ...evidence, configuration: undefined, runs: [{ ...evidence.runs[0]!, model_operations: [] }] });
    expect(html).toContain("Current defaults are not substituted");
    expect(html).toContain("Actual model routes were not recorded");
    expect(html).not.toContain("attempt-model-a");
  });
  it("distinguishes a missing publication from a deliberate unlimited step policy", () => {
    // DT3 exact publication missing -> no reconstruction; DT4 max_steps=null
    // is an explicit unbounded Agent loop, independent of other run limits.
    expect(render({ ...evidence, configuration: { ...evidence.configuration!, publication: null } })).toContain("exact Agent publication is unavailable");
    expect(render({ ...evidence, configuration: { ...evidence.configuration!, publication: { ...evidence.configuration!.publication!, max_steps: null } } })).toContain("No Agent step ceiling");
  });
  it("does not render stale successful data over a failed or pending read", () => {
    // DT5 failed refresh with cached data -> error + read-only retry; DT6
    // initial read -> status; DT7 absent result -> unavailable, never success.
    const failed = render(evidence, { error: new Error("Evidence reader unavailable") });
    expect(failed).toContain("Retry read");
    expect(failed).not.toContain("attempt-model-a");
    expect(render(undefined, { loading: true })).toContain('role="status"');
    expect(render(undefined)).toContain("Execution records are unavailable");
  });
  it("retains the exact workspace and Session scope for the opt-in read", () => {
    // DT8 scoped Session path -> same scope + original extension route; no
    // current-Agent version lookup or independent request transport.
    expect(executionEvidencePath("/w/original/v1/sessions/sesn-original")).toBe("/w/original/v1/awaken/sessions/sesn-original/execution-evidence?include_inspection=true");
  });
});
