#!/usr/bin/env node
// Console lint: (1) single-egress fetch — only lib/api/client.ts may call
// fetch/EventSource-with-headers; (2) surface files stay under the size cap.

import assert from "node:assert/strict";
import { readFileSync, readdirSync, statSync } from "node:fs";
import { join, relative, sep } from "node:path";
import { fileURLToPath } from "node:url";
import ts from "typescript";

const ROOT = fileURLToPath(new URL("../src", import.meta.url));
const FETCH_ALLOWED = new Set(["lib/api/client.ts"]);
const SESSION_CREATE_ALLOWED = new Set(["lib/api/client.ts"]);
// Secret entry must go through the write-only SecretField seam (ADR-0038 invariant:
// a stored secret is never read back into the UI). @awaken/ui owns the only
// raw password control; the product adapter supplies copy only.
const MAX_LINES = 600;
// The opening `// @formal ...` lines of a source are the formal ledger's
// file-head anchors (scripts/ci/formal_anchors.py): metadata that moved out of
// formal/*.json into the file it classifies, not surface code. They do not
// count toward the size cap; an anchor line anywhere else does.
function surfaceLines(text) {
  const lines = text.split("\n");
  let head = 0;
  while (head < lines.length && lines[head].startsWith("// @formal ")) head += 1;
  return lines.length - head;
}
for (const [fixture, expected] of [
  ["a\nb", 2],
  ["// @formal surface requirement=x.y\n// @formal reason: r\na\nb", 2],
  ["a\n// @formal reason: r\nb", 3],
]) assert.equal(surfaceLines(fixture), expected);

function callsFetch(text, filename = "surface.tsx") {
  const source = ts.createSourceFile(filename, text, ts.ScriptTarget.Latest, true, filename.endsWith(".tsx") ? ts.ScriptKind.TSX : ts.ScriptKind.TS);
  const visit = node => ts.isCallExpression(node) && (
    ts.isIdentifier(node.expression) && node.expression.text === "fetch"
    || ts.isPropertyAccessExpression(node.expression) && node.expression.name.text === "fetch"
    || ts.isElementAccessExpression(node.expression) && ts.isStringLiteral(node.expression.argumentExpression) && node.expression.argumentExpression.text === "fetch"
  ) || ts.forEachChild(node, visit);
  return Boolean(visit(source));
}
// DT-EGRESS: actual direct/member/indexed calls and executed template
// interpolations -> reject. Comments and exported code-example strings ->
// no runtime egress. This keeps the same sole API owner without exempt files.
for (const [source, expected, filename] of [
  ["fetch('/v1')", true], ["globalThis.fetch('/v1')", true], ["window['fetch']('/v1')", true],
  ["`example ${fetch('/v1')}`", true], ["const guide = `fetch('/v1')`;", false],
  ["// fetch('/v1')\nconst description = 'fetch()';", false], ["applicationFetch('/v1')", false],
  // A TS generic arrow must not be parsed as JSX and hide its real egress.
  ["const send = <T>(url: string) => fetch(url)", true, "surface.ts"],
]) assert.equal(callsFetch(source, filename), expected);

function isJsonStringifyCall(node) {
  return ts.isCallExpression(node)
    && ts.isPropertyAccessExpression(node.expression)
    && ts.isIdentifier(node.expression.expression)
    && node.expression.expression.text === "JSON"
    && node.expression.name.text === "stringify";
}

// TypeScript's lib.es5.d.ts declares JSON.stringify(any): string even though
// runtime calls on undefined/symbol/function return undefined. Reject direct
// JSON.stringify passed into <CodeBlock code={...}> or chained directly into
// string prototype methods (.split / .replace / .replaceAll / .trim / .slice).
function hasUnsafeJsonStringifyUse(text, filename = "surface.tsx") {
  const source = ts.createSourceFile(
    filename,
    text,
    ts.ScriptTarget.Latest,
    true,
    filename.endsWith(".tsx") ? ts.ScriptKind.TSX : ts.ScriptKind.TS,
  );
  const DANGEROUS_STRING_METHODS = new Set(["split", "replace", "replaceAll", "trim", "slice"]);
  const containsRawStringify = node => isJsonStringifyCall(node) || Boolean(ts.forEachChild(node, containsRawStringify));
  const visit = node => {
    if (
      ts.isJsxAttribute(node)
      && node.name.getText(source) === "code"
      && node.initializer
      && ts.isJsxExpression(node.initializer)
      && node.initializer.expression
      && containsRawStringify(node.initializer.expression)
    ) {
      return true;
    }
    if (
      ts.isCallExpression(node)
      && ts.isPropertyAccessExpression(node.expression)
      && DANGEROUS_STRING_METHODS.has(node.expression.name.text)
      && isJsonStringifyCall(node.expression.expression)
    ) {
      return true;
    }
    return Boolean(ts.forEachChild(node, visit));
  };
  return visit(source);
}
for (const [source, expected] of [
  ["<CodeBlock code={JSON.stringify(x, null, 2)} />", true],
  ["const s = JSON.stringify(x).replaceAll(\"'\", \"\\\\'\");", true],
  ["const s = JSON.stringify(x).split('\\n');", true],
  ["<CodeBlock code={safeJsonStringify(x, 2)} />", false],
  ["const s = safeJsonStringify(x).replaceAll(\"'\", \"\\\\'\");", false],
  ["const s = (JSON.stringify(x) ?? '').split('\\n');", false],
]) assert.equal(hasUnsafeJsonStringifyUse(source), expected);

let failed = false;

function walk(dir) {
  for (const name of readdirSync(dir)) {
    const path = join(dir, name);
    if (statSync(path).isDirectory()) {
      walk(path);
      continue;
    }
    if (!/\.(ts|tsx)$/.test(name)) continue;
    const rel = relative(ROOT, path).split(sep).join("/");
    const text = readFileSync(path, "utf8");
    if (!FETCH_ALLOWED.has(rel) && callsFetch(text, rel)) {
      console.error(`no-raw-fetch: ${rel} calls fetch() — go through lib/api/client.ts`);
      failed = true;
    }
    if (
      !SESSION_CREATE_ALLOWED.has(rel)
      && /\bapi\.post(?:<[^>]*>)?\s*\(\s*ws\(\s*["']\/v1\/sessions["']\s*\)/.test(text)
    ) {
      console.error(`single-session-create: ${rel} bypasses createManagedSession()`);
      failed = true;
    }
    if (/respond-async/i.test(text)) {
      console.error(`no-session-preparation-track: ${rel} opts into a parallel async create protocol`);
      failed = true;
    }
    if (/type=["']password["']/.test(text)) {
      console.error(`no-raw-secret-input: ${rel} hosts a raw password input — use <SecretField>`);
      failed = true;
    }
    if (legacyNotice.test(text)) {
      console.error(`shared-notice-owner: ${rel} must use InlineNotice`);
      failed = true;
    }
    if (!rel.endsWith(".test.ts") && !rel.endsWith(".test.tsx") && hasUnsafeJsonStringifyUse(text, rel)) {
      console.error(`safe-json-stringify: ${rel} passes raw JSON.stringify() to CodeBlock or a string method — use safeJsonStringify() or formatDebugPayload()`);
      failed = true;
    }
    const lines = surfaceLines(text);
    if (lines > MAX_LINES) {
      console.error(`file-size: ${rel} is ${lines} lines (> ${MAX_LINES}) — split the surface`);
      failed = true;
    }
  }
}

// Cause/effect table: L1 static/conditional legacy class or CSS recipe -> reject;
// L2 shared notice or contextual issue-banner spacing -> accept. The product
// owns placement and copy; it must not restore the deleted generic recipe.
const legacyNotice = /(?:className\s*=\s*(?:["']|\{)[^>\n]*?(?<![\w-])banner(?:[ "'`}]|$)|\.banner(?:[\s.{:]|$))/;
for (const [fixture, rejected] of [
  ['<div className="banner info">', true],
  ['<div className={warn ? "banner warn" : "banner info"}>', true],
  ['.banner.warn { color: red; }', true],
  ['<InlineNotice tone="warning" />', false],
  ['.issue-banner { margin-top: 10px; }', false],
  ['<InlineNotice className="issue-banner" tone="warning">', false],
]) assert.equal(legacyNotice.test(fixture), rejected);
for (const name of readdirSync(join(ROOT, "styles"))) {
  if (name.endsWith(".css") && legacyNotice.test(readFileSync(join(ROOT, "styles", name), "utf8"))) {
    console.error(`shared-notice-owner: styles/${name} restores a local banner recipe`);
    failed = true;
  }
}
walk(ROOT);
if (failed) process.exit(1);
console.log("OK - console lint passed.");
