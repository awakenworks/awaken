// Screen-recording harness for the Awaken console. Drives the REAL console and API
// from the same `awaken all-in-one` listener (:38080), records the browser to a .webm,
// and muxes it to a YouTube-ready .mp4 via ffmpeg. Runtime-effect chapters use
// either a selected live Provider Connection or an explicitly named deterministic
// control fixture; the copy and checkpoints must identify which proof is shown.
//
// It layers two demo affordances on top of the real DOM, both injected (never part
// of the product): an on-screen caption bar (the "narration", mirroring the example
// videos' captions.json) and a soft fake cursor that glides to each target so a
// viewer can follow the clicks. Usage: node harness.mjs <flow-slug>

import { chromium, expect } from "@playwright/test";
import { renderBrandMarkSvg } from "@awaken/ui/brand";
import { createHash } from "node:crypto";
import { chmodSync, mkdirSync, existsSync, mkdtempSync, readFileSync, renameSync, rmSync, writeFileSync } from "node:fs";
import { spawn } from "node:child_process";
import { fileURLToPath, pathToFileURL } from "node:url";
import { tmpdir } from "node:os";
import { dirname, join, resolve } from "node:path";
import { performance } from "node:perf_hooks";
import { MARKETING_STORIES, RECORDING_EDITION, VALUE_STORIES, recordingEvidence } from "./catalog.mjs";
import { initializeRecordingInstallation, recordingServiceEnvironment, releaseBinary } from "./support/all-in-one.mjs";
import { VIDEO_QUALITY_FLOOR, captionDuration, cursorMoveDuration, editorialDetailCut, hasVisibleStreamGrowth, inspectVideoProbe, observeLivePreview, runtimeWaitCuts, videoProbeArgs } from "./support/video-quality.mjs";
import { replaceRecordingValue } from "./support/typing.mjs";
import { validateStory } from "./support/story-source.mjs";
import { installTrajectoryCapture } from "./support/trajectory.mjs";
import { replayConversation, replayStory } from "./support/trajectory-replay.mjs";

const here = dirname(fileURLToPath(import.meta.url));
const slug = process.argv[2];
if (!slug || !MARKETING_STORIES.includes(slug)) {
  console.error("usage: harness.mjs <flow-slug>  (e.g. 01-connect-model)");
  process.exit(1);
}
const OWNS_RESTARTABLE_ALL_IN_ONE = ["05-survive-restart", "19-resume-local-session"].includes(slug);
const replayBundle = process.env.AWAKEN_RECORD_REPLAY_BUNDLE
  ? JSON.parse(readFileSync(process.env.AWAKEN_RECORD_REPLAY_BUNDLE, "utf8")) : null;
if (replayBundle && replayBundle.source.story !== slug) throw new Error("Replay source story does not match the selected recording");
const artifactSlug = replayBundle ? `${slug}-ui-replay` : slug;
const evidence = recordingEvidence(slug, { replay: Boolean(replayBundle) });
const provenanceLabel = `Source preview · ${evidence.label}`;
const RESTART_PORT = Number(process.env.AWAKEN_RECORD_RESTART_PORT ?? 38083);
const OWNED_ORIGIN = `http://127.0.0.1:${RESTART_PORT}`;
const BACKEND = OWNS_RESTARTABLE_ALL_IN_ONE ? OWNED_ORIGIN : process.env.BACKEND_URL ?? "http://127.0.0.1:38080";
const CONSOLE = OWNS_RESTARTABLE_ALL_IN_ONE ? OWNED_ORIGIN : process.env.CONSOLE_URL ?? BACKEND;
// Flow support modules resolve their API authority from BACKEND_URL when the
// dynamically imported story is evaluated. Bind the owned restart story to
// the same listener as its browser before loading any of those modules.
if (OWNS_RESTARTABLE_ALL_IN_ONE) {
  process.env.BACKEND_URL = BACKEND;
  process.env.CONSOLE_URL = CONSOLE;
}
// A laptop-sized logical viewport makes the task and result readable when a
// finished film is viewed below full resolution. The separate media contract
// still exports the original 1920×1200 deliverable; focus/cursor math follows
// the actual viewport rather than those output pixels.
const SIZE = { width: 1280, height: 800 };
let cursorPosition = { x: SIZE.width / 2, y: SIZE.height / 2 };
const OUTPUT_SIZE = { width: VIDEO_QUALITY_FLOOR.width, height: VIDEO_QUALITY_FLOOR.height };
const brandMark = renderBrandMarkSvg("agents", "on-dark");
if (SIZE.width * OUTPUT_SIZE.height !== SIZE.height * OUTPUT_SIZE.width) {
  throw new Error("recording viewport and output must share an aspect ratio");
}
const outDir = resolve(here, "out");
const repoRoot = resolve(here, "../..");
const browserState = resolve(here, "../../.recording-awaken/browser-state.json");
mkdirSync(outDir, { recursive: true });
const rawDir = resolve(outDir, `.raw-${artifactSlug}`);
rmSync(rawDir, { recursive: true, force: true });
// Retain previously accepted media until the new take has passed every product
// checkpoint and video probe. The release manifest still rejects stale hashes.
for (const artifact of [`${artifactSlug}.failed`]) {
  for (const extension of ["mp4", "webm", "captions.json", "vtt", "srt", "story.json", "png", "poster.png", "end.png"]) {
    rmSync(resolve(outDir, `${artifact}.${extension}`), { force: true });
  }
  rmSync(resolve(outDir, `${artifact}.mp4.tmp.mp4`), { force: true });
}
rmSync(resolve(outDir, `${artifactSlug}.webm`), { force: true });
rmSync(resolve(outDir, `${artifactSlug}.mp4.tmp.mp4`), { force: true });
const captions = [];
// Chromium's screencast clock and the subtitle wall clock do not preserve a
// laptop sleep in the same way. Keep macOS awake for the whole harness process
// instead of trying to reconstruct missing frames after the fact.
if (process.platform === "darwin" && process.env.AWAKEN_RECORD_ALLOW_SLEEP !== "1") {
  const sleepGuard = spawn("/usr/bin/caffeinate", ["-dims", "-w", String(process.pid)], {
    stdio: "ignore",
  });
  sleepGuard.once("error", (error) => {
    console.warn(`[record] could not acquire the macOS sleep guard: ${error.message}`);
  });
  sleepGuard.unref();
}
// Runtime waits are editorially cut only after their real checkpoint succeeds.
// Narrative length is governed by clarity and completeness, while eight minutes
// remains a hard active-time ceiling for collecting any one story.
const MAX_FLOW_MS = 480_000;
const MAX_PREPARE_MS = 480_000;
// Playwright's macOS context-close Promise can remain pending after Chromium has
// already written usable video bytes. Give graceful close 30 seconds, then let
// browser close finalize the file; the video probe remains publication authority.
const MAX_CONTEXT_CLOSE_MS = 30_000;
const MAX_CLOSE_MS = 300_000;
const MAX_ENCODE_MS = 600_000;
const MAX_PROBE_MS = 15_000;
const MAX_PROCESS_MS = 1_200_000;
let activeStory;
let flowSourceSha256;
const harnessSha256 = sha256(readFileSync(fileURLToPath(import.meta.url)));
const trajectorySupportHashes = Object.fromEntries(["trajectory.mjs", "trajectory-replay.mjs"].map(name =>
  [name, sha256(readFileSync(resolve(here, "support", name)))]));
let failureReason;
let videoStartedAt = 0;
let videoStartedActiveAt = 0;
let suspendedWallMs = 0;
let suspensionFailure;
let editorialCutMs = 0;
const videoCuts = [];
const detailCuts = [];
const livePreviews = [];
const cursorMotions = [];

// A laptop sleep or suspended desktop task must not turn a healthy 45-second
// story into an immediate timeout on resume. Count responsive event-loop time;
// the parent process retains a separate wall-clock deadlock ceiling.
function activeDeadline(timeoutMs, onExpire, { unref = false } = {}) {
  let activeMs = 0;
  let previous = performance.now();
  const timer = setInterval(() => {
    const current = performance.now();
    const gap = current - previous;
    previous = current;
    activeMs += gap <= 5_000 ? gap : 1_000;
    if (activeMs < timeoutMs) return;
    clearInterval(timer);
    onExpire();
  }, 1_000);
  if (unref) timer.unref();
  return () => clearInterval(timer);
}

function execFileActive(command, args, timeoutMs) {
  return new Promise((resolvePromise, rejectPromise) => {
    const child = spawn(command, args, { stdio: ["ignore", "pipe", "pipe"] });
    let stdout = "";
    let stderr = "";
    let settled = false;
    const appendBounded = (current, chunk) => `${current}${chunk}`.slice(-1_000_000);
    child.stdout.on("data", (chunk) => { stdout = appendBounded(stdout, chunk); });
    child.stderr.on("data", (chunk) => { stderr = appendBounded(stderr, chunk); });
    const cancelDeadline = activeDeadline(timeoutMs, () => {
      if (settled) return;
      settled = true;
      child.kill("SIGKILL");
      const error = new Error(`${command} exceeded ${timeoutMs}ms of active execution`);
      error.stderr = stderr;
      rejectPromise(error);
    });
    child.once("error", (error) => {
      if (settled) return;
      settled = true;
      cancelDeadline();
      rejectPromise(error);
    });
    child.once("close", (code, signal) => {
      if (settled) return;
      settled = true;
      cancelDeadline();
      if (code === 0) return resolvePromise({ stdout, stderr });
      const error = new Error(`${command} exited with code ${code ?? "null"}${signal ? ` (${signal})` : ""}`);
      error.stderr = stderr;
      rejectPromise(error);
    });
  });
}

async function productRevision() {
  const revision = (await execFileActive(
    "git", ["-C", repoRoot, "rev-parse", "--verify", "HEAD"], 5_000,
  )).stdout.trim();
  if (!/^[0-9a-f]{40}$/.test(revision)) throw new Error("recording requires one exact Git revision");
  const trackedChanges = (await execFileActive(
    "git", ["-C", repoRoot, "status", "--porcelain", "--untracked-files=no"], 5_000,
  )).stdout.trim();
  if (trackedChanges) {
    throw new Error("recording requires a clean tracked source tree so the product revision is reproducible");
  }
  return revision;
}

const suspensionMonitor = (() => {
  let previousWall = Date.now();
  const timer = setInterval(() => {
    const currentWall = Date.now();
    const wallGap = currentWall - previousWall;
    // On macOS performance.now() advances across laptop sleep, so comparing
    // monotonic and wall clocks misses the exact failure this guard owns. The
    // one-second monitor itself is the authority: a gap above five seconds
    // means the recorder did not observe a continuous presentation.
    if (wallGap > 5_000) {
      const unobserved = wallGap - 1_000;
      suspendedWallMs += unobserved;
      suspensionFailure ??=
        `recording invalidated by system suspension or an unresponsive event loop (${Math.round(unobserved)}ms gap)`;
      console.error(`[record] ${suspensionFailure}`);
    }
    previousWall = currentWall;
  }, 1_000);
  timer.unref();
  return timer;
})();

function activeNow() {
  return Date.now() - suspendedWallMs;
}

function timelineNow() {
  return activeNow() - editorialCutMs;
}

function mergedVideoCuts() {
  const ordered = videoCuts
    .filter((cut) => cut.end_ms > cut.start_ms)
    .sort((left, right) => left.start_ms - right.start_ms);
  const merged = [];
  for (const cut of ordered) {
    const previous = merged.at(-1);
    if (!previous || cut.start_ms > previous.end_ms) merged.push({ ...cut });
    else previous.end_ms = Math.max(previous.end_ms, cut.end_ms);
  }
  return merged;
}

activeDeadline(MAX_PROCESS_MS, () => {
  console.error(`[record] timeout: process exceeded ${MAX_PROCESS_MS}ms; terminating with exit 124`);
  process.exit(124);
}, { unref: true });

async function stage(name, timeoutMs, action, onTimeout) {
  const started = activeNow();
  console.log(`[record] → ${name} (timeout ${timeoutMs}ms)`);
  let cancelDeadline;
  try {
    const result = await Promise.race([
      Promise.resolve().then(action),
      new Promise((_, reject) => {
        cancelDeadline = activeDeadline(timeoutMs, () => {
          Promise.resolve(onTimeout?.()).catch(() => {});
          reject(new Error(`${name} exceeded ${timeoutMs}ms`));
        });
      }),
    ]);
    console.log(`[record] ← ${name} (${activeNow() - started}ms)`);
    return result;
  } finally {
    cancelDeadline?.();
  }
}

let ownedAllInOne;
let recordedProductRevision;
try {
  recordedProductRevision = await productRevision();
  if (OWNS_RESTARTABLE_ALL_IN_ONE) ownedAllInOne = await createOwnedAllInOne();
  await preflightAllInOne();
} catch (error) {
  await ownedAllInOne?.stop().catch(() => {});
  console.error(`[record] all-in-one preflight failed at ${BACKEND}: ${error.message}`);
  process.exit(1);
}

const browser = await chromium.launch({ args: ["--force-color-profile=srgb"], ignoreDefaultArgs: ["--hide-scrollbars"] });
const contextOptions = {
  viewport: SIZE,
  deviceScaleFactor: 1,
  colorScheme: process.env.AWAKEN_RECORD_COLOR_SCHEME ?? "dark",
  // Playwright pads rather than upscales when recordVideo exceeds viewport.
  // Capture exact product pixels here; the one encoder below owns upscaling.
  recordVideo: { dir: rawDir, size: SIZE },
};
const setupToken = ownedAllInOne?.setupToken ?? process.env.AWAKEN_RECORD_SETUP_TOKEN?.trim();
let ctx;
if (setupToken) {
  const handoff = await browser.newContext(contextOptions);
  const exchange = await handoff.request.post(`${BACKEND}/v1/auth/local/exchange`, {
    data: { setup_token: setupToken },
  });
  if (exchange.ok()) {
    await handoff.storageState({ path: browserState });
    chmodSync(browserState, 0o600);
    ctx = handoff;
  } else if (exchange.status() === 401) {
    await handoff.close();
  } else {
    throw new Error(`local browser setup exchange failed: HTTP ${exchange.status()} ${await exchange.text()}`);
  }
}
ctx ??= await browser.newContext({
  ...contextOptions,
  ...(existsSync(browserState) ? { storageState: browserState } : {}),
});
ctx.setDefaultTimeout(15_000);
ctx.setDefaultNavigationTimeout(20_000);
// Default scope — go straight to the local Workspace after browser authentication.
await ctx.addInitScript((theme) => {
  try {
    localStorage.setItem("awaken.console.locale", "en");
    localStorage.setItem("awaken.theme", theme);
  } catch {
    /* first navigation may run before storage is available */
  }
}, process.env.AWAKEN_RECORD_COLOR_SCHEME ?? "dark");
let page;
let trajectory, trajectoryReceipt;
let introCount = 0;
let checkpointCount = 0;
let ahaCount = 0;

// Current local Awaken uses a one-time setup handoff and an HttpOnly browser
// session. Exchange it into this context instead of injecting the long-lived
// management service credential into page JavaScript.
async function authenticateBrowser() {
  const catalog = await ctx.request.get(`${BACKEND}/v1/config/catalog`);
  if (!catalog.ok()) {
    if (!setupToken && catalog.status() === 401) {
      throw new Error(
        "backend requires local browser setup; set AWAKEN_RECORD_SETUP_TOKEN to the one-time token printed by `awaken all-in-one`",
      );
    }
    throw new Error(`authenticated catalog preflight failed: HTTP ${catalog.status()} ${await catalog.text()}`);
  }
}

// ---- injected demo chrome: caption bar + fake cursor (not product DOM) ----
async function installChrome() {
  const styles = `
      #rec-cap{position:fixed;left:50%;bottom:36px;transform:translateX(-50%);z-index:2147483646;
        max-width:78%;padding:14px 22px;border-radius:12px;font:500 20px/1.4 ui-sans-serif,system-ui,-apple-system,"Segoe UI",Roboto;
        color:#f1f6f8;background:rgba(14,23,28,.9);border:1px solid rgba(87,195,209,.38);
        box-shadow:0 8px 40px rgba(0,0,0,.5);backdrop-filter:blur(8px);text-align:center;
        opacity:0;transition:opacity .35s ease;pointer-events:none;letter-spacing:.2px}
      #rec-cap.on{opacity:1}
      #rec-cap.top{top:36px;bottom:auto}
      #rec-provenance{position:fixed;top:8px;left:50%;transform:translateX(-50%);z-index:2147483646;
        max-width:45%;padding:4px 8px;border-radius:6px;pointer-events:none;
        font:500 11px/1.3 var(--aw-font-body);color:var(--aw-muted);background:var(--aw-surface);
        border:1px solid var(--aw-border)}
      #rec-proof{position:fixed;right:28px;top:72px;z-index:2147483646;max-width:520px;
        padding:9px 13px;border-radius:9px;font:600 14px/1.35 ui-sans-serif,system-ui;
        color:#d6dde1;background:rgba(19,30,35,.94);border:1px solid rgba(87,195,209,.38);
        box-shadow:0 8px 30px rgba(0,0,0,.35);opacity:0;transform:translateY(-6px);
        transition:opacity .25s ease,transform .25s ease;pointer-events:none}
      #rec-proof.on{opacity:1;transform:translateY(0)}
      #rec-proof.low{top:auto;bottom:72px;transform:translateY(6px)}
      #rec-proof.low.on{transform:translateY(0)}
      #rec-proof.ok{color:#b8f7d0;border-color:rgba(80,220,140,.45)}
      #rec-proof.busy::before{content:"";display:inline-block;width:7px;height:7px;margin-right:8px;
        border-radius:50%;background:#57c3d1;animation:rec-pulse 1s ease-in-out infinite}
      #rec-cur{position:fixed;z-index:2147483647;width:22px;height:22px;left:0;top:0;margin:-11px 0 0 -11px;
        border-radius:50%;background:radial-gradient(circle at 35% 35%,#fff,#68ced9 60%,#2e8f9d);
        box-shadow:0 0 0 4px rgba(87,195,209,.25),0 3px 12px rgba(0,0,0,.5);
        transition:left .5s cubic-bezier(.4,0,.2,1),top .5s cubic-bezier(.4,0,.2,1);pointer-events:none}
      #rec-cur.tap{animation:rec-tap .4s ease}
      .rec-focus{outline:2px solid rgba(87,195,209,.82)!important;
        outline-offset:4px;animation:rec-focus 1.4s ease-in-out infinite alternate}
      #rec-brand{position:fixed;inset:0;z-index:2147483640;display:flex;align-items:center;justify-content:center;
        flex-direction:column;gap:20px;background:
          radial-gradient(circle at 50% 42%,rgba(63,179,194,.18),transparent 38%),
          radial-gradient(circle at 18% 18%,rgba(163,146,255,.1),transparent 30%),#0b1216;
        opacity:0;transition:opacity .45s ease;pointer-events:none}
      #rec-brand.on{opacity:1}
      #rec-brand-lockup{display:flex;align-items:center;gap:20px;color:#f1f6f8;text-shadow:0 12px 50px rgba(0,0,0,.45)}
      #rec-brand-lockup svg{width:44px;height:44px;filter:drop-shadow(0 8px 30px rgba(63,179,194,.16))}
      #rec-brand-copy{font:750 36px/.95 ui-sans-serif,system-ui,-apple-system,"Segoe UI";letter-spacing:-1px}
      #rec-brand-copy small{display:block;margin-top:7px;color:#93a0a7;font:650 12px/1 ui-sans-serif,system-ui;
        letter-spacing:8px;text-transform:uppercase}
      #rec-brand-line{max-width:980px;color:#f1f6f8;font:700 46px/1.2 ui-sans-serif,system-ui;
        text-align:center;letter-spacing:.1px;text-wrap:balance}
      #rec-brand-next{max-width:980px;color:#93a0a7;font:500 20px/1.4 ui-sans-serif,system-ui;text-align:center}
      @keyframes rec-tap{0%{transform:scale(1)}40%{transform:scale(.7)}100%{transform:scale(1)}}
      @keyframes rec-pulse{0%,100%{opacity:.35;transform:scale(.8)}50%{opacity:1;transform:scale(1.2)}}
      @keyframes rec-focus{from{box-shadow:0 0 0 0 rgba(87,195,209,.08)}to{box-shadow:0 0 0 9px rgba(87,195,209,.16)}}
    `;
  await page.evaluate(({ initialX, initialY, brandMark, provenanceLabel, styles }) => {
    // Caption/target/navigation calls share one stylesheet in this document.
    if (!document.getElementById("rec-chrome-style")) {
      const style = document.createElement("style");
      style.id = "rec-chrome-style";
      style.textContent = styles;
      document.head.appendChild(style);
    }
    if (!document.getElementById("rec-provenance")) {
      const provenance = document.createElement("div");
      provenance.id = "rec-provenance";
      provenance.setAttribute("aria-hidden", "true");
      provenance.textContent = provenanceLabel;
      document.body.appendChild(provenance);
    }
    if (!document.getElementById("rec-cap")) {
      const c = document.createElement("div");
      c.id = "rec-cap";
      document.body.appendChild(c);
    }
    if (!document.getElementById("rec-cur")) {
      const k = document.createElement("div");
      k.id = "rec-cur";
      k.style.left = `${Math.min(innerWidth - 12, Math.max(12, initialX))}px`;
      k.style.top = `${Math.min(innerHeight - 12, Math.max(12, initialY))}px`;
      document.body.appendChild(k);
    }
    if (!document.getElementById("rec-proof")) {
      const p = document.createElement("div");
      p.id = "rec-proof";
      document.body.appendChild(p);
    }
    if (!document.getElementById("rec-brand")) {
      const brand = document.createElement("div");
      brand.id = "rec-brand";
      brand.innerHTML = `<div id="rec-brand-lockup">${brandMark}<div id="rec-brand-copy">Awaken<small>Agents</small></div></div><div id="rec-brand-line"></div><div id="rec-brand-next"></div>`;
      document.body.appendChild(brand);
    }
  }, { initialX: cursorPosition.x, initialY: cursorPosition.y, brandMark, provenanceLabel, styles });
}
// Re-install after every full navigation (the injected nodes are wiped on reload).
function attachPageNavigationHook() {
  page.on("framenavigated", async (frame) => {
    if (frame === page.mainFrame()) await installChrome().catch(() => {});
  });
}

const wait = (ms) => page.waitForTimeout(ms);

async function trackSubtitle(text, holdMs) {
  const duration = captionDuration(text, holdMs);
  const startMs = timelineNow() - videoStartedActiveAt;
  const caption = { start_ms: startMs, end_ms: startMs, text };
  captions.push(caption);
  // The active capture clock owns the visible interval. A timer can wake
  // early; keep holding instead of declaring a future end that was not shown.
  let remaining = duration;
  while (remaining > 0) {
    await wait(Math.ceil(remaining));
    remaining = startMs + duration - (timelineNow() - videoStartedActiveAt);
  }
  caption.end_ms = timelineNow() - videoStartedActiveAt;
}

/** Show a caption ("narration") and hold for reading time proportional to length. */
async function say(text, holdMs) {
  await installChrome().catch(() => {});
  await page.evaluate(() => document.getElementById("rec-cap")?.classList.remove("on"));
  await wait(140);
  await page.evaluate((t) => {
    const c = document.getElementById("rec-cap");
    if (c) {
      c.textContent = t;
      c.classList.add("on");
    }
  }, text);
  await trackSubtitle(text, holdMs);
  await page.evaluate(() => document.getElementById("rec-cap")?.classList.remove("on"));
}
async function clearCaption() {
  await page.evaluate(() => document.getElementById("rec-cap")?.classList.remove("on"));
  await wait(250);
}

async function showBrand(line, nextStep = "") {
  await installChrome().catch(() => {});
  await page.evaluate(({ text, nextStep }) => {
    const brand = document.getElementById("rec-brand");
    const subtitle = document.getElementById("rec-brand-line");
    const cursor = document.getElementById("rec-cur");
    if (subtitle) subtitle.textContent = text;
    const next = document.getElementById("rec-brand-next");
    if (next) next.textContent = nextStep;
    if (cursor) cursor.style.opacity = "0";
    brand?.classList.add("on");
  }, { text: line, nextStep });
  await wait(500);
}

async function hideBrand() {
  await page.evaluate(() => {
    document.getElementById("rec-brand")?.classList.remove("on");
    const cursor = document.getElementById("rec-cur");
    if (cursor) cursor.style.opacity = "1";
  });
  await wait(500);
}

/** Keep narration and evidence visually coupled; the pulse prevents a caption beat
 * from becoming a static hold while showing exactly which product surface proves it. */
async function focus(locator) {
  await locator.waitFor({ state: "visible", timeout: 10_000 });
  await locator.scrollIntoViewIfNeeded({ timeout: 10_000 });
  await page.evaluate(() => document.querySelectorAll(".rec-focus").forEach((node) => node.classList.remove("rec-focus")));
  // Native input focus already highlights the whole shared composer. Narration
  // must not add a second pulsing rectangle around its inner textarea.
  await locator.evaluate((node) => {
    if (!node.matches("input, textarea, select") && !node.classList.contains("ui-chat-composer")) node.classList.add("rec-focus");
  });
  const box = await locator.boundingBox();
  await page.evaluate((targetIsLow) => {
    document.getElementById("rec-cap")?.classList.toggle("top", targetIsLow);
    document.getElementById("rec-proof")?.classList.toggle("low", targetIsLow);
  }, Boolean(box && box.y + box.height / 2 > SIZE.height * 0.58));
  await cursorTo(locator, "edge");
}

async function beat(text, locator, holdMs) {
  await focus(locator);
  await say(text, holdMs);
}

/** Establish the story before operating the UI: why this matters, then what Awaken does. */
async function intro(intent, capability) {
  introCount += 1;
  const title = activeStory.title ?? intent;
  await showBrand(title);
  await expect(page.locator("#rec-brand")).toHaveCSS("opacity", "1");
  await settleFrame();
  // The first encoded frame starts on the ready title card, not navigation or
  // an empty browser canvas. This uses the same cut and subtitle clock owner.
  if (introCount === 1) {
    const end = Date.now() - videoStartedAt;
    videoCuts.push({ start_ms: 0, end_ms: end });
    editorialCutMs += end;
  }
  // The story is already the hero line on the brand canvas. Keep it in the
  // exported subtitle tracks without repeating it in a second on-screen box.
  await trackSubtitle(title, activeStory.title ? 2200 : 3200);
  await hideBrand();
  await say(capability, 3800);
  await clearCaption();
}

/** A recording is also a test: the named product claim must be observable or the run fails. */
async function checkpoint(name, assertion) {
  await showProof(replayBundle ? `Replay verification · ${name}` : `Live verification · ${name}`, "busy");
  try {
    await assertion();
    checkpointCount += 1;
    await showProof(`✓ Verified · ${name}`, "ok", 1500);
    console.log(`[record] ✓ checkpoint: ${name}`);
  } catch (error) {
    await showProof(`✕ Failed · ${name}`, "", 1800);
    throw new Error(`checkpoint failed — ${name}: ${error instanceof Error ? error.message : String(error)}`);
  }
}

/** A runtime claim must fail as soon as the product reports a terminal run error. */
async function runtimeCheckpoint(name, assertion, { requireStreaming = false } = {}) {
  const startedWall = Date.now();
  const finishObservation = await observeLivePreview(page, videoStartedAt);
  let previews;
  let result;
  try {
    result = await checkpoint(name, async () => {
      const terminalFailure = page.locator('.ui-inline-notice[data-tone="warning"]').filter({
        hasText: /Run failed|运行失败|retries_exhausted/,
      }).first();
      await Promise.race([
        assertion(),
        terminalFailure.waitFor({ state: "visible", timeout: 0 }).then(async () => {
          const detail = (await terminalFailure.innerText()).replace(/\s+/g, " ").trim();
          throw new Error(`runtime failed before the claimed effect: ${detail}`);
        }),
      ]);
      previews = await finishObservation();
      livePreviews.push({ checkpoint: name, required: requireStreaming, observations: previews });
      if (requireStreaming && !hasVisibleStreamGrowth(previews)) {
        throw new Error("the product did not paint visible progressive message text; no streaming claim is recorded");
      }
    });
  } finally {
    await finishObservation().catch(() => {});
  }
  const endedWall = Date.now();
  const cuts = runtimeWaitCuts(startedWall - videoStartedAt, endedWall - videoStartedAt, previews);
  for (const cut of cuts) {
    videoCuts.push(cut);
    editorialCutMs += cut.end_ms - cut.start_ms;
  }
  if (cuts.length) console.log(`[record] editorial cut: removed ${cuts.reduce((sum, cut) => sum + cut.end_ms - cut.start_ms, 0)}ms of empty waiting; all observed live text retained`);
  if (trajectory) await trajectory.checkpoint(name);
  return result;
}

async function showProof(text, tone, holdMs = 0) {
  // DT-PRESENTATION: flagship success checks still execute and persist their
  // receipts, but technical verification banners do not cover its story.
  // Failures remain visible and block publication through the original gate.
  if (VALUE_STORIES.includes(slug) && ["busy", "ok"].includes(tone)) return;
  await installChrome().catch(() => {});
  await page.evaluate(({ text, tone }) => {
    const proof = document.getElementById("rec-proof");
    if (!proof) return;
    proof.textContent = text;
    proof.className = `on ${tone}`;
  }, { text, tone });
  if (holdMs > 0) {
    await wait(holdMs);
    await page.evaluate(() => document.getElementById("rec-proof")?.classList.remove("on"));
  }
}

/** The shareable payoff. Every flow must visibly land one concise product truth. */
async function aha(text, holdMs = 4200) {
  if (activeStory?.aha && text !== activeStory.aha) {
    throw new Error(`AHA does not match story contract: expected "${activeStory.aha}"`);
  }
  ahaCount += 1;
  await say(text, holdMs);
}

/** The existing CSS transition owns motion; calls await its actual end before
 * a short dwell/click. Evidence and typing park beside, not over, the text. */
async function cursorTo(locator, anchor = "center") {
  await locator.scrollIntoViewIfNeeded({ timeout: 3000 });
  const box = await locator.boundingBox();
  const cursor = page.locator("#rec-cur");
  const current = await cursor.boundingBox();
  if (!box || !current) throw new Error("recording target or cursor has no visible geometry");
  await expect(cursor).toHaveCSS("opacity", "1");
  const viewport = page.viewportSize() ?? SIZE;
  // Right of an inline heading is often the next sentence, not a blank margin.
  // Park reading/typing in the leading gutter; clicks still target the center.
  const x = Math.min(viewport.width - 12, Math.max(12, anchor === "edge" ? box.x - 20 : box.x + box.width / 2));
  const y = Math.min(viewport.height - 12, Math.max(12, anchor === "edge" ? box.y + Math.min(24, box.height / 2) : box.y + box.height / 2));
  const from = { x: current.x + current.width / 2, y: current.y + current.height / 2 };
  const duration = cursorMoveDuration(Math.hypot(x - from.x, y - from.y));
  const samples = await page.evaluate(async ({ x, y, duration, origin }) => {
    const node = document.getElementById("rec-cur");
    const positions = [];
    let frame;
    const sample = () => {
      const rect = node.getBoundingClientRect();
      positions.push({ at_ms: Date.now() - origin, x: rect.x + rect.width / 2, y: rect.y + rect.height / 2 });
      frame = requestAnimationFrame(sample);
    };
    sample();
    try {
      node.style.transitionDuration = `${duration}ms`;
      node.style.left = `${x}px`;
      node.style.top = `${y}px`;
      await new Promise(requestAnimationFrame);
      await Promise.all(node.getAnimations().filter(animation =>
        "transitionProperty" in animation && ["left", "top"].includes(animation.transitionProperty),
      ).map(animation => animation.finished));
    } finally { cancelAnimationFrame(frame); }
    const rect = node.getBoundingClientRect();
    positions.push({ at_ms: Date.now() - origin, x: rect.x + rect.width / 2, y: rect.y + rect.height / 2 });
    return positions;
  }, { x, y, duration, origin: videoStartedAt });
  cursorPosition = { x, y };
  cursorMotions.push({ from, to: cursorPosition, duration_ms: duration, anchor, samples });
  await wait(150);
}
async function tap() {
  await page.evaluate(() => {
    const k = document.getElementById("rec-cur");
    if (k) {
      k.classList.remove("tap");
      void k.offsetWidth;
      k.classList.add("tap");
    }
  });
  await wait(180);
}

/** Move-then-click, so the recording shows the cursor land on the target. */
async function click(locator) {
  // Evidence focus must never become an input authority. Clear the previous
  // outline before targeting the next control so a large focused container
  // cannot alter stacking or hit-testing for its sibling tabs and buttons.
  await page.evaluate(() => document.querySelectorAll(".rec-focus").forEach((node) => node.classList.remove("rec-focus")));
  // Wait for the real control's visibility, stability and enabled state before
  // placing the editorial cursor. Trial click performs no product command.
  await locator.click({ trial: true, timeout: 15_000 });
  await cursorTo(locator);
  await tap();
  await locator.click();
  await settleFrame();
}
/** Type labels and ordinary task requests visibly; fill large evidence atomically so recording cannot
 * fail because a browser spends the interaction budget synthesizing keystrokes. */
async function type(locator, text, opts = {}) {
  await page.evaluate(() => document.querySelectorAll(".rec-focus").forEach((node) => node.classList.remove("rec-focus")));
  await locator.waitFor({ state: "visible", timeout: 15_000 });
  await expect(locator).toBeEditable({ timeout: 15_000 });
  await cursorTo(locator);
  await tap();
  await locator.click();
  await cursorTo(locator, "edge");
  await replaceRecordingValue(locator, text, opts);
  await settleFrame();
}

/** Frame settling is visual pacing, never proof that a command completed. */
async function settleFrame() {
  await page.evaluate(async () => {
    await document.fonts.ready;
    await new Promise((resolveFrame) => requestAnimationFrame(() => requestAnimationFrame(resolveFrame)));
  });
}

const api = {
  page,
  ctx,
  wait,
  say,
  clearCaption,
  focus,
  beat,
  intro,
  checkpoint,
  runtimeCheckpoint,
  aha,
  expect,
  click,
  type,
  cursorTo,
  tap,
  CONSOLE,
  SIZE,
  omitDetails: async (label, action) => {
    if (!VALUE_STORIES.includes(slug)) return action();
    const start = Date.now() - videoStartedAt;
    const before = { captions: captions.length, previews: livePreviews.length };
    const result = await action();
    const cut = editorialDetailCut(start, Date.now() - videoStartedAt,
      captions.length - before.captions, livePreviews.length - before.previews);
    videoCuts.push(cut); detailCuts.push({ label, ...cut });
    editorialCutMs += cut.end_ms - cut.start_ms;
    return result;
  },
  restartAllInOne: async () => {
    if (!ownedAllInOne) throw new Error("this story does not own a restartable all-in-one process");
    return ownedAllInOne.restart();
  },
};

async function goto(path) {
  // Session pages keep an SSE connection open; `networkidle` would manufacture a
  // 30-second static pause even though the UI is ready. Couple progress to visible
  // product content instead of transport silence.
  await page.goto(`${CONSOLE}${path}`, { waitUntil: "domcontentloaded" });
  await installChrome();
  await page.locator("main").waitFor({ state: "visible", timeout: 10_000 });
  await settleFrame();
}
api.goto = goto;

let failed = false;
let flowRun;
try {
  await stage("browser authentication", 30_000, authenticateBrowser);
  const flowPath = resolve(here, "flows", `${slug}.mjs`);
  flowSourceSha256 = sha256(readFileSync(flowPath));
  const mod = await import(pathToFileURL(flowPath).href);
  activeStory = validateStory(replayBundle ? replayStory : mod.story);
  // Playwright begins a page's video at newPage(), not at the first navigation.
  // Perform deterministic control-plane preparation against the authenticated
  // context first so setup latency and a blank canvas never enter the release.
  if (!replayBundle && typeof mod.prepare === "function") {
    await stage("pre-record Provider and fixture preparation", MAX_PREPARE_MS, () =>
      mod.prepare({ page: { request: ctx.request }, ctx, BACKEND }));
  }
  page = await ctx.newPage();
  api.page = page;
  videoStartedAt = Date.now();
  videoStartedActiveAt = activeNow();
  const apiContract = sha256(readFileSync(resolve(here, "../src/lib/api/types.ts")));
  if (!replayBundle && process.env.AWAKEN_RECORD_TRAJECTORY_DIR) {
    trajectory = await installTrajectoryCapture(page, { directory: process.env.AWAKEN_RECORD_TRAJECTORY_DIR,
      origin: videoStartedAt, source: { story: slug, product_revision: recordedProductRevision,
        harness_sha256: harnessSha256, flow_source_sha256: flowSourceSha256,
        trajectory_support_sha256: trajectorySupportHashes,
        api_contract_sha256: apiContract, evidence_kind: evidence.kind } });
  }
  attachPageNavigationHook();
  await installChrome();
  let flowTimer;
  try {
    flowRun = Promise.resolve(replayBundle ? replayConversation(page, replayBundle, apiContract, api) : mod.run(api));
    await stage("recorded story", MAX_FLOW_MS, () => flowRun, () => page?.close());
  } finally {
    clearTimeout(flowTimer);
  }
  if (introCount === 0) throw new Error("story contract failed: flow has no intent/capability intro");
  if (checkpointCount === 0) throw new Error("test contract failed: flow has no passing checkpoint");
  if (ahaCount !== 1) throw new Error(`story contract failed: expected exactly one AHA, got ${ahaCount}`);
  await expect(page.locator("#rec-provenance")).toBeVisible();
  await expect(page.locator("#rec-provenance")).toHaveText(provenanceLabel);
  await showBrand(activeStory.aha, activeStory.next_step);
  await trackSubtitle("Awaken Agents · work that can continue.", 3000);
  if (activeStory.next_step) await trackSubtitle(activeStory.next_step, 2200);
  await clearCaption();
  // Leave the closing card visible through context close and the final frame.
} catch (e) {
  failed = true;
  failureReason = e instanceof Error ? e.message : String(e);
  console.error(`[record] flow ${slug} failed:`, failureReason);
  await installChrome().catch(() => {});
  await showProof(`✕ Recording stopped · ${failureReason}`, "", 1800).catch(() => {});
  await page?.screenshot({ path: resolve(outDir, `${artifactSlug}.failed.png`), fullPage: false }).catch(() => {});
} finally {
  // A timer cannot cancel an arbitrary flow Promise. Attach its terminal error
  // before closing Playwright so late page-closed failures cannot escape as an
  // unhandled rejection and suppress the failed-run video diagnostics.
  flowRun?.catch(() => {});
  await page?.waitForTimeout(600).catch(() => {});
  if (trajectory) {
    try { trajectoryReceipt = await trajectory.finish({ complete: !failed }); }
    catch (error) { failed = true; failureReason = `trajectory capture failed: ${error.message}`; }
  }
  const video = page?.video();
  await stage("browser context close", MAX_CONTEXT_CLOSE_MS, () => ctx.close()).catch((error) => {
    console.warn(`[record] graceful context close did not finish; browser close will finalize video: ${error.message}`);
  });
  if (suspensionFailure && !failed) {
    failed = true;
    failureReason = suspensionFailure;
  }
  await stage("browser close", MAX_CLOSE_MS, () => browser.close()).catch((error) => {
    failed = true;
    failureReason ??= error.message;
    console.error(`[record] ${error.message}`);
  });
  if (ownedAllInOne) {
    await stage("owned all-in-one shutdown", 15_000, () => ownedAllInOne.stop()).catch((error) => {
      failed = true;
      failureReason ??= error.message;
      console.error(`[record] ${error.message}`);
    });
  }
  if (video) {
    const src = await stage("recorded video path", MAX_CLOSE_MS, () => video.path());
    let artifact = failed ? `${artifactSlug}.failed` : artifactSlug;
    let webm = resolve(outDir, `${artifact}.webm`);
    let measuredDurationMs;
    if (existsSync(src)) renameSync(src, webm);
    rmSync(rawDir, { recursive: true, force: true });
    // Mux atomically so a partial MP4 can never masquerade as a successful run.
    try {
      const mp4 = resolve(outDir, `${artifact}.mp4`);
      const temporaryMp4 = resolve(outDir, `${artifact}.mp4.tmp.mp4`);
      const encodeStarted = activeNow();
      console.log(`[record] → video encode (timeout ${MAX_ENCODE_MS}ms)`);
      // CRF 14 raises the visual-quality floor above the prior CRF 16 output;
      // `superfast` keeps the CRF 14 visual-quality target, resolution, frame
      // rate, and High profile. It spends a little more disk to keep dense UI
      // recordings inside the encode timeout on machines where `veryfast` can
      // fall below real time.
      // Bound the existing encoder instead of letting a many-core host create
      // dozens of frame buffers and exhaust shared memory under concurrent builds.
      // Decoder/filter/encoder budgets change resource use, never the media floor.
      const encoder = ["-c:v", "libx264", "-threads", "2", "-crf", "14", "-preset", "superfast", "-profile:v", "high"];
      const cuts = mergedVideoCuts();
      const suspensionShift = cuts
        .map(({ start_ms, end_ms }) =>
          `-${(end_ms - start_ms) / 1000}/TB*gte(T\\,${end_ms / 1000})`)
        .join("");
      const suspensionFilter = cuts
        .map(({ start_ms, end_ms }) => {
          const end = end_ms / 1000;
          const start = start_ms / 1000;
          return `not(between(t\\,${start}\\,${end}))`;
        })
        .join("*");
      const videoFilter = `${suspensionFilter ? `select=${suspensionFilter},` : ""}setpts=PTS${suspensionShift},fps=30,scale=${OUTPUT_SIZE.width}:${OUTPUT_SIZE.height}:flags=lanczos`;
      await execFileActive(
        "ffmpeg",
        ["-y", "-threads", "2", "-filter_threads", "1", "-i", webm, "-vf", videoFilter, ...encoder,
         "-level", "4.2", "-g", "60",
         "-pix_fmt", "yuv420p", "-movflags", "+faststart", temporaryMp4],
        MAX_ENCODE_MS,
      );
      console.log(`[record] ← video encode (${activeNow() - encodeStarted}ms)`);
      const probeStarted = activeNow();
      console.log(`[record] → video quality probe (timeout ${MAX_PROBE_MS}ms)`);
      const quality = await verifyFinalVideo(temporaryMp4);
      measuredDurationMs = Math.round(quality.duration_seconds * 1000);
      console.log(`[record] ← video quality probe (${activeNow() - probeStarted}ms)`);
      const frameDirectory = mkdtempSync(join(outDir, ".edge-frames-"));
      try {
        const lastFrame = Math.max(0, Math.round(quality.duration_seconds * VIDEO_QUALITY_FLOOR.fps) - 1);
        await execFileActive("ffmpeg", ["-y", "-threads", "2", "-filter_threads", "1", "-i", temporaryMp4,
          "-vf", `select=eq(n\\,0)+eq(n\\,${lastFrame})`, "-fps_mode", "vfr", "-frames:v", "2",
          join(frameDirectory, "%d.png")], MAX_ENCODE_MS);
        for (const [number, extension] of [[1, "poster.png"], [2, "end.png"]]) {
          renameSync(join(frameDirectory, `${number}.png`), resolve(outDir, `${artifact}.${extension}`));
        }
      } finally { rmSync(frameDirectory, { recursive: true, force: true }); }
      renameSync(temporaryMp4, mp4);
      if (process.env.AWAKEN_RECORD_KEEP_WEBM !== "1") rmSync(webm, { force: true });
      console.log(`[record] ✓ ${artifact}.mp4`);
    } catch (e) {
      const detail = String(e?.stderr ?? e?.message ?? e).trim().split(/[\r\n]+/).slice(-4).join(" | ");
      failureReason = `ffmpeg failed: ${detail}`;
      if (!failed) {
        const failedWebm = resolve(outDir, `${artifactSlug}.failed.webm`);
        if (existsSync(webm)) renameSync(webm, failedWebm);
        webm = failedWebm;
        artifact = `${artifactSlug}.failed`;
      }
      failed = true;
      rmSync(resolve(outDir, `${artifactSlug}.mp4.tmp.mp4`), { force: true });
      rmSync(resolve(outDir, `${artifactSlug}.failed.mp4.tmp.mp4`), { force: true });
      console.error(`[record] kept ${webm}; ${failureReason}`);
    }
    writeCaptionArtifacts(artifact, captions);
    writeFileSync(resolve(outDir, `${artifact}.story.json`), `${JSON.stringify({
      ...activeStory,
      flow_source_sha256: flowSourceSha256,
      harness_sha256: harnessSha256,
      product_revision: recordedProductRevision,
      source_edition: RECORDING_EDITION,
      evidence_kind: evidence.kind,
      recorded_at: new Date().toISOString(),
      editorial_cuts: mergedVideoCuts(),
      shortened_detail_sections: detailCuts,
      live_previews: livePreviews,
      cursor_motions: cursorMotions,
      ...(trajectoryReceipt ? { trajectory: trajectoryReceipt } : {}),
      trajectory_support_sha256: trajectorySupportHashes,
      ...(replayBundle ? { replay_source: replayBundle.source, replay_scope: "Historical UI rendering; no fresh model or external-operation qualification" } : {}),
      ...(measuredDurationMs !== undefined ? { duration_ms: measuredDurationMs } : {}),
      passed: !failed,
      ...(failureReason ? { failure: failureReason } : {}),
    }, null, 2)}\n`);
  }
}

function sha256(content) {
  return createHash("sha256").update(content).digest("hex");
}
process.exit(failed ? 1 : 0);

async function preflightAllInOne() {
  const consoleOrigin = new URL(CONSOLE).origin;
  const backendOrigin = new URL(BACKEND).origin;
  if (consoleOrigin !== backendOrigin) {
    throw new Error(`recording requires one all-in-one origin; console=${consoleOrigin}, api=${backendOrigin}`);
  }
  const readiness = await fetch(`${BACKEND}/readyz`, { signal: AbortSignal.timeout(4000) });
  if (!readiness.ok) throw new Error(`readyz returned HTTP ${readiness.status}`);
  const shell = await fetch(`${CONSOLE}/`, { signal: AbortSignal.timeout(4000) });
  const html = await shell.text();
  if (!shell.ok || !shell.headers.get("content-type")?.includes("text/html") || !html.includes('id="root"')) {
    throw new Error("the API listener did not serve the embedded production console");
  }
}

async function createOwnedAllInOne() {
  const repository = resolve(here, "../..");
  const binary = releaseBinary(repository);
  if (!existsSync(binary)) {
    throw new Error(`restart story requires the release binary at ${binary}; build it first or set AWAKEN_RECORD_RELEASE_BINARY`);
  }
  const root = mkdtempSync(join(tmpdir(), "awaken-restart-recording-"));
  const config = join(root, "all-in-one.toml");
  writeFileSync(config, [
    'role = "all-in-one"',
    `bind = "127.0.0.1:${RESTART_PORT}"`,
    `data_dir = ${JSON.stringify(join(root, "data"))}`,
    "no_browser = true",
    ...(slug === "19-resume-local-session" ? [] : ['identity_mode = "no-login"']),
    // This story executes a protected write. Use the same OS-enforced
    // recording boundary as the other marketing stories so Worker placement
    // can truthfully satisfy their read-only and write-policy requirements.
    'sandbox_tier = "namespace"',
    "acp_clis = []",
    "",
  ].join("\n"));

  const serviceEnvironment = recordingServiceEnvironment();
  let host;
  let generation = 0;
  let output = "";
  const publicOutput = () => output.replace(/\bSetup\s+\S+/g, "Setup [private]").replace(/#local-setup=[^\s]+/g, "#local-setup=[private]");

  const exitCode = (processHandle) => processHandle.exitCode != null
    ? Promise.resolve(processHandle.exitCode)
    : new Promise((resolveExit) => processHandle.once("exit", (code) => resolveExit(code ?? 1)));

  const start = async () => {
    output = "";
    host = spawn(binary, ["all-in-one", "--config", config], {
      cwd: root,
      env: serviceEnvironment,
      stdio: ["ignore", "pipe", "pipe"],
    });
    const append = (chunk) => { output = `${output}${chunk}`.slice(-200_000); };
    host.stdout.on("data", append);
    host.stderr.on("data", append);
    const deadline = Date.now() + 45_000;
    while (Date.now() < deadline) {
      if (host.exitCode != null) throw new Error(`owned all-in-one exited before readiness:\n${publicOutput()}`);
      try {
        const ready = await fetch(`${OWNED_ORIGIN}/readyz`, { signal: AbortSignal.timeout(700) });
        if (ready.ok) {
          generation += 1;
          return host.pid;
        }
      } catch {
        // This bounded loop owns normal startup latency.
      }
      await new Promise((resolveWait) => setTimeout(resolveWait, 200));
    }
    throw new Error(`owned all-in-one did not become ready within 45000ms:\n${publicOutput()}`);
  };

  const stopHost = async () => {
    if (!host || host.exitCode != null) return;
    host.kill("SIGINT");
    const graceful = await Promise.race([
      exitCode(host).then(() => true),
      new Promise((resolveWait) => setTimeout(() => resolveWait(false), 8_000)),
    ]);
    if (!graceful && host.exitCode == null) {
      host.kill("SIGKILL");
      await Promise.race([
        exitCode(host),
        new Promise((_, reject) => setTimeout(() => reject(new Error("owned all-in-one did not stop within 12000ms")), 4_000)),
      ]);
    }
  };

  try {
    await initializeRecordingInstallation({ binary, config, root });
    await start();
  } catch (error) {
    await stopHost();
    rmSync(root, { recursive: true, force: true });
    throw error;
  }
  let closed = false;
  return {
    get setupToken() { return output.match(/\bSetup\s+(\S+)/)?.[1]; },
    get generation() { return generation; },
    async restart() {
      if (closed) throw new Error("owned all-in-one is already closed");
      const beforePid = host.pid;
      await stopHost();
      const afterPid = await start();
      if (beforePid === afterPid) throw new Error("restart did not produce a new process incarnation");
      return { before_pid: beforePid, after_pid: afterPid, generation };
    },
    async stop() {
      if (closed) return;
      closed = true;
      try {
        await stopHost();
      } finally {
        rmSync(root, { recursive: true, force: true });
      }
    },
  };
}

async function verifyFinalVideo(path) {
  const probe = await execFileActive("ffprobe", videoProbeArgs(path), MAX_PROBE_MS);
  const { quality, defects } = inspectVideoProbe(JSON.parse(probe.stdout), captions);
  if (defects.length > 0) throw new Error(`video quality gate failed: ${defects.join(", ")}`);
  return quality;
}

function writeCaptionArtifacts(artifact, entries) {
  const timed = entries.map((entry, index) => ({ ...entry, index: index + 1 }));
  writeFileSync(resolve(outDir, `${artifact}.captions.json`), `${JSON.stringify(timed, null, 2)}\n`);
  const vtt = ["WEBVTT", "", ...timed.flatMap((entry) => [
    `${formatTime(entry.start_ms, ".")} --> ${formatTime(entry.end_ms, ".")}`,
    entry.text,
    "",
  ])].join("\n");
  writeFileSync(resolve(outDir, `${artifact}.vtt`), vtt);
  const srt = timed.flatMap((entry) => [
    String(entry.index),
    `${formatTime(entry.start_ms, ",")} --> ${formatTime(entry.end_ms, ",")}`,
    entry.text,
    "",
  ]).join("\n");
  writeFileSync(resolve(outDir, `${artifact}.srt`), srt);
}

function formatTime(milliseconds, separator) {
  const ms = Math.max(0, Math.round(milliseconds));
  const hours = Math.floor(ms / 3_600_000);
  const minutes = Math.floor((ms % 3_600_000) / 60_000);
  const seconds = Math.floor((ms % 60_000) / 1000);
  const fraction = ms % 1000;
  return `${String(hours).padStart(2, "0")}:${String(minutes).padStart(2, "0")}:${String(seconds).padStart(2, "0")}${separator}${String(fraction).padStart(3, "0")}`;
}
