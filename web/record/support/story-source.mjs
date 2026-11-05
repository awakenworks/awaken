// Static story metadata has one reader. Use the already installed TypeScript
// syntax parser, never eval/import a recording or match a property-name suffix.
import assert from "node:assert/strict";
import ts from "typescript";

/** The one story-shape contract for static review, rehearsal and the camera.
 * Detailed context remains explicit; the visible payoff is concise copy in
 * the story's language, so its meaning is not measured by English length. */
export function validateStory(story) {
  if (!story || typeof story !== "object") throw new Error("flow must export one story contract");
  for (const field of ["job", "stakes", "handoff", "promise", "effect", "loyalty", "satisfaction", "advocacy"]) {
    if (typeof story[field] !== "string" || story[field].trim().length < 20) {
      throw new Error(`story.${field} must explain a concrete customer outcome`);
    }
  }
  if (typeof story.aha !== "string" || !story.aha.trim()) throw new Error("story.aha must explain a concrete customer outcome");
  return story;
}

export function readStorySource(source) {
  let file;
  // One public compiler pipeline supplies both the syntax tree and diagnostics;
  // emitted text stays in memory and is never evaluated or written to disk.
  const result = ts.transpileModule(source, {
    fileName: "recording.mjs",
    reportDiagnostics: true,
    compilerOptions: { target: ts.ScriptTarget.ESNext, module: ts.ModuleKind.ESNext },
    transformers: { before: [() => (root) => { file = root; return root; }] },
  });
  assert.equal((result.diagnostics ?? []).filter((diagnostic) => diagnostic.category === ts.DiagnosticCategory.Error).length, 0, "invalid recording source syntax");
  assert.ok(file, "recording syntax tree is unavailable");
  const declarations = file.statements.flatMap((statement) => {
    if (!ts.isVariableStatement(statement)
      || !statement.modifiers?.some((modifier) => modifier.kind === ts.SyntaxKind.ExportKeyword)
      || !(statement.declarationList.flags & ts.NodeFlags.Const)) return [];
    return statement.declarationList.declarations.filter((declaration) =>
      ts.isIdentifier(declaration.name) && declaration.name.text === "story");
  });
  assert.equal(declarations.length, 1, "recording must export one const story");
  const object = declarations[0].initializer;
  assert.ok(object && ts.isObjectLiteralExpression(object), "story must be a literal object");
  const fields = Object.create(null);
  const seen = new Set();
  for (const property of object.properties) {
    if (!ts.isPropertyAssignment(property)) continue;
    const name = ts.isIdentifier(property.name) || ts.isStringLiteral(property.name) ? property.name.text : undefined;
    if (name === undefined) continue;
    assert.ok(!seen.has(name), `duplicate story.${name}`);
    seen.add(name);
    const value = property.initializer;
    if (ts.isStringLiteral(value) || ts.isNoSubstitutionTemplateLiteral(value)) fields[name] = value.text;
  }
  return Object.freeze(fields);
}
