export const MAX_SCRIPT_FIELDS = 32;
export const MAX_SCRIPT_SOURCE_BYTES = 64 * 1024;

const RESERVED_SCRIPT_ENV_NAMES: Record<string, true> = {
  PATH: true,
  HOME: true,
  TMPDIR: true,
  UV_CACHE_DIR: true,
  PYTHONPATH: true,
  PYTHONHOME: true,
  PYTHONSTARTUP: true,
  PYTHONINSPECT: true,
  BASH_ENV: true,
  ENV: true,
  IFS: true,
  LD_PRELOAD: true,
  LD_LIBRARY_PATH: true,
  DENO_DIR: true,
  NODE_OPTIONS: true,
};

export function isValidScriptEnvName(name: string): boolean {
  return (
    /^[A-Z][A-Z0-9_]*$/.test(name) &&
    !Object.hasOwn(RESERVED_SCRIPT_ENV_NAMES, name)
  );
}

export function isVaultReference(value: unknown): value is string {
  return (
    typeof value === "string" &&
    value.startsWith("vault:") &&
    value.length > 6 &&
    !value.startsWith("vault:__integrations/")
  );
}

function isExactScriptTemplate(value: string): boolean {
  const expression =
    value.startsWith("{") && value.endsWith("}") ? value.slice(1, -1) : "";
  return (
    expression.trim() !== "" &&
    !expression.includes("{") &&
    !expression.includes("}")
  );
}

export function isScriptParameterValueTypeValid(
  type: string,
  value: unknown,
): boolean {
  if (type === "string" || type === "text") return typeof value === "string";
  if (type === "number") {
    return (
      (typeof value === "number" && Number.isFinite(value)) ||
      (typeof value === "string" && isExactScriptTemplate(value))
    );
  }
  if (type === "boolean") {
    return (
      typeof value === "boolean" ||
      (typeof value === "string" && isExactScriptTemplate(value))
    );
  }
  return false;
}

export function scriptSourceByteLength(source: string): number {
  return new TextEncoder().encode(source).byteLength;
}
