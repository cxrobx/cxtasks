//! Blurs the desktop with `CGSSetWindowBackgroundBlurRadius`, since `NSVisualEffectView` is a
//! material whose blur cannot be dialled.
//! The symbol is private: resolve it with `dlsym`, never link it, and fall back to `vibrancy_macos`
//! when missing.
//! A raw CGS blur ignores Reduce transparency, so `set_state` refuses glass while it is on; it is
//! read live, not cached.
//! Every AppKit setter here is main-thread-only; callers outside `.setup()` must hop via
//! `run_on_main_thread`.

#![cfg(target_os = "macos")]

use std::ffi::{c_char, c_int, c_void};
use std::sync::{Mutex, OnceLock};

use objc2::runtime::AnyObject;
use objc2::{class, msg_send};
use objc2_foundation::NSString;
use tauri::{Emitter, Manager, WebviewWindow};

/// The blur radius range the frontend may ask for. The floor is not 0 (no blur means not enabling
/// glass);
/// clamping keeps a corrupt `localStorage` value from asking the WindowServer for something absurd.
pub const BLUR_MIN: u8 = 4;
pub const BLUR_MAX: u8 = 64;

/// `dlsym` handle meaning "search every loaded image", which is where the
/// WindowServer symbols live once AppKit has pulled SkyLight in.
const RTLD_DEFAULT: *mut c_void = -2isize as *mut c_void;

type CgsConnection = usize;
type SetBlurFn = unsafe extern "C" fn(CgsConnection, c_int, c_int) -> c_int;
type ConnectionFn = unsafe extern "C" fn() -> CgsConnection;

extern "C" {
    fn dlsym(handle: *mut c_void, symbol: *const c_char) -> *mut c_void;
}

/// Is the real blur available on this machine?
///
/// Public so `lib.rs` can decide at setup whether to install the fallback
/// material instead, rather than discovering it later and stacking both.
pub fn is_available() -> bool {
    set_blur_fn().is_some() && cgs_connection().is_some()
}

/// What the frontend last asked for, so a Reduce-Transparency flip is honoured without a round trip
/// to
/// a webview that might not be responsive.
#[derive(Clone, Copy)]
struct Desired {
    enabled: bool,
    radius: u8,
    base: (u8, u8, u8),
}

static DESIRED: Mutex<Option<Desired>> = Mutex::new(None);

/// Is **Accessibility → Display → Reduce transparency** on? Read fresh every time: caching it means
/// the
/// setting only applies after a relaunch.
pub fn reduce_transparency() -> bool {
    unsafe {
        let workspace: *mut AnyObject = msg_send![class!(NSWorkspace), sharedWorkspace];
        if workspace.is_null() {
            return false;
        }
        msg_send![workspace, accessibilityDisplayShouldReduceTransparency]
    }
}

/// `DESIRED` is the preference and survives a Reduce-Transparency flip, so turning the setting off
/// restores the user's glass.
pub fn set_state(window: &WebviewWindow, enabled: bool, radius: u8, r: u8, g: u8, b: u8) {
    if let Ok(mut slot) = DESIRED.lock() {
        *slot = Some(Desired { enabled, radius, base: (r, g, b) });
    }
    apply_desired(window);
}

/// Re-apply the stored preference against the current accessibility setting.
/// Called by the observer, and safe before any preference has been stored —
/// a window with nothing requested yet keeps the opaque launch background.
pub fn refresh(window: &WebviewWindow) {
    apply_desired(window);
}

fn apply_desired(window: &WebviewWindow) {
    let Some(desired) = DESIRED.lock().ok().and_then(|slot| *slot) else {
        return;
    };
    let (r, g, b) = desired.base;
    if desired.enabled && !reduce_transparency() {
        enable(window, desired.radius);
    } else {
        disable(window, r, g, b);
    }
}

/// Deliberately **not** called from `.setup()`: before first paint a clear window shows bare
/// wallpaper.
/// The frontend calls this once it has painted, when the saved theme and transparency are known.
fn enable(window: &WebviewWindow, radius: u8) {
    let Some(ns_window) = ns_window(window) else {
        log::warn!("glass: no NSWindow; leaving the window opaque");
        return;
    };

    if !is_available() {
        // Fall back to the material: with no blur at all, a window at `--alpha-pane: 0.25` is
        // unreadable.
        log::warn!("glass: CGS blur unavailable; falling back to NSVisualEffectView");
        crate::vibrancy_macos::apply(window);
        return;
    }

    unsafe {
        let _: () = msg_send![ns_window, setOpaque: false];

        // Alpha 0.01, not 0: a fully clear background with a shadow makes AppKit cut a hairline
        // notch of desktop
        // across each rounded corner.
        let clear: *mut AnyObject = msg_send![class!(NSColor), clearColor];
        let nearly_clear: *mut AnyObject = msg_send![clear, colorWithAlphaComponent: 0.01f64];
        let _: () = msg_send![ns_window, setBackgroundColor: nearly_clear];

        // AppKit caches the shadow path against the window's opaqueness, so without the invalidate
        // the corners
        // keep a misaligned opaque shadow.
        let _: () = msg_send![ns_window, setHasShadow: true];
        let _: () = msg_send![ns_window, invalidateShadow];
    }

    apply_radius(window, radius.clamp(BLUR_MIN, BLUR_MAX));
}

/// Put the window back to an opaque pane and drop the blur. Set the radius to 0 *before* going
/// opaque,
/// or one frame shows a grey halo outside the window.
fn disable(window: &WebviewWindow, r: u8, g: u8, b: u8) {
    apply_radius(window, 0);
    set_launch_background(window, r, g, b);
}

/// Paint the window opaque with no blur (the launch state). The caller supplies the colour because
/// only the
/// frontend knows the saved theme.
pub fn set_launch_background(window: &WebviewWindow, r: u8, g: u8, b: u8) {
    let Some(ns_window) = ns_window(window) else {
        return;
    };
    unsafe {
        let color: *mut AnyObject = msg_send![
            class!(NSColor),
            colorWithRed: f64::from(r) / 255.0,
            green: f64::from(g) / 255.0,
            blue: f64::from(b) / 255.0,
            alpha: 1.0f64,
        ];
        let _: () = msg_send![ns_window, setOpaque: true];
        let _: () = msg_send![ns_window, setBackgroundColor: color];
    }
}

/// Change the blur radius, clamped, without re-running window setup (the slider drives it
/// continuously).
/// Also updates the stored preference, or a Reduce-Transparency flip restores a stale radius.
/// Applies nothing while the setting is on: blur behind an opaque window causes a grey halo.
pub fn set_radius(window: &WebviewWindow, radius: u8) {
    let radius = radius.clamp(BLUR_MIN, BLUR_MAX);
    let mut glass_on = false;
    if let Ok(mut slot) = DESIRED.lock() {
        if let Some(desired) = slot.as_mut() {
            desired.radius = radius;
            glass_on = desired.enabled;
        }
    }
    if glass_on && !reduce_transparency() {
        apply_radius(window, radius);
    }
}

/// The raw call. Takes an unclamped radius so `disable` can pass 0, which is
/// the one value outside the public range that is meaningful: it removes the
/// blur region entirely rather than shrinking it.
fn apply_radius(window: &WebviewWindow, radius: u8) {
    let (Some(set_blur), Some(connection)) = (set_blur_fn(), cgs_connection()) else {
        return;
    };
    let Some(ns_window) = ns_window(window) else {
        return;
    };
    // The window number is only assigned once the window is ordered in. A never-shown window
    // reports 0 or negative,
    // which would blur some other window or nothing.
    let number: isize = unsafe { msg_send![ns_window, windowNumber] };
    if number <= 0 {
        log::warn!("glass: window not yet on screen (number {number}); blur skipped");
        return;
    }
    unsafe {
        set_blur(connection, number as c_int, c_int::from(radius));
    }
}

/// Resolve the `NSWindow` behind a Tauri window.
///
/// `ns_window()` hands back a `*mut c_void` that is only null if the window is
/// gone, which can genuinely happen if this races a close.
fn ns_window(window: &WebviewWindow) -> Option<*mut AnyObject> {
    let ptr = window.ns_window().ok()?;
    (!ptr.is_null()).then(|| ptr.cast())
}

fn set_blur_fn() -> Option<SetBlurFn> {
    static FN: OnceLock<Option<SetBlurFn>> = OnceLock::new();
    *FN.get_or_init(|| dlsym_fn(b"CGSSetWindowBackgroundBlurRadius\0"))
}

/// Two names because the symbol was renamed across OS versions. Cache the function pointer, not the
/// value:
/// the connection id is per-thread on the `DefaultConnectionForThread` variant.
fn cgs_connection() -> Option<CgsConnection> {
    static FN: OnceLock<Option<ConnectionFn>> = OnceLock::new();
    let function = (*FN.get_or_init(|| {
        dlsym_fn(b"CGSDefaultConnectionForThread\0").or_else(|| dlsym_fn(b"CGSMainConnectionID\0"))
    }))?;
    let connection = unsafe { function() };
    (connection != 0).then_some(connection)
}

/// `transmute_copy` because the compiler cannot prove the generic `T` is pointer-sized; every
/// instantiation
/// here is an `extern "C" fn`.
fn dlsym_fn<T>(symbol: &[u8]) -> Option<T> {
    unsafe {
        let ptr = dlsym(RTLD_DEFAULT, symbol.as_ptr().cast());
        if ptr.is_null() {
            None
        } else {
            Some(std::mem::transmute_copy(&ptr))
        }
    }
}

/// Resolve the main window and hand it to `f`. Separated so `lib.rs` and the
/// command layer stay one-liners and neither repeats the label.
pub fn with_main<F: FnOnce(&WebviewWindow)>(app: &tauri::AppHandle, f: F) {
    match app.get_webview_window("main") {
        Some(window) => f(&window),
        // The label comes from `tauri.conf.json`, which does not set one — so
        // it is Tauri's default, "main". If that ever changes this warns rather
        // than silently shipping an unblurred window.
        None => log::warn!("glass: no window labelled \"main\"; skipping"),
    }
}

/// Registered once and never torn down. The block is deliberately leaked: a dropped `RcBlock`
/// leaves a
/// dangling pointer that crashes at the first flip. `queue: nil` keeps it on the main thread, where
/// the setters must run.
pub fn install_accessibility_observer(app: &tauri::AppHandle) {
    let handle = app.clone();
    let block = block2::RcBlock::new(move |_note: *mut AnyObject| {
        // Logged because this is the only externally-triggered path in the
        // module, so without a line here "the observer never fired" and "the
        // observer fired and did nothing" look identical from the outside.
        log::info!("glass: reduce transparency -> {}", reduce_transparency());
        with_main(&handle, refresh);
        // The panes carry their own alpha, so the frontend must be told or they stay translucent
        // over an opaque window.
        // Fire-and-forget: the native half has already applied.
        let _ = handle.emit("reduce-transparency-changed", reduce_transparency());
    });

    unsafe {
        let workspace: *mut AnyObject = msg_send![class!(NSWorkspace), sharedWorkspace];
        if workspace.is_null() {
            log::warn!("glass: no NSWorkspace; Reduce Transparency will need a relaunch");
            return;
        }
        let center: *mut AnyObject = msg_send![workspace, notificationCenter];
        let name = NSString::from_str("NSWorkspaceAccessibilityDisplayOptionsDidChangeNotification");
        let null = std::ptr::null_mut::<AnyObject>();
        let _token: *mut AnyObject = msg_send![
            center,
            addObserverForName: &*name,
            object: null,
            queue: null,
            usingBlock: &*block,
        ];
    }

    // See the doc comment: the notification centre holds this by pointer.
    std::mem::forget(block);
    log::info!(
        "glass: watching Reduce Transparency (currently {})",
        if reduce_transparency() { "on" } else { "off" }
    );
}
