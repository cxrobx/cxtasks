//! Opening a dispatched session in Ghostty. This is the macOS-only part of dispatch.
//! There is no Linux counterpart and there should not be one: foreground dispatch means a human is
//! watching
//! the window, which is false on a headless host (invariant 12).

use std::path::{Path, PathBuf};
use std::process::Command;

use crate::dispatch::shell_quote;

/// Locate Ghostty.app.
pub fn find_ghostty_app() -> Option<PathBuf> {
    let p = PathBuf::from("/Applications/Ghostty.app");
    if p.exists() {
        return Some(p);
    }
    if let Some(home) = dirs::home_dir() {
        let user_p = home.join("Applications/Ghostty.app");
        if user_p.exists() {
            return Some(user_p);
        }
    }
    None
}

/// Ask an ALREADY-RUNNING Ghostty (1.3 AppleScript) for a new window running `launch_path`.
/// `Err(reason)` means fall back to `open -na`.
/// It is `new window` and not `new tab`: `new tab` answers `errAEEventNotHandled` in 1.3.1 even
/// with no arguments.
pub fn open_in_running_ghostty(repo: &Path, launch_path: &Path) -> Result<(), String> {
    let command = ghostty_command(launch_path);
    let output = Command::new("/usr/bin/osascript")
        .arg("-e")
        .arg("on run argv")
        // `is running` asks Launch Services, so it does not launch Ghostty. A cold start restores
        // saved windows, so it
        // belongs on the fallback, which passes `--window-save-state=never` and leaves one
        // instance later dispatches reuse.
        .arg("-e")
        .arg(
            r#"if application id "com.mitchellh.ghostty" is not running then error "Ghostty isn't running" number -128"#,
        )
        .arg("-e")
        .arg(r#"tell application id "com.mitchellh.ghostty""#)
        // `wait after command:false` deliberately MATCHES the fallback: the window closes when the
        // session ends.
        // A dispatch must not behave differently depending on which branch it took.
        .arg("-e")
        .arg(
            "new window with configuration {initial working directory:(item 1 of argv), \
             command:(item 2 of argv), wait after command:false}",
        )
        .arg("-e")
        .arg("end tell")
        .arg("-e")
        .arg("end run")
        // The paths travel as ARGUMENTS, never interpolated into the script source, because
        // AppleScript literals escape
        // nothing like a shell. They are quoted DIFFERENTLY and must stay so: the working
        // directory is applied directly, only the command reaches a shell.
        .arg(repo)
        .arg(&command)
        .output()
        .map_err(|e| format!("could not run osascript: {e}"))?;

    if output.status.success() {
        return Ok(());
    }
    let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
    Err(if stderr.is_empty() {
        format!("osascript exited {}", output.status)
    } else {
        stderr
    })
}

/// The `command` value for a Ghostty surface configuration must be **shell-quoted**: Ghostty runs
/// it through
/// bash, which word-splits it, and the scratch dir path has a space.
/// `initial working directory` is applied directly and must be passed RAW; quoting it breaks the
/// `cd`.
fn ghostty_command(launch_path: &Path) -> String {
    shell_quote(&launch_path.to_string_lossy())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::dispatch::shell_quote;
    use std::process::Command;

    /// Guards that a path passed to `osascript` as an ARGUMENT arrives byte-identical, against
    /// interpolating it with `format!`.
    /// An interpolated quote or backslash is a compile error that silently falls over to a second
    /// Ghostty instance.
    /// The script is inert, so the test opens no windows and needs no automation consent.
    #[test]
    fn osascript_arguments_arrive_verbatim_however_they_are_quoted() {
        for evil in [
            "/tmp/a\"b",
            "/tmp/a\\b",
            "/tmp/a'b",
            "/tmp/a b",
            "/tmp/say \"hi\" & quit",
        ] {
            let out = Command::new("/usr/bin/osascript")
                .arg("-e")
                .arg("on run argv")
                .arg("-e")
                .arg("return item 1 of argv")
                .arg("-e")
                .arg("end run")
                .arg(evil)
                .output()
                .expect("run osascript");
            assert!(out.status.success(), "osascript rejected {evil:?}");
            assert_eq!(
                String::from_utf8_lossy(&out.stdout).trim_end_matches('\n'),
                evil,
                "osascript altered {evil:?} — it is not being passed as an argument"
            );
        }
    }

    /// The launch script always sits under `~/Library/Application Support/…`, and unquoted the
    /// space makes the
    /// dispatch die with "Ghostty failed to launch the requested command". So the test uses the
    /// REAL location's shape.
    #[test]
    fn the_ghostty_command_is_one_word_after_the_shell_splits_it() {
        for path in [
            // The shape that actually broke.
            "/Users/x/Library/Application Support/com.cxtasks.app/claude-sessions/abc/launch.sh",
            "/tmp/no-spaces/launch.sh",
            "/tmp/it's got a quote/launch.sh",
        ] {
            let command = ghostty_command(Path::new(path));
            // Exactly how Ghostty runs it: through bash, which splits.
            let out = Command::new("/bin/bash")
                .arg("--noprofile")
                .arg("--norc")
                .arg("-c")
                .arg(format!("printf '%s\\n' {command}"))
                .output()
                .expect("run bash");
            assert!(out.status.success(), "bash rejected {command}");
            let words: Vec<_> = String::from_utf8_lossy(&out.stdout)
                .lines()
                .map(str::to_string)
                .collect();
            assert_eq!(
                words,
                vec![path.to_string()],
                "{path:?} did not survive the shell as a single argument"
            );
        }
    }
}
