import {
  Archive,
  CalendarClock,
  CheckCircle2,
  ChevronDown,
  ChevronRight,
  CheckCheck,
  CornerDownRight,
  Folder,
  FolderGit2,
  FolderInput,
  Eye,
  EyeOff,
  Hourglass,
  Layers,
  Inbox,
  ListTodo,
  Palette,
  MessageSquareText,
  Pencil,
  RefreshCw,
  Sun,
  Plus,
  RotateCcw,
  Tag as TagIcon,
  AtSign,
  Bot,
  Scale,
  Target,
  Trash2,
  Wand2,
} from "lucide-react";
import { Fragment, useRef, useState, type DragEventHandler } from "react";
import { confirm, message } from "@tauri-apps/plugin-dialog";
import { cn } from "@/lib/utils";
import { api } from "@/lib/tauri";
import {
  Content as MenuContent,
  Item as MenuItem,
  Label as MenuLabel,
  ListMenu,
  Root as MenuRoot,
  Separator as MenuSeparator,
  SubMenu,
  Trigger as MenuTrigger,
} from "@/components/shared/Menu";
import { DateField } from "@/components/shared/DateField";
import { BudgetPanel } from "@/components/layout/BudgetPanel";
import { ProjectReposDialog } from "@/components/layout/ProjectReposDialog";
import { activeTagsOf, useTaskStore } from "@/stores/taskStore";
import { orderViews, useUiStore } from "@/stores/uiStore";
import type { Project, ViewName } from "@/types/task";
import { hueFor, hueStyle, type Hue } from "@/lib/hues";
import { NodeIcon } from "@/lib/nodeIcons";
import { DECISION_TAG, offeredTags, tagKind } from "@/lib/format";

/**
 * The sidebar's default glyph per tag KIND, so a person and the two system
 * tags read as different things from a label before you read the word. An
 * icon set by hand ("Icon & Colour…") still wins — this is only the fallback.
 */
function tagKindIcon(name: string) {
  const kind = tagKind(name);
  if (kind === "person") return AtSign;
  if (kind === "system") return name.toLowerCase() === DECISION_TAG ? Scale : Bot;
  return TagIcon;
}
import { IconPicker, type IconTarget } from "@/components/layout/IconPicker";

/** What's currently being renamed inline — set by double-click or by the
 * native right-click menu's "Rename" item (which can't do the rename itself,
 * so it emits `sidebar-rename-start` and this listens for it). */
type Renaming = { kind: "project" | "tag"; original: string };

/** A name as the backend compares it (`projects::normalize`, `tags::normalize`). */
function nameKey(kind: Renaming["kind"], name: string): string {
  const bare = kind === "tag" ? name.trim().replace(/^#/, "") : name;
  return bare.trim().replace(/\s+/g, " ").toLowerCase();
}

/**
 * Ask before a merge. Return finishes a rename, so a double-tap reaches this dialog, and macOS
 * gives Return to the first button. Putting Cancel there leaves Return doing nothing (a button
 * titled "Cancel" takes Escape instead). `confirm` always puts the action first.
 * Only an explicit "Merge" counts.
 */
async function confirmMerge(title: string, question: string): Promise<boolean> {
  const pressed = await message(question, {
    title,
    kind: "warning",
    buttons: { ok: "Cancel", cancel: "Merge" },
  });
  return pressed === "Merge";
}

type ViewRow = {
  key: ViewName;
  label: string;
  icon: typeof Inbox;
  /** The icon's colour. Fixed per view, and chosen for what the view IS: blue
   * for the inbox you file into, amber for the day, sand for waiting, green for
   * done, grey for put away. */
  hue: Hue;
  countKey?: "inbox" | "today" | "waiting" | "in_review" | "monitors";
  /**
   * Other views this row stays lit for, reached from inside it (such as Trash), so the nav doesn't
   * go blank.
   */
  covers?: ViewName[];
};

/**
 * The **default** order; `uiStore.viewOrder` permutes it (see `orderViews`). This constant decides
 * which views exist,
 * so a new row appears for everyone, including users who reordered.
 */
const VIEWS: ViewRow[] = [
  // First, above Inbox: the board is the question you ask before "what's on my
  // plate today" — which projects are moving and which have gone quiet.
  { key: "gsd", label: "GSD", icon: Target, hue: "red" },
  { key: "inbox", label: "Inbox", icon: Inbox, hue: "blue", countKey: "inbox" },
  { key: "today", label: "Today", icon: Sun, hue: "amber", countKey: "today" },
  // The ONE "not yet" list: start date, tripwire, another task or written block. Oldest first, to
  // show age.
  { key: "waiting", label: "Waiting", icon: Hourglass, hue: "sand", countKey: "waiting" },
  { key: "in_review", label: "In Review", icon: Wand2, hue: "purple", countKey: "in_review" },
  // Standing checks. Their own row because a monitor is infrastructure, not
  // a todo — mixed into the Inbox, a recurring report taught you to skim past
  // both. The badge counts FIRED monitors only; a fired one is also on Today.
  { key: "monitors", label: "Monitors", icon: RefreshCw, hue: "orange", countKey: "monitors" },
  // "Open" is everything not HELD. A future due date is a deadline, not a start date, so dated
  // work shows from filing.
  // `View::All` still exists backend-side for project drill-downs.
  { key: "open", label: "Open", icon: ListTodo, hue: "teal" },
  { key: "done", label: "Done", icon: CheckCircle2, hue: "green" },
];

/**
 * Views below the divider, fixed and not draggable (no drag handlers), so work stays above the
 * line.
 * Archive and Trash are ONE destination with two segments (see `TaskList`'s hidden header).
 */
const PINNED_VIEWS: ViewRow[] = [
  { key: "archive", label: "Archive", icon: Archive, hue: "grey", covers: ["trash"] },
];

/** Sort domain for `orderViews` — the reorderable keys, in shipping order. */
const VIEW_KEYS = VIEWS.map((v) => v.key);

export function Sidebar() {
  /**
   * The inline "new node" field, or null. `parent` null (header `+`) creates a top-level AREA, so
   * no node
   * demands a completion date; an area's "New project inside…" files a PROJECT under it.
   */
  const [newProject, setNewProject] = useState<{
    value: string;
    parent: string | null;
  } | null>(null);
  const [projectError, setProjectError] = useState<string | null>(null);
  /**
   * Names created this session, so an empty new node doesn't vanish. Deliberately NOT persisted:
   * stored, it would become a setting that undoes hiding.
   */
  const [justCreated, setJustCreated] = useState<string[]>([]);
  /** Project whose target date is being edited inline, or null. */
  const [datingProject, setDatingProject] = useState<string | null>(null);
  const [renaming, setRenaming] = useState<Renaming | null>(null);
  const [renameValue, setRenameValue] = useState("");
  const [renameError, setRenameError] = useState<string | null>(null);
  /** One commit per rename: the merge dialog takes focus, and that blur would commit again. */
  const committingRename = useRef(false);
  const [dragProject, setDragProject] = useState<string | null>(null);
  /**
   * Where a dragged sidebar row would land: an insertion line above or below
   * the row under the pointer, or INTO it when that row is an area (see
   * `nestZone`).
   */
  const [dropProject, setDropProject] = useState<{
    name: string;
    zone: "above" | "below" | "into";
  } | null>(null);
  const [dragView, setDragView] = useState<ViewName | null>(null);
  const [dropView, setDropView] = useState<{
    key: ViewName;
    below: boolean;
  } | null>(null);
  const view = useTaskStore((s) => s.view);
  const activeProject = useTaskStore((s) => s.activeProject);
  const counts = useTaskStore((s) => s.counts);
  const setView = useTaskStore((s) => s.setView);
  const setProject = useTaskStore((s) => s.setProject);
  const projectRecords = useTaskStore((s) => s.projectRecords);
  const createProject = useTaskStore((s) => s.createProject);
  const renameProject = useTaskStore((s) => s.renameProject);
  const setProjectParent = useTaskStore((s) => s.setProjectParent);
  const setProjectKind = useTaskStore((s) => s.setProjectKind);
  const setProjectTargetDate = useTaskStore((s) => s.setProjectTargetDate);
  const setProjectClosed = useTaskStore((s) => s.setProjectClosed);
  const reorderProjects = useTaskStore((s) => s.reorderProjects);
  const deleteProject = useTaskStore((s) => s.deleteProject);
  const allTags = useTaskStore((s) => s.allTags);
  // Derived from the chips, not stored beside them: a tag picked in the
  // sidebar and one picked in the filter strip are the same filter, and while
  // they were two pieces of state each gesture silently cleared the other.
  const filters = useTaskStore((s) => s.filters);
  const activeTags = activeTagsOf(filters);
  const toggleTagFilter = useTaskStore((s) => s.toggleTagFilter);
  const selectOnlyTag = useTaskStore((s) => s.selectOnlyTag);
  const renameTag = useTaskStore((s) => s.renameTag);
  const deleteTag = useTaskStore((s) => s.deleteTag);
  const setTagListed = useTaskStore((s) => s.setTagListed);
  const tagsCollapsed = useUiStore((s) => s.tagsCollapsed);
  const toggleTags = useUiStore((s) => s.toggleTags);
  const ask = useUiStore((s) => s.ask);
  const setAsk = useUiStore((s) => s.setAsk);
  const areasCollapsed = useUiStore((s) => s.areasCollapsed);
  const toggleAreas = useUiStore((s) => s.toggleAreas);
  const expandAreas = useUiStore((s) => s.expandAreas);
  const showHidden = useUiStore((s) => s.showHidden);
  const toggleShowHidden = useUiStore((s) => s.toggleShowHidden);
  const collapsedAreas = useUiStore((s) => s.collapsedAreas);
  const toggleArea = useUiStore((s) => s.toggleArea);
  const expandArea = useUiStore((s) => s.expandArea);
  const viewOrder = useUiStore((s) => s.viewOrder);
  const setViewOrder = useUiStore((s) => s.setViewOrder);
  /** Project whose repo mapping is open, or null. */
  const [reposFor, setReposFor] = useState<string | null>(null);
  const [iconFor, setIconFor] = useState<IconTarget | null>(null);

  /**
   * All labels show, even at zero; people only with open work. `activeTags` keeps a filtering row
   * visible so it
   * can be clicked off. System marks (`decision`, `agent-filed`) live in the filter strip.
   */
  const shownTags = offeredTags(allTags, activeTags);
  const labelRows = shownTags.filter((t) => tagKind(t.name) === "label");
  const peopleRows = shownTags.filter((t) => tagKind(t.name) === "person");
  /** The "add a label" field, or null when closed. */
  const [newLabel, setNewLabel] = useState<string | null>(null);
  const [labelError, setLabelError] = useState<string | null>(null);

  /**
   * The view rows, in the user's order.
   *
   * Resolved at render from the constant rather than stored as rows, so the
   * saved order can only ever permute what this build ships — see `orderViews`.
   */
  const orderedViews = orderViews(viewOrder, VIEW_KEYS).map(
    (key) => VIEWS.find((v) => v.key === key)!
  );

  /**
   * The sidebar list, one level deep: areas with their projects underneath,
   * then any project belonging to no area.
   *
   * Standalone projects are kept VISIBLE at the bottom rather than mixed in
   * among the areas — a finite piece of work with no home is a real thing (and
   * often a thing to give a home), and sorting it in with the permanent buckets
   * is the flattening this whole split exists to undo.
   *
   * Nothing here re-derives a count: `open_count` already rolls up server-side
   * (`db::projects::expand_scope`), and a second roll-up in the renderer is how
   * the badge and the list it opens start disagreeing. The number PRINTED is
   * `badge_count` — the same roll-up under the node's own chips, counted by
   * the store through the one query the list runs — so an area that saved
   * "hide what is waiting" prints what that list will show. `open_count`
   * still decides whether the row is drawn, so a node whose every task is
   * held reads "0" rather than vanishing with its held rows unreachable.
   *
   * **Only a node with open work is drawn** — `visibleTags`' rule, one section
   * up. The sidebar is a filter over open work, and an area or project with
   * nothing open in it is a row that scopes the list to nothing: a finished
   * project, or one that has gone quiet. It comes back by itself the moment a task lands in it, and
   * the GSD board still lists every node — `empty` is one of the states it
   * exists to report. The `activeProject` exception is the same one tags
   * have: complete the last open task in the project you are standing in and
   * the row must not vanish from under the highlight.
   *
   * **Areas follow the same rule (2026-09-29, reversing 2026-09-26).** An empty
   * area is hidden like an empty project; right-click the Areas label →
   * "Show hidden" brings both back, which is also how you reach an empty area to
   * drop a project onto. Two things keep a node on screen without the toggle:
   * you are standing in it, or you made it this session (`justCreated`) — the
   * latter is what stops a new area vanishing the moment it exists. An area is
   * also drawn when anything beneath it is, because a row you are standing in
   * needs its parent to nest under.
   */
  const same = (a: string | null | undefined, b: string | null | undefined) =>
    (a ?? "").toLowerCase() === (b ?? "").toLowerCase();
  const worthShowing = (p: Project) =>
    p.open_count > 0 ||
    activeProject === p.name ||
    showHidden ||
    justCreated.some((n) => same(n, p.name));
  const areas = projectRecords.filter((p) => p.kind === "area");
  const byName = (name: string | null) =>
    name === null ? undefined : projectRecords.find((p) => same(p.name, name));
  /** Everything directly inside `area`, drawn or not — the tree's edges. */
  const allChildrenOf = (area: Project) =>
    projectRecords.filter((p) => p.parent !== null && same(p.parent, area.name));
  /**
   * Is this node drawn? A project by `worthShowing`; an area by that OR by
   * anything drawn beneath it. Bounded against a hand-edited cycle.
   */
  const isDrawn = (p: Project, guard = 0): boolean =>
    worthShowing(p) ||
    (p.kind === "area" &&
      guard < 32 &&
      allChildrenOf(p).some((c) => isDrawn(c, guard + 1)));
  /** What an area DRAWS beneath it. */
  const childrenOf = (area: Project) => allChildrenOf(area).filter((p) => isDrawn(p));
  /**
   * Is `node` inside `ancestor` at any depth? A drop must never create a cycle, which drops the
   * whole loop
   * from the sidebar. The walk is bounded against existing cycles.
   */
  const isInside = (node: Project, ancestor: Project) => {
    let cur = byName(node.parent);
    for (let i = 0; cur && i < 32; i += 1) {
      if (cur.id === ancestor.id) return true;
      cur = byName(cur.parent);
    }
    return false;
  };
  /** The node's path for a menu label: "Products › Artist Advisory". */
  const pathOf = (node: Project) => {
    const parts = [node.name];
    let cur = byName(node.parent);
    for (let i = 0; cur && i < 32; i += 1) {
      parts.unshift(cur.name);
      cur = byName(cur.parent);
    }
    return parts.join(" › ");
  };
  // A parent that isn't in the list (archived, or a name that resolves to
  // nothing) must not take its children off the sidebar with it: such a node
  // is drawn at the top level instead of nowhere.
  const rootAreas = areas.filter((a) => byName(a.parent) === undefined && isDrawn(a));
  const homeless = projectRecords.filter(
    (p) => p.kind === "project" && byName(p.parent) === undefined && worthShowing(p)
  );
  const visibleAreaCount = rootAreas.length + homeless.length;

  /** Run a PARA mutation and surface the server's refusal, which is the only
   * place the rules live. */
  async function runProjectAction(action: Promise<string | null>) {
    const err = await action;
    if (err) setProjectError(err);
    else setProjectError(null);
  }

  // The menu is React, so it calls these sheet and confirm actions directly.

  // The confirm spells out that the TASKS survive — that is invariant 11b, and
  // without saying so the word "delete" beside a project showing "4" reads as
  // deleting four tasks.
  async function confirmDeleteProject(name: string) {
    const ok = await confirm(
      `Delete the project "${name}"? Its tasks are kept — they just stop being grouped under it.`,
      { title: "Delete Project", kind: "warning", okLabel: "Delete" }
    );
    if (ok) await deleteProject(name);
  }

  // Deleting a tag strips it from every task, so the confirm reads the real usage count:
  // `open_count` would
  // understate it, and there is no undo (see `deleteTag`).
  async function confirmDeleteTag(name: string) {
    let used = 0;
    try {
      used = await api.tags.usage(name);
    } catch {
      // Fall through to the vaguer wording rather than blocking the delete on a
      // count that is only there to describe it.
    }
    const scope =
      used === 0
        ? "It isn't on any tasks."
        : `It will be removed from ${used} task${used === 1 ? "" : "s"}.`;
    const ok = await confirm(
      `Delete the tag "${name}"? ${scope} The tasks themselves are kept, and this can't be undone.`,
      { title: "Delete Tag", kind: "warning", okLabel: "Delete" }
    );
    if (ok) await deleteTag(name);
  }

  function startRename(kind: "project" | "tag", original: string) {
    setRenaming({ kind, original });
    setRenameValue(original);
    setRenameError(null);
    committingRename.current = false;
  }

  /**
   * True unless the name is taken and the merge is declined. Renaming onto a taken name merges the
   * two for good (invariant 17). Asks the backend, because the sidebar doesn't hold archived
   * projects, projects with no record, or unlisted tags.
   */
  async function mergeAllowed({ kind, original }: Renaming, value: string) {
    const key = nameKey(kind, value);
    if (key === nameKey(kind, original)) return true;

    if (kind === "tag") {
      const taken =
        allTags.some((t) => nameKey(kind, t.name) === key) ||
        (await api.tags.usage(value)) > 0;
      if (!taken) return true;
      return confirmMerge(
        "Merge Tags",
        `Merge the tag "${original}" into "${key}"? That tag already exists. Every task tagged "${original}" will be tagged "${key}" instead. This can't be undone.`
      );
    }

    const [records, used] = await Promise.all([
      api.projects.list(true),
      api.tasks.projects(),
    ]);
    const record = records.find((p) => nameKey(kind, p.name) === key);
    const target =
      record?.name ?? used.find((p) => nameKey(kind, p.project) === key)?.project;
    if (!target) return true;
    const exists = record?.archived
      ? "That name belongs to an archived project, which the sidebar doesn't show."
      : "That name is already in use.";
    return confirmMerge(
      "Merge Projects",
      `Merge "${original}" into "${target}"? ${exists} Everything in "${original}" will move into "${target}". This can't be undone.`
    );
  }

  async function commitRename() {
    if (!renaming || committingRename.current) return;
    const value = renameValue.trim();
    if (!value || value === renaming.original) {
      setRenaming(null);
      return;
    }
    committingRename.current = true;
    let err: string | null = null;
    try {
      if (await mergeAllowed(renaming, value)) {
        err =
          renaming.kind === "project"
            ? await renameProject(renaming.original, value)
            : await renameTag(renaming.original, value);
      }
    } catch (e) {
      // An unanswered "is it taken?" must not turn into a silent merge.
      err = String(e);
    }
    if (err) {
      setRenameError(err);
      committingRename.current = false;
    } else setRenaming(null);
  }

  function endProjectDrag() {
    setDragProject(null);
    setDropProject(null);
  }

  /**
   * The target must be an area, not the dragged row, its current parent or anything under it (a
   * cycle).
   * The server enforces this too; this stops offering a drop certain to fail.
   */
  function canNest(dragged: string, target: Project) {
    if (target.kind !== "area") return false;
    const d = projectRecords.find((p) => p.name === dragged);
    if (!d || d.id === target.id) return false;
    if (same(d.parent, target.name)) return false;
    return !isInside(target, d);
  }

  /** Nest `dragged` inside the area `target`, keeping what it is: an area stays an area. */
  async function nestProject(dragged: string, target: Project) {
    const err = await setProjectParent(dragged, target.name);
    if (err) return setProjectError(err);
    setProjectError(null);
    // Land it where you can see it: a collapsed area would swallow the row
    // you just dropped, which reads as the drop having deleted it.
    expandArea(target.id);
  }

  /**
   * Removes the dragged name FIRST, then finds the target index; the original array is off by one
   * in one direction.
   */
  async function commitProjectDrop() {
    const order = projectRecords.map((p) => p.name);
    const drop = dropProject;
    const dragged = dragProject;
    endProjectDrag();
    if (!dragged || !drop || drop.name === dragged) return;
    const target = projectRecords.find((p) => p.name === drop.name);
    const d = projectRecords.find((p) => p.name === dragged);
    if (!target || !d) return;

    if (drop.zone === "into") {
      void nestProject(dragged, target);
      return;
    }

    // Dropping BETWEEN rows moves the node to that row's level. Rows in the dragged subtree offer
    // no zone
    // (see onDragOver), so this cannot loop.
    if (!same(d.parent, target.parent)) {
      const err = await setProjectParent(dragged, target.parent);
      if (err) return setProjectError(err);
      setProjectError(null);
    }

    const names = order.filter((n) => n !== dragged);
    const at = names.indexOf(drop.name);
    if (at === -1) return;
    names.splice(drop.zone === "below" ? at + 1 : at, 0, dragged);
    // A drop that changes nothing still costs a write and a re-render.
    // Compared element-wise rather than by joining: a delimiter is a bet that
    // no project name contains it, and project names are free text.
    if (names.every((n, i) => n === order[i])) return;
    await reorderProjects(names);
  }

  /**
   * Does the subtree hold the active project? A collapsed area still draws the path to it. Derived
   * at render, never
   * written into the preference, and bounded against a cycle.
   */
  function holdsActive(node: Project, guard = 0): boolean {
    if (activeProject === null || guard > 32) return false;
    if (node.name === activeProject) return true;
    return node.kind === "area" && allChildrenOf(node).some((c) => holdsActive(c, guard + 1));
  }

  /**
   * An area and everything beneath it, rendered by its parent so each node is drawn once. The
   * count already
   * rolls up every level server-side.
   */
  function renderArea(area: Project, depth: number, guard: number): React.ReactNode {
    if (guard > 32) return null;
    const children = childrenOf(area);
    const collapsed = collapsedAreas.includes(area.id);
    const shown = collapsed ? children.filter((c) => holdsActive(c)) : children;
    return (
      <Fragment key={area.id}>
        {projectRow(
          area,
          depth,
          // Nothing inside, no chevron: a disclosure over nothing is a control
          // that takes a click and changes nothing.
          children.length === 0
            ? undefined
            : { collapsed, onToggle: () => toggleArea(area.id) }
        )}
        {shown.map((child) =>
          child.kind === "area"
            ? renderArea(child, depth + 1, guard + 1)
            : <Fragment key={child.id}>{projectRow(child, depth + 1)}</Fragment>
        )}
        {newProject !== null &&
          newProject.parent !== null &&
          same(newProject.parent, area.name) && <li>{newProjectField}</li>}
      </Fragment>
    );
  }

  function endViewDrag() {
    setDragView(null);
    setDropView(null);
  }

  /**
   * Same remove-first shape as `commitProjectDrop`, but writes a `uiStore` preference: there is no
   * `views` table.
   */
  function commitViewDrop() {
    const order = orderedViews.map((v) => v.key);
    const drop = dropView;
    const dragged = dragView;
    endViewDrag();
    if (!dragged || !drop || drop.key === dragged) return;

    const keys = order.filter((k) => k !== dragged);
    const at = keys.indexOf(drop.key);
    if (at === -1) return;
    keys.splice(drop.below ? at + 1 : at, 0, dragged);
    if (keys.every((k, i) => k === order[i])) return;
    setViewOrder(keys);
  }

  /** Shared by reorderable and pinned rows, so a pinned row never looks disabled. */
  function viewButton(
    v: ViewRow,
    drag?: {
      draggable: true;
      onDragStart: DragEventHandler<HTMLButtonElement>;
      onDragEnd: () => void;
    }
  ) {
    const Icon = v.icon;
    const count = v.countKey ? (counts[v.countKey] ?? 0) : 0;
    const selected =
      !ask && (view === v.key || (v.covers?.includes(view) ?? false)) && !activeProject;
    return (
      <button
        type="button"
        aria-current={selected ? "page" : undefined}
        onClick={() => void setView(v.key)}
        {...drag}
        className={cn(
          "flex w-full items-center gap-2 rounded-md px-2 py-[5px] text-left",
          "transition-colors duration-75",
          // Selection is a neutral ink lift, not the accent (see `--selected` in globals.css);
          // text is spelled as ink
          // so light mode isn't white-on-white.
          selected
            ? "bg-selected text-content"
            : "text-content-secondary hover:bg-content/5"
        )}
      >
        {/* Coloured whether or not the row is selected: the background lift
            already says "you are here", and an icon that drops to ink on
            selection would make the row you are on the least recognisable. */}
        <Icon size={14} className="shrink-0" style={hueStyle(v.hue)} />
        <span className="flex-1 truncate">{v.label}</span>
        {count > 0 && (
          <span
            className={cn(
              "tabular-nums text-[11px]",
              selected ? "text-content/80" : "text-content-faint"
            )}
          >
            {count}
          </span>
        )}
      </button>
    );
  }

  // Shared inline-edit row, swapped in for whichever project/tag button is
  // currently being renamed — only one can be active at a time.
  const renameField = (
    <div className="px-2 py-[3px]">
      <input
        autoFocus
        value={renameValue}
        onChange={(e) => setRenameValue(e.target.value)}
        onClick={(e) => e.stopPropagation()}
        onBlur={() => void commitRename()}
        onKeyDown={(e) => {
          if (e.key === "Escape") {
            e.preventDefault();
            setRenaming(null);
          } else if (e.key === "Enter") {
            e.preventDefault();
            void commitRename();
          }
        }}
        className="w-full rounded border border-border bg-input px-1.5 py-1 text-[12px]"
      />
      {renameError && (
        <p className="pt-1 text-[10px] text-error">{renameError}</p>
      )}
    </div>
  );

  /**
   * The inline create field. One element for both affordances — see the
   * `newProject` state — so the header's `+` and an area's "New project
   * inside…" can never grow different validation or different commit paths.
   */
  const newProjectField = newProject === null ? null : (
    <div className={cn("py-[3px] pr-2", newProject.parent === null ? "pl-2" : "pl-6")}>
      <input
        autoFocus
        value={newProject.value}
        placeholder={
          newProject.parent === null ? "Area name…" : `Project in ${newProject.parent}…`
        }
        onChange={(e) =>
          setNewProject((n) => (n === null ? n : { ...n, value: e.target.value }))
        }
        onBlur={() => {
          if (!newProject.value.trim()) setNewProject(null);
        }}
        onKeyDown={async (e) => {
          if (e.key === "Escape") {
            setNewProject(null);
            setProjectError(null);
          } else if (e.key === "Enter" && newProject.value.trim()) {
            // The kind follows the SLOT, not a picker: the outer list is areas
            // and the nested list is projects, so where you opened the field
            // already said which you meant.
            const err = await createProject(
              newProject.value,
              newProject.parent === null ? "area" : "project",
              newProject.parent
            );
            if (err) setProjectError(err);
            else {
              // `createProject` selects what the server stored (trimmed,
              // spaces collapsed), so pin THAT, not what was typed.
              const stored = useTaskStore.getState().activeProject;
              if (stored) setJustCreated((n) => [...n, stored]);
              setNewProject(null);
              setProjectError(null);
            }
          }
        }}
        className="w-full rounded border border-border bg-input px-1.5 py-1 text-[12px]"
      />
    </div>
  );

  /**
   * One sidebar row, area or nested project, shared so drag, rename and selection can't drift.
   * `disclosure` is passed ONLY for an area that holds projects; its chevron replaces the folder
   * icon.
   */
  function projectRow(
    p: Project,
    depth = 0,
    disclosure?: { collapsed: boolean; onToggle: () => void }
  ) {
    const selected = !ask && activeProject === p.name;
    const editingThis =
      renaming?.kind === "project" && renaming.original === p.name;
    const closed = p.closed_at !== null;
    // Default look: a project's target takes an automatic colour and an area's folder stays ink.
    // A chosen icon or colour overrides both; a closed project goes back to ink.
    const customised = p.icon !== null || p.color !== null;
    const nodeIcon = (
      <NodeIcon
        icon={p.icon}
        color={p.color}
        fallback={p.kind === "area" ? Folder : Target}
        autoHue={p.kind === "project" ? hueFor(p.name) : null}
        size={p.kind === "area" ? 14 : 13}
        inkClass={selected ? "text-content" : "text-content-muted"}
        dim={closed}
      />
    );
    // Where this node may move: any area but itself and its own subtree.
    const moveTargets = areas.filter((a) => a.id !== p.id && !isInside(a, p));
    const moveMenu = (
      <SubMenu icon={FolderInput} label="Move to Area">
        {moveTargets.length === 0 && <MenuLabel>No areas yet</MenuLabel>}
        {moveTargets.map((a) => (
          <MenuItem
            key={a.id}
            label={pathOf(a)}
            disabled={same(p.parent, a.name)}
            onSelect={() => {
              expandArea(a.id);
              void runProjectAction(setProjectParent(p.name, a.name));
            }}
          />
        ))}
        <MenuSeparator />
        <MenuItem
          label="Top level"
          disabled={p.parent === null}
          onSelect={() => void runProjectAction(setProjectParent(p.name, null))}
        />
      </SubMenu>
    );
    /** The disclosure control, for an area that holds projects. */
    const Chevron = disclosure?.collapsed ? ChevronRight : ChevronDown;

    return (
      <li
        key={p.id}
        onDragOver={(e) => {
          if (!dragProject) return;
          // Nowhere inside the dragged subtree is a destination — every zone
          // there would be a cycle. No preventDefault, so the drop is refused
          // by the platform and the cursor says so.
          const dragged = projectRecords.find((x) => x.name === dragProject);
          if (dragged && dragged.id !== p.id && isInside(p, dragged)) {
            setDropProject(null);
            return;
          }
          e.preventDefault();
          // On a nestable row the middle half nests and the outer quarters reorder; elsewhere the
          // half decides above or below.
          // Without edges the last slot is unreachable.
          const box = e.currentTarget.getBoundingClientRect();
          const y = (e.clientY - box.top) / box.height;
          const nest = canNest(dragProject, p) && y > 0.25 && y < 0.75;
          setDropProject({
            name: p.name,
            zone: nest ? "into" : y > 0.5 ? "below" : "above",
          });
        }}
        onDrop={(e) => {
          e.preventDefault();
          void commitProjectDrop();
        }}
        className={cn(
          dragProject === p.name && "cx-dragging",
          dropProject?.name === p.name &&
            dragProject !== null &&
            dragProject !== p.name &&
            `cx-drop-${dropProject.zone}`
        )}
      >
        {editingThis ? (
          renameField
        ) : (
          <MenuRoot>
            {/* The row's paint lives on the trigger, spanning the chevron, which can't be nested
                inside the row button. */}
            <MenuTrigger
              className={cn(
                "flex items-center rounded-md transition-colors duration-75",
                selected
                  ? "bg-selected text-content"
                  : "text-content-secondary hover:bg-content/5"
              )}
              // One 16px step per level. A margin rather than padding, so the
              // selected highlight indents with the row and the tree reads as a
              // tree rather than as one slab with offset text.
              style={depth > 0 ? { marginLeft: depth * 16 } : undefined}
            >
              {/* The chevron is hoisted out of the row button only when drawn, so other rows stay
                  clickable full width.
                  Its padding keeps the label in the same column. */}
              {disclosure && (
                <button
                  type="button"
                  aria-expanded={!disclosure.collapsed}
                  aria-label={`${disclosure.collapsed ? "Show" : "Hide"} projects in ${p.name}`}
                  title={
                    disclosure.collapsed
                      ? `Show the projects in ${p.name}`
                      : `Hide the projects in ${p.name}`
                  }
                  onClick={disclosure.onToggle}
                  className={cn(
                    "shrink-0 py-[5px] pl-2 pr-2",
                    selected
                      ? "text-content/70 hover:text-content"
                      : "text-content-muted hover:text-content"
                  )}
                >
                  <Chevron size={14} />
                </button>
              )}
              <button
                type="button"
                draggable
                aria-current={selected ? "page" : undefined}
                onClick={() => void setProject(p.name)}
                onDragStart={(e) => {
                  // WebKit will not start a drag session carrying no data —
                  // see the same note on TaskRow. The payload is unused.
                  e.dataTransfer.setData("text/plain", p.name);
                  e.dataTransfer.effectAllowed = "move";
                  setDragProject(p.name);
                }}
                onDragEnd={endProjectDrag}
                onDoubleClick={(e) => {
                  e.stopPropagation();
                  startRename("project", p.name);
                }}
                className={cn(
                  "flex min-w-0 flex-1 items-center gap-2 py-[5px] pr-2 text-left",
                  disclosure ? "pl-0" : "pl-2",
                  // A closed project stays listed while it is still around, but
                  // reads as finished rather than as one more thing on the plate.
                  closed && !selected && "text-content-faint line-through"
                )}
              >
                {/* Folder holds things, target gets finished. An area with projects shows the
                    chevron instead,
                    but a CHOSEN icon is still drawn beside it. */}
                {(!disclosure || customised) && nodeIcon}
                <span className="flex-1 truncate">{p.name}</span>
                <span
                  className={cn(
                    "tabular-nums text-[11px]",
                    selected ? "text-content/80" : "text-content-faint"
                  )}
                >
                  {p.badge_count ?? p.open_count}
                </span>
              </button>
            </MenuTrigger>
            <MenuContent>
              <MenuItem
                icon={Pencil}
                label="Rename…"
                onSelect={() => startRename("project", p.name)}
              />
              {p.kind === "area" ? (
                <>
                  <MenuItem
                    icon={CornerDownRight}
                    label="New Project Inside…"
                    onSelect={() => {
                      // Expand a collapsed area first, or the new-project field renders off
                      // screen.
                      expandArea(p.id);
                      setNewProject({ value: "", parent: p.name });
                      setProjectError(null);
                    }}
                  />
                  {moveMenu}
                  <MenuItem
                    icon={Target}
                    label="Make It a Project"
                    onSelect={() =>
                      void runProjectAction(setProjectKind(p.name, "project"))
                    }
                  />
                </>
              ) : (
                <>
                  {moveMenu}
                  <MenuItem
                    icon={CalendarClock}
                    label={p.target_date ? "Change Target Date…" : "Set Target Date…"}
                    onSelect={() => setDatingProject(p.name)}
                  />
                  <MenuItem
                    icon={closed ? RotateCcw : CheckCheck}
                    label={closed ? "Reopen Project" : "Close Project"}
                    onSelect={() =>
                      void runProjectAction(setProjectClosed(p.name, !closed))
                    }
                  />
                  <MenuItem
                    icon={Layers}
                    label="Make It an Area"
                    onSelect={() =>
                      void runProjectAction(setProjectKind(p.name, "area"))
                    }
                  />
                </>
              )}
              <MenuSeparator />
              <MenuItem
                icon={Palette}
                label="Icon & Colour…"
                onSelect={() =>
                  setIconFor({ kind: "project", name: p.name, icon: p.icon, color: p.color })
                }
              />
              <MenuItem
                icon={FolderGit2}
                label="Repositories…"
                onSelect={() => setReposFor(p.name)}
              />
              <MenuSeparator />
              <MenuItem
                icon={Trash2}
                danger
                label="Delete…"
                onSelect={() => void confirmDeleteProject(p.name)}
              />
            </MenuContent>
          </MenuRoot>
        )}

        {/* The date editor lives under the row rather than in a dialog: it is
            one field, and a modal for one field is how a target date stops
            being worth setting. */}
        {datingProject === p.name && (
          <div className="py-1 pr-2" style={{ paddingLeft: 8 + depth * 16 }}>
            <DateField
              value={p.target_date}
              addLabel="Target date"
              onChange={(iso) => {
                void runProjectAction(setProjectTargetDate(p.name, iso));
                if (!iso) setDatingProject(null);
              }}
            />
          </div>
        )}
      </li>
    );
  }

  return (
    <nav
      aria-label="Views"
      // The right border must be on the same element as `bg-sidebar`, or the 5% white composites
      // over raw desktop.
      className="flex h-full min-h-0 flex-col border-r border-border-subtle bg-sidebar"
    >
      {/* Traffic-light headroom is its own non-scrolling strip: a drag region inside
          `overflow-y-auto` scrolls away,
          and rows would pass under the lights. `shrink-0` (gotcha #10). */}
      <div
        data-tauri-drag-region="deep"
        className="shrink-0"
        style={{ height: "var(--titlebar-height)" }}
      />
      {/* Only the lists scroll; the budget panel is pinned so background spend can't scroll out of
          sight.
          Chips refine the view, so the nav doesn't dim. */}
      <div className="flex min-h-0 flex-1 flex-col gap-6 overflow-y-auto px-3 pb-3">
      <ul className="flex flex-col gap-px">
        {/* First and fixed: it isn't a list, so it has no place in their order. */}
        <li>
          <button
            type="button"
            aria-current={ask ? "page" : undefined}
            onClick={() => setAsk(true)}
            className={cn(
              "flex w-full items-center gap-2 rounded-md px-2 py-[5px] text-left",
              "transition-colors duration-75",
              ask ? "bg-selected text-content" : "text-content-secondary hover:bg-content/5"
            )}
          >
            <MessageSquareText size={14} className="shrink-0 text-accent" />
            <span className="flex-1 truncate">Ask</span>
          </button>
        </li>
        {orderedViews.map((v) => (
          <li
            key={v.key}
            onDragOver={(e) => {
              // Guard on OUR drag state: a project dragged over the view list would otherwise
              // paint insertion lines and drop into nothing.
              if (!dragView) return;
              e.preventDefault();
              // Which HALF of the row the pointer is in decides above vs below —
              // same as the project list. Without it the last slot is
              // unreachable, since every drop would mean "before this row".
              const box = e.currentTarget.getBoundingClientRect();
              setDropView({
                key: v.key,
                below: e.clientY > box.top + box.height / 2,
              });
            }}
            onDrop={(e) => {
              e.preventDefault();
              commitViewDrop();
            }}
            className={cn(
              dragView === v.key && "cx-dragging",
              dropView?.key === v.key &&
                dragView !== null &&
                dragView !== v.key &&
                (dropView.below ? "cx-drop-below" : "cx-drop-above")
            )}
          >
            {viewButton(v, {
              draggable: true,
              onDragStart: (e) => {
                // WebKit will not start a drag session carrying no data — see
                // the same note on TaskRow and the project rows. Payload unused.
                e.dataTransfer.setData("text/plain", v.key);
                e.dataTransfer.effectAllowed = "move";
                setDragView(v.key);
              },
              onDragEnd: endViewDrag,
            })}
          </li>
        ))}
        {PINNED_VIEWS.map((v, i) => (
          // No drag handlers at all — see `PINNED_VIEWS`. The divider is the
          // boundary these sit below, so they don't move and nothing moves past
          // them.
          <li
            key={v.key}
            className={cn(i === 0 && "mt-2 border-t border-border-subtle pt-2")}
          >
            {viewButton(v)}
          </li>
        ))}
      </ul>

      <div className="flex flex-col gap-px">
        <div className="flex items-center pb-1">
          <MenuRoot>
            <MenuTrigger>
              <button
                type="button"
                onClick={toggleAreas}
                aria-expanded={!areasCollapsed}
                title={areasCollapsed ? "Show areas" : "Hide areas"}
                className={cn(
                  "group flex min-w-0 flex-1 items-center gap-1 rounded-md px-2 pb-1 pt-px text-left",
                  "text-[11px] font-semibold uppercase tracking-wider text-content-faint",
                  "transition-colors duration-75 hover:text-content-secondary"
                )}
              >
                {areasCollapsed ? (
                  <ChevronRight size={11} className="shrink-0" />
                ) : (
                  <ChevronDown size={11} className="shrink-0" />
                )}
                <span>Areas</span>
                {areasCollapsed && (
                  <span className="ml-auto tabular-nums font-normal normal-case tracking-normal">
                    {activeProject ? "1 selected" : visibleAreaCount}
                  </span>
                )}
              </button>
            </MenuTrigger>
            <MenuContent>
              <MenuItem
                icon={Eye}
                label="Show hidden"
                checked={showHidden}
                onSelect={toggleShowHidden}
              />
            </MenuContent>
          </MenuRoot>
          <button
            type="button"
            aria-label="New area"
            title="New area — an ongoing responsibility. Use an area's menu to put a finite project inside it."
            onClick={() => {
              expandAreas();
              setNewProject({ value: "", parent: null });
              setProjectError(null);
            }}
            className="mr-2 rounded p-0.5 text-content-faint hover:bg-content/10 hover:text-content"
          >
            <Plus size={12} />
          </button>
        </div>

        {!areasCollapsed && (
          <>
        {newProject !== null && newProject.parent === null && newProjectField}


        {projectRecords.length === 0 && newProject === null && (
          <p className="px-2 py-1 text-content-faint">None yet — use +</p>
        )}
        <ul className="flex flex-col gap-px">
          {rootAreas.map((area) => renderArea(area, 0, 0))}
          {homeless.length > 0 && (
            <>
              {/* Not folded in among the areas: a finite project with no home
                  is a real state, usually a temporary one, and it should look
                  like an outstanding question rather than a sixth area. */}
              <li
                aria-hidden
                className="px-2 pb-1 pt-2 text-[11px] font-semibold uppercase tracking-wider text-content-faint"
              >
                Projects
              </li>
              {homeless.map((p) => projectRow(p))}
            </>
          )}
        </ul>
        {projectError && (
          <p className="px-2 pt-1 text-[10px] text-error">{projectError}</p>
        )}
          </>
        )}
      </div>

          <div className="flex flex-col gap-px">
            <div className="flex items-center">
              <button
                type="button"
                onClick={toggleTags}
                aria-expanded={!tagsCollapsed}
                title={tagsCollapsed ? "Show tags" : "Hide tags"}
                className={cn(
                  "group flex min-w-0 flex-1 items-center gap-1 rounded-md px-2 pb-1 pt-px text-left",
                  "text-[11px] font-semibold uppercase tracking-wider text-content-faint",
                  "transition-colors duration-75 hover:text-content-secondary"
                )}
              >
                {tagsCollapsed ? (
                  <ChevronRight size={11} className="shrink-0" />
                ) : (
                  <ChevronDown size={11} className="shrink-0" />
                )}
                <span>Tags</span>
                {/* Collapsed, this is what tells you a filter is still on when
                    the row applying it is hidden. */}
                {tagsCollapsed && (
                  <span className="ml-auto tabular-nums font-normal normal-case tracking-normal">
                    {activeTags.length > 0 ? `${activeTags.length} filtering` : labelRows.length}
                  </span>
                )}
              </button>
              <button
                type="button"
                aria-label="New tag"
                title="Add a tag to your list. Agents can only use the tags listed here."
                onClick={() => {
                  if (tagsCollapsed) toggleTags();
                  setNewLabel("");
                  setLabelError(null);
                }}
                className="mr-2 rounded p-0.5 text-content-faint hover:bg-content/10 hover:text-content"
              >
                <Plus size={12} />
              </button>
            </div>
            {newLabel !== null && !tagsCollapsed && (
              <div className="px-2 py-[3px]">
                <input
                  autoFocus
                  value={newLabel}
                  placeholder="Tag name…"
                  aria-label="New tag name"
                  onChange={(e) => setNewLabel(e.target.value)}
                  onBlur={() => {
                    if (!newLabel.trim()) setNewLabel(null);
                  }}
                  onKeyDown={async (e) => {
                    if (e.key === "Escape") {
                      setNewLabel(null);
                      setLabelError(null);
                    } else if (e.key === "Enter" && newLabel.trim()) {
                      const err = await setTagListed(newLabel, true);
                      setLabelError(err);
                      if (!err) setNewLabel(null);
                    }
                  }}
                  className="w-full rounded border border-border bg-input px-1.5 py-1 text-[12px]"
                />
                {labelError && <p className="pt-1 text-[10px] text-error">{labelError}</p>}
              </div>
            )}
            {/* Scrolls inside its own box, so a long list of people can't push
                the budget panel off a short window. */}
            <ul
              className={cn(
                "max-h-56 flex-col gap-px overflow-y-auto overscroll-contain",
                tagsCollapsed ? "hidden" : "flex"
              )}
            >
              {[...labelRows, ...peopleRows].map((t) => {
                const on = activeTags.includes(t.name);
                const editingThis =
                  renaming?.kind === "tag" && renaming.original === t.name;
                const person = tagKind(t.name) === "person";
                return (
                  <Fragment key={t.id}>
                  {t === peopleRows[0] && (
                    <li
                      aria-hidden
                      className="px-2 pb-1 pt-2 text-[11px] font-semibold uppercase tracking-wider text-content-faint"
                    >
                      People
                    </li>
                  )}
                  <li>
                    {editingThis ? (
                      renameField
                    ) : (
                      <ListMenu
                        items={[
                          { label: "Rename Tag", icon: Pencil, onSelect: () => startRename("tag", t.name) },
                          {
                            label: "Icon & Colour…",
                            icon: Palette,
                            onSelect: () => setIconFor({ kind: "tag", name: t.name, icon: t.icon, color: t.color }),
                          },
                          { separator: true },
                          ...(person
                            ? []
                            : [{
                                label: "Take Off the List",
                                icon: EyeOff,
                                onSelect: () => void setTagListed(t.name, false),
                              }]),
                          { label: "Delete Tag…", icon: Trash2, danger: true, onSelect: () => void confirmDeleteTag(t.name) },
                        ]}
                      >
                      <button
                        type="button"
                        aria-pressed={on}
                        title="Click to filter by this tag alone; Option-click to add it to the filter"
                        onClick={(e) => {
                          if (e.altKey) void toggleTagFilter(t.name);
                          else void selectOnlyTag(t.name);
                        }}
                        onDoubleClick={(e) => {
                          e.stopPropagation();
                          startRename("tag", t.name);
                        }}
                        className={cn(
                          "flex w-full items-center gap-2 rounded-md px-2 py-[5px] text-left",
                          "transition-colors duration-75",
                          on
                            ? "bg-selected text-content"
                            : "text-content-secondary hover:bg-content/5"
                        )}
                      >
                        <NodeIcon
                          icon={t.icon}
                          color={t.color}
                          fallback={tagKindIcon(t.name)}
                          autoHue={hueFor(t.name)}
                          size={13}
                        />
                        <span className="flex-1 truncate">{t.name}</span>
                        <span
                          className={cn(
                            "tabular-nums text-[11px]",
                            on ? "text-content/80" : "text-content-faint"
                          )}
                        >
                          {t.open_count}
                        </span>
                      </button>
                      </ListMenu>
                    )}
                  </li>
                  </Fragment>
                );
              })}
            </ul>
            {activeTags.length > 1 && !tagsCollapsed && (
              <p className="px-2 pt-1 text-[10px] text-content-faint">
                Showing tasks with ALL {activeTags.length} tags
              </p>
            )}
          </div>
      </div>

      <BudgetPanel />

      <IconPicker target={iconFor} onClose={() => setIconFor(null)} />
      <ProjectReposDialog
        project={reposFor}
        onClose={() => setReposFor(null)}
      />
    </nav>
  );
}
