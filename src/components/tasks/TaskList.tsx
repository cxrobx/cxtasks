import {
  Fragment,
  useEffect,
  useRef,
  useState,
  type DragEvent,
  type ReactNode,
} from "react";
import { useVirtualizer } from "@tanstack/react-virtual";
import { confirm } from "@tauri-apps/plugin-dialog";
import {
  Ban,
  CalendarClock,
  CheckCircle2,
  ChevronDown,
  ChevronRight,
  CircleAlert,
  Flag,
  GripVertical,
  Plus,
  RefreshCw,
  Repeat,
  Trash2,
  Undo2,
  X,
  Zap,
} from "lucide-react";
import { cn } from "@/lib/utils";
import {
  formatAge,
  formatDue,
  formatShortId,
  isClosed,
  isDecision,
  isDeferred,
  isOverdue,
  isTripwireArmed,
  DECISION_TAG,
  describeTripwire,
  MONITOR_STATES,
  monitorFinding,
  monitorState,
  orderTagsByKind,
  tripwireUnchecked,
  PRIORITY_COLORS,
  PRIORITY_EDGE,
  STATUS_LABELS,
  statusClass,
} from "@/lib/format";
import { focusedTasks } from "@/lib/urgency";
import { useTaskStore } from "@/stores/taskStore";
import TaskContextMenu from "./TaskContextMenu";
import {
  DENSITY_ROW_ESTIMATE,
  GROUP_BY_OPTIONS,
  useUiStore,
  type GroupBy,
} from "@/stores/uiStore";
import { BulkActionBar } from "@/components/tasks/BulkActionBar";
import { CompleteBox } from "@/components/shared/CompleteBox";
import { DateField } from "@/components/shared/DateField";
import { ReferenceChip } from "@/components/shared/ReferenceChip";
import { TagMark } from "@/components/shared/TagMark";
import {
  PRIORITY_LOWEST,
  RETENTION_DAYS,
  type Section,
  type Task,
  TripwireRuntime,
} from "@/types/task";

/**
 * One block of the grouped board, shared by sections and projects so collapse, drop highlighting
 * and the
 * render order used for shift-click ranges behave the same.
 */
interface Group {
  /** React key and collapse key. Section groups use the section's UUID;
   * project groups carry a `project:` prefix so a project can never collide
   * with a section id, whatever it's called. */
  key: string;
  /** Only saved sections can be reordered; derived groups stay in their order. */
  sectionId?: string;
  label: string;
  rows: Task[];
  /** Trailing header controls. Sections only — a project has no milestone. */
  controls?: ReactNode;
  /** Move what was dragged into this group — a SET, because a drag that starts
   * on a selected row carries the whole selection. Every implementation takes
   * the list, so none of them can quietly act on one row of six. */
  onDropTasks: (ids: string[]) => void;
  /** Does this task already render here? Drives the drop highlight, so it must
   * agree with the bucketing above — a highlight on the group a task is
   * already in promises a move that won't happen. */
  holds: (task: Task) => boolean;
  /** Shown when the group has no rows, and (while a drag is in flight) when it
   * is collapsed — a collapsed group shrinks to its header, which is a hard
   * thing to hit mid-drag. */
  dropHint: string;
  /** Keep rendering when empty. True for sections, which exist whether or not
   * anything is filed into them; false for a derived group, which is only
   * there because it has rows. */
  persistent?: boolean;
  /** The "everything else" bucket — quieter, and it has no name of its own. */
  dim?: boolean;
}

export function TaskList() {
  const allTasks = useTaskStore((s) => s.tasks);
  const selectedId = useTaskStore((s) => s.selectedId);
  const loading = useTaskStore((s) => s.loading);
  const flashIds = useTaskStore((s) => s.flashIds);
  const blockedIds = useTaskStore((s) => s.blockedIds);
  const tagsByTask = useTaskStore((s) => s.tagsByTask);
  const tripwireByTask = useTaskStore((s) => s.tripwireByTask);
  /** The urgency pill is pressed, so this list is only the rows it counted. */
  const focus = useUiStore((s) => s.todayFocus);
  const setTodayFocus = useUiStore((s) => s.setTodayFocus);
  const tasks = focusedTasks(allTasks, tripwireByTask, focus);
  const complete = useTaskStore((s) => s.complete);
  const reorder = useTaskStore((s) => s.reorder);
  const sections = useTaskStore((s) => s.sections);
  const createSection = useTaskStore((s) => s.createSection);
  const deleteSection = useTaskStore((s) => s.deleteSection);
  const reorderSections = useTaskStore((s) => s.reorderSections);
  const moveTasksToSection = useTaskStore((s) => s.moveTasksToSection);
  const setTasksProject = useTaskStore((s) => s.setTasksProject);
  const view = useTaskStore((s) => s.view);
  const setView = useTaskStore((s) => s.setView);
  const countdowns = useTaskStore((s) => s.countdowns);
  const restore = useTaskStore((s) => s.restore);
  const unarchive = useTaskStore((s) => s.unarchive);
  const destroy = useTaskStore((s) => s.destroy);
  const emptyTrash = useTaskStore((s) => s.emptyTrash);
  const checkedIds = useTaskStore((s) => s.checkedIds);
  const rowClick = useTaskStore((s) => s.rowClick);
  const patch = useTaskStore((s) => s.patch);
  const activeProject = useTaskStore((s) => s.activeProject);
  const projectRecords = useTaskStore((s) => s.projectRecords);
  const revealTick = useTaskStore((s) => s.revealTick);
  const groupBy = useUiStore((s) => s.groupBy);
  /**
   * Manual order only means something under the default sort: under another, a drop would scramble
   * `tasks.sort_order`. So it is disabled and said.
   */
  const sortKey = useUiStore((s) => s.sort.key);
  // Nor under the urgency filter, where a drop would write positions for the
  // rows you can see and shuffle them against the ones you can't.
  const reorderable = sortKey === "default" && focus === null;
  const density = useUiStore((s) => s.density);
  const setGroupBy = useUiStore((s) => s.setGroupBy);
  const hidden = view === "trash" || view === "archive";
  const [newSection, setNewSection] = useState<string | null>(null);
  const [collapsed, setCollapsed] = useState<string[]>([]);

  const parentRef = useRef<HTMLDivElement>(null);
  /** The grouped board's scroller. Separate from `parentRef` (the
   * virtualizer's) so a reveal can only ever find a row in the list that is
   * actually rendered. */
  const groupedRef = useRef<HTMLDivElement>(null);
  const [dragId, setDragId] = useState<string | null>(null);
  const [dropId, setDropId] = useState<string | null>(null);
  /**
   * Group under the pointer; `undefined` = none. "Everything else" is a real target, how a task
   * leaves a section or project.
   */
  const [dropGroup, setDropGroup] = useState<string | undefined>(undefined);
  const [dragSectionId, setDragSectionId] = useState<string | null>(null);
  const [dropSection, setDropSection] = useState<{
    id: string;
    edge: "before" | "after";
  } | null>(null);

  /** A checked row drags the WHOLE selection; an unchecked row drags alone without joining it. */
  const moving: string[] = !dragId
    ? []
    : checkedIds.includes(dragId)
      ? checkedIds
      : [dragId];

  const endDrag = () => {
    setDragId(null);
    setDropId(null);
    setDropGroup(undefined);
    setDragSectionId(null);
    setDropSection(null);
  };

  const moveSection = (source: string, target: string, edge: "before" | "after") => {
    if (source === target) return;
    const ids = sections.map((s) => s.id);
    const from = ids.indexOf(source);
    if (from === -1 || !ids.includes(target)) return;
    ids.splice(from, 1);
    ids.splice(ids.indexOf(target) + (edge === "after" ? 1 : 0), 0, source);
    void reorderSections(ids);
  };

  const handleDrop = (targetId: string) => {
    if (!reorderable) {
      endDrag();
      return;
    }
    if (!dragId || dragId === targetId) {
      endDrag();
      return;
    }
    const ids = tasks.map((t) => t.id);
    const from = ids.indexOf(dragId);
    const to = ids.indexOf(targetId);
    if (from === -1 || to === -1) return;
    ids.splice(to, 0, ids.splice(from, 1)[0]!);
    endDrag();
    void reorder(ids);
  };

  const virtualizer = useVirtualizer({
    count: tasks.length,
    getScrollElement: () => parentRef.current,
    // Per density and must track padding, or the scrollbar jumps during the first scroll (gotcha
    // #33).
    estimateSize: () => DENSITY_ROW_ESTIMATE[density],
    overscan: 8,
    // Stable keys + measureElement — without both, virtualized rows recycle
    // onto the wrong task and the list visibly scrambles (cxmail hit this).
    getItemKey: (index) => tasks[index]?.id ?? index,
  });

  /**
   * Live projects under the sidebar selection, so an area's roll-up (`db::projects::expand_scope`)
   * can be grouped.
   * Archived children are excluded in both places.
   */
  const nested =
    activeProject === null
      ? []
      : projectRecords.filter(
          (p) =>
            p.parent !== null &&
            p.parent.toLowerCase() === activeProject.toLowerCase()
        );

  /**
   * The grouping actually applied, which is not always the one stored.
   *
   * Two overrides, both resolved HERE rather than by writing a different value
   * back into the store. The Trash and the Archive are never grouped — they
   * have their own header, and carving up deleted work by the project it used
   * to belong to is filing you'd only ever do to things you're not doing. And
   * grouping by project inside a scope that holds no projects would draw a
   * single header over the whole list. Storing the fallback would be the real
   * bug: the mode has to come back the moment you leave, and a preference that
   * silently rewrites itself as you navigate is one you stop trusting.
   *
   * `nested.length === 0` and not `activeProject !== null`, which is what this
   * used to say — before areas existed, being inside one meant every row shared
   * a project. An area with projects under it is the case that broke that.
   */
  // The urgency filter is a short answer to one question, so it isn't carved up.
  const mode: GroupBy = hidden || focus !== null
    ? "none"
    : groupBy === "project" && activeProject !== null && nested.length === 0
      ? "section"
      : groupBy;

  /**
   * Sections: the hand-curated grouping. Unchanged from what this list has
   * always done — every section renders whether or not it holds anything, and
   * the Ungrouped bucket is how a task gets back out of one.
   */
  const sectionGroups = (rows: Task[]): Group[] => {
    if (sections.length === 0) return [];
    const bySection = new Map<string, Task[]>();
    for (const s of sections) bySection.set(s.id, []);
    const loose: Task[] = [];
    // An unlisted `section_id` (another project's, or deleted mid-session) falls to Ungrouped;
    // `keyOf` repeats the check so the drop highlight agrees.
    const keyOf = (t: Task) =>
      t.section_id && bySection.has(t.section_id) ? t.section_id : "section:none";
    for (const t of rows) (bySection.get(keyOf(t)) ?? loose).push(t);

    return [
      ...sections.map((sec) => ({
        key: sec.id,
        sectionId: sec.id,
        label: sec.name,
        rows: bySection.get(sec.id) ?? [],
        controls: (
          <>
            <MilestoneControls section={sec} />
            <button
              type="button"
              aria-label={`Delete section ${sec.name}`}
              title="Delete section (tasks are kept, just ungrouped)"
              onClick={() => void deleteSection(sec.id)}
              className="opacity-0 transition-opacity group-hover:opacity-100"
            >
              <X size={11} className="text-content-faint hover:text-error" />
            </button>
          </>
        ),
        onDropTasks: (ids: string[]) => void moveTasksToSection(ids, sec.id),
        holds: (t: Task) => keyOf(t) === sec.id,
        dropHint: `Drop here to file into ${sec.name}.`,
        persistent: true,
      })),
      {
        key: "section:none",
        label: "Ungrouped",
        rows: loose,
        onDropTasks: (ids: string[]) => void moveTasksToSection(ids, null),
        holds: (t: Task) => keyOf(t) === "section:none",
        dropHint: "Drop here to take a task out of its section.",
        dim: true,
      },
    ];
  };

  /** Project grouping, for Inbox, Today and Open, which cut across the whole portfolio. */
  const projectGroups = (rows: Task[]): Group[] => {
    const byProject = new Map<string, Task[]>();
    const loose: Task[] = [];
    for (const t of rows) {
      if (!t.project) {
        loose.push(t);
        continue;
      }
      const rows = byProject.get(t.project);
      if (rows) rows.push(t);
      else byProject.set(t.project, [t]);
    }
    // Nothing here carries a project, so there is nothing to group BY. Fall
    // through to the flat list rather than draw one "No project" header over
    // the entire view, which says nothing and costs a row.
    if (byProject.size === 0) return [];

    // Keep the hand-set sidebar order. A project with tasks but no `projects` row goes
    // alphabetically after,
    // never dropped.
    const rank = new Map(projectRecords.map((p, i) => [p.name, i]));
    const names = [...byProject.keys()].sort((a, b) => {
      const ra = rank.get(a);
      const rb = rank.get(b);
      if (ra !== undefined && rb !== undefined) return ra - rb;
      if (ra !== undefined) return -1;
      if (rb !== undefined) return 1;
      return a.localeCompare(b);
    });

    return [
      ...names.map((name) => ({
        key: `project:${name}`,
        label: name,
        rows: byProject.get(name) ?? [],
        // Dropping re-files the task (writes `tasks.project`), matching section drops.
        onDropTasks: (ids: string[]) => void setTasksProject(ids, name),
        holds: (t: Task) => t.project === name,
        dropHint: `Drop here to move a task into ${name}.`,
      })),
      {
        key: "project:none",
        label: "No project",
        rows: loose,
        onDropTasks: (ids: string[]) => void setTasksProject(ids, null),
        holds: (t: Task) => !t.project,
        dropHint: "Drop here to take a task out of its project.",
        dim: true,
      },
    ];
  };

  /**
   * Waiting groups by WHY. The date gate is judged first, as the runner does (invariant 26).
   * Reasons are derived, so nothing can be dragged into one.
   */
  const waitingGroups = (): Group[] => {
    const kinds = [
      {
        key: "waiting:date",
        label: "Until a date",
        hint: "Deferred — a reason is derived from the row, not somewhere a task can be dropped.",
      },
      {
        key: "waiting:condition",
        label: "Until a condition",
        hint: "An armed tripwire — the runner checks it; the last answer is under the title.",
      },
      {
        key: "waiting:task",
        label: "Behind another task",
        hint: "Blocked by an open task — released the moment that task closes.",
      },
      {
        key: "waiting:blocked",
        label: "Waiting on something",
        hint: "A written reason — outside CXTasks — that has to clear before this can move. The reason is under the title.",
      },
    ];
    const kindOf = (t: Task): string =>
      isDeferred(t)
        ? "waiting:date"
        : isTripwireArmed(t)
          ? "waiting:condition"
          : blockedIds.includes(t.id)
            ? "waiting:task"
            : "waiting:blocked";
    return kinds
      .map((k) => ({
        key: k.key,
        label: k.label,
        rows: tasks.filter((t) => kindOf(t) === k.key),
        onDropTasks: () => {},
        holds: (t: Task) => kindOf(t) === k.key,
        dropHint: k.hint,
      }))
      .filter((g) => g.rows.length > 0);
  };

  /**
   * Today's Decide strip: open decisions (`DECISION_TAG`) first, since only a person can move them
   * (`DecideLine`).
   */
  const decisionRows =
    view === "today" && !hidden ? tasks.filter((t) => isDecision(tagsByTask[t.id])) : [];
  const decisionIds = new Set(decisionRows.map((t) => t.id));
  const undecided = decisionRows.length ? tasks.filter((t) => !decisionIds.has(t.id)) : tasks;

  const base: Group[] =
    mode === "project"
      ? projectGroups(undecided)
      : mode === "section"
        ? sectionGroups(undecided)
        : [];
  const groups: Group[] =
    view === "waiting" && !hidden
      ? waitingGroups()
      : decisionRows.length === 0
        ? base
        : [
            {
              key: "today:decide",
              label: "Decide",
              rows: decisionRows,
              onDropTasks: () => {},
              holds: (t: Task) => decisionIds.has(t.id),
              dropHint:
                "A decision is a question for you, not a drop target — tag a task `decision` to put it here.",
            },
            // With no grouping preference the rest of the day still needs a
            // group to live in, or the strip would be the whole list.
            ...(base.length
              ? base
              : undecided.length
                ? [
                    {
                      key: "today:rest",
                      label: "Today",
                      rows: undecided,
                      onDropTasks: () => {},
                      holds: (t: Task) => !decisionIds.has(t.id),
                      dropHint: "",
                      dim: true,
                    },
                  ]
                : []),
          ];

  /**
   * Scroll a REVEALED row into view. Keyed on `revealTick`, never `selectedId`, so clicks don't
   * move the list.
   * Two commits, because an expanded group's rows aren't in the DOM until re-render.
   */
  const [pendingReveal, setPendingReveal] = useState<string | null>(null);

  useEffect(() => {
    if (revealTick === 0 || !selectedId) return;
    // A reveal outranks the urgency filter, which may be hiding the row.
    if (!tasks.some((t) => t.id === selectedId)) setTodayFocus(null);
    const holder = groups.find((g) => g.rows.some((t) => t.id === selectedId));
    if (holder) setCollapsed((c) => c.filter((k) => k !== holder.key));
    setPendingReveal(selectedId);
    // Intentionally keyed on the tick alone. `groups` is rebuilt every render,
    // so depending on it would re-fire this forever; `selectedId` and `groups`
    // are read at the moment the reveal lands, which is the only moment that
    // matters.
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [revealTick]);

  useEffect(() => {
    if (!pendingReveal) return;
    setPendingReveal(null);
    // The grouped board scrolls the element; the virtualized list may not have the row mounted, so
    // use the virtualizer.
    if (groups.length > 0) {
      groupedRef.current
        ?.querySelector(`[data-task-id="${pendingReveal}"]`)
        ?.scrollIntoView({ block: "center" });
      return;
    }
    const index = tasks.findIndex((t) => t.id === pendingReveal);
    if (index !== -1) virtualizer.scrollToIndex(index, { align: "center" });
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [pendingReveal]);

  /** Row props that only exist in the Trash/Archive, shared by both render
   * paths so the two can't drift. */
  const hiddenRowProps = (task: Task) =>
    hidden
      ? {
          onRestore: () =>
            void (view === "trash" ? restore(task.id) : unarchive(task.id)),
          daysLeft: countdowns[task.id],
          onDestroy:
            view === "trash"
              ? async () => {
                  // The one destructive action left in the app, so it's the one
                  // place a confirm earns its interruption — a native dialog,
                  // naming the task, with the irreversibility spelled out.
                  const ok = await confirm(
                    `Permanently delete "${task.title}"? This cannot be undone.`,
                    { title: "Delete Task", kind: "warning", okLabel: "Delete" }
                  );
                  if (ok) await destroy(task.id);
                }
              : undefined,
        }
      : {};

  /** `order` is the RENDERED id order, so a shift-click range means the rows between on screen. */
  const rowProps = (task: Task, order: string[]) => ({
    checked: checkedIds.includes(task.id),
    onSelect: (mods: { meta: boolean; shift: boolean; toggleOpen?: boolean }) =>
      rowClick(task.id, mods, order),
    onComplete: () => void complete(task.id),
    onReopen: () => void patch(task.id, { status: "todo" }),
  });

  /**
   * The only way to reach the Trash: `search_tasks` excludes trashed tasks (archived ones still
   * match).
   */
  const hiddenSegments = (
    <div
      role="tablist"
      aria-label="Set-aside tasks"
      className="flex shrink-0 items-center gap-px rounded-md border border-border-subtle p-px"
    >
      {(["archive", "trash"] as const).map((k) => (
        <button
          key={k}
          type="button"
          role="tab"
          aria-selected={view === k}
          onClick={() => void setView(k)}
          className={cn(
            "rounded-[5px] px-2 py-0.5 transition-colors duration-75",
            // The accent carries its own text color (`on-accent`), readable at the
            // 11px this header sets. The medium weight thickens the strokes.
            view === k
              ? "bg-accent font-medium text-on-accent"
              : "text-content-secondary hover:bg-content/8 hover:text-content"
          )}
        >
          {k === "archive" ? "Archived" : "Trash"}
        </button>
      ))}
    </div>
  );

  // Trash and Archive get their own header. Sections are a way of organising
  // work you're doing, which neither of these is — offering "+ Section" in the
  // Trash invites you to file things you've deleted.
  const hiddenHeader = (
    <div className="flex items-center gap-2 border-b border-border-subtle px-3 py-1.5 text-[11px] text-content-faint">
      {hiddenSegments}
      {view === "trash" ? (
        <>
          <span className="truncate">Removed after {RETENTION_DAYS} days.</span>
          {tasks.length > 0 && (
            <button
              type="button"
              onClick={async () => {
                // `countdowns` covers every trashed row, `tasks` only batch roots; an irreversible
                // confirm must not under-report.
                const total = Object.keys(countdowns).length || tasks.length;
                const ok = await confirm(
                  `Permanently delete ${total} task${total === 1 ? "" : "s"}? This cannot be undone.`,
                  { title: "Empty Trash", kind: "warning", okLabel: "Empty Trash" }
                );
                if (ok) await emptyTrash();
              }}
              className="ml-auto rounded px-1.5 py-0.5 text-error hover:bg-error/10"
            >
              Empty Trash
            </button>
          )}
        </>
      ) : (
        <span className="truncate">
          Never deleted. Still turns up in search.
        </span>
      )}
    </div>
  );

  /**
   * `radiogroup`, since these re-carve the same rows. It shows the mode actually in force (see
   * `mode`).
   */
  const groupSegments = (
    <div
      role="radiogroup"
      aria-label="Group tasks by"
      className="ml-auto flex shrink-0 items-center gap-px rounded-md border border-border-subtle p-px text-[11px]"
    >
      {GROUP_BY_OPTIONS.map((opt) => {
        // Disabled when every task is already in this project, except an AREA holding projects.
        // Same condition as `mode`'s fallback, read from one place.
        const dead =
          opt.value === "project" && activeProject !== null && nested.length === 0;
        return (
          <button
            key={opt.value}
            type="button"
            role="radio"
            aria-checked={mode === opt.value}
            disabled={dead}
            title={
              dead
                ? `Everything here is already in ${activeProject}.`
                : undefined
            }
            onClick={() => setGroupBy(opt.value)}
            className={cn(
              "rounded-[5px] px-2 py-0.5 transition-colors duration-75",
              mode === opt.value
                ? "bg-accent font-medium text-on-accent"
                : "text-content-secondary hover:bg-content/8 hover:text-content",
              dead && "cursor-default opacity-40 hover:bg-transparent hover:text-content-secondary"
            )}
          >
            {opt.label}
          </button>
        );
      })}
    </div>
  );

  const sectionHeader = hidden ? (
    hiddenHeader
  ) : (
    <div className="flex items-center gap-2 border-b border-border-subtle px-3 py-1.5">
      {/* "+ Section" only while sections are shown, or the new section seems not to be created. */}
      {mode !== "section" ? null : newSection !== null ? (
        <input
          autoFocus
          value={newSection}
          placeholder="Section name…"
          onChange={(e) => setNewSection(e.target.value)}
          onBlur={() => {
            if (!newSection.trim()) setNewSection(null);
          }}
          onKeyDown={async (e) => {
            if (e.key === "Escape") setNewSection(null);
            else if (e.key === "Enter" && newSection.trim()) {
              await createSection(newSection);
              setNewSection(null);
            }
          }}
          className="w-48 rounded border border-border bg-input px-1.5 py-0.5 text-[11px]"
        />
      ) : (
        <button
          type="button"
          onClick={() => setNewSection("")}
          className="flex items-center gap-1 rounded px-1 py-0.5 text-[11px] text-content-faint hover:bg-content/8 hover:text-content"
        >
          <Plus size={11} />
          Section
        </button>
      )}
      {/* Waiting is grouped by reason and by nothing else — the control would
          be a live-looking switch that changes nothing (the same argument as
          the disabled project segment above). */}
      {view === "waiting" ? null : groupSegments}
    </div>
  );

  if (!loading && tasks.length === 0 && groups.length === 0) {
    return (
      <div className="flex h-full flex-col">
        {sectionHeader}
        <div className="flex flex-1 items-center justify-center text-content-faint">
          {focus ? "No more matches. Click the pill to see the rest of Today." : "Nothing here."}
        </div>
      </div>
    );
  }

  // Grouped views are plain-scrolled, not virtualized: they are tens of rows. The ungrouped path
  // keeps the virtualizer.
  if (groups.length > 0) {
    // Derived groups show only with rows, but during a drag the empty "everything else" bucket
    // must appear,
    // or there is no way back out.
    const visible = groups.filter(
      (g) => g.persistent || g.rows.length > 0 || dragId !== null
    );

    // The rendered order, group by group. This is what a shift-click range is
    // measured against — a range has to mean the rows between two clicks ON
    // SCREEN, which in a grouped list is nothing like `tasks` order.
    const renderOrder = visible.flatMap((g) => g.rows.map((t) => t.id));

    const renderRows = (rows: Task[]) =>
      rows.map((task) => (
        <div key={task.id} className="px-2 pb-1.5">
          <TaskRow
            task={task}
            selected={task.id === selectedId}
            flashing={flashIds.includes(task.id)}
            blocked={blockedIds.includes(task.id)}
            tags={tagsByTask[task.id]}
            tripwire={tripwireByTask[task.id]}
            // Two view-specific props the row otherwise ignores: Waiting reads
            // what the last check said and how long the row has sat; Decide
            // takes the one-line call.
            waitingSince={view === "waiting" ? task.created_at : undefined}
            onDecide={
              decisionIds.has(task.id)
                ? (answer: string) => void complete(task.id, answer)
                : undefined
            }
            // Every row being dragged dims, the only sign the drop moves them all.
            dragging={moving.includes(task.id)}
            onDragStart={() => {
              endDrag();
              setDragId(task.id);
            }}
            onDragEnd={endDrag}
            // The header a few pixels above already says the project; printing
            // it on every row as well turns a real signal into wallpaper.
            hideProject={mode === "project"}
            {...rowProps(task, renderOrder)}
          />
      </div>
      ));

    /**
     * Shared drop wiring: rows don't handle drops, so anywhere in the block moves the drag into
     * this group.
     */
    const dropZone = (group: Group) => ({
      onDragOver: (e: DragEvent<HTMLDivElement>) => {
        if (dragSectionId) {
          if (!group.sectionId || group.sectionId === dragSectionId) {
            setDropSection(null);
            return;
          }
          e.preventDefault();
          e.dataTransfer.dropEffect = "move";
          const rect = e.currentTarget.getBoundingClientRect();
          setDropSection({
            id: group.sectionId,
            edge: e.clientY < rect.top + rect.height / 2 ? "before" : "after",
          });
          return;
        }
        if (!dragId) return;
        e.preventDefault();
        setDropGroup(group.key);
      },
      onDrop: (e: DragEvent) => {
        e.preventDefault();
        if (dragSectionId) {
          if (group.sectionId && dropSection?.id === group.sectionId) {
            moveSection(dragSectionId, group.sectionId, dropSection.edge);
          }
        } else if (moving.length > 0) group.onDropTasks(moving);
        endDrag();
      },
      onDragLeave: (e: DragEvent<HTMLDivElement>) => {
        if (e.relatedTarget instanceof Node && e.currentTarget.contains(e.relatedTarget)) return;
        setDropSection((current) => current?.id === group.sectionId ? null : current);
      },
    });

    /**
     * Light up only a group that would receive something: `some`, since a set can straddle two
     * groups.
     */
    const movingTasks = moving
      .map((id) => tasks.find((t) => t.id === id))
      .filter((t): t is Task => t !== undefined);
    const activeDrop = (group: Group) =>
      dropGroup === group.key && movingTasks.some((t) => !group.holds(t));

    return (
      <div className="flex h-full min-h-0 flex-col">
        {sectionHeader}
        <div ref={groupedRef} className="min-h-0 flex-1 overflow-y-auto">
          {visible.map((group) => {
            // The pill counted every match, so none may hide in a shut group.
            const isCollapsed = focus === null && collapsed.includes(group.key);
            const sectionId = group.sectionId;
            return (
              <div
                key={group.key}
                data-section-id={group.sectionId}
                {...dropZone(group)}
                className={cn(
                  activeDrop(group) && "cx-drop-into",
                  dragSectionId === group.sectionId && "cx-dragging",
                  dropSection?.id === sectionId && dropSection?.edge === "after" && "cx-drop-below"
                )}
              >
                <div className={cn(
                  "group sticky top-0 z-10 flex items-center gap-1.5 bg-base/95 px-3 py-1 backdrop-blur",
                  dropSection?.id === sectionId && dropSection?.edge === "before" && "cx-drop-above"
                )}>
                  {sectionId && sections.length > 1 && (
                    <button
                      type="button"
                      draggable
                      aria-label={`Reorder section ${group.label}`}
                      aria-keyshortcuts="ArrowUp ArrowDown"
                      title="Drag to reorder sections, or focus and use ↑ / ↓"
                      onDragStart={(e) => {
                        e.stopPropagation();
                        // WebKit requires a payload even though local state
                        // identifies the section throughout this drag.
                        e.dataTransfer.setData("text/plain", sectionId);
                        e.dataTransfer.effectAllowed = "move";
                        endDrag();
                        setDragSectionId(sectionId);
                      }}
                      onDragEnd={endDrag}
                      onKeyDown={(e) => {
                        if (e.key !== "ArrowUp" && e.key !== "ArrowDown") return;
                        e.preventDefault();
                        e.stopPropagation();
                        const index = sections.findIndex((s) => s.id === sectionId);
                        const target = sections[index + (e.key === "ArrowUp" ? -1 : 1)];
                        if (target) {
                          moveSection(sectionId, target.id, e.key === "ArrowUp" ? "before" : "after");
                        }
                      }}
                      className="flex size-4 shrink-0 cursor-grab items-center justify-center text-content-faint hover:text-content focus-visible:text-content active:cursor-grabbing"
                    >
                      <GripVertical size={12} />
                    </button>
                  )}
                  <button
                    type="button"
                    onClick={() =>
                      setCollapsed((c) =>
                        c.includes(group.key)
                          ? c.filter((x) => x !== group.key)
                          : [...c, group.key]
                      )
                    }
                    className={cn(
                      "flex items-center gap-1 text-[11px] font-semibold uppercase tracking-wider hover:text-content",
                      group.dim ? "text-content-faint" : "text-content-muted"
                    )}
                  >
                    {isCollapsed ? <ChevronRight size={11} /> : <ChevronDown size={11} />}
                    {group.label}
                  </button>
                  <span className="tabular-nums text-[10px] text-content-faint">
                    {group.rows.length}
                  </span>
                  {group.controls}
                </div>
                {/* A collapsed group gets a landing strip, but only during a drag. */}
                {(group.rows.length === 0 || (isCollapsed && dragId !== null)) && (
                  <p className="px-3 py-2 text-[11px] text-content-faint">
                    {group.rows.length === 0 && dragId === null
                      ? "Drag a task here."
                      : group.dropHint}
                  </p>
                )}
                {!isCollapsed && renderRows(group.rows)}
              </div>
            );
          })}
        </div>
        <BulkActionBar />
      </div>
    );
  }

  const renderOrder = tasks.map((t) => t.id);

  return (
    <div className="flex h-full min-h-0 flex-col">
      {sectionHeader}
      <div ref={parentRef} className="min-h-0 flex-1 overflow-y-auto">
        <div
          style={{ height: virtualizer.getTotalSize() }}
          className="relative w-full"
        >
          {virtualizer.getVirtualItems().map((row) => {
            const task = tasks[row.index];
            if (!task) return null;
            return (
              <div
                key={row.key}
                data-index={row.index}
                ref={virtualizer.measureElement}
                className="absolute left-0 top-0 w-full px-2 pb-1.5"
                style={{ transform: `translateY(${row.start}px)` }}
              >
                <TaskRow
                  task={task}
                  selected={task.id === selectedId}
                  flashing={flashIds.includes(task.id)}
                  blocked={blockedIds.includes(task.id)}
                  tags={tagsByTask[task.id]}
                  tripwire={tripwireByTask[task.id]}
                  // A drag here is a REORDER, and a non-contiguous set has no honest landing, so
                  // it moves only the grabbed row.
                  dragging={dragId === task.id}
                  dropTarget={dropId === task.id}
                  reorderable={reorderable}
                  onDragStart={() => setDragId(task.id)}
                  onDragOver={() => dragId && setDropId(task.id)}
                  onDragEnd={endDrag}
                  onDrop={() => handleDrop(task.id)}
                  {...hiddenRowProps(task)}
                  {...rowProps(task, renderOrder)}
                />
              </div>
            );
          })}
        </div>
      </div>
      <BulkActionBar />
    </div>
  );
}

interface TaskRowProps {
  task: Task;
  selected: boolean;
  flashing?: boolean;
  blocked?: boolean;
  dragging?: boolean;
  dropTarget?: boolean;
  /** A click on the row, modifiers included — this is BOTH "show me this one"
   * and "add this to the set", told apart by what was held down. */
  onSelect: (mods: {
    meta: boolean;
    shift: boolean;
    /** True only for a real click on the row. See `rowClick` — it gates the
     * click-the-same-row-again-to-close behaviour, which the context menu's
     * selection-taking must not trigger. */
    toggleOpen?: boolean;
  }) => void;
  onComplete: () => void;
  /** False turns the row's own drag off — see `reorderable` in `TaskList`.
   * Only the flat path passes it; in a grouped list a drag is a re-file, not
   * a reorder, so the sort has no bearing on it. */
  reorderable?: boolean;
  onDragStart?: () => void;
  onDragOver?: () => void;
  onDragEnd?: () => void;
  onDrop?: () => void;
  /** Set in the Trash/Archive views: replaces the complete check in the
   * trailing cluster with a restore button and, in the Trash, exposes
   * permanent deletion. */
  onRestore?: () => void;
  onDestroy?: () => void;
  /** Days until this task is purged. Trash only. */
  daysLeft?: number;
  /** In the multi-select set — the row is highlighted for it. Nothing in the
   * row is a selection *control* any more; the whole row is. */
  checked?: boolean;
  /** Put a closed task back on the board. Distinct from `onComplete`, which is
   * one-way — see the note on the leading box. */
  onReopen?: () => void;
  /**
   * Drop the `#project` chip when grouped by project; elsewhere it is the only way to see where a
   * task belongs.
   */
  hideProject?: boolean;
  /**
   * Tag names, passed in because tags are many-to-many (`taskStore.tagsByTask` fetches them in one
   * query).
   */
  tags?: string[];
  /** This task's tripwire attempt row, if it has a tripwire. Same delivery as
   * `tags`: a separate table, fetched for the whole board at once. */
  tripwire?: TripwireRuntime;
  /** Set in the Waiting view: print how long the row has sat and, for an armed
   * tripwire, what its last check said — the runtime's `last_note`, the one
   * line that answers "waiting on WHAT, exactly". */
  waitingSince?: string;
  /** Set on a Decide-strip row: a one-line answer closes the task with that
   * line as its handoff. See `DecideLine`. */
  onDecide?: (answer: string) => void;
}

export function TaskRow({
  task,
  selected,
  flashing,
  blocked,
  dragging,
  dropTarget,
  onSelect,
  onComplete,
  reorderable = true,
  onDragStart,
  onDragOver,
  onDragEnd,
  onDrop,
  onRestore,
  onDestroy,
  daysLeft,
  checked = false,
  onReopen,
  hideProject = false,
  tags,
  tripwire,
  waitingSince,
  onDecide,
}: TaskRowProps) {
  const closed = isClosed(task.status);
  const overdue = isOverdue(task);
  const due = formatDue(task.due_at);
  const deferred = isDeferred(task);
  const armed = isTripwireArmed(task);
  const monitor = monitorState(task, tripwire);
  const finding = monitorFinding(task, tripwire);
  // Completing something you've deleted is meaningless, so in the hidden views
  // the trailing action becomes "put it back" instead.
  const restorable = Boolean(onRestore);

  return (
    // Radix needs the trigger to be an ancestor; `contents` keeps it out of layout so the gap
    // holds.
    <TaskContextMenu
      task={task}
      triggerClassName="contents"
      onOpen={() => onSelect({ meta: false, shift: false })}
    >
      <div
        role="option"
        // Both count as selected to assistive tech: a ⌘-clicked row is in the set
        // the bulk bar acts on, and reporting only the focused one would describe
        // a selection of six as a selection of one.
        aria-selected={selected || checked}
        // How `reveal` finds the row to scroll to. The grouped path isn't
        // virtualized and has no index to scroll by, so the id on the element is
        // the only handle the two render paths share.
        data-task-id={task.id}
        draggable={reorderable}
        title={
          reorderable
            ? undefined
            : "Rows can be dragged only in the default sort, with nothing filtered to what's urgent."
        }
        // The row is the selection control; read ⌘/⇧ modifiers here, the only place that sees the
        // event.
        onClick={(e) =>
          onSelect({
            meta: e.metaKey || e.ctrlKey,
            shift: e.shiftKey,
            // Only here. The context-menu `onOpen` above deliberately omits it.
            toggleOpen: true,
          })
        }
        onDragStart={(e) => {
          // WebKit needs `setData` or the drag is silently dead; the payload is unused. `move`
          // gives the right cursor.
          e.dataTransfer.setData("text/plain", task.id);
          e.dataTransfer.effectAllowed = "move";
          onDragStart?.();
        }}
        onDragOver={(e) => {
          e.preventDefault();
          onDragOver?.();
        }}
        onDragEnd={onDragEnd}
        onDrop={(e) => {
          e.preventDefault();
          onDrop?.();
        }}
        // `select-none` stops ⇧-click painting ::selection across the rows.
        // Tilt and sweep are written straight to the node as CSS variables; `setState` would
        // re-render at pointer rate.
        onMouseMove={(e) => {
          const el = e.currentTarget;
          const r = el.getBoundingClientRect();
          const mx = ((e.clientX - r.left) / r.width) * 100;
          const my = ((e.clientY - r.top) / r.height) * 100;
          // /46 caps the tilt near one degree. A list is scanned DOWN a column, so
          // a row that visibly swings as the pointer crosses it fights the scan it
          // is meant to serve — felt, not seen.
          el.style.setProperty(
            "--card-tilt",
            `perspective(900px) rotateX(${(50 - my) / 46}deg) rotateY(${(mx - 50) / 46}deg) translateZ(4px)`
          );
          el.style.setProperty("--card-sheen-x", `${mx}%`);
          el.style.setProperty("--card-sheen-y", `${my}%`);
        }}
        onMouseLeave={(e) => e.currentTarget.style.removeProperty("--card-tilt")}
        // One attribute for row state, since `.cx-task-card` keys off it; checked outranks
        // selected.
        // A running task is deliberately not a card state.
        data-card-state={checked ? "checked" : selected ? "selected" : undefined}
        className={cn(
          "group relative flex cursor-default select-none items-start gap-2.5 py-2.5 pl-4 pr-3",
          "cx-task-card",
          flashing && "cx-row-flash",
          dragging && "cx-dragging",
          dropTarget && "cx-drop-above"
        )}
      >
        {/* Priority as a left bar, redundant with the tag on purpose for colour-blind users. None
            at P3; inset so
            corners don't cut it. */}
        {!closed && (
          <span
            aria-hidden
            className={cn(
              "cx-row-edge pointer-events-none absolute w-[3px] rounded-full",
              PRIORITY_EDGE[task.priority]
            )}
          />
        )}
        <CompleteBox
          title={task.title}
          closed={closed}
          disabled={restorable}
          onComplete={onComplete}
          onReopen={onReopen}
          className="mt-px"
        />

        {/* The iPhone's row: the title alone on its line, so every title starts
            at the same place, then one line of facts. */}
        <div className="cx-row-body flex min-w-0 flex-1 flex-col gap-1">
          <div
            className={cn(
              "cx-row-title line-clamp-2 min-w-0 break-words font-medium leading-snug",
              closed ? "text-content-faint line-through" : "text-content"
            )}
          >
            {task.title}
          </div>

          {/* Why a monitor is asking for you, in the check's own words. */}
          {finding && (
            <div
              className="cx-row-evidence line-clamp-2 text-[12px] leading-snug text-content-secondary"
              data-testid="monitor-finding"
            >
              {finding}
            </div>
          )}

          {task.tripwire_health_warning && (
            <div className="truncate text-[11px] text-warning" data-testid="tripwire-health-warning">
              Machine not checking — check Run on and Activity
            </div>
          )}

          {/* Waiting on what, since when: the tripwire's last note, else the date, blocker or
              written reason. */}
          {waitingSince && (
            <div
              className="cx-row-evidence truncate text-[11px] text-content-faint"
              data-testid="waiting-evidence"
            >
              {deferred
                ? `Starts ${formatDue(task.defer_until) ?? "later"}`
                : armed && tripwire?.last_note?.trim()
                  ? `Last check: ${tripwire.last_note.trim()}`
                  : armed
                    ? "Not checked yet"
                    : blocked
                      ? "Waiting on another task"
                      : (task.blocked_reason ?? "Blocked")}
              {` · filed ${formatAge(waitingSince) ?? "?"} ago`}
            </div>
          )}

          <div className="cx-row-meta flex min-w-0 items-center gap-2 text-[11px] text-content-faint">
            {/* The speakable reference. Mono because it's an address, not a
                status, and a click copies it: an address you can't take with you
                is half an address. */}
            {task.short_id !== null && (
              <ReferenceChip
                reference={formatShortId(task.short_id)!}
                className="cx-row-ref rounded text-[11px] text-content-muted"
              />
            )}
            {/* P0..P2 show; P3, the default, does not (invariant 9: P0 is the
                highest). P0 alone is filled, so it can be spotted in a long list
                without reading the tags. */}
            {task.priority < PRIORITY_LOWEST && (
              <span
                className={cn(
                  "shrink-0 font-mono text-[11px] tabular-nums",
                  PRIORITY_COLORS[task.priority],
                  task.priority === 0 ? "rounded-full bg-error/18 px-1.5 font-bold" : "font-medium"
                )}
              >
                P{task.priority}
              </span>
            )}
            {/* An open box already says "To do", so only the other states get a
                pill. */}
            {task.status !== "todo" && (
              <span
                className={cn(
                  "shrink-0 rounded-[5px] px-1.5 py-px font-medium",
                  statusClass(task.status)
                )}
              >
                {STATUS_LABELS[task.status]}
              </span>
            )}
            {isDecision(tags) && <TagMark name={DECISION_TAG} className="shrink-0" />}
            {/* Where it lives, then what kind of thing it is, as one run. The
                only part that may be cut short, so it takes what is left. */}
            <span className="cx-row-tags min-w-0 flex-1 truncate text-[11.5px] text-content-muted">
              {task.project && !hideProject && <span>#{task.project} </span>}
              {orderTagsByKind((tags ?? []).map((name) => ({ name })))
                .filter(({ name }) => !isDecision([name]))
                .map(({ name }) => (
                  <Fragment key={name}>
                    <TagMark name={name} className="align-baseline" />{" "}
                  </Fragment>
                ))}
            </span>
            {/* A HOLD, never a status (v27): `task_deps` blocking or `blocked_reason` draws one
                badge, and hover says which. */}
            {(blocked || task.blocked_reason) && (
              <span
                className="flex shrink-0 items-center gap-0.5 rounded bg-error/15 px-1 py-px font-medium text-error"
                title={task.blocked_reason ?? "Waiting on another task"}
              >
                <Ban size={9} />
                blocked
              </span>
            )}
            {/* Deferral is DERIVED from the date, never a status; without the badge deferred work
                gets started early.
                Only a pending defer prints. */}
            {deferred && (
              <span
                className="flex shrink-0 items-center gap-0.5 rounded bg-warning/15 px-1 py-px font-medium text-warning"
                title="Deferred — hidden from Open and Today until its start date"
              >
                <CalendarClock size={9} />
                {formatDue(task.defer_until)}
              </span>
            )}
            {/* An ARMED tripwire gets the deferral's badge; tripped and errored ones print nothing
                here.
                Red after three intervals without an attempt, meaning the runner isn't running. */}
            {/* A MONITOR is badged in every state, done included: it is the one
                thing that tells a standing check from a gate at a glance. The
                badge says what it wants, not just what it is. */}
            {monitor ? (
              <span
                className={cn(
                  "flex shrink-0 items-center gap-1 rounded-full px-1.5 py-px font-medium",
                  MONITOR_STATES[monitor].className
                )}
                title={describeTripwire(task, tripwire)}
                data-testid="monitor-badge"
              >
                {monitor === "watching" ? <RefreshCw size={9} /> : <CircleAlert size={9} />}
                {MONITOR_STATES[monitor].label}
              </span>
            ) : armed && (
              <span
                className={cn(
                  "flex shrink-0 items-center gap-0.5 rounded px-1 py-px font-medium",
                  tripwireUnchecked(task, tripwire)
                    ? "bg-error/15 text-error"
                    : "bg-warning/15 text-warning"
                )}
                title={describeTripwire(task, tripwire)}
                data-testid="tripwire-badge"
              >
                <Zap size={9} />
                tripwire
              </span>
            )}
            {task.recurrence && (
              <Repeat size={11} className="shrink-0" aria-label={`Repeats ${task.recurrence}`} />
            )}
            {due && !restorable && (
              <span
                className={cn("ml-auto shrink-0", overdue && "text-error font-medium")}
              >
                {due}
              </span>
            )}

            {/* Countdown to Trash removal, urgent in the last week. */}
            {daysLeft !== undefined && (
              <span
                className={cn(
                  "ml-auto shrink-0 tabular-nums",
                  daysLeft <= 7 && "font-medium text-error"
                )}
                title={`Permanently deleted in ${daysLeft} day${daysLeft === 1 ? "" : "s"}`}
              >
                {daysLeft === 0 ? "today" : `${daysLeft}d left`}
              </span>
            )}
          </div>
          {onDecide && (
            <div className="cx-row-decide min-w-0">
              <DecideLine title={task.title} onDecide={onDecide} />
            </div>
          )}
        </div>

        {/* Trailing cluster: only the Trash and Archive verbs; completion stays on the leading
            checkbox.
            Restore and permanent delete are hover-gated and shown on the selected row.
            `pointer-events-none` while hidden, since an opacity-0 button is still clickable. */}
        {restorable && (
          <div
            className={cn(
              "flex shrink-0 items-start gap-0.5 pt-px transition-opacity duration-75",
              "pointer-events-none opacity-0 group-hover:pointer-events-auto group-hover:opacity-100",
              "focus-within:pointer-events-auto focus-within:opacity-100",
              selected && "pointer-events-auto opacity-100"
            )}
          >
            <button
              type="button"
              aria-label={`Put back ${task.title}`}
              title="Put back"
              onClick={(e) => {
                e.stopPropagation();
                onRestore?.();
              }}
              className="rounded p-0.5 text-content-faint hover:bg-accent/10 hover:text-accent"
            >
              <Undo2 size={12} />
            </button>

            {onDestroy && (
              <button
                type="button"
                aria-label={`Delete ${task.title} permanently`}
                title="Delete permanently"
                onClick={(e) => {
                  e.stopPropagation();
                  onDestroy();
                }}
                className="rounded p-0.5 text-content-faint hover:bg-error/15 hover:text-error"
              >
                <Trash2 size={11} />
              </button>
            )}
          </div>
        )}
      </div>
    </TaskContextMenu>
  );
}

/**
 * A section with a target date IS a milestone. "Met" is manual, or filing a follow-up task would
 * silently
 * un-complete it.
 */
function MilestoneControls({ section }: { section: Section }) {
  const setSectionTargetDate = useTaskStore((s) => s.setSectionTargetDate);
  const setSectionCompleted = useTaskStore((s) => s.setSectionCompleted);
  const [editing, setEditing] = useState(false);

  const met = section.completed_at !== null;
  const showDate = editing || section.target_date !== null;

  return (
    <div className="ml-auto flex items-center gap-1">
      {showDate && (
        <div className="w-52">
          <DateField
            value={section.target_date}
            onChange={(iso) => {
              void setSectionTargetDate(section.id, iso);
              if (!iso) setEditing(false);
            }}
            addLabel="Target date"
          />
        </div>
      )}

      {!showDate && (
        <button
          type="button"
          aria-label={`Make ${section.name} a milestone`}
          title="Give this phase a target date (that's what makes it a milestone)"
          onClick={() => setEditing(true)}
          className="opacity-0 transition-opacity group-hover:opacity-100"
        >
          <Flag size={11} className="text-content-faint hover:text-accent" />
        </button>
      )}

      {section.target_date !== null && (
        <button
          type="button"
          aria-label={met ? `Reopen milestone ${section.name}` : `Mark ${section.name} met`}
          title={met ? "Reopen this milestone" : "Mark this milestone met"}
          onClick={() => void setSectionCompleted(section.id, !met)}
          className={cn(
            "rounded p-0.5",
            met ? "text-success" : "text-content-faint hover:text-success"
          )}
        >
          <CheckCircle2 size={11} />
        </button>
      )}
    </div>
  );
}

/**
 * Decide answer line: Enter completes the task with the text as `result` (invariant 18).
 * Stop every pointer and key event, or typing selects, drags or fires shortcuts (gotcha #16).
 */
function DecideLine({
  title,
  onDecide,
}: {
  title: string;
  onDecide: (answer: string) => void;
}) {
  const [answer, setAnswer] = useState("");
  return (
    <form
      // One field with its button inside, as on the phone.
      className="mt-1 flex items-center gap-1 rounded-lg border border-border bg-input p-0.5 pl-2 focus-within:border-accent"
      onClick={(e) => e.stopPropagation()}
      onMouseDown={(e) => e.stopPropagation()}
      onSubmit={(e) => {
        e.preventDefault();
        const line = answer.trim();
        if (!line) return;
        onDecide(line);
        setAnswer("");
      }}
    >
      <input
        value={answer}
        onChange={(e) => setAnswer(e.target.value)}
        onKeyDown={(e) => e.stopPropagation()}
        placeholder="Your call, one line — Enter closes it and records the reason"
        aria-label={`Decide: ${title}`}
        className="cx-bare-input min-w-0 flex-1 bg-transparent text-[11.5px] placeholder:text-content-faint"
      />
      <button
        type="submit"
        disabled={!answer.trim()}
        className="shrink-0 rounded-md bg-accent px-2 py-0.5 text-[11px] font-medium text-on-accent hover:bg-accent-hover disabled:cursor-default disabled:opacity-40"
      >
        Decide
      </button>
    </form>
  );
}
