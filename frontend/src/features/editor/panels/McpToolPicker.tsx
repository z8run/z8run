import { type McpTool, mcpApi } from "@/api/mcp";
import { CodeEditor, type CodeLanguage } from "@/components/ui/CodeEditor";
import { lookupField } from "@/lib/fieldRegistry";
import { schemaToFields } from "@/lib/mcpSchemaForm";
import { HTTPError } from "ky";
import { useEffect, useId, useMemo, useRef, useState } from "react";

interface McpToolPickerProps {
  serverUrl: string;
  bearerToken: string;
  selectedTool: string;
  argumentsValue: unknown;
  onSelectTool: (tool: string) => void;
  onArgumentsChange: (argumentsValue: Record<string, unknown>) => void;
}

const inputClass = `w-full bg-slate-800 border border-slate-700 rounded-md px-3 py-1.5
  text-xs text-slate-200 font-mono focus:outline-none focus:border-z8-500 transition-colors`;
const selectClass = `w-full bg-slate-800 border border-slate-700 rounded-md px-3 py-1.5
  text-xs text-slate-200 focus:outline-none focus:border-z8-500 transition-colors`;

function asRecord(value: unknown): Record<string, unknown> {
  return typeof value === "object" && value !== null && !Array.isArray(value)
    ? (value as Record<string, unknown>)
    : {};
}

async function readFetchError(error: unknown): Promise<string> {
  if (error instanceof HTTPError) {
    try {
      const body = asRecord(await error.response.clone().json());
      if (typeof body.error === "string") return body.error;
    } catch {
      // Fall through to the status-only message.
    }
    return `Tool discovery failed (HTTP ${error.response.status})`;
  }
  return "Tool discovery failed. Check the server URL and try again.";
}

export function McpToolPicker({
  serverUrl,
  bearerToken,
  selectedTool,
  argumentsValue,
  onSelectTool,
  onArgumentsChange,
}: McpToolPickerProps) {
  const [tools, setTools] = useState<McpTool[]>([]);
  const [loading, setLoading] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const [notice, setNotice] = useState<string | null>(null);
  const [jsonMode, setJsonMode] = useState(false);
  const [jsonDraft, setJsonDraft] = useState(() =>
    JSON.stringify(asRecord(argumentsValue), null, 2),
  );
  const [jsonError, setJsonError] = useState<string | null>(null);
  const [codeLanguage, setCodeLanguage] = useState<CodeLanguage>(
    () => (lookupField("mcp", "arguments")?.language as CodeLanguage) ?? "json",
  );
  const [jsonFieldDrafts, setJsonFieldDrafts] = useState<
    Record<string, string>
  >({});
  const [jsonFieldErrors, setJsonFieldErrors] = useState<
    Record<string, string>
  >({});
  const requestId = useRef(0);
  const requestController = useRef<AbortController | null>(null);
  const requestKey = useRef({ serverUrl, bearerToken });
  const editorId = useId();
  const args = asRecord(argumentsValue);
  const selectedDefinition = tools.find((tool) => tool.name === selectedTool);
  const fields = useMemo(
    () => schemaToFields(selectedDefinition?.inputSchema),
    [selectedDefinition],
  );
  const argumentsDescriptor = lookupField("mcp", "arguments");
  const toolPrompt =
    lookupField("mcp", "tool")?.placeholder ?? "Fetch tools to select one";
  const showJsonEditor = fields.length === 0 || jsonMode;

  useEffect(() => {
    const changed =
      requestKey.current.serverUrl !== serverUrl ||
      requestKey.current.bearerToken !== bearerToken;
    requestKey.current = { serverUrl, bearerToken };
    if (changed) {
      requestId.current += 1;
      requestController.current?.abort();
      requestController.current = null;
      setTools([]);
      setLoading(false);
      setError(null);
      setNotice(null);
      setJsonFieldDrafts({});
      setJsonFieldErrors({});
    }
    return () => {
      requestId.current += 1;
      requestController.current?.abort();
      requestController.current = null;
    };
  }, [serverUrl, bearerToken]);
  useEffect(() => {
    if (!showJsonEditor) {
      setJsonDraft(JSON.stringify(asRecord(argumentsValue), null, 2));
    }
  }, [argumentsValue, showJsonEditor]);

  const fetchTools = async () => {
    const url = serverUrl.trim();
    if (!url) {
      setNotice(null);
      setError("Enter a server URL before fetching tools.");
      return;
    }
    if (bearerToken && !bearerToken.startsWith("vault:")) {
      setError(
        "Store the bearer token in the workspace vault before fetching tools.",
      );
      setNotice(null);
      return;
    }

    const id = ++requestId.current;
    requestController.current?.abort();
    const controller = new AbortController();
    requestController.current = controller;
    setLoading(true);
    setNotice(null);
    setError(null);
    try {
      const fetched = await mcpApi.listTools(
        url,
        bearerToken || undefined,
        controller.signal,
      );
      if (id !== requestId.current) return;
      setTools(fetched);
      if (fetched.length === 0) {
        setNotice(
          "No tools were found at this endpoint. Check the URL or server configuration.",
        );
      }
    } catch (err) {
      const message = await readFetchError(err);
      if (id === requestId.current) {
        setTools([]);
        setError(message);
      }
    } finally {
      if (id === requestId.current) {
        setLoading(false);
        requestController.current = null;
      }
    }
  };

  const updateArgument = (name: string, value: unknown | undefined) => {
    const next = { ...args, [name]: value };
    if (value === undefined) delete next[name];
    onArgumentsChange(next);
    setJsonDraft(JSON.stringify(next, null, 2));
  };

  const handleToolChange = (toolName: string) => {
    onSelectTool(toolName);
    setJsonDraft("{}");
    setJsonError(null);
    setJsonFieldDrafts({});
    setJsonFieldErrors({});
    setJsonMode(false);
  };

  const handleJsonChange = (code: string) => {
    setJsonDraft(code);
    try {
      const parsed: unknown = code.trim() === "" ? {} : JSON.parse(code);
      if (
        typeof parsed !== "object" ||
        parsed === null ||
        Array.isArray(parsed)
      ) {
        setJsonError("Arguments must be a JSON object.");
        return;
      }
      setJsonError(null);
      onArgumentsChange(parsed as Record<string, unknown>);
    } catch {
      setJsonError("Enter a valid JSON object.");
    }
  };

  const handleJsonFieldChange = (name: string, code: string) => {
    setJsonFieldDrafts((current) => ({ ...current, [name]: code }));
    try {
      const parsed: unknown = JSON.parse(code);
      setJsonFieldErrors((current) => {
        const next = { ...current };
        delete next[name];
        return next;
      });
      updateArgument(name, parsed);
    } catch {
      setJsonFieldErrors((current) => ({
        ...current,
        [name]: "Enter valid JSON.",
      }));
    }
  };

  const savedToolMissing =
    selectedTool !== "" && !tools.some((tool) => tool.name === selectedTool);

  return (
    <div className="space-y-2" aria-busy={loading}>
      <div className="flex items-center gap-2">
        <select
          aria-label="MCP tool"
          value={selectedTool}
          onChange={(event) => handleToolChange(event.target.value)}
          className={`${selectClass} min-w-0 flex-1`}
        >
          <option value="">{toolPrompt}</option>
          {savedToolMissing && (
            <option value={selectedTool}>Saved tool: {selectedTool}</option>
          )}
          {tools.map((tool) => (
            <option key={tool.name} value={tool.name}>
              {tool.name}
            </option>
          ))}
        </select>
        <button
          type="button"
          onClick={() => void fetchTools()}
          disabled={loading}
          className="shrink-0 rounded-md border border-slate-600 px-2 py-1.5 text-xs text-slate-300
            hover:bg-slate-700 focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-z8-500
            disabled:cursor-not-allowed disabled:opacity-50"
        >
          {loading ? "Fetching…" : "Fetch tools"}
        </button>
      </div>

      {error && (
        <p role="alert" className="text-[10px] text-red-400">
          {error}
        </p>
      )}
      {notice && !error && (
        <output className="text-[10px] text-slate-400">{notice}</output>
      )}
      {savedToolMissing && !error && !notice && (
        <p className="text-[10px] text-slate-500">
          Fetch the current tool list to load this tool’s schema.
        </p>
      )}
      {selectedDefinition?.description && (
        <p className="text-[10px] text-slate-400">
          {selectedDefinition.description}
        </p>
      )}

      {selectedTool && (
        <fieldset className="space-y-2 border-t border-slate-700 pt-2">
          <legend className="text-[10px] font-medium text-slate-400 px-1">
            Arguments
          </legend>
          <p className="text-[10px] text-slate-500">
            String values support{" "}
            <code className="font-mono text-slate-300">{"{path}"}</code>{" "}
            templates from the input payload.
          </p>

          {fields.length > 0 && !jsonMode && (
            <div className="space-y-2.5">
              {fields.map((field, index) => {
                const id = `${editorId}-arg-${index}`;
                const value = Object.hasOwn(args, field.name)
                  ? args[field.name]
                  : undefined;
                const label = (
                  <label
                    htmlFor={id}
                    className="text-[10px] font-medium text-slate-400 block mb-1"
                  >
                    {field.name}
                    {field.required && (
                      <span className="ml-1 text-slate-500">{" Required"}</span>
                    )}
                  </label>
                );
                const fieldError = Object.hasOwn(jsonFieldErrors, field.name)
                  ? jsonFieldErrors[field.name]
                  : undefined;
                const descriptionId = field.description
                  ? `${id}-description`
                  : undefined;
                const errorId = fieldError ? `${id}-error` : undefined;
                const describedBy =
                  [descriptionId, errorId]
                    .filter((value): value is string => value !== undefined)
                    .join(" ") || undefined;
                const description = field.description && (
                  <p
                    id={descriptionId}
                    className="text-[10px] text-slate-500 mt-1"
                  >
                    {field.description}
                  </p>
                );

                if (field.kind === "boolean") {
                  return (
                    <div key={field.name}>
                      {label}
                      <input
                        id={id}
                        type="checkbox"
                        aria-required={field.required}
                        aria-describedby={describedBy}
                        checked={Boolean(value)}
                        onChange={(event) =>
                          updateArgument(field.name, event.target.checked)
                        }
                        className="rounded border-slate-600 bg-slate-800 text-z8-500 focus:ring-z8-500"
                      />
                      {description}
                    </div>
                  );
                }

                if (field.kind === "enum") {
                  return (
                    <div key={field.name}>
                      {label}
                      <select
                        id={id}
                        value={value === undefined ? "" : JSON.stringify(value)}
                        aria-required={field.required}
                        aria-describedby={describedBy}
                        onChange={(event) => {
                          if (event.target.value === "") {
                            updateArgument(field.name, undefined);
                            return;
                          }
                          updateArgument(
                            field.name,
                            JSON.parse(event.target.value),
                          );
                        }}
                        className={selectClass}
                      >
                        <option value="">Select an option</option>
                        {field.options?.map((option) => {
                          const encoded = JSON.stringify(option);
                          return (
                            <option key={encoded} value={encoded}>
                              {String(option)}
                            </option>
                          );
                        })}
                      </select>
                      {description}
                    </div>
                  );
                }

                if (field.kind === "json") {
                  const code = Object.hasOwn(jsonFieldDrafts, field.name)
                    ? jsonFieldDrafts[field.name]
                    : JSON.stringify(value ?? {}, null, 2);
                  return (
                    <div key={field.name}>
                      {label}
                      <textarea
                        id={id}
                        aria-required={field.required}
                        aria-describedby={describedBy}
                        aria-invalid={Boolean(fieldError)}
                        value={code}
                        onChange={(event) =>
                          handleJsonFieldChange(field.name, event.target.value)
                        }
                        rows={3}
                        spellCheck={false}
                        className={inputClass}
                      />
                      {fieldError && (
                        <p
                          id={errorId}
                          role="alert"
                          className="text-[10px] text-red-400 mt-1"
                        >
                          {fieldError}
                        </p>
                      )}
                      {description}
                    </div>
                  );
                }

                if (field.kind === "number") {
                  return (
                    <div key={field.name}>
                      {label}
                      <input
                        id={id}
                        aria-required={field.required}
                        aria-describedby={describedBy}
                        type="number"
                        step={field.step ?? "any"}
                        value={typeof value === "number" ? value : ""}
                        onChange={(event) => {
                          if (event.target.value === "") {
                            updateArgument(field.name, undefined);
                            return;
                          }
                          const number = Number(event.target.value);
                          if (Number.isFinite(number)) {
                            updateArgument(field.name, number);
                          }
                        }}
                        className={inputClass}
                      />
                      {description}
                    </div>
                  );
                }

                return (
                  <div key={field.name}>
                    {label}
                    <input
                      id={id}
                      aria-required={field.required}
                      aria-describedby={describedBy}
                      type="text"
                      value={typeof value === "string" ? value : ""}
                      onChange={(event) =>
                        updateArgument(field.name, event.target.value)
                      }
                      className={inputClass}
                    />
                    {description}
                  </div>
                );
              })}
            </div>
          )}

          {fields.length > 0 && (
            <button
              type="button"
              aria-expanded={jsonMode}
              aria-controls={editorId}
              onClick={() => {
                if (!jsonMode) setJsonDraft(JSON.stringify(args, null, 2));
                setJsonMode((current) => !current);
                setJsonError(null);
              }}
              className="text-[10px] text-slate-400 underline underline-offset-2
                hover:text-slate-200 focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-z8-500"
            >
              {jsonMode ? "Use schema fields" : "Edit arguments as JSON"}
            </button>
          )}

          <div id={editorId} className="space-y-1" hidden={!showJsonEditor}>
            {!fields.length && (
              <p className="text-[10px] text-slate-500">
                {selectedDefinition
                  ? "This tool has no declared input fields. Enter arguments as JSON."
                  : "Fetch the tool list to load its schema. You can still enter arguments as JSON."}
              </p>
            )}
            <span
              id={`${editorId}-label`}
              className="text-[10px] font-medium text-slate-400 block"
            >
              Arguments JSON
            </span>
            <CodeEditor
              ariaLabel="MCP arguments JSON"
              code={jsonDraft}
              language={codeLanguage}
              onCodeChange={handleJsonChange}
              onLanguageChange={setCodeLanguage}
              minHeight={`${(argumentsDescriptor?.rows ?? 6) * 18}px`}
              maxHeight="240px"
              placeholder={String(argumentsDescriptor?.placeholder ?? "{}")}
            />
            {jsonError && (
              <p role="alert" className="text-[10px] text-red-400">
                {jsonError}
              </p>
            )}
          </div>
        </fieldset>
      )}
    </div>
  );
}
