import { existsSync, readFileSync, readdirSync } from "node:fs";
import { SuiteSwitcher } from "@awaken/ui";
import { describe, expect, it } from "vitest";

const runtimeIndexUrl = new URL("../../node_modules/@awaken/ui/dist/index.js", import.meta.url);
const typeIndexUrl = new URL("../../node_modules/@awaken/ui/dist/index.d.ts", import.meta.url);
const relativeExport = /^\s*export(?:\s+type)?\s+(?:\*|\{[^}]*\})\s+from\s+["'](\.[^"']+\.js)["'];?/gm;

function filesBelow(url: URL): URL[] {
  return readdirSync(url, { withFileTypes: true }).flatMap((entry) => {
    const child = new URL(`${entry.name}${entry.isDirectory() ? "/" : ""}`, url);
    return entry.isDirectory() ? filesBelow(child) : [child];
  });
}

function relativeExportTargets(source: string): string[] {
  return [...source.matchAll(relativeExport)].map((match) => match[1]);
}

function missingRelativeExports(source: string, indexUrl: URL, types: boolean): string[] {
  return relativeExportTargets(source).filter((target) => {
    const resolved = types ? target.replace(/\.js$/, ".d.ts") : target;
    return !existsSync(new URL(resolved, indexUrl));
  });
}

describe("pinned @awaken/ui distributable closure", () => {
  it("consumes one immutable GitHub revision for the frontend and artifact reader", () => {
    // P1 exact GitHub SHA + matching Cargo/lock sources -> reproducible pair.
    // P2 file/vendor, branch, or different reader SHA -> reject source drift.
    // The package manifest owns the pin; this test does not maintain another SHA.
    const manifest = JSON.parse(readFileSync(new URL("../../package.json", import.meta.url), "utf8"));
    const coordinate = manifest.dependencies["@awaken/ui"] as string;
    // GitHub's organization coordinate is case-insensitive. Keep the owner,
    // repository, the two explicit GitHub transports and full SHA closed.
    // SSH443 preserves normal Git prepare for unpublished source qualification;
    // it must still match the exact frontend/artifact-reader source pair.
    const immutableGitHub = /^git\+(?:https:\/\/github\.com|ssh:\/\/git@ssh\.github\.com:443)\/(?:awakenworks|AwakenWorks)\/awaken-ui\.git#[a-f0-9]{40}$/;
    expect(coordinate).toMatch(immutableGitHub);
    const revision = coordinate.split("#")[1];
    const root = new URL("../../../", import.meta.url);
    expect(readFileSync(new URL("Cargo.toml", root), "utf8"))
      .toContain(`awaken-ui-artifact = { git = "https://github.com/awakenworks/awaken-ui.git", rev = "${revision}" }`);
    expect(readFileSync(new URL("Cargo.lock", root), "utf8"))
      .toContain(`git+https://github.com/awakenworks/awaken-ui.git?rev=${revision}#${revision}`);
    const lock = readFileSync(new URL("pnpm-lock.yaml", root), "utf8");
    const owner = coordinate.includes("/AwakenWorks/") ? "AwakenWorks" : "awakenworks";
    if (coordinate.startsWith("git+ssh:")) {
      expect(lock).toContain(`specifier: ${coordinate}`);
      expect(lock).toContain(`resolution: {commit: ${revision}, repo: ssh://git@ssh.github.com:443/${owner}/awaken-ui.git, type: git}`);
    } else expect(lock).toContain(`https://codeload.github.com/${owner}/awaken-ui/tar.gz/${revision}`);
    for (const rejected of [coordinate.replace(/#[a-f0-9]{40}$/, "#main"), coordinate.replace("github.com", "example.test"), coordinate.replace("AwakenWorks", "foreign-owner").replace("awakenworks", "foreign-owner")]) {
      expect(rejected).not.toMatch(immutableGitHub);
    }
    expect(lock).not.toMatch(/file:.*awaken-ui/);
    // P3 package-manager prompts are not build authorization and must not be
    // committed as configuration, even when they name a removed dependency.
    expect(readFileSync(new URL("pnpm-workspace.yaml", root), "utf8"))
      .not.toContain("set this to true or false");
    expect(existsSync(new URL("../../vendor", import.meta.url))).toBe(false);
  });

  /**
   * Cause/effect table: C1 the runtime or type index exports a relative module;
   * C2 the corresponding `.js` or `.d.ts` target is present; C3 the installed
   * consumer resolves that same package. E1=C1+C2+C3 closes both source and
   * installed projections; E2=C1+missing target reports that exact export.
   *
   * | Rule | index | target | effect |
   * | V1 | runtime | present + installed | E1 |
   * | V2 | types | present + installed | E1 |
   * | V3 | runtime | missing | E2 |
   * | V4 | types | missing | E2 |
   *
   * The index owns the public export inventory; this test only verifies its
   * filesystem closure and does not create a second component catalogue.
   */
  it("resolves every relative runtime and type export", () => {
    const runtimeIndex = readFileSync(runtimeIndexUrl, "utf8");
    const typeIndex = readFileSync(typeIndexUrl, "utf8");
    const suiteSwitcher = "./navigation/suite-switcher.js";

    expect(relativeExportTargets(runtimeIndex)).toContain(suiteSwitcher);
    expect(relativeExportTargets(typeIndex)).toContain(suiteSwitcher);
    expect(SuiteSwitcher).toBeTypeOf("function");
    expect(missingRelativeExports(runtimeIndex, runtimeIndexUrl, false)).toEqual([]); // V1
    expect(missingRelativeExports(typeIndex, typeIndexUrl, true)).toEqual([]); // V2

    const missing = 'export { Missing } from "./navigation/not-present.js";';
    expect(missingRelativeExports(missing, runtimeIndexUrl, false)).toEqual([
      "./navigation/not-present.js",
    ]); // V3
    expect(missingRelativeExports(missing, typeIndexUrl, true)).toEqual([
      "./navigation/not-present.js",
    ]); // V4
  });

  it("does not publish dangling source-map references", () => {
    const dist = new URL("../../node_modules/@awaken/ui/dist/", import.meta.url);
    const dangling = filesBelow(dist)
      .filter((url) => /\.(?:js|d\.ts)$/.test(url.pathname))
      // R1 no map -> standalone module; R2 published map -> resolves locally;
      // R3 reference without map -> reject incomplete package extraction.
      .filter((url) => [...readFileSync(url, "utf8").matchAll(/sourceMappingURL=(\S+)/g)]
        .some((match) => !existsSync(new URL(match[1], url))));
    expect(dangling.map((url) => url.pathname)).toEqual([]);
  });
});
