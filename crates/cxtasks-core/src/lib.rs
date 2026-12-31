//! The platform-neutral half of CXTasks: everything compiles for Linux too (see `Cargo.toml`).
//! `cxtasks_lib` re-exports each module under its original path.
//! Tauri commands, launchd, Ghostty and the `*_macos` modules stay out; this crate asks them
//! through the [`notify`] and [`platform`] hooks.

pub mod api;
pub mod ask_thread;
pub mod attachments;
pub mod checkpoint;
pub mod db;
pub mod dispatch;
pub mod error;
pub mod executor;
pub mod host;
pub mod intake;
pub mod intent;
pub mod jev;

// launchd is macOS-shaped but framework-free, and lives here so helper BINARIES can ask if a drain
// loop is installed. Deliberately no `ServiceManager` trait over launchd and systemd.
#[cfg(target_os = "macos")]
pub mod launchd;

pub mod mcp;
pub mod mcp_registry;
pub mod mirror;
pub mod notify;
pub mod notify_helper;
pub mod paths;
pub mod platform;
pub mod prose;
pub mod recurrence;
pub mod routing;
pub mod session;
pub mod sync;
pub mod tripwire;
pub mod runner;
