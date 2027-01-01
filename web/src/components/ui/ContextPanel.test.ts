import { createElement } from "react";
import { renderToStaticMarkup } from "react-dom/server";
import { orderContextRows, type ContextPanelGroup, type ContextPanelRow } from "@awaken/ui/workbench";
import { describe, expect, it, vi } from "vitest";
import { AgentsI18nProvider, useAgentsI18n, type AgentsLocale } from "../../i18n";
import ContextPanel, { contextStatusLabel, orderedContextRows, type ContextRow } from "./ContextPanel";

async function withLocale<T>(locale: AgentsLocale, run: () => T): Promise<T> {
  let setLocale!: ReturnType<typeof useAgentsI18n>["setLocale"];
  function Capture() { setLocale = useAgentsI18n().setLocale; return null; }
  renderToStaticMarkup(createElement(AgentsI18nProvider, { initialLocale: "en", children: createElement(Capture) }));
  await setLocale(locale);
  try {
    return run();
  } finally {
    await setLocale("en");
  }
}

describe("ContextPanel (@awaken/ui/workbench delegation)", () => {
  const sampleRows = (overrides: Partial<ContextRow>[] = []): ContextRow[] => [
    { id: "model", label: "Model", value: "gpt-5", status: "connected", detail: "Ready", onOpen: vi.fn(), ...overrides[0] },
    { id: "mcp", label: "MCP servers", value: "1 server", status: "attention", detail: "finish setup", onOpen: vi.fn(), ...overrides[1] },
    { id: "vault", label: "Runtime secrets", value: "None", status: "disconnected", onOpen: vi.fn(), ...overrides[2] },
  ];

  it("orders attention rows ahead of healthy rows while preserving authored order", () => {
    const rows = sampleRows();
    expect(orderedContextRows(rows).map((row) => row.id)).toEqual(["mcp", "model", "vault"]);
  });

  it("delegates rendering to @awaken/ui/workbench ContextPanel with localized statuses", () => {
    const rows = sampleRows();
    const html = renderToStaticMarkup(
      createElement(AgentsI18nProvider, {
        initialLocale: "en",
        children: createElement(ContextPanel, { title: "This Agent uses", rows, className: "agent-context-panel" }),
      }),
    );
    expect(html).toContain("ui-context-panel");
    expect(html).toContain("context-panel agent-context-panel");
    expect(html).toContain("ui-context-panel__row");
    expect(html.indexOf("MCP servers")).toBeLessThan(html.indexOf("Model"));
    expect(html).toContain("Needs attention · finish setup");
    expect(html).toContain("Connected · Ready");
    expect(html).toContain("Not connected");
    expect(contextStatusLabel("attention")).toBe("Needs attention");
    for (const row of rows) expect(row.onOpen).not.toHaveBeenCalled();
  });

  it("folds via native disclosure when collapsedSummary is supplied and auto-opens on attention", () => {
    const healthy = sampleRows([{ status: "connected" }, { status: "connected" }, { status: undefined }]);
    const closedHtml = renderToStaticMarkup(
      createElement(AgentsI18nProvider, {
        initialLocale: "en",
        children: createElement(ContextPanel, { title: "Context", rows: healthy, collapsedSummary: "3 items" }),
      }),
    );
    expect(closedHtml).toContain("ui-context-panel__fold");
    expect(closedHtml).not.toContain('open=""');

    const blockedHtml = renderToStaticMarkup(
      createElement(AgentsI18nProvider, {
        initialLocale: "en",
        children: createElement(ContextPanel, { title: "Context", rows: sampleRows(), collapsedSummary: "1 needs attention" }),
      }),
    );
    expect(blockedHtml).toContain('open=""');
  });

  it("orders attention ahead of unknown and ready rows without mutating input", () => {
    const input: ContextPanelRow[] = [
      { id: "ready-1", label: "Model", value: "gpt-5", status: "connected" },
      { id: "unknown-1", label: "MCP", value: "Pending", status: "unknown" },
      { id: "blocker-1", label: "Credentials", value: "Missing", status: "attention" },
      { id: "ready-2", label: "Skills", value: "2 attached", status: "disconnected" },
      { id: "blocker-2", label: "Runtime", value: "Offline", status: "attention" },
      { id: "loading-1", label: "Memory", value: "Syncing", status: "loading" },
    ];
    const snapshot = input.map((row) => row.id);
    const ordered = orderContextRows(input);
    expect(ordered.map((row) => row.id)).toEqual([
      "blocker-1",
      "blocker-2",
      "unknown-1",
      "ready-1",
      "ready-2",
      "loading-1",
    ]);
    expect(input.map((row) => row.id)).toEqual(snapshot);
    expect(orderContextRows([])).toEqual([]);
  });

  it("renders root blockers, empty groups, sorted group rows, and group error recovery", () => {
    const fixBlocker = vi.fn();
    const retryGroup = vi.fn();
    const groups: ContextPanelGroup[] = [
      { id: "skills", title: "Skills", rows: [], emptyLabel: "No skills attached" },
      {
        id: "runtime",
        title: "Runtime",
        rows: [
          { id: "env-ready", label: "Sandbox", value: "Local", status: "connected" },
          { id: "env-blocked", label: "Bridge", value: "Disconnected", status: "attention" },
        ],
      },
      {
        id: "vault",
        title: "Vaults",
        rows: [],
        error: { body: "Could not read vaults.", onRetry: retryGroup },
      },
    ];
    const html = renderToStaticMarkup(
      createElement(AgentsI18nProvider, {
        initialLocale: "en",
        children: createElement(ContextPanel, {
          title: "Readiness",
          collapsedSummary: "1 blocker",
          blockers: [{
            id: "missing-model",
            title: "Model required",
            body: "Choose a ready model before publishing.",
            action: { label: "Select model", onClick: fixBlocker },
          }],
          groups,
        }),
      }),
    );

    expect(html).toContain('open=""');
    expect(html).toContain("ui-context-panel__blocker");
    expect(html).toContain("Model required");
    expect(html).toContain("Select model");
    expect(html).toContain('<p class="ui-context-panel__empty">No skills attached</p>');
    expect(html.indexOf("Model required")).toBeLessThan(html.indexOf("No skills attached"));
    expect(html.indexOf("Bridge")).toBeLessThan(html.indexOf("Sandbox"));
    expect(html).toContain("Could not read vaults.");
    expect(html).toContain("Try again");
    expect(fixBlocker).not.toHaveBeenCalled();
    expect(retryGroup).not.toHaveBeenCalled();
  });

  it.each([
    ["en", "Connected", "Needs attention", "Not connected", "Checking…", "unknown"],
    ["zh", "已连接", "需要处理", "未连接", "检查中…", "未知"],
    ["ja", "接続済み", "注意が必要", "未接続", "確認中…", "不明"],
    ["ar", "متصل", "الحاجة إلى الاهتمام", "غير متصل", "جارٍ التحقق…", "مجهول"],
  ] as const)("renders localized status badges for %s", async (locale, connected, attention, disconnected, loading, unknown) => {
    const groups: ContextPanelGroup[] = [{
      id: "all-statuses",
      title: "Statuses",
      rows: [
        { id: "r1", label: "A", value: "1", status: "connected" },
        { id: "r2", label: "B", value: "2", status: "attention" },
        { id: "r3", label: "C", value: "3", status: "disconnected" },
        { id: "r4", label: "D", value: "4", status: "loading" },
        { id: "r5", label: "E", value: "5", status: "unknown" },
      ],
    }];
    const html = await withLocale(locale, () => renderToStaticMarkup(
      createElement(AgentsI18nProvider, {
        initialLocale: locale,
        children: createElement(ContextPanel, { title: "Status Matrix", groups }),
      }),
    ));
    expect(html).toContain(connected);
    expect(html).toContain(attention);
    expect(html).toContain(disconnected);
    expect(html).toContain(loading);
    expect(html).toContain(unknown);
    expect(html.indexOf(`>${attention}<`)).toBeLessThan(html.indexOf(`>${unknown}<`));
    expect(html.indexOf(`>${unknown}<`)).toBeLessThan(html.indexOf(`>${connected}<`));
  });
});
