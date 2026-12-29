import { Check } from "lucide-react";
import { cn } from "@/lib/utils";

/**
 * The SQUARE that closes a task — Things 3's convention, on the row and beside
 * the title on the task page.
 *
 * A circle in a list's leading slot is what Finder, Photos and Mail use for
 * multi-select, so a circle that completed work read as "pick a few of these"
 * and quietly closed rows instead. A square is a checkbox everywhere on this
 * platform: it reads as "tick when done" without a caption, and leaves the rest
 * of the row to the selection gestures (gotcha #29). One shape, one meaning,
 * and not hidden behind a hover, because closing a task is THE verb.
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
        // Reopen is NOT `onComplete` again. `complete_task` is one-way — it
        // sets `done` unconditionally — so routing both through it means a
        // click on a closed recurring task spawns a fresh instance every
        // time, which looks like the list breeding rows on its own.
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
