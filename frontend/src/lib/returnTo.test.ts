import { describe, expect, it } from "vitest";
import { safeReturnTo } from "./returnTo";

describe("safeReturnTo", () => {
  it("accepts invite links with a well-formed token only", () => {
    const ok = `/invite/z8inv_${"A".repeat(43)}`;
    expect(safeReturnTo(ok)).toBe(ok);
    expect(safeReturnTo("/invite/../x")).toBeNull();
    expect(safeReturnTo("/invite/z8inv_short")).toBeNull();
    expect(safeReturnTo("//evil.test")).toBeNull();
  });
});
