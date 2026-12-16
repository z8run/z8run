import { AlertTriangle, Loader2 } from "lucide-react";
import { useEffect, useId, useRef } from "react";

interface ConfirmDialogProps {
  /** Whether the dialog is visible */
  open: boolean;
  /** Title shown in the dialog header */
  title: string;
  /** Subtitle under the title */
  subtitle?: string;
  /** Main message body - can include JSX */
  children: React.ReactNode;
  /** Label for the confirm button */
  confirmLabel?: string;
  /** Whether the confirm action is in progress */
  loading?: boolean;
  /** Visual style of confirm button */
  variant?: "danger" | "primary";
  /** Called when confirm button is clicked */
  onConfirm: () => void;
  /** Called when cancel button is clicked or overlay is clicked */
  onCancel: () => void;
}

export function ConfirmDialog({
  open,
  title,
  subtitle = "This action cannot be undone",
  children,
  confirmLabel = "Confirm",
  loading = false,
  variant = "danger",
  onConfirm,
  onCancel,
}: ConfirmDialogProps) {
  const dialogRef = useRef<HTMLDivElement>(null);
  const cancelRef = useRef(onCancel);
  const loadingRef = useRef(loading);
  const titleId = useId();
  const descriptionId = useId();
  cancelRef.current = onCancel;
  loadingRef.current = loading;

  useEffect(() => {
    if (!open) return;
    const previouslyFocused = document.activeElement;
    const dialog = dialogRef.current;
    const selector =
      'button:not([disabled]), a[href], input:not([disabled]), select:not([disabled]), textarea:not([disabled]), [tabindex]:not([tabindex="-1"])';
    dialog?.querySelectorAll<HTMLElement>(selector)[0]?.focus();

    const handleKeyDown = (event: KeyboardEvent) => {
      if (event.key === "Escape") {
        event.preventDefault();
        if (!loadingRef.current) cancelRef.current();
        return;
      }
      if (event.key !== "Tab") return;

      const elements = dialog?.querySelectorAll<HTMLElement>(selector);
      const first = elements?.[0];
      const last = elements?.[elements.length - 1];
      if (!first || !last) {
        event.preventDefault();
        dialog?.focus();
      } else if (
        event.shiftKey &&
        (document.activeElement === first ||
          !dialog?.contains(document.activeElement))
      ) {
        event.preventDefault();
        last.focus();
      } else if (
        !event.shiftKey &&
        (document.activeElement === last ||
          !dialog?.contains(document.activeElement))
      ) {
        event.preventDefault();
        first.focus();
      }
    };

    document.addEventListener("keydown", handleKeyDown);
    return () => {
      document.removeEventListener("keydown", handleKeyDown);
      if (previouslyFocused instanceof HTMLElement) previouslyFocused.focus();
    };
  }, [open]);

  if (!open) return null;

  const confirmClass =
    variant === "danger"
      ? "bg-red-600 hover:bg-red-700"
      : "bg-z8-600 hover:bg-z8-700";

  return (
    <div className="fixed inset-0 flex items-center justify-center z-50">
      <button
        type="button"
        aria-label="Dismiss dialog"
        disabled={loading}
        onClick={onCancel}
        className="absolute inset-0 z-0 bg-black/60"
      />
      <div
        ref={dialogRef}
        role="alertdialog"
        aria-modal="true"
        aria-labelledby={titleId}
        aria-describedby={descriptionId}
        tabIndex={-1}
        className="relative z-10 bg-slate-900 border border-slate-700 rounded-lg p-6 max-w-sm w-full mx-4 shadow-xl"
      >
        <div className="flex items-center gap-3 mb-4">
          <div className="w-10 h-10 rounded-full bg-red-900/30 flex items-center justify-center">
            <AlertTriangle
              size={20}
              className="text-red-400"
              aria-hidden="true"
            />
          </div>
          <div>
            <h3 id={titleId} className="text-sm font-semibold text-slate-200">
              {title}
            </h3>
            {subtitle && (
              <p className="text-xs text-slate-400 mt-0.5">{subtitle}</p>
            )}
          </div>
        </div>
        <div id={descriptionId} className="text-sm text-slate-300 mb-6">
          {children}
        </div>
        <div className="flex justify-end gap-3">
          <button
            type="button"
            onClick={onCancel}
            disabled={loading}
            className="px-4 py-2 text-sm text-slate-400 hover:bg-slate-800 rounded-md transition-colors disabled:opacity-50 disabled:cursor-not-allowed"
          >
            Cancel
          </button>
          <button
            type="button"
            onClick={onConfirm}
            disabled={loading}
            className={`flex items-center gap-2 px-4 py-2 text-sm ${confirmClass}
              disabled:bg-slate-700 disabled:cursor-not-allowed text-white rounded-md transition-colors`}
          >
            {loading && (
              <Loader2 size={14} className="animate-spin" aria-hidden="true" />
            )}
            {confirmLabel}
          </button>
        </div>
      </div>
    </div>
  );
}
