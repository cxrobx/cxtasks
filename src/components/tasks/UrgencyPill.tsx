import { useEffect } from "react";
import { Check, CircleAlert, Clock, Eye, Sun, X, type LucideIcon } from "lucide-react";

import { urgencySummary, urgencyText, type UrgencyLevel } from "@/lib/urgency";
import { cn } from "@/lib/utils";
import { useTaskStore } from "@/stores/taskStore";
import { useUiStore } from "@/stores/uiStore";

const ICONS: Record<UrgencyLevel, LucideIcon> = {
  overdue: CircleAlert,
  review: Eye,
  dueToday: Clock,
  today: Sun,
  clear: Check,
};

const TONES: Record<UrgencyLevel, string> = {
  overdue: "bg-error/13 [&>svg]:text-error",
  review: "bg-warning/13 [&>svg]:text-warning",
  dueToday: "bg-warning/13 [&>svg]:text-warning",
  today: "bg-content/8 [&>svg]:text-content-secondary",
  clear: "bg-content/8 [&>svg]:text-content-secondary",
};

/**
 * The iPhone's urgency pill, in the header of Today. It counts what most needs
 * you, and a click shows only those rows; a second click shows the rest again.
 *
 * Rendered on Today only, so leaving the view drops the filter with it. A new
 * chip, search or grouping drops it too: each is you asking a new question.
 */
export function UrgencyPill() {
  const tasks = useTaskStore((s) => s.tasks);
  const runtimes = useTaskStore((s) => s.tripwireByTask);
  const filters = useTaskStore((s) => s.filters);
  const query = useTaskStore((s) => s.query);
  const project = useTaskStore((s) => s.activeProject);
  const groupBy = useUiStore((s) => s.groupBy);
  const focus = useUiStore((s) => s.todayFocus);
  const setFocus = useUiStore((s) => s.setTodayFocus);

  useEffect(() => () => setFocus(null), [filters, query, project, groupBy, setFocus]);

  const summary = urgencySummary(tasks, runtimes, focus);
  const { level } = summary;
  // "8 on Today" and "All clear" name no smaller set, so there is nothing to
  // filter to.
  const actionable = focus !== null || (level !== "today" && level !== "clear");
  const Icon = focus ? X : ICONS[level];

  return (
    <button
      type="button"
      data-testid="urgency-pill"
      aria-pressed={focus !== null}
      disabled={!actionable}
      title={focus ? "Show everything on Today" : actionable ? "Show only these" : undefined}
      onClick={() => {
        // The bulk bar acts on ticked rows, and this can hide some of them.
        useTaskStore.getState().clearChecked();
        setFocus(focus ? null : level);
      }}
      className={cn(
        "flex shrink-0 items-center gap-1 rounded-full px-2 py-0.5 text-[12px] font-semibold tabular-nums outline-none",
        "focus-visible:ring-1 focus-visible:ring-accent",
        focus ? "bg-accent/15 text-accent" : cn(TONES[level], "text-content"),
        actionable && "hover:brightness-110"
      )}
    >
      <Icon size={12} className="shrink-0" />
      {urgencyText(summary)}
    </button>
  );
}
