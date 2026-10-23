import { expect, test } from "@playwright/test";
import type { UIMessage } from "ai";
import { previewFixture } from "./authoring-fixture";

const sseFrames = (events: object[], aiSdk: boolean) =>
  events.map(event => `data: ${JSON.stringify(event)}\n\n`).join("") + (aiSdk ? "data: [DONE]\n\n" : "");
const aiSdkSse = { "content-type": "text/event-stream", "x-vercel-ai-ui-message-stream": "v1" };

for (const protocol of ["ai-sdk", "ag-ui"] as const) {
  for (const status of [202, 204, 403] as const) {
    test(`${protocol} Stop ${status === 202 ? "closes" : "keeps"} its SDK stream on HTTP ${status}`, async ({ page }) => {
      // DT-STOP-UI S1 one admitted preview plus a submitted SDK request -> Stop
      // sends the exact protocol DELETE. S2 202 with the bound Session receipt
      // -> local abort; S3 old 204 or 403 -> visible error, stream still attached,
      // same Session. Protocol switching/new previews
      // cannot hide a pending request. Controlled HTTP proves browser ordering;
      // the existing backend cancellation tests own physical termination.
      let release!: () => void;
      const held = new Promise<void>(resolve => { release = resolve; });
      const { state, stats } = await previewFixture(page, {
        stop: route => {
          if (status === 202) return route.fulfill({ status, json: { id: "controlled-stop", thread_id: "controlled-preview-session" } });
          if (status === 204) return route.fulfill({ status });
          return route.fulfill({ status, json: { error: { message: "refused" } } });
        },
        run: async route => { await held; await route.fulfill({ status: 503, body: "The controlled request has ended." }); },
      });
      try {
        await page.goto("/w/default/agents/entry-reviewer?view=test");
        await page.getByRole("button", { name: "Start preview", exact: true }).click();
        const protocols = page.getByRole("group", { name: "Preview protocol", exact: true });
        if (protocol === "ag-ui") await protocols.getByRole("button", { name: "AG-UI", exact: true }).click();
        const composer = page.getByRole("textbox", { name: protocol === "ai-sdk" ? "Message to agent" : "Message to agent over AG-UI", exact: true });
        await composer.fill("Inspect one customer record."); await composer.press("Enter");
        await expect.poll(() => stats.runRequests).toBe(1);
        await expect(protocols.getByRole("button", { name: protocol === "ai-sdk" ? "AG-UI" : "AI SDK", exact: true })).toBeDisabled();
        const stop = page.getByRole("button", { name: "Stop generation", exact: true });
        await stop.click();
        await expect.poll(() => stats.stops.length).toBe(1);
        expect(stats.stops[0]).toMatch(new RegExp(`^/v1/${protocol}/threads/[^/]+/runs$`));
        if (status !== 202) {
          const notice = page.getByRole("alert").filter({ hasText: "Stop was not confirmed" });
          await expect(notice.getByText("Stop was not confirmed", { exact: true })).toBeVisible();
          await notice.getByText("Diagnostic details", { exact: true }).click();
          await expect(page.getByText("Stop was not confirmed. Keep observing the original Session and retry the stop request.", { exact: true })).toBeVisible();
          await expect(stop).toBeVisible();
        } else await expect(stop).toHaveCount(0);
        expect(stats.sessions).toBe(1); expect(stats.runRequests).toBe(1); expect(state.writes).toEqual([]);
      } finally { release?.(); }
    });
  }

  test(`${protocol} renews expired access on the original preview`, async ({ page }) => {
    // DT-RENEW-UI E1 expired initial grant -> mint replacement with the same
    // Session/external Thread; E2 switching protocol -> reuse that capability;
    // E3 a person can send after renewal. No second Session or model POST is
    // hidden inside setup. This is controlled browser evidence, not provider IO.
    const { state, stats } = await previewFixture(page, {
      token: count => ({ access_token: count === 1 ? "expired-inert-grant" : "renewed-inert-grant", // awaken-allow(secret): inert controlled browser grant
        expires_at: count === 1 ? "2000-01-01T00:00:00Z" : "2099-01-01T00:00:00Z" }),
    });
    await page.goto("/w/default/agents/entry-reviewer?view=test");
    await page.getByRole("button", { name: "Start preview", exact: true }).click();
    if (protocol === "ag-ui") await page.getByRole("group", { name: "Preview protocol", exact: true }).getByRole("button", { name: "AG-UI", exact: true }).click();
    const composer = page.getByRole("textbox", { name: protocol === "ai-sdk" ? "Message to agent" : "Message to agent over AG-UI", exact: true });
    await expect(composer).toBeVisible();
    await expect.poll(() => stats.grants.length).toBe(2);
    expect(stats.grants[1]).toEqual(stats.grants[0]);
    expect(stats.grants[1]).toMatchObject({ thread_bindings: [{ managed_session_id: "controlled-preview-session" }] });
    expect(stats.reads.every(read => read.authorization === "Bearer renewed-inert-grant")).toBe(true);
    expect(stats.sessions).toBe(1); expect(stats.runRequests).toBe(0); expect(state.writes).toEqual([]);
  });

  test(`${protocol} retries a failed history read while retaining the unsent task`, async ({ page }) => {
    // DT-HISTORY H1 same Session has an unsent draft; a method round trip
    // starts a GET. H2 read failure -> explicit retry, draft retained, submit
    // blocked. H3 retry -> same Thread GET, no Session/Run/credential write.
    let armed = false;
    const recoveryStatuses: number[] = [];
    const { stats } = await previewFixture(page, { history: route => {
      const method = route.request().url().includes("/ai-sdk/") ? "ai-sdk" : "ag-ui";
      // The failure cause is the operator's method round-trip after entering
      // a draft, not an incidental GET count (StrictMode/cancelled reads may
      // re-observe the initial history). Only the explicit recovery is counted.
      if (armed && method === protocol) {
        const status = recoveryStatuses.length === 0 ? 503 : 200;
        recoveryStatuses.push(status);
        if (status === 503) return route.fulfill({ status, json: { error: { message: "Controlled read failure" } } });
      }
      return route.fulfill({ json: { items: [] } });
    } });
    await page.goto("/w/default/agents/entry-reviewer?view=test");
    await page.getByRole("button", { name: "Start preview", exact: true }).click();
    const methods = page.getByRole("group", { name: "Preview protocol", exact: true });
    const choose = (value: string) => methods.getByRole("button", { name: value, exact: true }).click();
    if (protocol === "ag-ui") await choose("AG-UI");
    const name = protocol === "ai-sdk" ? "Message to agent" : "Message to agent over AG-UI";
    await page.getByRole("textbox", { name, exact: true }).fill("Keep my unsent integration task.");
    armed = true;
    await choose(protocol === "ai-sdk" ? "AG-UI" : "AI SDK");
    await choose(protocol === "ai-sdk" ? "AI SDK" : "AG-UI");
    await expect(page.getByText("Session history is unavailable", { exact: true })).toBeVisible();
    await page.getByRole("button", { name: "Retry history read", exact: true }).click();
    await expect(page.getByRole("textbox", { name, exact: true })).toHaveValue("Keep my unsent integration task.");
    await expect(page.getByRole("textbox", { name, exact: true })).toBeEnabled();
    expect(recoveryStatuses).toEqual([503, 200]); expect(stats.sessions).toBe(1); expect(stats.runRequests).toBe(0); expect(stats.grants).toHaveLength(1);
  });
}

for (const protocol of ["ai-sdk", "ag-ui"] as const) for (const failure of protocol === "ai-sdk" ? ["network", "partial"] : ["network"]) {
  test(`${protocol} ${failure} retry reads first and retains the original operation identity`, async ({ page }) => {
    // DT-UNKNOWN U1 transport loss or partial AI stream -> retain original
    // input identity (AG-UI also its runId/state). U2 person edits next draft
    // and explicitly retries -> read original history first, then replay the
    // original SDK request, never send the new draft or create another Session.
    // U3 AI SDK may read committed history and observe the Run automatically.
    // A 204 with empty or older-only history leaves the original input intact.
    // AG-UI performs neither automatic observation nor an extra history read.
    // Both methods retain this view until explicit original-intent recovery;
    // the later draft stays editable, while method/new-preview controls hold.
    // U4 only POST2 represents a committed successful answer: its later history
    // read returns the same original authored input and committed SSE answer,
    // never an empty transcript that would erase that known success. U5 the
    // official AI SDK7 edit adds only messageId controls; removing exactly
    // those controls must leave every authored field and envelope unchanged.
    // Known finish releases both method/new-preview controls in either protocol.
    const operations: any[] = [], order: string[] = [];
    let committedMessages: unknown[] = [];
    const recoveredText = "Recovered original request.";
    const { stats } = await previewFixture(page, {
      history: route => { order.push("read"); return route.fulfill({ json: { items: committedMessages } }); },
      observe: route => { order.push("observe"); return route.fulfill({ status: 204 }); },
      run: route => {
        const body = route.request().postDataJSON(); operations.push(body); order.push("run");
        if (operations.length === 1 && failure === "network") return route.abort("failed");
        if (operations.length === 1 && failure === "partial") committedMessages = [
          { id: "older-user", role: "user", parts: [{ type: "text", text: "A different committed turn." }] },
        ];
        const events = protocol === "ai-sdk" ? [
          { type: "start", messageId: "assistant-result" }, { type: "text-start", id: "text" },
          { type: "text-delta", id: "text", delta: operations.length === 1 ? "Unconfirmed partial answer." : recoveredText },
          ...(operations.length === 1 ? [{ type: "error", errorText: "Controlled interrupted stream" }]
            : [{ type: "text-end", id: "text" }, { type: "finish" }]),
        ] : [
          { type: "RUN_STARTED", threadId: body.threadId, runId: body.runId },
          { type: "TEXT_MESSAGE_START", messageId: "answer", role: "assistant" },
          { type: "TEXT_MESSAGE_CONTENT", messageId: "answer", delta: recoveredText },
          { type: "TEXT_MESSAGE_END", messageId: "answer" }, { type: "RUN_FINISHED", threadId: body.threadId, runId: body.runId },
        ];
        // The successful authoritative tail is already committed when emitted.
        // Until this second run, every read still returns the genuinely empty
        // unknown-outcome history; no request identity is inferred from GET.
        if (operations.length === 2) committedMessages = [
          ...structuredClone(operations[0].messages),
          protocol === "ai-sdk"
            ? { id: "assistant-result", role: "assistant", parts: [{ type: "text", text: recoveredText }] }
            : { id: "answer", role: "assistant", content: recoveredText },
        ];
        return route.fulfill({
          headers: protocol === "ai-sdk" ? aiSdkSse : { "content-type": "text/event-stream" },
          body: sseFrames(events, protocol === "ai-sdk"),
        });
      },
    });
    await page.goto("/w/default/agents/entry-reviewer?view=test");
    await page.getByRole("button", { name: "Start preview", exact: true }).click();
    if (protocol === "ag-ui") await page.getByRole("group", { name: "Preview protocol", exact: true }).getByRole("button", { name: "AG-UI", exact: true }).click();
    const composer = page.getByRole("textbox", { name: protocol === "ai-sdk" ? "Message to agent" : "Message to agent over AG-UI", exact: true });
    await composer.fill("Check the original customer record."); await composer.press("Enter");
    const notice = page.getByRole("alert").filter({ hasText: "Preview failed" });
    await expect(notice).toBeVisible();
    await composer.fill("Keep this next task as a draft.");
    const firstRun = order.indexOf("run");
    expect(firstRun).toBeGreaterThanOrEqual(0);
    const observation = protocol === "ai-sdk" ? ["read", "observe"] : [];
    expect(order.slice(firstRun + 1)).toEqual(observation);
    await expect(page.getByRole("log", { name: protocol === "ai-sdk" ? "Preview conversation" : "AG-UI preview conversation", exact: true })
      .getByText("Check the original customer record.", { exact: true })).toBeVisible();
    await expect(page.getByRole("group", { name: "Preview protocol", exact: true }).getByRole("button", { name: protocol === "ai-sdk" ? "AG-UI" : "AI SDK", exact: true })).toBeDisabled();
    await expect(page.getByRole("button", { name: "New preview", exact: true })).toBeDisabled();
    await notice.getByRole("button", { name: "Retry original request", exact: true }).click();
    await expect(page.getByText(recoveredText, { exact: true })).toBeVisible();
    await expect(composer).toHaveValue("Keep this next task as a draft.");
    expect(operations).toHaveLength(2);
    if (protocol === "ai-sdk") {
      const { messages: originalMessages, ...originalEnvelope } = operations[0];
      const { messages: replayMessages, messageId, ...replayEnvelope } = operations[1];
      expect(originalEnvelope).not.toHaveProperty("messageId");
      expect(messageId).toBe(originalMessages.at(-1).id);
      expect(replayEnvelope).toStrictEqual(originalEnvelope);
      expect(replayMessages).toHaveLength(originalMessages.length);
      replayMessages.forEach((message: Record<string, unknown>, index: number) => {
        const { messageId: editedMessageId, ...authoredMessage } = message;
        expect(originalMessages[index]).not.toHaveProperty("messageId");
        expect(editedMessageId).toBe(originalMessages[index].id);
        // Only the SDK's explicit edit control is removed. Extra/lost authored
        // fields (including metadata), changed text or ids still fail deeply.
        expect(authoredMessage).toStrictEqual(originalMessages[index]);
      });
    } else {
      expect(operations[1].messages).toStrictEqual(operations[0].messages);
      expect(operations[1].runId).toBe(operations[0].runId);
      expect(operations[1].state).toStrictEqual(operations[0].state);
      expect(operations[1]).toStrictEqual(operations[0]);
    }
    const secondRun = order.indexOf("run", firstRun + 1);
    expect(secondRun).toBeGreaterThan(firstRun);
    // Recovery must read then replay exactly once. A known-success history
    // refresh after POST2 is legitimate and is outside this unknown interval.
    expect(order.slice(firstRun + 1, secondRun + 1)).toStrictEqual([...observation, "read", "run"]);
    expect(stats.sessions).toBe(1); expect(stats.grants).toHaveLength(1);
    await expect(page.getByRole("group", { name: "Preview protocol", exact: true }).getByRole("button", { name: protocol === "ai-sdk" ? "AG-UI" : "AI SDK", exact: true })).toBeEnabled();
    await expect(page.getByRole("button", { name: "New preview", exact: true })).toBeEnabled();
  });
}

for (const currentIsCommitted of [true, false]) {
  test(`AI SDK observes an active Run with ${currentIsCommitted ? "the original committed input" : "only an older committed prefix"}`, async ({ page }) => {
    // DT-OBSERVE: O1 initial history exists but idle observation is held ->
    // composer stays disabled; 204 releases it without another history read.
    // O2 POST loses a partial stream and history proves the exact input ->
    // canonical prefix replaces the partial, 200 replays the answer once.
    // O3 POST transport drops before the input is committed -> 200 uses the
    // older cursor while retaining the current SDK input. O4 a first history
    // refresh after the successful finish still lacks that input -> keep the
    // SDK transcript until the current Session's history contains it.
    // Both paths do exactly one POST.
    const older: UIMessage = { id: "older-input", role: "user", parts: [{ type: "text", text: "An older task." }] };
    const originalText = "Inspect this original task.";
    const partial = "An unconfirmed prefix.";
    const result = "The original task completed once.";
    let original: UIMessage | undefined;
    let history = [older];
    const observations: (string | null)[] = [];
    let releaseIdle!: () => void;
    let releaseActive!: () => void;
    const idle = new Promise<void>(resolve => { releaseIdle = resolve; });
    const active = new Promise<void>(resolve => { releaseActive = resolve; });
    const { stats } = await previewFixture(page, {
      history: route => route.fulfill({ json: { items: history } }),
      run: route => {
        original = (route.request().postDataJSON() as { messages: UIMessage[] }).messages.at(-1);
        if (!original || !currentIsCommitted) return route.abort("failed");
        history = [older, original];
        return route.fulfill({ headers: aiSdkSse, body: sseFrames([
          { type: "start" }, { type: "text-start", id: "partial" },
          { type: "text-delta", id: "partial", delta: partial },
          { type: "error", errorText: "Controlled interruption" },
        ], true) });
      },
      observe: async route => {
        observations.push(new URL(route.request().url()).searchParams.get("after"));
        const input = original;
        if (!input) {
          await idle;
          return route.fulfill({ status: 204 });
        }
        await active;
        if (currentIsCommitted) {
          history = [older, input, { id: "committed-answer", role: "assistant", parts: [{ type: "text", text: result }] }];
        }
        return route.fulfill({ headers: aiSdkSse, body: sseFrames([
          { type: "start" }, { type: "text-start", id: "answer" },
          { type: "text-delta", id: "answer", delta: result }, { type: "text-end", id: "answer" },
          { type: "finish", finishReason: "stop" },
        ], true) });
      },
    });
    try {
      await page.goto("/w/default/agents/entry-reviewer?view=test");
      await page.getByRole("button", { name: "Start preview", exact: true }).click();
      const composer = page.getByRole("textbox", { name: "Message to agent", exact: true });
      const transcript = page.getByRole("log", { name: "Preview conversation", exact: true });
      await expect.poll(() => observations).toEqual([older.id]);
      await expect(composer).toBeDisabled();
      const initialReads = stats.reads.length;
      releaseIdle();
      await composer.fill(originalText);
      await expect(composer).toHaveValue(originalText);
      expect(stats.reads).toHaveLength(initialReads);
      await composer.press("Enter");
      await expect.poll(() => observations).toHaveLength(2);
      expect(observations).toEqual([older.id, currentIsCommitted ? original?.id : older.id]);
      await expect(transcript.getByText(originalText, { exact: true })).toHaveCount(1);
      if (currentIsCommitted) await expect(transcript.getByText(partial, { exact: true })).toHaveCount(0);
      const refreshed = page.waitForResponse(response => response.request().method() === "GET"
        && new URL(response.url()).pathname.endsWith("/messages"));
      releaseActive();
      await refreshed;
      await expect(composer).toBeEditable();
      await expect(transcript.getByText(result, { exact: true })).toHaveCount(1);
      await expect(page.getByRole("button", { name: "New preview", exact: true })).toBeEnabled();
      await expect(transcript.getByText(originalText, { exact: true })).toHaveCount(1);
      expect(observations).toHaveLength(2);
      expect(stats.runRequests).toBe(1);
      expect(stats.sessions).toBe(1);
    } finally {
      releaseIdle();
      releaseActive();
    }
  });
}
