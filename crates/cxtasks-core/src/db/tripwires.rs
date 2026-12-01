//! The tripwire ATTEMPT — leased, recorded, and never written onto `tasks`.
//!
//! `tasks` carries the five stable columns (spec, cadence, policy, state,
//! tripped-at). Everything that changes while a check is merely being *tried*
//! — the pending request, the lease, the attempt counters, the last note —
//! lives here on a 1:1 row, `tripwire_runtime`. That split is invariant 26's
//! load-bearing half: sync applies whole-row post-images (`sync/apply.rs`), so
//! a "not yet, checked at 14:05" written onto `tasks` would rewrite the task
//! row the phone is editing at that moment. This table's rows clobber nothing
//! but themselves.
//!
//! # One state machine, both kinds
//!
//! ```text
//! list_due  → the task is LIVE, open (or a MONITOR, open or not), armed,
//!             past its date; the lease is
//!             absent or EXPIRED; and it is requested or its (backed-off)
//!             interval has elapsed
//! claim     → one CAS UPDATE: takes the lease iff nobody holds a live one
//! (run the check, outside any transaction)
//! record    → BEGIN IMMEDIATE; re-read; CAS on the lease id; write the
//!             outcome; move `tasks.tripwire_state` if it is a transition;
//!             comment; auto-complete; COMMIT. Notify AFTER commit, from the
//!             caller.
//! ```
//!
//! The lease expiry is the ONE reclaim rule. A runner that crashes after the
//! claim leaves nothing recorded and the request untouched; the lease expires
//! and the next tick re-runs it. Two processes sharing one SQLite DB cannot both run one
//! attempt. This is NOT a distributed lock; foreign health diagnostics never
//! claim or write this row. A late result from a reclaimed attempt
//! is dropped by `record`'s own CAS.
//!
//! # Reset, never deleted
//!
//! Clearing or re-arming a tripwire RESETS this row. It is removed only by the
//! cascade when its task is destroyed, which is what keeps every verb that
//! touches a tripwire out of `api::DELETES_ROWS` — a deletion travels only as a
//! verb, and there is none to record.
//!
//! # Monitors
//!
//! `tripwire_on_trip = 'monitor'` is a standing check, not a gate, and the one
//! place status stops mattering. `list_due` and `record` accept a done monitor
//! (only archive, trash or removing the spec stops the check); a trip or a
//! surfacing error on a done monitor REOPENS it to `todo`; completing it
//! re-arms it (`db::tasks::update`); and [`rearm_handled_monitors`] repairs a
//! done-and-tripped monitor that arrived without passing through that update,
//! by sync from an older build. Nothing has to REFUSE `done` — the runner is
//! the one execution site, so that is where the rule lives.
//!
//! Known limit, documented rather than solved: whole-row merge on this small
//! row can lose a phone's request that races a Mac attempt (re-issuable) or
//! re-check one early. If that ever bites, requests become an append-only
//! `tripwire_requests` table.

use std::collections::HashMap;

use rusqlite::{params, Connection, OptionalExtension};
use serde::{Deserialize, Serialize};

use crate::db::tasks::{self, Task, CLOSED_STATUSES, DEFER_PASSED, LIVE};
use crate::error::AppError;
use crate::tripwire::{self, OnTrip, Outcome, OutcomeKind, TripwireState};

/// One row of `tripwire_runtime`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Runtime {
    pub task_id: String,
    /// "Check now" — retained until the attempt that served it records.
    pub requested_at: Option<String>,
    pub lease_id: Option<String>,
    pub lease_host: Option<String>,
    /// `tasks.tripwire` as it read at claim time.
    pub lease_spec: Option<String>,
    /// The `requested_at` this attempt is serving, if any.
    pub lease_request_at: Option<String>,
    pub lease_expires_at: Option<String>,
    /// The last TERMINAL attempt.
    pub checked_at: Option<String>,
    /// `tripped` | `not_yet` | `error`.
    pub last_outcome: Option<String>,
    pub last_note: Option<String>,
    /// Consecutive errors. Any success resets it.
    pub failures: i64,
    pub updated_at: String,
}

const COLUMNS: &str = "task_id, requested_at, lease_id, lease_host, lease_spec, lease_request_at, \
     lease_expires_at, checked_at, last_outcome, last_note, failures, updated_at";

fn row_to_runtime(r: &rusqlite::Row) -> rusqlite::Result<Runtime> {
    Ok(Runtime {
        task_id: r.get(0)?,
        requested_at: r.get(1)?,
        lease_id: r.get(2)?,
        lease_host: r.get(3)?,
        lease_spec: r.get(4)?,
        lease_request_at: r.get(5)?,
        lease_expires_at: r.get(6)?,
        checked_at: r.get(7)?,
        last_outcome: r.get(8)?,
        last_note: r.get(9)?,
        failures: r.get(10)?,
        updated_at: r.get(11)?,
    })
}

/// Make the row exist. Idempotent; nothing on an existing row is touched.
pub fn ensure_runtime(conn: &Connection, task_id: &str) -> Result<(), AppError> {
    conn.execute(
        "INSERT OR IGNORE INTO tripwire_runtime (task_id) VALUES (?1)",
        params![task_id],
    )?;
    Ok(())
}

/// Back to "never checked": no request, no lease, no history. What a new or
/// changed spec, a clear, and a re-arm all do.
pub fn reset_runtime(conn: &Connection, task_id: &str) -> Result<(), AppError> {
    ensure_runtime(conn, task_id)?;
    conn.execute(
        "UPDATE tripwire_runtime
            SET requested_at = NULL, lease_id = NULL, lease_host = NULL, lease_spec = NULL,
                lease_request_at = NULL, lease_expires_at = NULL, checked_at = NULL,
                last_outcome = NULL, last_note = NULL, failures = 0,
                updated_at = strftime('%Y-%m-%d %H:%M:%f', 'now')
          WHERE task_id = ?1",
        params![task_id],
    )?;
    Ok(())
}

/// "Check now". Millisecond stamp so two requests inside one second are still
/// two requests — `record` compares it byte-wise against the one it served.
pub fn request_check(conn: &Connection, task_id: &str) -> Result<(), AppError> {
    ensure_runtime(conn, task_id)?;
    conn.execute(
        "UPDATE tripwire_runtime
            SET requested_at = strftime('%Y-%m-%d %H:%M:%f', 'now'),
                updated_at = datetime('now')
          WHERE task_id = ?1",
        params![task_id],
    )?;
    Ok(())
}

pub fn for_task(conn: &Connection, task_id: &str) -> Result<Option<Runtime>, AppError> {
    let sql = format!("SELECT {COLUMNS} FROM tripwire_runtime WHERE task_id = ?1");
    Ok(conn
        .query_row(&sql, params![task_id], row_to_runtime)
        .optional()?)
}

/// Every live task's runtime row, keyed by task id — what the board renders.
/// One query for the whole list, the `tagsByTask` shape.
pub fn runtime_map(conn: &Connection) -> Result<HashMap<String, Runtime>, AppError> {
    let cols = COLUMNS
        .split(", ")
        .map(|c| format!("r.{}", c.trim()))
        .collect::<Vec<_>>()
        .join(", ");
    let sql = format!(
        "SELECT {cols} FROM tripwire_runtime r
           JOIN tasks t ON t.id = r.task_id
          WHERE t.tripwire IS NOT NULL AND t.{LIVE}",
        LIVE = LIVE.replace(" AND ", " AND t.")
    );
    let mut stmt = conn.prepare(&sql)?;
    let rows = stmt
        .query_map([], row_to_runtime)?
        .collect::<Result<Vec<_>, _>>()?;
    Ok(rows.into_iter().map(|r| (r.task_id.clone(), r)).collect())
}

/// "Still being checked" as far as STATUS goes: open, or a standing check
/// (monitor or run watch), which the runner keeps checking while it is done.
const OPEN_OR_MONITOR: &str = "tripwire_on_trip IN ('monitor', 'run')";

/// A tripped monitor that keeps being checked so it can CLEAR ITSELF: any
/// tripped monitor not tagged [`tasks::STICKY_TAG`]. Written over the alias
/// `tasks` because the sticky predicate is correlated on that name.
fn rechecks_while_tripped_sql() -> String {
    format!(
        "(tasks.tripwire_on_trip = 'monitor' AND tasks.tripwire_state = 'tripped' AND NOT {})",
        tasks::is_sticky_sql()
    )
}

/// The Rust twin of [`rechecks_while_tripped_sql`], for `record`'s re-read.
/// Monitors only: a tripped RUN watch is cleared by its run, never by a
/// re-check, so it can't start a second run on the same event.
fn rechecks_while_tripped(conn: &Connection, task: &Task) -> Result<bool, AppError> {
    if OnTrip::from_db(task.tripwire_on_trip.as_deref()) != OnTrip::Monitor
        || task.tripwire.is_none()
        || task.tripwire_state.as_deref().map(TripwireState::from_db) != Some(TripwireState::Tripped)
    {
        return Ok(false);
    }
    let sql = format!("SELECT NOT {} FROM tasks WHERE id = ?1", tasks::is_sticky_sql());
    Ok(conn.query_row(&sql, params![task.id], |r| r.get::<_, bool>(0))?)
}

/// The lease predicate: nobody holds one, or the one held has expired.
const LEASE_FREE: &str = "(r.lease_id IS NULL OR datetime(r.lease_expires_at) < datetime('now'))";

/// Armed tripwires whose check is due now, oldest-requested first.
///
/// SQL decides everything about the TASK — live, open, armed, past its date —
/// and the lease; the cadence arithmetic is [`tripwire::is_due`], applied in
/// Rust so the backoff table is tested as a table. A task with a spec but no
/// runtime row (hand-written, or a client that knew the column and not the
/// rule) gets one made here, because `claim` needs a row to CAS against.
pub fn list_due(conn: &Connection, limit: usize) -> Result<Vec<(Task, Runtime)>, AppError> {
    let closed = tasks::closed_list();
    let sql = format!(
        "SELECT tasks.id, r.task_id IS NOT NULL
           FROM tasks
           LEFT JOIN tripwire_runtime r ON r.task_id = tasks.id
          WHERE {LIVE}
            AND (tasks.status NOT IN ({closed}) OR tasks.{OPEN_OR_MONITOR})
            AND tasks.tripwire IS NOT NULL
            AND (tasks.tripwire_state = 'armed' OR {rechecks})
            AND {DEFER_PASSED}
            AND (r.task_id IS NULL OR {LEASE_FREE})
          ORDER BY (r.requested_at IS NULL) ASC, COALESCE(r.checked_at, '') ASC, tasks.created_at ASC",
        rechecks = rechecks_while_tripped_sql(),
    );
    let mut stmt = conn.prepare(&sql)?;
    let candidates: Vec<(String, bool)> = stmt
        .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, bool>(1)?)))?
        .collect::<Result<Vec<_>, _>>()?;

    let now = chrono::Utc::now();
    let mut out = Vec::new();
    for (id, has_runtime) in candidates {
        if !has_runtime {
            ensure_runtime(conn, &id)?;
        }
        let Some(task) = tasks::get(conn, &id)? else { continue };
        let Some(rt) = for_task(conn, &id)? else { continue };
        let checked = rt.checked_at.as_deref().and_then(tripwire::parse_stamp);
        if tripwire::is_due(
            task.tripwire_every_minutes,
            rt.failures,
            checked,
            rt.requested_at.is_some(),
            now,
        ) {
            out.push((task, rt));
            if out.len() >= limit {
                break;
            }
        }
    }
    Ok(out)
}

/// Take the lease. One UPDATE, one CAS: the row must have no live lease.
/// `true` = ours. `spec` is the task's spec as read now, so `record` can tell
/// whether the user changed the condition while the attempt ran.
pub fn claim(
    conn: &Connection,
    task_id: &str,
    lease_id: &str,
    host: &str,
    spec: &str,
    expires_minutes: i64,
) -> Result<bool, AppError> {
    let n = conn.execute(
        "UPDATE tripwire_runtime
            SET lease_id = ?2, lease_host = ?3, lease_spec = ?4,
                lease_request_at = requested_at,
                lease_expires_at = datetime('now', '+' || ?5 || ' minutes'),
                updated_at = datetime('now')
          WHERE task_id = ?1
            AND (lease_id IS NULL OR datetime(lease_expires_at) < datetime('now'))
            AND EXISTS (SELECT 1 FROM tasks t WHERE t.id = ?1
                        AND t.tripwire = ?4 AND (t.run_on IS NULL OR t.run_on = ?3))",
        params![task_id, lease_id, host, spec, expires_minutes],
    )?;
    Ok(n == 1)
}

/// Inactivity starts at the latest real answer or request. A reset has neither,
/// so its own timestamp starts a fresh clock, never the task's creation date.
/// Claims may refresh a never-checked clock too: activity is evidence of life.
/// Settle every agent-check lease whose run was reclaimed as abandoned.
///
/// An agent check's lease id IS its run id. When the process running it dies
/// (a runner restart mid-check, a panic in the parse), [`sweep_abandoned`]
/// marks the run `abandoned` but nothing touched `tripwire_runtime`, so the
/// lease sat there until its own expiry and the task could not be checked
/// again for up to the check's timeout plus grace (2026-11-19: T680 waited 25
/// minutes behind a run a ship restart had killed). Recorded as an ERROR, not
/// just released: a check that dies every time must back off and surface after
/// the usual threshold rather than retry every sweep at a check's full cost.
/// Only this host's leases — each host settles its own checks.
///
/// [`sweep_abandoned`]: crate::db::runs::sweep_abandoned
pub fn settle_abandoned_check_leases(conn: &Connection) -> Result<usize, AppError> {
    let me = crate::host::host_id();
    let stranded: Vec<(String, String)> = {
        let mut stmt = conn.prepare(
            "SELECT r.task_id, r.lease_id FROM tripwire_runtime r
               JOIN task_runs t ON t.id = r.lease_id
              WHERE t.status = 'abandoned' AND (r.lease_host IS NULL OR r.lease_host = ?1)",
        )?;
        let rows = stmt.query_map(params![me], |row| Ok((row.get(0)?, row.get(1)?)))?;
        rows.collect::<Result<_, _>>()?
    };
    let outcome = Outcome::Error(
        "The check's run was reclaimed as abandoned: its process ended before a verdict was \
         recorded (a runner restart or crash mid-check)."
            .into(),
    );
    let mut n = 0;
    for (task_id, lease_id) in stranded {
        record(conn, &task_id, &lease_id, &outcome)?;
        n += 1;
    }
    if n > 0 {
        log::warn!("settled {n} tripwire lease(s) held by abandoned check runs");
    }
    Ok(n)
}

pub fn inactive_since(rt: &Runtime) -> Option<chrono::DateTime<chrono::Utc>> {
    let checked = rt.checked_at.as_deref().and_then(tripwire::parse_stamp);
    let requested = rt.requested_at.as_deref().and_then(tripwire::parse_stamp);
    checked.into_iter().chain(requested).max()
        .or_else(|| tripwire::parse_stamp(&rt.updated_at))
}

/// A bystander's observation, not a check. Append-only comments already sync
/// independently of the owner. The deterministic key bounds this to one warning
/// per spec/assignment/inactivity episode across reporters, including offline ones.
/// Never change tasks or runtime here: a stale observation must not invalidate
/// an owner's live attempt, consume a request, or impose failure backoff.
pub fn warn_inactive(
    conn: &Connection,
    task: &Task,
    runtime: &Runtime,
    note: &str,
) -> Result<bool, AppError> {
    // Keep this tuple byte-identical to tasks::health_warning_sql!: using the
    // observation's inputs, rather than its arrival time, expires stale warnings
    // even when a foreign machine posts one after the owner's real answer.
    let key = serde_json::to_string(&(
        &task.id, &task.tripwire, &task.run_on, &runtime.checked_at, &runtime.requested_at,
        if runtime.checked_at.is_none() && runtime.requested_at.is_none() { Some(&runtime.updated_at) } else { None },
    )).map_err(|e| AppError::General(e.to_string()))?;
    let id = format!("tripwire-health:{key}");
    let n = conn.execute(
        "INSERT INTO task_comments (id, task_id, author, body)
         VALUES (?1, ?2, 'tripwire', ?3) ON CONFLICT(id) DO NOTHING",
        params![id, task.id, format!("Tripwire health warning (observation, not a check) · {}\n\n{note}",
            task.tripwire.as_deref().unwrap_or("?"))],
    )?;
    Ok(n == 1)
}

/// What `record` did, and therefore what the caller should announce.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Recorded {
    /// The attempt no longer owned its lease (reclaimed, or the task changed
    /// under it). Nothing was written except releasing the lease.
    pub discarded: bool,
    /// A state change on `tasks` happened — the thing worth a banner.
    pub transition: Option<Transition>,
    /// Consecutive failures after this attempt.
    pub failures: i64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Transition {
    Tripped {
        title: String,
        note: String,
        /// `tripwire_on_trip = 'complete'` fired and the task is done.
        completed: bool,
    },
    Failed {
        title: String,
        note: String,
        failures: i64,
    },
}

// Test seam: fail inside the transaction after the state has been written,
// to prove nothing half-applies. Thread-local, because the test harness runs
// tests in parallel on their own threads and a process-wide flag would fire
// inside whichever test happened to be mid-`record`.
#[cfg(test)]
thread_local! {
    pub(crate) static FAIL_AFTER_TRANSITION: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Record an attempt's outcome — the ONE transaction.
///
/// 1. Re-read: the lease must still be ours, and the task must still be live,
///    open, armed and carrying the spec we claimed. Anything else is DISCARD —
///    release the lease, write nothing else. The user finished or changed the
///    task while the check ran, and their change wins.
/// 2. CAS-update the runtime row: clear the lease, stamp `checked_at`, record
///    the outcome, bump or reset `failures`, and clear `requested_at` only if
///    it is the request this attempt served.
/// 3. On a trip: `tasks.tripwire_state = 'tripped'`, a comment with the
///    evidence, and — when the policy says so — `complete_with_recurrence`,
///    which opens no transaction of its own and so composes here. On the
///    error that crosses the threshold: `tripwire_state = 'error'` and a
///    comment. A not-yet touches `tasks` not at all.
///
/// Notification is the CALLER's job, after this returns — a banner posted
/// inside a transaction that then rolls back announces something that did not
/// happen.
pub fn record(
    conn: &Connection,
    task_id: &str,
    lease_id: &str,
    outcome: &Outcome,
) -> Result<Recorded, AppError> {
    record_with_run(conn, task_id, lease_id, outcome, None)
}

/// Settle acceptance and the agent's run in one transaction. A discarded result
/// keeps its report and token usage but is never advertised as succeeded.
pub fn record_check(
    conn: &Connection,
    task_id: &str,
    run_id: &str,
    outcome: &Outcome,
    run_outcome: &crate::db::runs::RunOutcome,
) -> Result<Recorded, AppError> {
    record_with_run(conn, task_id, run_id, outcome, Some(run_outcome))
}

fn record_with_run(
    conn: &Connection,
    task_id: &str,
    lease_id: &str,
    outcome: &Outcome,
    run_outcome: Option<&crate::db::runs::RunOutcome>,
) -> Result<Recorded, AppError> {
    conn.execute_batch("BEGIN IMMEDIATE")?;
    let result = (|| -> Result<Recorded, AppError> {
        if run_outcome.is_some() {
            let run = crate::db::runs::get(conn, lease_id)?
                .filter(|r| r.task_id == task_id && r.intent == crate::intent::BackgroundIntent::Check)
                .ok_or_else(|| AppError::Validation("not this task's check run".into()))?;
            if run.status != "running" {
                let disposition = run.result_text.as_deref().unwrap_or("");
                if run.status != "discarded" && !disposition.starts_with("Tripwire result: accepted.") {
                    return Err(AppError::Validation("check run ended without accepting a result".into()));
                }
                return Ok(Recorded { discarded: run.status == "discarded", transition: None, failures: 0 });
            }
        }
        let discarded = |conn: &Connection| -> Result<Recorded, AppError> {
            conn.execute(
                "UPDATE tripwire_runtime
                    SET lease_id = NULL, lease_host = NULL, lease_spec = NULL,
                        lease_request_at = NULL, lease_expires_at = NULL,
                        updated_at = datetime('now')
                  WHERE task_id = ?1 AND lease_id = ?2",
                params![task_id, lease_id],
            )?;
            Ok(Recorded { discarded: true, transition: None, failures: 0 })
        };

        let Some(rt) = for_task(conn, task_id)?.filter(|r| r.lease_id.as_deref() == Some(lease_id))
        else {
            // Reclaimed by a later attempt, or reset by the user. Our result is
            // about a check nobody is waiting for any more.
            return Ok(Recorded { discarded: true, transition: None, failures: 0 });
        };
        let Some(task) = tasks::get(conn, task_id)? else {
            return discarded(conn);
        };
        let closed = CLOSED_STATUSES.contains(&task.status.as_str());
        let monitor = task.is_monitor();
        // A tripped, non-sticky monitor is re-checked so it can clear itself.
        // Its attempt is still ours; what it may do is narrower (below).
        let rechecking = rechecks_while_tripped(conn, &task)?;
        let cancelled: bool = conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM task_runs WHERE id=?1 AND cancel_requested_at IS NOT NULL)",
            params![lease_id], |r| r.get(0),
        )?;
        let still_ours = !cancelled && task.deleted_at.is_none()
            && task.archived_at.is_none()
            && (!closed || monitor)
            && (task.tripwire_armed() || rechecking)
            && task.tripwire.as_deref() == rt.lease_spec.as_deref()
            && task.run_on.as_deref().is_none_or(|id| Some(id) == rt.lease_host.as_deref());
        if !still_ours {
            return discarded(conn);
        }

        let note = tripwire::bound_note(outcome.note());
        let kind = outcome.kind();
        let n = conn.execute(
            "UPDATE tripwire_runtime
                SET lease_id = NULL, lease_host = NULL, lease_spec = NULL,
                    lease_request_at = NULL, lease_expires_at = NULL,
                    checked_at = datetime('now'),
                    last_outcome = ?3,
                    last_note = ?4,
                    failures = CASE WHEN ?3 = 'error' THEN failures + 1 ELSE 0 END,
                    requested_at = CASE WHEN requested_at IS lease_request_at THEN NULL
                                        ELSE requested_at END,
                    updated_at = datetime('now')
              WHERE task_id = ?1 AND lease_id = ?2",
            params![task_id, lease_id, kind.as_str(), note],
        )?;
        if n == 0 {
            return Ok(Recorded { discarded: true, transition: None, failures: 0 });
        }
        let failures: i64 = conn.query_row(
            "SELECT failures FROM tripwire_runtime WHERE task_id = ?1",
            params![task_id],
            |r| r.get(0),
        )?;

        let spec = task.tripwire.clone().unwrap_or_default();
        let transition = match kind {
            // Still true on a re-check: stay tripped, quietly. No banner, and a
            // comment only when the finding itself changed, so a monitor that
            // stays true for a month doesn't post thirty identical notes.
            OutcomeKind::Tripped if rechecking => {
                if rt.last_note.as_deref().unwrap_or("") != note {
                    let evidence = if note.is_empty() { "(no output)" } else { note.as_str() };
                    crate::db::comments::add(
                        conn,
                        task_id,
                        crate::db::comments::AUTHOR_TRIPWIRE,
                        &format!("Still tripped, finding updated · {spec}\n\n{evidence}"),
                    )?;
                }
                None
            }
            // False on a re-check: the problem went away by itself. Back to
            // armed, which takes it off Today, and say so in the log.
            OutcomeKind::NotYet if rechecking => {
                conn.execute(
                    "UPDATE tasks
                        SET tripwire_state = 'armed', tripwire_tripped_at = NULL,
                            updated_at = datetime('now')
                      WHERE id = ?1",
                    params![task_id],
                )?;
                crate::db::comments::add(
                    conn,
                    task_id,
                    crate::db::comments::AUTHOR_TRIPWIRE,
                    &format!(
                        "Cleared on its own · {spec}\n\nThe check came back false, so this \
                         monitor is watching again and is off Today."
                    ),
                )?;
                None
            }
            OutcomeKind::Tripped => {
                conn.execute(
                    "UPDATE tasks
                        SET tripwire_state = 'tripped', tripwire_tripped_at = datetime('now'),
                            updated_at = datetime('now')
                      WHERE id = ?1",
                    params![task_id],
                )?;
                let evidence = if note.is_empty() { "(no output)" } else { note.as_str() };
                // Decided BEFORE this trip's comment is written, so the
                // same-evidence test compares against earlier trips only.
                let watch = if task.is_run_watch() {
                    Some(watch_refusal(conn, &task, &format!("Tripwire tripped · {spec}\n\n{evidence}"))?)
                } else {
                    None
                };
                // An `agent:` check's lease IS its run id (`runs::start_check`),
                // and that run row holds the check's whole final message. The
                // note above keeps NOTE_CHARS of it, so say where the rest is —
                // a report longer than a sentence is otherwise unreachable from
                // a session, which only sees this comment.
                let report = if crate::db::runs::get(conn, lease_id)?
                    .is_some_and(|r| r.task_id == task_id)
                {
                    format!(
                        "\n\nFull report: get_task with run_id \"{lease_id}\", or this run in the task's activity."
                    )
                } else {
                    String::new()
                };
                crate::db::comments::add(
                    conn,
                    task_id,
                    crate::db::comments::AUTHOR_TRIPWIRE,
                    &format!("Tripwire tripped · {spec}\n\n{evidence}{report}"),
                )?;
                let completed = OnTrip::from_db(task.tripwire_on_trip.as_deref()) == OnTrip::Complete;
                if completed {
                    // No `result`: the evidence is already in the log under
                    // its own author, and a "foreground session" handoff row
                    // would misdescribe what happened.
                    crate::recurrence::complete_with_recurrence(conn, task_id, None)?;
                }
                if let Some(refusal) = watch {
                    start_watch_run(conn, &task, refusal)?;
                } else if monitor && closed {
                    reopen(conn, task_id)?;
                }
                Some(Transition::Tripped { title: task.title.clone(), note: note.clone(), completed })
            }
            OutcomeKind::NotYet => None,
            OutcomeKind::Error => {
                if failures >= tripwire::failure_threshold(task.tripwire_every_minutes) {
                    conn.execute(
                        "UPDATE tasks
                            SET tripwire_state = 'error', updated_at = datetime('now')
                          WHERE id = ?1",
                        params![task_id],
                    )?;
                    // "Back on the board" has to be true for a done monitor too.
                    if monitor && closed {
                        reopen(conn, task_id)?;
                    }
                    let times = if failures == 1 { String::new() } else { format!(" ({failures}× in a row)") };
                    crate::db::comments::add(
                        conn,
                        task_id,
                        crate::db::comments::AUTHOR_TRIPWIRE,
                        &format!(
                            "Tripwire check failed{times} · {spec}\n\n{}\n\nThe task is back on the \
                             board so this is seen. Fix the check and re-arm.",
                            if note.is_empty() { "(no detail)" } else { note.as_str() }
                        ),
                    )?;
                    Some(Transition::Failed { title: task.title.clone(), note: note.clone(), failures })
                } else {
                    None
                }
            }
        };

        #[cfg(test)]
        if FAIL_AFTER_TRANSITION.with(|f| f.get()) {
            return Err(AppError::General("injected failure after the transition".into()));
        }

        Ok(Recorded { discarded: false, transition, failures })
    })();

    let result = result.and_then(|recorded| {
        if let Some(outcome) = run_outcome {
            let mut settled = outcome.clone();
            let disposition = if recorded.discarded { "discarded (task changed or lease lost)" } else { "accepted" };
            if recorded.discarded {
                settled.status = "discarded".into();
            }
            settled.result_text = Some(format!(
                "Tripwire result: {disposition}.\n\n{}",
                outcome.result_text.as_deref().unwrap_or("")
            ));
            crate::db::runs::finish(conn, lease_id, &settled)?;
        }
        Ok(recorded)
    });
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

/// The start of this task's most recent background WORK run that succeeded
/// (`ready_for_review` or `succeeded`), as UTC ISO-8601 with a trailing `Z` —
/// what a run watch's script receives as `CXTASKS_SINCE`. Derived from
/// `task_runs`, so it needs no column and travels with the run rows.
pub fn watch_since(conn: &Connection, task_id: &str) -> Result<Option<String>, AppError> {
    Ok(conn
        .query_row(
            "SELECT strftime('%Y-%m-%dT%H:%M:%SZ', started_at) FROM task_runs
              WHERE task_id = ?1 AND mode = 'background' AND intent = 'work'
                AND status IN ('ready_for_review', 'succeeded')
              ORDER BY datetime(started_at) DESC LIMIT 1",
            params![task_id],
            |r| r.get::<_, Option<String>>(0),
        )
        .optional()?
        .flatten())
}

/// The evidence of the trip the last successful run handled: the newest
/// tripwire comment written before that run started. `None` when no run has
/// succeeded yet. Compared without the agent check's "Full report" pointer,
/// which names a fresh run id every time.
fn handled_evidence(conn: &Connection, task_id: &str) -> Result<Option<String>, AppError> {
    let Some(since) = watch_since(conn, task_id)? else { return Ok(None) };
    Ok(conn
        .query_row(
            "SELECT body FROM task_comments
              WHERE task_id = ?1 AND author = ?2 AND body LIKE 'Tripwire tripped%'
                AND datetime(created_at) <= datetime(?3)
              ORDER BY datetime(created_at) DESC, rowid DESC LIMIT 1",
            params![task_id, crate::db::comments::AUTHOR_TRIPWIRE, since],
            |r| r.get::<_, String>(0),
        )
        .optional()?
        .map(|b| strip_report(&b).to_string()))
}

fn strip_report(body: &str) -> &str {
    body.split("\n\nFull report:").next().unwrap_or(body).trim_end()
}

/// Why a run watch's trip can't start its run, or `None` when it can.
fn watch_refusal(conn: &Connection, task: &Task, evidence: &str) -> Result<Option<String>, AppError> {
    if task.repo_path.as_deref().map(str::trim).is_none_or(str::is_empty) {
        return Ok(Some("it has no repo, so there is nowhere to run it. Set repo_path".into()));
    }
    if !task.bg_allowed {
        return Ok(Some("background runs are off for it. Turn them on (bg_allowed)".into()));
    }
    if task.blocked_reason.as_deref().is_some_and(|r| !r.trim().is_empty()) {
        return Ok(Some("it is held, waiting on something else. Clear the hold".into()));
    }
    let decision: bool = conn.query_row(
        &format!("SELECT {} FROM tasks WHERE id = ?1", tasks::is_decision_sql()),
        params![task.id],
        |r| r.get(0),
    )?;
    if decision {
        return Ok(Some("it is tagged as a decision, which only a person makes".into()));
    }
    if handled_evidence(conn, &task.id)?.as_deref() == Some(strip_report(evidence)) {
        return Ok(Some(
            "this is the same evidence the last successful run already handled, so the check \
             script is probably ignoring CXTASKS_SINCE. Fix the script, then complete this task \
             to re-arm it"
                .into(),
        ));
    }
    Ok(None)
}

/// A run watch tripped: queue the task for its run, or surface it and say why
/// not ([`watch_refusal`]). Inside `record`'s transaction, after the evidence
/// comment.
fn start_watch_run(conn: &Connection, task: &Task, refusal: Option<String>) -> Result<(), AppError> {
    match refusal {
        None => {
            tasks::update(
                conn,
                &task.id,
                &tasks::TaskPatch { status: Some("queued".into()), ..Default::default() },
            )?;
        }
        Some(why) => {
            if CLOSED_STATUSES.contains(&task.status.as_str()) {
                reopen(conn, &task.id)?;
            }
            crate::db::comments::add(
                conn,
                &task.id,
                crate::db::comments::AUTHOR_TRIPWIRE,
                &format!("Run not started: {why}."),
            )?;
        }
    }
    Ok(())
}

/// A done monitor that tripped goes back to `todo` — the ordinary status
/// write, so `completed_at` clears in the one place the lifecycle is kept.
fn reopen(conn: &Connection, task_id: &str) -> Result<(), AppError> {
    tasks::update(
        conn,
        task_id,
        &tasks::TaskPatch { status: Some("todo".into()), ..Default::default() },
    )?;
    Ok(())
}

/// Re-arm every monitor that is done but still `tripped` / `error` — the
/// backstop for a completion that arrived without passing through
/// `db::tasks::update`'s monitor rule: a post-image synced from an older
/// build, the iPhone talking to an older server, a hand edit. Through the
/// same patch the Re-arm button sends, so the runtime row resets identically.
/// Run by the runner at the top of every tick; returns the ids it re-armed.
pub fn rearm_handled_monitors(conn: &Connection) -> Result<Vec<String>, AppError> {
    let closed = tasks::closed_list();
    let sql = format!(
        "SELECT id FROM tasks
          WHERE {LIVE}
            AND tripwire IS NOT NULL
            AND {OPEN_OR_MONITOR}
            AND status IN ({closed})
            AND COALESCE(tripwire_state, 'armed') <> 'armed'"
    );
    let ids: Vec<String> = conn
        .prepare(&sql)?
        .query_map([], |r| r.get(0))?
        .collect::<Result<Vec<_>, _>>()?;
    for id in &ids {
        tasks::update(
            conn,
            id,
            &tasks::TaskPatch { tripwire_state: Some("armed".into()), ..Default::default() },
        )?;
    }
    Ok(ids)
}

/// What `--status` prints.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Counts {
    pub armed: i64,
    pub due_now: i64,
    pub leased: i64,
}

pub fn counts(conn: &Connection) -> Result<Counts, AppError> {
    let armed: i64 = conn.query_row(
        &format!(
            "SELECT COUNT(*) FROM tasks
              WHERE {LIVE} AND tripwire IS NOT NULL AND tripwire_state = 'armed'"
        ),
        [],
        |r| r.get(0),
    )?;
    let leased: i64 = conn.query_row(
        "SELECT COUNT(*) FROM tripwire_runtime r
          WHERE r.lease_id IS NOT NULL AND datetime(r.lease_expires_at) >= datetime('now')",
        [],
        |r| r.get(0),
    )?;
    let due_now = list_due(conn, usize::MAX)?.len() as i64;
    Ok(Counts { armed, due_now, leased })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::schema::test_conn;
    use crate::db::tasks::{create, update, NewTask, TaskPatch};

    fn armed(conn: &Connection, every: Option<i64>) -> Task {
        create(
            conn,
            &NewTask {
                title: "wait for it".into(),
                tripwire: Some("script:always-true".into()),
                tripwire_every_minutes: every,
                ..Default::default()
            },
        )
        .unwrap()
    }

    fn claimed(conn: &Connection, t: &Task, lease: &str) -> bool {
        claim(conn, &t.id, lease, "mac", t.tripwire.as_deref().unwrap(), 5).unwrap()
    }

    // ── claim ──────────────────────────────────────────────────────────────

    /// Two claimers, one lease. The second runner process — a hand-run
    /// `--once` beside the LaunchAgent — must find the row taken.
    #[test]
    fn a_live_lease_admits_exactly_one_claimer() {
        let conn = test_conn();
        let t = armed(&conn, Some(5));
        assert!(claimed(&conn, &t, "lease-a"));
        assert!(!claimed(&conn, &t, "lease-b"), "a live lease must refuse a second claimer");
        let rt = for_task(&conn, &t.id).unwrap().unwrap();
        assert_eq!(rt.lease_id.as_deref(), Some("lease-a"));
        assert_eq!(rt.lease_host.as_deref(), Some("mac"));
        assert_eq!(rt.lease_spec.as_deref(), Some("script:always-true"));
    }

    /// The one reclaim rule: expiry. A crashed runner's lease is taken over
    /// by the next tick with nothing else needing to notice.
    #[test]
    fn an_expired_lease_is_reclaimable() {
        let conn = test_conn();
        let t = armed(&conn, Some(5));
        assert!(claimed(&conn, &t, "lease-a"));
        conn.execute(
            "UPDATE tripwire_runtime SET lease_expires_at = '2000-01-01 00:00:00' WHERE task_id = ?1",
            params![t.id],
        )
        .unwrap();
        assert!(claimed(&conn, &t, "lease-b"));
        assert_eq!(for_task(&conn, &t.id).unwrap().unwrap().lease_id.as_deref(), Some("lease-b"));
        // And the reclaimed attempt's late result is dropped.
        let r = record(&conn, &t.id, "lease-a", &Outcome::Tripped("late".into())).unwrap();
        assert!(r.discarded);
        let after = tasks::get(&conn, &t.id).unwrap().unwrap();
        assert!(after.tripwire_armed(), "a stale attempt must not move the state");
    }

    /// A leased row is not due, so a second tick cannot double-claim through
    /// `list_due` either.
    #[test]
    fn a_leased_row_is_not_listed_as_due() {
        let conn = test_conn();
        let t = armed(&conn, Some(5));
        assert_eq!(list_due(&conn, 10).unwrap().len(), 1);
        assert!(claimed(&conn, &t, "lease-a"));
        assert!(list_due(&conn, 10).unwrap().is_empty());
    }

    // ── record ─────────────────────────────────────────────────────────────

    #[test]
    fn not_yet_records_the_attempt_and_moves_nothing_on_the_task() {
        let conn = test_conn();
        let t = armed(&conn, Some(5));
        assert!(claimed(&conn, &t, "l1"));
        let r = record(&conn, &t.id, "l1", &Outcome::NotYet("0 users".into())).unwrap();
        assert!(!r.discarded);
        assert!(r.transition.is_none());
        let rt = for_task(&conn, &t.id).unwrap().unwrap();
        assert!(rt.lease_id.is_none());
        assert!(rt.checked_at.is_some());
        assert_eq!(rt.last_outcome.as_deref(), Some("not_yet"));
        assert_eq!(rt.last_note.as_deref(), Some("0 users"));
        assert_eq!(rt.failures, 0);
        let after = tasks::get(&conn, &t.id).unwrap().unwrap();
        assert!(after.tripwire_armed());
        assert!(crate::db::comments::for_task(&conn, &t.id).unwrap().is_empty());
        // Just checked, so not due again for five minutes.
        assert!(list_due(&conn, 10).unwrap().is_empty());
    }

    #[test]
    fn a_changed_spec_mid_attempt_discards_the_result() {
        let conn = test_conn();
        let t = armed(&conn, Some(5));
        assert!(claimed(&conn, &t, "l1"));
        // The user re-pointed the tripwire while the script ran.
        update(
            &conn,
            &t.id,
            &TaskPatch { tripwire: Some(Some("script:something-else".into())), ..Default::default() },
        )
        .unwrap();
        let r = record(&conn, &t.id, "l1", &Outcome::Tripped("yes".into())).unwrap();
        assert!(r.discarded);
        let after = tasks::get(&conn, &t.id).unwrap().unwrap();
        assert!(after.tripwire_armed());
        assert_eq!(after.tripwire.as_deref(), Some("script:something-else"));
        assert!(crate::db::comments::for_task(&conn, &t.id).unwrap().is_empty());
    }

    #[test]
    fn a_task_finished_mid_attempt_discards_the_result_and_releases_the_lease() {
        let conn = test_conn();
        let t = armed(&conn, Some(5));
        assert!(claimed(&conn, &t, "l1"));
        tasks::complete(&conn, &t.id).unwrap();
        let r = record(&conn, &t.id, "l1", &Outcome::Tripped("yes".into())).unwrap();
        assert!(r.discarded);
        let rt = for_task(&conn, &t.id).unwrap().unwrap();
        assert!(rt.lease_id.is_none(), "the lease is released, not left to expire");
        assert!(rt.checked_at.is_none(), "nothing else was recorded");
    }

    /// The request is retained when a NEWER one arrived during the attempt,
    /// and cleared when it was the one served.
    #[test]
    fn a_request_is_cleared_only_when_it_is_the_one_served() {
        let conn = test_conn();
        let t = armed(&conn, None);
        request_check(&conn, &t.id).unwrap();
        let first = for_task(&conn, &t.id).unwrap().unwrap().requested_at.unwrap();
        assert!(claimed(&conn, &t, "l1"));
        assert_eq!(
            for_task(&conn, &t.id).unwrap().unwrap().lease_request_at.as_deref(),
            Some(first.as_str())
        );

        // A second "check now" lands while the attempt is in flight. It must
        // be a DIFFERENT stamp, so force one rather than racing the clock.
        conn.execute(
            "UPDATE tripwire_runtime SET requested_at = '2999-01-01 00:00:00.000' WHERE task_id = ?1",
            params![t.id],
        )
        .unwrap();
        record(&conn, &t.id, "l1", &Outcome::NotYet(String::new())).unwrap();
        let rt = for_task(&conn, &t.id).unwrap().unwrap();
        assert_eq!(
            rt.requested_at.as_deref(),
            Some("2999-01-01 00:00:00.000"),
            "the newer request must survive the attempt that served the older one"
        );
        // And it is still due, because of that request.
        assert_eq!(list_due(&conn, 10).unwrap().len(), 1);

        // Serve it: now the request goes.
        assert!(claimed(&conn, &t, "l2"));
        record(&conn, &t.id, "l2", &Outcome::NotYet(String::new())).unwrap();
        let rt = for_task(&conn, &t.id).unwrap().unwrap();
        assert!(rt.requested_at.is_none());
        assert!(list_due(&conn, 10).unwrap().is_empty(), "manual and unrequested: never due");
    }

    #[test]
    fn a_manual_tripwire_surfaces_on_its_first_error() {
        let conn = test_conn();
        let t = armed(&conn, None);
        request_check(&conn, &t.id).unwrap();
        assert!(claimed(&conn, &t, "l1"));
        let r = record(&conn, &t.id, "l1", &Outcome::Error("exit 2: boom".into())).unwrap();
        assert!(matches!(r.transition, Some(Transition::Failed { failures: 1, .. })), "{r:?}");
        let after = tasks::get(&conn, &t.id).unwrap().unwrap();
        assert_eq!(after.tripwire_state.as_deref(), Some("error"));
        assert!(!after.tripwire_armed(), "error SURFACES the task");
        let log = crate::db::comments::for_task(&conn, &t.id).unwrap();
        assert_eq!(log.len(), 1);
        assert_eq!(log[0].author, crate::db::comments::AUTHOR_TRIPWIRE);
        assert!(log[0].body.contains("boom"), "{}", log[0].body);
    }

    #[test]
    fn a_cadenced_tripwire_backs_off_and_surfaces_on_the_fifth_error_and_a_success_resets() {
        let conn = test_conn();
        let t = armed(&conn, Some(5));
        for i in 1..=4 {
            // Backdate the last check so the backoff has elapsed.
            conn.execute(
                "UPDATE tripwire_runtime SET checked_at = '2000-01-01 00:00:00' WHERE task_id = ?1",
                params![t.id],
            )
            .unwrap();
            assert!(claimed(&conn, &t, &format!("l{i}")));
            let r = record(&conn, &t.id, &format!("l{i}"), &Outcome::Error(format!("fail {i}"))).unwrap();
            assert!(r.transition.is_none(), "attempt {i} must not surface yet");
            assert_eq!(r.failures, i);
            assert!(tasks::get(&conn, &t.id).unwrap().unwrap().tripwire_armed());
        }
        // Freshly failed four times: the backoff (5 × 2^4 = 80 min) has not
        // elapsed, so it is NOT due yet.
        assert!(list_due(&conn, 10).unwrap().is_empty(), "backoff must hold it back");

        // A success in between resets the counter…
        conn.execute(
            "UPDATE tripwire_runtime SET checked_at = '2000-01-01 00:00:00' WHERE task_id = ?1",
            params![t.id],
        )
        .unwrap();
        assert!(claimed(&conn, &t, "ok"));
        let r = record(&conn, &t.id, "ok", &Outcome::NotYet(String::new())).unwrap();
        assert_eq!(r.failures, 0);

        // …so it takes five more to surface.
        for i in 1..=5 {
            conn.execute(
                "UPDATE tripwire_runtime SET checked_at = '2000-01-01 00:00:00' WHERE task_id = ?1",
                params![t.id],
            )
            .unwrap();
            assert!(claimed(&conn, &t, &format!("m{i}")));
            let r = record(&conn, &t.id, &format!("m{i}"), &Outcome::Error("still".into())).unwrap();
            if i < 5 {
                assert!(r.transition.is_none());
            } else {
                assert!(matches!(r.transition, Some(Transition::Failed { failures: 5, .. })));
            }
        }
        let after = tasks::get(&conn, &t.id).unwrap().unwrap();
        assert_eq!(after.tripwire_state.as_deref(), Some("error"));
        assert!(!list_due(&conn, 10).unwrap().iter().any(|(x, _)| x.id == t.id), "error is not armed");
    }

    /// The trip transaction: state, comment, AND — with `complete` — the
    /// completion that releases a dependent.
    #[test]
    fn a_trip_with_complete_finishes_the_task_and_releases_what_it_blocked() {
        let conn = test_conn();
        let gate = create(
            &conn,
            &NewTask {
                title: "TRIPWIRE: first outside user".into(),
                tripwire: Some("script:pocketbuddy-first-user".into()),
                tripwire_every_minutes: Some(360),
                tripwire_on_trip: Some("complete".into()),
                ..Default::default()
            },
        )
        .unwrap();
        let legal = create(&conn, &NewTask { title: "privacy policy".into(), ..Default::default() }).unwrap();
        crate::db::deps::add(&conn, &legal.id, &gate.id).unwrap();
        assert_eq!(crate::db::deps::blocked_task_ids(&conn).unwrap(), vec![legal.id.clone()]);

        assert!(claimed(&conn, &gate, "l1"));
        let r = record(&conn, &gate.id, "l1", &Outcome::Tripped("user 7 linked a bank".into())).unwrap();
        assert_eq!(
            r.transition,
            Some(Transition::Tripped {
                title: gate.title.clone(),
                note: "user 7 linked a bank".into(),
                completed: true
            })
        );
        let after = tasks::get(&conn, &gate.id).unwrap().unwrap();
        assert_eq!(after.status, "done");
        assert_eq!(after.tripwire_state.as_deref(), Some("tripped"));
        assert!(after.tripwire_tripped_at.is_some());
        let log = crate::db::comments::for_task(&conn, &gate.id).unwrap();
        assert_eq!(log.len(), 1);
        assert!(log[0].body.contains("user 7 linked a bank"));
        assert!(
            crate::db::deps::blocked_task_ids(&conn).unwrap().is_empty(),
            "the dependent must be released by the same transaction"
        );
    }

    #[test]
    fn a_trip_with_surface_leaves_the_task_open_and_visible() {
        let conn = test_conn();
        let t = armed(&conn, Some(5));
        assert!(claimed(&conn, &t, "l1"));
        let r = record(&conn, &t.id, "l1", &Outcome::Tripped(String::new())).unwrap();
        assert!(matches!(r.transition, Some(Transition::Tripped { completed: false, .. })));
        let after = tasks::get(&conn, &t.id).unwrap().unwrap();
        assert_eq!(after.status, "todo");
        assert_eq!(after.tripwire_state.as_deref(), Some("tripped"));
        assert!(!after.tripwire_armed());
        let log = crate::db::comments::for_task(&conn, &t.id).unwrap();
        assert!(log[0].body.contains("(no output)"));
    }

    /// An injected failure after the state write leaves NOTHING applied — not
    /// the state, not the comment, not the completion, not even the lease
    /// release. The attempt is retried when the lease expires.
    #[test]
    fn a_failure_mid_transaction_leaves_nothing_half_applied() {
        let conn = test_conn();
        let t = create(
            &conn,
            &NewTask {
                title: "atomic".into(),
                tripwire: Some("script:always-true".into()),
                tripwire_on_trip: Some("complete".into()),
                ..Default::default()
            },
        )
        .unwrap();
        assert!(claimed(&conn, &t, "l1"));
        FAIL_AFTER_TRANSITION.with(|f| f.set(true));
        let err = record(&conn, &t.id, "l1", &Outcome::Tripped("yes".into()));
        FAIL_AFTER_TRANSITION.with(|f| f.set(false));
        assert!(err.is_err());

        let after = tasks::get(&conn, &t.id).unwrap().unwrap();
        assert!(after.tripwire_armed(), "state rolled back");
        assert_eq!(after.status, "todo", "completion rolled back");
        assert!(crate::db::comments::for_task(&conn, &t.id).unwrap().is_empty(), "comment rolled back");
        let rt = for_task(&conn, &t.id).unwrap().unwrap();
        assert_eq!(rt.lease_id.as_deref(), Some("l1"), "the lease is still held, to expire");
        assert!(rt.checked_at.is_none());
    }

    // ── the runtime row's lifecycle ────────────────────────────────────────

    #[test]
    fn clearing_a_tripwire_resets_the_runtime_row_and_never_deletes_it() {
        let conn = test_conn();
        let t = armed(&conn, Some(5));
        request_check(&conn, &t.id).unwrap();
        assert!(claimed(&conn, &t, "l1"));
        record(&conn, &t.id, "l1", &Outcome::Error("x".into())).unwrap();
        let before = for_task(&conn, &t.id).unwrap().unwrap();
        assert_eq!(before.failures, 1);

        update(&conn, &t.id, &TaskPatch { tripwire: Some(None), ..Default::default() }).unwrap();
        let after = tasks::get(&conn, &t.id).unwrap().unwrap();
        assert!(after.tripwire.is_none() && after.tripwire_state.is_none());
        let rt = for_task(&conn, &t.id).unwrap().expect("reset, not deleted");
        assert_eq!(rt.failures, 0);
        assert!(rt.checked_at.is_none() && rt.requested_at.is_none() && rt.lease_id.is_none());
        let rows: i64 = conn
            .query_row("SELECT COUNT(*) FROM tripwire_runtime", [], |r| r.get(0))
            .unwrap();
        assert_eq!(rows, 1);
    }

    #[test]
    fn the_runtime_row_goes_with_its_task_by_cascade() {
        let conn = test_conn();
        let t = armed(&conn, Some(5));
        assert!(for_task(&conn, &t.id).unwrap().is_some());
        tasks::delete(&conn, &t.id).unwrap();
        assert!(for_task(&conn, &t.id).unwrap().is_none());
    }

    #[test]
    fn the_runtime_map_covers_live_tripwire_tasks_only() {
        let conn = test_conn();
        let a = armed(&conn, Some(5));
        let b = armed(&conn, Some(5));
        let _plain = create(&conn, &NewTask { title: "plain".into(), ..Default::default() }).unwrap();
        tasks::trash(&conn, &b.id).unwrap();
        let map = runtime_map(&conn).unwrap();
        assert_eq!(map.len(), 1);
        assert!(map.contains_key(&a.id));
    }

    // ── run watches ────────────────────────────────────────────────────────

    fn run_watch(conn: &Connection) -> Task {
        create(
            conn,
            &NewTask {
                title: "watch Acme replies".into(),
                repo_path: Some("/tmp".into()),
                bg_allowed: Some(true),
                tripwire: Some("script:acme-replies".into()),
                tripwire_every_minutes: Some(15),
                tripwire_on_trip: Some("run".into()),
                ..Default::default()
            },
        )
        .unwrap()
    }

    fn trip_with(conn: &Connection, t: &Task, lease: &str, note: &str) -> Recorded {
        assert!(claimed(conn, t, lease));
        record(conn, &t.id, lease, &Outcome::Tripped(note.into())).unwrap()
    }

    /// A finished work run of the watch, started at `started_at`.
    fn ran(conn: &Connection, t: &Task, status: &str, started_at: &str) {
        let run = crate::db::runs::start(
            conn, &t.id, "background", None, crate::executor::BackgroundExecutor::Claude,
            crate::intent::BackgroundIntent::Work, Some(20),
        )
        .unwrap();
        crate::db::runs::finish(
            conn,
            &run.id,
            &crate::db::runs::RunOutcome { status: status.into(), ..Default::default() },
        )
        .unwrap();
        conn.execute("UPDATE task_runs SET started_at = ?2 WHERE id = ?1", params![run.id, started_at])
            .unwrap();
    }

    fn comments(conn: &Connection, t: &Task) -> Vec<String> {
        crate::db::comments::for_task(conn, &t.id).unwrap().into_iter().map(|c| c.body).collect()
    }

    #[test]
    fn a_run_watch_is_refused_on_a_task_that_could_never_run() {
        let conn = test_conn();
        let no_repo = create(
            &conn,
            &NewTask {
                title: "x".into(),
                bg_allowed: Some(true),
                tripwire: Some("script:a".into()),
                tripwire_on_trip: Some("run".into()),
                ..Default::default()
            },
        );
        assert!(no_repo.unwrap_err().to_string().contains("repo_path"));
        let bg_off = create(
            &conn,
            &NewTask {
                title: "x".into(),
                repo_path: Some("/tmp".into()),
                tripwire: Some("script:a".into()),
                tripwire_on_trip: Some("run".into()),
                ..Default::default()
            },
        );
        assert!(bg_off.unwrap_err().to_string().contains("bg_allowed"));
        // Turning background runs off later is refused the same way.
        let w = run_watch(&conn);
        let off = update(&conn, &w.id, &TaskPatch { bg_allowed: Some(false), ..Default::default() });
        assert!(off.unwrap_err().to_string().contains("bg_allowed"));
    }

    #[test]
    fn a_run_watch_trip_queues_the_task_and_is_not_rechecked_while_tripped() {
        let conn = test_conn();
        let w = run_watch(&conn);
        let r = trip_with(&conn, &w, "l1", "Globex replied");
        assert!(matches!(r.transition, Some(Transition::Tripped { completed: false, .. })));
        let after = tasks::get(&conn, &w.id).unwrap().unwrap();
        assert_eq!(after.status, "queued", "the trip starts the work itself");
        assert_eq!(after.tripwire_state.as_deref(), Some("tripped"));
        assert!(comments(&conn, &w).iter().any(|c| c.contains("Globex replied")), "evidence is logged");
        // Unlike a non-sticky monitor, a tripped watch is never re-checked:
        // its run is what clears it.
        assert!(list_due(&conn, 10).unwrap().is_empty());
    }

    #[test]
    fn a_done_run_watch_that_trips_is_queued_again() {
        let conn = test_conn();
        let w = run_watch(&conn);
        let done = tasks::complete(&conn, &w.id).unwrap();
        assert_eq!(done.tripwire_state.as_deref(), Some("armed"));
        let due = list_due(&conn, 10).unwrap();
        assert_eq!(due.len(), 1, "a done watch is still checked");
        trip_with(&conn, &due[0].0, "l1", "Initech replied");
        let after = tasks::get(&conn, &w.id).unwrap().unwrap();
        assert_eq!(after.status, "queued");
        assert!(after.completed_at.is_none());
    }

    #[test]
    fn a_held_run_watch_surfaces_and_says_why_it_did_not_run() {
        let conn = test_conn();
        let w = run_watch(&conn);
        update(&conn, &w.id, &TaskPatch { blocked_reason: Some(Some("waiting on Acme".into())), ..Default::default() })
            .unwrap();
        let w = tasks::get(&conn, &w.id).unwrap().unwrap();
        trip_with(&conn, &w, "l1", "Globex replied");
        let after = tasks::get(&conn, &w.id).unwrap().unwrap();
        assert_eq!(after.status, "todo", "not queued");
        assert_eq!(after.blocked_reason.as_deref(), Some("waiting on Acme"), "the hold is not released");
        assert!(comments(&conn, &w).iter().any(|c| c.starts_with("Run not started: it is held")));
    }

    #[test]
    fn the_same_evidence_a_run_already_handled_does_not_start_another_run() {
        let conn = test_conn();
        let w = run_watch(&conn);
        trip_with(&conn, &w, "l1", "Globex replied at 09:00");
        // Its run started after that trip and succeeded; the watch re-armed.
        ran(&conn, &w, "ready_for_review", "2999-01-01 00:00:00");
        update(&conn, &w.id, &TaskPatch { status: Some("in_review".into()), tripwire_state: Some("armed".into()), ..Default::default() })
            .unwrap();
        let w = tasks::get(&conn, &w.id).unwrap().unwrap();
        trip_with(&conn, &w, "l2", "Globex replied at 09:00");
        let after = tasks::get(&conn, &w.id).unwrap().unwrap();
        assert_eq!(after.status, "in_review", "a loop on one event is refused");
        assert!(comments(&conn, &w).iter().any(|c| c.contains("probably ignoring CXTASKS_SINCE")));
    }

    #[test]
    fn new_evidence_after_a_handled_trip_starts_the_next_run() {
        let conn = test_conn();
        let w = run_watch(&conn);
        trip_with(&conn, &w, "l1", "Globex replied");
        ran(&conn, &w, "ready_for_review", "2999-01-01 00:00:00");
        update(&conn, &w.id, &TaskPatch { status: Some("in_review".into()), tripwire_state: Some("armed".into()), ..Default::default() })
            .unwrap();
        let w = tasks::get(&conn, &w.id).unwrap().unwrap();
        trip_with(&conn, &w, "l2", "Initech replied");
        assert_eq!(tasks::get(&conn, &w.id).unwrap().unwrap().status, "queued");
    }

    #[test]
    fn watch_since_is_the_start_of_the_last_successful_work_run() {
        let conn = test_conn();
        let w = run_watch(&conn);
        assert_eq!(watch_since(&conn, &w.id).unwrap(), None, "unset before any run");
        ran(&conn, &w, "failed", "2026-12-02 10:00:00");
        assert_eq!(watch_since(&conn, &w.id).unwrap(), None, "a failed run handled nothing");
        ran(&conn, &w, "ready_for_review", "2026-12-01 19:20:14");
        ran(&conn, &w, "succeeded", "2026-12-01 08:00:00");
        assert_eq!(watch_since(&conn, &w.id).unwrap().as_deref(), Some("2026-12-01T19:20:14Z"));
    }

    // ── monitors ───────────────────────────────────────────────────────────

    fn monitor(conn: &Connection) -> Task {
        create(
            conn,
            &NewTask {
                title: "weekly audit".into(),
                tripwire: Some("script:always-true".into()),
                tripwire_every_minutes: Some(10080),
                tripwire_on_trip: Some("monitor".into()),
                ..Default::default()
            },
        )
        .unwrap()
    }

    fn trip(conn: &Connection, t: &Task, lease: &str) -> Recorded {
        assert!(claimed(conn, t, lease));
        record(conn, &t.id, lease, &Outcome::Tripped("2 broken paths".into())).unwrap()
    }

    /// The whole loop: trip → work → Complete → re-armed and due AT ONCE
    /// (the runtime reset clears `checked_at`, so the fix is re-checked on the
    /// next tick, not a week later) → a trip on the DONE task reopens it.
    #[test]
    fn a_monitor_survives_completion_and_reopens_on_its_next_trip() {
        let conn = test_conn();
        let m = monitor(&conn);
        assert_eq!(m.tripwire_on_trip.as_deref(), Some("monitor"));

        let r = trip(&conn, &m, "l1");
        assert!(matches!(r.transition, Some(Transition::Tripped { completed: false, .. })));
        assert_eq!(tasks::get(&conn, &m.id).unwrap().unwrap().status, "todo");

        let done = tasks::complete(&conn, &m.id).unwrap();
        assert_eq!(done.status, "done");
        assert_eq!(done.tripwire_state.as_deref(), Some("armed"), "Complete = handled = re-armed");
        assert!(done.tripwire_tripped_at.is_none());
        let rt = for_task(&conn, &m.id).unwrap().unwrap();
        assert!(rt.checked_at.is_none(), "the runtime row is reset");
        let due = list_due(&conn, 10).unwrap();
        assert_eq!(due.len(), 1, "a done monitor is still checked, and at once");

        let r = trip(&conn, &due[0].0, "l2");
        assert!(!r.discarded, "a done monitor's attempt is still ours");
        let after = tasks::get(&conn, &m.id).unwrap().unwrap();
        assert_eq!(after.status, "todo", "a trip reopens a done monitor");
        assert!(after.completed_at.is_none());
        assert_eq!(after.tripwire_state.as_deref(), Some("tripped"));
    }

    /// An agent check's trip names the run that holds its full report; a
    /// script's trip, whose lease is not a run, says nothing of the kind.
    #[test]
    fn an_agent_trip_points_at_its_run_and_a_script_trip_does_not() {
        let mut conn = test_conn();
        let m = monitor(&conn);
        let run = crate::db::runs::start_check(
            &mut conn,
            &m.id,
            m.tripwire.as_deref().unwrap(),
            4,
            crate::executor::BackgroundExecutor::Claude,
            10,
        )
        .unwrap()
        .expect("the check starts and takes the lease");
        let r = record(&conn, &m.id, &run.id, &Outcome::Tripped("5 proposals".into())).unwrap();
        assert!(matches!(r.transition, Some(Transition::Tripped { .. })));
        let comments = crate::db::comments::for_task(&conn, &m.id).unwrap();
        let body = &comments.last().unwrap().body;
        assert!(body.contains("5 proposals"), "{body}");
        assert!(body.contains(&format!("run_id \"{}\"", run.id)), "{body}");

        let s = armed(&conn, Some(60));
        trip(&conn, &s, "not-a-run");
        let comments = crate::db::comments::for_task(&conn, &s.id).unwrap();
        assert!(!comments.last().unwrap().body.contains("Full report"));
    }

    /// A tripped monitor keeps being checked: still true stays tripped with no
    /// banner (and no comment unless the finding changed); false clears it.
    #[test]
    fn a_tripped_monitor_rechecks_and_clears_itself_when_the_check_goes_false() {
        let conn = test_conn();
        let m = monitor(&conn);
        trip(&conn, &m, "l1");
        let comments = || crate::db::comments::for_task(&conn, &m.id).unwrap().len();
        let before = comments();

        // Re-checked although tripped. Make it due now rather than in a week.
        request_check(&conn, &m.id).unwrap();
        assert_eq!(list_due(&conn, 10).unwrap().len(), 1, "a tripped monitor is still checked");

        // Same finding: silent.
        let r = trip(&conn, &m, "l2");
        assert!(!r.discarded && r.transition.is_none(), "{r:?}");
        assert_eq!(comments(), before, "an unchanged finding posts nothing");
        assert_eq!(tasks::get(&conn, &m.id).unwrap().unwrap().tripwire_state.as_deref(), Some("tripped"));

        // Changed finding: one note, still no banner.
        request_check(&conn, &m.id).unwrap();
        assert!(claimed(&conn, &m, "l3"));
        let r = record(&conn, &m.id, "l3", &Outcome::Tripped("1 broken path".into())).unwrap();
        assert!(r.transition.is_none());
        assert_eq!(comments(), before + 1);

        // False: cleared, off Today, and said so.
        request_check(&conn, &m.id).unwrap();
        assert!(claimed(&conn, &m, "l4"));
        let r = record(&conn, &m.id, "l4", &Outcome::NotYet(String::new())).unwrap();
        assert!(!r.discarded);
        let after = tasks::get(&conn, &m.id).unwrap().unwrap();
        assert!(after.tripwire_armed(), "a false re-check re-arms");
        assert!(after.tripwire_tripped_at.is_none());
        let log = crate::db::comments::for_task(&conn, &m.id).unwrap();
        assert!(log.last().unwrap().body.starts_with("Cleared on its own"));
        let today = tasks::list(&conn, &tasks::ListFilters { view: Some(tasks::View::Today), ..Default::default() }).unwrap();
        assert!(today.iter().all(|t| t.id != m.id), "a cleared monitor leaves Today");
    }

    /// A `sticky` monitor is an EVENT check: it stays tripped, unchecked, until
    /// Chris completes it, exactly as every monitor did before.
    #[test]
    fn a_sticky_monitor_stays_tripped_until_completed() {
        let conn = test_conn();
        let m = monitor(&conn);
        crate::db::tags::set_for_task(&conn, &m.id, &["sticky".to_string()]).unwrap();
        trip(&conn, &m, "l1");
        request_check(&conn, &m.id).unwrap();
        assert!(list_due(&conn, 10).unwrap().is_empty(), "a sticky tripped monitor is not re-checked");
        // Even a stray attempt can't clear it.
        assert!(claimed(&conn, &m, "l2"));
        let r = record(&conn, &m.id, "l2", &Outcome::NotYet(String::new())).unwrap();
        assert!(r.discarded);
        assert_eq!(tasks::get(&conn, &m.id).unwrap().unwrap().tripwire_state.as_deref(), Some("tripped"));
    }

    /// A one-time tripwire that tripped is not re-checked: only monitors are.
    #[test]
    fn a_tripped_one_shot_is_not_rechecked() {
        let conn = test_conn();
        let t = armed(&conn, Some(60));
        trip(&conn, &t, "l1");
        request_check(&conn, &t.id).unwrap();
        assert!(list_due(&conn, 10).unwrap().is_empty());
    }

    /// A monitor that is done and quiet stays done — a not-yet moves nothing.
    #[test]
    fn a_quiet_check_leaves_a_done_monitor_done() {
        let conn = test_conn();
        let m = monitor(&conn);
        tasks::complete(&conn, &m.id).unwrap();
        assert!(claimed(&conn, &m, "l1"));
        let r = record(&conn, &m.id, "l1", &Outcome::NotYet(String::new())).unwrap();
        assert!(!r.discarded);
        assert_eq!(tasks::get(&conn, &m.id).unwrap().unwrap().status, "done");
    }

    /// Invariant 26's "never stays hidden after a failure" holds for a done
    /// monitor too: the error that surfaces it reopens it.
    #[test]
    fn a_failing_check_reopens_a_done_monitor() {
        let conn = test_conn();
        let m = create(
            &conn,
            &NewTask {
                title: "manual monitor".into(),
                tripwire: Some("script:always-true".into()),
                tripwire_on_trip: Some("monitor".into()),
                ..Default::default()
            },
        )
        .unwrap();
        tasks::complete(&conn, &m.id).unwrap();
        request_check(&conn, &m.id).unwrap();
        assert!(claimed(&conn, &m, "l1"));
        let r = record(&conn, &m.id, "l1", &Outcome::Error("exit 2: boom".into())).unwrap();
        assert!(matches!(r.transition, Some(Transition::Failed { .. })), "{r:?}");
        let after = tasks::get(&conn, &m.id).unwrap().unwrap();
        assert_eq!(after.status, "todo");
        assert_eq!(after.tripwire_state.as_deref(), Some("error"));
        // Completing it after fixing the script re-arms it, same as a trip.
        let done = tasks::complete(&conn, &after.id).unwrap();
        assert_eq!(done.tripwire_state.as_deref(), Some("armed"));
    }

    /// A GATE is untouched by all of this: done still ends its check, and a
    /// gate's completion never re-arms it.
    #[test]
    fn a_done_gate_is_not_checked_and_not_rearmed() {
        let conn = test_conn();
        let g = armed(&conn, Some(5));
        assert!(claimed(&conn, &g, "l1"));
        record(&conn, &g.id, "l1", &Outcome::Tripped("yes".into())).unwrap();
        let done = tasks::complete(&conn, &g.id).unwrap();
        assert_eq!(done.tripwire_state.as_deref(), Some("tripped"));
        assert!(rearm_handled_monitors(&conn).unwrap().is_empty());
        conn.execute("UPDATE tasks SET tripwire_state = 'armed' WHERE id = ?1", params![g.id]).unwrap();
        reset_runtime(&conn, &g.id).unwrap();
        assert!(list_due(&conn, 10).unwrap().is_empty(), "a done gate is never checked");
    }

    /// The backstop: a done-and-tripped monitor that arrived WITHOUT passing
    /// through `update`'s rule (a post-image synced from an older build) is
    /// re-armed by the runner, and then checked.
    #[test]
    fn the_runner_rearms_a_monitor_completed_by_an_older_build() {
        let conn = test_conn();
        let m = monitor(&conn);
        trip(&conn, &m, "l1");
        // What an older build's completion looks like on arrival: status only.
        conn.execute(
            "UPDATE tasks SET status = 'done', completed_at = datetime('now') WHERE id = ?1",
            params![m.id],
        )
        .unwrap();
        assert!(list_due(&conn, 10).unwrap().is_empty(), "tripped, so not due yet");
        assert_eq!(rearm_handled_monitors(&conn).unwrap(), vec![m.id.clone()]);
        let after = tasks::get(&conn, &m.id).unwrap().unwrap();
        assert_eq!(after.status, "done");
        assert_eq!(after.tripwire_state.as_deref(), Some("armed"));
        assert_eq!(list_due(&conn, 10).unwrap().len(), 1);
        assert!(rearm_handled_monitors(&conn).unwrap().is_empty(), "idempotent");
    }

    /// Archiving is how a monitor is retired.
    #[test]
    fn an_archived_monitor_is_not_checked() {
        let conn = test_conn();
        let m = monitor(&conn);
        tasks::complete(&conn, &m.id).unwrap();
        tasks::archive(&conn, &m.id).unwrap();
        assert!(list_due(&conn, 10).unwrap().is_empty());
    }

    /// Completing a recurring task hands the tripwire to nobody (one-shot
    /// across recurrence), so the pair is refused on every route.
    #[test]
    fn a_monitor_cannot_also_repeat() {
        let conn = test_conn();
        let err = create(
            &conn,
            &NewTask {
                title: "x".into(),
                recurrence: Some("weekly:MO".into()),
                tripwire: Some("script:always-true".into()),
                tripwire_on_trip: Some("monitor".into()),
                ..Default::default()
            },
        )
        .unwrap_err();
        assert!(err.to_string().contains("can't also repeat"), "{err}");
        let m = monitor(&conn);
        let err = update(
            &conn,
            &m.id,
            &TaskPatch { recurrence: Some(Some("daily".into())), ..Default::default() },
        )
        .unwrap_err();
        assert!(err.to_string().contains("can't also repeat"), "{err}");
        // And the other order: a recurring gate can't be turned into a monitor.
        let g = create(
            &conn,
            &NewTask {
                title: "y".into(),
                recurrence: Some("daily".into()),
                tripwire: Some("script:always-true".into()),
                ..Default::default()
            },
        )
        .unwrap();
        assert!(update(
            &conn,
            &g.id,
            &TaskPatch { tripwire_on_trip: Some(Some("monitor".into())), ..Default::default() },
        )
        .is_err());
        // Clearing the recurrence in the same patch is fine.
        update(
            &conn,
            &g.id,
            &TaskPatch {
                recurrence: Some(None),
                tripwire_on_trip: Some(Some("monitor".into())),
                ..Default::default()
            },
        )
        .unwrap();
    }

    #[test]
    fn counts_reflect_armed_due_and_leased() {
        let conn = test_conn();
        let a = armed(&conn, Some(5));
        let _manual = armed(&conn, None);
        assert_eq!(counts(&conn).unwrap(), Counts { armed: 2, due_now: 1, leased: 0 });
        assert!(claimed(&conn, &a, "l1"));
        assert_eq!(counts(&conn).unwrap(), Counts { armed: 2, due_now: 0, leased: 1 });
    }
}
