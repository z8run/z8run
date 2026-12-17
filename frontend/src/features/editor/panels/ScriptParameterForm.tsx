import { CodeEditor } from "@/components/ui/CodeEditor";
import { type McpArgumentField, schemaToFields } from "@/lib/mcpSchemaForm";
import {
  MAX_SCRIPT_FIELDS,
  isScriptParameterValueTypeValid,
} from "@/lib/scriptValidation";
import { useEffect, useId, useMemo, useRef, useState } from "react";

const EMPTY_SCHEMA = {
  type: "object",
  properties: {},
  required: [],
  additionalProperties: false,
};
const JSON_LANGUAGES = ["json"] as const;
const inputClass = `w-full bg-slate-800 border border-slate-700 rounded-md px-3 py-1.5
  text-xs text-slate-200 font-mono focus:outline-none focus:border-z8-500 transition-colors`;

type ScriptParameterFormProps = {
  schema: unknown;
  parameters: unknown;
  onSchemaChange: (schema: Record<string, unknown>) => void;
  onParametersChange: (parameters: Record<string, unknown>) => void;
};

function asRecord(value: unknown): Record<string, unknown> {
  return typeof value === "object" && value !== null && !Array.isArray(value)
    ? (value as Record<string, unknown>)
    : {};
}

export function ScriptParameterForm({
  schema,
  parameters,
  onSchemaChange,
  onParametersChange,
}: ScriptParameterFormProps) {
  const id = useId().replaceAll(":", "");
  const [schemaText, setSchemaText] = useState(() =>
    JSON.stringify(schema ?? EMPTY_SCHEMA, null, 2),
  );
  const [schemaError, setSchemaError] = useState<string | null>(null);
  const [parameterText, setParameterText] = useState(() =>
    Object.fromEntries(
      Object.entries(asRecord(parameters)).map(([name, item]) => [
        name,
        typeof item === "string" ? item : String(item),
      ]),
    ),
  );
  const lastSchemaWrite = useRef<string | null>(null);
  const lastParametersWrite = useRef<string | null>(null);
  const values = asRecord(parameters);
  const schemaRecord = asRecord(schema);
  const rawProperties = schemaRecord.properties;
  const properties = asRecord(rawProperties);
  const fields = useMemo(() => schemaToFields(schema), [schema]);
  const required = schemaRecord.required;
  const requiredIsValid =
    required === undefined ||
    (Array.isArray(required) &&
      required.every(
        (name) => typeof name === "string" && Object.hasOwn(properties, name),
      ) &&
      new Set(required).size === required.length);
  const hasUnsupportedSchema =
    schemaRecord.type !== "object" ||
    rawProperties === null ||
    typeof rawProperties !== "object" ||
    Array.isArray(rawProperties) ||
    Object.keys(properties).length > MAX_SCRIPT_FIELDS ||
    Object.keys(properties).some((name) => name.trim() === "") ||
    Object.keys(schemaRecord).some(
      (key) =>
        ![
          "type",
          "properties",
          "required",
          "additionalProperties",
          "description",
        ].includes(key),
    ) ||
    (schemaRecord.additionalProperties !== undefined &&
      schemaRecord.additionalProperties !== false) ||
    (schemaRecord.description !== undefined &&
      typeof schemaRecord.description !== "string") ||
    !requiredIsValid ||
    Object.values(properties).some((property) => {
      const definition = asRecord(property);
      return (
        property === null ||
        typeof property !== "object" ||
        Array.isArray(property) ||
        Object.keys(definition).some(
          (key) => !["type", "description"].includes(key),
        ) ||
        (definition.description !== undefined &&
          typeof definition.description !== "string") ||
        (definition.type !== "string" &&
          definition.type !== "number" &&
          definition.type !== "boolean")
      );
    });
  const missingRequired = fields.filter(
    (field) => field.required && !Object.hasOwn(values, field.name),
  );
  const unknownParameters = Object.keys(values).filter(
    (name) => !Object.hasOwn(properties, name),
  );

  useEffect(() => {
    const nextText = JSON.stringify(schema ?? EMPTY_SCHEMA, null, 2);
    if (lastSchemaWrite.current === nextText) {
      lastSchemaWrite.current = null;
      return;
    }
    lastSchemaWrite.current = null;
    setSchemaText(nextText);
    setSchemaError(null);
  }, [schema]);

  useEffect(() => {
    const nextParameters = Object.fromEntries(
      Object.entries(asRecord(parameters)).map(([name, item]) => [
        name,
        typeof item === "string" ? item : String(item),
      ]),
    );
    const nextText = JSON.stringify(asRecord(parameters));
    if (lastParametersWrite.current === nextText) {
      lastParametersWrite.current = null;
      return;
    }
    lastParametersWrite.current = null;
    setParameterText(nextParameters);
  }, [parameters]);

  const updateSchema = (text: string) => {
    setSchemaText(text);
    try {
      const parsed: unknown = JSON.parse(text);
      if (
        typeof parsed !== "object" ||
        parsed === null ||
        Array.isArray(parsed)
      ) {
        setSchemaError("Schema must be a JSON object.");
        return;
      }
      const nextText = JSON.stringify(parsed, null, 2);
      lastSchemaWrite.current = nextText;
      setSchemaError(null);
      onSchemaChange(parsed as Record<string, unknown>);
    } catch {
      setSchemaError("Enter valid JSON to update the schema.");
    }
  };

  const updateParameter = (field: McpArgumentField, raw: string) => {
    setParameterText((current) => ({ ...current, [field.name]: raw }));
    const entries = Object.entries(values).filter(
      ([name]) => name !== field.name,
    );
    if (raw !== "") {
      let parameterValue: unknown = raw;
      if (field.kind === "number") {
        const number = Number(raw);
        parameterValue =
          raw.trim() !== "" && Number.isFinite(number) ? number : raw;
      } else if (field.kind === "boolean" && raw === "true") {
        parameterValue = true;
      } else if (field.kind === "boolean" && raw === "false") {
        parameterValue = false;
      }
      entries.push([field.name, parameterValue]);
    }
    const next = Object.fromEntries(entries);
    lastParametersWrite.current = JSON.stringify(next);
    onParametersChange(next);
  };

  const removeUnknownParameter = (name: string) => {
    const next = Object.fromEntries(
      Object.entries(values).filter(([key]) => key !== name),
    );
    lastParametersWrite.current = JSON.stringify(next);
    onParametersChange(next);
  };

  return (
    <div className="space-y-3">
      <div className="space-y-1">
        <span className="text-[10px] font-medium text-slate-400 block">
          Parameters schema
        </span>
        <CodeEditor
          ariaLabel="Script parameters schema JSON"
          code={schemaText}
          language="json"
          availableLanguages={JSON_LANGUAGES}
          onCodeChange={updateSchema}
          onLanguageChange={() => {}}
          minHeight="100px"
          maxHeight="220px"
          placeholder={JSON.stringify(EMPTY_SCHEMA, null, 2)}
        />
        {schemaError ? (
          <p role="alert" className="text-[10px] text-red-400">
            {schemaError}
          </p>
        ) : (
          <p className="text-[10px] text-slate-500">
            Declare string, number, or boolean fields. Values may use input
            templates such as{" "}
            <code className="font-mono">{"{payload.id}"}</code>.
          </p>
        )}
      </div>

      <fieldset className="space-y-2 border-t border-slate-700 pt-2">
        <legend className="text-[10px] font-medium text-slate-400 px-0.5">
          Parameters
        </legend>
        {hasUnsupportedSchema && (
          <p role="alert" className="text-[10px] text-amber-300">
            Use an object schema with at most 32 string, number, or boolean
            fields. Set additionalProperties to false.
          </p>
        )}
        {Object.keys(values).length > MAX_SCRIPT_FIELDS && (
          <p role="alert" className="text-[10px] text-red-400">
            Script parameters may contain at most {MAX_SCRIPT_FIELDS} fields.
          </p>
        )}
        {missingRequired.length > 0 && (
          <p role="alert" className="text-[10px] text-red-400">
            Required parameters:{" "}
            {missingRequired.map((field) => field.name).join(", ")}.
          </p>
        )}
        {fields.length === 0 ? (
          <p className="text-[10px] text-slate-500">
            Add properties to the schema to configure script parameters.
          </p>
        ) : (
          <div className="space-y-2">
            {fields
              .filter((field) => field.kind !== "enum" && field.kind !== "json")
              .map((field, index) => {
                const fieldId = `${id}-parameter-${index}`;
                const current = values[field.name];
                const value =
                  parameterText[field.name] ??
                  (typeof current === "string" ||
                  typeof current === "number" ||
                  typeof current === "boolean"
                    ? String(current)
                    : "");
                const templateExpression =
                  value.startsWith("{") && value.endsWith("}")
                    ? value.slice(1, -1)
                    : "";
                const isTemplate =
                  templateExpression.trim() !== "" &&
                  !templateExpression.includes("{") &&
                  !templateExpression.includes("}");
                const invalidValue =
                  (Object.hasOwn(values, field.name) &&
                    !isScriptParameterValueTypeValid(field.kind, current)) ||
                  (field.kind === "number" &&
                    value !== "" &&
                    (value.trim() === "" ||
                      (!Number.isFinite(Number(value)) && !isTemplate))) ||
                  (field.kind === "boolean" &&
                    value !== "" &&
                    !["true", "false"].includes(value) &&
                    !isTemplate);
                return (
                  <div key={field.name}>
                    <label
                      htmlFor={fieldId}
                      className="text-[10px] text-slate-400 block mb-1"
                    >
                      <span className="font-mono">{field.name}</span>
                      {field.required && (
                        <span className="ml-1 text-slate-500">required</span>
                      )}
                    </label>
                    <input
                      id={fieldId}
                      type="text"
                      value={value}
                      aria-required={field.required}
                      aria-describedby={
                        invalidValue
                          ? `${fieldId}-hint ${fieldId}-error`
                          : `${fieldId}-hint`
                      }
                      aria-invalid={
                        invalidValue ||
                        (field.required && !Object.hasOwn(values, field.name))
                      }
                      onChange={(event) =>
                        updateParameter(field, event.target.value)
                      }
                      className={inputClass}
                      placeholder={
                        field.kind === "boolean"
                          ? "true, false, or {payload.enabled}"
                          : field.kind === "number"
                            ? "42 or {payload.count}"
                            : "Value or {payload.name}"
                      }
                    />
                    <p
                      id={`${fieldId}-hint`}
                      className="mt-1 text-[10px] text-slate-500"
                    >
                      {field.description ??
                        `Expected ${field.kind}; use a template such as {payload.id} for input values.`}
                    </p>
                    {invalidValue && (
                      <p
                        id={`${fieldId}-error`}
                        role="alert"
                        className="mt-1 text-[10px] text-red-400"
                      >
                        {field.kind === "number"
                          ? "Enter a finite number or an input template."
                          : field.kind === "boolean"
                            ? "Use true, false, or an input template."
                            : "Enter a string value."}
                      </p>
                    )}
                  </div>
                );
              })}
          </div>
        )}
        {unknownParameters.length > 0 && (
          <div className="space-y-1">
            <p className="text-[10px] text-amber-300">
              Remove values for fields no longer declared in the schema:
            </p>
            {unknownParameters.map((name) => (
              <button
                key={name}
                type="button"
                onClick={() => removeUnknownParameter(name)}
                className="block text-[10px] text-slate-400 underline underline-offset-2 hover:text-slate-200"
              >
                Remove <code className="font-mono">{name}</code>
              </button>
            ))}
          </div>
        )}
      </fieldset>
    </div>
  );
}
