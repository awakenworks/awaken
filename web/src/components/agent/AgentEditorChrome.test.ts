import { createElement } from "react";
import { renderToStaticMarkup } from "react-dom/server";
import { MemoryRouter } from "react-router";
import { expect, it, vi } from "vitest";
import { AgentsI18nProvider } from "../../i18n";
import { AgentConfigurationSummary, BLANK_AGENT_CONFIG } from "./AgentEditorChrome";
import AgentEditorHeader from "./AgentEditorHeader";
import AgentModelRuntimeControls from "./AgentModelRuntimeControls";

it("keeps optional inference controls collapsed and exposes retained custom policy", () => {
  // DT-POLICY: R1 no explicit inference/fallback -> model-default summary;
  // R2 either inference or fallback -> custom summary, values retained;
  // R3 ACP -> its runtime owns inference, fallback remains reachable.
  // All rules render a closed disclosure and produce zero draft writes.
  const onPatch = vi.fn();
  const render = (config = BLANK_AGENT_CONFIG, acp = false) => renderToStaticMarkup(
    createElement(AgentsI18nProvider, { initialLocale: "en", children:
      createElement(AgentModelRuntimeControls, { config, acp, onPatch }) }),
  );
  for (const config of [BLANK_AGENT_CONFIG,
    { ...BLANK_AGENT_CONFIG, inference: { effort: "high" as const } },
    { ...BLANK_AGENT_CONFIG, model_candidates: [{ provider_identity_ref: "reviewed", model_ref: "m", backend_ref: "genai" }] }]) {
    const before = JSON.stringify(config); const html = render(config);
    expect(html).toContain("<summary>Model execution policy · ");
    expect(html).toContain(config === BLANK_AGENT_CONFIG ? "Model default</summary>" : "Custom settings</summary>");
    expect(html).not.toMatch(/<details[^>]*\bopen=/);
    expect(JSON.stringify(config)).toBe(before);
  }
  const acp = render(BLANK_AGENT_CONFIG, true);
  expect(acp).not.toContain("<select");
  expect(acp).toContain("Fallback model routes");
  expect(onPatch).not.toHaveBeenCalled();
});

it("projects hidden custom configuration labels without copying values or replacing the draft", () => {
  // E1/E3 decision table: default-only draft -> no custom notice; non-core
  // inference/recovery/unknown additive configuration or bound resources ->
  // reachable field labels. Read-only lifecycle/core changes are excluded.
  // Values never enter the summary; rendering cannot mutate the draft.
  const render = (config = BLANK_AGENT_CONFIG, resourceCount = 0) => renderToStaticMarkup(
    createElement(AgentsI18nProvider, { initialLocale: "en", children: createElement(AgentConfigurationSummary, { config, resourceCount, onOpen: vi.fn() }) }),
  );
  expect(render()).toBe("");
  expect(render({ ...BLANK_AGENT_CONFIG, id: "saved", name: "Named", generation: 5, disabled_at: "now" })).toBe("");
  const config = { ...BLANK_AGENT_CONFIG, inference: { effort: "high" as const }, metadata: { private: "do-not-display" } };
  const before = JSON.stringify(config);
  const html = render(config, 1);
  for (const label of ["Additional configuration", "Inference options", "Metadata", "Memory &amp; files"]) expect(html).toContain(label);
  // DT-DENSITY: retained custom policy -> closed native disclosure, not an
  // always-expanded notice. Labels remain reachable; private values and draft
  // mutations remain absent. A collapsed view does not change effective policy.
  expect(html).toContain('<details class="agent-configuration-summary">');
  expect(html).not.toMatch(/<details[^>]*\bopen=/);
  expect(html).not.toContain("do-not-display");
  expect(JSON.stringify(config)).toBe(before);
});

it("keeps exactly two actions: Try run and Publish", () => {
  // DT-CHROME1 managed runtime -> secondary Try run + primary Publish, no
  // Check/Review buttons and no help disclosure. DT-CHROME2 no runtime ->
  // Publish only. DT-CHROME3 Save draft appears only with unsaved changes.
  const noop = vi.fn();
  const header = (props: Partial<Parameters<typeof AgentEditorHeader>[0]> = {}) => renderToStaticMarkup(createElement(AgentsI18nProvider, { initialLocale: "en", children:
    createElement(MemoryRouter, { initialEntries: ["/w/default/agents/new"] }, createElement(AgentEditorHeader, { id: "draft", isNew: true, dirty: false, status: "idle", canSave: true, canPublish: true,
      validatePending: false, savePending: false, publishPending: false, onBack: noop, onSave: noop, onPublish: noop, onTest: noop, ...props })) }));
  const html = header();
  const buttons = (text: string) => [...text.matchAll(/<button\b[^>]*data-variant="(primary|secondary)"[^>]*>([\s\S]*?)<\/button>/g)].map(([, variant, body]) => [variant, body.replace(/<[^>]+>/g, "").trim()]);
  expect(buttons(html)).toEqual([["secondary", "Try run"], ["primary", "Publish"]]);
  for (const label of ["Check draft", "Review &amp; publish", "Test Agent", "Page help", "Save draft"]) expect(html).not.toContain(label);
  expect(html.match(/<h1\b/g)).toHaveLength(1);
  expect(html).toContain("Create Agent");
  expect(buttons(header({ onTest: undefined }))).toEqual([["primary", "Publish"]]);
  expect(header({ dirty: true })).toContain("Save draft");
  expect(header({ blockers: ["MCP servers"] })).toContain("1 left: MCP servers");
  expect(header({ isNew: false, publishedVersion: 3 })).toContain("Published v3");
  expect(header({ isNew: false, publishedVersion: undefined })).not.toContain("Published v");
});
