//! The webview's side of notification clicks: a click on a CLOSED app fires before React listens,
//! so the id waits in `notify_macos::PENDING_TASK`.

use crate::error::AppError;

/// Take the pending clicked task, or `None`. Called on mount (cold launch) and on
/// `open-task-from-notification`.
#[tauri::command]
pub async fn take_pending_notification_task() -> Result<Option<String>, AppError> {
    #[cfg(target_os = "macos")]
    {
        Ok(crate::notify_macos::take_pending_task())
    }

    #[cfg(not(target_os = "macos"))]
    {
        Ok(None)
    }
}
