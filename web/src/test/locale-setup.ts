import { beforeAll } from "vitest";
import { createElement } from "react";
import { renderToStaticMarkup } from "react-dom/server";
import { AgentsI18nProvider, useAgentsI18n } from "../i18n";

// Pure presentation helpers are tested after the same catalog admission that
// precedes a browser language change. Use the public provider API to load real
// product modules, never a test-only translator or duplicate catalog. Restore
// English before tests so initialization cannot choose a test's presentation.
beforeAll(async () => {
  let setLocale!: ReturnType<typeof useAgentsI18n>["setLocale"];
  function CatalogAdmission() { setLocale = useAgentsI18n().setLocale; return null; }
  renderToStaticMarkup(createElement(AgentsI18nProvider, {
    initialLocale: "en", children: createElement(CatalogAdmission),
  }));
  for (const locale of ["zh", "ja", "ar", "en"] as const) {
    if (!await setLocale(locale)) throw new Error(`Cannot admit test catalog: ${locale}`);
  }
});
