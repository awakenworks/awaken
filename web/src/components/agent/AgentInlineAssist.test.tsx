import { createElement, createRef } from "react";
import { renderToStaticMarkup } from "react-dom/server";
import { createMemoryRouter, RouterProvider } from "react-router";
import { QueryClient, QueryClientProvider } from "@tanstack/react-query";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { ConfirmProvider } from "@awaken/ui/core";
import { ToastProvider } from "../ui/Toast";
import { buildPatchUndoSnapshot, resolveInitialPatchSelection } from "@awaken/ui/headless";
import type { AiPatchProposal, UseAwakenObjectPatchResult } from "@awaken/ai-sdk-react";
import { AgentsI18nProvider } from "../../i18n";
import { AppProvider } from "../../lib/app-state";
import { setResolvedWorkspace } from "../../lib/api/client";
import { ASSISTANT_REQUEST_EVENT, type AssistantRequestDetail } from "../../lib/assistant-events";
import { BLANK_AGENT_CONFIG } from "./AgentEditorChrome";
import AgentConfigurationEditor from "./AgentConfigurationEditor";
import { AgentTrialTask } from "./AgentEditorContext";
import StateMachineEditor from "./StateMachineEditor";
import ScheduleTimingFields from "../deployment/ScheduleTimingFields";
import SkillBundleEditor from "../skill/SkillBundleEditor";
import AgentInlineAssist, {
  agentCoOptimizeAssistProps,
  agentCoOptimizePresets,
  agentPatchFromCoOptimizeValues,
  assistRequestHeaders,
  assistSuggestApiPath,
  buildAssistRequestPayload,
  dispatchContinueInCopilot,
  normalizeAgentCoOptimizeProposal,
  normalizeScheduleProposal,
  normalizeSingleFieldProposal,
  parseAssistError,
  parseStateMachineMachines,
} from "./AgentInlineAssist";

const mockSubmit = vi.fn();
const mockRefine = vi.fn();
const mockRetry = vi.fn();
const mockStop = vi.fn();
const mockClear = vi.fn();

let mockPatchHookState: UseAwakenObjectPatchResult<string> = {
  proposal: undefined,
  rawObject: undefined,
  isLoading: false,
  isComplete: false,
  error: undefined,
  submit: mockSubmit,
  refine: mockRefine,
  retry: mockRetry,
  stop: mockStop,
  clear: mockClear,
};

const capturedPatchOptions: Array<{
  api?: string;
  credentials?: RequestCredentials;
  headers?: unknown;
}> = [];

vi.mock("@awaken/ai-sdk-react", () => ({
  useAwakenObjectPatch: (options: {
    api?: string;
    credentials?: RequestCredentials;
    headers?: unknown;
  }) => {
    capturedPatchOptions.push(options);
    return mockPatchHookState;
  },
}));

function renderEn(node: React.ReactElement): string {
  return renderToStaticMarkup(
    createElement(AgentsI18nProvider, { initialLocale: "en", children: node }),
  );
}

beforeEach(() => {
  mockSubmit.mockReset();
  mockRefine.mockReset();
  mockRetry.mockReset();
  mockStop.mockReset();
  mockClear.mockReset();
  capturedPatchOptions.length = 0;
  mockPatchHookState = {
    proposal: undefined,
    rawObject: undefined,
    isLoading: false,
    isComplete: false,
    error: undefined,
    submit: mockSubmit,
    refine: mockRefine,
    retry: mockRetry,
    stop: mockStop,
    clear: mockClear,
  };
  setResolvedWorkspace("");
});

afterEach(() => {
  setResolvedWorkspace("");
  vi.unstubAllGlobals();
});

describe("AgentInlineAssist transport and wire helpers", () => {
  it("resolves workspace-scoped suggest endpoint and bearer auth headers", () => {
    expect(assistSuggestApiPath()).toBe("/v1/config/assist/suggest");
    setResolvedWorkspace("ws team");
    expect(assistSuggestApiPath()).toBe("/v1/workspaces/ws%20team/config/assist/suggest");

    vi.stubGlobal("sessionStorage", {
      getItem: (key: string) => (key === "awaken.product.session-bearer" ? "tok_123" : null),
    });
    expect(assistRequestHeaders()).toEqual({ authorization: "Bearer tok_123" });

    vi.stubGlobal("sessionStorage", {
      getItem: () => null,
    });
    expect(assistRequestHeaders()).toEqual({});
  });

  it("builds payloads compatible with Rust AssistSuggestRequest and useAwakenObjectPatch", () => {
    const payload = buildAssistRequestPayload({
      kind: "agent_co_optimize",
      current: { name: "Reviewer", system: "Check PRs", tools: ["read"] },
      values: { name: "Reviewer", system: "Check PRs" },
      targetField: "system",
      presetId: "safety_guardrails",
      instruction: "  Add guardrails  ",
    });
    expect(payload).toEqual({
      kind: "agent_co_optimize",
      current: { name: "Reviewer", system: "Check PRs", tools: ["read"] },
      target_field: "system",
      preset_id: "safety_guardrails",
      preset: "safety_guardrails",
      instruction: "Add guardrails",
      surface: "agent_co_optimize",
      fields: { name: "Reviewer", system: "Check PRs" },
    });
  });

  it("parses 409 assist_model_unavailable problem JSON and generic errors gracefully", () => {
    expect(parseAssistError(undefined)).toBeNull();

    const conflict = parseAssistError(new Error(JSON.stringify({
      type: "about:blank",
      code: "assist_model_unavailable",
      title: "Assist model unavailable",
      status: 409,
      detail: "no runnable model is configured in this workspace",
    })));
    expect(conflict?.isModelUnavailable).toBe(true);
    expect(conflict?.code).toBe("assist_model_unavailable");
    expect(conflict?.status).toBe(409);
    expect(conflict?.message).toContain("no runnable model is configured in this workspace");

    const providerFail = parseAssistError(new Error(JSON.stringify({
      code: "assist_provider_failed",
      status: 502,
      detail: "upstream timeout",
    })));
    expect(providerFail?.isModelUnavailable).toBe(false);
    expect(providerFail?.message).toBe("upstream timeout");

    const plain = parseAssistError(new Error("Network disconnected"));
    expect(plain?.isModelUnavailable).toBe(false);
    expect(plain?.message).toBe("Network disconnected");
  });

  it("dispatches ASSISTANT_REQUEST_EVENT when escalating to Copilot", () => {
    const dispatched: Array<CustomEvent<AssistantRequestDetail>> = [];
    vi.stubGlobal("window", {
      dispatchEvent: (event: Event) => {
        dispatched.push(event as CustomEvent<AssistantRequestDetail>);
        return true;
      },
    });
    dispatchContinueInCopilot({
      targetAgentId: "code-reviewer",
      message: "Help refine the reviewer prompt.",
    });
    expect(dispatched).toHaveLength(1);
    expect(dispatched[0]?.type).toBe(ASSISTANT_REQUEST_EVENT);
    expect(dispatched[0]?.detail.targetAgentId).toBe("code-reviewer");
    expect(dispatched[0]?.detail.message).toBe("Help refine the reviewer prompt.");
    expect(dispatched[0]?.detail.requestId).toBeTruthy();
  });
});

describe("Proposal normalizers and domain helpers", () => {
  it("normalizes agent_co_optimize aliases and protects immutable id on existing agents", () => {
    const raw: AiPatchProposal<string> = {
      id: "asg_1",
      rationale: "Tighten identity and instructions",
      patches: [
        { field: "display_name", label: "Display Name", before: "Bot", after: "Release Auditor", defaultSelected: true },
        { field: "agent_id", label: "ID", before: "bot", after: "release-auditor", defaultSelected: true },
        { field: "description", label: "Desc", before: "", after: "Audits release diffs", defaultSelected: true },
        { field: "system_prompt", label: "Prompt", before: "Help", after: "Verify every changelog entry.", defaultSelected: true },
      ],
    };

    const forNew = normalizeAgentCoOptimizeProposal(raw, true);
    expect(forNew.patches.map((patch) => patch.field)).toEqual(["name", "id", "description", "system"]);

    const forExisting = normalizeAgentCoOptimizeProposal(raw, false);
    expect(forExisting.patches.map((patch) => patch.field)).toEqual(["name", "description", "system"]);

    expect(agentPatchFromCoOptimizeValues({ name: "Release Auditor", id: "new-id" }, false)).toEqual({
      name: "Release Auditor",
    });
    expect(agentPatchFromCoOptimizeValues({ name: "Release Auditor", id: "new-id" }, true)).toEqual({
      name: "Release Auditor",
      id: "new-id",
    });
  });

  it("provides the three expected co-optimize presets and applies checked patches through onPatch", () => {
    expect(agentCoOptimizePresets().map((preset) => preset.label)).toEqual([
      "Structure & clarify",
      "Add safety guardrails",
      "Make concise",
    ]);

    const onPatch = vi.fn();
    const props = agentCoOptimizeAssistProps({
      config: { ...BLANK_AGENT_CONFIG, id: "reviewer", name: "Reviewer", system: "Check PRs." },
      isNew: false,
      selectedToolIds: ["read"],
      onPatch,
      onManageModels: vi.fn(),
    });
    expect(props.hasContent).toBe(true);
    expect(props.current).toMatchObject({ name: "Reviewer", system: "Check PRs.", tools: ["read"] });
    props.onApply({ system: "Check PRs thoroughly." }, []);
    expect(onPatch).toHaveBeenCalledWith({ system: "Check PRs thoroughly." });
    props.onUndo({ system: "Check PRs." }, {
      proposalId: "asg_1",
      appliedCount: 1,
      appliedFields: ["system"],
      previousValues: { system: "Check PRs." },
    });
    expect(onPatch).toHaveBeenLastCalledWith({ system: "Check PRs." });
  });

  it("normalizes schedule_parse cron and timezone patches", () => {
    const normalized = normalizeScheduleProposal({
      id: "asg_sched",
      sourceLabel: "Rule Engine",
      rationale: "Runs on weekdays (Mon-Fri) at 09:30.",
      patches: [
        { field: "cron", label: "Cron Expression", before: "0 9 * * *", after: "30 9 * * 1-5", defaultSelected: true },
        { field: "timezone", label: "Timezone", before: "UTC", after: "Asia/Shanghai", defaultSelected: true },
      ],
    });
    expect(normalized.patches.map((patch) => [patch.field, patch.after])).toEqual([
      ["expression", "30 9 * * 1-5"],
      ["timezone", "Asia/Shanghai"],
    ]);
  });

  it("normalizes single-field proposals with fallback aliases", () => {
    const trial = normalizeSingleFieldProposal(
      {
        id: "asg_trial",
        patches: [{ field: "prompt", label: "Prompt", before: "", after: "Audit CHANGELOG.md" }],
      },
      "trial_task",
      "Trial task",
      ["task", "prompt"],
    );
    expect(trial.patches[0]?.field).toBe("trial_task");
    expect(trial.patches[0]?.after).toBe("Audit CHANGELOG.md");
  });

  it("parses valid state_machine JSON and rejects invalid DSL safely", () => {
    const valid = parseStateMachineMachines(JSON.stringify({
      machines: [{
        name: "review_gate",
        initial: "draft",
        terminal: ["done"],
        transitions: [{ on: "read*", from: "draft", to: "done" }],
      }],
    }));
    expect(valid).toHaveLength(1);
    expect(valid?.[0]?.name).toBe("review_gate");

    expect(parseStateMachineMachines("not-json")).toBeNull();
    expect(parseStateMachineMachines(JSON.stringify({ machines: [] }))).toBeNull();
    expect(parseStateMachineMachines(JSON.stringify({ machines: [{ name: "broken" }] }))).toBeNull();
    expect(parseStateMachineMachines(JSON.stringify({
      machines: [{
        name: "bad_transition",
        initial: "a",
        transitions: [{ on: "", from: "a", to: "b" }],
      }],
    }))).toBeNull();
  });
});

describe("AgentInlineAssist and integrated editor rendering", () => {
  it("configures useAwakenObjectPatch with ws path, credentials, and renders empty vs populated triggers", () => {
    setResolvedWorkspace("team-a");
    const emptyHtml = renderEn(createElement(AgentInlineAssist, {
      kind: "agent_co_optimize",
      current: { name: "Release Bot", system: "" },
      values: { name: "Release Bot", system: "" },
      hasContent: false,
      triggerLabels: { generate: "Generate from title & tools", optimize: "AI Optimize" },
      onApply: vi.fn(),
      onUndo: vi.fn(),
    }));
    expect(emptyHtml).toContain("Generate from title &amp; tools");
    expect(capturedPatchOptions[0]?.api).toBe("/v1/workspaces/team-a/config/assist/suggest");
    expect(capturedPatchOptions[0]?.credentials).toBe("same-origin");

    const populatedHtml = renderEn(createElement(AgentInlineAssist, {
      kind: "agent_co_optimize",
      current: { name: "Release Bot", system: "Review changelogs." },
      values: { name: "Release Bot", system: "Review changelogs." },
      hasContent: true,
      presets: agentCoOptimizePresets(),
      allowCustomInstruction: true,
      triggerLabels: { generate: "Generate from title & tools", optimize: "AI Optimize" },
      onApply: vi.fn(),
      onUndo: vi.fn(),
    }));
    expect(populatedHtml).toContain("AI Optimize");
  });

  it("renders multi-field checkable AiPatchPreview and 409 model recovery action cleanly", () => {
    mockPatchHookState = {
      ...mockPatchHookState,
      isComplete: true,
      proposal: {
        id: "asg_multi",
        sourceLabel: "AI Proposal (gpt-5)",
        rationale: "Improve clarity and naming.",
        patches: [
          { field: "name", label: "Name", before: "Bot", after: "Release Bot", defaultSelected: true },
          { field: "system", label: "System instructions", before: "Help", after: "Review releases.", defaultSelected: true },
        ],
      },
    };
    const previewHtml = renderEn(createElement(AgentInlineAssist, {
      kind: "agent_co_optimize",
      current: { name: "Bot", system: "Help" },
      values: { name: "Bot", system: "Help" },
      hasContent: true,
      onApply: vi.fn(),
      onUndo: vi.fn(),
      copilotContext: {
        targetAgentId: "bot",
        buildMessage: () => "Continue in Copilot",
      },
    }));
    expect(previewHtml).toContain("AI Proposal (gpt-5)");
    expect(previewHtml).toContain("Improve clarity and naming.");
    expect(previewHtml).toContain("Select all");
    expect(previewHtml).toContain("Apply selected (2)");
    expect(previewHtml).toContain("Continue in Copilot");

    mockPatchHookState = {
      ...mockPatchHookState,
      isComplete: false,
      proposal: undefined,
      error: new Error(JSON.stringify({
        code: "assist_model_unavailable",
        status: 409,
        detail: "no active model",
      })),
    };
    const errorHtml = renderEn(createElement(AgentInlineAssist, {
      kind: "agent_co_optimize",
      current: { name: "Bot", system: "Help" },
      values: { name: "Bot", system: "Help" },
      hasContent: true,
      onApply: vi.fn(),
      onUndo: vi.fn(),
      onManageModels: vi.fn(),
    }));
    expect(errorHtml).toContain("no active model");
    expect(errorHtml).toContain("Manage models");
  });

  it("renders AgentTrialTask, StateMachineEditor (with StateDiagram preview), and ScheduleTimingFields cleanly", () => {
    const trialHtml = renderEn(createElement(AgentTrialTask, {
      value: "",
      onChange: vi.fn(),
    }));
    expect(trialHtml).toContain("Trial task");
    expect(trialHtml).toContain("Generate trial task");
    expect(trialHtml).toContain("Boundary task");

    mockPatchHookState = {
      ...mockPatchHookState,
      isComplete: true,
      proposal: {
        id: "asg_sm",
        sourceLabel: "AI Proposal",
        rationale: "Require reading before writing.",
        patches: [{
          field: "state_machine",
          label: "State machine",
          before: "",
          after: JSON.stringify({
            machines: [{
              name: "read_gate",
              initial: "unread",
              terminal: ["written"],
              transitions: [
                { on: "read*", from: "unread", to: "read" },
                { on: "write*", from: "read", to: "written" },
              ],
            }],
          }),
          defaultSelected: true,
        }],
      },
    };
    const smHtml = renderEn(createElement(StateMachineEditor, {
      value: { machines: [] },
      onChange: vi.fn(),
      onOpenSource: vi.fn(),
    }));
    expect(smHtml).toContain("Generate state machine rule");
    expect(smHtml).toContain("read_gate");
    expect(smHtml).toContain("<svg");

    mockPatchHookState = {
      ...mockPatchHookState,
      proposal: undefined,
      isComplete: false,
    };
    const scheduleHtml = renderEn(createElement(ScheduleTimingFields, {
      expression: "0 9 * * 1-5",
      timezone: "UTC",
      summary: "Every weekday at 09:00",
      onExpression: vi.fn(),
      onTimezone: vi.fn(),
    }));
    expect(scheduleHtml).toContain("Natural-language schedule");
    expect(scheduleHtml).toContain("Every weekday at 9:30 AM");
    expect(scheduleHtml).toContain("Parse");
  });

  it("renders AgentConfigurationEditor with co-optimize bar while preserving all existing field labels", () => {
    const baseProps = {
      location: { section: "instructions" as const },
      focusDestination: createRef<HTMLElement | null>(),
      isNew: true,
      readyModels: [],
      allModels: [],
      runtimes: [],
      tools: [],
      toolsets: [],
      plugins: [],
      credentials: [],
      resources: [],
      changed: () => false,
      onLocationChange: vi.fn(),
      onOpenPath: vi.fn(),
      onRawChange: vi.fn(),
      onRawValidityChange: vi.fn(),
      onPluginValidityChange: vi.fn(),
      onPatch: vi.fn(),
      onApplyControlledModifications: vi.fn(),
      onManageModels: vi.fn(),
      onResourcesChange: vi.fn(),
      onResourceFileUploaded: vi.fn(),
      onRetryResources: vi.fn(),
      onValidityChange: vi.fn(),
    };

    const queryClient = new QueryClient();
    const wrapConfig = (node: React.ReactElement) => {
      const router = createMemoryRouter([{ path: "/", element: node }], { initialEntries: ["/"] });
      return renderToStaticMarkup(
        createElement(QueryClientProvider, {
          client: queryClient,
          children: createElement(AgentsI18nProvider, {
            initialLocale: "en",
            children: createElement(AppProvider, {
              children: createElement(ToastProvider, {
                children: createElement(RouterProvider, { router }),
              }),
            }),
          }),
        }),
      );
    };

    const emptyHtml = wrapConfig(createElement(AgentConfigurationEditor, {
      ...baseProps,
      config: { ...BLANK_AGENT_CONFIG, system: "" },
    }));
    expect(emptyHtml).toContain("System instructions");
    expect(emptyHtml).toContain("Name");
    expect(emptyHtml).toContain("Agent ID");
    expect(emptyHtml).toContain("Description");
    expect(emptyHtml).toContain("Generate from title &amp; tools");

    const populatedHtml = wrapConfig(createElement(AgentConfigurationEditor, {
      ...baseProps,
      config: { ...BLANK_AGENT_CONFIG, name: "Reviewer", system: "Review pull requests carefully." },
    }));
    expect(populatedHtml).toContain("AI Optimize");
    expect(populatedHtml).toContain("System instructions");
  });

  it("renders SkillBundleEditor with skill_draft inline assist for SKILL.md", () => {
    const queryClient = new QueryClient();
    const wrap = (node: React.ReactElement) => {
      const router = createMemoryRouter([{ path: "/", element: node }], { initialEntries: ["/"] });
      return renderToStaticMarkup(
        createElement(QueryClientProvider, {
          client: queryClient,
          children: createElement(AgentsI18nProvider, {
            initialLocale: "en",
            children: createElement(AppProvider, {
              children: createElement(ConfirmProvider, {
                children: createElement(RouterProvider, { router }),
              }),
            }),
          }),
        }),
      );
    };

    const emptySkillHtml = wrap(createElement(SkillBundleEditor, {
      path: "/v1/skills",
      inline: true,
      proposal: {
        displayTitle: "Changelog Auditor",
        bundleSha256: `sha256:${"a".repeat(64)}`,
        files: [{ path: "SKILL.md", content: "", executable: false }],
      },
      onClose: vi.fn(),
      onPublished: vi.fn(),
    }));
    expect(emptySkillHtml).toContain("Generate SKILL.md");
    expect(emptySkillHtml).toContain("File content");

    const filledSkillHtml = wrap(createElement(SkillBundleEditor, {
      path: "/v1/skills",
      inline: true,
      proposal: {
        displayTitle: "Changelog Auditor",
        bundleSha256: `sha256:${"b".repeat(64)}`,
        files: [{ path: "SKILL.md", content: "# Changelog Auditor\nInspect diffs.", executable: false }],
      },
      onClose: vi.fn(),
      onPublished: vi.fn(),
    }));
    expect(filledSkillHtml).toContain("AI Optimize");
    expect(filledSkillHtml).toContain("File content");
  });

  it("renders streaming state and computes exact partial undo snapshots for multi-field patches", () => {
    mockPatchHookState = {
      ...mockPatchHookState,
      isLoading: true,
    };
    const streamingHtml = renderEn(createElement(AgentInlineAssist, {
      kind: "agent_co_optimize",
      current: { name: "Bot", system: "" },
      values: { name: "Bot", system: "" },
      hasContent: false,
      onApply: vi.fn(),
      onUndo: vi.fn(),
    }));
    expect(streamingHtml).toContain('data-status="streaming"');
    expect(streamingHtml).toContain("Cancel");

    const patches = [
      { field: "name" as const, label: "Name", before: "Old", after: "New", defaultSelected: true },
      { field: "description" as const, label: "Description", before: "Old desc", after: "New desc", defaultSelected: false },
      { field: "system" as const, label: "System instructions", before: "Old sys", after: "New sys", defaultSelected: true },
    ];
    const selected = resolveInitialPatchSelection(patches);
    expect(selected).toEqual(["name", "system"]);
    const undo = buildPatchUndoSnapshot(
      { name: "Old", description: "Old desc", system: "Old sys" },
      patches.filter((patch) => selected.includes(patch.field)),
    );
    expect(undo).toEqual({ name: "Old", system: "Old sys" });
  });
});
