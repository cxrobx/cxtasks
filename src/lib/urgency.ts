import { isClosed, isOverdue, monitorState } from "@/lib/format";
import type { Task, TripwireRuntime } from "@/types/task";

/**
 * What Today most needs from you, in one pill. The iPhone's `UrgencySummary`
 * (`cxtasks/Models/Urgency.swift`), rule for rule: keep the two in step.
 *
 * A click filters Today by the SAME test the count used, so the number and the
 * rows can never disagree.
 */
export type UrgencyLevel = "overdue" | "review" | "dueToday" | "today" | "clear";

/** The levels worth filtering to, most urgent first. */
const URGENT = ["overdue", "review", "dueToday"] as const;

export interface UrgencySummary {
  level: UrgencyLevel;
  count: number;
}

type Runtimes = Record<string, TripwireRuntime>;

function isDueLaterToday(task: Task, now: Date): boolean {
  if (!task.due_at) return false;
  const due = new Date(task.due_at);
  return due.getTime() >= now.getTime() && due.toDateString() === now.toDateString();
}

export function matchesUrgency(
  level: UrgencyLevel,
  task: Task,
  runtime: TripwireRuntime | undefined,
  now = new Date(),
): boolean {
  if (isClosed(task.status)) return false;
  switch (level) {
    case "overdue":
      return isOverdue(task, now);
    case "dueToday":
      return isDueLaterToday(task, now);
    case "review": {
      if (task.status === "in_review") return true;
      const state = monitorState(task, runtime, now);
      return state === "needsReview" || state === "checkFailed" || state === "unchecked";
    }
    case "today":
      return true;
    case "clear":
      return false;
  }
}

/** The most urgent level that has rows. With `focus`, that level whatever its
 * count, so finishing the last match says "0 overdue" rather than quietly
 * switching to another filter. */
export function urgencySummary(
  tasks: Task[],
  runtimes: Runtimes,
  focus: UrgencyLevel | null = null,
  now = new Date(),
): UrgencySummary {
  const count = (level: UrgencyLevel) =>
    tasks.filter((t) => matchesUrgency(level, t, runtimes[t.id], now)).length;
  if (focus) return { level: focus, count: count(focus) };
  for (const level of URGENT) {
    const n = count(level);
    if (n > 0) return { level, count: n };
  }
  return { level: tasks.length ? "today" : "clear", count: tasks.length };
}

/** Today's rows while the pill is pressed, or every row when it isn't. */
export function focusedTasks(
  tasks: Task[],
  runtimes: Runtimes,
  focus: UrgencyLevel | null,
): Task[] {
  if (!focus) return tasks;
  const now = new Date();
  return tasks.filter((t) => matchesUrgency(focus, t, runtimes[t.id], now));
}

export function urgencyText({ level, count }: UrgencySummary): string {
  switch (level) {
    case "overdue":
      return `${count} overdue`;
    case "review":
      return `${count} to review`;
    case "dueToday":
      return `${count} due today`;
    case "today":
      return `${count} on Today`;
    case "clear":
      return "All clear";
  }
}
