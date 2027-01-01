#!/usr/bin/env node
// Compile-time AST guard: refuse React render-body `<ref>.current = ...`
// assignments inside components and custom hooks.
//
// In React 18/19 concurrent rendering (including React Router v7
// `startTransition` navigations), an uncommitted render can mutate a ref
// before commit and poison event handlers reading that ref from the still-
// committed DOM. Sync refs inside `useLayoutEffect` / `useEffect` instead.

import fs from "node:fs";
import path from "node:path";
import { createRequire } from "node:module";
import { fileURLToPath } from "node:url";

const here = path.dirname(fileURLToPath(import.meta.url));
const repoRoot = path.resolve(here, "../..");
const require = createRequire(import.meta.url);
const ts = require(path.join(repoRoot, "node_modules/typescript"));

const ROOTS = [
  path.join(repoRoot, "web/src"),
  path.join(repoRoot, "packages/ai-sdk-react/src"),
];

function walk(dir, out = []) {
  if (!fs.existsSync(dir)) return out;
  for (const entry of fs.readdirSync(dir, { withFileTypes: true })) {
    const full = path.join(dir, entry.name);
    if (entry.isDirectory()) walk(full, out);
    else if (/\.(ts|tsx)$/.test(entry.name) && !/\.test\.(ts|tsx)$/.test(entry.name)) {
      out.push(full);
    }
  }
  return out;
}

const violations = [];

for (const root of ROOTS) {
  for (const file of walk(root)) {
    const src = fs.readFileSync(file, "utf8");
    if (!src.includes(".current")) continue;
    const sf = ts.createSourceFile(file, src, ts.ScriptTarget.Latest, true);
    const rel = path.relative(repoRoot, file);

    function visit(node, inComponentOrHook, nestedFnDepth) {
      let nextIn = inComponentOrHook;
      let nextDepth = nestedFnDepth;
      const isFn =
        ts.isFunctionDeclaration(node) ||
        ts.isFunctionExpression(node) ||
        ts.isArrowFunction(node);
      if (isFn) {
        let name = node.name?.text;
        if (
          !name &&
          ts.isVariableDeclaration(node.parent) &&
          ts.isIdentifier(node.parent.name)
        ) {
          name = node.parent.name.text;
        }
        if (
          !inComponentOrHook &&
          name &&
          (/^use[A-Z]/.test(name) || /^[A-Z]/.test(name))
        ) {
          nextIn = true;
          nextDepth = 0;
        } else if (inComponentOrHook) {
          nextDepth = nestedFnDepth + 1;
        }
      }

      if (
        nextIn &&
        nextDepth === 0 &&
        ts.isBinaryExpression(node) &&
        node.operatorToken.kind === ts.SyntaxKind.EqualsToken &&
        ts.isPropertyAccessExpression(node.left) &&
        node.left.name.text === "current"
      ) {
        const { line } = sf.getLineAndCharacterOfPosition(node.getStart());
        const snippet = node.getText(sf).split("\n")[0].trim();
        violations.push(`${rel}:${line + 1}: ${snippet}`);
      }

      ts.forEachChild(node, (child) => visit(child, nextIn, nextDepth));
    }

    visit(sf, false, 0);
  }
}

if (violations.length > 0) {
  console.error(
    "ERROR: React render-body ref.current mutations are forbidden (use useLayoutEffect/useEffect to stay concurrent-render safe):",
  );
  for (const v of violations) {
    console.error(`  ${v}`);
  }
  process.exit(1);
}

console.log(
  `OK - React render-body ref guard passed (${ROOTS.map((r) => path.relative(repoRoot, r)).join(", ")})`,
);
