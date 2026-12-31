import { Check } from "lucide-react";
import { cn } from "@/lib/utils";

/**
 * The SQUARE closes a task: a circle reads as multi-select and quietly closed rows. It leaves the
 * rest of the
 * row to selection gestures (gotcha #29) and is never hidden behind hover.
 */
export function CompleteBox({
  title,
  closed,
  disabled = false,
  onComplete,
  onReopen,
  className,
}: {
  /** The task's title, for the accessible name. */
  title: string;
  closed: boolean;
  /** Set aside (Trash, Archive): it has to come back before it can close. */
  disabled?: boolean;
  onComplete: () => void;
  onReopen?: () => void;
  className?: string;
}) {
  return (
    <button
      type="button"
      role="checkbox"
      aria-checked={closed}
      disabled={disabled}
      aria-label={closed ? `Reopen ${title}` : `Mark ${title} done`}
      title={disabled ? "Put this back before closing it" : closed ? "Reopen" : "Mark done"}
      onClick={(e) => {
        // Never let the row's own click handler see this — it would rewrite
        // the multi-select set on the way to closing a task, so ticking off
        // one row of six you had selected would silently drop the other five.
        e.stopPropagation();
        if (disabled) return;
        // Reopen must not call `onComplete`: `complete_task` sets `done` unconditionally, so a
        // closed recurring task
        // would spawn a new instance on every click.
        if (closed) onReopen?.();
        else onComplete();
      }}
      className={cn(
        "flex size-4 shrink-0 items-center justify-center rounded-[5px] border-[1.5px] transition-colors duration-75",
        closed
          ? "border-success bg-success text-white"
          : "border-content-faint/75 hover:border-success hover:bg-success/10",
        disabled &&
          "cursor-default opacity-40 hover:border-content-faint/75 hover:bg-transparent",
        className
      )}
    >
      {closed && <Check size={11} strokeWidth={3} />}
    </button>
  );
}
