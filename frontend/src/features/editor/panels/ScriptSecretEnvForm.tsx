import { VaultCredentialField } from "@/components/ui/VaultCredentialField";
import {
  MAX_SCRIPT_FIELDS,
  isValidScriptEnvName,
  isVaultReference,
} from "@/lib/scriptValidation";
import { Plus, Trash2 } from "lucide-react";
import { useEffect, useId, useRef, useState } from "react";

const inputClass = `w-full bg-slate-800 border border-slate-700 rounded-md px-3 py-1.5
  text-xs text-slate-200 font-mono focus:outline-none focus:border-z8-500 transition-colors`;

type ScriptSecretEnvFormProps = {
  value: unknown;
  onChange: (secretEnv: Record<string, unknown>) => void;
};

type SecretRow = {
  id: string;
  name: string;
  reference: unknown;
};

function asRecord(value: unknown): Record<string, unknown> {
  return typeof value === "object" && value !== null && !Array.isArray(value)
    ? (value as Record<string, unknown>)
    : {};
}

export function ScriptSecretEnvForm({
  value,
  onChange,
}: ScriptSecretEnvFormProps) {
  const id = useId().replaceAll(":", "");
  const nextRowId = useRef(0);
  const [rows, setRows] = useState<SecretRow[]>(() =>
    Object.entries(asRecord(value)).map(([name, reference]) => ({
      id: `${id}-${nextRowId.current++}`,
      name,
      reference,
    })),
  );
  const rowsRef = useRef(rows);

  useEffect(() => {
    const currentByName = new Map(
      rowsRef.current.map((row) => [row.name, row]),
    );
    const next = Object.entries(asRecord(value)).map(([name, reference]) => {
      const current = currentByName.get(name);
      return current
        ? { ...current, name, reference }
        : { id: `${id}-${nextRowId.current++}`, name, reference };
    });
    rowsRef.current = next;
    setRows(next);
  }, [id, value]);

  const commitRows = (next: SecretRow[]) => {
    rowsRef.current = next;
    setRows(next);
    onChange(
      Object.fromEntries(next.map(({ name, reference }) => [name, reference])),
    );
  };

  const addSecret = () => {
    const names = new Set(rowsRef.current.map((row) => row.name));
    let index = 1;
    while (names.has(`SCRIPT_SECRET_${index}`)) index += 1;
    commitRows([
      ...rowsRef.current,
      {
        id: `${id}-${nextRowId.current++}`,
        name: `SCRIPT_SECRET_${index}`,
        reference: "",
      },
    ]);
  };

  return (
    <div className="space-y-2">
      <p className="text-[10px] leading-relaxed text-slate-500">
        Choose workspace vault credentials. Only selected values are injected
        into the isolated script job.
      </p>
      {rows.length >= MAX_SCRIPT_FIELDS && (
        <p
          role={rows.length > MAX_SCRIPT_FIELDS ? "alert" : undefined}
          className="text-[10px] text-red-400"
        >
          Script jobs support at most {MAX_SCRIPT_FIELDS} secrets.
        </p>
      )}
      {rows.map((row, index) => {
        const envNameId = `${id}-env-${index}`;
        const envName = `script secret ${row.name || index + 1}`;
        const validName = isValidScriptEnvName(row.name);
        const validReference = isVaultReference(row.reference);
        return (
          <div
            key={row.id}
            className="rounded-md border border-slate-700 p-2.5 space-y-2"
          >
            <div className="flex items-end gap-2">
              <div className="min-w-0 flex-1">
                <label
                  htmlFor={envNameId}
                  className="text-[10px] font-medium text-slate-400 block mb-1"
                >
                  Environment name
                </label>
                <input
                  id={envNameId}
                  type="text"
                  value={row.name}
                  onChange={(event) => {
                    const name = event.target.value;
                    if (
                      name !== row.name &&
                      rowsRef.current.some(
                        (candidate) =>
                          candidate.id !== row.id && candidate.name === name,
                      )
                    ) {
                      return;
                    }
                    commitRows(
                      rowsRef.current.map((candidate) =>
                        candidate.id === row.id
                          ? { ...candidate, name }
                          : candidate,
                      ),
                    );
                  }}
                  pattern="[A-Z][A-Z0-9_]*"
                  spellCheck={false}
                  className={inputClass}
                  aria-describedby={`${envNameId}-hint`}
                  aria-invalid={!validName}
                />
                <p
                  id={`${envNameId}-hint`}
                  role={validName ? undefined : "alert"}
                  className={
                    validName
                      ? "mt-1 text-[10px] text-slate-500"
                      : "mt-1 text-[10px] text-red-400"
                  }
                >
                  {validName
                    ? "Uppercase letters, digits, and underscores; reserved runtime names are blocked."
                    : "Use a valid, non-reserved environment name such as API_TOKEN."}
                </p>
              </div>
              <button
                type="button"
                onClick={() =>
                  commitRows(
                    rowsRef.current.filter(
                      (candidate) => candidate.id !== row.id,
                    ),
                  )
                }
                aria-label={`Remove ${envName}`}
                className="min-h-8 min-w-8 flex items-center justify-center rounded-md
                  text-slate-500 hover:bg-slate-800 hover:text-red-300 focus-visible:outline-none
                  focus-visible:ring-2 focus-visible:ring-z8-500"
              >
                <Trash2 size={13} aria-hidden="true" />
              </button>
            </div>
            <div>
              <span className="text-[10px] font-medium text-slate-400 block mb-1">
                Vault credential
              </span>
              <VaultCredentialField
                value={isVaultReference(row.reference) ? row.reference : ""}
                onChange={(reference) =>
                  commitRows(
                    rowsRef.current.map((candidate) =>
                      candidate.id === row.id
                        ? { ...candidate, reference }
                        : candidate,
                    ),
                  )
                }
                placeholder="Select a workspace credential"
                suggestedKeyName={row.name.toLowerCase().replaceAll("_", "-")}
                ariaLabel={`Vault credential for ${envName}`}
                vaultOnly
              />
              {!validReference && (
                <p role="alert" className="mt-1 text-[10px] text-red-400">
                  Choose a non-reserved workspace vault credential.
                </p>
              )}
            </div>
          </div>
        );
      })}
      <button
        type="button"
        onClick={addSecret}
        disabled={rows.length >= MAX_SCRIPT_FIELDS}
        className="min-h-9 w-full flex items-center justify-center gap-1.5 rounded-md
          border border-dashed border-slate-700 text-[11px] text-slate-400 hover:border-slate-600
          hover:bg-slate-800/60 hover:text-slate-200 focus-visible:outline-none
          focus-visible:ring-2 focus-visible:ring-z8-500 disabled:cursor-not-allowed disabled:opacity-50"
      >
        <Plus size={13} aria-hidden="true" />
        Add secret
      </button>
    </div>
  );
}
