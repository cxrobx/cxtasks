//! Automatic reconcile, because a manual-only sync that has stopped looks exactly like a working
//! one.
//! [`now`]: the caller asked, so no peer is an error. [`pass`]: the timer, so no peer is
//! `Ok(None)`.
//! Both record the attempt, success or not, so "not tried" and "tried and refused" are
//! distinguishable.

use rusqlite::Connection;

use crate::db::meta;
use crate::error::AppError;
use crate::sync::http::HttpPeer;
use crate::sync::reconcile::{self, ReconcileReport};
use crate::sync::state;

/// A pull is a **full snapshot** (a delta can't see hard deletes), hence five minutes. Deliberately
/// not a setting.
pub const INTERVAL_SECONDS: u64 = 300;

/// Delay the first pass, since startup is already busy with migrations, FTS verification and
/// attachment pruning.
pub const STARTUP_DELAY_SECONDS: u64 = 10;

/// When the runner steps in: one interval and a minute, so the open app's timer goes first and
/// there is one reconciler. It covers the app being closed.
pub const BACKSTOP_AFTER_SECONDS: i64 = INTERVAL_SECONDS as i64 + 60;

/// Is nothing else keeping this host in step?
pub fn backstop_due(last_attempt: Option<&str>, now: chrono::DateTime<chrono::Utc>) -> bool {
    match last_attempt.and_then(crate::tripwire::parse_stamp) {
        Some(at) => (now - at).num_seconds() >= BACKSTOP_AFTER_SECONDS,
        None => true,
    }
}

/// [`pass`], but only when nothing else has tried recently. The runner's entry
/// point, on a thread of its own: a reconcile can take minutes and a tick must
/// not wait for one.
pub fn backstop_pass(conn: &mut Connection) -> Result<Option<ReconcileReport>, AppError> {
    let (last, _) = last_attempt(conn);
    if !backstop_due(last.as_deref(), chrono::Utc::now()) {
        return Ok(None);
    }
    pass(conn)
}

// The quick pass: the runner's sync thread ticks every [`QUICK_TICK_SECONDS`] and reconciles early
// for a newly filed task, a run on this host starting or finishing, an in-flight run a minute
// since the last attempt, or unknown queued work on the hub.

/// How often the runner's sync thread looks.
pub const QUICK_TICK_SECONDS: u64 = 3;
/// Never two attempts closer than this, whatever the reason.
pub const QUICK_GAP_SECONDS: i64 = 3;
/// While a run is in flight here, push its trace this often.
pub const IN_FLIGHT_EVERY_SECONDS: i64 = 60;
/// A hub/replica mismatch that one reconcile didn't settle is not re-chased
/// before the ordinary cadence: a disagreement that persists is a sync
/// question, and a loop reconciling every 20 s would only hide it.
const SAME_MISMATCH_SECONDS: u64 = INTERVAL_SECONDS;
/// How soon to try again when a pass ran after a task was filed and still
/// didn't land it: the hub is unreachable, or a push was held back.
const UNSENT_TASK_RETRY_SECONDS: i64 = 60;

/// Why a quick pass reconciled.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum QuickReason {
    /// Nothing else has tried for over a cadence (the old backstop).
    Backstop,
    /// A run here started or finished since the last attempt.
    RunChanged,
    /// A run here is in flight; its trace goes up once a minute.
    RunInFlight,
    /// A task was filed here that the hub hasn't been given.
    TaskFiled,
    /// The hub has queued work this replica hasn't pulled.
    NewWork,
}

/// The decisions that need only this database, in priority order. The hub
/// probe is the caller's, because it is the one that costs a round trip.
pub fn local_reason(
    conn: &Connection,
    last_attempt: Option<&str>,
    now: chrono::DateTime<chrono::Utc>,
) -> Option<QuickReason> {
    if backstop_due(last_attempt, now) {
        return Some(QuickReason::Backstop);
    }
    let last = last_attempt?;
    let age = seconds_since(last, now);
    if age < QUICK_GAP_SECONDS {
        return None;
    }
    let host = crate::host::host_id();
    if run_changed_since(conn, &host, last) {
        return Some(QuickReason::RunChanged);
    }
    if task_filed_since(conn, last, now) {
        return Some(QuickReason::TaskFiled);
    }
    if age >= UNSENT_TASK_RETRY_SECONDS {
        let last_pull = meta::get(conn, state::KEY_LAST_PULL_AT).ok().flatten();
        if last_pull.is_some_and(|at| task_filed_since(conn, &at, now)) {
            return Some(QuickReason::TaskFiled);
        }
    }
    if age >= IN_FLIGHT_EVERY_SECONDS && running_here(conn, &host) {
        return Some(QuickReason::RunInFlight);
    }
    None
}

/// `>=` because `created_at` has whole seconds. Rows dated after `now` are a fast peer clock;
/// counting them would reconcile every tick.
fn task_filed_since(conn: &Connection, since: &str, now: chrono::DateTime<chrono::Utc>) -> bool {
    conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM tasks WHERE datetime(created_at) >= datetime(?1) \
           AND datetime(created_at) <= datetime(?2))",
        rusqlite::params![since, crate::recurrence::to_iso(now)],
        |r| r.get::<_, bool>(0),
    )
    .unwrap_or(false)
}

fn seconds_since(stamp: &str, now: chrono::DateTime<chrono::Utc>) -> i64 {
    crate::tripwire::parse_stamp(stamp)
        .map(|at| (now - at).num_seconds())
        .unwrap_or(i64::MAX)
}

/// Both operands through `datetime()` — run stamps are SQLite's, the attempt
/// stamp is ISO with a `Z` (invariant 1).
fn run_changed_since(conn: &Connection, host: &str, since: &str) -> bool {
    conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM task_runs WHERE host = ?1 AND \
           (datetime(started_at) > datetime(?2) OR datetime(finished_at) > datetime(?2)))",
        rusqlite::params![host, since],
        |r| r.get::<_, bool>(0),
    )
    .unwrap_or(false)
}

fn running_here(conn: &Connection, host: &str) -> bool {
    conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM task_runs WHERE host = ?1 AND status = 'running')",
        [host],
        |r| r.get::<_, bool>(0),
    )
    .unwrap_or(false)
}

/// Queued on the hub, not queued here.
pub fn unseen_queued(conn: &Connection, hub_queued: &[String]) -> std::collections::BTreeSet<String> {
    let mut local = std::collections::BTreeSet::new();
    if let Ok(mut stmt) = conn.prepare("SELECT id FROM tasks WHERE status = 'queued'") {
        if let Ok(rows) = stmt.query_map([], |r| r.get::<_, String>(0)) {
            local.extend(rows.flatten());
        }
    }
    hub_queued.iter().filter(|id| !local.contains(*id)).cloned().collect()
}

static LAST_MISMATCH: std::sync::Mutex<Option<(std::collections::BTreeSet<String>, std::time::Instant)>> =
    std::sync::Mutex::new(None);

pub fn unseen_session_requests(conn: &Connection, pending: &[String]) -> std::collections::BTreeSet<String> {
    pending.iter().filter(|id| {
        !conn.query_row("SELECT EXISTS(SELECT 1 FROM task_runs WHERE id = ?1)",
            [id], |r| r.get::<_, bool>(0)).unwrap_or(false)
    }).map(|id| format!("session:{id}")).collect()
}

/// The runner's sync tick: reconcile now when a reason above holds, else do
/// nothing. `Ok(None)` for unpaired / paused / canonical, as [`pass`].
pub fn quick_pass(conn: &mut Connection) -> Result<Option<(QuickReason, ReconcileReport)>, AppError> {
    if !state::enabled(conn) || state::is_canonical(conn) {
        return Ok(None);
    }
    let Some(url) = state::peer_url(conn) else { return Ok(None) };
    let (last, _) = last_attempt(conn);
    let t = chrono::Utc::now();

    let mut reason = local_reason(conn, last.as_deref(), t);
    if reason.is_none() && last.as_deref().map_or(true, |l| seconds_since(l, t) >= QUICK_GAP_SECONDS) {
        // A failed probe is a blip, not an attempt: it records nothing and
        // the ordinary cadence still runs.
        let hub = state::peer_token().and_then(|token| HttpPeer::new(&url, &token).queued_task_ids());
        match hub {
            Ok(ids) => {
                let mut unseen = unseen_queued(conn, &ids);
                // Older hubs may not have the read yet. Keep background
                // pickup working while the hub and runner roll out separately.
                if let Ok(token) = state::peer_token() {
                    let peer = HttpPeer::new(&url, &token);
                    match peer.pending_session_request_ids(&crate::host::host_id()) {
                        Ok(ids) => unseen.extend(unseen_session_requests(conn, &ids)),
                        Err(e) => log::debug!("sync: session probe failed: {e}"),
                    }
                }
                if !unseen.is_empty() {
                    let mut last = LAST_MISMATCH.lock().unwrap_or_else(|p| p.into_inner());
                    let repeat = matches!(&*last, Some((set, at))
                        if *set == unseen && at.elapsed().as_secs() < SAME_MISMATCH_SECONDS);
                    if !repeat {
                        *last = Some((unseen, std::time::Instant::now()));
                        reason = Some(QuickReason::NewWork);
                    }
                }
            }
            Err(e) => log::debug!("sync: queue probe failed: {e}"),
        }
    }
    match reason {
        Some(why) => now(conn).map(|report| Some((why, report))),
        None => Ok(None),
    }
}

/// Last reconcile **attempt**, unlike [`state::KEY_LAST_PULL_AT`]; the gap shows whether we are
/// failing or not trying at all.
pub const KEY_LAST_ATTEMPT_AT: &str = "sync_last_attempt_at";

/// Why the last attempt failed. **Absent means the last one succeeded**, so the
/// happy path stores nothing and there is no stale error to explain away.
pub const KEY_LAST_ERROR: &str = "sync_last_error";

/// Reconcile with the peer this host is paired to.
///
/// For a caller who asked for it: the button, `--sync-now`. Refuses with a
/// sentence when there is no peer.
pub fn now(conn: &mut Connection) -> Result<ReconcileReport, AppError> {
    let url = state::peer_url(conn)
        .ok_or_else(|| AppError::Validation("this Mac is not paired with a node".into()))?;
    let token = state::peer_token()?;
    let peer = HttpPeer::new(&url, &token);
    let result = reconcile::reconcile(conn, &peer);
    record_attempt(conn, &result);
    result
}

/// One automatic pass. `Ok(None)` (sync off, unpaired, or canonical node) isn't a fault; `Err`
/// means a pass tried and failed.
pub fn pass(conn: &mut Connection) -> Result<Option<ReconcileReport>, AppError> {
    if !state::enabled(conn) || state::is_canonical(conn) || state::peer_url(conn).is_none() {
        return Ok(None);
    }
    now(conn).map(Some)
}

/// Record the attempt and failure reason. Infallible, so a good reconcile is never reported failed
/// over bookkeeping.
fn record_attempt(conn: &Connection, result: &Result<ReconcileReport, AppError>) {
    let stamp = crate::recurrence::to_iso(chrono::Utc::now());
    if let Err(e) = meta::set(conn, KEY_LAST_ATTEMPT_AT, &stamp) {
        log::warn!("could not record the sync attempt: {e}");
    }
    let outcome = match result {
        // Held back is not a failure — it is the ordering rule doing its job,
        // and the panel already says "N waiting to send". Recording it as an
        // error would put a red line under a reconcile that behaved correctly.
        Ok(_) => meta::set(conn, KEY_LAST_ERROR, ""),
        Err(e) => meta::set(conn, KEY_LAST_ERROR, &e.to_string()),
    };
    if let Err(e) = outcome {
        log::warn!("could not record the sync outcome: {e}");
    }
}

/// What the last attempt did: when, and why it failed if it did.
pub fn last_attempt(conn: &Connection) -> (Option<String>, Option<String>) {
    let at = meta::get(conn, KEY_LAST_ATTEMPT_AT).ok().flatten().filter(|s| !s.is_empty());
    let err = meta::get(conn, KEY_LAST_ERROR).ok().flatten().filter(|s| !s.is_empty());
    (at, err)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::schema::test_conn;

    /// The pair: the app's timer keeps the runner out, and its absence lets the
    /// runner in. Either half alone also passes against a broken version.
    #[test]
    fn the_runner_steps_in_only_when_nothing_else_has_tried() {
        let now = chrono::Utc::now();
        let ago = |secs: i64| crate::recurrence::to_iso(now - chrono::Duration::seconds(secs));
        assert!(!backstop_due(Some(&ago(INTERVAL_SECONDS as i64)), now), "the app is on time");
        assert!(backstop_due(Some(&ago(BACKSTOP_AFTER_SECONDS)), now), "the app has gone");
        assert!(backstop_due(None, now), "nothing has ever tried");
    }

    /// Each quick reason fires on its own fact, and the gap holds them all.
    #[test]
    fn a_quick_pass_reconciles_for_run_activity_and_only_after_the_gap() {
        use crate::db::{runs, tasks};
        use crate::executor::BackgroundExecutor;
        use crate::intent::BackgroundIntent;
        let conn = test_conn();
        let now = chrono::Utc::now();
        let ago = |secs: i64| crate::recurrence::to_iso(now - chrono::Duration::seconds(secs));

        // Quiet: nothing ran since an attempt 30 s ago.
        assert_eq!(local_reason(&conn, Some(&ago(30)), now), None);

        let task = tasks::create(&conn, &tasks::NewTask { title: "t".into(), ..Default::default() })
            .unwrap()
            .id;
        // Filed long ago, so only the run below can be the reason.
        conn.execute("UPDATE tasks SET created_at = datetime('now', '-1 day')", []).unwrap();
        let run = runs::start(&conn, &task, "background", None, BackgroundExecutor::Claude,
                              BackgroundIntent::Work, None).unwrap();
        // Started after an attempt 30 s ago: push it.
        assert_eq!(local_reason(&conn, Some(&ago(30)), now), Some(QuickReason::RunChanged));
        // ...but not within the gap.
        assert_eq!(local_reason(&conn, Some(&ago(1)), now), None);
        // Started before the attempt, still running: once a minute.
        let after_start = crate::recurrence::to_iso(chrono::Utc::now() + chrono::Duration::seconds(2));
        let later = now + chrono::Duration::seconds(40);
        assert_eq!(local_reason(&conn, Some(&after_start), later), None, "in flight, under a minute");
        let much_later = now + chrono::Duration::seconds(90);
        assert_eq!(local_reason(&conn, Some(&after_start), much_later), Some(QuickReason::RunInFlight));
        let _ = run;
        // And the old backstop still wins when nothing has tried for a cadence.
        assert_eq!(local_reason(&conn, Some(&ago(BACKSTOP_AFTER_SECONDS)), now), Some(QuickReason::Backstop));
    }

    /// T735: filed at 12:40:52, opened on the phone at 12:41, and the hub would
    /// not have had it until 12:43:52.
    #[test]
    fn a_task_filed_here_goes_up_at_once_and_backs_off_when_it_cannot() {
        use crate::db::tasks;
        let conn = test_conn();
        let now = chrono::Utc::now();
        let ago = |secs: i64| crate::recurrence::to_iso(now - chrono::Duration::seconds(secs));
        let task = tasks::create(&conn, &tasks::NewTask { title: "t".into(), ..Default::default() })
            .unwrap()
            .id;
        let filed = |at: String| {
            conn.execute("UPDATE tasks SET created_at = datetime(?1) WHERE id = ?2", [&at, &task]).unwrap();
        };
        let pulled = |at: String| meta::set(&conn, state::KEY_LAST_PULL_AT, &at).unwrap();

        filed(ago(5));
        pulled(ago(120));
        assert_eq!(local_reason(&conn, Some(&ago(120)), now), Some(QuickReason::TaskFiled));
        assert_eq!(local_reason(&conn, Some(&ago(1)), now), None, "never inside the gap");

        // Tried since, and it didn't land: once a minute, not every tick.
        filed(ago(100));
        assert_eq!(local_reason(&conn, Some(&ago(30)), now), None);
        assert_eq!(local_reason(&conn, Some(&ago(70)), now), Some(QuickReason::TaskFiled));

        // It landed: quiet again.
        pulled(ago(70));
        assert_eq!(local_reason(&conn, Some(&ago(70)), now), None);

        // A peer's clock running ahead is not a reason to reconcile forever.
        filed(ago(-600));
        assert_eq!(local_reason(&conn, Some(&ago(30)), now), None);
    }

    #[test]
    fn unseen_queued_is_the_hubs_queue_minus_ours() {
        use crate::db::tasks;
        let conn = test_conn();
        let mine = tasks::create(&conn, &tasks::NewTask { title: "t".into(), ..Default::default() })
            .unwrap()
            .id;
        conn.execute("UPDATE tasks SET status = 'queued' WHERE id = ?1", [&mine]).unwrap();
        let unseen = unseen_queued(&conn, &[mine.clone(), "from-the-phone".into()]);
        assert_eq!(unseen.into_iter().collect::<Vec<_>>(), vec!["from-the-phone".to_string()]);
    }

    #[test]
    fn interactive_requests_trigger_pickup_without_a_queued_task() {
        use crate::db::{runs, tasks};
        let conn = test_conn();
        let t = tasks::create(&conn, &tasks::NewTask { title: "session".into(), ..Default::default() }).unwrap();
        let r = runs::request_session(&conn, &t.id, "mini", crate::intent::BackgroundIntent::Work, Some("t3")).unwrap();
        let pending = vec![r.id.clone(), "new-phone-request".into()];
        assert!(unseen_queued(&conn, &[]).is_empty());
        assert_eq!(unseen_session_requests(&conn, &pending),
            std::collections::BTreeSet::from(["session:new-phone-request".into()]));
        // An already-dispatched local run must not be launched again just
        // because the hub still holds its earlier requested copy.
        runs::claim_session(&conn, &r.id, "mini").unwrap();
        assert!(unseen_session_requests(&conn, &[r.id]).is_empty());
    }

    /// The quick pass is as quiet as the timer on a host with no peer.
    #[test]
    fn a_quick_pass_never_touches_an_unpaired_host() {
        let mut conn = test_conn();
        assert!(quick_pass(&mut conn).unwrap().is_none());
        assert_eq!(last_attempt(&conn), (None, None));
    }

    /// An unpaired machine stays quiet even when the clock says it's due.
    #[test]
    fn the_backstop_never_touches_an_unpaired_host() {
        let mut conn = test_conn();
        assert!(backstop_pass(&mut conn).unwrap().is_none());
        assert_eq!(last_attempt(&conn), (None, None));
    }

    /// A machine that has never paired must not be told it is broken every
    /// five minutes.
    #[test]
    fn an_unpaired_host_passes_quietly() {
        let mut conn = test_conn();
        assert!(pass(&mut conn).unwrap().is_none());
        assert_eq!(last_attempt(&conn), (None, None), "and nothing is recorded — it never tried");
    }

    /// Paused is a decision, not a fault.
    #[test]
    fn a_paused_host_passes_quietly() {
        let mut conn = test_conn();
        state::set_peer(&conn, "http://nas:18870", "the-nas").unwrap();
        state::set_enabled(&conn, false).unwrap();
        assert!(pass(&mut conn).unwrap().is_none());
    }

    /// The canonical node is reconciled ONTO. A timer there would be the node
    /// trying to sync with itself.
    #[test]
    fn the_canonical_node_passes_quietly() {
        let mut conn = test_conn();
        state::set_peer(&conn, "http://nas:18870", "the-nas").unwrap();
        state::set_enabled(&conn, true).unwrap();
        state::set_canonical(&conn, true).unwrap();
        assert!(pass(&mut conn).unwrap().is_none());
    }

    /// **The stamp is what makes a silent stall visible.** A pass that tries
    /// and fails must leave both the time and the reason behind, because the
    /// bug this module exists for looked identical to everything working.
    #[test]
    fn a_failed_attempt_records_when_and_why() {
        let mut conn = test_conn();
        // An unresolvable peer, so it fails without a server. The token file is read first; the
        // point is that SOME reason is recorded.
        state::set_peer(&conn, "http://127.0.0.1:1/nope", "unreachable").unwrap();
        state::set_enabled(&conn, true).unwrap();

        let err = pass(&mut conn).unwrap_err();

        let (at, why) = last_attempt(&conn);
        assert!(at.is_some(), "the attempt itself must be stamped even though it failed");
        assert_eq!(why.as_deref(), Some(err.to_string().as_str()), "and the reason kept verbatim");
    }

    /// A success clears the previous failure rather than leaving it to be
    /// re-read as current.
    #[test]
    fn a_success_clears_the_last_error() {
        let conn = test_conn();
        meta::set(&conn, KEY_LAST_ERROR, "the NAS was down").unwrap();
        record_attempt(&conn, &Ok(ReconcileReport::default()));
        assert_eq!(last_attempt(&conn).1, None, "a stale error reads as a current one");
    }

    /// Unpairing forgets these too — they describe a relationship that no
    /// longer exists, and a "last error" surviving an unpair is a red line
    /// under a node this host has stopped talking to.
    #[test]
    fn unpairing_forgets_the_last_attempt() {
        let conn = test_conn();
        state::set_peer(&conn, "http://nas:18870", "the-nas").unwrap();
        state::set_enabled(&conn, true).unwrap();
        record_attempt(&conn, &Err(AppError::Validation("boom".into())));
        assert!(last_attempt(&conn).0.is_some());

        state::unpair(&conn).unwrap();

        assert_eq!(last_attempt(&conn), (None, None));
    }
}
