import { createElement } from "react";
import { renderToStaticMarkup } from "react-dom/server";
import { describe, expect, it, vi } from "vitest";
import { EMPTY_LIVE_PREVIEW, projectManagedSessionRuntime } from "@awaken/managed-session-projection";
import type { Environment, Session } from "../lib/api/types";
import type { SessionLogPresentation } from "../lib/useSessionLog";
import { SESSION_STREAM_POLICY, transitionSessionLivePhase, type SessionLiveEvent, type SessionLivePhase } from "../lib/session-view";

const useQueryStub = vi.hoisted(() => vi.fn());
const routeSearch = vi.hoisted(() => ({ value: "" }));
const useSessionLogStub = vi.hoisted(() => vi.fn());

vi.mock("@tanstack/react-query", async (importOriginal) => ({
  ...await importOriginal<typeof import("@tanstack/react-query")>(),
  useQueries: () => [],
  useMutation: () => ({ error: null, isPending: false, mutate: vi.fn() }),
  useQuery: useQueryStub,
  useQueryClient: () => ({ invalidateQueries: vi.fn(), setQueryData: vi.fn() }),
}));
vi.mock("react-router", async () => {
  const React = await import("react");
  return {
    Link: ({ children, to }: { children?: import("react").ReactNode; to: unknown }) =>
      React.createElement("a", { href: String(to) }, children),
    useParams: () => ({ sid: "session", ws: "default" }),
    useLocation: () => ({ pathname: "/w/default/sessions/session" }),
    useSearchParams: () => [new URLSearchParams(routeSearch.value), vi.fn()],
  };
});
vi.mock("../lib/api/client", async (importOriginal) => ({
  // The fixture replaces IO only; protocol errors retain the one real class.
  ...await importOriginal<typeof import("../lib/api/client")>(),
  api: { get: vi.fn(), post: vi.fn() },
  ws: (path: string) => path,
}));
vi.mock("../lib/app-state", () => ({
  useApp: () => ({ locale: "en", t: (english: string) => english }),
}));
vi.mock("../lib/useSessionLog", async (importOriginal) => ({
  ...await importOriginal<typeof import("../lib/useSessionLog")>(),
  useSessionLog: useSessionLogStub,
}));
vi.mock("../components/ui", async (importOriginal) => ({
  ...await importOriginal<typeof import("../components/ui")>(),
  useConfirm: () => async () => false,
  useToast: () => ({ err: vi.fn(), ok: vi.fn() }),
}));
vi.mock("../components/session/TraceView", () => ({ default: () => null }));
vi.mock("../components/session/SessionFiles", () => ({ default: () => null }));
vi.mock("../components/session/SessionIntegrations", () => ({ default: () => null }));
vi.mock("../components/session/SessionThreads", () => ({ default: () => null }));

import SessionDetailSurface, { managedMoneyLabel, outcomeTone, sessionConfigDestinations, sessionDetailLiveStream, sessionEnvironmentName, sessionMcpPolicies, sessionRuntime, sessionSummaryRefetchInterval, withoutQuickstartProvenance } from "./session-detail";
import { sessionEventSearch, sessionPrimaryView, sessionThreadSearch, sessionViewFromSearch, sessionViewSearch } from "../lib/session-view";

function session(model: string): Session {
  return {
    id: "session",
    type: "session",
    agent: {
      id: "agent",
      type: "agent",
      description: null,
      execution_identity: { type: "service_account" },
      mcp_servers: [],
      model: { id: model },
      multiagent: null,
      name: "Agent",
      skills: [],
      system: null,
      tools: [],
      version: 1,
    },
    archived_at: null,
    async_tools: { type: "disabled" },
    budget: null,
    created_at: "2026-01-01T00:00:00Z",
    environment_id: "env_default",
    updated_at: "2026-01-01T00:00:00Z",
    metadata: {},
    resources: [],
    outcome_evaluations: [],
    status: "idle",
    stats: {},
    title: null,
    usage: {},
    vault_ids: [],
  };
}

function renderSessionDetailWithPresentation(
  presentation: SessionLogPresentation,
  loadError: Error | null = null,
  projectionError: Error | null = null,
  status: Session["status"] = "idle",
): string {
  const value = { ...session("model"), status };
  useQueryStub.mockImplementation(({ queryKey }: { queryKey: readonly unknown[] }) =>
    queryKey[0] === "session-resource-manifest"
      ? { data: { revision: 0, desired_revision: 0, applied_revision: 0, phase: "active", resources: [], inputs: [], skills: [], mutations: { files: true, replace_manifest: true, repository_credentials: true } }, error: null, refetch: vi.fn() }
      : queryKey[0] === "session-execution-evidence"
      ? { data: { session_id: "session", agent_id: "agent", model: "model", execution_model_ref: "model", runs: [] }, error: null, refetch: vi.fn() }
      : queryKey[0] === "session"
      ? { data: value, error: null, refetch: vi.fn() }
      : { data: { data: [] }, error: null, refetch: vi.fn() });
  const runtime = projectManagedSessionRuntime([{
    id: "idle",
    type: "session.status_idle",
    processed_at: "t0",
    stop_reason: { type: "end_turn" },
    stop_details: null,
  }]);
  useSessionLogStub.mockReturnValue({
    applyPending: vi.fn(),
    freshCount: 0,
    loadError,
    log: [],
    preview: EMPTY_LIVE_PREVIEW,
    presentation,
    projectionError,
    refetch: vi.fn(),
    results: new Map(),
    runtime,
    send: vi.fn(),
    sendError: null,
  });
  return renderToStaticMarkup(createElement(SessionDetailSurface));
}

describe("sessionViewFromSearch", () => {
  it("keeps exact event coordinates only when navigating to Trace", () => {
    // N4 Trace retains event and unrelated query; N5 another view clears event;
    // N6 Chat removes both presentation coordinates. The input never mutates.
    const original = new URLSearchParams("view=trace&event=evt-1&from=quickstart");
    expect(sessionViewSearch(original, "activity").toString()).toBe("view=activity&event=evt-1&from=quickstart");
    expect(sessionViewSearch(original, "inputs").toString()).toBe("view=inputs&from=quickstart");
    expect(sessionViewSearch(original, "chat").toString()).toBe("from=quickstart");
    expect(original.toString()).toBe("view=trace&event=evt-1&from=quickstart");
  });

  it("routes exact event links to Trace and rejects unknown view names", () => {
    // Decision table: an event always owns Trace; a known view is preserved;
    // an unknown or absent view returns the safe conversation default.
    expect(sessionViewFromSearch("artifacts", null)).toBe("artifacts");
    expect(sessionViewFromSearch("artifacts", "evt-1")).toBe("activity");
    // URL1 saved old links share one canonical surface; URL2 exact thread and
    // event coordinates survive inspection; URL3 selecting another thread
    // clears only its stale event, retaining unrelated context.
    expect(sessionViewFromSearch("trace", null)).toBe("activity");
    expect(sessionViewFromSearch("collaboration", null)).toBe("activity");
    const selected = new URLSearchParams("view=activity&thread=child&from=quickstart");
    expect(sessionEventSearch(selected, "event").toString()).toBe("view=activity&thread=child&from=quickstart&event=event");
    expect(sessionThreadSearch(sessionEventSearch(selected, "event"), "other").toString()).toBe("view=activity&thread=other&from=quickstart");
    expect(sessionViewFromSearch("unknown", null)).toBe("chat");
    expect(sessionViewFromSearch(null, null)).toBe("chat");
  });
});

describe("Session detail transport presentation", () => {
  it("polls full execution history only while configuration is being inspected", () => {
    // DT-READ-LOAD: C1 inspector open/closed; C2 Run active/settled. R1 closed
    // (chat or inputs), either state -> no full-history interval. R2 open+
    // active -> 2s; R3 open+settled -> 15s. The ordinary Session/Event reads
    // retain their own cadence; inspection reuses one query and no new timer.
    try {
      for (const [view, status, expected] of [
        ["chat", "running", false], ["inputs", "idle", false],
        ["configuration", "running", 2_000], ["configuration", "idle", 15_000],
      ] as const) {
        routeSearch.value = `view=${view}`;
        renderSessionDetailWithPresentation({ active: false, admission: { canInterrupt: false, canResolveTools: false, canSendMessage: true }, needsRecovery: false, pendingToolIds: new Set(), phase: "idle", sending: false }, null, null, status);
        const read = [...useQueryStub.mock.calls].reverse().find(call => call[0].queryKey[0] === "session-execution-evidence")![0];
        expect(typeof read.refetchInterval === "function" ? read.refetchInterval() : read.refetchInterval).toBe(expected);
      }
    } finally { routeSearch.value = ""; }
  });
  it("refreshes active aggregate truth promptly without replacing its authority", () => {
    // Causes: A1 aggregate running/rescheduling or future unfamiliar status;
    // A2 settled idle/terminated; A3 initial status absent before first GET.
    // Effects: E1 active/unknown supplied state polls at 2s so the UI does not
    // retain a stale Stop action for 15s after completion; E2 settled/absent
    // state uses 15s. The aggregate remains authoritative in every rule.
    // | Rule | Aggregate | Interval | Presentation owner |
    // |---|---|---|---|
    // | S1 | running/rescheduling/future | 2s | existing projection |
    // | S2 | idle/terminated/absent | 15s | existing projection |
    expect(sessionSummaryRefetchInterval("running")).toBe(2_000);
    expect(sessionSummaryRefetchInterval("rescheduling")).toBe(2_000);
    expect(sessionSummaryRefetchInterval("future" as Session["status"])).toBe(2_000);
    expect(sessionSummaryRefetchInterval("idle")).toBe(15_000);
    expect(sessionSummaryRefetchInterval("terminated")).toBe(15_000);
    expect(sessionSummaryRefetchInterval()).toBe(15_000);
    // DT-OUTCOME-POLL: active ungraded Outcome keeps 2s refresh on non-terminated
    // Sessions so verdicts appear promptly, but terminated stays at 15s.
    expect(sessionSummaryRefetchInterval("idle", true)).toBe(2_000);
    expect(sessionSummaryRefetchInterval("running", true)).toBe(2_000);
    expect(sessionSummaryRefetchInterval("terminated", true)).toBe(15_000);
    expect(sessionSummaryRefetchInterval(undefined, true)).toBe(2_000);
  });

  it("keeps SSE subscribed for every non-terminated Session without mount-time abort churn", () => {
    // DT-LIVE-STREAM (Equivalence Partitioning + State Transitions):
    expect(sessionDetailLiveStream(undefined)).toBe(false);
    expect(sessionDetailLiveStream("idle")).toBe(true);
    expect(sessionDetailLiveStream("running")).toBe(true);
    expect(sessionDetailLiveStream("rescheduling")).toBe(true);
    expect(sessionDetailLiveStream("future" as Session["status"])).toBe(true);
    expect(sessionDetailLiveStream("terminated")).toBe(false);

    const lifecycle = [undefined, "idle", "running", "idle", "terminated"] as const;
    expect(lifecycle.map((s) => sessionDetailLiveStream(s))).toEqual([false, true, true, true, false]);
    expect(([undefined, "terminated"] as const).map((s) => sessionDetailLiveStream(s))).toEqual([false, false]);

    const idlePresentation: SessionLogPresentation = {
      active: false,
      admission: { canInterrupt: false, canResolveTools: false, canSendMessage: true },
      needsRecovery: false,
      pendingToolIds: new Set(),
      phase: "idle",
      sending: false,
    };
    for (const [status, expectedLive] of [
      ["idle", true],
      ["running", true],
      ["rescheduling", true],
      ["terminated", false],
    ] as const) {
      useSessionLogStub.mockClear();
      renderSessionDetailWithPresentation(idlePresentation, null, null, status);
      const opts = useSessionLogStub.mock.calls.at(-1)?.[2] as { live?: boolean; followLive?: boolean } | undefined;
      expect(opts?.live).toBe(expectedLive);
      expect(opts?.followLive).toBe(true);
    }
    useSessionLogStub.mockClear();
    useQueryStub.mockImplementation(({ queryKey }: { queryKey: readonly unknown[] }) =>
      queryKey[0] === "session-resource-manifest"
        ? { data: { revision: 0, desired_revision: 0, applied_revision: 0, phase: "active", resources: [], inputs: [], skills: [], mutations: { files: true, replace_manifest: true, repository_credentials: true } }, error: null, refetch: vi.fn() }
        : queryKey[0] === "session"
        ? { data: undefined, error: null, refetch: vi.fn() }
        : { data: { data: [] }, error: null, refetch: vi.fn() });
    renderToStaticMarkup(createElement(SessionDetailSurface));
    expect((useSessionLogStub.mock.calls.at(-1)?.[2] as { live?: boolean } | undefined)?.live).toBe(false);
  });

  it("enforces Session SSE lifecycle FSM invariants (zero mount churn, idle liveness, terminal close)", () => {
    const runTrace = (events: readonly SessionLiveEvent[]) => {
      let phase: SessionLivePhase = "loading";
      const effects: string[] = [];
      const phases: SessionLivePhase[] = [];
      for (const event of events) {
        const next = transitionSessionLivePhase(phase, event);
        phase = next.phase;
        phases.push(phase);
        effects.push(next.effect);
      }
      return { phases, effects };
    };

    // Invariant 1: loading -> terminated NEVER opens SSE (zero 7ms abort churn).
    expect(runTrace([{ type: "snapshot_loaded", status: "terminated" }])).toEqual({
      phases: ["closed"],
      effects: ["none"],
    });

    // Invariant 2: running -> idle -> running -> terminated opens once, stays subscribed on idle, closes once.
    expect(runTrace([
      { type: "snapshot_loaded", status: "running" },
      { type: "status_changed", status: "idle" },
      { type: "status_changed", status: "rescheduling" },
      { type: "status_changed", status: "running" },
      { type: "status_changed", status: "terminated" },
    ])).toEqual({
      phases: ["subscribed", "subscribed", "subscribed", "subscribed", "closed"],
      effects: ["open_sse", "none", "none", "none", "close_sse"],
    });

    // Invariant 3: switching sessions resets to loading and closes prior live SSE.
    expect(runTrace([
      { type: "snapshot_loaded", status: "idle" },
      { type: "reset" },
      { type: "snapshot_loaded", status: "terminated" },
    ])).toEqual({
      phases: ["subscribed", "loading", "closed"],
      effects: ["open_sse", "close_sse", "none"],
    });

    // Exhaustive policy table covers every protocol status explicitly.
    expect(Object.keys(SESSION_STREAM_POLICY).sort()).toEqual(["idle", "rescheduling", "running", "terminated"]);
  });
  // Peer identity decision rule: a linked shared Transcript may have a React
  // peer installed by Cowork; this renderer and its hooks must still share the
  // Console React instance. Render real shared primitives (do not mock hooks),
  // so a second dispatcher fails these submitting/recovery journeys.
  it("presents one submitting state while the shared Transcript is sending", () => {
    /**
     * Cause/effect graph: C1 the durable aggregate and committed Event truth are
     * idle; C2 the one SessionLog Events POST is pending; C3 Session Detail and
     * Transcript render from that exact shared log. Effects: E1 Transcript shows
     * active work; E2 the detail status must not simultaneously present idle.
     *
     * | Rule | committed phase | shared send | Transcript | detail status |
     * |---|---|---|---|---|
     * | SP1 | idle | pending | working | non-idle/submitting |
     * | SP2 | idle | settled | idle | idle |
     *
     * The real component receives one mocked SessionLog presentation; no local
     * status recomputation or second pending projection is available to drift.
     */
    const markup = renderSessionDetailWithPresentation({
      active: true,
      admission: { canInterrupt: false, canResolveTools: false, canSendMessage: false },
      needsRecovery: false,
      pendingToolIds: new Set<string>(),
      phase: "submitting",
      sending: true,
    });
    const text = markup
      .replaceAll(/<!--.*?-->/g, "")
      .replaceAll(/<[^>]+>/g, " ")
      .replaceAll(/\s+/g, " ");
    expect(markup).toContain('data-phase="submitting"');
    expect(text).toContain("Sending request");
    expect(text).toContain("Agent is working");
    expect(text).not.toContain("Status idle");
    expect(text).not.toContain("Stop run");
  });

  it("removes the destructive run action when the committed Session is idle", () => {
    // S1 aggregate/Event projection idle + no pending tool + no local send ->
    // admission forbids interrupt, so no misleading Stop/Recover action.
    // S2 an active or damaged run with interrupt admission is covered by the
    // existing recovery case and live Session browser checks. The detail only
    // renders admission; it does not infer another run state from status text.
    const markup = renderSessionDetailWithPresentation({
      active: false,
      admission: { canInterrupt: false, canResolveTools: false, canSendMessage: true },
      needsRecovery: false,
      pendingToolIds: new Set<string>(),
      phase: "idle",
      sending: false,
    });
    expect(markup).toContain('data-phase="idle"');
    expect(markup).toContain("Ready for your next message");
    expect(markup).not.toContain("Stop run");
    expect(markup).not.toContain("Recover run");
  });

  it("names healthy pending work as an end action, while damaged history retains recovery", () => {
    /**
     * Causes: C1 committed pending tool; C2 projection healthy/damaged; C3
     * interrupt admission remains the one protocol-controlled operation.
     * Effects: E1 healthy wait says End pending run, never implies the tool
     * resumes; E2 damaged projection says Recover run, never implies its tool
     * is safely reviewable; E3 neither view adds a second command path.
     *
     * | Rule | Pending | Projection | Action label |
     * |---|---|---|---|
     * | RC1 | yes | healthy | End pending run |
     * | RC2 | yes | damaged | Recover run |
     * | RC3 | no | healthy + idle | no action (test above) |
     */
    const pending = {
      active: false,
      admission: { canInterrupt: true, canResolveTools: true, canSendMessage: false },
      needsRecovery: true,
      pendingToolIds: new Set(["write-1"]),
      phase: "idle" as const,
      sending: false,
    };
    const healthy = renderSessionDetailWithPresentation(pending);
    expect(healthy).toContain("End pending run");
    expect(healthy).not.toContain("Recover run");
    const damaged = renderSessionDetailWithPresentation({
      ...pending,
      admission: { canInterrupt: true, canResolveTools: false, canSendMessage: false },
    }, null, new Error("Committed history is inconsistent"));
    expect(damaged).toContain("Recover run");
    expect(damaged).not.toContain("End pending run");
  });

  it("keeps only the pure recovery control available for a damaged projection", () => {
    /**
     * Cause/effect graph: C1 aggregate truth is known nonterminal; C2 the
     * authoritative Events GET rejects an unreconstructable Awaiting ticket;
     * C3 no trustworthy pending card is visible.
     * Effects: E1 ordinary message/reply input stays disabled; E2 Session Detail
     * renders one enabled Recover control backed by its pure user.interrupt path;
     * E3 it does not mislabel that control as ordinary Stop.
     *
     * | Rule | Aggregate | Projection | Presentation admission | Effects |
     * |---|---|---|---|---|
     * | RP1 | idle | damaged | interrupt only | E1 + E2 + E3 |
     * | RP2 | terminal/unknown | damaged | deny all | projection tests own |
     *
     * The protocol decision table separately proves that only a one-event
     * user.interrupt batch may cross damaged reply authority.
     */
    const markup = renderSessionDetailWithPresentation({
      active: false,
      admission: { canInterrupt: true, canResolveTools: false, canSendMessage: false },
      needsRecovery: true,
      pendingToolIds: new Set<string>(),
      phase: "idle",
      sending: false,
    }, new Error("Awaiting Run has no answerable ticket"));
    const text = markup
      .replaceAll(/<!--.*?-->/g, "")
      .replaceAll(/<[^>]+>/g, " ")
      .replaceAll(/\s+/g, " ");
    const recoveryButton = markup.match(/<button[^>]*data-variant="danger"[^>]*>/)?.[0];

    expect(text).toContain("Recover run");
    expect(text).not.toContain("Stop run");
    expect(text).toContain("Awaiting Run has no answerable ticket");
    expect(markup).toContain(
      'placeholder="Session input is not available in the current state."',
    );
    expect(recoveryButton).toBeDefined();
    expect(recoveryButton).not.toContain("disabled");
  });
});

describe("withoutQuickstartProvenance", () => {
  it("dismisses only the one-time handoff while preserving Session coordinates", () => {
    // Cause/effect decision table: R1 Quickstart provenance with view/event ->
    // remove only `from` and preserve both execution coordinates; R2 no
    // provenance -> preserve the existing query. Dismissal affects guidance
    // only and never changes durable Session state or its selected evidence.
    expect(withoutQuickstartProvenance(new URLSearchParams(
      "from=quickstart&view=trace&event=evt-1",
    )).toString()).toBe("view=trace&event=evt-1");
    expect(withoutQuickstartProvenance(new URLSearchParams(
      "view=artifacts",
    )).toString()).toBe("view=artifacts");
  });
});

describe("sessionRuntime", () => {
  it("reads the frozen runtime coordinate without deriving it from model syntax", () => {
    // DT-RUNTIME: original backend present -> exact value; absent legacy record
    // -> null. A model name can never act as backend execution evidence.
    expect(sessionRuntime({ backend_ref: "acp:codex" })).toBe("acp:codex");
    expect(sessionRuntime({ backend_ref: "native" })).toBe("native");
    expect(sessionRuntime({})).toBeNull();
    expect(sessionRuntime(undefined)).toBeNull();
  });
});

describe("sessionEnvironmentName", () => {
  const environment = {
    id: "env_9e41876c",
    type: "environment",
    name: "Release review sandbox",
    config: { type: "cloud" },
    metadata: {},
    created_at: "2026-01-01T00:00:00Z",
    updated_at: "2026-01-01T00:00:00Z",
  } satisfies Environment;

  it("uses a human name while retaining an id fallback for deleted environments", () => {
    expect(sessionEnvironmentName(environment.id, [environment], "Default")).toBe(environment.name);
    expect(sessionEnvironmentName("env_deleted", [environment], "Default")).toBe("env_deleted");
    expect(sessionEnvironmentName(null, [environment], "Default")).toBe("Default");
  });
});

describe("sessionMcpPolicies", () => {
  it("shows the policy frozen into the Session Agent snapshot", () => {
    const value = session("model");
    value.agent.mcp_servers = [{ type: "url", name: "docs", url: "https://docs.example/mcp" }];
    value.agent.tools = [{
      type: "mcp_toolset",
      mcp_server_name: "docs",
      default_config: { enabled: false, permission_policy: { type: "always_allow" } },
      configs: [{ name: "search", enabled: true, permission_policy: { type: "always_ask" } }],
    }];
    expect(sessionMcpPolicies(value.agent)).toEqual([{
      name: "docs",
      enabled: false,
      permission: "always_allow",
      namedOverrides: 1,
    }]);
  });

  it("fails closed for a legacy Session snapshot without a matching ToolSet", () => {
    const value = session("model");
    value.agent.mcp_servers = [{ type: "url", name: "docs", url: "https://docs.example/mcp" }];
    expect(sessionMcpPolicies(value.agent)).toEqual([{
      name: "docs",
      enabled: true,
      permission: "always_ask",
      namedOverrides: 0,
    }]);
  });
});

describe("sessionConfigDestinations", () => {
  it("links every capability proven by the immutable snapshot to its owning current-draft section", () => {
    // DT-REPAIR: MCP only, Skills only or both -> the same Skills & MCP
    // owner. Both combine their counts into one link, never a duplicate or
    // a misleading Memory destination. Missing capabilities add no link.
    const value = session("model");
    value.agent.id = "agent/with space";
    value.agent.tools = [{ type: "custom", name: "lookup", description: "Lookup", input_schema: { type: "object" } }];
    value.agent.mcp_servers = [{ type: "url", name: "docs", url: "https://docs.example/mcp" }];
    value.agent.skills = [{ type: "custom", skill_id: "review", version: "1" }];
    const primaryThreadAgent = { ...value.agent, multiagent: null };
    const reviewerThreadAgent = { ...primaryThreadAgent, id: "reviewer", name: "Reviewer", version: 3 };
    value.agent.multiagent = {
      type: "coordinator",
      agents: [primaryThreadAgent, reviewerThreadAgent],
    };

    expect(sessionConfigDestinations("team space", value.agent)).toEqual([
      { kind: "instructions", href: "/w/team%20space/agents/agent%2Fwith%20space?view=design&section=instructions" },
      { kind: "tools", href: "/w/team%20space/agents/agent%2Fwith%20space?view=design&section=tools", count: 1 },
      { kind: "integrations", href: "/w/team%20space/agents/agent%2Fwith%20space?view=design&section=integrations", count: 2 },
      { kind: "orchestration", href: "/w/team%20space/agents/agent%2Fwith%20space?view=design&section=orchestration", count: 2 },
    ]);
  });

  it("does not invent links for capabilities absent from the Session snapshot", () => {
    expect(sessionConfigDestinations("default", session("model").agent)).toEqual([
      { kind: "instructions", href: "/w/default/agents/agent?view=design&section=instructions" },
    ]);
    expect(sessionConfigDestinations("default", undefined)).toEqual([]);
  });

  it.each(["skills", "mcp_servers"] as const)("repairs a %s-only binding in the existing integration drawer", field => {
    const value = session("model");
    if (field === "skills") value.agent.skills = [{ type: "custom", skill_id: "review", version: "1" }];
    else value.agent.mcp_servers = [{ type: "url", name: "docs", url: "https://docs.example/mcp" }];
    expect(sessionConfigDestinations("default", value.agent).slice(1)).toEqual([
      { kind: "integrations", href: "/w/default/agents/agent?view=design&section=integrations", count: 1 },
    ]);
  });
});

describe("Session outcome and usage presentation", () => {
  it("formats integer minor units exactly without floating-point conversion", () => {
    expect(managedMoneyLabel({ amount: "0", currency: "USD" })).toBe("USD 0.00");
    expect(managedMoneyLabel({ amount: "5", currency: "USD" })).toBe("USD 0.05");
    expect(managedMoneyLabel({ amount: "2500", currency: "USD" })).toBe("USD 25.00");
    expect(managedMoneyLabel({ amount: "-50", currency: "USD" })).toBe("USD -0.50");
    expect(managedMoneyLabel({ amount: "2.5", currency: "USD" })).toBeNull();
  });

  it("keeps success, active revision, terminal failure, and pending states distinct", () => {
    expect(outcomeTone("satisfied")).toBe("ok");
    expect(outcomeTone("evaluating")).toBe("warn");
    expect(outcomeTone("needs_revision")).toBe("warn");
    expect(outcomeTone("max_iterations_reached")).toBe("danger");
    expect(outcomeTone("failed")).toBe("danger");
    expect(outcomeTone("pending")).toBe("neutral");
  });
});

it("routes saved input inspection links to the sole conversation input controller", () => {
  // DT-VIEW: inputs -> Conversation; outputs -> Artifacts; configuration ->
  // Trace. No second draft or uploader is mounted by the old input link.
  expect(sessionPrimaryView("inputs")).toBe("chat");
  expect(sessionPrimaryView("artifacts")).toBe("artifacts");
  expect(sessionPrimaryView("configuration")).toBe("activity");
});
