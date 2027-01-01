import { mkdtempSync, readFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import AxeBuilder from "@axe-core/playwright";
import { expect, test, type Page } from "@playwright/test";
import { DEFAULT_ENVIRONMENT_ID } from "../src/lib/api/client";
import { authoringFixture } from "./authoring-fixture";
import { SyntheticModelDirectory } from "./synthetic-model";
import { logicalApiPath, workspaceApiPath } from "./workspace";

test.describe.configure({ mode: "serial" });

const MANAGED_BETA_HEADER = { "anthropic-beta": "managed-agents-2026-04-01" };
const FILES_BETA_HEADER = { "anthropic-beta": "files-api-2025-04-14" };
const stamp = (seconds: number) => new Date(Date.UTC(2026, 11, 22, 13, 0, seconds)).toISOString();

async function assertZeroCriticalOrSeriousA11y(page: Page, label: string) {
  const results = await new AxeBuilder({ page })
    .withTags(["wcag2a", "wcag2aa", "wcag21a", "wcag21aa"])
    .exclude("[data-base-ui-focus-guard]")
    .analyze();
  const severe = results.violations
    .filter(({ impact }) => impact === "critical" || impact === "serious")
    .map(({ id, impact, help, nodes }) => ({
      id,
      impact,
      help,
      nodes: nodes.slice(0, 5).map(({ target, failureSummary }) => ({ target, failureSummary })),
    }));
  expect(
    severe,
    `${label} should have zero critical/serious accessibility violations`,
  ).toEqual([]);
}

async function assertNoHorizontalOverflow(page: Page, label: string) {
  const metrics = await page.evaluate(() => ({
    scrollWidth: document.documentElement.scrollWidth,
    clientWidth: document.documentElement.clientWidth,
  }));
  expect(
    metrics.scrollWidth,
    `${label}: horizontal overflow detected (scrollWidth=${metrics.scrollWidth}, clientWidth=${metrics.clientWidth})`,
  ).toBeLessThanOrEqual(metrics.clientWidth);
}

async function setupLocalizedAgenticFixture(
  page: Page,
  options: { readonly theme: "light" | "dark"; readonly locale: "zh" | "ar" },
) {
  await page.emulateMedia({ colorScheme: options.theme });
  await page.addInitScript(({ theme, locale }) => {
    localStorage.setItem("awaken.theme", theme);
    localStorage.setItem("awaken.console.locale", locale);
    localStorage.removeItem("awaken.console.assistantOpen");
  }, options);

  await authoringFixture(page);

  const sessionId = "sess-theme-a11y";
  const proposalPayload = {
    kind: "deployment_proposal",
    created: false,
    admitted: true,
    name: "weekday-standup-digest",
    agent: "release-bot",
    environment_id: DEFAULT_ENVIRONMENT_ID,
    schedule: { type: "cron", expression: "30 9 * * 1-5", timezone: "Asia/Shanghai" },
    message: "Compile the daily standup summary.",
    next_runs: [
      { utc_ms: 1798507800000, utc: "2026-12-29T01:30:00Z", local: "2026-12-29T09:30:00+08:00" },
    ],
    warnings: [],
    available_agents: null,
  };
  const sessionEvents = [
    {
      id: "theme-u1",
      type: "user.message",
      processed_at: stamp(1),
      content: [{ type: "text", text: "Preview weekday standup deployment." }],
    },
    {
      id: "theme-call-1",
      type: "agent.tool_use",
      processed_at: stamp(2),
      name: "admin_preview_deployment",
      input: {
        name: "weekday-standup-digest",
        agent: "release-bot",
        expression: "30 9 * * 1-5",
        timezone: "Asia/Shanghai",
        message: "Compile the daily standup summary.",
      },
    },
    {
      id: "theme-res-1",
      type: "agent.tool_result",
      processed_at: stamp(3),
      tool_use_id: "theme-call-1",
      is_error: false,
      content: [{ type: "text", text: JSON.stringify(proposalPayload) }],
    },
    {
      id: "theme-agent-1",
      type: "agent.message",
      processed_at: stamp(4),
      content: [{ type: "text", text: "Prepared deployment preview for review." }],
    },
    {
      id: "theme-idle",
      type: "session.status_idle",
      processed_at: stamp(5),
      stop_reason: { type: "end_turn" },
    },
  ];

  await page.route("**/v1/**", async (route) => {
    const req = route.request();
    const path = logicalApiPath(req.url()).split("?")[0];
    if (path === "/v1/config/assist/suggest" && req.method() === "POST") {
      return route.fulfill({
        status: 200,
        contentType: "application/json",
        body: JSON.stringify({
          id: "prop-theme-a11y",
          rationale: "Structured role identity and actionable instructions.",
          sourceLabel: "AI Proposal",
          patches: [
            {
              field: "name",
              label: "Name",
              before: "weekly-digest",
              after: "Weekly Digest Reporter",
              reason: "Use a clear display title.",
              defaultSelected: true,
            },
            {
              field: "description",
              label: "Description",
              before: "",
              after: "Compiles structured weekly engineering updates.",
              reason: "Clarify delegation scope.",
              defaultSelected: true,
            },
            {
              field: "system",
              label: "System instructions",
              before: "",
              after: "Collect weekly milestones, blockers, and owners into a concise report.",
              reason: "Add clear execution steps.",
              defaultSelected: true,
            },
          ],
        }),
      });
    }
    if (path === "/v1/agents/__admin_assistant") {
      return route.fulfill({ json: { id: "__admin_assistant", type: "agent", version: 2 } });
    }
    if (path === "/v1/sessions" && req.method() === "GET") {
      return route.fulfill({
        json: {
          data: [
            {
              id: sessionId,
              type: "session",
              title: "Standup deployment",
              status: "idle",
              agent: { id: "__admin_assistant", version: 2 },
              created_at: stamp(1),
              updated_at: stamp(5),
            },
          ],
          has_more: false,
          next_page: null,
        },
      });
    }
    if (path === `/v1/sessions/${sessionId}` && req.method() === "GET") {
      return route.fulfill({
        json: {
          id: sessionId,
          type: "session",
          title: "Standup deployment",
          status: "idle",
          agent: { id: "__admin_assistant", version: 2 },
        },
      });
    }
    if (path === `/v1/sessions/${sessionId}/events` && req.method() === "GET") {
      return route.fulfill({ json: { data: sessionEvents, has_more: false, next_page: null } });
    }
    if (path === `/v1/sessions/${sessionId}/stream` || path === `/v1/sessions/${sessionId}/events/stream`) {
      return route.fulfill({ status: 204 });
    }
    return route.fallback();
  });
}

test("1. Real Browser <-> Real Rust Backend POST /v1/config/assist/suggest (ZERO mocking)", async ({ page, request }) => {
  // Part A: Deterministic schedule_parse against the real compiled Rust backend.
  await page.goto("/w/default/deployments");
  await page.getByRole("button", { name: /New deployment/ }).click();

  const modal = page.getByRole("dialog");
  await expect(modal).toBeVisible();

  const timezoneInput = modal.getByRole("textbox", { name: /^Timezone\b/ });
  // Ensure deterministic baseline timezone != Asia/Shanghai so the real Rust
  // parser emits both cron and timezone patches regardless of host locale/TZ.
  await timezoneInput.fill("UTC");
  const initialTimezone = await timezoneInput.inputValue();
  const initialCronCode = (await modal.locator(".schedule-timing-fields code").textContent())?.trim() ?? "";

  const schedAssist = modal.locator('[data-assist-kind="schedule_parse"]');
  await schedAssist
    .getByLabel("Natural-language schedule", { exact: true })
    .fill("Every weekday at 9:30 AM Asia/Shanghai");

  const scheduleSuggestResponsePromise = page.waitForResponse(
    (resp) =>
      resp.request().method() === "POST"
      && logicalApiPath(resp.url()).split("?")[0] === "/v1/config/assist/suggest",
  );
  await schedAssist.getByRole("button", { name: "Parse", exact: true }).click();

  const scheduleSuggestResponse = await scheduleSuggestResponsePromise;
  expect(scheduleSuggestResponse.status()).toBe(200);
  const scheduleBody = (await scheduleSuggestResponse.json()) as {
    patches: Array<{ field: string; after: string }>;
  };
  expect(scheduleBody.patches.some((p) => p.field === "cron" && p.after === "30 9 * * 1-5")).toBe(true);
  expect(scheduleBody.patches.some((p) => p.field === "timezone" && p.after === "Asia/Shanghai")).toBe(true);

  const schedPreview = schedAssist.locator('.ui-ai-patch-preview[data-status="reviewing"]');
  await expect(schedPreview).toBeVisible();
  await expect(schedPreview).toContainText("30 9 * * 1-5");
  await expect(schedPreview).toContainText("Asia/Shanghai");

  await schedPreview.getByRole("button", { name: "Apply selected (2)", exact: true }).click();
  await expect(modal.locator(".schedule-timing-fields code")).toHaveText("30 9 * * 1-5");
  await expect(timezoneInput).toHaveValue("Asia/Shanghai");

  const schedUndo = schedAssist.locator(".ui-ai-undo-strip");
  await expect(schedUndo).toBeVisible();
  await schedUndo.getByRole("button", { name: "Undo", exact: true }).click();
  await expect(timezoneInput).toHaveValue(initialTimezone);
  await expect(modal.locator(".schedule-timing-fields code")).toHaveText(initialCronCode);

  // Part B: Real agent_co_optimize with no LLM configured -> 409 Conflict
  // (`assist_model_unavailable`), inline recovery notice, form preserved, 0 stray drafts.
  // Earlier specs on the shared E2E backend (e.g. `agent-testing.spec.ts`) may leave
  // synthetic provider credentials pointing at closed mock servers; archive any active
  // workspace credentials so Part B tests the true unconfigured-model (409) state.
  const wsCredentialsPath = await workspaceApiPath(request, "/v1/config/credentials");
  const existingCredsResp = await request.get(wsCredentialsPath);
  if (existingCredsResp.ok()) {
    const creds = (await existingCredsResp.json()) as Array<{ id?: string; status?: string; version?: number }>;
    for (const cred of creds) {
      if (cred?.id && cred.status !== "archived") {
        const credPath = await workspaceApiPath(request, `/v1/config/credentials/${encodeURIComponent(cred.id)}`);
        const current = await request.get(credPath);
        if (current.ok()) {
          const detail = (await current.json()) as { version?: number };
          await request.post(`${credPath}/archive`, { data: { expected_version: detail.version } });
        }
      }
    }
  }
  const wsAgentsPath = await workspaceApiPath(request, "/v1/config/agents");
  const beforeAgentsResp = await request.get(wsAgentsPath);
  expect(beforeAgentsResp.ok(), await beforeAgentsResp.text()).toBe(true);
  const beforeAgentIds = (
    ((await beforeAgentsResp.json()) as { data?: Array<{ id: string }> }).data ?? []
  )
    .map((a) => a.id)
    .sort();

  await page.goto("/w/default/agents/new");
  const nameInput = page.getByLabel("Name", { exact: true });
  const systemInput = page.getByLabel("System instructions", { exact: true });
  await nameInput.fill("weekly-digest");
  await systemInput.fill("");

  const agentAssist = page.locator('[data-assist-kind="agent_co_optimize"]');
  const coOptResponsePromise = page.waitForResponse(
    (resp) =>
      resp.request().method() === "POST"
      && logicalApiPath(resp.url()).split("?")[0] === "/v1/config/assist/suggest",
  );
  await agentAssist.getByRole("button", { name: "Generate from title & tools", exact: true }).click();

  const coOptResponse = await coOptResponsePromise;
  expect(coOptResponse.status()).toBe(409);
  const coOptProblem = (await coOptResponse.json()) as { code?: string; status?: number };
  expect(coOptProblem.code).toBe("assist_model_unavailable");

  const errorPreview = agentAssist.locator('.ui-ai-patch-preview[data-status="error"]');
  await expect(errorPreview).toBeVisible();
  await expect(errorPreview).toContainText("No model is ready for inline AI suggestions");
  await expect(agentAssist.getByRole("button", { name: "Manage models", exact: true })).toBeVisible();
  await expect(nameInput).toHaveValue("weekly-digest");

  // Verify zero stray drafts were created via both flat and workspace-scoped config endpoints.
  for (const agentsUrl of ["/v1/config/agents", wsAgentsPath]) {
    const afterAgentsResp = await request.get(agentsUrl);
    expect(afterAgentsResp.ok(), await afterAgentsResp.text()).toBe(true);
    const afterAgentIds = (
      ((await afterAgentsResp.json()) as { data?: Array<{ id: string }> }).data ?? []
    )
      .map((a) => a.id)
      .sort();
    expect(afterAgentIds).toEqual(beforeAgentIds);
    expect(afterAgentIds).not.toContain("weekly-digest");
  }
});

test("2. Real Rust backend protocol-neutral attachment loop (POST/DELETE /v1/client/threads/:tid/attachments + Managed Resources + security)", async ({ request }) => {
  // Part A: Full loop against the live Vite-proxied Rust backend.
  const suffix = Date.now();
  const modelId = `metrics-model-${suffix}`;
  const agentId = `metrics-loop-agent-${suffix}`;
  const syntheticModels = new SyntheticModelDirectory();
  await syntheticModels.start();
  try {
    await syntheticModels.configure(
      request,
      modelId,
      await workspaceApiPath(request, "/v1/config"),
    );

    const configured = await request.put(
      await workspaceApiPath(request, `/v1/config/agents/${agentId}`),
      {
        data: {
          id: agentId,
          name: "Metrics Loop Agent",
          model: { id: modelId },
          system: "Inspect uploaded metrics files.",
          tools: [],
          plugins: [],
          plugin_config: {},
          context_policy: { kind: "keep_all" },
          max_steps: 4,
        },
      },
    );
    expect(configured.ok(), await configured.text()).toBe(true);
    const published = await request.post(
      await workspaceApiPath(request, `/v1/config/agents/${agentId}/publish`),
    );
    expect(published.ok(), await published.text()).toBe(true);

    const tid = `thr_metrics_${suffix}`;
    const sessionResp = await request.post(
      await workspaceApiPath(request, "/v1/awaken/client-sessions"),
      {
        data: {
          agent: agentId,
          environment_id: DEFAULT_ENVIRONMENT_ID,
          external_thread_id: tid,
          title: "Metrics CSV Full-Stack Loop",
          client_access: {
            protocols: ["ai-sdk"],
            operations: ["thread.run", "thread.messages.read", "thread.attachments.upload"],
            expires_in_seconds: 300,
          },
        },
      },
    );
    expect(sessionResp.status(), await sessionResp.text()).toBe(201);
    const createdSession = (await sessionResp.json()) as {
      id: string;
      client_token: {
        access_token: string;
        endpoints: { attachments?: string };
      };
    };
    const sessionId = createdSession.id;
    const aatToken = createdSession.client_token.access_token;
    expect(aatToken.startsWith("aat_")).toBe(true);
    expect(createdSession.client_token.endpoints.attachments).toBe(
      `/v1/client/threads/${tid}/attachments`,
    );

    const attachmentsPath = await workspaceApiPath(
      request,
      `/v1/client/threads/${tid}/attachments`,
    );
    const idempotencyKey = `metrics-csv-idem-${suffix}`;
    const csvBytes = Buffer.from("metric,p95_ms\nlatency,42\nerror_rate,0.01\n", "utf8");

    const uploadResp = await request.post(attachmentsPath, {
      headers: {
        Authorization: `Bearer ${aatToken}`,
        "Idempotency-Key": idempotencyKey,
      },
      multipart: {
        file: {
          name: "metrics.csv",
          mimeType: "text/csv",
          buffer: csvBytes,
        },
      },
    });
    expect(uploadResp.status(), await uploadResp.text()).toBe(201);
    const uploaded = (await uploadResp.json()) as {
      file_id: string;
      resource_id: string;
      mount_path: string;
      delivery: string;
      filename: string;
    };
    expect(uploaded.delivery).toBe("mounted");
    expect(uploaded.mount_path).toBe("/mnt/session/uploads/metrics.csv");
    expect(uploaded.filename).toBe("metrics.csv");
    expect(uploaded.file_id).toMatch(/^file_[0-9a-f]{32}$/);
    expect(uploaded.resource_id.length).toBeGreaterThan(0);

    // Replay exact same Idempotency-Key -> identical file_id & resource_id.
    const replayResp = await request.post(attachmentsPath, {
      headers: {
        Authorization: `Bearer ${aatToken}`,
        "Idempotency-Key": idempotencyKey,
      },
      multipart: {
        file: {
          name: "metrics.csv",
          mimeType: "text/csv",
          buffer: csvBytes,
        },
      },
    });
    expect(replayResp.status(), await replayResp.text()).toBe(201);
    const replayed = (await replayResp.json()) as { file_id: string; resource_id: string };
    expect(replayed.file_id).toBe(uploaded.file_id);
    expect(replayed.resource_id).toBe(uploaded.resource_id);

    // Verify mounted file resource exists on the real Managed Session.
    const resourcesPath = await workspaceApiPath(request, `/v1/sessions/${sessionId}/resources`);
    const resourcesResp = await request.get(resourcesPath, { headers: MANAGED_BETA_HEADER });
    expect(resourcesResp.ok(), await resourcesResp.text()).toBe(true);
    const resourcesBody = (await resourcesResp.json()) as {
      data: Array<{ id: string; type: string; file_id?: string; mount_path?: string }>;
    };
    expect(resourcesBody.data).toHaveLength(1);
    expect(resourcesBody.data[0]).toMatchObject({
      id: uploaded.resource_id,
      type: "file",
      file_id: uploaded.file_id,
      mount_path: "/mnt/session/uploads/metrics.csv",
    });

    // Negative security: path traversal mount_path "../../etc/passwd" -> 400.
    const traversalResp = await request.post(attachmentsPath, {
      headers: {
        Authorization: `Bearer ${aatToken}`,
        "Idempotency-Key": `metrics-traversal-${suffix}`,
      },
      multipart: {
        file: {
          name: "passwd.txt",
          mimeType: "text/plain",
          buffer: Buffer.from("root:x:0:0\n", "utf8"),
        },
        mount_path: "../../etc/passwd",
      },
    });
    expect(traversalResp.status(), await traversalResp.text()).toBe(400);

    // Negative security: unauthenticated upload -> 401; wrong thread_id -> 403.
    const unauthUpload = await request.post(attachmentsPath, {
      multipart: {
        file: { name: "unauth.csv", mimeType: "text/csv", buffer: csvBytes },
      },
    });
    expect(unauthUpload.status()).toBe(401);

    const wrongThreadUpload = await request.post(
      await workspaceApiPath(request, `/v1/client/threads/thr_other_${suffix}/attachments`),
      {
        headers: { Authorization: `Bearer ${aatToken}` },
        multipart: {
          file: { name: "cross.csv", mimeType: "text/csv", buffer: csvBytes },
        },
      },
    );
    expect(wrongThreadUpload.status()).toBe(403);

    // Detach via real DELETE /v1/client/threads/{tid}/attachments/{resource_id} -> 204.
    const deletePath = await workspaceApiPath(
      request,
      `/v1/client/threads/${tid}/attachments/${uploaded.resource_id}`,
    );
    const deleteResp = await request.delete(deletePath, {
      headers: { Authorization: `Bearer ${aatToken}` },
    });
    expect(deleteResp.status(), await deleteResp.text()).toBe(204);

    // Confirm resource is removed from GET /v1/sessions/{sid}/resources.
    const afterDeleteResources = await request.get(resourcesPath, { headers: MANAGED_BETA_HEADER });
    expect(afterDeleteResources.ok(), await afterDeleteResources.text()).toBe(true);
    const afterDeleteBody = (await afterDeleteResources.json()) as {
      data: Array<{ id: string }>;
    };
    expect(afterDeleteBody.data).toEqual([]);

    // Part B: Auth-domain isolation against a real IAM-enforced (`self-managed`)
    // Rust backend: `aat_*` calling `GET /v1/files` or `GET /v1/sessions/{sid}/resources`
    // MUST be rejected with 401 Unauthorized (whereas the management admin-token succeeds).
    // (The default Playwright webServer boots in `no-login` mode for browser UX tests.)
    const harness = await import("../../e2e/harness.mjs");
    const { startFakeAnthropic } = await import("../../e2e/fixtures/fake_anthropic_fixture.mjs");
    const securedDir = mkdtempSync(join(tmpdir(), "aw-sec-"));
    const securedPort = await harness.availablePort();
    const securedBase = `http://127.0.0.1:${securedPort}`;
    const securedModel = `sec-model-${suffix}`;
    const securedFakeKey = "sk-synthetic-sec-e2e"; // awaken-allow(secret): (synthetic e2e fixture)
    const securedFakeUpstream = await startFakeAnthropic(securedFakeKey, {
      models: [securedModel],
    });
    const securedServer = harness.spawnProduction(securedDir, securedPort, {
      identityMode: "self-managed",
    });
    try {
      await harness.waitForPort(securedPort, 30_000, securedServer);
      const adminToken = readFileSync(join(securedDir, "identity", "admin-token"), "utf8").trim();
      const adminAuth = { Authorization: `Bearer ${adminToken}` };

      const wsCtxResp = await request.get(`${securedBase}/v1/config/workspace-context`, {
        headers: adminAuth,
      });
      expect(wsCtxResp.ok(), await wsCtxResp.text()).toBe(true);
      const securedWorkspace = wsCtxResp.headers()["anthropic-workspace-id"];
      expect(securedWorkspace).toBeTruthy();

      const connResp = await request.post(`${securedBase}/v1/config/provider-connections`, {
        headers: adminAuth,
        data: {
          idempotency_key: `sec-conn-${suffix}`,
          workspace_id: securedWorkspace,
          provider_id: "anthropic",
          display_name: "Secured E2E fixture",
          dialect: "anthropic_messages",
          base_url: `${securedFakeUpstream.url}/v1/`,
          timeout_secs: 60,
          secret: securedFakeKey,
        },
      });
      expect(connResp.ok(), await connResp.text()).toBe(true);

      await expect
        .poll(async () => {
          const resp = await request.get(
            `${securedBase}/v1/config/executable-models?workspace_id=${encodeURIComponent(securedWorkspace)}`,
            { headers: adminAuth },
          );
          if (!resp.ok()) return false;
          const models = (await resp.json()) as Array<{ model_id?: string; readiness?: string }>;
          return models.some((m) => m.model_id === securedModel && m.readiness === "ready");
        })
        .toBe(true);

      const secAgentId = `sec-agent-${suffix}`;
      const secPut = await request.put(`${securedBase}/v1/config/agents/${secAgentId}`, {
        headers: adminAuth,
        data: {
          id: secAgentId,
          name: "Secured Agent",
          model: { id: securedModel },
          system: "Verify auth isolation.",
          tools: [],
          plugins: [],
          plugin_config: {},
          context_policy: { kind: "keep_all" },
          max_steps: 4,
        },
      });
      expect(secPut.ok(), await secPut.text()).toBe(true);
      const secPub = await request.post(`${securedBase}/v1/config/agents/${secAgentId}/publish`, {
        headers: adminAuth,
      });
      expect(secPub.ok(), await secPub.text()).toBe(true);

      const secSessResp = await request.post(`${securedBase}/v1/awaken/client-sessions`, {
        headers: adminAuth,
        data: {
          agent: secAgentId,
          environment_id: DEFAULT_ENVIRONMENT_ID,
          external_thread_id: `thr_sec_${suffix}`,
          client_access: {
            protocols: ["ai-sdk"],
            operations: ["thread.run", "thread.messages.read", "thread.attachments.upload"],
            expires_in_seconds: 300,
          },
        },
      });
      expect(secSessResp.status(), await secSessResp.text()).toBe(201);
      const secSess = (await secSessResp.json()) as {
        id: string;
        client_token: { access_token: string };
      };
      const secAat = secSess.client_token.access_token;
      expect(secAat.startsWith("aat_")).toBe(true);

      // `aat_*` calling management/resource endpoints directly MUST return 401.
      const aatFilesResp = await request.get(`${securedBase}/v1/files`, {
        headers: { Authorization: `Bearer ${secAat}`, ...FILES_BETA_HEADER },
      });
      expect(aatFilesResp.status(), await aatFilesResp.text()).toBe(401);

      const aatResourcesResp = await request.get(
        `${securedBase}/v1/sessions/${secSess.id}/resources`,
        {
          headers: { Authorization: `Bearer ${secAat}`, ...MANAGED_BETA_HEADER },
        },
      );
      expect(aatResourcesResp.status(), await aatResourcesResp.text()).toBe(401);

      // Control check: valid management admin-token succeeds on the exact same route.
      const adminResourcesResp = await request.get(
        `${securedBase}/v1/sessions/${secSess.id}/resources`,
        {
          headers: { ...adminAuth, ...MANAGED_BETA_HEADER },
        },
      );
      expect(adminResourcesResp.status(), await adminResourcesResp.text()).toBe(200);
    } finally {
      securedServer.kill("SIGTERM");
      await new Promise<void>((resolve) => {
        if (securedServer.exitCode !== null) return resolve();
        const timer = setTimeout(() => {
          securedServer.kill("SIGKILL");
          resolve();
        }, 5_000);
        securedServer.once("exit", () => {
          clearTimeout(timer);
          resolve();
        });
      });
      await securedFakeUpstream.close();
      harness.cleanupFixtureTree(securedDir);
    }
  } finally {
    await syntheticModels.stop();
  }
});

test("3. Dark theme + Chinese (zh) localization, zero overflow, and @axe-core/playwright audit (desktop & mobile)", async ({ page }) => {
  await setupLocalizedAgenticFixture(page, { theme: "dark", locale: "zh" });

  for (const viewport of [
    { name: "desktop-1280x800", width: 1280, height: 800 },
    { name: "mobile-390x844", width: 390, height: 844 },
  ]) {
    await page.setViewportSize({ width: viewport.width, height: viewport.height });
    await page.goto("/w/default/agents/new");

    await expect(page.locator("html")).toHaveAttribute("data-theme", "dark");
    await expect(page.locator("html")).toHaveAttribute("lang", "zh-Hans");
    await expect(page.locator("html")).toHaveAttribute("dir", "ltr");

    const nameInput = page.getByLabel("名称", { exact: true });
    const systemInput = page.getByLabel("系统指令", { exact: true });
    await nameInput.fill("weekly-digest");
    await systemInput.fill("");

    // Localized Chinese label on AgentInlineAssist (not untranslated English).
    const assistRoot = page.locator('[data-assist-kind="agent_co_optimize"]');
    const generateBtn = assistRoot.getByRole("button", { name: "根据名称与工具生成", exact: true });
    await expect(generateBtn).toBeVisible();
    await expect(assistRoot).not.toContainText("Generate from title & tools");

    await generateBtn.click();
    const preview = assistRoot.locator('.ui-ai-patch-preview[data-status="reviewing"]');
    await expect(preview).toBeVisible();
    await expect(preview.getByRole("checkbox", { name: "名称", exact: true })).toBeVisible();
    await expect(preview.getByRole("checkbox", { name: "描述", exact: true })).toBeVisible();
    await expect(preview.getByRole("checkbox", { name: "系统指令", exact: true })).toBeVisible();

    await assertNoHorizontalOverflow(page, `dark+zh ${viewport.name} Agent editor + AiPatchPreview`);
    await assertZeroCriticalOrSeriousA11y(page, `dark+zh ${viewport.name} Agent editor + AiPatchPreview`);

    // Open CopilotDock via localized Chinese trigger.
    const topbarAssistBtn = page.locator(".topbar").getByRole("button", { name: "控制台助手", exact: true });
    await expect(topbarAssistBtn).toBeVisible();
    await topbarAssistBtn.click();

    const panel = page.locator(".assistant-fab-panel");
    await expect(panel).toBeVisible();
    await expect(panel).toContainText("控制台助手");
    await expect(panel).not.toContainText("Console Assistant");

    const focusBtn = panel.getByRole("button", { name: "专注模式", exact: true });
    const recentBtn = panel.getByRole("button", { name: "最近对话", exact: true });
    const newBtn = panel.getByRole("button", { name: "新建对话", exact: true });
    await expect(focusBtn).toBeVisible();
    await expect(recentBtn).toBeVisible();
    await expect(newBtn).toBeVisible();

    // Open saved assistant conversation so InlineObjectCard (DeploymentPreviewCard) renders.
    await recentBtn.click();
    await page.getByRole("menuitem", { name: "Standup deployment" }).click();

    const inlineCard = panel.locator('.deployment-preview-card[data-expanded="true"]');
    await expect(inlineCard).toBeVisible();
    await expect(inlineCard).toContainText("定时运行");
    await expect(inlineCard).toContainText("预览");
    await expect(inlineCard.getByRole("button", { name: "确认并创建", exact: true })).toBeVisible();
    await expect(inlineCard.getByRole("button", { name: /带入表单编辑/ })).toBeVisible();
    await expect(inlineCard).not.toContainText("Confirm and create");
    await expect(inlineCard).not.toContainText("Open in form");

    await assertNoHorizontalOverflow(page, `dark+zh ${viewport.name} CopilotDock docked + InlineObjectCard`);
    await assertZeroCriticalOrSeriousA11y(page, `dark+zh ${viewport.name} CopilotDock docked + InlineObjectCard`);

    // Enter Focus mode and re-audit overflow + a11y.
    await focusBtn.click();
    await expect(panel).toHaveAttribute("data-focus-mode", "true");
    await expect(panel.getByRole("button", { name: "退出专注模式", exact: true })).toBeVisible();

    await assertNoHorizontalOverflow(page, `dark+zh ${viewport.name} CopilotDock Focus + InlineObjectCard`);
    await assertZeroCriticalOrSeriousA11y(page, `dark+zh ${viewport.name} CopilotDock Focus + InlineObjectCard`);
  }
});

for (const theme of ["light", "dark"] as const) {
  test(`${theme === "light" ? "4" : "5"}. ${theme === "light" ? "Light" : "Dark"} theme + Arabic (ar RTL) layout, localization, and @axe-core/playwright audit (desktop & mobile)`, async ({ page }) => {
    await setupLocalizedAgenticFixture(page, { theme, locale: "ar" });

    for (const viewport of [
      { name: "desktop-1280x800", width: 1280, height: 800 },
      { name: "mobile-390x844", width: 390, height: 844 },
    ]) {
      await page.setViewportSize({ width: viewport.width, height: viewport.height });
      await page.goto("/w/default/agents/new");

      await expect(page.locator("html")).toHaveAttribute("data-theme", theme);
      await expect(page.locator("html")).toHaveAttribute("lang", "ar");
      const docDir = await page.evaluate(() => document.documentElement.dir);
      expect(docDir).toBe("rtl");

      const nameInput = page.getByLabel("الاسم", { exact: true });
      const systemInput = page.getByLabel("تعليمات النظام", { exact: true });
      await nameInput.fill("weekly-digest");
      await systemInput.fill("");

      const assistRoot = page.locator('[data-assist-kind="agent_co_optimize"]');
      const generateBtn = assistRoot.getByRole("button", {
        name: "إنشاء من الاسم والأدوات",
        exact: true,
      });
      await expect(generateBtn).toBeVisible();
      await generateBtn.click();

      const preview = assistRoot.locator('.ui-ai-patch-preview[data-status="reviewing"]');
      await expect(preview).toBeVisible();
      await expect(preview.getByRole("checkbox", { name: "الاسم", exact: true })).toBeVisible();
      await expect(preview.getByRole("checkbox", { name: "الوصف", exact: true })).toBeVisible();
      await expect(preview.getByRole("checkbox", { name: "تعليمات النظام", exact: true })).toBeVisible();

      await assertNoHorizontalOverflow(page, `${theme}+ar-rtl ${viewport.name} Agent editor + AiPatchPreview`);
      await assertZeroCriticalOrSeriousA11y(page, `${theme}+ar-rtl ${viewport.name} Agent editor + AiPatchPreview`);

      // Open CopilotDock in Arabic RTL and open InlineObjectCard.
      const topbarAssistBtn = page.locator(".topbar").getByRole("button", {
        name: "مساعد وحدة التحكم",
        exact: true,
      });
      await expect(topbarAssistBtn).toBeVisible();
      await topbarAssistBtn.click();

      const panel = page.locator(".assistant-fab-panel");
      await expect(panel).toBeVisible();
      await expect(panel).toContainText("مساعد وحدة التحكم");

      const recentBtn = panel.getByRole("button", { name: "المحادثات الأخيرة", exact: true });
      const focusBtn = panel.getByRole("button", { name: "وضع التركيز", exact: true });
      await expect(recentBtn).toBeVisible();
      await expect(focusBtn).toBeVisible();

      await recentBtn.click();
      await page.getByRole("menuitem", { name: "Standup deployment" }).click();

      const inlineCard = panel.locator('.deployment-preview-card[data-expanded="true"]');
      await expect(inlineCard).toBeVisible();
      await expect(inlineCard.getByRole("button", { name: "تأكيد وإنشاء", exact: true })).toBeVisible();

      await assertNoHorizontalOverflow(page, `${theme}+ar-rtl ${viewport.name} CopilotDock docked + InlineObjectCard`);
      await assertZeroCriticalOrSeriousA11y(page, `${theme}+ar-rtl ${viewport.name} CopilotDock docked + InlineObjectCard`);

      // Enter Focus mode in RTL and verify zero overflow + zero critical/serious a11y violations.
      await focusBtn.click();
      await expect(panel).toHaveAttribute("data-focus-mode", "true");
      await expect(panel.getByRole("button", { name: "إنهاء وضع التركيز", exact: true })).toBeVisible();

      await assertNoHorizontalOverflow(page, `${theme}+ar-rtl ${viewport.name} CopilotDock Focus + InlineObjectCard`);
      await assertZeroCriticalOrSeriousA11y(page, `${theme}+ar-rtl ${viewport.name} CopilotDock Focus + InlineObjectCard`);
    }
  });
}
