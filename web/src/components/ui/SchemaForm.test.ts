import { describe, expect, it } from "vitest";
import { localizeSchema, stringControlForSchema } from "./SchemaForm";

describe("stringControlForSchema", () => {
  it("never translates authored default, enum, constant or example payloads", () => {
    // S1 schema title/description -> localized presentation; S2 user payload
    // contains those same keys/words -> exact bytes and reference retained.
    // S3 a property named 'enum' is still a schema, not an enum value array.
    const payload = { title: "Run", description: "Run", keep_last: { description: "Run" } };
    const schema = { type: "object", title: "Run", default: payload, const: payload,
      enum: [payload], examples: [payload], properties: { enum: { type: "string", title: "Run", default: "Run" } } };
    const localized = localizeSchema(schema, "zh");
    expect(localized.title).toBe("运行");
    expect(localized.default).toBe(payload);
    expect(localized.const).toBe(payload);
    expect(localized.enum).toBe(schema.enum);
    expect(localized.examples).toBe(schema.examples);
    expect(localized.properties?.enum?.title).toBe("运行");
    expect(localized.properties?.enum?.default).toBe("Run");
  });

  it("uses a multiline editor for prompt-shaped schema fields", () => {
    expect(stringControlForSchema({ type: ["string", "null"], format: "textarea" })).toBe("textarea");
  });

  it("keeps ordinary strings compact", () => {
    expect(stringControlForSchema({ type: "string" })).toBe("input");
  });

  it("localizes discovered behavior schema copy without changing property keys", () => {
    const schema = localizeSchema({
      type: "object",
      properties: {
        keep_last: {
          type: "integer",
          description: "Keep this many most-recent messages verbatim; the summary covers the rest.",
        },
      },
    }, "zh");
    expect(schema.properties?.keep_last?.title).toBe("原样保留消息数");
    expect(schema.properties?.keep_last?.description).toBe("原样保留最近这些消息，其余内容由摘要覆盖。");
    expect(localizeSchema(schema, "en")).toBe(schema);
  });
});
