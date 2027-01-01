import { defineConfig } from "@playwright/test";
import base from "./playwright.config";

// These existing journeys intercept every API request; the embedded journey
// also owns real parent/child browser windows. Their scope is UI projection, not a backend,
// model, authorization or release qualification. Do not start a redundant Rust
// server for these fixtures; the ordinary source-backed browser gate is intact.
const servers = Array.isArray(base.webServer) ? base.webServer : [];
const frontend = servers.at(-1);
const chromium = base.projects?.find((project) => project.name === "chromium");
if (!frontend || !chromium) throw new Error("Authoring UI test requires the canonical frontend and Chromium project");

export default defineConfig({
  ...base,
  testMatch: ["objects-authoring-embed.spec.ts", "authoring-entry.spec.ts", "runtime-workbench.spec.ts", "autofill-and-trace.spec.ts"],
  metadata: { ...base.metadata, evidenceKind: "controlled-ui-projection", sourceBuiltRelease: false },
  webServer: [frontend],
  projects: [
    ...(base.projects ?? []),
    { ...chromium, name: "chromium-authoring-mobile", use: {
      ...chromium.use, viewport: { width: 390, height: 844 }, isMobile: true, hasTouch: true,
    } },
  ],
});
