import assert from "node:assert/strict";
import test from "node:test";
import { chromium } from "@playwright/test";
import { replaceRecordingValue } from "./typing.mjs";

test("visible replacement keeps controlled numbers exact and text input sequential", async () => {
  // DT-REPLACE: C1 numeric oninput normalizes empty to1, C2 old value selected,
  // C3 short new value / large evidence / explicit empty. R1 clear+type2
  // reproduces12; R2 C1+C2+short2 -> exactly2 with no empty event. R3 text
  // replacement -> actual M/Ma/Maya input events; R4 large/empty -> one bounded
  // atomic fill. This tests real Chromium selection/events, not a mocked call log.
  const browser = await chromium.launch({ headless: true });
  try {
    const page = await browser.newPage();
    await page.setContent('<input id="budget" type="number" min="1" value="8"><textarea id="text">Old draft</textarea>');
    await page.evaluate(() => {
      window.observed = [];
      document.getElementById("budget").addEventListener("input", event => {
        window.observed.push(event.target.value);
        event.target.value = String(Math.max(1, Number(event.target.value) || 1));
      });
      document.getElementById("text").addEventListener("input", event => window.observed.push(event.target.value));
    });
    const number = page.locator("#budget");
    await number.fill("");
    await number.pressSequentially("2");
    assert.equal(await number.inputValue(), "12", "observed original failure mechanism");
    await page.evaluate(() => { window.observed = []; });
    await replaceRecordingValue(number, "2", { delay: 1 });
    assert.equal(await number.inputValue(), "2");
    assert.deepEqual(await page.evaluate(() => window.observed), ["2"]);
    // R2b replacement with multiple digits stays exact; R2c invalid zero or
    // explicit clear still obeys the product's minimum, without synthetic input.
    for (const [entered, actual] of [["12", "12"], ["0", "1"], ["", "1"]]) {
      await replaceRecordingValue(number, entered, { delay: 1 });
      assert.equal(await number.inputValue(), actual);
    }
    const text = page.locator("#text");
    await page.evaluate(() => { window.observed = []; });
    await replaceRecordingValue(text, "Maya", { delay: 1 });
    assert.equal(await text.inputValue(), "Maya");
    assert.deepEqual(await page.evaluate(() => window.observed), ["M", "Ma", "May", "Maya"]);
    const evidence = "Exact source evidence. ".repeat(30);
    await replaceRecordingValue(text, evidence);
    assert.equal(await text.inputValue(), evidence);
    await replaceRecordingValue(text, "");
    assert.equal(await text.inputValue(), "");
  } finally { await browser.close(); }
});

test("medium instructions retain real character events inside the ordinary action deadline", async () => {
  // DT-MEDIUM: C1 explicit sequential ceiling includes a medium declaration;
  // C2 fixed28ms * 660 chars would exceed the real 15s action deadline. R5
  // adaptive pacing -> exact final value and one native event per character,
  // without an atomic paste, cleared-field normalization or timeout override.
  const browser = await chromium.launch({headless: true});
  try {
    const page = await browser.newPage();
    page.setDefaultTimeout(15_000);
    await page.setContent('<textarea aria-label="Instructions">Old draft</textarea>');
    await page.evaluate(() => {
      window.values = [];
      document.querySelector('textarea').addEventListener('input', event => window.values.push(event.target.value));
    });
    const instructions = "Check the supplied contract. ".repeat(24);
    assert.ok(instructions.length * 28 > 15_000, 'same original failure partition');
    const field = page.getByLabel('Instructions');
    await replaceRecordingValue(field, instructions, {sequentialLimit: 1024});
    assert.equal(await field.inputValue(), instructions);
    const values = await page.evaluate(() => window.values);
    assert.equal(values.length, instructions.length);
    assert.ok(values.every((value, index) => value === instructions.slice(0, index + 1)));
  } finally { await browser.close(); }
});
