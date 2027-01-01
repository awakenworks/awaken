import { createElement } from "react";
import { renderToStaticMarkup } from "react-dom/server";
import { expect, test, vi } from "vitest";
import { AgentsI18nProvider, useAgentsI18n, type AgentsLocale } from "../../i18n";
import { ApiClientError } from "../../lib/api/client";
import ApiProblemNotice from "./ApiProblemNotice";
import Gate from "./Gate";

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

test.each([400, 401, 403, 409, 422, 500, 503])("HTTP %s delegates to ProblemNotice with one alert, diagnostics, and caller-owned recovery", status => {
  // N1 protocol failure -> ONE localized primary alert backed by @awaken/ui ProblemNotice.
  // N2 diagnostics -> closed native disclosure, exact code/detail/correlation ID + copy button.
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
  expect(html.match(/class="ui-problem-notice api-problem-notice__surface"/g)).toHaveLength(1);
  expect(html).toContain('data-severity="danger"');
  expect(html).toContain("<summary>Diagnostic details</summary>");
  expect(html.match(/<details[^>]*>/)?.[0]).toBe('<details class="ui-problem-notice__diagnostic">');
  expect(html).toContain('<code dir="ltr">stable_code</code>');
  expect(html).toContain("Correlation ID: request-1");
  expect(html).toContain("Copy");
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

test.each([
  ["danger", true, "alert", "danger"],
  ["danger", false, null, "danger"],
  ["warning", true, "status", "warning"],
  ["warning", false, null, "warning"],
  ["info", true, "status", "info"],
  ["neutral", true, "status", "info"],
] as const)("tone=%s announce=%s maps to ProblemNotice severity and live role without duplicating alerts", (tone, announce, expectedOuterRole, expectedSeverity) => {
  const retry = vi.fn();
  const html = renderToStaticMarkup(createElement(ApiProblemNotice, {
    error: new ApiClientError(503, "unavailable", "diagnostic"),
    announce,
    tone,
    title: "Context title",
    style: { margin: 16 },
    children: "Existing recovery guidance",
    actions: createElement("button", { onClick: retry }, "Retry"),
  }));
  expect(html.includes('role="alert"')).toBe(expectedOuterRole === "alert");
  expect(html).toContain('aria-live="off"');
  const outerTag = html.match(/^<div[^>]*>/)?.[0] ?? "";
  if (expectedOuterRole) {
    expect(outerTag).toContain(`role="${expectedOuterRole}"`);
  } else {
    expect(outerTag).not.toContain("role=");
  }
  expect(html).toContain(`data-tone="${tone}"`);
  expect(html).toContain(`data-severity="${expectedSeverity}"`);
  expect(html).toContain("margin:16px");
  expect(html).toContain("Context title");
  expect(html).toContain("Existing recovery guidance");
  expect(html.match(/<details\b/g)).toHaveLength(1);
  expect(retry).not.toHaveBeenCalled();
});

test.each([
  ["en", "Correlation ID: corr-99", "Copy", "Diagnostic details"],
  ["zh", "关联 ID:corr-99", "复制", "诊断详情"],
  ["ja", "相関 ID : corr-99", "コピー", "診断情報"],
  ["ar", "معرّف الارتباط: corr-99", "نسخ", "تفاصيل التشخيص"],
] as const)("renders localized correlation CopyButton and collapsed diagnostics for %s", async (locale, correlationText, copyLabel, diagnosticLabel) => {
  const html = await withLocale(locale, () => renderToStaticMarkup(createElement(AgentsI18nProvider, {
    initialLocale: locale,
    children: createElement(ApiProblemNotice, {
      error: new ApiClientError(503, "upstream_unavailable", "backend timeout", "corr-99"),
      intent: "read",
    }),
  })));
  expect(html).toContain(correlationText);
  expect(html).toContain(`class="ui-button ui-copy"`);
  expect(html).toContain(`aria-label="${copyLabel}"`);
  expect(html).toContain(`<summary>${diagnosticLabel}</summary>`);
  expect(html).toContain('<details class="ui-problem-notice__diagnostic">');
  expect(html).not.toContain('open=""');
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
