import { flowsApi } from "@/api/flows";
import { HTTPError } from "ky";
import { beforeEach, describe, expect, it, vi } from "vitest";
import { useFlowStore } from "./flowStore";

vi.mock("@/api/flows", () => ({ flowsApi: { update: vi.fn() } }));

describe("flow revision saves", () => {
  beforeEach(() => {
    vi.mocked(flowsApi.update).mockReset();
    useFlowStore.setState({
      flowId: "flow-id",
      flowName: "Flow",
      revision: 1,
      nodes: [],
      edges: [],
      dirty: true,
      saving: false,
      saveError: null,
      saveConflict: null,
    });
  });

  it("sends the loaded revision and advances it after a save", async () => {
    vi.mocked(flowsApi.update).mockResolvedValue({
      id: "flow-id",
      name: "Flow",
      status: "idle",
      updated_at: "2026-12-17T00:00:00Z",
      revision: 2,
    });

    await useFlowStore.getState().saveFlow({ x: 0, y: 0, zoom: 1 });

    expect(flowsApi.update).toHaveBeenCalledWith(
      "flow-id",
      expect.objectContaining({ expected_revision: 1 }),
    );
    expect(useFlowStore.getState()).toMatchObject({
      revision: 2,
      dirty: false,
    });
  });

  it("keeps edits dirty and exposes a 409 conflict", async () => {
    const updatedBy = "018f8d7e-8b4a-7c11-9ab2-123456789abc";
    const response = new Response(
      JSON.stringify({
        error: "Flow was changed by someone else",
        current_revision: 2,
        updated_by: updatedBy,
      }),
      { status: 409, headers: { "content-type": "application/json" } },
    );
    vi.mocked(flowsApi.update).mockRejectedValue(
      new HTTPError(
        response,
        new Request("http://localhost/flows/flow-id"),
        {} as never,
      ),
    );

    await useFlowStore.getState().saveFlow({ x: 0, y: 0, zoom: 1 });

    expect(useFlowStore.getState()).toMatchObject({
      dirty: true,
      revision: 1,
      saveError: null,
      saveConflict: {
        error: "Flow was changed by someone else",
        current_revision: 2,
        updated_by: updatedBy,
      },
    });
  });
});
