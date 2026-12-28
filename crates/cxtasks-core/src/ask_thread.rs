//! The Ask tab's T3 threads: which T3 turn answers which run, and what that
//! turn is doing now.
//!
//! A request sent from Ask as "T3 thread" is an ordinary foreground session
//! (`crate::session`, invariant 20): one `task_runs` row that is terminal at
//! `dispatched` and knows its thread, never its progress. The phone wants the
//! progress, so the machine that opened the thread keeps a RECORD per run here
//! and its runner refreshes it every few seconds with `t3 thread show`.
//!
//! **Host-local files, never rows.** A record is only true where the T3 server
//! is, it changes every few seconds, and nothing in it is worth syncing except
//! the answer, which goes on the run's `result_text`. The phone reads it
//! through the `ask_thread` verb, which opens one file: no CLI call ever runs
//! under the server's database lock.
//!
//! **Nothing here starts a thread or repeats a message.** Launching is the
//! session lane's, claimed at most once. This module reads, records the
//! answer, and settles a thread that finished and was left alone.
//!
//! These threads run with T3's own permissions (full access), with no token
//! ceiling, clock or checkpoint. Read only / Shell / Write in Ask still go to
//! the background runner, which enforces them.

use std::path::{Path, PathBuf};

use chrono::{DateTime, Duration, Utc};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::db;
use crate::error::AppError;

/// What the turn is doing, in the words the phone switches on.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TurnState {
    Working,
    /// The thread is stopped on a question or an approval, answered in CX Code.
    NeedsYou,
    Done,
    Failed,
    /// Interrupted or cancelled by a person.
    Stopped,
}

impl TurnState {
    pub fn is_over(self) -> bool {
        matches!(self, Self::Done | Self::Failed | Self::Stopped)
    }
}

/// One run's turn in a T3 thread, as this machine last saw it.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Record {
    pub run_id: String,
    pub task_id: String,
    /// `t3:<env>/<thread>`, exactly as the run row has it.
    pub session_ref: String,
    /// The T3 run this message started. Absent when the message answered a
    /// waiting question; the first look adopts the run that was waiting.
    pub t3_run: Option<String>,
    pub state: TurnState,
    #[serde(default)]
    pub reply: Option<String>,
    #[serde(default)]
    pub error: Option<String>,
    #[serde(default)]
    pub checked_at: Option<DateTime<Utc>>,
    #[serde(default)]
    pub ended_at: Option<DateTime<Utc>>,
    #[serde(default)]
    pub next_look: Option<DateTime<Utc>>,
    /// The last look found the turn waiting on its own background work.
    #[serde(default)]
    pub waiting: bool,
    /// Since when a turn that was `waiting` has looked finished.
    #[serde(default)]
    pub idle_since: Option<DateTime<Utc>>,
    /// The turn ended with its task on hold: it asked for something, usually an
    /// answer, and is not finished with.
    #[serde(default)]
    pub on_hold: bool,
    /// Being watched. False before a reply is confirmed sent, and again once the
    /// turn is settled, broken or taken over.
    pub follow: bool,
}

/// What `ask_thread` returns: the record without the bookkeeping.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Snapshot {
    pub run_id: String,
    pub session_ref: String,
    pub state: TurnState,
    pub reply: Option<String>,
    pub error: Option<String>,
    /// Ended, with the task on hold: the reply is a question, not a result.
    #[serde(default)]
    pub on_hold: bool,
    /// Still going, but this machine hasn't managed to look for a while (T3 or
    /// the runner is down), so `state` may be out of date.
    pub stale: bool,
}

/// How long a finished thread stays in CX Code's active list. Long enough to
/// reply or read it there, short enough that Ask doesn't fill the sidebar.
const SETTLE_AFTER_MINUTES: i64 = 10;
/// Between looks at a thread that has finished and is waiting to be settled.
const IDLE_LOOK_SECONDS: i64 = 60;
/// After T3 fails to answer, so a T3 restart isn't hammered or the lane stalled.
const RETRY_SECONDS: i64 = 15;
/// A live turn is looked at every few seconds, so this long means nobody is.
const STALE_SECONDS: i64 = 60;
/// T3 records the turn that finished background work wakes a moment after that
/// work ends, and looks finished in between. Its own CLI waits this long.
const WAKE_GRACE_SECONDS: i64 = 10;
/// Past any thread's useful life. Its answer is on the run by then.
const KEEP_DAYS: u64 = 14;

pub fn records_dir() -> PathBuf {
    crate::paths::app_data_dir().join("ask-threads")
}

fn path_of(dir: &Path, run_id: &str) -> PathBuf {
    dir.join(format!("{}.json", crate::dispatch::sanitize_id(run_id)))
}

/// Temp file then rename: the server reads these while the runner writes them.
pub fn save(dir: &Path, record: &Record) -> Result<(), AppError> {
    std::fs::create_dir_all(dir)?;
    let path = path_of(dir, &record.run_id);
    let temp = path.with_extension("tmp");
    std::fs::write(&temp, serde_json::to_vec(record).map_err(|e| AppError::General(e.to_string()))?)?;
    std::fs::rename(&temp, &path)?;
    Ok(())
}

pub fn load(dir: &Path, run_id: &str) -> Option<Record> {
    serde_json::from_slice(&std::fs::read(path_of(dir, run_id)).ok()?).ok()
}

pub fn remove(dir: &Path, run_id: &str) {
    let _ = std::fs::remove_file(path_of(dir, run_id));
}

pub fn all(dir: &Path) -> Vec<Record> {
    let Ok(entries) = std::fs::read_dir(dir) else { return Vec::new() };
    entries
        .flatten()
        .filter(|e| e.path().extension().is_some_and(|x| x == "json"))
        .filter_map(|e| serde_json::from_slice(&std::fs::read(e.path()).ok()?).ok())
        .collect()
}

/// The `ask_thread` verb. `None` when this machine didn't open the thread.
pub fn snapshot(dir: &Path, run_id: &str) -> Option<Snapshot> {
    let mut r = load(dir, run_id)?;
    let old = r.checked_at.is_none_or(|at| Utc::now() - at > Duration::seconds(STALE_SECONDS));
    if old && !r.follow && !r.state.is_over() {
        // Written before the send and never confirmed: the runner died between.
        r.state = TurnState::Failed;
        r.error = Some(
            "The Mac stopped while sending this. Check the thread before sending it again.".into(),
        );
    }
    Some(Snapshot {
        run_id: r.run_id,
        session_ref: r.session_ref,
        state: r.state,
        reply: r.reply,
        error: r.error,
        on_hold: r.on_hold,
        stale: old && !r.state.is_over(),
    })
}

/// The run a message from Ask gets, from the phone's own id for the message. One
/// message, one run: sending it again finds this one.
pub fn run_id_for(message_id: &str) -> String {
    format!("{RUN_PREFIX}{message_id}")
}
const RUN_PREFIX: &str = "ask-";

/// What Chris said in the reply `run` was made for: the comment saved under the
/// same id. `None` for a first request, whose text is the task.
pub fn message_of(
    conn: &rusqlite::Connection,
    run: &db::runs::TaskRun,
) -> Result<Option<String>, AppError> {
    let Some(id) = run.id.strip_prefix(RUN_PREFIX) else { return Ok(None) };
    Ok(db::comments::get(conn, id)?.filter(|c| c.task_id == run.task_id).map(|c| c.body))
}

/// A new record for a message being handed to T3.
pub fn opened(
    run_id: &str,
    task_id: &str,
    session_ref: &str,
    t3_run: Option<String>,
) -> Record {
    Record {
        run_id: run_id.into(),
        task_id: task_id.into(),
        session_ref: session_ref.into(),
        t3_run,
        state: TurnState::Working,
        reply: None,
        error: None,
        // So a runner that dies before its first look still goes stale.
        checked_at: Some(Utc::now()),
        ended_at: None,
        next_look: None,
        waiting: false,
        idle_since: None,
        on_hold: false,
        follow: true,
    }
}

/// The thread id inside `t3:<env>/<thread>` or `t3:<thread>`; `None` for a
/// request that has no thread yet.
pub fn thread_of(session_ref: &str) -> Option<&str> {
    let rest = session_ref.strip_prefix("t3:")?;
    if session_ref == db::runs::SESSION_TARGET_T3_ASK {
        return None;
    }
    let thread = rest.rsplit('/').next()?;
    crate::session::is_safe_t3_segment(thread).then_some(thread)
}

/// One look at a thread, read for one of its runs.
#[derive(Debug, Clone, PartialEq)]
pub struct Look {
    pub state: TurnState,
    pub t3_run: Option<String>,
    pub reply: Option<String>,
    pub error: Option<String>,
    /// Somebody sent the thread something after this turn (in CX Code, or a
    /// later reply from Ask), so it isn't this turn's to settle.
    pub moved_on: bool,
    /// So much was said since that this turn's own messages are out of sight, so
    /// whose the latest ones are is unknown: no reply is read from them, and the
    /// thread isn't put away.
    pub out_of_sight: bool,
    /// Live only because of background work the turn started.
    pub waiting: bool,
    pub settled: bool,
}

fn ordinal(run: &str) -> Option<u64> {
    run.rsplit_once(":ordinal:")?.1.parse().ok()
}

/// Read `t3 thread show --json` for the turn `t3_run` started.
///
/// The reply is the last thing the agent said from this turn's start up to the
/// next message a PERSON sent. It is never taken from before the turn: a turn
/// that has said nothing yet has no reply, rather than the previous answer. T3
/// can continue a turn by itself in a new run when background work finishes,
/// and that text still belongs to this answer.
pub fn read(show: &Value, t3_run: Option<&str>) -> Option<Look> {
    let thread = show.get("thread")?;
    let text = |v: &Value, k: &str| v.get(k).and_then(Value::as_str).map(str::to_string);
    let status = thread.get("status")?.as_str()?;
    let active = text(thread, "activeRunId");
    let latest = text(thread, "latestRunId");
    let run = t3_run.map(str::to_string).or_else(|| active.clone()).or_else(|| latest.clone())?;
    let mine = ordinal(&run);
    let is_mine_or_later = |r: &str| r == run || matches!((ordinal(r), mine), (Some(a), Some(b)) if a >= b);

    let messages = show.get("messages").and_then(Value::as_array).map(Vec::as_slice).unwrap_or_default();
    let first = messages.iter().find_map(|m| ordinal(m.get("runId")?.as_str()?));
    let out_of_sight = matches!((first, mine), (Some(first), Some(mine)) if first > mine);

    let mut reply = None;
    let mut moved_on = false;
    for m in if out_of_sight { &[] } else { messages } {
        let Some(id) = m.get("runId").and_then(Value::as_str) else { continue };
        if !is_mine_or_later(id) {
            continue;
        }
        match m.get("role").and_then(Value::as_str) {
            Some("user") if id != run => {
                moved_on = true;
                break;
            }
            Some("assistant") => {
                reply = text(m, "text").filter(|t| !t.trim().is_empty()).or(reply);
            }
            _ => {}
        }
    }

    let pending = thread.get("pendingRequestCount").and_then(Value::as_u64).unwrap_or(0) > 0;
    let live = active.is_some()
        || matches!(status, "queued" | "preparing" | "starting" | "running" | "waiting");
    // The person moved the thread on, so what it is doing now is a later turn's.
    let state = if moved_on {
        TurnState::Done
    } else if pending && active.as_deref().is_none_or(is_mine_or_later) {
        TurnState::NeedsYou
    } else if live {
        TurnState::Working
    } else {
        match status {
            "failed" => TurnState::Failed,
            "interrupted" | "cancelled" | "rolled_back" => TurnState::Stopped,
            _ => TurnState::Done,
        }
    };
    let error = (state == TurnState::Failed)
        .then(|| text(show, "error").unwrap_or_else(|| "The thread failed without saying why.".into()));
    Some(Look {
        state,
        t3_run: Some(run),
        reply,
        error,
        moved_on,
        out_of_sight,
        waiting: status == "waiting" && !pending,
        settled: thread.get("settled").and_then(Value::as_bool).unwrap_or(false),
    })
}

/// The two T3 calls following needs, injected so tests never touch T3.
pub trait Threads {
    fn show(&self, thread: &str) -> Result<Value, String>;
    fn settle(&self, thread: &str) -> Result<(), String>;
}

/// Refresh every record still being followed. Returns how many turns ended.
pub fn follow(
    conn: &rusqlite::Connection,
    dir: &Path,
    t3: &impl Threads,
    now: DateTime<Utc>,
) -> Result<usize, AppError> {
    let mut ended = 0;
    for mut r in all(dir) {
        if !r.follow || r.next_look.is_some_and(|at| at > now) {
            continue;
        }
        let Some(thread) = thread_of(&r.session_ref).map(str::to_string) else {
            r.follow = false;
            save(dir, &r)?;
            continue;
        };
        let look = match t3.show(&thread) {
            Ok(show) => read(&show, r.t3_run.as_deref()),
            Err(e) if is_gone(&e) => {
                if !r.state.is_over() {
                    r.state = TurnState::Stopped;
                    r.error = Some("The thread was deleted in CX Code.".into());
                }
                r.follow = false;
                save(dir, &r)?;
                continue;
            }
            Err(e) => {
                // T3 is restarting or down. The last known state stands, its
                // `checked_at` says how old it is, and the rest can wait too.
                log::warn!("ask: could not read thread for run {}: {e}", r.run_id);
                r.next_look = Some(now + Duration::seconds(RETRY_SECONDS));
                save(dir, &r)?;
                break;
            }
        };
        let Some(look) = look else {
            r.next_look = Some(now + Duration::seconds(RETRY_SECONDS));
            save(dir, &r)?;
            continue;
        };

        // Background work just ended: the turn it wakes may be about to appear.
        if look.state != TurnState::Done || look.moved_on {
            r.idle_since = None;
        } else if r.waiting {
            let since = *r.idle_since.get_or_insert(now);
            if now - since < Duration::seconds(WAKE_GRACE_SECONDS) {
                r.checked_at = Some(now);
                save(dir, &r)?;
                continue;
            }
        }
        r.waiting = look.waiting;

        let was_over = r.state.is_over();
        let previous = r.reply.take();
        r.state = look.state;
        r.t3_run = look.t3_run;
        r.reply = look.reply.or_else(|| previous.clone());
        r.error = look.error;
        r.checked_at = Some(now);
        r.next_look = None;
        r.on_hold = r.state == TurnState::Done
            && db::tasks::get(conn, &r.task_id)?.is_some_and(|t| t.blocked_reason.is_some());
        if r.state.is_over() {
            if !was_over {
                r.ended_at = Some(now);
                ended += 1;
            }
            if let Some(text) = r.reply.as_deref().or(r.error.as_deref()) {
                db::runs::record_session_reply(conn, &r.run_id, text, previous.as_deref())?;
            }
            let idle_since = r.ended_at.unwrap_or(now);
            if look.moved_on || look.out_of_sight || look.settled || r.state != TurnState::Done {
                // Someone else's now, already put away, or broken: a failed
                // thread stays in the list, where it will be seen.
                r.follow = false;
            } else if now - idle_since < Duration::minutes(SETTLE_AFTER_MINUTES) {
                r.next_look = Some(now + Duration::seconds(IDLE_LOOK_SECONDS));
            } else if r.on_hold {
                // Still owed an answer, so it stays where it will be seen.
                r.next_look = Some(now + Duration::minutes(SETTLE_AFTER_MINUTES));
            } else {
                if let Err(e) = t3.settle(&thread) {
                    log::warn!("ask: could not settle the thread for run {}: {e}", r.run_id);
                }
                r.follow = false;
            }
        } else {
            r.ended_at = None;
        }
        save(dir, &r)?;
    }
    prune(dir);
    Ok(ended)
}

/// T3's two wordings for a thread that no longer exists.
fn is_gone(error: &str) -> bool {
    let e = error.to_lowercase();
    e.contains("is no longer available") || e.contains("thread was not found")
}

fn prune(dir: &Path) {
    let Ok(entries) = std::fs::read_dir(dir) else { return };
    let limit = std::time::Duration::from_secs(KEEP_DAYS * 24 * 3600);
    for entry in entries.flatten() {
        let old = entry
            .metadata()
            .and_then(|m| m.modified())
            .ok()
            .and_then(|t| t.elapsed().ok())
            .is_some_and(|age| age > limit);
        if old {
            let _ = std::fs::remove_file(entry.path());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::runs;
    use crate::db::tasks::{create, NewTask};
    use serde_json::json;
    use std::cell::RefCell;

    const REF: &str = "t3:env-1/thread-1";

    fn run_id(n: u64) -> String {
        format!("run:thread:thread-1:ordinal:{n}")
    }

    fn msg(role: &str, run: u64, text: &str) -> Value {
        json!({ "role": role, "runId": run_id(run), "text": text })
    }

    fn show(status: &str, active: Option<u64>, latest: u64, messages: Vec<Value>) -> Value {
        json!({
            "thread": {
                "status": status, "activeRunId": active.map(run_id), "latestRunId": run_id(latest),
                "pendingRequestCount": 0, "settled": false,
            },
            "messages": messages, "error": null,
        })
    }

    #[test]
    fn a_turn_that_has_said_nothing_has_no_reply_not_the_last_one() {
        let s = show("running", Some(2), 2, vec![
            msg("user", 1, "first"), msg("assistant", 1, "old answer"), msg("user", 2, "second"),
        ]);
        let look = read(&s, Some(&run_id(2))).unwrap();
        assert_eq!((look.state, look.reply), (TurnState::Working, None));
    }

    #[test]
    fn a_message_queued_behind_a_running_turn_is_still_working() {
        let s = show("running", Some(1), 2, vec![msg("user", 1, "first"), msg("assistant", 1, "half")]);
        let look = read(&s, Some(&run_id(2))).unwrap();
        assert_eq!((look.state, look.reply), (TurnState::Working, None));
    }

    #[test]
    fn a_turn_that_continues_itself_keeps_its_answer_current() {
        let s = show("completed", None, 2, vec![
            msg("user", 1, "build it"), msg("assistant", 1, "Started."),
            msg("system", 2, "background work finished"), msg("assistant", 2, "Built."),
        ]);
        let look = read(&s, Some(&run_id(1))).unwrap();
        assert_eq!((look.state, look.reply.as_deref(), look.moved_on),
                   (TurnState::Done, Some("Built."), false));
    }

    #[test]
    fn a_later_message_from_a_person_ends_this_turn_and_is_not_its_answer() {
        let s = show("running", Some(2), 2, vec![
            msg("user", 1, "a"), msg("assistant", 1, "answer a"),
            msg("user", 2, "b"), msg("assistant", 2, "answer b"),
        ]);
        let look = read(&s, Some(&run_id(1))).unwrap();
        assert_eq!((look.state, look.reply.as_deref(), look.moved_on),
                   (TurnState::Done, Some("answer a"), true));
    }

    #[test]
    fn a_question_needs_you_and_waiting_on_background_work_does_not() {
        let mut s = show("waiting", Some(1), 1, vec![msg("user", 1, "a")]);
        assert_eq!(read(&s, Some(&run_id(1))).unwrap().state, TurnState::Working);
        s["thread"]["pendingRequestCount"] = json!(1);
        assert_eq!(read(&s, Some(&run_id(1))).unwrap().state, TurnState::NeedsYou);
        // An answer to a question starts no run of its own: adopt the waiting one.
        assert_eq!(read(&s, None).unwrap().t3_run, Some(run_id(1)));
    }

    #[test]
    fn a_failed_or_interrupted_thread_says_so() {
        let mut s = show("failed", None, 1, vec![msg("user", 1, "a")]);
        s["error"] = json!("Out of credit");
        let look = read(&s, Some(&run_id(1))).unwrap();
        assert_eq!((look.state, look.error.as_deref()), (TurnState::Failed, Some("Out of credit")));
        let s = show("interrupted", None, 1, vec![]);
        assert_eq!(read(&s, Some(&run_id(1))).unwrap().state, TurnState::Stopped);
        assert!(read(&json!({}), None).is_none(), "an unreadable reply is not an outcome");
    }

    #[test]
    fn a_ref_names_its_thread_and_a_request_names_none() {
        assert_eq!(thread_of(REF), Some("thread-1"));
        assert_eq!(thread_of("t3:mcp:abc-1"), Some("mcp:abc-1"));
        assert_eq!(thread_of(runs::SESSION_TARGET_T3_ASK), None);
        assert_eq!(thread_of("t3"), None);
        assert_eq!(thread_of("t3:env/--json"), None, "never a flag");
    }

    struct Fake {
        show: RefCell<Result<Value, String>>,
        shows: RefCell<usize>,
        settled: RefCell<Vec<String>>,
    }

    impl Threads for Fake {
        fn show(&self, _: &str) -> Result<Value, String> {
            *self.shows.borrow_mut() += 1;
            self.show.borrow().clone()
        }
        fn settle(&self, thread: &str) -> Result<(), String> {
            self.settled.borrow_mut().push(thread.into());
            Ok(())
        }
    }

    struct Fixture {
        conn: rusqlite::Connection,
        dir: PathBuf,
        run: String,
        task: String,
        t3: Fake,
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }

    fn dispatched(conn: &rusqlite::Connection, task: &str, session_ref: &str) -> String {
        let run = runs::request_session(
            conn, task, "mini", crate::intent::BackgroundIntent::Work, Some(session_ref),
        )
        .unwrap();
        assert!(runs::claim_session(conn, &run.id, "mini").unwrap());
        run.id
    }

    fn fixture() -> Fixture {
        let conn = rusqlite::Connection::open_in_memory().unwrap();
        db::schema::initialize(&conn).unwrap();
        let task = create(&conn, &NewTask { title: "Ask one".into(), ..Default::default() }).unwrap().id;
        let run = dispatched(&conn, &task, REF);
        let dir = std::env::temp_dir().join(format!("cxtasks-ask-{}", uuid::Uuid::new_v4()));
        save(&dir, &opened(&run, &task, REF, Some(run_id(1)))).unwrap();
        let t3 = Fake {
            show: RefCell::new(Ok(show("running", Some(1), 1, vec![msg("user", 1, "a")]))),
            shows: RefCell::new(0),
            settled: RefCell::new(vec![]),
        };
        Fixture { conn, dir, run, task, t3 }
    }

    impl Fixture {
        fn look(&self, now: DateTime<Utc>) -> Record {
            follow(&self.conn, &self.dir, &self.t3, now).unwrap();
            load(&self.dir, &self.run).unwrap()
        }
        fn now_shows(&self, v: Result<Value, String>) {
            *self.t3.show.borrow_mut() = v;
        }
        fn result(&self) -> Option<String> {
            runs::get(&self.conn, &self.run).unwrap().unwrap().result_text
        }
    }

    #[test]
    fn the_answer_lands_on_the_run_and_the_thread_is_put_away_once() {
        let f = fixture();
        let t0 = Utc::now();
        assert_eq!(f.look(t0).state, TurnState::Working);
        assert_eq!(f.result(), None);

        f.now_shows(Ok(show("completed", None, 1, vec![msg("user", 1, "a"), msg("assistant", 1, "Yes.")])));
        let r = f.look(t0 + Duration::seconds(3));
        assert_eq!((r.state, r.reply.as_deref(), r.follow), (TurnState::Done, Some("Yes."), true));
        assert_eq!(f.result().as_deref(), Some("Yes."));
        assert!(f.t3.settled.borrow().is_empty(), "left open for a reply");

        assert!(!f.look(t0 + Duration::minutes(11)).follow);
        f.look(t0 + Duration::minutes(30));
        assert_eq!(*f.t3.settled.borrow(), ["thread-1"]);
        assert_eq!(snapshot(&f.dir, &f.run).unwrap().reply.as_deref(), Some("Yes."), "still readable");
    }

    #[test]
    fn a_thread_someone_carried_on_with_is_never_settled() {
        let f = fixture();
        let t0 = Utc::now();
        f.now_shows(Ok(show("completed", None, 2, vec![
            msg("user", 1, "a"), msg("assistant", 1, "Yes."),
            msg("user", 2, "b"), msg("assistant", 2, "Also yes."),
        ])));
        assert!(!f.look(t0).follow);
        f.look(t0 + Duration::minutes(30));
        assert!(f.t3.settled.borrow().is_empty());
        assert_eq!(f.result().as_deref(), Some("Yes."));
    }

    #[test]
    fn a_waiting_question_is_never_settled() {
        let f = fixture();
        let mut s = show("waiting", Some(1), 1, vec![msg("user", 1, "a")]);
        s["thread"]["pendingRequestCount"] = json!(1);
        f.now_shows(Ok(s));
        let r = f.look(Utc::now() + Duration::hours(5));
        assert_eq!((r.state, r.follow), (TurnState::NeedsYou, true));
        assert!(f.t3.settled.borrow().is_empty());
    }

    #[test]
    fn a_turn_that_ends_on_hold_says_so_and_stays_until_the_hold_is_lifted() {
        let f = fixture();
        let hold = |reason: Option<&str>| {
            let patch = db::tasks::TaskPatch {
                blocked_reason: Some(reason.map(Into::into)), ..Default::default()
            };
            db::tasks::update(&f.conn, &f.task, &patch).unwrap();
        };
        hold(Some("Waiting for an answer: as typed or digits only?"));
        let t0 = Utc::now();
        assert!(!f.look(t0).on_hold, "still working, so nothing is being asked yet");
        f.now_shows(Ok(show("completed", None, 1, vec![msg("user", 1, "a"), msg("assistant", 1, "Which?")])));
        assert!(f.look(t0 + Duration::seconds(3)).on_hold);
        assert!(snapshot(&f.dir, &f.run).unwrap().on_hold);
        assert!(f.look(t0 + Duration::hours(3)).follow);
        assert!(f.t3.settled.borrow().is_empty());

        hold(None);
        let r = f.look(t0 + Duration::hours(4));
        assert_eq!((r.on_hold, r.follow), (false, false));
        assert_eq!(*f.t3.settled.borrow(), ["thread-1"]);
    }

    #[test]
    fn the_agents_own_handoff_is_kept_over_its_last_message() {
        let f = fixture();
        f.conn.execute("UPDATE task_runs SET result_text = 'Full handoff' WHERE id = ?1", [&f.run]).unwrap();
        f.now_shows(Ok(show("completed", None, 1, vec![msg("user", 1, "a"), msg("assistant", 1, "Done.")])));
        assert_eq!(f.look(Utc::now()).reply.as_deref(), Some("Done."));
        assert_eq!(f.result().as_deref(), Some("Full handoff"));
    }

    #[test]
    fn t3_being_down_changes_nothing_and_backs_off() {
        let f = fixture();
        let t0 = Utc::now();
        f.now_shows(Err("connection refused".into()));
        let r = f.look(t0);
        assert_eq!((r.state, r.follow), (TurnState::Working, true));
        f.look(t0 + Duration::seconds(3));
        assert_eq!(*f.t3.shows.borrow(), 1);
        f.look(t0 + Duration::seconds(16));
        assert_eq!(*f.t3.shows.borrow(), 2);
    }

    #[test]
    fn a_deleted_thread_ends_the_turn() {
        let f = fixture();
        f.now_shows(Err("Thread thread-1 is no longer available. Thread ids belong…".into()));
        let r = f.look(Utc::now());
        assert_eq!((r.state, r.follow), (TurnState::Stopped, false));
    }

    /// The runner can die, or never look, between opening and the first look.
    #[test]
    fn a_turn_nobody_ever_looked_at_goes_stale_instead_of_working_forever() {
        let f = fixture();
        assert!(!snapshot(&f.dir, &f.run).unwrap().stale);
        let mut r = load(&f.dir, &f.run).unwrap();
        r.checked_at = Some(Utc::now() - Duration::seconds(STALE_SECONDS + 5));
        save(&f.dir, &r).unwrap();
        let s = snapshot(&f.dir, &f.run).unwrap();
        assert_eq!((s.state, s.stale), (TurnState::Working, true));
    }

    /// Found in review 2026-12-28: the other lane's follower could look between
    /// the record and the send, and show the previous answer as this one's.
    #[test]
    fn a_reply_not_yet_confirmed_is_never_given_the_previous_answer() {
        let f = fixture();
        let mut r = opened(&f.run, &f.task, REF, None);
        r.follow = false;
        save(&f.dir, &r).unwrap();
        f.now_shows(Ok(show("completed", None, 1, vec![msg("user", 1, "a"), msg("assistant", 1, "Old.")])));
        let r = f.look(Utc::now());
        assert_eq!((r.state, r.reply, f.result()), (TurnState::Working, None, None));
        assert_eq!(*f.t3.shows.borrow(), 0);

        // And if the runner died there, it says so rather than working forever.
        let mut r = load(&f.dir, &f.run).unwrap();
        r.checked_at = Some(Utc::now() - Duration::seconds(STALE_SECONDS + 5));
        save(&f.dir, &r).unwrap();
        let s = snapshot(&f.dir, &f.run).unwrap();
        assert_eq!((s.state, s.stale), (TurnState::Failed, false));
        assert!(s.error.unwrap().contains("Check the thread"));
    }

    #[test]
    fn a_turn_out_of_sight_keeps_its_answer_and_leaves_the_thread_alone() {
        let f = fixture();
        let t0 = Utc::now();
        f.now_shows(Ok(show("running", Some(1), 1, vec![msg("user", 1, "a"), msg("assistant", 1, "Mine.")])));
        f.look(t0);
        // Everything in the window is from a later turn, so whose it is can't be told.
        f.now_shows(Ok(show("completed", None, 2, vec![msg("assistant", 2, "Theirs."), msg("assistant", 2, "Also theirs.")])));
        let r = f.look(t0 + Duration::seconds(3));
        assert_eq!((r.state, r.reply.as_deref(), r.follow), (TurnState::Done, Some("Mine."), false));
        f.look(t0 + Duration::minutes(30));
        assert!(f.t3.settled.borrow().is_empty());
    }

    #[test]
    fn a_turn_whose_background_work_just_ended_waits_for_the_turn_it_wakes() {
        let f = fixture();
        let t0 = Utc::now();
        let said = || vec![msg("user", 1, "a"), msg("assistant", 1, "Started.")];
        f.now_shows(Ok(show("waiting", None, 1, said())));
        assert_eq!(f.look(t0).state, TurnState::Working);
        f.now_shows(Ok(show("completed", None, 1, said())));
        assert_eq!(f.look(t0 + Duration::seconds(3)).state, TurnState::Working, "too soon to call");
        let mut woken = said();
        woken.push(msg("assistant", 2, "Built."));
        f.now_shows(Ok(show("running", Some(2), 2, woken.clone())));
        assert_eq!(f.look(t0 + Duration::seconds(6)).state, TurnState::Working);
        f.now_shows(Ok(show("completed", None, 2, woken)));
        let r = f.look(t0 + Duration::seconds(9));
        assert_eq!((r.state, r.reply.as_deref()), (TurnState::Done, Some("Built.")));

        // Nothing woke: it is finished once the grace has passed.
        let g = fixture();
        g.now_shows(Ok(show("waiting", None, 1, said())));
        g.look(t0);
        g.now_shows(Ok(show("completed", None, 1, said())));
        g.look(t0 + Duration::seconds(3));
        assert_eq!(g.look(t0 + Duration::seconds(14)).state, TurnState::Done);
    }

    #[test]
    fn a_run_from_ask_carries_exactly_its_own_message() {
        let f = fixture();
        let c = db::comments::add_once(&f.conn, "m-1", &f.task, db::comments::AUTHOR_ME, "one").unwrap();
        db::comments::add_once(&f.conn, "m-1", &f.task, db::comments::AUTHOR_ME, "one").unwrap();
        db::comments::add(&f.conn, &f.task, db::comments::AUTHOR_ME, "a note, not a reply").unwrap();
        assert_eq!(c.id, "m-1");
        assert_eq!(db::comments::for_task(&f.conn, &f.task).unwrap().len(), 2);
        let ask = |id: &str| runs::request_ask_session(
            &f.conn, &run_id_for(id), &f.task, "mini", crate::intent::BackgroundIntent::Work, REF,
        ).unwrap();
        assert_eq!(message_of(&f.conn, &ask("m-1")).unwrap().as_deref(), Some("one"));
        assert_eq!(ask("m-1").id, ask("m-1").id);
        assert_eq!(message_of(&f.conn, &ask("first-request")).unwrap(), None);
    }
}
