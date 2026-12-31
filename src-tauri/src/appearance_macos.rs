//! Pins native chrome (`NSMenu`, `<select>`, sheets, title bar) to the UI's theme, since AppKit
//! otherwise follows the *system* setting.
//!  *Main thread only** (cxmail gotcha #20): `.setup()` is fine; a `#[tauri::command]` must hop via
//! *`AppHandle::run_on_main_thread`.

use objc2::rc::Retained;
use objc2::runtime::AnyObject;
use objc2::{class, msg_send};
use objc2_foundation::NSString;

/// Pin the app to the dark or light system appearance.
///
/// Safe to call before any window exists; AppKit applies the appearance to
/// windows created later. Must be called on the main thread.
pub fn set_appearance(dark: bool) {
    // The two documented `NSAppearanceName` constants. Passing an unknown name
    // to `appearanceNamed:` returns nil rather than raising, which the null
    // check below turns into a warning instead of a process abort.
    let name = if dark {
        "NSAppearanceNameDarkAqua"
    } else {
        "NSAppearanceNameAqua"
    };

    // Keep the ObjC surface small: an uncaught ObjC exception aborts the process.
    unsafe {
        let ns_app: *mut AnyObject = msg_send![class!(NSApplication), sharedApplication];
        if ns_app.is_null() {
            log::warn!("appearance: NSApplication unavailable; leaving system appearance");
            return;
        }
        let ns_name = NSString::from_str(name);
        let appearance: *mut AnyObject = msg_send![class!(NSAppearance), appearanceNamed: &*ns_name];
        if appearance.is_null() {
            log::warn!("appearance: {name} not found");
            return;
        }
        let _: () = msg_send![ns_app, setAppearance: appearance];

        // Read it back so the log says what actually took effect rather than
        // what we asked for.
        let effective: *mut AnyObject = msg_send![ns_app, effectiveAppearance];
        if !effective.is_null() {
            let n: Retained<NSString> = msg_send![effective, name];
            log::info!("appearance: native chrome pinned to {n}");
        }
    }
}
