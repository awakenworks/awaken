import { createElement } from "react";
import { renderToStaticMarkup } from "react-dom/server";
import { describe, expect, it } from "vitest";
import { CodeBlock } from "./CodeBlock";

describe("CodeBlock", () => {
  it("tolerates undefined or non-string code without throwing", () => {
    const html = renderToStaticMarkup(
      createElement(CodeBlock, {
        code: undefined as unknown as string,
        language: "json",
      }),
    );
    expect(html).toContain("aw-code-block");
    expect(html).toContain("aw-code-line");
  });

  it("renders line numbers via data-line-num without polluting text content and separates lines with newlines", () => {
    const html = renderToStaticMarkup(
      createElement(CodeBlock, {
        code: "lineA\nlineB\nlineC\nlineD",
        language: "plain",
        showLineNumbers: true,
      }),
    );

    expect(html).toContain('data-line-num="1"');
    expect(html).toContain('data-line-num="4"');
    // Line-number span must be empty so textContent / copy never gets numeric prefixes
    expect(html).toContain('data-line-num="1"></span>');
    // Newline sits outside .aw-code-line spans so plain textContent preserves line breaks
    expect(html).toContain("</span>\n<span class=\"aw-code-line\" data-line=\"2\"");
  });
});
