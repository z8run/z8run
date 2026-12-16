const UUID =
  "[0-9a-fA-F]{8}-[0-9a-fA-F]{4}-[0-9a-fA-F]{4}-[0-9a-fA-F]{4}-[0-9a-fA-F]{12}";
const SAFE = new RegExp(
  `^(?:/|/flow/${UUID}|/invite/z8inv_[A-Za-z0-9_-]{43})$`,
);

/** Returns `raw` only if it is `/`, `/flow/{uuid}` or `/invite/{token}`; anything else is null. */
export function safeReturnTo(raw: string | null | undefined): string | null {
  return raw && SAFE.test(raw) ? raw : null;
}

/** `/login` URL that carries a safe return path. */
export function loginUrl(path: string, base = "/login"): string {
  const safe = safeReturnTo(path);
  return safe ? `${base}?return_to=${encodeURIComponent(safe)}` : base;
}

/** Whether the role may mutate flows/vault (backend remains authoritative). */
export function canEdit(role: string | null | undefined): boolean {
  return role === "owner" || role === "editor";
}

/** User-facing messages for OIDC callback redirect codes. */
export function ssoErrorMessage(code: string | null): string | null {
  switch (code) {
    case "denied":
      return "Single sign-on was cancelled.";
    case "conflict":
      return "This sign-in identity or email already belongs to another account. Sign in with your password, then link single sign-on from the flow list.";
    case "failed":
      return "Single sign-on failed. Please try again.";
    default:
      return null;
  }
}
