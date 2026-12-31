import { Undo2, X } from "lucide-react";
import { useTaskStore } from "@/stores/taskStore";

/**
 * The offer shows for eight seconds, then a confirmation after ⌘Z. Expiry does NOT expire the undo
 * stack.
 * Deliberately not a confirm dialog, which becomes reflex.
 */
export function UndoToast() {
  const entry = useTaskStore((s) =>
    s.undoToastKey === null
      ? null
      : (s.undoStack.find((e) => e.key === s.undoToastKey) ?? null)
  );
  const notice = useTaskStore((s) => s.undoNotice);
  const undoLast = useTaskStore((s) => s.undoLast);
  const dismissUndo = useTaskStore((s) => s.dismissUndo);

  // The confirmation wins while it's up: it reports the more recent event, and
  // the action it would otherwise be offering has just been consumed.
  if (!entry && !notice) return null;

  return (
    <div
      role="status"
      aria-live="polite"
      className="pointer-events-none fixed inset-x-0 bottom-5 z-50 flex justify-center px-4"
    >
      <div className="pointer-events-auto flex max-w-md items-center gap-3 rounded-lg border border-border bg-surface/95 py-2 pl-3.5 pr-2 shadow-lg backdrop-blur-md">
        {notice ? (
          <span className="min-w-0 truncate px-1 text-content-secondary">
            {notice}
          </span>
        ) : (
          <>
            <span className="min-w-0 truncate text-content-secondary">
              <span className="font-medium text-content">{entry!.label}</span>{" "}
              {entry!.verb}
            </span>
            <button
              type="button"
              onClick={() => void undoLast()}
              className="flex shrink-0 items-center gap-1 rounded-md px-2 py-1 font-medium text-accent transition-colors duration-75 hover:bg-accent/10"
            >
              <Undo2 size={12} />
              Undo
              <span className="text-content-faint">⌘Z</span>
            </button>
            <button
              type="button"
              aria-label="Dismiss"
              onClick={dismissUndo}
              className="shrink-0 rounded-md p-1 text-content-faint transition-colors duration-75 hover:bg-content/10 hover:text-content"
            >
              <X size={12} />
            </button>
          </>
        )}
      </div>
    </div>
  );
}
