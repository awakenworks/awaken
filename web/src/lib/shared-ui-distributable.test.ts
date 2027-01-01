import { existsSync, readFileSync, readdirSync } from "node:fs";
import { SuiteSwitcher } from "@awaken/ui/suite";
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
  it("consumes one immutable @awaken/ui distributable pin", () => {
    // P1 exact GitHub SHA + matching Cargo/lock sources OR a versioned immutable
    // vendor tarball matching the installed package + lockfile -> reproducible closure.
    // P2 branch/floating ref, expanded vendor directory, or foreign host -> reject.
    const manifest = JSON.parse(readFileSync(new URL("../../package.json", import.meta.url), "utf8"));
    const coordinate = manifest.dependencies["@awaken/ui"] as string;
    const installed = JSON.parse(readFileSync(new URL("../../node_modules/@awaken/ui/package.json", import.meta.url), "utf8"));
    const root = new URL("../../../", import.meta.url);
    const lock = readFileSync(new URL("pnpm-lock.yaml", root), "utf8");
    const immutableGitHub = /^git\+(?:https:\/\/github\.com|ssh:\/\/git@ssh\.github\.com:443)\/(?:awakenworks|AwakenWorks)\/awaken-ui\.git#[a-f0-9]{40}$/;
    const immutableVendorArchive = /^file:\.\/vendor\/awaken-ui-(\d+\.\d+\.\d+(?:-[0-9A-Za-z.-]+)?)\.tgz$/;

    if (immutableVendorArchive.test(coordinate)) {
      const version = coordinate.match(immutableVendorArchive)![1];
      expect(installed.version).toBe(version);
      expect(existsSync(new URL(`../../vendor/awaken-ui-${version}.tgz`, import.meta.url))).toBe(true);
      expect(existsSync(new URL("../../vendor/awaken-ui", import.meta.url))).toBe(false);
      expect(lock).toContain(`specifier: ${coordinate}`);
      for (const rejected of [
        "file:./vendor/awaken-ui",
        "file:./vendor/awaken-ui-latest.tgz",
        "https://example.test/awaken-ui.tgz",
      ]) {
        expect(rejected).not.toMatch(immutableVendorArchive);
      }
    } else {
      expect(coordinate).toMatch(immutableGitHub);
      const revision = coordinate.split("#")[1];
      expect(readFileSync(new URL("Cargo.toml", root), "utf8"))
        .toContain(`awaken-ui-artifact = { git = "https://github.com/awakenworks/awaken-ui.git", rev = "${revision}" }`);
      expect(readFileSync(new URL("Cargo.lock", root), "utf8"))
        .toContain(`git+https://github.com/awakenworks/awaken-ui.git?rev=${revision}#${revision}`);
      const owner = coordinate.includes("/AwakenWorks/") ? "AwakenWorks" : "awakenworks";
      if (coordinate.startsWith("git+ssh:")) {
        expect(lock).toContain(`specifier: ${coordinate}`);
        expect(lock).toContain(`resolution: {commit: ${revision}, repo: ssh://git@ssh.github.com:443/${owner}/awaken-ui.git, type: git}`);
      } else expect(lock).toContain(`https://codeload.github.com/${owner}/awaken-ui/tar.gz/${revision}`);
      for (const rejected of [coordinate.replace(/#[a-f0-9]{40}$/, "#main"), coordinate.replace("github.com", "example.test"), coordinate.replace("AwakenWorks", "foreign-owner").replace("awakenworks", "foreign-owner")]) {
        expect(rejected).not.toMatch(immutableGitHub);
      }
      expect(lock).not.toMatch(/file:.*awaken-ui/);
      expect(existsSync(new URL("../../vendor", import.meta.url))).toBe(false);
    }
    // P3 package-manager prompts are not build authorization and must not be
    // committed as configuration, even when they name a removed dependency.
    expect(readFileSync(new URL("pnpm-workspace.yaml", root), "utf8"))
      .not.toContain("set this to true or false");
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
    const suiteBarrel = "./suite/index.js";

    expect(relativeExportTargets(runtimeIndex)).toContain(suiteBarrel);
    expect(relativeExportTargets(typeIndex)).toContain(suiteBarrel);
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
