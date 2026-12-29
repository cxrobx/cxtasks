import type { TaskRun } from "@/types/task";

/** Where a task's session opens: a CX Code thread, or a Claude tab in Herdr. */
export type SessionTarget = "t3" | "herdr";

export const SESSION_TARGETS = [
  { value: "t3", label: "CX Code" },
  { value: "herdr", label: "Herdr" },
] as const satisfies readonly { value: SessionTarget; label: string }[];

const SEGMENT = "[A-Za-z0-9][A-Za-z0-9:._-]{0,199}";
/** `t3:<environment>/<thread>`. The same check as `session::t3_thread_links`,
 * which is the one that decides: this only says whether to offer the button. */
const THREAD_REF = new RegExp(`^t3:${SEGMENT}/${SEGMENT}$`);

export function isThreadRef(ref: string | null | undefined): ref is string {
  return typeof ref === "string" && THREAD_REF.test(ref);
}

/** The task's most recent CX Code thread. `runs` arrives newest first. */
export function newestThread(runs: TaskRun[], taskId: string): string | null {
  for (const run of runs) {
    if (run.task_id === taskId && isThreadRef(run.session_id)) return run.session_id;
  }
  return null;
}
