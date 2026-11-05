import assert from "node:assert/strict";
import test from "node:test";
import { readFileSync } from "node:fs";
import { hasVisibleStreamGrowth, observeLivePreview } from "./video-quality.mjs";

test("real recording headings balance long Chinese and English copy without orphaned tails", async () => {
  // Cause/effect table: R1 short heading -> one readable line; R2 long CJK
  // or R3 long English -> balanced lines with no tiny final tail and no
  // clipping. Use the camera's actual stylesheet, never a second CSS fixture.
  const source = readFileSync(new URL("../harness.mjs", import.meta.url), "utf8");
  const styles = source.match(/const styles = `([\s\S]*?)`;/)?.[1];
  assert.ok(styles, "the recorder stylesheet must be available to its geometry test");
  const { chromium } = await import("@playwright/test");
  const browser = await chromium.launch({ headless: true });
  try {
    const page = await browser.newPage({ viewport: { width: 1280, height: 800 } });
    await page.setContent(`<style>${styles}</style><div id="rec-brand" class="on"><div id="rec-brand-line"></div><div id="rec-brand-next">Continue with your own task.</div></div>`);
    for (const text of ["接上资料，继续工作。", "210 美元住宿费超标 30 美元，结论有政策依据。", "The new conversation recalls the saved writing preferences without the previous chat history."]) {
      const geometry = await page.evaluate(async text => {
        const heading = document.getElementById("rec-brand-line"); heading.textContent = text;
        await document.fonts.ready; await new Promise(requestAnimationFrame);
        const lines = new Map(); let offset = 0;
        for (const character of text) {
          const range = document.createRange(); range.setStart(heading.firstChild, offset);
          offset += character.length; range.setEnd(heading.firstChild, offset);
          if (!character.trim()) continue;
          const rect = range.getBoundingClientRect(), key = rect.top.toFixed(2);
          lines.set(key, (lines.get(key) ?? "") + character);
        }
        const bounds = heading.getBoundingClientRect();
        return { lines: [...lines.values()], left: bounds.left, right: bounds.right, height: bounds.height };
      }, text);
      assert.ok(geometry.left >= 0 && geometry.right <= 1280 && geometry.height < 250, text);
      if (geometry.lines.length > 1) assert.ok(Array.from(geometry.lines.at(-1)).length >= 4, JSON.stringify(geometry));
      else assert.equal(geometry.lines[0], text.replace(/\s/g, ""));
    }
  } finally { await browser.close(); }
});

test("stream observation follows both real conversation DOM contracts and excludes hidden or completed history", async () => {
  // DT-PAINT: R1 Managed live Event or R2 busy AI SDK/AG-UI preview + painted
  // growth -> measured intervals and a streaming witness. R3 hidden preview
  // or R4 completed history or R5 one-paint complete answer -> no witness.
  // Each positive fixture write awaits paint before the next write: independent
  // timers can coalesce into one paint under load and do not prove R1/R2.
  // The browser text is unchanged by
  // the observer; its local DOM measurement id never claims a durable Event.
  const { chromium } = await import("@playwright/test");
  const browser = await chromium.launch({ headless: true });
  try {
    for (const rule of ["managed", "busy-preview", "hidden-preview", "history", "single-paint"]) {
      const page = await browser.newPage();
      try {
        await page.bringToFront();
        await page.setContent(rule === "managed"
          ? '<div class="transcript-live-preview" data-event-id="event-exact"></div>'
          : `<div class="agent-preview-conversation" ${rule === "hidden-preview" ? "hidden" : ""}><div role="log" aria-busy="${rule !== "history"}"><article data-role="assistant"><div class="ui-chat-message__body"></div></article></div></div>`);
        const finish = await observeLivePreview(page, Date.now());
        await page.evaluate(async (singlePaint) => {
          const body = document.querySelector(".transcript-live-preview, .ui-chat-message__body");
          for (let part = 0; part < (singlePaint ? 1 : 4); part += 1) {
            body.textContent += "Measured text grows in the real painted conversation. ".repeat(singlePaint ? 4 : 1);
            await new Promise(requestAnimationFrame);
            if (!singlePaint) await new Promise(resolve => setTimeout(resolve, 120));
          }
          await new Promise(requestAnimationFrame);
        }, rule === "single-paint");
        const observations = await finish();
        assert.equal(hasVisibleStreamGrowth(observations), rule === "managed" || rule === "busy-preview", rule);
        if (rule === "managed") assert.equal(observations[0].event_id, "event-exact");
        if (rule === "busy-preview") assert.match(observations[0].event_id, /^painted-preview-/);
        assert.equal(await page.locator(".transcript-live-preview, .ui-chat-message__body").textContent(), "Measured text grows in the real painted conversation. ".repeat(4));
      } finally { await page.close(); }
    }
  } finally { await browser.close(); }
});
