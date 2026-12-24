//! The two tripwire lanes of the runner's tick: scripts (FREE) and agent
//! checks (a bounded background run).
//!
//! # The free lane
//!
//! A script costs neither tokens nor a concurrency slot, so this pass runs
//! BEFORE the token/concurrency gate's early return — a day whose budget is
//! spent must still notice that PocketBuddy got its first user (gotcha #42).
//! The three switches (`STOP_BACKGROUND`, host paused, host disabled) stop
//! this lane too: one switch, one doctrine.
//!
//! ```text
//! claim_due     — list_due → claim (CAS) each SCRIPT spec, up to SCRIPTS_PER_TICK
//! run_claimed   — ONE worker thread, sequential: resolve the script, spawn,
//!                 drain both pipes concurrently, poll try_wait, kill at the
//!                 timeout, map the exit code → db::tripwires::record →
//!                 announce a transition (bridge envelope, else a banner)
//! ```
//!
//! No in-flight set: the lease IS the claim. A crash between claim and
//! record leaves a lease to expire, and the next tick reclaims it.
//!
//! # A script runs where it lives
//!
//! Every host shares one task list and each holds its own `tripwires/` folder,
//! so "due" is a fact about the row and "mine" is a fact about the disk. A host
//! claims only what it holds. Recording "not found here" instead puts a false
//! failure on a row another host answers correctly: the NAS did that to every
//! script it came across, because it has no such folder at all.
//!
//! Skipping alone would leave a mistyped script hidden forever, so a non-holder
//! reports one nobody has checked for a long time ([`tripwire::is_orphaned`]).
//!
//! # The agent lane (Release 2)
//!
//! An `agent:<condition>` tripwire is evaluated by a real `claude -p` — so it
//! sits BELOW the budget gate's return, takes ONE concurrency slot at most,
//! and runs through the same `run_one_inner` every background run does, as a
//! [`RunKind::Check`]. What makes it a check rather than a run:
//!
//! * **Admission** ([`agent_pass`]): one check in flight per host, and the
//!   check's whole token ceiling is RESERVED against the daily sub-cap
//!   (`tripwire_daily_token_cap`) before it starts, so the sub-cap can never
//!   be overshot by a check already burning. A refused admission is not
//!   recorded — the tripwire simply stays due for a later tick.
//! * **The run row IS the lease** (`db::runs::start_check`): inserted and
//!   claimed in one transaction, no task status change, one slot counted.
//! * **Bounds** ([`check_limits`]): 12 turns · 3M tokens · 10 min, each the
//!   smaller of the task's/global setting and the constant, where a task's
//!   `bg_run_token_cap = 0` ("no ceiling") yields the constant rather than no
//!   ceiling (`tripwire::min_nonzero`).
//! * **Pinned read-only**, one MCP tool (`get_task`), no checkpoint, no
//!   salvage turn, Claude only.
//! * **The verdict** ([`verdict_outcome`]): the last `VERDICT:` line of the
//!   final message; UNSURE, no verdict, or any non-success is an ERROR, which
//!   backs off and surfaces the task after the same five tries a script gets.
//!
//! [`RunKind::Check`]: crate::runner::RunKind::Check
//!
//! # The script's contract
//!
//! `<tripwires dir>/<name> [arg]`, cwd = the task's repo if it resolves, else
//! the data dir; env `CXTASKS_TASK_ID`, `CXTASKS_TASK_REF`, `CXTASKS_TASK_TITLE`,
//! `CXTASKS_TRIPWIRE=1`. Exit 0 = tripped (stdout is the evidence), 1 = not
//! yet, anything else / a timeout / a spawn failure = error (stderr is the
//! note). stdout and stderr are drained on their own threads, bounded to
//! [`CAPTURE_BYTES`] each with the rest discarded, so a noisy script cannot
//! fill a pipe and hang — the same lesson `process.rs` learned for agents.

use std::io::Read;
#[cfg(unix)]
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use rusqlite::Connection;

use crate::db::{self, meta::BudgetSettings, runs::RunOutcome, tasks::Task, tripwires::Transition};
use crate::error::AppError;
use crate::executor::BackgroundExecutor;
use crate::mcp::bridge::Envelope;
use crate::runner::{RunKind, RunLimits};
use crate::tripwire::{
    self, Outcome, Tripwire, Verdict, CAPTURE_BYTES, CHECK_MAX_TURNS, CHECK_TIMEOUT_MINUTES,
    CHECK_TOKEN_CEILING, SCRIPTS_PER_TICK, SCRIPT_LEASE_MINUTES, SCRIPT_TIMEOUT_SECS,
};

/// What a claimed attempt will run.
#[derive(Debug, Clone)]
pub enum Check {
    Script { name: String, arg: Option<String> },
    Jev { condition: String },
    /// A row hand-edited into nonsense, or a grammar a later client speaks
    /// that this build does not. Recorded as an error, so the task SURFACES
    /// rather than sitting armed forever.
    Unsupported(String),
}

// Do not cap candidates before filtering ownership/kind: permanently due
// foreign tasks would starve executable work behind the cap. list_due already
// reads the candidate IDs; only execution is capped per tick.

/// One leased attempt, carrying everything needed to run it without the DB.
#[derive(Debug, Clone)]
pub struct Claimed {
    pub task: Task,
    pub lease_id: String,
    pub check: Check,
}

/// Take a lease on every due SCRIPT tripwire, up to `limit`.
///
/// An `agent:` spec is left alone here — not claimed, not marked — because
/// it belongs to the other lane, which has a budget to consult first. A
/// script lane that claimed it would have to record something, and "not
/// mine" is not an outcome a tripwire has.
///
/// `dir` is this host's scripts folder: a script not in it is skipped the same
/// way, unless nobody has checked it for long enough to say so.
pub fn claim_due(conn: &Connection, dir: &Path, limit: usize) -> Result<Vec<Claimed>, AppError> {
    claim_due_on_host(conn, dir, limit, &crate::host::host_id())
}

fn claim_due_on_host(conn: &Connection, dir: &Path, limit: usize, host: &str) -> Result<Vec<Claimed>, AppError> {
    let now = chrono::Utc::now();
    let mut out = Vec::new();
    for (task, runtime) in db::tripwires::list_due(conn, usize::MAX)? {
        if out.len() >= limit {
            break;
        }
        let Some(spec) = task.tripwire.clone() else { continue };
        let since = db::tripwires::inactive_since(&runtime);
        let orphaned = tripwire::is_orphaned(task.tripwire_every_minutes, since, now);
        let assigned_elsewhere = task.run_on.as_deref().is_some_and(|id| id != host);
        let check = match Tripwire::parse(&spec) {
            // Assigned to another machine: this host never evaluates it, of any
            // kind, but it does say so if that machine has gone quiet.
            Ok(_) if assigned_elsewhere => {
                if !orphaned {
                    continue;
                }
                let id = task.run_on.as_deref().unwrap_or_default();
                let label = db::hosts::get(conn, id)?.map(|h| h.label).unwrap_or_else(|| id.into());
                let note = format!(
                    "{} since {}. This task is assigned to {label}. Check that machine is on, or \
                     pick another one in Run on.",
                    tripwire::ORPHAN_NOTE,
                    since.map(|s| s.format("%Y-%m-%d").to_string()).unwrap_or_else(|| "it began".into()),
                );
                warn_inactive(conn, &task, &runtime, &note)?;
                continue;
            }
            // Assigned here: a missing script is this host's own error, so it
            // falls through and fails where it can be fixed.
            Ok(Tripwire::Script { name, .. })
                if task.run_on.is_none() && !tripwire::script_is_held_in(dir, &name) =>
            {
                if !orphaned {
                    continue;
                }
                let note = format!(
                    "{} since {}. It isn't on this host; put an executable named '{name}' in \
                     the tripwires folder of the machine that should run it.",
                    tripwire::ORPHAN_NOTE,
                    since.map(|s| s.format("%Y-%m-%d").to_string()).unwrap_or_else(|| "it began".into()),
                );
                warn_inactive(conn, &task, &runtime, &note)?;
                continue;
            }
            Ok(Tripwire::Script { name, arg }) => Check::Script { name, arg },
            Ok(Tripwire::Agent { .. }) => continue,
            Ok(Tripwire::Jev { condition }) => {
                let status = crate::jev::status(conn);
                if !status.settings.enabled || !status.configured {
                    continue;
                }
                Check::Jev { condition }
            }
            Err(e) => Check::Unsupported(format!("unreadable tripwire spec '{spec}': {e}")),
        };
        let lease_id = uuid::Uuid::new_v4().to_string();
        if !db::tripwires::claim(conn, &task.id, &lease_id, &host, &spec, SCRIPT_LEASE_MINUTES)? {
            // Another process got there between list and claim. Its problem now.
            continue;
        }
        out.push(Claimed { task, lease_id, check });
    }
    Ok(out)
}

fn warn_inactive(conn: &Connection, task: &Task, runtime: &db::tripwires::Runtime, note: &str) -> Result<(), AppError> {
    if db::tripwires::warn_inactive(conn, task, runtime, note)? {
        log::warn!("tripwire: health warning on {}: {note}", task.id);
        announce_notice(task, "tripwire-failed", "CXTasks — tripwire health warning", note);
    }
    Ok(())
}

/// Claim what is due and evaluate it on one worker thread. Returns how many
/// attempts were started; the thread records each one as it finishes.
///
/// `in_flight` is bumped once for the batch so `--once` waits for it, the
/// same way it waits for agent runs.
///
/// `interpret = false` on a scripts-only host, which never starts an agent. A
/// trip there loses its reading, never its evidence: that is already a comment.
pub fn script_pass(
    conn: &Connection,
    in_flight: &Arc<AtomicUsize>,
    interpret: bool,
) -> Result<usize, AppError> {
    let claimed = claim_due(conn, &crate::paths::tripwires_dir(), SCRIPTS_PER_TICK)?;
    if claimed.is_empty() {
        return Ok(0);
    }
    let n = claimed.len();
    in_flight.fetch_add(1, Ordering::SeqCst);
    let in_flight = in_flight.clone();
    std::thread::spawn(move || {
        struct SlotGuard(Arc<AtomicUsize>);
        impl Drop for SlotGuard {
            fn drop(&mut self) {
                self.0.fetch_sub(1, Ordering::SeqCst);
            }
        }
        let _slot = SlotGuard(in_flight);
        let conn = match super::open_db() {
            Ok(c) => c,
            Err(e) => {
                // The leases expire and the next tick retries. Nothing is lost
                // but a few minutes.
                log::error!("tripwire: worker could not open the database ({e}); leases will expire");
                return;
            }
        };
        let (_transitions, pending) =
            run_claimed(&conn, &crate::paths::tripwires_dir(), claimed);
        if pending.is_empty() || !interpret {
            return;
        }
        // Sequential, on this thread, below everything else the batch did. The
        // scripts have all recorded by now, so a ten-minute reading cannot make
        // one of them miss its lease.
        let mut conn = conn;
        let settings = db::meta::budget_settings(&conn);
        // Every brief before any interpretation: a phone is waiting for a brief,
        // and nobody is waiting for a reading.
        for p in &pending {
            if crate::paths::background_paused() {
                log::info!("tripwire: kill switch tripped; not reading the rest");
                return;
            }
            brief_one(&mut conn, p, &settings);
        }
        for p in pending.iter().filter(|p| p.wants_interpretation()) {
            if crate::paths::background_paused() {
                log::info!("tripwire: kill switch tripped; not interpreting the rest");
                break;
            }
            interpret_one(&mut conn, p, &settings);
        }
    });
    Ok(n)
}

// ── the agent lane ──────────────────────────────────────────────────────

/// The bounds one check runs under: each the smaller of what the task or
/// the global settings would give its WORK and the check constant.
///
/// `min_nonzero` is the load-bearing part — a task whose work runs with no
/// per-run ceiling (`bg_run_token_cap = 0`) must not hand that "no ceiling"
/// to a run nobody asked for today.
pub fn check_limits(task: &Task, settings: &BudgetSettings) -> RunLimits {
    RunLimits {
        mirror: None,
        extra_mcp: Vec::new(),
        timeout: Duration::from_secs(check_timeout_minutes(task, settings) as u64 * 60),
        model: check_model_for(task, settings),
        max_turns: tripwire::min_nonzero(settings.max_turns, CHECK_MAX_TURNS),
        token_ceiling: tripwire::min_nonzero(
            crate::runner::token_cap_for(task, settings),
            CHECK_TOKEN_CEILING,
        ),
    }
}

/// The wall clock for a check, in minutes. Resolved on its own because the
/// run row records it and the lease is derived from it.
pub fn check_timeout_minutes(task: &Task, settings: &BudgetSettings) -> i64 {
    tripwire::min_nonzero(crate::runner::timeout_for(task, settings), CHECK_TIMEOUT_MINUTES)
}

/// A check always runs on Claude, so a Codex task's own model name (which
/// belongs to the other vendor) is never handed to it; the global Claude
/// default is used instead. A Claude task's override IS honoured — that is
/// how "haiku for this tripwire" is expressed.
pub fn check_model_for(task: &Task, settings: &BudgetSettings) -> Option<String> {
    match task.bg_executor {
        BackgroundExecutor::Claude => crate::runner::model_for(task, settings),
        BackgroundExecutor::Codex => Some(settings.model.clone()),
    }
}

/// How many due script tripwires are held on some other host — what `--status`
/// prints beside "due now", so a due count that isn't this host's work doesn't
/// read as a stuck runner.
pub fn due_elsewhere(conn: &Connection, dir: &Path) -> Result<usize, AppError> {
    let host = crate::host::host_id();
    Ok(db::tripwires::list_due(conn, usize::MAX)?
        .iter()
        .filter(|(task, _)| {
            if let Some(id) = task.run_on.as_deref() {
                return id != host;
            }
            matches!(
                task.tripwire.as_deref().map(Tripwire::parse),
                Some(Ok(Tripwire::Script { ref name, .. })) if !tripwire::script_is_held_in(dir, name)
            )
        })
        .count())
}

/// The ONE due agent tripwire the lane would run next, if any.
fn next_due_agent(
    conn: &Connection,
    cap: &crate::routing::HostCapability,
) -> Result<Option<(Task, String, String)>, AppError> {
    for (task, _rt) in db::tripwires::list_due(conn, usize::MAX)? {
        if !cap.is_mine(task.run_on.as_deref()) {
            continue;
        }
        let Some(spec) = task.tripwire.clone() else { continue };
        if let Ok(Tripwire::Agent { condition }) = Tripwire::parse(&spec) {
            return Ok(Some((task, spec, condition)));
        }
    }
    Ok(None)
}

/// Why the lane declined to start a check this tick — logged, never recorded,
/// because none of these is a fact about the CONDITION.
#[derive(Debug, PartialEq, Eq)]
pub enum CheckAdmission {
    /// Reserving this check's whole ceiling would cross the sub-cap.
    SubCapReached { spent: i64, ceiling: i64, cap: i64 },
    Admitted,
}

/// The sub-cap reservation: the check's full ceiling counts as spent from the
/// moment it is admitted, so a cap can never be overshot by a check already
/// in flight. `cap = 0` switches the sub-cap off (the daily cap still holds).
pub fn admit_check(spent: i64, ceiling: i64, cap: i64) -> CheckAdmission {
    if cap > 0 && spent.saturating_add(ceiling) > cap {
        CheckAdmission::SubCapReached { spent, ceiling, cap }
    } else {
        CheckAdmission::Admitted
    }
}

/// The agent-check lane: start at most `slots` checks (in practice one).
///
/// Returns how many started — each one holds a concurrency slot the caller
/// must subtract before draining queued work. Everything that can refuse
/// does so BEFORE a run row exists, except the workspace, which needs the
/// run id; that refusal finishes the row as `failed` and records an error
/// attempt, so the tripwire backs off and surfaces after the threshold.
pub fn agent_pass(
    conn: &mut Connection,
    in_flight: &Arc<AtomicUsize>,
    settings: &BudgetSettings,
    cap: &crate::routing::HostCapability,
    slots: i64,
) -> Result<usize, AppError> {
    if slots < 1 {
        return Ok(0);
    }
    let Some((task, spec, _condition)) = next_due_agent(conn, cap)? else {
        return Ok(0);
    };
    let label = task.short_id.map(|n| format!("T{n}")).unwrap_or_else(|| task.id.clone());

    // Budget first, and a refusal here is silent on the task: a sub-cap that
    // is spent is a fact about the day, not about the condition.
    let limits = check_limits(&task, settings);
    let spent = db::runs::tripwire_tokens_today(conn)?;
    if let CheckAdmission::SubCapReached { spent, ceiling, cap } =
        admit_check(spent, limits.token_ceiling, settings.tripwire_daily_token_cap)
    {
        log::info!(
            "tripwire: {label} not checked — agent checks have spent {spent} of the {cap} daily \
             sub-cap and this one reserves {ceiling}"
        );
        return Ok(0);
    }

    // The CLI, before anything is written. A missing Claude is recorded as a
    // failed attempt (it IS a fact about whether the condition can be
    // evaluated here), through the lease path with no run row, exactly as a
    // missing script is.
    let Some(cli) = crate::runner::Provider::Claude.find_cli() else {
        record_without_run(
            conn,
            &task,
            &spec,
            "the Claude CLI wasn't found on this host, so the agent check could not run",
        );
        return Ok(0);
    };

    let timeout_minutes = check_timeout_minutes(&task, settings);
    let host_max = crate::runner::host_max_concurrent(settings, cap);
    let Some(run) = db::runs::start_check(
        conn,
        &task.id,
        &spec,
        host_max,
        BackgroundExecutor::Claude,
        timeout_minutes,
    )?
    else {
        // Another check is in flight, the host is at its ceiling, or the
        // lease was taken between `list_due` and here. All ordinary.
        return Ok(0);
    };

    let workspace = match crate::runner::ready_for(conn, cap, &task, &run.id, RunKind::Check) {
        Ok(w) => w,
        Err(reason) => {
            log::warn!("tripwire: {label} check refused: {reason}");
            let outcome = crate::runner::RunOutcome::default_failed(
                BackgroundExecutor::Claude,
                format!("Tripwire check refused: {reason}"),
            );
            finish_check(conn, &task, &run.id, &outcome);
            return Ok(0);
        }
    };
    let limits = RunLimits {
        extra_mcp: crate::mcp_registry::resolve_all(task.bg_mcp_servers.as_deref().unwrap_or_default())
            .map(|(ready, _)| ready)
            .unwrap_or_default(),
        mirror: workspace.snapshot.clone(),
        ..limits
    };

    in_flight.fetch_add(1, Ordering::SeqCst);
    let in_flight = in_flight.clone();
    let run_id = run.id.clone();
    let repo = workspace.path.clone();
    log::info!(
        "tripwire: {label} agent check starting as run {run_id} ({} turns · {} tokens · {} min)",
        limits.max_turns,
        limits.token_ceiling,
        timeout_minutes
    );
    std::thread::spawn(move || {
        struct SlotGuard(Arc<AtomicUsize>);
        impl Drop for SlotGuard {
            fn drop(&mut self) {
                self.0.fetch_sub(1, Ordering::SeqCst);
            }
        }
        let _slot = SlotGuard(in_flight);
        let outcome = crate::runner::run_one_recorded(
            &task,
            &repo,
            crate::runner::Provider::Claude,
            &cli,
            &limits,
            &run_id,
            RunKind::Check,
        );
        match super::open_db() {
            Ok(mut conn) => {
                if finish_check(&conn, &task, &run_id, &outcome) && !crate::paths::background_paused() {
                    let settings = db::meta::budget_settings(&conn);
                    let evidence = outcome.result_text.clone().unwrap_or_default();
                    brief_one(&mut conn, &Pending { task: task.clone(), evidence }, &settings);
                }
            }
            // The lease and the run row both expire on their own clocks; the
            // next tick reclaims the tripwire and the sweep the row.
            Err(e) => log::error!("tripwire: could not open the database to record check {run_id}: {e}"),
        }
        crate::runner::release(&workspace);
    });
    Ok(1)
}

/// Close a check: translate the verdict, settle acceptance and the run receipt
/// atomically, then announce. Discards keep the report and usage under their
/// own terminal status, and persistence failures never masquerade as success.
///
/// No comment and no task-status patch — `db::tripwires::record` writes the
/// comment on a TRANSITION, and a not-yet is deliberately silent (a check
/// that commented "not yet" every hour would bury the log). The run row
/// carries the full message for anyone who wants to read the reasoning.
///
/// Returns whether this check TRIPPED the task, which is what earns a brief.
pub fn finish_check(conn: &Connection, task: &Task, run_id: &str, outcome: &RunOutcome) -> bool {
    let mut tripped = false;
    let tw = verdict_outcome(outcome);
    log::info!(
        "tripwire: {} agent check → {} ({} tokens)",
        task.short_id.map(|n| format!("T{n}")).unwrap_or_else(|| task.id.clone()),
        tw.kind().as_str(),
        outcome.input_tokens.unwrap_or(0)
            + outcome.cache_read_tokens.unwrap_or(0)
            + outcome.cache_write_tokens.unwrap_or(0)
            + outcome.output_tokens.unwrap_or(0)
    );
    let disposition = match db::tripwires::record_check(conn, &task.id, run_id, &tw, outcome) {
        Ok(recorded) => {
            if let Some(t) = recorded.transition {
                tripped = matches!(t, Transition::Tripped { .. });
                announce(task, &t);
            }
            if recorded.discarded { "discarded" } else { "accepted" }
        }
        Err(e) => {
            log::error!("tripwire: could not settle check run {run_id}: {e}");
            let mut failed = outcome.clone();
            failed.status = "failed".into();
            failed.result_text = Some(format!("Tripwire result not recorded: {e}\n\n{}",
                outcome.result_text.as_deref().unwrap_or("")));
            if let Err(e) = db::runs::finish(conn, run_id, &failed) {
                log::error!("tripwire: could not persist settlement failure for {run_id}: {e}");
            }
            "not recorded"
        }
    };
    log::info!("tripwire: check run {run_id} {disposition}");
    // The app live-refreshes on a run ending; a check is a run. Envelope
    // only — no banner from here, because a not-yet is not news, and a trip
    // has already been announced by `record_and_announce`.
    let env = Envelope::new("run-finished", &task.id)
        .with_tool("tripwire")
        .with_run_id(run_id)
        .with_summary(&format!("tripwire check {disposition}: {}", tw.kind().as_str()));
    let _ = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map(|rt| rt.block_on(crate::mcp::bridge::notify_delivered(&env)));
    tripped
}

/// A run's outcome, read as a tripwire attempt.
///
/// Only a `succeeded` run is even asked for its verdict; a timeout, a
/// ceiling, a cancel or a spawn failure is an error naming the status. Then
/// the last `VERDICT:` line decides, and UNSURE is an error on purpose — a
/// task must not stay hidden on the strength of a shrug, and five shrugs in
/// a row surface it.
pub fn verdict_outcome(outcome: &RunOutcome) -> Outcome {
    let text = outcome.result_text.as_deref().unwrap_or("").trim();
    if outcome.status != "succeeded" {
        let first = text.lines().find(|l| !l.trim().is_empty()).unwrap_or("").trim();
        return Outcome::Error(match outcome.stop_detail.as_deref() {
            Some(d) => format!("check {}: {d}", outcome.status),
            None if first.is_empty() => format!("check {}", outcome.status),
            None => format!("check {}: {first}", outcome.status),
        });
    }
    let (verdict, evidence) = tripwire::parse_verdict(text);
    match verdict {
        Some(Verdict::Tripped) => Outcome::Tripped(evidence),
        Some(Verdict::NotYet) => Outcome::NotYet(evidence),
        Some(Verdict::Unsure) => Outcome::Error(format!("the check was UNSURE: {evidence}")),
        None => Outcome::Error(format!(
            "the check's final message had no VERDICT line: {}",
            text.chars().take(200).collect::<String>()
        )),
    }
}

/// Record an attempt that never got a run row — the lease is a fresh id.
fn record_without_run(conn: &Connection, task: &Task, spec: &str, reason: &str) {
    let lease = uuid::Uuid::new_v4().to_string();
    match db::tripwires::claim(conn, &task.id, &lease, &crate::host::host_id(), spec, SCRIPT_LEASE_MINUTES) {
        Ok(true) => record_and_announce(conn, task, &lease, &Outcome::Error(reason.to_string())),
        Ok(false) => {}
        Err(e) => log::error!("tripwire: could not claim {} to record a refusal: {e}", task.id),
    }
}

fn record_and_announce(conn: &Connection, task: &Task, lease_id: &str, outcome: &Outcome) {
    match db::tripwires::record(conn, &task.id, lease_id, outcome) {
        Ok(recorded) => {
            if recorded.discarded {
                log::info!("tripwire: check on {} discarded (task changed or lease lost)", task.id);
            }
            if let Some(t) = recorded.transition {
                announce(task, &t);
            }
        }
        Err(e) => log::error!("tripwire: could not record the check on {}: {e}", task.id),
    }
}

/// A trip waiting to be read (briefed, and interpreted when its `on_trip` asks),
/// with its evidence in full.
///
/// The evidence here is what the script actually wrote (bounded by
/// [`CAPTURE_BYTES`]), not the `last_note` the attempt stored — `bound_note`
/// keeps [`tripwire::NOTE_CHARS`] and the report that motivated this feature is
/// ten times that. Carrying it out of `run_claimed` in memory is the only way
/// the interpretation sees the same bytes a human running the script by hand
/// would.
#[derive(Debug, Clone)]
pub struct Pending {
    pub task: Task,
    pub evidence: String,
}

impl Pending {
    pub fn wants_interpretation(&self) -> bool {
        crate::tripwire::OnTrip::from_db(self.task.tripwire_on_trip.as_deref()).wants_interpretation()
    }
}

/// Evaluate each claimed attempt in turn and record it. Announces every
/// transition AFTER its transaction commits.
///
/// Returns the transitions **and** the trips with evidence to read: each gets a
/// brief, and an interpretation too when its `on_trip` asked for one. It returns them rather than launching them so this function
/// stays free of `claude -p`: it is the one the tests drive directly, and a
/// spawn hidden in here would make every tripwire test either spend tokens or
/// need a fake CLI.
pub fn run_claimed(
    conn: &Connection,
    dir: &Path,
    claimed: Vec<Claimed>,
) -> (Vec<Transition>, Vec<Pending>) {
    let mut announced = Vec::new();
    let mut pending = Vec::new();
    for c in claimed {
        let outcome = match &c.check {
            Check::Unsupported(reason) => Outcome::Error(reason.clone()),
            Check::Script { name, arg } => match tripwire::script_path_in(dir, name) {
                Err(e) => Outcome::Error(e),
                Ok(path) => run_script(
                    &path,
                    arg.as_deref(),
                    &cwd_for(&c.task, dir),
                    &env_for(conn, &c.task),
                    Duration::from_secs(SCRIPT_TIMEOUT_SECS),
                ),
            },
            Check::Jev { condition } => match crate::jev::condition_holds(conn, &c.task, condition) {
                Ok(p) if p >= 0.75 => Outcome::Tripped(format!(
                    "Jev judged the condition satisfied (probability {p:.2})"
                )),
                Ok(p) => Outcome::NotYet(format!(
                    "Jev judged the condition not yet satisfied (probability {p:.2})"
                )),
                Err(e) => Outcome::Error(format!("Jev check failed: {e}")),
            },
        };
        log::info!(
            "tripwire: {} {} → {}",
            c.task.short_id.map(|n| format!("T{n}")).unwrap_or_else(|| c.task.id.clone()),
            c.task.tripwire.as_deref().unwrap_or("?"),
            outcome.kind().as_str()
        );
        match db::tripwires::record(conn, &c.task.id, &c.lease_id, &outcome) {
            Ok(recorded) => {
                if recorded.discarded {
                    log::info!("tripwire: attempt on {} discarded (task changed or lease lost)", c.task.id);
                }
                if let Some(t) = recorded.transition {
                    // Only a committed TRIP earns a reading, and only
                    // one that was not discarded — reading the output of a
                    // check nobody is waiting for any more would comment on a
                    // task whose spec has since changed.
                    if matches!(t, Transition::Tripped { .. }) {
                        let evidence = outcome.note().trim().to_string();
                        if evidence.is_empty() {
                            log::info!(
                                "tripwire: {} tripped with no output, so there is nothing to read",
                                c.task.id
                            );
                        } else {
                            pending.push(Pending { task: c.task.clone(), evidence });
                        }
                    }
                    announce(&c.task, &t);
                    announced.push(t);
                }
            }
            Err(e) => log::error!("tripwire: could not record attempt on {}: {e}", c.task.id),
        }
    }
    (announced, pending)
}

// ── the interpretation lane ─────────────────────────────────────────────

/// Why the lane declined to interpret — logged, never recorded. None of these
/// is a fact about the evidence, and the evidence is already on the task.
#[derive(Debug, PartialEq, Eq)]
pub enum InterpretAdmission {
    /// The day's whole token budget would be crossed by this run's ceiling.
    DailyCapReached { spent: i64, ceiling: i64, cap: i64 },
    /// The tripwire lane's own sub-cap would be crossed.
    SubCapReached { spent: i64, ceiling: i64, cap: i64 },
    Admitted,
}

/// The budget admission for an interpretation, as pure arithmetic.
///
/// **It has to be asked here, by this lane, because of where the lane sits.**
/// The script pass runs ABOVE the tick's budget return on purpose — a spent
/// budget is no reason not to run a zero-token script (gotcha #42) — and an
/// interpretation is launched from inside that pass. So it cannot inherit the
/// gate's answer and must re-ask the two questions the gate would have asked:
/// the global daily cap first and the tripwire sub-cap second, in that order,
/// for `runner::gate`'s own reason (a host asked to explain itself should not
/// name its share of a budget that is already gone).
///
/// The whole ceiling is reserved, not the expected spend, so a cap cannot be
/// overshot by a run already burning — `admit_check`'s rule, unchanged.
pub fn admit_interpret(
    tokens_today: i64,
    daily_cap: i64,
    tripwire_today: i64,
    sub_cap: i64,
    ceiling: i64,
) -> InterpretAdmission {
    if daily_cap > 0 && tokens_today.saturating_add(ceiling) > daily_cap {
        return InterpretAdmission::DailyCapReached {
            spent: tokens_today,
            ceiling,
            cap: daily_cap,
        };
    }
    if sub_cap > 0 && tripwire_today.saturating_add(ceiling) > sub_cap {
        return InterpretAdmission::SubCapReached {
            spent: tripwire_today,
            ceiling,
            cap: sub_cap,
        };
    }
    InterpretAdmission::Admitted
}

/// The bounds one interpretation runs under.
///
/// No `mirror` and no `extra_mcp`, and neither is an omission: there is no
/// workspace to describe and no server to name (`claude::command` returns no
/// `--mcp-config` for this kind, so under `--strict-mcp-config` an entry here
/// would be dead weight at best). `min_nonzero` for the same reason a check
/// uses it — a task whose work runs uncapped must not hand "no ceiling" to a
/// run nobody asked for today.
pub fn interpret_limits(task: &Task, settings: &BudgetSettings) -> RunLimits {
    RunLimits {
        mirror: None,
        extra_mcp: Vec::new(),
        timeout: Duration::from_secs(interpret_timeout_minutes(task, settings) as u64 * 60),
        model: check_model_for(task, settings),
        max_turns: tripwire::min_nonzero(settings.max_turns, tripwire::INTERPRET_MAX_TURNS),
        token_ceiling: tripwire::min_nonzero(
            crate::runner::token_cap_for(task, settings),
            tripwire::INTERPRET_TOKEN_CEILING,
        ),
    }
}

/// The wall clock for an interpretation, in minutes. Resolved on its own
/// because the run row records it and the sweep judges against it.
pub fn interpret_timeout_minutes(task: &Task, settings: &BudgetSettings) -> i64 {
    tripwire::min_nonzero(
        crate::runner::timeout_for(task, settings),
        tripwire::INTERPRET_TIMEOUT_MINUTES,
    )
}

/// The directory an interpretation runs in.
///
/// **Never `$HOME` and never the task's repo** — an app-owned scratch dir under
/// the data dir, created empty. With zero tools this is cosmetic as a boundary
/// and is set anyway, for the reason `WorkspaceKind::Detached` gives: the cwd of
/// an unattended process is not the place to be relaxed, and `claude` resolves
/// its own project-level config against it. A repo-less task has no repo to use
/// and a repo-bound one must not have its tree touched by a run that cannot see
/// it.
fn interpret_cwd(run_id: &str) -> Result<PathBuf, String> {
    let path = crate::paths::run_workspace(run_id);
    std::fs::create_dir_all(&path)
        .map_err(|e| format!("could not create {}: {e}", path.display()))?;
    Ok(path)
}

/// Read one trip's evidence and write what it means onto the task.
///
/// Runs SEQUENTIALLY on the script lane's worker thread, which already holds an
/// `in_flight` slot for its batch — so `--once` waits for it without any extra
/// bookkeeping, and two interpretations can never overlap on one host even
/// before `start_interpret`'s own check.
///
/// Every refusal is a log line and nothing else. The evidence is already on the
/// task as a comment, which is exactly today's behaviour, so a missed
/// interpretation costs a reading and never the report.
pub fn interpret_one(conn: &mut Connection, p: &Pending, settings: &BudgetSettings) -> bool {
    let task = &p.task;
    let label = task.short_id.map(|n| format!("T{n}")).unwrap_or_else(|| task.id.clone());

    let limits = interpret_limits(task, settings);
    let tokens_today = db::runs::total_tokens_today(conn).unwrap_or(0);
    let tripwire_today = db::runs::tripwire_tokens_today(conn).unwrap_or(0);
    match admit_interpret(
        tokens_today,
        settings.daily_token_cap,
        tripwire_today,
        settings.tripwire_daily_token_cap,
        limits.token_ceiling,
    ) {
        InterpretAdmission::Admitted => {}
        other => {
            log::info!("tripwire: {label} tripped but was not interpreted — {other:?}");
            return false;
        }
    }

    let Some(cli) = crate::runner::Provider::Claude.find_cli() else {
        log::warn!(
            "tripwire: {label} tripped and asked for an interpretation, but the Claude CLI \
             wasn't found on this host"
        );
        return false;
    };

    let timeout_minutes = interpret_timeout_minutes(task, settings);
    // The host's declared narrowing is not available here — the script lane has
    // no `HostCapability` and must not grow a reason to register one — so this
    // is the GLOBAL ceiling. Narrower than it would be is the safe direction,
    // and `start_interpret` re-reads the count inside its own transaction.
    let max_concurrent = settings.max_concurrent;
    let run = match db::runs::start_interpret(conn, &task.id, max_concurrent, timeout_minutes) {
        Ok(Some(r)) => r,
        // At the host's ceiling, or the lane is already busy. Ordinary.
        Ok(None) => return false,
        Err(e) => {
            log::warn!("tripwire: could not start an interpretation for {label}: {e}");
            return false;
        }
    };

    // The evidence is staged BEFORE the prompt is built, because the prompt
    // builder reads it back off disk (see `dispatch::write_interpret_evidence`).
    if let Err(e) = crate::dispatch::write_interpret_evidence(task, &p.evidence) {
        let outcome = crate::runner::RunOutcome::default_failed(
            BackgroundExecutor::Claude,
            format!("could not stage the evidence to interpret: {e}"),
        );
        let _ = db::runs::finish(conn, &run.id, &outcome);
        return false;
    }
    let repo = match interpret_cwd(&run.id) {
        Ok(p) => p,
        Err(reason) => {
            let outcome = crate::runner::RunOutcome::default_failed(
                BackgroundExecutor::Claude,
                format!("Interpretation refused: {reason}"),
            );
            let _ = db::runs::finish(conn, &run.id, &outcome);
            return false;
        }
    };

    log::info!(
        "tripwire: {label} interpreting {} chars of evidence as run {} ({} turns · {} tokens · \
         {timeout_minutes} min)",
        p.evidence.chars().count(),
        run.id,
        limits.max_turns,
        limits.token_ceiling
    );
    let outcome = crate::runner::run_one_recorded(
        task,
        &repo,
        crate::runner::Provider::Claude,
        &cli,
        &limits,
        &run.id,
        RunKind::Interpret,
    );
    finish_interpret(conn, task, &run.id, &outcome);
    // The scratch workspace is ours and holds nothing anybody reads — unlike
    // the per-task scratch dir, which keeps the prompt and the evidence.
    let _ = std::fs::remove_dir_all(&repo);
    true
}

/// How long a brief waits for a free slot. A trip that starts its own agent run,
/// or a check still finishing, holds one for a moment; the phone's push waits
/// longer than this plus [`tripwire::BRIEF_TIMEOUT_MINUTES`].
const BRIEF_SLOT_WAIT: Duration = Duration::from_secs(45);

/// The bounds one brief runs under. The model is the brief's own, never the
/// task's: see [`tripwire::BRIEF_MODEL`].
pub fn brief_limits(task: &Task, settings: &BudgetSettings) -> RunLimits {
    RunLimits {
        timeout: Duration::from_secs(tripwire::BRIEF_TIMEOUT_MINUTES as u64 * 60),
        model: Some(tripwire::BRIEF_MODEL.into()),
        ..interpret_limits(task, settings)
    }
}

/// Write the two lines a phone shows for this trip ([`tripwire::Brief`]).
///
/// The same admission, slot and zero-tool grant as [`interpret_one`], and the
/// same rule for refusals: a log line only. Without a brief the push falls back
/// to the evidence, which is what it always sent.
pub fn brief_one(conn: &mut Connection, p: &Pending, settings: &BudgetSettings) -> bool {
    let label = p.task.short_id.map(|n| format!("T{n}")).unwrap_or_else(|| p.task.id.clone());
    if p.evidence.trim().is_empty() {
        return false;
    }
    // Re-read: the trip changed the status, and the brief must say whether an
    // agent already has it.
    let task = match db::tasks::get(conn, &p.task.id) {
        Ok(Some(t)) => t,
        _ => return false,
    };
    let limits = brief_limits(&task, settings);
    match admit_interpret(
        db::runs::total_tokens_today(conn).unwrap_or(0),
        settings.daily_token_cap,
        db::runs::tripwire_tokens_today(conn).unwrap_or(0),
        settings.tripwire_daily_token_cap,
        limits.token_ceiling,
    ) {
        InterpretAdmission::Admitted => {}
        other => {
            log::info!("tripwire: {label} tripped but got no brief — {other:?}");
            return false;
        }
    }
    let Some(cli) = crate::runner::Provider::Claude.find_cli() else {
        log::warn!("tripwire: {label} got no brief: the Claude CLI wasn't found on this host");
        return false;
    };
    let deadline = Instant::now() + BRIEF_SLOT_WAIT;
    let run = loop {
        match db::runs::start_interpret(
            conn,
            &task.id,
            settings.max_concurrent,
            tripwire::BRIEF_TIMEOUT_MINUTES,
        ) {
            Ok(Some(r)) => break r,
            Ok(None) if Instant::now() < deadline => std::thread::sleep(Duration::from_secs(3)),
            Ok(None) => {
                log::info!("tripwire: {label} got no brief: no free slot");
                return false;
            }
            Err(e) => {
                log::warn!("tripwire: could not start a brief for {label}: {e}");
                return false;
            }
        }
    };
    let staged = crate::dispatch::write_interpret_evidence(&task, &p.evidence)
        .map_err(|e| e.to_string())
        .and_then(|_| interpret_cwd(&run.id));
    let cwd = match staged {
        Ok(c) => c,
        Err(reason) => {
            let outcome = crate::runner::RunOutcome::default_failed(
                BackgroundExecutor::Claude,
                format!("Brief refused: {reason}"),
            );
            let _ = db::runs::finish(conn, &run.id, &outcome);
            return false;
        }
    };
    let outcome = crate::runner::run_one_recorded(
        &task,
        &cwd,
        crate::runner::Provider::Claude,
        &cli,
        &limits,
        &run.id,
        RunKind::Brief,
    );
    let _ = std::fs::remove_dir_all(&cwd);
    finish_brief(conn, &task, &run.id, &outcome)
}

/// Close a brief: the comment FIRST, then the run row.
///
/// The order is what gets it to the phone. A run finishing is what makes the
/// sync thread reconcile at once (`sync::auto::quick_pass`); a comment written
/// after that could miss the pass and reach the server five minutes later, by
/// when the push has gone out without it.
pub fn finish_brief(conn: &Connection, task: &Task, run_id: &str, outcome: &RunOutcome) -> bool {
    let label = task.short_id.map(|n| format!("T{n}")).unwrap_or_else(|| task.id.clone());
    let brief = (outcome.status == "succeeded")
        .then(|| tripwire::Brief::parse(outcome.result_text.as_deref().unwrap_or("")))
        .flatten();
    let written = match &brief {
        Some(b) => {
            let spec = task.tripwire.as_deref().unwrap_or("the tripwire");
            match crate::db::comments::add(
                conn,
                &task.id,
                crate::db::comments::AUTHOR_TRIPWIRE,
                &b.comment(spec),
            ) {
                Ok(_) => true,
                Err(e) => {
                    log::error!("tripwire: could not write the brief onto {label}: {e}");
                    false
                }
            }
        }
        None => {
            log::warn!("tripwire: {label} brief ended {} with no usable lines", outcome.status);
            false
        }
    };
    if let Err(e) = db::runs::finish(conn, run_id, outcome) {
        log::error!("tripwire: could not record brief run {run_id}: {e}");
    }
    written
}

/// Close an interpretation: finish the run row, write the reading onto the task.
///
/// The comment is the product, so a run that produced no usable text writes
/// nothing rather than a comment saying it failed: the evidence is already on
/// the task under the same author, and a second entry announcing that the
/// reading did not happen buries it. The run row carries the status for anyone
/// asking why.
pub fn finish_interpret(conn: &Connection, task: &Task, run_id: &str, outcome: &RunOutcome) {
    if let Err(e) = db::runs::finish(conn, run_id, outcome) {
        log::error!("tripwire: could not record interpretation run {run_id}: {e}");
    }
    let label = task.short_id.map(|n| format!("T{n}")).unwrap_or_else(|| task.id.clone());
    let text = outcome.result_text.as_deref().unwrap_or("").trim();
    if outcome.status != "succeeded" || text.is_empty() {
        log::warn!(
            "tripwire: {label} interpretation ended {} with {} chars — nothing written to the \
             task; the evidence comment stands on its own",
            outcome.status,
            text.chars().count()
        );
        return;
    }
    let spec = task.tripwire.as_deref().unwrap_or("the tripwire");
    if let Err(e) = crate::db::comments::add(
        conn,
        &task.id,
        crate::db::comments::AUTHOR_TRIPWIRE,
        &format!("What it means · {spec}\n\n{text}"),
    ) {
        log::error!("tripwire: could not write the interpretation onto {label}: {e}");
        return;
    }
    let env = Envelope::new("run-finished", &task.id)
        .with_tool("tripwire")
        .with_run_id(run_id)
        .with_summary("tripwire interpretation");
    let _ = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map(|rt| rt.block_on(crate::mcp::bridge::notify_delivered(&env)));
}

/// The task's repo when it is a real directory, else the data dir — which is
/// the tripwires directory's parent, so a test's temp root serves the same
/// role.
fn cwd_for(task: &Task, dir: &Path) -> PathBuf {
    if let Some(repo) = task.repo_path.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        let p = PathBuf::from(repo);
        if p.is_dir() {
            return p;
        }
    }
    dir.parent().map(Path::to_path_buf).unwrap_or_else(|| dir.to_path_buf())
}

/// A run watch also gets `CXTASKS_SINCE`: the start of its last successful
/// run (`db::tripwires::watch_since`), so the script can report only events
/// the work has not caught up on. Unset before the first such run, and on
/// every other kind of tripwire.
fn env_for(conn: &Connection, task: &Task) -> Vec<(&'static str, String)> {
    let mut env = base_env(task);
    if task.is_run_watch() {
        match db::tripwires::watch_since(conn, &task.id) {
            Ok(Some(since)) => env.push(("CXTASKS_SINCE", since)),
            Ok(None) => {}
            Err(e) => log::warn!("tripwire: could not read CXTASKS_SINCE for {}: {e}", task.id),
        }
    }
    env
}

fn base_env(task: &Task) -> Vec<(&'static str, String)> {
    vec![
        ("CXTASKS_TASK_ID", task.id.clone()),
        (
            "CXTASKS_TASK_REF",
            task.short_id.map(|n| format!("T{n}")).unwrap_or_default(),
        ),
        ("CXTASKS_TASK_TITLE", task.title.clone()),
        ("CXTASKS_TRIPWIRE", "1".into()),
    ]
}

/// What a reader thread has captured so far — shared, because the thread may
/// outlive the attempt (see [`Capture::finish`]).
struct Capture {
    buf: Arc<Mutex<(Vec<u8>, bool)>>,
    handle: JoinHandle<()>,
}

impl Capture {
    /// Collect the text. Waits for the reader to finish for at most `grace`,
    /// then takes whatever it has.
    ///
    /// The bounded wait is the point. A pipe stays open as long as ANY
    /// process holds its write end, and a script that backgrounds something
    /// (`some-daemon &`) — or one killed while its own child lives on — leaves
    /// a writer behind. Joining unconditionally would wait on that stranger
    /// for as long as it likes; the runner tick would be stuck behind a
    /// process it did not start. So the thread is left to die when the pipe
    /// finally closes, and the attempt moves on with what it saw.
    fn finish(self, grace: Duration) -> (String, bool) {
        let deadline = Instant::now() + grace;
        while !self.handle.is_finished() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(20));
        }
        if self.handle.is_finished() {
            let _ = self.handle.join();
        }
        let (bytes, dropped) = self.buf.lock().map(|g| g.clone()).unwrap_or_default();
        (String::from_utf8_lossy(&bytes).into_owned(), dropped)
    }
}

/// Read a pipe to exhaustion on its own thread, keeping the first
/// [`CAPTURE_BYTES`].
///
/// Keeps READING after the cap — the point is that the child can never block
/// on a full pipe, and stopping at the cap would be exactly that.
fn drain<R: Read + Send + 'static>(reader: Option<R>) -> Capture {
    let buf: Arc<Mutex<(Vec<u8>, bool)>> = Arc::new(Mutex::new((Vec::new(), false)));
    let shared = buf.clone();
    let handle = std::thread::spawn(move || {
        let Some(mut r) = reader else { return };
        let mut scratch = [0u8; 8192];
        loop {
            match r.read(&mut scratch) {
                Ok(0) | Err(_) => break,
                Ok(n) => {
                    if let Ok(mut g) = shared.lock() {
                        let room = CAPTURE_BYTES.saturating_sub(g.0.len());
                        if room >= n {
                            g.0.extend_from_slice(&scratch[..n]);
                        } else {
                            g.0.extend_from_slice(&scratch[..room]);
                            g.1 = true;
                        }
                    }
                }
            }
        }
    });
    Capture { buf, handle }
}

/// Kill the script AND everything it started. The child is put in its own
/// process group at spawn, so one signal to the group reaches a `sleep` the
/// script is waiting on — killing `sh` alone would leave that grandchild
/// running for its full duration with the stdout pipe still open.
fn kill_tree(child: &mut Child) {
    #[cfg(unix)]
    {
        let pid = child.id() as libc::pid_t;
        // Negative pid = the whole group. Best effort; the plain kill follows.
        unsafe {
            libc::kill(-pid, libc::SIGKILL);
        }
    }
    let _ = child.kill();
    let _ = child.wait();
}

/// Spawn one script and map how it ended onto an [`Outcome`].
pub fn run_script(
    path: &Path,
    arg: Option<&str>,
    cwd: &Path,
    env: &[(&str, String)],
    timeout: Duration,
) -> Outcome {
    let mut cmd = Command::new(path);
    if let Some(a) = arg {
        // Through `arg`, never a shell: the value reaches the script as one
        // argv entry whatever characters it holds.
        cmd.arg(a);
    }
    cmd.current_dir(cwd)
        .envs(env.iter().map(|(k, v)| (*k, v.as_str())))
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    // Its own process group, so `kill_tree` can reach what it spawns.
    #[cfg(unix)]
    cmd.process_group(0);
    let mut child = match cmd.spawn() {
        Ok(c) => c,
        Err(e) => return Outcome::Error(format!("could not start {}: {e}", path.display())),
    };
    let out = drain(child.stdout.take());
    let err = drain(child.stderr.take());

    let started = Instant::now();
    let ended = loop {
        match child.try_wait() {
            Ok(Some(status)) => break Ok(status),
            Ok(None) => {
                if started.elapsed() >= timeout {
                    kill_tree(&mut child);
                    break Err(format!("timed out after {} s and was killed", timeout.as_secs()));
                }
                std::thread::sleep(Duration::from_millis(250));
            }
            Err(e) => {
                kill_tree(&mut child);
                break Err(format!("could not wait for the script: {e}"));
            }
        }
    };
    // The child has exited; its pipes close unless something it started is
    // still holding them. Two seconds is generous for a closed pipe and short
    // enough that a stranger holding it open cannot stall the tick.
    let (stdout, out_dropped) = out.finish(Duration::from_secs(2));
    let (stderr, err_dropped) = err.finish(Duration::from_secs(2));
    let mark = |s: String, dropped: bool| {
        let s = s.trim().to_string();
        if dropped {
            format!("{s} …[output truncated at {CAPTURE_BYTES} bytes]")
        } else {
            s
        }
    };
    let stdout = mark(stdout, out_dropped);
    let stderr = mark(stderr, err_dropped);
    let detail = |primary: &str, secondary: &str| -> String {
        if !primary.is_empty() {
            primary.to_string()
        } else {
            secondary.to_string()
        }
    };

    match ended {
        Err(why) => Outcome::Error(match stderr.is_empty() {
            true => why,
            false => format!("{why}: {stderr}"),
        }),
        Ok(status) => match status.code() {
            Some(0) => Outcome::Tripped(stdout),
            Some(1) => Outcome::NotYet(detail(&stdout, &stderr)),
            Some(code) => Outcome::Error(format!("exit {code}: {}", detail(&stderr, &stdout))),
            None => Outcome::Error(format!("killed by a signal: {}", detail(&stderr, &stdout))),
        },
    }
}

/// Hand the transition to whoever is in front of the user. The app, if it is
/// listening, posts the banner around what is on screen; otherwise this
/// process posts through the platform hook (silent on a host with nobody at
/// it — see `notify`).
fn announce(task: &Task, t: &Transition) {
    let (kind, title, note) = match t {
        Transition::Tripped { note, completed, .. } => (
            "tripwire-tripped",
            if *completed {
                "CXTasks — tripwire tripped, task completed"
            } else {
                "CXTasks — tripwire tripped"
            },
            note,
        ),
        Transition::Failed { note, .. } => ("tripwire-failed", "CXTasks — tripwire check failed", note),
    };
    announce_notice(task, kind, title, note);
}

fn announce_notice(task: &Task, kind: &str, title: &str, note: &str) {
    let first_line = note
        .lines()
        .find(|l| !l.trim().is_empty())
        .unwrap_or("")
        .chars()
        .take(120)
        .collect::<String>();
    let summary = if first_line.is_empty() {
        task.title.clone()
    } else {
        format!("{} — {first_line}", task.title)
    };
    let env = Envelope::new(kind, &task.id)
        .with_tool("tripwire")
        .with_summary(&summary);
    let delivered = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map(|rt| rt.block_on(crate::mcp::bridge::notify_delivered(&env)))
        .unwrap_or(false);
    if !delivered {
        crate::notify::post(&task.id, title, &summary);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::schema::test_conn;
    use crate::db::tasks::{create, get, NewTask, TaskPatch};
    use crate::runner::{lanes, Gate};
    use std::os::unix::fs::PermissionsExt;

    /// A throwaway data root with a `tripwires/` inside it, so `cwd_for`'s
    /// fallback (the dir's parent) is a real directory.
    fn root(tag: &str) -> PathBuf {
        let r = std::env::temp_dir().join(format!("cxtasks-tw-{tag}-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(r.join("tripwires")).unwrap();
        r
    }

    fn script(root: &Path, name: &str, body: &str) {
        let p = root.join("tripwires").join(name);
        std::fs::write(&p, format!("#!/bin/sh\n{body}\n")).unwrap();
        std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o755)).unwrap();
    }

    fn armed(conn: &Connection, spec: &str, every: Option<i64>, on_trip: Option<&str>) -> Task {
        create(
            conn,
            &NewTask {
                title: "gate".into(),
                tripwire: Some(spec.into()),
                tripwire_every_minutes: every,
                tripwire_on_trip: on_trip.map(str::to_string),
                ..Default::default()
            },
        )
        .unwrap()
    }

    fn pass(conn: &Connection, root: &Path) -> Vec<Transition> {
        pass_full(conn, root).0
    }

    /// `pass` plus whatever asked to be interpreted. Separate so the dozens of
    /// existing callers stay a one-liner and the interpretation tests can see
    /// the half they care about.
    fn pass_full(conn: &Connection, root: &Path) -> (Vec<Transition>, Vec<Pending>) {
        let claimed = claim_due(conn, &root.join("tripwires"), SCRIPTS_PER_TICK).unwrap();
        run_claimed(conn, &root.join("tripwires"), claimed)
    }

    // ── on_trip = interpret ─────────────────────────────────────────────

    /// **The T226 shape, and the measurement that decided the design.** A trip
    /// under `interpret` carries its evidence out IN FULL, while the comment the
    /// task gets is bounded to `NOTE_CHARS` — so an interpretation reading the
    /// comment would be reading a ninth of its own report.
    #[test]
    fn a_trip_asking_to_be_interpreted_carries_more_evidence_than_the_comment_can_hold() {
        let conn = test_conn();
        let r = root("interpret");
        // 60 lines of ~30 chars: comfortably past NOTE_CHARS (500), comfortably
        // inside CAPTURE_BYTES (4096).
        script(
            &r,
            "io-report",
            "i=0; while [ $i -lt 60 ]; do echo \"2026-09-30 host 426.39 GB line $i\"; i=$((i+1)); done; exit 0",
        );
        let t = armed(&conn, "script:io-report", Some(60), Some("interpret"));

        let (transitions, pending) = pass_full(&conn, &r);
        assert!(matches!(&transitions[..], [Transition::Tripped { completed: false, .. }]), "{transitions:?}");
        assert_eq!(pending.len(), 1, "the trip asked to be interpreted: {pending:?}");
        assert_eq!(pending[0].task.id, t.id);

        let evidence = &pending[0].evidence;
        assert!(evidence.contains("line 0") && evidence.contains("line 59"), "the whole output");
        assert!(
            evidence.chars().count() > tripwire::NOTE_CHARS,
            "the fixture has to be bigger than the note, or it proves nothing: {}",
            evidence.chars().count()
        );

        // And the comment really is the truncated half — this is the gap.
        let log = crate::db::comments::for_task(&conn, &t.id).unwrap();
        assert!(log[0].body.contains("line 0"), "{}", log[0].body);
        assert!(
            !log[0].body.contains("line 59"),
            "if the comment held the whole report there would be nothing to fix: {}",
            log[0].body
        );

        // An interpretation does NOT complete the task, and does not re-arm it.
        let after = get(&conn, &t.id).unwrap().unwrap();
        assert_ne!(after.status, "done", "interpret surfaces, it does not close");
        assert_eq!(after.tripwire_state.as_deref(), Some("tripped"));
        assert!(!after.is_monitor(), "interpret is not monitor");
        let _ = std::fs::remove_dir_all(&r);
    }

    /// Every trip with evidence is handed on for its brief, whatever its policy,
    /// and only `interpret` asks for the long reading as well. A not-yet asks for
    /// neither, which is what keeps a cadenced tripwire from paying every hour.
    #[test]
    fn every_trip_is_briefed_and_only_interpret_is_interpreted() {
        for (policy, body, briefed, interpreted) in [
            (None, "echo yes; exit 0", true, false),
            (Some("complete"), "echo yes; exit 0", true, false),
            (Some("monitor"), "echo yes; exit 0", true, false),
            (Some("interpret"), "echo yes; exit 0", true, true),
            (Some("interpret"), "echo no; exit 1", false, false),
            (Some("interpret"), "echo boom >&2; exit 7", false, false),
            // Tripped with NO output: there is nothing to read.
            (Some("interpret"), "exit 0", false, false),
        ] {
            let conn = test_conn();
            let r = root("nointerp");
            script(&r, "s", body);
            armed(&conn, "script:s", Some(60), policy);
            let (_, pending) = pass_full(&conn, &r);
            assert_eq!(!pending.is_empty(), briefed, "{policy:?} / {body}: brief");
            assert_eq!(pending.iter().any(Pending::wants_interpretation), interpreted, "{policy:?} / {body}: reading");
            let _ = std::fs::remove_dir_all(&r);
        }
    }

    /// A spec whose task is no longer ours is DISCARDED, and a discarded
    /// attempt must not produce a reading either — commenting on a task whose
    /// tripwire has since changed is a confident answer to a stale question.
    #[test]
    fn a_discarded_attempt_asks_for_no_interpretation() {
        let conn = test_conn();
        let r = root("discard-interp");
        script(&r, "slow-true", "echo 'the report'; exit 0");
        let t = armed(&conn, "script:slow-true", Some(60), Some("interpret"));
        let claimed = claim_due(&conn, &r.join("tripwires"), SCRIPTS_PER_TICK).unwrap();
        assert_eq!(claimed.len(), 1);
        // The spec changes under the claim.
        crate::db::tasks::update(
            &conn,
            &t.id,
            &TaskPatch { tripwire: Some(Some("script:something-else".into())), ..Default::default() },
        )
        .unwrap();
        let (transitions, pending) = run_claimed(&conn, &r.join("tripwires"), claimed);
        assert!(transitions.is_empty(), "{transitions:?}");
        assert!(pending.is_empty(), "a discarded attempt produced a reading: {pending:?}");
        let _ = std::fs::remove_dir_all(&r);
    }

    #[test]
    fn exit_zero_trips_and_with_complete_finishes_the_task() {
        let conn = test_conn();
        let r = root("trip");
        script(&r, "always-true", "echo 'user 7 linked a bank'; exit 0");
        let t = armed(&conn, "script:always-true", Some(5), Some("complete"));
        let dependent = create(&conn, &NewTask { title: "legal".into(), ..Default::default() }).unwrap();
        crate::db::deps::add(&conn, &dependent.id, &t.id).unwrap();

        let transitions = pass(&conn, &r);
        assert!(matches!(&transitions[..], [Transition::Tripped { completed: true, .. }]), "{transitions:?}");
        let after = get(&conn, &t.id).unwrap().unwrap();
        assert_eq!(after.status, "done");
        assert_eq!(after.tripwire_state.as_deref(), Some("tripped"));
        let log = crate::db::comments::for_task(&conn, &t.id).unwrap();
        assert!(log[0].body.contains("user 7 linked a bank"), "{}", log[0].body);
        assert!(crate::db::deps::blocked_task_ids(&conn).unwrap().is_empty(), "dependent released");
        let _ = std::fs::remove_dir_all(&r);
    }

    #[test]
    fn exit_one_is_not_yet_and_the_task_stays_hidden() {
        let conn = test_conn();
        let r = root("notyet");
        script(&r, "not-yet", "echo '0 users'; exit 1");
        let t = armed(&conn, "script:not-yet", Some(5), None);
        let transitions = pass(&conn, &r);
        assert!(transitions.is_empty());
        let after = get(&conn, &t.id).unwrap().unwrap();
        assert!(after.tripwire_armed());
        let rt = crate::db::tripwires::for_task(&conn, &t.id).unwrap().unwrap();
        assert_eq!(rt.last_outcome.as_deref(), Some("not_yet"));
        assert_eq!(rt.last_note.as_deref(), Some("0 users"));
        assert!(rt.lease_id.is_none());
        // Hidden from the actionable views, present in Waiting — the one
        // "not yet" list (invariant 26).
        use crate::db::tasks::{list, ListFilters, View};
        let open = list(&conn, &ListFilters { view: Some(View::Open), ..Default::default() }).unwrap();
        assert!(open.is_empty());
        let waiting = list(&conn, &ListFilters { view: Some(View::Waiting), ..Default::default() }).unwrap();
        assert_eq!(waiting.len(), 1);
        let _ = std::fs::remove_dir_all(&r);
    }

    #[test]
    fn a_manual_tripwire_that_errors_surfaces_at_once_with_stderr_as_the_note() {
        let conn = test_conn();
        let r = root("err");
        script(&r, "broken", "echo 'no such table: users' >&2; exit 2");
        let t = armed(&conn, "script:broken", None, None);
        assert!(pass(&conn, &r).is_empty(), "manual and unrequested: nothing runs");
        crate::db::tasks::update(&conn, &t.id, &TaskPatch { tripwire_check_requested: Some(true), ..Default::default() }).unwrap();
        let transitions = pass(&conn, &r);
        assert!(matches!(&transitions[..], [Transition::Failed { failures: 1, .. }]), "{transitions:?}");
        let after = get(&conn, &t.id).unwrap().unwrap();
        assert_eq!(after.tripwire_state.as_deref(), Some("error"));
        let rt = crate::db::tripwires::for_task(&conn, &t.id).unwrap().unwrap();
        assert_eq!(rt.last_note.as_deref(), Some("exit 2: no such table: users"));
        assert!(rt.requested_at.is_none(), "the request was served");
        let _ = std::fs::remove_dir_all(&r);
    }

    /// The NAS shape: a script some other host holds. Not ours, so nothing is
    /// recorded at all. A false error here lands on a row the holder is
    /// answering correctly.
    #[test]
    fn a_script_held_elsewhere_is_left_alone() {
        let conn = test_conn();
        let r = root("elsewhere");
        let t = armed(&conn, "script:only-on-the-laptop", Some(5), None);
        assert!(pass(&conn, &r).is_empty());
        let rt = crate::db::tripwires::for_task(&conn, &t.id).unwrap().unwrap();
        assert_eq!(rt.failures, 0);
        assert!(rt.checked_at.is_none() && rt.lease_id.is_none(), "not claimed: {rt:?}");
        assert!(get(&conn, &t.id).unwrap().unwrap().tripwire_armed());
        assert_eq!(due_elsewhere(&conn, &r.join("tripwires")).unwrap(), 1);
        let _ = std::fs::remove_dir_all(&r);
    }

    /// No folder at all is the same answer, and it is what the NAS really has.
    #[test]
    fn a_host_with_no_tripwires_folder_claims_nothing() {
        let conn = test_conn();
        let r = root("nofolder");
        armed(&conn, "script:anything", Some(5), None);
        let missing = r.join("not-a-folder");
        assert!(claim_due(&conn, &missing, SCRIPTS_PER_TICK).unwrap().is_empty());
        let _ = std::fs::remove_dir_all(&r);
    }

    /// Scripts held elsewhere must not use up the scan: this is the failure a
    /// `list_due(limit)` would have, one host's backlog starving another's.
    #[test]
    fn scripts_held_elsewhere_cannot_starve_one_held_here() {
        let conn = test_conn();
        let r = root("starve");
        for i in 0..(SCRIPTS_PER_TICK + 5) {
            armed(&conn, &format!("script:elsewhere-{i}"), Some(5), None);
        }
        script(&r, "mine", "echo no; exit 1");
        let mine = armed(&conn, "script:mine", Some(5), None);
        let claimed = claim_due(&conn, &r.join("tripwires"), SCRIPTS_PER_TICK).unwrap();
        assert_eq!(claimed.len(), 1, "{claimed:?}");
        assert_eq!(claimed[0].task.id, mine.id);
        let _ = std::fs::remove_dir_all(&r);
    }

    /// A file that IS here and refused stays this host's error. Skipping it
    /// would hide a broken script behind "somebody else must have it".
    #[test]
    fn a_script_here_that_is_not_runnable_is_still_an_error() {
        let conn = test_conn();
        let r = root("noexec");
        let p = r.join("tripwires/not-executable");
        std::fs::write(&p, "#!/bin/sh\nexit 0\n").unwrap();
        std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o644)).unwrap();
        let t = armed(&conn, "script:not-executable", Some(5), None);
        pass(&conn, &r);
        let rt = crate::db::tripwires::for_task(&conn, &t.id).unwrap().unwrap();
        assert_eq!(rt.failures, 1);
        assert!(rt.last_note.as_deref().unwrap().contains("not-executable"));
        let _ = std::fs::remove_dir_all(&r);
    }

    fn backdate(conn: &Connection, id: &str) {
        conn.execute(
            "UPDATE tripwire_runtime SET checked_at = '2000-01-01 00:00:00' WHERE task_id = ?1",
            rusqlite::params![id],
        )
        .unwrap();
    }

    /// A non-holder emits a durable, deduplicated warning, not five fake
    /// failed checks. The owner remains due and the warning cannot hide it
    /// behind failure backoff or force a re-arm.
    #[test]
    fn a_script_no_host_has_checked_for_days_warns_without_claiming() {
        let conn = test_conn();
        let r = root("orphan");
        let t = armed(&conn, "script:typo-in-the-name", Some(5), None);
        backdate(&conn, &t.id);
        let before = db::tripwires::for_task(&conn, &t.id).unwrap().unwrap();
        for _ in 0..5 { assert!(pass(&conn, &r).is_empty()); }
        let after = db::tripwires::for_task(&conn, &t.id).unwrap().unwrap();
        assert_eq!(serde_json::to_value(before).unwrap(), serde_json::to_value(after).unwrap());
        let comments = db::comments::for_task(&conn, &t.id).unwrap();
        assert_eq!(comments.len(), 1);
        assert!(comments[0].body.contains(tripwire::ORPHAN_NOTE));
        assert!(comments[0].body.contains("typo-in-the-name"));
        let task = get(&conn, &t.id).unwrap().unwrap();
        assert!(task.tripwire_armed(), "warning is not a check result");
        assert!(task.tripwire_health_warning);
        assert!(db::tasks::next_task(&conn, None).unwrap().is_none(), "visibility must not release the unmet condition to /next");
        for view in [db::tasks::View::Open, db::tasks::View::Today] {
            assert!(db::tasks::list(&conn, &db::tasks::ListFilters { view: Some(view), ..Default::default() }).unwrap().iter().any(|t| t.id == task.id), "warning must be visible in {view:?}");
        }
        assert!(db::tasks::list(&conn, &db::tasks::ListFilters { view: Some(db::tasks::View::Waiting), ..Default::default() }).unwrap().is_empty());
        assert_eq!(db::tripwires::list_due(&conn, 10).unwrap().len(), 1);
        let _ = std::fs::remove_dir_all(&r);
    }

    #[test]
    fn a_holders_answer_ends_the_warning_episode() {
        let conn = test_conn();
        let holder = root("holder");
        let bystander = root("bystander");
        script(&holder, "shared", "echo nothing yet; exit 1");
        let t = armed(&conn, "script:shared", Some(5), None);
        backdate(&conn, &t.id);
        pass(&conn, &bystander);
        assert_eq!(db::comments::count_for_task(&conn, &t.id).unwrap(), 1);
        pass(&conn, &holder);
        let rt = db::tripwires::for_task(&conn, &t.id).unwrap().unwrap();
        assert_eq!(rt.failures, 0);
        assert_eq!(rt.last_outcome.as_deref(), Some("not_yet"));
        assert!(!get(&conn, &t.id).unwrap().unwrap().tripwire_health_warning);
        assert!(db::tasks::list(&conn, &db::tasks::ListFilters { view: Some(db::tasks::View::Open), ..Default::default() }).unwrap().is_empty());
        backdate_none(&conn, &t.id);
        assert!(pass(&conn, &bystander).is_empty());
        assert_eq!(db::comments::count_for_task(&conn, &t.id).unwrap(), 1);
        // A genuinely new long absence can warn again.
        conn.execute("UPDATE tripwire_runtime SET checked_at='2001-01-01 00:00:00' WHERE task_id=?1", [&t.id]).unwrap();
        pass(&conn, &bystander);
        assert_eq!(db::comments::count_for_task(&conn, &t.id).unwrap(), 2);
        let _ = std::fs::remove_dir_all(&holder);
        let _ = std::fs::remove_dir_all(&bystander);
    }

    #[test]
    fn a_reset_old_task_gets_a_fresh_inactivity_clock() {
        let conn = test_conn();
        let r = root("reset-clock");
        let t = armed(&conn, "script:elsewhere", Some(60), Some("monitor"));
        assign(&conn, &t.id, "some-other-host");
        conn.execute("UPDATE tasks SET created_at='2000-01-01' WHERE id=?1", [&t.id]).unwrap();
        backdate(&conn, &t.id);
        pass(&conn, &r);
        assert_eq!(db::comments::count_for_task(&conn, &t.id).unwrap(), 1);
        db::tripwires::reset_runtime(&conn, &t.id).unwrap();
        pass(&conn, &r);
        assert_eq!(db::comments::count_for_task(&conn, &t.id).unwrap(), 1);
        assert!(!get(&conn, &t.id).unwrap().unwrap().tripwire_health_warning);
        let rt = db::tripwires::for_task(&conn, &t.id).unwrap().unwrap();
        assert!(rt.checked_at.is_none() && rt.lease_id.is_none());
        assert!(!tripwire::is_orphaned(Some(60), db::tripwires::inactive_since(&rt), chrono::Utc::now()));
        // A recent explicit request is also evidence of activity, even if the
        // last completed check was old. A legacy orphan note cannot override it.
        backdate(&conn, &t.id);
        conn.execute("UPDATE tripwire_runtime SET last_note=?2 WHERE task_id=?1", rusqlite::params![t.id, tripwire::ORPHAN_NOTE]).unwrap();
        db::tripwires::request_check(&conn, &t.id).unwrap();
        pass(&conn, &r);
        assert_eq!(db::comments::count_for_task(&conn, &t.id).unwrap(), 1);
        let _ = std::fs::remove_dir_all(&r);
    }

    /// Incident interleavings, with two independent SQLite replicas. Drive the
    /// actual bystander lane, push whole rows in both orders, pull, and settle
    /// a real run-id lease. No scripts, models, network, or live task data.
    #[test]
    fn a_foreign_warning_never_defeats_an_owners_check_across_sync() {
        use crate::sync::{apply, snapshot};
        for warning_before_claim in [false, true] {
            for warning_push_first in [false, true] {
                for result_before_sync in [false, true] {
                    let mut owner = test_conn();
                    let mut hub = test_conn();
                    let observer = test_conn();
                    let r = root("replica-race");
                    let t = armed(&owner, "agent:Review the synthetic queue", Some(360), Some("monitor"));
                    assign(&owner, &t.id, &crate::host::host_id());
                    db::tags::set_for_task(&owner, &t.id, &["sticky".into()]).unwrap();
                    backdate(&owner, &t.id);
                    owner.execute("UPDATE tasks SET updated_at='2000-01-01 00:00:00' WHERE id=?1", [&t.id]).unwrap();
                    owner.execute("UPDATE tripwire_runtime SET updated_at='2000-01-01 00:00:00' WHERE task_id=?1", [&t.id]).unwrap();
                    let baseline = snapshot::take(&owner).unwrap();
                    for table in crate::sync::tables::synced_tables() {
                        apply::upsert(&hub, table, &baseline.tables[table]).unwrap();
                        apply::upsert(&observer, table, &baseline.tables[table]).unwrap();
                    }
                    let warn = || {
                        assert!(claim_due_on_host(&observer, &r.join("tripwires"), 10, "foreign-host").unwrap().is_empty());
                        assert_eq!(db::comments::count_for_task(&observer, &t.id).unwrap(), 1);
                        let rt = db::tripwires::for_task(&observer, &t.id).unwrap().unwrap();
                        assert!(rt.lease_id.is_none() && rt.last_outcome.is_none());
                        assert_eq!(rt.failures, 0);
                    };
                    if warning_before_claim { warn(); }
                    let run = db::runs::start_check(&mut owner, &t.id, t.tripwire.as_deref().unwrap(), 4, BackgroundExecutor::Claude, 10).unwrap().unwrap();
                    if !warning_before_claim { warn(); }
                    // The low-level boundary also rejects a foreign "check";
                    // local CAS alone must never be mistaken for authorization.
                    assert!(!db::tripwires::claim(&observer, &t.id, "foreign-attempt", "foreign-host", t.tripwire.as_deref().unwrap(), 5).unwrap());
                    let answer = RunOutcome { status: "succeeded".into(), result_text: Some("VERDICT: TRIPPED\nreal synthetic finding".into()), input_tokens: Some(123), ..Default::default() };
                    if result_before_sync { finish_check(&owner, &t, &run.id, &answer); }
                    let owner_image = snapshot::take(&owner).unwrap();
                    let warning_image = snapshot::take(&observer).unwrap();
                    let ordered = if warning_push_first { [&warning_image, &owner_image] } else { [&owner_image, &warning_image] };
                    for image in ordered {
                        for table in crate::sync::tables::synced_tables() {
                            apply::upsert_pushed(&mut hub, table, &image.tables[table]).unwrap();
                        }
                    }
                    let canonical = snapshot::take(&hub).unwrap();
                    for table in crate::sync::tables::synced_tables() {
                        apply::upsert(&owner, table, &canonical.tables[table]).unwrap();
                    }
                    if !result_before_sync {
                        assert_eq!(db::tripwires::for_task(&owner, &t.id).unwrap().unwrap().lease_id.as_deref(), Some(run.id.as_str()));
                        finish_check(&owner, &t, &run.id, &answer);
                    }
                    let after = get(&owner, &t.id).unwrap().unwrap();
                    assert_eq!(after.tripwire_state.as_deref(), Some("tripped"));
                    assert!(!after.tripwire_health_warning, "a stale warning expires on the real result");
                    let rt = db::tripwires::for_task(&owner, &t.id).unwrap().unwrap();
                    assert_eq!(rt.failures, 0);
                    assert_eq!(rt.last_outcome.as_deref(), Some("tripped"));
                    assert_eq!(db::runs::get(&owner, &run.id).unwrap().unwrap().status, "succeeded");
                    assert_eq!(db::comments::count_for_task(&owner, &t.id).unwrap(), 2);
                    // Converge, then replay the stale warning replica again.
                    let final_image = snapshot::take(&owner).unwrap();
                    for table in crate::sync::tables::synced_tables() {
                        apply::upsert_pushed(&mut hub, table, &final_image.tables[table]).unwrap();
                        apply::upsert_pushed(&mut hub, table, &warning_image.tables[table]).unwrap();
                        apply::upsert(&observer, table, &snapshot::take(&hub).unwrap().tables[table]).unwrap();
                    }
                    assert_eq!(db::tripwires::for_task(&observer, &t.id).unwrap().unwrap().last_outcome.as_deref(), Some("tripped"));
                    assert!(db::tripwires::list_due(&observer, 10).unwrap().is_empty(), "sticky trip stays open and unchecked");
                    let _ = std::fs::remove_dir_all(&r);
                }
            }
        }
    }

    #[test]
    fn abandoned_check_run_releases_its_lease_as_an_error() {
        // 2026-11-19: a runner restart killed a T680 check mid-run; the sweep
        // marked the run abandoned but the lease stood until expiry, so the
        // task could not be checked again for 25 minutes.
        let mut conn = test_conn();
        let t = armed(&conn, "agent:Review synthetic evidence", Some(60), None);
        let run = db::runs::start_check(&mut conn, &t.id, t.tripwire.as_deref().unwrap(), 4, BackgroundExecutor::Claude, 10).unwrap().unwrap();
        assert_eq!(db::tripwires::for_task(&conn, &t.id).unwrap().unwrap().lease_id.as_deref(), Some(run.id.as_str()));
        conn.execute(
            "UPDATE task_runs SET started_at = datetime('now','-3 hours'), heartbeat_at = datetime('now','-3 hours') WHERE id = ?1",
            rusqlite::params![run.id],
        ).unwrap();

        assert_eq!(db::runs::sweep_abandoned(&conn).unwrap(), 1);
        assert_eq!(db::runs::get(&conn, &run.id).unwrap().unwrap().status, "abandoned");
        let rt = db::tripwires::for_task(&conn, &t.id).unwrap().unwrap();
        assert!(rt.lease_id.is_none(), "lease released: {rt:?}");
        assert_eq!(rt.last_outcome.as_deref(), Some("error"));
        assert_eq!(rt.failures, 1, "counts as a failed check, so a check that always dies backs off");
        assert!(get(&conn, &t.id).unwrap().unwrap().tripwire_armed(), "one failure doesn't surface it");

        // Idempotent: a second sweep finds nothing left to settle.
        assert_eq!(db::tripwires::settle_abandoned_check_leases(&conn).unwrap(), 0);
        assert_eq!(db::tripwires::for_task(&conn, &t.id).unwrap().unwrap().failures, 1);
    }

    #[test]
    fn check_disposition_is_durable_and_settles_atomically() {
        let mut conn = test_conn();
        let t = armed(&conn, "agent:Review synthetic evidence", Some(60), None);
        let answer = RunOutcome { status: "succeeded".into(), result_text: Some("VERDICT: TRIPPED\nkeep the report".into()), input_tokens: Some(321), ..Default::default() };
        let run = db::runs::start_check(&mut conn, &t.id, t.tripwire.as_deref().unwrap(), 4, BackgroundExecutor::Claude, 10).unwrap().unwrap();
        db::tripwires::reset_runtime(&conn, &t.id).unwrap();
        finish_check(&conn, &t, &run.id, &answer);
        let settled = db::runs::get(&conn, &run.id).unwrap().unwrap();
        assert_eq!(settled.status, "discarded");
        assert_eq!(settled.input_tokens, Some(321));
        assert!(settled.result_text.unwrap().contains("keep the report"));
        assert!(get(&conn, &t.id).unwrap().unwrap().tripwire_armed());
        assert_eq!(db::comments::count_for_task(&conn, &t.id).unwrap(), 0);

        let run = db::runs::start_check(&mut conn, &t.id, t.tripwire.as_deref().unwrap(), 4, BackgroundExecutor::Claude, 10).unwrap().unwrap();
        // Failure writing the run receipt must roll back the trip and comment.
        conn.execute_batch("CREATE TEMP TRIGGER fail_receipt BEFORE UPDATE OF finished_at ON task_runs BEGIN SELECT RAISE(ABORT, 'receipt failed'); END;").unwrap();
        assert!(db::tripwires::record_check(&conn, &t.id, &run.id, &Outcome::Tripped("finding".into()), &answer).is_err());
        assert!(get(&conn, &t.id).unwrap().unwrap().tripwire_armed());
        assert_eq!(db::comments::count_for_task(&conn, &t.id).unwrap(), 0);
        assert_eq!(db::runs::get(&conn, &run.id).unwrap().unwrap().status, "running");
        assert_eq!(db::tripwires::for_task(&conn, &t.id).unwrap().unwrap().lease_id.as_deref(), Some(run.id.as_str()));
        conn.execute_batch("DROP TRIGGER fail_receipt").unwrap();
        finish_check(&conn, &t, &run.id, &answer);
        let settled = db::runs::get(&conn, &run.id).unwrap().unwrap();
        assert_eq!(settled.status, "succeeded");
        assert!(settled.result_text.unwrap().starts_with("Tripwire result: accepted."));
        finish_check(&conn, &t, &run.id, &answer);
        assert_eq!(db::runs::get(&conn, &run.id).unwrap().unwrap().status, "succeeded", "retry is idempotent");
        assert_eq!(db::comments::count_for_task(&conn, &t.id).unwrap(), 1);
    }

    #[test]
    fn more_than_two_hundred_orphans_cannot_starve_runnable_checks() {
        let conn = test_conn();
        let r = root("orphan-starvation");
        for _ in 0..201 {
            let t = armed(&conn, "script:held-elsewhere", Some(5), None);
            backdate(&conn, &t.id);
        }
        script(&r, "local", "exit 1");
        let local = armed(&conn, "script:local", Some(5), None);
        let agent = armed(&conn, "agent:Check synthetic evidence", Some(60), None);
        let claimed = claim_due(&conn, &r.join("tripwires"), 10).unwrap();
        assert_eq!(claimed.len(), 1);
        assert_eq!(claimed[0].task.id, local.id);
        let cap = crate::routing::HostCapability::local_default(crate::host::host_id(), "owner".into());
        assert_eq!(next_due_agent(&conn, &cap).unwrap().unwrap().0.id, agent.id);
        let _ = std::fs::remove_dir_all(&r);
    }

    #[test]
    fn cancellation_reassignment_and_spec_edits_discard_late_check_results() {
        for change in ["cancel", "reassign", "spec"] {
            let mut conn = test_conn();
            let t = armed(&conn, "agent:Check synthetic evidence", Some(60), None);
            let run = db::runs::start_check(&mut conn, &t.id, t.tripwire.as_deref().unwrap(), 4, BackgroundExecutor::Claude, 10).unwrap().unwrap();
            match change {
                "cancel" => { conn.execute("UPDATE task_runs SET cancel_requested_at=datetime('now') WHERE id=?1", [&run.id]).unwrap(); }
                "reassign" => assign(&conn, &t.id, "new-owner"),
                _ => { db::tasks::update(&conn, &t.id, &TaskPatch { tripwire: Some(Some("agent:Changed condition".into())), ..Default::default() }).unwrap(); }
            }
            finish_check(&conn, &t, &run.id, &RunOutcome { status: "succeeded".into(), result_text: Some("VERDICT: TRIPPED\nlate finding".into()), ..Default::default() });
            assert_eq!(db::runs::get(&conn, &run.id).unwrap().unwrap().status, "discarded", "{change}");
            assert!(get(&conn, &t.id).unwrap().unwrap().tripwire_armed());
            assert_eq!(db::comments::count_for_task(&conn, &t.id).unwrap(), 0);
        }
    }

    /// A check an hour old: due on a 5-minute cadence, far from orphaned.
    fn backdate_none(conn: &Connection, id: &str) {
        conn.execute(
            "UPDATE tripwire_runtime SET checked_at = datetime('now', '-1 hour') WHERE task_id = ?1",
            rusqlite::params![id],
        )
        .unwrap();
    }

    #[test]
    fn a_script_that_outlives_the_timeout_is_killed_and_recorded_as_an_error() {
        let r = root("hang");
        script(&r, "sleeper", "sleep 30; exit 0");
        let started = Instant::now();
        let out = run_script(
            &r.join("tripwires/sleeper"),
            None,
            &r,
            &[],
            Duration::from_secs(1),
        );
        assert!(started.elapsed() < Duration::from_secs(10), "must not wait for the sleep");
        match out {
            Outcome::Error(e) => assert!(e.contains("timed out"), "{e}"),
            other => panic!("expected an error, got {other:?}"),
        }
        let _ = std::fs::remove_dir_all(&r);
    }

    /// The pipe-drain lesson: a script that writes far more than the pipe
    /// buffer must neither hang the runner nor bloat the note.
    #[test]
    fn a_noisy_script_is_drained_and_its_output_truncated() {
        let r = root("noisy");
        script(&r, "noisy", "head -c 1048576 /dev/zero | tr '\\0' 'x'; echo; echo 'tail' >&2; exit 0");
        let started = Instant::now();
        let out = run_script(&r.join("tripwires/noisy"), None, &r, &[], Duration::from_secs(20));
        assert!(started.elapsed() < Duration::from_secs(15), "a full pipe must not stall the child");
        match out {
            Outcome::Tripped(note) => {
                assert!(note.contains("truncated"), "{}", &note[note.len().saturating_sub(80)..]);
                assert!(note.len() < CAPTURE_BYTES + 100, "note is bounded: {}", note.len());
            }
            other => panic!("expected tripped, got {other:?}"),
        }
        let _ = std::fs::remove_dir_all(&r);
    }

    #[test]
    fn the_argument_arrives_as_dollar_one_and_the_task_is_in_the_environment() {
        let conn = test_conn();
        let r = root("env");
        script(&r, "echo-arg", r#"echo "arg=[$1] ref=$CXTASKS_TASK_REF tw=$CXTASKS_TRIPWIRE title=$CXTASKS_TASK_TITLE"; exit 0"#);
        // A hostile-looking argument: quotes, a semicolon, a `$` — all of it
        // must land in $1 verbatim, because nothing here goes through a shell.
        let t = armed(&conn, "script:echo-arg it's; $HOME `x`", None, None);
        crate::db::tasks::update(&conn, &t.id, &TaskPatch { tripwire_check_requested: Some(true), ..Default::default() }).unwrap();
        pass(&conn, &r);
        let rt = crate::db::tripwires::for_task(&conn, &t.id).unwrap().unwrap();
        let note = rt.last_note.unwrap();
        assert!(note.contains("arg=[it's; $HOME `x`]"), "{note}");
        assert!(note.contains(&format!("ref=T{}", t.short_id.unwrap())), "{note}");
        assert!(note.contains("tw=1") && note.contains("title=gate"), "{note}");
        let _ = std::fs::remove_dir_all(&r);
    }

    #[test]
    fn a_run_watch_script_sees_cxtasks_since_once_a_run_has_succeeded() {
        let conn = test_conn();
        let r = root("since");
        script(&r, "acme-replies", r#"echo "since=[$CXTASKS_SINCE]"; exit 1"#);
        let t = create(
            &conn,
            &NewTask {
                title: "watch".into(),
                repo_path: Some("/tmp".into()),
                bg_allowed: Some(true),
                tripwire: Some("script:acme-replies".into()),
                tripwire_on_trip: Some("run".into()),
                ..Default::default()
            },
        )
        .unwrap();
        let check = |conn: &Connection| {
            crate::db::tasks::update(conn, &t.id, &TaskPatch { tripwire_check_requested: Some(true), ..Default::default() }).unwrap();
            pass(conn, &r);
            crate::db::tripwires::for_task(conn, &t.id).unwrap().unwrap().last_note.unwrap()
        };
        assert!(check(&conn).contains("since=[]"), "unset before any successful run");
        let run = crate::db::runs::start(
            &conn, &t.id, "background", None, crate::executor::BackgroundExecutor::Claude,
            crate::intent::BackgroundIntent::Work, Some(20),
        )
        .unwrap();
        crate::db::runs::finish(
            &conn,
            &run.id,
            &crate::db::runs::RunOutcome { status: "ready_for_review".into(), ..Default::default() },
        )
        .unwrap();
        conn.execute("UPDATE task_runs SET started_at = '2026-12-01 19:20:14' WHERE id = ?1", [&run.id]).unwrap();
        let note = check(&conn);
        assert!(note.contains("since=[2026-12-01T19:20:14Z]"), "{note}");
        // A plain gate never gets it, whatever its runs did.
        let gate = armed(&conn, "script:acme-replies", None, None);
        assert!(!env_for(&conn, &gate).iter().any(|(k, _)| *k == "CXTASKS_SINCE"));
        let _ = std::fs::remove_dir_all(&r);
    }

    #[test]
    fn a_spec_this_runner_cannot_evaluate_is_recorded_rather_than_left_armed() {
        let conn = test_conn();
        let r = root("unsupported");
        let t = armed(&conn, "script:fine", None, None);
        // Simulate a row synced from a client that speaks a grammar this
        // build refuses: write the column directly.
        conn.execute(
            "UPDATE tasks SET tripwire = 'oracle:the moon is full' WHERE id = ?1",
            rusqlite::params![t.id],
        )
        .unwrap();
        crate::db::tripwires::request_check(&conn, &t.id).unwrap();
        let transitions = pass(&conn, &r);
        assert!(matches!(&transitions[..], [Transition::Failed { .. }]), "{transitions:?}");
        assert_eq!(get(&conn, &t.id).unwrap().unwrap().tripwire_state.as_deref(), Some("error"));
        let _ = std::fs::remove_dir_all(&r);
    }

    /// The script lane must not touch an agent spec — not claim it, not mark
    /// it — because "not mine" is not an outcome a tripwire has.
    #[test]
    fn the_script_lane_leaves_an_agent_tripwire_for_the_agent_lane() {
        let conn = test_conn();
        let r = root("agent-skip");
        let t = armed(&conn, "agent:the moon is full", Some(60), None);
        assert!(pass(&conn, &r).is_empty());
        let rt = crate::db::tripwires::for_task(&conn, &t.id).unwrap().unwrap();
        assert!(rt.lease_id.is_none(), "not claimed");
        assert!(rt.checked_at.is_none(), "not recorded");
        assert!(get(&conn, &t.id).unwrap().unwrap().tripwire_armed());
        // And it is exactly what the agent lane picks next.
        let cap = crate::routing::HostCapability::local_default("mac".into(), "Mac".into());
        let next = next_due_agent(&conn, &cap).unwrap().unwrap();
        assert_eq!(next.0.id, t.id);
        assert_eq!(next.2, "the moon is full");
        let _ = std::fs::remove_dir_all(&r);
    }

    fn assign(conn: &Connection, id: &str, host: &str) {
        crate::db::tasks::update(
            conn,
            id,
            &crate::db::tasks::TaskPatch {
                run_on: Some(Some(host.into())),
                ..Default::default()
            },
        )
        .unwrap();
    }

    /// Holding the file isn't enough once a task names a machine, which is how
    /// two hosts holding one script stop doubling up.
    #[test]
    fn a_script_assigned_elsewhere_is_left_alone_even_by_a_host_that_holds_it() {
        let conn = test_conn();
        let r = root("assigned-elsewhere");
        script(&r, "held-here", "#!/bin/sh\nexit 1\n");
        let t = armed(&conn, "script:held-here", Some(60), None);
        assign(&conn, &t.id, "some-other-host");
        assert!(pass(&conn, &r).is_empty());
        let rt = crate::db::tripwires::for_task(&conn, &t.id).unwrap().unwrap();
        assert!(rt.checked_at.is_none(), "a host it isn't assigned to records nothing");
        assert_eq!(due_elsewhere(&conn, &r.join("tripwires")).unwrap(), 1);
        let _ = std::fs::remove_dir_all(&r);
    }

    /// The other half: assigned HERE with no file is this host's own error, not
    /// a shrug. Skipping it would hide a task from the one machine told to run it.
    #[test]
    fn a_script_assigned_here_but_missing_is_this_hosts_error() {
        let conn = test_conn();
        let r = root("assigned-here");
        let t = armed(&conn, "script:not-on-this-machine", Some(60), None);
        assign(&conn, &t.id, &crate::host::host_id());
        let _ = pass(&conn, &r);
        let rt = crate::db::tripwires::for_task(&conn, &t.id).unwrap().unwrap();
        assert!(rt.checked_at.is_some(), "evaluated, not skipped");
        assert_eq!(rt.last_outcome.as_deref(), Some("error"));
        let _ = std::fs::remove_dir_all(&r);
    }

    /// Invariant 26 with a machine named: if that machine goes quiet, another
    /// host says so rather than evaluating it or leaving it hidden.
    #[test]
    fn a_quiet_assigned_machine_is_reported_never_replaced() {
        let conn = test_conn();
        let r = root("assigned-quiet");
        script(&r, "held-here", "#!/bin/sh\nexit 0\n");
        let t = armed(&conn, "script:held-here", Some(60), None);
        assign(&conn, &t.id, "some-other-host");
        crate::db::tripwires::ensure_runtime(&conn, &t.id).unwrap();
        conn.execute(
            "UPDATE tripwire_runtime SET checked_at = datetime('now', '-5 days') WHERE task_id = ?1",
            rusqlite::params![t.id],
        )
        .unwrap();
        let _ = pass(&conn, &r);
        let rt = crate::db::tripwires::for_task(&conn, &t.id).unwrap().unwrap();
        assert!(rt.last_note.is_none() && rt.lease_id.is_none());
        assert_eq!(rt.failures, 0);
        let comments = db::comments::for_task(&conn, &t.id).unwrap();
        assert_eq!(comments.len(), 1);
        let note = &comments[0].body;
        assert!(note.contains(crate::tripwire::ORPHAN_NOTE), "{note}");
        assert!(note.contains("assigned to some-other-host"), "{note}");
        assert!(
            get(&conn, &t.id).unwrap().unwrap().tripwire_armed(),
            "the script here would have tripped it; it must not have run"
        );
        let _ = std::fs::remove_dir_all(&r);
    }

    #[test]
    fn the_agent_lane_takes_only_what_is_this_hosts() {
        let conn = test_conn();
        let t = armed(&conn, "agent:the moon is full", Some(60), None);
        let mut other = crate::routing::HostCapability::local_default("mac".into(), "Mac".into());
        other.takes_unassigned = false;
        assert!(next_due_agent(&conn, &other).unwrap().is_none(), "unassigned is the default's");
        assign(&conn, &t.id, "mac");
        assert_eq!(next_due_agent(&conn, &other).unwrap().unwrap().0.id, t.id);
        other.id = "laptop".into();
        assert!(next_due_agent(&conn, &other).unwrap().is_none());
    }

    /// The sub-cap reservation: a check counts in full before it runs.
    #[test]
    fn admission_reserves_the_whole_ceiling_against_the_sub_cap() {
        assert_eq!(admit_check(0, 3_000_000, 5_000_000), CheckAdmission::Admitted);
        assert_eq!(admit_check(2_000_000, 3_000_000, 5_000_000), CheckAdmission::Admitted);
        assert!(matches!(
            admit_check(2_000_001, 3_000_000, 5_000_000),
            CheckAdmission::SubCapReached { .. }
        ));
        // Off means off; the daily cap is the gate's business.
        assert_eq!(admit_check(99_000_000, 3_000_000, 0), CheckAdmission::Admitted);
    }

    /// Bounds compose by `min_nonzero`: a task's "no ceiling" for its work is
    /// never a check's "no ceiling".
    #[test]
    fn check_limits_never_exceed_the_constants_even_when_the_task_is_uncapped() {
        let conn = test_conn();
        let mut t = armed(&conn, "agent:x", Some(60), None);
        t.bg_run_token_cap = Some(0);
        t.bg_timeout_minutes = Some(120);
        let settings = BudgetSettings { max_turns: 150, ..Default::default() };
        let l = check_limits(&t, &settings);
        assert_eq!(l.token_ceiling, CHECK_TOKEN_CEILING);
        assert_eq!(l.timeout, Duration::from_secs(CHECK_TIMEOUT_MINUTES as u64 * 60));
        assert_eq!(l.max_turns, CHECK_MAX_TURNS);
        // A tighter task bound still wins.
        t.bg_run_token_cap = Some(500_000);
        t.bg_timeout_minutes = Some(3);
        let l = check_limits(&t, &settings);
        assert_eq!(l.token_ceiling, 500_000);
        assert_eq!(l.timeout, Duration::from_secs(180));
        // A Codex task's check still runs on Claude, with Claude's default model.
        t.bg_executor = BackgroundExecutor::Codex;
        t.model = Some("gpt-6.2-sol".into());
        assert_eq!(check_model_for(&t, &settings).as_deref(), Some(settings.model.as_str()));
        t.bg_executor = BackgroundExecutor::Claude;
        t.model = Some("haiku".into());
        assert_eq!(check_model_for(&t, &settings).as_deref(), Some("haiku"));
    }

    /// The verdict mapping, including the two cases that must be ERRORS.
    #[test]
    fn a_run_outcome_becomes_a_tripwire_outcome_by_its_last_verdict_line() {
        let ok = |text: &str| RunOutcome {
            status: "succeeded".into(),
            result_text: Some(text.into()),
            ..Default::default()
        };
        assert_eq!(
            verdict_outcome(&ok("looked\nVERDICT: TRIPPED\nEVIDENCE: 51 users")),
            Outcome::Tripped("51 users".into())
        );
        assert_eq!(
            verdict_outcome(&ok("VERDICT: NOT_YET\nEVIDENCE: 4 signups, none linked")),
            Outcome::NotYet("4 signups, none linked".into())
        );
        assert!(matches!(verdict_outcome(&ok("VERDICT: UNSURE\nEVIDENCE: no changelog")), Outcome::Error(e) if e.contains("UNSURE") && e.contains("no changelog")));
        assert!(matches!(verdict_outcome(&ok("I have no idea.")), Outcome::Error(e) if e.contains("no VERDICT")));
        let stopped = RunOutcome {
            status: "budget_stopped".into(),
            stop_detail: Some("was stopped by its per-run token ceiling (3000001 of 3000000 tokens)".into()),
            result_text: Some("VERDICT: TRIPPED".into()),
            ..Default::default()
        };
        assert!(matches!(verdict_outcome(&stopped), Outcome::Error(e) if e.contains("budget_stopped") && e.contains("ceiling")), "a killed run's verdict line does not count");
    }

    /// Tick ordering, as a pure function of the gate: scripts run under every
    /// budget gate and under none of the switches.
    #[test]
    fn the_free_lane_runs_under_a_spent_budget_and_stops_with_the_switches() {
        for g in [
            Gate::TokenCapReached { today: 1, cap: 1 },
            Gate::DailyCapReached { today: 1, cap: 1 },
            Gate::AtConcurrencyLimit { running: 2, max: 2 },
            Gate::HostHeadroomReached { today: 1, ceiling: 1 },
        ] {
            let l = lanes(&g);
            assert!(l.scripts, "scripts must run under {g:?}");
            assert_eq!(l.slots, 0, "{g:?} starts no agent runs");
        }
        for g in [Gate::Paused, Gate::HostPaused, Gate::HostDisabled] {
            assert!(g.is_switched_off());
            let l = lanes(&g);
            assert!(!l.scripts, "nothing runs under {g:?}");
            assert_eq!(l.slots, 0);
        }
        let l = lanes(&Gate::Open { slots: 3 });
        assert!(l.scripts);
        assert_eq!(l.slots, 3);
    }
}
