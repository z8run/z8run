export type McpArgumentFieldKind =
  | "text"
  | "number"
  | "boolean"
  | "enum"
  | "json";

export interface McpArgumentField {
  name: string;
  kind: McpArgumentFieldKind;
  required: boolean;
  description?: string;
  options?: (string | number | boolean)[];
  step?: number;
}

function asRecord(value: unknown): Record<string, unknown> {
  return typeof value === "object" && value !== null && !Array.isArray(value)
    ? (value as Record<string, unknown>)
    : {};
}

/** Maps the JSON Schema subset the editor can represent to argument controls. */
export function schemaToFields(inputSchema: unknown): McpArgumentField[] {
  const schema = asRecord(inputSchema);
  const properties = asRecord(schema.properties);
  const required = new Set(
    Array.isArray(schema.required)
      ? schema.required.filter(
          (name): name is string => typeof name === "string",
        )
      : [],
  );

  return Object.entries(properties).map(([name, value]) => {
    const property = asRecord(value);
    const rawEnum = Array.isArray(property.enum) ? property.enum : undefined;
    const options = rawEnum?.filter(
      (option): option is string | number | boolean =>
        typeof option === "string" ||
        typeof option === "number" ||
        typeof option === "boolean",
    );
    const hasScalarEnum =
      rawEnum !== undefined &&
      options !== undefined &&
      options.length === rawEnum.length &&
      options.length > 0;
    const kind: McpArgumentFieldKind = hasScalarEnum
      ? "enum"
      : property.type === "string"
        ? "text"
        : property.type === "number" || property.type === "integer"
          ? "number"
          : property.type === "boolean"
            ? "boolean"
            : "json";

    return {
      name,
      kind,
      required: required.has(name),
      ...(typeof property.description === "string"
        ? { description: property.description }
        : {}),
      ...(hasScalarEnum && options ? { options } : {}),
      ...(kind === "number" && property.type === "integer" ? { step: 1 } : {}),
    };
  });
}
