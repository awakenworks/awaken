import { describe, expect, it } from "vitest";
import { formatDateTime, formatNumber, formatTime } from "./format";

describe("locale-explicit product formatting", () => {
  // D1 malformed, blank or non-finite time -> unavailable, never a render error.
  // D2 epoch zero -> valid date, not a false absence. Locale affects display only.
  it.each(["en", "zh", "ja", "ar"] as const)("keeps invalid dates safe in %s", (locale) => {
    for (const value of [null, undefined, "not-a-date", "", " ", Number.NaN, Infinity, new Date("invalid")]) {
      expect(formatDateTime(value, locale)).toBe("—");
      expect(formatTime(value, locale)).toBe("—");
    }
    expect(formatDateTime(0, locale)).not.toBe("—");
    expect(formatTime(0, locale)).not.toBe("—");
  });

  it("changes presentation locale without changing the represented value", () => {
    // One instant/number + en/zh UI locale -> localized presentation only;
    // timezone/currency/domain values remain separate product settings.
    const instant = "2026-09-20T08:09:10Z";
    expect(formatNumber(1234567, "en")).toContain("1,234,567");
    expect(formatNumber(1234567, "zh")).toContain("1,234,567");
    expect(formatDateTime(instant, "en")).not.toBe(formatDateTime(instant, "zh"));
    expect(formatTime(instant, "en")).toBeTruthy();
    expect(formatTime(instant, "zh")).toBeTruthy();
  });
});
