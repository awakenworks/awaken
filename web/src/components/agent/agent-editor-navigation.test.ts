import { describe, expect, it } from "vitest";
import { editorDestinationForPath, editorLocationForQuery, runDialogRequested, publishedTestIntentForQuery } from "./agent-editor-navigation";
import { agentEditorPath } from "../../lib/navigation/paths";

describe("one task workspace presentation", () => {
  it("retains the exact explicit publication test handoff without granting execution", () => {
    // DT-HANDOFF: test + published -> retain version/environment/protocol;
    // missing/invalid coordinates remain explicit, never latest/local/draft.
    // Other views/targets -> no published-test intent. Parsing writes nothing.
    expect(publishedTestIntentForQuery(new URLSearchParams("view=test&target=published&version=7&environment=env%2Ftest&protocol=ag-ui")))
      .toEqual({ version: "7", environment: "env/test", protocol: "ag-ui" });
    expect(publishedTestIntentForQuery(new URLSearchParams("view=test&target=published&version=invalid")))
      .toEqual({ version: "invalid", environment: "", protocol: "ai-sdk" });
    for (const query of ["view=design&target=published", "view=test", "view=test&target=draft"]) expect(publishedTestIntentForQuery(new URLSearchParams(query))).toBeUndefined();
  });
  it("opens the one run dialog only for an explicit test view", () => {
    // DT-NAV-RUN: view=test + managed runtime -> run dialog; any other view,
    // or no runtime, keeps the single page. Parsing never edits the query.
    for (const runtime of [true, false]) for (const view of ["describe", "design", "review", "test", "invalid", ""]) {
      const query = new URLSearchParams(view ? { view, stage: "build" } : {}); const before = query.toString();
      expect(runDialogRequested(query, runtime)).toBe(runtime && view === "test");
      expect(query.toString()).toBe(before);
    }
  });

  it("normalizes every primary and auxiliary coordinate in one query boundary", () => {
    // DT-NAV-LOCATION: primary topic wins over handoff; auxiliary source and
    // extensions retain a primary return location; old Advanced fallback ->
    // collaboration; plain parent context -> Instructions, returned attach ->
    // collaboration. Missing/invalid coordinates -> Instructions. Parsing
    // never edits/removes existing query or business/handoff parameters.
    const cases = [
      ["", { section: "instructions" }], ["stage=quickstart", { section: "instructions" }],
      ["stage=advanced", { section: "orchestration" }], ["stage=build&section=invalid", { section: "instructions" }],
      ["section=source", { section: "instructions", utility: "source" }],
      ["section=extensions", { section: "tools", utility: "extensions" }],
      ["mcp=catalog", { section: "integrations" }], ["memory_store=notes", { section: "knowledge" }],
      ["parent=lead", { section: "instructions" }], ["attach=reviewer", { section: "orchestration" }],
      ["parent=lead&stage=advanced", { section: "orchestration" }],
      ["view=review", { section: "instructions", utility: "review" }],
      ["stage=advanced&section=release", { section: "instructions", utility: "review" }],
    ] as const;
    for (const [text, expected] of cases) { const query = new URLSearchParams(text); expect(editorLocationForQuery(query)).toEqual(expected); expect(query.toString()).toBe(text); }
    for (const section of ["instructions", "model", "tools", "integrations", "knowledge", "orchestration"]) {
      for (const stage of ["quickstart", "build", "advanced", "invalid"]) {
        expect(editorLocationForQuery(new URLSearchParams({ stage, section, mcp: "catalog", parent: "lead" }))).toEqual({ section });
      }
    }
  });

  it("routes errors, search and custom summaries to the same sole field owner", () => {
    // DT-NAV-FIELD: ordinary/configurable path -> its original topic; unknown
    // or currently source-only field -> auxiliary source; installed custom
    // plugin -> auxiliary extensions. Exact path segments prevent accidental
    // matches on unrelated names containing memory/permission/state_machine.
    const cases = [
      ["system", { section: "instructions" }], ["compaction.window", { section: "model" }],
      ["inference.effort", { section: "model" }], ["model", { section: "model" }], ["name", { section: "instructions" }], ["tool_patterns", { section: "tools" }],
      ["recovery_policies.read", { section: "tools" }], ["skills", { section: "integrations" }],
      ["resources", { section: "knowledge" }], ["metadata.owner", { section: "orchestration" }],
      ["delegation_limits.max_depth", { section: "orchestration" }],
      ["plugin_config.web_search.credential", { section: "tools" }], ["plugin_config.web_fetch.provider_id", { section: "tools" }],
      ["plugin_config.background_task.tools", { section: "tools" }],
      ["plugin_config.background_task.notifications", { section: "instructions", utility: "source" }],
      ["plugin_config.memory.max_entries", { section: "knowledge" }], ["plugin_config.compact.instructions", { section: "model" }],
      ["plugin_config.permission.rules", { section: "tools" }], ["plugin_config.state_machine.machines", { section: "orchestration" }],
      ["plugin_config.extension.prompt", { section: "tools", utility: "extensions" }],
      ["future_memory.permission", { section: "instructions", utility: "source" }],
      ["tool_discovery.prompt", { section: "instructions", utility: "source" }],
      ["tool_exposure.rules", { section: "instructions", utility: "source" }],
    ] as const;
    for (const [path, expected] of cases) expect(editorDestinationForPath(path)).toEqual(expected);
    expect(editorDestinationForPath("plugin_config.memory", [])).toEqual({ section: "instructions", utility: "source" });
    expect(editorDestinationForPath("plugin_config", [])).toEqual({ section: "instructions", utility: "source" });
    expect(editorDestinationForPath("plugin_config.permission.rules", [])).toEqual({ section: "tools" });
  });

  it("generates only new presentation links with exact encoded identities", () => {
    // DT-NAV-LINK: workspace/Agent contain path delimiters -> exact encoding;
    // Review -> one task mode; other section -> Configure; attach/context
    // remain opaque caller intent. No generated proficiency-stage parameter.
    expect(agentEditorPath("team space", "agent/child", "orchestration", { attach: "child?x" }))
      .toBe("/w/team%20space/agents/agent%2Fchild?view=design&section=orchestration&attach=child%3Fx");
    expect(agentEditorPath("default", "lead", "review")).toBe("/w/default/agents/lead?view=review");
    expect(agentEditorPath("default", "lead", "source")).toBe("/w/default/agents/lead?view=design&section=source");
  });
});
