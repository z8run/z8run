import { type InvitePreview, workspacesApi } from "@/api/workspaces";
import { useAuthStore } from "@/stores/authStore";
import { HTTPError } from "ky";
import { Loader2 } from "lucide-react";
import { useEffect, useState } from "react";
import { Link, useNavigate, useParams } from "react-router-dom";

export function AcceptInvitePage() {
  const { token = "" } = useParams();
  const navigate = useNavigate();
  const switchWorkspace = useAuthStore((s) => s.switchWorkspace);
  const [preview, setPreview] = useState<InvitePreview | null>(null);
  const [error, setError] = useState<string | null>(null);
  const [loading, setLoading] = useState(true);
  const [accepting, setAccepting] = useState(false);

  useEffect(() => {
    let cancelled = false;
    workspacesApi
      .previewInvite(token)
      .then((p) => !cancelled && setPreview(p))
      .catch(
        () => !cancelled && setError("This invite is invalid or has expired."),
      )
      .finally(() => !cancelled && setLoading(false));
    return () => {
      cancelled = true;
    };
  }, [token]);

  const accept = async () => {
    setAccepting(true);
    setError(null);
    try {
      const res = await workspacesApi.acceptInvite(token);
      await switchWorkspace(res.workspace_id);
      navigate("/", { replace: true });
    } catch (e) {
      const status = e instanceof HTTPError ? e.response.status : 0;
      setError(
        status === 403
          ? "This invite is for a different email address."
          : status === 409
            ? "You are already a member of this workspace."
            : "This invite is invalid or has expired.",
      );
      setAccepting(false);
    }
  };

  return (
    <div className="min-h-screen bg-slate-950 flex items-center justify-center px-6">
      <div className="w-full max-w-sm rounded-xl border border-slate-800 bg-slate-900 p-6">
        <h1 className="text-lg font-semibold text-slate-100 mb-4">
          Workspace invitation
        </h1>
        {loading ? (
          <Loader2 className="animate-spin text-slate-500" size={20} />
        ) : (
          <>
            {preview && (
              <p className="text-sm text-slate-300 mb-4">
                Join <strong>{preview.workspace_name}</strong> as{" "}
                <strong>{preview.role}</strong>.
              </p>
            )}
            {error && (
              <p role="alert" className="text-sm text-red-400 mb-4">
                {error}
              </p>
            )}
            <div className="flex items-center gap-3">
              {preview && (
                <button
                  type="button"
                  onClick={accept}
                  disabled={accepting}
                  className="px-3 py-2 bg-z8-600 hover:bg-z8-500 disabled:opacity-50 text-white text-sm rounded-lg"
                >
                  {accepting ? "Joining..." : "Accept invitation"}
                </button>
              )}
              <Link
                to="/"
                className="text-sm text-slate-400 hover:text-slate-200"
              >
                Back
              </Link>
            </div>
          </>
        )}
      </div>
    </div>
  );
}
