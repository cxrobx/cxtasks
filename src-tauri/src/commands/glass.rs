//! Desktop blur: `set_window_glass` is on/off state, `set_blur_radius` the slider amount. Both hop
//! to the main thread (cxmail gotcha #20).

use tauri::AppHandle;

use crate::error::AppError;

/// Glass on (with radius) or off (opaque base colour). RGB is required even when enabling, so the
/// colour is always the frontend's.
#[tauri::command]
pub async fn set_window_glass(
    app: AppHandle,
    enabled: bool,
    radius: u8,
    r: u8,
    g: u8,
    b: u8,
) -> Result<(), AppError> {
    #[cfg(target_os = "macos")]
    {
        // Cloned for the closure: `run_on_main_thread` is called ON `app`, so
        // moving the same handle inside would borrow it and move it at once.
        let handle = app.clone();
        app.run_on_main_thread(move || {
            crate::glass_macos::with_main(&handle, |window| {
                crate::glass_macos::set_state(window, enabled, radius, r, g, b);
            });
        })
        .map_err(|e| {
            AppError::General(format!("could not reach the main thread to set glass: {e}"))
        })?;
    }

    #[cfg(not(target_os = "macos"))]
    {
        let _ = (app, enabled, radius, r, g, b);
    }

    Ok(())
}

/// Change blur radius only; a harmless no-op when glass is off.
#[tauri::command]
pub async fn set_blur_radius(app: AppHandle, radius: u8) -> Result<(), AppError> {
    #[cfg(target_os = "macos")]
    {
        let handle = app.clone();
        app.run_on_main_thread(move || {
            crate::glass_macos::with_main(&handle, |window| {
                crate::glass_macos::set_radius(window, radius);
            });
        })
        .map_err(|e| {
            AppError::General(format!("could not reach the main thread to set blur: {e}"))
        })?;
    }

    #[cfg(not(target_os = "macos"))]
    {
        let _ = (app, radius);
    }

    Ok(())
}

/// Reduce Transparency state, so the CSS tint matches on first paint; later changes arrive as
/// `reduce-transparency-changed`.
#[tauri::command]
pub async fn get_reduce_transparency() -> Result<bool, AppError> {
    #[cfg(target_os = "macos")]
    {
        return Ok(crate::glass_macos::reduce_transparency());
    }
    #[cfg(not(target_os = "macos"))]
    {
        Ok(false)
    }
}
