import {
  type CreatedInvite,
  type Invite,
  workspacesApi,
} from "@/api/workspaces";
import { Copy, Loader2, Plus, Trash2 } from "lucide-react";
import { useCallback, useEffect, useState } from "react";

const inputClass =
  "bg-slate-800 border border-slate-700 rounded-md px-3 py-2 text-sm text-slate-200";

export function InvitesSection({ workspaceId }: { workspaceId: string }) {
  const [invites, setInvites] = useState<Invite[]>([]);
  const [loading, setLoading] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const [role, setRole] = useState<"editor" | "viewer">("viewer");
  const [email, setEmail] = useState("");
  const [hours, setHours] = useState(168);
  const [maxUses, setMaxUses] = useState(1);
  const [saving, setSaving] = useState(false);
  const [created, setCreated] = useState<CreatedInvite | null>(null);
  const [copied, setCopied] = useState(false);

  const load = useCallback(async (id: string, isCancelled: () => boolean) => {
    setLoading(true);
    setError(null);
    try {
      const list = await workspacesApi.listInvites(id);
      if (!isCancelled()) setInvites(list);
    } catch {
      if (!isCancelled()) setError("Failed to load invites");
    } finally {
      if (!isCancelled()) setLoading(false);
    }
  }, []);

  useEffect(() => {
    let cancelled = false;
    setInvites([]);
    setCreated(null);
    load(workspaceId, () => cancelled);
    return () => {
      cancelled = true;
    };
  }, [load, workspaceId]);

  const create = async () => {
    setSaving(true);
    setError(null);
    try {
      const invite = await workspacesApi.createInvite(workspaceId, {
        role,
        email: email.trim() || undefined,
        expires_in_hours: hours,
        max_uses: maxUses,
      });
      // The token is shown once; the server stores only its hash.
      setCreated({
        ...invite,
        url: invite.url.startsWith("/")
          ? `${window.location.origin}${invite.url}`
          : invite.url,
      });
      setCopied(false);
      setEmail("");
      await load(workspaceId, () => false);
    } catch {
      setError("Failed to create invite");
    } finally {
      setSaving(false);
    }
  };

  const revoke = async (id: string) => {
    try {
      await workspacesApi.revokeInvite(workspaceId, id);
      await load(workspaceId, () => false);
    } catch {
      setError("Failed to revoke invite");
    }
  };

  const copy = async () => {
    if (!created) return;
    try {
      await navigator.clipboard.writeText(created.url);
      setCopied(true);
    } catch {
      setError("Copy failed; select the link and copy it manually");
    }
  };

  return (
    <section className="mb-10">
      <h2 className="text-base font-medium text-slate-100">Invite links</h2>
      <p className="text-sm text-slate-500 mt-1 mb-4">
        Anyone with a link can join with the chosen role after signing in. Pin
        an email to restrict who can accept.
      </p>
      {error && (
        <p role="alert" className="text-sm text-red-400 mb-3">
          {error}
        </p>
      )}
      <form
        className="flex flex-wrap items-end gap-3 mb-6"
        onSubmit={(e) => {
          e.preventDefault();
          create();
        }}
      >
        <div className="flex flex-col gap-1">
          <label htmlFor="inv-role" className="text-xs text-slate-500">
            Role
          </label>
          <select
            id="inv-role"
            value={role}
            onChange={(e) => setRole(e.target.value as "editor" | "viewer")}
            className={inputClass}
          >
            <option value="viewer">viewer</option>
            <option value="editor">editor</option>
          </select>
        </div>
        <div className="flex flex-col gap-1">
          <label htmlFor="inv-email" className="text-xs text-slate-500">
            Email (optional)
          </label>
          <input
            id="inv-email"
            type="email"
            value={email}
            onChange={(e) => setEmail(e.target.value)}
            className={inputClass}
          />
        </div>
        <div className="flex flex-col gap-1">
          <label htmlFor="inv-hours" className="text-xs text-slate-500">
            Expires in (hours)
          </label>
          <input
            id="inv-hours"
            type="number"
            min={1}
            max={720}
            value={hours}
            onChange={(e) => setHours(Number(e.target.value))}
            className={`${inputClass} w-28`}
          />
        </div>
        <div className="flex flex-col gap-1">
          <label htmlFor="inv-uses" className="text-xs text-slate-500">
            Max uses
          </label>
          <input
            id="inv-uses"
            type="number"
            min={1}
            max={1000}
            value={maxUses}
            onChange={(e) => setMaxUses(Number(e.target.value))}
            className={`${inputClass} w-24`}
          />
        </div>
        <button
          type="submit"
          disabled={saving}
          className="flex items-center gap-2 px-3 py-2 bg-z8-600 hover:bg-z8-500 disabled:opacity-50 text-white text-sm rounded-lg"
        >
          <Plus size={14} aria-hidden="true" /> Create link
        </button>
      </form>

      {created && (
        <div className="mb-6 rounded-lg border border-slate-700 bg-slate-900 p-3">
          <p className="text-xs text-slate-400 mb-2">
            Copy this link now; it will not be shown again.
          </p>
          <div className="flex items-center gap-2">
            <input
              readOnly
              aria-label="Invite link"
              value={created.url}
              onFocus={(e) => e.currentTarget.select()}
              className={`${inputClass} flex-1 font-mono`}
            />
            <button
              type="button"
              onClick={copy}
              className="flex items-center gap-2 px-3 py-2 text-slate-300 hover:bg-slate-800 text-sm rounded-lg border border-slate-700"
            >
              <Copy size={14} aria-hidden="true" /> {copied ? "Copied" : "Copy"}
            </button>
          </div>
        </div>
      )}

      {loading ? (
        <Loader2 className="animate-spin text-slate-500" size={20} />
      ) : invites.length === 0 ? (
        <p className="text-sm text-slate-500">No invite links yet.</p>
      ) : (
        <table className="w-full text-sm text-left">
          <thead className="text-xs text-slate-500">
            <tr>
              <th className="py-2">Role</th>
              <th className="py-2">Email</th>
              <th className="py-2">Uses</th>
              <th className="py-2">Expires</th>
              <th className="py-2">Status</th>
              <th className="py-2">
                <span className="sr-only">Actions</span>
              </th>
            </tr>
          </thead>
          <tbody className="text-slate-200">
            {invites.map((i) => (
              <tr key={i.id} className="border-t border-slate-800">
                <td className="py-2">{i.role}</td>
                <td className="py-2 break-all">
                  {i.invited_email ?? "Anyone"}
                </td>
                <td className="py-2">
                  {i.uses_count}/{i.max_uses ?? "∞"}
                </td>
                <td className="py-2">
                  {new Date(i.expires_at).toLocaleString()}
                </td>
                <td className="py-2">{i.status}</td>
                <td className="py-2 text-right">
                  {i.status === "active" && (
                    <button
                      type="button"
                      onClick={() => revoke(i.id)}
                      aria-label="Revoke invite"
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
    </section>
  );
}
