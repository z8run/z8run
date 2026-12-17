import { describe, expect, it } from "vitest";
import { StartFlowResponseSchema } from "./schemas";

describe("flowQueue", () => {
  it("accepts queued starts with their durable trace ID", () => {
    const result = StartFlowResponseSchema.safeParse({
      flow_id: "flow-1",
      trace_id: "job-1",
      status: "queued",
      node_map: {},
    });

    expect(result).toMatchObject({
      success: true,
      data: { flow_id: "flow-1", trace_id: "job-1", status: "queued" },
    });
  });

  it("rejects queued starts without a trace ID", () => {
    const result = StartFlowResponseSchema.safeParse({
      flow_id: "flow-1",
      status: "queued",
      node_map: {},
    });

    expect(result.success).toBe(false);
    if (result.success) return;
    expect(result.error.issues).toContainEqual(
      expect.objectContaining({ path: ["trace_id"] }),
    );
  });
});
