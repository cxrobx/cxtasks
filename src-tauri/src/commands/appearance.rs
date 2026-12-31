//! Keeps native chrome in step with the theme toggle (see `appearance_macos`), hopping to the main
//! thread (cxmail gotcha #20).

use tauri::AppHandle;

use crate::error::AppError;

/// Set native chrome to dark or light. Called by the frontend whenever the
/// theme changes, and once on hydrate so a persisted light theme is applied
/// even though the window booted dark.
#[tauri::command]
pub async fn set_native_appearance(app: AppHandle, dark: bool) -> Result<(), AppError> {
    #[cfg(target_os = "macos")]
    {
        // `run_on_main_thread` returns once queued, which is fine for a visual change. Mapped, not
        // `?`-d, because `error.rs` can't reference tauri.
        app.run_on_main_thread(move || {
            crate::appearance_macos::set_appearance(dark);
        })
        .map_err(|e| {
            AppError::General(format!("could not reach the main thread to set appearance: {e}"))
        })?;
    }

    #[cfg(not(target_os = "macos"))]
    {
        let _ = (app, dark);
    }

    Ok(())
}
