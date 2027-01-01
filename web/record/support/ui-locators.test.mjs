import assert from "node:assert/strict";
import test from "node:test";
import { chromium, expect } from "@playwright/test";
import { createElement } from "react";
import { renderToStaticMarkup } from "react-dom/server";
import { ChatMessage } from "@awaken/ui/ai";
import { policyVerdictAnchor } from "./standalone-course.mjs";
import { READ_ONLY_INPUT_ACCESS, responseBody } from "./ui-locators.mjs";

test("response framing excludes message chrome without accepting clipped text", async () => {
  // DT-BODY: C1 shipped ChatMessage has author/padding around its text;
  // C2 body fits scrollport. R1 C1+C2 -> body visible although the whole
  // article is clipped (observed real failure .941). R2 body itself is too
  // tall -> the unchanged .99 viewport requirement still refuses it.
  const browser = await chromium.launch({ headless: true });
  try {
    const page = await browser.newPage({ viewport: { width: 800, height: 600 } });
    const markup = renderToStaticMarkup(createElement(ChatMessage, {
      role: "assistant", authorLabel: "Agent",
      body: createElement("p", { style: { whiteSpace: "pre-line", lineHeight: "24px", margin: 0 } },
        "Subject: Customer follow-up\nHi Maya,\nDraft date: 2 November.\nLogo and screenshots: 28 October.\nDraft only. Not sent."),
    }));
    await page.setContent(`<style>.viewport{height:180px;width:600px;overflow:auto;margin:100px 0}.ui-chat-message{padding:30px;display:flex}.ui-chat-message__header{height:60px}</style><div class="viewport">${markup}</div>`);
    const message = page.locator('[data-role="assistant"]');
    const body = responseBody(message);
    await expect(body).toHaveCount(1);
    await body.scrollIntoViewIfNeeded();
    await expect(body).toBeInViewport({ ratio: .99 });
    await expect(message).not.toBeInViewport({ ratio: .99 });
    assert.match(await body.innerText(), /2 November/);
    assert.doesNotMatch(await body.innerText(), /Agent/);
    await body.locator("p").evaluate(node => {
      node.textContent = Array.from({ length: 30 }, (_, index) => "Actual response line " + (index + 1)).join("\n");
    });
    await body.scrollIntoViewIfNeeded();
    await expect(body).not.toBeInViewport({ ratio: .99 });
    await page.close();
  } finally { await browser.close(); }
});

test("input access proof selects the exact expanded value instead of the filename summary", async () => {
  // DT-INPUT-ACCESS: R1 summary contains status + expanded exact status ->
  // one detail target; R2 only the summary remains -> no proof target. English
  // and Chinese keep the original meaning; this selector grants no authority.
  const browser = await chromium.launch({ headless: true });
  try {
    for (const label of ["Read only", "只读"]) {
      const page = await browser.newPage();
      try {
        await page.setContent(`<section role="dialog" aria-label="Inputs"><details open><summary>source.txt · ${label}</summary><span>${label}</span></details></section>`);
        const access = page.getByRole("dialog", { name: "Inputs" }).getByText(READ_ONLY_INPUT_ACCESS);
        assert.equal(await access.count(), 1);
        assert.equal(await access.isVisible(), true);
        await page.locator("span").evaluate((node) => node.remove());
        assert.equal(await access.count(), 0);
      } finally { await page.close(); }
    }
  } finally { await browser.close(); }
});

test("a compact compatibility brief fits while spaced sections still fail", async () => {
  // DT-BRIEF: C1 identical substantive finding; C2 compact labeled paragraphs or
  // spaced Markdown sections; C3 actual scrollport. R1 compact + adequate
  // scrollport -> all five labels and both remedies fit at the unchanged .99.
  // R2 spaced sections exceed it (recorded failure .955) -> refused. R3 even
  // compact content in an undersized scrollport -> refused. R4 narrow Preview
  // -> each field paragraph fits separately; one merged paragraph is refused.
  // Formatting cannot
  // certify semantics: the original live-model finding checks remain separate.
  const lines = [
    "Compatibility: Not backward compatible.",
    "Breaking changes: result_url removed; status pending/running/completed becomes queued/running/succeeded/failed.",
    "Client impact: Existing field readers and enum handlers can fail.",
    "Migration actions: Proposed: retain result_url through deprecation or version removal; update status handlers with explicit pending→queued and completed→succeeded/failed mapping.",
    "Publish decision: Do not publish as-is; these remedies are proposed, not completed.",
  ];
  const browser = await chromium.launch({ headless: true });
  try {
    const page = await browser.newPage({ viewport: { width: 1280, height: 800 } });
    const render = async (content, height = 315, width = 880) => {
      const markup = renderToStaticMarkup(createElement(ChatMessage, {
        role: "assistant", authorLabel: "Agent", body: content,
      }));
      await page.setContent(`<style>.viewport{height:${height}px;width:${width}px;overflow:auto;margin:100px 0;font:16px/1.5 sans-serif}.ui-chat-message{padding:20px}.ui-chat-message__header{height:24px}p{margin:0 0 16px}</style><div class="viewport">${markup}</div>`);
      const body = responseBody(page.locator('[data-role="assistant"]'));
      await body.scrollIntoViewIfNeeded();
      return body;
    };
    // Representative rendered blocks inside the shipped ChatMessage shell;
    // this exercises framing, not Markdown parsing or provider compliance.
    const compact = createElement("div", null, ...lines.map((line, index) => createElement("p", { key: index }, line)));
    await expect(await render(compact)).toBeInViewport({ ratio: .99 });
    const spaced = createElement("div", null, ...lines.flatMap((line, index) => {
      const colon = line.indexOf(": ");
      return [createElement("p", { key: index + "label" }, createElement("strong", null, line.slice(0, colon))),
        createElement("p", { key: index + "body" }, line.slice(colon + 2))];
    }));
    await expect(await render(spaced)).not.toBeInViewport({ ratio: .99 });
    await expect(await render(compact, 100)).not.toBeInViewport({ ratio: .99 });
    const narrow = await render(compact, 200, 360);
    await expect(narrow).not.toBeInViewport({ ratio: .99 });
    for (const paragraph of await narrow.locator("p").all()) {
      await paragraph.scrollIntoViewIfNeeded();
      await expect(paragraph).toBeInViewport({ ratio: .99 });
    }
    const merged = await render(createElement("p", null, lines.join(" ")), 200, 360);
    await expect(merged.locator("p")).not.toBeInViewport({ ratio: .99 });
  } finally { await browser.close(); }
});

test("policy evidence matches the actual answer body, independent of adjacent author text", async () => {
  // DT-ANSWER-IDENTITY: R1 clause begins the body immediately after author
  // chrome -> the body regex must match (actual failed-take cause). R2 clause
  // appears only in an author label -> body proof must refuse. The shipped UI
  // component renders both cases; no copied message markup or model outcome.
  const browser = await chromium.launch({ headless: true });
  try {
    const page = await browser.newPage();
    const render = async (authorLabel, text) => {
      await page.setContent(renderToStaticMarkup(createElement(ChatMessage, {
        role: "assistant", authorLabel, body: createElement("p", null, text),
      })));
      return responseBody(page.locator('[data-role="assistant"]'));
    };
    await expect(await render("Hotel Policy Checker", "STAY-180 | cap: USD180 | overage: USD30 | human review: yes")).toContainText(/\bSTAY-180\b/);
    await expect(await render("STAY-180 reviewer", "No policy was supplied.")).not.toContainText(/\bSTAY-180\b/);
    // Numeric boundaries, not word boundaries: USD30 and30USD remain the
    // same amount;130/300/30.50 must not become an overage reader anchor.
    for (const value of ["USD30", "30 USD", "$30.00", "30USD"]) {
      await render("Agent", `STAY-180: overage ${value}; flag for human review.`);
      await expect(await policyVerdictAnchor(page.locator('[data-role="assistant"]'))).toHaveCount(1);
    }
    for (const value of ["USD300", "USD130", "USD30.50"]) {
      await render("Agent", `STAY-180: amount ${value}.`);
      await expect(await policyVerdictAnchor(page.locator('[data-role="assistant"]'))).toHaveCount(0);
    }
    await page.close();
  } finally { await browser.close(); }
});
