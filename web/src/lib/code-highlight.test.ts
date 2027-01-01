import { createElement } from "react";
import { renderToStaticMarkup } from "react-dom/server";
import { describe, expect, it } from "vitest";
import { AgentsI18nProvider } from "../i18n";
import { findMatchingLineNumbers, tokenizeCodeLines } from "./code-highlight";
import { CodeBlock } from "../components/ui/CodeBlock";

describe("offline code highlighter & CodeBlock", () => {
  it("tokenizes TypeScript, bash, dotenv, and JSON into semantic token kinds", () => {
    const tsLines = tokenizeCodeLines('const id = "agent-1"; // comment\nreturn fetch(id);', "ts");
    expect(tsLines).toHaveLength(2);
    expect(tsLines[0]?.some((t) => t.kind === "keyword" && t.text === "const")).toBe(true);
    expect(tsLines[0]?.some((t) => t.kind === "string" && t.text === '"agent-1"')).toBe(true);
    expect(tsLines[0]?.some((t) => t.kind === "comment")).toBe(true);
    expect(tsLines[1]?.some((t) => t.kind === "function" && t.text === "fetch")).toBe(true);

    const envLines = tokenizeCodeLines("AWAKEN_API_KEY=secret\n# comment", "dotenv");
    expect(envLines[0]).toEqual([
      { kind: "variable", text: "AWAKEN_API_KEY" },
      { kind: "punctuation", text: "=" },
      { kind: "string", text: "secret" },
    ]);
    expect(envLines[1]).toEqual([{ kind: "comment", text: "# comment" }]);

    const bashLines = tokenizeCodeLines('curl -X POST "$AWAKEN_BASE_URL/v1/sessions"', "bash");
    expect(bashLines[0]?.some((t) => t.kind === "keyword" && t.text === "curl")).toBe(true);
    expect(bashLines[0]?.some((t) => t.kind === "property" && t.text === "-X")).toBe(true);

    const jsonLines = tokenizeCodeLines('{"version": 3, "ok": true}', "json");
    expect(jsonLines[0]?.some((t) => t.kind === "property" && t.text === '"version"')).toBe(true);
    expect(jsonLines[0]?.some((t) => t.kind === "number" && t.text === "3")).toBe(true);
    expect(jsonLines[0]?.some((t) => t.kind === "keyword" && t.text === "true")).toBe(true);

    for (const bad of ["", undefined, null]) {
      expect(tokenizeCodeLines(bad, "json")).toEqual([[{ kind: "plain", text: "" }]]);
      expect(findMatchingLineNumbers(bad, ["anything"])).toEqual([]);
    }
  });

  it("finds 1-based matching line numbers and renders highlighted CodeBlock rows", () => {
    const snippet = 'const base = process.env.AWAKEN_BASE_URL;\nconst agent = "pr-reviewer";\nconst env = "env_prod";';
    const matched = findMatchingLineNumbers(snippet, ["pr-reviewer", /\bAWAKEN_BASE_URL\b/]);
    expect(matched).toEqual([1, 2]);

    const html = renderToStaticMarkup(
      createElement(AgentsI18nProvider, {
        initialLocale: "en",
        children: createElement(CodeBlock, {
          code: snippet,
          language: "ts",
          title: "integration.ts",
          highlightLines: matched,
          highlightCaption: "Pinned coordinates",
        }),
      }),
    );
    expect(html).toContain('data-line="1" data-highlighted="true"');
    expect(html).toContain('data-line="2" data-highlighted="true"');
    expect(html).not.toContain('data-line="3" data-highlighted="true"');
    expect(html).toContain("aw-tok--keyword");
    expect(html).toContain("Pinned coordinates");
  });

  it("keeps line numbers out of DOM text, places newlines between line spans, and handles undefined code safely", () => {
    const snippet = ["// line 1", "import { a } from './b';", "const x = 1;", "console.log(x);"].join("\n");
    const html = renderToStaticMarkup(
      createElement(AgentsI18nProvider, {
        initialLocale: "en",
        children: createElement(CodeBlock, {
          code: snippet,
          language: "ts",
          showLineNumbers: true,
        }),
      }),
    );
    // Line numbers render via CSS attr(data-line-num), never as text inside <code>.
    expect(html).toContain('data-line-num="1"');
    expect(html).not.toContain('aw-code-line__num" aria-hidden="true">1<');
    // Newlines separate .aw-code-line spans so inline-block rows stack vertically.
    expect(html).toContain("</span></span>\n<span class=\"aw-code-line\"");
    const codeMatch = html.match(/<code>([\s\S]*?)<\/code>/);
    expect(codeMatch).toBeTruthy();
    const extractedText = (codeMatch?.[1] ?? "")
      .replace(/<[^>]+>/g, "")
      .replace(/&#x27;/g, "'")
      .replace(/&amp;/g, "&")
      .replace(/&lt;/g, "<")
      .replace(/&gt;/g, ">")
      .replace(/&quot;/g, '"');
    expect(extractedText).toBe(snippet);

    // Defensive guard against undefined payloads (e.g. JSON.stringify(undefined)).
    expect(() => tokenizeCodeLines(undefined as unknown as string, "json")).not.toThrow();
    expect(() => findMatchingLineNumbers(undefined as unknown as string, ["foo"])).not.toThrow();
    expect(() =>
      renderToStaticMarkup(
        createElement(AgentsI18nProvider, {
          initialLocale: "en",
          children: createElement(CodeBlock, {
            code: undefined as unknown as string,
            language: "json",
          }),
        }),
      ),
    ).not.toThrow();
  });
});
