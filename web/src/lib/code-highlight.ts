// @formal surface requirement=product.admin_console.console_workflows
// @formal reason: Pure client-side syntax tokenizer for read-only integration code blocks.

export type CodeLanguage =
  | "ts"
  | "tsx"
  | "js"
  | "bash"
  | "dotenv"
  | "json"
  | "rust"
  | "markdown"
  | "plain";

export type CodeTokenKind =
  | "plain"
  | "comment"
  | "string"
  | "keyword"
  | "number"
  | "property"
  | "function"
  | "variable"
  | "punctuation";

export interface CodeToken {
  readonly kind: CodeTokenKind;
  readonly text: string;
}

const JS_KEYWORDS = new Set([
  "as", "async", "await", "break", "case", "catch", "class", "const", "continue",
  "default", "delete", "do", "else", "export", "extends", "false", "finally",
  "for", "from", "function", "if", "import", "in", "instanceof", "interface",
  "let", "new", "null", "of", "readonly", "return", "static", "super", "switch",
  "this", "throw", "true", "try", "type", "typeof", "undefined", "var", "void",
  "while", "yield",
]);

const RUST_KEYWORDS = new Set([
  "as", "async", "await", "break", "const", "continue", "crate", "dyn", "else",
  "enum", "extern", "false", "fn", "for", "if", "impl", "in", "let", "loop",
  "match", "mod", "move", "mut", "pub", "ref", "return", "self", "Self", "static",
  "struct", "super", "trait", "true", "type", "unsafe", "use", "where", "while",
]);

const BASH_KEYWORDS = new Set([
  "cd", "curl", "echo", "export", "if", "then", "fi", "for", "do", "done",
  "mkdir", "node", "npm", "npx", "pnpm", "cargo", "python3", "set", "cat",
]);

function pushToken(tokens: CodeToken[], kind: CodeTokenKind, text: string) {
  if (!text) return;
  const last = tokens[tokens.length - 1];
  if (last && last.kind === kind) {
    tokens[tokens.length - 1] = { kind, text: last.text + text };
    return;
  }
  tokens.push({ kind, text });
}

function tokenizeDotenvLine(line: string): CodeToken[] {
  const trimmed = line.trimStart();
  if (!trimmed) return [{ kind: "plain", text: line }];
  if (trimmed.startsWith("#")) return [{ kind: "comment", text: line }];
  const eq = line.indexOf("=");
  if (eq <= 0) return [{ kind: "plain", text: line }];
  const key = line.slice(0, eq);
  const value = line.slice(eq + 1);
  return [
    { kind: "variable", text: key },
    { kind: "punctuation", text: "=" },
    ...(value ? [{ kind: "string" as const, text: value }] : []),
  ];
}

function tokenizeJsonLine(line: string): CodeToken[] {
  const tokens: CodeToken[] = [];
  const pattern = /("(?:\\.|[^"\\])*")(\s*:)?|\b(?:true|false|null)\b|-?\d+(?:\.\d+)?(?:[eE][+-]?\d+)?|[{}[\],:]/g;
  let cursor = 0;
  for (const match of line.matchAll(pattern)) {
    const idx = match.index ?? 0;
    if (idx > cursor) pushToken(tokens, "plain", line.slice(cursor, idx));
    const full = match[0];
    if (match[1] !== undefined) {
      if (match[2]) {
        pushToken(tokens, "property", match[1]);
        pushToken(tokens, "punctuation", match[2]);
      } else {
        pushToken(tokens, "string", full);
      }
    } else if (/^(?:true|false|null)$/.test(full)) {
      pushToken(tokens, "keyword", full);
    } else if (/^-?\d/.test(full)) {
      pushToken(tokens, "number", full);
    } else {
      pushToken(tokens, "punctuation", full);
    }
    cursor = idx + full.length;
  }
  if (cursor < line.length) pushToken(tokens, "plain", line.slice(cursor));
  return tokens.length > 0 ? tokens : [{ kind: "plain", text: line }];
}

function tokenizeBashLine(line: string): CodeToken[] {
  const trimmed = line.trimStart();
  if (trimmed.startsWith("#")) return [{ kind: "comment", text: line }];
  const tokens: CodeToken[] = [];
  const pattern = /#.*$|"(?:\\.|[^"\\])*"|'(?:[^']*)'|\$\{?[A-Z_][A-Z0-9_]*\}?|--?[a-zA-Z0-9_-]+|\b[A-Za-z_][A-Za-z0-9_-]*\b|[|\\;&]/g;
  let cursor = 0;
  let firstWordSeen = false;
  for (const match of line.matchAll(pattern)) {
    const idx = match.index ?? 0;
    if (idx > cursor) pushToken(tokens, "plain", line.slice(cursor, idx));
    const full = match[0];
    if (full.startsWith("#")) {
      pushToken(tokens, "comment", full);
    } else if (full.startsWith('"') || full.startsWith("'")) {
      pushToken(tokens, "string", full);
    } else if (full.startsWith("$")) {
      pushToken(tokens, "variable", full);
    } else if (full.startsWith("-")) {
      pushToken(tokens, "property", full);
    } else if (/^[|\\;&]$/.test(full)) {
      pushToken(tokens, "punctuation", full);
      firstWordSeen = false;
    } else if (!firstWordSeen && BASH_KEYWORDS.has(full)) {
      pushToken(tokens, "keyword", full);
      firstWordSeen = true;
    } else {
      pushToken(tokens, "plain", full);
      firstWordSeen = true;
    }
    cursor = idx + full.length;
  }
  if (cursor < line.length) pushToken(tokens, "plain", line.slice(cursor));
  return tokens.length > 0 ? tokens : [{ kind: "plain", text: line }];
}

function tokenizeCodeLine(line: string, keywords: ReadonlySet<string>): CodeToken[] {
  const tokens: CodeToken[] = [];
  const pattern = /\/\/.*$|\/\*.*?\*\/|"(?:\\.|[^"\\])*"|'(?:\\.|[^'\\])*'|`(?:\\.|[^`\\])*`|\b0x[0-9a-fA-F]+\b|\b\d+(?:_\d+)*(?:\.\d+)?\b|\b[A-Za-z_$][A-Za-z0-9_$]*\b(?=\s*\()|\b[A-Za-z_$][A-Za-z0-9_$]*\b|[{}()[\].,:;?!=<>+\-*/&|]+/g;
  let cursor = 0;
  for (const match of line.matchAll(pattern)) {
    const idx = match.index ?? 0;
    if (idx > cursor) pushToken(tokens, "plain", line.slice(cursor, idx));
    const full = match[0];
    if (full.startsWith("//") || full.startsWith("/*")) {
      pushToken(tokens, "comment", full);
    } else if (full.startsWith('"') || full.startsWith("'") || full.startsWith("`")) {
      pushToken(tokens, "string", full);
    } else if (/^(?:0x|\d)/.test(full)) {
      pushToken(tokens, "number", full);
    } else if (/^[A-Za-z_$]/.test(full)) {
      if (keywords.has(full)) {
        pushToken(tokens, "keyword", full);
      } else if (/^[A-Z][A-Z0-9_]{2,}$/.test(full)) {
        pushToken(tokens, "variable", full);
      } else if (line[idx + full.length] === "(") {
        pushToken(tokens, "function", full);
      } else {
        pushToken(tokens, "plain", full);
      }
    } else {
      pushToken(tokens, "punctuation", full);
    }
    cursor = idx + full.length;
  }
  if (cursor < line.length) pushToken(tokens, "plain", line.slice(cursor));
  return tokens.length > 0 ? tokens : [{ kind: "plain", text: line }];
}

/** Tokenize source text line-by-line into semantic token spans (100% offline, zero external deps). */
export function tokenizeCodeLines(code: string | null | undefined, language: CodeLanguage): CodeToken[][] {
  const safeCode = typeof code === "string" ? code : "";
  const lines = safeCode.split("\n");
  if (language === "plain" || language === "markdown") {
    return lines.map((line) => [{ kind: "plain", text: line }]);
  }
  if (language === "dotenv") return lines.map(tokenizeDotenvLine);
  if (language === "json") return lines.map(tokenizeJsonLine);
  if (language === "bash") return lines.map(tokenizeBashLine);
  const keywords = language === "rust" ? RUST_KEYWORDS : JS_KEYWORDS;
  return lines.map((line) => tokenizeCodeLine(line, keywords));
}

/** Return 1-based line numbers matching any supplied string or regex pattern. */
export function findMatchingLineNumbers(
  code: string | null | undefined,
  patterns: readonly (string | RegExp)[],
): number[] {
  if (patterns.length === 0 || typeof code !== "string" || code.length === 0) return [];
  const lines = code.split("\n");
  const matched: number[] = [];
  lines.forEach((line, index) => {
    const hit = patterns.some((pattern) =>
      typeof pattern === "string"
        ? Boolean(pattern) && line.includes(pattern)
        : pattern.test(line),
    );
    if (hit) matched.push(index + 1);
  });
  return matched;
}
