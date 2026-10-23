import { expect, test } from "@playwright/test";
import { authoringFixture } from "./authoring-fixture";
import { logicalApiPath } from "./workspace";

for (const mode of ["ensure", "unknown", "known"] as const) test(`Assistant preparation preserves the request after ${mode} failure`, async ({ page }) => {
  // Cause/effect graph: old publication exists -> ensure current template,
  // read exact publication, create exact version. DT-B1 ensure failure -> no
  // create + visible unsent prompt; DT-B2 unknown create -> same request/key
  // despite a later publication, no second ensure; DT-B3 known rejection ->
  // explicit retry prepares current publication and a new create identity.
  // Merely opening the Assistant performs no lifecycle write or Session create.
  await authoringFixture(page);
  const state = { version: 1, ensures: 0, failEnsure: mode === "ensure", reads: 0,
    requests: [] as Array<{ body: Record<string, unknown>; key?: string }> };
  await page.route("**/v1/**", async route => {
    const request = route.request(), path = logicalApiPath(request.url()).split("?")[0];
    if (path === "/v1/agents/__admin_assistant") { state.reads++; return route.fulfill({ json: { id: "__admin_assistant", type: "agent", version: state.version } }); }
    if (path === "/v1/config/agents/__admin_assistant/ensure") {
      state.ensures++;
      if (state.failEnsure) return route.fulfill({ status: 503, json: { code: "unavailable", detail: "Preparation fixture unavailable" } });
      state.version++; return route.fulfill({ json: { status: "ready" } });
    }
    if (path === "/v1/sessions" && request.method() === "POST") {
      state.requests.push({ body: request.postDataJSON(), key: request.headers()["idempotency-key"] });
      if (state.requests.length === 1 && mode !== "ensure") return route.fulfill({ status: mode === "unknown" ? 503 : 409, json: { code: "test_refusal", detail: "Create fixture refusal" } });
      return route.fulfill({ json: { id: "bootstrap-session", type: "session", agent: { id: "__admin_assistant", version: state.version }, status: "idle" } });
    }
    if (path === "/v1/sessions/bootstrap-session") return route.fulfill({ json: { id: "bootstrap-session", type: "session", agent: { id: "__admin_assistant", version: state.version }, status: "idle" } });
    if (path.startsWith("/v1/sessions/bootstrap-session/")) return route.fulfill({ json: { data: [], has_more: false, next_page: null } });
    return route.fallback();
  });
  await page.goto("/w/default/skills");
  await page.locator(".topbar").getByRole("button", { name: "Console Assistant", exact: true }).click();
  const panel = page.locator(".assistant-fab-panel");
  const input = panel.getByRole("textbox", { name: "Message to Assistant", exact: true });
  await expect(input).toBeEditable(); expect(state.ensures).toBe(0); expect(state.requests).toEqual([]);
  await input.fill("Create a Skill for email summaries."); await input.press("Enter");
  await expect(panel.getByRole("button", { name: "Try again", exact: true })).toBeVisible();
  await expect(input).toHaveValue("Create a Skill for email summaries.");
  if (mode === "ensure") expect(state.requests).toEqual([]);
  const observedReads = state.reads;
  state.failEnsure = false; state.version = 3;
  await panel.getByRole("button", { name: "Try again", exact: true }).click();
  await expect(panel.locator(".assistant-starter-composer")).toHaveCount(0);
  if (mode === "unknown") {
    expect(state.ensures).toBe(1); expect(state.reads).toBe(observedReads);
    expect(state.requests[1]).toEqual(state.requests[0]);
    expect(state.requests[0].body.agent).toEqual({ type: "agent", id: "__admin_assistant", version: 2 });
  } else {
    expect(state.ensures).toBe(2);
    expect(state.requests.at(-1)?.body.agent).toEqual({ type: "agent", id: "__admin_assistant", version: 4 });
    if (mode === "known") expect(state.requests[1]?.key).not.toBe(state.requests[0]?.key);
  }
});
