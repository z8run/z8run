import { type GroupMapping, workspacesApi } from "@/api/workspaces";
import { WorkspaceSelector } from "@/components/layout/WorkspaceSelector";
import { ConfirmDialog } from "@/components/ui/ConfirmDialog";
import { useAuthStore } from "@/stores/authStore";
import { HTTPError } from "ky";
import { Loader2, Plus, Trash2 } from "lucide-react";
import { useCallback, useEffect, useState } from "react";
import { Link } from "react-router-dom";
import { InvitesSection } from "./InvitesSection";
import { MembersSection } from "./MembersSection";

export function WorkspaceSettingsPage() {
  const user = useAuthStore((s) => s.user);
  const workspaceId = user?.active_workspace_id;
  const isOwner = user?.workspace_role === "owner";

  const [mappings, setMappings] = useState<GroupMapping[]>([]);
  const [loading, setLoading] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const [group, setGroup] = useState("");
  const [role, setRole] = useState<"editor" | "viewer">("viewer");
  const [saving, setSaving] = useState(false);
  const [deleteTarget, setDeleteTarget] = useState<GroupMapping | null>(null);

  const load = useCallback(async (id: string, isCancelled: () => boolean) => {
    setLoading(true);
    setError(null);
    try {
      const list = await workspacesApi.listGroupMappings(id);
      if (!isCancelled()) setMappings(list);
    } catch {
      if (!isCancelled()) setError("Failed to load group mappings");
    } finally {
      if (!isCancelled()) setLoading(false);
    }
  }, []);

  useEffect(() => {
    let cancelled = false;
    setMappings([]);
    if (workspaceId && isOwner) load(workspaceId, () => cancelled);
    return () => {
      cancelled = true;
    };
  }, [load, workspaceId, isOwner]);

  const add = async () => {
    if (!workspaceId || !group.trim()) return;
    setSaving(true);
    setError(null);
    try {
      const m = await workspacesApi.createGroupMapping(
        workspaceId,
        group.trim(),
        role,
      );
      setMappings((prev) => [...prev, m]);
      setGroup("");
    } catch (e) {
      setError(
        e instanceof HTTPError && e.response.status === 409
          ? "That group is already mapped in this workspace"
          : "Failed to add mapping",
      );
    } finally {
      setSaving(false);
    }
  };

  const remove = async () => {
    if (!workspaceId || !deleteTarget) return;
    setSaving(true);
    try {
      await workspacesApi.deleteGroupMapping(workspaceId, deleteTarget.id);
      setMappings((prev) => prev.filter((m) => m.id !== deleteTarget.id));
      setDeleteTarget(null);
    } catch {
      setError("Failed to delete mapping");
      setDeleteTarget(null);
    } finally {
      setSaving(false);
    }
  };

  return (
    <div className="min-h-screen bg-slate-950">
      <div className="border-b border-slate-800">
        <div className="max-w-5xl mx-auto px-6 py-4 flex items-center justify-between">
          <h1 className="text-lg font-semibold text-slate-100">
            Workspace settings
          </h1>
          <div className="flex items-center gap-3">
            <WorkspaceSelector />
            <Link
              to="/"
              className="px-3 py-2 text-slate-300 hover:bg-slate-800 text-sm rounded-lg border border-slate-700"
            >
              Back
            </Link>
          </div>
        </div>
      </div>

      <div className="max-w-5xl mx-auto px-6 py-8">
        {workspaceId && (
          <MembersSection workspaceId={workspaceId} isOwner={isOwner} />
        )}
        {workspaceId && isOwner && <InvitesSection workspaceId={workspaceId} />}
        <h2 className="text-base font-medium text-slate-100">
          SSO group mappings
        </h2>
        <p className="text-sm text-slate-500 mt-1 mb-4">
          Members of an identity-provider group receive the mapped role. Owners
          are always added manually. Changes apply at the member's next sign-in
          and when a mapping changes.
        </p>

        {!isOwner ? (
          <p className="text-sm text-slate-400">
            Only workspace owners can manage group mappings.
          </p>
        ) : (
          <>
            {error && (
              <p role="alert" className="text-sm text-red-400 mb-3">
                {error}
              </p>
            )}
            <form
              className="flex items-end gap-3 mb-6"
              onSubmit={(e) => {
                e.preventDefault();
                add();
              }}
            >
              <div className="flex flex-col gap-1">
                <label htmlFor="gm-group" className="text-xs text-slate-500">
                  OIDC group
                </label>
                <input
                  id="gm-group"
                  value={group}
                  maxLength={256}
                  onChange={(e) => setGroup(e.target.value)}
                  className="bg-slate-800 border border-slate-700 rounded-md px-3 py-2 text-sm text-slate-200"
                />
              </div>
              <div className="flex flex-col gap-1">
                <label htmlFor="gm-role" className="text-xs text-slate-500">
                  Role
                </label>
                <select
                  id="gm-role"
                  value={role}
                  onChange={(e) =>
                    setRole(e.target.value as "editor" | "viewer")
                  }
                  className="bg-slate-800 border border-slate-700 rounded-md px-3 py-2 text-sm text-slate-200"
                >
                  <option value="viewer">viewer</option>
                  <option value="editor">editor</option>
                </select>
              </div>
              <button
                type="submit"
                disabled={saving || !group.trim()}
                className="flex items-center gap-2 px-3 py-2 bg-z8-600 hover:bg-z8-500 disabled:opacity-50 text-white text-sm rounded-lg"
              >
                <Plus size={14} aria-hidden="true" /> Add
              </button>
            </form>

            {loading ? (
              <Loader2 className="animate-spin text-slate-500" size={20} />
            ) : mappings.length === 0 ? (
              <p className="text-sm text-slate-500">No group mappings yet.</p>
            ) : (
              <table className="w-full text-sm text-left">
                <thead className="text-xs text-slate-500">
                  <tr>
                    <th className="py-2">Group</th>
                    <th className="py-2">Role</th>
                    <th className="py-2">
                      <span className="sr-only">Actions</span>
                    </th>
                  </tr>
                </thead>
                <tbody className="text-slate-200">
                  {mappings.map((m) => (
                    <tr key={m.id} className="border-t border-slate-800">
                      <td className="py-2 break-all">{m.oidc_group}</td>
                      <td className="py-2">{m.role}</td>
                      <td className="py-2 text-right">
                        <button
                          type="button"
                          onClick={() => setDeleteTarget(m)}
                          aria-label={`Delete mapping for ${m.oidc_group}`}
                          className="p-2 text-slate-400 hover:text-red-400"
                        >
                          <Trash2 size={14} />
                        </button>
                      </td>
                    </tr>
                  ))}
                </tbody>
              </table>
            )}
          </>
        )}
      </div>

      <ConfirmDialog
        open={deleteTarget !== null}
        title="Delete group mapping"
        confirmLabel="Delete"
        variant="danger"
        loading={saving}
        onConfirm={remove}
        onCancel={() => setDeleteTarget(null)}
      >
        Members who only have access through{" "}
        <strong>{deleteTarget?.oidc_group}</strong> lose access to this
        workspace immediately.
      </ConfirmDialog>
    </div>
  );
}
