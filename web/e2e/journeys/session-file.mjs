/** One visible File journey for acceptance and filming. Upload begins from the
 * shared composer +; a preview is explicit and never sends the user's draft. */
export async function uploadConversationFile({ page, expect, name, content, mimeType = "text/plain", click = target => target.click(), onPreview }) {
  await click(page.getByRole("button", { name: "Add to conversation", exact: true }));
  const chooser = page.waitForEvent("filechooser");
  await click(page.getByRole("menuitem", { name: "Upload files", exact: true }));
  const uploaded = page.waitForResponse(response => response.request().method() === "POST" && /^\/v1\/(?:workspaces\/[^/]+\/)?files$/.test(new URL(response.url()).pathname));
  await (await chooser).setFiles({ name, mimeType, buffer: Buffer.from(content) });
  const response = await uploaded;
  expect(response.ok(), "visible File upload response").toBeTruthy();
  const file = await response.json(); expect(file.filename).toBe(name);
  const inputs = page.getByRole("region", { name: "Conversation inputs" });
  await expect(inputs.getByText(name, { exact: true })).toBeVisible({ timeout: 30_000 });
  await expect(inputs.getByRole("button", { name: `Remove from conversation: ${name}`, exact: true })).toBeVisible({ timeout: 30_000 });
  if (onPreview) {
    await click(inputs.getByText(name, { exact: true }));
    const dialog = page.getByRole("dialog", { name, exact: true });
    const selected = dialog.getByLabel("Selected file content", { exact: true });
    await expect(selected).toBeVisible();
    await onPreview(selected);
    await click(dialog.getByRole("button", { name: "Close", exact: true }));
  }
  return file;
}
