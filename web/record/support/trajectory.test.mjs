import assert from "node:assert/strict";
import test from "node:test";
import http from "node:http";
import { mkdtempSync, readFileSync, rmSync, statSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { chromium } from "@playwright/test";
import { closeHttpServer } from "../../../e2e/http_server.mjs";
import { TRAJECTORY_SCHEMA, assertPermittedContent, validateTrajectory, replaySelection, installTrajectoryCapture, installTrajectoryReplay } from "./trajectory.mjs";

const api = "a".repeat(64);
const command = { events: [{ type: "user.message", content: [{ type: "text", text: "Summarize this workshop." }] }] };
function fixture() {
  return { schema: TRAJECTORY_SCHEMA, source: { api_contract_sha256: api, story: "example" }, complete: true,
    checkpoints: [{ path: "/w/default/sessions/sesn_1", text: "Recorded workshop answer." }], entries: [
      { kind: "request", id: 1, method: "GET", path: "/v1/sessions/sesn_1/events/stream", at_ms: 0 },
      { kind: "response", id: 1, status: 200, content_type: "text/event-stream", stream: true, at_ms: 1 },
      { kind: "request", id: 2, method: "POST", path: "/v1/sessions/sesn_1/events", body: JSON.stringify(command), at_ms: 10 },
      { kind: "response", id: 2, status: 200, content_type: "application/json", body: "{}", at_ms: 11 },
      { kind: "chunk", id: 1, data: "event: agent.message\ndata: {}\n\n", at_ms: 12 },
    ] };
}

test("trajectory lineage, clocks, completeness and credential fields fail closed", () => {
  // Cause/effect table: R1 matching schema/contract + paired responses and
  // monotonic original chunks -> one selected historical ingress; R2 changed
  // contract, missing response, incomplete capture or a backwards chunk ->
  // refuse. R3 credential field or known protected value -> no archive.
  assert.equal(validateTrajectory(fixture(), api).length, 2);
  assert.equal(replaySelection(fixture(), api).question, "Summarize this workshop.");
  assert.throws(() => validateTrajectory(fixture(), "b".repeat(64)), /incompatible/);
  assert.throws(() => validateTrajectory({ ...fixture(), complete: false }, api), /incomplete/);
  const missing = fixture(); missing.entries.splice(3, 1);
  assert.throws(() => validateTrajectory(missing, api), /missing/);
  // R9 an explicit collection-end read without a response remains an
  // unobserved read; it supplies no fabricated playback response.
  const unfinished = fixture(); unfinished.entries.push({ kind: "request", id: 3, method: "GET", path: "/v1/never-observed", at_ms: 13 }, { kind: "unobserved_read", id: 3, at_ms: 14 });
  assert.equal(replaySelection(unfinished, api).requests.length, 2);
  const backwards = fixture(); backwards.entries.push({ kind: "chunk", id: 1, data: "late", at_ms: 8 });
  assert.throws(() => validateTrajectory(backwards, api), /out of order/);
  assert.throws(() => assertPermittedContent({ authorization: "fixture credential" }), /credential/);
  assert.throws(() => assertPermittedContent({ body: "prefix private-known-value" }, ["private-known-value"]), /protected/);
  assert.doesNotThrow(() => assertPermittedContent({ token_count: 12, credential_source_id: "reference" }));
  assert.doesNotThrow(() => assertPermittedContent({ properties: { password: { type: "string" } } }));
  assert.throws(() => assertPermittedContent({ password: { value: "private value" } }), /credential/);
});

test("the same browser transport retains actual SSE and replay forwards no API writes", async () => {
  // R4 real loopback JSON + SSE observations -> private original tape. R5
  // matched playback ingress -> identical source bytes through fetch; R6 an
  // unknown write/read -> explicit rejection with zero live API fallback.
  // This tests a recording adapter, not a model or business execution claim.
  let apiRequests = 0, stream;
  const server = http.createServer((req, res) => {
    if (!req.url.startsWith("/v1/")) {
      res.writeHead(200, { "content-type": "text/html" });
      res.end('<main><div data-role="assistant"><div class="ui-chat-message__body">Recorded workshop answer.</div></div></main>'); return;
    }
    apiRequests++;
    if (req.url.endsWith("/stream")) {
      stream = res; res.writeHead(200, { "content-type": "text/event-stream" }); res.flushHeaders(); return;
    }
    if (req.method === "POST") {
      req.resume(); req.on("end", () => {
        res.writeHead(200, { "content-type": "application/json" }); res.end("{}");
        setTimeout(() => stream.write('event: agent.message.delta\ndata: {"text":"Recorded "}\n\n'), 20);
        setTimeout(() => stream.write('event: agent.message\ndata: {"text":"Recorded workshop answer."}\n\n'), 60);
      }); return;
    }
    const reply = () => { res.writeHead(200, { "content-type": "application/json" }); res.end('{"id":"sesn_1"}'); };
    if (req.url.endsWith("/late-observation")) setTimeout(reply, 80); else reply();
  });
  await new Promise(resolve => server.listen(0, "127.0.0.1", resolve));
  const origin = "http://127.0.0.1:" + server.address().port;
  const directory = mkdtempSync(join(tmpdir(), "aw-trajectory-"));
  const browser = await chromium.launch();
  try {
    const page = await browser.newPage();
    const capture = await installTrajectoryCapture(page, { directory, source: { story: "example", api_contract_sha256: api }, origin: Date.now() });
    await page.goto(origin + "/w/default/sessions/sesn_1");
    await page.evaluate(async command => {
      await fetch("/v1/sessions/sesn_1");
      const response = await fetch("/v1/sessions/sesn_1/events/stream");
      window.__testReader = response.body.getReader(); window.__testFrames = "";
      void (async () => { for (;;) { const x = await window.__testReader.read(); if (x.done) break; window.__testFrames += new TextDecoder().decode(x.value); } })().catch(() => {});
      await fetch("/v1/sessions/sesn_1/events", { method: "POST", headers: { "content-type": "application/json" }, body: JSON.stringify(command) });
    }, command);
    await page.waitForFunction(() => window.__testFrames.includes("workshop answer."));
    await capture.checkpoint("complete original answer");
    // R8 an in-flight read has not reached response headers when capture ends
    // -> drain the owned observation and retain it, rather than lose a full run.
    const lateRequest = page.waitForRequest("**/late-observation");
    await page.evaluate(() => { void fetch("/v1/sessions/sesn_1/late-observation"); });
    await lateRequest;
    const receipt = await capture.finish();
    const bundle = JSON.parse(readFileSync(receipt.path));
    assert.equal(bundle.entries.filter(entry => entry.kind === "chunk").length, 2);
    assert.ok(bundle.entries.some(entry => entry.kind === "request" && entry.path.endsWith("/late-observation")));
    await page.close();

    const before = apiRequests;
    const replayPage = await browser.newPage();
    const replay = await installTrajectoryReplay(replayPage, bundle, api, origin);
    await replayPage.goto(origin + "/w/default/sessions/sesn_1");
    const frames = await replayPage.evaluate(async command => {
      await fetch("/v1/sessions/sesn_1");
      const response = await fetch("/v1/sessions/sesn_1/events/stream"), reader = response.body.getReader();
      const received = (async () => { let text = ""; while (!text.includes("workshop answer.")) text += new TextDecoder().decode((await reader.read()).value); return text; })();
      await fetch("/v1/sessions/sesn_1/events", { method: "POST", headers: { "content-type": "application/json" }, body: JSON.stringify(command) });
      return received;
    }, command);
    assert.ok(frames.includes("Recorded workshop answer."));
    replay.assertSafe(); assert.equal(apiRequests, before);
    const denied = await replayPage.evaluate(async () => {
      try { await fetch("/v1/files", { method: "POST", body: "unrecorded write" }); return false; } catch { return true; }
    });
    assert.equal(denied, true); assert.equal(apiRequests, before);
    assert.throws(() => replay.assertSafe(), /unmatched write/);
    // R10 a different browser HTTP transport cannot escape to the server.
    const bypass = await replayPage.evaluate(() => new Promise(resolve => {
      const request = new XMLHttpRequest(); request.open("POST", "/v1/files");
      request.onerror = () => resolve(true); request.onload = () => resolve(false); request.send("blocked bypass");
    }));
    assert.equal(bypass, true); assert.equal(apiRequests, before);
    // R11 unrecorded GET and external XHR are also denied, even after a valid
    // replay. Neither a future read nor another transport may fall through.
    const unknownRead = await replayPage.evaluate(async () => {
      try { await fetch("/v1/unobserved"); return false; } catch { return true; }
    });
    assert.equal(unknownRead, true);
    const external = await replayPage.evaluate(() => new Promise(resolve => {
      const request = new XMLHttpRequest(); request.open("POST", "http://127.0.0.1:1/external-effect");
      request.onerror = () => resolve(true); request.onload = () => resolve(false); request.send("blocked external");
    }));
    assert.equal(external, true); assert.equal(apiRequests, before);
    await replayPage.close();
    // R12 a failed story retains its permitted observations privately, with
    // complete=false. That diagnostic is explicitly ineligible for replay.
    const failedPage = await browser.newPage();
    const failedCapture = await installTrajectoryCapture(failedPage, { directory,
      source: { story: "failed-example", api_contract_sha256: api }, origin: Date.now() });
    await failedPage.goto(origin + "/");
    const failedReceipt = await failedCapture.finish({ complete: false });
    assert.equal(failedReceipt.complete, false);
    assert.equal(statSync(failedReceipt.path).mode & 0o777, 0o600);
    assert.equal(statSync(directory).mode & 0o777, 0o700);
    assert.throws(() => validateTrajectory(JSON.parse(readFileSync(failedReceipt.path)), api), /incomplete/);
    await failedPage.close();
  } finally { await browser.close(); await closeHttpServer(server); rmSync(directory, { recursive: true, force: true }); }
});
