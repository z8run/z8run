import { type WorkspaceMember, workspacesApi } from "@/api/workspaces";
import { ConfirmDialog } from "@/components/ui/ConfirmDialog";
import { useAuthStore } from "@/stores/authStore";
import { HTTPError } from "ky";
import { Loader2, Plus, Trash2 } from "lucide-react";
import { useCallback, useEffect, useState } from "react";

export function MembersSection({
  workspaceId,
  isOwner,
}: {
  workspaceId: string;
  isOwner: boolean;
}) {
  const selfId = useAuthStore((s) => s.user?.id);
  const [members, setMembers] = useState<WorkspaceMember[]>([]);
  const [loading, setLoading] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const [email, setEmail] = useState("");
  const [role, setRole] = useState<"editor" | "viewer">("viewer");
  const [saving, setSaving] = useState(false);
  const [removeTarget, setRemoveTarget] = useState<WorkspaceMember | null>(
    null,
  );

  const load = useCallback(async (id: string, isCancelled: () => boolean) => {
    setLoading(true);
    setError(null);
    try {
      const list = await workspacesApi.listMembers(id);
      if (!isCancelled()) setMembers(list);
    } catch {
      if (!isCancelled()) setError("Failed to load members");
    } finally {
      if (!isCancelled()) setLoading(false);
    }
  }, []);

  useEffect(() => {
    let cancelled = false;
    setMembers([]);
    load(workspaceId, () => cancelled);
    return () => {
      cancelled = true;
    };
  }, [load, workspaceId]);

  const add = async () => {
    if (!email.trim()) return;
    setSaving(true);
    setError(null);
    try {
      await workspacesApi.addMember(workspaceId, email.trim(), role);
      setEmail("");
      await load(workspaceId, () => false);
    } catch (e) {
      const status = e instanceof HTTPError ? e.response.status : 0;
      setError(
        status === 404
          ? "No user with that email; send an invite link instead"
          : status === 409
            ? "That user is already a member"
            : "Failed to add member",
      );
    } finally {
      setSaving(false);
    }
  };

  const remove = async () => {
    if (!removeTarget) return;
    setSaving(true);
    try {
      await workspacesApi.removeMember(workspaceId, removeTarget.user_id);
      setMembers((prev) =>
        prev.filter((m) => m.user_id !== removeTarget.user_id),
      );
    } catch {
      setError("Failed to remove member");
    } finally {
      setRemoveTarget(null);
      setSaving(false);
    }
  };

  return (
    <section className="mb-10">
      <h2 className="text-base font-medium text-slate-100">Members</h2>
      <p className="text-sm text-slate-500 mt-1 mb-4">
        People with access to this workspace.
      </p>
      {error && (
        <p role="alert" className="text-sm text-red-400 mb-3">
          {error}
        </p>
      )}
      {isOwner && (
        <form
          className="flex items-end gap-3 mb-6"
          onSubmit={(e) => {
            e.preventDefault();
            add();
          }}
        >
          <div className="flex flex-col gap-1">
            <label htmlFor="member-email" className="text-xs text-slate-500">
              Existing user email
            </label>
            <input
              id="member-email"
              type="email"
              value={email}
              onChange={(e) => setEmail(e.target.value)}
              className="bg-slate-800 border border-slate-700 rounded-md px-3 py-2 text-sm text-slate-200"
            />
          </div>
          <div className="flex flex-col gap-1">
            <label htmlFor="member-role" className="text-xs text-slate-500">
              Role
            </label>
            <select
              id="member-role"
              value={role}
              onChange={(e) => setRole(e.target.value as "editor" | "viewer")}
              className="bg-slate-800 border border-slate-700 rounded-md px-3 py-2 text-sm text-slate-200"
            >
              <option value="viewer">viewer</option>
              <option value="editor">editor</option>
            </select>
          </div>
          <button
            type="submit"
            disabled={saving || !email.trim()}
            className="flex items-center gap-2 px-3 py-2 bg-z8-600 hover:bg-z8-500 disabled:opacity-50 text-white text-sm rounded-lg"
          >
            <Plus size={14} aria-hidden="true" /> Add
          </button>
        </form>
      )}
      {loading ? (
        <Loader2 className="animate-spin text-slate-500" size={20} />
      ) : (
        <table className="w-full text-sm text-left">
          <thead className="text-xs text-slate-500">
            <tr>
              <th className="py-2">User</th>
              <th className="py-2">Role</th>
              <th className="py-2">Access</th>
              <th className="py-2">
                <span className="sr-only">Actions</span>
              </th>
            </tr>
          </thead>
          <tbody className="text-slate-200">
            {members.map((m) => (
              <tr key={m.user_id} className="border-t border-slate-800">
                <td className="py-2 break-all">
                  {m.username} <span className="text-slate-500">{m.email}</span>
                </td>
                <td className="py-2">{m.role}</td>
                <td className="py-2">
                  {m.source === "oidc_group" ? "SSO group" : "Direct"}
                </td>
                <td className="py-2 text-right">
                  {isOwner && m.user_id !== selfId && (
                    <button
                      type="button"
                      onClick={() => setRemoveTarget(m)}
                      aria-label={`Remove ${m.username}`}
                      className="p-2 text-slate-400 hover:text-red-400"
                    >
                      <Trash2 size={14} />
                    </button>
                  )}
                </td>
              </tr>
            ))}
          </tbody>
        </table>
      )}
      <ConfirmDialog
        open={removeTarget !== null}
        title="Remove member"
        confirmLabel="Remove"
        variant="danger"
        loading={saving}
        onConfirm={remove}
        onCancel={() => setRemoveTarget(null)}
      >
        <strong>{removeTarget?.username}</strong> loses access to this workspace
        immediately.
      </ConfirmDialog>
    </section>
  );
}
