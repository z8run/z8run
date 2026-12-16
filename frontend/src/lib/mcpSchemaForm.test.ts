import { describe, expect, it } from "vitest";
import { schemaToFields } from "./mcpSchemaForm";

describe("schemaToFields", () => {
  it("maps JSON Schema properties and required fields to editor controls", () => {
    expect(
      schemaToFields({
        type: "object",
        properties: {
          name: { type: "string", description: "Person name" },
          count: { type: "integer" },
          enabled: { type: "boolean" },
          mode: { type: "string", enum: ["fast", "safe"] },
          details: { type: "object", properties: { city: { type: "string" } } },
          unsupportedEnum: { enum: ["text", { nested: true }] },
        },
        required: ["name", "count", 3],
      }),
    ).toEqual([
      {
        name: "name",
        kind: "text",
        required: true,
        description: "Person name",
      },
      { name: "count", kind: "number", required: true, step: 1 },
      { name: "enabled", kind: "boolean", required: false },
      {
        name: "mode",
        kind: "enum",
        required: false,
        options: ["fast", "safe"],
      },
      { name: "details", kind: "json", required: false },
      { name: "unsupportedEnum", kind: "json", required: false },
    ]);
  });

  it("returns no fields for missing or malformed properties", () => {
    expect(schemaToFields(null)).toEqual([]);
    expect(schemaToFields({ properties: [] })).toEqual([]);
  });
});
