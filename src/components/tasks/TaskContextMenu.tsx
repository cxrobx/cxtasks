import {
  Archive,
  ArchiveRestore,
  ArrowUpRight,
  CalendarClock,
  CalendarOff,
  CalendarPlus,
  CircleDot,
  Clipboard,
  FolderOpen,
  Flag,
  RotateCcw,
  Terminal,
  Trash2,
} from "lucide-react";
import { open as openPath } from "@tauri-apps/plugin-shell";
import { writeText } from "@tauri-apps/plugin-clipboard-manager";
import * as Menu from "@/components/shared/Menu";
import { api } from "@/lib/tauri";
import { isClosed, STATUS_LABELS } from "@/lib/format";
import { useSessionStore } from "@/stores/sessionStore";
import { useTaskStore } from "@/stores/taskStore";
import { useUiStore } from "@/stores/uiStore";
import { USER_STATUSES, type Task } from "@/types/task";

/**
 * Task-row right-click menu. Items call the same store actions as the buttons, so ⌘Z works with
 * nothing extra.
 */

const PRIORITIES = [
  { p: 0, label: "P0 — Highest" },
  { p: 1, label: "P1" },
  { p: 2, label: "P2" },
  { p: 3, label: "P3 — Lowest" },
];

/** 5pm local, `n` days out — the same instant the native menu wrote, so a due
 *  date set from the menu still lands where the rest of the app expects it. */
function atFivePm(daysOut: number): string {
  const d = new Date();
  d.setDate(d.getDate() + daysOut);
  d.setHours(17, 0, 0, 0);
  return d.toISOString();
}

export default function TaskContextMenu({
  task,
  children,
  triggerClassName,
  onOpen,
}: {
  task: Task;
  children: React.ReactNode;
  triggerClassName?: string;
  /**
   * Fired as the menu opens. It lives HERE because a row `onContextMenu` calling `stopPropagation`
   * stops the event reaching Radix's trigger.
   */
  onOpen?: () => void;
}) {
  const patch = useTaskStore((s) => s.patch);
  const complete = useTaskStore((s) => s.complete);
  const trash = useTaskStore((s) => s.trash);
  const restore = useTaskStore((s) => s.restore);
  const archive = useTaskStore((s) => s.archive);
  const unarchive = useTaskStore((s) => s.unarchive);
  const sessionTarget = useUiStore((s) => s.sessionTarget);
  const openSession = useSessionStore((s) => s.open);

  // Mirrors `Task::is_dispatchable` — a whitespace-only repo is not a repo.
  const hasRepo = Boolean(task.repo_path && task.repo_path.trim() !== "");
  const trashed = task.deleted_at !== null;
  const archived = task.archived_at !== null;
  return (
    <Menu.Root onOpenChange={(open) => open && onOpen?.()}>
      <Menu.Trigger className={triggerClassName}>{children}</Menu.Trigger>
      <Menu.Content>
        {/* One item, not a start and an open: the latest thread if the task
            has one, else a new one. The task page has the finer choice. */}
        <Menu.Item
          icon={sessionTarget === "t3" ? ArrowUpRight : Terminal}
          label={sessionTarget === "t3" ? "Open in CX Code" : "Open in Claude"}
          disabled={trashed || archived || isClosed(task.status)}
          onSelect={() => void openSession(task.id)}
        />
        <Menu.Item
          icon={Clipboard}
          label="Copy Seed Prompt"
          onSelect={() => {
            void api.dispatch.prompt(task.id).then((p) => writeText(p));
          }}
        />

        <Menu.Separator />

        <Menu.SubMenu icon={CircleDot} label="Status">
          {/* USER_STATUSES, not TASK_STATUSES: picking `queued` would enter the drain queue past
              `queue_background`'s checks.
              A queued task shows no tick. */}
          {USER_STATUSES.map((s) => (
            <Menu.Item
              key={s}
              label={STATUS_LABELS[s]}
              checked={task.status === s}
              onSelect={() => {
                if (s === task.status) return;
                // Done goes through `complete`, never a bare status patch: it
                // is what materializes the next instance of a recurring task
                // and records an undo that takes that instance back away.
                if (s === "done") void complete(task.id);
                else void patch(task.id, { status: s });
              }}
            />
          ))}
        </Menu.SubMenu>

        <Menu.SubMenu icon={Flag} label="Priority">
          {PRIORITIES.map(({ p, label }) => (
            <Menu.Item
              key={p}
              label={label}
              // P0 is the HIGHEST priority (invariant 9), so this list reads
              // top-down as most to least urgent, not the reverse.
              checked={task.priority === p}
              onSelect={() => void patch(task.id, { priority: p })}
            />
          ))}
        </Menu.SubMenu>

        <Menu.SubMenu icon={CalendarClock} label="Due">
          <Menu.Item
            icon={CalendarPlus}
            label="Due Today"
            onSelect={() => void patch(task.id, { due_at: atFivePm(0) })}
          />
          <Menu.Item
            icon={CalendarPlus}
            label="Due Tomorrow"
            onSelect={() => void patch(task.id, { due_at: atFivePm(1) })}
          />
          <Menu.Item
            icon={CalendarOff}
            label="Clear Due Date"
            disabled={task.due_at === null}
            // Explicit null, not omission: absent means "leave alone" in
            // `TaskPatch`, so omitting it would make this item do nothing.
            onSelect={() => void patch(task.id, { due_at: null })}
          />
        </Menu.SubMenu>

        <Menu.Separator />

        <Menu.Item
          icon={FolderOpen}
          label="Reveal Repo in Finder"
          disabled={!hasRepo}
          onSelect={() => {
            if (task.repo_path) void openPath(task.repo_path);
          }}
        />
        <Menu.Item
          icon={archived ? ArchiveRestore : Archive}
          label={archived ? "Move Back to Tasks" : "Archive"}
          // While in the Trash, restore first — archiving something already set
          // aside twice over has no meaning.
          disabled={trashed}
          onSelect={() => {
            if (archived) void unarchive(task.id);
            else void archive(task.id);
          }}
        />
        {/* "Move to Trash", not "Delete": the label is the promise that this is
            undoable, and it matches ⌘⌫ in Finder. Permanent deletion lives in
            the Trash view behind a confirm and is deliberately absent here. */}
        <Menu.Item
          icon={trashed ? RotateCcw : Trash2}
          label={trashed ? "Put Back" : "Move to Trash"}
          danger={!trashed}
          onSelect={() => {
            if (trashed) void restore(task.id);
            else void trash(task.id);
          }}
        />
      </Menu.Content>
    </Menu.Root>
  );
}
