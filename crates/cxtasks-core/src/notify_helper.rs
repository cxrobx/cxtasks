//! Banners from a non-app process. Only the bundle's main executable may use
//! `UNUserNotificationCenter` or it is terminated (gotcha #34), so helpers spawn `cxtasks
//! --notify`.
//! Just `std::process::Command`, so helpers still build for the container. The app posts directly
//! (`cxtasks_lib::notify_macos`).

use crate::notify::Notifier;

/// Ask the installed CXTasks.app to post on our behalf.
///
/// Returns whether it did. Moved here from `notify_macos` unchanged, including
/// the silenced streams and the reasoning for them.
pub fn delegate_to_installed_bundle(task_id: &str, title: &str, body: &str) -> bool {
    let Some(helper) = crate::paths::installed_binary("cxtasks") else {
        log::debug!("notify: no installed CXTasks.app to post through");
        return false;
    };
    match std::process::Command::new(&helper)
        // An unresolvable bundle makes `+currentNotificationCenter` raise and abort (gotcha #4),
        // so it runs in a throwaway child; only the exit status is needed, not the dump.
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .arg("--notify")
        .arg("--task-id")
        .arg(task_id)
        .arg("--title")
        .arg(title)
        .arg("--body")
        .arg(body)
        .status()
    {
        Ok(status) if status.success() => true,
        Ok(status) => {
            log::warn!("notify: {} --notify exited {status}", helper.display());
            false
        }
        Err(e) => {
            log::warn!("notify: could not run {} --notify: {e}", helper.display());
            false
        }
    }
}

/// Last resort when there is no installed bundle to delegate to.
#[cfg(target_os = "macos")]
pub fn via_osascript(title: &str, body: &str) {
    // AppleScript string literals escape only `\` and `"`.
    let esc = |s: &str| s.replace('\\', "\\\\").replace('"', "\\\"");
    let script = format!(
        "display notification \"{}\" with title \"{}\"",
        esc(&body.chars().take(240).collect::<String>()),
        esc(&title.chars().take(120).collect::<String>()),
    );
    match std::process::Command::new("/usr/bin/osascript")
        .arg("-e")
        .arg(&script)
        .output()
    {
        Ok(out) if out.status.success() => {}
        Ok(out) => log::warn!(
            "osascript notification failed: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        ),
        Err(e) => log::warn!("could not run osascript for notification: {e}"),
    }
}

/// The helper route, whole: delegate, then fall back.
pub fn post(task_id: &str, title: &str, body: &str) {
    if delegate_to_installed_bundle(task_id, title, body) {
        return;
    }
    #[cfg(target_os = "macos")]
    via_osascript(title, body);
    #[cfg(not(target_os = "macos"))]
    log::debug!("no installed bundle to notify through; dropping banner for {task_id}");
}

/// Install in a helper binary (`cxtasks-runner`, `cxtasks-mcp`). Silent on Linux, where nobody is
/// there to notify.
pub struct HelperNotifier;

impl Notifier for HelperNotifier {
    fn post(&self, task_id: &str, title: &str, body: &str) {
        post(task_id, title, body);
    }
}
