import { describe, expect, it } from "vitest";
import {
  MAX_SCRIPT_FIELDS,
  MAX_SCRIPT_SOURCE_BYTES,
  isScriptParameterValueTypeValid,
  isValidScriptEnvName,
  isVaultReference,
  scriptSourceByteLength,
} from "./scriptValidation";

describe("script input validation", () => {
  it("accepts only safe uppercase environment names and workspace vault refs", () => {
    expect(isValidScriptEnvName("API_TOKEN_2")).toBe(true);
    expect(isValidScriptEnvName("api_token")).toBe(false);
    expect(isValidScriptEnvName("PATH")).toBe(false);
    expect(isValidScriptEnvName("LD_PRELOAD")).toBe(false);
    expect(isVaultReference("vault:service-token")).toBe(true);
    expect(isVaultReference("vault:")).toBe(false);
    expect(isVaultReference("plain-secret")).toBe(false);
    expect(isVaultReference("vault:__integrations/connector/token")).toBe(
      false,
    );
  });

  it("matches scalar parameters and exact input templates", () => {
    expect(isScriptParameterValueTypeValid("string", "{payload.name}")).toBe(
      true,
    );
    expect(isScriptParameterValueTypeValid("text", "nightly")).toBe(true);
    expect(isScriptParameterValueTypeValid("string", 42)).toBe(false);
    expect(isScriptParameterValueTypeValid("number", 42)).toBe(true);
    expect(isScriptParameterValueTypeValid("number", "{payload.count}")).toBe(
      true,
    );
    expect(isScriptParameterValueTypeValid("number", "42")).toBe(false);
    expect(isScriptParameterValueTypeValid("number", "{{payload.count}}")).toBe(
      false,
    );
    expect(isScriptParameterValueTypeValid("boolean", false)).toBe(true);
    expect(isScriptParameterValueTypeValid("boolean", "true")).toBe(false);
    expect(
      isScriptParameterValueTypeValid("boolean", "{payload.enabled}"),
    ).toBe(true);
  });

  it("measures UTF-8 source bytes against the runtime limit", () => {
    expect(MAX_SCRIPT_FIELDS).toBe(32);
    expect(MAX_SCRIPT_SOURCE_BYTES).toBe(65_536);
    expect(scriptSourceByteLength("é")).toBe(2);
    expect(scriptSourceByteLength("x".repeat(MAX_SCRIPT_SOURCE_BYTES))).toBe(
      MAX_SCRIPT_SOURCE_BYTES,
    );
  });
});
