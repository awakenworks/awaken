import AxeBuilder from "@axe-core/playwright";
import { expect, test, type Page } from "@playwright/test";
import { BLANK_AGENT_CONFIG } from "../src/components/agent/AgentEditorChrome";
import { DEFAULT_ENVIRONMENT_ID } from "../src/lib/api/client";
import { openAgentConfiguration } from "./agent-editor-journey";
import { authoringFixture } from "./authoring-fixture";
import { logicalApiPath } from "./workspace";

const stamp = (seconds: number) => new Date(Date.UTC(2026, 11, 22, 9, 0, seconds)).toISOString();

async function assertZeroCriticalOrSeriousA11y(
  page: Page,
  label: string,
  options?: { readonly include?: string; readonly exclude?: readonly string[] },
) {
  let builder = new AxeBuilder({ page }).withTags(["wcag2a", "wcag2aa", "wcag21a", "wcag21aa"]);
  if (options?.include) builder = builder.include(options.include);
  for (const selector of options?.exclude ?? []) builder = builder.exclude(selector);
  const results = await builder.analyze();
  const severe = results.violations.filter(
    ({ impact }) => impact === "critical" || impact === "serious",
  );
  expect(
    severe,
    `${label} should have zero critical/serious accessibility violations`,
  ).toEqual([]);
}

test("1. AgentInlineAssist multi-field co-optimize, selective apply, undo, and owner-takeover", async ({ page }) => {
  await authoringFixture(page);
  const assistRequests: Array<Record<string, unknown>> = [];

  await page.route("**/v1/**", async (route) => {
    const request = route.request();
    const path = logicalApiPath(request.url()).split("?")[0];
    if (path === "/v1/config/assist/suggest" && request.method() === "POST") {
      const body = request.postDataJSON() as Record<string, unknown>;
      assistRequests.push(body);
      return route.fulfill({
        status: 200,
        contentType: "application/json",
        body: JSON.stringify({
          id: `prop-agent-co-${assistRequests.length}`,
          rationale: "Drafted clear weekly reporting identity and structured instructions.",
          sourceLabel: "AI Proposal",
          patches: [
            {
              field: "name",
              label: "Name",
              before: "weekly report",
              after: "Weekly Status Reporter",
              reason: "Use title case for the Agent display name.",
              defaultSelected: true,
            },
            {
              field: "description",
              label: "Description",
              before: "",
              after: "Compiles concise weekly engineering status reports with wins, risks, and next steps.",
              reason: "Summarize delegation scope for orchestrators.",
              defaultSelected: true,
            },
            {
              field: "system",
              label: "System instructions",
              before: "",
              after: "You compile weekly engineering status reports. Group findings into Wins, Blockers, and Next Steps.",
              reason: "Define explicit structure and output expectations.",
              defaultSelected: true,
            },
          ],
        }),
      });
    }
    return route.fallback();
  });

  await page.goto("/w/default/agents/new");
  const nameInput = page.getByLabel("Name", { exact: true });
  const descriptionInput = page.getByLabel("Description", { exact: true });
  const systemInput = page.getByLabel("System instructions", { exact: true });

  // Fill a rough Name and clear System instructions so empty-state Generate trigger renders.
  await nameInput.fill("weekly report");
  await systemInput.fill("");

  const assistRoot = page.locator('[data-assist-kind="agent_co_optimize"]');
  await assistRoot.getByRole("button", { name: "Generate from title & tools", exact: true }).click();

  const preview = assistRoot.locator('.ui-ai-patch-preview[data-status="reviewing"]');
  await expect(preview).toBeVisible();
  await expect(preview).toContainText("Drafted clear weekly reporting identity and structured instructions.");

  expect(assistRequests).toHaveLength(1);
  expect(assistRequests[0].kind).toBe("agent_co_optimize");
  expect((assistRequests[0].current as Record<string, unknown>).name).toBe("weekly report");

  // Uncheck Name so ONLY Description and System instructions remain checked.
  const nameCheckbox = preview.getByRole("checkbox", { name: "Name", exact: true });
  const descriptionCheckbox = preview.getByRole("checkbox", { name: "Description", exact: true });
  const systemCheckbox = preview.getByRole("checkbox", { name: "System instructions", exact: true });
  await expect(nameCheckbox).toBeChecked();
  await expect(descriptionCheckbox).toBeChecked();
  await expect(systemCheckbox).toBeChecked();

  await nameCheckbox.uncheck();
  await expect(nameCheckbox).not.toBeChecked();
  await expect(descriptionCheckbox).toBeChecked();
  await expect(systemCheckbox).toBeChecked();

  await preview.getByRole("button", { name: "Apply selected (2)", exact: true }).click();

  // Name remains byte-for-byte "weekly report", while Description and System update.
  await expect(nameInput).toHaveValue("weekly report");
  await expect(descriptionInput).toHaveValue(
    "Compiles concise weekly engineering status reports with wins, risks, and next steps.",
  );
  await expect(systemInput).toHaveValue(
    "You compile weekly engineering status reports. Group findings into Wins, Blockers, and Next Steps.",
  );

  // <AiUndoStrip> appears and cleanly reverts Description and System instructions.
  const undoStrip = assistRoot.locator(".ui-ai-undo-strip");
  await expect(undoStrip).toBeVisible();
  await expect(undoStrip).toContainText("Applied 2 AI suggestions");

  await undoStrip.getByRole("button", { name: "Undo", exact: true }).click();
  await expect(nameInput).toHaveValue("weekly report");
  await expect(descriptionInput).toHaveValue("");
  await expect(systemInput).toHaveValue("");

  // Re-apply and then manually type into System instructions -> operator edit is preserved.
  await assistRoot.getByRole("button", { name: "Generate from title & tools", exact: true }).click();
  await expect(preview).toBeVisible();
  await preview.getByRole("checkbox", { name: "Name", exact: true }).uncheck();
  await preview.getByRole("button", { name: "Apply selected (2)", exact: true }).click();
  await expect(systemInput).toHaveValue(
    "You compile weekly engineering status reports. Group findings into Wins, Blockers, and Next Steps.",
  );

  const operatorEdit = "Operator override: include milestone dates and escalate P0 blockers immediately.";
  await systemInput.fill(operatorEdit);
  await expect(systemInput).toHaveValue(operatorEdit);
  await expect(nameInput).toHaveValue("weekly report");
});

test("2. Visual StateDiagram rule preview (StateMachineEditor) and deterministic ScheduleTimingFields parse", async ({ page }) => {
  const state = await authoringFixture(page);
  state.plugins.push({
    id: "state_machine",
    config_sections: ["state_machine"],
    config_schema: { type: "object" },
  });
  state.catalog.push({
    ...BLANK_AGENT_CONFIG,
    id: "release-bot",
    name: "Release Bot",
    system: "Summarize release blockers.",
    generation: 2,
    published: true,
  });

  const assistKinds: string[] = [];
  const generatedMachineJson = JSON.stringify(
    {
      machines: [
        {
          name: "read_before_write",
          scope: "thread",
          key: "{file_path}",
          key_normalizer: "path",
          initial: "unread",
          transitions: [
            { on: "read", from: ["unread", "read"], to: "read" },
            {
              on: "write",
              from: ["read", "written"],
              to: "written",
              on_violation: { action: "deny", reason: "Read the file before writing it." },
            },
          ],
        },
      ],
    },
    null,
    2,
  );

  await page.route("**/v1/**", async (route) => {
    const request = route.request();
    const path = logicalApiPath(request.url()).split("?")[0];
    if (path === "/v1/deployments" && request.method() === "GET") {
      return route.fulfill({ json: { data: [] } });
    }
    if (path === "/v1/config/assist/suggest" && request.method() === "POST") {
      const body = request.postDataJSON() as { kind?: string };
      if (body.kind) assistKinds.push(body.kind);
      if (body.kind === "state_machine") {
        return route.fulfill({
          status: 200,
          contentType: "application/json",
          body: JSON.stringify({
            id: "prop-sm-1",
            rationale: "Enforces reading each file path before allowing writes.",
            sourceLabel: "AI Proposal",
            patches: [
              {
                field: "state_machine",
                label: "State machine",
                before: JSON.stringify({ machines: [] }, null, 2),
                after: generatedMachineJson,
                reason: "Add read_before_write guard machine.",
                defaultSelected: true,
              },
            ],
          }),
        });
      }
      if (body.kind === "schedule_parse") {
        return route.fulfill({
          status: 200,
          contentType: "application/json",
          body: JSON.stringify({
            id: "prop-sched-1",
            rationale: "Parsed weekday 9:30 AM New York schedule.",
            sourceLabel: "Deterministic parser",
            patches: [
              {
                field: "expression",
                label: "Cron expression",
                before: "0 9 * * *",
                after: "30 9 * * 1-5",
                reason: "Weekdays at 09:30",
                defaultSelected: true,
              },
              {
                field: "timezone",
                label: "Timezone",
                before: "UTC",
                after: "America/New_York",
                reason: "Matched New York timezone",
                defaultSelected: true,
              },
            ],
          }),
        });
      }
    }
    return route.fallback();
  });

  // Part A: StateMachineEditor visual preview + apply + undo on /w/default/agents/new
  await page.goto("/w/default/agents/new");
  await openAgentConfiguration(page, "orchestration");

  const smToggle = page.getByRole("switch", { name: "Agent behavior state machine", exact: true });
  await expect(smToggle).toBeVisible();
  await smToggle.check();

  const smAssist = page.locator('[data-assist-kind="state_machine"]');
  await smAssist.getByLabel("Generate state machine rule", { exact: true }).fill("Read file before writing it");
  await smAssist.getByRole("button", { name: "Generate", exact: true }).click();

  const smPreview = smAssist.locator('.ui-ai-patch-preview[data-status="reviewing"]');
  await expect(smPreview).toBeVisible();
  // Verify preview renders <StateDiagram> SVG with the proposed machine states.
  const previewSvg = smAssist.locator("svg:not(.ui-icon)");
  await expect(previewSvg).toBeVisible();
  await expect(previewSvg).toContainText("unread");
  await expect(previewSvg).toContainText("read");
  await expect(previewSvg).toContainText("written");

  // Apply -> machine is added to the editor.
  await smPreview.getByRole("button", { name: "Apply", exact: true }).click();
  const machineNameInput = page.locator('[data-config-path="plugin_config.state_machine"]').getByLabel("Machine", { exact: true });
  await expect(machineNameInput).toHaveValue("read_before_write");
  await expect(page.locator('[data-config-path="plugin_config.state_machine"] svg:not(.ui-icon)').first()).toContainText("written");

  // Undo -> machine is removed cleanly.
  const smUndo = smAssist.locator(".ui-ai-undo-strip");
  await expect(smUndo).toBeVisible();
  await smUndo.getByRole("button", { name: "Undo", exact: true }).click();
  await expect(machineNameInput).toHaveCount(0);
  await expect(page.locator('[data-config-path="plugin_config.state_machine"]')).toContainText("No machine yet.");

  // Part B: ScheduleTimingFields natural-language parse + apply + undo on /w/default/deployments
  await page.goto("/w/default/deployments");
  await page.getByRole("button", { name: /New deployment/ }).click();
  const modal = page.getByRole("dialog");
  await expect(modal).toBeVisible();

  const timezoneInput = modal.getByRole("textbox", { name: /^Timezone\b/ });
  const initialTimezone = await timezoneInput.inputValue();
  const initialCronCode = (await modal.locator(".schedule-timing-fields code").textContent())?.trim() ?? "";

  const schedAssist = modal.locator('[data-assist-kind="schedule_parse"]');
  await schedAssist.getByLabel("Natural-language schedule", { exact: true }).fill("Every weekday at 9:30 AM New York time");
  await schedAssist.getByRole("button", { name: "Parse", exact: true }).click();

  const schedPreview = schedAssist.locator('.ui-ai-patch-preview[data-status="reviewing"]');
  await expect(schedPreview).toBeVisible();
  await schedPreview.getByRole("button", { name: "Apply selected (2)", exact: true }).click();

  await expect(timezoneInput).toHaveValue("America/New_York");
  await expect(modal.locator(".schedule-timing-fields code")).toHaveText("30 9 * * 1-5");

  const schedUndo = schedAssist.locator(".ui-ai-undo-strip");
  await expect(schedUndo).toBeVisible();
  await schedUndo.getByRole("button", { name: "Undo", exact: true }).click();

  await expect(timezoneInput).toHaveValue(initialTimezone);
  await expect(modal.locator(".schedule-timing-fields code")).toHaveText(initialCronCode);
  expect(assistKinds).toEqual(["state_machine", "schedule_parse"]);
});

test("3. CopilotDock Focus Mode, Esc hierarchy, multi-conversation switcher, single scroll, and multi-viewport", async ({ page }) => {
  await authoringFixture(page);

  const alphaEvents = Array.from({ length: 16 }, (_, idx) => ({
    id: `alpha-evt-${idx}`,
    type: idx % 2 === 0 ? "user.message" : "agent.message",
    processed_at: stamp(idx + 1),
    content: [
      {
        type: "text",
        text: idx % 2 === 0
          ? `Alpha rollout check #${idx / 2 + 1}: verify deployment canary metrics and rollback thresholds.`
          : `Alpha assistant reply #${(idx + 1) / 2}: canary checks are green with zero error budget burn.`,
      },
    ],
  }));

  const betaEvents = [
    {
      id: "beta-evt-1",
      type: "user.message",
      processed_at: stamp(30),
      content: [{ type: "text", text: "Beta audit: list unused credentials in this workspace." }],
    },
    {
      id: "beta-evt-2",
      type: "agent.message",
      processed_at: stamp(31),
      content: [{ type: "text", text: "Beta audit summary: all workspace credentials are actively bound." }],
    },
  ];

  const sessions = [
    {
      id: "sess-alpha",
      type: "session",
      title: "Alpha rollout",
      status: "idle",
      agent: { id: "__admin_assistant", version: 2 },
      created_at: stamp(1),
      updated_at: stamp(20),
    },
    {
      id: "sess-beta",
      type: "session",
      title: "Beta audit",
      status: "idle",
      agent: { id: "__admin_assistant", version: 2 },
      created_at: stamp(25),
      updated_at: stamp(35),
    },
  ];

  await page.route("**/v1/**", async (route) => {
    const request = route.request();
    const path = logicalApiPath(request.url()).split("?")[0];
    if (path === "/v1/agents/__admin_assistant") {
      return route.fulfill({ json: { id: "__admin_assistant", type: "agent", version: 2 } });
    }
    if (path === "/v1/sessions" && request.method() === "GET") {
      return route.fulfill({ json: { data: sessions, has_more: false, next_page: null } });
    }
    if (path === "/v1/sessions/sess-alpha" && request.method() === "GET") {
      return route.fulfill({ json: sessions[0] });
    }
    if (path === "/v1/sessions/sess-alpha/events" && request.method() === "GET") {
      return route.fulfill({ json: { data: alphaEvents, has_more: false, next_page: null } });
    }
    if (path === "/v1/sessions/sess-alpha/stream" || path === "/v1/sessions/sess-alpha/events/stream") {
      return route.fulfill({ status: 204 });
    }
    if (path === "/v1/sessions/sess-beta" && request.method() === "GET") {
      return route.fulfill({ json: sessions[1] });
    }
    if (path === "/v1/sessions/sess-beta/events" && request.method() === "GET") {
      return route.fulfill({ json: { data: betaEvents, has_more: false, next_page: null } });
    }
    if (path === "/v1/sessions/sess-beta/stream" || path === "/v1/sessions/sess-beta/events/stream") {
      return route.fulfill({ status: 204 });
    }
    return route.fallback();
  });

  await page.setViewportSize({ width: 1280, height: 800 });
  await page.goto("/w/default/skills");

  const fabToggle = page.locator(".topbar").getByRole("button", { name: "Console Assistant", exact: true });
  await fabToggle.click();

  const panel = page.locator(".assistant-fab-panel");
  await expect(panel).toBeVisible();
  await expect(panel).toHaveAttribute("data-focus-mode", "false");

  // Toggle Focus Mode -> press Escape -> exits Focus Mode WITHOUT closing panel.
  await panel.getByRole("button", { name: "Focus mode", exact: true }).click();
  await expect(panel).toHaveAttribute("data-focus-mode", "true");
  await expect(panel.getByRole("button", { name: "Exit focus mode", exact: true })).toHaveAttribute("aria-pressed", "true");

  await page.keyboard.press("Escape");
  await expect(panel).toBeVisible();
  await expect(panel).toHaveAttribute("data-focus-mode", "false");
  await expect(panel.getByRole("button", { name: "Focus mode", exact: true })).toHaveAttribute("aria-pressed", "false");

  // Press Escape again while focus is inside the docked panel -> panel closes.
  await panel.getByRole("textbox", { name: "Message to Assistant", exact: true }).focus();
  await page.keyboard.press("Escape");
  await expect(panel).toBeHidden();
  await expect(fabToggle).toHaveAttribute("aria-expanded", "false");

  // Reopen and exercise Recent conversations switcher + New conversation.
  await fabToggle.click();
  await expect(panel).toBeVisible();

  const switcherBtn = panel.getByRole("button", { name: "Recent conversations", exact: true });
  await expect(switcherBtn).toContainText("2");
  await switcherBtn.click();

  await page.getByRole("menuitem", { name: "Alpha rollout" }).click();
  await expect(panel).toContainText("Alpha assistant reply #8");

  await switcherBtn.click();
  await page.getByRole("menuitem", { name: "Beta audit" }).click();
  await expect(panel).toContainText("Beta audit summary: all workspace credentials are actively bound.");
  await expect(panel).not.toContainText("Alpha assistant reply #8");

  await panel.getByRole("button", { name: "New conversation", exact: true }).click();
  await expect(panel.locator(".assistant-starter-composer")).toBeVisible();

  // Switch back to the long Alpha conversation and check single scroll + zero overflow across viewports.
  await switcherBtn.click();
  await page.getByRole("menuitem", { name: "Alpha rollout" }).click();
  await expect(panel).toContainText("Alpha assistant reply #8");

  for (const viewport of [
    { width: 1280, height: 800 },
    { width: 768, height: 1024 },
    { width: 390, height: 844 },
  ]) {
    await page.setViewportSize(viewport);
    await expect(panel).toBeVisible();

    const layoutMetrics = await page.evaluate(() => {
      const docOverflow = document.documentElement.scrollWidth - window.innerWidth;
      const body = document.querySelector<HTMLElement>(".assistant-fab-body");
      const viewportEl = document.querySelector<HTMLElement>(".assistant-fab-body .transcript-chat-list__viewport");
      const bodyStyle = body ? getComputedStyle(body) : null;
      const viewportStyle = viewportEl ? getComputedStyle(viewportEl) : null;
      return {
        docOverflow,
        bodyFound: Boolean(body),
        bodyOverflowY: bodyStyle?.overflowY ?? "",
        bodyScrollDelta: body ? body.scrollHeight - body.clientHeight : 0,
        viewportFound: Boolean(viewportEl),
        viewportOverflowY: viewportStyle?.overflowY ?? "",
      };
    });

    expect(
      layoutMetrics.docOverflow,
      `zero horizontal overflow at ${viewport.width}x${viewport.height}`,
    ).toBeLessThanOrEqual(1);
    expect(layoutMetrics.bodyFound).toBe(true);
    expect(layoutMetrics.viewportFound).toBe(true);
    // .assistant-fab-body stays overflow:hidden (no outer double scrollbar), while
    // .transcript-chat-list__viewport owns the single vertical scroll region.
    expect(layoutMetrics.bodyOverflowY).toBe("hidden");
    expect(["auto", "scroll"]).toContain(layoutMetrics.viewportOverflowY);
  }
});

test("4. <console-context> bubble sanitization, live GlassBoxPipelineRail, ToolCallGroup, and inline DeploymentPreviewCard", async ({ page }) => {
  await authoringFixture(page);

  const postedPrompts: string[] = [];
  const createdDeployments: Array<{ body: Record<string, unknown>; idempotencyKey?: string }> = [];
  let sessionPhase: "idle" | "running" = "idle";
  let runSettled = false;
  let submittedPromptText = "";

  const proposalPayload = {
    kind: "deployment_proposal",
    created: false,
    admitted: true,
    name: "weekly-changelog-job",
    agent: "release-bot",
    environment_id: DEFAULT_ENVIRONMENT_ID,
    schedule: { type: "cron", expression: "0 9 * * 1", timezone: "UTC" },
    message: "Compile the weekly changelog summary.",
    next_runs: [
      { utc_ms: 1798534800000, utc: "2026-12-28T09:00:00Z", local: "2026-12-28T09:00:00+00:00" },
    ],
    warnings: [],
    available_agents: null,
  };

  const buildEvents = () => {
    if (!submittedPromptText) return [];
    const baseEvents: Record<string, unknown>[] = [
      {
        id: "evt-user-ctx",
        type: "user.message",
        processed_at: stamp(1),
        content: [{ type: "text", text: submittedPromptText }],
      },
      {
        id: "evt-running",
        type: "session.status_running",
        processed_at: stamp(2),
      },
      {
        id: "call-caps-1",
        type: "agent.tool_use",
        processed_at: stamp(3),
        name: "admin_get_platform_capabilities",
        input: {},
      },
      {
        id: "res-caps-1",
        type: "agent.tool_result",
        processed_at: stamp(4),
        tool_use_id: "call-caps-1",
        is_error: false,
        content: [{ type: "text", text: JSON.stringify({ tools: ["read"], agents: ["release-bot"] }) }],
      },
      {
        id: "call-dep-1",
        type: "agent.tool_use",
        processed_at: stamp(5),
        name: "admin_preview_deployment",
        input: {
          name: "weekly-changelog-job",
          agent: "release-bot",
          expression: "0 9 * * 1",
          timezone: "UTC",
          message: "Compile the weekly changelog summary.",
        },
      },
    ];
    if (runSettled) {
      baseEvents.push(
        {
          id: "res-dep-1",
          type: "agent.tool_result",
          processed_at: stamp(6),
          tool_use_id: "call-dep-1",
          is_error: false,
          content: [{ type: "text", text: JSON.stringify(proposalPayload) }],
        },
        {
          id: "evt-agent-done",
          type: "agent.message",
          processed_at: stamp(7),
          content: [{ type: "text", text: "Prepared your weekly changelog deployment preview." }],
        },
        {
          id: "evt-idle",
          type: "session.status_idle",
          processed_at: stamp(8),
          stop_reason: { type: "end_turn" },
        },
      );
    }
    return baseEvents;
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
    if (path === "/v1/sessions" && request.method() === "GET") {
      return route.fulfill({ json: { data: [], has_more: false, next_page: null } });
    }
    if (path === "/v1/sessions" && request.method() === "POST") {
      return route.fulfill({
        json: {
          id: "sess-pipeline-1",
          type: "session",
          title: "Assistant · New Agent",
          status: sessionPhase,
          agent: { id: "__admin_assistant", version: 2 },
        },
      });
    }
    if (path === "/v1/sessions/sess-pipeline-1" && request.method() === "GET") {
      return route.fulfill({
        json: {
          id: "sess-pipeline-1",
          type: "session",
          title: "Assistant · New Agent",
          status: sessionPhase,
          agent: { id: "__admin_assistant", version: 2 },
        },
      });
    }
    if (path === "/v1/sessions/sess-pipeline-1/events" && request.method() === "POST") {
      const body = request.postDataJSON() as { events?: Array<{ content?: Array<{ text?: string }> }> };
      submittedPromptText = body.events?.[0]?.content?.[0]?.text ?? "";
      postedPrompts.push(submittedPromptText);
      sessionPhase = "running";
      const events = buildEvents();
      return route.fulfill({ json: { data: [events[0]] } });
    }
    if (path === "/v1/sessions/sess-pipeline-1/events" && request.method() === "GET") {
      return route.fulfill({ json: { data: buildEvents(), has_more: false, next_page: null } });
    }
    if (path === "/v1/sessions/sess-pipeline-1/stream" || path === "/v1/sessions/sess-pipeline-1/events/stream") {
      return route.fulfill({ status: 204 });
    }
    if (path === "/v1/deployments" && request.method() === "POST") {
      const body = request.postDataJSON() as Record<string, unknown>;
      createdDeployments.push({ body, idempotencyKey: request.headers()["idempotency-key"] });
      return route.fulfill({
        json: {
          id: "dep_edited_1",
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
    return route.fallback();
  });

  await page.goto("/w/default/agents/new");
  const draftBar = page.locator(".nl-autofill-box");
  await draftBar.locator("textarea").fill("Create a weekly changelog reviewer");
  await draftBar.getByRole("button", { name: "Auto-fill with Assistant" }).click();

  const panel = page.locator(".assistant-fab-panel");
  await expect(panel).toBeVisible();

  // Wait for the user message to be posted with <console-context> on the wire.
  await expect.poll(() => postedPrompts.length).toBe(1);
  expect(postedPrompts[0]).toContain("Create a weekly changelog reviewer");
  expect(postedPrompts[0]).toContain("<console-context>");
  expect(postedPrompts[0]).toContain("Call admin_get_platform_capabilities");

  // Rendered user bubble must show ONLY the operator's plain text — zero leaked tags or instructions.
  const userBubble = panel.locator(".ui-chat-message").first();
  await expect(userBubble).toContainText("Create a weekly changelog reviewer");
  await expect(userBubble).not.toContainText("<console-context>");
  await expect(userBubble).not.toContainText("Call admin_get_platform_capabilities");

  // Live GlassBoxPipelineRail renders while the admin run is active.
  const pipelineRail = panel.locator(".transcript-admin-pipeline");
  await expect(pipelineRail).toBeVisible();
  await expect(pipelineRail).toContainText("Assistant 1/2");
  await expect(pipelineRail).toContainText("Capabilities");
  await expect(pipelineRail).toContainText("Deployment preview");

  // Transition the mock session to settled so ToolCallGroup completes and DeploymentPreviewCard renders inline.
  runSettled = true;
  sessionPhase = "idle";

  const toolGroup = panel.locator('.transcript-admin-tool-group[data-tools="admin_get_platform_capabilities,admin_preview_deployment"]');
  await expect(toolGroup).toContainText("Completed 2 Assistant steps", { timeout: 10_000 });

  // Ensure ToolCallGroup is expanded (it auto-expands while running) and verify humanized admin tool names.
  const groupToggle = toolGroup.locator(".ui-chat-tool-group > button").first();
  if ((await groupToggle.getAttribute("aria-expanded")) !== "true") {
    await groupToggle.click();
  }
  await expect(toolGroup).toContainText("Read workspace capabilities");
  await expect(toolGroup).toContainText("Preview Deployment schedule");

  // Inline editable DeploymentPreviewCard (InlineObjectCard) renders beneath the tool group.
  const previewCard = toolGroup.locator(".deployment-preview-card");
  await expect(previewCard).toBeVisible();
  await expect(previewCard).toHaveAttribute("data-status", "editing");
  await expect(previewCard).toHaveAttribute("data-expanded", "true");

  // Edit the deployment name inline before clicking Confirm and create.
  const cardNameInput = previewCard.getByLabel("Name", { exact: true });
  await expect(cardNameInput).toHaveValue("weekly-changelog-job");
  await cardNameInput.fill("ops-weekly-changelog-v2");

  await previewCard.getByRole("button", { name: "Confirm and create", exact: true }).click();

  // Verify POST /v1/deployments carried the EDITED name and card auto-collapsed into 1-line Created receipt.
  await expect.poll(() => createdDeployments.length).toBe(1);
  expect(createdDeployments[0].body.name).toBe("ops-weekly-changelog-v2");
  expect(createdDeployments[0].idempotencyKey).toBe("deployment-preview:call-dep-1");

  await expect(previewCard).toHaveAttribute("data-status", "committed");
  await expect(previewCard).toHaveAttribute("data-expanded", "false");
  await expect(previewCard).toContainText("Created");
  await expect(previewCard).toContainText("ops-weekly-changelog-v2");
});

test("5. Fault injection recovery (409 -> 500 -> 200) and @axe-core/playwright accessibility audit", async ({ page }) => {
  await authoringFixture(page);

  let assistAttempt = 0;
  const assistantSessionId = "sess-a11y-card";
  const a11yEvents = [
    {
      id: "a11y-u1",
      type: "user.message",
      processed_at: stamp(1),
      content: [{ type: "text", text: "Preview a weekday standup deployment." }],
    },
    {
      id: "a11y-call-1",
      type: "agent.tool_use",
      processed_at: stamp(2),
      name: "admin_preview_deployment",
      input: { name: "standup-digest", agent: "release-bot", expression: "0 9 * * 1-5", timezone: "UTC", message: "Post standup digest." },
    },
    {
      id: "a11y-res-1",
      type: "agent.tool_result",
      processed_at: stamp(3),
      tool_use_id: "a11y-call-1",
      is_error: false,
      content: [
        {
          type: "text",
          text: JSON.stringify({
            kind: "deployment_proposal",
            created: false,
            admitted: true,
            name: "standup-digest",
            agent: "release-bot",
            environment_id: DEFAULT_ENVIRONMENT_ID,
            schedule: { type: "cron", expression: "0 9 * * 1-5", timezone: "UTC" },
            message: "Post standup digest.",
            next_runs: [
              { utc_ms: 1798534800000, utc: "2026-12-28T09:00:00Z", local: "2026-12-28T09:00:00+00:00" },
            ],
            warnings: [],
            available_agents: null,
          }),
        },
      ],
    },
    {
      id: "a11y-idle",
      type: "session.status_idle",
      processed_at: stamp(4),
      stop_reason: { type: "end_turn" },
    },
  ];

  await page.route("**/v1/**", async (route) => {
    const request = route.request();
    const path = logicalApiPath(request.url()).split("?")[0];
    if (path === "/v1/config/assist/suggest" && request.method() === "POST") {
      assistAttempt += 1;
      if (assistAttempt === 1) {
        return route.fulfill({
          status: 409,
          contentType: "application/json",
          body: JSON.stringify({
            type: "about:blank",
            code: "assist_model_unavailable",
            title: "Assist model unavailable",
            status: 409,
            detail: "no active provider model configured",
            message: "no active provider model configured",
          }),
        });
      }
      if (assistAttempt === 2) {
        return route.fulfill({
          status: 500,
          contentType: "application/json",
          body: JSON.stringify({
            type: "about:blank",
            code: "internal_error",
            title: "Internal server error",
            status: 500,
            detail: "Upstream assist gateway timeout",
            message: "Upstream assist gateway timeout",
          }),
        });
      }
      return route.fulfill({
        status: 200,
        contentType: "application/json",
        body: JSON.stringify({
          id: "prop-recovery-ok",
          rationale: "Structured incident triage instructions after retry.",
          sourceLabel: "AI Proposal",
          patches: [
            {
              field: "description",
              label: "Description",
              before: "Operator description",
              after: "Triages production alerts and drafts structured incident summaries.",
              reason: "Clarify incident scope",
              defaultSelected: true,
            },
            {
              field: "system",
              label: "System instructions",
              before: "Operator instructions.",
              after: "Triage incoming alerts by severity, collect timeline evidence, and suggest mitigations.",
              reason: "Add structured triage steps",
              defaultSelected: true,
            },
          ],
        }),
      });
    }
    if (path === "/v1/agents/__admin_assistant") {
      return route.fulfill({ json: { id: "__admin_assistant", type: "agent", version: 2 } });
    }
    if (path === "/v1/sessions" && request.method() === "GET") {
      return route.fulfill({
        json: {
          data: [
            {
              id: assistantSessionId,
              type: "session",
              title: "Standup deployment",
              status: "idle",
              agent: { id: "__admin_assistant", version: 2 },
              created_at: stamp(1),
              updated_at: stamp(4),
            },
          ],
          has_more: false,
          next_page: null,
        },
      });
    }
    if (path === `/v1/sessions/${assistantSessionId}` && request.method() === "GET") {
      return route.fulfill({
        json: {
          id: assistantSessionId,
          type: "session",
          title: "Standup deployment",
          status: "idle",
          agent: { id: "__admin_assistant", version: 2 },
        },
      });
    }
    if (path === `/v1/sessions/${assistantSessionId}/events` && request.method() === "GET") {
      return route.fulfill({ json: { data: a11yEvents, has_more: false, next_page: null } });
    }
    if (path === `/v1/sessions/${assistantSessionId}/stream` || path === `/v1/sessions/${assistantSessionId}/events/stream`) {
      return route.fulfill({ status: 204 });
    }
    return route.fallback();
  });

  await page.goto("/w/default/agents/new");
  const nameInput = page.getByLabel("Name", { exact: true });
  const descriptionInput = page.getByLabel("Description", { exact: true });
  const systemInput = page.getByLabel("System instructions", { exact: true });

  await nameInput.fill("incident-triage");
  await descriptionInput.fill("Operator description");
  await systemInput.fill("Operator instructions.");

  const assistRoot = page.locator('[data-assist-kind="agent_co_optimize"]');
  await assistRoot.getByRole("button", { name: "AI Optimize", exact: true }).click();
  await page.getByRole("button", { name: /Structure & clarify/ }).click();

  // Attempt 1: 409 assist_model_unavailable -> form untouched + inline recovery notice + Manage models button.
  const errorPreview = assistRoot.locator('.ui-ai-patch-preview[data-status="error"]');
  await expect(errorPreview).toBeVisible();
  await expect(errorPreview).toContainText("No model is ready for inline AI suggestions");
  await expect(assistRoot.getByRole("button", { name: "Manage models", exact: true })).toBeVisible();
  await expect(nameInput).toHaveValue("incident-triage");
  await expect(descriptionInput).toHaveValue("Operator description");
  await expect(systemInput).toHaveValue("Operator instructions.");

  // Attempt 2: Retry -> 500 -> form still untouched + inline error notice.
  await errorPreview.getByRole("button", { name: "Retry", exact: true }).click();
  await expect(errorPreview).toContainText("Upstream assist gateway timeout");
  await expect(nameInput).toHaveValue("incident-triage");
  await expect(descriptionInput).toHaveValue("Operator description");
  await expect(systemInput).toHaveValue("Operator instructions.");

  // Attempt 3: Retry -> 200 -> AiPatchPreview opens cleanly.
  await errorPreview.getByRole("button", { name: "Retry", exact: true }).click();
  const reviewPreview = assistRoot.locator('.ui-ai-patch-preview[data-status="reviewing"]');
  await expect(reviewPreview).toBeVisible();
  await expect(reviewPreview).toContainText("Structured incident triage instructions after retry.");

  // Audit 1: Agent editor with AiPatchPreview open -> 0 critical/serious axe violations.
  await assertZeroCriticalOrSeriousA11y(page, "Agent editor with AiPatchPreview open");

  // Apply recovery patches and verify update succeeds.
  await reviewPreview.getByRole("button", { name: "Apply selected (2)", exact: true }).click();
  await expect(systemInput).toHaveValue(
    "Triage incoming alerts by severity, collect timeline evidence, and suggest mitigations.",
  );

  // Audit 2: Open CopilotDock with InlineObjectCard (DeploymentPreviewCard) open -> 0 critical/serious axe violations.
  await page.locator(".topbar").getByRole("button", { name: "Console Assistant", exact: true }).click();
  const panel = page.locator(".assistant-fab-panel");
  await expect(panel).toBeVisible();
  await panel.getByRole("button", { name: "Recent conversations", exact: true }).click();
  await page.getByRole("menuitem", { name: "Standup deployment" }).click();

  const inlineCard = panel.locator('.deployment-preview-card[data-expanded="true"]');
  await expect(inlineCard).toBeVisible();
  await assertZeroCriticalOrSeriousA11y(page, "CopilotDock with InlineObjectCard open", {
    include: ".assistant-fab-panel",
  });
  // Full-page check alongside open CopilotDock (excluding upstream @base-ui/react focus-guard sentinels).
  await assertZeroCriticalOrSeriousA11y(page, "Full page with CopilotDock and InlineObjectCard open", {
    exclude: ["[data-base-ui-focus-guard]"],
  });
});
