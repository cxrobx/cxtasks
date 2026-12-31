//! The runner's banner hook, keeping `runner/` buildable for Linux; a process-global `OnceLock`
//! like `notify_macos::APP_HANDLE`.
//! Unset means silence, which is right on the NAS. It is NOT a substitute for recording the outcome
//! (`db::runs::finish`).

use std::sync::OnceLock;

/// Posts a user-visible banner. Implemented per platform by whoever owns the
/// UI toolkit; this crate deliberately cannot.
pub trait Notifier: Send + Sync {
    fn post(&self, task_id: &str, title: &str, body: &str);
}

static NOTIFIER: OnceLock<Box<dyn Notifier>> = OnceLock::new();

/// First call wins; returns whether it installed. A second call is a no-op, not a panic.
pub fn set_notifier(notifier: Box<dyn Notifier>) -> bool {
    let installed = NOTIFIER.set(notifier).is_ok();
    if !installed {
        log::warn!("a notifier was already installed; keeping the first one");
    }
    installed
}

/// Post a banner, if this process has a notifier. Silent when it does not.
pub fn post(task_id: &str, title: &str, body: &str) {
    match NOTIFIER.get() {
        Some(n) => n.post(task_id, title, body),
        None => log::debug!("no notifier installed; dropping banner for {task_id}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use std::sync::atomic::{AtomicUsize, Ordering};

    /// The no-op default must not panic: it is the Linux path, reached after a failed run. Asserts
    /// no delivery, so it holds whoever claimed the `OnceLock`.
    #[test]
    fn posting_with_no_notifier_installed_is_silent_not_fatal() {
        post("task-1", "title", "body");
    }

    static DELIVERED: AtomicUsize = AtomicUsize::new(0);
    struct Counting;
    impl Notifier for Counting {
        fn post(&self, _task_id: &str, _title: &str, _body: &str) {
            DELIVERED.fetch_add(1, Ordering::SeqCst);
        }
    }

    /// An installed notifier receives the banner; otherwise notifications could stop silently. The
    /// only test that installs one, so the `OnceLock` is uncontended.
    #[test]
    fn an_installed_notifier_receives_the_banner() {
        assert!(set_notifier(Box::new(Counting)), "nothing else may install one");
        post("task-2", "title", "body");
        assert_eq!(DELIVERED.load(Ordering::SeqCst), 1);

        // And a second install is refused rather than silently replacing it.
        assert!(!set_notifier(Box::new(Counting)));
        post("task-3", "title", "body");
        assert_eq!(DELIVERED.load(Ordering::SeqCst), 2, "the first notifier stayed live");
    }
}
