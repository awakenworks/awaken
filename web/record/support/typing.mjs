/** Real keyboard replacement must not emit an intermediate empty value: a
 * controlled numeric input may immediately normalize that empty value to 1. */
export async function replaceRecordingValue(locator, text, opts = {}) {
  if (text.length > (opts.sequentialLimit ?? 384) || text === "") {
    await locator.fill(text);
    return;
  }
  await locator.press("ControlOrMeta+A");
  // Medium declarations stay visibly sequential without overrunning the
  // ordinary 15s action deadline. Short fields keep their requested rhythm.
  const delay = Math.min(opts.delay ?? 28, Math.max(1, Math.floor(6_000 / text.length)));
  await locator.pressSequentially(text, { delay });
}
