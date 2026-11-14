import { describe, expect, it } from "vitest";
import { NAV } from "../../lib/navigation/paths";
import { navItemMatchesQuery, resetRouteScroll } from "./AppShell";
import { navPath } from "../../lib/navigation/paths";

describe("command palette information architecture", () => {
  const sessions = NAV.find((item) => item.key === "sessions")!;
  const models = NAV.find((item) => item.key === "models")!;
  const guide = NAV.find((item) => item.key === "protocols")!;

  it.each(["API", "SDK", "AI SDK", "AG-UI", "A2A", "MCP"])("finds the one integration guide through %s", query => {
    // DT-DISCOVERY: new human page label + old API/developer protocol query ->
    // the same guide, no duplicate rail entries. An exact protocol opens that
    // method; generic API/SDK queries retain the guide's stable default.
    expect(navItemMatchesQuery(guide, query)).toBe(true);
    expect(navItemMatchesQuery(guide, "unrelated page")).toBe(false);
    const path = navPath(guide, "team", query);
    expect(path).toBe(query === "API" || query === "SDK" ? "/w/team/protocols" : `/w/team/protocols#protocol-${query.toLowerCase().replace(" ", "-")}`);
    expect(navPath(models, "team", query)).toBe("/w/team/models");
  });

  it("finds pages through localized page and group language", () => {
    expect(navItemMatchesQuery(sessions, "sessions")).toBe(true);
    expect(navItemMatchesQuery(sessions, "会话")).toBe(true);
    expect(navItemMatchesQuery(sessions, "常用")).toBe(true);
    expect(navItemMatchesQuery(models, "集成")).toBe(true);
    expect(navItemMatchesQuery(models, "凭证")).toBe(true);
    expect(navItemMatchesQuery(models, "not-a-page")).toBe(false);
  });

  it("keeps legacy English and Chinese search when another language is displayed", () => {
    // S1 translated visible label + original English/Chinese query -> same route;
    // S2 unrelated text -> no match. Search projections reuse the one label key.
    const localized = { ...sessions, label: "セッション" };
    expect(navItemMatchesQuery(localized, "セッション")).toBe(true);
    expect(navItemMatchesQuery(localized, "sessions")).toBe(true);
    expect(navItemMatchesQuery(localized, "会话")).toBe(true);
    expect(navItemMatchesQuery(localized, "not-a-page")).toBe(false);
  });

  it("resets the shell-owned scroll container when navigation changes", () => {
    const content = { scrollTop: 720 };
    resetRouteScroll(content);
    expect(content.scrollTop).toBe(0);
    expect(() => resetRouteScroll(null)).not.toThrow();
  });
});
