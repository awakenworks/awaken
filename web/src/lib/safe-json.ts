// @formal surface requirement=product.admin_console.console_workflows
// @formal reason: Pure JSON serialization and tagged debug-payload formatter; guards against lib.es5.d.ts string lie.

export type JsonPrimitive = string | number | boolean | null;
export type JsonValue =
  | JsonPrimitive
  | readonly JsonValue[]
  | { readonly [key: string]: JsonValue };

/** Tagged union modeling HTTP/stream inspection payloads so empty responses
 * (such as HTTP 204) cannot accidentally enter JSON pretty-printing. */
export type DebugPayload =
  | { readonly kind: "empty" }
  | { readonly kind: "text"; readonly text: string }
  | { readonly kind: "json"; readonly value: JsonValue };

/**
 * Total JSON serializer that always returns a `string`.
 *
 * TypeScript's `lib.es5.d.ts` inaccurately declares `JSON.stringify(any): string`,
 * even though `JSON.stringify(undefined)`, `JSON.stringify(Symbol())`, and
 * `JSON.stringify(() => {})` return `undefined` at runtime and circular graphs throw.
 */
export function safeJsonStringify(
  value: unknown,
  space?: number,
  fallback = "",
): string {
  try {
    const serialized = JSON.stringify(value, null, space);
    return typeof serialized === "string" ? serialized : fallback;
  } catch {
    return fallback;
  }
}

/** Normalize an untyped protocol payload into a closed `DebugPayload` union. */
export function classifyDebugPayload(payload: unknown): DebugPayload {
  if (payload === undefined || payload === null) {
    return { kind: "empty" };
  }
  if (typeof payload === "string") {
    return payload.length === 0 ? { kind: "empty" } : { kind: "text", text: payload };
  }
  const serialized = safeJsonStringify(payload);
  if (!serialized) {
    return { kind: "empty" };
  }
  try {
    return { kind: "json", value: JSON.parse(serialized) as JsonValue };
  } catch {
    return { kind: "text", text: serialized };
  }
}

/** Exhaustively project a `DebugPayload` to CodeBlock `{ code, language }`. */
export function formatDebugPayload(
  payload: DebugPayload,
): { readonly code: string; readonly language: "plain" | "json" } {
  switch (payload.kind) {
    case "empty":
      return { code: "", language: "plain" };
    case "text":
      return { code: payload.text, language: "plain" };
    case "json":
      return { code: safeJsonStringify(payload.value, 2), language: "json" };
  }
}
