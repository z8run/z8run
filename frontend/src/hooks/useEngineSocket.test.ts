import { useEngineStore } from "@/hooks/useEngineSocket";
import { useFlowStore } from "@/stores/flowStore";
import type { Z8NodeData } from "@/types/flow";
import type { Node } from "@xyflow/react";
import { afterEach, describe, expect, it, vi } from "vitest";

const initialEngineState = useEngineStore.getState();
const initialFlowState = useFlowStore.getState();

afterEach(() => {
  useEngineStore.setState(initialEngineState, true);
  useFlowStore.setState(initialFlowState, true);
});

describe("external execution status", () => {
  it("shows waiting state until the external call resolves", () => {
    const canvasId = "canvas-node";
    const engineNodeId = "engine-node";
    const node: Node<Z8NodeData> = {
      id: canvasId,
      type: "z8node",
      position: { x: 0, y: 0 },
      data: {
        label: "Flyte task",
        type: "flyte2",
        category: "process",
        icon: "Plug",
        config: {},
        status: "idle",
        inputs: [],
        outputs: [],
      },
    };
    useFlowStore.setState({ nodes: [node] });
    useEngineStore.setState({ nodeMap: { [engineNodeId]: canvasId } });

    useEngineStore.getState().addLog({
      type: "node_waiting_external",
      node_id: engineNodeId,
    });
    expect(useFlowStore.getState().nodes[0]?.data.status).toBe(
      "waiting_external",
    );

    useEngineStore.getState().addLog({
      type: "node_external_resolved",
      node_id: engineNodeId,
    });
    expect(useFlowStore.getState().nodes[0]?.data.status).toBe("success");
  });

  it("clears running state when a queued external job is stopped", () => {
    vi.useFakeTimers();
    try {
      useEngineStore.setState({ running: true });
      useEngineStore.getState().addLog({
        type: "flow_queue_stopped",
        flow_id: "flow-1",
      });
      expect(useEngineStore.getState().running).toBe(false);
    } finally {
      vi.runOnlyPendingTimers();
      vi.useRealTimers();
    }
  });
});
