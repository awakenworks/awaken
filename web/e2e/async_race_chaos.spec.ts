import { expect, test, type Page, type Route } from "@playwright/test";
import { authoringFixture } from "./authoring-fixture";
import { logicalApiPath, navigateAppPath } from "./workspace";

interface Deferred<T = void> {
  promise: Promise<T>;
  resolve: (value: T) => void;
}

function createDeferred<T = void>(): Deferred<T> {
  let resolve!: (value: T) => void;
  const promise = new Promise<T>((res) => {
    resolve = res;
  });
  return { promise, resolve };
}

async function fulfillSafely(route: Route, options: Parameters<Route["fulfill"]>[0]) {
  try {
    await route.fulfill(options);
  } catch {
    // An in-flight browser fetch may be legitimately aborted on rapid route
    // transitions; swallowing fulfill errors on aborted requests keeps the
    // oracle focused on UI convergence when late responses do arrive.
  }
}

async function settleAnimationFrames(page: Page) {
  await page.evaluate(
    () => new Promise<void>((resolve) => requestAnimationFrame(() => requestAnimationFrame(() => resolve()))),
  );
}

test.describe("Async latency and out-of-order response chaos", () => {
  test("out-of-order draft PUT/GET and delayed publish never flash stale state or double-publish", async ({ page }) => {
    // Chaos C1 (Agent draft update & publish):
    // 1. PUT #1 ("V2 intermediate") is held while the operator edits to "V3 final".
    // 2. PUT #1 resolves (generation=2), invalidating the agent query and firing
    //    GET #2 (stale "V2 intermediate") which is held.
    // 3. Operator clicks Publish for "V3 final": PUT #2 resolves (generation=3)
    //    and POST /validate is held.
    // 4. Stale GET #2 ("V2 intermediate") resolves while preparePublish is in
    //    flight -> UI must NEVER flash back to "V2 intermediate" and Publish
    //    remains disabled while busy.
    // 5. POST /validate resolves -> confirmation dialog opens -> confirming
    //    sends exactly ONE POST /publish pinned to source_revision=3.
    const state = await authoringFixture(page);
    const agentId = state.draft.id;
    let serverDraft = {
      ...state.draft,
      name: "Saved reviewer",
      system: "V1 baseline instructions.",
      generation: 1,
      published: false,
    };

    const heldPuts: Array<{ body: Record<string, unknown>; gate: Deferred }> = [];
    const heldGets: Array<{ snapshot: typeof serverDraft; gate: Deferred }> = [];
    const heldValidates: Array<{ body: Record<string, unknown>; gate: Deferred }> = [];
    const publishRequests: Array<{ source_revision?: number; resource_revision?: number }> = [];
    const publishGate = createDeferred();
    let holdNextGet = false;
    let holdNextPut = true;
    let holdNextValidate = true;

    await page.route("**/v1/**", async (route) => {
      const request = route.request();
      const method = request.method();
      const path = logicalApiPath(request.url()).split("?")[0];

      if (path === `/v1/config/agents/${agentId}/versions` && method === "GET") {
        return route.fulfill({ json: { data: [] } });
      }
      if (path === `/v1/config/agents/${agentId}/resources` && method === "GET") {
        return route.fulfill({ json: { agent_id: agentId, inputs: [], revision: 0 } });
      }
      if (path === `/v1/config/agents/${agentId}` && method === "GET") {
        const snapshot = structuredClone(serverDraft);
        if (holdNextGet) {
          holdNextGet = false;
          const gate = createDeferred();
          heldGets.push({ snapshot, gate });
          await gate.promise;
        }
        return fulfillSafely(route, { json: snapshot });
      }
      if (path === `/v1/config/agents/${agentId}` && method === "PUT") {
        const body = request.postDataJSON() as Record<string, unknown>;
        const nextGeneration = serverDraft.generation + 1;
        serverDraft = {
          ...serverDraft,
          ...body,
          id: agentId,
          generation: nextGeneration,
        };
        if (holdNextPut) {
          holdNextPut = false;
          const gate = createDeferred();
          heldPuts.push({ body, gate });
          await gate.promise;
        }
        return fulfillSafely(route, { json: { id: agentId, generation: nextGeneration } });
      }
      if (path === `/v1/config/agents/${agentId}/validate` && method === "POST") {
        const body = request.postDataJSON() as Record<string, unknown>;
        if (holdNextValidate) {
          holdNextValidate = false;
          const gate = createDeferred();
          heldValidates.push({ body, gate });
          await gate.promise;
        }
        return fulfillSafely(route, { json: { valid: true, issues: [] } });
      }
      if (path === `/v1/config/agents/${agentId}/publish` && method === "POST") {
        const body = (request.postDataJSON() ?? {}) as {
          source_revision?: number;
          resource_revision?: number;
        };
        publishRequests.push(body);
        serverDraft = { ...serverDraft, published: true };
        await publishGate.promise;
        return fulfillSafely(route, {
          json: {
            installed: true,
            fingerprint: "chaos000000000003",
            source_revision: body.source_revision ?? serverDraft.generation,
          },
        });
      }
      return route.fallback();
    });

    await page.goto(`/w/default/agents/${agentId}`);
    const instructions = page.getByLabel("System instructions", { exact: true });
    const header = page.locator(".agent-editor-header");
    const saveButton = header.getByRole("button", { name: "Save draft", exact: true });
    const publishButton = header.getByRole("button", { name: "Publish", exact: true });

    await expect(instructions).toHaveValue("V1 baseline instructions.");

    // Step 1: Edit to V2 and start Save draft (PUT #1 held).
    await instructions.fill("V2 intermediate instructions.");
    await saveButton.click();
    await expect.poll(() => heldPuts.length).toBe(1);

    // Step 2: While PUT #1 is still in flight, edit to V3 latest instructions.
    await instructions.fill("V3 latest instructions.");
    await expect(instructions).toHaveValue("V3 latest instructions.");

    // Step 3: Release PUT #1 and hold the resulting invalidation GET #2 (stale V2).
    holdNextGet = true;
    heldPuts[0].gate.resolve();
    await expect.poll(() => heldGets.length).toBe(1);
    expect(heldGets[0].snapshot.system).toBe("V2 intermediate instructions.");
    expect(heldGets[0].snapshot.generation).toBe(2);

    // Dirty state must remain true because editSequence advanced past PUT #1.
    await expect(instructions).toHaveValue("V3 latest instructions.");
    await expect(header.getByText("unsaved", { exact: true })).toBeVisible();

    // Step 4: Click Publish for V3 (PUT #2 succeeds with gen=3, validate held).
    await expect(publishButton).toBeEnabled();
    await publishButton.click();
    await expect.poll(() => heldValidates.length).toBe(1);
    expect(heldValidates[0].body.system).toBe("V3 latest instructions.");

    // While preparePublish is in flight, header Publish button must stay disabled
    // (single-flight guard against double-publish).
    await expect(publishButton).toBeDisabled();

    // Step 5: Release the stale GET #2 ("V2 intermediate") AFTER PUT #2 ("V3 latest")
    // already committed — UI must NOT flash or revert to V2!
    heldGets[0].gate.resolve();
    await settleAnimationFrames(page);
    await expect(instructions).toHaveValue("V3 latest instructions.");

    // Step 6: Release validate -> confirm modal opens -> confirm Publish once.
    heldValidates[0].gate.resolve();
    const modal = page.getByRole("dialog", { name: "Publish changes?", exact: true });
    await expect(modal).toBeVisible();
    await expect(modal).toContainText("V3 latest instructions.");

    const confirmPublish = modal.getByRole("button", { name: "Publish", exact: false });
    await confirmPublish.click();
    await expect.poll(() => publishRequests.length).toBe(1);
    expect(publishRequests[0].source_revision).toBe(3);

    publishGate.resolve();
    await expect(modal).toBeHidden();
    await settleAnimationFrames(page);

    // Converged on V3 with exactly one publish call.
    await expect(instructions).toHaveValue("V3 latest instructions.");
    expect(publishRequests).toHaveLength(1);
  });

  test("stale validate response after a newer edit never opens the publish modal", async ({ page }) => {
    // Chaos C2 (useAgentDraftReview editSequence race):
    // 1. Operator edits to "Draft A" and clicks Publish -> PUT commits gen=2,
    //    POST /validate #1 is held.
    // 2. While validate #1 is in flight, operator edits to "Draft B".
    // 3. Validate #1 resolves valid=true -> must be discarded because
    //    editSequence moved on; "Publish changes?" modal MUST NOT open and
    //    zero POST /publish requests may fire.
    // 4. Operator clicks Publish again -> saves "Draft B" (gen=3), validates,
    //    and publishes exactly once with source_revision=3.
    const state = await authoringFixture(page);
    const agentId = state.draft.id;
    let serverDraft = {
      ...state.draft,
      name: "Saved reviewer",
      system: "Initial instructions.",
      generation: 1,
      published: false,
    };

    const heldValidates: Array<{ body: Record<string, unknown>; gate: Deferred }> = [];
    const publishRequests: Array<{ source_revision?: number }> = [];
    let holdFirstValidate = true;

    await page.route("**/v1/**", async (route) => {
      const request = route.request();
      const method = request.method();
      const path = logicalApiPath(request.url()).split("?")[0];

      if (path === `/v1/config/agents/${agentId}/versions` && method === "GET") {
        return route.fulfill({ json: { data: [] } });
      }
      if (path === `/v1/config/agents/${agentId}/resources` && method === "GET") {
        return route.fulfill({ json: { agent_id: agentId, inputs: [], revision: 0 } });
      }
      if (path === `/v1/config/agents/${agentId}` && method === "GET") {
        return fulfillSafely(route, { json: structuredClone(serverDraft) });
      }
      if (path === `/v1/config/agents/${agentId}` && method === "PUT") {
        const body = request.postDataJSON() as Record<string, unknown>;
        const nextGeneration = serverDraft.generation + 1;
        serverDraft = { ...serverDraft, ...body, id: agentId, generation: nextGeneration };
        return fulfillSafely(route, { json: { id: agentId, generation: nextGeneration } });
      }
      if (path === `/v1/config/agents/${agentId}/validate` && method === "POST") {
        const body = request.postDataJSON() as Record<string, unknown>;
        if (holdFirstValidate) {
          holdFirstValidate = false;
          const gate = createDeferred();
          heldValidates.push({ body, gate });
          await gate.promise;
        }
        return fulfillSafely(route, { json: { valid: true, issues: [] } });
      }
      if (path === `/v1/config/agents/${agentId}/publish` && method === "POST") {
        const body = (request.postDataJSON() ?? {}) as { source_revision?: number };
        publishRequests.push(body);
        serverDraft = { ...serverDraft, published: true };
        return fulfillSafely(route, {
          json: {
            installed: true,
            fingerprint: "chaos000000000004",
            source_revision: body.source_revision ?? serverDraft.generation,
          },
        });
      }
      return route.fallback();
    });

    await page.goto(`/w/default/agents/${agentId}`);
    const instructions = page.getByLabel("System instructions", { exact: true });
    const header = page.locator(".agent-editor-header");
    const publishButton = header.getByRole("button", { name: "Publish", exact: true });

    await expect(instructions).toHaveValue("Initial instructions.");
    await instructions.fill("Draft A stale candidate.");
    await publishButton.click();
    await expect.poll(() => heldValidates.length).toBe(1);
    expect(heldValidates[0].body.system).toBe("Draft A stale candidate.");

    // Edit while validate #1 is still in flight.
    await instructions.fill("Draft B final candidate.");
    heldValidates[0].gate.resolve();
    await settleAnimationFrames(page);

    // Stale validate #1 must be suppressed: modal stays closed and zero publishes occur.
    await expect(page.getByRole("dialog", { name: "Publish changes?", exact: true })).toHaveCount(0);
    await expect(instructions).toHaveValue("Draft B final candidate.");
    expect(publishRequests).toHaveLength(0);

    // Now publish the final Draft B cleanly.
    await expect(publishButton).toBeEnabled();
    await publishButton.click();
    const modal = page.getByRole("dialog", { name: "Publish changes?", exact: true });
    await expect(modal).toBeVisible();
    await modal.getByRole("button", { name: "Publish", exact: false }).click();
    await expect.poll(() => publishRequests.length).toBe(1);
    expect(publishRequests[0].source_revision).toBe(3);
    await expect(instructions).toHaveValue("Draft B final candidate.");
  });

  test("rapid session switching with delayed interleaved detail and events fetches never bleeds cross-session state", async ({ page }) => {
    // Chaos C3 (Session detail & events isolation):
    // 1. Open session-alpha (detail & events held) -> switch in-app to
    //    session-beta (detail & events held) -> switch in-app to session-gamma
    //    (resolves immediately).
    // 2. Release delayed alpha and beta detail/events responses in interleaved
    //    order while viewing gamma -> gamma title and transcript remain intact
    //    with zero alpha/beta text bleed.
    // 3. Switch in-app from loaded gamma to session-delta (detail & events held)
    //    -> gamma transcript disappears immediately while delta loads, then
    //    delta detail resolves before delta events, and delta converges cleanly
    //    with zero cross-session bleed.
    await authoringFixture(page);

    type SessionFixture = {
      id: string;
      title: string;
      agentId: string;
      agentName: string;
      userText: string;
      agentText: string;
      holdDetail: boolean;
      holdEvents: boolean;
    };

    const fixtures: Record<string, SessionFixture> = {
      "session-alpha": {
        id: "session-alpha",
        title: "Alpha Audit Session",
        agentId: "agent-alpha",
        agentName: "Alpha Reviewer",
        userText: "ALPHA-ONLY-PROMPT: verify ledger A",
        agentText: "ALPHA-ONLY-REPLY: ledger A verified",
        holdDetail: true,
        holdEvents: true,
      },
      "session-beta": {
        id: "session-beta",
        title: "Beta Billing Session",
        agentId: "agent-beta",
        agentName: "Beta Reviewer",
        userText: "BETA-ONLY-PROMPT: check invoice B",
        agentText: "BETA-ONLY-REPLY: invoice B checked",
        holdDetail: true,
        holdEvents: true,
      },
      "session-gamma": {
        id: "session-gamma",
        title: "Gamma Final Session",
        agentId: "agent-gamma",
        agentName: "Gamma Reviewer",
        userText: "GAMMA-ONLY-PROMPT: summarize release C",
        agentText: "GAMMA-ONLY-REPLY: release C ready",
        holdDetail: false,
        holdEvents: false,
      },
      "session-delta": {
        id: "session-delta",
        title: "Delta Followup Session",
        agentId: "agent-delta",
        agentName: "Delta Reviewer",
        userText: "DELTA-ONLY-PROMPT: confirm rollout D",
        agentText: "DELTA-ONLY-REPLY: rollout D confirmed",
        holdDetail: true,
        holdEvents: true,
      },
    };

    const detailGates = new Map<string, Deferred>();
    const eventGates = new Map<string, Deferred>();

    await page.route("**/v1/**", async (route) => {
      const request = route.request();
      const path = logicalApiPath(request.url()).split("?")[0];

      const detailMatch = path.match(/^\/v1\/sessions\/(session-[a-z]+)$/);
      if (detailMatch && request.method() === "GET") {
        const sid = detailMatch[1];
        const fixture = fixtures[sid];
        if (!fixture) return route.fallback();
        if (fixture.holdDetail) {
          fixture.holdDetail = false;
          const gate = createDeferred();
          detailGates.set(sid, gate);
          await gate.promise;
        }
        return fulfillSafely(route, {
          json: {
            id: fixture.id,
            type: "session",
            title: fixture.title,
            status: "idle",
            created_at: "2026-12-01T10:00:00Z",
            updated_at: "2026-12-01T10:01:00Z",
            agent: { id: fixture.agentId, name: fixture.agentName, version: 1 },
            environment_id: "env_default",
          },
        });
      }

      const eventsMatch = path.match(/^\/v1\/sessions\/(session-[a-z]+)\/events$/);
      if (eventsMatch && request.method() === "GET") {
        const sid = eventsMatch[1];
        const fixture = fixtures[sid];
        if (!fixture) return route.fallback();
        if (fixture.holdEvents) {
          fixture.holdEvents = false;
          const gate = createDeferred();
          eventGates.set(sid, gate);
          await gate.promise;
        }
        return fulfillSafely(route, {
          json: {
            data: [
              {
                id: `${sid}-u1`,
                type: "user.message",
                created_at: "2026-12-01T10:00:01Z",
                processed_at: "2026-12-01T10:00:02Z",
                content: [{ type: "text", text: fixture.userText }],
              },
              {
                id: `${sid}-a1`,
                type: "agent.message",
                created_at: "2026-12-01T10:00:03Z",
                processed_at: "2026-12-01T10:00:03Z",
                content: [{ type: "text", text: fixture.agentText }],
              },
              {
                id: `${sid}-idle`,
                type: "session.status_idle",
                created_at: "2026-12-01T10:00:04Z",
                processed_at: "2026-12-01T10:00:04Z",
                stop_reason: { type: "end_turn" },
              },
            ],
            has_more: false,
          },
        });
      }

      if (/^\/v1\/sessions\/session-[a-z]+\/events\/stream$/.test(path)) {
        return fulfillSafely(route, {
          status: 200,
          contentType: "text/event-stream",
          body: "",
        });
      }

      const evidenceMatch = path.match(/^\/v1\/awaken\/sessions\/(session-[a-z]+)\/execution-evidence$/);
      if (evidenceMatch && request.method() === "GET") {
        const fixture = fixtures[evidenceMatch[1]];
        return fulfillSafely(route, {
          json: {
            session_id: evidenceMatch[1],
            agent_id: fixture?.agentId ?? "unknown",
            model: "entry-fixture-model",
            execution_model_ref: "entry-fixture-model",
            runs: [],
          },
        });
      }

      if (/^\/v1\/sessions\/session-[a-z]+\/resources$/.test(path) && request.method() === "GET") {
        return fulfillSafely(route, { json: { data: [], has_more: false } });
      }

      return route.fallback();
    });

    // Step 1: Land on session-alpha (both detail & events held).
    await page.goto("/w/default/sessions/session-alpha");
    await expect.poll(() => detailGates.has("session-alpha")).toBe(true);
    await expect.poll(() => eventGates.has("session-alpha")).toBe(true);

    // Step 2: Rapidly switch in-app to session-beta (both detail & events held).
    await navigateAppPath(page, "/w/default/sessions/session-beta");
    await expect.poll(() => detailGates.has("session-beta")).toBe(true);
    await expect.poll(() => eventGates.has("session-beta")).toBe(true);

    // Step 3: Rapidly switch in-app to session-gamma (resolves immediately).
    await navigateAppPath(page, "/w/default/sessions/session-gamma");
    const heading = page.locator("h1.session-compact-title");
    await expect(heading).toHaveText("Gamma Final Session");
    await expect(page.getByText("GAMMA-ONLY-PROMPT: summarize release C", { exact: true })).toBeVisible();
    await expect(page.getByText("GAMMA-ONLY-REPLY: release C ready", { exact: true })).toBeVisible();

    // Step 4: Release delayed alpha and beta responses out of order while viewing gamma.
    detailGates.get("session-alpha")!.resolve();
    eventGates.get("session-beta")!.resolve();
    await settleAnimationFrames(page);
    eventGates.get("session-alpha")!.resolve();
    detailGates.get("session-beta")!.resolve();
    await settleAnimationFrames(page);

    // Assert zero cross-session stale state bleed into gamma.
    await expect(heading).toHaveText("Gamma Final Session");
    await expect(page.getByText("GAMMA-ONLY-REPLY: release C ready", { exact: true })).toBeVisible();
    await expect(page.getByText("Alpha Audit Session", { exact: false })).toHaveCount(0);
    await expect(page.getByText("ALPHA-ONLY-", { exact: false })).toHaveCount(0);
    await expect(page.getByText("Beta Billing Session", { exact: false })).toHaveCount(0);
    await expect(page.getByText("BETA-ONLY-", { exact: false })).toHaveCount(0);

    // Step 5: Switch in-app from loaded gamma to pending delta (both detail & events held).
    await navigateAppPath(page, "/w/default/sessions/session-delta");
    await expect.poll(() => detailGates.has("session-delta")).toBe(true);
    await expect.poll(() => eventGates.has("session-delta")).toBe(true);
    await settleAnimationFrames(page);

    // While delta is still loading, gamma's title and transcript must not bleed into delta.
    await expect(page.getByText("GAMMA-ONLY-PROMPT: summarize release C", { exact: false })).toHaveCount(0);
    await expect(page.getByText("GAMMA-ONLY-REPLY: release C ready", { exact: false })).toHaveCount(0);
    await expect(heading).not.toHaveText("Gamma Final Session");

    // Resolve delta detail first (events still held): title appears, still zero gamma bleed.
    detailGates.get("session-delta")!.resolve();
    await expect(heading).toHaveText("Delta Followup Session");
    await expect(page.getByText("GAMMA-ONLY-", { exact: false })).toHaveCount(0);

    // Resolve delta events: full delta transcript renders cleanly.
    eventGates.get("session-delta")!.resolve();
    await expect(page.getByText("DELTA-ONLY-PROMPT: confirm rollout D", { exact: true })).toBeVisible();
    await expect(page.getByText("DELTA-ONLY-REPLY: rollout D confirmed", { exact: true })).toBeVisible();
    await expect(page.getByText("ALPHA-ONLY-", { exact: false })).toHaveCount(0);
    await expect(page.getByText("BETA-ONLY-", { exact: false })).toHaveCount(0);
    await expect(page.getByText("GAMMA-ONLY-", { exact: false })).toHaveCount(0);
  });
});
