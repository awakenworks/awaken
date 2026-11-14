import { createElement } from "react";
import { renderToStaticMarkup } from "react-dom/server";
import { MemoryRouter } from "react-router";
import { expect, test } from "vitest";
import { pageIntentForPath } from "../../lib/page-intents";
import { AgentsI18nProvider } from "../../i18n";
import PageIntentHeader, { PageHelp, PageNextStep } from "./PageIntentHeader";

function render(path: string, component: () => ReturnType<typeof createElement> | null) {
  return renderToStaticMarkup(createElement(AgentsI18nProvider, {
    initialLocale: "en",
    children: createElement(MemoryRouter, { initialEntries: [path], children: createElement(component) }),
  }));
}

test.each(["/w/default/overview", "/w/default/sessions"])(
  "%s keeps only its title in the header", path => {
    // H1 admitted route -> one h1 with the catalog title. H2 populated pages
    // carry no standing guidance: no disclosure, description or next step.
    const html = render(path, PageIntentHeader);
    const intent = pageIntentForPath(path)!;
    expect(html.match(/<h1>/g)).toHaveLength(1);
    expect(html).toContain(intent.title);
    expect(html).not.toContain("<details");
    expect(html).not.toContain(intent.description);
    expect(html).not.toContain(intent.outcome);
  },
);

test.each(["/w/default/sessions", "/w/default/deployments", "/w/default/vaults"])(
  "%s empty state carries the page purpose and recommended next step", path => {
    // H3 empty page -> the same catalog description and outcome, rendered by
    // the page's own empty state instead of every page header.
    const intent = pageIntentForPath(path)!;
    const html = render(path, PageNextStep);
    expect(html).toContain(intent.description);
    expect(html).toContain("Recommended next step");
    expect(html).toContain(intent.outcome);
    expect(render("/unknown", PageNextStep)).toBe("");
  },
);

test.each(["/w/default/agents/new", "/w/default/agents/existing", "/w/default/sessions/existing"])("%s delegates its heading while retaining the same help", path => {
  // H4 entity workbench -> no duplicate generic h1. Its shared PageHelp still
  // resolves the original catalog, closed by default; no parallel help copy.
  const render = (component: typeof PageIntentHeader) => renderToStaticMarkup(createElement(AgentsI18nProvider, { initialLocale: "en",
    children: createElement(MemoryRouter, { initialEntries: [path], children: createElement(component) }) }));
  expect(render(PageIntentHeader)).toBe("");
  const html = render(PageHelp);
  expect(html).toContain(pageIntentForPath(path)!.description);
  expect(html).not.toContain("<h1");
  expect(html).not.toMatch(/<details[^>]*\bopen=/);
});

test("unknown routes still render no competing page intent", () => {
  // H3 unmatched route -> no title/help fallback and no parallel route map.
  expect(renderToStaticMarkup(createElement(MemoryRouter, {
    initialEntries: ["/unknown"], children: createElement(PageIntentHeader),
  }))).toBe("");
});
