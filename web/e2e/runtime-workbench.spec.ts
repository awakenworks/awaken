import { openSessionDetails } from "../record/support/ui-locators.mjs";
import { expect, test, type Page } from "@playwright/test";
import AxeBuilder from "@axe-core/playwright";
import { logicalApiPath } from "./workspace";
import en from "../src/locales/en";
import zh from "../src/locales/zh";
import ja from "../src/locales/ja";
import ar from "../src/locales/ar";

const sid = "runtime-review";
const origin = `/v1/sessions/${sid}`;
const stamp = (seconds: number) => new Date(Date.UTC(2026, 9, 20, 0, 0, seconds)).toISOString();
const agent = { id: "reviewer", type: "agent", name: "Release reviewer", description: null, model: { id: "review-model" },
  version: 3, system: null, tools: [], skills: [], mcp_servers: [], multiagent: null };

async function runtimeFixture(page: Page, historySize = 55) {
  // This is a controlled UI projection, not authorization/provider acceptance.
  // More than one default history page and child page are deliberately required.
  const state = { writes: [] as string[], reads: [] as string[], submitKeys: [] as string[], submitBodies: [] as unknown[], submitUnavailable: false, failTail: false, childStopped: false, stream: ": controlled projection\n\n", status: "idle" as "idle" | "running", history: [] as Record<string, unknown>[] };
  const tailTime = (seconds: number) => stamp(Math.max(60, historySize + 1) + seconds);
  const messages = Array.from({ length: historySize }, (_, index) => ({ id: `history-${index}`, type: "agent.message", processed_at: stamp(index + 1), content: [{ type: "text", text: `Earlier evidence ${index}` }] }));
  const tail = [
    { id: "crm-call", type: "agent.mcp_tool_use", mcp_server_name: "crm", name: "search", input: { account: "sample" }, processed_at: tailTime(0) },
    { id: "docs-call", type: "agent.mcp_tool_use", mcp_server_name: "docs", name: "search", input: { topic: "release" }, processed_at: tailTime(1) },
    { id: "crm-result", type: "agent.mcp_tool_result", mcp_tool_use_id: "crm-call", content: [{ type: "text", text: "Account found" }], is_error: false, processed_at: tailTime(2) },
    { id: "docs-result", type: "agent.mcp_tool_result", mcp_tool_use_id: "docs-call", content: [{ type: "text", text: "The document source is unavailable" }], is_error: true, processed_at: tailTime(3) },
    { id: "request-start", type: "span.model_request_start", processed_at: tailTime(10) },
    { id: "latest-report", type: "agent.message", content: [{ type: "text", text: "Latest evidence is retained after page two." }], processed_at: tailTime(11) },
    { id: "request-end", type: "span.model_request_end", model_request_start_id: "request-start", model_usage: { input_tokens: 10, output_tokens: 4, cache_read_input_tokens: 0, cache_creation_input_tokens: 0 }, is_error: false, processed_at: tailTime(13) },
    { id: "settled", type: "session.status_idle", stop_reason: { type: "end_turn" }, stop_details: null, processed_at: tailTime(14) },
  ];
  const history = [{ id: "running", type: "session.status_running", processed_at: stamp(0) }, ...messages, ...tail];
  state.history = history;
  const childHistory = [...messages, ...messages.map(message => ({ ...message, id: `child-${message.id}` })),
    { id: "child-last", type: "agent.message", processed_at: stamp(120), content: [{ type: "text", text: "The complete child report is available." }] }];
  const thread = (child: boolean) => ({ id: child ? "child-one" : `${sid}:primary`, type: "session_thread", session_id: sid,
    parent_thread_id: child ? `${sid}:primary` : null, agent, status: child && !state.childStopped ? "running" : child ? "terminated" : "idle",
    archived_at: child && state.childStopped ? stamp(121) : null, created_at: stamp(0), updated_at: stamp(120), stats: { duration_seconds: 12.5 }, usage: child ? null : { input_tokens: 0, output_tokens: 0 } });
  await page.route("**/.well-known/awaken-suite-navigation", route => route.fulfill({ json: {} }));
  await page.route("**/v1/**", route => {
    const path = logicalApiPath(route.request().url());
    const query = new URL(route.request().url()).searchParams;
    if (route.request().method() !== "GET") {
      state.writes.push(path);
      if (path === `${origin}/events` && state.submitUnavailable) {
        state.submitKeys.push(route.request().headers()["idempotency-key"] ?? "");
        state.submitBodies.push(route.request().postDataJSON());
        return route.fulfill({ status: 503, json: { error: { type: "unavailable", message: "Dispatch confirmation unavailable" } } });
      }
      if (path === `${origin}/threads/child-one/archive`) { state.childStopped = true; return route.fulfill({ json: thread(true) }); }
      return route.fulfill({ status: 409, json: { error: { type: "unexpected_write", message: "Inspection does not start work." } } });
    }
    state.reads.push(path + new URL(route.request().url()).search);
    if (path === "/v1/session") return route.fulfill({ json: {} });
    if (path === "/v1/config/workspace-context") return route.fulfill({ json: { workspace_id: "runtime-fixture", workspace_display_name: "Runtime fixture" } });
    if (path === "/v1/config/capabilities") return route.fulfill({ json: { identity: { mode: "no-login", authenticated: true }, models: { byok_enabled: true, local_catalog_enabled: true }, surfaces: { managed_runtime: true, access_management: false } } });
    if (path === "/v1/capabilities") return route.fulfill({ json: { tools: [], plugins: [], runtimes: [], toolsets: [] } });
    if (path.endsWith("/events/stream")) return route.fulfill({ status: 200, contentType: "text/event-stream", body: state.stream });
    if (path === origin) return route.fulfill({ json: { id: sid, type: "session", agent, archived_at: null, budget: null,
      environment_id: "env_default", created_at: stamp(0), updated_at: stamp(74), metadata: {}, resources: [], outcome_evaluations: [],
      title: "Review the release checklist", status: state.status, stats: {}, usage: { input_tokens: 0 }, vault_ids: [] } });
    if (path === `${origin}/events`) {
      if (query.has("page") && state.failTail) return route.fulfill({ status: 503, json: { error: { type: "unavailable", message: "History continuation unavailable" } } });
      return route.fulfill({ json: query.has("page") ? { data: state.history.slice(50), next_page: null } : { data: state.history.slice(0, 50), next_page: "root / tail" } });
    }
    if (path === `${origin}/threads`) return route.fulfill({ json: { data: [thread(false), thread(true)], next_page: null } });
    if (path === `${origin}/threads/child-one/events`) return route.fulfill({ json: query.has("page") ? { data: childHistory.slice(100), next_page: null } : { data: childHistory.slice(0, 100), next_page: "child / tail" } });
    if (path === `${origin}/resources` || path === "/v1/environments" || path === "/v1/files") return route.fulfill({ json: { data: [], next_page: null, has_more: false } });
    // The conversation-input manifest is Awaken's extension read; this Session has none.
    if (path === origin.replace("/v1/sessions/", "/v1/awaken/sessions/") + "/resources") return route.fulfill({ json: {
      revision: 1, desired_revision: 1, applied_revision: 1, phase: "active", resources: [], inputs: [], skills: [],
      mutations: { files: false, replace_manifest: false, repository_credentials: false } } });
    return route.fulfill({ status: 404, json: { error: { type: "not_found", message: "Optional fixture capability is absent." } } });
  });
  return state;
}

async function controlledPreviewTransport(page: Page) {
  // Replace only stream IO. The real same-origin client, SSE parser, generated
  // event catalog, reducer, cache and Transcript still consume every frame.
  await page.addInitScript(({ sessionId }) => {
    const original = window.fetch.bind(window);
    const observations = window as unknown as { __previewStreams: string[] };
    observations.__previewStreams = [];
    window.fetch = async (input, init) => {
      const url = new URL(input instanceof Request ? input.url : String(input), location.href);
      if (!url.pathname.endsWith(`/sessions/${sessionId}/events/stream`)) return original(input, init);
      observations.__previewStreams.push(url.href);
      let cleanup = () => {};
      const stream = new ReadableStream<Uint8Array>({
        start(controller) {
          let closed = false;
          const close = () => { if (!closed) { closed = true; cleanup(); controller.close(); } };
          const receive = (event: Event) => {
            const frame = (event as CustomEvent<Record<string, unknown> | null>).detail;
            if (!frame) { close(); return; }
            controller.enqueue(new TextEncoder().encode(`event: ${frame.type}\ndata: ${JSON.stringify(frame)}\n\n`));
          };
          cleanup = () => { window.removeEventListener("test-session-preview", receive); init?.signal?.removeEventListener("abort", close); };
          window.addEventListener("test-session-preview", receive);
          init?.signal?.addEventListener("abort", close, { once: true });
        },
        cancel() { cleanup(); },
      });
      return new Response(stream, { headers: { "content-type": "text/event-stream" } });
    };
  }, { sessionId: sid });
}

async function previewFrame(page: Page, frame: Record<string, unknown> | null) {
  await page.evaluate(value => window.dispatchEvent(new CustomEvent("test-session-preview", { detail: value })), frame);
}

test("quiet active work offers a read-only history check and clears on real progress", async ({ page }) => {
  // Cause/effect DT-QUIET-BROWSER: C1 active aggregate + unchanged committed
  // history, C2 locally observed age, C3 live preview/new terminal fact. R1 <30s
  // -> ordinary activity; R2 >=30s -> explicit uncertainty and original GET;
  // R3 unchanged GET -> does not reset age; R4 preview -> resets; R5 idle ->
  // clears. Neither the notice nor reading it posts input or creates a Run.
  const state = await runtimeFixture(page, 0);
  state.status = "running";
  state.history = [{ id: "quiet-running", type: "session.status_running", processed_at: stamp(0) }];
  let originalRun = "quiet-run-original";
  let committedRun = false;
  let placementBlockers = ["environment_incompatible", "definition_unavailable", "local_execution_required"];
  await page.route("**/v1/**", route => {
    const path = logicalApiPath(route.request().url());
    const extension = origin.replace("/v1/sessions/", "/v1/awaken/sessions/");
    if (path === `${extension}/execution-evidence`) return route.fulfill({ json: {
      session_id: sid, agent_id: agent.id, model: "original-model", execution_model_ref: "original-model",
      // R10 an active Root receipt exists before any Runtime Run commits.
      // Reuse its exact address; no browser-created Running state or Run hash.
      primary_activity_run_id: originalRun,
      runs: committedRun ? [{ run_id: originalRun, state: "Running", model_requests: [] }] : [],
    } });
    if (path === `${extension}/runs/${originalRun}/dispatch`) return route.fulfill({ json: {
      session_id: sid, run_id: originalRun, phase: "admission_pending",
      readiness: { observed_at_ms: Date.UTC(2026, 10, 9), compatible_workers: originalRun.endsWith("original") ? 0 : 1,
        blockers: placementBlockers.map(code => ({ code })) },
    } });
    return route.fallback();
  });
  await controlledPreviewTransport(page);
  await page.clock.install();
  await page.goto(`/w/default/sessions/${sid}`);
  await expect(page.getByLabel("Message to agent", { exact: true })).toBeVisible();
  await expect(page.getByRole("button", { name: "Send", exact: true })).toBeDisabled();
  await page.getByLabel("Message to agent", { exact: true }).fill("Keep this unsent task for the original Session.");
  const notice = page.getByRole("status").filter({ hasText: "No recent activity" });
  await page.clock.runFor(29_000);
  await expect(notice).toHaveCount(0);
  await page.clock.runFor(1_100);
  await expect(notice).toBeVisible();
  await expect(notice).toContainText("The run may still be working");
  const compatibility = page.getByRole("region", { name: "Worker compatibility", exact: true });
  await expect(compatibility).toContainText("read-only input requirements");
  // R9 candidate manifest self-consistency and LocalOnly path are separate
  // owner facts; neither suggests changing the frozen Run or registering an
  // arbitrary Worker as a successful repair.
  await expect(compatibility).toContainText("its recorded fingerprint");
  await expect(compatibility).toContainText("local execution path; the current candidate Worker is not eligible");
  await page.screenshot({ path: test.info().outputPath("quiet-exact-run-compatibility.png"), fullPage: true });
  await expect(compatibility.getByRole("link", { name: "Open Environments", exact: true })).toHaveAttribute("href", "/w/default/environments");
  // DT-REPAIR-VIEW V1 short history; V2 long history + a new quiet interval:
  // the original repair link must be in the viewport AND unobscured by the
  // composer, keyboard-reachable and actionable. href alone proved none of it.
  const environmentLink = compatibility.getByRole("link", { name: "Open Environments", exact: true });
  const modelLink = compatibility.getByRole("link", { name: "Open Models", exact: true });
  const repairIsReachable = async () => {
    await expect(environmentLink).toBeInViewport();
    await expect.poll(() => environmentLink.evaluate(link => {
      const box = link.getBoundingClientRect();
      const target = document.elementFromPoint(box.x + box.width / 2, box.y + box.height / 2);
      return target === link || Boolean(target && link.contains(target));
    })).toBe(true);
    await environmentLink.click({ trial: true });
    await environmentLink.focus();
    await page.keyboard.press("Tab"); await expect(modelLink).toBeFocused();
    await page.keyboard.press("Shift+Tab"); await expect(environmentLink).toBeFocused();
    await expect(page.getByLabel("Message to agent", { exact: true })).toBeInViewport();
  };
  await repairIsReachable();
  // V3 the real readonly-input case has one current refusal. Stale candidate
  // explanations clear on a new read; its actual cause stays beside repair.
  placementBlockers = ["environment_incompatible"];
  state.history.push(...Array.from({ length: 30 }, (_, index) => ({
    id: `quiet-earlier-${index}`, type: "agent.message", processed_at: stamp(index + 1),
    content: [{ type: "text", text: `Earlier diagnostic evidence ${index}. The original history remains available.` }],
  })), { id: "quiet-running-later", type: "session.status_running", processed_at: stamp(31) });
  await notice.getByRole("button", { name: "Retry history" }).click();
  await expect(page.getByText("Earlier diagnostic evidence 29. The original history remains available.", { exact: true })).toHaveCount(1);
  // V2 follows the original reader contract (console's Home -> Latest case):
  // reading older content must not force-scroll. Explicit Latest resumes tail
  // following before new current-turn status is expected to be in the viewport.
  const conversation = page.getByRole("log", { name: "Session conversation", exact: true });
  await conversation.focus(); await page.keyboard.press("Home");
  await expect.poll(() => conversation.evaluate(node => node.scrollTop)).toBeLessThan(2);
  const latest = page.getByRole("button", { name: "Latest", exact: true });
  await expect(latest).toBeVisible(); await latest.click();
  await expect.poll(() => conversation.evaluate(node => node.scrollHeight - node.clientHeight - node.scrollTop)).toBeLessThan(2);
  await page.clock.runFor(30_100);
  await expect(notice).toBeVisible();
  await repairIsReachable();
  await compatibility.getByRole("button", { name: "Refresh status", exact: true }).click();
  await expect(compatibility).not.toContainText("its recorded fingerprint");
  await expect(compatibility.getByText("A candidate Worker cannot satisfy this Run's Environment or read-only input requirements.", { exact: true })).toBeInViewport();
  // R8 a new original Run identity -> clear the preceding rejection. One
  // compatible Worker is not admission/completion and cannot show old blockers.
  originalRun = "quiet-run-new";
  committedRun = true;
  await compatibility.getByRole("button", { name: "Refresh status", exact: true }).click();
  await expect(compatibility).toContainText("Compatible Workers: 1");
  await expect(compatibility).not.toContainText("read-only input requirements");
  const beforeRead = state.reads.length;
  await notice.getByRole("button", { name: "Retry history" }).click();
  await expect.poll(() => state.reads.length).toBeGreaterThan(beforeRead);
  await expect(notice).toBeVisible();
  expect(state.writes).toEqual([]);
  await previewFrame(page, { type: "event_start", event: { id: "quiet-response", type: "agent.message" } });
  await previewFrame(page, { type: "event_delta", event_id: "quiet-response", delta: { type: "content_delta", index: 0, content: { type: "text", text: "New observed work" } } });
  await expect(page.locator(".transcript-live-preview")).toContainText("New observed work");
  await expect(notice).toHaveCount(0);
  state.status = "idle";
  const idle = { id: "quiet-idle", type: "session.status_idle", stop_reason: { type: "end_turn" }, processed_at: stamp(40) };
  state.history.push(idle);
  await previewFrame(page, idle);
  await page.clock.runFor(40_000);
  await expect(notice).toHaveCount(0);
  await expect(page.getByRole("button", { name: "Send", exact: true })).toBeEnabled();
  expect(state.writes).toEqual([]);
});

test("live text grows without entering history or changing command authority", async ({ page }, info) => {
  // DT-PREVIEW: P1 idle + preview only -> no invented active state/admission;
  // P2 committed running + its new subscription + matching deltas -> visible
  // growth without remounting away the unsent draft; P3 foreign id ->
  // ignored; P4 matching commit -> one final message/copy, no preview duplicate.
  // P5 the one stream requests message and thinking deltas; neither preview
  // type supplies command authority or durable history by itself.
  // The fixture transports controlled bytes; the real-model film separately
  // proves actual provider deltas and painted growth over time.
  const state = await runtimeFixture(page);
  await controlledPreviewTransport(page);
  // Install before mount so the idle summary's existing 15s refetch timer is
  // owned by the test clock; installing after mount leaves that timer real.
  await page.clock.install();
  await page.goto(`/w/default/sessions/${sid}`);
  await expect.poll(() => page.evaluate(() => (window as unknown as { __previewStreams: string[] }).__previewStreams.length)).toBeGreaterThan(0);
  const firstStreamCount = await page.evaluate(() => (window as unknown as { __previewStreams: string[] }).__previewStreams.length);
  const url = await page.evaluate(() => (window as unknown as { __previewStreams: string[] }).__previewStreams[0]);
  expect(new URL(url).searchParams.getAll("event_deltas[]")).toEqual(["agent.message", "agent.thinking"]);
  const draft = page.getByLabel("Message to agent", { exact: true });
  await draft.fill("Keep my unsent request while this response changes.");
  const composer = page.getByRole("button", { name: "Send", exact: true });
  await expect(composer).toBeEnabled();
  await previewFrame(page, { type: "event_start", event: { id: "live-response", type: "agent.message" } });
  await previewFrame(page, { type: "event_delta", event_id: "live-response", delta: { type: "content_delta", index: 0, content: { type: "text", text: "Visible" } } });
  await expect(page.locator(".transcript-live-preview")).toHaveCount(0);
  await expect(composer).toBeEnabled();
  const running = { id: "live-running", type: "session.status_running", processed_at: stamp(200) };
  state.status = "running";
  state.history.push(running);
  // Idle keeps SSE subscribed (SESSION_STREAM_POLICY.idle.subscribeSse = true).
  // Let the existing aggregate poll observe the new committed status while
  // reusing that active subscription without remounting the draft.
  await page.clock.runFor(16_000);
  await expect(composer).toBeDisabled();
  await expect.poll(() => page.evaluate(() => (window as unknown as { __previewStreams: string[] }).__previewStreams.length)).toBe(firstStreamCount);
  await expect(draft).toHaveValue("Keep my unsent request while this response changes.");
  await previewFrame(page, { type: "event_start", event: { id: "live-response", type: "agent.message" } });
  await previewFrame(page, { type: "event_delta", event_id: "live-response", delta: { type: "content_delta", index: 0, content: { type: "text", text: "Visible" } } });
  const preview = page.locator(".transcript-live-preview");
  await expect(preview).toContainText("Visible");
  await expect(composer).toBeDisabled();
  await previewFrame(page, { type: "event_delta", event_id: "foreign", delta: { type: "content_delta", index: 0, content: { type: "text", text: "WRONG" } } });
  await previewFrame(page, { type: "event_delta", event_id: "live-response", delta: { type: "content_delta", index: 0, content: { type: "text", text: " partial" } } });
  await expect(preview).toContainText("Visible partial");
  await expect(preview).not.toContainText("WRONG");
  await expect(preview.getByRole("button", { name: "Copy response" })).toHaveCount(0);
  expect(state.history.some(event => event.id === "live-response")).toBe(false);
  const committed = { id: "live-response", type: "agent.message", processed_at: stamp(201), content: [{ type: "text", text: "Visible partial" }] };
  state.history.push(committed);
  await previewFrame(page, committed);
  await expect(preview).toHaveCount(0);
  const answer = page.locator('[data-role="assistant"]').filter({ hasText: "Visible partial" });
  await expect(answer).toHaveCount(1);
  await expect(answer.getByRole("button", { name: "Copy response", exact: true })).toHaveCount(1);
  await expect(draft).toHaveValue("Keep my unsent request while this response changes.");
  expect(state.writes).toEqual([]);
  await page.screenshot({ path: info.outputPath("committed-after-stream.png"), fullPage: true });
});

test("reconnect and error discard volatile text without replaying it", async ({ page }) => {
  // DT-PREVIEW P5 disconnect -> clear, reopen original source, ignore an orphan
  // delta; P6 next start -> new text; P7 committed error -> clear and retain its
  // actual error. Neither transport recovery nor preview creates new work.
  const state = await runtimeFixture(page);
  state.status = "running";
  await controlledPreviewTransport(page);
  await page.goto(`/w/default/sessions/${sid}`);
  const streamCount = () => page.evaluate(() => (window as unknown as { __previewStreams: string[] }).__previewStreams.length);
  await expect.poll(streamCount).toBeGreaterThan(0);
  await previewFrame(page, { type: "event_start", event: { id: "old-preview", type: "agent.message" } });
  const delta = (id: string, text: string) => ({ type: "event_delta", event_id: id, delta: { type: "content_delta", index: 0, content: { type: "text", text } } });
  await previewFrame(page, delta("old-preview", "Incomplete"));
  await expect(page.locator(".transcript-live-preview")).toContainText("Incomplete");
  const before = await streamCount();
  await previewFrame(page, null);
  await expect(page.locator(".transcript-live-preview")).toHaveCount(0);
  await expect.poll(streamCount).toBeGreaterThan(before);
  await previewFrame(page, delta("old-preview", " must not be replayed"));
  await expect(page.locator(".transcript-live-preview")).toHaveCount(0);
  await previewFrame(page, { type: "event_start", event: { id: "next-preview", type: "agent.message" } });
  await previewFrame(page, delta("next-preview", "New partial"));
  await expect(page.locator(".transcript-live-preview")).toContainText("New partial");
  await previewFrame(page, { id: "live-error", type: "session.error", processed_at: stamp(201), error: { type: "unknown_error", message: "The provider stopped this response.", retry_status: { type: "exhausted" } } });
  await expect(page.locator(".transcript-live-preview")).toHaveCount(0);
  await expect(page.getByText("The provider stopped this response.", { exact: true })).toBeVisible();
  expect(state.writes).toEqual([]);
});

test("long history, exact inspection and Back/reload share one activity surface", async ({ page }, info) => {
  // R1 >50 events + late terminal fact -> complete report and no stale Stop.
  // R2 inspect/filter/Back/reload -> same event identity, closed generic details,
  // one task heading, no mutation. R3 paired model span + 3s commit gap ->
  // unknown provider latency; the commit gap must not appear as request time.
  const state = await runtimeFixture(page);
  await page.goto(`/w/default/sessions/${sid}`);
  await expect(page.locator(".entity-title")).toHaveText("Review the release checklist");
  await expect(page.locator("h1")).toHaveCount(1);
  await expect(page.getByText("Latest evidence is retained after page two.", { exact: true })).toBeVisible();
  await expect(page.getByRole("button", { name: "Stop run", exact: true })).toHaveCount(0);
  const navigation = page.getByRole("navigation", { name: "Session views" });
  await expect(navigation.getByRole("link")).toHaveCount(3);
  await expect(page.locator(".session-detail-aside")).toHaveCount(0);
  await navigation.getByRole("link", { name: "Trace", exact: true }).click();
  const request = page.locator(".trace-request");
  await expect(request.locator("summary")).toContainText("Timing not recorded");
  await expect(request.locator("summary")).not.toContainText("3.00s");
  await request.locator("summary").click();
  await page.getByRole("link", { name: "Link to event request-end", exact: true }).click();
  await expect(page).toHaveURL(/view=activity&event=request-end/);
  await expect(page.getByRole("dialog", { name: "Event details" })).toContainText("request-end");
  await page.reload();
  await expect(page.getByRole("dialog", { name: "Event details" })).toContainText("request-end");
  await page.getByRole("dialog").getByRole("button", { name: "Close", exact: true }).click();
  await navigation.getByRole("link", { name: "Conversation", exact: true }).click();
  await page.getByLabel("Message to agent", { exact: true }).fill("Keep this unsent follow-up while I inspect the run.");
  await navigation.getByRole("link", { name: "Trace", exact: true }).click();
  await expect(page.locator(".trace-tool-summary")).toHaveAttribute("open", "");
  await expect(page.locator(".trace-tool-table")).toContainText("crm · search");
  await expect(page.locator(".trace-tool-table")).toContainText("docs · search");
  // R18 a diagnostic names an MCP tool -> inspect the exact call and result,
  // with its readable name/source visible before opening raw technical JSON.
  await page.locator(".trace-tool-table").getByRole("link", { name: "docs · search" }).click();
  const toolDetails = page.getByRole("dialog", { name: "Event details" });
  await expect(toolDetails.getByRole("heading", { name: "search", exact: true })).toBeVisible();
  await expect(toolDetails).toContainText("MCP · docs");
  await expect(toolDetails).toContainText("The document source is unavailable");
  await toolDetails.getByRole("button", { name: "Close", exact: true }).click();
  const filterGroup = page.getByRole("group", { name: "Show activity" });
  await filterGroup.getByRole("button", { name: /^Errors\b/ }).click();
  await expect(filterGroup.getByRole("button", { name: /^Errors\b/ })).toHaveAttribute("aria-pressed", "true");
  await expect(page.locator("#event-docs-result")).toBeVisible();
  await expect(page.locator("#event-history-1")).toHaveCount(0);
  await page.goBack();
  await expect(filterGroup.getByRole("button", { name: /^All activity\b/ })).toHaveAttribute("aria-pressed", "true");
  await expect(page.getByRole("link", { name: "Link to event history-1", exact: true })).toBeVisible();
  await navigation.getByRole("link", { name: "Conversation", exact: true }).click();
  await expect(page.getByLabel("Message to agent", { exact: true })).toHaveValue("Keep this unsent follow-up while I inspect the run.");
  await navigation.getByRole("link", { name: "Trace", exact: true }).click();
  await page.screenshot({ path: info.outputPath("activity-workbench.png"), fullPage: true });
  expect(state.reads.some(path => path.includes("page=root+%2F+tail"))).toBe(true);
  expect(state.writes).toEqual([]);
});

test("child history stays complete and its stop cannot affect the parent", async ({ page }) => {
  // R4 >100 child events -> retained last result using the SAME Trace renderer.
  // R5 missing usage -> unknown; idle/terminated are neutral lifecycle states.
  // R6 explicit Stop -> only the selected child archive, no parent/new-run call.
  const state = await runtimeFixture(page);
  await page.goto(`/w/default/sessions/${sid}?view=collaboration`);
  await page.getByRole("navigation", { name: "Execution threads" }).getByRole("link", { name: /Release reviewer/ }).last().click();
  await expect(page).toHaveURL(/view=activity&thread=child-one/);
  await expect(page.getByText("The complete child report is available.", { exact: true })).toBeVisible();
  const child = page.getByRole("region", { name: "Release reviewer" });
  await expect(child).toContainText("Tokens — in · — out");
  await child.getByRole("button", { name: "Stop", exact: true }).click();
  await page.getByRole("button", { name: "Stop child run", exact: true }).click();
  await expect(child.getByRole("button", { name: "Stop", exact: true })).toHaveCount(0);
  await expect(child.locator('.ui-status-pill[data-tone="danger"]')).toHaveCount(0);
  expect(state.writes).toEqual([`${origin}/threads/child-one/archive`]);
});

test("a foreign child selection remains visible without fetching or substituting another thread", async ({ page }) => {
  // R7 foreign coordinate -> explicit missing state, unchanged URL, no child
  // events request or action. Parent history remains independent and readable.
  const state = await runtimeFixture(page);
  await page.goto(`/w/default/sessions/${sid}?view=activity&thread=foreign&event=foreign-event`);
  await expect(page.getByText("This child run is not available in this Session. Keep its original identity and refresh the roster.")).toBeVisible();
  await expect(page).toHaveURL(/thread=foreign&event=foreign-event/);
  expect(state.reads.some(path => path.includes("threads/foreign"))).toBe(false);
  expect(state.writes).toEqual([]);
});

test("an unavailable history continuation cannot publish a partial ready state", async ({ page }) => {
  // R10 page1 succeeds + page2 fails -> no partial report or message admission;
  // R11 the original read recovers -> complete history, no new work command.
  const state = await runtimeFixture(page);
  state.failTail = true;
  await page.goto(`/w/default/sessions/${sid}`);
  await expect(page.getByRole("alert")).toContainText("A dependency is temporarily unavailable.");
  await page.getByRole("alert").getByText("Diagnostic details", { exact: true }).click();
  await expect(page.getByText("History continuation unavailable", { exact: true })).toBeVisible();
  const composer = page.getByLabel("Message to agent", { exact: true });
  await composer.fill("Keep this draft while its history is repaired.");
  await composer.press("Enter");
  await expect(page.getByRole("button", { name: "Send", exact: true })).toBeDisabled();
  await expect(page.getByText("Latest evidence is retained after page two.", { exact: true })).toHaveCount(0);
  state.failTail = false;
  await page.getByRole("button", { name: "Retry history", exact: true }).click();
  await expect(page.getByText("Latest evidence is retained after page two.", { exact: true })).toBeVisible();
  await expect(composer).toHaveValue("Keep this draft while its history is repaired.");
  expect(state.writes).toEqual([]);
});

test("a live frame cannot admit input before complete history is observed", async ({ page }) => {
  // R20 aggregate idle + one live frame + blocked cursor tail -> the preview
  // may appear or be withheld, but the missing tail cannot admit the draft.
  // R21 the exact full observation completes -> show both history pages and
  // admit the same draft; a stream cache update cannot certify the prefix.
  const state = await runtimeFixture(page);
  state.stream = `event: agent.message\ndata: ${JSON.stringify({ id: "history-0", type: "agent.message", processed_at: stamp(1), content: [{ type: "text", text: "Earlier evidence 0" }] })}\n\n`;
  let release = () => {};
  let tailRequested = false;
  const tail = new Promise<void>(resolve => { release = resolve; });
  await page.route("**/v1/**", async route => {
    const url = new URL(route.request().url());
    if (logicalApiPath(url.href) === `${origin}/events` && url.searchParams.has("page")) {
      tailRequested = true;
      await tail;
    }
    await route.fallback();
  });
  try {
    await page.goto(`/w/default/sessions/${sid}`);
    await expect.poll(() => tailRequested).toBe(true);
    await expect(page.getByText("Latest evidence is retained after page two.", { exact: true })).toHaveCount(0);
    const input = page.getByLabel("Message to agent", { exact: true });
    await input.fill("Retain this until the history is complete.");
    await expect(page.getByRole("button", { name: "Send", exact: true })).toBeDisabled();
    release();
    await expect(page.getByText("Earlier evidence 0", { exact: true })).toBeVisible();
    await expect(page.getByText("Latest evidence is retained after page two.", { exact: true })).toBeVisible();
    await expect(input).toHaveValue("Retain this until the history is complete.");
    await expect(page.getByRole("button", { name: "Send", exact: true })).toBeEnabled();
    expect(state.writes).toEqual([]);
  } finally { release(); }
});

test("long activity renders a bounded window while old deep links and earlier history stay reachable", async ({ page }) => {
  // R12 complete history >200 groups -> bounded initial DOM, explicit older
  // disclosure. R13 a selected old event remains reachable without silently
  // replacing it or treating the visual window as the full history.
  const state = await runtimeFixture(page, 260);
  await page.goto(`/w/default/sessions/${sid}?view=activity`);
  await expect(page.getByRole("button", { name: "Show earlier activity" })).toBeVisible();
  await expect(page.locator("#event-history-1")).toHaveCount(0);
  await page.getByRole("button", { name: "Show earlier activity" }).click();
  await expect(page.locator("#event-history-1")).toBeVisible();
  await page.goto(`/w/default/sessions/${sid}?view=trace&event=history-1`);
  await expect(page.getByRole("dialog", { name: "Event details" })).toContainText("history-1");
  await page.getByRole("dialog").getByRole("button", { name: "Close", exact: true }).click();
  await expect(page.locator("#event-history-1")).toBeVisible();
  expect(state.writes).toEqual([]);
});

test("a failed submission restores exact input and explicit retry keeps the original request identity", async ({ page }) => {
  // R15 transport outcome unknown -> shared submitted-draft recovery restores
  // exact multiline input; no automatic retry. R16 explicit same-input retry
  // -> the original SessionLog idempotency key, never a second work identity.
  const state = await runtimeFixture(page);
  state.submitUnavailable = true;
  await page.goto(`/w/default/sessions/${sid}`);
  await expect(page.getByText("Latest evidence is retained after page two.", { exact: true })).toBeVisible();
  const draft = "  Review this exact checklist.\nKeep its indentation and final newline.\n";
  const input = page.getByLabel("Message to agent", { exact: true });
  await input.fill(draft);
  await page.getByRole("button", { name: "Send", exact: true }).click();
  await expect(input).toHaveValue(draft);
  expect(state.writes).toEqual([`${origin}/events`]);
  await page.getByRole("button", { name: "Send", exact: true }).click();
  await expect.poll(() => state.submitKeys.length).toBe(2);
  await expect(input).toHaveValue(draft);
  expect(state.submitKeys[0]).toMatch(/^session-events-/);
  expect(state.submitKeys[1]).toBe(state.submitKeys[0]);
  expect(state.submitBodies).toEqual(Array.from({ length: 2 }, () => ({ events: [{ type: "user.message", content: [{ type: "text", text: draft }] }] })));
});

test("outcome authoring acknowledges criteria without implying an evaluation result", async ({ page }) => {
  // C1 valid criteria submitted through the original SessionLog; C2 command
  // acknowledged; C3 no evaluation has been committed. R22 -> criteria copy,
  // exact receipt collapsed, no score/success claim and only one inbound event.
  // The companion pending-tool test owns interrupt acknowledgement/settlement;
  // this controlled projection proves UI semantics, not provider grading.
  const state = await runtimeFixture(page);
  let body: unknown;
  await page.route("**/v1/**", async route => {
    if (route.request().method() !== "POST" || logicalApiPath(route.request().url()) !== `${origin}/events`) return route.fallback();
    state.writes.push(`${origin}/events`); body = route.request().postDataJSON();
    const submitted = (body as { events: object[] }).events[0];
    await route.fulfill({ json: { data: [{ ...submitted, id: "criteria-acknowledged", processed_at: stamp(90) }] } });
  });
  await page.goto(`/w/default/sessions/${sid}`);
  await expect(page.getByText("Latest evidence is retained after page two.", { exact: true })).toBeVisible();
  await page.getByText("More actions", { exact: true }).click();
  // UI1: shared decorative icons must not become glyphs in the accessible
  // action name. The exact-name RED exposed the former Unicode prefix.
  for (const name of ["Define outcome", "Rename", "Archive"]) {
    const action = page.getByRole("button", { name, exact: true });
    await expect(action).toBeVisible();
    await expect(action.locator("svg")).toHaveAttribute("aria-hidden", "true");
  }
  await page.getByRole("button", { name: "Define outcome", exact: true }).click();
  const dialog = page.getByRole("dialog", { name: "Define an outcome", exact: true });
  await dialog.getByRole("textbox", { name: /Deliverable/ }).fill("Review the release checklist");
  await dialog.getByRole("textbox", { name: /Grading rubric/ }).fill("Identify missing evidence");
  await dialog.getByRole("button", { name: "Define outcome", exact: true }).click();
  await expect(dialog).toHaveCount(0);
  await expect(page.getByText("Outcome criteria received. Evaluation results will appear in Usage.", { exact: true })).toBeVisible();
  const receipt = page.locator("details").filter({ has: page.getByText("Command receipt", { exact: true }) });
  await expect(receipt).not.toHaveAttribute("open");
  await receipt.locator("summary").click();
  await expect(receipt).toContainText("user.define_outcome · criteria-acknowledged");
  expect(body).toEqual({ events: [{ type: "user.define_outcome", description: "Review the release checklist", rubric: { type: "text", content: "Identify missing evidence" }, max_iterations: 3 }] });
  expect(state.writes).toEqual([`${origin}/events`]);
});

for (const locale of ["en", "zh", "ja", "ar"] as const) for (const theme of ["light", "dark"] as const) {
  test(`${locale} ${theme} keeps technical details on demand without losing task or unknown usage`, async ({ page }, info) => {
    // R8 locale x theme x desktop/touch: one title and3 primary views; inspector
    // opens explicitly and closes by keyboard; missing output tokens stay unknown.
    // R9 opening configuration/usage never writes, publishes, or dispatches work.
    const state = await runtimeFixture(page);
    const catalog: Record<string, string> = { en, zh, ja, ar }[locale];
    const t = (key: string) => catalog[key] ?? key;
    await page.addInitScript(value => localStorage.setItem("awaken.console.locale", value), locale);
    await page.emulateMedia({ colorScheme: theme, reducedMotion: "reduce" });
    await page.goto(`/w/default/sessions/${sid}`);
    await expect(page.getByText("Latest evidence is retained after page two.", { exact: true })).toBeVisible();
    // R17 app direction does not reorder authored English content in RTL.
    const reportDirection = await page.locator('.ui-chat-message [dir="auto"]').filter({ hasText: "Latest evidence is retained after page two." }).evaluate(element => getComputedStyle(element).direction);
    expect(reportDirection).toBe("ltr");
    await expect(page.getByRole("navigation", { name: t("Session views") }).getByRole("link")).toHaveCount(3);
    await expect(page.getByRole("heading", { name: t("Effective configuration"), exact: true })).toHaveCount(0);
    const configuration = await openSessionDetails(page, t("Configuration"));
    await expect(configuration).toContainText("Release reviewer");
    await expect(configuration).toContainText(t("revision") + " 3");
    // Configuration is a section of the Trace tab, not a menu or a drawer.
    await expect(page.getByRole("menuitem")).toHaveCount(0);
    const usage = await openSessionDetails(page, t("Usage"));
    await expect(usage).toContainText(`${t("Tokens")} 0 ${t("in")} · — ${t("out")}`);
    await page.keyboard.press("Escape");
    expect(await page.evaluate(() => document.documentElement.scrollWidth <= innerWidth)).toBe(true);
    // R14 locale/theme/viewport -> primary composer remains outside the
    // fixed Assistant footprint. Mere DOM visibility missed the RTL overlap.
    const send = page.getByRole("button", { name: t("Send"), exact: true });
    const sendBox = await send.boundingBox();
    // R19 the SAME Assistant entry lives in top chrome across languages and
    // themes; no floating hit area may obscure another task control.
    const assistant = page.locator(".topbar").getByRole("button", { name: t("Console Assistant"), exact: true });
    await expect(assistant).toHaveCount(1);
    const assistantBox = await assistant.boundingBox();
    expect(sendBox).not.toBeNull();
    expect(assistantBox).not.toBeNull();
    expect(sendBox!.y + sendBox!.height).toBeLessThanOrEqual(page.viewportSize()!.height);
    const overlap = Math.min(sendBox!.x + sendBox!.width, assistantBox!.x + assistantBox!.width) > Math.max(sendBox!.x, assistantBox!.x)
      && Math.min(sendBox!.y + sendBox!.height, assistantBox!.y + assistantBox!.height) > Math.max(sendBox!.y, assistantBox!.y);
    expect(overlap).toBe(false);
    await page.screenshot({ path: info.outputPath(`runtime-${locale}-${theme}.png`), fullPage: true });
    expect(state.writes).toEqual([]);
    // R20 locale/theme + idle -> no working indicator; a new canonical running
    // event -> visible, readable thinking text. The original light tinted pill
    // used brand accent text (3.63:1); both themes must meet the unchanged WCAG
    // color-contrast rule, including a narrow RTL/translated presentation.
    await expect(page.locator(".agent-working")).toHaveCount(0);
    state.status = "running";
    state.history = [...state.history, { id: "thinking-running", type: "session.status_running", processed_at: stamp(900) }];
    await page.setViewportSize({ width: locale === "en" || locale === "ja" ? 1440 : 390, height: 900 });
    await page.goto(`/w/default/sessions/${sid}`);
    await expect(page.locator(".agent-working")).toBeVisible();
    const thinkingAudit = await new AxeBuilder({ page }).include(".agent-working").withRules("color-contrast").analyze();
    expect(thinkingAudit.violations).toEqual([]);
    expect(state.writes).toEqual([]);
  });
}
