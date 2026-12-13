import type { Page, Route } from "@playwright/test";
import { DEFAULT_ENVIRONMENT_ID } from "../src/lib/api/client";
import { BLANK_AGENT_CONFIG } from "../src/components/agent/AgentEditorChrome";
import { logicalApiPath } from "./workspace";
import type { Environment, PluginCap } from "../src/lib/api/types";
import type { SessionCurrentRequest } from "../src/lib/session-execution-evidence";

export function defaultAuthoringEnvironment(): Environment {
  return {
    id: DEFAULT_ENVIRONMENT_ID, type: "environment", name: "Default",
    config: { type: "cloud", networking: { type: "unrestricted" } },
    metadata: {}, created_at: "2026-01-01T00:00:00Z", updated_at: "2026-01-01T00:00:00Z",
  };
}

export async function authoringFixture(page: Page, managedRuntime = true) {
  // Controlled owner responses exercise browser composition only. They are
  // deliberately not a live Provider, backend admission or Hosted receipt.
  const draft = { ...BLANK_AGENT_CONFIG, id: "entry-reviewer", name: "Saved reviewer", system: "Saved instructions.", generation: 1, published: false };
  // DT-AUTH-ENV: C1 the seeded default is published; C2 list and default GET
  // share its exact ID. E1 review and preview may proceed; C1/C2 missing
  // instead exposes an Environment blocker before Session creation.
  const defaultEnvironment = defaultAuthoringEnvironment();
  const state = { draft, catalog: [] as (typeof draft)[], plugins: [] as PluginCap[], environments: [defaultEnvironment] as Environment[], reads: 0, resourceReads: [] as string[], writes: [] as string[] };
  await page.route("**/.well-known/awaken-suite-navigation", (route) => route.fulfill({ json: {} }));
  await page.route("**/v1/**", (route) => {
    const path = logicalApiPath(route.request().url());
    if (route.request().method() !== "GET") {
      state.writes.push(path);
      return route.fulfill({ status: 409, json: { error: { type: "unexpected_test_write", message: "This browser task must not write." } } });
    }
    if (path === "/v1/session") return route.fulfill({ json: {} });
    if (path === "/v1/config/workspace-context") return route.fulfill({ json: {
      workspace_id: decodeURIComponent(new URL(route.request().url()).pathname.match(/^\/v1\/workspaces\/([^/]+)\//)?.[1] ?? "entry-fixture"),
      workspace_display_name: "Authoring fixture",
    } });
    if (path === "/v1/awaken/environments/default") return route.fulfill({ json: {
      environment_id: defaultEnvironment.id, environment: defaultEnvironment,
    } });
    if (path === "/v1/config/capabilities") return route.fulfill({ json: {
      identity: { mode: "no-login", authenticated: true, cloud_login_enabled: false },
      models: { byok_enabled: true, local_catalog_enabled: true, cloud_models_enabled: false, profile_authoring_enabled: true },
      surfaces: { managed_runtime: managedRuntime, access_management: false },
    } });
    if (path === "/v1/capabilities") return route.fulfill({ json: { tools: [], plugins: state.plugins, runtimes: [], toolsets: [] } });
    if (path === "/v1/config/executable-models") return route.fulfill({ json: [{ model_id: "entry-fixture-model", readiness: "ready" }] });
    if (path === "/v1/config/credentials") return route.fulfill({ json: [] });
    if (path === "/v1/config/agents") return route.fulfill({ json: { data: state.catalog } });
    if (path === "/v1/environments") return route.fulfill({ json: { data: state.environments } });
    if (path === "/v1/agents/__admin_assistant") return route.fulfill({ json: { id: "__admin_assistant" } });
    if (path === `/v1/config/agents/${state.draft.id}/resources`) {
      state.resourceReads.push(new URL(route.request().url()).pathname);
      return route.fulfill({ json: { agent_id: state.draft.id, inputs: [], revision: 0 } });
    }
    if (path === `/v1/config/agents/${state.draft.id}`) { state.reads += 1; return route.fulfill({ json: state.draft }); }
    return route.fulfill({ status: 404, json: { error: { type: "not_found", message: "Optional fixture capability is absent." } } });
  });
  // Validation is the existing read/check command, not publication. The
  // explicit fixture response is only used by simulated authoring completion.
  await page.route(/\/config\/agents\/entry-reviewer\/validate$/, (route) => route.fulfill({ json: { valid: true, issues: [] } }));
  return state;
}


/** One controlled preview transport for authoring and protocol recovery tests.
 * It never calls a Provider or creates a backend execution authority. */
export async function previewFixture(page: Page, options: {
  sdkMessages?: unknown[];
  session?: Record<string, unknown>;
  token?: (count: number) => { access_token: string; expires_at: string };
  run?: (route: Route) => Promise<void>;
  observe?: (route: Route) => Promise<void>;
  stop?: (route: Route) => Promise<void>;
  history?: (route: Route) => Promise<void>;
  currentRequests?: () => SessionCurrentRequest[];
} = {}) {
  const state = await authoringFixture(page);
  const stats = { sessions: 0, sessionRequests: [] as unknown[], runRequests: 0, stops: [] as string[], grants: [] as unknown[],
    reads: [] as Array<{ path: string; authorization: string | undefined }> };
  await page.route("**/v1/**", async route => {
    const request = route.request(), path = logicalApiPath(request.url());
    if (path.startsWith("/v1/awaken/sessions/controlled-preview-session/execution-evidence") && options.currentRequests) {
      return route.fulfill({ json: { session_id: "controlled-preview-session", agent_id: "entry-reviewer", model: "fixture", execution_model_ref: "fixture", runs: [],
        ...(new URL(request.url()).searchParams.get("include_tool_review") === "true" ? { current_requests: options.currentRequests() } : {}) } });
    }
    if (path.startsWith("/v1/config/agent-previews/")) return route.fulfill({ json: {} });
    if (path === "/v1/sessions" && request.method() === "POST") { stats.sessions++; stats.sessionRequests.push(request.postDataJSON()); return route.fulfill({ json: { id: "controlled-preview-session", ...options.session } }); }
    if (path === "/v1/application-access-tokens") {
      stats.grants.push(request.postDataJSON());
      return route.fulfill({ json: { id: "controlled-access", object: "application_access_token", token_type: "Bearer",
        access_token: "inert-preview-grant", // awaken-allow(secret): inert controlled browser grant
        protocols: ["ai-sdk", "ag-ui"], operations: ["thread.run", "thread.messages.read"], expires_at: "2099-01-01T00:00:00Z",
        ...options.token?.(stats.grants.length) } });
    }
    if (/\/v1\/(?:ai-sdk|ag-ui)\/threads\/[^/]+\/messages$/.test(path)) {
      stats.reads.push({ path, authorization: request.headers().authorization });
      if (options.history) return options.history(route);
      return route.fulfill({ json: { items: path.includes("/ai-sdk/") ? options.sdkMessages ?? [] : [] } });
    }
    if (request.method() === "GET" && /\/v1\/ai-sdk\/threads\/[^/]+\/stream$/.test(path)) {
      return options.observe ? options.observe(route) : route.fulfill({ status: 204 });
    }
    if (request.method() === "DELETE" && /\/v1\/(?:ai-sdk|ag-ui)\/threads\/[^/]+\/runs$/.test(path)) {
      stats.stops.push(path); return options.stop ? options.stop(route) : route.fulfill({ status: 403, json: { error: { message: "Controlled Stop refusal" } } });
    }
    if (request.method() === "POST" && ((path.startsWith("/v1/ai-sdk/threads/") && path.endsWith("/runs")) || path.startsWith("/v1/ag-ui/agents/"))) {
      stats.runRequests++; return options.run ? options.run(route) : route.fulfill({ status: 503, body: "Fixture model is unavailable." });
    }
    return route.fallback();
  });
  return { state, stats };
}

/** Committed Assistant history fixture shared by handoff and Skill review.
 * It provides no model/authoring write; callers must declare those separately. */
export async function assistantSessionFixture(page: Page, options: {
  id: string; agentId?: string; events: () => Record<string, unknown>[]; unavailable?: boolean;
}) {
  const stats = { eventReads: 0 };
  await page.route(`**/sessions/${options.id}`, route => options.unavailable
    ? route.fulfill({ status: 503, json: { error: { type: "api_error", message: "Authoring history unavailable" } } })
    : route.fulfill({ json: { id: options.id, type: "session", status: "idle", title: "Authoring task", agent: { id: options.agentId ?? "__admin_assistant" } } }));
  await page.route(`**/sessions/${options.id}/events*`, route => {
    stats.eventReads++;
    return route.fulfill({ json: { data: options.events(), has_more: false } });
  });
  return stats;
}
