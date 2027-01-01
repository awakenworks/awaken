// The shared UI Card is a semantic section. Proofs bind a visible heading to
// its owning section instead of depending on a library-private CSS class.
export const READ_ONLY_INPUT_ACCESS = /^(?:Read only|只读)$/;

/** Shipped ChatMessage body only: avatar, author and action chrome are not
 * response text. An oversized body must still fail the normal viewport gate. */
export function responseBody(message) {
  return message.locator(":scope > .ui-chat-message__content > .ui-chat-message__body");
}

export function cardWithHeading(page, name) {
  return page.locator("section").filter({ has: page.getByRole("heading", { name }) });
}

/** The retained hidden transcript may name the same file. Artifacts own the
 * filename and download control; multiple rows still fail instead of guessing. */
export function sessionArtifactRow(page, filename) {
  return cardWithHeading(page, /Session artifacts|Session 产物/).getByText(filename, { exact: true }).locator("..");
}

/** Exercise the product's authorized download control, not a recorder HTTP path. */
export async function downloadArtifact(page, filename, click, expect) {
  const row = sessionArtifactRow(page, filename);
  const pending = page.waitForEvent("download");
  await click(row.getByRole("button", { name: /download|下载/i }));
  const download = await pending;
  expect(await download.failure()).toBeNull();
  expect(download.suggestedFilename()).toBe(filename);
  const stream = await download.createReadStream();
  if (!stream) throw new Error("the product download returned no readable file");
  const chunks = [];
  for await (const chunk of stream) chunks.push(Buffer.from(chunk));
  return Buffer.concat(chunks).toString("utf8");
}

// The current decision projects its captured public input in this review.
// Readable file content is primary; its exact JSON stays behind the existing
// review disclosure. Historical ToolCallCard input is not decision authority.
// No recorder-side preview data or second approval authority is created.
export async function pendingFileReview(card, toolUse, expectedPath, expect) {
  const input = toolUse?.input;
  if (input?.file_path !== expectedPath || typeof input.content !== "string") {
    throw new Error("pending write lacks the exact file path and content needed for review");
  }
  const review = card.locator(".pending-file-review");
  await expect(review).toBeVisible();
  await expect(review.locator(".pending-file-review__path")).toHaveText(expectedPath);
  const content = review.getByLabel("File content", { exact: true });
  await expect(content).toBeVisible();
  expect(await content.evaluate((element) => element.textContent)).toBe(input.content);
  // Current decisions expose captured public arguments here. The historical
  // Shared ToolCallCard has no current raw input and may be disabled.
  const disclosure = review.locator(":scope > details");
  await expect(disclosure).toHaveCount(1);
  await expect(disclosure).not.toHaveAttribute("open");
  return review;
}

/** Open the one account surface before changing a console preference. */
export async function openConsolePreferences(page) {
  const trigger = page.locator(".identity-trigger");
  if (await trigger.getAttribute("aria-expanded") !== "true") await trigger.click();
  await page.locator(".identity-menu").waitFor({ state: "visible" });
}

/** Tests and films use the same visible inspection entry, never a direct URL
 * or a second inspector. Shared Popover owns focus, dismissal and keyboard. */
/** Session detail has three tabs (Conversation, Artifacts, Trace) and one side
 * view (Results & usage). Inputs live under Artifacts; Configuration and
 * Integrations under Trace. Returns the opened section or the usage dialog. */
export async function openSessionDetails(page, name, click = target => target.click()) {
  const tabs = page.locator(".session-workbench-nav [role=navigation], .session-workbench-nav nav").first().getByRole("link");
  const section = page.locator("details.session-trace-section").filter({ has: page.locator(":scope > summary").filter({ hasText: name }) });
  for (const index of [2, 1]) {
    await click(tabs.nth(index));
    // The tab renders after navigation; wait briefly before trying the next tab.
    if (await section.first().waitFor({ state: "visible", timeout: 3_000 }).then(() => true, () => false)) {
      if (await section.getAttribute("open") === null) await click(section.locator("summary").first());
      return section;
    }
  }
  const navLink = page.locator(".session-inspection-nav a").filter({ hasText: name });
  await click((await navLink.count()) ? navLink.first() : page.locator('.session-inspection-nav a[href*="view=usage"]'));
  return page.getByRole("dialog").last();
}
