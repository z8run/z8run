import { flowsApi } from "@/api/flows";
import { Header } from "@/components/layout/Header";
import { useEngineSocket, useEngineStore } from "@/hooks/useEngineSocket";
import { canEdit } from "@/lib/returnTo";
import { useAuthStore } from "@/stores/authStore";
import { useFlowStore } from "@/stores/flowStore";
import { findNodeDefinition, usePluginStore } from "@/stores/pluginStore";
import { useUIStore } from "@/stores/uiStore";
import type { Z8NodeData } from "@/types/flow";
import {
  type Edge,
  type Node,
  ReactFlowProvider,
  useReactFlow,
} from "@xyflow/react";
import { HTTPError } from "ky";
import { useCallback, useEffect, useRef } from "react";
import { useParams } from "react-router-dom";
import { FlowCanvas } from "./canvas/FlowCanvas";
import { ConfigPanel } from "./panels/ConfigPanel";
import { ExecutionLog } from "./panels/ExecutionLog";
import { NodePalette } from "./toolbar/NodePalette";

/** Inner component that has access to ReactFlow context for Ctrl+S */
function EditorInner() {
  const { id } = useParams<{ id: string }>();
  const setFlow = useFlowStore((s) => s.setFlow);
  const setLoadError = useFlowStore((s) => s.setLoadError);
  const activeWorkspaceId = useAuthStore((s) => s.user?.active_workspace_id);
  const editable = canEdit(useAuthStore((s) => s.user?.workspace_role));
  const lastWorkspaceId = useRef(activeWorkspaceId);
  const saveFlow = useFlowStore((s) => s.saveFlow);
  const sidebarOpen = useUIStore((s) => s.sidebarOpen);
  const reactFlow = useReactFlow();
  const sendPresence = useEngineSocket();
  const wsConnected = useEngineStore((state) => state.connected);

  // Load flow from backend (including saved canvas state). Plugin nodes are
  // loaded first so saved plugin nodes can be enriched like built-ins.
  // Enrich nodes with inputs/outputs from the node definitions if missing
  useEffect(() => {
    if (!id) return;
    const allowDeepLinkSwitch = lastWorkspaceId.current === activeWorkspaceId;
    lastWorkspaceId.current = activeWorkspaceId;
    let cancelled = false;
    usePluginStore
      .getState()
      .load()
      .then(() => flowsApi.get(id))
      .then((flow) => {
        if (cancelled) return;
        const rawNodes = (flow.canvas_nodes ?? []) as Node<Z8NodeData>[];
        const nodes = rawNodes.map((node) => {
          const data = node.data;
          const nodeType =
            data.type ?? ((data as Record<string, unknown>).nodeType as string);
          // If inputs/outputs are missing, look them up from the definitions
          if (nodeType && (!data.inputs?.length || !data.outputs?.length)) {
            const def = findNodeDefinition(nodeType);
            if (def) {
              return {
                ...node,
                data: {
                  ...data,
                  inputs: data.inputs?.length ? data.inputs : def.inputs,
                  outputs: data.outputs?.length ? data.outputs : def.outputs,
                  category: data.category ?? def.category,
                  icon: data.icon ?? def.icon,
                },
              };
            }
          }
          return node;
        });
        const edges = (flow.canvas_edges ?? []) as Edge[];
        setFlow(flow.id, flow.name, nodes, edges, flow.revision);
        useFlowStore.getState().setDeployed(flow.deployed === true);
      })
      .catch(async (err: unknown) => {
        if (cancelled) return;
        // A deep link opened under the current workspace can switch to a
        // member workspace. A manual selector change must not be undone.
        if (
          allowDeepLinkSwitch &&
          err instanceof HTTPError &&
          err.response.status === 404
        ) {
          try {
            if (await useAuthStore.getState().switchForFlow(id)) {
              window.location.reload();
              return;
            }
          } catch {
            // not a member: keep the original 404
          }
        }
        // A malformed flow response (e.g. failed runtime validation) or a
        // network failure lands here. Log it and surface via loadError instead
        // of leaving the editor silently stuck on an empty canvas.
        console.error("Failed to load flow:", err);
        const message =
          err instanceof Error ? err.message : "Failed to load flow";
        setLoadError(message);
      });
    return () => {
      cancelled = true;
    };
  }, [activeWorkspaceId, id, setFlow, setLoadError]);
  useEffect(() => {
    if (!id || !wsConnected) return;
    sendPresence("join", id);
    return () => sendPresence("leave", id);
  }, [id, sendPresence, wsConnected]);

  // Ctrl+S / Cmd+S keyboard shortcut
  const handleKeyDown = useCallback(
    (e: KeyboardEvent) => {
      if ((e.metaKey || e.ctrlKey) && e.key === "s") {
        e.preventDefault();
        const { dirty } = useFlowStore.getState();
        if (dirty && canEdit(useAuthStore.getState().user?.workspace_role)) {
          saveFlow(reactFlow.getViewport());
        }
      }
    },
    [saveFlow, reactFlow],
  );

  useEffect(() => {
    window.addEventListener("keydown", handleKeyDown);
    return () => window.removeEventListener("keydown", handleKeyDown);
  }, [handleKeyDown]);

  return (
    <div className="h-screen flex flex-col">
      <Header />
      <div className="flex flex-1 overflow-hidden">
        {sidebarOpen && editable ? <NodePalette /> : null}
        <div className="flex-1 flex flex-col">
          <FlowCanvas />
          <ExecutionLog />
        </div>
        {editable ? <ConfigPanel /> : null}
      </div>
    </div>
  );
}

export function EditorPage() {
  return (
    <ReactFlowProvider>
      <EditorInner />
    </ReactFlowProvider>
  );
}
