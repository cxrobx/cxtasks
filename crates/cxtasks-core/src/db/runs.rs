//! Execution history — one `task_runs` row per dispatch, foreground or
//! background. The row is written at spawn time so a crashed run is still
//! visible (as `running`) rather than vanishing.
//!
//! **`running` means a background run this machine is currently executing, and
//! nothing else.** Two rules keep that true, and both exist because the state
//! used to be reachable with no way out of it:
//!
//! * A **foreground** dispatch is terminal the moment it is recorded
//!   ([`FOREGROUND_STATUS`]). The app opens a Ghostty session and then has zero
//!   visibility into it — it cannot report progress, cannot kill it and cannot
//!   learn the outcome — so claiming `running` was a claim it had no way to
//!   back up or ever retract. Nothing in the codebase called [`finish`] for a
//!   foreground run, which is not a bug that was introduced so much as one that
//!   could not not happen.
//! * A **background** run that outlives what the wall-clock guard permits is
//!   swept to [`STATUS_ABANDONED`] by [`sweep_abandoned`]. That one is not
//!   cosmetic: [`count_running_background`] feeds `runner::gate`, so a row
//!   stranded by a crash holds a concurrency slot **forever** and, at the
//!   default `max_concurrent = 2`, two of them stop the runner permanently
//!   with no recovery short of hand-editing SQLite.

use crate::error::AppError;
use crate::executor::BackgroundExecutor;
use crate::intent::BackgroundIntent;
use rusqlite::{params, Connection, OptionalExtension, Row};
use serde::{Deserialize, Serialize};

/// `timeout`, `budget_stopped` and `turns_exhausted` are our guards stopping a working run,
/// deliberately not `failed`, which needs different advice.
pub const RUN_STATUSES: [&str; 14] = [
    "requested",
    "running",
    "ready_for_review",
    "needs_action",
    "unverified",
    "succeeded",
    "failed",
    "cancelled",
    "timeout",
    "budget_stopped",
    "turns_exhausted",
    "dispatched",
    "abandoned",
    "discarded",
];

/// What a foreground dispatch records: a session was opened, full stop.
///
/// Terminal at spawn. See the module note — the alternative is a `running` row
/// that nothing on this machine is able to close.
pub const FOREGROUND_STATUS: &str = "dispatched";

/// A run whose process vanished without an outcome, usually because the runner died (gotcha #4).
/// Not `failed` (work may be fine) or `timeout` (our guard didn't fire).
pub const STATUS_ABANDONED: &str = "abandoned";

/// An interactive session requested from another device, not yet opened by `host`. The only
/// non-terminal FOREGROUND status, not `running` so sweep, gate and cancel ignore it (invariant
/// 20).
/// Leaves once, to `dispatched` ([`claim_session`]) or `failed` ([`expire_session_requests`]).
pub const STATUS_REQUESTED: &str = "requested";

/// How long a request may wait for its machine. Past this the machine will not
/// open it, so a tap can never turn into a session hours later.
pub const SESSION_REQUEST_MINUTES: i64 = 15;

/// Longer than [`SESSION_REQUEST_MINUTES`] by over a sync interval, or another machine's "failed"
/// could beat a session the target really opened (invariant 32).
pub const SESSION_REQUEST_FOREIGN_MINUTES: i64 = 30;

pub fn is_terminal(status: &str) -> bool {
    status != "running"
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TaskRun {
    pub id: String,
    pub task_id: String,
    /// `foreground` | `background`
    pub mode: String,
    pub status: String,
    pub started_at: String,
    pub finished_at: Option<String>,
    pub session_id: Option<String>,
    pub exit_code: Option<i64>,
    pub result_text: Option<String>,
    pub output_tokens: Option<i64>,
    pub scratch_dir: Option<String>,
    pub input_tokens: Option<i64>,
    pub cache_read_tokens: Option<i64>,
    pub cache_write_tokens: Option<i64>,
    pub model: Option<String>,
    /// Recorded on the run since a task's executor can change later and rewrite history. Foreground
    /// runs are always Claude.
    pub executor: BackgroundExecutor,
    /// Recorded on the run because `runner::finish_run` resets `bg_intent`;
    /// `dispatch::history_block` needs it to label critiques.
    pub intent: BackgroundIntent,
    /// The wall clock this run STARTED with (`runner::timeout_for`); None for foreground or
    /// pre-v18. [`sweep_abandoned`] uses it, not the task's, which can change mid-run and reclaim a
    /// healthy run.
    pub timeout_minutes: Option<i64>,
    /// `None` means pre-v20, from the only machine there was; meaningful, so v20 backfills nothing
    /// (`schema::create_tables_v20`).
    pub host: Option<String>,
    /// Last liveness beat. Age can't judge a remote run, so `None` on a foreign row means "cannot
    /// tell": the sweep must leave it.
    pub heartbeat_at: Option<String>,
}

impl TaskRun {
    /// Everything that counts against the rate limit. `output_tokens` alone is
    /// off by ~99%: a measured run emitting 4 output tokens touched 56,349.
    pub fn total_tokens(&self) -> i64 {
        self.input_tokens.unwrap_or(0)
            + self.cache_read_tokens.unwrap_or(0)
            + self.cache_write_tokens.unwrap_or(0)
            + self.output_tokens.unwrap_or(0)
    }
}

/// **Index-positional, paired with [`row_to_run`].** A new column goes on the
/// END of both lists — inserting one in the middle silently shifts every
/// `row.get(n)` after it onto the wrong field.
///
/// [`recent_with_tasks`] appends joined `tasks` columns AFTER this list, but
/// reads them **by alias**, not by absolute index — so growing `COLUMNS` no
/// longer shifts them. It used to, and the failure was wrong-column *data*
/// rather than a compile error: a run's title reading as its project. Keep the
/// `AS` aliases in that query and this stays safe.
const COLUMNS: &str = "id, task_id, mode, status, started_at, finished_at, session_id, \
     exit_code, result_text, output_tokens, scratch_dir, input_tokens, \
     cache_read_tokens, cache_write_tokens, model, executor, intent, timeout_minutes, \
     host, heartbeat_at";

fn row_to_run(row: &Row) -> rusqlite::Result<TaskRun> {
    Ok(TaskRun {
        id: row.get(0)?,
        task_id: row.get(1)?,
        mode: row.get(2)?,
        status: row.get(3)?,
        started_at: row.get(4)?,
        finished_at: row.get(5)?,
        session_id: row.get(6)?,
        exit_code: row.get(7)?,
        result_text: row.get(8)?,
        output_tokens: row.get(9)?,
        scratch_dir: row.get(10)?,
        input_tokens: row.get(11)?,
        cache_read_tokens: row.get(12)?,
        cache_write_tokens: row.get(13)?,
        model: row.get(14)?,
        executor: BackgroundExecutor::from_db(&row.get::<_, String>(15)?),
        intent: BackgroundIntent::from_db(&row.get::<_, String>(16)?),
        timeout_minutes: row.get(17)?,
        host: row.get(18)?,
        heartbeat_at: row.get(19)?,
    })
}

/// Record a dispatch. Returns the new run id.
pub fn start(
    conn: &Connection,
    task_id: &str,
    mode: &str,
    scratch_dir: Option<&str>,
    executor: BackgroundExecutor,
    intent: BackgroundIntent,
    timeout_minutes: Option<i64>,
) -> Result<TaskRun, AppError> {
    if mode != "foreground" && mode != "background" {
        return Err(AppError::Validation(format!(
            "mode must be foreground|background, got '{mode}'"
        )));
    }
    let id = uuid::Uuid::new_v4().to_string();
    // Seed the heartbeat at insert, or a run dying early stays NULL and strands its slot (foreign
    // rows without one are never reclaimed).
    conn.execute(
        "INSERT INTO task_runs (id, task_id, mode, status, scratch_dir, executor, intent,
                                timeout_minutes, host, heartbeat_at)
         VALUES (?1, ?2, ?3, 'running', ?4, ?5, ?6, ?7, ?8, datetime('now'))",
        params![
            id,
            task_id,
            mode,
            scratch_dir,
            executor,
            intent,
            timeout_minutes,
            crate::host::host_id()
        ],
    )?;
    get(conn, &id)?.ok_or_else(|| AppError::NotFound("run vanished after insert".into()))
}

#[derive(Debug, Clone, Default)]
pub struct RunOutcome {
    /// Which agent produced this. Not written back to the row — `executor` is
    /// set at [`start`] and a finished run must not be able to rewrite who ran
    /// it — but carried here so the completion notification can name the agent.
    pub executor: BackgroundExecutor,
    /// Why a guard stopped the run, as a clause after "Background run". Not persisted; lets
    /// `runner::after_run_patch` put the reason in `blocked_reason`.
    pub stop_detail: Option<String>,
    pub status: String,
    pub exit_code: Option<i64>,
    pub result_text: Option<String>,
    pub output_tokens: Option<i64>,
    pub session_id: Option<String>,
    pub input_tokens: Option<i64>,
    pub cache_read_tokens: Option<i64>,
    pub cache_write_tokens: Option<i64>,
    pub model: Option<String>,
}

impl RunOutcome {
    /// A run that never got off the ground, with the reason as its text.
    pub fn default_failed(executor: BackgroundExecutor, reason: String) -> Self {
        Self {
            status: "failed".into(),
            result_text: Some(reason),
            executor,
            ..Default::default()
        }
    }
}

/// Close out a run. Idempotent: finishing an already-finished run is a no-op so
/// a timeout racing a normal exit can't rewrite the recorded outcome.
pub fn finish(conn: &Connection, run_id: &str, outcome: &RunOutcome) -> Result<(), AppError> {
    if !RUN_STATUSES.contains(&outcome.status.as_str()) {
        return Err(AppError::Validation(format!(
            "unknown run status '{}'",
            outcome.status
        )));
    }
    conn.execute(
        "UPDATE task_runs
            SET status = ?1,
                exit_code = ?2,
                result_text = ?3,
                output_tokens = ?4,
                session_id = COALESCE(?5, session_id),
                input_tokens = ?7,
                cache_read_tokens = ?8,
                cache_write_tokens = ?9,
                model = COALESCE(?10, model),
                finished_at = datetime('now')
          WHERE id = ?6 AND status = 'running'",
        params![
            outcome.status,
            outcome.exit_code,
            outcome.result_text,
            outcome.output_tokens,
            outcome.session_id,
            run_id,
            outcome.input_tokens,
            outcome.cache_read_tokens,
            outcome.cache_write_tokens,
            outcome.model,
        ],
    )?;
    Ok(())
}

/// Retract an empty foreground receipt when its handoff fails. Never reopens, overwrites a handoff,
/// or touches background outcomes.
pub fn fail_foreground_dispatch(
    conn: &Connection,
    run_id: &str,
    reason: &str,
) -> Result<(), AppError> {
    conn.execute(
        "UPDATE task_runs SET status = 'failed', result_text = ?2
         WHERE id = ?1 AND mode = 'foreground' AND status = 'dispatched'
           AND COALESCE(result_text, '') = ''",
        params![run_id, reason],
    )?;
    Ok(())
}

// "Open on Mac mini": the request is a ROW synced to the mini, claimed by its runner. Every
// transition must move `started_at` or `finished_at`, or it never leaves the machine
// (`sync::sweep::SWEEP`, invariant 32).

/// The SQL test for "still worth opening": requested within the last
/// [`SESSION_REQUEST_MINUTES`]. Both operands wrapped (invariant 1).
fn fresh_request_sql() -> String {
    format!("datetime(started_at) >= datetime('now', '-{SESSION_REQUEST_MINUTES} minutes')")
}

/// Idempotent per task: a second tap returns the waiting fresh request; stale ones are left to
/// [`expire_session_requests`].
/// `target` lives in `session_id`: NULL is Herdr, [`SESSION_TARGET_T3`] a T3 thread, later
/// rewritten to `t3:<thread id>` ([`record_session_ref`]).
pub fn request_session(
    conn: &Connection,
    task_id: &str,
    host: &str,
    intent: BackgroundIntent,
    target: Option<&str>,
) -> Result<TaskRun, AppError> {
    let existing: Option<String> = conn
        .query_row(
            &format!(
                "SELECT id FROM task_runs
                  WHERE task_id = ?1 AND mode = 'foreground' AND status = ?2 AND {}
                  ORDER BY datetime(started_at) DESC LIMIT 1",
                fresh_request_sql()
            ),
            params![task_id, STATUS_REQUESTED],
            |r| r.get(0),
        )
        .optional()?;
    let id = match existing {
        Some(id) => id,
        None => {
            let id = uuid::Uuid::new_v4().to_string();
            // No heartbeat: nothing is executing, and the sweep never looks at
            // a foreground row anyway.
            conn.execute(
                "INSERT INTO task_runs (id, task_id, mode, status, executor, intent, host, session_id)
                 VALUES (?1, ?2, 'foreground', ?3, ?4, ?5, ?6, ?7)",
                params![id, task_id, STATUS_REQUESTED, BackgroundExecutor::Claude, intent, host, target],
            )?;
            id
        }
    };
    get(conn, &id)?.ok_or_else(|| AppError::NotFound("run vanished after insert".into()))
}

/// Request from Ask, under an id derived from the phone's ([`crate::ask_thread::run_id_for`]).
/// Never merged; the same id returns the existing run so a message isn't sent twice.
pub fn request_ask_session(
    conn: &Connection,
    id: &str,
    task_id: &str,
    host: &str,
    intent: BackgroundIntent,
    target: &str,
) -> Result<TaskRun, AppError> {
    conn.execute(
        "INSERT OR IGNORE INTO task_runs (id, task_id, mode, status, executor, intent, host, session_id)
         VALUES (?1, ?2, 'foreground', ?3, ?4, ?5, ?6, ?7)",
        params![id, task_id, STATUS_REQUESTED, BackgroundExecutor::Claude, intent, host, target],
    )?;
    get(conn, id)?.ok_or_else(|| AppError::NotFound("run vanished after insert".into()))
}

/// Fresh requests addressed to `me`, oldest first.
pub fn pending_session_requests(conn: &Connection, me: &str) -> Result<Vec<TaskRun>, AppError> {
    let mut stmt = conn.prepare(&format!(
        "SELECT {COLUMNS} FROM task_runs
          WHERE status = ?1 AND mode = 'foreground' AND host = ?2 AND {}
          ORDER BY datetime(started_at) ASC, rowid ASC",
        fresh_request_sql()
    ))?;
    let rows = stmt
        .query_map(params![STATUS_REQUESTED, me], row_to_run)?
        .collect::<Result<Vec<_>, _>>()?;
    Ok(rows)
}

/// Atomic claim `requested` to `dispatched` by one conditional UPDATE, only for this host and
/// requests under [`SESSION_REQUEST_MINUTES`]. Terminal from here (invariant 20). Returns whether
/// this caller won.
pub fn claim_session(conn: &Connection, run_id: &str, me: &str) -> Result<bool, AppError> {
    let n = conn.execute(
        &format!(
            "UPDATE task_runs
                SET status = ?3, started_at = datetime('now'), finished_at = datetime('now')
              WHERE id = ?1 AND status = ?4 AND mode = 'foreground' AND host = ?2 AND {}",
            fresh_request_sql()
        ),
        params![run_id, me, FOREGROUND_STATUS, STATUS_REQUESTED],
    )?;
    Ok(n == 1)
}

/// `Ok(scratch)` records the prompt location; `Err(reason)` marks `failed` with no retry, since a
/// dropped reply doesn't prove the tab didn't open. Both move `finished_at`.
pub fn record_session_launch(
    conn: &Connection,
    run_id: &str,
    outcome: Result<&str, &str>,
) -> Result<(), AppError> {
    match outcome {
        Ok(scratch) => conn.execute(
            "UPDATE task_runs SET scratch_dir = ?2, finished_at = datetime('now')
              WHERE id = ?1 AND status = ?3",
            params![run_id, scratch, FOREGROUND_STATUS],
        )?,
        Err(reason) => conn.execute(
            "UPDATE task_runs SET status = 'failed', result_text = ?2, finished_at = datetime('now')
              WHERE id = ?1 AND mode = 'foreground' AND status = ?3
                AND COALESCE(result_text, '') = ''",
            params![run_id, reason, FOREGROUND_STATUS],
        )?,
    };
    Ok(())
}

/// The `session_id` of a request for a T3 Code thread, before the thread exists.
pub const SESSION_TARGET_T3: &str = "t3";

/// From the phone's Ask tab, followed via `crate::ask_thread`; older runners read `t3:` and open an
/// ordinary thread. Replies carry the existing thread's reference.
pub const SESSION_TARGET_T3_ASK: &str = "t3:ask";

/// Where a launched session lives, e.g. `t3:<thread id>`, so the run says which
/// thread to open. Moves `finished_at` like every other transition, or the
/// reference would never leave this machine (invariant 32).
pub fn record_session_ref(conn: &Connection, run_id: &str, session_ref: &str) -> Result<(), AppError> {
    conn.execute(
        "UPDATE task_runs SET session_id = ?2, finished_at = datetime('now')
          WHERE id = ?1 AND mode = 'foreground' AND status = ?3",
        params![run_id, session_ref, FOREGROUND_STATUS],
    )?;
    Ok(())
}

/// Write the T3 answer only over nothing or its own previous answer; an agent's `complete_task`
/// handoff stands. Moves `finished_at` so it syncs (invariant 32).
pub fn record_session_reply(
    conn: &Connection,
    run_id: &str,
    text: &str,
    previous: Option<&str>,
) -> Result<(), AppError> {
    conn.execute(
        "UPDATE task_runs SET result_text = ?2, finished_at = datetime('now')
          WHERE id = ?1 AND mode = 'foreground' AND status = ?3
            AND COALESCE(result_text, '') IN ('', ?4) AND COALESCE(result_text, '') <> ?2",
        params![run_id, text, FOREGROUND_STATUS, previous.unwrap_or_default()],
    )?;
    Ok(())
}

/// Restore a local claim that a pull reverted to `requested` (invariant 32), which would otherwise
/// open a SECOND session. Stamps move to now; only `requested` rows are touched.
pub fn reassert_session(
    conn: &Connection,
    run_id: &str,
    failure: Option<&str>,
) -> Result<bool, AppError> {
    let n = match failure {
        None => conn.execute(
            "UPDATE task_runs
                SET status = ?2, started_at = datetime('now'), finished_at = datetime('now')
              WHERE id = ?1 AND status = ?3 AND mode = 'foreground'",
            params![run_id, FOREGROUND_STATUS, STATUS_REQUESTED],
        )?,
        Some(reason) => conn.execute(
            "UPDATE task_runs
                SET status = 'failed', result_text = ?2, finished_at = datetime('now')
              WHERE id = ?1 AND status = ?3 AND mode = 'foreground'",
            params![run_id, reason, STATUS_REQUESTED],
        )?,
    };
    Ok(n == 1)
}

/// Refuse a request addressed to `me` without opening it, with the reason.
pub fn refuse_session(conn: &Connection, run_id: &str, me: &str, reason: &str) -> Result<bool, AppError> {
    let n = conn.execute(
        "UPDATE task_runs SET status = 'failed', result_text = ?3, finished_at = datetime('now')
          WHERE id = ?1 AND status = ?4 AND mode = 'foreground' AND host = ?2",
        params![run_id, me, reason, STATUS_REQUESTED],
    )?;
    Ok(n == 1)
}

/// The target fails its requests at [`SESSION_REQUEST_MINUTES`], others at
/// [`SESSION_REQUEST_FOREIGN_MINUTES`] so the phone hears when the target's runner is down. Runs
/// every tick.
pub fn expire_session_requests(conn: &Connection, me: &str) -> Result<usize, AppError> {
    let n = conn.execute(
        &format!(
            "UPDATE task_runs
                SET status = 'failed',
                    finished_at = datetime('now'),
                    result_text = COALESCE(
                        (SELECT label FROM hosts WHERE hosts.id = task_runs.host),
                        host, 'The machine'
                    ) || ' didn''t pick this up within {SESSION_REQUEST_MINUTES} minutes, so '
                      || 'nothing was opened. Is its runner running?'
              WHERE status = ?1 AND mode = 'foreground'
                AND (
                      (host = ?2
                       AND datetime(started_at) < datetime('now', '-{SESSION_REQUEST_MINUTES} minutes'))
                   OR (COALESCE(host, '') <> ?2
                       AND datetime(started_at) < datetime('now', '-{SESSION_REQUEST_FOREIGN_MINUTES} minutes'))
                )"
        ),
        params![STATUS_REQUESTED, me],
    )?;
    if n > 0 {
        log::info!("failed {n} session request(s) nobody opened in time");
    }
    Ok(n)
}

/// Write `result_text` on a finished row (invariant 20); only [`record_foreground_handoff`] uses
/// it, on empty handoffs. Don't stream into live runs or append onto existing handoffs.
pub fn append_result(conn: &Connection, run_id: &str, chunk: &str) -> Result<(), AppError> {
    conn.execute(
        "UPDATE task_runs SET result_text = COALESCE(result_text, '') || ?1 WHERE id = ?2",
        params![chunk, run_id],
    )?;
    Ok(())
}

/// Put a FOREGROUND session's handoff in `result_text` (like `runner::finish_run`), since comments
/// get truncated at `HISTORY_COMMENT_CHARS`.
/// Attach only to this session's own empty dispatch row; otherwise create. Never append to existing
/// text, and a newer background run forces create so replay order stays right.
/// No age bound (sessions can stay open all day). Created rows are terminal at
/// [`FOREGROUND_STATUS`] (invariant 20); `intent` matters only on create.
pub fn record_foreground_handoff(
    conn: &Connection,
    task_id: &str,
    intent: BackgroundIntent,
    text: &str,
) -> Result<TaskRun, AppError> {
    let attachable = list_for_task(conn, task_id)?.into_iter().next().filter(|r| {
        r.mode == "foreground"
            && r.finished_at.is_some()
            && r.result_text.as_deref().map(str::trim).unwrap_or("").is_empty()
    });

    if let Some(run) = attachable {
        append_result(conn, &run.id, text)?;
        return get(conn, &run.id)?
            .ok_or_else(|| AppError::NotFound("run vanished after its handoff was written".into()));
    }

    let run = start(
        conn,
        task_id,
        "foreground",
        None,
        // Foreground is always Claude — `PromptTarget::Foreground` carries no
        // executor at all, and a run row records what ran rather than what the
        // task is configured to delegate to.
        BackgroundExecutor::Claude,
        intent,
        // No wall clock: there is nothing to time out, and nothing sweeps it.
        None,
    )?;
    finish(
        conn,
        &run.id,
        &RunOutcome {
            status: FOREGROUND_STATUS.into(),
            result_text: Some(text.to_string()),
            ..Default::default()
        },
    )?;
    get(conn, &run.id)?
        .ok_or_else(|| AppError::NotFound("run vanished after its handoff was written".into()))
}

pub fn set_session_id(conn: &Connection, run_id: &str, session_id: &str) -> Result<(), AppError> {
    conn.execute(
        "UPDATE task_runs SET session_id = ?1 WHERE id = ?2",
        params![session_id, run_id],
    )?;
    Ok(())
}

pub fn get(conn: &Connection, id: &str) -> Result<Option<TaskRun>, AppError> {
    let sql = format!("SELECT {COLUMNS} FROM task_runs WHERE id = ?1");
    let mut stmt = conn.prepare(&sql)?;
    let mut rows = stmt.query_map(params![id], row_to_run)?;
    match rows.next() {
        Some(r) => Ok(Some(r?)),
        None => Ok(None),
    }
}

/// A task's runs, **newest first**.
///
/// `rowid DESC` is not a nicety. `started_at` is written by `datetime('now')`,
/// which is SECOND-resolution, so two runs of one task started inside the same
/// second tie on it — and the sort then falls through to whatever SQLite
/// happens to return, which is insertion order, i.e. the exact inverse of what
/// this function claims. Same shape as gotcha #12's comment ordering, and it
/// matters more here: `dispatch::history_block` calls `.first()` "the most
/// recent run" and replays its handoff, so a tie silently hands the next agent
/// an older run's answer and labels it current. `rowid` is monotonic insertion
/// order, so it is the definitive tiebreaker.
pub fn list_for_task(conn: &Connection, task_id: &str) -> Result<Vec<TaskRun>, AppError> {
    let sql = format!(
        "SELECT {COLUMNS} FROM task_runs WHERE task_id = ?1 \
         ORDER BY datetime(started_at) DESC, rowid DESC"
    );
    let mut stmt = conn.prepare(&sql)?;
    let rows = stmt
        .query_map(params![task_id], row_to_run)?
        .collect::<Result<Vec<_>, _>>()?;
    Ok(rows)
}

/// A run with its task, joined to avoid N+1 queries in Mission Control; run fields are flattened as
/// a superset of [`TaskRun`].
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RunWithTask {
    #[serde(flatten)]
    pub run: TaskRun,
    pub task_title: String,
    pub task_short_id: Option<i64>,
    pub task_project: Option<String>,
    pub task_status: String,
    /// Latest normalized trace event, for Mission Control's live one-liner.
    pub latest_event_summary: Option<String>,
    pub latest_event_phase: Option<String>,
    pub latest_event_seq: Option<i64>,
}

/// Recent runs, still-running ones first, newest first within each group.
///
/// **`rowid DESC` is the tiebreaker, for the reason spelled out on
/// [`list_for_task`].** `started_at` is `datetime('now')`, which is
/// SECOND-resolution, so runs started inside the same second tie on it and the
/// sort falls through to insertion order — the exact inverse of "newest first".
/// That is not a corner case here: the runner drains a batch, so several runs
/// starting in one second is the normal path, and Mission Control would show
/// them upside down with nothing to suggest the order was wrong.
///
/// **Filtered to `LIVE` tasks** (invariant 13): a run belonging to a trashed or
/// archived task must not surface on the board, or the panel hands you back work
/// you deliberately put away — complete with a "Review diff" button. This hides
/// no spend: `total_tokens_today` counts `task_runs` directly with no task join,
/// so a run trashed mid-flight still shows up in the budget meter, which is the
/// place that number actually has to be honest.
pub fn recent_with_tasks(conn: &Connection, limit: u32) -> Result<Vec<RunWithTask>, AppError> {
    let sql = with_task_sql(&format!(
        "WHERE {live}
          ORDER BY (r.status = 'running') DESC, datetime(r.started_at) DESC, r.rowid DESC
          LIMIT ?1",
        live = crate::db::tasks::LIVE,
    ));
    let mut stmt = conn.prepare(&sql)?;
    let rows = stmt
        .query_map(params![limit], row_to_run_with_task)?
        .collect::<Result<Vec<_>, _>>()?;
    Ok(rows)
}

/// One run by id for `cxtasks://run/<id>`. Deliberately NOT filtered to `LIVE` (unlike
/// [`recent_with_tasks`]): a tapped notification must resolve even if the task was trashed. INNER
/// join, so hard-deleted tasks are not found.
pub fn get_with_task(conn: &Connection, run_id: &str) -> Result<Option<RunWithTask>, AppError> {
    let sql = with_task_sql("WHERE r.id = ?1");
    let mut stmt = conn.prepare(&sql)?;
    let mut rows = stmt.query_map(params![run_id], row_to_run_with_task)?;
    match rows.next() {
        Some(r) => Ok(Some(r?)),
        None => Ok(None),
    }
}

/// Shared joined SELECT: column drift would give wrong data, not compile errors, so run columns
/// derive from [`COLUMNS`] and task columns use `AS` aliases read by name.
fn with_task_sql(tail: &str) -> String {
    let prefixed = COLUMNS
        .split(", ")
        .map(|c| format!("r.{c}"))
        .collect::<Vec<_>>()
        .join(", ");
    // `LIVE` needs no `t.` prefix (only `tasks` has those columns), and verbatim interpolation
    // keeps `grep LIVE` complete. `status` is on both tables, so qualify it.
    format!(
        "SELECT {prefixed},
                t.title   AS task_title,
                t.short_id AS task_short_id,
                t.project AS task_project,
                t.status  AS task_status,
                e.summary AS latest_event_summary,
                e.phase   AS latest_event_phase,
                e.seq     AS latest_event_seq
           FROM task_runs r
           JOIN tasks t ON t.id = r.task_id
           LEFT JOIN run_events e ON e.id = (
               SELECT re.id
                 FROM run_events re
                WHERE re.run_id = r.id
                ORDER BY re.seq DESC
                LIMIT 1
           )
          {tail}"
    )
}

fn row_to_run_with_task(row: &Row) -> rusqlite::Result<RunWithTask> {
    Ok(RunWithTask {
        run: row_to_run(row)?,
        // Read task columns BY NAME: absolute indexes silently shifted when run columns were
        // added.
        task_title: row.get("task_title")?,
        task_short_id: row.get("task_short_id")?,
        task_project: row.get("task_project")?,
        task_status: row.get("task_status")?,
        latest_event_summary: row.get("latest_event_summary")?,
        latest_event_phase: row.get("latest_event_phase")?,
        latest_event_seq: row.get("latest_event_seq")?,
    })
}

/// Currently-running background runs. The runner's concurrency gate reads this.
///
/// **This is why [`sweep_abandoned`] exists.** The count comes from the DB, not
/// from the runner's in-process state, so a row left at `running` by a process
/// that died is indistinguishable from a live run and occupies a slot until
/// something writes to it. Nothing ever did.
/// Claim a queued task and record its run in ONE write transaction.
///
/// # Why the concurrency check moved in here
///
/// It used to sit in [`crate::runner::gate`], which reads the running count,
/// decides how many slots are free, and hands that number to a loop that then
/// claims tasks one at a time. Between the read and the claim there is no lock,
/// so two ticks — two processes, now that there can be two hosts — can both see
/// one free slot and both fill it. The window is small and the failure is not:
/// two unattended agents in one repo at once.
///
/// `BEGIN IMMEDIATE` takes the write lock up front, so the count is re-read
/// *inside* it and the claim happens before anybody else can look. The gate
/// stays — it is still what decides whether to bother, and it is still where
/// the budget lives — but it is now an optimisation rather than the guarantee.
///
/// # What this being one transaction forces, and why that is the point
///
/// The run row now exists before the checkpoint is taken, which reverses the
/// old order and fixes two bugs that were invisible while it was reversed:
///
/// * `checkpoint::capture` was called with **`task.id`**, because at that point
///   in the old sequence there was no run id to give it — the run row had not
///   been written yet. `ref_for_run(task.id)` means two runs of one task write
///   the same ref name, so the second silently overwrites the first's snapshot
///   and "restore" restores the wrong tree.
/// * A checkpoint failure parked the task with **no run row at all**, so the
///   history showed nothing happened. Now it is a recorded `failed` run with
///   the git error in `result_text`, which is where somebody would look.
///
/// Returns `Ok(None)` when the claim lost — another tick got there first, or
/// the host is already at its ceiling. Not an error: losing a race is the
/// normal outcome for all but one of the racers.
#[allow(clippy::too_many_arguments)]
pub fn claim_and_start(
    conn: &mut Connection,
    cap: &crate::routing::HostCapability,
    task_id: &str,
    max_concurrent: i64,
    executor: BackgroundExecutor,
    intent: BackgroundIntent,
    timeout_minutes: i64,
) -> Result<Option<TaskRun>, AppError> {
    // IMMEDIATE, not DEFERRED: a deferred transaction takes the write lock at
    // the first write, which is after the count has been read — exactly the
    // window this exists to close.
    conn.execute_batch("BEGIN IMMEDIATE")?;

    let result = (|| -> Result<Option<TaskRun>, AppError> {
        if count_running_background(conn)? >= max_concurrent {
            return Ok(None);
        }
        if !crate::db::tasks::claim_for_background(conn, cap, task_id)? {
            return Ok(None);
        }
        let run = start(
            conn,
            task_id,
            "background",
            None,
            executor,
            intent,
            Some(timeout_minutes),
        )?;
        Ok(Some(run))
    })();

    match result {
        Ok(v) => {
            conn.execute_batch("COMMIT")?;
            Ok(v)
        }
        Err(e) => {
            // Roll back rather than leaving a claimed task with no run: a task
            // stuck at `in_progress` with nothing running is invisible to the
            // drain query and to the sweep, so it never moves again.
            let _ = conn.execute_batch("ROLLBACK");
            Err(e)
        }
    }
}

/// Start an agent tripwire CHECK: a run row plus the tripwire lease, in ONE
/// write transaction, with the run id as the lease id.
///
/// The shape mirrors [`claim_and_start`] and differs in exactly the ways a
/// check differs from work:
///
/// * **No task status change.** A check does not claim the task — the task
///   stays armed and hidden, and only `db::tripwires::record` moves it. What
///   is claimed is the `tripwire_runtime` lease (invariant 26), and taking it
///   HERE, inside the same `BEGIN IMMEDIATE` as the row insert, is what makes
///   "the run id IS the lease id" true rather than merely intended: there is
///   no window in which a run exists without its lease, or a lease names a run
///   that was never written.
/// * **One check in flight per host**, on top of `max_concurrent`. Checks are
///   the lane that can be quietly numerous, and a second one starting while
///   the first is still burning is how a sub-cap gets overshot by a whole
///   ceiling.
///
/// `Ok(None)` is the ordinary losing outcome — another process took the lease
/// between `list_due` and here, the host is at its limit, or a check is
/// already running — and the tick simply moves on.
pub fn start_check(
    conn: &mut Connection,
    task_id: &str,
    spec: &str,
    max_concurrent: i64,
    executor: BackgroundExecutor,
    timeout_minutes: i64,
) -> Result<Option<TaskRun>, AppError> {
    conn.execute_batch("BEGIN IMMEDIATE")?;
    let result = (|| -> Result<Option<TaskRun>, AppError> {
        if count_running_checks(conn)? > 0 {
            return Ok(None);
        }
        if count_running_background(conn)? >= max_concurrent {
            return Ok(None);
        }
        let run = start(
            conn,
            task_id,
            "background",
            None,
            executor,
            BackgroundIntent::Check,
            Some(timeout_minutes),
        )?;
        let lease = crate::tripwire::check_lease_minutes(timeout_minutes);
        if !crate::db::tripwires::claim(conn, task_id, &run.id, &crate::host::host_id(), spec, lease)? {
            // Somebody else holds the lease. Roll the row back rather than
            // finishing it as failed: nothing ran, and a `failed` check row
            // would count against the day for a check that never started.
            return Err(AppError::General("lease taken".into()));
        }
        Ok(Some(run))
    })();
    match result {
        Ok(v) => {
            conn.execute_batch("COMMIT")?;
            Ok(v)
        }
        Err(AppError::General(ref m)) if m == "lease taken" => {
            let _ = conn.execute_batch("ROLLBACK");
            Ok(None)
        }
        Err(e) => {
            let _ = conn.execute_batch("ROLLBACK");
            Err(e)
        }
    }
}

/// Start an INTERPRETATION run: a run row and nothing else.
///
/// The shape mirrors [`start_check`] and differs in exactly one way, which is
/// the interesting one: **there is no lease to take.** A check's lease is what
/// stops two hosts evaluating one condition at once; an interpretation is not a
/// check and records no attempt — the tripwire has already tripped, its lease is
/// already released, and what this run produces is a comment, not an outcome.
/// So the only things it has to win are the lane's one-at-a-time slot and the
/// host's concurrency ceiling, both of which are re-read inside the same
/// `BEGIN IMMEDIATE` that writes the row (`claim_and_start`'s lesson: a count
/// read outside the transaction is advice, not a guarantee).
///
/// `Ok(None)` is the ordinary losing outcome and the caller simply moves on —
/// the evidence is already on the task, which is what today's behaviour is, so
/// a missed interpretation costs a reading and never the report.
pub fn start_interpret(
    conn: &mut Connection,
    task_id: &str,
    max_concurrent: i64,
    timeout_minutes: i64,
) -> Result<Option<TaskRun>, AppError> {
    conn.execute_batch("BEGIN IMMEDIATE")?;
    let result = (|| -> Result<Option<TaskRun>, AppError> {
        if count_running_checks(conn)? > 0 {
            return Ok(None);
        }
        if count_running_background(conn)? >= max_concurrent {
            return Ok(None);
        }
        Ok(Some(start(
            conn,
            task_id,
            "background",
            None,
            BackgroundExecutor::Claude,
            BackgroundIntent::Interpret,
            Some(timeout_minutes),
        )?))
    })();
    match result {
        Ok(v) => {
            conn.execute_batch("COMMIT")?;
            Ok(v)
        }
        Err(e) => {
            let _ = conn.execute_batch("ROLLBACK");
            Err(e)
        }
    }
}

/// In-flight checks and interpretations on THIS host, counted together so the lane can't overshoot
/// the sub-cap; matches `tripwire_tokens_today`.
pub fn count_running_checks(conn: &Connection) -> Result<i64, AppError> {
    let me = crate::host::host_id();
    let n: i64 = conn.query_row(
        "SELECT COUNT(*) FROM task_runs
          WHERE status = 'running' AND mode = 'background'
            AND intent IN ('check', 'interpret')
            AND (host IS NULL OR host = ?1)",
        params![me],
        |r| r.get(0),
    )?;
    Ok(n)
}

/// The cancel flag file stays the interface (works with a locked db or wedged runner); the run row
/// carries requests across hosts, and each control thread turns them into local files. Local stops
/// touch the file immediately.
pub fn request_cancel(conn: &Connection, run_id: &str) -> Result<bool, AppError> {
    // Only a running run, and only once — re-stamping would move the sync
    // watermark on every click and re-push a row that has not changed.
    let n = conn.execute(
        "UPDATE task_runs
            SET cancel_requested_at = datetime('now')
          WHERE id = ?1 AND status = 'running' AND cancel_requested_at IS NULL",
        params![run_id],
    )?;
    Ok(n == 1)
}

/// This host's requested cancels only, since the flag file is local.
pub fn pending_cancels(conn: &Connection) -> Result<Vec<String>, AppError> {
    let me = crate::host::host_id();
    let mut stmt = conn.prepare(
        "SELECT id FROM task_runs
          WHERE status = 'running'
            AND cancel_requested_at IS NOT NULL
            AND (host IS NULL OR host = ?1)",
    )?;
    let rows = stmt
        .query_map(params![me], |r| r.get::<_, String>(0))?
        .collect::<Result<Vec<_>, _>>()?;
    Ok(rows)
}

/// Runs that finished on another host since `since`.
///
/// This is the "4 runs finished on the NAS while you were away" feed, and it
/// needs no outbox table: `task_runs` already replicates whole-row and already
/// carries `host` and `finished_at`. A second table would be one more thing to
/// classify, sweep, purge and keep in step, for a query.
pub fn finished_elsewhere_since(
    conn: &Connection,
    since: &str,
    limit: u32,
) -> Result<Vec<RunWithTask>, AppError> {
    let me = crate::host::host_id();
    // `rowid DESC` breaks ties among second-resolution `finished_at` stamps.
    let sql = with_task_sql(
        "WHERE r.mode = 'background'
            AND r.finished_at IS NOT NULL
            AND r.host IS NOT NULL AND r.host <> ?1
            AND datetime(r.finished_at) > datetime(?2)
          ORDER BY datetime(r.finished_at) DESC, r.rowid DESC
          LIMIT ?3",
    );
    let mut stmt = conn.prepare(&sql)?;
    let rows = stmt
        .query_map(params![me, since, limit], row_to_run_with_task)?
        .collect::<Result<Vec<_>, _>>()?;
    Ok(rows)
}

/// Written after the row because the ref name derives from the run id (see [`claim_and_start`]).
pub fn set_checkpoint(conn: &Connection, run_id: &str, ref_name: &str) -> Result<(), AppError> {
    conn.execute(
        "UPDATE task_runs SET scratch_dir = ?2 WHERE id = ?1",
        params![run_id, ref_name],
    )?;
    Ok(())
}

pub fn count_running_background(conn: &Connection) -> Result<i64, AppError> {
    // Count THIS host's runs only: a slot is a local process, and global counts would starve other
    // hosts. `host IS NULL` (legacy) counts as mine, or the gate over-admits.
    let me = crate::host::host_id();
    let n: i64 = conn.query_row(
        "SELECT COUNT(*) FROM task_runs
          WHERE status = 'running' AND mode = 'background'
            AND (host IS NULL OR host = ?1)",
        params![me],
        |r| r.get(0),
    )?;
    Ok(n)
}

/// Whether another write run on this machine overlapped this one in the same
/// repo. If one did, the working tree holds both runs' changes and a checkpoint
/// can't separate them, so neither may commit (invariant 31).
pub fn overlapped_in_repo(
    conn: &Connection,
    run_id: &str,
    repo_path: &str,
) -> Result<bool, AppError> {
    let me = crate::host::host_id();
    let n: i64 = conn.query_row(
        "SELECT COUNT(*)
           FROM task_runs o
           JOIN tasks t ON t.id = o.task_id
           JOIN task_runs r ON r.id = ?1
          WHERE o.id <> r.id
            AND o.mode = 'background'
            AND o.scratch_dir LIKE 'refs/cxtasks/%'
            AND t.repo_path = ?2
            AND (o.host IS NULL OR o.host = ?3)
            AND (o.status = 'running'
                 OR datetime(o.finished_at) >= datetime(r.started_at))",
        params![run_id, repo_path, me],
        |r| r.get(0),
    )?;
    Ok(n > 0)
}

/// Refuse anything that would resolve a foreign run against THIS machine's disk.
///
/// A checkpoint is a git ref in the repo the run executed against. Both
/// `run_diff` and `restore_checkpoint` take the run's ref name and hand it to
/// git in a locally-resolved repo — which is correct exactly while there is one
/// machine, and quietly wrong the moment there are two. For `run_diff` the
/// failure is a confusing "checkpoint no longer exists" about a checkpoint that
/// exists perfectly well somewhere else. For `restore_checkpoint` it is worse:
/// that command resets a working tree, and the tree it would reset is the one
/// in front of you, on the basis of a run you did not do here.
///
/// `None` passes, for the reason it does everywhere else in this file: a run
/// with no host predates there being more than one machine.
///
/// The message names the host on purpose. "This run happened on mini" is
/// actionable; "checkpoint no longer exists" sends you looking for a bug.
pub fn ensure_local(run: &TaskRun) -> Result<(), AppError> {
    match run.host.as_deref() {
        None => Ok(()),
        Some(h) if h == crate::host::host_id() => Ok(()),
        Some(h) => Err(AppError::Validation(format!(
            "this run executed on host {h}, not on this machine — its checkpoint \
             lives in that host's copy of the repo, so there is nothing here to \
             diff or restore"
        ))),
    }
}

/// All hosts' running background runs, for display only; never use in the gate or a host is locked
/// out.
pub fn count_running_background_all_hosts(conn: &Connection) -> Result<i64, AppError> {
    let n: i64 = conn.query_row(
        "SELECT COUNT(*) FROM task_runs WHERE status = 'running' AND mode = 'background'",
        [],
        |r| r.get(0),
    )?;
    Ok(n)
}

/// Ongoing heal: a foreground row at `running` is only a fossil of a build that never called
/// [`finish`]. `finished_at` = `started_at` so old sessions don't sort as new.
pub fn heal_foreground_runs(conn: &Connection) -> Result<usize, AppError> {
    let n = conn.execute(
        "UPDATE task_runs
            SET status = ?1, finished_at = COALESCE(finished_at, started_at)
          WHERE status = 'running' AND mode = 'foreground'",
        params![FOREGROUND_STATUS],
    )?;
    if n > 0 {
        log::info!("closed {n} foreground run(s) that were never finishable");
    }
    Ok(n)
}

/// Wide margin: sweeping early kills a live run's record and over-subscribes; late only delays a
/// slot.
pub const ABANDON_GRACE_MINUTES: i64 = 15;

/// Writer beats every 30s, so ten missed; reclaiming early destroys a live run's record.
pub const HEARTBEAT_STALE_MINUTES: i64 = 5;

/// Heartbeat touches only the clock; the `status = 'running'` guard stops reviving finished runs.
pub fn heartbeat(conn: &Connection, run_id: &str) -> Result<(), AppError> {
    conn.execute(
        "UPDATE task_runs SET heartbeat_at = datetime('now')
          WHERE id = ?1 AND status = 'running'",
        params![run_id],
    )?;
    Ok(())
}

/// Reclaim runs whose process can't exist: `runner::process` hard-kills at the timeout, so running
/// well past it means the writer is gone, safe from any binary.
/// Read `timeout_minutes` at call time, never hardcode. Foreground runs are untouched. Returns the
/// count.
pub fn sweep_abandoned(conn: &Connection) -> Result<usize, AppError> {
    let global = crate::db::meta::budget_settings(conn).timeout_minutes;
    // Per-row cutoff: `COALESCE(timeout_minutes, ?)` handles pre-v18 NULLs, and is essential
    // because a NULL modifier matches nothing and silently stops sweeping. Wrap both sides in
    // `datetime()` (invariant 1).
    // Sweep mine or legacy (host NULL) past its own clock, and any row with a stale heartbeat.
    // A FOREIGN row with no heartbeat is never swept: this process can't tell if it is dead, and
    // sweeping could destroy a live run.
    let me = crate::host::host_id();
    // Rule 2's clock is not the same for every row, and that is the fix for
    // the 2026-11-08 incident (T641-T649).
    //
    // A heartbeat on MY row is written here, so "five minutes old" means five
    // minutes of silence. A heartbeat on a FOREIGN row is only as recent as my
    // last pull: a replica that pulls every five minutes sees every live run on
    // another machine go "stale" between pulls. The laptop did exactly that
    // and wrote `abandoned` over eight of the mini's runs, which had in fact
    // finished and recorded their outcomes and tokens. Its `finished_at = now`
    // was newer than anything the owner wrote, so the hub kept it (invariant
    // 32 compares whole rows by their stamps, as it should) and the mini's next
    // pull replaced its finished rows with the guess.
    //
    // So a foreign heartbeat is judged against the moment this replica last
    // heard from the hub: stale only if the hub itself had seen no beat for
    // `HEARTBEAT_STALE_MINUTES` at that pull. A replica asleep for an hour then
    // judges from what it knew an hour ago, not from now. The canonical node
    // IS the hub, so its copy is current and it keeps `now`; so does a host
    // that has never pulled (sync off, or a seeded copy), which is the pre-fix
    // rule and pushes nothing.
    let foreign_ref: String = if crate::sync::state::is_canonical(conn) {
        "now".to_string()
    } else {
        crate::db::meta::get(conn, crate::sync::state::KEY_LAST_PULL_AT)?
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "now".to_string())
    };
    let mut statement = conn.prepare(
        "UPDATE task_runs
            SET status = ?1,
                finished_at = datetime('now'),
                result_text = COALESCE(
                    result_text,
                    'This run was still marked running long after it could have been — the '
                    || 'process that started it is gone, so its outcome was never recorded. '
                    || 'The concurrency slot it held has been released.'
                )
          WHERE status = 'running'
            AND mode = 'background'
            AND (
                  ((host IS NULL OR host = ?4)
                   AND datetime(started_at) < datetime(
                           'now',
                           '-' || (COALESCE(timeout_minutes, ?2) + ?3) || ' minutes'
                       ))
               OR ((host IS NULL OR host = ?4)
                   AND heartbeat_at IS NOT NULL
                   AND datetime(heartbeat_at) < datetime(
                           'now', '-' || ?5 || ' minutes'
                       ))
               OR (host IS NOT NULL AND host <> ?4
                   AND heartbeat_at IS NOT NULL
                   AND datetime(heartbeat_at) < datetime(
                           ?6, '-' || ?5 || ' minutes'
                       ))
            )
          RETURNING id,
              CASE WHEN (host IS NULL OR host = ?4) AND datetime(started_at) <
                datetime('now', '-' || (COALESCE(timeout_minutes, ?2) + ?3) || ' minutes')
                THEN 'timeout' ELSE 'heartbeat' END,
              unixepoch('now') - unixepoch(started_at),
              COALESCE(timeout_minutes, ?2) + ?3,
              unixepoch(CASE WHEN host IS NULL OR host = ?4 THEN 'now' ELSE ?6 END)
                - unixepoch(heartbeat_at)",
    )?;
    let mut rows = statement.query(params![
        STATUS_ABANDONED,
        global,
        ABANDON_GRACE_MINUTES,
        me,
        HEARTBEAT_STALE_MINUTES,
        foreign_ref
    ])?;
    let mut n = 0;
    while let Some(row) = rows.next()? {
        let id: String = row.get(0)?;
        let reason: String = row.get(1)?;
        let age: Option<i64> = row.get(2)?;
        let cutoff: i64 = row.get(3)?;
        let silence: Option<i64> = row.get(4)?;
        log::warn!(
            "reclaimed background run {id}: {}",
            sweep_reason(&reason, age, cutoff, silence)
        );
        n += 1;
    }
    drop(rows);
    drop(statement);
    // Unconditional, not only when this sweep reclaimed something: a lease
    // stranded by an earlier sweep (or a binary without this step) clears too.
    crate::db::tripwires::settle_abandoned_check_leases(conn)?;
    Ok(n)
}

fn sweep_reason(rule: &str, age: Option<i64>, cutoff: i64, silence: Option<i64>) -> String {
    if rule == "timeout" {
        format!(
            "timeout: age {}s exceeds {cutoff}m including {ABANDON_GRACE_MINUTES}m grace",
            age.unwrap_or_default()
        )
    } else {
        format!(
            "heartbeat stale for {}s at reference clock (limit {HEARTBEAT_STALE_MINUTES}m)",
            silence.unwrap_or_default()
        )
    }
}

#[test]
fn abandonment_diagnostics_distinguish_wall_clock_and_heartbeat() {
    let wall = sweep_reason("timeout", Some(2120), 35, None);
    assert!(wall.contains("2120s") && wall.contains("35m"));
    let beat = sweep_reason("heartbeat", Some(60), 35, Some(361));
    assert!(beat.contains("heartbeat") && beat.contains("361s") && !beat.contains("timeout"));
}

/// Background runs in the current budget window (local midnight or later reset). Bind the boundary
/// from [`crate::db::meta::window_start_utc`]; SQL `localtime` differs across hosts.
/// `interpret` readings are excluded from run counts but still count in token caps.
pub fn count_background_runs_today(conn: &Connection) -> Result<i64, AppError> {
    let (window, _) = crate::db::meta::window_start_utc(conn)?;
    let n: i64 = conn.query_row(
        "SELECT COUNT(*) FROM task_runs
          WHERE mode = 'background' AND intent <> 'interpret'
            AND datetime(started_at) >= datetime(?1)",
        params![window],
        |r| r.get(0),
    )?;
    Ok(n)
}

/// Total tokens touched by background runs in the current window — input + both
/// cache buckets + output. THIS is the number that tracks rate-limit
/// consumption.
pub fn total_tokens_today(conn: &Connection) -> Result<i64, AppError> {
    let (window, _) = crate::db::meta::window_start_utc(conn)?;
    let n: i64 = conn.query_row(
        "SELECT COALESCE(SUM(COALESCE(input_tokens,0) + COALESCE(cache_read_tokens,0)
                            + COALESCE(cache_write_tokens,0) + COALESCE(output_tokens,0)), 0)
           FROM task_runs
          WHERE mode = 'background'
            AND datetime(started_at) >= datetime(?1)",
        params![window],
        |r| r.get(0),
    )?;
    Ok(n)
}

/// Tokens spent by `check` and `interpret`, a breakdown of [`total_tokens_today`], not a second
/// budget. Includes interpretations so `on_trip = interpret` tasks aren't invisible.
pub fn tripwire_tokens_today(conn: &Connection) -> Result<i64, AppError> {
    let (window, _) = crate::db::meta::window_start_utc(conn)?;
    let n: i64 = conn.query_row(
        "SELECT COALESCE(SUM(COALESCE(input_tokens,0) + COALESCE(cache_read_tokens,0)
                            + COALESCE(cache_write_tokens,0) + COALESCE(output_tokens,0)), 0)
           FROM task_runs
          WHERE mode = 'background'
            AND intent IN ('check', 'interpret')
            AND datetime(started_at) >= datetime(?1)",
        params![window],
        |r| r.get(0),
    )?;
    Ok(n)
}

/// Output tokens only. Kept for the per-run display; do NOT use it as the
/// budget signal.
pub fn output_tokens_today(conn: &Connection) -> Result<i64, AppError> {
    let (window, _) = crate::db::meta::window_start_utc(conn)?;
    let n: i64 = conn.query_row(
        "SELECT COALESCE(SUM(output_tokens), 0) FROM task_runs
          WHERE mode = 'background'
            AND datetime(started_at) >= datetime(?1)",
        params![window],
        |r| r.get(0),
    )?;
    Ok(n)
}

/// Runs left `running` by a crashed or killed runner. Called at runner startup
/// so the concurrency gate isn't permanently occupied by ghosts.
// `reap_stale_running` was merged into [`sweep_abandoned`]; there is one reaper.

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::schema::test_conn;
    use crate::db::tasks::{self, NewTask};

    #[test]
    fn write_runs_that_overlap_in_a_repo_are_seen_and_others_are_not() {
        let conn = test_conn();
        let in_repo = |repo: &str| {
            tasks::create(
                &conn,
                &NewTask {
                    title: "t".into(),
                    repo_path: Some(repo.into()),
                    ..Default::default()
                },
            )
            .unwrap()
            .id
        };
        let start_at = |task: &str, writes: bool, started: &str, finished: Option<&str>| {
            let run = start(&conn, task, "background", None, BackgroundExecutor::Claude, BackgroundIntent::Work, None).unwrap();
            conn.execute(
                "UPDATE task_runs SET started_at = ?2, finished_at = ?3,
                        status = CASE WHEN ?3 IS NULL THEN 'running' ELSE 'succeeded' END
                  WHERE id = ?1",
                params![run.id, started, finished],
            )
            .unwrap();
            if writes {
                set_checkpoint(&conn, &run.id, "refs/cxtasks/checkpoints/x").unwrap();
            }
            run.id
        };
        let (a, b) = (in_repo("/r/a"), in_repo("/r/b"));
        let me = start_at(&a, true, "2026-11-02 10:00:00", Some("2026-11-02 10:30:00"));

        // Before this run, a read-only run, and another repo: none of them count.
        start_at(&a, true, "2026-11-02 09:00:00", Some("2026-11-02 09:59:00"));
        let read_only = start_at(&a, false, "2026-11-02 10:05:00", Some("2026-11-02 10:10:00"));
        conn.execute("UPDATE task_runs SET scratch_dir = '/tmp/session' WHERE id = ?1", params![read_only]).unwrap();
        start_at(&b, true, "2026-11-02 10:05:00", None);
        assert!(!overlapped_in_repo(&conn, &me, "/r/a").unwrap());

        // Finished during this run: its changes are in the tree, so it counts.
        start_at(&a, true, "2026-11-02 10:05:00", Some("2026-11-02 10:10:00"));
        assert!(overlapped_in_repo(&conn, &me, "/r/a").unwrap());

        let other = in_repo("/r/c");
        let mine = start_at(&other, true, "2026-11-02 10:00:00", Some("2026-11-02 10:30:00"));
        start_at(&other, true, "2026-11-02 10:20:00", None);
        assert!(overlapped_in_repo(&conn, &mine, "/r/c").unwrap(), "still running");
    }

    fn seed_task(conn: &Connection) -> String {
        tasks::create(
            conn,
            &NewTask {
                title: "t".into(),
                ..Default::default()
            },
        )
        .unwrap()
        .id
    }

    /// Runs started in the SAME SECOND still come back newest-first.
    ///
    /// `started_at` is second-resolution, so without `rowid DESC` the sort ties
    /// and falls through to insertion order — showing the batch upside down.
    /// The runner drains a batch at a time, so this is the normal path rather
    /// than a corner case. Same shape as gotcha #12 and as `list_for_task`.
    #[test]
    fn runs_started_in_the_same_second_come_back_newest_first() {
        let conn = test_conn();
        let ids: Vec<String> = (0..4)
            .map(|_| {
                let t = seed_task(&conn);
                start(&conn, &t, "background", None, BackgroundExecutor::Claude, BackgroundIntent::Work, None)
                    .unwrap()
                    .id
            })
            .collect();

        let got: Vec<String> = recent_with_tasks(&conn, 10).unwrap().into_iter().map(|r| r.run.id).collect();
        let expected: Vec<String> = ids.into_iter().rev().collect();
        assert_eq!(got, expected, "newest first, even on a second-resolution tie");
    }

    /// `recent_with_tasks` is a window; the first assertion (run absent from it) stops a scan-based
    /// `get_run` passing.
    #[test]
    fn a_run_outside_the_recent_window_is_still_reachable_by_id() {
        let conn = test_conn();
        let old = seed_task(&conn);
        let old_run = start(&conn, &old, "background", None, BackgroundExecutor::Claude, BackgroundIntent::Work, None).unwrap();
        let newer = seed_task(&conn);
        start(&conn, &newer, "background", None, BackgroundExecutor::Claude, BackgroundIntent::Work, None).unwrap();

        let window = recent_with_tasks(&conn, 1).unwrap();
        assert_eq!(window.len(), 1);
        assert_ne!(
            window[0].run.id, old_run.id,
            "the older run must be OUTSIDE the window, or this test proves nothing"
        );

        let found = get_with_task(&conn, &old_run.id).unwrap().expect("resolvable by id");
        assert_eq!(found.run.id, old_run.id);
        assert_eq!(found.task_title, "t", "and it carries its task, like the list does");
    }

    /// Unlike the board's list, a direct lookup still resolves a trashed task's
    /// run. Invariant 13 keeps put-away work off the BOARD; it does not make a
    /// link somebody deliberately followed dead-end silently.
    #[test]
    fn a_trashed_tasks_run_still_resolves_by_id_though_it_leaves_the_board() {
        let conn = test_conn();
        let t = seed_task(&conn);
        let run = start(&conn, &t, "background", None, BackgroundExecutor::Claude, BackgroundIntent::Work, None).unwrap();
        crate::db::tasks::trash(&conn, &t).unwrap();

        assert!(
            recent_with_tasks(&conn, 50).unwrap().iter().all(|r| r.run.id != run.id),
            "a trashed task's run must leave the board (invariant 13)"
        );
        assert_eq!(
            get_with_task(&conn, &run.id).unwrap().map(|r| r.run.id),
            Some(run.id.clone()),
            "but the deep link must still resolve it"
        );
    }

    #[test]
    fn an_unknown_run_id_is_none_not_an_error() {
        let conn = test_conn();
        assert!(get_with_task(&conn, "no-such-run").unwrap().is_none());
    }

    #[test]
    fn start_rejects_bad_mode() {
        let conn = test_conn();
        let t = seed_task(&conn);
        assert!(start(&conn, &t, "sideways", None, BackgroundExecutor::Claude, BackgroundIntent::Work, None).is_err());
    }

    #[test]
    fn start_then_finish_records_outcome() {
        let conn = test_conn();
        let t = seed_task(&conn);
        let run = start(&conn, &t, "background", Some("/tmp/scratch"), BackgroundExecutor::Claude, BackgroundIntent::Work, None).unwrap();
        assert_eq!(run.status, "running");
        assert_eq!(count_running_background(&conn).unwrap(), 1);

        finish(
            &conn,
            &run.id,
            &RunOutcome {
                executor: BackgroundExecutor::Claude,
                status: "succeeded".into(),
                exit_code: Some(0),
                result_text: Some("done".into()),
                output_tokens: Some(1234),
                session_id: Some("sess-1".into()),
                input_tokens: Some(2),
                cache_read_tokens: Some(15_498),
                cache_write_tokens: Some(40_845),
                model: Some("claude-sonnet-5".into()),
                stop_detail: None,
            },
        )
        .unwrap();

        let run = get(&conn, &run.id).unwrap().unwrap();
        assert_eq!(run.status, "succeeded");
        assert_eq!(run.output_tokens, Some(1234));
        assert_eq!(run.model.as_deref(), Some("claude-sonnet-5"));
        // The number the budget guard must use: output alone would report 1234
        // for a run that actually touched 57,579.
        assert_eq!(run.total_tokens(), 2 + 15_498 + 40_845 + 1234);
        assert!(run.finished_at.is_some());
        assert_eq!(count_running_background(&conn).unwrap(), 0);
    }

    #[test]
    fn finish_is_idempotent_so_a_timeout_cannot_overwrite_a_real_outcome() {
        let conn = test_conn();
        let t = seed_task(&conn);
        let run = start(&conn, &t, "background", None, BackgroundExecutor::Claude, BackgroundIntent::Work, None).unwrap();
        finish(
            &conn,
            &run.id,
            &RunOutcome {
                status: "succeeded".into(),
                exit_code: Some(0),
                ..Default::default()
            },
        )
        .unwrap();
        // A late timeout fires against the same run.
        finish(
            &conn,
            &run.id,
            &RunOutcome {
                status: "timeout".into(),
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(get(&conn, &run.id).unwrap().unwrap().status, "succeeded");
    }

    #[test]
    fn append_result_accumulates() {
        let conn = test_conn();
        let t = seed_task(&conn);
        let run = start(&conn, &t, "background", None, BackgroundExecutor::Claude, BackgroundIntent::Work, None).unwrap();
        append_result(&conn, &run.id, "first").unwrap();
        append_result(&conn, &run.id, " second").unwrap();
        assert_eq!(
            get(&conn, &run.id).unwrap().unwrap().result_text.as_deref(),
            Some("first second")
        );
    }

    // ── a foreground session's handoff ────────────────────────────────────

    /// The common case: a dispatched session writes back onto the row that
    /// recorded its own dispatch. `finished_at` must not move — the dispatch is
    /// what happened, and it happened then (`heal_foreground_runs`' argument).
    #[test]
    fn a_foreground_handoff_attaches_to_the_dispatch_row_it_belongs_to() {
        let conn = test_conn();
        let t = seed_task(&conn);
        // Exactly what `commands::dispatch` writes.
        let dispatched = start(&conn, &t, "foreground", Some("/tmp/scratch"), BackgroundExecutor::Claude, BackgroundIntent::Work, None).unwrap();
        finish(
            &conn,
            &dispatched.id,
            &RunOutcome { status: FOREGROUND_STATUS.into(), ..Default::default() },
        )
        .unwrap();
        let finished_at = get(&conn, &dispatched.id).unwrap().unwrap().finished_at;

        let run = record_foreground_handoff(&conn, &t, BackgroundIntent::Work, "Fixed the 429.")
            .unwrap();

        assert_eq!(run.id, dispatched.id, "a session must fill in its own dispatch row");
        assert_eq!(run.status, FOREGROUND_STATUS);
        assert_eq!(run.result_text.as_deref(), Some("Fixed the 429."));
        assert_eq!(run.finished_at, finished_at, "the dispatch happened when it happened");
        assert_eq!(list_for_task(&conn, &t).unwrap().len(), 1, "no second row");
    }

    /// A session started outside the app gets a created row, terminal at `dispatched` (invariant
    /// 20), or it holds a slot forever. Asserts the GATE inputs.
    #[test]
    fn a_session_with_no_dispatch_row_gets_a_run_terminal_at_dispatched() {
        let conn = test_conn();
        let t = seed_task(&conn);

        let run = record_foreground_handoff(
            &conn,
            &t,
            BackgroundIntent::Review,
            "Verdict: sound, except the line number.",
        )
        .unwrap();

        assert_eq!(run.mode, "foreground");
        assert_eq!(run.status, FOREGROUND_STATUS);
        assert!(run.finished_at.is_some(), "or nothing can ever close it");
        assert!(run.intent.is_review(), "the create path records what it was framed as");
        assert_eq!(run.executor, BackgroundExecutor::Claude);
        assert_eq!(count_running_background(&conn).unwrap(), 0, "it must hold no slot");
        assert_eq!(sweep_abandoned(&conn).unwrap(), 0, "and nothing must have to reclaim it");
    }

    /// Never append to a row holding a handoff: it garbles the text and breaks
    /// `runner::handoff_summary` and `history_block`'s dedup.
    #[test]
    fn a_second_handoff_gets_its_own_row_rather_than_garbling_the_first() {
        let conn = test_conn();
        let t = seed_task(&conn);

        let first =
            record_foreground_handoff(&conn, &t, BackgroundIntent::Work, "First pass.").unwrap();
        let second =
            record_foreground_handoff(&conn, &t, BackgroundIntent::Work, "Second pass.").unwrap();

        assert_ne!(first.id, second.id);
        assert_eq!(
            get(&conn, &first.id).unwrap().unwrap().result_text.as_deref(),
            Some("First pass."),
            "the earlier handoff must survive intact"
        );
        assert_eq!(second.result_text.as_deref(), Some("Second pass."));
        assert_eq!(list_for_task(&conn, &t).unwrap().len(), 2);
    }

    /// After a newer background run, attaching to the older foreground row would make
    /// `history_block` replay the stale handoff as latest.
    #[test]
    fn a_handoff_never_attaches_to_a_background_run() {
        let conn = test_conn();
        let t = seed_task(&conn);

        let fg = start(&conn, &t, "foreground", None, BackgroundExecutor::Claude, BackgroundIntent::Work, None).unwrap();
        finish(
            &conn,
            &fg.id,
            &RunOutcome { status: FOREGROUND_STATUS.into(), ..Default::default() },
        )
        .unwrap();
        // `started_at` is second-resolution, so force the ordering rather than
        // racing it (gotcha #12's lesson, applied to runs).
        conn.execute(
            "UPDATE task_runs SET started_at = datetime('now','-1 hour') WHERE id = ?1",
            params![fg.id],
        )
        .unwrap();

        let bg = start(&conn, &t, "background", None, BackgroundExecutor::Codex, BackgroundIntent::Work, None).unwrap();
        finish(
            &conn,
            &bg.id,
            &RunOutcome {
                status: "succeeded".into(),
                result_text: Some("the background handoff".into()),
                ..Default::default()
            },
        )
        .unwrap();

        let run = record_foreground_handoff(&conn, &t, BackgroundIntent::Work, "the new handoff")
            .unwrap();

        assert_ne!(run.id, fg.id, "the empty foreground row is no longer the newest");
        assert_ne!(run.id, bg.id);
        assert_eq!(
            get(&conn, &bg.id).unwrap().unwrap().result_text.as_deref(),
            Some("the background handoff"),
            "a background run's artifact is never touched by a foreground write-back"
        );
        assert_eq!(
            list_for_task(&conn, &t).unwrap().first().map(|r| r.id.clone()),
            Some(run.id),
            "the new handoff must be the one a replay picks up"
        );
    }

    #[test]
    fn daily_counters_count_background_only() {
        let conn = test_conn();
        let t = seed_task(&conn);
        let fg = start(&conn, &t, "foreground", None, BackgroundExecutor::Claude, BackgroundIntent::Work, None).unwrap();
        finish(
            &conn,
            &fg.id,
            &RunOutcome {
                status: "succeeded".into(),
                output_tokens: Some(999),
                ..Default::default()
            },
        )
        .unwrap();

        let bg = start(&conn, &t, "background", None, BackgroundExecutor::Claude, BackgroundIntent::Work, None).unwrap();
        finish(
            &conn,
            &bg.id,
            &RunOutcome {
                status: "succeeded".into(),
                output_tokens: Some(500),
                ..Default::default()
            },
        )
        .unwrap();

        assert_eq!(count_background_runs_today(&conn).unwrap(), 1);
        assert_eq!(output_tokens_today(&conn).unwrap(), 500);

        // A tripwire's reading spends tokens but not one of the day's runs.
        let read = start(&conn, &t, "background", None, BackgroundExecutor::Claude, BackgroundIntent::Interpret, None).unwrap();
        finish(&conn, &read.id, &RunOutcome { status: "succeeded".into(), output_tokens: Some(50), ..Default::default() }).unwrap();
        assert_eq!(count_background_runs_today(&conn).unwrap(), 1);
        assert_eq!(output_tokens_today(&conn).unwrap(), 550);
    }

    /// Reset moves the window without rewriting costs. All three counters are asserted so none
    /// keeps its own WHERE clause.
    #[test]
    fn a_manual_reset_zeroes_the_counters_without_touching_the_runs() {
        let conn = test_conn();
        let t = seed_task(&conn);
        let bg = start(&conn, &t, "background", None, BackgroundExecutor::Claude, BackgroundIntent::Work, None).unwrap();
        finish(
            &conn,
            &bg.id,
            &RunOutcome {
                status: "succeeded".into(),
                input_tokens: Some(7_884),
                cache_read_tokens: Some(13_310_598),
                cache_write_tokens: Some(1_235_726),
                output_tokens: Some(19_810),
                ..Default::default()
            },
        )
        .unwrap();
        // Backdate (stamps are second-resolution) but never past local midnight, or the test fails
        // just after midnight.
        conn.execute(
            "UPDATE task_runs
                SET started_at = MAX(
                      datetime('now','-5 minutes'),
                      datetime('now','localtime','start of day','utc','+1 second'))
              WHERE id = ?1",
            rusqlite::params![bg.id],
        )
        .unwrap();

        assert_eq!(total_tokens_today(&conn).unwrap(), 14_574_018);
        assert_eq!(count_background_runs_today(&conn).unwrap(), 1);

        crate::db::meta::reset_budget_window(&conn).unwrap();

        assert_eq!(total_tokens_today(&conn).unwrap(), 0);
        assert_eq!(count_background_runs_today(&conn).unwrap(), 0);
        assert_eq!(output_tokens_today(&conn).unwrap(), 0);
        assert_eq!(
            get(&conn, &bg.id).unwrap().unwrap().output_tokens,
            Some(19_810),
            "the reset must forgive the budget, not falsify the run"
        );
    }

    #[test]
    // The old reap tests are subsumed by the sweep tests below.
    #[test]
    fn recent_with_tasks_puts_running_first_and_carries_the_task() {
        let conn = test_conn();
        let t = seed_task(&conn);
        let old = start(&conn, &t, "background", None, BackgroundExecutor::Claude, BackgroundIntent::Work, None).unwrap();
        finish(
            &conn,
            &old.id,
            &RunOutcome {
                status: "succeeded".into(),
                ..Default::default()
            },
        )
        .unwrap();
        // Newer by wall clock, but still running — it must outrank the finished
        // one regardless, because "what is happening now" is the panel's job.
        conn.execute(
            "UPDATE task_runs SET started_at = datetime('now','+1 hour') WHERE id = ?1",
            params![old.id],
        )
        .unwrap();
        let live = start(&conn, &t, "background", None, BackgroundExecutor::Claude, BackgroundIntent::Work, None).unwrap();

        let rows = recent_with_tasks(&conn, 10).unwrap();
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].run.id, live.id);
        assert_eq!(rows[0].task_title, "t");
        assert_eq!(rows[0].task_status, "todo");
    }

    /// Check every joined column: index shifts came back as plausible `None`s on `task_short_id` or
    /// `task_project`.
    #[test]
    fn recent_with_tasks_carries_every_joined_column_not_just_the_loud_ones() {
        let conn = test_conn();
        let t = tasks::create(
            &conn,
            &NewTask {
                title: "distinct title".into(),
                project: Some("distinct project".into()),
                ..Default::default()
            },
        )
        .unwrap();
        let run = start(
            &conn,
            &t.id,
            "background",
            None,
            BackgroundExecutor::Claude,
            BackgroundIntent::Work,
            None,
        )
        .unwrap();

        let rows = recent_with_tasks(&conn, 10).unwrap();
        assert_eq!(rows.len(), 1);
        let row = &rows[0];

        assert_eq!(row.run.id, run.id, "run columns still read by index");
        assert_eq!(row.task_title, "distinct title");
        assert_eq!(row.task_project.as_deref(), Some("distinct project"));
        assert_eq!(row.task_status, "todo");
        assert_eq!(
            row.task_short_id, t.short_id,
            "a shift onto short_id reads as None, which looks legitimate"
        );
        assert!(
            t.short_id.is_some(),
            "the assertion above is only meaningful if a short_id was actually claimed"
        );
    }

    #[test]
    fn recent_with_tasks_carries_only_the_latest_trace_event() {
        let conn = test_conn();
        let t = seed_task(&conn);
        let run = start(&conn, &t, "background", None, BackgroundExecutor::Claude, BackgroundIntent::Work, None).unwrap();
        for (call_id, phase, summary) in [
            ("call-1", "started", "Read src/main.rs"),
            ("call-1", "succeeded", "Read src/main.rs"),
            ("call-2", "started", "Grep privacy"),
        ] {
            crate::db::run_events::append(
                &conn,
                &run.id,
                &crate::db::run_events::NewRunEvent {
                    kind: "tool".into(),
                    call_id: Some(call_id.into()),
                    tool_name: Some("Tool".into()),
                    phase: phase.into(),
                    summary: summary.into(),
                    detail_json: None,
                },
            )
            .unwrap();
        }
        let row = recent_with_tasks(&conn, 1).unwrap().remove(0);
        assert_eq!(row.latest_event_summary.as_deref(), Some("Grep privacy"));
        assert_eq!(row.latest_event_phase.as_deref(), Some("started"));
        assert_eq!(row.latest_event_seq, Some(3));
    }

    /// Invariant 13: a run whose task is trashed or archived must not surface —
    /// Mission Control would otherwise hand back work that was deliberately put
    /// away, with a Review-diff button on it.
    #[test]
    fn recent_with_tasks_hides_runs_of_trashed_and_archived_tasks() {
        let conn = test_conn();

        let trashed = seed_task(&conn);
        start(&conn, &trashed, "background", None, BackgroundExecutor::Claude, BackgroundIntent::Work, None).unwrap();
        tasks::trash(&conn, &trashed).unwrap();
        assert!(recent_with_tasks(&conn, 10).unwrap().is_empty());

        let archived = seed_task(&conn);
        start(&conn, &archived, "background", None, BackgroundExecutor::Claude, BackgroundIntent::Work, None).unwrap();
        tasks::archive(&conn, &archived).unwrap();
        assert!(recent_with_tasks(&conn, 10).unwrap().is_empty());
    }

    #[test]
    fn runs_list_newest_first() {
        let conn = test_conn();
        let t = seed_task(&conn);
        let a = start(&conn, &t, "foreground", None, BackgroundExecutor::Claude, BackgroundIntent::Work, None).unwrap();
        conn.execute(
            "UPDATE task_runs SET started_at = datetime('now','-1 day') WHERE id = ?1",
            params![a.id],
        )
        .unwrap();
        let b = start(&conn, &t, "foreground", None, BackgroundExecutor::Claude, BackgroundIntent::Work, None).unwrap();
        let runs = list_for_task(&conn, &t).unwrap();
        assert_eq!(runs[0].id, b.id);
        assert_eq!(runs[1].id, a.id);
    }

    /// History records who actually ran, and keeps saying so after the task is
    /// re-pointed at a different agent. Deriving the executor from the task
    /// instead would rewrite the past every time the setting changed.
    #[test]
    fn a_runs_executor_survives_the_task_being_switched() {
        let conn = test_conn();
        let t = seed_task(&conn);
        let codex_run = start(&conn, &t, "background", None, BackgroundExecutor::Codex, BackgroundIntent::Work, None).unwrap();
        assert_eq!(codex_run.executor, BackgroundExecutor::Codex);

        tasks::update(
            &conn,
            &t,
            &tasks::TaskPatch {
                bg_executor: Some(BackgroundExecutor::Claude),
                ..Default::default()
            },
        )
        .unwrap();

        assert_eq!(
            get(&conn, &codex_run.id).unwrap().unwrap().executor,
            BackgroundExecutor::Codex,
            "switching the task rewrote what a past run says it ran under"
        );
    }

    /// `finish` deliberately does not touch `executor` — a completed run must
    /// not be able to change who produced it.
    #[test]
    fn finishing_a_run_cannot_rewrite_its_executor() {
        let conn = test_conn();
        let t = seed_task(&conn);
        let run = start(&conn, &t, "background", None, BackgroundExecutor::Codex, BackgroundIntent::Work, None).unwrap();
        finish(
            &conn,
            &run.id,
            &RunOutcome {
                // A caller passing the wrong thing must not matter.
                executor: BackgroundExecutor::Claude,
                status: "succeeded".into(),
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(
            get(&conn, &run.id).unwrap().unwrap().executor,
            BackgroundExecutor::Codex
        );
    }

    // self-healing

    /// Age a run's `started_at` by `minutes`, so the sweep's cutoff can be
    /// exercised without sleeping. Written through raw SQL because there is no
    /// legitimate API for backdating a run — which is the point.
    fn backdate(conn: &Connection, run_id: &str, minutes: i64) {
        conn.execute(
            "UPDATE task_runs SET started_at = datetime('now', ?2) WHERE id = ?1",
            params![run_id, format!("-{minutes} minutes")],
        )
        .unwrap();
    }

    /// **The bug this whole thing exists for.** `runner::gate` counts `running`
    /// background rows out of the DB, so a row stranded by a dead runner holds
    /// a concurrency slot forever — at the default `max_concurrent = 2`, two of
    /// them stop background execution permanently and the only symptom is that
    /// nothing ever runs again.
    #[test]
    fn a_stranded_run_stops_holding_its_concurrency_slot() {
        let conn = test_conn();
        let t = seed_task(&conn);
        let timeout = crate::db::meta::budget_settings(&conn).timeout_minutes;

        for _ in 0..2 {
            let run = start(&conn, &t, "background", None, BackgroundExecutor::Claude, BackgroundIntent::Work, None)
                .unwrap();
            backdate(&conn, &run.id, timeout + ABANDON_GRACE_MINUTES + 1);
        }
        assert_eq!(count_running_background(&conn).unwrap(), 2, "wedged");

        // The gate is the thing that was actually broken, so assert on the
        // gate — not merely on the row count it happens to be computed from.
        let settings = crate::db::meta::budget_settings(&conn);
        assert!(
            matches!(
                crate::runner::gate(
                    false,
                    &settings,
                    &crate::db::tasks::here(),
                    count_running_background(&conn).unwrap(),
                    0,
                    0,
                ),
                crate::runner::Gate::AtConcurrencyLimit { .. }
            ),
            "precondition: two stranded rows wedge the gate shut"
        );

        assert_eq!(sweep_abandoned(&conn).unwrap(), 2);
        assert_eq!(
            count_running_background(&conn).unwrap(),
            0,
            "the slots must come back, or the runner never works again"
        );
        assert!(
            matches!(
                crate::runner::gate(
                    false,
                    &settings,
                    &crate::db::tasks::here(),
                    count_running_background(&conn).unwrap(),
                    0,
                    0,
                ),
                crate::runner::Gate::Open { slots } if slots > 0
            ),
            "and the gate must reopen — that is the whole point"
        );
    }

    /// A LIVE run must survive: the sweep can run from any binary, even mid-batch elsewhere.
    // the sweep with more than one host

    /// Pretend a run belongs to another machine, with a heartbeat `beats_ago`
    /// minutes old (or none at all).
    fn make_foreign(conn: &Connection, run_id: &str, beats_ago: Option<i64>) {
        let hb = match beats_ago {
            Some(m) => format!("datetime('now','-{m} minutes')"),
            None => "NULL".to_string(),
        };
        conn.execute(
            &format!(
                "UPDATE task_runs SET host = 'some-other-machine', heartbeat_at = {hb}
                  WHERE id = ?1"
            ),
            params![run_id],
        )
        .unwrap();
    }

    /// Assert both outcomes in one call, or a sweep reclaiming nothing or everything passes. Both
    /// are old enough for the age rule, proving it no longer reaches foreign rows.
    #[test]
    fn a_live_run_on_another_host_is_never_swept_and_a_stale_one_is_reclaimed() {
        let conn = test_conn();
        let t = seed_task(&conn);

        let alive = start(&conn, &t, "background", None, BackgroundExecutor::Claude, BackgroundIntent::Work, None).unwrap();
        let dead = start(&conn, &t, "background", None, BackgroundExecutor::Claude, BackgroundIntent::Work, None).unwrap();

        // Both started long ago — under the pre-v20 rule both were sweepable.
        let timeout = crate::db::meta::budget_settings(&conn).timeout_minutes;
        backdate(&conn, &alive.id, timeout + ABANDON_GRACE_MINUTES + 60);
        backdate(&conn, &dead.id, timeout + ABANDON_GRACE_MINUTES + 60);

        make_foreign(&conn, &alive.id, Some(0)); // beating right now
        make_foreign(&conn, &dead.id, Some(HEARTBEAT_STALE_MINUTES + 1));

        assert_eq!(
            sweep_abandoned(&conn).unwrap(),
            1,
            "exactly one of the two should have been reclaimed"
        );
        assert_eq!(
            get(&conn, &alive.id).unwrap().unwrap().status,
            "running",
            "a heartbeating run on another host is alive, however old it is"
        );
        assert_eq!(
            get(&conn, &dead.id).unwrap().unwrap().status,
            STATUS_ABANDONED,
            "a run that stopped beating is gone, whoever owned it"
        );
    }

    /// A replica judges a foreign heartbeat against its last pull, not the wall clock; its own rows
    /// against now.
    #[test]
    fn a_replica_judges_a_foreign_heartbeat_by_its_last_pull() {
        let conn = test_conn();
        crate::sync::state::set_enabled(&conn, true).unwrap();
        crate::db::meta::set(
            &conn,
            crate::sync::state::KEY_LAST_PULL_AT,
            &crate::recurrence::to_iso(chrono::Utc::now() - chrono::Duration::minutes(6)),
        )
        .unwrap();
        let t = seed_task(&conn);
        let mk = || start(&conn, &t, "background", None, BackgroundExecutor::Claude, BackgroundIntent::Work, None).unwrap();
        let (seen_alive, seen_dead, mine) = (mk(), mk(), mk());
        make_foreign(&conn, &seen_alive.id, Some(HEARTBEAT_STALE_MINUTES + 2));
        make_foreign(&conn, &seen_dead.id, Some(HEARTBEAT_STALE_MINUTES + 7));
        conn.execute(
            "UPDATE task_runs SET heartbeat_at = datetime('now', ?2) WHERE id = ?1",
            params![mine.id, format!("-{} minutes", HEARTBEAT_STALE_MINUTES + 1)],
        )
        .unwrap();

        assert_eq!(sweep_abandoned(&conn).unwrap(), 2);
        let status = |id: &str| get(&conn, id).unwrap().unwrap().status;
        assert_eq!(status(&seen_alive.id), "running", "it was beating as of my last pull");
        assert_eq!(status(&seen_dead.id), STATUS_ABANDONED, "silent at the hub before my pull");
        assert_eq!(status(&mine.id), STATUS_ABANDONED, "my own heartbeat is local, so now is right");
    }

    /// The canonical node IS the hub: its copy of a foreign row is as fresh as
    /// the owner's last push, so it keeps judging against now — even if a
    /// stray `sync_last_pull_at` sits in its `app_meta`.
    #[test]
    fn the_canonical_node_judges_a_foreign_heartbeat_against_now() {
        let conn = test_conn();
        crate::sync::state::set_canonical(&conn, true).unwrap();
        crate::db::meta::set(
            &conn,
            crate::sync::state::KEY_LAST_PULL_AT,
            &crate::recurrence::to_iso(chrono::Utc::now() - chrono::Duration::hours(3)),
        )
        .unwrap();
        let t = seed_task(&conn);
        let run = start(&conn, &t, "background", None, BackgroundExecutor::Claude, BackgroundIntent::Work, None).unwrap();
        make_foreign(&conn, &run.id, Some(HEARTBEAT_STALE_MINUTES + 1));

        assert_eq!(sweep_abandoned(&conn).unwrap(), 1);
        assert_eq!(get(&conn, &run.id).unwrap().unwrap().status, STATUS_ABANDONED);
    }

    /// The gate counts only MY slots, or other hosts get stuck at `max_concurrent`.
    #[test]
    fn the_concurrency_gate_counts_only_this_hosts_runs() {
        let conn = test_conn();
        let t = seed_task(&conn);
        let mine = start(&conn, &t, "background", None, BackgroundExecutor::Claude, BackgroundIntent::Work, None).unwrap();
        let theirs = start(&conn, &t, "background", None, BackgroundExecutor::Claude, BackgroundIntent::Work, None).unwrap();
        make_foreign(&conn, &theirs.id, Some(0));

        assert_eq!(count_running_background(&conn).unwrap(), 1, "only mine holds my slot");
        assert_eq!(
            count_running_background_all_hosts(&conn).unwrap(),
            2,
            "but both are genuinely running somewhere"
        );
        let _ = mine;
    }

    /// Refuse foreign runs: `restore_checkpoint` would reset THIS machine's tree with a ref that
    /// was never here.
    #[test]
    fn a_foreign_run_is_refused_by_the_checkpoint_guard_and_the_message_names_the_host() {
        let conn = test_conn();
        let t = seed_task(&conn);
        let run = start(&conn, &t, "background", None, BackgroundExecutor::Claude, BackgroundIntent::Work, None).unwrap();

        assert!(ensure_local(&run).is_ok(), "a run I started is mine");

        make_foreign(&conn, &run.id, Some(0));
        let foreign = get(&conn, &run.id).unwrap().unwrap();
        let err = ensure_local(&foreign).unwrap_err().to_string();
        assert!(
            err.contains("some-other-machine"),
            "the refusal has to name the host to be actionable: {err}"
        );

        // And a legacy row still works, or every pre-v20 diff button breaks.
        conn.execute("UPDATE task_runs SET host = NULL WHERE id = ?1", params![run.id]).unwrap();
        let legacy = get(&conn, &run.id).unwrap().unwrap();
        assert!(ensure_local(&legacy).is_ok());
    }

    /// A foreign row with no heartbeat is never swept (pre-v20 or died early, can't tell); this
    /// test keeps that omission.
    #[test]
    fn a_foreign_run_with_no_heartbeat_is_left_for_its_own_host() {
        let conn = test_conn();
        let t = seed_task(&conn);
        let run = start(&conn, &t, "background", None, BackgroundExecutor::Claude, BackgroundIntent::Work, None).unwrap();

        let timeout = crate::db::meta::budget_settings(&conn).timeout_minutes;
        backdate(&conn, &run.id, timeout + ABANDON_GRACE_MINUTES + 600);
        make_foreign(&conn, &run.id, None);

        assert_eq!(sweep_abandoned(&conn).unwrap(), 0);
        assert_eq!(get(&conn, &run.id).unwrap().unwrap().status, "running");
    }

    /// Legacy rows (`host IS NULL`) must still be swept, or their slots are never reclaimed.
    #[test]
    fn a_legacy_row_with_no_host_is_still_swept_by_age() {
        let conn = test_conn();
        let t = seed_task(&conn);
        let run = start(&conn, &t, "background", None, BackgroundExecutor::Claude, BackgroundIntent::Work, None).unwrap();

        // Exactly what a pre-v20 binary leaves behind: no host, no heartbeat.
        conn.execute(
            "UPDATE task_runs SET host = NULL, heartbeat_at = NULL WHERE id = ?1",
            params![run.id],
        )
        .unwrap();
        let timeout = crate::db::meta::budget_settings(&conn).timeout_minutes;
        backdate(&conn, &run.id, timeout + ABANDON_GRACE_MINUTES + 1);

        assert_eq!(sweep_abandoned(&conn).unwrap(), 1);
        assert_eq!(get(&conn, &run.id).unwrap().unwrap().status, STATUS_ABANDONED);
    }

    /// A run this host started records who ran it, from the moment it exists.
    #[test]
    fn a_new_run_records_its_host_and_starts_beating_immediately() {
        let conn = test_conn();
        let t = seed_task(&conn);
        let run = start(&conn, &t, "background", None, BackgroundExecutor::Claude, BackgroundIntent::Work, None).unwrap();

        assert_eq!(run.host.as_deref(), Some(crate::host::host_id().as_str()));
        assert!(
            run.heartbeat_at.is_some(),
            "seeded at insert, so a run that dies in its opening seconds is \
             still judged by liveness rather than stranding its slot forever"
        );
    }

    #[test]
    fn a_live_run_is_never_swept() {
        let conn = test_conn();
        let t = seed_task(&conn);
        let fresh = start(&conn, &t, "background", None, BackgroundExecutor::Claude, BackgroundIntent::Work, None)
            .unwrap();

        // Just started.
        assert_eq!(sweep_abandoned(&conn).unwrap(), 0);
        // Still inside the wall-clock guard the runner enforces, so it could
        // legitimately still be going.
        let timeout = crate::db::meta::budget_settings(&conn).timeout_minutes;
        backdate(&conn, &fresh.id, timeout - 1);
        assert_eq!(sweep_abandoned(&conn).unwrap(), 0);
        // Past the timeout but inside the grace: still spared, deliberately.
        // Sweeping early costs more than sweeping late.
        backdate(&conn, &fresh.id, timeout + ABANDON_GRACE_MINUTES - 1);
        assert_eq!(sweep_abandoned(&conn).unwrap(), 0);
        assert_eq!(get(&conn, &fresh.id).unwrap().unwrap().status, "running");
    }

    /// Per-task clocks: a single cutoff would reclaim a live 60-minute run. Both sweep outcomes are
    /// asserted together, since a NULL modifier would silently reclaim nothing.
    #[test]
    fn a_run_is_judged_against_its_own_clock_not_the_global_one() {
        let conn = test_conn();
        let t = seed_task(&conn);
        let global = crate::db::meta::budget_settings(&conn).timeout_minutes;

        let long = start(
            &conn,
            &t,
            "background",
            None,
            BackgroundExecutor::Claude,
            BackgroundIntent::Work,
            Some(60),
        )
        .unwrap();
        let normal = start(
            &conn,
            &t,
            "background",
            None,
            BackgroundExecutor::Claude,
            BackgroundIntent::Work,
            Some(global),
        )
        .unwrap();
        // Old enough for the global clock, nowhere near the 60-minute one.
        let age = global + ABANDON_GRACE_MINUTES + 1;
        backdate(&conn, &long.id, age);
        backdate(&conn, &normal.id, age);

        assert_eq!(sweep_abandoned(&conn).unwrap(), 1, "exactly the default-clock run");
        assert_eq!(
            get(&conn, &long.id).unwrap().unwrap().status,
            "running",
            "a run given 60 minutes must not be reclaimed at {age}"
        );
        assert_eq!(get(&conn, &normal.id).unwrap().unwrap().status, STATUS_ABANDONED);

        // And it IS swept once past its own clock — otherwise a per-task
        // override would be a way to strand a slot forever.
        backdate(&conn, &long.id, 60 + ABANDON_GRACE_MINUTES + 1);
        assert_eq!(sweep_abandoned(&conn).unwrap(), 1);
    }

    /// NULL `timeout_minutes` (pre-v18) means the global clock; without `COALESCE` the sweep
    /// matches nothing.
    #[test]
    fn a_pre_v18_row_with_no_recorded_clock_falls_back_to_the_global() {
        let conn = test_conn();
        let t = seed_task(&conn);
        let legacy = start(
            &conn,
            &t,
            "background",
            None,
            BackgroundExecutor::Claude,
            BackgroundIntent::Work,
            None,
        )
        .unwrap();
        assert!(
            get(&conn, &legacy.id).unwrap().unwrap().timeout_minutes.is_none(),
            "the fixture must actually have a NULL clock or this proves nothing"
        );

        let global = crate::db::meta::budget_settings(&conn).timeout_minutes;
        backdate(&conn, &legacy.id, global + ABANDON_GRACE_MINUTES - 1);
        assert_eq!(sweep_abandoned(&conn).unwrap(), 0, "still inside the grace");
        backdate(&conn, &legacy.id, global + ABANDON_GRACE_MINUTES + 1);
        assert_eq!(sweep_abandoned(&conn).unwrap(), 1, "swept on the global clock");
    }

    /// The cutoff must be READ from settings; a hardcoded one would silently sweep healthy runs.
    #[test]
    fn the_cutoff_follows_the_configured_timeout() {
        let conn = test_conn();
        let t = seed_task(&conn);
        let run = start(&conn, &t, "background", None, BackgroundExecutor::Claude, BackgroundIntent::Work, None)
            .unwrap();
        backdate(&conn, &run.id, 60);

        let mut settings = crate::db::meta::budget_settings(&conn);
        settings.timeout_minutes = 120;
        crate::db::meta::save_budget_settings(&conn, &settings).unwrap();
        assert_eq!(sweep_abandoned(&conn).unwrap(), 0, "a 120m timeout spares a 60m run");

        settings.timeout_minutes = 20;
        crate::db::meta::save_budget_settings(&conn, &settings).unwrap();
        assert_eq!(sweep_abandoned(&conn).unwrap(), 1, "a 20m timeout does not");
    }

    /// `abandoned` is distinct: not `failed` (the runner usually died, gotcha #4) and not `timeout`
    /// (our guard didn't fire).
    #[test]
    fn an_abandoned_run_is_neither_failed_nor_timed_out() {
        let conn = test_conn();
        let t = seed_task(&conn);
        let run = start(&conn, &t, "background", None, BackgroundExecutor::Claude, BackgroundIntent::Work, None)
            .unwrap();
        backdate(&conn, &run.id, 999);
        sweep_abandoned(&conn).unwrap();

        let got = get(&conn, &run.id).unwrap().unwrap();
        assert_eq!(got.status, STATUS_ABANDONED);
        assert!(got.finished_at.is_some(), "a swept run must stop being open-ended");
        assert!(
            got.result_text.unwrap_or_default().contains("never recorded"),
            "it has to say what happened, or it reads as a mystery failure"
        );
    }

    /// A real outcome must never be overwritten. The sweep and a normal finish
    /// can race — a runner that reports at minute 36 against a 35-minute
    /// cutoff — and the recorded truth wins.
    #[test]
    fn the_sweep_cannot_rewrite_a_recorded_outcome() {
        let conn = test_conn();
        let t = seed_task(&conn);
        let run = start(&conn, &t, "background", None, BackgroundExecutor::Claude, BackgroundIntent::Work, None)
            .unwrap();
        finish(
            &conn,
            &run.id,
            &RunOutcome {
                status: "succeeded".into(),
                result_text: Some("the handoff".into()),
                ..Default::default()
            },
        )
        .unwrap();
        backdate(&conn, &run.id, 999);

        assert_eq!(sweep_abandoned(&conn).unwrap(), 0);
        let got = get(&conn, &run.id).unwrap().unwrap();
        assert_eq!(got.status, "succeeded");
        assert_eq!(got.result_text.as_deref(), Some("the handoff"));
    }

    /// Foreground runs have no wall clock to reason from — a session left open
    /// all day is legitimate — so the age-based sweep must not touch them. They
    /// are closed at spawn instead, and healed by `heal_foreground_runs`.
    #[test]
    fn the_sweep_leaves_foreground_runs_alone() {
        let conn = test_conn();
        let t = seed_task(&conn);
        let fg = start(&conn, &t, "foreground", None, BackgroundExecutor::Claude, BackgroundIntent::Work, None)
            .unwrap();
        backdate(&conn, &fg.id, 9999);
        assert_eq!(sweep_abandoned(&conn).unwrap(), 0);
        assert_eq!(get(&conn, &fg.id).unwrap().unwrap().status, "running");
    }

    /// The heal for the fossils: every foreground run the previous build
    /// created was left `running` with nothing anywhere able to close it.
    #[test]
    fn foreground_fossils_are_closed_and_dated_when_they_happened() {
        let conn = test_conn();
        let t = seed_task(&conn);
        let fg = start(&conn, &t, "foreground", None, BackgroundExecutor::Claude, BackgroundIntent::Work, None)
            .unwrap();
        backdate(&conn, &fg.id, 2880); // two days ago
        let started = get(&conn, &fg.id).unwrap().unwrap().started_at;

        assert_eq!(heal_foreground_runs(&conn).unwrap(), 1);
        let got = get(&conn, &fg.id).unwrap().unwrap();
        assert_eq!(got.status, FOREGROUND_STATUS);
        // Dated when it HAPPENED, not now — stamping the current time would
        // float a two-day-old session to the top of every newest-first list.
        assert_eq!(got.finished_at.as_deref(), Some(started.as_str()));

        // Idempotent: nothing left to heal on the next launch.
        assert_eq!(heal_foreground_runs(&conn).unwrap(), 0);
    }

    /// …and it must not reach across into background runs, which is where a
    /// mode filter is easy to drop. A live background run healed to
    /// "dispatched" would free a slot that is genuinely occupied.
    #[test]
    fn the_foreground_heal_never_touches_a_background_run() {
        let conn = test_conn();
        let t = seed_task(&conn);
        let bg = start(&conn, &t, "background", None, BackgroundExecutor::Claude, BackgroundIntent::Work, None)
            .unwrap();
        assert_eq!(heal_foreground_runs(&conn).unwrap(), 0);
        assert_eq!(get(&conn, &bg.id).unwrap().unwrap().status, "running");
        assert_eq!(count_running_background(&conn).unwrap(), 1);
    }

    /// Both new statuses must be accepted by `finish`, which validates against
    /// `RUN_STATUSES`. A status the DB layer writes but the validator rejects
    /// is a runtime error on a recovery path — the worst place for one.
    #[test]
    fn the_new_statuses_are_valid_run_statuses() {
        assert!(RUN_STATUSES.contains(&FOREGROUND_STATUS));
        assert!(RUN_STATUSES.contains(&STATUS_ABANDONED));
        assert!(is_terminal(FOREGROUND_STATUS));
        assert!(is_terminal(STATUS_ABANDONED));

        let conn = test_conn();
        let t = seed_task(&conn);
        let run = start(&conn, &t, "foreground", None, BackgroundExecutor::Claude, BackgroundIntent::Work, None)
            .unwrap();
        finish(&conn, &run.id, &RunOutcome { status: FOREGROUND_STATUS.into(), ..Default::default() })
            .unwrap();
        assert_eq!(get(&conn, &run.id).unwrap().unwrap().status, FOREGROUND_STATUS);
    }
    // the atomic claim

    fn queued_task(conn: &Connection, title: &str, writes: bool) -> crate::db::tasks::Task {
        crate::db::tasks::create(
            conn,
            &crate::db::tasks::NewTask {
                title: title.into(),
                status: Some("queued".into()),
                bg_allowed: Some(true),
                bg_writes_allowed: Some(writes),
                repo_path: Some("/tmp/repo".into()),
                ..Default::default()
            },
        )
        .unwrap()
    }

    /// The race the fold exists to close: two ticks each see one free slot,
    /// and the SECOND must lose inside the write lock rather than after it.
    #[test]
    fn the_concurrency_ceiling_is_re_checked_inside_the_claim() {
        let mut conn = crate::db::schema::test_conn();
        let a = queued_task(&conn, "a", false);
        let b = queued_task(&conn, "b", false);
        let here = crate::db::tasks::here();

        let first = claim_and_start(
            &mut conn, &here, &a.id, 1,
            BackgroundExecutor::Claude, BackgroundIntent::Work, 20,
        ).unwrap();
        assert!(first.is_some());

        // The gate said one slot; that slot is now taken. A second claim at the
        // same ceiling must come back empty rather than starting a second run.
        let second = claim_and_start(
            &mut conn, &here, &b.id, 1,
            BackgroundExecutor::Claude, BackgroundIntent::Work, 20,
        ).unwrap();
        assert!(
            second.is_none(),
            "two unattended agents started against a ceiling of one"
        );
        // ...and the loser is left QUEUED, not stranded in `in_progress` with no
        // run row — a task in that state is invisible to both the drain query
        // and the sweep, so it would never move again.
        assert_eq!(
            crate::db::tasks::get(&conn, &b.id).unwrap().unwrap().status,
            "queued"
        );
    }

    #[test]
    fn a_task_already_claimed_by_another_tick_yields_no_run() {
        let mut conn = crate::db::schema::test_conn();
        let t = queued_task(&conn, "t", false);
        let here = crate::db::tasks::here();
        assert!(claim_and_start(
            &mut conn, &here, &t.id, 4,
            BackgroundExecutor::Claude, BackgroundIntent::Work, 20,
        ).unwrap().is_some());
        assert!(
            claim_and_start(
                &mut conn, &here, &t.id, 4,
                BackgroundExecutor::Claude, BackgroundIntent::Work, 20,
            ).unwrap().is_none(),
            "the same task was dispatched twice"
        );
        assert_eq!(count_running_background(&conn).unwrap(), 1);
    }

    /// The checkpoint ref is named for the RUN; keyed on the task, a second run overwrites the
    /// first's snapshot and restore gets the wrong tree.
    #[test]
    fn two_runs_of_one_task_get_different_checkpoint_refs() {
        let mut conn = crate::db::schema::test_conn();
        let t = queued_task(&conn, "t", true);
        let here = crate::db::tasks::here();

        let mut refs = Vec::new();
        for _ in 0..2 {
            crate::db::tasks::update(
                &conn,
                &t.id,
                &crate::db::tasks::TaskPatch {
                    status: Some("queued".into()),
                    ..Default::default()
                },
            ).unwrap();
            let run = claim_and_start(
                &mut conn, &here, &t.id, 4,
                BackgroundExecutor::Claude, BackgroundIntent::Work, 20,
            ).unwrap().unwrap();
            let name = crate::checkpoint::ref_for_run(&run.id);
            set_checkpoint(&conn, &run.id, &name).unwrap();
            finish(
                &conn,
                &run.id,
                &RunOutcome { status: "succeeded".into(), ..Default::default() },
            )
            .unwrap();
            refs.push(name);
        }
        assert_ne!(
            refs[0], refs[1],
            "two runs of one task shared a checkpoint ref, so the second \
             overwrote the first's snapshot"
        );
        assert!(refs[0].starts_with(crate::checkpoint::REF_PREFIX));
    }

    /// A run row exists BEFORE the checkpoint is attempted, which is what lets
    /// a checkpoint failure be a recorded `failed` run instead of a task parked
    /// with no history at all.
    #[test]
    fn the_run_row_exists_before_any_checkpoint_is_attempted() {
        let mut conn = crate::db::schema::test_conn();
        let t = queued_task(&conn, "t", true);
        let run = claim_and_start(
            &mut conn, &crate::db::tasks::here(), &t.id, 4,
            BackgroundExecutor::Claude, BackgroundIntent::Work, 20,
        ).unwrap().unwrap();
        assert!(
            get(&conn, &run.id).unwrap().unwrap().scratch_dir.is_none(),
            "the run must start with no checkpoint — the ref is derived from its own id"
        );
        assert_eq!(list_for_task(&conn, &t.id).unwrap().len(), 1);
    }
}
