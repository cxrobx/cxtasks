import { confirm } from "@tauri-apps/plugin-dialog";
import { Check, Trash2, Undo2, X } from "lucide-react";
import { cn } from "@/lib/utils";
import { PRIORITY_COLORS } from "@/lib/format";
import { useTaskStore } from "@/stores/taskStore";
import { PRIORITY_LOWEST } from "@/types/task";

/**
 * Multi-select bar, a `shrink-0` sibling at the bottom so it covers no rows. Actions use the
 * store's `bulk*`
 * methods, which loop the single-task commands (`runOnMany`).
 */
export function BulkActionBar() {
  const checkedIds = useTaskStore((s) => s.checkedIds);
  const view = useTaskStore((s) => s.view);
  const clearChecked = useTaskStore((s) => s.clearChecked);
  const bulkComplete = useTaskStore((s) => s.bulkComplete);
  const bulkPriority = useTaskStore((s) => s.bulkPriority);
  const bulkTrash = useTaskStore((s) => s.bulkTrash);
  const bulkRestore = useTaskStore((s) => s.bulkRestore);
  const bulkDestroy = useTaskStore((s) => s.bulkDestroy);

  const n = checkedIds.length;
  if (n === 0) return null;

  const hidden = view === "trash" || view === "archive";
  const count = `${n} selected`;

  return (
    <div
      role="toolbar"
      aria-label="Bulk actions"
      className="flex shrink-0 items-center gap-1 border-t border-border-subtle bg-surface px-3 py-1.5"
    >
      <span className="shrink-0 tabular-nums font-medium text-content">
        {count}
      </span>

      <div className="ml-2 flex items-center gap-1">
        {hidden ? (
          <>
            <BulkButton
              icon={<Undo2 size={12} />}
              label="Put back"
              onClick={() => void bulkRestore()}
            />
            {view === "trash" && (
              <BulkButton
                icon={<Trash2 size={12} />}
                label="Delete permanently"
                danger
                onClick={async () => {
                  // The one action with no undo, so it confirms, with the count in the prompt to
                  // expose a miscount.
                  const ok = await confirm(
                    `Permanently delete ${n} task${n === 1 ? "" : "s"}? This cannot be undone.`,
                    { title: "Delete Tasks", kind: "warning", okLabel: "Delete" }
                  );
                  if (ok) await bulkDestroy();
                }}
              />
            )}
          </>
        ) : (
          <>
            <BulkButton
              icon={<Check size={12} strokeWidth={3} />}
              label="Done"
              onClick={() => void bulkComplete()}
            />

            {/* Four flat buttons so the colours that are the scale stay visible. P0 is highest
                (invariant 9). */}
            <span className="ml-1 mr-0.5 text-content-faint">Priority</span>
            {Array.from({ length: PRIORITY_LOWEST + 1 }, (_, p) => (
              <button
                key={p}
                type="button"
                aria-label={`Set priority P${p}`}
                onClick={() => void bulkPriority(p)}
                className={cn(
                  "rounded px-1.5 py-0.5 font-semibold tabular-nums transition-colors duration-75 hover:bg-content/10",
                  PRIORITY_COLORS[p]
                )}
              >
                P{p}
              </button>
            ))}

            <BulkButton
              icon={<Trash2 size={12} />}
              label="Move to Trash"
              className="ml-1"
              onClick={() => void bulkTrash()}
            />
          </>
        )}
      </div>

      <button
        type="button"
        onClick={clearChecked}
        title="Clear selection (Esc)"
        className="ml-auto flex shrink-0 items-center gap-1 rounded px-1.5 py-0.5 text-content-faint transition-colors duration-75 hover:bg-content/10 hover:text-content"
      >
        <X size={12} />
        Clear
      </button>
    </div>
  );
}

function BulkButton({
  icon,
  label,
  onClick,
  danger,
  className,
}: {
  icon: React.ReactNode;
  label: string;
  onClick: () => void;
  danger?: boolean;
  className?: string;
}) {
  return (
    <button
      type="button"
      onClick={onClick}
      className={cn(
        "flex items-center gap-1 rounded px-1.5 py-0.5 transition-colors duration-75",
        danger
          ? "text-content-secondary hover:bg-error/15 hover:text-error"
          : "text-content-secondary hover:bg-content/10 hover:text-content",
        className
      )}
    >
      {icon}
      {label}
    </button>
  );
}
