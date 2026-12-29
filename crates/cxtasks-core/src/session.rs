//! Interactive Claude sessions in Herdr: the pieces the Mac app's
//! `dispatch_foreground` and the runner's session lane share, and the request
//! a phone makes for one ("Open on Mac mini").
//!
//! The app opens a session on the Mac it runs on, or on its Herdr host. A phone
//! can't open anything: it talks to a server (usually the NAS hub) that has no
//! Herdr and no checkouts. So [`request`] records a `requested` foreground run
//! addressed to the machine that runs the task, sync carries it there, and that
//! machine's runner opens it with [`open_here`] (`runner::session`).
//! `.claude/rules/execution.md` § Sessions requested from another device.

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Duration;

use crate::db;
use crate::db::tasks::Task;
use crate::dispatch::{
    find_claude_cli, repo_on_host, resolve_repo_or_home, scratch_dir_for, write_launch_script,
    write_scratch, PromptTarget, ENV_HERDR_HOST, HOST_CLAUDE_CLI,
};
use crate::error::AppError;
use crate::routing::HostCapability;

/// The shared desktop router, when it is installed for this user.
pub fn herdr_router() -> Option<PathBuf> {
    let path = dirs::home_dir()?.join(".local/bin/cx-open-in-herdr");
    path.is_file().then_some(path)
}

/// Repo-less Herdr sessions have their own task directory. An explicit repo
/// still wins; the standalone Ghostty fallback retains its existing behavior.
///
/// With a Herdr host the repo is the host's business, so nothing here checks it
/// exists on this Mac. The scratch directory is also where the launch script
/// lives, so the helper's copy of that folder creates this cwd on the host.
pub fn foreground_repo(task: &Task, routed: bool, host: Option<&str>) -> Result<PathBuf, AppError> {
    let on_host = host.and(repo_on_host(task));
    if let Some(repo) = on_host {
        return Ok(repo);
    }
    if (routed || host.is_some())
        && task
            .repo_path
            .as_deref()
            .map_or(true, |p| p.trim().is_empty())
    {
        let scratch = scratch_dir_for(task);
        std::fs::create_dir_all(&scratch)?;
        Ok(scratch)
    } else {
        resolve_repo_or_home(task)
    }
}

/// The Herdr space a task's session opens in: its project, else CXTasks.
pub fn session_space(task: &Task) -> String {
    task.project.clone().unwrap_or_else(|| "CXTasks".into())
}

/// A repo-less task's explicit identity, so its sessions group by project (or
/// the Inbox) rather than by a scratch folder nobody recognises.
pub fn session_scope(task: &Task) -> Option<String> {
    task.repo_path
        .as_deref()
        .filter(|p| !p.trim().is_empty())
        .is_none()
        .then(|| format!("cxtasks:{}", task.project.as_deref().unwrap_or("inbox")))
}

/// The `cx-open-in-herdr` invocation. The environment is touched only for a
/// host, so a local handoff starts the helper exactly as it always has.
pub fn router_command(
    router: &Path,
    repo: &Path,
    launch: &Path,
    space: &str,
    scope: Option<&str>,
    host: Option<&str>,
) -> Command {
    let mut command = Command::new(router);
    command
        .arg("--cwd")
        .arg(repo)
        .arg("--launch")
        .arg(launch)
        .arg("--space")
        .arg(space);
    if let Some(scope) = scope {
        command.arg("--scope").arg(scope);
    }
    if let Some(host) = host {
        command.env(ENV_HERDR_HOST, host);
    }
    command
}

/// The same invocation for a machine nobody is sitting at.
///
/// `--headless` opens the tab through Herdr's socket and shows no terminal:
/// it fails rather than starting Herdr or a Ghostty window, and it ignores an
/// inherited `CX_HERDR_HOST`, so the session can only ever open HERE. That's
/// what the helper's remote half already runs as when a laptop's app sends a
/// session to the mini.
pub fn headless_router_command(
    router: &Path,
    repo: &Path,
    launch: &Path,
    space: &str,
    scope: Option<&str>,
) -> Command {
    let mut command = Command::new(router);
    command.arg("--headless");
    let built = router_command(router, repo, launch, space, scope, None);
    command.args(built.get_args());
    command
}

/// What [`request`] hands back: the row, and the sentence to show.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct SessionRequest {
    /// The `task_runs` row, at status `requested`.
    pub run: db::runs::TaskRun,
    pub host_id: String,
    pub host_label: String,
    /// "Requested on Mac mini. …" — always present.
    pub message: String,
    /// Present when the machine looks asleep, so the request will probably
    /// lapse. The request is recorded anyway.
    pub warning: Option<String>,
}

/// Where an interactive session opens on the machine that runs the task.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SessionTarget {
    /// A fresh Claude tab in the task's Herdr space (`cx-open-in-herdr`).
    Herdr,
    /// A new T3 Code thread in the project for the task's repo ([`route`]
    /// finds one for a task without it), else in T3's "No project".
    T3,
}

impl SessionTarget {
    /// From the verb's optional `target` argument. Absent is Herdr, the
    /// original behaviour, so an older phone keeps getting what it always did.
    pub fn parse(raw: Option<&str>) -> Result<Self, AppError> {
        match raw.map(str::trim).filter(|s| !s.is_empty()) {
            None | Some("herdr") => Ok(Self::Herdr),
            Some("t3") => Ok(Self::T3),
            Some(other) => Err(AppError::Validation(format!(
                "unknown session target '{other}'; use 'herdr' or 't3'"
            ))),
        }
    }

    /// Read back off a run row's `session_id` (`db::runs::request_session`).
    pub fn of_run(session_id: Option<&str>) -> Self {
        match session_id {
            Some(s) if s == db::runs::SESSION_TARGET_T3 || s.starts_with("t3:") => Self::T3,
            _ => Self::Herdr,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Herdr => "Herdr",
            Self::T3 => "CX Code",
        }
    }

    fn column(self) -> Option<&'static str> {
        match self {
            Self::Herdr => None,
            Self::T3 => Some(db::runs::SESSION_TARGET_T3),
        }
    }
}

/// The machine whose Herdr a session for `task` belongs in: the one it names
/// in Run on, else the one that takes unassigned work (invariant 30). The same
/// machine its background runs would use, so the session opens on the
/// checkout that work happens in.
pub fn target_host(conn: &rusqlite::Connection, task: &Task) -> Result<HostCapability, AppError> {
    can_open(host_for(conn, task)?)
}

fn host_for(conn: &rusqlite::Connection, task: &Task) -> Result<HostCapability, AppError> {
    let hosts = db::hosts::list(conn)?;
    hosts
        .into_iter()
        .find(|h| h.is_mine(task.run_on.as_deref()))
        .ok_or_else(|| {
            AppError::Dispatch(match task.run_on.as_deref() {
                Some(_) => "This task is assigned to a machine that no longer exists. Pick \
                            another one in Run on."
                    .into(),
                None => "No machine takes unassigned work, so there's nowhere to open a \
                         session. Choose one in Settings, or pick one in this task's Run on."
                    .into(),
            })
        })
}

/// `host`, or why it can't open a session right now.
fn can_open(host: HostCapability) -> Result<HostCapability, AppError> {
    if !host.is_local() {
        return Err(AppError::Dispatch(format!(
            "{} has no checkouts of its own, so it can't open an interactive session. \
             Pick a Mac in this task's Run on.",
            host.label
        )));
    }
    if !host.enabled {
        return Err(AppError::Dispatch(format!(
            "{} is switched off in CXTasks, so it won't open a session.",
            host.label
        )));
    }
    if host.paused {
        return Err(AppError::Dispatch(format!(
            "Background runs are paused on {}, so it won't open a session until they resume.",
            host.label
        )));
    }
    Ok(host)
}

/// The `request_session` verb: record that `task_ref` (a uuid or T-number)
/// should open in Herdr on the machine that runs it.
///
/// Refuses a task that is done, archived or in the Trash, and a target that
/// could never open one. A second request while one is waiting returns the
/// waiting one.
pub fn request(
    conn: &rusqlite::Connection,
    task_ref: &str,
    target: SessionTarget,
) -> Result<SessionRequest, AppError> {
    let task = db::tasks::resolve_ref(conn, task_ref)?
        .ok_or_else(|| AppError::NotFound(format!("task {task_ref} not found")))?;
    let name = task
        .short_id
        .map(|n| format!("T{n}"))
        .unwrap_or_else(|| "This task".into());
    if task.deleted_at.is_some() {
        return Err(AppError::Validation(format!(
            "{name} is in the Trash. Restore it before opening a session on it."
        )));
    }
    if task.archived_at.is_some() {
        return Err(AppError::Validation(format!(
            "{name} is archived. Unarchive it before opening a session on it."
        )));
    }
    if db::tasks::CLOSED_STATUSES.contains(&task.status.as_str()) {
        return Err(AppError::Validation(format!(
            "{name} is done. Reopen it before opening a session on it."
        )));
    }
    let host = target_host(conn, &task)?;
    let run =
        db::runs::request_session(conn, &task.id, &host.id, task.bg_intent, target.column())?;
    Ok(describe(host, run))
}

/// Ask's version of [`request`], for a task already checked and open: a new
/// thread, or a message into the thread `continues` opened. `id` is the phone's
/// id for the message.
///
/// A reply goes to the machine that HAS the thread, whatever the task's Run on
/// says now: a thread can't move, and opening a second one elsewhere would
/// answer without the conversation.
pub fn request_ask(
    conn: &rusqlite::Connection,
    task: &Task,
    id: &str,
    continues: Option<&db::runs::TaskRun>,
) -> Result<SessionRequest, AppError> {
    let (host, target) = match continues {
        None => (target_host(conn, task)?, db::runs::SESSION_TARGET_T3_ASK),
        Some(run) => {
            let host = db::hosts::get(conn, run.host.as_deref().unwrap_or_default())?.ok_or_else(|| {
                AppError::Dispatch("The machine that has this thread is no longer registered.".into())
            })?;
            (can_open(host)?, run.session_id.as_deref().unwrap_or_default())
        }
    };
    let run = db::runs::request_ask_session(
        conn,
        &crate::ask_thread::run_id_for(id),
        &task.id,
        &host.id,
        task.bg_intent,
        target,
    )?;
    Ok(describe(host, run))
}

/// The answer for a request that was made before, whatever became of it.
pub fn already_requested(
    conn: &rusqlite::Connection,
    run: db::runs::TaskRun,
) -> Result<SessionRequest, AppError> {
    let id = run.host.clone().unwrap_or_default();
    let host = db::hosts::get(conn, &id)?
        .unwrap_or_else(|| HostCapability::local_default(id.clone(), id));
    Ok(describe(host, run))
}

fn describe(host: HostCapability, run: db::runs::TaskRun) -> SessionRequest {
    // A double tap returns the waiting request, which may have asked for the
    // other target; say what will actually open.
    let target = SessionTarget::of_run(run.session_id.as_deref());
    let warning = (!host.is_alive(db::hosts::HOST_STALE_MINUTES)).then(|| {
        format!(
            "{} hasn't checked in recently, so its runner may be off. The request lapses \
             after {} minutes.",
            host.label,
            db::runs::SESSION_REQUEST_MINUTES
        )
    });
    SessionRequest {
        message: format!(
            "Requested on {}. It normally opens in {} there within a few seconds.",
            host.label,
            target.label()
        ),
        warning,
        host_id: host.id,
        host_label: host.label,
        run,
    }
}

/// The longest the runner waits on the helper. A headless open is a few local
/// socket calls; a helper that hangs must not stop the runner's tick.
const ROUTER_TIMEOUT: Duration = Duration::from_secs(60);

/// Open `task` in a fresh Claude tab in THIS machine's Herdr, with no terminal.
/// Returns the scratch folder, or the reason nothing opened.
///
/// The same scratch folder, launch script and repo choice as the app's
/// dispatch, so a session reads the same however it was asked for.
pub fn open_here(task: &Task, label: &str) -> Result<PathBuf, String> {
    let router = herdr_router().ok_or_else(|| {
        format!("cx-open-in-herdr isn't installed on {label}, so nothing was opened.")
    })?;
    // launchd's PATH can't see the CLI, so find it through the login shell.
    // Failing that, the launch script is itself a login shell and resolves a
    // bare `claude` the way a terminal would.
    let cli = find_claude_cli().unwrap_or_else(|| PathBuf::from(HOST_CLAUDE_CLI));
    let repo = foreground_repo(task, true, None).map_err(|e| e.to_string())?;
    let scratch =
        write_scratch(task, &repo, PromptTarget::Foreground, None).map_err(|e| e.to_string())?;
    let launch = write_launch_script(&scratch, &repo, &cli).map_err(|e| e.to_string())?;
    let mut command = headless_router_command(
        &router,
        &repo,
        &launch,
        &session_space(task),
        session_scope(task).as_deref(),
    );
    command
        .env("PATH", crate::runner::providers::agent_path())
        .stdin(Stdio::null());
    run_bounded(command, ROUTER_TIMEOUT)?;
    Ok(scratch)
}

/// `task` as a requested session should open it: a task with no repo gets the
/// one its content points at, on this copy only. The stored task keeps its
/// blank, which is a choice (invariant 17), and a guess is not the user's edit.
///
/// Its own project decides when it has one. Otherwise the TITLE must name
/// exactly one project that has a repo; none or several leaves it unrouted.
/// The notes are not read: replayed on 409 tasks with a known repo
/// (2026-12-23), names in the title were right 66 times of 73, names in the
/// notes 61 of 97, because notes mention other projects in passing.
pub fn route(conn: &rusqlite::Connection, task: &Task) -> Result<Task, AppError> {
    let mut routed = task.clone();
    if task.repo_path.as_deref().is_some_and(|p| !p.trim().is_empty()) {
        return Ok(routed);
    }
    let project = match task.project.as_deref().filter(|p| !p.trim().is_empty()) {
        Some(own) => own.to_string(),
        None => {
            let mut named: Vec<String> = Vec::new();
            for project in db::projects::list(conn, false)? {
                if names_project(&task.title, &project.name)
                    && db::projects::primary_repo(conn, &project.name)?.is_some()
                {
                    named.push(project.name);
                }
            }
            match <[String; 1]>::try_from(named) {
                Ok([only]) => only,
                Err(_) => return Ok(routed),
            }
        }
    };
    // A product's iOS repo only when the title says so; otherwise its primary.
    let ios = words(&task.title)
        .any(|w| matches!(w.to_lowercase().as_str(), "ios" | "iphone" | "ipad" | "testflight"));
    let ios_repo = if ios {
        db::projects::list_repos(conn, &project)?
            .into_iter()
            .map(|r| r.repo_path)
            .find(|p| Path::new(p).components().any(|c| c.as_os_str() == "xcode" || c.as_os_str() == "ios"))
    } else {
        None
    };
    let repo = match ios_repo {
        Some(repo) => Some(repo),
        None => db::projects::primary_repo(conn, &project)?,
    };
    // A repo this machine doesn't have is no reason to refuse the session.
    if let Some(repo) = repo.filter(|p| Path::new(p).is_dir()) {
        log::info!("session: task {} has no repo; opening it in {repo} ({project})", task.id);
        routed.repo_path = Some(repo);
        routed.project = Some(project);
    }
    Ok(routed)
}

fn words(text: &str) -> impl Iterator<Item = &str> {
    text.split(|c: char| !c.is_alphanumeric()).filter(|w| !w.is_empty())
}

/// Does `text` name `project`? Spacing and case don't matter ("Quick Ask",
/// "quickask"), except for a project that is one ordinary-looking word
/// ("Harness"): that needs its own capitals, so "a good harness" isn't one.
/// Whole words only, so "Acme" is not in "Acmeville".
fn names_project(text: &str, project: &str) -> bool {
    let name: Vec<&str> = words(project).collect();
    let squashed = name.concat().to_lowercase();
    if squashed.is_empty() {
        return false;
    }
    let text: Vec<&str> = words(text).collect();
    if let [word] = name[..] {
        let mut chars = word.chars();
        if chars.next().is_some_and(char::is_uppercase) && chars.as_str().chars().all(char::is_lowercase) {
            return text.contains(&word);
        }
    }
    // Under five letters a name counts only as it is spelled, never glued
    // together from its neighbours.
    let longest = if squashed.chars().count() < 5 { name.len() } else { name.len().max(3) };
    (0..text.len()).any(|start| {
        (1..=longest.min(text.len() - start))
            .any(|n| text[start..start + n].concat().to_lowercase() == squashed)
    })
}

/// Where T3/CX Code keeps its runtime state and `userdata/environment-id`.
pub fn t3_home() -> Option<PathBuf> {
    if let Ok(raw) = std::env::var("T3CODE_HOME") {
        let trimmed = raw.trim();
        if !trimmed.is_empty() {
            return Some(PathBuf::from(trimmed));
        }
    }
    dirs::home_dir().map(|h| h.join(".t3"))
}

/// The `t3` CLI matching the running background service when present, before
/// falling back to `~/.t3/bin/t3` and Homebrew. The boot service can run a
/// newer version than Homebrew's launcher, and a mismatched CLI fails with
/// `ServerOwnsDatabaseError`.
pub fn t3_cli() -> Option<PathBuf> {
    t3_cli_in(t3_home().as_deref())
}

fn t3_cli_in(home: Option<&Path>) -> Option<PathBuf> {
    if let Some(home) = home {
        if let Some(version) = active_t3_version(home) {
            let runtime_bin = home.join("runtime/versions").join(version).join("t3");
            if runtime_bin.is_file() {
                return Some(runtime_bin);
            }
        }
        let user_bin = home.join("bin/t3");
        if user_bin.is_file() {
            return Some(user_bin);
        }
    }
    ["/opt/homebrew/bin/t3", "/usr/local/bin/t3"]
        .iter()
        .map(PathBuf::from)
        .find(|p| p.is_file())
}

fn active_t3_version(home: &Path) -> Option<String> {
    let raw = std::fs::read_to_string(home.join("runtime/service-state.json")).ok()?;
    let json: serde_json::Value = serde_json::from_str(&raw).ok()?;
    let version = json.get("activeVersion")?.as_str()?.trim();
    let valid = !version.is_empty()
        && !version.contains("..")
        && version
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'+' | b'-'));
    valid.then(|| version.to_string())
}

pub(crate) fn is_safe_t3_segment(value: &str) -> bool {
    let mut bytes = value.bytes();
    let Some(first) = bytes.next() else { return false };
    value.len() <= 200
        && first.is_ascii_alphanumeric()
        && bytes.all(|b| b.is_ascii_alphanumeric() || matches!(b, b':' | b'.' | b'_' | b'-'))
}

/// The links that open a session's CX Code thread on a Mac, best first: the
/// desktop app's own scheme, then the hosted page. `None` for a Herdr session,
/// a request nobody has opened yet, or a ref with no environment in it.
///
/// The phone's scheme is `cxcode://` (`SessionLink` in the iOS app); no Mac app
/// claims that one. The ref syncs between machines and ends up in `open(1)`, so
/// both halves are checked here rather than by the caller.
pub fn t3_thread_links(session_ref: &str) -> Option<[String; 2]> {
    let (env, thread) = session_ref.strip_prefix("t3:")?.split_once('/')?;
    (is_safe_t3_segment(env) && is_safe_t3_segment(thread)).then(|| {
        [
            format!("t3code://threads/{env}/{thread}"),
            format!("https://app.t3.codes/threads/{env}/{thread}"),
        ]
    })
}

fn t3_environment_id_in(home: &Path) -> Option<String> {
    let raw = std::fs::read_to_string(home.join("userdata/environment-id")).ok()?;
    let env = raw.trim();
    is_safe_t3_segment(env).then(|| env.to_string())
}

fn format_t3_session_ref(env: Option<&str>, thread: &str) -> String {
    match env.filter(|e| is_safe_t3_segment(e)) {
        Some(env) => format!("t3:{env}/{thread}"),
        None => format!("t3:{thread}"),
    }
}

/// The folder behind T3's own "No project", where every repo-less session
/// opens. T3 gives each thread in it a folder of its own.
fn t3_no_project_dir(home: &Path) -> PathBuf {
    home.join("scratch")
}

/// What a launch left behind: the scratch folder holding its prompt, and where
/// the session lives when that isn't implied (`t3:<env>/<thread>` or `t3:<thread>`).
#[derive(Debug, Clone)]
pub struct Launched {
    pub scratch: PathBuf,
    pub session_ref: Option<String>,
}

/// Open `task` as a new CX Code / T3 thread on THIS machine, with the same
/// prompt a Herdr session gets. Returns the thread, or the reason nothing opened.
///
/// The thread runs in the task's repo when it has one here; otherwise in
/// T3's "No project". The repo is added as a project first, every time:
/// `thread start` takes the nearest project CONTAINING a path, so with one for
/// `~` or `~/Projects` a repo T3 doesn't know opened there instead, in the
/// wrong folder and with no error. Adding also restores an archived project,
/// and T3 refuses a duplicate, which is the ordinary case.
pub fn open_t3_here(task: &Task, label: &str) -> Result<Launched, String> {
    start_t3(task, label, "").map(|started| started.launched)
}

/// A thread that has just been started, and the run its first message began.
struct Started {
    launched: Launched,
    t3_run: Option<String>,
}

/// [`open_t3_here`]'s work. `note` is added to the end of the prompt.
fn start_t3(task: &Task, label: &str, note: &str) -> Result<Started, String> {
    let t3 = t3_cli()
        .ok_or_else(|| format!("CX Code's `t3` CLI isn't installed on {label}, so nothing was opened."))?;
    let has_repo = task.repo_path.as_deref().is_some_and(|p| !p.trim().is_empty());
    let project = if has_repo {
        real_folder(resolve_repo_or_home(task).map_err(|e| e.to_string())?)
    } else {
        let home = t3_home().ok_or("Could not find CX Code's home folder, so nothing was opened.")?;
        let dir = t3_no_project_dir(&home);
        std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
        dir
    };
    let add_project = || {
        let mut add = Command::new(&t3);
        add.arg("project").arg("add").arg(&project);
        if !has_repo {
            // The title T3 gives it when it makes this project itself.
            add.arg("--title").arg("No project");
        }
        add.env("PATH", crate::runner::providers::agent_path());
        run_capture(add, None, T3_TIMEOUT)
    };
    if has_repo {
        match add_project() {
            Err(e) if !already_a_project(&e) => {
                return Err(format!("Could not add {} to CX Code: {e}", project.display()))
            }
            _ => {}
        }
    }
    // The prompt is built for the task's own folder (repo or scratch), exactly
    // as for Herdr, and kept in the scratch folder for the record.
    let prompt_cwd = foreground_repo(task, true, None).map_err(|e| e.to_string())?;
    let scratch = write_scratch(task, &prompt_cwd, PromptTarget::Foreground, None)
        .map_err(|e| e.to_string())?;
    let prompt = std::fs::read_to_string(scratch.join("prompt.txt"))
        .map_err(|e| format!("Could not read the session prompt: {e}"))?
        + note;
    let title = match task.short_id {
        Some(n) => format!("T{n}: {}", task.title),
        None => task.title.clone(),
    };

    // `model` is only passed when the project has no default of its own (a
    // project T3 has never opened a thread in): then
    // `t3` refuses with "Pass modelSelection: the project has no default
    // model", and the start is retried with T3_FALLBACK_*.
    let start = |model: bool| {
        let mut c = Command::new(&t3);
        c.arg("thread").arg("start").arg("--json").arg("--title").arg(&title);
        if model {
            c.arg("--provider").arg(T3_FALLBACK_PROVIDER).arg("--model").arg(t3_fallback_model());
        }
        c.arg(&project).arg("-");
        c.env("PATH", crate::runner::providers::agent_path());
        run_capture(c, Some(&prompt), T3_TIMEOUT)
    };
    let needs_model = |e: &str| e.to_lowercase().contains("default model");
    let start = |model: bool| match start(model) {
        Err(e) if !model && needs_model(&e) => start(true),
        other => other,
    };
    let id = match start(false) {
        Ok(out) => out,
        Err(first) if first.to_lowercase().contains("no t3 code project") => {
            add_project()
                .map_err(|e| format!("Could not add {} to CX Code: {e}", project.display()))?;
            start(false).map_err(|e| format!("Could not start a CX Code session: {e}"))?
        }
        Err(e) => return Err(format!("Could not start a CX Code session: {e}")),
    };
    let (thread, t3_run) = parse_started(&id)
        .ok_or("CX Code started no session and said nothing about why.")?;
    let env_id = t3_home().and_then(|h| t3_environment_id_in(&h));
    let session_ref = Some(format_t3_session_ref(env_id.as_deref(), &thread));
    Ok(Started { launched: Launched { scratch, session_ref }, t3_run })
}

/// The thread, and its first run when T3 says, out of `t3 thread start`:
/// `{threadId, runId}` with `--json`, or a bare id on the last line.
fn parse_started(out: &str) -> Option<(String, Option<String>)> {
    if let Ok(json) = serde_json::from_str::<serde_json::Value>(out.trim()) {
        let thread = json.get("threadId")?.as_str()?.to_string();
        return Some((thread, json.get("runId").and_then(|r| r.as_str()).map(str::to_string)));
    }
    let thread = out.lines().rev().map(str::trim).find(|l| !l.is_empty())?;
    Some((thread.to_string(), None))
}

/// Added to the prompt of a thread started from Ask.
const ASK_NOTE: &str = "\nThis was sent from the Ask tab in the CXTasks phone app. Your last \
     message is shown there as the reply, on a phone: put the answer first, in plain words, and \
     keep it short. To ask something, don't use a question tool, which can't be answered from \
     there: put the question and numbered choices in your last message, set the task's \
     `blocked_reason` to what you are waiting for, and end your turn. Replies from Ask arrive in \
     this same thread; clear `blocked_reason` once you have what you need.\n";

/// Open whatever `run` asked for on THIS machine: a Herdr tab, a T3 thread, or
/// from Ask a followed thread or a message into one. The session lane's one
/// production launcher; the claim is already made.
pub fn launch_here(
    conn: &rusqlite::Connection,
    task: &Task,
    run: &db::runs::TaskRun,
    label: &str,
) -> Result<Launched, String> {
    let wanted = run.session_id.as_deref().unwrap_or_default();
    match SessionTarget::of_run(run.session_id.as_deref()) {
        SessionTarget::Herdr => {
            open_here(task, label).map(|scratch| Launched { scratch, session_ref: None })
        }
        SessionTarget::T3 if wanted == db::runs::SESSION_TARGET_T3_ASK => {
            start_ask(conn, task, run, label)
        }
        SessionTarget::T3 => match crate::ask_thread::thread_of(wanted) {
            Some(thread) => send_ask(conn, run, wanted, thread, label),
            None => open_t3_here(task, label),
        },
    }
}

fn start_ask(
    conn: &rusqlite::Connection,
    task: &Task,
    run: &db::runs::TaskRun,
    label: &str,
) -> Result<Launched, String> {
    // A reply that opens a thread of its own. The prompt replays the task's
    // recent comments cut short, so the message being sent goes in whole.
    let note = match crate::ask_thread::message_of(conn, run).map_err(|e| e.to_string())? {
        Some(said) => format!("\nWhat you are being asked now, in full:\n\n{said}\n{ASK_NOTE}"),
        None => ASK_NOTE.to_string(),
    };
    let started = start_t3(task, label, &note)?;
    let session_ref = started.launched.session_ref.as_deref().unwrap_or_default();
    let record = crate::ask_thread::opened(&run.id, &task.id, session_ref, started.t3_run);
    // The thread is open whether or not it can be followed; the phone still
    // has the link.
    if let Err(e) = crate::ask_thread::save(&crate::ask_thread::records_dir(), &record) {
        log::warn!("ask: could not record the thread for run {}: {e}", run.id);
    }
    Ok(started.launched)
}

fn send_ask(
    conn: &rusqlite::Connection,
    run: &db::runs::TaskRun,
    session_ref: &str,
    thread: &str,
    label: &str,
) -> Result<Launched, String> {
    use crate::ask_thread::{message_of, opened, records_dir, remove, save};
    let t3 = t3_cli()
        .ok_or_else(|| format!("CX Code's `t3` CLI isn't installed on {label}, so nothing was sent."))?;
    let dir = records_dir();
    let text = message_of(conn, run)
        .map_err(|e| e.to_string())?
        .ok_or("The message is no longer on the task, so nothing was sent.")?;
    // Before the send, and not followed yet: the thread's newest turn is still
    // the PREVIOUS message's, and a look now (the other lane's, or after a crash)
    // would show that old answer as this one's.
    let mut record = opened(&run.id, &run.task_id, session_ref, None);
    record.follow = false;
    save(&dir, &record).map_err(|e| format!("Could not record the message, so it wasn't sent: {e}"))?;
    let mut c = Command::new(&t3);
    c.arg("thread").arg("send").arg("--json").arg(thread).arg("-");
    c.env("PATH", crate::runner::providers::agent_path());
    match run_capture(c, Some(&text), T3_TIMEOUT) {
        Ok(out) => {
            record.t3_run = serde_json::from_str::<serde_json::Value>(out.trim())
                .ok()
                .and_then(|j| j.get("runId")?.as_str().map(str::to_string));
            record.follow = true;
            record.checked_at = Some(chrono::Utc::now());
            if let Err(e) = save(&dir, &record) {
                log::warn!("ask: could not record the turn for run {}: {e}", run.id);
            }
            Ok(Launched {
                scratch: crate::dispatch::scratch_dir_for_id(&run.task_id),
                session_ref: Some(session_ref.to_string()),
            })
        }
        Err(e) => {
            // The run row says what happened; there is no turn to follow.
            remove(&dir, &run.id);
            if went_quiet(&e) {
                return Err("CX Code didn't confirm the message. Check the thread before sending it again.".into());
            }
            Err(format!("Could not send to the CX Code thread: {e}"))
        }
    }
}

/// `t3`, for following threads (`crate::ask_thread::follow`).
pub struct T3Threads(PathBuf);

impl T3Threads {
    pub fn here() -> Option<Self> {
        t3_cli().map(Self)
    }

    fn call(&self, args: &[&str]) -> Result<String, String> {
        let mut c = Command::new(&self.0);
        c.arg("thread").args(args).env("PATH", crate::runner::providers::agent_path());
        run_capture(c, None, T3_LOOK_TIMEOUT)
    }
}

impl crate::ask_thread::Threads for T3Threads {
    fn show(&self, thread: &str) -> Result<serde_json::Value, String> {
        let out = self.call(&["show", "--json", "--messages", "50", thread])?;
        serde_json::from_str(&out).map_err(|e| format!("unreadable reply from t3: {e}"))
    }

    fn settle(&self, thread: &str) -> Result<(), String> {
        self.call(&["settle", thread]).map(|_| ())
    }
}

/// Record that a T3 thread somebody opened themselves is working on `task_ref`
/// (`cxtasks-runner --attach-thread`, called by the prompt hook when a thread
/// is told to work on a task). The task then links to the thread, and the
/// handoff the thread writes lands on this row.
///
/// Returns whether a row was added: once per thread and task, and never for a
/// thread CXTasks is opening itself, whose own row may not name it yet.
pub fn attach_here(
    conn: &rusqlite::Connection,
    task_ref: &str,
    thread: &str,
) -> Result<bool, AppError> {
    let env = t3_home().and_then(|h| t3_environment_id_in(&h));
    attach(conn, task_ref, thread, env.as_deref())
}

fn attach(
    conn: &rusqlite::Connection,
    task_ref: &str,
    thread: &str,
    env: Option<&str>,
) -> Result<bool, AppError> {
    if !is_safe_t3_segment(thread) {
        return Err(AppError::Validation("that isn't a T3 thread id".into()));
    }
    // A thread an agent delegated to: the one that delegated is the session.
    if thread.contains("delegated-task") {
        return Ok(false);
    }
    let task = db::tasks::resolve_ref(conn, task_ref)?
        .ok_or_else(|| AppError::NotFound(format!("task {task_ref} not found")))?;
    if task.deleted_at.is_some() {
        return Ok(false);
    }
    let session_ref = format_t3_session_ref(env, thread);
    // The look and the row in one step: two prompts in a row run this twice at once.
    let tx = rusqlite::Transaction::new_unchecked(conn, rusqlite::TransactionBehavior::Immediate)?;
    let me = crate::host::host_id();
    let known = db::runs::list_for_task(conn, &task.id)?.into_iter().any(|r| {
        let its = r.session_id.as_deref().unwrap_or_default();
        its == session_ref
            || (r.mode == "foreground"
                && r.host.as_deref() == Some(me.as_str())
                && matches!(its, db::runs::SESSION_TARGET_T3 | db::runs::SESSION_TARGET_T3_ASK)
                && matches!(
                    r.status.as_str(),
                    db::runs::STATUS_REQUESTED | db::runs::FOREGROUND_STATUS
                ))
    });
    if known {
        return Ok(false);
    }
    let run = db::runs::start(
        conn,
        &task.id,
        "foreground",
        None,
        crate::executor::BackgroundExecutor::Claude,
        crate::intent::BackgroundIntent::Work,
        None,
    )?;
    db::runs::finish(
        conn,
        &run.id,
        &db::runs::RunOutcome { status: db::runs::FOREGROUND_STATUS.into(), ..Default::default() },
    )?;
    db::runs::record_session_ref(conn, &run.id, &session_ref)?;
    tx.commit()?;
    Ok(true)
}

/// The folder itself, not a symlinked spelling of it. `t3 project add` compares
/// paths as text, so a repo filed as `/Users/<old name>/…` on a Mac where that
/// is a symlink would become a second project for one folder.
fn real_folder(path: PathBuf) -> PathBuf {
    path.canonicalize().unwrap_or(path)
}

/// `t3 project add`'s answer for a folder that already has an active project.
fn already_a_project(error: &str) -> bool {
    error.to_lowercase().contains("project already exists")
}

/// The provider and model a thread gets when its project has no default yet.
/// T3's name for Claude, read off a working thread on the mini (`t3 thread show
/// --json`: `providerInstanceId`). Once T3 or the project has a default model,
/// neither this nor [`t3_fallback_model`] is used.
const T3_FALLBACK_PROVIDER: &str = "claudeAgent";

/// The model T3 itself recommends for Claude, from the manifest it keeps up to
/// date, so no version is named here. `opus` is T3's and the CLI's alias for
/// the newest Opus, for a T3 that has no manifest yet.
fn t3_fallback_model() -> String {
    t3_home().and_then(|h| t3_manifest_model_in(&h)).unwrap_or_else(|| "opus".into())
}

fn t3_manifest_model_in(home: &Path) -> Option<String> {
    let raw = std::fs::read_to_string(home.join("userdata/model-manifest.json")).ok()?;
    let json: serde_json::Value = serde_json::from_str(&raw).ok()?;
    let model = json.pointer("/manifest/providers/claudeAgent/defaults/chat")?.as_str()?.trim();
    (!model.is_empty() && !model.starts_with('-')).then(|| model.to_string())
}

/// The longest the runner waits on `t3`. Starting a thread is one local call.
const T3_TIMEOUT: Duration = Duration::from_secs(60);

/// A look at a thread is made every few seconds, on the thread that also opens
/// sessions, so a T3 that hangs must not hold up a tap for long.
const T3_LOOK_TIMEOUT: Duration = Duration::from_secs(10);

/// Did [`run_capture`] give up waiting, so what the command did is unknown?
fn went_quiet(error: &str) -> bool {
    error.starts_with(WENT_QUIET)
}
const WENT_QUIET: &str = "it didn't answer within";

/// Run a command, feeding `stdin`, and return its stdout, or its stderr as
/// the reason when it fails.
fn run_capture(mut command: Command, stdin: Option<&str>, limit: Duration) -> Result<String, String> {
    use std::io::Write as _;
    command
        .stdin(if stdin.is_some() { Stdio::piped() } else { Stdio::null() })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = command.spawn().map_err(|e| format!("could not run it: {e}"))?;
    if let (Some(text), Some(mut pipe)) = (stdin, child.stdin.take()) {
        let _ = pipe.write_all(text.as_bytes());
    }
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let _ = tx.send(child.wait_with_output());
    });
    match rx.recv_timeout(limit) {
        Ok(Ok(out)) if out.status.success() => Ok(String::from_utf8_lossy(&out.stdout).into_owned()),
        Ok(Ok(out)) => {
            let err = String::from_utf8_lossy(&out.stderr).trim().to_string();
            let out_text = String::from_utf8_lossy(&out.stdout).trim().to_string();
            Err(if !err.is_empty() { err } else if !out_text.is_empty() { out_text } else {
                "it failed without saying why".into()
            })
        }
        Ok(Err(e)) => Err(e.to_string()),
        // Not retried: a command that went quiet may still have started it.
        Err(_) => Err(format!("{WENT_QUIET} {}s", limit.as_secs())),
    }
}

/// Run the helper, keeping its stderr as the reason when it fails.
fn run_bounded(mut command: Command, limit: Duration) -> Result<(), String> {
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let _ = tx.send(command.output());
    });
    match rx.recv_timeout(limit) {
        Ok(Ok(output)) if output.status.success() => Ok(()),
        Ok(Ok(output)) => {
            let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
            Err(format!(
                "Could not open Claude in Herdr: {}",
                if stderr.is_empty() { "the helper failed without saying why" } else { &stderr }
            ))
        }
        Ok(Err(e)) => Err(format!("Could not start cx-open-in-herdr: {e}")),
        // Not retried: a helper that went quiet may still have opened the tab.
        Err(_) => Err(format!(
            "cx-open-in-herdr didn't answer within {}s. Check Herdr before asking again.",
            limit.as_secs()
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::tasks::{create, NewTask};

    fn conn() -> rusqlite::Connection {
        let conn = rusqlite::Connection::open_in_memory().unwrap();
        db::schema::initialize(&conn).unwrap();
        conn
    }

    #[test]
    fn the_t3_fallback_model_comes_from_t3s_own_manifest() {
        let home = std::env::temp_dir().join(format!("cxtasks-t3-manifest-{}", uuid::Uuid::new_v4()));
        assert_eq!(t3_manifest_model_in(&home), None);
        std::fs::create_dir_all(home.join("userdata")).unwrap();
        let write = |body: &str| std::fs::write(home.join("userdata/model-manifest.json"), body).unwrap();
        write(r#"{"manifest":{"providers":{"claudeAgent":{"defaults":{"chat":"claude-next"}}}}}"#);
        assert_eq!(t3_manifest_model_in(&home).as_deref(), Some("claude-next"));
        write(r#"{"manifest":{"providers":{"claudeAgent":{"defaults":{"chat":"--json"}}}}}"#);
        assert_eq!(t3_manifest_model_in(&home), None);
        write("not json");
        assert_eq!(t3_manifest_model_in(&home), None);
        std::fs::remove_dir_all(&home).unwrap();
    }

    fn register(conn: &rusqlite::Connection, id: &str, label: &str, live: bool, default: bool) {
        let mut cap = HostCapability::local_default(id.into(), label.into());
        cap.takes_unassigned = default;
        if !live {
            cap.workspaces = vec![crate::routing::WorkspaceKind::Mirror];
        }
        db::hosts::register_self(conn, &cap).unwrap();
        if default {
            db::hosts::set_default(conn, id).unwrap();
        }
    }

    fn task(conn: &rusqlite::Connection, run_on: Option<&str>) -> Task {
        let t = create(conn, &NewTask { title: "Look at the flaky test".into(), ..Default::default() })
            .unwrap();
        if let Some(host) = run_on {
            conn.execute("UPDATE tasks SET run_on = ?2 WHERE id = ?1", rusqlite::params![t.id, host])
                .unwrap();
        }
        db::tasks::get(conn, &t.id).unwrap().unwrap()
    }

    fn args_of(command: &Command) -> Vec<String> {
        command.get_args().map(|a| a.to_string_lossy().into_owned()).collect()
    }

    #[test]
    fn a_request_goes_to_the_default_machine_and_says_where() {
        let c = conn();
        register(&c, "mini", "Mac mini", true, true);
        register(&c, "laptop", "MacBook", true, false);
        let t = task(&c, None);
        let req = request(&c, &t.id, SessionTarget::Herdr).unwrap();
        assert_eq!(req.host_id, "mini");
        assert_eq!(req.run.status, db::runs::STATUS_REQUESTED);
        assert_eq!(req.run.mode, "foreground");
        assert_eq!(req.run.host.as_deref(), Some("mini"));
        assert!(req.run.finished_at.is_none());
        assert!(req.message.starts_with("Requested on Mac mini."), "{}", req.message);
    }

    #[test]
    fn run_on_beats_the_default_and_a_t_number_resolves() {
        let c = conn();
        register(&c, "mini", "Mac mini", true, true);
        register(&c, "laptop", "MacBook", true, false);
        let t = task(&c, Some("laptop"));
        let req = request(&c, &format!("T{}", t.short_id.unwrap()), SessionTarget::Herdr).unwrap();
        assert_eq!(req.host_id, "laptop");
    }

    #[test]
    fn a_double_tap_returns_the_waiting_request() {
        let c = conn();
        register(&c, "mini", "Mac mini", true, true);
        let t = task(&c, None);
        let a = request(&c, &t.id, SessionTarget::Herdr).unwrap();
        let b = request(&c, &t.id, SessionTarget::Herdr).unwrap();
        assert_eq!(a.run.id, b.run.id);
        let n: i64 = c.query_row("SELECT COUNT(*) FROM task_runs", [], |r| r.get(0)).unwrap();
        assert_eq!(n, 1);
    }

    #[test]
    fn closed_archived_and_trashed_tasks_are_refused() {
        let c = conn();
        register(&c, "mini", "Mac mini", true, true);
        let done = task(&c, None);
        crate::recurrence::complete_with_recurrence(&c, &done.id, None).unwrap();
        assert!(request(&c, &done.id, SessionTarget::Herdr).unwrap_err().to_string().contains("is done"));

        let archived = task(&c, None);
        db::tasks::archive(&c, &archived.id).unwrap();
        assert!(request(&c, &archived.id, SessionTarget::Herdr).unwrap_err().to_string().contains("archived"));

        let trashed = task(&c, None);
        db::tasks::trash(&c, &trashed.id).unwrap();
        assert!(request(&c, &trashed.id, SessionTarget::Herdr).unwrap_err().to_string().contains("Trash"));

        let n: i64 = c.query_row("SELECT COUNT(*) FROM task_runs", [], |r| r.get(0)).unwrap();
        assert_eq!(n, 0, "a refusal records nothing");
    }

    #[test]
    fn a_machine_that_could_never_open_one_is_refused() {
        let c = conn();
        let t = task(&c, None);
        assert!(
            request(&c, &t.id, SessionTarget::Herdr).unwrap_err().to_string().contains("No machine takes unassigned"),
            "an empty registry"
        );

        register(&c, "mini", "Mac mini", true, true);
        register(&c, "nas", "the NAS", false, false);
        let on_nas = task(&c, Some("nas"));
        assert!(request(&c, &on_nas.id, SessionTarget::Herdr).unwrap_err().to_string().contains("no checkouts"));

        let gone = task(&c, Some("retired-host"));
        assert!(request(&c, &gone.id, SessionTarget::Herdr).unwrap_err().to_string().contains("no longer exists"));

        c.execute("UPDATE hosts SET paused = 1 WHERE id = 'mini'", []).unwrap();
        assert!(request(&c, &t.id, SessionTarget::Herdr).unwrap_err().to_string().contains("paused on Mac mini"));
    }

    #[test]
    fn a_machine_that_has_gone_quiet_gets_the_request_and_a_warning() {
        let c = conn();
        register(&c, "mini", "Mac mini", true, true);
        c.execute("UPDATE hosts SET last_seen_at = datetime('now', '-2 hours')", []).unwrap();
        let t = task(&c, None);
        let req = request(&c, &t.id, SessionTarget::Herdr).unwrap();
        assert!(req.warning.unwrap().contains("hasn't checked in"));
    }

    #[test]
    fn the_headless_command_is_the_app_command_plus_one_flag_and_no_host() {
        let local = router_command(
            Path::new("/bin/helper"),
            Path::new("/repo"),
            Path::new("/scratch/launch.sh"),
            "CXTasks",
            Some("cxtasks:inbox"),
            None,
        );
        let headless = headless_router_command(
            Path::new("/bin/helper"),
            Path::new("/repo"),
            Path::new("/scratch/launch.sh"),
            "CXTasks",
            Some("cxtasks:inbox"),
        );
        let mut expected = vec!["--headless".to_string()];
        expected.extend(args_of(&local));
        assert_eq!(args_of(&headless), expected);
        assert_eq!(headless.get_program(), "/bin/helper");
        assert_eq!(headless.get_envs().count(), 0, "never a Herdr host: it opens HERE");
    }

    #[test]
    fn space_and_scope_follow_the_project() {
        let c = conn();
        let mut t = task(&c, None);
        assert_eq!(session_space(&t), "CXTasks");
        assert_eq!(session_scope(&t).as_deref(), Some("cxtasks:inbox"));
        t.project = Some("Acme".into());
        assert_eq!(session_space(&t), "Acme");
        assert_eq!(session_scope(&t).as_deref(), Some("cxtasks:Acme"));
        t.repo_path = Some("/r/acme".into());
        assert_eq!(session_scope(&t), None, "a repo is its own identity");
    }

    #[test]
    fn a_failing_helper_reports_its_stderr_and_a_hung_one_is_cut_off() {
        let mut fails = Command::new("/bin/sh");
        fails.args(["-c", "echo 'Herdr is not running' >&2; exit 1"]);
        assert_eq!(
            run_bounded(fails, Duration::from_secs(10)).unwrap_err(),
            "Could not open Claude in Herdr: Herdr is not running"
        );
        let mut hangs = Command::new("/bin/sh");
        hangs.args(["-c", "sleep 5"]);
        assert!(run_bounded(hangs, Duration::from_millis(200)).unwrap_err().contains("didn't answer"));
        assert!(run_bounded(Command::new("/usr/bin/true"), Duration::from_secs(10)).is_ok());
    }

    #[test]
    fn the_target_parses_and_defaults_to_herdr() {
        assert_eq!(SessionTarget::parse(None).unwrap(), SessionTarget::Herdr);
        assert_eq!(SessionTarget::parse(Some("herdr")).unwrap(), SessionTarget::Herdr);
        assert_eq!(SessionTarget::parse(Some("t3")).unwrap(), SessionTarget::T3);
        assert!(SessionTarget::parse(Some("tmux")).is_err());
        assert_eq!(SessionTarget::of_run(None), SessionTarget::Herdr);
        assert_eq!(SessionTarget::of_run(Some("t3")), SessionTarget::T3);
        assert_eq!(SessionTarget::of_run(Some("t3:abc")), SessionTarget::T3);
        assert_eq!(SessionTarget::of_run(Some("t3:env-1/abc")), SessionTarget::T3);
    }

    #[test]
    fn a_t3_request_says_cx_code_and_a_double_tap_keeps_the_first_target() {
        let c = conn();
        register(&c, "mini", "Mac mini", true, true);
        let t = task(&c, None);
        let a = request(&c, &t.id, SessionTarget::T3).unwrap();
        assert!(a.message.contains("CX Code"), "{}", a.message);
        assert_eq!(a.run.session_id.as_deref(), Some("t3"));
        let b = request(&c, &t.id, SessionTarget::Herdr).unwrap();
        assert_eq!(a.run.id, b.run.id);
        assert!(b.message.contains("CX Code"), "says what will actually open: {}", b.message);
    }

    /// The ref came over sync, and what this returns is handed to `open`.
    #[test]
    fn a_thread_link_is_built_only_from_a_whole_and_plain_ref() {
        let links = t3_thread_links("t3:env-1/mcp:thread-2").unwrap();
        assert_eq!(links[0], "t3code://threads/env-1/mcp:thread-2");
        assert_eq!(links[1], "https://app.t3.codes/threads/env-1/mcp:thread-2");
        for bad in ["", "t3", "t3:thread-only", "t3:env/", "t3:/thread", "t3:env/a/b",
                    "t3:env/a?x=1", "t3:env/../a", "t3:env/a b", "/tmp/scratch"] {
            assert!(t3_thread_links(bad).is_none(), "{bad}");
        }
    }

    #[test]
    fn t3_session_ref_carries_environment_id_for_cxcode_links() {
        assert_eq!(
            format_t3_session_ref(Some("118c3bea-db79-4448-ae44-6537e44ba770"), "mcp:t-1"),
            "t3:118c3bea-db79-4448-ae44-6537e44ba770/mcp:t-1"
        );
        assert_eq!(format_t3_session_ref(None, "t-1"), "t3:t-1");
        assert_eq!(format_t3_session_ref(Some("bad/env"), "t-1"), "t3:t-1");
    }

    #[test]
    fn t3_cli_prefers_active_service_version_and_reads_environment_id() {
        let root = std::env::temp_dir().join(format!("cxtasks-t3-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(root.join("runtime/versions/0.1.16")).unwrap();
        std::fs::create_dir_all(root.join("bin")).unwrap();
        std::fs::create_dir_all(root.join("userdata")).unwrap();
        let active = root.join("runtime/versions/0.1.16/t3");
        let user_bin = root.join("bin/t3");
        std::fs::write(&active, "#!/bin/sh\n").unwrap();
        std::fs::write(&user_bin, "#!/bin/sh\n").unwrap();
        std::fs::write(
            root.join("runtime/service-state.json"),
            r#"{"protocol":3,"activeVersion":"0.1.16"}"#,
        )
        .unwrap();
        std::fs::write(root.join("userdata/environment-id"), "env-123\n").unwrap();

        assert_eq!(t3_cli_in(Some(&root)), Some(active));
        assert_eq!(t3_environment_id_in(&root).as_deref(), Some("env-123"));
        // T3 finds its "No project" by this exact path under its home.
        assert_eq!(t3_no_project_dir(&root), root.join("scratch"));

        std::fs::write(
            root.join("runtime/service-state.json"),
            r#"{"protocol":3,"activeVersion":"9.9.9"}"#,
        )
        .unwrap();
        assert_eq!(t3_cli_in(Some(&root)), Some(user_bin));

        std::fs::write(root.join("userdata/environment-id"), "bad/id\n").unwrap();
        assert_eq!(t3_environment_id_in(&root), None);

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_title_names_a_project_only_as_whole_words() {
        for (title, project, hit) in [
            ("Add user memory to Acme Portal", "Acme Portal", true),
            ("fix the acmeportal login", "Acme Portal", true),
            ("Check Globexbuddy SEO", "globexbuddy", true),
            ("Rebuild the globex buddy app", "GlobexBuddy", true),
            ("Move to Acmeville", "Acme", false),
            ("Tune the Harness hooks", "Harness", true),
            ("a good harness for the dog", "Harness", false),
            ("Send the QRF invoice", "QRF", true),
            ("q r f", "QRF", false),
            ("Renew the credential", "Acme Portal", false),
            ("anything", "&", false),
        ] {
            assert_eq!(names_project(title, project), hit, "{title:?} / {project:?}");
        }
    }

    #[test]
    fn a_task_with_no_repo_is_routed_by_its_project_then_its_title() {
        let c = conn();
        let root = std::env::temp_dir().join(format!("cxtasks-route-{}", uuid::Uuid::new_v4()));
        let dir = |name: &str| {
            let path = root.join(name);
            std::fs::create_dir_all(&path).unwrap();
            path.to_string_lossy().to_string()
        };
        let (web, ios, globex) = (dir("acme"), dir("xcode/acme"), dir("globex"));
        db::projects::add_repo(&c, "Acme Portal", &web, true).unwrap();
        db::projects::add_repo(&c, "Acme Portal", &ios, false).unwrap();
        db::projects::add_repo(&c, "Globex", &globex, true).unwrap();
        db::projects::add_repo(&c, "Initech", &root.join("gone").to_string_lossy(), true).unwrap();
        db::projects::create(&c, "Errands", Default::default(), None).unwrap();
        let at = |title: &str, project: Option<&str>, body: Option<&str>| {
            let mut t = task(&c, None);
            t.title = title.into();
            t.project = project.map(str::to_string);
            t.body = body.map(str::to_string);
            t.repo_path = None;
            route(&c, &t).unwrap().repo_path
        };
        assert_eq!(at("Add memory to Acme Portal", None, None), Some(web.clone()));
        assert_eq!(at("Fix paste in the acme portal iOS app", None, None), Some(ios));
        assert_eq!(at("Fix paste", Some("Globex"), None), Some(globex.clone()));
        assert_eq!(at("Copy it from Acme Portal", Some("Globex"), None), Some(globex));
        // Nothing to go on, or too much: it stays in No project.
        assert_eq!(at("Renew the credential", None, Some("Acme Portal's key")), None);
        assert_eq!(at("Move Acme Portal and Globex off paid mail", None, None), None);
        assert_eq!(at("Errands: call Acme Portal", Some("Errands"), None), None);
        assert_eq!(at("Fix Initech", None, None), None, "a repo this machine doesn't have");

        let mut own = task(&c, None);
        own.title = "Acme Portal".into();
        own.repo_path = Some("/somewhere/else".into());
        assert_eq!(route(&c, &own).unwrap().repo_path.as_deref(), Some("/somewhere/else"));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_symlinked_repo_path_is_the_folder_t3_already_knows() {
        let root = std::env::temp_dir().join(format!("cxtasks-link-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(root.join("home/acme")).unwrap();
        std::os::unix::fs::symlink(root.join("home"), root.join("old-home")).unwrap();
        assert_eq!(real_folder(root.join("old-home/acme")), real_folder(root.join("home/acme")));
        assert!(real_folder(root.join("old-home/acme")).ends_with("home/acme"));
        assert_eq!(real_folder(root.join("gone")), root.join("gone"));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn an_existing_t3_project_is_not_a_failure_to_add_one() {
        assert!(already_a_project(
            "ERROR (#2): ProjectAlreadyExistsError: An active project already exists for '/r/acme'."
        ));
        assert!(!already_a_project("T3 Code isn't running."));
    }
    #[test]
    fn a_started_thread_is_read_from_json_or_a_bare_id() {
        assert_eq!(parse_started("{\"threadId\":\"th-1\",\"runId\":\"run-1\"}\n"),
                   Some(("th-1".into(), Some("run-1".into()))));
        assert_eq!(parse_started("Started.\nth-1\n\n"), Some(("th-1".into(), None)));
        assert_eq!(parse_started("{\"threadId\":\"th-1\"}"), Some(("th-1".into(), None)));
        assert_eq!(parse_started(" \n"), None);
    }

    #[test]
    fn a_send_that_timed_out_is_told_apart_from_one_that_failed() {
        let slow = {
            let mut c = Command::new("/bin/sleep");
            c.arg("5");
            run_capture(c, None, Duration::from_millis(50)).unwrap_err()
        };
        assert!(went_quiet(&slow), "{slow}");
        assert!(!went_quiet(&run_capture(Command::new("/usr/bin/false"), None, T3_TIMEOUT).unwrap_err()));
    }

    #[test]
    fn an_outside_thread_is_linked_to_its_task_once() {
        let c = conn();
        let t = task(&c, None);
        assert!(attach(&c, &t.id, "thread-1", Some("env")).unwrap());
        assert!(!attach(&c, &t.id, "thread-1", Some("env")).unwrap(), "every later prompt too");
        assert!(attach(&c, &t.id, "thread-2", Some("env")).unwrap());
        let runs = db::runs::list_for_task(&c, &t.id).unwrap();
        assert_eq!(runs.len(), 2);
        assert!(runs.iter().all(|r| r.mode == "foreground"
            && r.status == db::runs::FOREGROUND_STATUS
            && r.finished_at.is_some()));
        assert_eq!(runs[0].session_id.as_deref(), Some("t3:env/thread-2"));
        assert!(attach(&c, &t.id, "--json", Some("env")).is_err());
        assert!(!attach(&c, &t.id, "thread:delegated-task:1", Some("env")).unwrap());
        assert!(attach(&c, "T9999", "thread-1", Some("env")).is_err());
    }

    /// CXTasks' own launch puts the task in its prompt, and its row names the
    /// thread only after T3 answers. The hook can get there first.
    #[test]
    fn a_thread_cxtasks_is_still_opening_is_not_linked_twice() {
        let c = conn();
        register(&c, &crate::host::host_id(), "This Mac", true, true);
        let t = task(&c, None);
        let run = request(&c, &t.id, SessionTarget::T3).unwrap().run;
        assert!(!attach(&c, &t.id, "thread-1", Some("env")).unwrap());
        assert!(db::runs::claim_session(&c, &run.id, &crate::host::host_id()).unwrap());
        assert!(!attach(&c, &t.id, "thread-1", Some("env")).unwrap());
    }
}
