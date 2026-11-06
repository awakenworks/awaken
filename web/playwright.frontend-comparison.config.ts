import { execFileSync } from "node:child_process";
import { createHash } from "node:crypto";
import { fileURLToPath } from "node:url";
import { readFileSync, readdirSync } from "node:fs";
import { join } from "node:path";
import { defineConfig } from "@playwright/test";
import baseConfig from "./playwright.config";

// Opt-in before/after evidence uses an exact detached main-UI worktree. It never
// changes the ordinary browser gate or product runtime. Both frontends are
// freshly built and share one isolated backend fixture. Test-scoped Agents may
// be changed; no live workspace is used.
// The caller freezes the requested main revision once. A concurrent main move
// must not silently replace the original before/after comparison subject.
const baselineWorktree = process.env.AWAKEN_UIUX_BASELINE_WORKTREE;
const expectedRevision = process.env.AWAKEN_UIUX_BASELINE_REVISION;
if (!baselineWorktree || !expectedRevision || !/^[a-f0-9]{40}$/.test(expectedRevision)) {
  throw new Error("Agents comparison requires AWAKEN_UIUX_BASELINE_WORKTREE and an exact AWAKEN_UIUX_BASELINE_REVISION");
}
const actualRevision = execFileSync("git", ["-C", baselineWorktree, "rev-parse", "HEAD"], {
  encoding: "utf8",
}).trim();
if (actualRevision !== expectedRevision) {
  throw new Error(`frozen Agents frontend revision mismatch: ${actualRevision}`);
}
const baselineChanges = execFileSync("git", ["-C", baselineWorktree, "status", "--porcelain", "--untracked-files=normal"], {
  encoding: "utf8",
}).trim();
if (baselineChanges) throw new Error(`frozen Agents frontend must be clean: ${baselineChanges}`);
// A historical same-source dependency may need its original prepare through
// another Git transport. The existing comparison can admit that already-built
// UI only with an exact restored-source and complete asset receipt; normal
// comparisons still build both frontends. This is controlled evidence, not an
// original release-artifact qualification.
// Receipt decision table: R1 exact revision + restored inputs + complete assets
// -> admit the controlled build; R2 changed revision/input/asset or an empty/
// unsafe manifest -> refuse before server startup. The comparison exercises R1;
// a corrupt-asset receipt is separately verified to fail collection.
const baselineReceiptPath = process.env.AWAKEN_UIUX_BASELINE_BUILD_RECEIPT;
let baselineReceiptSha256: string | undefined;
if (baselineReceiptPath) {
  const bytes = readFileSync(baselineReceiptPath);
  const receipt = JSON.parse(bytes.toString()) as { baseline_revision: string; restored_inputs: Record<string, string>; assets: Record<string, string>; transport_patch_sha256: string; dependency_runtime_manifest_sha256: string };
  if (receipt.baseline_revision !== expectedRevision || !receipt.transport_patch_sha256 || !receipt.dependency_runtime_manifest_sha256) throw new Error("baseline build receipt must identify the frozen revision and same-source transport adaptation");
  const verify = (directory: string, inputs: Record<string, string>) => {
    if (!Object.keys(inputs).length) throw new Error("empty baseline build manifest");
    for (const [path, expected] of Object.entries(inputs)) {
      if (path.startsWith("/") || path.split("/").includes("..")) throw new Error(`unsafe baseline manifest path: ${path}`);
      const actual = createHash("sha256").update(readFileSync(join(directory, path))).digest("hex");
      if (actual !== expected) throw new Error(`baseline build manifest mismatch: ${path}`);
    }
  };
  verify(baselineWorktree, receipt.restored_inputs);
  const dist = join(baselineWorktree, "web/dist");
  verify(dist, receipt.assets);
  const assets = readdirSync(dist, { recursive: true, withFileTypes: true }).filter(entry => entry.isFile()).map(entry => join(entry.parentPath, entry.name).slice(dist.length + 1)).sort();
  if (JSON.stringify(assets) !== JSON.stringify(Object.keys(receipt.assets).sort())) throw new Error("baseline asset inventory differs from its build receipt");
  baselineReceiptSha256 = createHash("sha256").update(bytes).digest("hex");
}
const candidateWorktree = fileURLToPath(new URL("../", import.meta.url));
const candidateRevision = execFileSync("git", ["-C", candidateWorktree, "rev-parse", "HEAD"], {
  encoding: "utf8",
}).trim();
execFileSync("git", ["-C", candidateWorktree, "merge-base", "--is-ancestor", expectedRevision, candidateRevision]);
const sourcePatch = execFileSync("git", ["-C", candidateWorktree, "diff", "--binary", "HEAD", "--", "web", "packages", "package.json", "pnpm-lock.yaml"]);
const candidateDirty = execFileSync("git", ["-C", candidateWorktree, "status", "--porcelain"], {
  encoding: "utf8",
}).trim().length > 0;

const backendPort = Number(process.env.AWAKEN_E2E_BACKEND_PORT ?? "38080");
const baselinePort = 3011;
const baseServers = Array.isArray(baseConfig.webServer)
  ? baseConfig.webServer
  : baseConfig.webServer
    ? [baseConfig.webServer]
    : [];
if (process.env.AWAKEN_UIUX_PREVIEW !== "1" || baseServers.length !== 2) {
  throw new Error("Agents frontend comparison requires the production preview and its two canonical servers");
}

export default defineConfig({
  ...baseConfig,
  // Evidence from a comparison must survive an ordinary gate's output cleanup.
  outputDir: fileURLToPath(new URL("./comparison-results", import.meta.url)),
  reporter: [
    ["./e2e/owned-data-reporter.mjs", { directory: process.env.AWAKEN_E2E_OWNED_DATA_DIR }],
    ["list"], ["json", { outputFile: "comparison-results/results.json" }],
  ],
  // Playwright's existing test-video owner retains the exact before/after UI
  // sequence beside its source-bound receipt; this is comparison evidence,
  // never a substitute for the live-provider marketing recording gate.
  use: { ...baseConfig.use, viewport: { width: 1280, height: 900 }, video: { mode: "on", size: { width: 1280, height: 900 } } },
  metadata: {
    ...baseConfig.metadata,
    frontendBaselineRevision: expectedRevision,
    frontendMainRevision: expectedRevision,
    frontendBaselineBuildReceiptSha256: baselineReceiptSha256,
    frontendBaselineUrl: `http://127.0.0.1:${baselinePort}`,
    frontendCandidateRevision: candidateRevision,
    frontendCandidateDirty: candidateDirty,
    frontendCandidatePatchSha256: createHash("sha256").update(sourcePatch).digest("hex"),
  },
  webServer: [
    baseServers[0]!,
    { ...baseServers[1]!, command: `pnpm -C .. build && ${baseServers[1]!.command}` },
    {
      command: baselineReceiptPath
        ? `node node_modules/vite/bin/vite.js preview --host 127.0.0.1 --port ${baselinePort}`
        : `pnpm build && AWAKEN_HTTP_URL=http://127.0.0.1:${backendPort} pnpm -C web exec vite preview --host 127.0.0.1 --port ${baselinePort}`,
      env: { AWAKEN_HTTP_URL: `http://127.0.0.1:${backendPort}` },
      cwd: baselineReceiptPath ? join(baselineWorktree, "web") : baselineWorktree,
      url: `http://127.0.0.1:${baselinePort}`,
      timeout: 120_000,
      reuseExistingServer: false,
    },
  ],
});
