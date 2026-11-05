// Recording/test transport only. Runtime facts and the ordinary SessionLog
// projection remain authoritative; this archive never grants execution.
import { createHash } from "node:crypto";
import { mkdirSync, writeFileSync, readFileSync, chmodSync } from "node:fs";
import { resolve, join } from "node:path";

export const TRAJECTORY_SCHEMA = "awaken.recording-trajectory/v1";
const MAX_BYTES = 32 * 1024 * 1024;
const secretField = /^(?:authorization|api_key|apiKey|secret|password|access_token|refresh_token|cookie|set-cookie)$/i;
export const digest = value => createHash("sha256").update(value).digest("hex");
export const normalizedText = value => value.replace(/\s+/g, " ").trim();

function permittedRequest(method, path) {
  return method === "GET" || method === "POST" && (/\/sessions\/[^/]+\/events$/.test(path)
    || /^\/v1\/ai-sdk\/(?:chat|threads\/[^/]+\/runs)$/.test(path)
    || /^\/v1\/ag-ui\/agents\/[^/]+$/.test(path));
}

export function assertPermittedContent(value, protectedValues = []) {
  if (value && typeof value === "object") {
    for (const [key, item] of Object.entries(value)) {
      const schema = item && typeof item === "object" && (typeof item.type === "string" || typeof item.$ref === "string") && !("value" in item);
      if (secretField.test(key) && item != null && item !== "" && !schema) throw new Error("Trajectory contains a credential-bearing field");
      assertPermittedContent(item, protectedValues);
    }
  } else if (typeof value === "string" && protectedValues.some(secret => secret.length > 7 && value.includes(secret))) {
    throw new Error("Trajectory contains a protected credential value");
  }
}

export function validateTrajectory(bundle, apiContract) {
  if (bundle?.schema !== TRAJECTORY_SCHEMA || !Array.isArray(bundle.entries) || !Array.isArray(bundle.checkpoints)) throw new Error("Invalid trajectory schema");
  if (bundle.source.api_contract_sha256 !== apiContract) throw new Error("Trajectory API contract is incompatible with this UI");
  if (bundle.complete !== true) throw new Error("Trajectory capture is incomplete");
  assertPermittedContent(bundle);
  const requests = new Map();
  for (const entry of bundle.entries) {
    if (!Number.isFinite(entry.at_ms) || entry.at_ms < 0) throw new Error("Invalid trajectory clock");
    if (entry.kind === "request") {
      if (requests.has(entry.id) || !entry.path.startsWith("/v1/") || /[?#&](?:api_key|token|secret|password)=/i.test(entry.path)) throw new Error("Invalid trajectory request");
      if (!permittedRequest(entry.method, new URL(entry.path, "http://recording.invalid").pathname)) throw new Error("Unpermitted trajectory write");
      requests.set(entry.id, { ...entry, chunks: [] });
    } else {
      const request = requests.get(entry.id);
      if (!request || entry.at_ms < request.at_ms) throw new Error("Trajectory response lacks its original request");
      if (entry.kind === "response") request.response = entry;
      else if (["aborted", "unobserved_read"].includes(entry.kind) && request.method === "GET") request.aborted = true;
      else if (entry.kind === "chunk") {
        if (request.chunks.length && entry.at_ms < request.chunks.at(-1).at_ms) throw new Error("Trajectory stream is out of order");
        request.chunks.push(entry);
      } else throw new Error("Unknown trajectory entry");
    }
  }
  for (const request of requests.values()) if (!request.response && !request.aborted) throw new Error("Trajectory response is missing: " + request.method + " " + request.path);
  return [...requests.values()];
}

/** Observe copies of the actual browser protocol, including original SSE
 * chunks. No authorization/request headers or credential mutations are saved. */
export async function installTrajectoryCapture(page, { directory, source, origin }) {
  const entries = [], checkpoints = [], protectedValues = Object.entries(process.env)
    .filter(([name]) => /(?:API_KEY|ACCESS_TOKEN|SECRET|PASSWORD)$/.test(name)).map(([, value]) => value);
  let bytes = 0, failure, nextId = 0, stopped = false;
  const network = new WeakMap(), pending = new Set(), streams = new Set();
  const append = entry => {
    if (failure) return;
    try {
      assertPermittedContent(entry, protectedValues);
      if (typeof entry.body === "string" && (entry.kind === "request" || entry.content_type?.includes("json"))) {
        try { assertPermittedContent(JSON.parse(entry.body), protectedValues); }
        catch (error) { if (!(error instanceof SyntaxError)) throw error; }
      }
      bytes += Buffer.byteLength(JSON.stringify(entry));
      if (bytes > MAX_BYTES) throw new Error("Trajectory exceeds the recording archive bound");
      entries.push(entry);
    } catch (error) { failure = error; }
  };
  page.on("request", request => {
    if (stopped) return;
    const url = new URL(request.url()), method = request.method();
    if (url.origin !== new URL(page.url()).origin || !url.pathname.startsWith("/v1/")
      || !permittedRequest(method, url.pathname)) return;
    const entry = { kind: "request", id: ++nextId, method, path: url.pathname + url.search,
      ...(method === "GET" ? {} : { body: request.postData() }), at_ms: Date.now() - origin };
    network.set(request, entry); append(entry);
  });
  page.on("requestfailed", request => {
    const entry = network.get(request);
    if (entry?.method === "GET" && !entries.some(result => result.id === entry.id && ["response", "aborted"].includes(result.kind))) {
      append({ kind: "aborted", id: entry.id, at_ms: Date.now() - origin });
    }
  });
  page.on("response", response => {
    const request = network.get(response.request());
    if (!request) return;
    const headers = response.headers(), contentType = headers["content-type"] ?? "";
    const base = { kind: "response", id: request.id, status: response.status(), content_type: contentType,
      etag: headers.etag ?? null, at_ms: Date.now() - origin };
    if (contentType.includes("text/event-stream")) { append({ ...base, stream: true }); return; }
    const work = (async () => {
      try {
        if (/json|text\//.test(contentType)) append({ ...base, body: await response.text() });
        else append({ ...base, body: null, omitted_binary: true });
      } catch (error) {
        if (request.method === "GET") append({ kind: "aborted", id: request.id, at_ms: Date.now() - origin });
        else failure = error;
      }
    })();
    pending.add(work); void work.finally(() => pending.delete(work));
  });
  await page.exposeBinding("__awakenTrajectoryStream", (_frame, { path, method }) => {
    const request = entries.find(entry => entry.kind === "request" && entry.method === method && entry.path === path && !streams.has(entry.id));
    if (!request) throw new Error("Observed stream has no actual browser request");
    streams.add(request.id); return request.id;
  });
  await page.exposeBinding("__awakenTrajectoryAppend", (_frame, entry) => append(entry));
  await page.addInitScript(({ origin }) => {
    const original = window.fetch.bind(window), readers = new Set();
    let stopped = false;
    window.__awakenTrajectoryStop = () => {
      stopped = true; for (const reader of readers) void reader.cancel().catch(() => {});
    };
    window.fetch = async (input, init) => {
      const response = await original(input, init);
      const url = new URL(input instanceof Request ? input.url : input, location.origin);
      if (!stopped && url.origin === location.origin && url.pathname.startsWith("/v1/")
        && response.headers.get("content-type")?.includes("text/event-stream")) {
        // Clone synchronously, return the original response immediately. No
        // observer handshake delays, changes or retries a product request.
        const copy = response.clone();
        void (async () => {
          const id = await window.__awakenTrajectoryStream({ path: url.pathname + url.search,
            method: (init?.method ?? (input instanceof Request ? input.method : "GET")).toUpperCase() });
          const reader = copy.body.getReader(), decoder = new TextDecoder(); readers.add(reader);
          try {
            while (!stopped) {
              const { done, value } = await reader.read(); if (done) break;
              const data = decoder.decode(value, { stream: true });
              if (data) await window.__awakenTrajectoryAppend({ kind: "chunk", id, data, at_ms: Date.now() - origin });
            }
          } finally { readers.delete(reader); }
        })().catch(() => {});
      }
      return response;
    };
  }, { origin });
  return {
    async checkpoint(name) {
      const observation = await page.evaluate(() => ({ path: location.pathname,
        text: [...document.querySelectorAll('[data-role="assistant"] .ui-chat-message__body')].at(-1)?.textContent?.trim() ?? "" }));
      assertPermittedContent(observation, protectedValues);
      checkpoints.push({ name, ...observation, at_ms: Date.now() - origin });
    },
    async finish({ complete = true } = {}) {
      stopped = true; await page.evaluate(() => window.__awakenTrajectoryStop?.());
      // A just-issued ordinary read can still be awaiting response headers.
      // Drain that actual request, not only body reads already in `pending`.
      const deadline = Date.now() + 5_000;
      const unresolved = () => entries.some(request => request.kind === "request"
        && !entries.some(result => result.id === request.id && ["response", "aborted"].includes(result.kind)));
      while (unresolved() && Date.now() < deadline) await new Promise(resolve => setTimeout(resolve, 20));
      await Promise.allSettled([...pending]);
      if (failure) throw failure;
      // Ending a recording is not a response receipt. Preserve the pending
      // read explicitly; playback may only use other responses actually seen.
      for (const request of entries.filter(entry => entry.kind === "request" && entry.method === "GET")) {
        if (!entries.some(result => result.id === request.id && ["response", "aborted"].includes(result.kind))) {
          append({ kind: "unobserved_read", id: request.id, at_ms: Date.now() - origin });
        }
      }
      const bundle = { schema: TRAJECTORY_SCHEMA, source, entries, checkpoints, complete,
        content_scope: "Authorized fixture UI protocol observations. Full upstream model request bodies are not inferred.",
        stream_scope: "Original public SSE chunks and clocks; not provider token boundaries." };
      // Failed stories retain safe observations for diagnosis. They cannot be
      // replayed as a complete run or silently fill a missing write receipt.
      if (complete) validateTrajectory(bundle, source.api_contract_sha256);
      const dir = resolve(directory); mkdirSync(dir, { recursive: true, mode: 0o700 }); chmodSync(dir, 0o700);
      const file = join(dir, source.story + ".trajectory.json");
      writeFileSync(file, JSON.stringify(bundle, null, 2) + "\n", { mode: 0o600 }); chmodSync(file, 0o600);
      return { path: file, sha256: digest(readFileSync(file)), complete, requests: entries.filter(entry => entry.kind === "request").length };
    },
  };
}

export function replaySelection(bundle, apiContract) {
  const requests = validateTrajectory(bundle, apiContract).filter(request => request.response);
  const ingress = requests.find(request => request.method === "POST" && /\/sessions\/[^/]+\/events$/.test(new URL(request.path, "http://recording.invalid").pathname) && request.response.status < 300);
  if (!ingress) throw new Error("Trajectory has no recorded conversation ingress");
  const command = JSON.parse(ingress.body);
  const blocks = command.events?.[0]?.content;
  if (command.events?.length !== 1 || command.events[0].type !== "user.message" || !blocks?.every(block => block.type === "text")) throw new Error("Replay proof requires one original text-only ingress");
  const path = new URL(ingress.path, "http://recording.invalid").pathname.replace(/\/events$/, "");
  const id = decodeURIComponent(path.split("/").at(-1));
  const checkpoint = bundle.checkpoints.find(checkpoint => checkpoint.path.endsWith("/sessions/" + id) && checkpoint.text);
  const streams = requests.filter(request => request.response.stream && new URL(request.path, "http://recording.invalid").pathname === path + "/events/stream");
  if (!checkpoint || !streams.some(stream => stream.chunks.some(chunk => chunk.at_ms >= ingress.at_ms))) throw new Error("Trajectory has no complete visible response and stream for this ingress");
  return { ingress, path, id, question: blocks.map(block => block.text).join(""), expected: checkpoint.text, streams, requests };
}

/** Feed recorded protocol frames into the real current SessionLog. Every API
 * request terminates in this test adapter; no unmatched request reaches a host. */
export async function installTrajectoryReplay(page, bundle, apiContract, consoleUrl) {
  const selection = replaySelection(bundle, apiContract), violations = [];
  const consoleOrigin = new URL(consoleUrl).origin;
  // A future UI transport must not bypass the fetch adapter through XHR or
  // another HTTP API path. Static Console assets alone retain network access.
  await page.route("**/*", async route => {
    const url = new URL(route.request().url());
    if (url.origin !== consoleOrigin || url.pathname.startsWith("/v1/")) {
      violations.push("Replay blocked a network API bypass"); await route.abort("blockedbyclient");
    } else await route.fallback();
  });
  await page.exposeBinding("__awakenReplayViolation", (_frame, message) => violations.push(message));
  await page.addInitScript(({ bundle, ingress }) => {
    const original = window.fetch.bind(window), requests = new Map(), active = new Set();
    let started;
    const key = (method, path) => { const url = new URL(path, location.origin); url.searchParams.sort(); return method + " " + url.pathname + url.search; };
    for (const entry of bundle.entries) {
      if (entry.kind === "request") requests.set(entry.id, { ...entry, chunks: [] });
      else if (entry.kind === "response") requests.get(entry.id).response = entry;
      else if (entry.kind === "chunk") requests.get(entry.id).chunks.push(entry);
      else if (["aborted", "unobserved_read"].includes(entry.kind) && !requests.get(entry.id).response) requests.delete(entry.id);
    }
    const fail = message => { void window.__awakenReplayViolation(message); throw new Error(message); };
    const make = response => new Response(response.body, { status: response.status, headers: { "content-type": response.content_type, ...(response.etag ? { etag: response.etag } : {}) } });
    const schedule = stream => {
      if (started === undefined || stream.scheduled) return;
      stream.scheduled = true;
      for (const chunk of stream.request.chunks.filter(chunk => chunk.at_ms >= ingress.at_ms)) {
        setTimeout(() => { try { stream.controller.enqueue(new TextEncoder().encode(chunk.data)); } catch {} }, Math.max(0, chunk.at_ms - ingress.at_ms - (Date.now() - started)));
      }
    };
    window.fetch = async (input, init) => {
      const url = new URL(input instanceof Request ? input.url : input, location.origin);
      if (url.origin !== location.origin) return fail("Replay denied an external request");
      if (!url.pathname.startsWith("/v1/")) return original(input, init);
      const method = (init?.method ?? (input instanceof Request ? input.method : "GET")).toUpperCase();
      const matches = [...requests.values()].filter(request => key(request.method, request.path) === key(method, url.pathname + url.search));
      if (method !== "GET") {
        const request = input instanceof Request ? new Request(input, init) : new Request(url, init);
        if (started !== undefined || key(method, url.pathname + url.search) !== key(ingress.method, ingress.path)
          || JSON.stringify(JSON.parse(await request.text())) !== JSON.stringify(JSON.parse(ingress.body))) return fail("Replay denied an unmatched write");
        started = Date.now(); for (const stream of active) schedule(stream);
        return make(ingress.response);
      }
      if (!matches.length) return fail("Replay has no observation for " + key(method, url.pathname + url.search));
      const stream = matches.find(request => request.response.stream);
      if (stream) {
        return new Response(new ReadableStream({ start(controller) { const current = { request: stream, controller }; active.add(current); schedule(current); } }), { status: stream.response.status, headers: { "content-type": "text/event-stream" } });
      }
      const time = started === undefined ? ingress.at_ms - 1 : ingress.at_ms + Date.now() - started;
      const eligible = matches.filter(request => request.response.at_ms <= time);
      if (!eligible.length) return fail("Replay has no observation at this point in the original run");
      const selected = eligible.sort((a, b) => a.response.at_ms - b.response.at_ms).at(-1);
      if (selected.response.omitted_binary) return fail("Replay lacks the original File bytes");
      return make(selected.response);
    };
  }, { bundle, ingress: selection.ingress });
  return { ...selection, assertSafe() { if (violations.length) throw new Error(violations.join("; ")); }, violations };
}
