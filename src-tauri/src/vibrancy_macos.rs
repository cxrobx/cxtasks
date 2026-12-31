//! The FALLBACK blur, called only from `glass_macos::enable` when the private symbol is missing.
//! CSS `backdrop-filter` cannot blur what is behind the window; only an `NSVisualEffectView` can.
//! The frontend's `--alpha-*` tint is the other half, and `tauri.conf.json` must carry
//! `"transparent": true`.
//! Main-thread-only, so call it from `.setup()`, not a command.

#[cfg(target_os = "macos")]
use tauri::WebviewWindow;

/// Install the blur **once**, at setup: it follows the window's `NSAppearance`, and re-applying per
/// theme
/// change would stack a second effect view. Failure is logged, never fatal.
#[cfg(target_os = "macos")]
pub fn apply(window: &WebviewWindow) {
    use window_vibrancy::{apply_vibrancy, NSVisualEffectMaterial, NSVisualEffectState};

    // `Active`, because `FollowsWindowActiveState` turns flat grey when focus leaves, which is
    // when this board is glanced at.
    // Radius `None`: the NSWindow already clips, and a mismatched radius shows a hairline of
    // desktop at each corner.
    match apply_vibrancy(
        window,
        NSVisualEffectMaterial::UnderWindowBackground,
        Some(NSVisualEffectState::Active),
        None,
    ) {
        Ok(()) => log::info!("vibrancy: UnderWindowBackground applied"),
        Err(e) => log::warn!("vibrancy: not applied ({e}); window stays opaque"),
    }
}

