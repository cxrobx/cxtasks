//! Native macOS notifications via UNUserNotificationCenter; a click raises the app and reveals the
//! `task_id`
//! (see [`open_task`]). `init` is optional: the runner has no Tauri handle, and posting works
//! without click routing.

use objc2::rc::Retained;
use objc2::runtime::{AnyClass, AnyObject, Bool, Sel};
use objc2::{class, msg_send, sel};
use objc2_foundation::NSString;
use std::sync::{Mutex, OnceLock};

// Raw ObjC runtime FFI for class creation (bypasses MethodImplementation bounds).
extern "C" {
    fn objc_allocateClassPair(
        superclass: *const AnyClass,
        name: *const std::ffi::c_char,
        extra_bytes: usize,
    ) -> *mut AnyClass;
    fn objc_registerClassPair(cls: *mut AnyClass);
    fn class_addMethod(
        cls: *mut AnyClass,
        sel: Sel,
        imp: *const std::ffi::c_void,
        types: *const std::ffi::c_char,
    ) -> Bool;
    fn class_addProtocol(cls: *mut AnyClass, protocol: *const std::ffi::c_void) -> Bool;
    fn objc_getProtocol(name: *const std::ffi::c_char) -> *const std::ffi::c_void;
}

static APP_HANDLE: OnceLock<tauri::AppHandle> = OnceLock::new();

/// Category carrying the "Open in Claude" button on a task notification.
///
/// A notification shows action buttons only when its `categoryIdentifier`
/// names a category that has been REGISTERED with the notification centre; an
/// unregistered one renders as a plain banner with nothing logged anywhere. So
/// the identifier is set in two places that must agree — here, when
/// registering, and on every posted notification.
const TASK_CATEGORY: &str = "cxtasks.task";
/// Deliberately one action: macOS shows a lone action as a button and hides later ones behind
/// "Options".
const ACTION_OPEN_IN_CLAUDE: &str = "cxtasks.open-in-claude";

/// The task a notification click asked for. On a cold launch the click arrives before React calls
/// `listen()`,
/// so the id is parked here and drained on mount via `take_pending_notification_task`.
/// The event is kept for a running app; `take` empties the slot so the task is never revealed
/// twice.
static PENDING_TASK: Mutex<Option<String>> = Mutex::new(None);

/// Collect and clear the task a notification click asked to open. A poisoned lock counts as empty,
/// because this is a startup path.
pub fn take_pending_task() -> Option<String> {
    PENDING_TASK.lock().ok().and_then(|mut slot| slot.take())
}

/// Park the clicked task for whichever route collects it first.
///
/// Last click wins: only one task can be on screen, so a second click arriving
/// before the frontend has drained the first is a change of mind, not a queue.
fn park_pending_task(task_id: &str) {
    if let Ok(mut slot) = PENDING_TASK.lock() {
        *slot = Some(task_id.to_string());
    }
}

/// Raise the app and hand the frontend the task. Order matters: `set_focus` is a no-op while
/// minimized or hidden,
/// so call `unminimize`, `AppHandle::show` and `Window::show` first.
/// The id goes into [`PENDING_TASK`] and the event is a bare ping, so no stale id stays parked.
pub(crate) fn open_task(task_id: &str) {
    park_pending_task(task_id);

    let Some(app) = APP_HANDLE.get() else {
        // No handle means `init` never ran, which means this delegate was never
        // installed and we cannot be here. Logged rather than ignored because
        // if it ever does happen, the click vanishing is the only symptom.
        log::warn!("notification click for {task_id} had no app handle to focus");
        return;
    };

    use tauri::{Emitter, Manager};
    // App-wide unhide first: while the app is hidden, its windows are not
    // considered visible and every per-window call below is a no-op.
    let _ = app.show();
    if let Some(window) = app.get_webview_window("main") {
        let _ = window.unminimize();
        let _ = window.show();
        let _ = window.set_focus();
    }
    let _ = app.emit("open-task-from-notification", ());
}

/// Hand the task straight to a Claude session in Ghostty, from the banner.
///
/// The same `dispatch_foreground` the "Open in Claude" button in the app runs,
/// so the seed prompt, the run row and the move to `in_progress` are identical
/// whichever surface started it — a second implementation here would drift
/// within a month.
///
/// The window is deliberately NOT raised. The user asked for a terminal, and
/// the session opens in Ghostty; pulling CXTasks to the front would put the
/// wrong app over the one they are about to work in.
fn open_in_claude(task_id: &str) {
    let Some(app) = APP_HANDLE.get() else {
        // Only the app process registers this delegate, so there is no route
        // that reaches here without a handle. Logged rather than ignored: if it
        // ever does happen, the click vanishing is the only symptom.
        log::warn!("Open in Claude for {task_id} had no app handle to dispatch with");
        return;
    };
    let app = app.clone();
    let task_id = task_id.to_string();
    // This callback runs on the MAIN thread, and dispatch takes the database
    // mutex, writes a scratch dir and spawns Ghostty over AppleScript. Doing
    // that inline stalls the UI for as long as all of it takes.
    tauri::async_runtime::spawn(async move {
        use tauri::Manager;
        let state = app.state::<crate::AppState>();
        match crate::commands::dispatch::dispatch_foreground(state, task_id.clone()).await {
            Ok(result) => log::info!(
                "Open in Claude from notification landed in {} (run {})",
                result.repo_path,
                result.run_id
            ),
            Err(e) => {
                // The banner is already gone, so report the error as another banner on the same
                // task; its button is the retry.
                log::warn!("Open in Claude from notification failed: {e}");
                show_notification(&task_id, "Open in Claude failed", &e.to_string());
            }
        }
    });
}

/// True when running inside a `.app` bundle. Outside one, `+currentNotificationCenter` raises an
/// NSException
/// that aborts the process, and `catch_unwind` does not help.
fn inside_app_bundle() -> bool {
    std::env::current_exe()
        .map(|p| p.to_string_lossy().contains(".app/Contents/MacOS/"))
        .unwrap_or(false)
}


/// Register the delegate and request authorization. Call once from the Tauri
/// app's setup. The runner does NOT call this — it only posts.
///
/// **No-ops outside an app bundle.** `npx tauri dev` runs the bare binary at
/// `target/debug/cxtasks`, not a `.app`, so `+currentNotificationCenter`
/// raises `NSInternalInconsistencyException: bundleProxyForCurrentProcess is
/// nil` — which, being an uncaught ObjC exception, terminates the whole app at
/// startup rather than failing the notification. Dev builds fall through to
/// the osascript path in `show_notification`, so reminders still appear;
/// only click-to-open-task needs the bundle.
pub fn init(app: &tauri::AppHandle) {
    let _ = APP_HANDLE.set(app.clone());

    if !inside_app_bundle() {
        log::info!(
            "notify_macos: not running from an .app bundle — skipping \
             UNUserNotificationCenter setup; notifications will use osascript"
        );
        return;
    }

    unsafe {
        let cls = register_delegate_class();
        let delegate: Retained<AnyObject> = msg_send![cls, new];

        let center: Retained<AnyObject> =
            msg_send![class!(UNUserNotificationCenter), currentNotificationCenter];
        let _: () = msg_send![&*center, setDelegate: &*delegate];

        // Leak the delegate so it lives for the app's lifetime.
        std::mem::forget(delegate);

        register_notification_categories(&center);

        // UNAuthorizationOptions: badge 1<<0, sound 1<<1, alert 1<<2.
        let options: usize = 0x04 | 0x02 | 0x01;
        // Log the answer. Without this, "notifications don't work" is
        // indistinguishable from "the user never granted permission" — the
        // same diagnostic lesson as cxmail gotcha #27.
        let block = block2::RcBlock::new(move |granted: Bool, _error: *const AnyObject| {
            // Publish the answer for `ensure_authorized`, so the posting path
            // in this process never has to ask a second time.
            let _ = AUTHORIZED.set(granted.as_bool());
            if granted.as_bool() {
                log::info!("notify_macos: notification authorization GRANTED");
            } else {
                log::warn!(
                    "notify_macos: notification authorization DENIED — banners will not \
                     appear. Re-enable in System Settings › Notifications › CXTasks."
                );
            }
        });
        let _: () = msg_send![
            &*center,
            requestAuthorizationWithOptions: options,
            completionHandler: &*block
        ];
    }
}

/// Register the one category CXTasks uses: a task notification carrying an
/// "Open in Claude" button.
///
/// **Every process that POSTS registers it**, not just the app. A banner from a
/// background run is posted by a second process borrowing the bundle
/// (`cxtasks --notify`, see [`show_notification`]), and a category the posting
/// process has not registered gives a button-less banner — which is precisely
/// the notification where the button is worth the most, because the app was
/// closed. Registering the same single category from either process is safe:
/// `setNotificationCategories:` REPLACES the set rather than adding to it, so
/// two registrars are only a problem when they disagree about its contents.
///
/// No `.foreground` option on the action: the point of the handoff is landing
/// in Ghostty, not raising CXTasks.
unsafe fn register_notification_categories(center: &AnyObject) {
    let action_id = NSString::from_str(ACTION_OPEN_IN_CLAUDE);
    let action_title = NSString::from_str("Open in Claude");
    let action: Retained<AnyObject> = msg_send![
        class!(UNNotificationAction),
        actionWithIdentifier: &*action_id,
        title: &*action_title,
        options: 0usize
    ];

    let actions: Retained<AnyObject> = msg_send![class!(NSMutableArray), new];
    let _: () = msg_send![&*actions, addObject: &*action];
    let intents: Retained<AnyObject> = msg_send![class!(NSMutableArray), new];

    let category_id = NSString::from_str(TASK_CATEGORY);
    let category: Retained<AnyObject> = msg_send![
        class!(UNNotificationCategory),
        categoryWithIdentifier: &*category_id,
        actions: &*actions,
        intentIdentifiers: &*intents,
        options: 0usize
    ];

    let category_array: Retained<AnyObject> = msg_send![class!(NSMutableArray), new];
    let _: () = msg_send![&*category_array, addObject: &*category];
    let categories: Retained<AnyObject> = msg_send![class!(NSSet), setWithArray: &*category_array];
    let _: () = msg_send![center, setNotificationCategories: &*categories];
}

/// Register the categories and WAIT: `--notify` posts and exits immediately, and
/// `setNotificationCategories:`
/// has no acknowledgement, so reading the set back confirms it. Best-effort, bounded to one second.
fn register_categories_and_flush() {
    unsafe {
        let center: Retained<AnyObject> =
            msg_send![class!(UNUserNotificationCenter), currentNotificationCenter];
        register_notification_categories(&center);

        let (tx, rx) = std::sync::mpsc::channel::<()>();
        let block = block2::RcBlock::new(move |_categories: *const AnyObject| {
            let _ = tx.send(());
        });
        let _: () = msg_send![
            &*center,
            getNotificationCategoriesWithCompletionHandler: &*block
        ];
        if rx.recv_timeout(std::time::Duration::from_secs(1)).is_err() {
            log::warn!(
                "notify_macos: the notification daemon did not confirm the category \
                 registration; the banner may arrive without its button"
            );
        }
    }
}

/// Whether this PROCESS has been cleared to post. See [`ensure_authorized`].
static AUTHORIZED: OnceLock<bool> = OnceLock::new();

/// Ask for notification permission and WAIT, once per process: **authorization is per-process**,
/// and without
/// this `addNotificationRequest` fails with `UNErrorDomain error 1`.
/// Don't share it with [`init`]: that runs on the main thread, where waiting on the system dialog
/// would freeze the window.
fn ensure_authorized() -> bool {
    *AUTHORIZED.get_or_init(|| unsafe {
        let center: Retained<AnyObject> =
            msg_send![class!(UNUserNotificationCenter), currentNotificationCenter];
        let (tx, rx) = std::sync::mpsc::channel::<bool>();
        // Same bits as `init`: alert | sound | badge.
        let options: usize = 0x04 | 0x02 | 0x01;
        let block = block2::RcBlock::new(move |granted: Bool, _error: *const AnyObject| {
            let _ = tx.send(granted.as_bool());
        });
        let _: () = msg_send![
            &*center,
            requestAuthorizationWithOptions: options,
            completionHandler: &*block
        ];
        match rx.recv_timeout(std::time::Duration::from_secs(5)) {
            Ok(granted) => granted,
            Err(_) => {
                // A timeout is an unanswered dialog, not a denial, but posting would fail anyway.
                // Log it so it isn't a silent drop.
                log::warn!("notify_macos: no answer to the authorization request within 5s");
                false
            }
        }
    })
}

/// Post under the CXTasks name and icon. macOS brands a banner with the posting process's bundle,
/// so:
/// the app posts via `UNUserNotificationCenter`; anyone else runs the installed app with
/// `--notify`; with no install, `osascript`.
/// A click on a banner raised by a dev build activates the INSTALLED app.
pub fn show_notification(task_id: &str, title: &str, body: &str) {
    if is_the_running_app() {
        show_notification_bundled(task_id, title, body, None);
    } else {
        // The helper route lives in `cxtasks_core::notify_helper` so helper binaries can post
        // while building for Linux.
        cxtasks_core::notify_helper::post(task_id, title, body);
    }
}

/// True only in the CXTasks window process ([`init`] ran). A path check cannot tell, since the
/// runner lives in
/// the same `Contents/MacOS`, and only a registered GUI app can safely post.
fn is_the_running_app() -> bool {
    APP_HANDLE.get().is_some() && inside_app_bundle()
}

/// Post via `UNUserNotificationCenter` and wait for the completion handler, so `--notify` does not
/// exit early.
/// False after 3s (caller falls back to osascript) or outside a bundle, where posting would
/// terminate the process.
pub fn post_and_wait(task_id: &str, title: &str, body: &str) -> bool {
    if !inside_app_bundle() {
        log::warn!("notify_macos: --notify used outside an .app bundle; refusing to post");
        return false;
    }
    become_an_accessory_app();
    // This process has never registered anything with the notification daemon,
    // and the banner it is about to post is the one that most needs the button.
    register_categories_and_flush();
    let (tx, rx) = std::sync::mpsc::channel::<()>();
    show_notification_bundled(task_id, title, body, Some(tx));
    rx.recv_timeout(std::time::Duration::from_secs(3)).is_ok()
}

/// Register as a UI-less app instance. **Being inside the bundle is not enough**: without this,
/// authorization is
/// refused (`UNErrorDomain error 1`). `Accessory` avoids a second Dock icon.
fn become_an_accessory_app() {
    unsafe {
        let app: Retained<AnyObject> = msg_send![class!(NSApplication), sharedApplication];
        // NSApplicationActivationPolicyAccessory = 1.
        let _: Bool = msg_send![&*app, setActivationPolicy: 1isize];
    }
}

/// Hand the post to the installed bundle's runner and wait, so success can be told from a missing
/// install.
/// The child is bounded to 3s, and callers are already off the UI thread.

/// Notification for unbundled processes. Failure is logged and swallowed —
/// a missing banner must never take down a background run.

fn show_notification_bundled(
    task_id: &str,
    title: &str,
    body: &str,
    posted: Option<std::sync::mpsc::Sender<()>>,
) {
    if !ensure_authorized() {
        log::warn!(
            "notify_macos: not authorized to post — re-enable in \
             System Settings › Notifications › CXTasks"
        );
        // Signal anyway: a refusal IS an answer. Reporting failure would send the caller to
        // osascript, which would
        // sneak the banner past the user's denial.
        if let Some(tx) = &posted {
            let _ = tx.send(());
        }
        return;
    }
    unsafe {
        let content: Retained<AnyObject> = msg_send![class!(UNMutableNotificationContent), new];
        let ns_title = NSString::from_str(title);
        let ns_body = NSString::from_str(body);
        let _: () = msg_send![&*content, setTitle: &*ns_title];
        let _: () = msg_send![&*content, setBody: &*ns_body];
        // Without a categoryIdentifier naming a REGISTERED category, macOS
        // renders the banner with no actions at all and says nothing about it.
        let ns_category = NSString::from_str(TASK_CATEGORY);
        let _: () = msg_send![&*content, setCategoryIdentifier: &*ns_category];

        let user_info: Retained<AnyObject> = msg_send![class!(NSMutableDictionary), new];
        let key = NSString::from_str("task_id");
        let val = NSString::from_str(task_id);
        let _: () = msg_send![&*user_info, setObject: &*val, forKey: &*key];
        let _: () = msg_send![&*content, setUserInfo: &*user_info];

        let default_sound: Retained<AnyObject> =
            msg_send![class!(UNNotificationSound), defaultSound];
        let _: () = msg_send![&*content, setSound: &*default_sound];

        let request_id = NSString::from_str(&format!(
            "{}-{}",
            task_id,
            uuid::Uuid::new_v4()
        ));
        let trigger: *const AnyObject = std::ptr::null();
        let request: Retained<AnyObject> = msg_send![
            class!(UNNotificationRequest),
            requestWithIdentifier: &*request_id,
            content: &*content,
            trigger: trigger
        ];

        let center: Retained<AnyObject> =
            msg_send![class!(UNUserNotificationCenter), currentNotificationCenter];
        // Fires once the notification daemon has taken the request. Only
        // `post_and_wait` supplies a channel; for everyone else this is the
        // no-op it always was.
        let error_block = block2::RcBlock::new(move |error: *const AnyObject| {
            if !error.is_null() {
                let desc: Retained<AnyObject> =
                    unsafe { msg_send![error, localizedDescription] };
                let desc: &NSString = unsafe { &*(Retained::as_ptr(&desc) as *const NSString) };
                log::warn!("notify_macos: the notification request was rejected: {desc}");
            }
            if let Some(tx) = &posted {
                let _ = tx.send(());
            }
        });
        let _: () = msg_send![
            &*center,
            addNotificationRequest: &*request,
            withCompletionHandler: &*error_block
        ];
    }
}

fn register_delegate_class() -> &'static AnyClass {
    static CLASS: OnceLock<&'static AnyClass> = OnceLock::new();
    CLASS.get_or_init(|| unsafe {
        let superclass = class!(NSObject) as *const AnyClass;
        let cls = objc_allocateClassPair(superclass, c"CXTasksNotificationDelegate".as_ptr(), 0);
        assert!(!cls.is_null(), "failed to create notification delegate class");

        let proto = objc_getProtocol(c"UNUserNotificationCenterDelegate".as_ptr());
        if !proto.is_null() {
            class_addProtocol(cls, proto);
        }

        // ObjC type encoding: v@:@@@ (void, self, sel, id, id, id)
        class_addMethod(
            cls,
            sel!(userNotificationCenter:didReceiveNotificationResponse:withCompletionHandler:),
            did_receive_response as *const std::ffi::c_void,
            c"v@:@@@".as_ptr(),
        );
        class_addMethod(
            cls,
            sel!(userNotificationCenter:willPresentNotification:withCompletionHandler:),
            will_present_notification as *const std::ffi::c_void,
            c"v@:@@@".as_ptr(),
        );

        objc_registerClassPair(cls);
        &*cls
    })
}

/// Notification clicked → focus the window and tell the frontend which task.
extern "C" fn did_receive_response(
    _this: *const AnyObject,
    _cmd: Sel,
    _center: *const AnyObject,
    response: *const AnyObject,
    completion: *const AnyObject, // ObjC block
) {
    if response.is_null() || completion.is_null() {
        return;
    }

    unsafe {
        let notification: Retained<AnyObject> = msg_send![response, notification];
        let request: Retained<AnyObject> = msg_send![&*notification, request];
        let content: Retained<AnyObject> = msg_send![&*request, content];
        let user_info: Retained<AnyObject> = msg_send![&*content, userInfo];

        let key = NSString::from_str("task_id");
        let task_obj: *const AnyObject = msg_send![&*user_info, objectForKey: &*key];

        if !task_obj.is_null() {
            let task_nsstr: &NSString = &*(task_obj as *const NSString);
            let task_id = task_nsstr.to_string();

            // Which SURFACE was clicked. An empty or absent identifier is the
            // body, and so is `com.apple.UNNotificationDefaultActionIdentifier`
            // — both mean "show me the task", which is what this always did.
            let action_obj: *const AnyObject = msg_send![response, actionIdentifier];
            let action = if action_obj.is_null() {
                String::new()
            } else {
                (*(action_obj as *const NSString)).to_string()
            };

            if action == ACTION_OPEN_IN_CLAUDE {
                log::info!("notification: Open in Claude for task_id={task_id}");
                open_in_claude(&task_id);
            } else {
                log::info!("notification clicked: task_id={task_id}");
                open_task(&task_id);
            }
        }

        // Call the completion block. ObjC block layout puts the invoke pointer
        // at offset 16 ([isa:8][flags:4][reserved:4][invoke:8]).
        let invoke_ptr = *(completion.byte_add(16) as *const *const std::ffi::c_void);
        let invoke: extern "C" fn(*const AnyObject) = std::mem::transmute(invoke_ptr);
        invoke(completion);
    }
}

/// Arriving while the app is frontmost: show it anyway, since the user may be in a different view.
/// 0x04 = UNNotificationPresentationOptionBanner (+ sound 0x02).
extern "C" fn will_present_notification(
    _this: *const AnyObject,
    _cmd: Sel,
    _center: *const AnyObject,
    _notification: *const AnyObject,
    completion: *const AnyObject,
) {
    if completion.is_null() {
        return;
    }
    unsafe {
        let invoke_ptr = *(completion.byte_add(16) as *const *const std::ffi::c_void);
        let invoke: extern "C" fn(*const AnyObject, usize) = std::mem::transmute(invoke_ptr);
        // UNNotificationPresentationOptions bits differ from UNAuthorizationOptions:
        // Badge 1<<0=1, Sound 1<<1=2, Alert 1<<2=4 (DEPRECATED in macOS 11), List 1<<3=8, Banner
        // 1<<4=16.
        // Passing `Alert` silently shows nothing on macOS 11+.
        const BANNER: usize = 1 << 4;
        const LIST: usize = 1 << 3;
        const SOUND: usize = 1 << 1;
        invoke(completion, BANNER | LIST | SOUND);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The latch is a handoff: whoever reads first empties it, so a task is never revealed again
    /// later.
    /// `cargo test` runs these tests in parallel threads of one process and the latch is global,
    /// so they are serialized with a dedicated mutex.
    static LATCH_TESTS: Mutex<()> = Mutex::new(());

    /// Survive a poisoned lock from another failed test, so one failure doesn't become three.
    fn latch_guard() -> std::sync::MutexGuard<'static, ()> {
        LATCH_TESTS.lock().unwrap_or_else(|e| e.into_inner())
    }

    #[test]
    fn a_parked_task_is_handed_out_exactly_once() {
        let _lock = latch_guard();
        park_pending_task("task-abc");
        assert_eq!(take_pending_task().as_deref(), Some("task-abc"));
        assert_eq!(take_pending_task(), None);
    }

    /// Nothing pending is the normal case — every ordinary launch, and every
    /// drain after the first. It must read as "nothing to do", never as an id.
    #[test]
    fn an_untouched_latch_is_empty() {
        let _lock = latch_guard();
        let _ = take_pending_task();
        assert_eq!(take_pending_task(), None);
    }

    /// Two clicks before a drain: the second wins. Only one task can be on
    /// screen, so this is a change of mind rather than a queue to work through.
    #[test]
    fn the_last_click_wins() {
        let _lock = latch_guard();
        park_pending_task("first");
        park_pending_task("second");
        assert_eq!(take_pending_task().as_deref(), Some("second"));
        assert_eq!(take_pending_task(), None);
    }
}

/// Adapts this module to [`cxtasks_core::notify::Notifier`]. Installed by the Tauri app and
/// `cxtasks-runner`,
/// not by `cxtasks-mcp`, which runs inside somebody else's Claude session and must not raise
/// banners.
pub struct MacNotifier;

impl cxtasks_core::notify::Notifier for MacNotifier {
    fn post(&self, task_id: &str, title: &str, body: &str) {
        show_notification(task_id, title, body);
    }
}
