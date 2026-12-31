//! Cross-process bridge so the GUI live-refreshes: one JSON [`Envelope`] line over a Unix socket,
//! re-emitted as `mcp-activity`.
//! Sender failures are swallowed: the task is already in SQLite, so a missing update must NEVER
//! become a tool error.
//! Access control is same-user file perms. The payload is identifiers only, a *hint to re-fetch*,
//! never trusted content.

use std::time::Duration;

use serde::{Deserialize, Serialize};
use tokio::io::AsyncWriteExt;
use tokio::net::UnixStream;

pub use crate::paths::socket_path;

/// One notification. A *hint to re-fetch from the DB*, never trusted content.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Envelope {
    /// Schema version. Bump when the shape changes so readers can branch on it.
    pub v: u32,
    /// `"task-created" | "task-updated" | "task-completed" | "task-deleted" |
    /// "run-started" | "run-progress" | "run-finished" |
    /// "project-updated"`.
    pub kind: String,
    /// The affected task. Empty for app-wide refresh hints — `"project-updated"`
    /// always sends it empty, so the board refreshes without flashing a row.
    pub task_id: String,
    /// Originating tool or subsystem, for debugging and toast text.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool: Option<String>,
    /// `run-*` kinds only.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub run_id: Option<String>,
    /// Human-readable one-liner the app may surface as a toast.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub summary: Option<String>,
}

impl Envelope {
    pub fn new(kind: &str, task_id: &str) -> Self {
        Self {
            v: 1,
            kind: kind.to_string(),
            task_id: task_id.to_string(),
            tool: None,
            run_id: None,
            summary: None,
        }
    }

    pub fn with_tool(mut self, tool: &str) -> Self {
        self.tool = Some(tool.to_string());
        self
    }

    pub fn with_run_id(mut self, run_id: &str) -> Self {
        self.run_id = Some(run_id.to_string());
        self
    }

    pub fn with_summary(mut self, summary: &str) -> Self {
        self.summary = Some(summary.to_string());
        self
    }
}

/// Writes one [`Envelope`] line, best-effort. The 500 ms timeout covers a stale socket with nothing
/// accepting.
pub async fn notify(env: &Envelope) {
    let _ = notify_delivered(env).await;
}

/// Like [`notify`], but reports whether a running app received it: if so the app posts the banner,
/// else the runner does.
pub async fn notify_delivered(env: &Envelope) -> bool {
    // A test binary must never reach the developer's running app: `socket_path()` is the REAL
    // socket unless `CXTASKS_DATA_DIR` is set. Guarded here because the env is racy under parallel
    // tests.
    if cfg!(test) {
        log::debug!("bridge: test build, not delivering {} to a live app", env.kind);
        return false;
    }
    let path = socket_path();

    let mut payload = match serde_json::to_vec(env) {
        Ok(v) => v,
        Err(e) => {
            log::debug!("bridge: serialize failed: {e}");
            return false;
        }
    };
    payload.push(b'\n');

    let mut stream =
        match tokio::time::timeout(Duration::from_millis(500), UnixStream::connect(&path)).await {
            Ok(Ok(s)) => s,
            Ok(Err(e)) => {
                log::debug!("bridge: connect {} failed (app not running?): {e}", path.display());
                return false;
            }
            Err(_) => {
                log::debug!("bridge: connect {} timed out", path.display());
                return false;
            }
        };

    if let Err(e) = stream.write_all(&payload).await {
        log::warn!("bridge: write to app failed after connect: {e}");
        return false;
    }
    if let Err(e) = stream.flush().await {
        log::warn!("bridge: flush to app failed after connect: {e}");
        return false;
    }
    log::info!(
        "bridge: delivered {} (tool={:?}, task={}) to app",
        env.kind,
        env.tool,
        env.task_id
    );
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn envelope_roundtrip() {
        let env = Envelope::new("task-created", "abc-123")
            .with_tool("file_task")
            .with_summary("fix the intake webhook retry");
        let bytes = serde_json::to_vec(&env).unwrap();
        let parsed: Envelope = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(env, parsed);
    }

    #[test]
    fn envelope_minimal_skips_optional_fields() {
        let env = Envelope::new("task-updated", "id");
        let json = serde_json::to_string(&env).unwrap();
        assert!(!json.contains("\"tool\""), "{json}");
        assert!(!json.contains("run_id"), "{json}");
        assert!(!json.contains("summary"), "{json}");
        assert_eq!(serde_json::from_str::<Envelope>(&json).unwrap().v, 1);
    }

    #[test]
    fn envelope_tolerates_trailing_newline() {
        let env = Envelope::new("task-created", "a");
        let mut bytes = serde_json::to_vec(&env).unwrap();
        bytes.push(b'\n');
        assert_eq!(serde_json::from_slice::<Envelope>(&bytes).unwrap(), env);
    }

    #[test]
    fn envelope_ignores_unknown_fields_forward_compat() {
        let json = r#"{"v":2,"kind":"task-created","task_id":"a","future_field":true}"#;
        let parsed: Envelope = serde_json::from_str(json).unwrap();
        assert_eq!(parsed.v, 2);
        assert_eq!(parsed.task_id, "a");
    }

    #[tokio::test]
    async fn notify_is_silent_when_no_app_is_listening() {
        // Must not panic or hang; the tool result is untouched by a dead socket.
        notify(&Envelope::new("task-created", "nobody-home")).await;
    }
}
