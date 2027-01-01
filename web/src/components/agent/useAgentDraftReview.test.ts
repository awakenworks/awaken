import { createElement } from "react";
import { renderToStaticMarkup } from "react-dom/server";
import { afterEach, describe, expect, it, vi } from "vitest";
import { BLANK_AGENT_CONFIG } from "./AgentEditorChrome";
import type { ValidationResult } from "../../lib/api/types";

const harness = vi.hoisted(() => ({
  refs: [] as Array<{ current: unknown }>,
  refIndex: 0,
  effects: [] as Array<() => unknown>,
  layoutEffects: [] as Array<() => unknown>,
  postMock: vi.fn(),
  invalidateQueries: vi.fn(),
  fetchQuery: vi.fn(),
  latestReview: undefined as unknown,
}));

vi.mock("react", async (original) => {
  const actual = await original<typeof import("react")>();
  return {
    ...actual,
    useState: <T,>(initial: T | (() => T)) => [
      typeof initial === "function" ? (initial as () => T)() : initial,
      vi.fn(),
    ],
    useRef: <T,>(initial: T) => {
      const idx = harness.refIndex++;
      if (idx >= harness.refs.length) harness.refs.push({ current: initial });
      return harness.refs[idx] as { current: T };
    },
    useEffect: (effect: () => unknown) => {
      harness.effects.push(effect);
    },
    useLayoutEffect: (effect: () => unknown) => {
      harness.layoutEffects.push(effect);
    },
  };
});

vi.mock("@tanstack/react-query", () => ({
  useQueryClient: () => ({
    invalidateQueries: harness.invalidateQueries,
    fetchQuery: harness.fetchQuery,
  }),
  useMutation: () => ({ mutate: vi.fn(), isPending: false }),
}));

vi.mock("../../lib/api/client", () => ({
  api: { post: (...args: unknown[]) => harness.postMock(...args) },
  ws: (path: string) => `/w/default${path}`,
  agentConfigQuery: vi.fn(),
  agentResourcesQuery: vi.fn(),
}));

import { useAgentDraftReview } from "./useAgentDraftReview";

function mountReview(overrides: Partial<Parameters<typeof useAgentDraftReview>[0]> = {}) {
  harness.refs = [];
  harness.refIndex = 0;
  harness.effects = [];
  harness.layoutEffects = [];
  const onOpenPublish = vi.fn();
  const onChecked = vi.fn();
  const onIssues = vi.fn();
  const onError = vi.fn();
  const saveConfig = vi.fn(async () => 1 as number | undefined);
  const saveResources = vi.fn(async () => {});

  const opts: Parameters<typeof useAgentDraftReview>[0] = {
    workspaceId: "default",
    agentId: "specialist",
    config: { ...BLANK_AGENT_CONFIG, id: "specialist", name: "Specialist" },
    dirty: false,
    canSave: true,
    readyModels: 1,
    savedDraftAvailable: true,
    blank: BLANK_AGENT_CONFIG,
    setConfig: vi.fn(),
    setDirty: vi.fn(),
    onIssues,
    onChecked,
    onOpenPublish,
    saveConfig,
    saveResources,
    onError,
    ...overrides,
  };

  function renderWith(
    nextOpts: Parameters<typeof useAgentDraftReview>[0],
    { commit = true }: { commit?: boolean } = {},
  ) {
    harness.fetchQuery.mockResolvedValue({ ...nextOpts.config, generation: nextOpts.config.generation ?? 1 });
    harness.refIndex = 0;
    harness.effects = [];
    harness.layoutEffects = [];
    function Probe() {
      harness.latestReview = useAgentDraftReview(nextOpts);
      return null;
    }
    renderToStaticMarkup(createElement(Probe));
    if (commit) {
      for (const effect of harness.layoutEffects) effect();
    }
    return harness.latestReview as ReturnType<typeof useAgentDraftReview>;
  }

  const review = renderWith(opts);
  return {
    review,
    rerender: (
      nextOverrides: Partial<Parameters<typeof useAgentDraftReview>[0]>,
      renderOpts?: { commit?: boolean },
    ) => renderWith({ ...opts, ...nextOverrides }, renderOpts),
    onOpenPublish,
    onChecked,
    onIssues,
    onError,
    saveConfig,
    saveResources,
  };
}

afterEach(() => {
  vi.clearAllMocks();
});

describe("useAgentDraftReview savedCreation vs preparePublish race", () => {
  it("keeps in-flight preparePublish alive on savedCreation transition when reset is guarded", async () => {
    let resolveValidate!: (value: ValidationResult) => void;
    harness.postMock.mockImplementation(
      () => new Promise<ValidationResult>((resolve) => { resolveValidate = resolve; }),
    );

    const { review, onOpenPublish } = mountReview();
    expect(review.preparingPublish()).toBe(false);

    const pending = review.preparePublish(false);
    // Allow saveDraft microtasks to reach api.post(/validate)
    await vi.waitFor(() => expect(harness.postMock).toHaveBeenCalledTimes(1));
    expect(review.preparingPublish()).toBe(true);

    // Mirror agent-editor.tsx route transition right after Save (`new` -> `<specialist>`):
    // when savedCreation is true and publish preparation is in flight, reset() must NOT run.
    const savedCreation = true;
    if (!savedCreation || !review.preparingPublish()) review.reset();

    resolveValidate({ valid: true, issues: [] });
    await pending;

    expect(review.preparingPublish()).toBe(false);
    expect(onOpenPublish).toHaveBeenCalledTimes(1);
  });

  it("cancels in-flight preparePublish when navigating to a different agent (savedCreation=false)", async () => {
    let resolveValidate!: (value: ValidationResult) => void;
    harness.postMock.mockImplementation(
      () => new Promise<ValidationResult>((resolve) => { resolveValidate = resolve; }),
    );

    const { review, onOpenPublish } = mountReview();
    const pending = review.preparePublish(false);
    await vi.waitFor(() => expect(harness.postMock).toHaveBeenCalledTimes(1));
    expect(review.preparingPublish()).toBe(true);

    // Navigating away to another agent (savedCreation=false) must still reset and suppress
    // the stale publish dialog from the previous agent.
    const savedCreation = false;
    if (!savedCreation || !review.preparingPublish()) review.reset();

    resolveValidate({ valid: true, issues: [] });
    await pending;

    expect(onOpenPublish).not.toHaveBeenCalled();
  });

  it("still resets review on savedCreation when no publish preparation is in flight", () => {
    const { review } = mountReview();
    expect(review.preparingPublish()).toBe(false);
    const resetSpy = vi.spyOn(review, "reset");

    const savedCreation = true;
    if (!savedCreation || !review.preparingPublish()) review.reset();

    expect(resetSpy).toHaveBeenCalledTimes(1);
  });

  it("reads the latest agentId synchronously on layout commit before passive effects flush", async () => {
    harness.postMock.mockResolvedValue({ valid: true, issues: [] } satisfies ValidationResult);

    // Initial render while route is still /agents/new
    const mounted = mountReview({
      agentId: "new",
      savedDraftAvailable: false,
      config: { ...BLANK_AGENT_CONFIG, id: "new", name: "Primary Research" },
      dirty: true,
    });

    // Save completes and route transitions `new` -> `primary--research`.
    // Commit layout effects WITHOUT flushing passive useEffect hooks, then immediately click Publish.
    const nextConfig = { ...BLANK_AGENT_CONFIG, id: "primary--research", name: "Primary Research" };
    const updatedReview = mounted.rerender({
      agentId: "primary--research",
      savedDraftAvailable: true,
      config: nextConfig,
      dirty: false,
    });

    await updatedReview.preparePublish(false);

    expect(harness.postMock).toHaveBeenCalledTimes(1);
    expect(harness.postMock).toHaveBeenCalledWith(
      "/w/default/v1/config/agents/primary--research/validate",
      expect.objectContaining({ id: "primary--research" }),
    );
    expect(mounted.onOpenPublish).toHaveBeenCalledTimes(1);
  });

  it("does not let an uncommitted concurrent transition render with canSave=false poison optionsRef", async () => {
    harness.postMock.mockResolvedValue({ valid: true, issues: [] } satisfies ValidationResult);

    // Committed render where Save enabled Publish (canSave=true).
    const mounted = mountReview({
      agentId: "primary--research",
      savedDraftAvailable: true,
      canSave: true,
      config: { ...BLANK_AGENT_CONFIG, id: "primary--research", name: "Primary Research" },
      dirty: false,
    });

    // Simulate React Router's interruptible startTransition render while the
    // new route's query is momentarily loading (`canSave: false`), BEFORE commit.
    mounted.rerender(
      {
        agentId: "primary--research",
        savedDraftAvailable: false,
        canSave: false,
        dirty: false,
      },
      { commit: false },
    );

    // A click on the still-committed Publish button must observe the committed
    // options (`canSave: true`) rather than silently returning on the uncommitted render.
    await mounted.review.preparePublish(false);

    expect(harness.postMock).toHaveBeenCalledTimes(1);
    expect(harness.postMock).toHaveBeenCalledWith(
      "/w/default/v1/config/agents/primary--research/validate",
      expect.objectContaining({ id: "primary--research" }),
    );
    expect(mounted.onOpenPublish).toHaveBeenCalledTimes(1);
  });
});
