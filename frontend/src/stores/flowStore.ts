import { type SaveFlowRequest, flowsApi } from "@/api/flows";
import { type FlowConflict, FlowConflictSchema } from "@/lib/schemas";
import type { NodeStatus, Z8NodeData } from "@/types/flow";
import {
  type Connection,
  type Edge,
  type EdgeChange,
  type Node,
  type NodeChange,
  type XYPosition,
  addEdge,
  applyEdgeChanges,
  applyNodeChanges,
} from "@xyflow/react";
import { HTTPError } from "ky";
import { create } from "zustand";

interface FlowState {
  // Current flow metadata
  flowId: string | null;
  flowName: string;
  revision: number | null;
  saving: boolean;
  dirty: boolean;
  saveError: string | null;
  saveConflict: FlowConflict | null;
  loadError: string | null;
  /** True while the flow's public hooks are live on the server. */
  deployed: boolean;

  // React Flow state
  nodes: Node<Z8NodeData>[];
  edges: Edge[];

  // Actions
  setFlow: (
    id: string,
    name: string,
    nodes: Node<Z8NodeData>[],
    edges: Edge[],
    revision: number,
  ) => void;
  onNodesChange: (changes: NodeChange<Node<Z8NodeData>>[]) => void;
  onEdgesChange: (changes: EdgeChange[]) => void;
  onConnect: (connection: Connection) => void;
  addNode: (type: string, data: Z8NodeData, position: XYPosition) => void;
  updateNodeData: (id: string, data: Partial<Z8NodeData>) => void;
  setNodeStatus: (id: string, status: NodeStatus) => void;
  resetAllNodeStatus: () => void;
  setFlowName: (name: string) => void;
  setLoadError: (message: string | null) => void;
  setRevision: (revision: number) => void;
  setSaveConflict: (conflict: FlowConflict | null) => void;
  setSaveError: (message: string | null) => void;
  setDeployed: (deployed: boolean) => void;
  removeSelected: () => void;
  clear: () => void;
  saveFlow: (viewport: { x: number; y: number; zoom: number }) => Promise<void>;
}

let nodeIdCounter = 0;

export const useFlowStore = create<FlowState>((set, get) => ({
  flowId: null,
  revision: null,
  flowName: "Untitled Flow",
  saving: false,
  dirty: false,
  saveError: null,
  saveConflict: null,
  loadError: null,
  deployed: false,
  nodes: [],
  edges: [],

  setFlow: (id, name, nodes, edges, revision) =>
    set({
      flowId: id,
      flowName: name,
      revision,
      nodes,
      edges,
      dirty: false,
      saving: false,
      saveError: null,
      saveConflict: null,
      loadError: null,
    }),

  // React Flow reports measurements and selection as changes too (e.g. on
  // mount); only real edits should mark the flow as unsaved.
  onNodesChange: (changes) =>
    set({
      nodes: applyNodeChanges(changes, get().nodes),
      dirty:
        get().dirty ||
        changes.some((c) => c.type !== "dimensions" && c.type !== "select"),
    }),

  onEdgesChange: (changes) =>
    set({
      edges: applyEdgeChanges(changes, get().edges),
      dirty: get().dirty || changes.some((c) => c.type !== "select"),
    }),

  onConnect: (connection) =>
    set({
      edges: addEdge({ ...connection, animated: true }, get().edges),
      dirty: true,
    }),

  addNode: (_type, data, position) => {
    nodeIdCounter++;
    const id = `node_${Date.now()}_${nodeIdCounter}`;
    const newNode: Node<Z8NodeData> = {
      id,
      type: "z8node",
      position,
      data,
    };
    set({ nodes: [...get().nodes, newNode], dirty: true });
  },

  setFlowName: (name) => set({ flowName: name, dirty: true }),

  setLoadError: (message) => set({ loadError: message }),
  setRevision: (revision) => set({ revision }),
  setSaveConflict: (saveConflict) => set({ saveConflict }),
  setSaveError: (saveError) => set({ saveError }),

  setDeployed: (deployed) => set({ deployed }),

  updateNodeData: (id, data) =>
    set({
      nodes: get().nodes.map((node) =>
        node.id === id ? { ...node, data: { ...node.data, ...data } } : node,
      ),
      dirty: true,
    }),

  setNodeStatus: (id, status: NodeStatus) =>
    set({
      nodes: get().nodes.map((node) =>
        node.id === id ? { ...node, data: { ...node.data, status } } : node,
      ),
    }),

  resetAllNodeStatus: () =>
    set({
      nodes: get().nodes.map((node) => ({
        ...node,
        data: { ...node.data, status: "idle" as NodeStatus },
      })),
    }),

  removeSelected: () =>
    set({
      nodes: get().nodes.filter((n) => !n.selected),
      edges: get().edges.filter((e) => !e.selected),
      dirty: true,
    }),

  clear: () =>
    set({
      flowId: null,
      flowName: "Untitled Flow",
      revision: null,
      nodes: [],
      edges: [],
      dirty: false,
      saving: false,
      deployed: false,
      saveError: null,
      saveConflict: null,
      loadError: null,
    }),

  saveFlow: async (viewport) => {
    const { flowId, flowName, revision, nodes, edges, saving, saveConflict } =
      get();
    if (!flowId || revision === null || saving || saveConflict) return;

    set({ saving: true, saveError: null });
    try {
      const payload: SaveFlowRequest = {
        expected_revision: revision,
        name: flowName,
        canvas_nodes: nodes,
        canvas_edges: edges,
        viewport,
      };
      const response = await flowsApi.update(flowId, payload);
      set((current) => {
        if (current.flowId !== flowId) return current;
        return {
          revision: response.revision,
          dirty:
            current.nodes === nodes &&
            current.edges === edges &&
            current.flowName === flowName
              ? false
              : current.dirty,
          saveError: null,
          saveConflict: null,
        };
      });
    } catch (err) {
      if (get().flowId !== flowId) return;
      if (err instanceof HTTPError && err.response.status === 409) {
        let body: unknown;
        try {
          body = await err.response.json();
        } catch {
          body = null;
        }
        const conflict = FlowConflictSchema.safeParse(body);
        if (conflict.success) {
          set({ dirty: true, saveError: null, saveConflict: conflict.data });
          return;
        }
      }

      console.error("Save failed:", err);
      const message =
        err instanceof Error ? err.message : "Failed to save flow";
      set({ dirty: true, saveError: message });
    } finally {
      if (get().flowId === flowId) set({ saving: false });
    }
  },
}));
