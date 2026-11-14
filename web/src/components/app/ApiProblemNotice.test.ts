import { createElement } from "react";
import { renderToStaticMarkup } from "react-dom/server";
import { expect, test, vi } from "vitest";
import { ApiClientError } from "../../lib/api/client";
import ApiProblemNotice from "./ApiProblemNotice";
import Gate from "./Gate";

test.each([400, 401, 403, 409, 422, 500, 503])("HTTP %s renders one alert with explicit diagnostics and caller-owned recovery", status => {
  // N1 protocol failure -> ONE localized primary alert, exact code/detail/id.
  // N2 diagnostics -> closed native disclosure, no hidden duplicate notice.
  // N3 supplied recovery -> one unchanged action, zero render-time invocation.
  // N4 server markup -> escaped text, never executable HTML. This proves HTML
  // handling, NOT secret redaction: public-detail redaction is server-owned.
  const retry = vi.fn();
  const error = new ApiClientError(status, "stable_code", "<script>diagnostic</script>", "request-1");
  const html = renderToStaticMarkup(createElement(ApiProblemNotice, {
    error,
    actions: createElement("button", { onClick: retry }, "Explicit retry"),
  }));
  expect(html.match(/role="alert"/g)).toHaveLength(1);
  expect(html.match(/class="ui-inline-notice"/g)).toHaveLength(1);
  expect(html).toContain("<summary>Diagnostic details</summary>");
  expect(html.match(/<details[^>]*>/)?.[0]).toBe("<details>");
  expect(html).toContain("<code>stable_code</code>");
  expect(html).toContain("Correlation ID: request-1");
  expect(html).toContain("&lt;script&gt;diagnostic&lt;/script&gt;");
  expect(html).not.toContain("<script>");
  expect(html.match(/Explicit retry/g)).toHaveLength(1);
  expect(retry).not.toHaveBeenCalled();
  expect(error.message).toBe("<script>diagnostic</script>");
});

test("missing request metadata and recovery produce no invented correlation or retry", () => {
  // N5 ordinary client failure -> inspect guidance + original message; no
  // request ID, login, authorization or recovery action fabricated by the view.
  const html = renderToStaticMarkup(createElement(ApiProblemNotice, { error: new Error("offline diagnostic") }));
  expect(html).toContain("offline diagnostic");
  expect(html).toContain("client_error");
  expect(html).not.toContain("Correlation ID");
  expect(html).not.toContain("<button");
});

test.each([true, false])("containing notification announcement=%s retains context and one diagnostic owner", announce => {
  // N6 inline -> one local alert; containing Toast -> no nested local alert.
  // N7 caller context/tone/style/action -> retained verbatim. No second HTTP
  // mapping or callback is introduced by adapting the existing shared props.
  const retry = vi.fn();
  const html = renderToStaticMarkup(createElement(ApiProblemNotice, {
    error: new ApiClientError(503, "unavailable", "diagnostic"), announce,
    tone: "warning", title: "Context title", style: { margin: 16 },
    children: "Existing recovery guidance", actions: createElement("button", { onClick: retry }, "Retry"),
  }));
  expect(html.includes('role="alert"')).toBe(announce);
  expect(html).toContain('data-tone="warning"');
  expect(html).toContain('margin:16px');
  expect(html).toContain("Context title");
  expect(html).toContain("Existing recovery guidance");
  expect(html.match(/<details>/g)).toHaveLength(1);
  expect(retry).not.toHaveBeenCalled();
});

test.each(["loading", "absent", "error", "live"] as const)("Gate %s retains its original capability transition", status => {
  // G1 loading/absent -> original capability view, not an API failure.
  // G2 error -> the single failure view and no live child; G3 live -> exact
  // data reaches the existing child once. Rendering invokes no refetch/write.
  const children = vi.fn((data: string) => createElement("output", null, data));
  const state = status === "live" ? { status, data: "authoritative payload" }
    : status === "error" ? { status, error: new ApiClientError(503, "unavailable", "diagnostic") }
      : { status };
  const html = renderToStaticMarkup(createElement(Gate<string>, { state, endpoint: "/v1/optional", children }));
  expect(html.includes('role="alert"')).toBe(status === "error");
  expect(html.includes("This optional capability is not available in this deployment.")).toBe(status === "absent");
  expect(children).toHaveBeenCalledTimes(status === "live" ? 1 : 0);
  if (status === "live") expect(html).toContain("<output>authoritative payload</output>");
});
