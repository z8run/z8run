import { openApiApi } from "@/api/openapi";
import type { OpenApiOperation, OpenApiSpecSummary } from "@/lib/schemas";
import { HTTPError } from "ky";
import { useEffect, useState } from "react";

interface OperationSnapshot {
  operationId: string;
  method: string;
  path: string;
  parameters: { name: string; in: string; required: boolean }[];
  hasBody: boolean;
}

interface OpenApiOperationPickerProps {
  baseUrl: string;
  operation: unknown;
  params: unknown;
  onSelect: (change: {
    operation: OperationSnapshot | "";
    baseUrl?: string;
    params: Record<string, string>;
  }) => void;
  onBaseUrlChange: (baseUrl: string) => void;
  onParamsChange: (params: Record<string, string>) => void;
}

const inputClass = `w-full bg-slate-800 border border-slate-700 rounded-md px-3 py-1.5
  text-xs text-slate-200 font-mono focus:outline-none focus:border-z8-500 transition-colors`;
const selectClass = `w-full bg-slate-800 border border-slate-700 rounded-md px-3 py-1.5
  text-xs text-slate-200 focus:outline-none focus:border-z8-500 transition-colors`;
const buttonClass = `shrink-0 rounded-md border border-slate-600 px-2 py-1.5 text-xs text-slate-300
  hover:bg-slate-700 focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-z8-500
  disabled:cursor-not-allowed disabled:opacity-50`;

const YAML_RE = /^\s*(openapi|swagger):/;

function asRecord(value: unknown): Record<string, unknown> {
  return typeof value === "object" && value !== null && !Array.isArray(value)
    ? (value as Record<string, unknown>)
    : {};
}

async function readError(error: unknown, fallback: string): Promise<string> {
  if (error instanceof HTTPError) {
    try {
      const body = asRecord(await error.response.clone().json());
      if (typeof body.error === "string") return body.error;
    } catch {
      // Status-only message below.
    }
    return `${fallback} (HTTP ${error.response.status})`;
  }
  return fallback;
}

const opKey = (op: { method: string; path: string; operationId: string }) =>
  `${op.method} ${op.path} ${op.operationId}`;

function snapshot(op: OpenApiOperation): OperationSnapshot {
  return {
    operationId: op.operationId,
    method: op.method,
    path: op.path,
    parameters: op.parameters.map((p) => ({
      name: p.name,
      in: p.location,
      required: p.required,
    })),
    hasBody: op.requestBody != null,
  };
}

export function OpenApiOperationPicker({
  baseUrl,
  operation,
  params,
  onSelect,
  onBaseUrlChange,
  onParamsChange,
}: OpenApiOperationPickerProps) {
  const [specId, setSpecId] = useState("");
  const [specs, setSpecs] = useState<OpenApiSpecSummary[]>([]);
  const [operations, setOperations] = useState<OpenApiOperation[]>([]);
  const [servers, setServers] = useState<string[]>([]);
  const [error, setError] = useState<string | null>(null);
  const [loading, setLoading] = useState(false);
  const [importing, setImporting] = useState(false);
  const [importName, setImportName] = useState("");
  const [importText, setImportText] = useState("");
  const [importError, setImportError] = useState<string | null>(null);

  const selected = asRecord(operation);
  const selectedKey =
    typeof selected.operationId === "string"
      ? opKey(selected as { method: string; path: string; operationId: string })
      : "";
  const snapshotParams = Array.isArray(selected.parameters)
    ? (selected.parameters as { name: string; in: string; required: boolean }[])
    : [];
  const paramValues = asRecord(params);

  const loadSpecs = async () => {
    try {
      setSpecs(await openApiApi.list());
    } catch (err) {
      setError(await readError(err, "Could not load the spec library."));
    }
  };

  // biome-ignore lint/correctness/useExhaustiveDependencies: load once on mount
  useEffect(() => {
    void loadSpecs();
  }, []);

  useEffect(() => {
    if (!specId) {
      setOperations([]);
      setServers([]);
      return;
    }
    let stale = false;
    setLoading(true);
    setError(null);
    openApiApi
      .operations(specId)
      .then((r) => {
        if (stale) return;
        setOperations(r.operations);
        setServers(r.servers);
      })
      .catch(async (err) => {
        if (stale) return;
        setOperations([]);
        setError(await readError(err, "Could not load operations."));
      })
      .finally(() => {
        if (!stale) setLoading(false);
      });
    return () => {
      stale = true;
    };
  }, [specId]);

  const pickOperation = (key: string) => {
    const op = operations.find((o) => opKey(o) === key);
    if (!op) {
      onSelect({ operation: "", params: {} });
      return;
    }
    onSelect({
      operation: snapshot(op),
      baseUrl: baseUrl === "" && servers[0] ? servers[0] : undefined,
      params: {},
    });
  };

  const doImport = async () => {
    const name = importName.trim();
    if (!name || name.length > 100) {
      setImportError("Enter a name (1–100 characters).");
      return;
    }
    if (YAML_RE.test(importText)) {
      setImportError("Convert YAML to JSON first");
      return;
    }
    let spec: unknown;
    try {
      spec = JSON.parse(importText);
    } catch {
      setImportError("The spec is not valid JSON.");
      return;
    }
    if (typeof spec !== "object" || spec === null || Array.isArray(spec)) {
      setImportError("The spec must be a JSON object.");
      return;
    }
    setImportError(null);
    try {
      const created = await openApiApi.create(
        name,
        spec as Record<string, unknown>,
      );
      await loadSpecs();
      setImporting(false);
      setImportName("");
      setImportText("");
      setSpecId(created.id);
    } catch (err) {
      setImportError(await readError(err, "Import failed."));
    }
  };

  const onFile = async (file: File | undefined) => {
    if (!file) return;
    if (file.size > 2 * 1024 * 1024) {
      setImportError("The file is larger than 2 MiB.");
      return;
    }
    const text = await file.text();
    setImportText(text);
    if (!importName) setImportName(file.name.replace(/\.json$/i, ""));
    setImportError(YAML_RE.test(text) ? "Convert YAML to JSON first" : null);
  };

  const savedOpMissing =
    selectedKey !== "" && !operations.some((o) => opKey(o) === selectedKey);

  return (
    <div className="space-y-2" aria-busy={loading}>
      <div className="flex items-center gap-2">
        <select
          aria-label="OpenAPI spec"
          value={specId}
          onChange={(e) => setSpecId(e.target.value)}
          className={`${selectClass} min-w-0 flex-1`}
        >
          <option value="">Select a spec</option>
          {specs.map((s) => (
            <option key={s.id} value={s.id}>
              {s.name}
              {s.title && s.title !== s.name ? ` — ${s.title}` : ""}
            </option>
          ))}
        </select>
        <button
          type="button"
          className={buttonClass}
          onClick={() => setImporting((v) => !v)}
          aria-expanded={importing}
        >
          Import spec
        </button>
      </div>

      {importing && (
        <fieldset className="space-y-2 border border-slate-700 rounded-md p-2">
          <legend className="text-[10px] font-medium text-slate-400 px-1">
            Import OpenAPI 3.x JSON
          </legend>
          <input
            aria-label="Spec name"
            placeholder="Spec name"
            value={importName}
            onChange={(e) => setImportName(e.target.value)}
            className={inputClass}
          />
          <input
            aria-label="Spec JSON file"
            type="file"
            accept=".json,application/json"
            onChange={(e) => void onFile(e.target.files?.[0])}
            className="text-[10px] text-slate-400"
          />
          <textarea
            aria-label="Spec JSON"
            placeholder="Paste OpenAPI JSON"
            value={importText}
            onChange={(e) => setImportText(e.target.value)}
            rows={6}
            spellCheck={false}
            className={inputClass}
          />
          {importError && (
            <p role="alert" className="text-[10px] text-red-400">
              {importError}
            </p>
          )}
          <div className="flex gap-2">
            <button
              type="button"
              className={buttonClass}
              onClick={() => void doImport()}
            >
              Import
            </button>
            <button
              type="button"
              className={buttonClass}
              onClick={() => setImporting(false)}
            >
              Cancel
            </button>
          </div>
        </fieldset>
      )}

      {error && (
        <p role="alert" className="text-[10px] text-red-400">
          {error}
        </p>
      )}

      <select
        aria-label="OpenAPI operation"
        value={selectedKey}
        onChange={(e) => pickOperation(e.target.value)}
        disabled={!specId && selectedKey === ""}
        className={selectClass}
      >
        <option value="">Select an operation</option>
        {savedOpMissing && (
          <option value={selectedKey}>
            Saved: {String(selected.method)} {String(selected.path)}
          </option>
        )}
        {operations.map((o) => (
          <option key={opKey(o)} value={opKey(o)}>
            {o.method} {o.path} — {o.operationId}
          </option>
        ))}
      </select>

      <div>
        <label
          htmlFor="openapi-base-url"
          className="text-[10px] font-medium text-slate-400 block mb-1"
        >
          Server URL
        </label>
        <input
          id="openapi-base-url"
          type="text"
          value={baseUrl}
          list="openapi-servers"
          onChange={(e) => onBaseUrlChange(e.target.value)}
          placeholder="https://api.example.com"
          className={inputClass}
        />
        <datalist id="openapi-servers">
          {servers.map((s) => (
            <option key={s} value={s} />
          ))}
        </datalist>
      </div>

      {snapshotParams.length > 0 && (
        <fieldset className="space-y-2 border-t border-slate-700 pt-2">
          <legend className="text-[10px] font-medium text-slate-400 px-1">
            Parameters
          </legend>
          <p className="text-[10px] text-slate-500">
            Values support{" "}
            <code className="font-mono text-slate-300">{"{path}"}</code>{" "}
            templates from the input payload.
          </p>
          {snapshotParams.map((p, i) => {
            const id = `openapi-param-${i}`;
            const value = Object.hasOwn(paramValues, p.name)
              ? paramValues[p.name]
              : "";
            return (
              <div key={`${p.in}:${p.name}`}>
                <label
                  htmlFor={id}
                  className="text-[10px] font-medium text-slate-400 block mb-1"
                >
                  {p.name}
                  <span className="ml-1 text-slate-500">
                    {p.in}
                    {p.required ? " · Required" : ""}
                  </span>
                </label>
                <input
                  id={id}
                  type="text"
                  aria-required={p.required}
                  value={typeof value === "string" ? value : String(value)}
                  onChange={(e) => {
                    const next = { ...paramValues, [p.name]: e.target.value };
                    if (e.target.value === "") delete next[p.name];
                    onParamsChange(next as Record<string, string>);
                  }}
                  className={inputClass}
                />
              </div>
            );
          })}
        </fieldset>
      )}
    </div>
  );
}
