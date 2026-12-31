/** Mirrors `src-tauri/src/db/tasks.rs::Task`. Keep the two in sync by hand. */
export interface Task {
  id: string;
  title: string;
  body: string | null;
  status: TaskStatus;
  priority: number; // 0..3
  project: string | null;
  due_at: string | null; // ISO-8601 UTC, trailing Z
  defer_until: string | null;
  recurrence: string | null; // daily | weekly:MO,TH | monthly:15
  parent_id: string | null;
  sort_order: number;
  created_at: string;
  updated_at: string;
  completed_at: string | null;
  repo_path: string | null;
  prompt: string | null;
  /**
   * Opted into unattended runs **under `bg_executor`**. Computed in Rust from per-executor flags
   * (`src-tauri/src/executor.rs`); treat as one boolean.
   */
  bg_allowed: boolean;
  /** Which agent runs this in the background. Foreground is always Claude. */
  bg_executor: BackgroundExecutor;
  /**
   * What the next dispatch is for: one-shot, reset to `"work"` by `runner::finish_run`, so read it
   * straight off
   * the task, never local state.
   */
  bg_intent: BackgroundIntent;
  bg_writes_allowed: boolean;
  /**
   * Shell without `Edit`/`Write`; ignored when `bg_writes_allowed`. Mutation-capable, so requires
   * a git repo and checkpoint.
   */
  bg_shell_allowed: boolean;
  /** May this task run on a host that is not the machine holding its repo?
   *  Default false, in a column no pre-v23 binary reads — standing up a remote
   *  host makes nothing newly claimable. */
  bg_remote_allowed: boolean;
  /** The machine this task and its tripwire run on, as a host id. Null is
   *  whichever host takes unassigned work. */
  run_on: string | null;
  /** The retire date: once it passes, the runner archives the task unless it
   *  needs attention then (`db::tasks::auto_archive_due`). */
  archive_at: string | null;
  /** Comma-separated MCP server NAMES a repo-less run may reach. Empty grants
   *  nothing beyond the write-back router, which is the design: an ungranted
   *  detached run can read nothing. */
  bg_mcp_servers: string | null;
  reminded_at: string | null;
  /** Overrides the global background model. null = use the default. */
  model: string | null;
  /** Grouping within a project or view. null = ungrouped. */
  section_id: string | null;
  /** In the Trash since this instant; null = not trashed. */
  deleted_at: string | null;
  /** Archived at this instant; null = not archived. Never auto-purged. */
  archived_at: string | null;
  /**
   * The speakable reference, rendered `T42`. `null` only for a row written by a
   * pre-v6 binary and not yet healed — every code path that renders it has to
   * cope with its absence rather than printing `Tnull`.
   */
  short_id: number | null;
  /**
   * Manual or runner-written HOLD, independent of `status` (v27): leaves Open/Today/next_task for
   * Waiting.
   * Dependency blocking is derived from `task_deps` (`taskStore.blockedIds`); the badge reads
   * both.
   */
  blocked_reason: string | null;
  /**
   * A condition (`script:<name> [arg]`, `jev:<condition>`, `agent:<condition>`); while
   * `tripwire_state` is `"armed"`
   * the task is hidden and in Waiting. `null` = none.
   */
  tripwire: string | null;
  /** Re-check cadence in minutes; `null` = manual (only on "check now"). */
  tripwire_every_minutes: number | null;
  /** `"complete"` = auto-complete on trip (releases `blocked_by`);
   *  `"monitor"` = a standing check, re-armed by completing it; `null` =
   *  surface only, the default. */
  tripwire_on_trip: TripwireOnTrip | null;
  /** Only `"armed"` hides. `tripped` and `error` both put the task back on the
   *  board — a broken check must never keep work out of sight. Written by the
   *  runner; the one value a client may write is `"armed"` (a re-arm). */
  tripwire_state: TripwireState | null;
  tripwire_tripped_at: string | null;
  /** Current independent missing-owner warning; expires on a real answer/reset. */
  tripwire_health_warning?: boolean;
}

/** Mirrors `tripwire::TripwireState`. */
export type TripwireState = "armed" | "tripped" | "error";
/** Mirrors `tripwire::OnTrip`. `"surface"` is stored as `null`. */
/** `"run"` = a standing check whose trip queues the task for a background run. */
export type TripwireOnTrip = "surface" | "complete" | "monitor" | "run";

/**
 * Mirrors `db::tripwires::Runtime`, a separate row so attempts can't rewrite a task being edited
 * (invariant 26).
 */
export interface TripwireRuntime {
  task_id: string;
  /** "Check now" pending; cleared by the attempt that serves it. */
  requested_at: string | null;
  lease_id: string | null;
  lease_host: string | null;
  lease_spec: string | null;
  lease_request_at: string | null;
  lease_expires_at: string | null;
  /** The last TERMINAL attempt — bookkeeping format, use `parseDbTimestamp`. */
  checked_at: string | null;
  last_outcome: "tripped" | "not_yet" | "error" | null;
  last_note: string | null;
  /** Consecutive errors; any success resets it. */
  failures: number;
  updated_at: string;
}

/** The cadence presets the detail pane offers. `null` = manual. Mirrors the
 *  grammar `tripwire::parse_every` accepts; the value is stored in minutes. */
export const TRIPWIRE_CADENCES = [
  { value: null, label: "Manual — only when asked" },
  { value: 5, label: "Every 5 minutes" },
  { value: 15, label: "Every 15 minutes" },
  { value: 60, label: "Hourly" },
  { value: 360, label: "Every 6 hours" },
  { value: 1440, label: "Daily" },
  { value: 10080, label: "Weekly" },
] as const satisfies readonly { value: number | null; label: string }[];

/** Days a trashed task survives before it's purged. Mirrors
 * `db::tasks::RETENTION_DAYS` — keep the two in sync by hand. */
export const RETENTION_DAYS = 30;

/**
 * Which agent runs a task in the background. Mirrors
 * `executor::BackgroundExecutor` — the wire values are exactly these strings.
 */
export type BackgroundExecutor = "claude" | "codex";

export const BACKGROUND_EXECUTORS = [
  {
    value: "claude",
    label: "Claude Code",
    hint: "The default. Tool grants, per-task model, turn cap.",
  },
  {
    value: "codex",
    label: "Codex",
    hint: "OS-sandboxed. Needs `codex login`; uses the CLI's own model.",
  },
] as const satisfies readonly {
  value: BackgroundExecutor;
  label: string;
  hint: string;
}[];

export const EXECUTOR_LABELS: Record<BackgroundExecutor, string> = {
  claude: "Claude Code",
  codex: "Codex",
};

/**
 * Next dispatch: do the work or audit the last handoff. Continuation is derived from history, not
 * chosen.
 * `check` is MACHINE-ONLY (runner's `agent:` tripwire evaluation); `review` is armed over MCP.
 */
export type BackgroundIntent = "work" | "review" | "check";

/**
 *  *Claude's** background models: family aliases, so no version bumps. Sonnet is default
 * *(BudgetSettings).
 * No Codex list: a stale pinned name kills the run at spawn.
 */
export const BG_MODELS = [
  { value: "sonnet", label: "Sonnet (default)" },
  { value: "haiku", label: "Haiku (cheapest)" },
  { value: "opus", label: "Opus (most capable, burns fastest)" },
] as const;

/**
 * Task statuses in lifecycle order, mirroring `db::tasks::STATUSES`. **One axis: how far along is
 * the work.**
 * The server folds any legacy `inbox` to `todo` on read.
 */
export const TASK_STATUSES = [
  "todo",
  "queued",
  "in_progress",
  "in_review",
  "done",
] as const;

export type TaskStatus = (typeof TASK_STATUSES)[number];

/**
 * Statuses a human picks: excludes `queued`, the runner's claim key, which would bypass
 * `queue_background`'s checks.
 * Keep in step with `db::tasks::USER_STATUSES`, which enforces it.
 */
export const USER_STATUSES: TaskStatus[] = [
  "todo",
  "in_progress",
  "in_review",
  "done",
];

/** One member since v12 — dropping a task archives it, it is not a status. */
export const CLOSED_STATUSES: TaskStatus[] = ["done"];

/**
 *  *P0 is the HIGHEST priority, P3 the lowest**. Lists sort priority ASCENDING; new tasks default
 * *to P3, not P0.
 */
export const PRIORITY_HIGHEST = 0;
export const PRIORITY_LOWEST = 3;

export const PRIORITY_OPTIONS = [
  { value: 0, label: "P0 — highest" },
  { value: 1, label: "P1" },
  { value: 2, label: "P2" },
  { value: 3, label: "P3 — lowest" },
] as const;

/**
 * Reported health (mirrors `db::project_updates::HEALTHS`); `null` means never reported, a gray
 * dot.
 * Changed only by posting a written update (`api.projects.postUpdate`), never a bare setter.
 */
export type ProjectHealth = "on_track" | "at_risk" | "off_track" | "paused";

export const HEALTH_OPTIONS = [
  { value: "on_track", label: "On track" },
  { value: "at_risk", label: "At risk" },
  { value: "off_track", label: "Off track" },
  { value: "paused", label: "Paused" },
] as const satisfies readonly { value: ProjectHealth; label: string }[];

/**
 * An **area** is a standing responsibility with no end; a **project** is finite, can have a target
 * date and is closed.
 * Nesting is exactly one level: area, project, section.
 */
export type ProjectKind = "area" | "project";

export interface Project {
  id: string;
  name: string;
  /** A hue NAME (`src/lib/hues.ts`), or null for the automatic colour. */
  color: string | null;
  /** The sidebar icon: `lucide:<name>`, a PNG `data:` URI, or null for the
   * kind's own glyph (`src/lib/nodeIcons.tsx`). */
  icon: string | null;
  sort_order: number;
  archived: boolean;
  /**
   *  *Rolls up**: an area counts its own and nested live projects' open tasks
   * *(`db::projects::expand_scope`);
   * never re-derive here. Includes held rows and decides whether the sidebar DRAWS the row;
   * `badge_count` is the printed number.
   */
  open_count: number;
  /**
   *  *The number the sidebar prints**: rows the node shows under its own chips, filled by the
   * *store
   * (`count_filtered`) since saved chips are in localStorage. Render `open_count` if absent.
   * Kept separate so an area with only held rows reads "0" but stays on screen.
   */
  badge_count?: number;
  /** null = never reported. */
  health: ProjectHealth | null;
  kind: ProjectKind;
  /** Name of the owning area; null = top-level. */
  parent: string | null;
  /** ISO-8601 UTC with a trailing `Z`. Always null on an area. */
  target_date: string | null;
  /** Set when the project is finished — a different claim from `archived`. */
  closed_at: string | null;
}

/**
 * A repo owned by a project. Name and directory differ (`pocketbuddy` is
 * `~/Projects/finance-app`).
 * Many repos per project, at most one project per repo.
 */
export interface ProjectRepo {
  id: string;
  project: string;
  repo_path: string;
  /** Prefills a task's `repo_path` when its project is set. Exactly one per project. */
  is_primary: boolean;
  sort_order: number;
}

export interface Section {
  id: string;
  name: string;
  /** null = a section that groups a VIEW rather than a project. */
  project: string | null;
  sort_order: number;
  /**
   * A section carrying a target date IS a milestone. Full ISO-8601 UTC with a
   * trailing `Z` — a bare `YYYY-MM-DD` would render a day off once parsed as
   * local time.
   */
  target_date: string | null;
  /** Set by hand, deliberately decoupled from whether its tasks are all done. */
  completed_at: string | null;
}

/** One entry in a project's written update log. */
export interface ProjectUpdate {
  id: string;
  project: string;
  author: string;
  body: string;
  /** The health this update set, or null if it only narrated. */
  health: ProjectHealth | null;
  /**
   * Bookkeeping format: space-separated UTC with milliseconds and **no** `Z`.
   * Never `new Date()` this directly — use `parseDbTimestamp`.
   */
  created_at: string;
}

/** The next dated, uncompleted section in a project. */
export interface BoardMilestone {
  section_id: string;
  name: string;
  target_date: string | null;
  open_count: number;
  total_count: number;
}

/**
 * Resolved in Rust from thresholds in one place (`ActivityState::from_idle_days`); never re-derive
 * from `idle_days`
 * here, or app and MCP disagree.
 */
export type ActivityState = "active" | "idle" | "dormant" | "empty";

/** One row of the GSD board. Mirrors `db::projects::BoardRow`. */
export interface BoardRow {
  project: string;
  /** Area or project — the board groups by it, and it changes what quiet means. */
  kind: ProjectKind;
  /** Owning area's name; null for a top-level row. */
  parent: string | null;
  target_date: string | null;
  closed_at: string | null;
  health: ProjectHealth | null;
  last_update: ProjectUpdate | null;
  next_milestone: BoardMilestone | null;
  open_count: number;
  blocked_count: number;
  done_this_week: number;
  /** Title + T-number of what `next_task` would hand you for this project. */
  next_task_title: string | null;
  next_task_short_id: number | null;
  /** Open and workable now — the Open view's count for this project. A future
   * due date does not disqualify a task; only a hold does. */
  actionable_count: number;
  /** Open but HELD by a date or a condition — deferred, or on an armed
   * tripwire. The name predates the retirement of the Upcoming view. */
  planned_count: number;
  /** Finished background runs waiting on a human. The loudest signal here. */
  in_review_count: number;
  created_this_week: number;
  last_activity: string | null;
  idle_days: number | null;
  activity: ActivityState;
  /** Events per local day, oldest first, always 14 entries. */
  activity_strip: number[];
}

export interface Tag {
  id: string;
  name: string;
  color: string | null;
}

export interface TagWithCount extends Tag {
  open_count: number;
  /** Sidebar icon — only on this type; the per-task `Tag` never carries one. */
  icon: string | null;
}

export interface DepEdge {
  task_id: string;
  title: string;
  status: TaskStatus;
  priority: number;
  project: string | null;
  /** The blocker is still open, i.e. actually blocking. */
  is_open: boolean;
}

export interface RelationEdge {
  task_id: string;
  short_id: number | null;
  title: string;
  status: TaskStatus;
  priority: number;
  project: string | null;
  created_at: string;
}

export interface TaskRelations {
  blocked_by: DepEdge[];
  blocking: DepEdge[];
  is_blocked: boolean;
  /** Older tasks this task replaces. */
  supersedes: RelationEdge[];
  /** Newer tasks that replace this one. Non-empty means this task is history. */
  superseded_by: RelationEdge[];
  related: RelationEdge[];
  is_superseded: boolean;
}

export interface RetrospectiveSpec {
  project?: string;
  from?: string;
  to?: string;
  limit?: number;
}

export interface RetrospectiveEvidence {
  task_id: string;
  task_ref: string | null;
  title: string;
  project: string | null;
  closure: "completed" | "superseded";
  closed_at: string;
  source: string;
  text: string;
}

export interface Retrospective {
  tasks_scanned: number;
  source_items_scanned: number;
  learned: RetrospectiveEvidence[];
  recurring: Array<{ term: string; task_count: number; task_refs: string[] }>;
  ruled_out: RetrospectiveEvidence[];
}

export interface JevSettings {
  enabled: boolean;
  model: string;
  capture: boolean;
  readiness: boolean;
  review: boolean;
  recall: boolean;
  /** Who answers capture. Readiness, review, tripwires and reranking stay on Jev. */
  capture_engine: CaptureEngine;
}

export type CaptureEngine = "decisions" | "jev";

export interface JevStatus {
  settings: JevSettings;
  configured: boolean;
  credential_source: string | null;
  /** The OpenAI key the Decisions capture engine reads (env or login Keychain). */
  decisions_configured: boolean;
  decisions_credential_source: string | null;
}

export interface JevSaveSettings extends JevSettings {
  /** Absent keeps the existing key; blank removes the locally stored key. */
  api_key?: string | null;
}

export interface CaptureAssessment {
  project: string | null;
  priority: number;
  /** Always `todo` since `inbox` left the status axis; vagueness is `too_vague`. */
  status: "todo";
  tags: string[];
  needs_clarification: number;
  confidence: number;
  /** `needs_clarification` against the answering engine's own bar. */
  too_vague: boolean;
  /** Which engine answered; a Decisions failure that fell back says `jev`. */
  engine: CaptureEngine | null;
}

export interface Comment {
  id: string;
  task_id: string;
  author: string;
  body: string;
  created_at: string;
}

/** A managed image copied into the app's data directory. `comment_id = null`
 * places it in Notes; otherwise it renders under that comment. */
export interface Attachment {
  id: string;
  task_id: string;
  comment_id: string | null;
  name: string;
  mime_type: string;
  path: string;
  created_at: string;
  /** The content address of the bytes at `path` — how a synced node knows a
   * cached file is the right one. `null` on a row written before schema v22. */
  sha256: string | null;
}

export interface CommentWithAttachments {
  comment: Comment;
  attachments: Attachment[];
}

export type ViewName =
  /** The GSD board: one row per project, not a task list. NOT a hidden view —
   * it has its own renderer in `AppLayout` rather than different row
   * affordances. */
  | "gsd"
  | "inbox"
  | "today"
  /** Held by a start date, armed tripwire, open blocker or written reason. Oldest first. */
  | "waiting"
  /** Actionable right now: open and not held. The sidebar's main list. A
   * future DUE date does not hide a task from it — a deadline says when work
   * is due, not when it may begin; what says "not yet" is a defer. */
  | "open"
  /** Every open task, held rows included. No sidebar row since the Open
   * split; project drill-downs and the GSD board query it. */
  | "all"
  | "in_review"
  /** Every standing tripwire (a monitor), done ones included, fired ones
   * first. Monitors are never in the Inbox; a fired one is also on Today. */
  | "monitors"
  | "done"
  | "trash"
  | "archive";

/**
 * Views the **backend** knows; `gsd` is frontend-only, and sending it makes `list_tasks` reject
 * the call
 * ("unknown variant `gsd`"). Type `ListFilters.view` with this so it is a compile error.
 */
export type ListView = Exclude<ViewName, "gsd">;

export interface ListFilters {
  view?: ListView;
  project?: string | null;
  status?: TaskStatus | null;
  /** Narrow to tasks carrying ALL of these tags. */
  tags?: string[] | null;
  hide_blocked?: boolean;
  include_subtasks?: boolean;
  limit?: number;
}

/** Mirrors `db::search::FilterSpec` — the ONE query the app runs. Facets AND
 * together; values within a facet OR, except `tags`, which narrows. A `view`
 * scopes it (chips REFINE that view — invariant 21); without one the scope is
 * search's: trashed out, archived in. */
export interface FilterSpec {
  query?: string;
  /** The sidebar view. Omit for the search scope. */
  view?: ListView;
  /** The selected area or project, rolled up through `expand_scope`.
   * Deliberately NOT the `projects` facet: folding the two would turn "in area
   * Y" plus a `project is X` chip into "Y or X", widening a narrowing. */
  project?: string | null;
  projects?: string[];
  statuses?: TaskStatus[];
  /** 0–3, P0 highest — invariant 9. */
  priorities?: number[];
  tags?: string[];
  /** Local calendar days, `YYYY-MM-DD`. Both bounds EXCLUDE the named day. */
  due_before?: string;
  due_after?: string;
  created_before?: string;
  created_after?: string;
  /** Held back in ANY of these ways. `"*"` is the whole Waiting predicate. */
  waiting?: WaitingKind[];
  /** Tasks involving ANY of these people (`@name` tags, `@` optional; `"*"` =
   * anyone). ORs, unlike `tags`. */
  people?: string[];
  hide_blocked?: boolean;
  include_subtasks?: boolean;
  sort?: Sort;
  /** The negatives. Every one is NULL-safe server-side — see `filtered`. */
  exclude_statuses?: TaskStatus[];
  exclude_priorities?: number[];
  exclude_projects?: string[];
  exclude_tags?: string[];
  exclude_people?: string[];
  exclude_waiting?: WaitingKind[];
  /** Leave finished work out. Defaults to `view === undefined` server-side, so
   * a view-scoped query states its own rule and the "not Done" chip can come
   * off. The app always sends `false`. */
  exclude_closed?: boolean;
  limit?: number;
}

/** The ways a task can be held back — one name per row badge, so "Waiting is
 * not Tripwire" takes off exactly the rows wearing that badge. */
export type WaitingKind = "deferred" | "tripwire" | "blocked" | "*";

export type SortKey = "default" | "due" | "priority" | "created" | "updated" | "title";
export type SortDir = "asc" | "desc";

/**
 * `default` is each view's own order and the only sort where manual drag means anything
 * (`sort_order` is a tiebreaker).
 */
export interface Sort {
  key: SortKey;
  dir: SortDir;
}

export const DEFAULT_SORT: Sort = { key: "default", dir: "asc" };

export const SORT_OPTIONS = [
  { value: "default", label: "Default" },
  { value: "due", label: "Due date" },
  { value: "priority", label: "Priority" },
  { value: "created", label: "Created" },
  { value: "updated", label: "Updated" },
  { value: "title", label: "Title" },
] as const satisfies readonly { value: SortKey; label: string }[];

/** The facets a chip can carry. `due`/`created` use `before`/`after`; every
 * other facet is `is` or `is_not`. */
export type FilterFacet =
  | "tag"
  | "project"
  | "status"
  | "priority"
  | "waiting"
  | "due"
  | "created";
export type FilterOp = "is" | "is_not" | "before" | "after";

/**
 * One filter chip, stored flat so chips can be removed singly; `compileFilters` folds them into
 * the spec.
 */
export interface ActiveFilter {
  facet: FilterFacet;
  op: FilterOp;
  /** Tag/project name, status key, priority digit, waiting kind, or
   * `YYYY-MM-DD`. */
  value: string;
}

/** Mirrors `NewTask`. */
export interface NewTask {
  title: string;
  body?: string | null;
  status?: TaskStatus;
  priority?: number;
  project?: string | null;
  due_at?: string | null;
  defer_until?: string | null;
  archive_at?: string | null;
  recurrence?: string | null;
  parent_id?: string | null;
  repo_path?: string | null;
  prompt?: string | null;
  bg_allowed?: boolean;
  bg_executor?: BackgroundExecutor;
  bg_writes_allowed?: boolean;
  bg_shell_allowed?: boolean;
  bg_remote_allowed?: boolean;
  bg_mcp_servers?: string | null;
  model?: string | null;
  section_id?: string | null;
  /** Filed ARMED — hidden until the check trips. */
  tripwire?: string | null;
  tripwire_every_minutes?: number | null;
  tripwire_on_trip?: TripwireOnTrip | null;
}

/**
 * Mirrors `TaskPatch`. An **absent** key leaves the column alone; an explicit
 * `null` clears it. Don't spread a whole Task in here — you'd rewrite fields
 * you didn't mean to touch.
 */
export interface TaskPatch {
  title?: string;
  body?: string | null;
  status?: TaskStatus;
  priority?: number;
  project?: string | null;
  due_at?: string | null;
  defer_until?: string | null;
  recurrence?: string | null;
  sort_order?: number;
  repo_path?: string | null;
  prompt?: string | null;
  bg_allowed?: boolean;
  /**
   * Switching this clears any existing `model` server-side, unless a
   * replacement `model` is sent in the SAME patch — a model name only means
   * something to one vendor.
   */
  bg_executor?: BackgroundExecutor;
  bg_writes_allowed?: boolean;
  bg_shell_allowed?: boolean;
  bg_remote_allowed?: boolean;
  run_on?: string | null;
  archive_at?: string | null;
  bg_mcp_servers?: string | null;
  model?: string | null;
  section_id?: string | null;
  /**
   * The hold. A string holds the task, `null` (or an empty string) releases
   * it, absent leaves it alone. Independent of `status`; the backend releases
   * it on `done` and on `queued` (re-queueing is the un-park gesture).
   */
  blocked_reason?: string | null;
  /**
   * Resolved on its own server-side, deliberately NOT alongside
   * `bg_executor` — arming a review preselects the *other* agent, so sweeping
   * intent into that resolution would disarm the review as it was set up.
   */
  bg_intent?: BackgroundIntent;
  /**
   * The five tripwire fields resolve TOGETHER server-side, like status +
   * blocked_reason. `tripwire: null` clears the tripwire and every column
   * beside it; a new or changed spec re-arms and resets the attempt history.
   */
  tripwire?: string | null;
  /** Minutes; `null` = manual. Floor-checked against the spec's kind. */
  tripwire_every_minutes?: number | null;
  tripwire_on_trip?: TripwireOnTrip | null;
  /** The ONLY value a client may send is `"armed"` — a re-arm from `tripped`
   *  or `error`. The runner owns the other two. */
  tripwire_state?: "armed";
  /** "Check now": stamps a request the runner honours on its next tick,
   *  whatever the cadence. Refused while the task is deferred. */
  tripwire_check_requested?: true;
}

export interface TaskRun {
  id: string;
  task_id: string;
  mode: "foreground" | "background";
  /**
   * `budget_stopped`/`turns_exhausted`/`timeout` mean our guard stopped a working run
   * (`RUN_STATUS_LABELS`).
   * `dispatched`: a foreground session the app can't see into. `abandoned`: background process
   * vanished (not `failed`).
   * `requested`: another device asked `host` to open a session; its runner moves it
   * (`runner::session`).
   */
  status:
    | "requested"
    | "running"
    | "ready_for_review"
    | "needs_action"
    | "unverified"
    | "succeeded"
    | "failed"
    | "cancelled"
    | "timeout"
    | "budget_stopped"
    | "turns_exhausted"
    | "dispatched"
    | "abandoned"
    | "discarded";
  started_at: string;
  finished_at: string | null;
  session_id: string | null;
  exit_code: number | null;
  result_text: string | null;
  output_tokens: number | null;
  scratch_dir: string | null;
  input_tokens: number | null;
  cache_read_tokens: number | null;
  cache_write_tokens: number | null;
  model: string | null;
  /**
   * Which agent produced this run. Recorded on the run, so it keeps saying the
   * truth after the task is re-pointed at a different agent.
   */
  executor: BackgroundExecutor;
  /**
   * What this run was for. Recorded on the run for a sharper reason than
   * `executor`'s: the task's own `bg_intent` is reset when a run finishes, so
   * this is the only durable record that a review ever happened.
   */
  intent: BackgroundIntent;
}

/** A provider-neutral, safe-to-render execution trace row. */
export interface RunEvent {
  id: number;
  run_id: string;
  seq: number;
  occurred_at: string;
  kind: "tool" | "notice";
  call_id: string | null;
  tool_name: string | null;
  phase: "started" | "succeeded" | "failed";
  summary: string;
  detail_json: string | null;
}

/**
 * A run plus its task (`db::runs::RunWithTask`, flattened). Already excludes trashed and archived
 * (invariant 13).
 */
export interface RunWithTask extends TaskRun {
  task_title: string;
  task_short_id: number | null;
  task_project: string | null;
  task_status: TaskStatus;
  latest_event_summary: string | null;
  latest_event_phase: RunEvent["phase"] | null;
  latest_event_seq: number | null;
}

export interface ProjectSummary {
  project: string;
  open_count: number;
}

export interface ViewCounts {
  /** **The Inbox view's length**: no project, no section, no due date, not held. */
  inbox: number;
  today: number;
  /** **Legacy.** The Upcoming view is gone and the backend now sends a copy of
   * `waiting` under this key, because the iOS client decodes it
   * non-optionally. Nothing here reads it. */
  upcoming?: number;
  waiting: number;
  in_review: number;
  /** Monitors that have FIRED (tripped or errored), not the view's length.
   * Optional: a backend that predates the Monitors view doesn't send it. */
  monitors?: number;
}

export interface BudgetSettings {
  max_concurrent: number;
  timeout_minutes: number;
  daily_run_cap: number;
  daily_token_cap: number;
  /**
   * Per-run token ceiling for **both** agents, polled and enforced by killing. The real cost
   * bound; `0` disables.
   */
  run_token_cap: number;
  /**
   *  *Claude only** turn ceiling: a loop detector, not a cost guard, since turns correlate loosely
   * *with spend.
   */
  max_turns: number;
  /**
   * **Claude's** default background model. A Codex run ignores this and uses
   * the Codex CLI's own default unless the task sets `model`.
   */
  model: string;
  /**
   * Daily sub-cap on `agent:` tripwire CHECKS, in total tokens. A slice of
   * `daily_token_cap`, not a second budget — check tokens count against both.
   * `0` switches the sub-cap off.
   */
  tripwire_daily_token_cap: number;
}

export interface BudgetStatus {
  settings: BudgetSettings;
  running: number;
  runs_today: number;
  output_tokens_today: number;
  /** input + cache-read + cache-write + output — the real rate-limit signal. */
  total_tokens_today: number;
  /** The slice of `total_tokens_today` spent by agent tripwire checks. */
  tripwire_tokens_today: number;
  paused: boolean;
  /** Where the `_today` counters start measuring (UTC, space-separated). */
  window_started_at: string;
  /**
   * True when a **manual reset**, not midnight, set that boundary — in which
   * case the counters above are not today's spend and must not be labelled as
   * such. A day that has burned 15M and been reset reads 0 here.
   */
  window_reset: boolean;
}

export interface CompletionResult {
  completed: Task;
  next: Task | null;
}

export interface DispatchResult {
  run_id: string;
  repo_path: string;
  scratch_dir: string;
}

export interface RepoSuggestion {
  name: string;
  path: string;
}

/** Payload of the `mcp-activity` event — a hint to refetch, never content. */
export interface McpActivity {
  v: number;
  kind:
    | "task-created"
    | "task-updated"
    | "task-completed"
    | "task-deleted"
    | "run-started"
    | "run-progress"
    | "run-finished"
    /** A project update was posted or a milestone changed. `task_id` is empty:
     * refresh without flashing a row. */
    | "project-updated"
    /** A tripwire check came back true / crossed its failure threshold. The
     * task has already moved (state, comment, maybe completion); this is the
     * cue to refetch and flash it. */
    | "tripwire-tripped"
    | "tripwire-failed";
  task_id: string;
  tool?: string;
  run_id?: string;
  summary?: string;
}
