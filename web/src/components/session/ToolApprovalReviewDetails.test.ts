import { createElement } from "react";
import { renderToStaticMarkup } from "react-dom/server";
import { describe, expect, it } from "vitest";
import { AgentsI18nProvider, useAgentsI18n } from "../../i18n";
import type { ToolApprovalReview } from "../../lib/session-execution-evidence";
import ToolApprovalReviewDetails from "./ToolApprovalReviewDetails";

const render = (review: ToolApprovalReview | null, locale: "en" | "ar" = "en") => renderToStaticMarkup(createElement(AgentsI18nProvider, {
  initialLocale:locale,children:createElement(ToolApprovalReviewDetails,{review}),
}));

describe("committed public tool review", () => {
  it("names Agent-reported input honestly and preserves empty and exact numeric text", () => {
    // R1 this variant is protocol-reported public input, not a schema mask;
    // R2 empty complete values stay visible; R3 >2^53 remains exact text;
    // R4 user/Agent HTML remains escaped, with no file/resource inference.
    for (const reported_input_json of ["{}", "[]", '\"\"', '{"amount":9007199254740993,"password":"already-public","path":"<script>"}']) { // awaken-allow(secret): test-only privacy sentinel, not a credential
      const html = render({kind:"operation",title:"Agent description",reported_input_json,operation_kind:"other",content:[],locations:[],allow:null,deny:null});
      expect(html).toContain("Agent-reported input");
      expect(html).not.toContain("schema validated");
      if (reported_input_json.includes("9007199254740993")) {
        expect(html).toContain("9007199254740993"); expect(html).toContain("already-public");
        expect(html).toContain("&lt;script&gt;"); expect(html).not.toContain("[redacted]");
      }
    }
  });
  it("preserves the producer mask and treats paths, terminals and Agent text as inert display", async () => {
    // V1 actual-schema public JSON -> exact mask, no browser redactor; V2 ACP
    // public text/diff/path/reference -> escaped, complete, inert display with
    // no automatic fetch/link; V3 always option -> remembered-scope warning;
    // V4 Arabic renders the same LTR command/path and neutral source label.
    expect(render({kind:"arguments",arguments_json:'{"token":"[redacted]","target":"/exact","amount":9007199254740993}'})).toContain("[redacted]");
    const review: ToolApprovalReview = {kind:"operation",title:"<script>Agent-authored</script>",operation_kind:"execute",
      content:[{kind:"text",text:"echo https://example.test/command"},{kind:"diff",path:"/workspace/file",old_text:null,new_text:"review this exact content"},{kind:"terminal_ref",terminal_id:"terminal-original"}],
      locations:[{path:"/workspace/file",line:4}],allow:{option_id:"always",name:"Allow in this project",scope:"always"},deny:{option_id:"deny",name:"Reject once",scope:"once"}};
    let setLocale!: ReturnType<typeof useAgentsI18n>["setLocale"];
    function CatalogAdmission() { setLocale = useAgentsI18n().setLocale; return null; }
    renderToStaticMarkup(createElement(AgentsI18nProvider,{initialLocale:"en",children:createElement(CatalogAdmission)}));
    for (const locale of ["en","ar"] as const) {
      expect(await setLocale(locale)).toBe(true);
      const html = render(review,locale);
      expect(html).toContain("&lt;script&gt;Agent-authored&lt;/script&gt;");
      expect(html).toContain("/workspace/file:4");expect(html).toContain("review this exact content");
      expect(html).toContain('dir="ltr"');expect(html).not.toContain("href=");
      expect(html).toContain(locale==="en" ? "may remember" : "قد يتذكر");
    }
    await setLocale("en");
    expect(render({kind:"arguments",arguments_json:'{"amount":9007199254740993}'})).toContain("9007199254740993");
    expect(render(null)).toContain("details are unavailable");
  });
});
