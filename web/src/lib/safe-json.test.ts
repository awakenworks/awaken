import { describe, expect, it } from "vitest";
import {
  classifyDebugPayload,
  formatDebugPayload,
  safeJsonStringify,
} from "./safe-json";

describe("safeJsonStringify and DebugPayload union", () => {
  it("always returns a string even when native JSON.stringify returns undefined or throws", () => {
    expect(safeJsonStringify(undefined, 2)).toBe("");
    expect(safeJsonStringify(undefined, 2, "{}")).toBe("{}");
    expect(safeJsonStringify(() => "fn", 2)).toBe("");
    expect(safeJsonStringify(Symbol("s"), 2)).toBe("");
    expect(safeJsonStringify(null, 2)).toBe("null");
    expect(safeJsonStringify({ ok: true }, 2)).toBe('{\n  "ok": true\n}');

    const cyclic: Record<string, unknown> = { name: "cycle" };
    cyclic.self = cyclic;
    expect(safeJsonStringify(cyclic, 2, "<unserializable>")).toBe("<unserializable>");
  });

  it("classifies empty 204/null/empty-string, plain text, and JSON payloads into a closed union", () => {
    expect(classifyDebugPayload(undefined)).toEqual({ kind: "empty" });
    expect(classifyDebugPayload(null)).toEqual({ kind: "empty" });
    expect(classifyDebugPayload("")).toEqual({ kind: "empty" });
    expect(classifyDebugPayload(() => {})).toEqual({ kind: "empty" });
    expect(classifyDebugPayload("stream failed")).toEqual({ kind: "text", text: "stream failed" });
    expect(classifyDebugPayload({ type: "HTTP_200", ok: true })).toEqual({
      kind: "json",
      value: { type: "HTTP_200", ok: true },
    });
  });

  it("formats every DebugPayload variant into safe CodeBlock props without throwing", () => {
    expect(formatDebugPayload(classifyDebugPayload(undefined))).toEqual({
      code: "",
      language: "plain",
    });
    expect(formatDebugPayload(classifyDebugPayload("raw text"))).toEqual({
      code: "raw text",
      language: "plain",
    });
    expect(formatDebugPayload(classifyDebugPayload({ status: 204 }))).toEqual({
      code: '{\n  "status": 204\n}',
      language: "json",
    });
  });
});
