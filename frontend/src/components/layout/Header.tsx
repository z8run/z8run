import { flowsApi } from "@/api/flows";
import { ConfirmDialog } from "@/components/ui/ConfirmDialog";
import { useEngineStore } from "@/hooks/useEngineSocket";
import { canEdit } from "@/lib/returnTo";
import type { EngineEvent, FlowPresenceUser } from "@/lib/schemas";
import { useAuthStore } from "@/stores/authStore";
import { useFlowStore } from "@/stores/flowStore";
import { usePresenceStore } from "@/stores/presenceStore";
import { useReactFlow } from "@xyflow/react";
import {
  AlertTriangle,
  Check,
  ChevronLeft,
  Loader2,
  Play,
  Save,
  Square,
} from "lucide-react";
import { useCallback, useEffect, useRef, useState } from "react";
import { Link } from "react-router-dom";
import { WorkspaceSelector } from "./WorkspaceSelector";

const EMPTY_PRESENCE_USERS: FlowPresenceUser[] = [];

function userInitials(username: string): string {
  const parts = username
    .trim()
    .split(/[\s._-]+/)
    .filter(Boolean);
  return (
    parts.length > 1
      ? `${parts[0]?.[0] ?? ""}${parts.at(-1)?.[0] ?? ""}`
      : username.slice(0, 2)
  ).toUpperCase();
}

function hasPendingFlowJob(
  logs: readonly { event: EngineEvent }[],
  flowId: string | null,
): boolean {
  if (!flowId) return false;
  return logs.some((entry, index) => {
    const event = entry.event;
    if (
      event.type !== "flow_queued" ||
      event.flow_id !== flowId ||
      !event.trace_id
    ) {
      return false;
    }
    return !logs.some((later, laterIndex) => {
      const laterEvent = later.event;
      if (laterEvent.flow_id !== flowId) return false;
      if (laterEvent.type === "flow_queue_stopped" && laterIndex > index)
        return true;
      return (
        laterEvent.trace_id === event.trace_id &&
        [
          "flow_started",
          "flow_completed",
          "flow_error",
          "flow_stopped",
        ].includes(laterEvent.type)
      );
    });
  });
}

export function Header() {
  const flowName = useFlowStore((s) => s.flowName);
  const flowId = useFlowStore((s) => s.flowId);
  const saving = useFlowStore((s) => s.saving);
  const dirty = useFlowStore((s) => s.dirty);
  const saveError = useFlowStore((s) => s.saveError);
  const loadError = useFlowStore((s) => s.loadError);
  const saveFlow = useFlowStore((s) => s.saveFlow);
  const setFlowName = useFlowStore((s) => s.setFlowName);
  const saveConflict = useFlowStore((s) => s.saveConflict);
  const setRevision = useFlowStore((s) => s.setRevision);
  const setSaveConflict = useFlowStore((s) => s.setSaveConflict);
  const setSaveError = useFlowStore((s) => s.setSaveError);
  const running = useEngineStore((s) => s.running);
  const logs = useEngineStore((s) => s.logs);
  const queued = hasPendingFlowJob(logs, flowId);
  const deployed = useFlowStore((s) => s.deployed);
  const setDeployed = useFlowStore((s) => s.setDeployed);
  // Queued executions and deployed inputs remain stoppable while idle.
  const canStop = running || deployed || queued;
  const wsConnected = useEngineStore((s) => s.connected);
  const reactFlow = useReactFlow();
  // Viewers read only; the backend enforces this regardless.
  const editable = canEdit(useAuthStore((s) => s.user?.workspace_role));
  const currentUserId = useAuthStore((s) => s.user?.id);
  const presenceUsers = usePresenceStore(
    (s) => s.usersByFlow[flowId ?? ""] ?? EMPTY_PRESENCE_USERS,
  );
  const otherEditors = presenceUsers
    .filter((user) => user.user_id !== currentUserId)
    .slice(0, 5);

  const [editing, setEditing] = useState(false);
  const [editValue, setEditValue] = useState(flowName);
  const inputRef = useRef<HTMLInputElement>(null);
  const [overwriting, setOverwriting] = useState(false);

  useEffect(() => {
    if (editing && inputRef.current) {
      inputRef.current.focus();
      inputRef.current.select();
    }
  }, [editing]);

  const handleSave = useCallback(() => {
    const viewport = reactFlow.getViewport();
    saveFlow(viewport);
  }, [reactFlow, saveFlow]);

  const dismissConflict = useCallback(() => {
    setSaveConflict(null);
    setSaveError("Your changes remain unsaved until you reload or overwrite.");
  }, [setSaveConflict, setSaveError]);

  const overwriteConflict = useCallback(async () => {
    if (!flowId || overwriting) return;
    setOverwriting(true);
    try {
      const latest = await flowsApi.get(flowId);
      if (useFlowStore.getState().flowId !== flowId) return;
      setRevision(latest.revision);
      setSaveConflict(null);
      setSaveError(null);
      await saveFlow(reactFlow.getViewport());
    } catch (err) {
      if (useFlowStore.getState().flowId === flowId) {
        setSaveError(
          err instanceof Error
            ? err.message
            : "Failed to refresh flow revision",
        );
      }
    } finally {
      setOverwriting(false);
    }
  }, [
    flowId,
    overwriting,
    reactFlow,
    saveFlow,
    setRevision,
    setSaveConflict,
    setSaveError,
  ]);

  const commitRename = () => {
    const trimmed = editValue.trim();
    if (trimmed && trimmed !== flowName) {
      setFlowName(trimmed);
    }
    setEditing(false);
  };

  return (
    <header className="h-12 bg-slate-900 border-b border-slate-700 flex items-center justify-between px-4">
      {/* Left: nav + flow name */}
      <div className="flex items-center gap-3">
        <Link
          to="/"
          className="p-1 hover:bg-slate-700 rounded transition-colors"
        >
          <ChevronLeft size={18} className="text-slate-400" />
        </Link>
        <div className="flex items-center gap-2">
          <div className="w-5 h-5 rounded bg-z8-600 flex items-center justify-center">
            <span className="text-[8px] font-bold text-white">z8</span>
          </div>
          {editing ? (
            <input
              ref={inputRef}
              value={editValue}
              onChange={(e) => setEditValue(e.target.value)}
              onBlur={commitRename}
              onKeyDown={(e) => {
                if (e.key === "Enter") commitRename();
                if (e.key === "Escape") {
                  setEditValue(flowName);
                  setEditing(false);
                }
              }}
              className="text-sm font-medium text-slate-200 bg-slate-800 border border-slate-600
                rounded px-2 py-0.5 outline-none focus:border-z8-500 w-48"
            />
          ) : (
            <span
              className="text-sm font-medium text-slate-200 cursor-pointer hover:text-white
                px-2 py-0.5 rounded hover:bg-slate-800 transition-colors"
              onDoubleClick={() => {
                if (!editable) return;
                setEditValue(flowName);
                setEditing(true);
              }}
              title={editable ? "Double-click to rename" : undefined}
            >
              {flowName}
            </span>
          )}
          {dirty && (
            <span className="text-[10px] text-amber-400 ml-1">(unsaved)</span>
          )}
        </div>
        {otherEditors.length > 0 && (
          <ul
            aria-label="Other users in this flow"
            className="flex list-none items-center -space-x-2"
          >
            {otherEditors.map((user) => (
              <li
                key={user.user_id}
                title={user.username}
                aria-label={`In this flow: ${user.username}`}
                className="flex h-6 w-6 items-center justify-center rounded-full border border-slate-900 bg-slate-700 text-[10px] font-medium text-slate-200"
              >
                {userInitials(user.username)}
              </li>
            ))}
          </ul>
        )}
        <WorkspaceSelector />

        {/* Connection status */}
        <div className="flex items-center gap-1.5 ml-4">
          <div
            className={`w-1.5 h-1.5 rounded-full ${wsConnected ? "bg-green-500" : "bg-red-500"}`}
          />
          <span className="text-[10px] text-slate-500">
            {wsConnected ? "Connected" : "Disconnected"}
          </span>
        </div>

        {deployed && (
          <span
            className="ml-2 px-1.5 py-0.5 text-[10px] font-medium rounded bg-green-900/40 text-green-400 border border-green-800"
            title="Public hooks are live. Stop to take them offline."
          >
            Deployed
          </span>
        )}
      </div>

      {/* Right: actions */}
      <div className="flex items-center gap-2">
        {loadError && (
          <div
            role="alert"
            className="flex items-center gap-1.5 max-w-xs px-2 py-1 text-xs text-red-300
              bg-red-900/20 border border-red-700 rounded-md"
            title={loadError}
          >
            <AlertTriangle
              size={14}
              className="text-red-400 flex-shrink-0"
              aria-hidden="true"
            />
            <span className="truncate">Load failed: {loadError}</span>
          </div>
        )}
        {saveError && (
          <div
            role="alert"
            className="flex items-center gap-1.5 max-w-xs px-2 py-1 text-xs text-red-300
              bg-red-900/20 border border-red-700 rounded-md"
            title={saveError}
          >
            <AlertTriangle
              size={14}
              className="text-red-400 flex-shrink-0"
              aria-hidden="true"
            />
            <span className="truncate">Save failed: {saveError}</span>
          </div>
        )}
        <button
          type="button"
          onClick={handleSave}
          disabled={!editable || saving || !dirty || saveConflict !== null}
          className={`flex items-center gap-1.5 px-3 py-1.5 text-xs rounded-md transition-colors ${
            dirty
              ? "text-white bg-blue-600 hover:bg-blue-700"
              : "text-slate-500 hover:bg-slate-700"
          } ${saving ? "opacity-60 cursor-wait" : ""} disabled:opacity-50 disabled:cursor-not-allowed`}
        >
          {saving ? (
            <Loader2 size={14} className="animate-spin" />
          ) : !dirty ? (
            <Check size={14} />
          ) : (
            <Save size={14} />
          )}
          <span>{saving ? "Saving..." : dirty ? "Save" : "Saved"}</span>
        </button>
        <button
          type="button"
          disabled={!editable || running || !flowId || saveConflict !== null}
          onClick={async () => {
            if (!flowId) return;
            // Auto-save before deploy
            if (dirty) {
              await saveFlow(reactFlow.getViewport());
              if (useFlowStore.getState().dirty) return;
            }
            try {
              // Clear old mapping so new events get queued until fresh map arrives
              useEngineStore.getState().setNodeMap({});
              const res = await flowsApi.start(flowId);
              // Hook flows stay live after deploy; run-once flows don't.
              setDeployed(
                res.status === "deployed" || res.status === "scheduled",
              );
              if (res.status === "queued" && res.trace_id) {
                useEngineStore.getState().addLog({
                  type: "flow_queued",
                  flow_id: flowId,
                  trace_id: res.trace_id,
                });
              }
              if (res.node_map) {
                useEngineStore.getState().setNodeMap(res.node_map);
              }
              // Log registered routes for visibility
              if (res.routes && res.routes.length > 0) {
                const port =
                  window.location.port === "5173"
                    ? "7700"
                    : window.location.port;
                const base = `${window.location.protocol}//${window.location.hostname}:${port}`;
                const routeList = res.routes
                  .map(
                    (r: { method: string; path: string }) =>
                      `  ${r.method} ${base}${r.path}`,
                  )
                  .join("\n");
                useEngineStore.getState().addLog({
                  type: "routes_registered",
                  flow_id: flowId,
                  routes: routeList,
                } as never);
              }
            } catch (err) {
              console.error("Deploy failed:", err);
            }
          }}
          className={`flex items-center gap-1.5 px-3 py-1.5 text-xs rounded-md transition-colors ${
            running
              ? "bg-green-800 text-green-300 cursor-wait"
              : "bg-green-600 hover:bg-green-700 text-white"
          } disabled:opacity-50 disabled:cursor-not-allowed`}
        >
          {running ? (
            <Loader2 size={14} className="animate-spin" />
          ) : (
            <Play size={14} />
          )}
          <span>{running ? "Running..." : "Deploy"}</span>
        </button>
        <button
          type="button"
          disabled={!editable || !canStop || !flowId}
          title={
            queued
              ? "Stop queued or running flow jobs"
              : deployed
                ? "Stop and take hooks or schedules offline"
                : undefined
          }
          onClick={async () => {
            if (!flowId) return;
            try {
              const wasQueued = hasPendingFlowJob(
                useEngineStore.getState().logs,
                flowId,
              );
              await flowsApi.stop(flowId);
              if (wasQueued) {
                useEngineStore.getState().addLog({
                  type: "flow_queue_stopped",
                  flow_id: flowId,
                });
              }
              setDeployed(false);
            } catch (err) {
              console.error("Stop failed:", err);
            }
          }}
          className={`flex items-center gap-1.5 px-3 py-1.5 text-xs rounded-md transition-colors ${
            canStop
              ? "text-red-300 hover:bg-red-900/30"
              : "text-slate-600 cursor-not-allowed"
          } disabled:opacity-50 disabled:cursor-not-allowed`}
        >
          <Square size={14} />
          <span>Stop</span>
        </button>
      </div>
      <ConfirmDialog
        open={saveConflict !== null}
        title="This flow was changed by someone else"
        subtitle="Your local edits are not saved."
        confirmLabel="Overwrite"
        variant="primary"
        loading={saving || overwriting}
        onConfirm={overwriteConflict}
        onCancel={dismissConflict}
      >
        <p>
          The saved flow is now at revision {saveConflict?.current_revision}.
          Reload to discard your edits, or overwrite it with this canvas.
        </p>
        <button
          type="button"
          disabled={saving || overwriting}
          onClick={() => window.location.reload()}
          className="mt-3 text-sm font-medium text-z8-400 underline underline-offset-2 hover:text-z8-300 disabled:opacity-50"
        >
          Reload
        </button>
      </ConfirmDialog>
    </header>
  );
}
