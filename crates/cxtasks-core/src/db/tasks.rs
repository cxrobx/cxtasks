//! Timestamps are ISO-8601 with `Z`; SQLite compares TEXT byte-wise and `T` sorts after space, so
//! wrap BOTH operands in `datetime()` (cxmail gotcha #23). Don't drop one to hit an index.

use crate::error::AppError;
use crate::executor::BackgroundExecutor;
use crate::intent::BackgroundIntent;
use crate::tripwire::{self, OnTrip, Tripwire, TripwireState};
use rusqlite::{params, params_from_iter, Connection, OptionalExtension, Row};
use serde::{Deserialize, Deserializer, Serialize};

/// **P0 is the HIGHEST priority, P3 the lowest** — Meta's convention. This is
/// the opposite of the v1-v2 schema, which stored 0 = none … 3 = highest; the
/// stored values were remapped `new = 3 - old` by the v3 migration. The
/// practical consequence, and the easiest thing to get wrong: every
/// `ORDER BY priority` is **ASC**, and a new task defaults to `P3`, not `P0`.
pub const PRIORITY_HIGHEST: i64 = 0;
pub const PRIORITY_LOWEST: i64 = 3;

/// Statuses in lifecycle order, one axis: how far along the work is (see the v12 migration in
/// [`crate::db::schema`]).
pub const STATUSES: [&str; 5] = [
    "todo",
    "queued",
    "in_progress",
    "in_review",
    "done",
];

/// [`STATUSES`] minus machine-owned: `queued` is the runner's atomic claim key (invariant 15);
/// hand-setting it would skip [`crate::commands::dispatch`]'s checks.
pub const USER_STATUSES: [&str; 4] = [
    "todo",
    "in_progress",
    "in_review",
    "done",
];

/// Statuses that mean "no longer on the board".
///
/// One member since v12. Dropping a task is *archiving* it, not a second closed
/// status — see the v12 migration.
pub const CLOSED_STATUSES: [&str; 1] = ["done"];

/// Maps pre-v12 spellings forward since stale binaries still pass them. `cancelled` is deliberately
/// unmapped (archive instead); [`heal_legacy_statuses`] cleans stale rows.
pub fn normalize_status(raw: &str) -> Option<&'static str> {
    let s = raw.trim();
    if let Some(found) = STATUSES.iter().find(|k| k.eq_ignore_ascii_case(s)) {
        return Some(found);
    }
    match s.to_ascii_lowercase().as_str() {
        "next" => Some("todo"),
        "needs_review" | "review" => Some("in_review"),
        // v27: `blocked` is a HOLD (`blocked_reason`), not a status; old clients sending it mean
        // open work.
        "blocked" => Some("todo"),
        // `inbox` is not a status ("untriaged" is derived); old clients sending it mean `todo`.
        "inbox" => Some("todo"),
        _ => None,
    }
}

pub fn is_valid_status(s: &str) -> bool {
    normalize_status(s).is_some()
}

/// The error a bad status produces, in one place so every caller says the same
/// thing — including the bit users actually need, which is where `cancelled`
/// went.
fn invalid_status(status: &str) -> AppError {
    if status.trim().eq_ignore_ascii_case("cancelled")
        || status.trim().eq_ignore_ascii_case("canceled")
    {
        return AppError::Validation(
            "'cancelled' is no longer a status — archive the task instead".into(),
        );
    }
    AppError::Validation(format!(
        "unknown status '{status}' (expected one of {})",
        STATUSES.join(", ")
    ))
}

/// Heals pre-v12 statuses on every `initialize`, since stale binaries keep writing them.
pub fn heal_legacy_statuses(conn: &Connection) -> Result<(), AppError> {
    // Same order and effect as the v12 migration: archive the cancelled, then
    // rename. Kept in step with it deliberately — a divergence here would mean a
    // row's fate depended on which binary happened to open the DB first.
    conn.execute(
        "UPDATE tasks
            SET archived_at   = COALESCE(archived_at, strftime('%Y-%m-%d %H:%M:%f','now')),
                archive_batch = COALESCE(archive_batch, lower(hex(randomblob(16)))),
                status        = 'todo',
                completed_at  = NULL
          WHERE status = 'cancelled'",
        [],
    )?;
    conn.execute_batch(
        r#"
        UPDATE tasks SET status = 'todo'      WHERE status = 'next';
        UPDATE tasks SET status = 'in_review' WHERE status = 'needs_review';
        -- v27: a pre-v27 writer's `blocked` keeps its reason (that binary
        -- required one), so the hold survives and only the axis is corrected.
        UPDATE tasks SET status = 'todo'      WHERE status = 'blocked';
        -- 2026-11-14: `inbox` left the axis (see `normalize_status`). No
        -- version gate, because there is no column to add: this heal IS the
        -- migration, and it keeps converging rows a stale writer still files
        -- as `inbox` (the v1 column DEFAULT among them).
        UPDATE tasks SET status = 'todo'      WHERE status = 'inbox';
        "#,
    )?;
    Ok(())
}

/// Days a trashed task survives before [`purge_expired`] destroys it for good.
pub const RETENTION_DAYS: i64 = 30;

/// The board filter every query handing tasks to humans or agents must carry; missing it lets
/// deleted tasks fire reminders, count or dispatch. Grep `LIVE` to audit.
pub const LIVE: &str = "deleted_at IS NULL AND archived_at IS NULL";

/// Includes archived; used only by search.
pub const NOT_DELETED: &str = "deleted_at IS NULL";

/// One of the two hidden states. Both work identically and differ only in the
/// pair of columns they touch, so the batch mechanics live here once rather
/// than being written twice and drifting apart.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Hidden {
    Trashed,
    Archived,
}

impl Hidden {
    /// The human-facing timestamp: **when** it went. Compared by
    /// [`purge_expired`] and [`days_until_purge`], ordered on by the Trash view.
    fn stamp_col(self) -> &'static str {
        match self {
            Self::Trashed => "deleted_at",
            Self::Archived => "archived_at",
        }
    }

    /// The batch identity: **which** deletion it went in. A UUID, so two
    /// deletions can never share one however close together they land.
    fn batch_col(self) -> &'static str {
        match self {
            Self::Trashed => "delete_batch",
            Self::Archived => "archive_batch",
        }
    }

    /// Batch key with `COALESCE` to timestamp: pre-v8 writers leave NULL batches, which would
    /// otherwise form one giant batch where restoring anything restores everything.
    fn batch_key(self, prefix: &str) -> String {
        format!(
            "COALESCE({prefix}{}, {prefix}{})",
            self.batch_col(),
            self.stamp_col()
        )
    }
}

/// Batch roots only, so a deleted parent and its children don't list as separate restorable
/// entries.
pub(crate) fn batch_roots(hidden: Hidden) -> String {
    let (parent, own) = (hidden.batch_key("p."), hidden.batch_key("tasks."));
    format!(
        "NOT EXISTS (SELECT 1 FROM tasks p
                      WHERE p.id = tasks.parent_id AND {parent} = {own})"
    )
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Task {
    pub id: String,
    pub title: String,
    pub body: Option<String>,
    pub status: String,
    pub priority: i64,
    pub project: Option<String>,
    pub due_at: Option<String>,
    pub defer_until: Option<String>,
    pub recurrence: Option<String>,
    pub parent_id: Option<String>,
    pub sort_order: i64,
    pub created_at: String,
    pub updated_at: String,
    pub completed_at: Option<String>,
    pub repo_path: Option<String>,
    pub prompt: Option<String>,
    /// Computed: opted into unattended runs under the task's executor. Stored per executor
    /// (`bg_allowed`, `bg_codex_allowed`) so a pre-v8 runner can't run a Codex task with Claude
    /// (see [`crate::executor`]).
    pub bg_allowed: bool,
    /// Which background agent this task is dispatched to. Foreground dispatch
    /// is always Claude and ignores this.
    pub bg_executor: BackgroundExecutor,
    pub bg_writes_allowed: bool,
    pub reminded_at: Option<String>,
    /// Overrides the global background model for this task. NULL = use it.
    pub model: Option<String>,
    /// Grouping within a project or view. NULL = ungrouped.
    pub section_id: Option<String>,
    /// In the Trash since this instant; NULL = not trashed. Doubles as the
    /// batch key tying a subtree's deletion together — see [`trash`].
    pub deleted_at: Option<String>,
    /// Archived at this instant; NULL = not archived. Never auto-purged.
    pub archived_at: Option<String>,
    /// The speakable reference — rendered `T42`. `None` only for a row written
    /// by a pre-v6 binary and not yet healed by [`backfill_short_ids`].
    pub short_id: Option<i64>,
    /// Shell without `Edit`/`Write` (implied by `bg_writes_allowed`); still mutation-capable, so
    /// needs a git repo and checkpoint ([`crate::runner::ToolTier`]).
    pub bg_shell_allowed: bool,
    /// May run on a host without the repo. Default false in a column pre-v23 binaries don't read,
    /// so adding a remote host claims nothing new. See [`crate::routing`].
    pub bg_remote_allowed: bool,
    /// The machine this task runs on, as a host id; `None` is whichever host
    /// takes unassigned work (`routing`'s module docs).
    pub run_on: Option<String>,
    /// The retire date: once it passes, the runner archives the task
    /// ([`auto_archive_due`]) unless it needs Chris right then. `None` keeps it
    /// until somebody archives it by hand.
    pub archive_at: Option<String>,
    /// Comma-separated MCP server names a detached run may reach, validated against
    /// [`crate::mcp_registry::REGISTRY`]. Empty grants only the `cxtasks` router; meaningless for
    /// repo-bound runs.
    pub bg_mcp_servers: Option<String>,
    /// The hand-set HOLD (independent of `status`, v27): non-NULL moves the task to Waiting
    /// ([`not_held_sql`]). Dependency blocks come from `task_deps`; [`blocked_sql`] unions them.
    pub blocked_reason: Option<String>,
    /// What the next dispatch is for (work or review). One-shot: `finish_run` resets to `Work`, so
    /// don't treat it as persistent.
    pub bg_intent: BackgroundIntent,
    /// Per-task wall clock in minutes (NULL = global `timeout_minutes`). Read via
    /// [`crate::runner::timeout_for`], which is also written to the run row for
    /// [`crate::db::runs::sweep_abandoned`] (invariant 20).
    pub bg_timeout_minutes: Option<i64>,
    /// Per-run token ceiling (NULL = global `run_token_cap`, 0 disables). Raise with the clock: 25M
    /// default dies around minute 15 of a 60-minute run. Never raises `daily_token_cap` (invariant
    /// 6).
    pub bg_run_token_cap: Option<i64>,
    /// `script:<name> [arg]` or NULL; while `tripwire_state` is `armed` the task is hidden like a
    /// deferred one (invariant 26). Stored normalized (`Tripwire::to_string`) for byte-wise lease
    /// comparison.
    pub tripwire: Option<String>,
    /// Re-check cadence in minutes; NULL = manual (only on "check now").
    pub tripwire_every_minutes: Option<i64>,
    /// `complete` = auto-complete on trip so `blocked_by` releases dependents.
    /// NULL means surface only, which is the default.
    pub tripwire_on_trip: Option<String>,
    /// `armed` | `tripped` | `error`; NULL exactly when `tripwire` is. Only
    /// `armed` hides — a broken check must never keep a task hidden.
    pub tripwire_state: Option<String>,
    /// When the check last came back true. Bookkeeping, one-time.
    pub tripwire_tripped_at: Option<String>,
    /// Derived from an independent health observation for this exact runtime
    /// episode. Never stored on tasks; a real answer/reset expires it.
    #[serde(default)]
    pub tripwire_health_warning: bool,
}

impl Task {
    /// Has a non-empty `repo_path`. Not "can dispatch" (foreground falls back to home); gates the
    /// repo marker, "Reveal Repo in Finder" and the background Queue action.
    pub fn is_dispatchable(&self) -> bool {
        self.repo_path
            .as_deref()
            .map(|p| !p.trim().is_empty())
            .unwrap_or(false)
    }

    /// Waiting on a condition: the tripwire is set and still `armed`. This is
    /// the one state that hides the task (invariant 26); `tripped` and `error`
    /// both surface it.
    pub fn tripwire_armed(&self) -> bool {
        self.tripwire.is_some()
            && self.tripwire_state.as_deref().map(TripwireState::from_db)
                == Some(TripwireState::Armed)
    }

    /// A STANDING tripwire (`tripwire_on_trip` 'monitor' or 'run'): completing
    /// the task means "handled" and re-arms it, and the runner keeps checking
    /// it while it is done. See [`OnTrip::is_standing`].
    pub fn is_monitor(&self) -> bool {
        self.tripwire.is_some()
            && OnTrip::from_db(self.tripwire_on_trip.as_deref()).is_standing()
    }

    /// A self-running watch (`tripwire_on_trip = 'run'`): a trip queues the
    /// task itself. See [`OnTrip::Run`].
    pub fn is_run_watch(&self) -> bool {
        self.tripwire.is_some() && OnTrip::from_db(self.tripwire_on_trip.as_deref()) == OnTrip::Run
    }

    /// The prompt actually sent to Claude: explicit `prompt`, else title + body.
    pub fn effective_prompt(&self) -> String {
        if let Some(p) = self.prompt.as_deref().map(str::trim).filter(|p| !p.is_empty()) {
            return p.to_string();
        }
        match self.body.as_deref().map(str::trim).filter(|b| !b.is_empty()) {
            Some(body) => format!("{}\n\n{}", self.title, body),
            None => self.title.clone(),
        }
    }
}

// One identity for the persisted observation and its visibility. JSON array
// encoding agrees with serde_json for these string/null fields (tested through
// the real warning writer). No new schema or sync protocol is needed.
macro_rules! health_warning_sql {
    () => {
        "EXISTS (SELECT 1 FROM tripwire_runtime cxh_r JOIN task_comments cxh_c
         ON cxh_c.id = 'tripwire-health:' || json_array(tasks.id, tasks.tripwire, tasks.run_on,
             cxh_r.checked_at, cxh_r.requested_at,
             CASE WHEN cxh_r.checked_at IS NULL AND cxh_r.requested_at IS NULL THEN cxh_r.updated_at ELSE NULL END)
         WHERE cxh_r.task_id = tasks.id)"
    };
}

pub const HEALTH_WARNING_SQL: &str = health_warning_sql!();

/// **Index-positional, paired with [`row_to_task`].** A new column goes on the
/// END of both lists — inserting one in the middle silently shifts every
/// `row.get(n)` after it onto the wrong field.
pub(crate) const COLUMNS: &str = concat!("id, title, body, status, priority, project, due_at, defer_until, \
     recurrence, parent_id, sort_order, created_at, updated_at, completed_at, \
     repo_path, prompt, bg_allowed, bg_writes_allowed, reminded_at, model, section_id, \
     deleted_at, archived_at, short_id, bg_shell_allowed, bg_executor, bg_codex_allowed, \
     blocked_reason, bg_intent, bg_timeout_minutes, bg_run_token_cap, bg_remote_allowed, \
     bg_mcp_servers, tripwire, tripwire_every_minutes, tripwire_on_trip, tripwire_state, \
     tripwire_tripped_at, run_on, archive_at, ", health_warning_sql!(), " AS tripwire_health_warning");

pub(crate) fn row_to_task(row: &Row) -> rusqlite::Result<Task> {
    // Index 16 is the RAW `bg_allowed` column — Claude's gate alone — and index
    // 26 is Codex's. `Task.bg_allowed` is the one that matters to callers, so it
    // is folded here rather than at every read site.
    let bg_executor = BackgroundExecutor::from_db(&row.get::<_, String>(25)?);
    let bg_allowed = match bg_executor {
        BackgroundExecutor::Claude => row.get::<_, i64>(16)? != 0,
        BackgroundExecutor::Codex => row.get::<_, i64>(26)? != 0,
    };
    Ok(Task {
        id: row.get(0)?,
        title: row.get(1)?,
        body: row.get(2)?,
        // Normalized on READ as well as healed on open: a pull from a peer
        // still on the old vocabulary lands `inbox` rows between heals, and
        // no surface may print a status it can't name.
        status: {
            let raw: String = row.get(3)?;
            normalize_status(&raw).map(str::to_string).unwrap_or(raw)
        },
        priority: row.get(4)?,
        project: row.get(5)?,
        due_at: row.get(6)?,
        defer_until: row.get(7)?,
        recurrence: row.get(8)?,
        parent_id: row.get(9)?,
        sort_order: row.get(10)?,
        created_at: row.get(11)?,
        updated_at: row.get(12)?,
        completed_at: row.get(13)?,
        repo_path: row.get(14)?,
        prompt: row.get(15)?,
        bg_allowed,
        bg_executor,
        bg_writes_allowed: row.get::<_, i64>(17)? != 0,
        reminded_at: row.get(18)?,
        model: row.get(19)?,
        section_id: row.get(20)?,
        deleted_at: row.get(21)?,
        archived_at: row.get(22)?,
        short_id: row.get(23)?,
        bg_shell_allowed: row.get::<_, i64>(24)? != 0,
        blocked_reason: row.get(27)?,
        bg_intent: BackgroundIntent::from_db(&row.get::<_, String>(28)?),
        bg_timeout_minutes: row.get(29)?,
        bg_run_token_cap: row.get(30)?,
        bg_remote_allowed: row.get::<_, i64>(31)? != 0,
        bg_mcp_servers: row.get(32)?,
        tripwire: row.get(33)?,
        tripwire_every_minutes: row.get(34)?,
        tripwire_on_trip: row.get(35)?,
        tripwire_state: row.get(36)?,
        tripwire_tripped_at: row.get(37)?,
        run_on: row.get(38)?,
        archive_at: row.get(39)?,
        tripwire_health_warning: row.get(40)?,
    })
}

// T-numbers

/// `T42` or `t42` → `Some(42)`.
///
/// Everything else is `None` so a caller can fall through to a UUID lookup: a
/// UUID, a bare `42` (ambiguous — it could be a search term), a lone `T`, or
/// `T4x`. Hand-rolled rather than a regex because this is the whole grammar and
/// it isn't worth a dependency.
pub fn parse_short_ref(raw: &str) -> Option<i64> {
    let s = raw.trim();
    let digits = s.strip_prefix('T').or_else(|| s.strip_prefix('t'))?;
    if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    digits.parse().ok()
}

pub fn get_by_short_id(conn: &Connection, short_id: i64) -> Result<Option<Task>, AppError> {
    let sql = format!("SELECT {COLUMNS} FROM tasks WHERE short_id = ?1");
    let mut stmt = conn.prepare(&sql)?;
    let mut rows = stmt.query_map(params![short_id], row_to_task)?;
    match rows.next() {
        Some(r) => Ok(Some(r?)),
        None => Ok(None),
    }
}

/// Look up by `T42` or UUID. Unfiltered so trashed or archived tasks still resolve.
pub fn resolve_ref(conn: &Connection, raw: &str) -> Result<Option<Task>, AppError> {
    match parse_short_ref(raw) {
        Some(n) => get_by_short_id(conn, n),
        None => get(conn, raw.trim()),
    }
}

/// Number unnumbered tasks, ordered by `datetime(created_at), rowid`; runs on every `initialize`.
/// Scoped to `short_id IS NULL` so a T-number never changes.
pub fn backfill_short_ids(conn: &Connection) -> Result<usize, AppError> {
    let pending: Vec<String> = {
        let mut stmt = conn.prepare(
            "SELECT id FROM tasks WHERE short_id IS NULL
              ORDER BY datetime(created_at) ASC, rowid ASC",
        )?;
        let rows = stmt
            .query_map([], |r| r.get::<_, String>(0))?
            .collect::<Result<Vec<_>, _>>()?;
        rows
    };
    let mut assigned = 0usize;
    for id in &pending {
        // Stop when the lease is exhausted, or every startup asks once per unnumbered task.
        let Some(short) = crate::db::meta::claim_short_id(conn)? else { break };
        assigned += conn.execute(
            "UPDATE tasks SET short_id = ?1 WHERE id = ?2 AND short_id IS NULL",
            params![short, id],
        )?;
    }
    if assigned > 0 {
        log::info!("assigned T-numbers to {assigned} task(s)");
    }
    Ok(assigned)
}

// create

#[derive(Debug, Clone, Default, Deserialize, Serialize)]
pub struct NewTask {
    /// Client-supplied id makes offline create idempotent: a retried create returns the existing
    /// row instead of duplicating. None means the server picks.
    #[serde(default)]
    pub id: Option<String>,
    pub title: String,
    pub body: Option<String>,
    pub status: Option<String>,
    pub priority: Option<i64>,
    pub project: Option<String>,
    pub due_at: Option<String>,
    pub defer_until: Option<String>,
    pub recurrence: Option<String>,
    pub parent_id: Option<String>,
    pub repo_path: Option<String>,
    pub prompt: Option<String>,
    pub bg_allowed: Option<bool>,
    /// Defaults to Claude, so every existing caller keeps its behaviour.
    pub bg_executor: Option<BackgroundExecutor>,
    pub bg_writes_allowed: Option<bool>,
    pub bg_shell_allowed: Option<bool>,
    pub bg_remote_allowed: Option<bool>,
    #[serde(default)]
    pub run_on: Option<String>,
    #[serde(default)]
    pub archive_at: Option<String>,
    pub bg_mcp_servers: Option<String>,
    pub model: Option<String>,
    pub section_id: Option<String>,
    /// Required when `status` is `blocked`, rejected otherwise.
    pub blocked_reason: Option<String>,
    /// Per-task wall clock in minutes; None = use the global setting.
    pub bg_timeout_minutes: Option<i64>,
    /// Per-task ceiling on ONE run's tokens; None = use the global setting.
    pub bg_run_token_cap: Option<i64>,
    /// `script:<name> [arg]`, filed ARMED. Grammar checked here; script existence is the MCP's job
    /// since synced rows may name scripts only one host has.
    pub tripwire: Option<String>,
    /// Cadence in minutes; None = manual. Requires `tripwire`.
    pub tripwire_every_minutes: Option<i64>,
    /// `surface` (default) or `complete`. Requires `tripwire`.
    pub tripwire_on_trip: Option<String>,
}

/// Tripwire fields resolved together so `create` and `update` enforce the same normalization and
/// refusals everywhere.
struct TripwireColumns {
    spec: String,
    every: Option<i64>,
    /// `Some("complete")`, `Some("monitor")` or `None` — surface is the
    /// absence, so "no policy" has ONE representation.
    on_trip: Option<String>,
}

fn resolve_tripwire(
    spec: Option<&str>,
    every: Option<i64>,
    on_trip: Option<&str>,
) -> Result<Option<TripwireColumns>, AppError> {
    let spec = spec.map(str::trim).filter(|s| !s.is_empty());
    let on_trip = on_trip.map(str::trim).filter(|s| !s.is_empty());
    let Some(raw) = spec else {
        if every.is_some() || on_trip.is_some() {
            return Err(AppError::Validation(
                "this task has no tripwire — set `tripwire` (e.g. script:<name>) before a \
                 cadence or an on-trip policy"
                    .into(),
            ));
        }
        return Ok(None);
    };
    let parsed = Tripwire::parse(raw).map_err(AppError::Validation)?;
    tripwire::validate_cadence(parsed.kind(), every).map_err(AppError::Validation)?;
    let policy = OnTrip::parse(on_trip.unwrap_or("")).map_err(AppError::Validation)?;
    Ok(Some(TripwireColumns {
        spec: parsed.to_string(),
        every,
        on_trip: match policy {
            OnTrip::Surface => None,
            other => Some(other.as_str().to_string()),
        },
    }))
}

/// Monitors can't recur: completion creates an instance with no tripwire (invariant 26), ending the
/// check.
fn refuse_recurring_monitor(on_trip: Option<&str>, recurrence: Option<&str>) -> Result<(), AppError> {
    let monitor = on_trip.is_some() && OnTrip::from_db(on_trip).is_standing();
    let repeats = recurrence.map(str::trim).is_some_and(|r| !r.is_empty());
    if monitor && repeats {
        return Err(AppError::Validation(
            "a monitor tripwire can't also repeat — completing a monitor already re-arms it; \
             drop the recurrence, or use tripwire_on_trip 'surface'"
                .into(),
        ));
    }
    Ok(())
}

/// Refuse a run watch on a task that could never run (no repo or background off), rather than
/// failing at first trip.
fn refuse_unrunnable_watch(
    on_trip: Option<&str>,
    repo_path: Option<&str>,
    bg_allowed: bool,
) -> Result<(), AppError> {
    if on_trip.is_none() || OnTrip::from_db(on_trip) != OnTrip::Run {
        return Ok(());
    }
    if repo_path.map(str::trim).is_none_or(str::is_empty) {
        return Err(AppError::Validation(
            "tripwire_on_trip 'run' starts a background run on every trip, and this task has no \
             repo_path to run in — set repo_path, or use 'surface'"
                .into(),
        ));
    }
    if !bg_allowed {
        return Err(AppError::Validation(
            "tripwire_on_trip 'run' starts a background run on every trip, and background runs \
             are off for this task — set bg_allowed true (and bg_writes_allowed if the work \
             edits files), or use 'surface'"
                .into(),
        ));
    }
    Ok(())
}

/// Out-of-range run budgets are refused, not clamped: agents never look again, and clamping reads
/// as success.
fn validate_run_budget(
    timeout_minutes: Option<i64>,
    run_token_cap: Option<i64>,
) -> Result<(), AppError> {
    use crate::db::meta;
    if let Some(t) = timeout_minutes {
        if !(meta::MIN_TIMEOUT_MINUTES..=meta::MAX_TIMEOUT_MINUTES).contains(&t) {
            return Err(AppError::Validation(format!(
                "bg_timeout_minutes must be between {} and {} (got {t})",
                meta::MIN_TIMEOUT_MINUTES,
                meta::MAX_TIMEOUT_MINUTES
            )));
        }
    }
    if let Some(c) = run_token_cap {
        if !(meta::MIN_RUN_TOKEN_CAP..=meta::MAX_RUN_TOKEN_CAP).contains(&c) {
            return Err(AppError::Validation(format!(
                "bg_run_token_cap must be between {} and {} (got {c}); 0 disables the ceiling",
                meta::MIN_RUN_TOKEN_CAP,
                meta::MAX_RUN_TOKEN_CAP
            )));
        }
    }
    Ok(())
}

pub fn create(conn: &Connection, new: &NewTask) -> Result<Task, AppError> {
    let title = new.title.trim();
    if title.is_empty() {
        return Err(AppError::Validation("title must not be empty".into()));
    }
    let raw_status = new.status.as_deref().unwrap_or("todo");
    let status = normalize_status(raw_status).ok_or_else(|| invalid_status(raw_status))?;
    validate_run_budget(new.bg_timeout_minutes, new.bg_run_token_cap)?;
    let blocked_reason = new
        .blocked_reason
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());
    // A hold is written or it isn't; a closed task holds nothing.
    let blocked_reason = if CLOSED_STATUSES.contains(&status) { None } else { blocked_reason };
    // Same joint resolution as `update`, so the two cannot disagree about a
    // floor or a spelling. A task filed WITH a tripwire is filed armed.
    let tripwire_cols = resolve_tripwire(
        new.tripwire.as_deref(),
        new.tripwire_every_minutes,
        new.tripwire_on_trip.as_deref(),
    )?;
    refuse_recurring_monitor(
        tripwire_cols.as_ref().and_then(|t| t.on_trip.as_deref()),
        new.recurrence.as_deref(),
    )?;
    refuse_unrunnable_watch(
        tripwire_cols.as_ref().and_then(|t| t.on_trip.as_deref()),
        new.repo_path.as_deref(),
        new.bg_allowed.unwrap_or(false),
    )?;
    // Default to the LOWEST priority. With P0 = highest, defaulting to 0 would
    // silently mark every captured thought as drop-everything urgent.
    let priority = new
        .priority
        .unwrap_or(PRIORITY_LOWEST)
        .clamp(PRIORITY_HIGHEST, PRIORITY_LOWEST);
    // An existing client-supplied id means a retry: return that row and skip side effects.
    if let Some(supplied) = new.id.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        if let Some(existing) = get(conn, supplied)? {
            log::info!("create_task replayed for {supplied}; returning the existing row");
            return Ok(existing);
        }
    }
    let id = new
        .id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| uuid::Uuid::new_v4().to_string());
    let project = new.project.as_deref().map(str::trim).filter(|s| !s.is_empty());

    // Ensure the project row exists, or MCP-created projects get no sidebar entry or board row.
    if let Some(p) = project {
        crate::db::projects::ensure_exists(conn, p)?;
    }

    // A filed task inherits the project's primary repo when `repo_path` is blank (invariant 17);
    // an explicit path wins.
    let explicit_repo = new.repo_path.as_deref().map(str::trim).filter(|s| !s.is_empty());
    let repo_path = match (explicit_repo, project) {
        (None, Some(p)) => crate::db::projects::primary_repo(conn, p)?,
        _ => explicit_repo.map(str::to_string),
    };

    // Claim before insert, outside any transaction: gaps are fine, reuse isn't. `None` (lease
    // exhausted offline) still creates the task; `backfill_short_ids` numbers it later.
    let short_id = crate::db::meta::claim_short_id(conn)?;

    // New tasks sort to the top of their bucket.
    let sort_order: i64 = conn
        .query_row("SELECT COALESCE(MIN(sort_order), 0) - 1 FROM tasks", [], |r| {
            r.get(0)
        })
        .unwrap_or(0);

    // The enabled flag goes into the column belonging to the chosen executor and
    // 0 into the other, so a pre-v8 runner (which only knows `bg_allowed`) can
    // never see a Codex task as work — see `crate::executor`.
    let bg_executor = new.bg_executor.unwrap_or_default();
    let bg_enabled = new.bg_allowed.unwrap_or(false);
    let bg_claude_gate = bg_enabled && bg_executor == BackgroundExecutor::Claude;
    let bg_codex_gate = bg_enabled && bg_executor == BackgroundExecutor::Codex;

    conn.execute(
        "INSERT INTO tasks (id, title, body, status, priority, project, due_at, defer_until,
                            recurrence, parent_id, sort_order, repo_path, prompt,
                            bg_allowed, bg_writes_allowed, bg_shell_allowed, model, section_id,
                            short_id, bg_executor, bg_codex_allowed, blocked_reason,
                            bg_timeout_minutes, bg_run_token_cap, bg_remote_allowed,
                            bg_mcp_servers, tripwire, tripwire_every_minutes, tripwire_on_trip,
                            tripwire_state, run_on, archive_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17, ?18,
                 ?19, ?20, ?21, ?22, ?23, ?24, ?25, ?26, ?27, ?28, ?29, ?30, ?31, ?32)",
        params![
            id,
            title,
            new.body.as_deref().map(str::trim).filter(|s| !s.is_empty()),
            status,
            priority,
            project,
            new.due_at,
            new.defer_until,
            new.recurrence,
            new.parent_id,
            sort_order,
            repo_path,
            new.prompt.as_deref().map(str::trim).filter(|s| !s.is_empty()),
            i64::from(bg_claude_gate),
            i64::from(new.bg_writes_allowed.unwrap_or(false)),
            i64::from(new.bg_shell_allowed.unwrap_or(false)),
            new.model.as_deref().map(str::trim).filter(|s| !s.is_empty()),
            new.section_id.as_deref().filter(|s| !s.is_empty()),
            short_id,
            bg_executor,
            i64::from(bg_codex_gate),
            blocked_reason,
            new.bg_timeout_minutes,
            new.bg_run_token_cap,
            i64::from(new.bg_remote_allowed.unwrap_or(false)),
            new.bg_mcp_servers.as_deref().map(str::trim).filter(|s| !s.is_empty()),
            tripwire_cols.as_ref().map(|t| t.spec.clone()),
            tripwire_cols.as_ref().and_then(|t| t.every),
            tripwire_cols.as_ref().and_then(|t| t.on_trip.clone()),
            tripwire_cols.as_ref().map(|_| TripwireState::Armed.as_str()),
            new.run_on.as_deref().map(str::trim).filter(|s| !s.is_empty()),
            new.archive_at.as_deref().map(str::trim).filter(|s| !s.is_empty()),
        ],
    )?;
    if tripwire_cols.is_some() {
        crate::db::tripwires::ensure_runtime(conn, &id)?;
    }

    get(conn, &id)?.ok_or_else(|| AppError::NotFound("task vanished after insert".into()))
}

// read

pub fn get(conn: &Connection, id: &str) -> Result<Option<Task>, AppError> {
    let sql = format!("SELECT {COLUMNS} FROM tasks WHERE id = ?1");
    let mut stmt = conn.prepare(&sql)?;
    let mut rows = stmt.query_map(params![id], row_to_task)?;
    match rows.next() {
        Some(r) => Ok(Some(r?)),
        None => Ok(None),
    }
}

/// Children matching the parent's trash/archive state, so a trashed parent previews what restore
/// brings back. `IS` because batch values are usually NULL.
pub fn list_children(conn: &Connection, parent_id: &str) -> Result<Vec<Task>, AppError> {
    let sql = format!(
        "SELECT {COLUMNS} FROM tasks
          WHERE parent_id = ?1
            AND deleted_at  IS (SELECT deleted_at  FROM tasks WHERE id = ?1)
            AND archived_at IS (SELECT archived_at FROM tasks WHERE id = ?1)
          ORDER BY sort_order ASC, created_at ASC"
    );
    let mut stmt = conn.prepare(&sql)?;
    let rows = stmt
        .query_map(params![parent_id], row_to_task)?
        .collect::<Result<Vec<_>, _>>()?;
    Ok(rows)
}

/// The sidebar views. Each is a WHERE fragment over `tasks`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum View {
    /// Open work with no home and no date (not held, running or a decision); NOT `status =
    /// 'inbox'`. A project, a view section (Personal, Backlog) or due date triages it. The badge is
    /// its length ([`view_counts`]).
    Inbox,
    /// Due (or overdue) by end of the local day, not deferred, not closed.
    Today,
    /// Held by a start date, armed tripwire, open blocker or hand-set block; oldest-first. Gate:
    /// [`waiting_sql`].
    /// The `upcoming` alias keeps un-updated clients from failing to deserialize.
    #[serde(alias = "upcoming")]
    Waiting,
    /// Open and not HELD; a future due date doesn't disqualify, since it's a deadline.
    /// [`View::All`] minus the hold.
    Open,
    /// Everything open, held rows included. No sidebar row since the Open
    /// split — this is what a project drill-down and the GSD board query,
    /// because "show me this project" means all of it.
    All,
    /// Work that has been produced and is waiting on a human to accept it —
    /// usually a finished background run, but a human can park a task here too.
    InReview,
    /// Closed. One status since v12: dropping a task archives it.
    Done,
    /// Soft-deleted, still recoverable. Purged after [`RETENTION_DAYS`].
    Trash,
    /// Deliberately set aside. Never purged, always restorable.
    Archive,
    /// All standing tripwires ([`MONITOR_SQL`]), done ones included since they're still checked.
    /// Separate from Inbox so fired reports aren't skimmed; badge counts fired ones only.
    Monitors,
}

impl View {
    /// True for the two views that deliberately look *past* the `LIVE` filter.
    /// Every other view is on the board and must never show a hidden task.
    pub(crate) fn is_hidden_view(self) -> bool {
        matches!(self, View::Trash | View::Archive)
    }
}

#[derive(Debug, Clone, Default, Deserialize, Serialize)]
pub struct ListFilters {
    pub view: Option<View>,
    pub project: Option<String>,
    pub status: Option<String>,
    /// Narrow to tasks carrying ALL of these tags.
    pub tags: Option<Vec<String>>,
    /// Hide tasks with an open blocker. Off by default — you still want to SEE
    /// blocked work on the board, just not be handed it by `next_task`.
    pub hide_blocked: Option<bool>,
    /// Include EVERY subtask as a row. Default false: [`own_row_sql`] decides,
    /// so one whose parent is still open renders nested in the detail pane.
    pub include_subtasks: Option<bool>,
    pub limit: Option<u32>,
}

/// Local-day upper bound for "today": tomorrow's local midnight, expressed as
/// naive local wall-clock so it compares against `datetime(col,'localtime')`.
pub(crate) const TOMORROW_LOCAL: &str = "datetime(date('now','localtime'), '+1 day')";

/// Date half of waiting. `list_due` uses it alone since tripwires aren't evaluated before their
/// date.
pub const DEFER_PASSED: &str = "(defer_until IS NULL OR datetime(defer_until) <= datetime('now'))";

/// The CONDITION half: no tripwire, or one that has already tripped or broken.
/// Only `armed` hides (invariant 26) — `tripped` and `error` both surface the
/// task, because a check that cannot run must never keep work out of sight.
pub const TRIPWIRE_NOT_ARMED: &str = "(tripwire_state IS NULL OR tripwire_state <> 'armed')";

/// Tag marking a DECISION only Chris can answer (convention, not column, invariant 29). Today shows
/// it, Inbox doesn't; `next_task` and runner claims skip it, and background queueing refuses it.
pub const DECISION_TAG: &str = "decision";

/// Keeps a fired MONITOR fired until completed. For EVENT checks (email, nightly report), where the
/// next false only means nothing new and would hide unread findings.
pub const STICKY_TAG: &str = "sticky";

/// Row-side predicate: the task carries [`STICKY_TAG`].
pub fn is_sticky_sql() -> String {
    format!(
        "EXISTS(SELECT 1 FROM task_tags cxs_tt JOIN tags cxs_g ON cxs_g.id = cxs_tt.tag_id
                 WHERE cxs_tt.task_id = tasks.id AND cxs_g.name = '{STICKY_TAG}' COLLATE NOCASE)"
    )
}

/// Row-side predicate: the task carries [`DECISION_TAG`].
pub fn is_decision_sql() -> String {
    format!(
        "EXISTS(SELECT 1 FROM task_tags cxd_tt JOIN tags cxd_g ON cxd_g.id = cxd_tt.tag_id
                 WHERE cxd_tt.task_id = tasks.id AND cxd_g.name = '{DECISION_TAG}' COLLATE NOCASE)"
    )
}

/// Row-side predicate: the task is NOT a decision. Shared by `next_task` and
/// both runner claim paths, the way `NOT_SUPERSEDED` is, so the three cannot
/// drift on what "agent work" means.
pub fn not_decision_sql() -> String {
    format!("NOT {}", is_decision_sql())
}

/// Held by date, tripwire, open blocker or written block, shared by [`View::Waiting`] and
/// `FilterSpec.waiting`. Unlike [`planned_sql`] includes blockers (invariant 10).
/// `COALESCE` on tripwire state is required because this is negated; NULL would drop tasks without
/// tripwires.
pub fn waiting_sql() -> String {
    format!(
        "({} OR ({TRIPWIRE_ARMED} AND NOT {HEALTH_WARNING_SQL}) OR {})",
        DEFERRED_SQL,
        blocked_sql()
    )
}

/// No project and no view-level section (the only section a project-less row is seen under).
pub const UNFILED_SQL: &str = "(COALESCE(TRIM(project), '') = '' \
     AND NOT EXISTS (SELECT 1 FROM sections cxu_s \
                      WHERE cxu_s.id = tasks.section_id AND cxu_s.project IS NULL))";

/// The DATE half of [`waiting_sql`]: a start date that has not arrived. The
/// exact complement of [`DEFER_PASSED`], written out rather than negated so a
/// filter naming this kind reads the same way the view does.
pub const DEFERRED_SQL: &str =
    "(defer_until IS NOT NULL AND datetime(defer_until) > datetime('now'))";

/// Armed tripwire holding a task whose work hasn't started; queued, running or review tasks are
/// past it, so run-watch results stay on Today. `COALESCE` matters because this is negated.
pub const TRIPWIRE_ARMED: &str = "(COALESCE(tripwire_state, '') = 'armed' \
     AND status NOT IN ('in_progress', 'queued', 'in_review'))";

/// **A monitor**: a STANDING tripwire (`tripwire_on_trip = 'monitor'`), the
/// SQL twin of [`Task::is_monitor`]. Never NULL, so it is safe negated.
pub const MONITOR_SQL: &str =
    "(tripwire IS NOT NULL AND COALESCE(tripwire_on_trip, '') IN ('monitor', 'run'))";

/// Any tripped or errored tripwire: Today lists it and Inbox leaves it out, since a trip asks for
/// attention now.
pub const SURFACED_TRIPWIRE_SQL: &str = "(tripwire IS NOT NULL \
     AND COALESCE(tripwire_state, '') IN ('tripped', 'error'))";

/// Held by written reason or open dependency; both draw the blocked badge. Trashed or archived
/// blockers hold nothing (invariant 10).
pub fn blocked_sql() -> String {
    format!("(blocked_reason IS NOT NULL OR {})", dep_blocked_sql())
}

/// An open dependency on THIS row, as a correlated subquery. Shared by
/// [`blocked_sql`] and [`not_held_sql`] so the badge and the actionable views
/// cannot disagree about what "another task is in the way" means.
fn dep_blocked_sql() -> String {
    let closed = closed_list();
    format!(
        "EXISTS(SELECT 1 FROM task_deps cxw_d JOIN tasks cxw_b ON cxw_b.id = cxw_d.blocked_by_id
                 WHERE cxw_d.task_id = tasks.id
                   AND cxw_b.status NOT IN ({closed})
                   AND cxw_b.deleted_at IS NULL AND cxw_b.archived_at IS NULL)"
    )
}

/// Date passed AND no tripwire armed (literal pinned by `not_deferred_is_the_two_halves`). Only
/// HALF of workable; use [`not_held_sql`] unless a blocker doesn't apply (tripwire lane).
pub const NOT_DEFERRED: &str = "((defer_until IS NULL OR datetime(defer_until) <= datetime('now')) \
     AND (tripwire_state IS NULL OR tripwire_state <> 'armed' \
          OR status IN ('in_progress', 'queued', 'in_review')))";

/// Exact complement of [`waiting_sql`], carried by every actionable surface: no date, tripwire,
/// reason or open blocker hold (blockers since v27).
pub fn not_held_sql() -> String {
    format!(
        "(({NOT_DEFERRED} OR ({DEFER_PASSED} AND {HEALTH_WARNING_SQL})) AND blocked_reason IS NULL AND NOT {})",
        dep_blocked_sql()
    )
}

/// Actionable: not held. Shared by [`View::Open`] and `projects::board` so counts agree. No
/// due-date gate: `defer_until` says "not yet".
pub fn actionable_sql() -> String {
    not_held_sql()
}

/// Deferred or armed: [`waiting_sql`] minus blockers. Name kept because iOS decodes `planned_count`
/// non-optionally.
pub fn planned_sql() -> String {
    format!("({DEFERRED_SQL} OR ({TRIPWIRE_ARMED} AND NOT {HEALTH_WARNING_SQL}))")
}

pub(crate) fn closed_list() -> String {
    CLOSED_STATUSES
        .iter()
        .map(|s| format!("'{s}'"))
        .collect::<Vec<_>>()
        .join(", ")
}

/// A task gets its own row if top-level, or open with a parent that's done, archived or trashed
/// (else it appears on no list). Used by list, badges, board counts and `next_task`. `table` is the
/// query's `tasks` alias.
pub fn own_row_sql(table: &str) -> String {
    let closed = closed_list();
    format!(
        "({table}.parent_id IS NULL
          OR ({table}.status NOT IN ({closed})
              AND NOT EXISTS (SELECT 1 FROM tasks cxr_p
                               WHERE cxr_p.id = {table}.parent_id
                                 AND cxr_p.status NOT IN ({closed})
                                 AND cxr_p.deleted_at IS NULL
                                 AND cxr_p.archived_at IS NULL)))"
    )
}

/// Fragments that ARE the view. No `status NOT IN ('done')` default: callers apply it as a
/// removable chip (invariant 21); `Done`/`InReview` keep status predicates.
pub(crate) fn view_where(view: View) -> Vec<String> {
    let mut parts: Vec<String> = Vec::new();
    // Trashed and archived tasks are invisible to every view but their own.
    // This one line is what makes "deleted" mean deleted everywhere else —
    // including `view_counts`, which is implemented on top of `list`.
    if !view.is_hidden_view() {
        parts.push(LIVE.into());
    }
    match view {
        View::Inbox => {
            // The three in-flight statuses are excluded because Today already
            // surfaces them regardless of date (see the hatch below). A task
            // sitting in two views reads as two tasks.
            parts.push("status NOT IN ('in_progress', 'queued', 'in_review')".into());
            // A decision is on Today for the same reason in-flight work is —
            // it needs a human now — so it leaves here for the same reason.
            parts.push(not_decision_sql());
            // Held work — deferred, on a tripwire, blocked — is deliberately out
            // of sight until released; same rule as Today, same `datetime()` on
            // both operands (invariant 1).
            parts.push(not_held_sql());
            // A dated task is triaged, so it leaves Inbox. A null test, so invariant 1 doesn't
            // apply.
            parts.push("due_at IS NULL".into());
            // …and so has a task with a HOME: a project, or one of the
            // view-level sections (`sections.project IS NULL` — Personal,
            // Backlog). Dragging a row into one of those is filing it, so it
            // leaves here the way giving it a project does.
            //
            // The section test goes through `sections` rather than trusting
            // `section_id IS NOT NULL`: a project-less task pointing at a
            // PROJECT's section, or at one sync has not delivered yet, has no
            // home anyone can see, and hiding it from the Inbox would lose it.
            parts.push(UNFILED_SQL.into());
            // …and a MONITOR is never left to file: it is standing
            // infrastructure with its own view. A fired one goes to Today.
            parts.push(format!("NOT {MONITOR_SQL}"));
            // …and a tripwire that tripped is on Today (below), so not here too.
            parts.push(format!("NOT {SURFACED_TRIPWIRE_SQL}"));
        }
        View::Today => {
            // Not held — deferred, armed, or blocked…
            parts.push(not_held_sql());
            // Due before tomorrow's local midnight (overdue included) or in flight, a decision
            // awaiting Chris (`DECISION_TAG`), or any tripped/broken tripwire.
            parts.push(format!(
                "((due_at IS NOT NULL AND datetime(due_at,'localtime') < {TOMORROW_LOCAL})
                  OR status IN ('in_progress','queued','in_review')
                  OR {}
                  OR {SURFACED_TRIPWIRE_SQL}
                  OR {HEALTH_WARNING_SQL})",
                is_decision_sql()
            ));
        }
        View::Waiting => parts.push(waiting_sql()),
        View::Monitors => parts.push(MONITOR_SQL.into()),
        // Not held. Same shared predicate the board counts with — and
        // deliberately no date gate, so a deadline is visible before the day
        // it falls due.
        View::Open => parts.push(actionable_sql()),
        View::All => {}
        View::InReview => parts.push("status = 'in_review'".into()),
        View::Done => parts.push(format!("status IN ({})", closed_list())),
        // Ordered newest-first below, and listing batch roots only so a deleted
        // parent doesn't appear alongside each of the children it took with it.
        View::Trash => {
            parts.push("deleted_at IS NOT NULL".into());
            parts.push(batch_roots(Hidden::Trashed));
        }
        // Trash wins over Archive for display: something both archived and
        // trashed is *in the Trash*, on the purge clock, and needs to be
        // findable there. Restoring it returns it to the Archive.
        View::Archive => {
            parts.push("archived_at IS NOT NULL AND deleted_at IS NULL".into());
            parts.push(batch_roots(Hidden::Archived));
        }
    }
    parts
}

/// Views whose status predicate IS the view: adding the closed-work default would empty them.
pub(crate) fn view_owns_status(view: View) -> bool {
    matches!(
        view,
        View::Done | View::InReview | View::Trash | View::Archive | View::Monitors
    )
}

/// View sort keys without section grouping. Trash and Archive sort newest set aside first; wrap
/// both datetime operands.
pub(crate) fn view_default_order(view: Option<View>) -> &'static str {
    match view {
        Some(View::Trash) => "datetime(deleted_at) DESC, datetime(created_at) DESC",
        Some(View::Archive) => "datetime(archived_at) DESC, datetime(created_at) DESC",
        // Oldest first: the point of Waiting is to notice what has waited
        // longest, and priority order would bury a P3 that has sat for a
        // month under a P1 filed this morning.
        Some(View::Waiting) => "datetime(created_at) ASC, rowid ASC",
        _ => "priority ASC, \
              CASE WHEN due_at IS NULL THEN 1 ELSE 0 END ASC, \
              datetime(due_at) ASC",
    }
}

/// The section keys the board order opens with. Only under the default sort,
/// and never in a hidden view — see `db::search::filtered`.
pub(crate) const SECTION_ORDER: &str = "(section_id IS NULL) ASC, \
     COALESCE((SELECT sort_order FROM sections s WHERE s.id = tasks.section_id), 0) ASC";

/// A view's task list, an adapter over [`db::search::filtered`], the one query builder (invariant
/// 21).
pub fn list(conn: &Connection, filters: &ListFilters) -> Result<Vec<Task>, AppError> {
    let view = filters.view.unwrap_or(View::All);
    let spec = crate::db::search::FilterSpec {
        view: Some(view),
        project: filters.project.clone(),
        statuses: filters
            .status
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(|s| vec![s.to_string()]),
        // The default every open view used to carry inline. Explicit now, so
        // the app can render it as a chip and take it off.
        exclude_statuses: (!view_owns_status(view)).then(|| vec![CLOSED_STATUSES[0].to_string()]),
        // …which means this caller has already said everything it wants about
        // closure; the search-side default must not add a second rule.
        exclude_closed: Some(false),
        tags: filters.tags.clone(),
        hide_blocked: filters.hide_blocked,
        include_subtasks: filters.include_subtasks,
        limit: filters.limit,
        ..Default::default()
    };
    crate::db::search::filtered(conn, &spec)
}

/// The single most pressing open task — what `/next` answers with.
///
/// Ranking: overdue first, then priority, then nearest due date, then manual
/// order. Deferred, blocked, closed and review-pending tasks are excluded.
pub fn next_task(conn: &Connection, project: Option<&str>) -> Result<Option<Task>, AppError> {
    let closed = closed_list();
    // Skip held tasks, keeping the strict armed gate (a broken watcher isn't permission to work).
    // Skip `in_review` too (done, awaiting a human), but it stays out of CLOSED_STATUSES, which
    // feeds counts and views.
    let mut sql = format!(
        "SELECT {COLUMNS} FROM tasks
         WHERE {LIVE}
           AND status NOT IN ({closed})
           AND status <> 'in_review'
           AND {TRIPWIRE_NOT_ARMED}
           AND {}
           AND {}
           AND {}
           AND {}",
        own_row_sql("tasks"),
        not_held_sql(),
        crate::db::relations::NOT_SUPERSEDED,
        not_decision_sql()
    );
    let mut binds: Vec<String> = Vec::new();
    if let Some(p) = project.map(str::trim).filter(|p| !p.is_empty()) {
        // Scoped, so `/next CXVentures` can hand back work sitting in a project
        // nested under it — otherwise nesting a wave of tasks under an area
        // would quietly remove them from what that area hands you.
        let scope = crate::db::projects::expand_scope(conn, p)?;
        let placeholders = crate::db::projects::scope_placeholders(&scope);
        sql.push_str(&format!(" AND project COLLATE NOCASE IN ({placeholders})"));
        binds.extend(scope);
    }
    sql.push_str(
        " ORDER BY (due_at IS NOT NULL AND datetime(due_at) <= datetime('now')) DESC,
                   priority ASC,
                   CASE WHEN due_at IS NULL THEN 1 ELSE 0 END ASC,
                   datetime(due_at) ASC,
                   sort_order ASC
         LIMIT 1",
    );
    let mut stmt = conn.prepare(&sql)?;
    let mut rows = stmt.query_map(params_from_iter(binds.iter()), row_to_task)?;
    match rows.next() {
        Some(r) => Ok(Some(r?)),
        None => Ok(None),
    }
}

/// Open decisions (live, not closed or deferred, [`DECISION_TAG`]), appended by MCP `next_task` so
/// agents learn what only Chris can move.
pub fn open_decisions(conn: &Connection) -> Result<Vec<Task>, AppError> {
    let closed = closed_list();
    let sql = format!(
        "SELECT {COLUMNS} FROM tasks
         WHERE {LIVE}
           AND status NOT IN ({closed})
           AND {}
           AND {}
         ORDER BY priority ASC, datetime(created_at) ASC, rowid ASC",
        not_held_sql(),
        is_decision_sql()
    );
    let mut stmt = conn.prepare(&sql)?;
    let rows = stmt.query_map([], row_to_task)?.collect::<Result<Vec<_>, _>>()?;
    Ok(rows)
}

/// Distinct project names with open/closed counts, for the sidebar.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProjectSummary {
    pub project: String,
    pub open_count: i64,
}

pub fn list_projects(conn: &Connection) -> Result<Vec<ProjectSummary>, AppError> {
    let closed = closed_list();
    let own_row = own_row_sql("tasks");
    let sql = format!(
        "SELECT project, COUNT(*) FROM tasks
         WHERE {LIVE} AND project IS NOT NULL AND TRIM(project) <> ''
           AND status NOT IN ({closed}) AND {own_row}
         GROUP BY project ORDER BY COUNT(*) DESC, project ASC"
    );
    let mut stmt = conn.prepare(&sql)?;
    let rows = stmt
        .query_map([], |r| {
            Ok(ProjectSummary {
                project: r.get(0)?,
                open_count: r.get(1)?,
            })
        })?
        .collect::<Result<Vec<_>, _>>()?;
    Ok(rows)
}

/// Per-view counts for the sidebar badges.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ViewCounts {
    pub inbox: i64,
    pub today: i64,
    /// Legacy copy of `waiting`: iOS decodes `upcoming` non-optionally, so dropping it breaks
    /// `view_counts` there. Remove once the phone ships without it.
    pub upcoming: i64,
    pub waiting: i64,
    pub in_review: i64,
    /// Today's rows whose due instant has PASSED — the phone's urgency pill.
    /// A subset of `today`, so `today - overdue` is what's due later today.
    /// New in 2026-11; a client that predates it ignores the key.
    pub overdue: i64,
    /// Monitors that have FIRED (tripped or errored) — what needs reading, not
    /// the Monitors view's length, which is mostly quiet armed checks. New in
    /// 2026-11; a client that predates it ignores the key.
    #[serde(default)]
    pub monitors: i64,
}

pub fn view_counts(conn: &Connection) -> Result<ViewCounts, AppError> {
    let rows = |view: View| -> Result<Vec<Task>, AppError> {
        list(
            conn,
            &ListFilters {
                view: Some(view),
                limit: Some(2000),
                ..Default::default()
            },
        )
    };
    let count = |view: View| -> Result<i64, AppError> { Ok(rows(view)?.len() as i64) };
    let waiting = count(View::Waiting)?;
    let today_rows = rows(View::Today)?;
    // Through SQLite's datetime(), both operands wrapped (invariant 1): due
    // dates are stored in more than one shape, and a byte-wise or a
    // hand-parsed compare gets one of them wrong.
    let mut overdue = 0i64;
    for due in today_rows.iter().filter_map(|t| t.due_at.as_deref()) {
        let past: bool = conn.query_row(
            "SELECT COALESCE(datetime(?1) < datetime('now'), 0)",
            [due],
            |r| r.get(0),
        )?;
        if past {
            overdue += 1;
        }
    }
    Ok(ViewCounts {
        // The Inbox view's length, so badge and header agree (see `View::Inbox`).
        inbox: count(View::Inbox)?,
        today: today_rows.len() as i64,
        overdue,
        // Legacy key, same number as `waiting` — see the field's comment.
        upcoming: waiting,
        waiting,
        in_review: count(View::InReview)?,
        monitors: rows(View::Monitors)?
            .iter()
            .filter(|t| {
                t.is_monitor()
                    && t.tripwire_state.as_deref().map(TripwireState::from_db)
                        .is_some_and(|s| s != TripwireState::Armed)
            })
            .count() as i64,
    })
}

// update

/// `None` = leave alone, `Some(None)` = clear the column, `Some(Some(v))` = set.
/// JSON `null` clears; an absent key leaves the column untouched.
fn double_option<'de, T, D>(de: D) -> Result<Option<Option<T>>, D::Error>
where
    T: Deserialize<'de>,
    D: Deserializer<'de>,
{
    Deserialize::deserialize(de).map(Some)
}

/// Absent = leave alone, explicit `null` = clear. `skip_serializing_if` on every field is required:
/// otherwise a JSON round trip (as `api::dispatch` does) sends `null` and wipes unset fields. See
/// `a_patch_survives_a_json_round_trip_without_clearing_anything`.
#[derive(Debug, Clone, Default, Deserialize, Serialize)]
pub struct TaskPatch {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(default, deserialize_with = "double_option", skip_serializing_if = "Option::is_none")]
    pub body: Option<Option<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub status: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub priority: Option<i64>,
    #[serde(default, deserialize_with = "double_option", skip_serializing_if = "Option::is_none")]
    pub project: Option<Option<String>>,
    #[serde(default, deserialize_with = "double_option", skip_serializing_if = "Option::is_none")]
    pub due_at: Option<Option<String>>,
    #[serde(default, deserialize_with = "double_option", skip_serializing_if = "Option::is_none")]
    pub defer_until: Option<Option<String>>,
    #[serde(default, deserialize_with = "double_option", skip_serializing_if = "Option::is_none")]
    pub recurrence: Option<Option<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sort_order: Option<i64>,
    #[serde(default, deserialize_with = "double_option", skip_serializing_if = "Option::is_none")]
    pub repo_path: Option<Option<String>>,
    #[serde(default, deserialize_with = "double_option", skip_serializing_if = "Option::is_none")]
    pub prompt: Option<Option<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub bg_allowed: Option<bool>,
    /// Background executor. Resolved with `bg_allowed` and `model` in [`update`], since the flag
    /// column and model are executor-specific.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub bg_executor: Option<BackgroundExecutor>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub bg_writes_allowed: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub bg_shell_allowed: Option<bool>,
    /// Plain `Option<bool>`: the column is `NOT NULL DEFAULT 0`, so there's no clear state.
    pub bg_remote_allowed: Option<bool>,
    /// `Some("")` clears the list; absent leaves it alone.
    pub bg_mcp_servers: Option<String>,
    /// The machine this task runs on, as a host id. `Some(None)` clears it, so
    /// the task goes back to whichever host takes unassigned work.
    #[serde(default, deserialize_with = "double_option", skip_serializing_if = "Option::is_none")]
    pub run_on: Option<Option<String>>,
    /// The retire date ([`auto_archive_due`]). `Some(None)` clears it.
    #[serde(default, deserialize_with = "double_option", skip_serializing_if = "Option::is_none")]
    pub archive_at: Option<Option<String>>,
    #[serde(default, deserialize_with = "double_option", skip_serializing_if = "Option::is_none")]
    pub model: Option<Option<String>>,
    #[serde(default, deserialize_with = "double_option", skip_serializing_if = "Option::is_none")]
    pub section_id: Option<Option<String>>,
    /// Hand-set hold: `Some(Some(reason))` holds, `Some(None)` or empty releases, absent leaves it.
    /// [`update`] releases it on `done` (nothing held) and `queued` (re-queueing un-parks).
    #[serde(default, deserialize_with = "double_option", skip_serializing_if = "Option::is_none")]
    pub blocked_reason: Option<Option<String>>,
    /// Work or review. Plain `Option` since `NOT NULL`; resolved alone in [`update`], not in the
    /// executor block.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub bg_intent: Option<BackgroundIntent>,
    /// Per-task wall clock; `double_option` so `null` returns to the global default.
    #[serde(default, deserialize_with = "double_option", skip_serializing_if = "Option::is_none")]
    pub bg_timeout_minutes: Option<Option<i64>>,
    /// Per-task ceiling on ONE run's tokens. `double_option` for the reason
    /// above; `Some(Some(0))` disables the ceiling and `Some(None)` restores
    /// the global one — two different things that must stay distinguishable.
    #[serde(default, deserialize_with = "double_option", skip_serializing_if = "Option::is_none")]
    pub bg_run_token_cap: Option<Option<i64>>,
    /// The tripwire spec. `Some(None)` clears the tripwire and every column
    /// beside it; a new or changed spec re-arms. Resolved together with the
    /// four fields below in [`update`] — see the block there.
    #[serde(default, deserialize_with = "double_option", skip_serializing_if = "Option::is_none")]
    pub tripwire: Option<Option<String>>,
    /// Cadence in minutes; `Some(None)` = manual. Floor-checked against the
    /// spec's kind.
    #[serde(default, deserialize_with = "double_option", skip_serializing_if = "Option::is_none")]
    pub tripwire_every_minutes: Option<Option<i64>>,
    /// `surface` | `complete`; `Some(None)` = surface.
    #[serde(default, deserialize_with = "double_option", skip_serializing_if = "Option::is_none")]
    pub tripwire_on_trip: Option<Option<String>>,
    /// The ONLY state a caller may write is `armed`, and only from `tripped`
    /// or `error` — a re-arm. The runner owns the other two.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tripwire_state: Option<String>,
    /// "Check now": stamps a request on the runtime row for the runner's next
    /// tick, whatever the cadence. Refused while the task is deferred.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tripwire_check_requested: Option<bool>,
}

impl TaskPatch {
    pub fn is_empty(&self) -> bool {
        self.title.is_none()
            && self.body.is_none()
            && self.status.is_none()
            && self.priority.is_none()
            && self.project.is_none()
            && self.due_at.is_none()
            && self.defer_until.is_none()
            && self.recurrence.is_none()
            && self.sort_order.is_none()
            && self.repo_path.is_none()
            && self.prompt.is_none()
            && self.bg_allowed.is_none()
            && self.bg_executor.is_none()
            && self.bg_writes_allowed.is_none()
            && self.bg_shell_allowed.is_none()
            && self.bg_remote_allowed.is_none()
            && self.run_on.is_none()
            && self.archive_at.is_none()
            && self.bg_mcp_servers.is_none()
            && self.model.is_none()
            && self.section_id.is_none()
            && self.blocked_reason.is_none()
            && self.bg_intent.is_none()
            && self.bg_timeout_minutes.is_none()
            && self.bg_run_token_cap.is_none()
            && self.tripwire.is_none()
            && self.tripwire_every_minutes.is_none()
            && self.tripwire_on_trip.is_none()
            && self.tripwire_state.is_none()
            && self.tripwire_check_requested.is_none()
    }

    fn touches_tripwire(&self) -> bool {
        self.tripwire.is_some()
            || self.tripwire_every_minutes.is_some()
            || self.tripwire_on_trip.is_some()
            || self.tripwire_state.is_some()
            || self.tripwire_check_requested.is_some()
    }
}

/// Compare project names as the database does (NOCASE, inner whitespace collapsed).
fn eq_name(a: &str, b: &str) -> bool {
    crate::db::projects::normalize(a).to_lowercase()
        == crate::db::projects::normalize(b).to_lowercase()
}

pub fn update(conn: &Connection, id: &str, patch: &TaskPatch) -> Result<Task, AppError> {
    let Some(current) = get(conn, id)? else {
        return Err(AppError::NotFound(format!("task {id} not found")));
    };
    if patch.is_empty() {
        return get(conn, id)?
            .ok_or_else(|| AppError::NotFound(format!("task {id} not found")));
    }
    // `flatten()` so only a real value is checked — clearing an override back
    // to the global (`Some(None)`) has nothing to validate.
    validate_run_budget(
        patch.bg_timeout_minutes.flatten(),
        patch.bg_run_token_cap.flatten(),
    )?;

    let mut sets: Vec<&str> = Vec::new();
    let mut binds: Vec<Box<dyn rusqlite::ToSql>> = Vec::new();

    // Nullable text columns share one shape: Some(None) → NULL, Some(Some) → value.
    let push_opt = |sql: &'static str,
                        value: &Option<Option<String>>,
                        sets: &mut Vec<&str>,
                        binds: &mut Vec<Box<dyn rusqlite::ToSql>>| {
        if let Some(v) = value {
            sets.push(sql);
            let cleaned = v
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string);
            binds.push(Box::new(cleaned));
        }
    };

    // Separate from the text version: its empty-to-NULL cleaning is wrong here, since `0` disables
    // `bg_run_token_cap`.
    let push_opt_i64 = |sql: &'static str,
                        value: &Option<Option<i64>>,
                        sets: &mut Vec<&str>,
                        binds: &mut Vec<Box<dyn rusqlite::ToSql>>| {
        if let Some(v) = value {
            sets.push(sql);
            binds.push(Box::new(*v));
        }
    };

    if let Some(title) = patch.title.as_deref().map(str::trim) {
        if title.is_empty() {
            return Err(AppError::Validation("title must not be empty".into()));
        }
        sets.push("title = ?");
        binds.push(Box::new(title.to_string()));
    }
    push_opt("body = ?", &patch.body, &mut sets, &mut binds);
    // `blocked_reason` is a HOLD (v27) set and cleared independently of `status`, except `done`
    // releases it (recurrence mustn't inherit it) and `queued` releases it (re-queueing un-parks).
    let mut closing = false;
    if let Some(raw) = patch.status.as_deref() {
        let status = normalize_status(raw).ok_or_else(|| invalid_status(raw))?;
        closing = CLOSED_STATUSES.contains(&status);
        sets.push("status = ?");
        binds.push(Box::new(status.to_string()));
        // Keep completed_at consistent with the lifecycle in one place.
        if CLOSED_STATUSES.contains(&status) {
            sets.push("completed_at = COALESCE(completed_at, datetime('now'))");
        } else {
            sets.push("completed_at = NULL");
        }
        if CLOSED_STATUSES.contains(&status) || status == "queued" {
            sets.push("blocked_reason = NULL");
        }
    }
    if let Some(reason) = &patch.blocked_reason {
        // Explicit in this patch wins over the release above — a caller that
        // queues AND writes a reason in one patch has said something odd, and
        // the reason is the part it typed.
        match reason.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
            Some(r) => {
                sets.push("blocked_reason = ?");
                binds.push(Box::new(r.to_string()));
            }
            None => sets.push("blocked_reason = NULL"),
        }
    }
    if let Some(priority) = patch.priority {
        sets.push("priority = ?");
        binds.push(Box::new(priority.clamp(PRIORITY_HIGHEST, PRIORITY_LOWEST)));
    }
    push_opt("project = ?", &patch.project, &mut sets, &mut binds);
    // Setting a project inherits its primary repo like `create` (invariant 17), skipped when the
    // patch carries `repo_path`.
    if patch.repo_path.is_none() {
        if let Some(Some(raw)) = &patch.project {
            let new_project = raw.trim();
            let old_project = current.project.as_deref().unwrap_or("").trim();
            let current_repo = current.repo_path.as_deref().unwrap_or("").trim();
            let moved = !eq_name(old_project, new_project);
            let inherit = if current_repo.is_empty() {
                // Nothing to lose. Fills whether or not the project changed, so
                // re-committing the project on a repo-less task resolves it.
                !new_project.is_empty()
            } else if moved && !new_project.is_empty() && !old_project.is_empty() {
                // The workspace is only REPLACED when it belongs to the project being left,
                // because a stale repo is a live dispatch footgun. A repo owned by neither project
                // (deliberate cross-project work) survives, and so does the iOS half of a project
                // you are NOT leaving, which is why this is gated on `moved`.
                crate::db::projects::for_repo_path(conn, current_repo)?
                    .is_some_and(|owner| eq_name(&owner, old_project))
            } else {
                false
            };
            if inherit {
                if let Some(primary) = crate::db::projects::primary_repo(conn, new_project)? {
                    sets.push("repo_path = ?");
                    binds.push(Box::new(primary));
                }
            }
        }
    }
    push_opt("due_at = ?", &patch.due_at, &mut sets, &mut binds);
    push_opt("defer_until = ?", &patch.defer_until, &mut sets, &mut binds);
    push_opt("recurrence = ?", &patch.recurrence, &mut sets, &mut binds);
    push_opt("repo_path = ?", &patch.repo_path, &mut sets, &mut binds);
    push_opt("prompt = ?", &patch.prompt, &mut sets, &mut binds);
    push_opt("model = ?", &patch.model, &mut sets, &mut binds);
    push_opt("section_id = ?", &patch.section_id, &mut sets, &mut binds);
    push_opt_i64(
        "bg_timeout_minutes = ?",
        &patch.bg_timeout_minutes,
        &mut sets,
        &mut binds,
    );
    push_opt_i64(
        "bg_run_token_cap = ?",
        &patch.bg_run_token_cap,
        &mut sets,
        &mut binds,
    );
    // Tripwire columns resolve TOGETHER (patch ∪ current), so the floor is checked against the
    // kind the task will actually have. A new or changed spec re-arms and resets the runtime row;
    // clearing the spec clears every sibling; `tripwire_state` is writable only as `armed`, from
    // `tripped`/`error` (invariant 26).
    // The runtime row is touched AFTER the task UPDATE, because a whole-row post-image of `tasks`
    // must never carry attempt bookkeeping.
    let mut runtime_reset = false;
    let mut runtime_ensure = false;
    let mut request_check = false;
    // Whether the block below already wrote `tripwire_state`, so the monitor
    // rule after it never adds a second `tripwire_state = …` to the SET list.
    let mut state_written = false;
    if patch.touches_tripwire() {
        let spec_raw: Option<String> = match &patch.tripwire {
            Some(v) => v.as_deref().map(str::trim).filter(|s| !s.is_empty()).map(str::to_string),
            None => current.tripwire.clone(),
        };
        let clearing = patch.tripwire.is_some() && spec_raw.is_none();
        let every = match &patch.tripwire_every_minutes {
            Some(v) => *v,
            None => current.tripwire_every_minutes,
        };
        let on_trip_raw: Option<String> = match &patch.tripwire_on_trip {
            Some(v) => v.as_deref().map(str::trim).filter(|s| !s.is_empty()).map(str::to_string),
            None => current.tripwire_on_trip.clone(),
        };
        // An explicit clear takes everything with it, including a cadence the row still carries,
        // which the resolver would otherwise refuse as "a cadence with no spec".
        let resolved = if clearing {
            None
        } else {
            resolve_tripwire(spec_raw.as_deref(), every, on_trip_raw.as_deref())?
        };
        match resolved {
            None => {
                // `resolve_tripwire` already refused a cadence or policy with no spec, so no spec
                // here means an explicit clear or a state/request write on a task with nothing to
                // arm.
                if !clearing {
                    return Err(AppError::Validation(
                        "this task has no tripwire — set `tripwire` (e.g. script:<name>) \
                         before re-arming it or requesting a check"
                            .into(),
                    ));
                }
                sets.push("tripwire = NULL");
                sets.push("tripwire_every_minutes = NULL");
                sets.push("tripwire_on_trip = NULL");
                sets.push("tripwire_state = NULL");
                sets.push("tripwire_tripped_at = NULL");
                // Reset, never deleted: the row goes only by cascade, so no
                // verb here has to join `api::DELETES_ROWS`.
                runtime_reset = current.tripwire.is_some();
            }
            Some(cols) => {
                let changed = current.tripwire.as_deref() != Some(cols.spec.as_str());
                sets.push("tripwire = ?");
                binds.push(Box::new(cols.spec));
                sets.push("tripwire_every_minutes = ?");
                binds.push(Box::new(cols.every));
                sets.push("tripwire_on_trip = ?");
                binds.push(Box::new(cols.on_trip));

                let mut state = current
                    .tripwire_state
                    .as_deref()
                    .map(TripwireState::from_db);
                if changed {
                    // A different condition is a new tripwire: armed, fresh
                    // runtime, whatever the old one had recorded.
                    state = Some(TripwireState::Armed);
                    sets.push("tripwire_state = 'armed'");
                    sets.push("tripwire_tripped_at = NULL");
                    runtime_reset = true;
                    state_written = true;
                } else if let Some(requested) = patch.tripwire_state.as_deref() {
                    let requested = TripwireState::parse(requested).map_err(AppError::Validation)?;
                    if requested != TripwireState::Armed {
                        return Err(AppError::Validation(
                            "only 'armed' may be written to tripwire_state — 'tripped' and \
                             'error' are recorded by the runner"
                                .into(),
                        ));
                    }
                    if state == Some(TripwireState::Armed) {
                        return Err(AppError::Validation(
                            "the tripwire is already armed; re-arm applies to a tripped or \
                             errored one"
                                .into(),
                        ));
                    }
                    state = Some(TripwireState::Armed);
                    sets.push("tripwire_state = 'armed'");
                    sets.push("tripwire_tripped_at = NULL");
                    runtime_reset = true;
                    state_written = true;
                }
                if state.is_none() {
                    // A spec with no state is a row this build has never touched (written by hand,
                    // or by a client that knew the column and not the rule). Arm it.
                    state = Some(TripwireState::Armed);
                    sets.push("tripwire_state = 'armed'");
                    runtime_ensure = true;
                    state_written = true;
                }
                if patch.tripwire_check_requested == Some(true) {
                    if state != Some(TripwireState::Armed) {
                        return Err(AppError::Validation(format!(
                            "the tripwire is {}, not armed — re-arm it first (tripwire_state: 'armed')",
                            state.map(|s| s.as_str()).unwrap_or("unset")
                        )));
                    }
                    // The date gate comes first (invariant 26): the runner would refuse a check on
                    // a deferred task, and an accepted request that nothing honours is worse. The
                    // date is patch ∪ current.
                    let defer = match &patch.defer_until {
                        Some(v) => v.as_deref().map(str::trim).filter(|s| !s.is_empty()).map(str::to_string),
                        None => current.defer_until.clone(),
                    };
                    if let Some(d) = defer.as_deref() {
                        let in_future: bool = conn.query_row(
                            "SELECT datetime(?1) > datetime('now')",
                            params![d],
                            |r| r.get(0),
                        )?;
                        if in_future {
                            return Err(AppError::Validation(format!(
                                "this task is deferred until {d}; a tripwire is not evaluated \
                                 until its date passes, so a check now would do nothing"
                            )));
                        }
                    }
                    request_check = true;
                    runtime_ensure = true;
                }
            }
        }
    }
    // Closing a tripped or errored monitor re-arms it and resets the runtime row, so the runner
    // checks again on its next tick. Everything is patch ∪ current.
    // This is the fast path, not the guarantee: a done row can arrive by sync from a build without
    // the rule, and `db::tripwires::rearm_handled_monitors` covers that.
    let eff_spec_present = match &patch.tripwire {
        Some(v) => v.as_deref().is_some_and(|v| !v.trim().is_empty()),
        None => current.tripwire.is_some(),
    };
    let eff_on_trip: Option<String> = if !eff_spec_present {
        None
    } else {
        match &patch.tripwire_on_trip {
            Some(v) => v.as_deref().map(str::trim).filter(|s| !s.is_empty()).map(str::to_string),
            None => current.tripwire_on_trip.clone(),
        }
    };
    let eff_recurrence: Option<String> = match &patch.recurrence {
        Some(v) => v.clone(),
        None => current.recurrence.clone(),
    };
    refuse_recurring_monitor(eff_on_trip.as_deref(), eff_recurrence.as_deref())?;
    // Only when this patch touches what the rule reads, so an unrelated edit
    // never fails on a row an older build left inconsistent.
    if patch.tripwire.is_some()
        || patch.tripwire_on_trip.is_some()
        || patch.repo_path.is_some()
        || patch.bg_allowed.is_some()
    {
        let eff_repo: Option<String> = match &patch.repo_path {
            Some(v) => v.clone(),
            None => current.repo_path.clone(),
        };
        refuse_unrunnable_watch(
            eff_on_trip.as_deref(),
            eff_repo.as_deref(),
            patch.bg_allowed.unwrap_or(current.bg_allowed),
        )?;
    }
    let monitor = OnTrip::from_db(eff_on_trip.as_deref()).is_standing();
    if closing && monitor && !state_written {
        let fired = current
            .tripwire_state
            .as_deref()
            .map(TripwireState::from_db)
            .is_some_and(|s| s != TripwireState::Armed);
        if fired {
            sets.push("tripwire_state = 'armed'");
            sets.push("tripwire_tripped_at = NULL");
            runtime_reset = true;
        }
    }
    if let Some(sort_order) = patch.sort_order {
        sets.push("sort_order = ?");
        binds.push(Box::new(sort_order));
    }
    // `bg_allowed` is whichever of `bg_allowed` / `bg_codex_allowed` belongs to the task's
    // executor (see `crate::executor`), so executor and flag are written TOGETHER. Otherwise a
    // switch to Codex reads as disabled while a pre-v8 runner still sees work, and enabling a
    // Codex task writes the Claude column and mis-dispatches it.
    if patch.bg_allowed.is_some() || patch.bg_executor.is_some() {
        let executor = patch.bg_executor.unwrap_or(current.bg_executor);
        let enabled = patch.bg_allowed.unwrap_or(current.bg_allowed);
        sets.push("bg_executor = ?");
        binds.push(Box::new(executor));
        sets.push("bg_allowed = ?");
        binds.push(Box::new(i64::from(
            enabled && executor == BackgroundExecutor::Claude,
        )));
        sets.push("bg_codex_allowed = ?");
        binds.push(Box::new(i64::from(
            enabled && executor == BackgroundExecutor::Codex,
        )));

        // A model name belongs to one vendor, so switching executor clears it; otherwise the run
        // fails at spawn. An explicit `model` in the same patch wins.
        if executor != current.bg_executor && patch.model.is_none() {
            sets.push("model = NULL");
        }
    }
    // Deliberately OUTSIDE the joint executor/flag/model block above: arming a review preselects
    // the OTHER agent, so folding intent in would disarm the review at the moment it is set up.
    if let Some(v) = patch.bg_intent {
        // `check` and `interpret` live on `task_runs.intent` only. A task armed as either would be
        // a queued run the drain has no framing for (see `crate::intent`).
        if v.is_tripwire_run() {
            return Err(AppError::Validation(format!(
                "bg_intent '{v}' is machine-only — the runner records it on a tripwire run's \
                 row; arm a tripwire instead (`agent:<condition>`, or tripwire_on_trip \
                 'interpret')"
            )));
        }
        sets.push("bg_intent = ?");
        binds.push(Box::new(v));
    }
    if let Some(v) = patch.bg_writes_allowed {
        sets.push("bg_writes_allowed = ?");
        binds.push(Box::new(i64::from(v)));
    }
    if let Some(v) = patch.bg_shell_allowed {
        sets.push("bg_shell_allowed = ?");
        binds.push(Box::new(i64::from(v)));
    }
    if let Some(v) = patch.bg_remote_allowed {
        sets.push("bg_remote_allowed = ?");
        binds.push(Box::new(i64::from(v)));
    }
    if let Some(v) = &patch.run_on {
        sets.push("run_on = ?");
        binds.push(Box::new(
            v.as_deref().map(str::trim).filter(|s| !s.is_empty()).map(str::to_string),
        ));
    }
    if let Some(v) = &patch.archive_at {
        sets.push("archive_at = ?");
        binds.push(Box::new(
            v.as_deref().map(str::trim).filter(|s| !s.is_empty()).map(str::to_string),
        ));
    }
    if let Some(v) = &patch.bg_mcp_servers {
        sets.push("bg_mcp_servers = ?");
        // An empty string stores NULL, so "no servers" has ONE representation
        // rather than two that every reader would have to handle.
        binds.push(Box::new(
            Some(v.trim().to_string()).filter(|s| !s.is_empty()),
        ));
    }

    // A due-date change re-arms the reminder.
    if patch.due_at.is_some() {
        sets.push("reminded_at = NULL");
    }
    sets.push("updated_at = datetime('now')");

    let sql = format!("UPDATE tasks SET {} WHERE id = ?", sets.join(", "));
    binds.push(Box::new(id.to_string()));
    conn.execute(&sql, params_from_iter(binds.iter().map(|b| b.as_ref())))?;

    // The volatile half, on its own row. Reset implies ensure.
    if runtime_reset {
        crate::db::tripwires::reset_runtime(conn, id)?;
    } else if runtime_ensure {
        crate::db::tripwires::ensure_runtime(conn, id)?;
    }
    if request_check {
        crate::db::tripwires::request_check(conn, id)?;
    }

    get(conn, id)?.ok_or_else(|| AppError::NotFound(format!("task {id} not found")))
}

/// Mark a task done. Returns the completed task; recurrence materialization is
/// layered on top of this by [`crate::db::recurrence`] in the app/MCP paths.
pub fn complete(conn: &Connection, id: &str) -> Result<Task, AppError> {
    update(
        conn,
        id,
        &TaskPatch {
            status: Some("done".into()),
            ..Default::default()
        },
    )
}

///  *Permanent, irreversible destruction**, cascading to subtasks, runs, tags, dependency edges,
/// *comments and the FTS row.
/// Reachable from exactly two places by design: [`purge_expired`] and "Delete Permanently" inside
/// the Trash. Everything else goes through [`trash`]; reconsider before adding a third caller.
pub fn delete(conn: &Connection, id: &str) -> Result<(), AppError> {
    let n = conn.execute("DELETE FROM tasks WHERE id = ?1", params![id])?;
    if n == 0 {
        return Err(AppError::NotFound(format!("task {id} not found")));
    }
    // The `task_tags` cascade above can have just taken a tag's last task with
    // it. Tags are emergent, so an unreferenced one is collected rather than
    // left in the sidebar — see `db::tags::gc`.
    crate::db::tags::gc(conn)?;
    Ok(())
}

// Trash and archive differ only in which column they stamp and whether a purge clock is attached,
// so they share one pair of subtree helpers.

/// One millisecond-precision instant from SQLite, so the format matches what `datetime()` and the
/// purge comparison expect.
/// A **timestamp only**, never the batch key: two `trash()` calls in the same millisecond would
/// merge. Identity comes from [`new_batch`].
fn now_ms(conn: &Connection) -> Result<String, AppError> {
    Ok(conn.query_row("SELECT strftime('%Y-%m-%d %H:%M:%f','now')", [], |r| r.get(0))?)
}

/// A fresh batch id. Unique without coordinating with anything — which is the
/// whole point, since the three binaries sharing this DB each trash on their
/// own connection and a clock reading can't tell them apart.
fn new_batch() -> String {
    uuid::Uuid::new_v4().to_string()
}

/// `UNION` (not `UNION ALL`) dedupes the walk, so a hand-edited `parent_id` cycle terminates
/// instead of hanging.
/// The `IS NULL` guard keeps a separately-trashed descendant in its own batch.
fn stamp_subtree(
    conn: &Connection,
    id: &str,
    hidden: Hidden,
    stamp: &str,
    batch: &str,
) -> Result<usize, AppError> {
    let (stamp_col, batch_col) = (hidden.stamp_col(), hidden.batch_col());
    let sql = format!(
        "WITH RECURSIVE subtree(id) AS (
             SELECT id FROM tasks WHERE id = ?1
             UNION
             SELECT t.id FROM tasks t JOIN subtree s ON t.parent_id = s.id
         )
         UPDATE tasks SET {stamp_col} = ?2, {batch_col} = ?3, updated_at = datetime('now')
          WHERE id IN (SELECT id FROM subtree) AND {stamp_col} IS NULL"
    );
    Ok(conn.execute(&sql, params![id, stamp, batch])?)
}

/// Clears both columns on the whole batch `id` belongs to, starting from the **top**: restoring
/// only a child would put it under a parent still in the Trash, visible nowhere.
fn unstamp_batch(conn: &Connection, id: &str, hidden: Hidden) -> Result<usize, AppError> {
    let (stamp_col, batch_col) = (hidden.stamp_col(), hidden.batch_col());
    let (own, t, p) = (
        hidden.batch_key(""),
        hidden.batch_key("t."),
        hidden.batch_key("p."),
    );
    let batch: Option<String> = conn
        .query_row(
            &format!("SELECT {own} FROM tasks WHERE id = ?1"),
            params![id],
            |r| r.get(0),
        )
        .optional()?
        .flatten();
    let Some(batch) = batch else {
        return Ok(0); // not trashed/archived — restoring is a no-op, not an error
    };

    let sql = format!(
        "WITH RECURSIVE
         -- up to the batch root…
         ancestors(id, parent_id) AS (
             SELECT id, parent_id FROM tasks WHERE id = ?1
             UNION
             SELECT t.id, t.parent_id FROM tasks t
               JOIN ancestors a ON t.id = a.parent_id
              WHERE {t} = ?2
         ),
         root(id) AS (
             SELECT id FROM ancestors
              WHERE parent_id IS NULL
                 OR NOT EXISTS (SELECT 1 FROM tasks p
                                 WHERE p.id = ancestors.parent_id AND {p} = ?2)
         ),
         -- …then back down over everything in the same batch.
         subtree(id) AS (
             SELECT id FROM root
             UNION
             SELECT t.id FROM tasks t JOIN subtree s ON t.parent_id = s.id
              WHERE {t} = ?2
         )
         UPDATE tasks SET {stamp_col} = NULL, {batch_col} = NULL, updated_at = datetime('now')
          WHERE id IN (SELECT id FROM subtree) AND {own} = ?2"
    );
    Ok(conn.execute(&sql, params![id, batch])?)
}

/// Moves a task and its subtree to the Trash, recoverable for [`RETENTION_DAYS`]. `status`, tags,
/// comments, runs and dependency edges are untouched so restore is exact.
/// The returned timestamp is only information; the batch's identity is the id generated here.
pub fn trash(conn: &Connection, id: &str) -> Result<String, AppError> {
    if get(conn, id)?.is_none() {
        return Err(AppError::NotFound(format!("task {id} not found")));
    }
    let stamp = now_ms(conn)?;
    stamp_subtree(conn, id, Hidden::Trashed, &stamp, &new_batch())?;
    Ok(stamp)
}

/// Pull a task back out of the Trash, along with everything trashed with it.
pub fn restore(conn: &Connection, id: &str) -> Result<Task, AppError> {
    unstamp_batch(conn, id, Hidden::Trashed)?;
    get(conn, id)?.ok_or_else(|| AppError::NotFound(format!("task {id} not found")))
}

/// Set a task and its subtree aside. Unlike the Trash there is no clock on it —
/// archived work is kept deliberately and stays searchable.
pub fn archive(conn: &Connection, id: &str) -> Result<String, AppError> {
    if get(conn, id)?.is_none() {
        return Err(AppError::NotFound(format!("task {id} not found")));
    }
    let stamp = now_ms(conn)?;
    stamp_subtree(conn, id, Hidden::Archived, &stamp, &new_batch())?;
    Ok(stamp)
}

/// What one [`auto_archive_due`] pass did.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct AutoArchive {
    /// Tasks archived because their retire date passed.
    pub archived: Vec<String>,
    /// Tasks whose date passed but which need Chris right now, so they stay.
    pub held: Vec<String>,
}

/// Comment prefix on a held task. Also the dedupe key: a task is told once per
/// retire date, not on every 20-second tick.
const HELD_PREFIX: &str = "Not auto-archived yet";

/// Archives every task whose `archive_at` has passed. A task needing attention (tripwire fired,
/// `in_review`, open decision, run in flight) is held with one comment and archived on a later
/// pass.
/// Only the host the task belongs to ([`HostCapability::is_mine`] on `run_on`) acts, because two
/// replicas making a clock-driven write conflict.
/// [`HostCapability::is_mine`]: crate::routing::HostCapability::is_mine
pub fn auto_archive_due(
    conn: &Connection,
    cap: &crate::routing::HostCapability,
) -> Result<AutoArchive, AppError> {
    let decision = is_decision_sql();
    // `datetime()` on both sides (module rule): `archive_at` is ISO with a `T`
    // and a `Z`, which compares byte-wise wrong against SQLite's own form.
    let sql = format!(
        "SELECT id, run_on, archive_at,
                CASE
                  WHEN tripwire_state = 'tripped' THEN 'its tripwire has fired'
                  WHEN status = 'in_review' THEN 'it is waiting for review'
                  WHEN status <> 'done' AND {decision} THEN 'it is an open decision'
                  WHEN EXISTS(SELECT 1 FROM task_runs r
                               WHERE r.task_id = tasks.id
                                 AND r.status IN ('running', 'requested'))
                    THEN 'a run is in progress'
                END
           FROM tasks
          WHERE {LIVE}
            AND archive_at IS NOT NULL
            AND datetime(archive_at) <= datetime('now')
          ORDER BY datetime(archive_at) ASC"
    );
    let rows: Vec<(String, Option<String>, String, Option<String>)> = {
        let mut stmt = conn.prepare(&sql)?;
        let mapped = stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))?;
        mapped.collect::<rusqlite::Result<_>>()?
    };
    let mut out = AutoArchive::default();
    for (id, run_on, archive_at, hold) in rows {
        if !cap.is_mine(run_on.as_deref()) {
            continue;
        }
        // A parent archived earlier in this pass took its subtree with it.
        let still_live: bool = conn.query_row(
            &format!("SELECT EXISTS(SELECT 1 FROM tasks WHERE id = ?1 AND {LIVE})"),
            params![id],
            |r| r.get(0),
        )?;
        if !still_live {
            continue;
        }
        match hold {
            Some(reason) => {
                let told: bool = conn.query_row(
                    "SELECT EXISTS(SELECT 1 FROM task_comments
                                    WHERE task_id = ?1 AND author = ?2
                                      AND body LIKE ?3 || '%'
                                      AND datetime(created_at) >= datetime(?4))",
                    params![id, crate::db::comments::AUTHOR_RUNNER, HELD_PREFIX, archive_at],
                    |r| r.get(0),
                )?;
                if !told {
                    crate::db::comments::add(
                        conn,
                        &id,
                        crate::db::comments::AUTHOR_RUNNER,
                        &format!(
                            "{HELD_PREFIX}: its retire date ({archive_at}) has passed, but \
                             {reason}. It stays on the board and is archived once that clears. \
                             Clear `archive_at` to keep it."
                        ),
                    )?;
                }
                out.held.push(id);
            }
            None => {
                crate::db::comments::add(
                    conn,
                    &id,
                    crate::db::comments::AUTHOR_RUNNER,
                    &format!(
                        "Auto-archived: its retire date ({archive_at}) passed. \
                         `unarchive_task` brings it back."
                    ),
                )?;
                archive(conn, &id)?;
                out.archived.push(id);
            }
        }
    }
    if !out.archived.is_empty() {
        log::info!("auto-archived {} task(s) past their retire date", out.archived.len());
    }
    Ok(out)
}

pub fn unarchive(conn: &Connection, id: &str) -> Result<Task, AppError> {
    unstamp_batch(conn, id, Hidden::Archived)?;
    get(conn, id)?.ok_or_else(|| AppError::NotFound(format!("task {id} not found")))
}

/// Destroys trashed tasks past retention and returns the count. **The only automatic caller of
/// [`delete`].**
/// Both operands must be wrapped in `datetime()`: a byte-wise comparison would destroy data early.
pub fn purge_expired(conn: &Connection) -> Result<usize, AppError> {
    //  *Canonical role only, once sync is on.** A purge is a clock-driven hard delete the sweep
    // *cannot see, so on a local host it would never push and the next snapshot would undo it.
    // Refuses rather than silently skipping, so a wrong-node caller learns immediately.
    if crate::sync::state::enabled(conn) && !crate::sync::state::is_canonical(conn) {
        return Err(AppError::Validation(
            "purging expired trash is the canonical node's job — a hard delete here \
             would be undone by the next pull, and the trash would refill itself"
                .into(),
        ));
    }
    let n = conn.execute(
        &format!(
            "DELETE FROM tasks
              WHERE deleted_at IS NOT NULL
                AND datetime(deleted_at) <= datetime('now', '-{RETENTION_DAYS} days')"
        ),
        [],
    )?;
    if n > 0 {
        log::info!("purged {n} task(s) past the {RETENTION_DAYS}-day trash window");
        crate::db::tags::gc(conn)?;
    }
    Ok(n)
}

/// Whole-numbered days left before [`purge_expired`] takes this task, for the
/// countdown the Trash renders. `None` when the task isn't trashed.
pub fn days_until_purge(conn: &Connection, id: &str) -> Result<Option<i64>, AppError> {
    let days: Option<f64> = conn
        .query_row(
            &format!(
                "SELECT julianday(deleted_at, '+{RETENTION_DAYS} days') - julianday('now')
                   FROM tasks WHERE id = ?1 AND deleted_at IS NOT NULL"
            ),
            params![id],
            |r| r.get(0),
        )
        .optional()?
        .flatten();
    Ok(days.map(|d| d.ceil().max(0.0) as i64))
}

// due / reminder scans (gotcha #23 territory)

/// Both operands are wrapped in `datetime()`: a raw comparison defers every same-day reminder to
/// UTC midnight (cxmail gotcha #23).
pub fn list_due_for_reminder(conn: &Connection) -> Result<Vec<Task>, AppError> {
    let closed = closed_list();
    let sql = format!(
        "SELECT {COLUMNS} FROM tasks
         WHERE {LIVE}
           AND due_at IS NOT NULL
           AND reminded_at IS NULL
           AND status NOT IN ({closed})
           AND datetime(due_at) <= datetime('now')
         ORDER BY datetime(due_at) ASC"
    );
    let mut stmt = conn.prepare(&sql)?;
    let rows = stmt
        .query_map([], row_to_task)?
        .collect::<Result<Vec<_>, _>>()?;
    Ok(rows)
}

pub fn mark_reminded(conn: &Connection, id: &str) -> Result<(), AppError> {
    conn.execute(
        "UPDATE tasks SET reminded_at = datetime('now') WHERE id = ?1",
        params![id],
    )?;
    Ok(())
}

/// Tasks whose `defer_until` has passed — they graduate back into Today.
/// Same `datetime()`-both-sides rule.
pub fn list_undeferred(conn: &Connection) -> Result<Vec<Task>, AppError> {
    let closed = closed_list();
    let sql = format!(
        "SELECT {COLUMNS} FROM tasks
         WHERE {LIVE}
           AND defer_until IS NOT NULL
           AND status NOT IN ({closed})
           AND datetime(defer_until) <= datetime('now')"
    );
    let mut stmt = conn.prepare(&sql)?;
    let rows = stmt
        .query_map([], row_to_task)?
        .collect::<Result<Vec<_>, _>>()?;
    Ok(rows)
}

// background queue

/// The local Mac's capability, for tests about the QUEUE rather than routing: they assert unchanged
/// single-host behaviour.
#[cfg(test)]
pub(crate) fn here() -> crate::routing::HostCapability {
    crate::routing::HostCapability::local_default("test-host".into(), "test".into())
}


/// The runner's drain query. The capability clause is generated by [`crate::routing::queue_sql`],
/// so a host can never claim beyond what it declares.
/// This and [`claim_for_background`] must use the same clause and `cap`, or a task listed but
/// unclaimable spins the queue forever.
pub fn list_queued_for_background(
    conn: &Connection,
    cap: &crate::routing::HostCapability,
    limit: u32,
) -> Result<Vec<Task>, AppError> {
    // Same reasoning as next_task: dispatching a blocked task burns a run to
    // discover it can't proceed.
    let blocked = crate::db::deps::blocked_task_ids(conn)?;
    let blocked_clause = if blocked.is_empty() {
        String::new()
    } else {
        let quoted: Vec<String> = blocked
            .iter()
            .map(|id| format!("'{}'", id.replace('\'', "''")))
            .collect();
        format!(" AND id NOT IN ({})", quoted.join(", "))
    };
    let capable = crate::routing::queue_sql(cap);
    let sql = format!(
        "SELECT {COLUMNS} FROM tasks
         WHERE {LIVE}
           AND status = 'queued'
           AND {TRIPWIRE_NOT_ARMED}
           AND blocked_reason IS NULL
           AND {capable}
           AND {}
           AND {}
           {blocked_clause}
         ORDER BY priority ASC, datetime(created_at) ASC
         LIMIT ?1",
        crate::db::relations::NOT_SUPERSEDED,
        not_decision_sql()
    );
    let mut stmt = conn.prepare(&sql)?;
    let rows = stmt
        .query_map(params![limit], row_to_task)?
        .collect::<Result<Vec<_>, _>>()?;
    Ok(rows)
}

/// Atomically claims a queued task; false if another tick, on any host, already moved it.
/// Prefer [`crate::db::runs::claim_and_start`], which claims in the same transaction as the run
/// row. This bare claim is public for the dry-run path.
pub fn claim_for_background(
    conn: &Connection,
    cap: &crate::routing::HostCapability,
    id: &str,
) -> Result<bool, AppError> {
    // `LIVE` and the capability clause are repeated because this is the last gate before an
    // unattended agent starts: a task can be trashed or have its remote opt-in revoked after being
    // listed.
    let capable = crate::routing::queue_sql(cap);
    let sql = format!(
        "UPDATE tasks SET status = 'in_progress', updated_at = datetime('now')
         WHERE id = ?1 AND status = 'queued' AND {capable} AND {LIVE}
           AND {TRIPWIRE_NOT_ARMED} AND blocked_reason IS NULL AND {} AND {}",
        crate::db::relations::NOT_SUPERSEDED,
        not_decision_sql()
    );
    let n = conn.execute(&sql, params![id])?;
    Ok(n == 1)
}

#[cfg(test)]
mod remote_skew_tests {
    //! What a pre-v23 runner can and cannot see. The two tests are a PAIR: one shows the guard
    //! works, the other that it isn't blocking everything.

    use super::*;
    use crate::db::schema::test_conn;
    use crate::routing::{HostCapability, WorkspaceKind};

    /// The exact drain predicate a pre-v23 binary compiles, as a literal: generating it from
    /// today's code would test this build against itself.
    fn legacy_drain(conn: &Connection) -> Vec<String> {
        let sql = "SELECT id FROM tasks
                    WHERE deleted_at IS NULL AND archived_at IS NULL
                      AND status = 'queued'
                      AND ((bg_executor = 'claude' AND bg_allowed = 1)
                        OR (bg_executor = 'codex' AND bg_codex_allowed = 1))
                      AND repo_path IS NOT NULL AND TRIM(repo_path) <> ''";
        let mut stmt = conn.prepare(sql).unwrap();
        let rows = stmt.query_map([], |r| r.get::<_, String>(0)).unwrap();
        rows.map(|r| r.unwrap()).collect()
    }

    fn nas() -> HostCapability {
        let mut c = HostCapability::local_default("nas".into(), "the NAS".into());
        c.workspaces = vec![WorkspaceKind::Mirror];
        c.max_tier = crate::runner::ToolTier::ReadOnly;
        c.can_checkpoint = false;
        c
    }

    fn task(conn: &Connection, local: bool, remote: bool) -> Task {
        let t = create(
            conn,
            &NewTask {
                title: "work".into(),
                status: Some("queued".into()),
                bg_allowed: Some(local),
                bg_remote_allowed: Some(remote),
                repo_path: Some("/repo".into()),
                ..Default::default()
            },
        )
        .unwrap();
        t
    }

    /// A NAS-only task is INVISIBLE to a leftover runner on the Mac, which would run it against the
    /// live tree under the user's own `~/.claude/settings.json`, the reach the remote tier ceiling
    /// withholds.
    #[test]
    fn a_legacy_runner_query_cannot_claim_a_remote_only_task() {
        let conn = test_conn();
        let t = task(&conn, false, true);

        assert!(
            !legacy_drain(&conn).contains(&t.id),
            "a pre-v23 runner could see a task that was never meant to run locally"
        );
        // Nor can a CURRENT local runner, which reads the same column.
        assert!(list_queued_for_background(&conn, &here(), 10)
            .unwrap()
            .is_empty());
        // The NAS, reading its own column, can.
        let seen = list_queued_for_background(&conn, &nas(), 10).unwrap();
        assert_eq!(seen.len(), 1);
        assert_eq!(seen[0].id, t.id);
    }

    /// A task eligible BOTH ways is claimable by the old runner too, so the guard is not "deny
    /// everything". It runs against the live tree, as a current local runner would (Live beats
    /// Mirror).
    #[test]
    fn a_legacy_runner_still_claims_a_dual_eligible_task() {
        let conn = test_conn();
        let t = task(&conn, true, true);

        assert!(
            legacy_drain(&conn).contains(&t.id),
            "the guard is blocking work it was never meant to block"
        );
        assert_eq!(
            list_queued_for_background(&conn, &here(), 10).unwrap().len(),
            1
        );
        assert_eq!(
            list_queued_for_background(&conn, &nas(), 10).unwrap().len(),
            1
        );
    }

    /// The generated half of failing closed, end to end against real rows: a
    /// read-only host's own SQL cannot surface a task that asks to write, even
    /// when that task is marked remote-eligible.
    #[test]
    fn a_read_only_host_cannot_drain_a_write_task_however_it_is_marked() {
        let conn = test_conn();
        create(
            &conn,
            &NewTask {
                title: "writes".into(),
                status: Some("queued".into()),
                bg_allowed: Some(true),
                bg_remote_allowed: Some(true),
                bg_writes_allowed: Some(true),
                repo_path: Some("/repo".into()),
                ..Default::default()
            },
        )
        .unwrap();

        assert!(
            list_queued_for_background(&conn, &nas(), 10).unwrap().is_empty(),
            "a read-only host drained a task that may write to the tree"
        );
        // The Mac, which declares Write, takes it.
        assert_eq!(
            list_queued_for_background(&conn, &here(), 10).unwrap().len(),
            1
        );
    }

    /// A routing patch must actually land in the column; with no way to set it, a second host could
    /// run and claim nothing.
    #[test]
    fn a_patch_can_mark_a_task_remote_eligible_and_take_it_back() {
        let conn = test_conn();
        let t = task(&conn, true, false);
        assert!(!t.bg_remote_allowed);

        update(
            &conn,
            &t.id,
            &TaskPatch {
                bg_remote_allowed: Some(true),
                ..Default::default()
            },
        )
        .unwrap();
        assert!(get(&conn, &t.id).unwrap().unwrap().bg_remote_allowed);
        assert!(list_queued_for_background(&conn, &nas(), 10).unwrap().len() == 1);

        update(
            &conn,
            &t.id,
            &TaskPatch {
                bg_remote_allowed: Some(false),
                ..Default::default()
            },
        )
        .unwrap();
        assert!(!get(&conn, &t.id).unwrap().unwrap().bg_remote_allowed);
        assert!(
            list_queued_for_background(&conn, &nas(), 10).unwrap().is_empty(),
            "revoking must take it back out of the remote host's reach"
        );
    }

    /// An empty grant stores NULL, so "no servers" has ONE representation
    /// rather than two that every reader would have to handle.
    #[test]
    fn an_mcp_grant_round_trips_and_clears_to_null() {
        let conn = test_conn();
        let t = task(&conn, true, false);
        assert!(t.bg_mcp_servers.is_none());

        update(&conn, &t.id, &TaskPatch { bg_mcp_servers: Some("vault".into()), ..Default::default() })
            .unwrap();
        assert_eq!(
            get(&conn, &t.id).unwrap().unwrap().bg_mcp_servers.as_deref(),
            Some("vault")
        );

        update(&conn, &t.id, &TaskPatch { bg_mcp_servers: Some("  ".into()), ..Default::default() })
            .unwrap();
        assert!(
            get(&conn, &t.id).unwrap().unwrap().bg_mcp_servers.is_none(),
            "an empty grant must store NULL, not an empty string"
        );
    }

    /// The claim uses the SAME clause as the drain. One listing a task the
    /// other cannot claim is a queue that spins forever with nothing on screen
    /// to explain it.
    #[test]
    fn the_claim_refuses_exactly_what_the_drain_refuses() {
        let conn = test_conn();
        let remote_only = task(&conn, false, true);
        assert!(
            !claim_for_background(&conn, &here(), &remote_only.id).unwrap(),
            "the local host claimed a task its own drain query cannot see"
        );
        assert!(claim_for_background(&conn, &nas(), &remote_only.id).unwrap());
    }
}

#[cfg(test)]
mod executor_tests {
    use super::*;
    use crate::db::schema::test_conn;

    fn enabled(t: &Task) -> bool {
        t.bg_allowed
    }

    /// The raw columns behind the computed flag. Read directly, because the
    /// whole point of the encoding is what a *different binary's* SQL sees.
    fn raw_gates(conn: &Connection, id: &str) -> (bool, bool) {
        conn.query_row(
            "SELECT bg_allowed, bg_codex_allowed FROM tasks WHERE id = ?1",
            params![id],
            |r| Ok((r.get::<_, i64>(0)? != 0, r.get::<_, i64>(1)? != 0)),
        )
        .unwrap()
    }

    fn new_task(conn: &Connection, executor: BackgroundExecutor, enabled: bool) -> Task {
        create(
            conn,
            &NewTask {
                title: format!("{executor} task"),
                repo_path: Some("/tmp".into()),
                bg_allowed: Some(enabled),
                bg_executor: Some(executor),
                ..Default::default()
            },
        )
        .unwrap()
    }

    /// Running out of lease must never block capture.
    ///
    /// The task is created with `short_id = NULL` — unaddressable as "T42" and
    /// otherwise completely normal — and `backfill_short_ids` numbers it the
    /// moment a lease arrives. Refusing the create instead would let a lapsed
    /// lease stop a laptop from taking notes, which is a far worse failure.
    #[test]
    fn a_task_is_still_created_when_the_lease_is_exhausted() {
        let conn = test_conn();
        crate::sync::leases::adopt(&conn, crate::sync::leases::Lease { lo: 1, hi: 1 }).unwrap();

        let numbered = create(&conn, &NewTask { title: "has one".into(), ..Default::default() }).unwrap();
        assert_eq!(numbered.short_id, Some(1));

        let unnumbered = create(&conn, &NewTask { title: "no number yet".into(), ..Default::default() }).unwrap();
        assert_eq!(unnumbered.short_id, None, "out of lease, but still created");
        assert_eq!(get(&conn, &unnumbered.id).unwrap().unwrap().title, "no number yet");

        // A renewed lease heals it, through the path that has existed since v6.
        crate::sync::leases::adopt(&conn, crate::sync::leases::Lease { lo: 50, hi: 99 }).unwrap();
        assert_eq!(backfill_short_ids(&conn).unwrap(), 1);
        assert_eq!(get(&conn, &unnumbered.id).unwrap().unwrap().short_id, Some(50));
    }

    /// And the backfill STOPS when the lease is gone, rather than asking once
    /// per unnumbered row on every `initialize`.
    #[test]
    fn the_backfill_stops_instead_of_spinning_when_out_of_lease() {
        let conn = test_conn();
        crate::sync::leases::adopt(&conn, crate::sync::leases::Lease { lo: 1, hi: 1 }).unwrap();
        for i in 0..5 {
            create(&conn, &NewTask { title: format!("t{i}"), ..Default::default() }).unwrap();
        }
        // One number existed; four tasks have none and no lease remains.
        assert_eq!(backfill_short_ids(&conn).unwrap(), 0);
        let unnumbered: i64 = conn
            .query_row("SELECT COUNT(*) FROM tasks WHERE short_id IS NULL", [], |r| r.get(0))
            .unwrap();
        assert_eq!(unnumbered, 4);
    }

    #[test]
    fn a_new_task_defaults_to_claude() {
        let conn = test_conn();
        let t = create(
            &conn,
            &NewTask {
                title: "plain".into(),
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(t.bg_executor, BackgroundExecutor::Claude);
        assert!(!t.bg_allowed);
    }

    /// The encoding, asserted at the column level: an enabled Codex task must
    /// leave the legacy `bg_allowed` column at 0, because that column is what a
    /// pre-v8 runner queries.
    #[test]
    fn the_enabled_flag_lands_in_the_column_belonging_to_the_executor() {
        let conn = test_conn();

        let claude = new_task(&conn, BackgroundExecutor::Claude, true);
        assert!(enabled(&claude));
        assert_eq!(raw_gates(&conn, &claude.id), (true, false));

        let codex = new_task(&conn, BackgroundExecutor::Codex, true);
        assert!(enabled(&codex));
        assert_eq!(
            raw_gates(&conn, &codex.id),
            (false, true),
            "an enabled Codex task must be invisible to a `bg_allowed = 1` query"
        );

        let off = new_task(&conn, BackgroundExecutor::Codex, false);
        assert!(!enabled(&off));
        assert_eq!(raw_gates(&conn, &off.id), (false, false));
    }

    /// Switching executor must MOVE the flag, not leave it behind. Leaving it
    /// gives the worst of both: the app shows the task as disabled while an old
    /// runner still sees it as claimable Claude work.
    #[test]
    fn switching_executor_carries_the_enabled_flag_across() {
        let conn = test_conn();
        let t = new_task(&conn, BackgroundExecutor::Claude, true);

        let t = update(
            &conn,
            &t.id,
            &TaskPatch {
                bg_executor: Some(BackgroundExecutor::Codex),
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(t.bg_executor, BackgroundExecutor::Codex);
        assert!(enabled(&t), "the task was enabled before the switch");
        assert_eq!(raw_gates(&conn, &t.id), (false, true));

        // …and back again.
        let t = update(
            &conn,
            &t.id,
            &TaskPatch {
                bg_executor: Some(BackgroundExecutor::Claude),
                ..Default::default()
            },
        )
        .unwrap();
        assert!(enabled(&t));
        assert_eq!(raw_gates(&conn, &t.id), (true, false));
    }

    #[test]
    fn switching_executor_on_a_disabled_task_leaves_it_disabled() {
        let conn = test_conn();
        let t = new_task(&conn, BackgroundExecutor::Claude, false);
        let t = update(
            &conn,
            &t.id,
            &TaskPatch {
                bg_executor: Some(BackgroundExecutor::Codex),
                ..Default::default()
            },
        )
        .unwrap();
        assert!(!enabled(&t));
        assert_eq!(raw_gates(&conn, &t.id), (false, false));
    }

    /// Toggling the flag alone must respect the executor already set — writing
    /// `bg_allowed` unconditionally is the mis-dispatch the split prevents.
    #[test]
    fn enabling_a_codex_task_never_writes_the_legacy_column() {
        let conn = test_conn();
        let t = new_task(&conn, BackgroundExecutor::Codex, false);
        let t = update(
            &conn,
            &t.id,
            &TaskPatch {
                bg_allowed: Some(true),
                ..Default::default()
            },
        )
        .unwrap();
        assert!(enabled(&t));
        assert_eq!(raw_gates(&conn, &t.id), (false, true));
    }

    ///  *Intent must NOT be swept into the joint executor/flag/model resolution**: arming a review
    ///  switches executor and writes intent in one gesture, and folding them would silently disarm
    /// *the review.
    #[test]
    fn switching_the_executor_leaves_the_queued_intent_alone() {
        let conn = test_conn();
        let t = create(&conn, &NewTask { title: "x".into(), ..Default::default() }).unwrap();
        let t = update(
            &conn,
            &t.id,
            &TaskPatch {
                bg_intent: Some(crate::intent::BackgroundIntent::Review),
                ..Default::default()
            },
        )
        .unwrap();
        assert!(t.bg_intent.is_review());

        // The switch a review preselects — both in one patch, as the UI sends
        // it, and then again on its own.
        let t = update(
            &conn,
            &t.id,
            &TaskPatch {
                bg_executor: Some(BackgroundExecutor::Codex),
                bg_writes_allowed: Some(false),
                ..Default::default()
            },
        )
        .unwrap();
        assert!(t.bg_intent.is_review(), "the review must survive its own preselection");
        assert_eq!(t.bg_executor, BackgroundExecutor::Codex);

        let t = update(
            &conn,
            &t.id,
            &TaskPatch { bg_allowed: Some(true), ..Default::default() },
        )
        .unwrap();
        assert!(t.bg_intent.is_review(), "queueing must not disarm it either");
    }

    /// A model name belongs to one vendor. Carrying `claude-sonnet-5` into a
    /// Codex run means a spawn failure with nothing to do with the task.
    #[test]
    fn switching_executor_clears_an_incompatible_model() {
        let conn = test_conn();
        let t = create(
            &conn,
            &NewTask {
                title: "x".into(),
                model: Some("claude-opus-5".into()),
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(t.model.as_deref(), Some("claude-opus-5"));

        let t = update(
            &conn,
            &t.id,
            &TaskPatch {
                bg_executor: Some(BackgroundExecutor::Codex),
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(t.model, None, "a Claude model must not survive into a Codex run");
    }

    /// …unless the caller replaces it in the same call, which is them saying
    /// deliberately which model the new executor should use.
    #[test]
    fn a_model_supplied_with_the_switch_wins_over_the_clear() {
        let conn = test_conn();
        let t = create(
            &conn,
            &NewTask {
                title: "x".into(),
                model: Some("claude-opus-5".into()),
                ..Default::default()
            },
        )
        .unwrap();
        let t = update(
            &conn,
            &t.id,
            &TaskPatch {
                bg_executor: Some(BackgroundExecutor::Codex),
                model: Some(Some("gpt-6.2-sol".into())),
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(t.model.as_deref(), Some("gpt-6.2-sol"));
    }

    /// Re-affirming the SAME executor is not a switch, so it must not wipe a
    /// model the user deliberately set. (The UI writes the executor on every
    /// radio change, including a no-op one.)
    #[test]
    fn re_setting_the_same_executor_keeps_the_model() {
        let conn = test_conn();
        let t = create(
            &conn,
            &NewTask {
                title: "x".into(),
                model: Some("claude-opus-5".into()),
                ..Default::default()
            },
        )
        .unwrap();
        let t = update(
            &conn,
            &t.id,
            &TaskPatch {
                bg_executor: Some(BackgroundExecutor::Claude),
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(t.model.as_deref(), Some("claude-opus-5"));
    }

    /// Both executors' queued work has to be handed out, and the two queries
    /// that decide it must agree — a task one lists and the other can't claim
    /// is a queue that spins with nothing on screen to explain it.
    #[test]
    fn the_drain_query_and_the_claim_agree_for_both_executors() {
        let conn = test_conn();
        let mut ids = Vec::new();
        for executor in BackgroundExecutor::ALL {
            let t = create(
                &conn,
                &NewTask {
                    title: format!("{executor} queued"),
                    repo_path: Some("/tmp".into()),
                    bg_allowed: Some(true),
                    bg_executor: Some(executor),
                    status: Some("queued".into()),
                    ..Default::default()
                },
            )
            .unwrap();
            ids.push((executor, t.id));
        }

        let listed = list_queued_for_background(&conn, &here(), 10).unwrap();
        for (executor, id) in &ids {
            assert!(
                listed.iter().any(|t| &t.id == id),
                "{executor} task was not listed for the runner"
            );
            assert!(
                claim_for_background(&conn, &here(), id).unwrap(),
                "{executor} task was listed but could not be claimed"
            );
        }
    }

    /// The same disabled-task rule for both: an opted-out Codex task is not
    /// work, exactly as an opted-out Claude one isn't.
    #[test]
    fn a_disabled_task_of_either_executor_is_never_handed_out() {
        let conn = test_conn();
        for executor in BackgroundExecutor::ALL {
            let t = create(
                &conn,
                &NewTask {
                    title: format!("{executor} off"),
                    repo_path: Some("/tmp".into()),
                    bg_allowed: Some(false),
                    bg_executor: Some(executor),
                    status: Some("queued".into()),
                    ..Default::default()
                },
            )
            .unwrap();
            assert!(list_queued_for_background(&conn, &here(), 10)
                .unwrap()
                .iter()
                .all(|q| q.id != t.id));
            assert!(!claim_for_background(&conn, &here(), &t.id).unwrap());
        }
    }

    /// Invariant 13 extends to Codex: a trashed task must not reach an
    /// unattended agent, whichever agent that is.
    #[test]
    fn a_trashed_codex_task_is_not_handed_to_the_runner() {
        let conn = test_conn();
        let t = create(
            &conn,
            &NewTask {
                title: "codex".into(),
                repo_path: Some("/tmp".into()),
                bg_allowed: Some(true),
                bg_executor: Some(BackgroundExecutor::Codex),
                status: Some("queued".into()),
                ..Default::default()
            },
        )
        .unwrap();
        trash(&conn, &t.id).unwrap();
        assert!(list_queued_for_background(&conn, &here(), 10).unwrap().is_empty());
        assert!(!claim_for_background(&conn, &here(), &t.id).unwrap());
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    static TRACED: Mutex<Vec<String>> = Mutex::new(Vec::new());

    /// Pins the exact `UPDATE tasks SET …` string. `update` pushes assignments the caller never
    /// asked for onto one `Vec`, so push ORDER decides which duplicated assignment wins.
    /// If this fails after a deliberate change, check that no later assignment silently wins over
    /// an earlier one, then update the expectation.
    #[test]
    fn the_update_statement_keeps_its_assignment_order() {
        let mut conn = test_conn();
        let t = create(&conn, &NewTask { title: "t".into(), ..Default::default() }).unwrap();

        TRACED.lock().unwrap().clear();
        conn.trace(Some(|sql: &str| {
            if sql.starts_with("UPDATE tasks SET") {
                TRACED.lock().unwrap().push(sql.to_string());
            }
        }));

        // A patch touching the ordering-sensitive groups at once: the joint
        // status/blocked pair, the executor trio, and the due/reminder pair.
        update(
            &conn,
            &t.id,
            &TaskPatch {
                title: Some("renamed".into()),
                priority: Some(0),
                bg_executor: Some(crate::executor::BackgroundExecutor::Codex),
                bg_allowed: Some(true),
                due_at: Some(Some("2026-01-01T00:00:00.000Z".into())),
                ..Default::default()
            },
        )
        .unwrap();
        conn.trace(None);

        let traced = TRACED.lock().unwrap().clone();
        assert_eq!(traced.len(), 1, "expected exactly one UPDATE, got {traced:?}");
        let sql = &traced[0];

        // The assigned COLUMNS, in order. `trace` expands bound values, so
        // asserting the whole clause would also pin every literal in the patch
        // and fail for reasons that have nothing to do with ordering.
        let sets = sql
            .trim_start_matches("UPDATE tasks SET ")
            .split(" WHERE ")
            .next()
            .unwrap();
        let columns: Vec<&str> = sets
            .split(", ")
            .map(|a| a.split(" = ").next().unwrap())
            .collect();

        assert_eq!(
            columns,
            [
                "title",
                "priority",
                "due_at",
                "bg_executor",
                "bg_allowed",
                "bg_codex_allowed",
                "model",
                "reminded_at",
                "updated_at",
            ],
            "the SET clause changed shape — see this test's doc comment"
        );

        // The three writes the caller never asked for, spelled out so the
        // reason each is in the list survives a future reordering.
        assert!(sets.contains("model = NULL"), "switching executor must clear the model");
        assert!(sets.contains("reminded_at = NULL"), "a new due date must re-arm the reminder");
        assert!(
            sets.contains("bg_allowed = 0") && sets.contains("bg_codex_allowed = 1"),
            "the opt-in is PER EXECUTOR (invariant 15): asking for `bg_allowed` while \
             switching to Codex must set the Codex flag, not Claude's — got: {sets}"
        );
    }

    use super::*;
    use crate::db::schema::test_conn;

    fn seed(conn: &Connection, title: &str) -> Task {
        create(
            conn,
            &NewTask {
                title: title.into(),
                ..Default::default()
            },
        )
        .unwrap()
    }

    // project → workspace (invariant 17)

    /// The real shape: a project whose name is nothing like its directory, and
    /// a second repo it also owns, so "the primary" is a real choice.
    fn seed_portfolio(conn: &Connection) {
        use crate::db::projects::add_repo;
        add_repo(conn, "pocketbuddy", "/tmp/cx-repo/finance-app", true).unwrap();
        add_repo(conn, "pocketbuddy", "/tmp/cx-repo/xcode/pocketbuddy", false).unwrap();
        add_repo(conn, "cxventures", "/tmp/cx-repo/cxventures", true).unwrap();
    }

    fn filed(conn: &Connection, title: &str, project: &str, repo: Option<&str>) -> Task {
        create(
            conn,
            &NewTask {
                title: title.into(),
                project: Some(project.into()),
                repo_path: repo.map(str::to_string),
                ..Default::default()
            },
        )
        .unwrap()
    }

    #[test]
    fn filing_into_a_project_inherits_its_primary_repo() {
        let conn = test_conn();
        seed_portfolio(&conn);

        // The quick-add bar's `#pocketbuddy`, a project and nothing else. This shipped blank, with
        // the launch console saying "Needs repo".
        let t = filed(&conn, "explore creatify for UGC", "pocketbuddy", None);
        assert_eq!(t.repo_path.as_deref(), Some("/tmp/cx-repo/finance-app"));

        // Matching is by NAME, not by directory — the whole reason the mapping
        // is stored rather than derived.
        let t = filed(&conn, "typed with odd case", "PocketBuddy", None);
        assert_eq!(t.repo_path.as_deref(), Some("/tmp/cx-repo/finance-app"));
    }

    #[test]
    fn an_explicit_repo_outranks_the_project_default() {
        let conn = test_conn();
        seed_portfolio(&conn);

        // The iOS half is chosen on purpose. Snapping it back to the web repo
        // would make the mapping actively destructive rather than helpful.
        let t = filed(
            &conn,
            "fix the widget",
            "pocketbuddy",
            Some("/tmp/cx-repo/xcode/pocketbuddy"),
        );
        assert_eq!(t.repo_path.as_deref(), Some("/tmp/cx-repo/xcode/pocketbuddy"));

        // Cross-project work: filed against another project's repo deliberately.
        let t = filed(
            &conn,
            "wire the webhook pocketbuddy calls",
            "pocketbuddy",
            Some("/tmp/cx-repo/cxventures"),
        );
        assert_eq!(t.repo_path.as_deref(), Some("/tmp/cx-repo/cxventures"));
    }

    #[test]
    fn an_unmapped_project_leaves_the_workspace_blank() {
        let conn = test_conn();
        seed_portfolio(&conn);
        // Unmapped resolves to NOTHING, never to a guess — the same rule
        // `for_repo_path` follows in the other direction. Blank is visible and
        // fixable; a confidently wrong workspace is neither.
        let t = filed(&conn, "read the contract", "godly", None);
        assert!(t.repo_path.is_none());
    }

    #[test]
    fn setting_a_project_fills_a_blank_workspace() {
        let conn = test_conn();
        seed_portfolio(&conn);
        let t = seed(&conn, "unfiled thought");
        assert!(t.repo_path.is_none());

        // The route a row dragged onto a project group takes.
        let after = update(
            &conn,
            &t.id,
            &TaskPatch {
                project: Some(Some("pocketbuddy".into())),
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(after.repo_path.as_deref(), Some("/tmp/cx-repo/finance-app"));
    }

    #[test]
    fn an_explicit_repo_in_the_same_patch_still_wins() {
        let conn = test_conn();
        seed_portfolio(&conn);
        let t = seed(&conn, "unfiled thought");

        let after = update(
            &conn,
            &t.id,
            &TaskPatch {
                project: Some(Some("pocketbuddy".into())),
                repo_path: Some(Some("/tmp/cx-repo/xcode/pocketbuddy".into())),
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(
            after.repo_path.as_deref(),
            Some("/tmp/cx-repo/xcode/pocketbuddy"),
            "a workspace named in the same patch is the caller's decision"
        );
    }

    /// The **replace** path of `inherit`, which ⌘Z traverses: `taskStore::inversePatch` sends the
    /// old `project` AND `repo_path` together.
    /// SQLite takes the LAST assignment, so the caller's `push_opt` must stay after the prefill's
    /// push, or undo snaps tasks onto the project's primary repo.
    #[test]
    fn an_explicit_repo_in_the_same_patch_beats_the_project_prefill() {
        let conn = test_conn();
        seed_portfolio(&conn);

        // The iOS half — deliberately NOT pocketbuddy's primary repo, so a
        // prefill and an honest restore give different answers.
        let t = filed(
            &conn,
            "widget work",
            "pocketbuddy",
            Some("/tmp/cx-repo/xcode/pocketbuddy"),
        );
        let moved = update(
            &conn,
            &t.id,
            &TaskPatch {
                project: Some(Some("cxventures".into())),
                repo_path: Some(Some("/tmp/cx-repo/cxventures".into())),
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(moved.repo_path.as_deref(), Some("/tmp/cx-repo/cxventures"));

        // Now the inverse, exactly as `taskStore::inversePatch` builds it.
        let undone = update(
            &conn,
            &t.id,
            &TaskPatch {
                project: Some(Some("pocketbuddy".into())),
                repo_path: Some(Some("/tmp/cx-repo/xcode/pocketbuddy".into())),
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(undone.project.as_deref(), Some("pocketbuddy"));
        assert_eq!(
            undone.repo_path.as_deref(),
            Some("/tmp/cx-repo/xcode/pocketbuddy"),
            "the prefill overwrote the explicit repo — undo would snap the task \
             onto pocketbuddy's PRIMARY repo instead of the one it was on"
        );
    }

    #[test]
    fn moving_a_task_repoints_only_the_old_projects_own_repo() {
        let conn = test_conn();
        seed_portfolio(&conn);

        // (a) A repo owned by the project being LEFT is stale the moment the
        // task moves — keeping it would dispatch cxventures work into
        // finance-app, which is the footgun this branch exists for.
        let t = filed(&conn, "moved work", "pocketbuddy", None);
        assert_eq!(t.repo_path.as_deref(), Some("/tmp/cx-repo/finance-app"));
        let after = update(
            &conn,
            &t.id,
            &TaskPatch {
                project: Some(Some("cxventures".into())),
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(after.repo_path.as_deref(), Some("/tmp/cx-repo/cxventures"));

        // (b) A repo owned by NEITHER project is a deliberate cross-project
        // choice and survives the move untouched.
        let t = filed(&conn, "vault work", "pocketbuddy", Some("/tmp/cx-repo/unmapped"));
        let after = update(
            &conn,
            &t.id,
            &TaskPatch {
                project: Some(Some("cxventures".into())),
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(after.repo_path.as_deref(), Some("/tmp/cx-repo/unmapped"));

        // (c) Re-committing the SAME project must not re-point anything: the detail pane's project
        // field writes on blur, so the iOS half would snap back to the web repo.
        let t = filed(
            &conn,
            "widget work",
            "pocketbuddy",
            Some("/tmp/cx-repo/xcode/pocketbuddy"),
        );
        let after = update(
            &conn,
            &t.id,
            &TaskPatch {
                project: Some(Some("PocketBuddy".into())),
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(
            after.repo_path.as_deref(),
            Some("/tmp/cx-repo/xcode/pocketbuddy"),
            "case is not a move"
        );
    }

    #[test]
    fn clearing_the_project_leaves_the_workspace_alone() {
        let conn = test_conn();
        seed_portfolio(&conn);
        let t = filed(&conn, "unfiled but still code work", "pocketbuddy", None);

        let after = update(
            &conn,
            &t.id,
            &TaskPatch {
                project: Some(None),
                ..Default::default()
            },
        )
        .unwrap();
        assert!(after.project.is_none());
        assert_eq!(
            after.repo_path.as_deref(),
            Some("/tmp/cx-repo/finance-app"),
            "unfiling a task must not also strip the workspace it can still run in"
        );
    }

    // T-numbers

    #[test]
    fn resolve_ref_accepts_t_numbers_and_uuids() {
        let conn = test_conn();
        let t = seed(&conn, "the task");
        let n = t.short_id.expect("create must assign a T-number");

        for form in [format!("T{n}"), format!("t{n}"), format!(" T{n} "), t.id.clone()] {
            assert_eq!(
                resolve_ref(&conn, &form).unwrap().map(|r| r.id).as_deref(),
                Some(t.id.as_str()),
                "'{form}' should resolve to the task"
            );
        }

        // Misses resolve to None rather than erroring, so a caller can report
        // "not found" for a typo the same way it does for a stale UUID.
        for miss in ["T999999", "nope", "", "T", "T4x", "42"] {
            assert!(
                resolve_ref(&conn, miss).unwrap().is_none(),
                "'{miss}' must not resolve to anything"
            );
        }

        // A bare number is NOT a reference — it's ambiguous with a search term.
        assert_eq!(parse_short_ref("42"), None);
        assert_eq!(parse_short_ref("T42"), Some(42));
        assert_eq!(parse_short_ref("t7"), Some(7));

        // Unfiltered, like `get` — a reference written down last month has to
        // keep meaning something after the task is trashed.
        trash(&conn, &t.id).unwrap();
        assert!(resolve_ref(&conn, &format!("T{n}")).unwrap().is_some());
    }

    /// The v4 backfill ran once and nothing maintains `projects` since, so a
    /// project arriving via the MCP would otherwise have tasks but no sidebar
    /// entry and no row on the GSD board.
    #[test]
    fn create_ensures_a_projects_row() {
        let conn = test_conn();
        create(
            &conn,
            &NewTask {
                title: "filed from a session".into(),
                project: Some("  brand-new-project  ".into()),
                ..Default::default()
            },
        )
        .unwrap();
        let all = crate::db::projects::list(&conn, true).unwrap();
        assert_eq!(all.len(), 1);
        assert_eq!(all[0].name, "brand-new-project", "the name must be trimmed to match tasks.project");
        assert_eq!(all[0].open_count, 1, "the text join must line up with the row");

        // A second task in the same project must not create a duplicate, and a
        // case variant must reuse the existing row rather than erroring.
        create(
            &conn,
            &NewTask {
                title: "another".into(),
                project: Some("Brand-New-Project".into()),
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(crate::db::projects::list(&conn, true).unwrap().len(), 1);

        // A task with no project must not conjure one.
        seed(&conn, "unfiled");
        assert_eq!(crate::db::projects::list(&conn, true).unwrap().len(), 1);
    }

    // status vocabulary (v12)

    /// Pre-v12 spellings must keep resolving: the binaries sharing this DB don't upgrade together,
    /// so a leftover `cxtasks-mcp` still sends `"next"`.
    #[test]
    fn the_pre_v12_status_spellings_map_forward() {
        assert_eq!(normalize_status("next"), Some("todo"));
        assert_eq!(normalize_status("needs_review"), Some("in_review"));
        assert_eq!(normalize_status("review"), Some("in_review"));
        assert_eq!(normalize_status(" Todo "), Some("todo"));
        assert_eq!(normalize_status("IN_REVIEW"), Some("in_review"));
        assert_eq!(normalize_status("nonsense"), None);
    }

    /// `inbox` is no longer a status. Every route it can still arrive by (stale client, stale
    /// writer, peer pull, v1 column DEFAULT) must land on `todo`, and new tasks default there.
    #[test]
    fn inbox_is_not_a_status_and_every_route_lands_on_todo() {
        assert!(!STATUSES.contains(&"inbox"));
        assert_eq!(normalize_status("inbox"), Some("todo"));
        assert_eq!(normalize_status("Inbox"), Some("todo"));

        let conn = test_conn();
        let fresh = seed(&conn, "no status given");
        assert_eq!(fresh.status, "todo", "the create default");
        let sent = create(
            &conn,
            &NewTask { title: "old client".into(), status: Some("inbox".into()), ..Default::default() },
        )
        .unwrap();
        assert_eq!(sent.status, "todo");

        // A stale writer, and the column DEFAULT a raw INSERT still gets.
        conn.execute("UPDATE tasks SET status = 'inbox' WHERE id = ?1", [&fresh.id]).unwrap();
        conn.execute("INSERT INTO tasks (id, title) VALUES ('raw', 'raw insert')", []).unwrap();
        assert_eq!(get(&conn, &fresh.id).unwrap().unwrap().status, "todo", "normalized on read");
        heal_legacy_statuses(&conn).unwrap();
        let stored: i64 = conn
            .query_row("SELECT COUNT(*) FROM tasks WHERE status = 'inbox'", [], |r| r.get(0))
            .unwrap();
        assert_eq!(stored, 0, "healed in storage, not only on read");
    }

    /// `cancelled` maps to nothing on purpose. `done` would claim the work
    /// finished and `todo` would silently put it back on the board, so the
    /// caller is told where it went instead of being quietly given one of them.
    #[test]
    fn cancelled_is_refused_and_says_where_it_went() {
        assert_eq!(normalize_status("cancelled"), None);
        let conn = test_conn();
        let t = seed(&conn, "drop me").id;
        let err = update(
            &conn,
            &t,
            &TaskPatch {
                status: Some("cancelled".into()),
                ..Default::default()
            },
        )
        .unwrap_err();
        let msg = err.to_string();
        assert!(
            msg.contains("archive"),
            "the error must point at the replacement, got: {msg}"
        );
    }

    /// v27: a hold leaves the status untouched. The old `blocked` status from a pre-v27 client
    /// folds to `todo` with the reason intact; nothing from the iOS app or an old plugin copy may
    /// bounce.
    #[test]
    fn a_hold_is_independent_of_status() {
        let conn = test_conn();
        let t = seed(&conn, "waiting on someone").id;

        // Hold an in-progress task without moving it.
        update(&conn, &t, &TaskPatch { status: Some("in_progress".into()), ..Default::default() })
            .unwrap();
        let held = update(
            &conn,
            &t,
            &TaskPatch {
                blocked_reason: Some(Some("waiting on Dana's sign-off".into())),
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(held.status, "in_progress", "a hold must not rewrite progress");
        assert_eq!(held.blocked_reason.as_deref(), Some("waiting on Dana's sign-off"));

        // Whitespace is a release, not a reason.
        let released = update(
            &conn,
            &t,
            &TaskPatch { blocked_reason: Some(Some("   ".into())), ..Default::default() },
        )
        .unwrap();
        assert!(released.blocked_reason.is_none());
        assert_eq!(released.status, "in_progress");

        // The legacy spelling: status "blocked" + reason → todo + hold.
        let legacy = update(
            &conn,
            &t,
            &TaskPatch {
                status: Some("blocked".into()),
                blocked_reason: Some(Some("waiting on an API key".into())),
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(legacy.status, "todo");
        assert_eq!(legacy.blocked_reason.as_deref(), Some("waiting on an API key"));
        assert!(!STATUSES.contains(&"blocked"), "blocked is not a status any more");
    }

    /// The two transitions that release a hold: closing (a recurrence's next instance must not
    /// inherit it) and queueing (the un-park gesture for "Background run refused" holds).
    #[test]
    fn done_and_queued_release_the_hold_but_progress_does_not() {
        let conn = test_conn();
        let t = seed(&conn, "waiting on someone").id;
        let hold = || TaskPatch {
            blocked_reason: Some(Some("waiting on an API key".into())),
            ..Default::default()
        };

        update(&conn, &t, &hold()).unwrap();
        let moved = update(
            &conn,
            &t,
            &TaskPatch { status: Some("in_progress".into()), ..Default::default() },
        )
        .unwrap();
        assert_eq!(
            moved.blocked_reason.as_deref(),
            Some("waiting on an API key"),
            "starting work on a held task does not silently drop what it waits on"
        );

        update(&conn, &t, &hold()).unwrap();
        let queued = update(
            &conn,
            &t,
            &TaskPatch { status: Some("queued".into()), ..Default::default() },
        )
        .unwrap();
        assert!(queued.blocked_reason.is_none(), "queued must be drainable");

        // And via the completion path, which doesn't go through the UI at all.
        update(&conn, &t, &hold()).unwrap();
        assert!(complete(&conn, &t).unwrap().blocked_reason.is_none());
    }

    /// Editing an unrelated field on a held task must not touch the hold —
    /// otherwise every patch path in the app has to know about this column.
    #[test]
    fn patching_another_field_keeps_an_existing_blocked_reason() {
        let conn = test_conn();
        let t = seed(&conn, "waiting on someone").id;
        update(
            &conn,
            &t,
            &TaskPatch {
                blocked_reason: Some(Some("waiting on legal".into())),
                ..Default::default()
            },
        )
        .unwrap();

        let renamed = update(
            &conn,
            &t,
            &TaskPatch {
                title: Some("waiting on someone (renamed)".into()),
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(renamed.blocked_reason.as_deref(), Some("waiting on legal"));
    }

    /// `queued` is the runner's atomic claim key (invariant 15). If it appears in `USER_STATUSES`,
    /// a human can drop a task into the drain queue past every `queue_background` check.
    #[test]
    fn queued_is_a_real_status_but_never_a_human_choice() {
        assert!(STATUSES.contains(&"queued"));
        assert!(!USER_STATUSES.contains(&"queued"));
        for s in USER_STATUSES {
            assert!(STATUSES.contains(&s), "{s} is offered but is not a status");
        }
    }

    // trash / archive

    /// Soft delete fails one call site at a time, so this asserts absence from *every* function
    /// that hands a task to a human or an agent. A new listing query belongs in this list.
    #[test]
    fn a_trashed_task_disappears_from_every_path_that_hands_out_work() {
        let conn = test_conn();
        let t = create(
            &conn,
            &NewTask {
                title: "leaky".into(),
                status: Some("queued".into()),
                project: Some("cxtasks".into()),
                due_at: Some("2020-01-01T00:00:00.000Z".into()),
                defer_until: Some("2020-01-01T00:00:00.000Z".into()),
                repo_path: Some("/tmp/repo".into()),
                bg_allowed: Some(true),
                ..Default::default()
            },
        )
        .unwrap();

        // Present everywhere first, or the assertions below prove nothing.
        assert!(!list(&conn, &ListFilters::default()).unwrap().is_empty());
        assert!(next_task(&conn, None).unwrap().is_some());
        assert!(!list_due_for_reminder(&conn).unwrap().is_empty());
        assert!(!list_undeferred(&conn).unwrap().is_empty());
        assert!(!list_queued_for_background(&conn, &here(), 10).unwrap().is_empty());
        assert!(!list_projects(&conn).unwrap().is_empty());
        // The GSD board is a hand-out surface too — it names the next task to
        // work on — so it belongs in this list, not in a test of its own.
        let board_row = |conn: &Connection| {
            crate::db::projects::board(conn)
                .unwrap()
                .into_iter()
                .find(|r| r.project == "cxtasks")
                .expect("the project should have a board row either way")
        };
        assert_eq!(board_row(&conn).open_count, 1);
        assert!(board_row(&conn).next_task_title.is_some());
        // Mission Control's feed is a hand-out surface as well: it renders a
        // trashed task's run as a live card with a review affordance on it.
        crate::db::runs::start(&conn, &t.id, "background", None, crate::executor::BackgroundExecutor::Claude, BackgroundIntent::Work, None).unwrap();
        assert!(!crate::db::runs::recent_with_tasks(&conn, 10).unwrap().is_empty());

        trash(&conn, &t.id).unwrap();

        assert!(list(&conn, &ListFilters::default()).unwrap().is_empty(), "list");
        assert!(next_task(&conn, None).unwrap().is_none(), "next_task");
        assert!(list_due_for_reminder(&conn).unwrap().is_empty(), "reminders");
        assert!(list_undeferred(&conn).unwrap().is_empty(), "undeferred");
        assert!(
            list_queued_for_background(&conn, &here(), 10).unwrap().is_empty(),
            "background queue — a trashed task must never reach an agent"
        );
        assert!(list_projects(&conn).unwrap().is_empty(), "project counts");
        assert_eq!(view_counts(&conn).unwrap().inbox, 0, "sidebar badges");
        assert_eq!(board_row(&conn).open_count, 0, "GSD board counts");
        assert!(
            board_row(&conn).next_task_title.is_none(),
            "the board must not hand out a trashed task as what to work on next"
        );
        assert!(
            !claim_for_background(&conn, &here(), &t.id).unwrap(),
            "claim is the last gate before an agent starts and must re-check"
        );

        // …but it is still fetchable by id, which is what restore needs.
        assert!(get(&conn, &t.id).unwrap().is_some());
        assert_eq!(list_view(&conn, View::Trash).len(), 1);
    }

    fn list_view(conn: &Connection, view: View) -> Vec<Task> {
        list(
            conn,
            &ListFilters {
                view: Some(view),
                ..Default::default()
            },
        )
        .unwrap()
    }

    #[test]
    fn restore_puts_a_task_back_exactly_as_it_was() {
        let conn = test_conn();
        let t = create(
            &conn,
            &NewTask {
                title: "mid-flight".into(),
                status: Some("in_progress".into()),
                ..Default::default()
            },
        )
        .unwrap();
        trash(&conn, &t.id).unwrap();
        let back = restore(&conn, &t.id).unwrap();
        assert!(back.deleted_at.is_none());
        assert_eq!(
            back.status, "in_progress",
            "status must survive the round trip — that's why trash isn't a status"
        );
        assert_eq!(list_view(&conn, View::Trash).len(), 0);
        assert_eq!(list(&conn, &ListFilters::default()).unwrap().len(), 1);
    }

    #[test]
    fn trashing_a_parent_takes_its_subtree_and_restore_brings_it_back() {
        let conn = test_conn();
        let parent = seed(&conn, "parent");
        let child = create(
            &conn,
            &NewTask {
                title: "child".into(),
                parent_id: Some(parent.id.clone()),
                ..Default::default()
            },
        )
        .unwrap();
        let grandchild = create(
            &conn,
            &NewTask {
                title: "grandchild".into(),
                parent_id: Some(child.id.clone()),
                ..Default::default()
            },
        )
        .unwrap();

        trash(&conn, &parent.id).unwrap();
        for id in [&parent.id, &child.id, &grandchild.id] {
            assert!(
                get(&conn, id).unwrap().unwrap().deleted_at.is_some(),
                "the whole subtree goes, not just the row you clicked"
            );
        }
        // One entry in the Trash, not three — the children went as a batch.
        assert_eq!(list_view(&conn, View::Trash).len(), 1);

        restore(&conn, &parent.id).unwrap();
        for id in [&parent.id, &child.id, &grandchild.id] {
            assert!(get(&conn, id).unwrap().unwrap().deleted_at.is_none());
        }
    }

    /// Restore works from the **top** of the batch, or a grandchild goes back under a parent still
    /// in the Trash, visible in no view.
    #[test]
    fn restoring_from_inside_a_batch_brings_back_the_whole_batch() {
        let conn = test_conn();
        let parent = seed(&conn, "parent");
        let child = create(
            &conn,
            &NewTask {
                title: "child".into(),
                parent_id: Some(parent.id.clone()),
                ..Default::default()
            },
        )
        .unwrap();
        let grandchild = create(
            &conn,
            &NewTask {
                title: "grandchild".into(),
                parent_id: Some(child.id.clone()),
                ..Default::default()
            },
        )
        .unwrap();
        trash(&conn, &parent.id).unwrap();

        // Restore the deepest node, not the root that was trashed.
        restore(&conn, &grandchild.id).unwrap();

        for (label, id) in [
            ("parent", &parent.id),
            ("child", &child.id),
            ("grandchild", &grandchild.id),
        ] {
            assert!(
                get(&conn, id).unwrap().unwrap().deleted_at.is_none(),
                "{label} should have come back with the batch"
            );
        }
        assert_eq!(list_view(&conn, View::Trash).len(), 0);
        assert_eq!(list(&conn, &ListFilters::default()).unwrap().len(), 1);
    }

    /// Why a batch has its own id rather than a timestamp. This samples the same-instant failure as
    /// a user hits it; `two_deletions_at_the_same_instant_are_still_two_batches` pins it
    /// deterministically. Keep both.
    #[test]
    fn restoring_a_parent_does_not_resurrect_a_separately_trashed_child() {
        let conn = test_conn();
        let parent = seed(&conn, "parent");
        let keep = create(
            &conn,
            &NewTask {
                title: "still wanted".into(),
                parent_id: Some(parent.id.clone()),
                ..Default::default()
            },
        )
        .unwrap();
        let gone = create(
            &conn,
            &NewTask {
                title: "deliberately deleted earlier".into(),
                parent_id: Some(parent.id.clone()),
                ..Default::default()
            },
        )
        .unwrap();

        trash(&conn, &gone.id).unwrap(); // deleted on its own, first…
        trash(&conn, &parent.id).unwrap(); // …then the parent, separately
        restore(&conn, &parent.id).unwrap();

        assert!(get(&conn, &parent.id).unwrap().unwrap().deleted_at.is_none());
        assert!(get(&conn, &keep.id).unwrap().unwrap().deleted_at.is_none());
        assert!(
            get(&conn, &gone.id).unwrap().unwrap().deleted_at.is_some(),
            "a child trashed in its own batch must stay trashed"
        );
    }

    /// A parent with a child already trashed on its own. Returns `(parent, keep, gone)`.
    /// A collision is reachable only when a batch's downward `parent_id` walk *passes through* a
    /// row from an earlier one; two unrelated deletions never merge, so such a test passes against
    /// the broken mechanism.
    fn parent_over_a_separately_hidden_child(conn: &Connection) -> (Task, Task, Task) {
        let parent = seed(conn, "parent");
        let mut child = |title: &str| {
            create(
                conn,
                &NewTask {
                    title: title.into(),
                    parent_id: Some(parent.id.clone()),
                    ..Default::default()
                },
            )
            .unwrap()
        };
        (parent.clone(), child("still wanted"), child("deleted earlier"))
    }

    /// Forces the collision by pinning every row to one instant, which two `trash()` calls in the
    /// same millisecond produce on their own. They must stay two batches.
    #[test]
    fn two_deletions_at_the_same_instant_are_still_two_batches() {
        let conn = test_conn();
        let (parent, keep, gone) = parent_over_a_separately_hidden_child(&conn);

        trash(&conn, &gone.id).unwrap(); // deleted on its own, first…
        trash(&conn, &parent.id).unwrap(); // …then the parent, separately
        conn.execute(
            "UPDATE tasks SET deleted_at = '2020-01-01 00:00:00.001'
              WHERE deleted_at IS NOT NULL",
            [],
        )
        .unwrap();

        restore(&conn, &parent.id).unwrap();
        assert!(get(&conn, &parent.id).unwrap().unwrap().deleted_at.is_none());
        assert!(
            get(&conn, &keep.id).unwrap().unwrap().deleted_at.is_none(),
            "the child that went with the parent must come back with it"
        );
        assert!(
            get(&conn, &gone.id).unwrap().unwrap().deleted_at.is_some(),
            "a child trashed in its own batch must stay trashed, however close \
             the two deletions landed"
        );
    }

    /// Same property for the Archive, which shares the mechanism and shared the
    /// bug.
    #[test]
    fn two_archives_at_the_same_instant_are_still_two_batches() {
        let conn = test_conn();
        let (parent, keep, gone) = parent_over_a_separately_hidden_child(&conn);

        archive(&conn, &gone.id).unwrap();
        archive(&conn, &parent.id).unwrap();
        conn.execute(
            "UPDATE tasks SET archived_at = '2020-01-01 00:00:00.001'
              WHERE archived_at IS NOT NULL",
            [],
        )
        .unwrap();

        unarchive(&conn, &parent.id).unwrap();
        assert!(get(&conn, &parent.id).unwrap().unwrap().archived_at.is_none());
        assert!(get(&conn, &keep.id).unwrap().unwrap().archived_at.is_none());
        assert!(
            get(&conn, &gone.id).unwrap().unwrap().archived_at.is_some(),
            "a child archived in its own batch must stay archived"
        );
    }

    /// Rows from a **pre-v8 binary** (batch id NULL) must not collapse into one NULL batch; the
    /// `COALESCE` in `Hidden::batch_key` handles it, and a leftover `cxtasks-mcp` or
    /// `cxtasks-runner` can still write them.
    /// The bar is v5's behaviour: the same-millisecond case stays broken for these rows, since
    /// nothing on disk records which deletion a row belonged to.
    #[test]
    fn rows_from_a_pre_v8_writer_still_restore_as_their_own_batch() {
        let conn = test_conn();
        let (parent, keep, gone) = parent_over_a_separately_hidden_child(&conn);

        trash(&conn, &gone.id).unwrap();
        trash(&conn, &parent.id).unwrap();
        // Rewind to what a pre-v8 writer leaves behind: a stamp per deletion,
        // no batch ids at all.
        conn.execute(
            "UPDATE tasks SET delete_batch = NULL,
                              deleted_at = CASE WHEN id = ?1 THEN '2020-01-01 00:00:00.001'
                                                ELSE '2020-01-01 00:00:00.002' END
              WHERE deleted_at IS NOT NULL",
            params![gone.id],
        )
        .unwrap();

        assert_eq!(
            list_view(&conn, View::Trash).len(),
            2,
            "the parent's batch and the earlier deletion, not one merged entry"
        );

        restore(&conn, &parent.id).unwrap();
        assert!(get(&conn, &parent.id).unwrap().unwrap().deleted_at.is_none());
        assert!(
            get(&conn, &keep.id).unwrap().unwrap().deleted_at.is_none(),
            "the child shared the old stamp, so it comes back with its parent"
        );
        assert!(
            get(&conn, &gone.id).unwrap().unwrap().deleted_at.is_some(),
            "a different stamp is still a different batch"
        );
    }

    /// A subtask trashed while its parent stays live has to be reachable in the
    /// Trash on its own, or it is unrecoverable through the UI.
    #[test]
    fn a_subtask_trashed_alone_is_its_own_trash_entry() {
        let conn = test_conn();
        let parent = seed(&conn, "parent");
        let child = create(
            &conn,
            &NewTask {
                title: "child".into(),
                parent_id: Some(parent.id.clone()),
                ..Default::default()
            },
        )
        .unwrap();
        trash(&conn, &child.id).unwrap();

        let trashed = list_view(&conn, View::Trash);
        assert_eq!(trashed.len(), 1);
        assert_eq!(trashed[0].id, child.id);
        // The parent is untouched and still on the board.
        assert_eq!(list(&conn, &ListFilters::default()).unwrap().len(), 1);
    }

    #[test]
    fn archive_hides_from_the_board_without_a_purge_clock() {
        let conn = test_conn();
        let t = seed(&conn, "someday");
        archive(&conn, &t.id).unwrap();

        assert!(list(&conn, &ListFilters::default()).unwrap().is_empty());
        assert_eq!(list_view(&conn, View::Archive).len(), 1);
        assert!(
            days_until_purge(&conn, &t.id).unwrap().is_none(),
            "archived work is never on a clock"
        );

        unarchive(&conn, &t.id).unwrap();
        assert_eq!(list(&conn, &ListFilters::default()).unwrap().len(), 1);
    }

    /// The four-state corner: archived, then trashed. Restoring must not dump it
    /// back onto the board it was deliberately taken off.
    #[test]
    fn restoring_an_archived_task_returns_it_to_the_archive() {
        let conn = test_conn();
        let t = seed(&conn, "set aside, then deleted");
        archive(&conn, &t.id).unwrap();
        trash(&conn, &t.id).unwrap();

        assert_eq!(list_view(&conn, View::Trash).len(), 1);
        assert_eq!(
            list_view(&conn, View::Archive).len(),
            0,
            "while trashed it belongs to the Trash, on the purge clock"
        );

        restore(&conn, &t.id).unwrap();
        assert_eq!(list_view(&conn, View::Archive).len(), 1);
        assert!(
            list(&conn, &ListFilters::default()).unwrap().is_empty(),
            "restore must not silently un-archive"
        );
    }

    /// A local host must not purge: the delete would never travel, and the next
    /// pull would put every task straight back.
    #[test]
    fn a_local_host_refuses_to_purge_once_sync_is_on() {
        let conn = test_conn();
        crate::sync::state::set_enabled(&conn, true).unwrap();

        let err = purge_expired(&conn).unwrap_err().to_string();
        assert!(err.contains("canonical node's job"), "{err}");

        // The canonical node does it.
        crate::sync::state::set_canonical(&conn, true).unwrap();
        assert!(purge_expired(&conn).is_ok());
    }

    /// And with sync off — the standalone Mac — nothing changes.
    #[test]
    fn purging_still_works_with_sync_off() {
        let conn = test_conn();
        assert!(purge_expired(&conn).is_ok());
    }

    #[test]
    fn purge_destroys_only_tasks_past_the_retention_window() {
        let conn = test_conn();
        let fresh = seed(&conn, "deleted just now");
        let old = seed(&conn, "deleted long ago");
        let boundary = seed(&conn, "deleted one day short");
        trash(&conn, &fresh.id).unwrap();
        trash(&conn, &old.id).unwrap();
        trash(&conn, &boundary.id).unwrap();

        // Backdate without going through `trash`, which always stamps "now".
        conn.execute(
            &format!(
                "UPDATE tasks SET deleted_at =
                    strftime('%Y-%m-%d %H:%M:%f','now','-{} days') WHERE id = ?1",
                RETENTION_DAYS + 1
            ),
            params![old.id],
        )
        .unwrap();
        conn.execute(
            &format!(
                "UPDATE tasks SET deleted_at =
                    strftime('%Y-%m-%d %H:%M:%f','now','-{} days') WHERE id = ?1",
                RETENTION_DAYS - 1
            ),
            params![boundary.id],
        )
        .unwrap();

        assert_eq!(purge_expired(&conn).unwrap(), 1);
        assert!(get(&conn, &old.id).unwrap().is_none(), "expired task survived");
        assert!(get(&conn, &fresh.id).unwrap().is_some(), "fresh task destroyed");
        assert!(
            get(&conn, &boundary.id).unwrap().is_some(),
            "a task one day inside the window must not be purged"
        );
    }

    #[test]
    fn purge_never_touches_live_or_archived_tasks() {
        let conn = test_conn();
        let live = seed(&conn, "live");
        let archived = seed(&conn, "archived");
        archive(&conn, &archived.id).unwrap();
        // Wind the clock far past the window; neither is trashed, so neither goes.
        assert_eq!(purge_expired(&conn).unwrap(), 0);
        assert!(get(&conn, &live.id).unwrap().is_some());
        assert!(get(&conn, &archived.id).unwrap().is_some());
    }

    #[test]
    fn days_until_purge_counts_down_from_the_retention_window() {
        let conn = test_conn();
        let t = seed(&conn, "x");
        trash(&conn, &t.id).unwrap();
        assert_eq!(days_until_purge(&conn, &t.id).unwrap(), Some(RETENTION_DAYS));

        conn.execute(
            &format!(
                "UPDATE tasks SET deleted_at =
                    strftime('%Y-%m-%d %H:%M:%f','now','-{} days') WHERE id = ?1",
                RETENTION_DAYS - 3
            ),
            params![t.id],
        )
        .unwrap();
        assert_eq!(days_until_purge(&conn, &t.id).unwrap(), Some(3));
    }

    #[test]
    fn subtasks_of_a_trashed_parent_stay_visible_in_its_detail_pane() {
        let conn = test_conn();
        let parent = seed(&conn, "parent");
        create(
            &conn,
            &NewTask {
                title: "child".into(),
                parent_id: Some(parent.id.clone()),
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(list_children(&conn, &parent.id).unwrap().len(), 1);
        trash(&conn, &parent.id).unwrap();
        assert_eq!(
            list_children(&conn, &parent.id).unwrap().len(),
            1,
            "a trashed parent must still show what restoring it will bring back"
        );
    }

    #[test]
    fn a_live_parent_never_shows_a_trashed_child() {
        let conn = test_conn();
        let parent = seed(&conn, "parent");
        let child = create(
            &conn,
            &NewTask {
                title: "child".into(),
                parent_id: Some(parent.id.clone()),
                ..Default::default()
            },
        )
        .unwrap();
        trash(&conn, &child.id).unwrap();
        assert!(list_children(&conn, &parent.id).unwrap().is_empty());
    }

    #[test]
    fn trash_and_restore_are_idempotent() {
        let conn = test_conn();
        let t = seed(&conn, "x");
        trash(&conn, &t.id).unwrap();

        // Pin the stamp to an instant the clock can't produce, because `deleted_at` is
        // millisecond-resolution and back-to-back calls often tie.
        let pinned = "2020-01-01 00:00:00.001";
        conn.execute(
            "UPDATE tasks SET deleted_at = ?1 WHERE id = ?2",
            params![pinned, t.id],
        )
        .unwrap();

        trash(&conn, &t.id).unwrap();
        assert_eq!(
            get(&conn, &t.id).unwrap().unwrap().deleted_at.as_deref(),
            Some(pinned),
            "a second trash must not re-stamp an already-trashed row, or the batch splits"
        );
        restore(&conn, &t.id).unwrap();
        restore(&conn, &t.id).expect("restoring a live task is a no-op, not an error");
    }

    #[test]
    fn trashing_an_unknown_task_is_an_error() {
        let conn = test_conn();
        assert!(matches!(
            trash(&conn, "nope").unwrap_err(),
            AppError::NotFound(_)
        ));
    }

    #[test]
    fn create_rejects_blank_title() {
        let conn = test_conn();
        let err = create(
            &conn,
            &NewTask {
                title: "   ".into(),
                ..Default::default()
            },
        )
        .unwrap_err();
        assert!(matches!(err, AppError::Validation(_)));
    }

    #[test]
    fn create_defaults_to_todo_and_no_execution_context() {
        let conn = test_conn();
        let t = seed(&conn, "buy strings");
        assert_eq!(t.status, "todo");
        assert_eq!(
            t.priority, PRIORITY_LOWEST,
            "a captured task must default to the LOWEST priority — with P0 = highest, \
             defaulting to 0 would mark every stray thought drop-everything urgent"
        );
        assert!(!t.is_dispatchable(), "plain todo must not be dispatchable");
        assert!(!t.bg_allowed);
        assert!(!t.bg_writes_allowed);
    }

    #[test]
    fn effective_prompt_falls_back_to_title_and_body() {
        let conn = test_conn();
        let t = create(
            &conn,
            &NewTask {
                title: "fix the intake webhook retry".into(),
                body: Some("it drops on 429".into()),
                repo_path: Some("/Users/x/Projects/cxventures".into()),
                ..Default::default()
            },
        )
        .unwrap();
        assert!(t.is_dispatchable());
        assert_eq!(
            t.effective_prompt(),
            "fix the intake webhook retry\n\nit drops on 429"
        );

        let t2 = update(
            &conn,
            &t.id,
            &TaskPatch {
                prompt: Some(Some("explicit prompt wins".into())),
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(t2.effective_prompt(), "explicit prompt wins");
    }

    #[test]
    fn update_null_clears_and_absent_preserves() {
        let conn = test_conn();
        let t = create(
            &conn,
            &NewTask {
                title: "with context".into(),
                body: Some("notes".into()),
                project: Some("cxventures".into()),
                ..Default::default()
            },
        )
        .unwrap();

        // Absent key: `{"title": "renamed"}` must not touch body/project.
        let patch: TaskPatch = serde_json::from_str(r#"{"title":"renamed"}"#).unwrap();
        let t = update(&conn, &t.id, &patch).unwrap();
        assert_eq!(t.title, "renamed");
        assert_eq!(t.body.as_deref(), Some("notes"));
        assert_eq!(t.project.as_deref(), Some("cxventures"));

        // Explicit null clears.
        let patch: TaskPatch = serde_json::from_str(r#"{"body":null}"#).unwrap();
        let t = update(&conn, &t.id, &patch).unwrap();
        assert_eq!(t.body, None);
        assert_eq!(t.project.as_deref(), Some("cxventures"));
    }

    #[test]
    fn update_rejects_unknown_status() {
        let conn = test_conn();
        let t = seed(&conn, "x");
        let err = update(
            &conn,
            &t.id,
            &TaskPatch {
                status: Some("wat".into()),
                ..Default::default()
            },
        )
        .unwrap_err();
        assert!(matches!(err, AppError::Validation(_)));
    }

    #[test]
    fn complete_sets_completed_at_and_reopen_clears_it() {
        let conn = test_conn();
        let t = seed(&conn, "ship it");
        let done = complete(&conn, &t.id).unwrap();
        assert_eq!(done.status, "done");
        assert!(done.completed_at.is_some());

        let reopened = update(
            &conn,
            &t.id,
            &TaskPatch {
                status: Some("next".into()),
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(reopened.completed_at, None);
    }

    /// **Gotcha #23 regression.** A naive 2020/2999 fixture does NOT catch the
    /// lexicographic bug — `'2020…' < '2026…'` compares correctly even when
    /// broken. The fixture must share today's UTC date but be in the past.
    #[test]
    fn due_scan_fires_for_a_time_earlier_today_utc() {
        let conn = test_conn();
        let t = seed(&conn, "due earlier today");
        conn.execute(
            "UPDATE tasks SET due_at = date('now') || 'T00:00:00.001Z' WHERE id = ?1",
            params![t.id],
        )
        .unwrap();

        let due = list_due_for_reminder(&conn).unwrap();
        assert_eq!(
            due.len(),
            1,
            "a task due earlier today (UTC) must be due NOW, not at UTC midnight — \
             if this fails, a datetime() wrapper was dropped from the due scan"
        );

        // Prove the fixture actually exercises the bug: the raw byte-wise
        // comparison the wrapper protects against still reports "not due".
        let broken: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM tasks WHERE due_at <= datetime('now')",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(
            broken, 0,
            "fixture no longer reproduces the lexicographic bug — rewrite it"
        );
    }

    #[test]
    fn defer_scan_uses_the_same_wrapper() {
        let conn = test_conn();
        let t = seed(&conn, "deferred earlier today");
        conn.execute(
            "UPDATE tasks SET defer_until = date('now') || 'T00:00:00.001Z' WHERE id = ?1",
            params![t.id],
        )
        .unwrap();
        assert_eq!(list_undeferred(&conn).unwrap().len(), 1);
    }

    #[test]
    fn reminder_scan_skips_already_reminded_and_closed() {
        let conn = test_conn();
        let a = seed(&conn, "a");
        let b = seed(&conn, "b");
        for id in [&a.id, &b.id] {
            conn.execute(
                "UPDATE tasks SET due_at = date('now') || 'T00:00:00.001Z' WHERE id = ?1",
                params![id],
            )
            .unwrap();
        }
        mark_reminded(&conn, &a.id).unwrap();
        let due = list_due_for_reminder(&conn).unwrap();
        assert_eq!(due.len(), 1);
        assert_eq!(due[0].id, b.id);

        complete(&conn, &b.id).unwrap();
        assert!(list_due_for_reminder(&conn).unwrap().is_empty());
    }

    #[test]
    fn changing_due_date_rearms_the_reminder() {
        let conn = test_conn();
        let t = seed(&conn, "t");
        mark_reminded(&conn, &t.id).unwrap();
        let t = update(
            &conn,
            &t.id,
            &TaskPatch {
                due_at: Some(Some("2030-01-01T00:00:00.000Z".into())),
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(t.reminded_at, None);
    }

    #[test]
    fn today_view_includes_overdue_and_excludes_deferred() {
        let conn = test_conn();
        let overdue = seed(&conn, "overdue");
        conn.execute(
            "UPDATE tasks SET due_at = date('now') || 'T00:00:00.001Z' WHERE id = ?1",
            params![overdue.id],
        )
        .unwrap();

        let deferred = seed(&conn, "deferred");
        conn.execute(
            "UPDATE tasks SET due_at = date('now') || 'T00:00:00.001Z',
                              defer_until = '2099-01-01T00:00:00.000Z' WHERE id = ?1",
            params![deferred.id],
        )
        .unwrap();

        let far = seed(&conn, "far future");
        conn.execute(
            "UPDATE tasks SET due_at = '2099-06-01T00:00:00.000Z' WHERE id = ?1",
            params![far.id],
        )
        .unwrap();

        let today = list(
            &conn,
            &ListFilters {
                view: Some(View::Today),
                ..Default::default()
            },
        )
        .unwrap();
        let titles: Vec<_> = today.iter().map(|t| t.title.as_str()).collect();
        assert_eq!(titles, vec!["overdue"]);

        // "deferred" is due TODAY but deferred to 2099, so only Waiting lists it. "far future" has
        // a deadline and no hold, so it is in Open.
        let waiting = list(
            &conn,
            &ListFilters {
                view: Some(View::Waiting),
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(
            waiting.iter().map(|t| t.title.as_str()).collect::<Vec<_>>(),
            vec!["deferred"]
        );

        let open = list(
            &conn,
            &ListFilters {
                view: Some(View::Open),
                ..Default::default()
            },
        )
        .unwrap();
        let open: Vec<_> = open.iter().map(|t| t.title.as_str()).collect();
        assert!(
            open.contains(&"far future"),
            "a deadline is visible before the day it falls due: {open:?}"
        );
        assert!(!open.contains(&"deferred"), "a held row is not in Open: {open:?}");
    }

    /// Open is "not held". A future due date is a DEADLINE and does not hold
    /// anything back, so it stays in Open; a defer does, so it doesn't. All
    /// keeps showing everything open, because a project drill-down queries it.
    #[test]
    fn open_view_excludes_deferred_but_keeps_future_due() {
        let conn = test_conn();
        seed(&conn, "undated");

        let overdue = seed(&conn, "overdue");
        conn.execute(
            "UPDATE tasks SET due_at = date('now') || 'T00:00:00.001Z' WHERE id = ?1",
            params![overdue.id],
        )
        .unwrap();

        let deferred = seed(&conn, "deferred");
        conn.execute(
            "UPDATE tasks SET defer_until = '2099-01-01T00:00:00.000Z' WHERE id = ?1",
            params![deferred.id],
        )
        .unwrap();

        // Deferred earlier today = the defer has PASSED — actionable again.
        // The same-day fixture is what catches a missing datetime() wrapper
        // (invariant 1); a 2020 date would pass against the broken comparison.
        let undeferred = seed(&conn, "undeferred");
        conn.execute(
            "UPDATE tasks SET defer_until = date('now') || 'T00:00:00.001Z' WHERE id = ?1",
            params![undeferred.id],
        )
        .unwrap();

        let future_due = seed(&conn, "future due");
        conn.execute(
            "UPDATE tasks SET due_at = '2099-06-01T00:00:00.000Z' WHERE id = ?1",
            params![future_due.id],
        )
        .unwrap();

        let names = |view: View| -> Vec<String> {
            list(
                &conn,
                &ListFilters {
                    view: Some(view),
                    ..Default::default()
                },
            )
            .unwrap()
            .into_iter()
            .map(|t| t.title)
            .collect()
        };

        let open = names(View::Open);
        assert!(open.contains(&"undated".to_string()));
        assert!(open.contains(&"overdue".to_string()));
        assert!(open.contains(&"undeferred".to_string()), "a passed defer is actionable");
        assert!(!open.contains(&"deferred".to_string()), "deferred is held, not actionable");
        assert!(
            open.contains(&"future due".to_string()),
            "a due date is a deadline, not a hold — it must not hide the task"
        );

        let all = names(View::All);
        assert_eq!(all.len(), 5, "All keeps everything open: {all:?}");
    }

    /// Binaries, server and phone don't upgrade in lockstep, so `"upcoming"` must keep
    /// deserializing, to Waiting, not to an error a caller reads as "the Mac is down".
    #[test]
    fn the_retired_upcoming_spelling_still_deserializes_to_waiting() {
        assert_eq!(
            serde_json::from_str::<View>("\"upcoming\"").unwrap(),
            View::Waiting
        );
        // And Waiting still round-trips under its own name, which the alias
        // must not steal: serde serializes the variant, never the alias.
        assert_eq!(serde_json::to_string(&View::Waiting).unwrap(), "\"waiting\"");
    }

    /// `overdue` counts Today's rows whose due instant has passed, in either
    /// stored shape, and nothing undated or due far ahead.
    #[test]
    fn overdue_counts_only_past_due_rows_of_today() {
        let conn = test_conn();
        let iso = seed(&conn, "late, iso");
        let sqlite = seed(&conn, "late, sqlite shape");
        let ahead = seed(&conn, "due far ahead");
        let _undated = seed(&conn, "undated");
        conn.execute("UPDATE tasks SET due_at = '2020-01-01T09:00:00.000Z' WHERE id = ?1", params![iso.id]).unwrap();
        conn.execute("UPDATE tasks SET due_at = '2020-01-02 09:00:00' WHERE id = ?1", params![sqlite.id]).unwrap();
        conn.execute("UPDATE tasks SET due_at = '2099-01-01T09:00:00.000Z' WHERE id = ?1", params![ahead.id]).unwrap();
        let counts = view_counts(&conn).unwrap();
        assert_eq!(counts.overdue, 2);
        assert!(counts.today >= counts.overdue, "overdue is a subset of today");
    }

    /// The legacy `upcoming` count is a copy of `waiting`. iOS decodes it non-optionally, so it
    /// must be present and match.
    #[test]
    fn the_legacy_upcoming_count_mirrors_waiting() {
        let conn = test_conn();
        let deferred = seed(&conn, "deferred");
        conn.execute(
            "UPDATE tasks SET defer_until = '2099-01-01T00:00:00.000Z' WHERE id = ?1",
            params![deferred.id],
        )
        .unwrap();
        let future_due = seed(&conn, "future due");
        conn.execute(
            "UPDATE tasks SET due_at = '2099-06-01T00:00:00.000Z' WHERE id = ?1",
            params![future_due.id],
        )
        .unwrap();

        let counts = view_counts(&conn).unwrap();
        assert_eq!(counts.waiting, 1, "only the deferred row is held");
        assert_eq!(counts.upcoming, counts.waiting);

        let json = serde_json::to_value(&counts).unwrap();
        assert!(
            json.get("upcoming").is_some(),
            "the legacy key must stay on the wire: {json}"
        );
    }

    #[test]
    fn list_hides_subtasks_unless_asked() {
        let conn = test_conn();
        let parent = seed(&conn, "parent");
        create(
            &conn,
            &NewTask {
                title: "child".into(),
                parent_id: Some(parent.id.clone()),
                ..Default::default()
            },
        )
        .unwrap();

        let top = list(&conn, &ListFilters::default()).unwrap();
        assert_eq!(top.len(), 1);
        assert_eq!(list_children(&conn, &parent.id).unwrap().len(), 1);

        let all = list(
            &conn,
            &ListFilters {
                include_subtasks: Some(true),
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(all.len(), 2);
    }

    #[test]
    fn p0_sorts_above_p3_in_the_list() {
        let conn = test_conn();
        for (title, p) in [("lowest", 3), ("highest", 0), ("middle", 1)] {
            create(
                &conn,
                &NewTask {
                    title: title.into(),
                    priority: Some(p),
                    ..Default::default()
                },
            )
            .unwrap();
        }
        let titles: Vec<_> = list(&conn, &ListFilters::default())
            .unwrap()
            .iter()
            .map(|t| t.title.clone())
            .collect();
        assert_eq!(
            titles,
            vec!["highest", "middle", "lowest"],
            "P0 must come first — ORDER BY priority is ASC under the Meta convention"
        );
    }

    #[test]
    fn next_task_prefers_overdue_then_priority() {
        let conn = test_conn();
        create(
            &conn,
            &NewTask {
                title: "high priority, no due".into(),
                priority: Some(0), // P0
                ..Default::default()
            },
        )
        .unwrap();
        let overdue = create(
            &conn,
            &NewTask {
                title: "low priority but overdue".into(),
                priority: Some(2), // P2
                ..Default::default()
            },
        )
        .unwrap();
        conn.execute(
            "UPDATE tasks SET due_at = date('now') || 'T00:00:00.001Z' WHERE id = ?1",
            params![overdue.id],
        )
        .unwrap();

        let next = next_task(&conn, None).unwrap().unwrap();
        assert_eq!(next.title, "low priority but overdue");
    }

    #[test]
    fn next_task_skips_blocked_work() {
        let conn = test_conn();
        let blocked = create(
            &conn,
            &NewTask {
                title: "deploy".into(),
                priority: Some(0), // P0 — would otherwise win outright
                ..Default::default()
            },
        )
        .unwrap();
        let blocker = create(
            &conn,
            &NewTask {
                title: "fix the webhook".into(),
                priority: Some(3),
                ..Default::default()
            },
        )
        .unwrap();
        crate::db::deps::add(&conn, &blocked.id, &blocker.id).unwrap();

        let next = next_task(&conn, None).unwrap().unwrap();
        assert_eq!(
            next.title, "fix the webhook",
            "a blocked P0 must not be offered — you'd start it and immediately stall"
        );

        // Once the blocker closes, the P0 becomes actionable again.
        complete(&conn, &blocker.id).unwrap();
        assert_eq!(next_task(&conn, None).unwrap().unwrap().title, "deploy");
    }

    #[test]
    fn superseded_work_is_never_handed_out_as_next_or_background_work() {
        let conn = test_conn();
        let old = create(
            &conn,
            &NewTask {
                title: "old plan".into(),
                priority: Some(0),
                status: Some("queued".into()),
                bg_allowed: Some(true),
                repo_path: Some("/tmp".into()),
                ..Default::default()
            },
        )
        .unwrap();
        let replacement = create(
            &conn,
            &NewTask {
                title: "replacement".into(),
                priority: Some(2),
                ..Default::default()
            },
        )
        .unwrap();
        crate::db::comments::add(
            &conn,
            &old.id,
            crate::db::comments::AUTHOR_ME,
            "Ruled out: the old API cannot preserve ordering",
        )
        .unwrap();
        crate::db::relations::add(
            &conn,
            &replacement.id,
            &old.id,
            crate::db::relations::RelationKind::Supersedes,
        )
        .unwrap();

        assert_eq!(
            next_task(&conn, None).unwrap().unwrap().id,
            replacement.id,
            "the P0 older task must not outrank its replacement"
        );
        assert!(
            list_queued_for_background(&conn, &here(), 10).unwrap().is_empty(),
            "the runner list must exclude superseded work"
        );
        assert!(
            !claim_for_background(&conn, &here(), &old.id).unwrap(),
            "a stale runner must also lose the final claim"
        );
    }

    #[test]
    fn background_queue_skips_blocked_work() {
        let conn = test_conn();
        let t = create(
            &conn,
            &NewTask {
                title: "runnable".into(),
                status: Some("queued".into()),
                bg_allowed: Some(true),
                repo_path: Some("/tmp".into()),
                ..Default::default()
            },
        )
        .unwrap();
        let blocker = create(
            &conn,
            &NewTask {
                title: "blocker".into(),
                ..Default::default()
            },
        )
        .unwrap();
        crate::db::deps::add(&conn, &t.id, &blocker.id).unwrap();
        assert!(
            list_queued_for_background(&conn, &here(), 10).unwrap().is_empty(),
            "dispatching a blocked task burns a run to discover it can't proceed"
        );
        complete(&conn, &blocker.id).unwrap();
        assert_eq!(list_queued_for_background(&conn, &here(), 10).unwrap().len(), 1);
    }

    #[test]
    fn list_can_filter_by_tags_and_hide_blocked() {
        let conn = test_conn();
        let a = create(&conn, &NewTask { title: "a".into(), ..Default::default() }).unwrap();
        let b = create(&conn, &NewTask { title: "b".into(), ..Default::default() }).unwrap();
        crate::db::tags::attach(&conn, &a.id, "billable").unwrap();

        let tagged = list(
            &conn,
            &ListFilters {
                tags: Some(vec!["billable".into()]),
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(tagged.len(), 1);
        assert_eq!(tagged[0].id, a.id);

        // A tag nothing carries yields nothing, not everything.
        let none = list(
            &conn,
            &ListFilters {
                tags: Some(vec!["nonexistent".into()]),
                ..Default::default()
            },
        )
        .unwrap();
        assert!(none.is_empty());

        crate::db::deps::add(&conn, &a.id, &b.id).unwrap();
        let visible = list(
            &conn,
            &ListFilters {
                hide_blocked: Some(true),
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(visible.len(), 1);
        assert_eq!(visible[0].id, b.id, "the blocked task should be hidden");

        // Default keeps blocked tasks visible — you still want to see them.
        assert_eq!(list(&conn, &ListFilters::default()).unwrap().len(), 2);
    }

    #[test]
    fn next_task_skips_deferred_and_closed() {
        let conn = test_conn();
        let deferred = seed(&conn, "deferred");
        conn.execute(
            "UPDATE tasks SET defer_until = '2099-01-01T00:00:00.000Z' WHERE id = ?1",
            params![deferred.id],
        )
        .unwrap();
        assert!(next_task(&conn, None).unwrap().is_none());

        let open = seed(&conn, "open");
        assert_eq!(next_task(&conn, None).unwrap().unwrap().id, open.id);
        complete(&conn, &open.id).unwrap();
        assert!(next_task(&conn, None).unwrap().is_none());
    }

    /// The mirror of the blocked case: `in_review` is "done, awaiting a human",
    /// so it is not work to hand back — and skipping it must not hide the task
    /// underneath, which is the half a bare `is_none()` assertion would miss.
    #[test]
    fn next_task_skips_a_task_that_is_only_awaiting_review() {
        let conn = test_conn();
        let reviewing = seed(&conn, "awaiting review");
        conn.execute(
            "UPDATE tasks SET status = 'in_review' WHERE id = ?1",
            params![reviewing.id],
        )
        .unwrap();
        assert!(
            next_task(&conn, None).unwrap().is_none(),
            "a review-pending task is not work to pick up"
        );

        let open = seed(&conn, "open");
        assert_eq!(
            next_task(&conn, None).unwrap().unwrap().id,
            open.id,
            "skipping the review-pending task must surface the one behind it"
        );
    }

    #[test]
    fn next_task_can_scope_to_a_project() {
        let conn = test_conn();
        create(
            &conn,
            &NewTask {
                title: "cxv work".into(),
                project: Some("cxventures".into()),
                priority: Some(2),
                ..Default::default()
            },
        )
        .unwrap();
        create(
            &conn,
            &NewTask {
                title: "music".into(),
                project: Some("chrisx".into()),
                priority: Some(0),
                ..Default::default()
            },
        )
        .unwrap();
        let next = next_task(&conn, Some("cxventures")).unwrap().unwrap();
        assert_eq!(next.title, "cxv work");
    }

    #[test]
    fn background_queue_requires_opt_in_and_repo_path() {
        let conn = test_conn();
        // queued but not bg_allowed
        let a = create(
            &conn,
            &NewTask {
                title: "no opt-in".into(),
                status: Some("queued".into()),
                repo_path: Some("/tmp/repo".into()),
                ..Default::default()
            },
        )
        .unwrap();
        // queued + bg_allowed but no repo_path
        create(
            &conn,
            &NewTask {
                title: "no repo".into(),
                status: Some("queued".into()),
                bg_allowed: Some(true),
                ..Default::default()
            },
        )
        .unwrap();
        // the real one
        let c = create(
            &conn,
            &NewTask {
                title: "runnable".into(),
                status: Some("queued".into()),
                bg_allowed: Some(true),
                repo_path: Some("/tmp/repo".into()),
                ..Default::default()
            },
        )
        .unwrap();

        let queued = list_queued_for_background(&conn, &here(), 10).unwrap();
        assert_eq!(queued.len(), 1);
        assert_eq!(queued[0].id, c.id);
        assert_ne!(queued[0].id, a.id);
    }

    #[test]
    fn claim_for_background_is_single_winner() {
        let conn = test_conn();
        let t = create(
            &conn,
            &NewTask {
                title: "runnable".into(),
                status: Some("queued".into()),
                bg_allowed: Some(true),
                repo_path: Some("/tmp/repo".into()),
                ..Default::default()
            },
        )
        .unwrap();
        assert!(claim_for_background(&conn, &here(), &t.id).unwrap());
        assert!(
            !claim_for_background(&conn, &here(), &t.id).unwrap(),
            "a second claim must lose — this is the double-dispatch guard"
        );
    }

    #[test]
    fn view_counts_and_projects() {
        let conn = test_conn();
        create(
            &conn,
            &NewTask {
                title: "a".into(),
                project: Some("cxventures".into()),
                ..Default::default()
            },
        )
        .unwrap();
        create(
            &conn,
            &NewTask {
                title: "b".into(),
                project: Some("cxventures".into()),
                status: Some("in_review".into()),
                ..Default::default()
            },
        )
        .unwrap();
        create(
            &conn,
            &NewTask {
                title: "c".into(),
                ..Default::default()
            },
        )
        .unwrap();

        let counts = view_counts(&conn).unwrap();
        assert_eq!(
            counts.inbox, 1,
            "'a' carries a project, so it is filed and off the Inbox; 'b' is in \
             review; only 'c' is left to file"
        );
        assert_eq!(counts.in_review, 1);

        let projects = list_projects(&conn).unwrap();
        assert_eq!(projects.len(), 1);
        assert_eq!(projects[0].project, "cxventures");
        assert_eq!(projects[0].open_count, 2);
    }

    /// The Inbox view is every UNSCHEDULED open task, so `inbox` and `todo` must sit in it
    /// identically. Nothing else, including [`next_task`], tells them apart.
    #[test]
    fn the_inbox_view_holds_unscheduled_work_whatever_its_status() {
        let conn = test_conn();
        let mk = |t: NewTask| {
            create(&conn, &t).unwrap();
        };

        mk(NewTask {
            title: "captured".into(), // defaults to `inbox`
            ..Default::default()
        });
        mk(NewTask {
            title: "triaged".into(),
            status: Some("todo".into()),
            ..Default::default()
        });

        // Scheduled, held, in flight, and closed all belong elsewhere. A
        // written hold (v27) leaves Inbox exactly as a defer date does — both
        // are "not yet", and Waiting is where "not yet" lives.
        mk(NewTask {
            title: "waiting".into(),
            status: Some("todo".into()),
            blocked_reason: Some("client hasn't sent the key".into()),
            ..Default::default()
        });
        mk(NewTask {
            title: "dated".into(),
            status: Some("todo".into()),
            due_at: Some("2030-01-01T00:00:00.000Z".into()),
            ..Default::default()
        });
        mk(NewTask {
            title: "deferred".into(),
            status: Some("todo".into()),
            defer_until: Some("2030-01-01T00:00:00.000Z".into()),
            ..Default::default()
        });
        mk(NewTask {
            title: "running".into(),
            status: Some("in_progress".into()),
            ..Default::default()
        });
        mk(NewTask {
            title: "finished".into(),
            status: Some("done".into()),
            ..Default::default()
        });

        let mut titles: Vec<String> = list(
            &conn,
            &ListFilters {
                view: Some(View::Inbox),
                ..Default::default()
            },
        )
        .unwrap()
        .into_iter()
        .map(|t| t.title)
        .collect();
        titles.sort();
        assert_eq!(titles, vec!["captured", "triaged"]);
    }

    ///  *The Inbox is what is left to file, and its badge is its length.** A project, a view-level
    /// *section or a date takes a task out; filed rows stay reachable from Open.
    #[test]
    fn the_inbox_is_what_is_left_to_file_and_its_badge_is_its_length() {
        let conn = test_conn();
        let mk = |title: &str, project: Option<&str>| {
            create(
                &conn,
                &NewTask {
                    title: title.into(),
                    project: project.map(Into::into),
                    status: Some("todo".into()),
                    ..Default::default()
                },
            )
            .unwrap()
        };
        mk("filed in a project", Some("cxtasks"));
        let sectioned = mk("filed in a view section", None);
        let stray = mk("pointing at a project's section", None);
        mk("loose", None);

        let personal = crate::db::projects::create_section(&conn, None, "Personal").unwrap();
        crate::db::projects::move_task_to_section(&conn, &sectioned.id, Some(&personal.id)).unwrap();
        // A project-less row whose section belongs to a PROJECT has no home it
        // can be seen under, so it must stay in the Inbox rather than vanish.
        let phase = crate::db::projects::create_section(&conn, Some("cxtasks"), "phase 1").unwrap();
        crate::db::projects::move_task_to_section(&conn, &stray.id, Some(&phase.id)).unwrap();

        let titles_in = |view: View| -> Vec<String> {
            let mut t: Vec<String> = list(
                &conn,
                &ListFilters { view: Some(view), ..Default::default() },
            )
            .unwrap()
            .into_iter()
            .map(|t| t.title)
            .collect();
            t.sort();
            t
        };

        let inbox = titles_in(View::Inbox);
        assert_eq!(inbox, vec!["loose", "pointing at a project's section"]);
        assert_eq!(view_counts(&conn).unwrap().inbox, inbox.len() as i64, "badge = list");

        // Leaving the Inbox is not leaving the app: both filed rows are
        // actionable, so Open still lists them.
        let open = titles_in(View::Open);
        assert!(open.contains(&"filed in a project".to_string()));
        assert!(open.contains(&"filed in a view section".to_string()));
    }
}

#[cfg(test)]
mod monitor_view_tests {
    //! A monitor is standing infrastructure, not a todo: it never sits in the
    //! Inbox, a fired one is on Today, and the Monitors view lists every one.

    use super::*;
    use crate::db::schema::test_conn;

    fn monitor(conn: &Connection, title: &str, state: &str, status: &str) -> Task {
        let t = create(conn, &NewTask { title: title.into(), ..Default::default() }).unwrap();
        conn.execute(
            "UPDATE tasks SET tripwire = 'script:x', tripwire_on_trip = 'monitor', \
             tripwire_state = ?2, status = ?3 WHERE id = ?1",
            params![t.id, state, status],
        )
        .unwrap();
        get(conn, &t.id).unwrap().unwrap()
    }

    fn titles(conn: &Connection, v: View) -> Vec<String> {
        let mut t: Vec<String> = list(conn, &ListFilters { view: Some(v), ..Default::default() })
            .unwrap()
            .into_iter()
            .map(|t| t.title)
            .collect();
        t.sort();
        t
    }

    #[test]
    fn monitors_leave_the_inbox_fired_ones_go_to_today_and_all_have_a_view() {
        let conn = test_conn();
        create(&conn, &NewTask { title: "loose todo".into(), ..Default::default() }).unwrap();
        monitor(&conn, "fired", "tripped", "todo");
        monitor(&conn, "broken", "error", "todo");
        let quiet = monitor(&conn, "quiet", "armed", "todo");
        monitor(&conn, "handled", "armed", "done");
        // A section must not lift a quiet monitor above the fired ones.
        let personal = crate::db::projects::create_section(&conn, None, "Personal").unwrap();
        crate::db::projects::move_task_to_section(&conn, &quiet.id, Some(&personal.id)).unwrap();
        // A one-time tripwire that tripped is surfaced work, not a monitor: it
        // goes to Today with the fired monitors, and leaves the Inbox.
        let one_shot = create(&conn, &NewTask { title: "one-shot".into(), ..Default::default() }).unwrap();
        conn.execute(
            "UPDATE tasks SET tripwire = 'script:x', tripwire_state = 'tripped' WHERE id = ?1",
            params![one_shot.id],
        )
        .unwrap();

        assert_eq!(titles(&conn, View::Inbox), vec!["loose todo"]);
        assert_eq!(titles(&conn, View::Today), vec!["broken", "fired", "one-shot"]);
        assert_eq!(titles(&conn, View::Monitors), vec!["broken", "fired", "handled", "quiet"]);

        // Fired first: the armed-sinks rule orders the view without a special case.
        let order: Vec<String> = list(&conn, &ListFilters { view: Some(View::Monitors), ..Default::default() })
            .unwrap()
            .into_iter()
            .map(|t| t.title)
            .collect();
        assert!(order[..2].iter().all(|t| t == "fired" || t == "broken"), "{order:?}");

        let counts = view_counts(&conn).unwrap();
        assert_eq!(counts.monitors, 2, "badge = fired monitors, not the view's length");
        assert_eq!(counts.inbox, 1);
        assert_eq!(counts.today, 3);
    }
}

#[cfg(test)]
mod waiting_and_decision_tests {
    //! The Waiting view, the `decision` tag and the people facet are conventions on existing tables
    //! (invariant 29); this pins the behaviour each changes.

    use super::*;
    use crate::db::schema::test_conn;

    fn titled(conn: &Connection, title: &str) -> Task {
        create(conn, &NewTask { title: title.into(), ..Default::default() }).unwrap()
    }

    fn titles(tasks: &[Task]) -> Vec<&str> {
        tasks.iter().map(|t| t.title.as_str()).collect()
    }

    fn view(conn: &Connection, v: View) -> Vec<Task> {
        list(conn, &ListFilters { view: Some(v), ..Default::default() }).unwrap()
    }

    #[test]
    fn waiting_view_holds_every_kind_of_held_back_task_and_nothing_else() {
        let conn = test_conn();
        // Created in this order so the oldest-first ordering is checkable.
        let deferred = titled(&conn, "deferred");
        let armed = titled(&conn, "armed");
        let blocked_status = titled(&conn, "blocked status");
        let behind = titled(&conn, "behind another task");
        let blocker = titled(&conn, "the blocker");
        let _plain = titled(&conn, "plain");
        let _due_later = create(
            &conn,
            &NewTask {
                title: "due later".into(),
                due_at: Some("2099-01-01T12:00:00.000Z".into()),
                ..Default::default()
            },
        )
        .unwrap();

        conn.execute(
            "UPDATE tasks SET defer_until = '2099-01-01T00:00:00.000Z' WHERE id = ?1",
            [&deferred.id],
        )
        .unwrap();
        conn.execute(
            "UPDATE tasks SET tripwire = 'script:x', tripwire_state = 'armed' WHERE id = ?1",
            [&armed.id],
        )
        .unwrap();
        conn.execute(
            "UPDATE tasks SET blocked_reason = 'paperwork' WHERE id = ?1",
            [&blocked_status.id],
        )
        .unwrap();
        crate::db::deps::add(&conn, &behind.id, &blocker.id).unwrap();

        let waiting = view(&conn, View::Waiting);
        assert_eq!(
            titles(&waiting),
            vec!["deferred", "armed", "blocked status", "behind another task"],
            "the four held-back kinds, oldest first; planned and plain work stay out"
        );

        // Closing the blocker releases the task it held — deps' rule, not a
        // second one.
        update(&conn, &blocker.id, &TaskPatch { status: Some("done".into()), ..Default::default() })
            .unwrap();
        assert_eq!(
            titles(&view(&conn, View::Waiting)),
            vec!["deferred", "armed", "blocked status"]
        );
        assert_eq!(view_counts(&conn).unwrap().waiting, 3);
    }

    #[test]
    fn waiting_facet_shares_the_view_predicate_in_both_directions() {
        let conn = test_conn();
        let held = titled(&conn, "held");
        let _free = titled(&conn, "free");
        conn.execute(
            "UPDATE tasks SET defer_until = '2099-01-01T00:00:00.000Z' WHERE id = ?1",
            [&held.id],
        )
        .unwrap();
        // `*` is the whole predicate. The FALSE direction catches the three-valued-logic trap
        // `TRIPWIRE_ARMED`'s COALESCE exists for: `tripwire_state` is NULL here, so a
        // non-NULL-safe negation returns nothing. Keep it.
        let spec = |waiting: bool| crate::db::search::FilterSpec {
            waiting: waiting.then(|| vec!["*".to_string()]),
            exclude_waiting: (!waiting).then(|| vec!["*".to_string()]),
            ..Default::default()
        };
        assert_eq!(titles(&crate::db::search::filtered(&conn, &spec(true)).unwrap()), vec!["held"]);
        assert_eq!(titles(&crate::db::search::filtered(&conn, &spec(false)).unwrap()), vec!["free"]);

        // And each KIND names exactly the badge it is spelled after.
        let kind = |k: &str| crate::db::search::FilterSpec {
            waiting: Some(vec![k.to_string()]),
            ..Default::default()
        };
        assert_eq!(titles(&crate::db::search::filtered(&conn, &kind("deferred")).unwrap()), vec!["held"]);
        assert!(crate::db::search::filtered(&conn, &kind("tripwire")).unwrap().is_empty());
        assert!(crate::db::search::filtered(&conn, &kind("nonsense")).is_err(), "an unknown kind is loud");
    }

    #[test]
    fn a_decision_is_on_today_and_off_inbox_and_never_handed_to_an_agent() {
        let conn = test_conn();
        let work = create(
            &conn,
            &NewTask { title: "work".into(), priority: Some(2), ..Default::default() },
        )
        .unwrap();
        let decision = create(
            &conn,
            &NewTask { title: "decide".into(), priority: Some(0), ..Default::default() },
        )
        .unwrap();
        crate::db::tags::attach(&conn, &decision.id, DECISION_TAG).unwrap();

        assert_eq!(titles(&view(&conn, View::Today)), vec!["decide"], "undated, but on Today");
        assert_eq!(titles(&view(&conn, View::Inbox)), vec!["work"], "and off Inbox, so it is not two rows");
        assert_eq!(titles(&view(&conn, View::Open)), vec!["decide", "work"], "still actionable — by Chris");

        // P0, and still not what an agent gets.
        assert_eq!(next_task(&conn, None).unwrap().unwrap().id, work.id);
        assert_eq!(titles(&open_decisions(&conn).unwrap()), vec!["decide"]);

        // Deferring it takes it off Today and out of open_decisions, like anything else.
        conn.execute(
            "UPDATE tasks SET defer_until = '2099-01-01T00:00:00.000Z' WHERE id = ?1",
            [&decision.id],
        )
        .unwrap();
        assert!(view(&conn, View::Today).is_empty());
        assert!(open_decisions(&conn).unwrap().is_empty());

        // A decision filed as a SUBTASK (an agent's follow-up) reaches Today
        // too — and only Today; Open keeps a subtask under its parent.
        let nested = create(
            &conn,
            &NewTask {
                title: "nested decision".into(),
                parent_id: Some(work.id.clone()),
                ..Default::default()
            },
        )
        .unwrap();
        crate::db::tags::attach(&conn, &nested.id, DECISION_TAG).unwrap();
        assert_eq!(titles(&view(&conn, View::Today)), vec!["nested decision"]);
        assert_eq!(titles(&view(&conn, View::Open)), vec!["work"]);
        assert_eq!(titles(&open_decisions(&conn).unwrap()), vec!["nested decision"]);
    }

    #[test]
    fn the_runner_drain_skips_a_decision_even_when_it_is_queued() {
        let conn = test_conn();
        let cap = crate::routing::HostCapability::declared_for_this_host();
        let repo = std::env::temp_dir().to_string_lossy().to_string();
        let mut queued = |title: &str| {
            let t = create(
                &conn,
                &NewTask {
                    title: title.into(),
                    repo_path: Some(repo.clone()),
                    bg_allowed: Some(true),
                    ..Default::default()
                },
            )
            .unwrap();
            conn.execute("UPDATE tasks SET status = 'queued' WHERE id = ?1", [&t.id]).unwrap();
            t
        };
        let work = queued("work");
        let decision = queued("decide");
        crate::db::tags::attach(&conn, &decision.id, DECISION_TAG).unwrap();

        let listed = list_queued_for_background(&conn, &cap, 10).unwrap();
        assert_eq!(titles(&listed), vec!["work"]);
        assert!(!claim_for_background(&conn, &cap, &decision.id).unwrap());
        assert!(claim_for_background(&conn, &cap, &work.id).unwrap());
    }

    #[test]
    fn people_are_at_tags_and_the_facet_ors_them() {
        let conn = test_conn();
        let sam = titled(&conn, "follow up with Sam");
        let dana = titled(&conn, "ask Dana");
        let _nobody = titled(&conn, "refactor");
        crate::db::tags::attach(&conn, &sam.id, "@Sam").unwrap();
        crate::db::tags::attach(&conn, &dana.id, "@dana").unwrap();
        assert!(crate::db::tags::has(&conn, &sam.id, "@sam").unwrap(), "normalized to lowercase");
        assert!(crate::db::tags::upsert(&conn, "@", None).is_err(), "a bare @ is not a person");

        let people = |names: &[&str]| crate::db::search::FilterSpec {
            people: Some(names.iter().map(|s| s.to_string()).collect()),
            ..Default::default()
        };
        let got = |spec| {
            let mut t = titles(&crate::db::search::filtered(&conn, &spec).unwrap())
                .into_iter()
                .map(str::to_string)
                .collect::<Vec<_>>();
            t.sort();
            t
        };
        assert_eq!(got(people(&["sam"])), vec!["follow up with Sam"], "with or without the @");
        assert_eq!(got(people(&["@sam", "dana"])), vec!["ask Dana", "follow up with Sam"], "OR, not AND");
        assert_eq!(got(people(&["*"])), vec!["ask Dana", "follow up with Sam"], "any person at all");
        assert!(got(people(&["nobody"])).is_empty());
    }
}

#[cfg(test)]
mod auto_archive_tests {
    use super::*;
    use crate::db::schema::test_conn;
    use crate::routing::HostCapability;

    fn mine() -> HostCapability {
        HostCapability::local_default("mini".into(), "Mac mini".into())
    }

    fn retiring(conn: &Connection, title: &str, archive_at: &str) -> Task {
        create(
            conn,
            &NewTask {
                title: title.into(),
                archive_at: Some(archive_at.into()),
                ..Default::default()
            },
        )
        .unwrap()
    }

    fn is_archived(conn: &Connection, id: &str) -> bool {
        get(conn, id).unwrap().unwrap().archived_at.is_some()
    }

    fn runner_comments(conn: &Connection, id: &str) -> Vec<String> {
        crate::db::comments::for_task(conn, id)
            .unwrap()
            .into_iter()
            .filter(|c| c.author == crate::db::comments::AUTHOR_RUNNER)
            .map(|c| c.body)
            .collect()
    }

    #[test]
    fn a_passed_retire_date_archives_and_a_future_one_does_not() {
        let conn = test_conn();
        let past = retiring(&conn, "quiet watch", "2026-01-01T00:00:00.000Z");
        let future = retiring(&conn, "still running", "2999-01-01T00:00:00.000Z");
        let plain = create(&conn, &NewTask { title: "no date".into(), ..Default::default() }).unwrap();

        let out = auto_archive_due(&conn, &mine()).unwrap();
        assert_eq!(out.archived, vec![past.id.clone()]);
        assert!(out.held.is_empty());
        assert!(is_archived(&conn, &past.id));
        assert!(!is_archived(&conn, &future.id));
        assert!(!is_archived(&conn, &plain.id));
        let notes = runner_comments(&conn, &past.id);
        assert_eq!(notes.len(), 1);
        assert!(notes[0].starts_with("Auto-archived"), "{notes:?}");

        // Idempotent: an archived task is not LIVE, so the next tick is a no-op.
        assert_eq!(auto_archive_due(&conn, &mine()).unwrap(), AutoArchive::default());
    }

    #[test]
    fn a_tripped_watch_is_held_with_one_comment_then_archived_once_rearmed() {
        let conn = test_conn();
        let t = retiring(&conn, "watch", "2026-01-01T00:00:00.000Z");
        conn.execute("UPDATE tasks SET tripwire_state = 'tripped' WHERE id = ?1", [&t.id]).unwrap();

        for _ in 0..3 {
            let out = auto_archive_due(&conn, &mine()).unwrap();
            assert_eq!(out.held, vec![t.id.clone()]);
            assert!(out.archived.is_empty());
        }
        assert!(!is_archived(&conn, &t.id), "a fired watch must stay visible");
        let notes = runner_comments(&conn, &t.id);
        assert_eq!(notes.len(), 1, "told once, not every tick: {notes:?}");
        assert!(notes[0].contains("tripwire has fired"), "{notes:?}");

        conn.execute("UPDATE tasks SET tripwire_state = 'armed' WHERE id = ?1", [&t.id]).unwrap();
        assert_eq!(auto_archive_due(&conn, &mine()).unwrap().archived, vec![t.id.clone()]);
        assert!(is_archived(&conn, &t.id));
    }

    #[test]
    fn review_decisions_and_live_runs_hold_but_done_does_not() {
        let conn = test_conn();
        let review = retiring(&conn, "review me", "2026-01-01T00:00:00.000Z");
        update(&conn, &review.id, &TaskPatch { status: Some("in_review".into()), ..Default::default() })
            .unwrap();
        let busy = retiring(&conn, "busy", "2026-01-01T00:00:00.000Z");
        conn.execute(
            "INSERT INTO task_runs (id, task_id, mode, status) VALUES ('r1', ?1, 'background', 'running')",
            [&busy.id],
        )
        .unwrap();
        let finished = retiring(&conn, "finished", "2026-01-01T00:00:00.000Z");
        update(&conn, &finished.id, &TaskPatch { status: Some("done".into()), ..Default::default() })
            .unwrap();

        let out = auto_archive_due(&conn, &mine()).unwrap();
        assert_eq!(out.archived, vec![finished.id.clone()]);
        let mut held = out.held.clone();
        held.sort();
        let mut want = vec![review.id.clone(), busy.id.clone()];
        want.sort();
        assert_eq!(held, want);
        assert!(runner_comments(&conn, &review.id)[0].contains("waiting for review"));
        assert!(runner_comments(&conn, &busy.id)[0].contains("run is in progress"));
    }

    #[test]
    fn an_open_decision_is_held_and_archives_once_decided() {
        let conn = test_conn();
        let t = retiring(&conn, "pick a vendor", "2026-01-01T00:00:00.000Z");
        crate::db::tags::set_for_task(&conn, &t.id, &[DECISION_TAG.to_string()]).unwrap();

        let out = auto_archive_due(&conn, &mine()).unwrap();
        assert_eq!(out.held, vec![t.id.clone()]);
        assert!(out.archived.is_empty());
        assert!(!is_archived(&conn, &t.id), "an open decision must stay in front of Chris");
        assert!(runner_comments(&conn, &t.id)[0].contains("open decision"));

        // Deciding it (done) clears the hold; the tag alone no longer keeps it.
        update(&conn, &t.id, &TaskPatch { status: Some("done".into()), ..Default::default() })
            .unwrap();
        assert_eq!(auto_archive_due(&conn, &mine()).unwrap().archived, vec![t.id.clone()]);
        assert!(is_archived(&conn, &t.id));
    }

    #[test]
    fn only_the_host_the_task_belongs_to_archives_it() {
        let conn = test_conn();
        let t = create(
            &conn,
            &NewTask {
                title: "laptop's".into(),
                archive_at: Some("2026-01-01T00:00:00.000Z".into()),
                run_on: Some("laptop".into()),
                ..Default::default()
            },
        )
        .unwrap();
        let unassigned = retiring(&conn, "default host's", "2026-01-01T00:00:00.000Z");

        let mut laptop = HostCapability::local_default("laptop".into(), "laptop".into());
        laptop.takes_unassigned = false;

        assert_eq!(auto_archive_due(&conn, &mine()).unwrap().archived, vec![unassigned.id.clone()]);
        assert!(!is_archived(&conn, &t.id), "the mini must not act on the laptop's task");
        assert_eq!(auto_archive_due(&conn, &laptop).unwrap().archived, vec![t.id.clone()]);
    }

    #[test]
    fn the_patch_sets_and_clears_the_retire_date() {
        let conn = test_conn();
        let t = create(&conn, &NewTask { title: "x".into(), ..Default::default() }).unwrap();
        let set = update(
            &conn,
            &t.id,
            &TaskPatch { archive_at: Some(Some("2026-11-22T17:00:00.000Z".into())), ..Default::default() },
        )
        .unwrap();
        assert_eq!(set.archive_at.as_deref(), Some("2026-11-22T17:00:00.000Z"));
        let cleared =
            update(&conn, &t.id, &TaskPatch { archive_at: Some(None), ..Default::default() }).unwrap();
        assert_eq!(cleared.archive_at, None);
    }
}
