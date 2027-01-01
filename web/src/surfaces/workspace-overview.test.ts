import { createElement } from "react";
import { renderToStaticMarkup } from "react-dom/server";
import { MemoryRouter } from "react-router";
import { beforeEach, expect, test, vi } from "vitest";
import { AgentsI18nProvider } from "../i18n";
import { ApiClientError } from "../lib/api/client";
import type { Session, SessionEvent } from "../lib/api/types";
import WorkspaceOverview, { firstRunReplyAvailable } from "./workspace-overview";

const facts = vi.hoisted(() => ({ runtime: true, agents: [] as unknown[], sessions: [] as unknown[], models: [] as unknown[], history: [] as unknown[], health: null as Error | null | undefined, failure: "" }));
vi.mock("../lib/app-state", () => ({ useApp: () => ({ workspaceId: "default", locale: "en" }) }));
vi.mock("../lib/useConfigCapabilities", () => ({ useConfigCapabilities: () => ({ data: { surfaces: { managed_runtime: facts.runtime }, models: { byok_enabled: true } } }) }));
vi.mock("@tanstack/react-query", () => ({ skipToken: Symbol("disabled"), useQueryClient: () => ({}), useQuery: ({ queryKey }: { queryKey: string[] }) => ({
  data: queryKey.at(-1) === "projection-error" ? facts.health : facts.failure === queryKey[0] ? undefined : queryKey[0] === "session-events" ? facts.history : queryKey[0] === "executable-models" ? facts.models : { data: queryKey[0] === "sessions" ? facts.sessions : facts.agents },
  isLoading: false, isPending: false, isSuccess: facts.failure !== queryKey[0], error: facts.failure === queryKey[0] ? new ApiClientError(503, "unavailable", "Read failed") : null, refetch: vi.fn(),
}) }));

const render = () => renderToStaticMarkup(createElement(AgentsI18nProvider, { initialLocale: "en",
  children: createElement(MemoryRouter, { initialEntries: ["/w/default/overview"], children: createElement(WorkspaceOverview) }),
}));

beforeEach(() => { facts.runtime = true; facts.agents = []; facts.sessions = []; facts.models = []; facts.history = []; facts.health = null; facts.failure = ""; });

test("leads with one setup checklist whose first open step is the primary action", () => {
  // J1 nothing set up -> four steps, model is current and is the only primary
  // button; J2 only three fact-backed milestones enter the count, while the
  // optional guide stays a fourth destination. No score or second journey.
  const html = render();
  const steps = html.match(/class="setup-checklist__step"/g) ?? [];
  expect(steps).toHaveLength(4);
  expect(html).toContain('data-state="current" aria-current="step"');
  expect(html.match(/data-variant="primary"/g)).toHaveLength(1);
  expect(html.indexOf("Connect a model")).toBeLessThan(html.indexOf("Create an Agent"));
  expect(html.indexOf("Run it")).toBeLessThan(html.indexOf("Optional: connect your app"));
  expect(html).toContain("0 of 3 done");
  expect(html).not.toContain("First reply recorded");
  expect(html).not.toContain("Setup guide");
  expect(html).not.toContain("Workspace readiness");
  expect(html).not.toContain('class="kpis"');
});

test("marks the run step only from an inspectable recorded reply", () => {
  // J3 ready model + published Agent + idle Session + committed reply ->
  // three done milestones and a recorded-reply heading, not a permanent 3/4.
  // Integration remains an open guide; this output is never human acceptance.
  facts.models = [{ model_id: "m", readiness: "ready" }];
  facts.agents = [{ id: "published", published: true }];
  facts.sessions = [{ id: "s", title: "t", agent: { id: "published", name: "P" }, status: "idle" }];
  facts.history = [{ id: "reply", type: "agent.message", content: [{ type: "text", text: "Inspect this result." }] }];
  const html = render();
  expect(html.match(/data-state="done"/g)).toHaveLength(3);
  expect(html).toContain("3 of 3 done");
  expect(html).toContain("First reply recorded");
  expect(html).toContain("Optional: connect your app");
  expect(html).toContain('<details class="setup-checklist">');
  expect(html).toContain("1 active ·");
});

test("continues exact drafts and Sessions, without a creation command", () => {
  // H1 unpublished authored Agent + recent Session -> exact entity links;
  // H2 published/archived Agent -> absent from continue-editing.
  facts.agents = [{ id: "draft-one", name: "Order review", published: false },
    { id: "published", published: true }, { id: "archived", published: false, archived_at: "today" }];
  facts.sessions = [{ id: "session-one", title: "Review an order", agent: { id: "reviewer", name: "Reviewer" }, status: { type: "idle" } }];
  const html = render();
  expect(html).toContain('href="/w/default/agents/draft-one"');
  expect(html).not.toContain('href="/w/default/agents/published"');
  expect(html).not.toContain('href="/w/default/agents/archived"');
  expect(html).toContain('href="/w/default/sessions/session-one"');
  // An unknown status must not duplicate the same session row in Needs you.
  expect(html.match(/class="needs-you-panel__item"/g)).toHaveLength(1);
});

test("keeps configuration reachable and hides unavailable Session work", () => {
  // H5 runtime unavailable -> only model and Agent steps; no Session list.
  facts.runtime = false;
  const html = render();
  expect(html.match(/class="setup-checklist__step"/g)).toHaveLength(2);
  expect(html).not.toContain("Run it");
  expect(html).not.toContain("Recent Sessions");
  expect(html).toContain("Create an Agent");
  // H6 the two offered configuration milestones can finish without inventing
  // a reply in a deployment that has no managed Session execution surface.
  facts.models = [{ model_id: "m", readiness: "ready" }];
  facts.agents = [{ id: "published", published: true }];
  const configured = render();
  expect(configured).toContain("2 of 2 done");
  expect(configured).not.toContain("First reply recorded");
  expect(configured).not.toContain("Optional: connect your app");
});


test("model connection checks and draft trials do not complete the authored Agent run step", () => {
  // DT-FIRST-RUN: an internal model-test publication + its UI/SDK Sessions
  // establish provider connectivity, not that a person's published Agent ran.
  // Draft trial and unknown Agent ids also cannot complete that milestone.
  // The existing authored catalog owns identity; no id-prefix guess or second
  // progress store is introduced. Historical Sessions remain inspectable.
  facts.models = [{ model_id: "m", readiness: "ready" }];
  facts.agents = [{ id: "internal-check", published: true, metadata: { "awaken.internal": "model-test" } }];
  facts.sessions = ["internal-check", "preview-draft", "not-in-catalog"].map(id => ({ id, title: id, agent: { id }, status: { type: "idle" } }));
  const html = render();
  expect(html).toContain("1 of 3 done");
  expect(html.match(/data-state="done"/g)).toHaveLength(1);
  expect(html).toContain("internal-check");
});


test.each(["executable-models", "config-agents", "sessions"])("overview never infers missing setup from a failed %s read", failure => {
  // DT-SETUP: unavailable observation is not a missing model/Agent/Session.
  // A failed prerequisite read produces one read recovery action and no setup
  // completion/creation claim. The original catalogs remain the fact owners.
  facts.failure = failure;
  const html = render();
  expect(html).toContain("Try again");
  expect(html).not.toContain("Connect a model");
  expect(html).not.toContain("of 3 done");
  expect(html).not.toContain("First reply recorded");
});


test.each(["created", "running", "history-failed"])("keeps %s separate from completed output", state => {
  // DT-FIRST-RESULT R1 created+empty -> run open; R2 active+reply -> run
  // open; R3 failed complete-history read -> unknown+read retry. No phantom
  // acceptance and the primary action targets the exact existing Session.
  facts.models = [{ model_id: "m", readiness: "ready" }];
  facts.agents = [{ id: "published", published: true }];
  facts.sessions = [{ id: "s", title: "t", agent: { id: "published" }, status: state === "running" ? "running" : "idle" }];
  if (state === "running") facts.history = [{ id: "reply", type: "agent.message", content: [{ type: "text", text: "Previous reply" }] }];
  if (state === "history-failed") facts.failure = "session-events";
  const html = render();
  expect(html).toContain("2 of 3 done");
  expect(html).toContain("Open Session");
  expect(html).not.toContain("A reply is recorded");
  expect(html).not.toContain("First reply recorded");
  if (state === "history-failed") expect(html).toContain("Retry read");
});

test("joins current execution and committed reply facts conservatively", () => {
  // DT-FIRST-RESULT R4 no/blank text -> no result; R5 idle+visible reply ->
  // inspectable; R6 active/failed/terminated/pending decision -> not settled;
  // R7 an earlier failure followed by a real new completed run can recover.
  const session = (status: string) => ({ status } as Session);
  const events = (values: unknown[]) => values as SessionEvent[];
  const reply = { id: "reply", type: "agent.message", content: [{ type: "text", text: "result" }] };
  expect(firstRunReplyAvailable(session("idle"), [])).toBe(false);
  expect(firstRunReplyAvailable(session("idle"), events([{ ...reply, content: [{ type: "text", text: "  " }] }]))).toBe(false);
  expect(firstRunReplyAvailable(session("idle"), events([reply]))).toBe(true);
  for (const status of ["running", "rescheduling", "terminated"]) expect(firstRunReplyAvailable(session(status), events([reply]))).toBe(false);
  expect(firstRunReplyAvailable(session("idle"), events([reply, { id: "error", type: "session.error" }]))).toBe(false);
  expect(firstRunReplyAvailable(session("idle"), events([reply, { id: "idle", type: "session.status_idle", stop_reason: { type: "requires_action", event_ids: ["original-tool"] } }]))).toBe(false);
  expect(firstRunReplyAvailable(session("idle"), events([{ id: "error", type: "session.error" }, { id: "running", type: "session.status_running" }, reply, { id: "idle", type: "session.status_idle", stop_reason: { type: "end_turn" } }]))).toBe(true);
});


test.each(["unread", "conflict"])("does not turn a %s seeded receipt cache into complete run evidence", state => {
  // DT-FIRST-RESULT R8: C1 reply seeded from a committed send/stream receipt;
  // C2 complete-history health is undefined or a retained immutable conflict.
  // Both keep the run step open (2 done), despite a successful cached query.
  // Only the original healthy null marker in J3 permits 3 done. An error
  // exposes the same read recovery; no preview/cache becomes a new authority.
  facts.models = [{ model_id: "m", readiness: "ready" }];
  facts.agents = [{ id: "published", published: true }];
  facts.sessions = [{ id: "s", title: "t", agent: { id: "published" }, status: "idle" }];
  facts.history = [{ id: "reply", type: "agent.message", content: [{ type: "text", text: "Seeded reply" }] }];
  facts.health = state === "unread" ? undefined : new Error("Immutable history conflict");
  const html = render();
  expect(html).toContain("2 of 3 done");
  expect(html).not.toContain("A reply is recorded");
  expect(html).not.toContain("First reply recorded");
  expect(html).toContain("Open Session");
  if (state === "conflict") expect(html).toContain("Retry read");
});

test("surfaces exception-first Needs you panel only for active runs or blocked model catalogs", () => {
  // Idle & healthy workspace -> zero Needs you clutter.
  facts.models = [{ model_id: "m", readiness: "ready" }];
  facts.agents = [{ id: "published", published: true }];
  facts.sessions = [{ id: "s1", title: "Done run", agent: { id: "published", name: "P" }, status: "idle" }];
  expect(render()).not.toContain('class="needs-you-panel"');

  // Running Session -> Needs you renders with return-context link and never steals primary CTA.
  facts.sessions = [{ id: "s2", title: "Live triage", agent: { id: "published", name: "P" }, status: "running" }];
  const withRunning = render();
  expect(withRunning).toContain('class="needs-you-panel"');
  expect(withRunning).toContain('href="/w/default/sessions/s2?from=overview"');

  // Models discovered but none ready -> Needs you links directly to Models with ?from=overview.
  facts.models = [{ model_id: "m", readiness: "unavailable" }];
  facts.sessions = [];
  const withBlockedModel = render();
  expect(withBlockedModel).toContain('class="needs-you-panel"');
  expect(withBlockedModel).toContain("No executable model is ready");
  expect(withBlockedModel).toContain('href="/w/default/models?from=overview"');
});
