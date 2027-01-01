import { createElement, type ReactElement } from "react";
import { renderToStaticMarkup } from "react-dom/server";
import { describe, expect, it, vi } from "vitest";
import ConfigDiff from "./ConfigDiff";

describe("ConfigDiff (@awaken/ui/workbench StructuredDiff delegation)", () => {
  it("renders the localized empty message when configs are equal", () => {
    const html = renderToStaticMarkup(createElement(ConfigDiff, {
      before: { name: "Reviewer", max_steps: 10 },
      after: { name: "Reviewer", max_steps: 10 },
    }));
    expect(html).toContain("ui-structured-diff__empty");
    expect(html).toContain("No differences in this comparison.");
  });

  it("renders domain labels, raw paths, badges, and collapsed JsonInspector only for long values", () => {
    const shortHtml = renderToStaticMarkup(createElement(ConfigDiff, {
      before: { name: "Old", max_steps: 4 },
      after: { name: "New", max_steps: 8 },
    }));
    expect(shortHtml).not.toContain("ui-json-inspector");
    expect(shortHtml).not.toContain("Compare full values");

    const longPrompt = "x".repeat(120);
    const html = renderToStaticMarkup(createElement(ConfigDiff, {
      before: { name: "Old", system: "Short" },
      after: { name: "New", system: longPrompt, max_steps: 8 },
    }));
    expect(html).toContain("ui-structured-diff");
    expect(html).toContain("Name");
    expect(html).toContain("System instructions");
    expect(html).toContain("Max steps");
    expect(html).toContain("ui-json-inspector");
    expect(html).toContain('aria-expanded="false"');
    expect(html).toContain("ui-json-inspector__toggle");
    expect(html).not.toContain("ui-json-inspector__body");
    expect(html).toContain("Compare full values");
    expect(html).toContain("…");
    expect(html).toContain('data-kind="added"');
    expect(html).toContain('data-kind="changed"');
  });

  it("wraps 3-way conflict resolution choices in role=group and triggers exact callbacks", () => {
    const onResolve = vi.fn<(path: string, resolution: "before" | "saved" | "local") => void>();
    const renderedControls: Record<string, Array<ReactElement<{ onClick?: () => void; onChange?: () => void }>>> = {};

    const html = renderToStaticMarkup(createElement(ConfigDiff, {
      before: { system: "Local earlier", max_steps: 4 },
      after: { system: "Saved draft", max_steps: 8 },
      renderActions: (change) => {
        const choices: Array<readonly ["before" | "saved" | "local", string]> = [
          ["before", "Use earlier local value"],
          ["saved", "Use the saved draft value"],
          ["local", "Keep current local edit"],
        ];
        const buttons = choices.map(([resolution, label]) =>
          createElement("button", {
            key: resolution,
            type: "button",
            onClick: () => onResolve(change.path, resolution),
          }, label),
        );
        renderedControls[change.path] = buttons;
        return createElement("div", null, ...buttons);
      },
    }));

    expect(html.match(/role="group"/g)).toHaveLength(2);
    expect(html).toContain('aria-label="Review field System instructions"');
    expect(html).toContain('aria-label="Review field Max steps"');
    expect(html).toContain("Use earlier local value");
    expect(html).toContain("Use the saved draft value");
    expect(html).toContain("Keep current local edit");
    expect(onResolve).not.toHaveBeenCalled();

    // Trigger each 3-way resolution callback and assert exact (path, choice) invocations.
    for (const button of renderedControls.system!) button.props.onClick?.();
    renderedControls.max_steps![1]!.props.onClick?.();

    expect(onResolve).toHaveBeenCalledTimes(4);
    expect(onResolve.mock.calls).toEqual([
      ["system", "before"],
      ["system", "saved"],
      ["system", "local"],
      ["max_steps", "saved"],
    ]);
  });

  it("shows the StructuredDiff search filter only at 6 or more changes", () => {
    const fiveHtml = renderToStaticMarkup(createElement(ConfigDiff, {
      before: { a: 1, b: 1, c: 1, d: 1, e: 1 },
      after: { a: 2, b: 2, c: 2, d: 2, e: 2 },
    }));
    expect(fiveHtml).not.toContain("ui-search-field");

    const sixHtml = renderToStaticMarkup(createElement(ConfigDiff, {
      before: { a: 1, b: 1, c: 1, d: 1, e: 1, f: 1 },
      after: { a: 2, b: 2, c: 2, d: 2, e: 2, f: 2 },
    }));
    expect(sixHtml).toContain("ui-search-field");
    expect(sixHtml).toContain('placeholder="Search…"');
  });
});
