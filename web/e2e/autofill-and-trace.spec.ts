import { expect, test } from "@playwright/test";
import { BLANK_AGENT_CONFIG } from "../src/components/agent/AgentEditorChrome";
import { DEFAULT_ENVIRONMENT_ID } from "../src/lib/api/client";
import { assistantSessionFixture, authoringFixture } from "./authoring-fixture";
import { logicalApiPath } from "./workspace";

const stamp = (seconds: number) => new Date(Date.UTC(2026, 11, 17, 9, 0, seconds)).toISOString();

test("/agents/new inline NL autofill adopts admin_draft_agent while preserving manual edits", async ({ page }) => {
  await authoringFixture(page);
  const postedPrompts: string[] = [];
  const assistantEvents: Record<string, unknown>[] = [];
  const draftedAgent = {
    ...BLANK_AGENT_CONFIG,
    id: "release-reviewer",
    name: "Release Reviewer",
    description: "AI generated release review description",
    system: "Check changelogs, flag breaking changes, and summarize risks.",
    generation: 1,
    published: false,
  };

  await page.route("**/v1/**", async (route) => {
    const request = route.request();
    const path = logicalApiPath(request.url()).split("?")[0];
    if (path === "/v1/agents/__admin_assistant") {
      return route.fulfill({ json: { id: "__admin_assistant", type: "agent", version: 2 } });
    }
    if (path === "/v1/config/agents/__admin_assistant/ensure" && request.method() === "POST") {
      return route.fulfill({ json: { status: "ready" } });
    }
    if (path === "/v1/sessions" && request.method() === "POST") {
      return route.fulfill({
        json: { id: "assistant-agent-session", type: "session", status: "idle", agent: { id: "__admin_assistant", version: 2 } },
      });
    }
    if (path === "/v1/sessions/assistant-agent-session") {
      return route.fulfill({
        json: { id: "assistant-agent-session", type: "session", status: "idle", agent: { id: "__admin_assistant", version: 2 } },
      });
    }
    if (path === "/v1/sessions/assistant-agent-session/events" && request.method() === "POST") {
      const body = request.postDataJSON() as { events?: Array<{ content?: Array<{ text?: string }> }> };
      const text = body.events?.[0]?.content?.[0]?.text ?? "";
      postedPrompts.push(text);
      assistantEvents.splice(
        0,
        assistantEvents.length,
        { id: "evt-user-1", type: "user.message", processed_at: stamp(1), content: [{ type: "text", text }] },
        {
          id: "call-draft-1",
          type: "agent.tool_use",
          processed_at: stamp(2),
          name: "admin_draft_agent",
          input: { id: "release-reviewer", name: "Release Reviewer", description: "AI generated release review description", instructions: draftedAgent.system },
        },
        {
          id: "res-draft-1",
          type: "agent.tool_result",
          processed_at: stamp(3),
          tool_use_id: "call-draft-1",
          is_error: false,
          content: [{ type: "text", text: JSON.stringify({ id: "release-reviewer", generation: 1, published: false }) }],
        },
        { id: "evt-agent-1", type: "agent.message", processed_at: stamp(4), content: [{ type: "text", text: "Drafted release-reviewer." }] },
        { id: "evt-idle-1", type: "session.status_idle", processed_at: stamp(5), stop_reason: { type: "end_turn" } },
      );
      return route.fulfill({ json: { data: [assistantEvents[0]] } });
    }
    if (path === "/v1/sessions/assistant-agent-session/events" && request.method() === "GET") {
      return route.fulfill({ json: { data: assistantEvents, has_more: false, next_page: null } });
    }
    if (path === "/v1/sessions/assistant-agent-session/stream") {
      return route.fulfill({ status: 204 });
    }
    if (path === "/v1/config/agents/release-reviewer" && request.method() === "GET") {
      return route.fulfill({ json: draftedAgent });
    }
    if (path === "/v1/config/agents/release-reviewer/resources" && request.method() === "GET") {
      return route.fulfill({ json: { agent_id: "release-reviewer", inputs: [], revision: 0 } });
    }
    if (path === "/v1/config/agents/release-reviewer/validate" && request.method() === "POST") {
      return route.fulfill({ json: { valid: true, issues: [] } });
    }
    return route.fallback();
  });

  await page.goto("/w/default/agents/new");
  // Manually edit Description before autofill (Owner-Takeover).
  await page.getByLabel("Description", { exact: true }).fill("Operator owned summary");
  const draftBar = page.locator(".nl-autofill-box");
  await draftBar.locator("textarea").fill("Build a release review agent");
  await draftBar.getByRole("button", { name: "Auto-fill with Assistant" }).click();

  await expect(page).toHaveURL(/\/w\/default\/agents\/release-reviewer/);
  await expect(page.getByLabel("Name", { exact: true })).toHaveValue("Release Reviewer");
  await expect(page.getByLabel("System instructions", { exact: true })).toHaveValue(draftedAgent.system);
  // Operator's manual Description is preserved instead of overwritten by the AI draft.
  await expect(page.getByLabel("Description", { exact: true })).toHaveValue("Operator owned summary");
  expect(postedPrompts).toHaveLength(1);
  expect(postedPrompts[0]).toContain("Build a release review agent");
  expect(postedPrompts[0]).toContain("Operator owned summary");
  expect(postedPrompts[0]).not.toContain(BLANK_AGENT_CONFIG.system);
});

test("Deployments visual timing controls and inline NL autofill preserve operator-owned fields", async ({ page }) => {
  const state = await authoringFixture(page);
  state.catalog.push({
    ...BLANK_AGENT_CONFIG,
    id: "release-bot",
    name: "Release Bot",
    system: "Summarize release blockers.",
    generation: 2,
    published: true,
  });
  const createdPayloads: Array<{ body: Record<string, unknown>; idempotencyKey?: string }> = [];
  const assistantEvents: Record<string, unknown>[] = [];
  const proposalPayload = {
    kind: "deployment_proposal",
    created: false,
    admitted: true,
    name: "ai-proposed-standup",
    agent: "release-bot",
    environment_id: DEFAULT_ENVIRONMENT_ID,
    schedule: { type: "cron", expression: "30 8 * * 1-5", timezone: "Asia/Shanghai" },
    message: "Check nightly release queue.",
    next_runs: [
      { utc_ms: 1797467400000, utc: "2026-12-17T00:30:00Z", local: "2026-12-17T08:30:00+08:00" },
      { utc_ms: 1797553800000, utc: "2026-12-18T00:30:00Z", local: "2026-12-18T08:30:00+08:00" },
    ],
    warnings: [],
    available_agents: null,
  };

  await page.route("**/v1/**", async (route) => {
    const request = route.request();
    const path = logicalApiPath(request.url()).split("?")[0];
    if (path === "/v1/deployments" && request.method() === "GET") {
      return route.fulfill({ json: { data: [] } });
    }
    if (path === "/v1/deployments" && request.method() === "POST") {
      const body = request.postDataJSON() as Record<string, unknown>;
      createdPayloads.push({ body, idempotencyKey: request.headers()["idempotency-key"] });
      return route.fulfill({
        json: {
          id: "dep_created_1",
          name: body.name,
          agent: body.agent,
          environment_id: body.environment_id,
          schedule: body.schedule,
          status: "active",
          created_at: stamp(10),
          updated_at: stamp(10),
        },
      });
    }
    if (path === "/v1/agents/__admin_assistant") {
      return route.fulfill({ json: { id: "__admin_assistant", type: "agent", version: 2 } });
    }
    if (path === "/v1/config/agents/__admin_assistant/ensure" && request.method() === "POST") {
      return route.fulfill({ json: { status: "ready" } });
    }
    if (path === "/v1/sessions" && request.method() === "POST") {
      return route.fulfill({
        json: { id: "assistant-dep-session", type: "session", status: "idle", agent: { id: "__admin_assistant", version: 2 } },
      });
    }
    if (path === "/v1/sessions/assistant-dep-session") {
      return route.fulfill({
        json: { id: "assistant-dep-session", type: "session", status: "idle", agent: { id: "__admin_assistant", version: 2 } },
      });
    }
    if (path === "/v1/sessions/assistant-dep-session/events" && request.method() === "POST") {
      const body = request.postDataJSON() as { events?: Array<{ content?: Array<{ text?: string }> }> };
      const text = body.events?.[0]?.content?.[0]?.text ?? "";
      assistantEvents.splice(
        0,
        assistantEvents.length,
        { id: "evt-dep-user", type: "user.message", processed_at: stamp(1), content: [{ type: "text", text }] },
        {
          id: "call-dep-preview",
          type: "agent.tool_use",
          processed_at: stamp(2),
          name: "admin_preview_deployment",
          input: { name: "ai-proposed-standup", agent: "release-bot", expression: "30 8 * * 1-5", timezone: "Asia/Shanghai", message: "Check nightly release queue." },
        },
        {
          id: "res-dep-preview",
          type: "agent.tool_result",
          processed_at: stamp(3),
          tool_use_id: "call-dep-preview",
          is_error: false,
          content: [{ type: "text", text: JSON.stringify(proposalPayload) }],
        },
        { id: "evt-dep-idle", type: "session.status_idle", processed_at: stamp(4), stop_reason: { type: "end_turn" } },
      );
      return route.fulfill({ json: { data: [assistantEvents[0]] } });
    }
    if (path === "/v1/sessions/assistant-dep-session/events" && request.method() === "GET") {
      return route.fulfill({ json: { data: assistantEvents, has_more: false, next_page: null } });
    }
    if (path === "/v1/sessions/assistant-dep-session/stream") {
      return route.fulfill({ status: 204 });
    }
    return route.fallback();
  });

  await page.goto("/w/default/deployments");
  await page.getByRole("button", { name: /New deployment/ }).click();
  const modal = page.getByRole("dialog");

  // Exercise visual ScheduleTimingFields controls.
  await modal.getByLabel("Repeat", { exact: true }).selectOption("weekly");
  const daysFieldset = modal.locator(".schedule-timing-fields__days");
  await expect(daysFieldset).toBeVisible();
  // Uncheck Tuesday..Friday so only Monday stays checked -> Monday checkbox becomes disabled.
  for (const day of ["Tuesday", "Wednesday", "Thursday", "Friday"]) {
    await daysFieldset.getByLabel(day, { exact: true }).uncheck();
  }
  await expect(daysFieldset.getByLabel("Monday", { exact: true })).toBeDisabled();

  await modal.getByLabel("Repeat", { exact: true }).selectOption("monthly");
  await modal.getByLabel("Day of month", { exact: true }).fill("15");
  await expect(modal.locator(".schedule-timing-fields")).toContainText("0 9 15 * *");

  await modal.getByText("Advanced timing", { exact: true }).click();
  await modal.getByLabel("Cron expression", { exact: true }).fill("*/15 * * * *");
  await expect(modal.locator(".schedule-timing-fields")).toContainText("*/15 * * * *");

  // Operator manually owns Name before NL autofill.
  await modal.getByPlaceholder("nightly-report").fill("operator-nightly");
  await modal.locator(".nl-autofill-box textarea").fill("Run release-bot every weekday at 8:30 AM Shanghai time");
  await modal.getByRole("button", { name: "Auto-fill with Assistant" }).click();

  // Proposal fills unowned fields (Agent, Timezone, Kickoff message) and upcoming runs
  // while keeping operator-owned Name and manually edited Cron expression intact.
  await expect(modal.getByLabel("Agent", { exact: true })).toHaveValue("release-bot");
  await expect(modal.getByRole("textbox", { name: /^Timezone\b/ })).toHaveValue("Asia/Shanghai");
  await expect(modal.getByLabel("Cron expression", { exact: true })).toHaveValue("*/15 * * * *");
  await expect(modal.getByPlaceholder("nightly-report")).toHaveValue("operator-nightly");
  await expect(modal).toContainText("2026-12-17T08:30:00+08:00");

  await modal.getByRole("button", { name: "Create", exact: true }).click();
  await expect(modal).toHaveCount(0);
  expect(createdPayloads).toHaveLength(1);
  expect(createdPayloads[0].body).toEqual({
    name: "operator-nightly",
    agent: "release-bot",
    environment_id: DEFAULT_ENVIRONMENT_ID,
    schedule: { type: "cron", expression: "*/15 * * * *", timezone: "Asia/Shanghai" },
    initial_events: [{ type: "user.message", content: [{ type: "text", text: "Check nightly release queue." }] }],
  });
});

test("DeploymentPreviewCard enforces unpublished admission, deterministic Idempotency-Key, and form URL hydration", async ({ page }) => {
  const state = await authoringFixture(page);
  state.catalog.push({
    ...BLANK_AGENT_CONFIG,
    id: "release-bot",
    name: "Release Bot",
    system: "Summarize release blockers.",
    generation: 2,
    published: true,
  });
  const createdRequests: Array<{ body: Record<string, unknown>; idempotencyKey?: string }> = [];
  const committedEvents = [
    { id: "u1", type: "user.message", processed_at: stamp(1), content: [{ type: "text", text: "Schedule two deployments" }] },
    {
      id: "dep-call-draft",
      type: "agent.tool_use",
      processed_at: stamp(2),
      name: "admin_preview_deployment",
      input: { name: "blocked-draft-job", agent: "unpublished-agent", expression: "0 9 * * *", message: "Run draft check." },
    },
    {
      id: "dep-res-draft",
      type: "agent.tool_result",
      processed_at: stamp(3),
      tool_use_id: "dep-call-draft",
      is_error: false,
      content: [{
        type: "text",
        text: JSON.stringify({
          kind: "deployment_proposal",
          created: false,
          admitted: false,
          name: "blocked-draft-job",
          agent: "unpublished-agent",
          environment_id: DEFAULT_ENVIRONMENT_ID,
          schedule: { type: "cron", expression: "0 9 * * *", timezone: "UTC" },
          message: "Run draft check.",
          next_runs: [{ utc_ms: 1797498000000, utc: "2026-12-17T09:00:00Z", local: "2026-12-17T09:00:00+00:00" }],
          warnings: ["agent_not_published"],
          available_agents: ["release-bot"],
        }),
      }],
    },
    {
      id: "dep-call-admitted",
      type: "agent.tool_use",
      processed_at: stamp(4),
      name: "admin_preview_deployment",
      input: { name: "weekday-release", agent: "release-bot", expression: "0 9 * * 1-5", timezone: "Asia/Shanghai", message: "Report release status." },
    },
    {
      id: "dep-res-admitted",
      type: "agent.tool_result",
      processed_at: stamp(5),
      tool_use_id: "dep-call-admitted",
      is_error: false,
      content: [{
        type: "text",
        text: JSON.stringify({
          kind: "deployment_proposal",
          created: false,
          admitted: true,
          name: "weekday-release",
          agent: "release-bot",
          environment_id: DEFAULT_ENVIRONMENT_ID,
          schedule: { type: "cron", expression: "0 9 * * 1-5", timezone: "Asia/Shanghai" },
          message: "Report release status.",
          next_runs: [{ utc_ms: 1797469200000, utc: "2026-12-17T01:00:00Z", local: "2026-12-17T09:00:00+08:00" }],
          warnings: [],
          available_agents: null,
        }),
      }],
    },
  ];

  await assistantSessionFixture(page, { id: "dep-preview-session", events: () => committedEvents });
  await page.route("**/v1/**", async (route) => {
    const request = route.request();
    const path = logicalApiPath(request.url()).split("?")[0];
    if (path === "/v1/sessions/dep-preview-session/stream") return route.fulfill({ status: 204 });
    if (path === "/v1/deployments" && request.method() === "GET") return route.fulfill({ json: { data: [] } });
    if (path === "/v1/deployments" && request.method() === "POST") {
      const body = request.postDataJSON() as Record<string, unknown>;
      createdRequests.push({ body, idempotencyKey: request.headers()["idempotency-key"] });
      return route.fulfill({
        json: {
          id: "dep_confirmed_1",
          name: body.name,
          agent: body.agent,
          environment_id: body.environment_id,
          schedule: body.schedule,
          status: "active",
          created_at: stamp(6),
          updated_at: stamp(6),
        },
      });
    }
    return route.fallback();
  });

  await page.goto("/w/default/assistant?assistant_session=dep-preview-session");
  const blockedCard = page.locator(".deployment-preview-card", { hasText: "blocked-draft-job" });
  await expect(blockedCard).toBeVisible();
  await expect(blockedCard).toContainText("not published yet");
  await expect(blockedCard.getByRole("button", { name: "Confirm and create", exact: true })).toHaveCount(0);
  await expect(blockedCard.getByRole("button", { name: /Open in form/ })).toBeVisible();

  const admittedCard = page.locator(".deployment-preview-card", { hasText: "weekday-release" });
  await expect(admittedCard).toBeVisible();
  // Verify Open in form hydrates CreateModal via URL query params (?create=1&assistant_session=...&deployment_proposal=...).
  await admittedCard.getByRole("button", { name: /Open in form/ }).click();
  await expect(page).toHaveURL(/\/w\/default\/deployments\?create=1&assistant_session=dep-preview-session&deployment_proposal=dep-call-admitted/);
  const modal = page.getByRole("dialog");
  await expect(modal.getByPlaceholder("nightly-report")).toHaveValue("weekday-release");
  await expect(modal.getByLabel("Agent", { exact: true })).toHaveValue("release-bot");
  await expect(modal.getByRole("textbox", { name: /^Timezone\b/ })).toHaveValue("Asia/Shanghai");
  await expect(modal).toContainText("2026-12-17T09:00:00+08:00");

  // Return to Assistant and confirm direct creation with deterministic Idempotency-Key.
  await page.goto("/w/default/assistant?assistant_session=dep-preview-session");
  await expect(admittedCard).toBeVisible();
  await admittedCard.getByRole("button", { name: "Confirm and create", exact: true }).click();
  await expect(admittedCard).toHaveAttribute("data-status", "committed");
  await expect(admittedCard).toContainText("Created");
  expect(createdRequests).toHaveLength(1);
  expect(createdRequests[0].idempotencyKey).toBe("deployment-preview:dep-call-admitted");
  await admittedCard.getByRole("button", { name: /Open Deployments/ }).click();
  await expect(page).toHaveURL(/\/w\/default\/deployments$/);
});

test("TraceView KPI strip, search, expand/collapse, redacted Copy/Export JSON, and Diagnose with Assistant", async ({ page }) => {
  await authoringFixture(page);
  const postedDiagnostics: string[] = [];
  const rawSecret = "sk-live-super-secret-value-999"; // awaken-allow(secret): synthetic trace redaction test fixture
  const bearerSecret = "Bearer tok-sensitive-header-888"; // awaken-allow(secret): synthetic trace redaction test fixture

  const traceEvents = [
    { id: "evt-user", type: "user.message", processed_at: stamp(0), content: [{ type: "text", text: "Check production auth config" }] },
    { id: "evt-req-start", type: "span.model_request_start", processed_at: stamp(1) },
    {
      id: "evt-tool-use",
      type: "agent.tool_use",
      processed_at: stamp(2),
      name: "fetch_config",
      input: { url: "https://api.example/config", authorization: bearerSecret, api_key: rawSecret },
    },
    {
      id: "evt-tool-res",
      type: "agent.tool_result",
      processed_at: stamp(4),
      tool_use_id: "evt-tool-use",
      is_error: true,
      content: [{ type: "text", text: `401 unauthorized while using ${bearerSecret}` }],
    },
    {
      id: "evt-mcp-use",
      type: "agent.mcp_tool_use",
      processed_at: stamp(5),
      mcp_server_name: "docs",
      name: "lookup",
      input: { topic: "auth-troubleshooting" },
    },
    {
      id: "evt-mcp-res",
      type: "agent.mcp_tool_result",
      processed_at: stamp(6),
      mcp_tool_use_id: "evt-mcp-use",
      is_error: false,
      content: [{ type: "text", text: "Found auth guide." }],
    },
    {
      id: "evt-req-end",
      type: "span.model_request_end",
      model_request_start_id: "evt-req-start",
      processed_at: stamp(7),
      is_error: false,
      model_usage: { input_tokens: 1200, output_tokens: 300, cache_read_input_tokens: 450 },
    },
    { id: "evt-compact", type: "agent.thread_context_compacted", processed_at: stamp(8) },
    {
      id: "evt-outcome",
      type: "span.outcome_evaluation_end",
      processed_at: stamp(9),
      iteration: 1,
      result: "needs_revision",
      explanation: "Retry after fixing auth credentials.",
      usage: { input_tokens: 80, output_tokens: 20 },
    },
    { id: "evt-idle", type: "session.status_idle", processed_at: stamp(10), stop_reason: { type: "end_turn" } },
  ];

  await page.route("**/v1/**", async (route) => {
    const request = route.request();
    const path = logicalApiPath(request.url()).split("?")[0];
    if (path === "/v1/sessions/trace-workbench-session") {
      return route.fulfill({
        json: {
          id: "trace-workbench-session",
          type: "session",
          title: "Auth config check",
          status: "idle",
          agent: { id: "release-bot", version: 1 },
          environment_id: DEFAULT_ENVIRONMENT_ID,
          usage: { input_tokens: 1200, output_tokens: 300 },
          created_at: stamp(0),
          updated_at: stamp(10),
        },
      });
    }
    if (path === "/v1/sessions/trace-workbench-session/events") {
      return route.fulfill({ json: { data: traceEvents, has_more: false, next_page: null } });
    }
    if (path === "/v1/sessions/trace-workbench-session/threads") {
      return route.fulfill({ json: { data: [], has_more: false } });
    }
    if (path === "/v1/sessions/trace-workbench-session/stream") {
      return route.fulfill({ status: 204 });
    }
    if (path === "/v1/agents/__admin_assistant") {
      return route.fulfill({ json: { id: "__admin_assistant", type: "agent", version: 2 } });
    }
    if (path === "/v1/config/agents/__admin_assistant/ensure" && request.method() === "POST") {
      return route.fulfill({ json: { status: "ready" } });
    }
    if (path === "/v1/sessions" && request.method() === "POST") {
      return route.fulfill({
        json: { id: "assistant-diag-session", type: "session", status: "idle", agent: { id: "__admin_assistant", version: 2 } },
      });
    }
    if (path === "/v1/sessions/assistant-diag-session") {
      return route.fulfill({
        json: { id: "assistant-diag-session", type: "session", status: "idle", agent: { id: "__admin_assistant", version: 2 } },
      });
    }
    if (path === "/v1/sessions/assistant-diag-session/events" && request.method() === "POST") {
      const body = request.postDataJSON() as { events?: Array<{ content?: Array<{ text?: string }> }> };
      postedDiagnostics.push(body.events?.[0]?.content?.[0]?.text ?? "");
      return route.fulfill({ json: { data: [] } });
    }
    if (path === "/v1/sessions/assistant-diag-session/events") {
      return route.fulfill({ json: { data: [], has_more: false, next_page: null } });
    }
    if (path === "/v1/sessions/assistant-diag-session/stream") {
      return route.fulfill({ status: 204 });
    }
    return route.fallback();
  });

  await page.context().grantPermissions(["clipboard-read", "clipboard-write"]);
  await page.goto("/w/default/sessions/trace-workbench-session?view=activity");

  // 4-cell KPI strip summarizes model requests, compaction, tool calls, tokens, and errors/outcomes.
  const kpi = page.locator(".trace-kpi-strip");
  await expect(kpi).toContainText("1 compacted");
  await expect(kpi).toContainText("1 failed · 0 pending");
  await expect(kpi).toContainText("1,200 → 300");
  await expect(kpi).toContainText("450 cached");
  await expect(kpi).toContainText("Outcome: needs revision");

  // Tool diagnostics auto-expands when a tool fails and renders both native and MCP tools.
  await expect(page.locator(".trace-tool-summary")).toHaveAttribute("open", "");
  await expect(page.locator(".trace-tool-table")).toContainText("fetch_config");
  await expect(page.locator(".trace-tool-table")).toContainText("docs · lookup");

  // KPI click filters to errors; counted pills switch to Outcomes and back to All activity.
  const filterGroup = page.getByRole("group", { name: "Show activity" });
  await kpi.getByRole("button", { name: /Errors/ }).click();
  await expect(filterGroup.getByRole("button", { name: /^Errors\b/ })).toHaveAttribute("aria-pressed", "true");
  await expect(page.locator("#event-evt-tool-res")).toBeVisible();
  await expect(page.locator("#event-evt-mcp-use")).toHaveCount(0);

  await filterGroup.getByRole("button", { name: /^Outcomes\b/ }).click();
  await expect(page.locator("#event-evt-outcome")).toBeVisible();
  await expect(page.locator("#event-evt-outcome")).toContainText("Retry after fixing auth credentials.");
  await expect(page.locator("#event-evt-outcome")).toContainText("Iteration 1");

  await filterGroup.getByRole("button", { name: /^All activity\b/ }).click();

  // Expand all / Collapse all toggle model request groups.
  await page.getByRole("button", { name: "Expand all", exact: true }).click();
  await expect(page.locator(".trace-request").first()).toHaveAttribute("open", "");
  await page.getByRole("button", { name: "Collapse all", exact: true }).click();
  await expect(page.getByRole("button", { name: "Expand all", exact: true })).toBeVisible();
  await page.getByRole("button", { name: "Expand all", exact: true }).click();

  // Inspect failing tool -> drawer renders redacted secrets, Prev/Next navigation, and Copy JSON.
  await page.getByRole("link", { name: "Link to event evt-tool-use", exact: true }).click();
  const drawer = page.getByRole("dialog", { name: "Event details" });
  await expect(drawer).toBeVisible();
  await expect(drawer).toContainText("[redacted]");
  await expect(drawer).not.toContainText(rawSecret);
  await expect(drawer).not.toContainText("tok-sensitive-header-888");

  await drawer.getByRole("button", { name: "Copy JSON", exact: true }).click();
  await expect(drawer.getByRole("button", { name: "Copied", exact: true })).toBeVisible();
  const copied = await page.evaluate(() => navigator.clipboard.readText());
  expect(copied).toContain("[redacted]");
  expect(copied).not.toContain(rawSecret);
  expect(copied).not.toContain("tok-sensitive-header-888");

  // Keyword search filters visible timeline rows while preserving the open Event details drawer.
  await page.getByLabel("Search trace", { exact: true }).fill("docs");
  await expect(page.locator("#event-evt-mcp-use")).toBeVisible();
  await expect(drawer).toBeVisible();
  await page.getByLabel("Search trace", { exact: true }).fill("");

  // Prev / Next stepping updates ?event=... cleanly.
  await drawer.getByRole("button", { name: "Next", exact: true }).click();
  await expect(page).toHaveURL(/event=evt-tool-res/);
  await drawer.getByRole("button", { name: "Previous", exact: true }).click();
  await expect(page).toHaveURL(/event=evt-tool-use/);
  await drawer.getByRole("button", { name: "Close", exact: true }).click();

  // Export JSON produces a redacted trace download.
  const [download] = await Promise.all([
    page.waitForEvent("download"),
    page.getByRole("button", { name: "Export JSON", exact: true }).click(),
  ]);
  expect(download.suggestedFilename()).toContain("trace-workbench-session");
  const downloadedPath = await download.path();
  expect(downloadedPath).toBeTruthy();
  const { readFileSync } = await import("node:fs");
  const exportedText = readFileSync(downloadedPath!, "utf8");
  expect(exportedText).toContain("[redacted]");
  expect(exportedText).not.toContain(rawSecret);
  expect(exportedText).not.toContain("tok-sensitive-header-888");

  // Try in Agent editor links directly to the Agent test view.
  await expect(page.getByRole("link", { name: /Try in Agent editor/ })).toHaveAttribute(
    "href",
    "/w/default/agents/release-bot?view=test&section=instructions",
  );

  // Diagnose with Assistant opens Console Assistant and sends a redacted diagnostic prompt.
  await page.getByRole("button", { name: "Diagnose with Assistant", exact: true }).click();
  await expect(page.locator(".assistant-fab-panel")).toBeVisible();
  await expect.poll(() => postedDiagnostics.length).toBe(1);
  expect(postedDiagnostics[0]).toContain("trace-workbench-session");
  expect(postedDiagnostics[0]).toContain("fetch_config");
  expect(postedDiagnostics[0]).not.toContain(rawSecret);
  expect(postedDiagnostics[0]).not.toContain("tok-sensitive-header-888");
});
