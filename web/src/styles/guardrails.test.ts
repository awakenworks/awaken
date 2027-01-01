import { readFileSync, readdirSync } from "node:fs";
import { join } from "node:path";
import { fileURLToPath } from "node:url";
import { resolveFamilyPalette } from "@awaken/ui/brand/tokens";
import {
  buildPaletteContrastPairs,
  extractCssCustomProperties,
  runDesignSystemAudit,
  type ContrastPair,
} from "@awaken/ui/testing";
import { describe, expect, it } from "vitest";

const srcRoot = fileURLToPath(new URL("..", import.meta.url));
const stylesDir = fileURLToPath(new URL(".", import.meta.url));
const uiStylesDir = fileURLToPath(new URL("../../node_modules/@awaken/ui/dist/styles", import.meta.url));

const cssFiles = readdirSync(stylesDir)
  .filter((name) => name.endsWith(".css"))
  .map((name) => join(stylesDir, name));

function collectProductTokens(): Set<string> {
  const tokens = new Set<string>();
  for (const file of cssFiles) {
    for (const token of extractCssCustomProperties(readFileSync(file, "utf8"))) {
      tokens.add(token);
    }
  }
  return tokens;
}

function buildAgentsContrastPairs(): ContrastPair[] {
  const light = resolveFamilyPalette("agents", "light");
  const dark = resolveFamilyPalette("agents", "dark");
  return [
    ...buildPaletteContrastPairs(light, "agents light", 4.5),
    { name: "agents light: text on canvas", fg: light.text, bg: light.canvas, minRatio: 4.5 },
    { name: "agents light: muted on canvas", fg: light.muted, bg: light.canvas, minRatio: 4.5 },
    { name: "agents light: danger on surface", fg: light.danger, bg: light.surface, minRatio: 4.5 },
    { name: "agents light: warning on surface", fg: light.warning, bg: light.surface, minRatio: 4.5 },
    { name: "agents light: success on surface", fg: light.success, bg: light.surface, minRatio: 4.5 },
    ...buildPaletteContrastPairs(dark, "agents dark", 4.5),
    { name: "agents dark: text on canvas", fg: dark.text, bg: dark.canvas, minRatio: 4.5 },
    { name: "agents dark: muted on canvas", fg: dark.muted, bg: dark.canvas, minRatio: 4.5 },
    { name: "agents dark: danger on surface", fg: dark.danger, bg: dark.surface, minRatio: 4.5 },
    { name: "agents dark: warning on surface", fg: dark.warning, bg: dark.surface, minRatio: 4.5 },
    { name: "agents dark: success on surface", fg: dark.success, bg: dark.surface, minRatio: 4.5 },
  ];
}

describe("@awaken/ui/testing design-system guardrails", () => {
  it("passes full v0.41 design-system audit with zero token, raw-color, z-index, reduced-motion, contrast, or root-import violations", () => {
    const report = runDesignSystemAudit({
      srcDir: srcRoot,
      stylesDir,
      contrastPairs: buildAgentsContrastPairs(),
      tokenUsage: {
        dirs: [srcRoot],
        baseDir: srcRoot,
        excludePatterns: [/\.test\.tsx?$/],
        includeAllUiTokens: true,
        extraTokens: collectProductTokens(),
        disallowRawHexInExtensions: [".css", ".ts", ".tsx"],
        disallowRawColorFunctions: true,
        disallowRawZIndex: true,
        disallowGlobalTokenMutation: true,
      },
    });
    expect(report.rootImportFiles).toEqual([]);
    expect(report.unusedStyleImports).toEqual([]);
    expect(report.reducedMotionIssues).toEqual([]);
    expect(report.tokenIssues).toEqual([]);
    expect(report.contrastIssues).toEqual([]);
    expect(report.ok).toBe(true);
  });

  it("uses unified layered @awaken/ui/styles/* entrypoints without monolithic styles.css or shadowing themes/awaken.css", () => {
    const awakenThemeTokens = extractCssCustomProperties(readFileSync(join(uiStylesDir, "themes/awaken.css"), "utf8"));
    const familyTokens = new Set([
      ...extractCssCustomProperties(readFileSync(join(uiStylesDir, "contract.css"), "utf8")),
      ...extractCssCustomProperties(readFileSync(join(uiStylesDir, "family.css"), "utf8")),
    ]);
    const mainSource = readFileSync(join(srcRoot, "main.tsx"), "utf8");
    const missing = [...awakenThemeTokens].filter((token) => !familyTokens.has(token));
    expect(missing).toEqual([]);
    // Unified @awaken/ui/styles/* layered preset replaces monolithic styles.css and legacy brand/family.css.
    expect(mainSource).toContain('"@awaken/ui/styles/preset-console.css"');
    expect(mainSource).toContain('"@awaken/ui/styles/ai.css"');
    expect(mainSource).toContain('"@awaken/ui/styles/family.css"');
    expect(mainSource).not.toMatch(/@awaken\/ui\/styles\.css/);
    expect(mainSource).not.toMatch(/@awaken\/ui\/brand\/family\.css/);
    expect(mainSource).not.toMatch(/@awaken\/ui\/styles\/themes\/awaken\.css/);
  });
});
