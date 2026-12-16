import { authService } from "@/api/auth";
import { AuthFormLayout } from "@/components/ui/AuthFormLayout";
import { loginUrl, safeReturnTo, ssoErrorMessage } from "@/lib/returnTo";
import { formInputClass, formLabelClass } from "@/lib/styles";
import { useAuthStore } from "@/stores/authStore";
import { LogIn } from "lucide-react";
import { useEffect, useState } from "react";
import { useNavigate, useSearchParams } from "react-router-dom";

export function LoginPage() {
  const { login, loading, error, user, clearError } = useAuthStore();
  const navigate = useNavigate();
  const [searchParams] = useSearchParams();
  const returnTo = safeReturnTo(searchParams.get("return_to")) ?? "/";
  const [email, setEmail] = useState("");
  const [password, setPassword] = useState("");
  const [oidcEnabled, setOidcEnabled] = useState(false);
  const [localEnabled, setLocalEnabled] = useState(true);
  const [oidcLabel, setOidcLabel] = useState("Continue with single sign-on");

  useEffect(() => {
    void authService
      .providers()
      .then(({ oidc_enabled, local_enabled, oidc_button_label }) => {
        setOidcEnabled(oidc_enabled);
        setLocalEnabled(local_enabled);
        if (oidc_button_label) setOidcLabel(oidc_button_label);
      })
      .catch(() => setOidcEnabled(false));
  }, []);

  useEffect(() => {
    if (user) navigate(returnTo, { replace: true });
  }, [user, navigate, returnTo]);

  useEffect(() => {
    clearError();
  }, [clearError]);

  const handleSubmit = async (e: React.FormEvent) => {
    e.preventDefault();
    await login(email, password);
  };

  return (
    <AuthFormLayout
      title="Sign in"
      error={error ?? ssoErrorMessage(searchParams.get("sso_error"))}
      submitLabel="Sign in"
      submitLoadingLabel="Signing in..."
      submitIcon={LogIn}
      loading={loading}
      onSubmit={handleSubmit}
      footerText="Don't have an account?"
      footerLinkText="Create one"
      footerLinkTo={loginUrl(returnTo, "/register")}
      showSubmit={localEnabled}
      showFooter={localEnabled}
    >
      {oidcEnabled && (
        <>
          <a
            href={`/auth/oidc/start?return_to=${encodeURIComponent(returnTo)}`}
            className="flex min-h-11 w-full items-center justify-center rounded-lg border border-slate-700 px-4 py-2.5 text-sm font-medium text-slate-200 transition-colors hover:bg-slate-800 focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-z8-500"
          >
            {oidcLabel}
          </a>
          {localEnabled && (
            <div className="flex items-center gap-3 text-xs text-slate-500">
              <span aria-hidden="true" className="h-px flex-1 bg-slate-800" />
              <span>or with email</span>
              <span aria-hidden="true" className="h-px flex-1 bg-slate-800" />
            </div>
          )}
        </>
      )}
      {localEnabled && (
        <>
          <div>
            <label htmlFor="login-email" className={formLabelClass}>
              Email
            </label>
            <input
              id="login-email"
              type="email"
              value={email}
              onChange={(e) => setEmail(e.target.value)}
              className={formInputClass}
              placeholder="you@example.com"
              required
            />
          </div>
          <div>
            <label htmlFor="login-password" className={formLabelClass}>
              Password
            </label>
            <input
              id="login-password"
              type="password"
              value={password}
              onChange={(e) => setPassword(e.target.value)}
              className={formInputClass}
              placeholder="••••••••"
              required
            />
          </div>
        </>
      )}
    </AuthFormLayout>
  );
}
