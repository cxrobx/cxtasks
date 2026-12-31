//! Every shared on-disk location derives from one constant, since the app, `cxtasks-mcp` and
//! `cxtasks-runner` share state.
//! [`ENV_DATA_DIR`] overrides the **root**, never an individual path, so database, attachments and
//! sessions can't end up split across volumes.

use std::path::PathBuf;
use std::sync::OnceLock;

pub const BUNDLE_ID: &str = "com.cxtasks.app";

/// Moves the entire app-data root. See the module note.
pub const ENV_DATA_DIR: &str = "CXTASKS_DATA_DIR";

/// Pure on the env value so tests don't mutate process-global env (`app_data_dir` is memoized and
/// would race). An empty value reads as absent.
fn root_from(env_value: Option<std::ffi::OsString>) -> PathBuf {
    match env_value {
        Some(dir) if !dir.is_empty() => PathBuf::from(dir),
        _ => dirs::data_dir()
            .unwrap_or_else(|| PathBuf::from("."))
            .join(BUNDLE_ID),
    }
}

fn resolve_root() -> PathBuf {
    root_from(std::env::var_os(ENV_DATA_DIR))
}

/// Whether the root was overridden — the one thing [`log_dir`] needs to know.
fn root_is_overridden() -> bool {
    std::env::var_os(ENV_DATA_DIR).is_some_and(|v| !v.is_empty())
}

/// `~/Library/Application Support/com.cxtasks.app`, or [`ENV_DATA_DIR`]. **Memoized deliberately**,
/// so the database can't move mid-migration.
pub fn app_data_dir() -> PathBuf {
    static ROOT: OnceLock<PathBuf> = OnceLock::new();
    ROOT.get_or_init(resolve_root).clone()
}

pub fn db_path() -> PathBuf {
    app_data_dir().join("cxtasks.db")
}

/// A file rather than `app_meta`, because a bearer token must never enter a sync snapshot or intent
/// payload. `jev` creates it owner-only on Unix.
pub fn jev_api_key_path() -> PathBuf {
    app_data_dir().join("typesafe-api-key")
}

/// This machine's identity, as a file.
///
/// Under the data root like everything else, but see [`crate::host`] for why it
/// is a FILE and emphatically not a row in `app_meta`.
pub fn host_id_path() -> PathBuf {
    app_data_dir().join("host_id")
}

/// Unix socket the MCP/runner write live-refresh envelopes to.
pub fn socket_path() -> PathBuf {
    app_data_dir().join("ipc.sock")
}

/// Another of this app's binaries, beside the running one (invariant 8). The path may not exist;
/// callers must check (gotcha #5).
pub fn sibling_binary(name: &str) -> PathBuf {
    let exe = std::env::current_exe().unwrap_or_default();
    exe.parent().unwrap_or(std::path::Path::new(".")).join(name)
}

/// The helper inside the INSTALLED app bundle, because macOS attributes a notification to the
/// posting process's bundle and a `tauri dev` binary has none.
/// `/Applications` first, then per-user; `None` means never installed, and the caller falls back.
pub fn installed_binary(name: &str) -> Option<PathBuf> {
    let roots = [
        PathBuf::from("/Applications/CXTasks.app"),
        dirs::home_dir()?.join("Applications/CXTasks.app"),
    ];
    roots
        .into_iter()
        .map(|root| root.join("Contents/MacOS").join(name))
        .find(|p| p.exists())
}

/// Per-task scratch dirs for dispatched sessions.
pub fn sessions_dir() -> PathBuf {
    app_data_dir().join("claude-sessions")
}

/// Managed copies of images attached to task notes and comments. Keeping them
/// under app data means an attachment survives when the source file in
/// Downloads/Desktop is moved or deleted.
pub fn attachments_dir() -> PathBuf {
    app_data_dir().join("attachments")
}

/// Partial downloads, while they are still partial.
///
/// A subdirectory rather than a suffix, and that placement is the whole point:
/// [`crate::attachments::prune_orphaned_files`] walks `attachments_dir()` and
/// skips anything that is not a file, so a download in flight is structurally
/// invisible to it. A `.part` file sitting beside the finished ones would be
/// untracked — which is precisely what prune collects — and another process
/// starting up would delete it out from under the process writing it.
///
/// The leading dot keeps it out of the way of anything listing the directory
/// for images; the rename out of here into `attachments_dir()` is same-volume
/// and therefore atomic, which is what makes "the file exists" mean "the file
/// is complete".
pub fn attachments_incoming_dir() -> PathBuf {
    attachments_dir().join(ATTACHMENTS_INCOMING)
}

/// The subdirectory's name, so the two places that build the path agree.
pub const ATTACHMENTS_INCOMING: &str = ".incoming";

/// This machine's MCP servers, as `{ "name": "cmd args" }`. Beside the database (invariant 8) and
/// never in `sync::tables`, since a binary path means nothing elsewhere.
/// Absent is normal and grants nothing (see [`crate::mcp_registry`]).
pub fn mcp_servers_path() -> PathBuf {
    app_data_dir().join("mcp-servers.json")
}

/// Where `script:<name>` tripwires resolve. A task row carries only a NAME, never a path or
/// command.
/// The directory is trusted and runs unattended; `tripwire::script_path` refuses symlinks and
/// anything canonicalizing outside it.
pub fn tripwires_dir() -> PathBuf {
    app_data_dir().join("tripwires")
}

/// Names an alternative mirror store, for a container that mounts one.
pub const ENV_MIRRORS_DIR: &str = "CXTASKS_MIRRORS_DIR";

/// Bare mirrors of other machines' repos. Its own env var because on a remote host `/mirrors` is
/// mounted **read-only** while the data dir is writable; `git clone --shared` makes that work.
pub fn mirrors_dir() -> PathBuf {
    match std::env::var_os(ENV_MIRRORS_DIR) {
        Some(v) if !v.is_empty() => PathBuf::from(v),
        _ => app_data_dir().join("mirrors"),
    }
}

/// Working tree for one run. Per RUN, not per task, so two runs never share a directory. Under the
/// data dir because a container can always write there.
pub fn run_workspace(run_id: &str) -> PathBuf {
    let safe: String = run_id
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() || c == '-' { c } else { '-' })
        .collect();
    app_data_dir().join("runs").join(safe)
}

///  *Global kill switch for background runs**: the runner stops at its next tick while this file
/// *exists. A file so it can be tripped from a terminal mid-run.
/// `touch ~/Library/Application\ Support/com.cxtasks.app/STOP_BACKGROUND`
pub fn kill_switch_path() -> PathBuf {
    app_data_dir().join("STOP_BACKGROUND")
}

pub fn background_paused() -> bool {
    kill_switch_path().exists()
}

/// **Per-run cancel flag**: the runner stops that run at its next 250ms poll.
/// A file, not a DB column, because `process.rs` must stay free of DB access: a busy DB stalling
/// pipe draining would deadlock the child.
pub fn cancel_flag_path(run_id: &str) -> PathBuf {
    app_data_dir().join(format!("CANCEL_{run_id}"))
}

pub fn cancel_requested(run_id: &str) -> bool {
    cancel_flag_path(run_id).exists()
}

/// Ask for a run to stop. Writing the file IS the request — there is no
/// acknowledgement, because the runner may be mid-poll, on another machine's
/// idea of the clock, or already finished.
pub fn request_cancel(run_id: &str) -> std::io::Result<()> {
    if let Some(dir) = cancel_flag_path(run_id).parent() {
        std::fs::create_dir_all(dir)?;
    }
    std::fs::write(cancel_flag_path(run_id), b"")
}

/// Always called when a run ends, cancelled or not. A flag that outlives its
/// run is a landmine: run ids are unique, so it would never fire again, but it
/// would accumulate one file per cancellation forever.
pub fn clear_cancel(run_id: &str) {
    let _ = std::fs::remove_file(cancel_flag_path(run_id));
}

/// `~/Library/Logs/CXTasks`, which the LaunchAgent plist names literally. With [`ENV_DATA_DIR`]
/// set, logs move under the root.
pub fn log_dir() -> PathBuf {
    if root_is_overridden() {
        return app_data_dir().join("logs");
    }
    dirs::home_dir()
        .unwrap_or_else(|| PathBuf::from("/tmp"))
        .join("Library/Logs/CXTasks")
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Invariant 8: every shared path derives from one root, overridden or not.
    #[test]
    fn paths_share_one_parent() {
        let root = app_data_dir();
        for p in [
            db_path(),
            socket_path(),
            sessions_dir(),
            attachments_dir(),
            attachments_incoming_dir(),
            tripwires_dir(),
            kill_switch_path(),
            cancel_flag_path("some-run-id"),
        ] {
            assert!(p.starts_with(&root), "{p:?} escaped {root:?}");
        }
    }

    /// The default layout, only when the root isn't overridden. The `sqlite3` incantations in
    /// `.claude/rules/database.md` depend on it.
    #[test]
    fn the_default_root_is_the_bundle_id_under_application_support() {
        if std::env::var_os(ENV_DATA_DIR).is_some() {
            return; // an overridden root has no literal shape to assert
        }
        assert!(db_path().ends_with("com.cxtasks.app/cxtasks.db"));
        assert!(socket_path().ends_with("com.cxtasks.app/ipc.sock"));
    }

    /// The override moves the root, and therefore moves everything.
    ///
    /// Pure — `root_from` takes the value instead of reading it, so this does
    /// not touch process env and cannot race the rest of the suite.
    #[test]
    fn the_override_replaces_the_root_outright() {
        let overridden = root_from(Some("/var/lib/cxtasks".into()));
        assert_eq!(overridden, PathBuf::from("/var/lib/cxtasks"));
        assert!(
            !overridden.ends_with(BUNDLE_ID),
            "the override is the root itself, not a parent to hang {BUNDLE_ID} off"
        );
    }

    /// Empty equals absent: `CXTASKS_DATA_DIR=$UNSET` must not put the database in the working
    /// directory.
    #[test]
    fn an_empty_override_reads_as_absent_not_as_the_current_directory() {
        let default = root_from(None);
        assert_eq!(root_from(Some("".into())), default);
        assert!(default.ends_with(BUNDLE_ID));
    }

    /// A name not in the installed bundle must be `None`, so the notification router falls back to
    /// osascript instead of spawning a ghost (gotcha #34).
    #[test]
    fn an_absent_bundled_binary_reads_as_no_install() {
        assert!(installed_binary("cxtasks-not-a-real-binary").is_none());
    }
}
