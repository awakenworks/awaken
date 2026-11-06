import { execFileSync } from "node:child_process";
import { statSync } from "node:fs";
import { fileURLToPath } from "node:url";
import { defineConfig } from "@playwright/test";
import base from "./playwright.config";

// Opt-in visual diagnosis reuses the accepted MCP browser Journey and its
// Playwright video artifact. A prebuilt local binary is explicitly NOT a
// source-built release or promotional-film qualification.
const repository = fileURLToPath(new URL("../", import.meta.url));
const binary = process.env.AWAKEN_E2E_AWAKEN_BIN;
if (process.env.AWAKEN_UIUX_LIVE !== "1" || !process.env.DEEPSEEK_API_KEY) {
  throw new Error("MCP visual review requires an explicitly selected real DeepSeek Provider");
}
if (!binary || !statSync(binary, { throwIfNoEntry: false })?.isFile()) {
  throw new Error("MCP visual review requires an explicit local prebuilt Awaken binary");
}
const sourceRevision = execFileSync("git", ["-C", repository, "rev-parse", "HEAD"], { encoding: "utf8" }).trim();
const sourceDirty = Boolean(execFileSync("git", ["-C", repository, "status", "--porcelain", "--untracked-files=normal"], { encoding: "utf8" }).trim());
const binarySha256 = execFileSync("sha256sum", [binary], { encoding: "utf8" }).slice(0, 64);
const chromium = base.projects?.find((project) => project.name === "chromium");
if (!chromium) throw new Error("MCP visual review requires the canonical Chromium browser project");

export default defineConfig({
  ...base,
  testMatch: "mcp-config.spec.ts",
  grep: /controlled-source labels retain the same account-bound MCP result/u,
  outputDir: fileURLToPath(new URL("./comparison-results/mcp-review/artifacts/", import.meta.url)),
  reporter: [["line"], ["json", { outputFile: "comparison-results/mcp-review/results.json" }]],
  metadata: { ...base.metadata, sourceRevision, sourceDirty, binarySha256, sourceBuiltRelease: false,
    evidenceKind: "diagnostic-real-model-controlled-source" },
  projects: [
    { ...chromium, name: "chromium-mcp-review", use: {
      ...chromium.use, viewport: { width: 1440, height: 900 },
      video: { mode: "on", size: { width: 1440, height: 900 } }, trace: "off",
    } },
    { ...chromium, name: "chromium-mcp-review-mobile", use: {
      ...chromium.use, viewport: { width: 390, height: 844 }, isMobile: true, hasTouch: true,
      deviceScaleFactor: 1,
      video: { mode: "on", size: { width: 390, height: 844 } }, trace: "off",
    } },
  ],
});
