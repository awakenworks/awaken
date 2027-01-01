import { openConsolePreferences, openSessionDetails, pendingFileReview } from "../record/support/ui-locators.mjs";
import { openAgentConfiguration, openAgentDesignAssistant, openAgentDisclosure, openAgentFirstRun, openAgentReview, openAgentRunDialog, saveAgentDraft, selectAgentModel } from "./agent-editor-journey";
import { expect, test, type Page } from "@playwright/test";
import { MANAGED_HEADERS } from "./betas";
import { SyntheticModelDirectory } from "./synthetic-model";
import { isApiRequest, logicalApiPath, workspaceApiPath, workspaceId } from "./workspace";
import { protocolHelpPath, quickstartSessionPath } from "../src/lib/navigation/paths";
import { PRESETS } from "../src/components/agent/state-machine-presets";
import { installPendingToolSession } from "./pending-tool-session";
import { assistantSessionFixture } from "./authoring-fixture";
import { loadQualifiedClients } from "../../packages/managed-sdk-oracle/src/conformance/clients.mjs";
import { executeManagedSource } from "../test-support/managed-sdk-example.mjs";

const syntheticModels = new SyntheticModelDirectory();

test.beforeAll(async () => {
  await syntheticModels.start();
});

test.afterAll(async () => {
  await syntheticModels.stop();
});

// Drives the real console against a real management backend. Covers the shell/nav,
// the capability-driven agent editor (S1–S3), truth-driven gating (S4), the config
// agent author→publish lifecycle, and the route-owned Workspace scope.

// Cause/effect R1: a local default route scope with no Organization/Workspace
// registry renders the Agents brand + friendly canonical workspace label while
// preserving the exact scope in title, plus canonical task navigation; it must
// not render the retired fake selectors.
test("shell renders the Awaken Agents brand, route scope and task-oriented rail", async ({ page }) => {
  await page.goto("/w/default/sessions");
  await expect(page.locator(".brand-anchor")).toContainText("Awaken");
  // Brand B1: app chrome and injected favicon consume the pinned family source.
  await expect(page.locator('.brand-anchor [data-brand-mark="agents"]')).toBeVisible();
  await expect(page.locator('link[rel="icon"]')).toHaveCount(1);
  await expect(page.locator('link[rel="icon"]')).toHaveAttribute("href", /^data:image\/svg\+xml,/);
  await expect(page.locator(".workspace-context")).toContainText("Local Workspace");
  await expect(page.locator(".workspace-context")).toHaveAttribute("title", "default");
  await expect(page.locator(".org-anchor,.ws-crumb")).toHaveCount(0);
  // DT-NAV: daily destinations stay visible as native links; secondary groups
  // keep every old capability but require explicit disclosure. Link roles also
  // preserve keyboard/new-tab behavior; no parallel route inventory is added.
  const rail = page.locator(".sidebar");
  for (const label of ["Overview", "Agents", "Sessions", "Environments", "Scheduled runs"]) await expect(rail.getByRole("link", { name: label, exact: true })).toBeVisible();
  await expect(rail.getByRole("link", { name: "Files", exact: true, includeHidden: true })).not.toBeVisible();
  for (const label of ["Resources", "Integrations", "Governance"]) await rail.locator("summary").filter({ hasText: new RegExp(`^${label}$`) }).click();
  for (const label of ["Files", "Artifacts", "Models & credentials", "MCP servers", "Developer integrations", "Runtime secrets"]) await expect(rail.getByRole("link", { name: label, exact: true })).toBeVisible();
  // Quickstart and A2A stay routable but are entered from Overview/Agents and Developer integrations.
  for (const label of ["Quickstart", "A2A federation"]) await expect(rail.getByRole("link", { name: label, includeHidden: true })).toHaveCount(0);
  await expect(rail.getByRole("link", { name: "Inference credentials", includeHidden: true })).toHaveCount(0);
});

test("split Control projects only mounted surfaces and recovers stale deep links", async ({ page }) => {
  // Cause/effect decision table:
  // | managed runtime | access management | requested route | effect |
  // | false           | false             | runtime route   | stable unavailable page; no runtime request |
  // | false           | false             | shell           | omit runtime and Access navigation |
  // | true            | true              | runtime route   | covered by the full-console inventory |
  // The server PEP remains authoritative; this test proves presentation never
  // treats a known-unmounted API as a page-level Not Found state.
  await page.route(/\/v1(?:\/workspaces\/[^/]+)?\/config\/capabilities(?:\?|$)/, (route) => route.fulfill({
    status: 200,
    contentType: "application/json",
    body: JSON.stringify({
      identity: { mode: "awaken-cloud", cloud_login_enabled: true, authenticated: true },
      models: {
        local_catalog_enabled: false,
        byok_enabled: false,
        cloud_models_enabled: true,
        profile_authoring_enabled: false,
      },
      surfaces: { managed_runtime: false, access_management: false },
    }),
  }));
  const runtimeRequests: string[] = [];
  page.on("request", (request) => {
    if (logicalApiPath(request.url()).startsWith("/v1/sessions")) runtimeRequests.push(request.url());
  });

  await page.goto("/w/default/sessions");
  await expect(page).toHaveURL(/\/w\/default\/sessions$/);
  const rail = page.locator(".sidebar");
  await expect(rail.getByRole("link", { name: "Sessions", includeHidden: true })).toHaveCount(0);
  await expect(rail.getByRole("link", { name: "Runtime secrets", includeHidden: true })).toHaveCount(0);
  await expect(rail.getByRole("link", { name: "Access keys", includeHidden: true })).toHaveCount(0);
  await expect(page.getByRole("button", { name: "Console Assistant" })).toHaveCount(0);
  await expect(page.getByRole("heading", { name: "Not available in this deployment" })).toBeVisible();
  expect(runtimeRequests).toEqual([]);
});

test("responsive: a narrow viewport keeps the shell usable with no horizontal overflow", async ({ page }) => {
  // Mobile shell decision table:
  // C1 managed runtime + closed Assistant -> E1 page navigation and the FAB
  // are both operable, with the last page action left unobscured;
  // C2 open Assistant -> E2 the existing workspace conversation opens in one
  // bounded panel and closes without changing route or product state.
  await page.setViewportSize({ width: 400, height: 800 });
  await page.goto("/w/default/sessions");
  // The sidebar collapses to one labeled page selector; every destination stays reachable.
  await expect(page.locator(".sidebar")).toBeVisible();
  const pageSelector = page.locator(".sidebar").getByRole("combobox", { name: "Page" });
  await expect(pageSelector).toBeVisible();
  await pageSelector.selectOption({ label: "Agents" });
  await expect(page).toHaveURL(/\/w\/default\/agents$/);
  const assistant = page.getByRole("button", { name: "Console Assistant" });
  // C1 header placement -> one original trigger, no duplicate floating entry.
  await expect(assistant).toHaveCount(1);
  await expect(page.locator(".topbar").getByRole("button", { name: "Console Assistant" })).toBeVisible();
  await expect(assistant).toBeVisible();
  await assistant.click();
  const assistantPanel = page.getByRole("region", { name: "Console Assistant" });
  await expect(assistantPanel).toBeVisible();
  await assistantPanel.getByRole("button", { name: "Close" }).click();
  await expect(assistantPanel).toBeHidden();
  await expect(page).toHaveURL(/\/w\/default\/agents$/);
  // The page never scrolls wider than the viewport (the fixed rail no longer pushes it).
  const noOverflow = await page.evaluate(() => document.documentElement.scrollWidth <= window.innerWidth + 2);
  expect(noOverflow).toBe(true);
});

test("Assistant keeps its close target anchored while its lazy body loads", async ({ page }) => {
  // DT-PANEL: C1 narrow viewport + pending lazy module -> header/Close already
  // usable. C2 the same real module resolves -> body content changes without
  // moving the Close target. C3 activate Close -> the one panel disappears.
  // A moving bottom-anchored, auto-height panel made Firefox lose the click as
  // the body arrived. Delay only the static module; no business/API response,
  // synthetic click, extra retry, forced action or weakened close assertion.
  let release!: () => void;
  const moduleReady = new Promise<void>((resolve) => { release = resolve; });
  await page.route(/\/(?:assets\/assistant-(?!vendor)[^/]+\.js|src\/surfaces\/assistant\.tsx)(?:\?|$)/, async route => {
    await moduleReady;
    await route.continue();
  });
  try {
    await page.setViewportSize({ width: 400, height: 800 });
    await page.goto("/w/default/agents");
    await page.getByRole("button", { name: "Console Assistant" }).click();
    const panel = page.getByRole("region", { name: "Console Assistant" });
    const loading = panel.getByRole("status").filter({ hasText: "Loading Assistant…" });
    await expect(loading).toBeVisible();
    await panel.evaluate(async element => {
      await Promise.all(element.getAnimations().map(animation => animation.finished));
    });
    const close = panel.getByRole("button", { name: "Close", exact: true });
    const before = await close.boundingBox();
    expect(before).not.toBeNull();
    release();
    await expect(loading).toHaveCount(0);
    await expect(panel.locator(".assistant-guide")).toBeVisible();
    const after = await close.boundingBox();
    expect(after).not.toBeNull();
    expect(Math.abs(after!.y - before!.y)).toBeLessThanOrEqual(1);
    expect(Math.abs(after!.x - before!.x)).toBeLessThanOrEqual(1);
    await close.click();
    await expect(panel).toBeHidden();
  } finally {
    release();
  }
});

// R2 overview shows one setup checklist and resumes work;
// initial setup is handled at the task, without a global readiness dashboard.
test("Workspace overview leads with one setup checklist instead of competing journeys", async ({ page }) => {
  await page.goto("/w/default/overview");
  const checklist = page.locator(".setup-checklist");
  await expect(checklist).toHaveCount(1);
  // Three fact-backed milestones and the optional integration guide keep the
  // same four destinations; a guide is never an incomplete fourth milestone.
  for (const step of ["Connect a model", "Create an Agent", "Run it", "Optional: connect your app"]) {
    await expect(checklist.getByText(step, { exact: true }).first()).toBeAttached();
  }
  // The first open step is the page's single primary action.
  await expect(page.locator(".workspace-overview button[data-variant=primary]")).toHaveCount(1);
  await expect(page.getByText("Setup guide")).toHaveCount(0);
  await expect(page.getByText("Workspace readiness")).toHaveCount(0);
  await expect(page.getByPlaceholder("ws_acme")).toHaveCount(0);
});

// DT-PANEL: every capability row opens its own in-place drawer; closing it
// (button or Escape) returns to the same draft. No tab lists or proficiency
// stages exist, and these interactions send no configuration command.
test("context panel rows open in-place drawers without losing the draft", async ({ page }) => {
  await page.goto("/w/default/agents/new?view=design");
  await expect(page.getByRole("tablist")).toHaveCount(0);
  const name = page.getByPlaceholder("Coding Assistant"); await name.fill("Panel draft");
  const panel = page.getByRole("complementary", { name: "This Agent uses", exact: true });
  for (const [row, drawer] of [["Model", "Model settings"], ["Tools", "Tools & permissions"], ["MCP servers", "Skills & MCP"], ["Skills", "Skills & MCP"],
    ["Memory & files", "Memory & files"], ["Run Environment", "Run Environment"], ["Required secrets", "Required secrets"]] as const) {
    await panel.getByRole("button", { name: new RegExp(`^${row.replace("&", "\\&")}(\\s|$)`) }).click();
    const dialog = page.getByRole("dialog", { name: drawer, exact: true });
    await expect(dialog).toBeVisible();
    await page.keyboard.press("Escape");
    await expect(dialog).toBeHidden();
  }
  await expect(name).toHaveValue("Panel draft");
  await openAgentReview(page); await openAgentConfiguration(page, "instructions");
  await expect(name).toHaveValue("Panel draft");
});

test("agent configuration topics are data-driven from /v1/capabilities", async ({ page }) => {
  await page.goto("/w/default/agents/new?view=design");
  await openAgentConfiguration(page, "tools");
  // R1 server-projected tools use shared picker semantics; local class adapters
  // are deleted. R2 tool ID matching remains stable when descriptions change.
  const picker = page.locator(".ui-check-picker").first();
  await expect(picker).toBeVisible();
  await expect(picker.getByRole("checkbox").first()).toBeVisible();
  // Tool catalog decision table: C1 a long description is shown at rest ->
  // E1 owner/readiness precede closed details; C2 explicit details -> full
  // original description, unchanged checkbox. Hover/focus does not expand a
  // preceding row and move the next pointer target (original pointer case).
  // The canonical CheckPicker still owns selection; details only reveals text.
  const firstRow = picker.locator(".ui-check-picker__row").first();
  const description = firstRow.locator(".ui-check-picker__description");
  await expect(description).toContainText(/executes|ready|verification|unavailable/i);
  const selection = await firstRow.getByRole("checkbox").isChecked();
  const details = description.locator("details");
  await expect(details).not.toHaveAttribute("open");
  await description.getByText("Technical details", { exact: true }).click();
  await expect(details).toHaveAttribute("open");
  await expect(details.locator("p")).not.toBeEmpty();
  await expect(firstRow.getByRole("checkbox")).toBeChecked({ checked: selection });

  await openAgentConfiguration(page, "model");
  await expect(page.locator(".behavior-card", { hasText: "Auto-compaction" })).toBeVisible();
  await openAgentConfiguration(page, "knowledge");
  await expect(page.locator(".behavior-card", { hasText: /Memory/ })).toBeVisible();
  await openAgentConfiguration(page, "orchestration");
  await expect(page.locator(".behavior-card", { hasText: "Agent behavior state machine" })).toBeVisible();
  await expect(page.getByText("Every auxiliary Agent needs an id.", { exact: true })).toHaveCount(0);
  await expect(page.getByLabel("Built-in auxiliary Agent")).toBeChecked();
});

async function mockAcpCapabilities(page: Page) {
  await page.route(/\/v1(?:\/workspaces\/[^/]+)?\/capabilities(?:\?|$)/, async (route) => {
    const response = await route.fetch();
    const original = await response.json();
    await route.fulfill({
      response,
      json: {
        ...original,
        runtimes: [
          {
            id: "awaken", label: "Native Awaken", kind: "native", description: "native",
            features: {
              environment_session: "supported", context_projection: "supported",
              awaken_tool_bridge: "unavailable", state_machine: "supported",
              background_tools: "supported", working_directory: "unavailable",
              provider_server_tools: "supported",
            },
          },
          {
            id: "acp:codex", label: "Codex", kind: "acp", cli: "codex", description: "Codex ACP",
            local: {
              detected: true, version: "1.1.9", login_state: "available",
              negotiated: { protocol_version: "1", mcp_http: true, mcp_sse: false, load_session: true, modes: [], config_options: [] },
            },
            features: {
              environment_session: "supported", context_projection: "supported",
              awaken_tool_bridge: "supported", state_machine: "unavailable",
              background_tools: "unavailable", working_directory: "supported",
              provider_server_tools: "conditional",
            },
          },
        ],
      },
    });
  });

}

// Causes: verified ACP capabilities and invalid/valid relative cwd. Effects:
// invalid cwd blocks Try; valid cwd preserves unsupported-feature controls.
// The capability response is synthetic; this checks UI projection, not a CLI.
test("ACP authoring exposes only verified Harness capabilities and validates cwd before Try", async ({ page }) => {
  await mockAcpCapabilities(page);
  await page.goto("/w/default/agents/new?view=design");
  await openAgentConfiguration(page, "model");
  await openAgentDisclosure(page, "Execution settings");
  await page.getByRole("combobox", { name: "Execution runtime", exact: true }).selectOption("acp:codex");
  await expect(page.getByLabel("ACP working directory")).toBeVisible();
  await expect(page.getByText("Codex is ready for governed Awaken tools")).toBeVisible();
  await page.locator(".runtime-capability-summary summary").click();
  await expect(page.getByText("Tools, ToolSets, and MCP", { exact: true })).toBeVisible();
  await expect(page.locator(".runtime-capability-row", { hasText: "Background tool execution" }))
    .toContainText("Unavailable");
  await page.getByLabel("ACP working directory").fill("../outside");
  await expect(page.getByRole("alert").filter({ hasText: /Remove \. or \.\./ })).toBeVisible();
  await openAgentRunDialog(page);
  await expect(page.getByText("Complete the runnable fields to Try")).toBeVisible();
  // R5 Try now owns a persistent workbench pane. Returning through its mode
  // control replaces the retired drawer Close, and must retain invalid input.
  await openAgentConfiguration(page, "model");
  await expect(page.getByLabel("ACP working directory")).toHaveValue("../outside");

  await page.getByLabel("ACP working directory").fill("repo/src");
  await expect(page.getByText("Resolved inside Session workspace: /repo/src")).toBeVisible();
  await page.getByRole("combobox", { name: "Execution runtime", exact: true }).selectOption("awaken");
  await openAgentDisclosure(page, "Execution settings");
  await page.getByRole("combobox", { name: "Execution runtime", exact: true }).selectOption("acp:codex");
  await expect(page.getByLabel("ACP working directory")).toHaveValue("repo/src");
  await page.getByRole("button", { name: "Use workspace root" }).click();
  await expect(page.getByText("The Harness starts at the Session workspace root.")).toBeVisible();
  await page.getByLabel("ACP working directory").fill("repo/src");
  await openAgentConfiguration(page, "orchestration");
  const stateMachine = page.locator(".behavior-card", { hasText: "Agent behavior state machine" });
  await expect(stateMachine.getByRole("switch")).toBeDisabled();
  // Background eligibility is now tool-owned; no legacy Plugin switch remains.
  await expect(page.getByRole("switch", { name: "Background tool execution" })).toHaveCount(0);
  await expect(stateMachine).toContainText("Unavailable for this runtime");
});

test("ACP authoring disables tools without a verified bridge before publication", async ({ page }) => {
  await page.route(/\/v1(?:\/workspaces\/[^/]+)?\/capabilities(?:\?|$)/, async (route) => {
    const response = await route.fetch();
    const original = await response.json();
    await route.fulfill({
      response,
      json: {
        ...original,
        runtimes: [{
          id: "acp:codex", label: "Codex", kind: "acp", description: "Codex ACP",
          local: { detected: true, login_state: "available", remediation: "Enable the MCP bridge." },
          features: {
            environment_session: "supported", context_projection: "supported",
            awaken_tool_bridge: "conditional", state_machine: "unavailable",
            background_tools: "unavailable", working_directory: "supported",
            provider_server_tools: "conditional",
          },
        }],
      },
    });
  });
  await page.goto("/w/default/agents/new?view=design");
  await openAgentConfiguration(page, "model");
  await openAgentDisclosure(page, "Execution settings");
  await page.getByRole("combobox", { name: "Execution runtime", exact: true }).selectOption("acp:codex");
  await expect(page.getByText(/needs a verified tool bridge/)).toBeVisible();
  await expect(page.getByRole("button", { name: "Refresh status" })).toBeVisible();
  await openAgentConfiguration(page, "tools");
  await expect(page.getByRole("checkbox", { name: /^read\b/i })).toBeDisabled();
  await expect(page.getByText(/Awaken via ACP bridge.*needs verification/i).first()).toBeVisible();
});

test("protocol connection guides expose named regions rather than private card selectors", async ({ page }) => {
  // DT-PROTOCOL: each existing protocol -> one heading-labelled region containing
  // its connection help and documentation. Semantic grouping changes no endpoint
  // or credential rule; the SDK example remains complete and inspectable.
  await page.goto("/w/default/protocols");
  for (const name of ["Managed Agents", "Vercel AI SDK", "AG-UI", "A2A", "MCP Server"]) {
    await page.getByRole("navigation", { name: "Integration method" }).getByRole("link", { name, exact: true }).click();
    const region = page.getByRole("region", { name, exact: true });
    await expect(region.getByRole("heading", { name, exact: true })).toBeVisible();
    await expect(region.getByRole("link", { name: `Read ${name} documentation`, exact: true })).toBeVisible();
  }
  await page.getByRole("navigation", { name: "Integration method" }).getByRole("link", { name: "Managed Agents", exact: true }).click();
  await expect(page.getByRole("region", { name: "Managed Agents", exact: true }).getByRole("region", { name: "Runnable first-call example", exact: true }))
    .toContainText("@anthropic-ai/sdk");
  // DT-MCP M1 deployed local Console -> typed config instructions, not retired
  // ambient discovery; M3 inbound export != external catalog. Inspecting this
  // help does not claim that an optional export is mounted or a call succeeded.
  await page.getByRole("navigation", { name: "Integration method" }).getByRole("link", { name: "MCP Server", exact: true }).click();
  const mcp = page.getByRole("region", { name: "MCP Server", exact: true });
  await expect(mcp).toContainText("mcp_bearer_token");
  await expect(mcp).not.toContainText("AWAKEN_MCP_BEARER_TOKEN");
  await expect(mcp).toContainText("Without an enabled export, the endpoint is unavailable");
  await expect(mcp.getByRole("link", { name: "Manage external MCP connections", exact: true }))
    .toHaveAttribute("href", "/w/default/mcp");
});

test("Models gives one actionable ACP installation, login and bridge status view", async ({ page }) => {
  // Same synthetic capability authority as authoring: detected + logged in +
  // verified bridge -> named runtime, Executable and Awaken tools ready (M1).
  // Host CLI discovery is deliberately outside this UI projection fixture.
  await mockAcpCapabilities(page);
  // Runtime and harness status lives under Models & credentials → Advanced.
  await page.goto("/w/default/models#models-advanced");
  const runtimes = page.locator(".ui-card", { hasText: "Agent runtimes & harnesses" });
  await expect(runtimes).toBeVisible();
  await expect(runtimes.getByText("Native Awaken", { exact: true }).first()).toBeVisible();
  await expect(runtimes.getByText(/Codex|Claude|Gemini/).first()).toBeVisible();
  await expect(runtimes.getByText("Executable", { exact: true })).toHaveCount(2);
  await expect(runtimes.getByText("Awaken tools ready", { exact: true })).toBeVisible();
  await expect(runtimes.getByText("Working directory").first()).toBeVisible();
  await expect(runtimes.getByRole("button", { name: "Refresh status" })).toBeVisible();
  await expect(runtimes.locator(".runtime-status-card").first()).toBeVisible();
});

test("Models fails closed with a recoverable Runtime status error", async ({ page }) => {
  await page.route(/\/v1(?:\/workspaces\/[^/]+)?\/capabilities(?:\?|$)/, (route) => route.fulfill({
    status: 503,
    contentType: "application/json",
    body: JSON.stringify({ error: "runtime probe unavailable" }),
  }));
  // Runtime and harness status lives under Models & credentials → Advanced.
  await page.goto("/w/default/models#models-advanced");
  await expect(page.getByRole("alert").filter({ hasText: "Runtime status could not load" })).toBeVisible();
  await expect(page.getByRole("button", { name: "Retry status check" })).toBeVisible();
});

test("Agent Release shows immutable published versions newest-first on desktop and mobile", async ({ page, request }) => {
  const id = `version-history-${Date.now()}`;
  const model = `version-history-model-${Date.now()}`;
  await syntheticModels.configure(request, model);
  const base = {
    id,
    name: "Compatibility reviewer",
    model: { id: model },
    system: "Review API compatibility.",
    tools: [],
    mcp_servers: [],
    skills: [],
    plugins: [],
    plugin_config: {},
    context_policy: { kind: "keep_all" },
    max_steps: 8,
  };
  const firstSave = await request.put(await workspaceApiPath(request, `/v1/config/agents/${id}`), { data: base });
  const firstSaveBody = await firstSave.text();
  expect(firstSave.ok(), firstSaveBody).toBe(true);
  const first = JSON.parse(firstSaveBody);
  const firstPublish = await request.post(await workspaceApiPath(request, `/v1/config/agents/${id}/publish`), {
    data: { source_revision: first.generation },
  });
  expect(firstPublish.ok(), await firstPublish.text()).toBe(true);
  const secondSave = await request.put(await workspaceApiPath(request, `/v1/config/agents/${id}`), {
    data: { ...base, generation: first.generation, name: "Compatibility reviewer v2" },
  });
  const secondSaveBody = await secondSave.text();
  expect(secondSave.ok(), secondSaveBody).toBe(true);
  const second = JSON.parse(secondSaveBody);
  const secondPublish = await request.post(await workspaceApiPath(request, `/v1/config/agents/${id}/publish`), {
    data: { source_revision: second.generation },
  });
  expect(secondPublish.ok(), await secondPublish.text()).toBe(true);

  await page.goto(`/w/default/agents/${id}?view=review`);
  await expect(page.getByRole("heading", { name: "Agent version history" })).toBeVisible();
  const history = page.getByRole("list", { name: "Published Agent versions" });
  const versions = history.getByRole("listitem");
  await expect(versions).toHaveCount(2);
  await expect(versions.nth(0)).toContainText("v2");
  await expect(versions.nth(0)).toContainText("latest published");
  await expect(versions.nth(1)).toContainText("v1");
  await page.setViewportSize({ width: 390, height: 844 });
  await expect(history).toBeVisible();
  expect(await page.evaluate(() => document.documentElement.scrollWidth <= window.innerWidth)).toBe(true);
});

test("Tools tab renders the controlled typed preset from capabilities.toolsets", async ({ page, request }) => {
  // Permission-authoring cause/effect table: C1=the capability document is
  // projected; C2=typed Agent toolsets are present. E1=no legacy `policies`
  // authoring surface exists; E2=controlled members come only from toolsets.
  // R1 C1+C2 -> E1+E2. A second policy catalog must never be advertised.
  await page.goto("/w/default/agents/new?view=design");
  await openAgentConfiguration(page, "tools");
  await expect(page.getByRole("button", { name: "Apply controlled modifications" })).toBeEnabled();
  const capabilities = await (await request.get(
    await workspaceApiPath(request, "/v1/capabilities"),
  )).json();
  expect(capabilities).not.toHaveProperty("policies");
  expect(capabilities.toolsets).toEqual(expect.arrayContaining([
    expect.objectContaining({
      type: "agent_toolset_20260401",
      members: expect.arrayContaining([
        expect.objectContaining({ name: "bash" }),
        expect.objectContaining({ name: "write" }),
        expect.objectContaining({ name: "edit" }),
      ]),
    }),
  ]));
});

test("Quickstart publishes, starts a durable Session, and hands its exact SDK coordinates forward", async ({ page, request }) => {
  // Quickstart placement cause/effect table: C1=the Agent has a recursive/self
  // delegate, C2=the selected Environment is self-hosted, C3=a Worker is live.
  // R1 C1+!C2 rejects before pretending a deferred cloud Sandbox can delegate;
  // R2 C1+C2+C3 publishes, realizes the Sandbox, accepts and completes the first
  // message, and navigates to the exact durable Session; R3 blank draft id + selected Starter
  // fills the Starter id but an authored replacement remains authoritative; R4
  // post-Quickstart provenance exposes exact Agent/Environment SDK coordinates
  // and dismissal removes guidance only; R5 the UI route has the presentation
  // label "default" while the server owns a concrete Workspace, so the actual
  // browser context request must carry the concrete response coordinate and
  // must not send the presentation label as an explicit Workspace path.
  // This browser scenario owns R2-R5; the
  // runtime-host FMECA tests own the fail-closed R1 edge. Template selection,
  // configuration and the first-run task use the single task/topic workspace.
  const stamp = Date.now();
  const id = `quickstart-${stamp}`;
  const model = `quickstart-model-${stamp}`;
  await page.goto("/w/default/agents/new?view=design");
  const configuredWorkspace = await syntheticModels.configure(
    page.context().request,
    model,
    await workspaceApiPath(request, "/v1/config"),
  );
  const environmentResponse = await request.post(await workspaceApiPath(request, "/v1/environments"), {
    headers: MANAGED_HEADERS,
    data: {
      name: `quickstart-env-${stamp}`,
      config: { type: "self_hosted" },
    },
  });
  const environmentBody = await environmentResponse.text();
  expect(environmentResponse.ok(), environmentBody).toBe(true);
  const environment = JSON.parse(environmentBody);

  const contextResponse = page.waitForResponse((response) =>
    isApiRequest(response.url(), "/v1/config/workspace-context"));
  await page.reload();
  const browserContext = await contextResponse;
  expect(browserContext.ok()).toBe(true);
  expect(new URL(browserContext.url()).pathname).not.toContain("/v1/workspaces/default/");
  expect(browserContext.headers()["anthropic-workspace-id"]).toBe(configuredWorkspace);
  expect((await browserContext.json()).workspace_id).toBe(configuredWorkspace);
  await openAgentDisclosure(page, "Start from a template");
  await expect(page.locator(".template-card[data-selected=true]")).toHaveCount(0);
  await page.getByRole("button", { name: /Repository change/ }).click();
  await expect(page.getByPlaceholder("coding-agent")).toHaveValue("repository-change");
  await expect(page.locator(".template-card[data-selected=true]")).toContainText("Repository change");
  await page.getByPlaceholder("coding-agent").fill(id);
  await selectAgentModel(page, model);
  await openAgentFirstRun(page);
  await page.getByLabel("Test Environment", { exact: true })
    .selectOption(environment.id);
  const task = `Quickstart proof ${stamp}`;
  await page.getByLabel("Task sent to the new Session").fill(task);
  // P1 locally completed fields and task choose a route position, but without
  // publication/readback no Quickstart step may claim server completion.
  await expect(page.locator('.quickstart-progress-step[data-state="done"]')).toHaveCount(0);
  await page.getByRole("button", { name: /Review, publish & run/ }).click();

  const modal = page.getByRole("dialog");
  await expect(modal.getByRole("heading", { name: /Review the first real run/ })).toBeVisible();
  await expect(modal).toContainText(environment.id);
  await expect(modal).toContainText(task);
  const sessionResponse = page.waitForResponse((response) =>
    response.request().method() === "POST" && isApiRequest(response.url(), "/v1/sessions"));
  await modal.getByRole("button", { name: /Publish & run/ }).click();
  const createdSessionResponse = await sessionResponse;
  const createSessionBody = createdSessionResponse.request().postDataJSON();
  expect(createSessionBody.agent).toEqual({ id, type: "agent", version: expect.any(Number) });
  expect(createSessionBody.agent.version).toBeGreaterThan(0);
  expect(createSessionBody.initial_events).toEqual([
    { type: "user.message", content: [{ type: "text", text: task }] },
  ]);
  const session = await createdSessionResponse.json();
  const quickstartPath = quickstartSessionPath("default", session.id);
  await expect(page).toHaveURL(new URL(quickstartPath, page.url()).toString());
  await expect(page.getByText("This Session uses the Agent revision shown below.", { exact: false })).toBeVisible();
  const sdkPath = protocolHelpPath("default", "managed", {
    agentId: id,
    agentVersion: createSessionBody.agent.version,
    environmentId: environment.id,
  });
  const sdkLink = page.getByRole("link", { name: /Open Managed Agents SDK setup/ });
  await expect(sdkLink).toHaveAttribute("href", sdkPath);
  await page.getByRole("button", { name: "Dismiss Quickstart guidance" }).click();
  await expect(page).toHaveURL(new URL(quickstartPath.replace("?from=quickstart", ""), page.url()).toString());
  const stored = await (await request.get(await workspaceApiPath(request, `/v1/sessions/${session.id}`), {
    headers: MANAGED_HEADERS,
  })).json();
  expect(stored.environment_id).toBe(environment.id);
  expect(stored.agent.id).toBe(id);
  expect(stored.agent.version).toBe(createSessionBody.agent.version);
  // Lifecycle cleanup table: Q1 discovery and inference share the canonical
  // fake wire -> the initial receipt reaches end_turn and releases Worker
  // capacity; Q2 a malformed/nonterminal fake response -> this test fails here
  // instead of leaking an active Session into later MCP debugging tests.
  const expectSessionSettled = (sessionId: string) => expect.poll(async () => {
    const response = await request.get(
      await workspaceApiPath(request, `/v1/sessions/${sessionId}/events`),
      { headers: MANAGED_HEADERS },
    );
    if (!response.ok()) return false;
    const events = (await response.json()).data as Array<{
      type?: string;
      stop_reason?: { type?: string };
    }>;
    return events.some((event) =>
      event.type === "session.status_idle" && event.stop_reason?.type === "end_turn");
  }, { timeout: 30_000, message: "First-use Session releases Worker capacity" }).toBe(true);
  await expectSessionSettled(session.id);
  await page.goto(sdkPath);
  const managedExample = page.locator("#protocol-managed").getByRole("region", { name: "Runnable first-call example", exact: true });
  await expect(managedExample).toContainText(`agent: ${JSON.stringify({ id, type: "agent", version: createSessionBody.agent.version })}`);
  await expect(managedExample).toContainText(`environmentId: "${environment.id}"`);
  // Q3 first-copy handoff -> execute the ACTUAL rendered snippet with the
  // installed current official SDK and an isolated environment object. Explicit
  // no-login needs only its SDK placeholder; no local/Cloud key is fabricated.
  // Q4 the resulting Session uses the same published Agent/Environment and
  // reaches a durable terminal receipt. This remains a controlled model fixture,
  // not a live-provider or Hosted credential qualification.
  const snippet = await managedExample.textContent();
  expect(snippet).toContain('const serviceKey = "local-no-login"'); // awaken-allow(secret): explicit no-login SDK placeholder, not a credential
  const sdk = (await loadQualifiedClients()).find((entry) => entry.role === "current_oracle");
  if (!sdk || !snippet) throw new Error("Current SDK and rendered integration example are required");
  const executed = await executeManagedSource(snippet, {
    Client: sdk.Client,
    env: { AWAKEN_BASE_URL: `http://127.0.0.1:${process.env.AWAKEN_E2E_BACKEND_PORT}` },
  });
  expect(executed.errors).toEqual([]);
  expect(executed.exitCode).toBeUndefined();
  expect(executed.outputs.flat()).toEqual(expect.arrayContaining([
    expect.stringMatching(/^receipt=.+/), "status=end_turn",
  ]));
  const sdkSession = executed.outputs.flat().find((value: unknown) => typeof value === "string" && value.startsWith("session="))?.slice("session=".length);
  expect(sdkSession).toBeTruthy();
  const sdkReceipt = await request.get(await workspaceApiPath(request, `/v1/sessions/${sdkSession}`), { headers: MANAGED_HEADERS });
  expect(sdkReceipt.ok()).toBe(true);
  const sdkCreated = await sdkReceipt.json();
  expect(sdkCreated.agent.id).toBe(id);
  expect(sdkCreated.agent.version).toBe(createSessionBody.agent.version);
  expect(sdkCreated.environment_id).toBe(environment.id);
  await expectSessionSettled(sdkSession!);
});

test("Quickstart query alone cannot claim a published Agent or submitted task", async ({ page }) => {
  // Cause/effect rule P2: from=quickstart + failed authoritative Session read
  // -> no integration completion or SDK claim. The query remains navigation
  // guidance only; no Agent publication or Session write occurs on this route.
  let reads = 0;
  await page.route(/\/v1\/(?:workspaces\/[^/]+\/)?sessions\/provenance-not-real(?:\?|$)/, (route) => {
    if (route.request().method() === "GET") reads += 1;
    return route.fulfill({ status: 404, json: { error: { type: "not_found", message: "No such Session" } } });
  });
  await page.goto("/w/default/sessions/provenance-not-real?from=quickstart");
  await expect.poll(() => reads).toBeGreaterThan(0);
  await expect(page.getByRole("button", { name: "Dismiss Quickstart guidance" })).toHaveCount(0);
  await expect(page.getByText("This Session uses the Agent revision shown below.", { exact: false })).toHaveCount(0);
});

test("controlled preset persists one typed Toolset without legacy permission config", async ({ page, request }) => {
  // Controlled-preset cause/effect table: C1=the preset is applied to a draft;
  // C2=no tools are selected; C3=the draft is saved and reloaded. E1=one typed
  // Agent ToolSet owns the approval policy; E2=controlled members are ask-only
  // with Bash enabled and unselected write/edit disabled, as owned by
  // apply_agent_permission_preset; E3=no legacy permission config is persisted;
  // E4=the preset remains editable after reload. R1 C1+C2+C3 -> E1+E2+E3+E4.
  const id = `perm-e2e-${Date.now()}`;
  await page.goto("/w/default/agents/new?view=design");
  await page.getByPlaceholder("coding-agent").fill(id);
  await openAgentConfiguration(page, "instructions");
  await page.getByLabel("System instructions", { exact: true }).fill("You gate your tools.");
  await openAgentConfiguration(page, "tools");

  await page.getByRole("button", { name: "Apply controlled modifications" }).click();

  const initialSave = page.waitForResponse((response) =>
    response.request().method() === "PUT"
      && isApiRequest(response.url(), `/v1/config/agents/${id}`));
  await saveAgentDraft(page);
  expect((await initialSave).ok()).toBe(true);
  await expect(page).toHaveURL(new RegExp(`/agents/${id}$`));

  const stored = await (await request.get(
    await workspaceApiPath(request, `/v1/config/agents/${id}`),
  )).json();
  expect(stored.plugin_config.permission).toBeUndefined();
  const agentToolsets = stored.tools.filter(
    (tool: { type?: string }) => tool.type === "agent_toolset_20260401",
  );
  expect(agentToolsets).toHaveLength(1);
  for (const name of ["bash", "write", "edit"]) {
    expect(agentToolsets[0].configs).toEqual(expect.arrayContaining([
      expect.objectContaining({
        name,
        enabled: name === "bash",
        permission_policy: { type: "always_ask" },
      }),
    ]));
  }

  // Reload keeps the pure preset projection editable without a second preset field.
  await page.reload();
  await openAgentConfiguration(page, "tools");
  await expect(page.getByRole("button", { name: "Apply controlled modifications" })).toBeVisible();
});

test("Agent editor persists and publishes a direct MCP binding plus MCP tool override", async ({ page, request }) => {
  const id = `mcp-agent-${Date.now()}`;
  const displayName = "Issue Tracker Agent";
  const model = `mcp-model-${Date.now()}`;
  await syntheticModels.configure(request, model);
  // Credential selection now follows the target-owned Managed Vault child;
  // an unscoped generic secret is not evidence of MCP eligibility.
  const createdVault = await request.post(await workspaceApiPath(request, "/v1/vaults"), { headers: MANAGED_HEADERS, data: { display_name: "Issue tracker credentials" } });
  expect(createdVault.ok()).toBe(true);
  const vault = await createdVault.json();
  const createdCredential = await request.post(await workspaceApiPath(request, `/v1/vaults/${vault.id}/credentials`), { headers: MANAGED_HEADERS, data: {
    display_name: "Issue tracker account", auth: { type: "static_bearer", mcp_server_url: "https://mcp.example.test/issues", token: `mcp-token-${Date.now()}` },
  } });
  expect(createdCredential.ok()).toBe(true);
  const credential = await createdCredential.json();
  const candidates = await request.get(await workspaceApiPath(request, "/v1/config/mcp-servers/credentials?url=https%3A%2F%2Fmcp.example.test%2Fissues"));
  expect(candidates.ok()).toBe(true);
  const mcpCredential = (await candidates.json()).data.find((c: { id: string }) => c.id === credential.id);
  expect(mcpCredential).toBeTruthy();

  await page.goto("/w/default/agents/new?view=design");
  await page.getByPlaceholder("coding-agent").fill(id);
  await page.getByLabel("Name", { exact: true }).fill(displayName);
  await openAgentConfiguration(page, "instructions");
  await page.getByLabel("System instructions", { exact: true }).fill("Use the issue tracker when the goal requires it.");
  await selectAgentModel(page, model);

  await openAgentConfiguration(page, "tools");
  // Collapsed advanced policies hide the controls; explicit expansion makes
  // presentation editable while the saved canonical MCP identity stays exact.
  await page.getByText("Advanced tool presentation and background policies", { exact: true }).click();
  await page.getByRole("button", { name: /override an MCP tool/ }).click();
  await page.getByLabel("Canonical tool id 1").fill("mcp__issues__create_issue");
  await page.getByLabel("Alias").fill("file_issue");
  await page.getByLabel("Description").last().fill("Create an issue with the verified acceptance criteria.");
  await page.getByLabel("Show this tool to the model on demand").check();
  await expect(page.getByText("Runtime-discovered MCP tool; resolved when the server connects.")).toBeVisible();

  await openAgentConfiguration(page, "integrations");
  await page.getByRole("button", { name: "MCP integration", exact: true }).click();
  const issuesIntegration = page.locator(".mcp-integration-card").first();
  await issuesIntegration.getByLabel("Server name", { exact: true }).fill("issues");
  await issuesIntegration.getByLabel("URL", { exact: true }).fill("https://mcp.example.test/issues");
  await issuesIntegration.getByLabel("Credential account", { exact: true }).selectOption(mcpCredential.id);
  await issuesIntegration.getByLabel("Prompts as skills", { exact: true }).check();
  await issuesIntegration.getByLabel("Default permission").selectOption("always_allow");
  await issuesIntegration.getByRole("button", { name: "Named tool override" }).click();
  await issuesIntegration.getByLabel("Named tool override").fill("create_issue");
  await issuesIntegration.getByLabel("Tool permission", { exact: true }).selectOption("always_ask");
  await page.getByRole("button", { name: "MCP integration", exact: true }).click();
  await page.getByLabel("Transport").last().selectOption("sandbox_stdio");
  await page.getByLabel("Server name").last().fill("browser");
  await page.getByLabel("Sandbox command").fill("playwright-mcp");
  await page.getByLabel("Arguments (one per line)").fill("--headless\n--isolated");
  await openAgentConfiguration(page, "orchestration");
  await expect(page.getByRole("heading", { name: "Auxiliary Agents" })).toBeVisible();
  await expect(page.getByLabel("Budget profile")).toHaveValue("conservative");
  await expect(page.getByRole("button", { name: "Save draft", exact: true })).toBeEnabled();

  const initialMcpSave = page.waitForResponse((response) =>
    response.request().method() === "PUT"
      && isApiRequest(response.url(), `/v1/config/agents/${id}`));
  await saveAgentDraft(page);
  const initialMcpResponse = await initialMcpSave;
  const initialMcpBody = await initialMcpResponse.text();
  expect(initialMcpResponse.ok(), initialMcpBody).toBe(true);
  await expect(page).toHaveURL(new RegExp(`/agents/${id}$`));

  const response = await request.get(await workspaceApiPath(request, `/v1/config/agents/${id}`));
  expect(response.ok()).toBe(true);
  const stored = await response.json();
  expect(stored.tools).not.toContain("mcp__issues__create_issue");
  expect(stored.tools).toEqual(expect.arrayContaining([
    {
      type: "mcp_toolset",
      mcp_server_name: "issues",
      configs: [{ name: "create_issue", enabled: true, permission_policy: { type: "always_ask" } }],
      default_config: { enabled: true, permission_policy: { type: "always_allow" } },
    },
    {
      type: "mcp_toolset",
      mcp_server_name: "browser",
      configs: [],
      default_config: { enabled: true, permission_policy: { type: "always_ask" } },
    },
  ]));
  expect(stored.mcp_servers).toEqual([
    {
      name: "issues",
      url: "https://mcp.example.test/issues",
      credential: { id: mcpCredential.source.id, revision: mcpCredential.source.revision },
      prompts_as_skills: true,
    },
    {
      type: "sandbox_stdio",
      name: "browser",
      command: "playwright-mcp",
      args: ["--headless", "--isolated"],
    },
  ]);
  expect(stored.tool_overrides).toEqual([
    {
      target: "mcp__issues__create_issue",
      alias: "file_issue",
      description: "Create an issue with the verified acceptance criteria.",
      exposure: "on_demand",
    },
  ]);

  await page.reload();
  await openAgentConfiguration(page, "source");
  const rawEditor = page.getByLabel("Agent JSON");
  await expect(rawEditor).toHaveValue(/mcp__issues__create_issue/);
  const rawConfig = JSON.parse(await rawEditor.inputValue());
  rawConfig.compaction = { window: 32000, keep_recent: 12 };
  await rawEditor.fill(JSON.stringify(rawConfig, null, 2));
  const rawSave = page.waitForResponse((response) =>
    response.request().method() === "PUT"
      && isApiRequest(response.url(), `/v1/config/agents/${id}`));
  await saveAgentDraft(page);
  expect((await rawSave).ok()).toBe(true);
  const lossless = await (await request.get(await workspaceApiPath(request, `/v1/config/agents/${id}`))).json();
  expect(lossless.compaction).toEqual({ window: 32000, keep_recent: 12 });

  await page.getByRole("button", { name: "Publish", exact: true }).click();
  const publication = page.waitForResponse((response) =>
    response.request().method() === "POST"
      && isApiRequest(response.url(), `/v1/config/agents/${id}/publish`));
  await page.getByRole("dialog").getByRole("button", { name: "Publish", exact: false }).click();
  expect((await publication).ok()).toBe(true);
  expect((await request.get(await workspaceApiPath(request, `/v1/config/agents/${id}`))).ok()).toBe(true);

  await page.goto("/w/default/mcp");
  await page.getByText("Existing Agent bindings", { exact: true }).click();
  // DT-MCP-OWNER: the same server URL/name may appear under different
  // credentials and Agents after another browser's scenario. Select this
  // Agent's existing inventory row; do not inspect an arbitrary first match
  // or delete another Agent to make a global locator unique.
  const issuesRow = page.getByRole("row", { name: /issues https:\/\/mcp\.example\.test\/issues/ })
    .filter({ has: page.locator(`a[href*="/agents/${id}?"]`) });
  await expect(issuesRow.getByText("https://mcp.example.test/issues", { exact: true })).toBeVisible();
  await expect(issuesRow.getByText("Allow without asking", { exact: true })).toBeVisible();
  await expect(issuesRow.getByText("Named overrides: 1", { exact: true })).toBeVisible();
  await expect(page.getByText("sandbox stdio · playwright-mcp").first()).toBeVisible();
  await expect(page.getByRole("link", { name: "Review the MCP and ToolSet guide" }))
    .toHaveAttribute("href", "https://awakenworks.com/docs/agents/protocols/mcp/");
  const agentLink = issuesRow.locator(`a[href*="/agents/${id}"]`);
  await expect(agentLink.getByText(displayName, { exact: true })).toBeVisible();
  await expect(agentLink.getByText(id, { exact: true })).toBeVisible();
  await agentLink.click();
  await expect(page).toHaveURL(new RegExp(`/agents/${id}\\?view=design&section=integrations$`));
  await expect(page.getByRole("heading", { name: "MCP integrations" })).toBeVisible();
  await page.setViewportSize({ width: 700, height: 900 });
  await expect(issuesIntegration.getByLabel("Default permission")).toBeVisible();
  expect(await page.evaluate(() => document.documentElement.scrollWidth <= window.innerWidth + 2)).toBe(true);
});

test("new session sends the official synchronous MCP override", async ({ page }) => {
  // Cause/effect rule: C1 a local Environment and one temporary URL MCP server
  // are selected -> E1 the canonical create body carries required
  // environment_id and agent_with_overrides; E2 no Prefer async track exists.
  let posted: Record<string, unknown> | undefined;
  let postedHeaders: Record<string, string> | undefined;
  await page.route(/\/v1(?:\/workspaces\/[^/]+)?\/config\/agents(?:\?|$)/, async (route) => {
    if (route.request().method() !== "GET") return route.continue();
    await route.fulfill({
      status: 200,
      contentType: "application/json",
      body: JSON.stringify({ data: [{ id: "prompt-skill-agent", published: true }] }),
    });
  });
  await page.route(/\/v1(?:\/workspaces\/[^/]+)?\/sessions(?:\?|$)/, async (route) => {
    if (route.request().method() !== "POST") return route.continue();
    posted = route.request().postDataJSON() as Record<string, unknown>;
    postedHeaders = route.request().headers();
    await route.fulfill({
      status: 200,
      contentType: "application/json",
      body: JSON.stringify({ id: "session-prompt-skill-e2e" }),
    });
  });
  await page.goto("/w/default/sessions");
  await page.getByRole("button", { name: /New session/ }).click();
  await page.getByRole("dialog").locator("select").first().selectOption({ index: 1 });
  await page.getByText("More options", { exact: true }).click();
  await page.getByRole("button", { name: /Add temporary server/ }).click();
  await page.getByPlaceholder("name").fill("docs");
  await page.getByPlaceholder("https://…").fill("https://docs.test/mcp");
  await page.getByRole("dialog").getByRole("button", { name: /Create/ }).click();
  await expect.poll(() => posted).toBeTruthy();
  expect(posted).toMatchObject({
    agent: {
      id: "prompt-skill-agent",
      type: "agent_with_overrides",
      mcp_servers: [{ type: "url", name: "docs", url: "https://docs.test/mcp" }],
    },
    environment_id: "env_default",
  });
  expect(posted).not.toHaveProperty("mcp_servers");
  expect(postedHeaders?.prefer).toBeUndefined();
});

test("Agent orchestration authors a typed auxiliary roster, pins a version, and persists its safety budget", async ({ page, request }) => {
  const stamp = Date.now();
  const model = `collaboration-model-${stamp}`;
  const auxiliary = `researcher-${stamp}`;
  const coordinator = `coordinator-${stamp}`;
  await syntheticModels.configure(request, model);
  expect((await request.put(await workspaceApiPath(request, `/v1/config/agents/${auxiliary}`), {
    data: {
      id: auxiliary,
      name: "Research specialist",
      model,
      system: "Research verified facts.",
      metadata: {
        "awaken.parent_agent_id": coordinator,
        "awaken.agent_role": "auxiliary",
      },
      tools: [],
      mcp_servers: [],
      skills: [],
      plugins: [],
      plugin_config: {},
      context_policy: { kind: "keep_all" },
      max_steps: 8,
    },
  })).ok()).toBe(true);
  const auxiliaryPublish = await request.post(await workspaceApiPath(request, `/v1/config/agents/${auxiliary}/publish`));
  expect(auxiliaryPublish.ok(), await auxiliaryPublish.text()).toBe(true);

  await page.goto("/w/default/agents/new?view=design");
  await page.getByPlaceholder("coding-agent").fill(coordinator);
  await openAgentConfiguration(page, "instructions");
  await page.getByLabel("System instructions", { exact: true }).fill("Coordinate specialists and synthesize their evidence.");
  await selectAgentModel(page, model);
  await openAgentConfiguration(page, "orchestration");
  await page.getByLabel("Add a published specialist").selectOption(auxiliary);
  await page.getByRole("button", { name: "Add", exact: true }).click();
  await expect(page.getByRole("list", { name: "Auxiliary Agent roster" })).toContainText(auxiliary);
  await expect(page.getByLabel("Budget profile")).toHaveValue("conservative");
  await page.getByLabel("Version policy").selectOption("pinned");
  await page.getByLabel("Published version 1").fill("1");
  await page.getByLabel("Budget profile").selectOption("balanced");
  await expect(page.getByLabel("Built-in auxiliary Agent")).toBeChecked();

  const saveResponse = page.waitForResponse((response) =>
    response.request().method() === "PUT" && isApiRequest(response.url(), `/v1/config/agents/${coordinator}`));
  await saveAgentDraft(page);
  expect((await saveResponse).ok()).toBe(true);
  const stored = await (await request.get(await workspaceApiPath(request, `/v1/config/agents/${coordinator}`))).json();
  expect(stored.multiagent).toEqual({
    type: "coordinator",
    agents: [
      { type: "agent", id: auxiliary, version: 1 },
      { type: "self" },
    ],
  });
  expect(stored.delegation_limits).toEqual({ max_depth: 3, max_parallel: 4, max_total: 16 });

  await page.goto("/w/default/agents?view=collaborations");
  await expect(page.getByRole("button", { name: "Collaborations" })).toHaveAttribute("aria-pressed", "true");
  const card = page.locator(".coordinator-card", { hasText: coordinator });
  await expect(card).toContainText(auxiliary);
  await expect(card).toContainText("pinned v1");
  await expect(card).toContainText("Built-in auxiliary");
  await card.getByRole("button", { name: "Edit roster" }).click();
  await expect(page).toHaveURL(new RegExp(`/agents/${coordinator}\\?view=design&section=orchestration$`));
  await expect(page.getByLabel("Version policy")).toHaveValue("pinned");
  await expect(page.getByLabel("Maximum total")).toHaveValue("16");
});

for (const recursiveEnabled of [true, false]) {
  test(`a specialist is created inside its primary Agent, published first, and reusable from the Agent list (recursive=${recursiveEnabled})`, async ({ page, request }) => {
    // DT-ATTACH: A1 explicit self target -> attach one specialist and preserve
    // self; A2 explicit null -> attach only the specialist, never enable self.
    // Both publish the child first, preserve the original return intent, save
    // exactly the selected roster, and retain the reusable Agent in its directory.
    // A3 saved target + repeated attach URL/reload -> same generation/roster,
    // no write/dirty marker/added notification; consume only the one-shot URL
    // key after clean Save, retaining stage/section/hash. The owner read proves
    // the saved effect; refresh is not another authoring command.
    // A4 pending attachment + human instruction edit -> keep the handoff until
    // Save and preserve both fields through the acknowledged write and reload.
    const stamp = Date.now();
    const model = `attached-model-${stamp}`;
    const primary = `primary-${stamp}`;
    const primaryName = `Primary coordinator ${stamp}`;
    const specialist = `${primary}--research`;
    await syntheticModels.configure(request, model);
    expect((await request.put(await workspaceApiPath(request, `/v1/config/agents/${primary}`), {
      data: {
        id: primary,
        name: primaryName,
        model,
        system: "Coordinate attached specialists.",
        tools: [],
        mcp_servers: [],
        skills: [],
        multiagent: recursiveEnabled ? { type: "coordinator", agents: [{ type: "self" }] } : null,
        delegation_limits: { max_depth: 2, max_parallel: 2, max_total: 8 },
        plugins: [],
        plugin_config: {},
        context_policy: { kind: "keep_all" },
        max_steps: 8,
      },
    })).ok()).toBe(true);

    await page.goto(`/w/default/agents/${primary}`);
    await openAgentConfiguration(page, "orchestration");
    if (recursiveEnabled) await expect(page.getByLabel("Built-in auxiliary Agent")).toBeChecked();
    else await expect(page.getByLabel("Built-in auxiliary Agent")).not.toBeChecked();
    await page.getByRole("link", { name: /New specialist/ }).click();
    await expect(page).toHaveURL(new RegExp(`/agents/new\\?parent=${primary}$`));
    await expect(page.getByText(`Specialist for ${primary}`, { exact: true })).toBeVisible();
    await expect(page.getByRole("button", { name: "Back to primary Agent", exact: true })).toBeVisible();
    // A5 parent context starts the child's core definition; only the returned
    // attachment selects the parent roster. No navigation workaround needed.
    await expect(page.locator(".context-drawer").filter({ visible: true })).toHaveCount(0);
    await page.getByPlaceholder("coding-agent").fill(specialist);
    await openAgentConfiguration(page, "instructions");
    await page.getByLabel("System instructions", { exact: true }).fill("Research sources for the primary Agent.");
    await selectAgentModel(page, model);
    await saveAgentDraft(page);
    await expect(page).toHaveURL(new RegExp(`/agents/${specialist}\\?parent=${primary}$`));
    await page.getByRole("button", { name: "Publish", exact: true }).click();
    const modal = page.getByRole("dialog");
    await expect(modal.getByRole("heading", { name: "Publish changes?" })).toBeVisible();
    await expect(modal.getByText("Execution plan", { exact: true })).toBeVisible();
    await modal.getByRole("button", { name: "Publish", exact: false }).click();
    await expect(page).toHaveURL(new RegExp(`/agents/${primary}\\?view=design&section=orchestration&attach=${specialist}$`));
    const handoffUrl = `${page.url()}&keep=operator-context#roster`;
    await expect(page.getByRole("list", { name: "Auxiliary Agent roster" })).toContainText(specialist);
    if (recursiveEnabled) await expect(page.getByLabel("Built-in auxiliary Agent")).toBeChecked();
    else await expect(page.getByLabel("Built-in auxiliary Agent")).not.toBeChecked();
    const reviewedInstructions = "Coordinate attached specialists. Never broaden their permissions.";
    await openAgentConfiguration(page, "instructions");
    await page.getByLabel("System instructions", { exact: true }).fill(reviewedInstructions);
    await openAgentConfiguration(page, "orchestration");
    await expect(page.getByText("unsaved", { exact: true })).toBeVisible();
    expect(new URL(page.url()).searchParams.get("attach")).toBe(specialist);
    await saveAgentDraft(page);
    const parentPath = await workspaceApiPath(request, `/v1/config/agents/${primary}`);
    await expect.poll(async () => (await (await request.get(parentPath)).json()).multiagent?.agents)
      .toEqual(recursiveEnabled ? [specialist, { type: "self" }] : [specialist]);
    await expect(page.getByText("unsaved", { exact: true })).toHaveCount(0);
    await expect(page).toHaveURL(new RegExp(`/agents/${primary}\\?view=design&section=orchestration$`));
    const savedParent = await (await request.get(parentPath)).json();
    expect(savedParent.system).toBe(reviewedInstructions);
    let refreshWrites = 0;
    page.on("request", (command) => {
      if (command.method() === "PUT" && new URL(command.url()).pathname.endsWith(`/config/agents/${primary}`)) refreshWrites += 1;
    });
    await page.reload();
    await expect(page.getByRole("list", { name: "Auxiliary Agent roster" })).toContainText(specialist);
    await expect(page.getByText("unsaved", { exact: true })).toHaveCount(0);
    await expect(page.getByText("Published specialist added to this Agent's draft. Review and publish the parent to activate it.", { exact: true })).toHaveCount(0);
    await page.goto(handoffUrl);
    await expect(page.getByRole("list", { name: "Auxiliary Agent roster" })).toContainText(specialist);
    await expect(page).toHaveURL(new RegExp(`/agents/${primary}\\?view=design&section=orchestration&keep=operator-context#roster$`));
    await expect(page.getByText("unsaved", { exact: true })).toHaveCount(0);
    await expect(page.getByText("Published specialist added to this Agent's draft. Review and publish the parent to activate it.", { exact: true })).toHaveCount(0);
    const refreshedParent = await (await request.get(parentPath)).json();
    expect(refreshedParent.generation).toBe(savedParent.generation);
    expect(refreshedParent.multiagent).toEqual(savedParent.multiagent);
    expect(refreshedParent.system).toBe(reviewedInstructions);
    expect(refreshWrites).toBe(0);

    const attached = await (await request.get(await workspaceApiPath(request, `/v1/config/agents/${specialist}`))).json();
    expect(attached.metadata ?? {}).not.toHaveProperty("awaken.parent_agent_id");
    expect(attached.metadata ?? {}).not.toHaveProperty("awaken.agent_role");
    await page.goto("/w/default/agents");
    const agentFilter = page.getByPlaceholder("Filter agents…");
    await agentFilter.fill(primaryName);
    await expect(page.getByRole("table").getByText(primaryName, { exact: true })).toBeVisible();
    // A6 a human name must not hide the same Agent from stable-ID search.
    // Keep the human label primary and show the stable id without a disclosure.
    await agentFilter.fill(specialist);
    const specialistRow = page.getByRole("table").getByRole("row").filter({ has: page.getByText("Specialist", { exact: true }) });
    await expect(specialistRow).toBeVisible();
    await expect(specialistRow.getByText(specialist, { exact: true })).toBeVisible();
    await page.getByRole("button", { name: "Collaborations" }).click();
    await expect(page.locator(".coordinator-card", { hasText: primary })).toContainText(specialist);
  });
}

test("enabling a behavior renders a schema-driven form (not raw JSON)", async ({ page }) => {
  await page.goto("/w/default/agents/new?view=design");
  await openAgentConfiguration(page, "model");
  // Toggle the Auto-compaction behavior on → its config_schema renders as a form.
  await page.locator(".behavior-card", { hasText: "Auto-compaction" }).getByRole("switch").check();
  // The schema-driven form exposes compact's fields (e.g. keep_last).
  await expect(page.getByText("keep_last")).toBeVisible();
});

test("State Machine editor exposes scope, pre-execution gate, lifecycle events and request context", async ({ page }) => {
  await page.goto("/w/default/agents/new?view=design");
  await openAgentConfiguration(page, "orchestration");
  const card = page.locator(".behavior-card", { hasText: "Agent behavior state machine" });
  await card.getByRole("switch").check();

  await card.getByRole("button", { name: /Read before write/ }).click();
  await expect(card.getByText("1 · Instance, lifetime & concurrency")).toBeVisible();
  await expect(card.getByText("2 · Trigger, guard & effect")).toBeVisible();
  await expect(card.getByText(/same rendered \{file_path\} run serially/)).toBeVisible();
  await expect(card.getByRole("group").filter({ hasText: /tool:read/ })).toBeVisible();
  await expect(card.getByLabel("Scope")).toHaveValue("thread");
  await expect(card.getByLabel("Instance key")).toHaveValue("{file_path}");
  await card.getByLabel("Scope").selectOption("run");
  await card.getByLabel("Instance key").fill("{resource_id}");
  await expect(card.getByText(/same rendered \{resource_id\} run serially/)).toBeVisible();
  await card.getByLabel("Scope").selectOption("thread");
  await card.getByLabel("Instance key").fill("{file_path}");
  await expect(card.getByLabel("Before run action").last()).toHaveValue("deny");

  await card.getByRole("button", { name: /Todo reminder/ }).click();
  await card.getByRole("button", { name: /Expand transitions/ }).click();
  await expect(card.locator('input[value="step.before_inference"]')).toBeVisible();
  await expect(card.getByLabel("Reminder target").last()).toBeDisabled();
  await expect(card.getByPlaceholder("cooldown steps").last()).toHaveValue("5");
});

for (const [routePath, endpoint, title] of [
  ["dashboard", "/v1/runs/summary", "Run dashboard"],
  ["audit-log", "/v1/audit-log", "Audit log"],
  ["datasets", "/v1/eval/datasets", "Evaluation datasets"],
  ["eval-runs", "/v1/eval/runs", "Evaluation runs"],
] as const) for (const initialStatus of [200, 404, 403, 503]) {
  test(`gated ${routePath} preserves original response and read recovery (${initialStatus})`, async ({ page }, info) => {
    // Cause/effect DT-GATED-CONTENT (same four existing route owners): G1 live
    // -> original data behind the shared disclosure; G2 absent -> capability
    // fallback, no data; G3 refused/unavailable -> original read error, no
    // stale result; G4 explicit retry -> same GET and original response. The
    // fixture controls this endpoint only; zero domain writes in every rule.
    let status = initialStatus;
    let reads = 0;
    const writes: string[] = [];
    await page.route("**/v1/**", route => {
      if (logicalApiPath(route.request().url()) !== endpoint) return route.fallback();
      reads++;
      return route.fulfill(status === 200
        ? { json: { data: [{ id: "original-row", result: "Verified original response" }] } }
        : { status, json: { error: { type: status === 403 ? "permission_denied" : "unavailable", message: "Controlled original read refusal" } } });
    });
    page.on("request", request => { if (logicalApiPath(request.url()).startsWith("/v1/") && !["GET", "HEAD"].includes(request.method())) writes.push(request.url()); });
    await page.goto(`/w/default/${routePath}`);
    await expect(page.getByRole("heading", { level: 1, name: title, exact: true })).toHaveCount(1);
    if (status === 404) {
      await expect(page.getByText(/^This optional capability is not available in this deployment\./u)).toBeVisible();
      await expect(page.getByRole("button", { name: "JSON", exact: true })).toHaveCount(0);
    } else {
      if (status !== 200) {
        await expect(page.getByRole("button", { name: "JSON", exact: true })).toHaveCount(0);
        const retry = page.getByRole("button", { name: "Retry read", exact: true });
        await expect(retry).toBeVisible();
        const before = reads;
        status = 200;
        await retry.click();
        await expect.poll(() => reads).toBeGreaterThan(before);
      }
      const disclosure = page.getByRole("button", { name: "JSON", exact: true });
      await expect(disclosure).toHaveAttribute("aria-expanded", "false");
      await disclosure.click();
      await expect(page.locator(".ui-json-inspector__body")).toContainText("Verified original response");
    }
    expect(writes).toEqual([]);
    if (initialStatus === 200) await page.screenshot({ path: info.outputPath(`${routePath}-original-response.png`), fullPage: true });
  });
}

test("gated Observe page is truth-driven: probes the endpoint and shows the gate", async ({ page }) => {
  await page.goto("/w/default/audit-log");
  // /v1/audit-log is genuinely unmounted → 404 → the placeholder, not a fake flag.
  await expect(page.getByText(/optional capability is not available in this deployment|当前部署未开放这项可选能力/)).toBeVisible();
});

test("gated page title and safe destination follow locale without another capability request", async ({ page }) => {
  // Cause/effect rules: absent audit capability + EN -> one shell title, one
  // 404 probe and an Access fallback; same mounted page + AR/JA -> native title/action and RTL
  // direction as appropriate, without a second probe or domain write; action
  // -> the original Access route, never a fabricated audit or permission grant.
  let auditReads = 0;
  const writes: string[] = [];
  page.on("request", (request) => {
    const path = new URL(request.url()).pathname;
    if (path === "/v1/audit-log" && request.method() === "GET") auditReads += 1;
    if (path.startsWith("/v1/") && !["GET", "HEAD"].includes(request.method())) writes.push(path);
  });
  await page.goto("/w/default/audit-log");
  await expect(page.getByRole("heading", { name: "Audit log" })).toHaveCount(1);
  await expect(page.getByRole("heading", { name: "Audit log" })).toBeVisible();
  await expect(page.getByRole("button", { name: "Open Access" })).toBeVisible();
  const initialReads = auditReads;
  await openConsolePreferences(page);
  await page.getByRole("combobox", { name: "Language" }).selectOption("ar");
  await expect(page.getByRole("heading", { name: "سجل التدقيق" })).toBeVisible();
  await expect(page.getByRole("button", { name: "فتح إدارة الوصول" })).toBeVisible();
  await expect(page.locator("html")).toHaveAttribute("dir", "rtl");
  await page.getByRole("combobox", { name: "اللغة" }).selectOption("ja");
  await expect(page.getByRole("heading", { name: "監査ログ" })).toBeVisible();
  await page.getByRole("button", { name: "アクセス管理を開く" }).click();
  await expect(page).toHaveURL(/\/w\/default\/access$/);
  await expect(page.getByRole("heading", { level: 1, name: "アクセス" })).toHaveCount(1);
  expect(auditReads).toBe(initialReads);
  expect(writes).toEqual([]);
});

// R1 failed read -> shared danger notice with a reachable product-owned retry;
// R2 successful retry -> notice disappears without writing a domain command;
// R3 narrow viewport -> both copy and action stay inside the page. Background
// read failures remain non-interrupting; urgency is a product decision.
test("shared notice retries the same Workspace read on mobile", async ({ page }) => {
  let unavailable = true;
  let reads = 0;
  await page.route(/\/v1(?:\/workspaces\/[^/]+)?\/sessions(?:\?|$)/, async (route) => {
    reads += 1;
    if (unavailable) return route.fulfill({ status: 503, json: { error: { type: "unavailable", message: "Session list unavailable" } } });
    await route.continue();
  });
  await page.setViewportSize({ width: 390, height: 844 });
  await page.goto("/w/default/overview");
  const notice = page.locator('.workspace-overview .api-problem-notice[data-tone="danger"]');
  await expect(notice).toBeVisible();
  await expect(notice).not.toHaveAttribute("role", "alert");
  await expect(notice.getByRole("button", { name: "Try again" })).toBeVisible();
  expect(await page.evaluate(() => document.documentElement.scrollWidth <= innerWidth + 2)).toBe(true);
  const before = reads;
  unavailable = false;
  await notice.getByRole("button", { name: "Try again" }).click();
  await expect(notice).toHaveCount(0);
  expect(reads).toBeGreaterThan(before);
});

test("session detail toggles Chat ⇄ Trace (the log read as spans)", async ({ page, request }) => {
  const stamp = Date.now();
  const model = `trace-model-${stamp}`;
  const agent = `trace-agent-${stamp}`;
  await syntheticModels.configure(request, model);
  expect((await request.put(await workspaceApiPath(request, `/v1/config/agents/${agent}`), {
    data: {
      id: agent,
      model: { id: model },
      system: "Trace test",
      tools: [],
      plugins: [],
      plugin_config: {},
      context_policy: { kind: "keep_all" },
      max_steps: 8,
    },
  })).ok()).toBe(true);
  expect((await request.post(await workspaceApiPath(request, `/v1/config/agents/${agent}/publish`))).ok()).toBe(true);
  const res = await request.post(await workspaceApiPath(request, "/v1/sessions"), {
    headers: MANAGED_HEADERS,
    data: { agent, environment_id: "env_default", title: "trace-e2e" },
  });
  expect(res.ok()).toBe(true);
  const sid = (await res.json()).id as string;
  await page.goto(`/w/default/sessions/${sid}`);
  // Worker scheduling is asynchronous; this story owns Chat/Trace navigation,
  // while SessionLog admission alone owns whether Stop is currently offered.
  await page.locator(".session-more-actions > summary").click();
  await expect(page.getByRole("button", { name: /Archive/ })).toBeVisible();
  await page.locator(".session-more-actions > summary").click();
  const views = page.getByRole("navigation", { name: "Session views" });
  await expect(views.getByRole("link")).toHaveCount(3);
  await views.getByRole("link", { name: "Trace", exact: true }).click();
  await expect(page.getByText(/No spans yet|暂无 span/)).toBeVisible();
  await expect(page.getByText("No child runs in this Session")).toBeVisible();
  await expect(page.locator(".primary-thread-row")).toContainText(agent);
  // N1 old saved URLs resolve through the same URL projection and renderer;
  // N2 Back/Forward/reload keep that selection, never a second child page.
  await page.goto(`/w/default/sessions/${sid}?view=trace`);
  await expect(views.getByRole("link", { name: "Trace", exact: true })).toHaveAttribute("aria-current", "page");
  await views.getByRole("link", { name: "Artifacts", exact: true }).click();
  await page.goBack();
  await expect(views.getByRole("link", { name: "Trace", exact: true })).toHaveAttribute("aria-current", "page");
  await page.reload();
  await expect(page.locator(".primary-thread-row")).toContainText(agent);
});

test("Session end action interrupts committed pending tools through the shared event projection", async ({ page }) => {
  // Cause/effect graph: C1 the authoritative Event log ends in
  // requires_action; C2 the Session summary says idle; C3 the operator ends
  // the pending run; C4 the POST returns and the same log projects interrupt/end_turn.
  // Effects: E1 UI shows pending=1/send=no despite summary idle; E2 end action
  // sends one user.interrupt with a stable key; E3 pending becomes 0/send=yes.
  // | Rule | Event truth | Action/result | Effects |
  // | U1 | requires_action | none | E1 |
  // | U2 | U1 | interrupt accepted + terminal projection | E2+E3 |
  const sessionId = "session-pending-recovery-ui";
  const toolName = "bash_" + "long_tool_name_".repeat(12);
  const pending = await installPendingToolSession(page, { sessionId, toolName, input: { command: "git status" } });

  await page.goto(`/w/default/sessions/${sessionId}`);
  await expect(page.getByLabel("Execution status", { exact: true })).toContainText("Needs your response");
  await page.getByRole("link", { name: "Trace", exact: true }).click();
  await expect(page).toHaveURL(new RegExp(`/sessions/${sessionId}\\?view=activity$`, "u"));
  await page.locator(".trace-tool-summary summary").click();
  await expect(page.locator(".trace-tool-summary")).toContainText("bash");
  await expect(page.locator(".trace-kpi-strip")).toContainText("1 pending");
  await expect(page.locator(".trace-tool-table tbody tr").first().locator("td").nth(3)).toHaveText("1");
  await page.getByRole("link", { name: "Link to event tool_1" }).click();
  await expect(page).toHaveURL(new RegExp(`view=activity&event=tool_1$`, "u"));
  await expect(page.locator("#event-tool_1")).toHaveClass(/trace-event-selected/u);
  await expect(page.getByRole("dialog", { name: "Event details" })).toContainText(toolName);
  await page.getByRole("dialog").getByRole("button", { name: "Close", exact: true }).click();
  // U4 actual browser layout: long tool title x desktop/narrow viewport x
  // normal/200% text size. The type badge must remain visible outside the
  // aria-hidden rail, with no horizontal page overflow or rail overlap.
  // The mobile column must constrain its content width before shared controls
  // wrap; align-items:flex-start otherwise lets intrinsic widths escape it.
  const traceText = page.locator(".trace, .trace *");
  const originalFonts = await traceText.evaluateAll((nodes) => nodes.map((node) => ({
    inline: (node as HTMLElement).style.fontSize,
    pixels: Number.parseFloat(getComputedStyle(node).fontSize),
  })));
  for (const width of [1280, 390]) {
    await page.setViewportSize({ width, height: 844 });
    for (const scale of [1, 2]) {
      await page.evaluate((scale) => { document.documentElement.style.fontSize = `${16 * scale}px`; }, scale);
      // Include px-sized text as well as rem-sized text: root font size alone
      // cannot exercise a true 200% text condition for every existing UI label.
      await traceText.evaluateAll((nodes, { fonts, scale }) => nodes.forEach((node, index) => {
        (node as HTMLElement).style.fontSize = `${fonts[index].pixels * scale}px`;
      }), { fonts: originalFonts, scale });
      const badge = page.locator("#event-tool_1 .ui-event-list__metadata");
      await expect(badge).toBeVisible();
      await expect(badge).toContainText("Tool call");
      await expect(page.locator("#event-tool_1 .ui-event-list__marker")).toBeEmpty();
      const box = await badge.boundingBox();
      expect(box).not.toBeNull();
      expect(box!.x).toBeGreaterThanOrEqual(0);
      expect(box!.x + box!.width).toBeLessThanOrEqual(width + 2);
      expect(await badge.evaluate((node) => node.closest('[aria-hidden="true"]') === null)).toBe(true);
      expect(await page.evaluate(() => document.documentElement.scrollWidth <= window.innerWidth + 2)).toBe(true);
    }
  }
  await page.locator("#event-tool_1").screenshot({ path: test.info().outputPath("trace-narrow-large-text.png") });
  await traceText.evaluateAll((nodes, fonts) => nodes.forEach((node, index) => {
    (node as HTMLElement).style.fontSize = fonts[index].inline;
  }), originalFonts);
  await page.evaluate(() => { document.documentElement.style.fontSize = ""; });
  await page.setViewportSize({ width: 390, height: 844 });
  expect(await page.evaluate(() => document.documentElement.scrollWidth <= window.innerWidth + 2)).toBe(true);
  await page.getByRole("button", { name: "End pending run", exact: true }).click();
  const endDialog = page.getByRole("alertdialog");
  await expect(endDialog).toContainText("without approving them");
  await endDialog.getByRole("button", { name: "End pending run", exact: true }).click();
  await expect.poll(pending.postedBody).toEqual({ events: [{ type: "user.interrupt" }] });
  await expect.poll(pending.idempotencyKey).toMatch(/^session-events-/u);
  // U3 accepted control request is not proof of settlement. Human copy leads;
  // exact receipt is retained behind explicit disclosure; the existing runtime
  // projection below independently owns whether the Session can accept work.
  await expect(page.getByText("Stop request received. Follow the execution status below.", { exact: true })).toBeVisible();
  const receipt = page.locator("details").filter({ has: page.getByText("Command receipt", { exact: true }) });
  await expect(receipt).not.toHaveAttribute("open");
  await page.screenshot({ path: test.info().outputPath("session-control-receipt.png") });
  await receipt.locator("summary").click();
  await expect(receipt).toContainText("user.interrupt · evt_interrupt");
  await expect(page.getByLabel("Execution status", { exact: true })).toContainText("Ready for your next message");
  await expect(page.getByRole("button", { name: "End pending run", exact: true })).toHaveCount(0);
});

test("Session refreshes a settling aggregate before leaving a stale Stop control on screen", async ({ page }) => {
  // Causes: S1 committed pending tool + aggregate rescheduling; S2 interrupt
  // accepted and Event log projects end_turn; S3 aggregate remains active for
  // one read before it becomes idle. Effects: E1 preserve the conservative
  // End control until aggregate truth catches up; E2 active 2s summary refresh
  // removes it and shows idle within the bounded UX window. No Event-only
  // optimistic idle and no second command authority are introduced.
  // | Rule | Event | Aggregate | UI |
  // |---|---|---|---|
  // | SR1 | pending | rescheduling | End pending run |
  // | SR2 | end_turn | rescheduling | still conservative |
  // | SR3 | end_turn | idle | idle, no destructive run action |
  const sessionId = "session-aggregate-settlement-ui";
  const pending = await installPendingToolSession(page, {
    sessionId,
    toolName: "write",
    input: { file_path: "/mnt/session/outputs/review.md", content: "Review first." },
    initialAggregateStatus: "rescheduling",
    settleAfterInterruptReads: 1,
  });
  await page.goto(`/w/default/sessions/${sessionId}`);
  await openSessionDetails(page, "Configuration");
  await expect(page.getByText("Status rescheduling", { exact: true })).toBeVisible();
  await page.getByRole("button", { name: "End pending run", exact: true }).click();
  await page.getByRole("alertdialog").getByRole("button", { name: "End pending run", exact: true }).click();
  await expect.poll(pending.statusReadsAfterInterrupt, { timeout: 10_000 }).toBeGreaterThanOrEqual(2);
  await expect(page.getByLabel("Execution status", { exact: true })).toContainText("Ready for your next message");
  await openSessionDetails(page, "Configuration");
  await expect(page.getByText("Status idle", { exact: true })).toBeVisible({ timeout: 10_000 });
  await expect(page.getByRole("button", { name: /Stop run|End pending run|Recover run/u })).toHaveCount(0);
});

test("pending file approval shows complete readable content before a decision", async ({ page }) => {
  // Cause/effect table: P1 committed native write with path + long text and
  // requires_action -> exact readable preview, bounded scroll, raw JSON on
  // demand, original Allow/Deny; P2 narrow viewport -> no page overflow;
  // P3 review/disclosure without decision -> zero command POST. The one
  // session-event fixture also owns the recovery test above.
  const sessionId = "session-pending-file-review-ui";
  const path = "/mnt/session/outputs/review.md";
  const body = ["# Reviewed artifact", ...Array.from({ length: 32 }, (_, index) =>
    `Evidence ${index + 1}: inspect before approval.`), "<img src=x onerror=alert(1)>"].join("\n");
  const input = { file_path: path, content: body };
  const pending = await installPendingToolSession(page, { sessionId, toolName: "write", input });

  await page.goto(`/w/default/sessions/${sessionId}`);
  const card = page.getByRole("region", { name: "Tool write", exact: true });
  // The same controlled fixture supplies expected strings; this shared
  // helper proves captured proposal text, not historical response authority.
  const review = await pendingFileReview(card, { input }, path, expect);
  const preview = review.getByLabel("File content", { exact: true });
  await expect(card.locator("img")).toHaveCount(0);
  await expect(card.getByRole("button", { name: "Allow", exact: true })).toBeVisible();
  await expect(card.getByRole("button", { name: "Deny", exact: true })).toBeVisible();
  const decisionPath = card.locator("fieldset .pending-file-review__path");
  await expect(decisionPath).toHaveText(path);
  await expect(decisionPath).toBeInViewport();
  for (const width of [1280, 390]) {
    await page.setViewportSize({ width, height: 900 });
    expect(await page.evaluate(() => document.documentElement.scrollWidth <= innerWidth + 2)).toBe(true);
  }
  expect(await preview.evaluate((element) => element.scrollHeight > element.clientHeight)).toBe(true);
  await page.setViewportSize({ width: 1280, height: 900 });
  await card.scrollIntoViewIfNeeded();
  await card.screenshot({ path: test.info().outputPath("pending-file-review.png") });
  await page.screenshot({ path: test.info().outputPath("pending-file-page.png"), fullPage: true });
  await review.locator(":scope > details > summary").click();
  const captured = review.getByLabel("Tool input", { exact: true });
  await expect(captured).toBeVisible();
  await expect(captured).toContainText(path);
  await expect(captured).toContainText(JSON.stringify(body));
  expect(pending.postedBody()).toBeUndefined();
});

test("Session Child runs exposes a delegated thread, its projected events, and a scoped stop action", async ({ page }) => {
  const sessionId = "session-child-runs-ui";
  const childId = "run_child_1";
  let childStatus = "running";
  await page.route(new RegExp(`/v1(?:/workspaces/[^/]+)?/sessions/${sessionId}(?:/|\\?|$)`), async (route) => {
    const request = route.request();
    const url = new URL(request.url());
    const path = url.pathname;
    if (path.endsWith(`/threads/${childId}/archive`) && request.method() === "POST") {
      childStatus = "terminated";
      await route.fulfill({
        status: 200,
        contentType: "application/json",
        body: JSON.stringify({
          id: childId,
          type: "session_thread",
          session_id: sessionId,
          parent_thread_id: `${sessionId}:primary`,
          agent: { id: "research-agent", type: "agent", version: 3, model: { id: "synthetic" }, name: "Research Agent", tools: [], mcp_servers: [], skills: [] },
          created_at: "2026-08-03T00:00:00Z",
          updated_at: "2026-08-03T00:01:00Z",
          archived_at: "2026-08-03T00:01:00Z",
          status: childStatus,
          stats: { duration_seconds: 12.5 },
          usage: { input_tokens: 21, output_tokens: 13 },
        }),
      });
      return;
    }
    if (path.endsWith(`/threads/${childId}/events`)) {
      await route.fulfill({
        status: 200,
        contentType: "application/json",
        body: JSON.stringify({
          data: [
            { id: "evt_child_1", type: "session.thread_status_running", session_thread_id: childId },
            { id: "evt_child_2", type: "agent.message", content: [{ type: "text", text: "Verified three primary sources." }] },
          ],
          has_more: false,
          next_page: null,
        }),
      });
      return;
    }
    if (path.endsWith("/threads")) {
      await route.fulfill({
        status: 200,
        contentType: "application/json",
        body: JSON.stringify({
          data: [
            {
              id: `${sessionId}:primary`,
              type: "session_thread",
              session_id: sessionId,
              parent_thread_id: null,
              agent: { id: "lead-agent", type: "agent", version: 2, model: { id: "synthetic" }, name: "Lead Agent", tools: [], mcp_servers: [], skills: [] },
              created_at: "2026-08-03T00:00:00Z",
              updated_at: "2026-08-03T00:01:00Z",
              archived_at: null,
              status: "running",
              stats: null,
              usage: null,
            },
            {
              id: childId,
              type: "session_thread",
              session_id: sessionId,
              parent_thread_id: `${sessionId}:primary`,
              agent: { id: "research-agent", type: "agent", version: 3, model: { id: "synthetic" }, name: "Research Agent", tools: [], mcp_servers: [], skills: [] },
              created_at: "2026-08-03T00:00:00Z",
              updated_at: "2026-08-03T00:01:00Z",
              archived_at: childStatus === "terminated" ? "2026-08-03T00:01:00Z" : null,
              status: childStatus,
              stats: { duration_seconds: 12.5 },
              usage: { input_tokens: 21, output_tokens: 13 },
            },
          ],
          has_more: false,
          next_page: null,
        }),
      });
      return;
    }
    if (path.endsWith("/events")) {
      await route.fulfill({ status: 200, contentType: "application/json", body: JSON.stringify({ data: [], has_more: false, next_page: null }) });
      return;
    }
    if (path.endsWith(sessionId)) {
      await route.fulfill({
        status: 200,
        contentType: "application/json",
        body: JSON.stringify({
          id: sessionId,
          type: "session",
          agent: { id: "lead-agent", type: "agent", version: 2, model: { id: "synthetic" }, name: "Lead Agent", tools: [], mcp_servers: [], skills: [], multiagent: { type: "coordinator", agents: ["research-agent"] } },
          created_at: "2026-08-03T00:00:00Z",
          updated_at: "2026-08-03T00:01:00Z",
          archived_at: null,
          title: "Delegation proof",
          metadata: {},
          resources: [],
          outcome_evaluations: [],
          status: "running",
        }),
      });
      return;
    }
    await route.continue();
  });

  await page.goto(`/w/default/sessions/${sessionId}`);
  await page.getByRole("link", { name: "Trace", exact: true }).click();
  await page.getByRole("navigation", { name: "Execution threads" }).getByRole("link", { name: /Research Agent/ }).click();
  const child = page.locator(".thread-node-child", { hasText: "Research Agent" });
  await expect(child).toContainText("21 in · 13 out");
  await expect(child).toContainText("12.5s");
  await expect(child).toContainText("Verified three primary sources.");
  await child.getByRole("button", { name: "Stop", exact: true }).click();
  await page.getByRole("button", { name: "Stop child run", exact: true }).click();
  await expect(child.getByText("Stopped", { exact: true })).toBeVisible();
  await expect(child.getByRole("button", { name: "Stop", exact: true })).toHaveCount(0);
});

test("Session Integrations shows only the durable active MCP projection", async ({ page }) => {
  const sessionId = "session-active-mcp";
  await page.route(new RegExp(`/v1(?:/workspaces/[^/]+)?/sessions/${sessionId}(?:\\?|$)`), async (route) => {
    if (route.request().method() !== "GET") return route.continue();
    await route.fulfill({
      status: 200,
      contentType: "application/json",
      body: JSON.stringify({
        id: sessionId,
        type: "session",
        agent: {
          id: "mcp-agent",
          type: "agent",
          name: "Documentation research",
          version: 7,
          tools: [],
          skills: [],
          mcp_servers: [{
            name: "docs",
            url: "https://mcp.example.test/docs",
            prompts_as_skills: true,
          }],
        },
        created_at: "2026-07-31T00:00:00Z",
        updated_at: "2026-07-31T00:00:00Z",
        metadata: {},
        resources: [],
        outcome_evaluations: [],
        status: "idle",
      }),
    });
  });

  await page.goto(`/w/default/sessions/${sessionId}`);
  // The reported configuration names the Agent revision frozen for this Session.
  const effective = await openSessionDetails(page, "Configuration");
  await expect(effective).toContainText("Documentation research");
  await expect(effective).toContainText("revision 7");
  await expect(effective).toContainText("Frozen for this Session");
  await expect(page.getByRole("navigation", { name: "Open current Agent configuration" })
    .getByRole("link", { name: "Skills & MCP · 1" }))
    .toHaveAttribute("href", "/w/default/agents/mcp-agent?view=design&section=integrations&from=session%3Asession-active-mcp");
  const integrations = await openSessionDetails(page, "Integrations");
  // Integrations reports the selected configuration; connection results belong to Activity.
  await expect(integrations.getByRole("heading", { name: "MCP configuration for this Session" })).toBeVisible();
  await expect(integrations.getByText("https://mcp.example.test/docs")).toBeVisible();
  await expect(integrations.getByText("remote Skills")).toBeVisible();
  await expect(integrations.getByText("configured", { exact: true }).last()).toBeVisible();
  await expect(page.getByRole("link", { name: "Open current MCP configuration" }))
    .toHaveAttribute("href", "/w/default/agents/mcp-agent?view=design&section=integrations");
});

test("Session presents the defined outcome, budget, and usage without opening raw events", async ({ page }) => {
  const sessionId = "session-outcome-evidence";
  await page.route(new RegExp(`/v1(?:/workspaces/[^/]+)?/sessions/${sessionId}(?:\\?|$)`), async (route) => {
    if (route.request().method() !== "GET") return route.continue();
    await route.fulfill({
      status: 200,
      contentType: "application/json",
      body: JSON.stringify({
        id: sessionId,
        type: "session",
        agent: { id: "review-agent", type: "agent", name: "API reviewer", version: 4, tools: [], skills: [], mcp_servers: [] },
        budget: { type: "limit", max_list_cost: { amount: "2500", currency: "USD" } },
        usage: { input_tokens: 1234, output_tokens: 321, list_cost: { amount: "87", currency: "USD" } },
        outcome_evaluations: [{
          type: "outcome_evaluation",
          outcome_id: "outc_compatibility",
          description: "Identify every breaking API change",
          result: "satisfied",
          explanation: "Both removed response fields are reported with client impact.",
          iteration: 1,
          completed_at: "2026-08-29T00:01:00Z",
        }],
        created_at: "2026-08-29T00:00:00Z",
        updated_at: "2026-08-29T00:01:00Z",
        environment_id: "env_default",
        metadata: {},
        resources: [],
        status: "idle",
        stats: {},
        title: "Compatibility review",
        vault_ids: [],
      }),
    });
  });

  await page.goto(`/w/default/sessions/${sessionId}`);
  await openSessionDetails(page, "Usage");
  const evidence = page.getByRole("heading", { name: "Outcome & usage" }).locator("..");
  await expect(evidence).toContainText("Cost limit USD 25.00");
  await expect(evidence).toContainText("Tracked cost USD 0.87");
  await expect(evidence).toContainText("Tokens 1234 in · 321 out");
  await expect(evidence).toContainText("Identify every breaking API change");
  await expect(evidence).toContainText("satisfied");
  await expect(evidence).toContainText("Both removed response fields are reported with client impact.");
});

test("Deployments keeps successful and failed run history visible after the transient action", async ({ page }) => {
  await page.route(/\/v1(?:\/workspaces\/[^/]+)?\/deployments(?:\?|$)/, (route) => route.fulfill({
    status: 200,
    contentType: "application/json",
    body: JSON.stringify({
      data: [{
        id: "dep_maintenance",
        type: "deployment",
        name: "Repository maintenance",
        agent: { id: "agent_maintenance", type: "agent", version: 3 },
        environment_id: "env_default",
        schedule: { type: "cron", expression: "0 20 * * 5", timezone: "UTC", upcoming_runs_at: [] },
        paused_reason: null,
        archived_at: null,
        created_at: "2026-08-29T00:00:00Z",
      }],
      next_page: null,
    }),
  }));
  await page.route(/\/v1(?:\/workspaces\/[^/]+)?\/deployment_runs(?:\?|$)/, (route) => route.fulfill({
    status: 200,
    contentType: "application/json",
    body: JSON.stringify({
      data: [
        {
          id: "deprun_success",
          deployment_id: "dep_maintenance",
          session_id: "session_maintenance",
          error: null,
          trigger_context: { type: "schedule" },
          created_at: "2026-08-29T01:00:00Z",
        },
        {
          id: "deprun_failed",
          deployment_id: "dep_maintenance",
          session_id: null,
          error: { type: "environment_not_found", message: "Environment no longer exists." },
          trigger_context: { type: "manual" },
          created_at: "2026-08-29T00:00:00Z",
        },
      ],
      next_page: null,
    }),
  }));

  await page.goto("/w/default/deployments");
  await expect(page.getByRole("heading", { name: "Recent deployment runs" })).toBeVisible();
  const successful = page.locator("tr", { hasText: "deprun_success" });
  await expect(successful).toContainText("Repository maintenance");
  await expect(successful).toContainText("scheduled");
  await expect(successful.getByRole("link", { name: "Open Session" }))
    .toHaveAttribute("href", "/w/default/sessions/session_maintenance");
  const failed = page.locator("tr", { hasText: "deprun_failed" });
  await expect(failed).toContainText("manual");
  await expect(failed).toContainText("failed");
  await expect(failed).toContainText("Environment no longer exists.");
  await page.setViewportSize({ width: 390, height: 844 });
  await expect(successful).toBeVisible();
  await expect(failed).toBeVisible();
  expect(await page.evaluate(() => document.documentElement.scrollWidth <= window.innerWidth)).toBe(true);
});

test("Agent composer sends the first message after confirming a rescheduling Session has empty history", async ({ page }) => {
  // C1 fresh Session reports rescheduling; C2 authoritative history is pending
  // or empty; C3 the user submits multiline text; C4 the POST remains pending.
  // R1 C1+pending C2 => input stays unavailable, zero POSTs.
  // R2 C1+empty C2+C3 => one Event POST with an Idempotency-Key.
  // R3 R2+C4 => the exact draft and working indicator are visible immediately.
  // The native distributed test owns the actual Worker readiness transition.
  const sid = `composer-e2e-${Date.now()}`;
  let postedText = "";
  let postedIdempotencyKey = "";
  let posts = 0;
  let releaseHistory!: () => void;
  const history = new Promise<void>((resolve) => { releaseHistory = resolve; });
  let release!: () => void;
  const held = new Promise<void>((resolve) => { release = resolve; });
  const eventCommand = new RegExp(
    `/v1/(?:workspaces/[^/]+/)?sessions/${sid}/events$`,
    "u",
  );
  await page.route(eventCommand, async (route) => {
    if (route.request().method() === "GET") {
      await history;
      return route.fulfill({ status: 200, contentType: "application/json", body: JSON.stringify({ data: [] }) });
    }
    if (route.request().method() !== "POST") return route.continue();
    posts += 1;
    const body = route.request().postDataJSON() as { events: Array<{ content: Array<{ text: string }> }> };
    postedText = body.events[0].content[0].text;
    postedIdempotencyKey = route.request().headers()["idempotency-key"] ?? "";
    await held;
    await route.fulfill({ status: 202, contentType: "application/json", body: "{}" });
  });
  await page.route(new RegExp(`/v1/(?:workspaces/[^/]+/)?sessions/${sid}$`, "u"), async (route) => {
    if (route.request().method() !== "GET") return route.continue();
    await route.fulfill({
      status: 200,
      contentType: "application/json",
      body: JSON.stringify({
        id: sid,
        type: "session",
        agent: { id: "composer-agent", type: "agent", name: "Composer agent", tools: [], mcp_servers: [], skills: [] },
        created_at: "2026-08-28T00:00:00Z",
        updated_at: "2026-08-28T00:00:00Z",
        archived_at: null,
        title: "Composer E2E",
        metadata: {},
        resources: [],
        outcome_evaluations: [],
        status: "rescheduling",
      }),
    });
  });

  await page.goto(`/w/default/sessions/${sid}`);
  const composer = page.getByLabel("Message to agent");
  const blockedPlaceholder = "Session input is not available in the current state.";
  await expect(composer).toHaveAttribute("placeholder", blockedPlaceholder);
  expect(posts).toBe(0);
  releaseHistory();
  await expect(composer).not.toHaveAttribute("placeholder", blockedPlaceholder);
  await composer.fill("Summarize the issue");
  await composer.press("Shift+Enter");
  await composer.pressSequentially("  Keep only decisions");
  await composer.press("Shift+Enter");
  await expect(composer).toHaveValue("Summarize the issue\n  Keep only decisions\n");
  await composer.press("Enter");

  await expect(page.locator(".agent-working")).toContainText("Agent is working");
  await expect(page.locator(".transcript-pending-message")).toContainText("Summarize the issue\n  Keep only decisions");
  await expect.poll(() => postedText).toBe("Summarize the issue\n  Keep only decisions\n");
  await expect.poll(() => postedIdempotencyKey).toMatch(/^session-events-/u);
  expect(posts).toBe(1);
  await expect(page.locator(".transcript-composer")).toBeVisible();
  const composerBox = await page.locator(".transcript-composer").boundingBox();
  const viewport = page.viewportSize();
  expect(composerBox && viewport && viewport.height - (composerBox.y + composerBox.height)).toBeLessThan(80);
  await page.setViewportSize({ width: 400, height: 800 });
  await expect(composer).toBeVisible();
  expect(await page.evaluate(() => document.documentElement.scrollWidth <= window.innerWidth + 2)).toBe(true);
  release();
});

test("Session conversation preserves reading position and offers an explicit jump to latest", async ({ page }) => {
  // DT-CONVERSATION: C1 following vs reading history; C2 composer/viewport
  // resize; C3 keyboard Latest; C4 narrow product placement. R1 following+C2
  // -> bottom retained; R2 history+C2 -> position retained and Latest shown;
  // R3 explicit Latest -> resume; R4 phone -> input padding, separate action,
  // usable history and no horizontal overflow. Shared tests own observers;
  // this case catches product CSS that breaks that existing component contract.
  // R5 full identity stays directly readable and copyable; mobile header
  // actions must not squeeze the title/ID into a narrow column.
  await page.setViewportSize({ width: 1280, height: 800 });
  const sid = `conversation-scroll-${Date.now()}`;
  const events = Array.from({ length: 36 }, (_, index) => ({
    id: `event-${index}`,
    type: index % 2 === 0 ? "user.message" : "agent.message",
    content: [{ type: "text", text: `Conversation message ${index + 1}: ${"evidence ".repeat(8)}` }],
  }));
  await page.route(new RegExp(`/v1/(?:workspaces/[^/]+/)?sessions/${sid}/events$`, "u"), async (route) => {
    if (route.request().method() !== "GET") return route.continue();
    await route.fulfill({ status: 200, contentType: "application/json", body: JSON.stringify({ data: events }) });
  });
  await page.route(new RegExp(`/v1/(?:workspaces/[^/]+/)?sessions/${sid}$`, "u"), async (route) => {
    if (route.request().method() !== "GET") return route.continue();
    await route.fulfill({
      status: 200,
      contentType: "application/json",
      body: JSON.stringify({
        id: sid,
        type: "session",
        agent: { id: "reader-agent", type: "agent", name: "Evidence reader", tools: [], mcp_servers: [], skills: [] },
        created_at: "2026-08-29T00:00:00Z",
        updated_at: "2026-08-29T00:00:00Z",
        archived_at: null,
        title: "Conversation reading position",
        metadata: {},
        resources: [],
        outcome_evaluations: [],
        status: "idle",
      }),
    });
  });

  // The conversation-input manifest is Awaken's extension read; this Session has none.
  await page.route(new RegExp(`/v1(?:/workspaces/[^/]+)?/awaken/sessions/${sid}/resources(?:\\?|$)`), (route) => route.fulfill({ json: {
    revision: 1, desired_revision: 1, applied_revision: 1, phase: "active", resources: [], inputs: [], skills: [],
    mutations: { files: false, replace_manifest: false, repository_credentials: false } } }));
  await page.goto(`/w/default/sessions/${sid}`);
  const conversation = page.getByRole("log", { name: "Session conversation" });
  await expect(conversation.getByText(/Conversation message 36:/)).toBeVisible();
  const input = page.getByLabel("Message to agent");
  const gap = () => conversation.evaluate(node => node.scrollHeight - node.clientHeight - node.scrollTop);
  await expect.poll(gap).toBeLessThan(2);
  await input.fill(Array.from({ length: 12 }, (_, i) => `Line ${i}: inspect the release evidence.`).join("\n"));
  await expect.poll(gap).toBeLessThan(2);
  await conversation.focus(); await page.keyboard.press("Home");
  await expect.poll(() => conversation.evaluate(node => node.scrollTop)).toBeLessThan(2);
  await input.fill("Preserve this draft while I read the history.");
  await expect.poll(() => conversation.evaluate(node => node.scrollTop)).toBeLessThan(2);
  const latest = page.getByRole("button", { name: /Latest/ });
  await expect(latest).toBeVisible();
  await latest.click();
  await expect.poll(() => conversation.evaluate((node) => node.scrollTop + node.clientHeight >= node.scrollHeight - 2)).toBe(true);
  await page.setViewportSize({ width: 390, height: 844 });
  await input.fill(Array.from({ length: 12 }, (_, i) => `Line ${i}: inspect the release evidence.`).join("\n"));
  await expect.poll(gap).toBeLessThan(2);
  const form = page.locator(".transcript-composer");
  const [formBox, inputBox, sendBox] = await Promise.all([form.boundingBox(), input.boundingBox(), form.getByRole("button", { name: "Send", exact: true }).boundingBox()]);
  expect(inputBox!.x - formBox!.x).toBeGreaterThanOrEqual(8);
  expect(inputBox!.width).toBeGreaterThan(formBox!.width * .85);
  expect(sendBox!.y).toBeGreaterThanOrEqual(inputBox!.y + inputBox!.height);
  expect(await conversation.evaluate(node => node.clientHeight)).toBeGreaterThanOrEqual(240);
  expect(await page.evaluate(() => document.documentElement.scrollWidth <= innerWidth)).toBe(true);
  const more = page.locator(".session-more-actions");
  const sessionId = decodeURIComponent(new URL(page.url()).pathname.split("/").at(-1)!);
  const identity = page.locator("span.technical-id").filter({ hasText: sessionId });
  await expect(identity.getByText(sessionId, { exact: true })).toBeVisible();
  await expect(identity.getByRole("button", { name: "Copy ID", exact: true })).toBeVisible();
  await more.locator("summary").first().click();
  await expect(more.locator(".technical-id")).toHaveCount(0);
  await more.locator("summary").first().click();
  await expect(input).toHaveValue(Array.from({ length: 12 }, (_, i) => `Line ${i}: inspect the release evidence.`).join("\n"));
});

// Cause/effect R3: provider discovery is the sole model-catalog authoring path →
// an empty catalog must guide the operator to Provider connections instead of
// exposing the retired manual "Author model" path.
test("Models tests the explicitly selected discovered source", async ({ page, request }) => {
  // M1 real provider discovery -> canonical executable option; M2 explicit
  // source -> temporary publication retains its endpoint/backend; M3 automatic
  // probe -> exactly one user message in the original durable Session.
  const model = "directory-probe-" + Date.now();
  await syntheticModels.configure(request, model);
  await page.goto("/w/default/models");
  await expect(page.getByRole("region", { name: "Model directory", exact: true })).toBeVisible();
  await page.getByRole("button", { name: model, exact: true }).click();
  await page.getByRole("dialog").getByRole("radio", { name: /Native Awaken/ }).check();
  await page.getByRole("dialog").getByRole("button", { name: "Test", exact: true }).click();
  await expect(page.getByRole("heading", { name: "Test model · " + model, exact: true })).toBeVisible();
  const dialog = page.getByRole("dialog");
  await expect(dialog.getByRole("textbox", { name: "Message to agent" })).toBeVisible();
  await expect(dialog.getByRole("log", { name: "Session conversation" })
    .getByText("Reply with exactly: MODEL READY", { exact: true })).toHaveCount(1);
});

// Submission decision table (the descriptor and form are real; only POST is intercepted):
// P1 selected provider/dialect default -> null, letting Control own discovery;
// P2 dialect switch -> its new default also null;
// P3 custom endpoint -> exact custom URL; P4 restoring the default -> null.
// A rejected POST preserves the draft and permits retry without creating credentials.
// This checks the actual mutation body, not merely the displayed form defaults.
test("Provider connection submission preserves descriptor defaults and explicit custom endpoints", async ({ page }) => {
  const submissions: Record<string, unknown>[] = [];
  await page.route(/\/v1(?:\/workspaces\/[^/]+)?\/config\/provider-connections(?:\?|$)/, async (route) => {
    if (route.request().method() !== "POST") return route.continue();
    submissions.push(route.request().postDataJSON());
    await route.fulfill({ status: 422, contentType: "application/json", body: JSON.stringify({ error: "Synthetic submission boundary" }) });
  });
  await page.goto("/w/default/models");
  await page.getByRole("button", { name: "Add model access", exact: true }).click();
  await page.getByRole("combobox", { name: "Provider", exact: true }).selectOption("deepseek");
  await page.getByText("Advanced connection settings", { exact: true }).click();
  await page.getByLabel("API key (write-only)").fill("synthetic-never-sent-to-provider");
  const format = page.getByRole("combobox", { name: "API format", exact: true });
  const address = page.getByLabel("Custom endpoint", { exact: true });
  const submit = page.getByRole("button", { name: "Verify & import models", exact: true });
  async function checkSubmission(dialect: string, expected: string | null) {
    const count = submissions.length;
    await submit.click();
    await expect.poll(() => submissions.length).toBe(count + 1);
    expect(submissions[count]).toMatchObject({ provider_id: "deepseek", dialect, base_url: expected });
    await expect(submit).toBeEnabled();
  }
  await format.selectOption("anthropic_messages");
  const anthropicDefault = await address.inputValue();
  expect(anthropicDefault).not.toBe("");
  await checkSubmission("anthropic_messages", null);
  await format.selectOption("open_ai_chat");
  expect(await address.inputValue()).not.toBe(anthropicDefault);
  await checkSubmission("open_ai_chat", null);
  await address.fill("https://operator.example.test/gateway?tenant=one");
  await checkSubmission("open_ai_chat", "https://operator.example.test/gateway?tenant=one");
  await format.selectOption("anthropic_messages");
  await expect(address).toHaveValue(anthropicDefault);
  await checkSubmission("anthropic_messages", null);
});

test("Console Assistant truthfully shows a composer or the missing-model prerequisite", async ({ page }) => {
  await page.goto("/w/default/assistant");
  await expect(page.getByRole("heading", { name: /Ask the Console Assistant|询问 Console 助手/ })).toBeVisible();
  await expect(page.getByText(/Ask any Console question|询问任何 Console 问题/)).toBeVisible();
  await expect(page.getByRole("list", { name: /Suggested questions|建议问题/ })).toBeVisible();
  // The assistant is seeded into the reserved scope (ADR-0052), but a composer is
  // only runnable when the current backend has a credentialed model.
  const composer = page.getByPlaceholder("Ask a question or describe what you want to accomplish…");
  const prerequisite = page.getByText(/The Assistant needs a model\.|助手需要模型才能运行/i);
  const unavailable = page.getByText(/The Assistant (?:is not runnable yet|could not be prepared)|助手(?:尚不可运行|准备失败)/i);
  await expect(composer.or(prerequisite).or(unavailable)).toBeVisible();
});

for (const initialFailure of [undefined, 409, 503] as const) test(`Assistant prepares itself after a runnable model becomes available${initialFailure ? ` with explicit ${initialFailure} recovery` : ""}`, async ({ page }) => {
  // A1 missing Assistant + ready model -> one canonical ensure, then probe.
  // A2 initial conflict/dependency failure -> one alert with native diagnostics,
  // no second automatic ensure/Session. A3 explicit Retry -> the same ensure
  // succeeds, original readiness probe enables the composer; no model copied.
  let probes = 0;
  let ensures = 0;
  let prepared = false;
  await page.route(/\/v1(?:\/workspaces\/[^/]+)?\/config\/executable-models(?:\?|$)/, async (route) => {
    await route.fulfill({
      status: 200,
      contentType: "application/json",
      body: JSON.stringify([{ model_id: "assistant-model", readiness: "ready" }]),
    });
  });
  await page.route(/\/v1(?:\/workspaces\/[^/]+)?\/agents\/__admin_assistant(?:\?|$)/, async (route) => {
    probes += 1;
    await route.fulfill({
      status: prepared ? 200 : 404,
      contentType: "application/json",
      body: JSON.stringify(
        prepared
          ? { id: "__admin_assistant", type: "agent", tools: [], skills: [], mcp_servers: [] }
          : { code: "not_found", title: "Not found" },
      ),
    });
  });
  await page.route(/\/v1(?:\/workspaces\/[^/]+)?\/config\/agents\/__admin_assistant\/ensure(?:\?|$)/, async (route) => {
    ensures += 1;
    if (initialFailure && ensures === 1) {
      return route.fulfill({
        status: initialFailure,
        headers: { "x-request-id": "assistant-ensure-request" },
        json: { code: initialFailure === 409 ? "assistant_model_unavailable" : "unavailable", detail: "Assistant diagnostic sentinel" },
      });
    }
    prepared = true;
    await route.fulfill({
      status: 200,
      contentType: "application/json",
      body: JSON.stringify({ status: "ready", agent_id: "__admin_assistant" }),
    });
  });
  await page.route(/\/v1(?:\/workspaces\/[^/]+)?\/sessions(?:\?|$)/, async (route) => {
    if (route.request().method() !== "POST") return route.continue();
    await route.fulfill({
      status: 200,
      contentType: "application/json",
      body: JSON.stringify({ id: "assistant-recovery-e2e" }),
    });
  });
  await page.route(/\/v1(?:\/workspaces\/[^/]+)?\/sessions\/assistant-recovery-e2e\/events(?:\?|$)/, async (route) => {
    await route.fulfill({
      status: route.request().method() === "GET" ? 200 : 202,
      contentType: "application/json",
      body: JSON.stringify(route.request().method() === "GET" ? { data: [] } : {}),
    });
  });

  await page.goto("/w/default/assistant");
  if (initialFailure) {
    const error = page.getByRole("alert");
    await expect(error).toHaveCount(1);
    await expect(error.locator(".ui-inline-notice")).toHaveCount(0);
    await expect(error).toContainText(initialFailure === 409
      ? "No usable model is published in this Workspace."
      : "A dependency is temporarily unavailable. Check the current operation status before retrying.");
    await expect(error).toContainText("assistant-ensure-request");
    await expect(error.locator("details")).not.toHaveAttribute("open");
    await error.getByText("Diagnostic details", { exact: true }).click();
    await expect(error).toContainText("Assistant diagnostic sentinel");
    expect(ensures).toBe(1);
    await error.getByRole("button", { name: "Retry", exact: true }).click();
  }
  await expect(page.getByPlaceholder("Ask a question or describe what you want to accomplish…")).toBeVisible();
  await expect.poll(() => ensures).toBe(initialFailure ? 2 : 1);
  await expect.poll(() => probes).toBeGreaterThanOrEqual(2);
  await expect(page.getByRole("alert")).toHaveCount(0);
});

test("Assistant keeps one page-aware conversation while the operator navigates", async ({ page }) => {
  // A4 creation alone is not retained observation: the original Session GET
  // must return its real authoring Agent identity before page-aware guidance
  // can render. The canonical observation fixture supplies that same scope.
  // A5 compact + started -> current route stays visible, suggestions remain
  // available in their disclosure; opening it sends no second create.
  await assistantSessionFixture(page, { id: "assistant-context-e2e", events: () => [] });
  // This route-context case controls Assistant preparation explicitly; it
  // must not inherit a model seeded by an unrelated earlier browser case.
  await page.route(/\/v1(?:\/workspaces\/[^/]+)?\/config\/agents\/__admin_assistant\/ensure(?:\?|$)/,
    route => route.fulfill({ json: { status: "ready", agent_id: "__admin_assistant" } }));
  let createdSessions = 0;
  await page.route(/\/v1(?:\/workspaces\/[^/]+)?\/config\/executable-models(?:\?|$)/, async (route) => {
    await route.fulfill({
      status: 200,
      contentType: "application/json",
      body: JSON.stringify([{ model_id: "assistant-model", readiness: "ready" }]),
    });
  });
  await page.route(/\/v1(?:\/workspaces\/[^/]+)?\/agents\/__admin_assistant(?:\?|$)/, async (route) => {
    await route.fulfill({
      status: 200,
      contentType: "application/json",
      body: JSON.stringify({ id: "__admin_assistant", type: "agent", version: 1, tools: [], skills: [], mcp_servers: [] }),
    });
  });
  await page.route(/\/v1(?:\/workspaces\/[^/]+)?\/sessions(?:\?|$)/, async (route) => {
    if (route.request().method() !== "POST") return route.continue();
    createdSessions += 1;
    await route.fulfill({
      status: 200,
      contentType: "application/json",
      body: JSON.stringify({ id: "assistant-context-e2e" }),
    });
  });
  await page.route(/\/v1(?:\/workspaces\/[^/]+)?\/sessions\/assistant-context-e2e\/events(?:\?|$)/, async (route) => {
    await route.fulfill({
      status: route.request().method() === "GET" ? 200 : 202,
      contentType: "application/json",
      body: JSON.stringify(route.request().method() === "GET" ? { data: [] } : {}),
    });
  });

  await page.goto("/w/default/files");
  await page.getByRole("button", { name: "Console Assistant", exact: true }).click();
  const panel = page.getByRole("region", { name: "Console Assistant", exact: true });
  await expect(panel.getByText("Files", { exact: true })).toBeVisible();
  await expect(panel.getByRole("button", { name: "How do I attach a file to an Agent?", exact: true })).toBeVisible();
  await expect(panel.getByPlaceholder("Ask a question or describe what you want to accomplish…")).toBeVisible();
  expect(createdSessions).toBe(0);
  await panel.getByRole("button", { name: "How do I attach a file to an Agent?", exact: true }).click();
  await expect.poll(() => createdSessions).toBe(1);

  await page.locator(".sidebar summary").filter({ hasText: /^Governance$/ }).click();
  await page.locator(".sidebar").getByRole("link", { name: "Runtime secrets", exact: true }).click();
  await expect(page).toHaveURL(/\/w\/default\/vaults$/);
  await expect(panel.getByText("Runtime secrets", { exact: true })).toBeVisible();
  await panel.locator("summary").filter({ hasText: "Suggested questions" }).click();
  await expect(panel.getByRole("button", { name: "Which Vault type should I use?", exact: true })).toBeVisible();
  expect(createdSessions).toBe(1);
});

// Cause/effect design (R1-R3): C1=Agent editor route, C2=desktop or phone.
// R1 one page: instructions and trial task in the main column, the context
// panel beside it, exactly two header actions and one Advanced entry. R2 the
// global Console Assistant is the only conversation and keeps its composer
// while drawers open. R3 phone -> the panel stacks below the main column with
// no horizontal overflow. No interaction publishes configuration.
test("Agent editor is one page with a context panel and two actions", async ({ page, request }, testInfo) => {
  await syntheticModels.configure(request, "persistent-design-conversation");
  await page.setViewportSize({ width: 1280, height: 900 });
  await page.goto("/w/default/agents/new?view=design");
  const main = page.locator(".agent-workspace__main");
  const panel = page.getByRole("complementary", { name: "This Agent uses", exact: true });
  await expect(main.getByLabel("System instructions", { exact: true })).toBeVisible();
  await expect(main.getByLabel("Trial task", { exact: true })).toBeVisible();
  await expect(panel).toBeVisible();
  await expect(page.locator("details.agent-advanced")).toHaveCount(1);
  await expect(page.getByRole("button", { name: "Try run", exact: true })).toHaveCount(1);
  await expect(page.getByRole("button", { name: "Publish", exact: true })).toHaveCount(1);
  for (const gone of ["Check draft", "Review & publish", "Test Agent", "Show design assistant"]) {
    await expect(page.getByRole("button", { name: gone, exact: true })).toHaveCount(0);
  }
  const [mainBox, panelBox] = await Promise.all([main.boundingBox(), panel.boundingBox()]);
  expect(panelBox!.x).toBeGreaterThan(mainBox!.x + mainBox!.width - 1);
  await page.getByPlaceholder("coding-agent").fill("preserved-design-draft");
  await openAgentDesignAssistant(page);
  const composer = page.locator(".assistant-fab-panel").getByRole("textbox").last();
  await composer.fill("Keep this unsent design request across drawers.");
  const toggle = page.locator(".topbar").getByRole("button", { name: "Console Assistant", exact: true });
  await toggle.click();
  await openAgentConfiguration(page, "tools");
  await openAgentRunDialog(page);
  await openAgentConfiguration(page, "instructions");
  await toggle.click();
  await expect(composer).toHaveValue("Keep this unsent design request across drawers.");
  await expect(page.getByPlaceholder("coding-agent")).toHaveValue("preserved-design-draft");
  await page.screenshot({ path: testInfo.outputPath("design-desktop.png"), fullPage: true });

  await page.setViewportSize({ width: 400, height: 800 });
  await page.locator(".assistant-fab").click();
  await expect.poll(async () => {
    const [m, p] = await Promise.all([main.boundingBox(), panel.boundingBox()]);
    return p!.y >= m!.y + m!.height - 1;
  }).toBe(true);
  await expect.poll(() => page.evaluate(() => document.documentElement.scrollWidth <= innerWidth + 2)).toBe(true);
  await page.screenshot({ path: testInfo.outputPath("design-mobile.png"), fullPage: true });
});

test("Try draft truthfully requires runnable fields", async ({ page }) => {
  await page.goto("/w/default/agents/new?view=design");
  await openAgentRunDialog(page);
  await expect(page.getByText(/Complete the runnable fields to Try|补全运行必填项后即可试运行/)).toBeVisible();
});

test("Agent Draft keeps manual edits across refresh and completed Assistant writes", async ({ page, request }) => {
  // D1 dirty field + ordinary background GET -> preserve local input; D2 a
  // completed tool proposes same field + disjoint name -> keep human field,
  // merge name, expose exact conflict/baseline. D3 view switches -> no publish
  // or save. The completion event is simulated; the owner read/validation APIs
  // are real, and this is not evidence of live model authoring.
  const id = `draft-conflict-${Date.now()}`;
  const path = await workspaceApiPath(request, `/v1/config/agents/${id}`);
  expect((await request.put(path, { data: { id, name: "Saved name", system: "Saved baseline." } })).ok()).toBe(true);
  await page.goto(`/w/default/agents/${id}?view=design&section=instructions`);
  const instructions = page.getByLabel("System instructions", { exact: true });
  await expect(instructions).toHaveValue("Saved baseline.");
  await instructions.fill("My unsaved review instructions.");
  expect((await request.put(path, { data: { id, name: "Assistant name", system: "Assistant proposed instructions." } })).ok()).toBe(true);
  await page.clock.setFixedTime(new Date(Date.now() + 31_000));
  const refreshed = page.waitForResponse((response) => response.request().method() === "GET"
    && isApiRequest(response.url(), `/v1/config/agents/${id}`));
  await page.evaluate(() => window.dispatchEvent(new Event("visibilitychange")));
  await refreshed;
  await expect(instructions).toHaveValue("My unsaved review instructions.");
  await page.evaluate((agentId) => window.dispatchEvent(new CustomEvent("awaken:agent-draft-changed", {
    detail: { workspaceId: "default", id: agentId, paths: ["system", "name"] },
  })), id);
  await expect(page.getByPlaceholder("Coding Assistant")).toHaveValue("Assistant name");
  await expect(instructions).toHaveValue("My unsaved review instructions.");
  await openAgentReview(page);
  const review = page.locator(".agent-workspace__main");
  await expect(review).toContainText("Your unsaved edits were kept");
  await expect(review).toContainText("Assistant proposed instructions.");
  await expect(review).toContainText("My unsaved review instructions.");
  await review.getByRole("button", { name: "System instructions", exact: true }).click();
  await expect(instructions).toHaveValue("My unsaved review instructions.");
  const saved = await (await request.get(path)).json();
  expect(saved.system).toBe("Assistant proposed instructions.");
});

test("a human-only CAS conflict rereads the saved draft without an Assistant event", async ({ page, request }) => {
  // DT-HUMAN-CAS: H1 existing observed Agent, no AI operation; H2 human input;
  // H3 another writer advances generation -> first original Save rejects.
  // H4 explicit same-reader action -> retains human value and observes the new
  // generation; H5 original complete Save uses that revision. No fabricated
  // Assistant event or per-field/server candidate writer is involved.
  const id = `human-only-cas-${Date.now()}`;
  const path = await workspaceApiPath(request, `/v1/config/agents/${id}`);
  expect((await request.put(path, { data: { id, name: "Original name", system: "Original instructions.", tools: [] } })).ok()).toBe(true);
  const original = await (await request.get(path)).json();
  let validationPosts = 0;
  page.on("request", command => {
    if (command.method() === "POST" && isApiRequest(command.url(), `/v1/config/agents/${id}/validate`)) validationPosts++;
  });
  await page.addInitScript(() => {
    (window as unknown as { __draftEventCount: number }).__draftEventCount = 0;
    window.addEventListener("awaken:agent-draft-changed", () => { (window as unknown as { __draftEventCount: number }).__draftEventCount++; });
  });
  await page.goto(`/w/default/agents/${id}?view=design&section=instructions`);
  await expect(page.getByLabel("System instructions", { exact: true })).toHaveValue("Original instructions.");
  await page.getByLabel("System instructions", { exact: true }).fill("Human instructions must survive.");
  expect((await request.put(path, { data: { ...original, name: "Concurrent name" } })).ok()).toBe(true);
  const conflict = page.waitForResponse(response => response.request().method() === "PUT" && isApiRequest(response.url(), `/v1/config/agents/${id}`));
  await page.getByRole("button", { name: "Save draft", exact: true }).click();
  expect((await conflict).status()).toBe(409);
  await openAgentReview(page);
  await expect(page.getByRole("region", { name: "Saved draft choices", exact: true })).toHaveCount(0);
  const read = page.getByRole("button", { name: "Read saved draft again", exact: true });
  await expect(read).toBeEnabled(); await read.click();
  const comparison = page.getByRole("region", { name: "Saved draft choices", exact: true });
  await expect(comparison).toContainText("Individual change attribution is unavailable");
  await expect(read).toBeEnabled();
  await expect(page.getByLabel("System instructions", { exact: true })).toHaveValue("Human instructions must survive.");
  const newer = await (await request.get(path)).json();
  const put = page.waitForRequest(command => command.method() === "PUT" && isApiRequest(command.url(), `/v1/config/agents/${id}`));
  await saveAgentDraft(page);
  expect((await put).postDataJSON().generation).toBe(newer.generation);
  expect(await (await request.get(path)).json()).toMatchObject({ system: "Human instructions must survive.", name: "Concurrent name" });
  expect(await page.evaluate(() => (window as unknown as { __draftEventCount: number }).__draftEventCount)).toBe(0);
  expect(validationPosts).toBe(0);
});

test("Assistant field choices remain local and use the original revision-fenced Save and Publish", async ({ page, request }, info) => {
  // DT-CHOICE-WIRE: C1 Assistant already saved a newer Draft; C2 unsaved human
  // conflict; C3 choose earlier/saved values; C4 another Assistant revision;
  // C5 another writer wins before Save. R1 C1+C2 -> manual field survives and
  // full review is explicit; R2 C3 -> zero per-field PUT/publication/Session;
  // R3 C4 -> preserve chosen paths and advance only the canonical generation;
  // R4 C5 -> original CAS rejects, retains choices and publishes nothing;
  // R5 current observation+explicit Save -> one complete chosen Draft; explicit
  // Publish uses exactly its acknowledged revision. Assistant completion is
  // controlled; the config, validation, CAS and publication APIs are real.
  const id = `assistant-choices-${Date.now()}`;
  const model = `${id}-model`;
  await syntheticModels.configure(request, model);
  const path = await workspaceApiPath(request, `/v1/config/agents/${id}`);
  expect((await request.put(path, { data: { id, name: "My original name", description: "Original description", model: { id: model }, system: "Original instructions.", tools: [], plugins: [], plugin_config: {} } })).ok()).toBe(true);
  const original = await (await request.get(path)).json();
  await page.goto(`/w/default/agents/${id}?view=design&section=instructions`);
  await expect(page.getByLabel("System instructions", { exact: true })).toHaveValue("Original instructions.");
  await page.getByLabel("System instructions", { exact: true }).fill("My unsaved instructions.");
  const first = await request.put(path, { data: { ...original, name: "First Assistant name", system: "First Assistant instructions.", description: undefined } });
  expect(first.ok(), await first.text()).toBe(true);
  const observe = async (paths: string[]) => page.evaluate(({ id, paths }) => window.dispatchEvent(new CustomEvent("awaken:agent-draft-changed", { detail: { workspaceId: "default", id, paths } })), { id, paths });
  await observe(["name", "system", "description"]);
  await page.getByRole("button", { name: "Review saved draft", exact: true }).click();
  const choices = page.getByRole("region", { name: "Saved draft choices", exact: true });
  await expect(choices).toContainText("Publication still requires your confirmation");
  const field = (name: string) => choices.getByRole("group", { name: `Review field ${name}`, exact: true });
  const puts: Record<string, unknown>[] = [], publications: Record<string, unknown>[] = [], sessions: string[] = [];
  page.on("request", command => {
    if (command.method() === "PUT" && isApiRequest(command.url(), `/v1/config/agents/${id}`)) puts.push(command.postDataJSON());
    if (command.method() === "POST" && isApiRequest(command.url(), `/v1/config/agents/${id}/publish`)) publications.push(command.postDataJSON());
    if (command.method() === "POST" && isApiRequest(command.url(), "/v1/sessions")) sessions.push(command.url());
  });
  await expect(field("System instructions")).toContainText("Using earlier local value");
  await field("Name").getByRole("button", { name: "Use earlier local value", exact: true }).click();
  await field("System instructions").getByRole("button", { name: "Use the saved draft value", exact: true }).click();
  await field("Description").getByRole("button", { name: "Use earlier local value", exact: true }).click();
  expect(puts).toEqual([]); expect(publications).toEqual([]); expect(sessions).toEqual([]);
  expect(await (await request.get(path)).json()).toMatchObject({ name: "First Assistant name", system: "First Assistant instructions." });

  const firstSaved = await (await request.get(path)).json();
  expect((await request.put(path, { data: { ...firstSaved, name: "Second Assistant name", system: "Second Assistant instructions." } })).ok()).toBe(true);
  await observe(["name", "system", "description"]);
  await expect(field("Name")).toContainText("My original name");
  await expect(field("System instructions")).toContainText("Second Assistant instructions.");
  await field("System instructions").getByRole("button", { name: "Use the saved draft value", exact: true }).click();
  await field("Description").getByRole("button", { name: "Use the saved draft value", exact: true }).click();
  const secondSaved = await (await request.get(path)).json();
  expect((await request.put(path, { data: { ...secondSaved, name: "Concurrent writer" } })).ok()).toBe(true);
  const rejected = page.waitForResponse(response => response.request().method() === "PUT" && isApiRequest(response.url(), `/v1/config/agents/${id}`));
  await page.getByRole("button", { name: "Save draft", exact: true }).click();
  expect((await rejected).status()).toBe(409);
  expect(puts).toHaveLength(1); expect(puts[0]?.generation).toBe(secondSaved.generation);
  expect(publications).toEqual([]); expect(sessions).toEqual([]);
  await openAgentConfiguration(page, "instructions");
  await expect(page.getByLabel("Name", { exact: true })).toHaveValue("My original name");
  await expect(page.getByLabel("System instructions", { exact: true })).toHaveValue("Second Assistant instructions.");

  // Reobserve the competing version through the same original reader using
  // its real UI action, rather than inventing another Assistant completion.
  await openAgentReview(page);
  await page.getByRole("button", { name: "Read saved draft again", exact: true }).click();
  await expect(field("Name").getByRole("button", { name: "Use earlier local value", exact: true })).toBeEnabled();
  const currentSaved = await (await request.get(path)).json();
  await saveAgentDraft(page);
  expect(puts).toHaveLength(2); expect(puts[1]?.generation).toBe(currentSaved.generation);
  const chosen = await (await request.get(path)).json();
  expect(chosen).toMatchObject({ name: "My original name", system: "Second Assistant instructions." });
  expect(chosen.description ?? null).toBeNull();
  await expect(choices).toHaveCount(0);
  await page.getByRole("button", { name: "Publish", exact: true }).click();
  const confirm = page.getByRole("dialog", { name: "Publish changes?", exact: true });
  await expect(confirm).toBeVisible();
  // DT-DIFF-BASELINE: saved == reviewed means this comparison is empty, even
  // though the chosen Draft has not been published. Keep the complete frozen
  // execution snapshot and avoid claiming nothing changed since editor entry.
  await expect(confirm).toContainText("No differences in this comparison.");
  await expect(confirm).toContainText("Version used by new Sessions");
  await confirm.getByRole("button", { name: "Publish", exact: true }).click();
  await expect(confirm).toHaveCount(0);
  expect(publications).toHaveLength(1); expect(publications[0]?.source_revision).toBe(chosen.generation);
  expect(sessions).toEqual([]);
  await page.screenshot({ path: info.outputPath("assistant-choices-original-publication.png"), fullPage: true });
});

test("Agent Save acknowledgement cannot mark newer edits as saved", async ({ page, request }) => {
  // D4 exact snapshot PUT is committed but its acknowledgement is delayed;
  // D5 operator edits while waiting -> ack preserves newer field + unsaved
  // marker. D6 backend readback remains the earlier submitted snapshot.
  const id = `save-race-${Date.now()}`;
  const path = await workspaceApiPath(request, `/v1/config/agents/${id}`);
  expect((await request.put(path, { data: { id, name: "Race review", system: "Original instructions." } })).ok()).toBe(true);
  await page.goto(`/w/default/agents/${id}?view=design&section=instructions`);
  const instructions = page.getByLabel("System instructions", { exact: true });
  await expect(instructions).toHaveValue("Original instructions.");
  await instructions.fill("Submitted snapshot.");
  let release!: () => void;
  const held = new Promise<void>((resolve) => { release = resolve; });
  let acknowledged!: () => void;
  const committed = new Promise<void>((resolve) => { acknowledged = resolve; });
  await page.route((url) => isApiRequest(url.href, `/v1/config/agents/${id}`), async (route) => {
    if (route.request().method() !== "PUT") return route.continue();
    const response = await route.fetch();
    acknowledged();
    await held;
    await route.fulfill({ response });
  });
  await page.getByRole("button", { name: "Save draft", exact: true }).click();
  await committed;
  await instructions.fill("Newer unsaved instructions.");
  release();
  await expect(page.getByRole("button", { name: "Save draft", exact: true })).toBeEnabled();
  await expect(instructions).toHaveValue("Newer unsaved instructions.");
  await expect(page.getByText("unsaved", { exact: true })).toBeVisible();
  expect((await (await request.get(path)).json()).system).toBe("Submitted snapshot.");
});

test("a late Agent check cannot certify or replace a newer Draft", async ({ page, request }) => {
  // D7 compile exact old snapshot + edit while its result is pending -> keep
  // current input and Design mode; no old checked/issue state or auto-publish.
  const id = `check-race-${Date.now()}`;
  const path = await workspaceApiPath(request, `/v1/config/agents/${id}`);
  expect((await request.put(path, { data: { id, name: "Check review", system: "Earlier instructions." } })).ok()).toBe(true);
  await page.goto(`/w/default/agents/${id}?view=design&section=instructions`);
  const instructions = page.getByLabel("System instructions", { exact: true });
  await expect(instructions).toHaveValue("Earlier instructions.");
  let release!: () => void;
  const held = new Promise<void>((resolve) => { release = resolve; });
  let checked!: () => void;
  const executed = new Promise<void>((resolve) => { checked = resolve; });
  await page.route((url) => isApiRequest(url.href, `/v1/config/agents/${id}/validate`), async (route) => {
    const response = await route.fetch();
    checked();
    await held;
    await route.fulfill({ response });
  });
  await openAgentReview(page); await page.getByRole("button", { name: "Check draft", exact: true }).click();
  await executed;
  await instructions.fill("A newer candidate still needs its own check.");
  release();
  await expect(page.getByRole("button", { name: "Check draft", exact: true })).toBeEnabled();
  await expect(instructions).toHaveValue("A newer candidate still needs its own check.");
  await expect(instructions).toBeVisible();
  await expect(page.getByText("Draft checked", { exact: true })).toHaveCount(0);
});

test("Agent review exposes changes beyond a shortened instruction preview", async ({ page, request }) => {
  // D8 equal first 100 characters + different long tails -> the compact row
  // cannot conceal the change: a shared, labelled inspector exposes both full
  // values. Review changes neither the saved Draft nor publication authority.
  const id = `full-diff-${Date.now()}`;
  const prefix = "Shared reviewed instructions. ".repeat(8);
  const path = await workspaceApiPath(request, `/v1/config/agents/${id}`);
  expect((await request.put(path, { data: { id, name: "Full diff", system: `${prefix}Original safety boundary.` } })).ok()).toBe(true);
  await page.goto(`/w/default/agents/${id}?view=design&section=instructions`);
  const instructions = page.getByLabel("System instructions", { exact: true });
  await expect(instructions).toHaveValue(`${prefix}Original safety boundary.`);
  await instructions.fill(`${prefix}Proposed changed safety boundary.`);
  await openAgentReview(page);
  const review = page.locator(".agent-workspace__main");
  await review.getByText("Compare full values", { exact: true }).click();
  await expect(review).toContainText("Original safety boundary.");
  await expect(review).toContainText("Proposed changed safety boundary.");
  expect((await (await request.get(path)).json()).system).toBe(`${prefix}Original safety boundary.`);
});

test("reading a saved Agent preserves its roster instead of inventing unsaved defaults", async ({ page, request }) => {
  // D9 persisted null roster + GET/reload/release summary -> exact unchecked
  // editor and empty published roster, no unsaved marker or write.
  // D10 creation defaults remain a separate
  // new-Draft choice, not a background migration of existing publications.
  const id = `saved-roster-${Date.now()}`;
  const path = await workspaceApiPath(request, `/v1/config/agents/${id}`);
  expect((await request.put(path, { data: { id, name: "Saved roster", system: "Keep this saved intent.", multiagent: null } })).ok()).toBe(true);
  await page.goto(`/w/default/agents/${id}?view=design&section=orchestration`);
  const auxiliary = page.getByLabel("Built-in auxiliary Agent");
  await expect(auxiliary).not.toBeChecked();
  await expect(page.getByText("unsaved", { exact: true })).toHaveCount(0);
  await openAgentReview(page);
  await expect(page.getByText("No auxiliary Agents are included.", { exact: true })).toBeVisible();
  await expect(page.getByText("built-in auxiliary · inherited", { exact: true })).toHaveCount(0);
  await openAgentConfiguration(page, "orchestration");
  await page.reload();
  await expect(auxiliary).not.toBeChecked();
  await expect(page.getByText("unsaved", { exact: true })).toHaveCount(0);
  expect((await (await request.get(path)).json()).multiagent).toBeNull();
});

test("author an agent, publish when runnable, and see the truthful outcome", async ({ page, request }) => {
  const id = `e2e-agent-${Date.now()}`;
  // Publish is enabled only while the Workspace offers a ready model; bind one
  // here instead of inheriting whatever an earlier test left behind.
  await syntheticModels.configure(request, `${id}-model`);
  await page.goto("/w/default/agents/new?view=design");

  await page.getByPlaceholder("coding-agent").fill(id);
  await openAgentConfiguration(page, "instructions");
  await page.getByLabel("System instructions", { exact: true }).fill("You are an e2e test agent.");
  await saveAgentDraft(page);
  await expect(page.locator(".ui-toast").filter({ hasText: /Saved|已保存/ })).toBeVisible();

  // After the first save the editor navigates to the new id URL (guard-safe nav —
  // a regression this e2e caught and fixed), then Publish compiles + installs it.
  await expect(page).toHaveURL(new RegExp(`/agents/${id}$`));
  // Publish opens a confirm modal previewing the config diff; confirm inside it.
  await page.getByRole("button", { name: "Publish", exact: true }).click();
  const publishPreview = page.getByRole("heading", { name: /Publish changes|发布改动/ });
  const canPublish = await publishPreview.waitFor({ state: "visible", timeout: 10_000 })
    .then(() => true)
    .catch(() => false);
  if (canPublish) {
    await page.getByRole("dialog").getByRole("button", { name: /Publish/ }).click();
    await expect(page.locator(".ui-toast").filter({ hasText: /Published|已发布/ })).toBeVisible();
  } else {
    await expect(page.getByText(/cannot resolve model publication|无法解析模型发布/)).toBeVisible();
  }

  // The agents list shows the published agent.
  await page.goto("/w/default/agents");
  const agentRow = page.getByRole("table").getByRole("row").filter({ has: page.getByText(id, { exact: true }) });
  await expect(agentRow).toBeVisible();

  // Sandbox: the published agent opens a live scratch session (same transcript engine
  // the session detail uses). No provider key in CI, so we assert the session + composer
  // come up, not a model reply.
  await page.goto(`/w/default/agents/${id}`);
  await openAgentRunDialog(page);
  if (!canPublish) {
    await expect(page.getByText(/Complete the runnable fields to Try|补全运行必填项后即可试运行/)).toBeVisible();
    return;
  }
  await expect(page.getByRole("region", { name: "Try the draft", exact: true }).getByText("Tests may use model credits and run real tools. External changes are not automatically rolled back.", { exact: true })).toBeVisible();
  await page.getByRole("button", { name: /Start preview/ }).click();
  await expect(page.getByRole("log", { name: "Preview conversation" })).toBeVisible();
  await expect(page.getByRole("region", { name: "Try the draft", exact: true }).getByText("Current draft", { exact: true })).toBeVisible();
  await expect(page.locator(".agent-preview-chat").getByText(id, { exact: true })).toHaveCount(0);
  await expect(page.getByText("Temporary preview", { exact: true })).toBeVisible();
  const previewComposer = page.getByPlaceholder("Give this Agent a concrete task…");
  await expect(previewComposer).toBeVisible();
  await previewComposer.fill("Explain what you can do");
  await previewComposer.press("Shift+Enter");
  await previewComposer.pressSequentially("Use one concise paragraph");
  await expect(previewComposer).toHaveValue("Explain what you can do\nUse one concise paragraph");
  await page.setViewportSize({ width: 400, height: 800 });
  await expect(previewComposer).toBeVisible();
  await expect(page.getByRole("button", { name: "New preview" })).toBeVisible();
  expect(await page.evaluate(() => document.documentElement.scrollWidth <= window.innerWidth + 2)).toBe(true);
  // T1 existing exact preview + invalid new Draft -> existing conversation,
  // pending composer and controls remain; only new preview admission blocks.
  // T2 corrected Draft + failed replacement -> show failure and retain the
  // same conversation/input; no false successful/new Session presentation.
  await openAgentConfiguration(page);
  await openAgentConfiguration(page, "instructions");
  await page.getByLabel("System instructions", { exact: true }).fill("");
  await page.getByPlaceholder("Coding Assistant").fill("Unstarted candidate name");
  await openAgentRunDialog(page);
  await expect(page.locator(".agent-preview-chat__identity")).toContainText("Current draft");
  await expect(page.locator(".agent-preview-chat__identity")).not.toContainText("Unstarted candidate name");
  await expect(previewComposer).toHaveValue("Explain what you can do\nUse one concise paragraph");
  await expect(page.getByRole("button", { name: "New preview", exact: true })).toBeDisabled();
  await openAgentConfiguration(page);
  await page.getByLabel("System instructions", { exact: true }).fill("Corrected preview instructions.");
  await openAgentRunDialog(page);
  await page.route((url) => /\/v1\/config\/agent-previews\/preview-/.test(logicalApiPath(url.href)), (route) =>
    route.request().method() === "POST" ? route.fulfill({ status: 409, json: {
      type: "https://awaken.dev/problems/agent_preview_unresolvable", code: "agent_preview_unresolvable",
      title: "Preview refused", detail: "Synthetic preview admission refusal",
    } }) : route.continue());
  await page.getByRole("button", { name: "New preview", exact: true }).click();
  await expect(page.getByRole("alert").filter({ hasText: "Synthetic preview admission refusal" })).toBeVisible();
  await expect(previewComposer).toHaveValue("Explain what you can do\nUse one concise paragraph");
  await expect(page.getByRole("button", { name: "New preview", exact: true })).toBeEnabled();
});

test("Publish saves the Draft, validates it, and withholds confirmation when invalid", async ({ page, request }) => {
  // P1 runnable model + invalid Draft + Review -> save once, show issues and
  // retain fields, no implicit repair/model request or publish confirmation.
  // P2 explicit repair -> the existing Assistant intent is requested once,
  // against the newly saved Draft identity; publication remains independent.
  const id = `publish-flow-${Date.now()}`;
  // Publish must be enabled for the invalid Draft to reach validation.
  const model = `${id}-model`;
  await syntheticModels.configure(request, model);
  let repairs = 0;
  await page.exposeFunction("observeRepairIntent", () => { repairs += 1; });
  await page.addInitScript(() => window.addEventListener("awaken:assistant-request", () => {
    void (window as unknown as { observeRepairIntent: () => Promise<void> }).observeRepairIntent();
  }));
  let publications = 0;
  page.on("request", (command) => {
    if (command.method() === "POST" && isApiRequest(command.url(), `/v1/config/agents/${id}/publish`)) publications += 1;
  });
  await page.goto("/w/default/agents/new?view=design");
  await page.getByPlaceholder("coding-agent").fill(id);
  await openAgentConfiguration(page, "instructions");
  await page.getByLabel("System instructions", { exact: true }).fill("Keep the release notes concise.");
  await openAgentConfiguration(page, "source");
  const raw = page.getByLabel("Agent JSON");
  const invalid = JSON.parse(await raw.inputValue());
  invalid.model = { id: model };
  invalid.tools = ["tool_that_does_not_exist"];
  await raw.fill(JSON.stringify(invalid, null, 2));

  // No separate Save or Validate click: Publish performs both and only then opens
  // the operator checkpoint.
  await page.getByRole("button", { name: "Publish", exact: true }).click();
  await expect(page.getByText(/Needs input|需要处理/).first()).toBeVisible();
  expect((await request.get(await workspaceApiPath(request, `/v1/config/agents/${id}`))).ok()).toBe(true);
  await expect(page.getByRole("dialog")).toHaveCount(0);
  expect(repairs).toBe(0);
  const review = page.locator(".agent-workspace__main");
  await expect(review).toBeVisible();
  await expect(review.getByText(/tool_that_does_not_exist/).filter({ visible: true }).first()).toBeVisible();
  await review.getByRole("button", { name: "Ask Agent to repair", exact: true }).click();
  await expect.poll(() => repairs).toBe(1);
  await expect(page.locator(".assistant-fab-panel")).toBeVisible();
  await expect(page.getByRole("dialog")).toHaveCount(0);
  // P3 a real config-owner write simulates a successful Assistant tool result;
  // the UI re-reads and validates that exact Draft, then returns to Review.
  // This is a deterministic UI integration receipt, not live-model evidence.
  const draftPath = await workspaceApiPath(request, `/v1/config/agents/${id}`);
  const saved = await (await request.get(draftPath)).json();
  const repaired = await request.put(draftPath, { data: { ...saved, tools: [] } });
  expect(repaired.ok(), await repaired.text()).toBe(true);
  await page.evaluate((agentId) => window.dispatchEvent(new CustomEvent("awaken:agent-draft-changed", {
    detail: { workspaceId: "default", id: agentId, paths: ["tools"] },
  })), id);
  await expect(page.getByText("Draft checked", { exact: true })).toBeVisible();
  await expect(review).toBeVisible();
  await expect(page.getByRole("dialog")).toHaveCount(0);
  expect(publications).toBe(0);
});

test("a human edit invalidates an in-flight check of an Assistant-refreshed Draft", async ({ page, request }) => {
  // D1 same owner write + completion event -> read and validate that snapshot.
  // D2 human edit after that request -> the late valid response cannot certify
  // the newer draft or leave it stuck validating. Publication stays explicit.
  const id = `assistant-check-fence-${Date.now()}`;
  const model = `${id}-model`;
  await syntheticModels.configure(request, model);
  const path = await workspaceApiPath(request, `/v1/config/agents/${id}`);
  const config = { id, model: { id: model }, system: "Original instructions.", tools: [], plugins: [], plugin_config: {}, context_policy: { kind: "keep_all" } };
  expect((await request.put(path, { data: config })).ok()).toBe(true);
  await page.goto(`/w/default/agents/${id}?view=design&section=instructions`);
  const instructions = page.getByLabel("System instructions", { exact: true });
  await expect(instructions).toHaveValue(config.system);
  expect((await request.put(path, { data: { ...config, system: "Assistant snapshot." } })).ok()).toBe(true);
  let release!: () => void;
  const held = new Promise<void>(resolve => { release = resolve; });
  let observe!: () => void;
  const validating = new Promise<void>(resolve => { observe = resolve; });
  await page.route(url => isApiRequest(url.href, `/v1/config/agents/${id}/validate`), async route => {
    const response = await route.fetch(); observe(); await held; await route.fulfill({ response });
  });
  await page.evaluate(agentId => window.dispatchEvent(new CustomEvent("awaken:agent-draft-changed", { detail: { workspaceId: "default", id: agentId, paths: ["system"] } })), id);
  await validating;
  await expect(instructions).toHaveValue("Assistant snapshot.");
  await instructions.fill("Newer human instructions.");
  const acknowledgement = page.waitForResponse(response => response.request().method() === "POST"
    && isApiRequest(response.url(), `/v1/config/agents/${id}/validate`));
  release();
  expect((await (await acknowledgement).json()).valid).toBe(true);
  // Observe the real late acknowledgement and let its paint commit before
  // asserting the absence of certification; no fixed sleep supplies evidence.
  await page.evaluate(() => new Promise<void>(resolve => requestAnimationFrame(() => resolve())));
  await expect(page.getByText("Validating…", { exact: true })).toHaveCount(0);
  await expect(page.getByText("Draft checked", { exact: true })).toHaveCount(0);
  await expect(instructions).toHaveValue("Newer human instructions.");
  await expect(page.getByRole("dialog")).toHaveCount(0);
});

test("Agent-authored fields and the State Machine behavior are highlighted after Draft refresh", async ({ page, request }) => {
  // H1 exact persisted fields, not hint claims, own highlights; H2 disjoint
  // Assistant system/plugin changes preserve the operator's unsaved name.
  // The actual State Machine change reuses the production starter contract.
  const id = `highlight-e2e-${Date.now()}`;
  const original = {
    id,
    system: "original instructions",
    tools: [],
    plugins: [],
    plugin_config: {},
    context_policy: { kind: "keep_all" },
    max_steps: 8,
  };
  await request.put(await workspaceApiPath(request, `/v1/config/agents/${id}`), { data: original });
  await page.goto(`/w/default/agents/${id}`);
  await openAgentConfiguration(page, "instructions");
  await expect(page.getByLabel("System instructions", { exact: true })).toHaveValue("original instructions");
  await page.getByPlaceholder("Coding Assistant").fill("operator's unsaved name");
  const changed = await request.put(await workspaceApiPath(request, `/v1/config/agents/${id}`), { data: {
    ...original, system: "agent refined instructions", plugins: ["state_machine"],
    plugin_config: { state_machine: { machines: [PRESETS[0].machine] } },
  } });
  expect(changed.ok(), await changed.text()).toBe(true);

  await page.evaluate(({ agentId }) => {
    window.dispatchEvent(new CustomEvent("awaken:agent-draft-changed", {
      detail: { workspaceId: "default", id: agentId, paths: ["system", "plugin_config.state_machine"] },
    }));
  }, { agentId: id });

  await expect(page.getByLabel("System instructions", { exact: true })).toHaveValue("agent refined instructions");
  await expect(page.getByPlaceholder("Coding Assistant")).toHaveValue("operator's unsaved name");
  await expect(page.locator(".ui-status-pill").filter({ hasText: /^unsaved$|^未保存$/ })).toBeVisible();
  await expect(page.locator(".agent-change-highlight", { hasText: "System instructions" })).toBeVisible();
  await openAgentConfiguration(page, "orchestration");
  const stateMachine = page.locator(".behavior-card", { hasText: "Agent behavior state machine" });
  await expect(stateMachine).toHaveClass(/agent-change-highlight/);
  await expect(stateMachine.getByText(/Agent updated|Agent 已更新/)).toBeVisible();
});

test("publish preview shows the config diff, domain-labeled", async ({ page, request }) => {
  // D1 a runnable saved draft is loaded, then edited without resetting the
  // baseline -> Review saves and validates it, and shows the named old/new diff.
  // D2 invalid draft -> no publish confirmation is covered by the adjacent
  // invalid-Draft test. Neither branch may silently pass on a missing preview.
  const id = `diff-e2e-${Date.now()}`;
  const model = `${id}-model`;
  await syntheticModels.configure(request, model);
  const saved = await request.put(await workspaceApiPath(request, `/v1/config/agents/${id}`), {
    data: { id, model: { id: model }, system: "original", tools: [], plugins: [], plugin_config: {}, context_policy: { kind: "keep_all" }, max_steps: 8 },
  });
  expect(saved.ok(), await saved.text()).toBe(true);
  await page.goto(`/w/default/agents/${id}`);
  await openAgentConfiguration(page, "instructions");
  await expect(page.getByLabel("System instructions", { exact: true })).toHaveValue("original");
  await page.getByLabel("System instructions", { exact: true }).fill("edited instructions");
  await page.getByRole("button", { name: "Publish", exact: true }).click();
  const modal = page.getByRole("dialog");
  await expect(modal.getByText("System instructions", { exact: true })).toBeVisible();
  await expect(modal).toContainText(/original\s*→\s*edited instructions/);
  await expect(modal.getByRole("button", { name: /^Publish/ })).toBeEnabled();
});

test("validation issues are field-routed to their section", async ({ page, request }) => {
  const id = `val-e2e-${Date.now()}`;
  // A config that fails compile: a selected tool that isn't in the catalog.
  await request.put(await workspaceApiPath(request, `/v1/config/agents/${id}`), { data: { id, model: { id: "m" }, system: "hi", tools: ["nonexistent_tool"], plugins: [], plugin_config: {}, context_policy: { kind: "keep_all" }, max_steps: 8 } });
  await page.goto(`/w/default/agents/${id}`);
  await openAgentConfiguration(page, "instructions");
  await expect(page.getByLabel("System instructions", { exact: true })).toHaveValue("hi"); // wait for load
  await openAgentReview(page); await page.getByRole("button", { name: "Check draft", exact: true }).click();
  // The first backend-owned structured issue is projected with its section…
  await expect(page.locator(".agent-workspace__main").locator(".ui-inline-notice").filter({ hasText: "Model" })).toBeVisible();
  // …and routes the user there (no client-side rule was re-derived).
  await page.getByRole("button", { name: /Open field/ }).click();
  await expect(page.getByRole("dialog", { name: "Model settings", exact: true })).toBeVisible();
});


test("optional step limit preserves finite drafts and clears without a template default", async ({ page, request }) => {
  // Cause/effect table: U1 existing finite draft -> exact field/readback;
  // U2 template applied -> finite value preserved; U3 empty field + save/reload
  // -> null/no ceiling; U4 new blank draft -> empty field, not hidden 8/16.
  const id = `step-limit-${Date.now()}`;
  const created = await request.put(await workspaceApiPath(request, `/v1/config/agents/${id}`), {
    data: { id, name: "Step limit review", system: "Complete the task.", max_steps: 5 },
  });
  expect(created.ok(), await created.text()).toBe(true);
  await page.goto(`/w/default/agents/${id}?view=design&section=instructions`);
  await openAgentConfiguration(page, "model");
  await openAgentDisclosure(page, "Advanced step limit");
  const field = page.getByRole("spinbutton", { name: "Awaken step limit · optional" });
  await expect(field).toHaveValue("5");
  await openAgentConfiguration(page, "instructions");
  await openAgentDisclosure(page, "Start from a template");
  await page.getByRole("button", { name: /Task assistant Turn one/ }).click();
  await openAgentConfiguration(page, "model");
  await openAgentDisclosure(page, "Advanced step limit");
  await expect(field).toHaveValue("5");
  await field.fill("");
  const saved = page.waitForResponse((response) => response.request().method() === "PUT"
    && isApiRequest(response.url(), `/v1/config/agents/${id}`));
  await saveAgentDraft(page);
  expect((await saved).ok()).toBe(true);
  await expect.poll(async () => (await (await request.get(await workspaceApiPath(request, `/v1/config/agents/${id}`))).json()).max_steps).toBeNull();
  await page.reload();
  await openAgentConfiguration(page, "model");
  await openAgentDisclosure(page, "Advanced step limit");
  await expect(field).toHaveValue("");
  await page.goto("/w/default/agents/new?view=design&section=instructions");
  await openAgentConfiguration(page, "model");
  await openAgentDisclosure(page, "Advanced step limit");
  await expect(field).toHaveValue("");
});
