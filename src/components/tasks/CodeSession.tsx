import { useState, type ReactNode } from "react";
import * as Dropdown from "@radix-ui/react-dropdown-menu";
import { writeText } from "@tauri-apps/plugin-clipboard-manager";
import {
  ArrowUpRight,
  CheckCircle2,
  ChevronDown,
  CirclePlay,
  Clipboard,
  Loader2,
  Terminal,
} from "lucide-react";

import { RunOnField } from "@/components/tasks/RunOnField";
import { newestThread } from "@/lib/codeThread";
import { isClosed } from "@/lib/format";
import { api } from "@/lib/tauri";
import { cn } from "@/lib/utils";
import { IDLE, useSessionStore } from "@/stores/sessionStore";
import { useTaskStore } from "@/stores/taskStore";
import { useUiStore } from "@/stores/uiStore";
import type { Task } from "@/types/task";

const BUTTON =
  "flex min-w-0 flex-1 items-center justify-center gap-1.5 whitespace-nowrap rounded-lg px-2 py-2 text-[12px] font-medium outline-none disabled:opacity-40";
// Grows further than its neighbour: "Open latest thread" is the longer label and
// the one that must not be cut off at the pane's narrow end.
const PRIMARY = "grow-[1.6] bg-accent font-semibold text-on-accent hover:bg-accent-hover";
const SECONDARY =
  "border border-border bg-surface text-content-secondary hover:bg-content/8 hover:text-content";

/**
 * Hand the task to an agent: the iPhone's CX Code block, on the Mac.
 *
 * Two ways in, named for where YOU end up. "Start & stay" starts the thread and
 * leaves you here; "Start & open" also shows it. Once a task has a thread, the
 * main button returns to it and a new one is the menu beside it, because the
 * second click on a task is nearly always a return.
 *
 * With Herdr chosen in Settings, the button opens Claude there (or in Ghostty)
 * the way it always did. There is no background run here: the phone dropped it
 * and Chris asked for the same (2026-12-29). Agents still queue them over MCP.
 */
export function CodeSession({ task, children }: { task: Task; children?: ReactNode }) {
  const target = useUiStore((s) => s.sessionTarget);
  const runs = useTaskStore((s) => s.runs);
  const loaded = useTaskStore((s) => s.runsFor === task.id);
  const progress = useSessionStore((s) => s.byTask[task.id]) ?? IDLE;
  const start = useSessionStore((s) => s.start);
  const openThread = useSessionStore((s) => s.openThread);
  const [copied, setCopied] = useState<string | null>(null);

  const thread = newestThread(runs, task.id);
  const closed = isClosed(task.status) || Boolean(task.archived_at || task.deleted_at);
  const busy = progress.busy !== null;

  const icon = (which: typeof progress.busy, Icon: typeof Terminal) =>
    progress.busy === which ? (
      <Loader2 size={13} className="shrink-0 animate-spin" />
    ) : (
      <Icon size={13} className="shrink-0" />
    );

  const copy = async () => {
    try {
      await writeText(await api.dispatch.prompt(task.id));
      setCopied("Prompt copied.");
    } catch (e) {
      setCopied(String(e));
    }
  };

  const latest = thread && (
    <button
      type="button"
      disabled={busy}
      onClick={() => void openThread(task.id, thread)}
      className={cn(BUTTON, target === "t3" ? PRIMARY : SECONDARY)}
    >
      {icon("latest", ArrowUpRight)}
      <span className="truncate">
        {target === "t3" ? "Open latest thread" : "Open CX Code thread"}
      </span>
    </button>
  );

  return (
    <section
      aria-label={target === "t3" ? "CX Code" : "Herdr"}
      data-testid="code-session"
      className="flex shrink-0 flex-col gap-1.5"
    >
      <div className="flex items-center gap-2">
        <h3 className="cx-panel-label">{target === "t3" ? "CX Code" : "Herdr"}</h3>
        {progress.startedOn && (
          <span className="ml-auto flex items-center gap-1 text-[11px] text-success">
            <CheckCircle2 size={11} />
            Started on {progress.startedOn}
          </span>
        )}
      </div>

      <div className="cx-panel overflow-hidden">
        <div className="flex flex-col gap-2.5 p-3">
          <RunOnField task={task} />

          <div className="flex items-stretch gap-2">
            {target === "herdr" ? (
              <>
                <button
                  type="button"
                  disabled={busy || closed}
                  onClick={() => void start(task.id, true)}
                  className={cn(BUTTON, PRIMARY)}
                >
                  {icon("open", Terminal)}
                  Open in Claude
                </button>
                {latest}
              </>
            ) : !loaded ? (
              // Not the start buttons yet: one of them would become "Open latest
              // thread" under the pointer.
              <span
                role="status"
                className="flex h-[34px] flex-1 items-center justify-center gap-1.5 text-[11px] text-content-faint"
              >
                <Loader2 size={12} className="animate-spin" />
                Checking for threads…
              </span>
            ) : thread ? (
              <>
                {!closed && (
                  <NewThreadMenu
                    busy={busy}
                    working={progress.busy === "stay" || progress.busy === "open"}
                    onStart={(follow) => void start(task.id, follow)}
                  />
                )}
                {latest}
              </>
            ) : (
              <>
                <button
                  type="button"
                  disabled={busy || closed}
                  title="Start a CX Code thread and stay here"
                  onClick={() => void start(task.id, false)}
                  className={cn(BUTTON, SECONDARY)}
                >
                  {icon("stay", CirclePlay)}
                  Start &amp; stay
                </button>
                <button
                  type="button"
                  disabled={busy || closed}
                  title="Start a CX Code thread and show it"
                  onClick={() => void start(task.id, true)}
                  className={cn(BUTTON, PRIMARY)}
                >
                  {icon("open", ArrowUpRight)}
                  Start &amp; open
                </button>
              </>
            )}
            <button
              type="button"
              aria-label="Copy prompt"
              title="Copy the prompt, to paste into a session you open yourself"
              onClick={() => void copy()}
              className="shrink-0 rounded-lg border border-border bg-surface px-2.5 text-content-muted hover:bg-content/8 hover:text-content"
            >
              <Clipboard size={12} />
            </button>
          </div>

          {(progress.note ?? copied) && (
            <p
              role="status"
              className={cn(
                "text-[11px] leading-relaxed",
                progress.note && progress.problem ? "text-warning" : "text-content-muted"
              )}
            >
              {progress.note ?? copied}
            </p>
          )}
        </div>
        {children}
      </div>
    </section>
  );
}

function NewThreadMenu({
  busy,
  working,
  onStart,
}: {
  busy: boolean;
  working: boolean;
  onStart: (follow: boolean) => void;
}) {
  const item =
    "flex cursor-default select-none items-center gap-2 rounded-md px-2 py-1.5 text-[13px] text-content-secondary outline-none data-[highlighted]:bg-accent data-[highlighted]:text-on-accent";
  return (
    <Dropdown.Root>
      <Dropdown.Trigger asChild>
        <button type="button" disabled={busy} className={cn(BUTTON, SECONDARY)}>
          {working && <Loader2 size={13} className="shrink-0 animate-spin" />}
          New thread
          <ChevronDown size={12} className="shrink-0 text-content-faint" />
        </button>
      </Dropdown.Trigger>
      <Dropdown.Portal>
        {/* OPAQUE: menus portal to the window root (gotcha #22). */}
        <Dropdown.Content
          align="start"
          sideOffset={4}
          collisionPadding={10}
          className="z-50 w-44 rounded-lg border border-border bg-elevated p-1 shadow-2xl"
        >
          <Dropdown.Item className={item} onSelect={() => onStart(false)}>
            <CirclePlay size={13} />
            Start &amp; stay
          </Dropdown.Item>
          <Dropdown.Item className={item} onSelect={() => onStart(true)}>
            <ArrowUpRight size={13} />
            Start &amp; open
          </Dropdown.Item>
        </Dropdown.Content>
      </Dropdown.Portal>
    </Dropdown.Root>
  );
}
