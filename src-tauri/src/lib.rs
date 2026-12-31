mod quickask;
// What is left in this crate is exactly what needs macOS: the Tauri commands,
// launchd, Ghostty, and the three `*_macos` modules. Everything else now lives
// in `cxtasks-core` and builds for Linux.
pub mod appearance_macos;
pub mod commands;
#[cfg(target_os = "macos")]
pub mod dock_macos;
pub mod ghostty_macos;
pub mod glass_macos;
pub mod links;
pub mod notify_macos;
pub mod vibrancy_macos;

// Moved to cxtasks-core and re-exported under their original paths, so call sites keep resolving
// unchanged.
pub use cxtasks_core::{
    checkpoint, db, dispatch, error, executor, intent, launchd, mcp, notify, notify_helper, paths,
    platform, recurrence, runner, session,
};

use std::fs;
use std::sync::Mutex;

use tauri::{Emitter, Manager};

pub struct AppState {
    pub db: Mutex<rusqlite::Connection>,
    pub db_path: std::path::PathBuf,
}

/// A poisoned DB mutex is not a reason to take the app down — the connection
/// itself is still usable, and the alternative is a hard crash on the next
/// click. Same posture as cxmail.
pub trait LockExt<T> {
    fn safe_lock(&self) -> std::sync::MutexGuard<'_, T>;
}

impl<T> LockExt<T> for Mutex<T> {
    fn safe_lock(&self) -> std::sync::MutexGuard<'_, T> {
        self.lock().unwrap_or_else(|poisoned| {
            log::warn!("recovered a poisoned DB mutex");
            poisoned.into_inner()
        })
    }
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    tauri::Builder::default()
        .plugin(tauri_plugin_shell::init())
        .plugin(tauri_plugin_dialog::init())
        .plugin(tauri_plugin_clipboard_manager::init())
        .invoke_handler(tauri::generate_handler![
            quickask::publish_quickask_selection,
            commands::sync::sync_status,
            commands::sync::sync_pair,
            commands::sync::sync_now,
            commands::sync::sync_set_enabled,
            commands::sync::sync_unpair,
            commands::hosts::list_hosts,
            commands::hosts::set_host_policy,
            commands::hosts::set_host_mirror_remote,
            commands::hosts::remove_host,
            commands::hosts::set_default_host,
            commands::hosts::runs_finished_elsewhere,
            commands::tasks::list_tasks,
            commands::tasks::get_task,
            commands::tasks::create_task,
            commands::tasks::update_task,
            commands::tasks::complete_task,
            commands::tasks::trash_task,
            commands::tasks::restore_task,
            commands::tasks::archive_task,
            commands::tasks::unarchive_task,
            commands::tasks::destroy_task,
            commands::tasks::empty_trash,
            commands::tasks::trash_countdowns,
            commands::tasks::reorder_tasks,
            commands::tasks::list_subtasks,
            commands::tasks::list_projects,
            commands::tasks::view_counts,
            commands::tasks::search_tasks,
            commands::tasks::filter_tasks,
            commands::tasks::count_filtered,
            commands::tasks::list_runs,
            commands::tasks::list_run_events,
            commands::tasks::recent_runs,
            commands::tasks::get_run,
            commands::tasks::request_session,
            commands::tasks::intake,
            commands::tasks::intake_route,
            commands::tasks::intake_resolve,
            commands::tasks::intake_places,
            commands::tasks::ask_thread,
            commands::tasks::budget_status,
            commands::tasks::save_budget_settings,
            commands::tasks::reset_budget_window,
            commands::tasks::set_background_paused,
            commands::tasks::suggest_repos,
            commands::tasks::list_tags,
            commands::tasks::task_tags,
            commands::tasks::set_task_tags,
            commands::tasks::rename_tag,
            commands::tasks::delete_tag,
            commands::tasks::task_tag_map,
            commands::tasks::tag_usage_count,
            commands::tasks::task_relations,
            commands::tasks::add_dependency,
            commands::tasks::remove_dependency,
            commands::tasks::add_relation,
            commands::tasks::remove_relation,
            commands::tasks::blocked_task_ids,
            commands::tasks::retrospective,
            commands::tasks::jev_status,
            commands::tasks::save_jev_settings,
            commands::tasks::jev_assess_capture,
            commands::tasks::list_tripwire_runtime,
            commands::tasks::tripwire_scripts,
            commands::tasks::list_comments,
            commands::tasks::add_comment,
            commands::tasks::edit_comment,
            commands::tasks::delete_comment,
            commands::attachments::list_task_attachments,
            commands::attachments::add_task_attachments,
            commands::attachments::paste_task_image,
            commands::attachments::read_clipboard_image,
            commands::attachments::try_read_clipboard_image,
            commands::attachments::add_comment_with_attachments,
            commands::attachments::delete_task_attachment,
            commands::tasks::list_all_projects,
            commands::tasks::create_project,
            commands::tasks::set_project_parent,
            commands::tasks::set_project_kind,
            commands::tasks::set_project_target_date,
            commands::tasks::set_project_closed,
            commands::tasks::rename_project,
            commands::tasks::set_project_appearance,
            commands::tasks::set_tag_appearance,
            commands::tasks::set_tag_listed,
            commands::icons::repo_icon_candidates,
            commands::icons::icon_from_file,
            commands::tasks::archive_project,
            commands::tasks::reorder_projects,
            commands::tasks::delete_project,
            commands::tasks::list_project_repos,
            commands::tasks::add_project_repo,
            commands::tasks::remove_project_repo,
            commands::tasks::set_primary_project_repo,
            commands::tasks::project_for_repo_path,
            commands::tasks::list_sections,
            commands::tasks::create_section,
            commands::tasks::rename_section,
            commands::tasks::delete_section,
            commands::tasks::reorder_sections,
            commands::tasks::move_task_to_section,
            commands::tasks::project_board,
            commands::tasks::post_project_update,
            commands::tasks::list_project_updates,
            commands::tasks::set_section_target_date,
            commands::tasks::set_section_completed,
            commands::dispatch::dispatch_foreground,
            commands::dispatch::open_thread,
            commands::dispatch::get_dispatch_prompt,
            commands::dispatch::herdr_host,
            commands::dispatch::save_herdr_host,
            commands::dispatch::queue_background,
            commands::dispatch::executor_available,
            commands::dispatch::run_queue_once,
            commands::dispatch::is_runner_installed,
            commands::dispatch::install_runner,
            commands::dispatch::uninstall_runner,
            commands::dispatch::cancel_run,
            commands::dispatch::run_diff,
            commands::dispatch::restore_checkpoint,
            commands::appearance::set_native_appearance,
            commands::glass::set_window_glass,
            commands::glass::set_blur_radius,
            commands::glass::get_reduce_transparency,
            commands::vault_look::fetch_vault_look,
            commands::notifications::take_pending_notification_task,
            commands::dock::get_dock_menu_settings,
            commands::dock::save_dock_menu_settings,
        ])
        .setup(|app| {
            quickask::start(app.handle().clone());
            let targets: Vec<tauri_plugin_log::Target> = if cfg!(debug_assertions) {
                vec![
                    tauri_plugin_log::Target::new(tauri_plugin_log::TargetKind::Stdout),
                    tauri_plugin_log::Target::new(tauri_plugin_log::TargetKind::LogDir {
                        file_name: None,
                    }),
                ]
            } else {
                vec![tauri_plugin_log::Target::new(
                    tauri_plugin_log::TargetKind::LogDir { file_name: None },
                )]
            };
            app.handle().plugin(
                tauri_plugin_log::Builder::default()
                    .level(log::LevelFilter::Info)
                    .max_file_size(5_000_000)
                    .rotation_strategy(tauri_plugin_log::RotationStrategy::KeepSome(3))
                    .targets(targets)
                    .build(),
            )?;

            // The MCP binary and the runner resolve the DB through `paths`, not
            // through Tauri's app_data_dir — keep them identical or the app and
            // the tools end up on two different databases.
            let app_dir = paths::app_data_dir();
            fs::create_dir_all(&app_dir)?;

            let db_path = paths::db_path();
            let conn = rusqlite::Connection::open(&db_path)?;
            // Another process (MCP, runner) may hold a write lock; retry for 5s.
            conn.busy_timeout(std::time::Duration::from_secs(5))?;
            db::schema::initialize(&conn)?;
            db::search::verify_or_rebuild(&conn);
            match cxtasks_core::attachments::prune_orphaned_files(&conn) {
                Ok(n) if n > 0 => log::info!("removed {n} orphaned attachment file(s)"),
                Ok(_) => {}
                Err(error) => log::warn!("attachment cleanup failed: {error}"),
            }
            log::info!("Database initialized at {:?}", db_path);

            // Pin native chrome to match the UI, not the system setting (main thread, as AppKit
            // requires).
            // Dark is only the boot default; the real choice is in localStorage, and the frontend
            // calls `set_native_appearance` on hydrate.
            #[cfg(target_os = "macos")]
            appearance_macos::set_appearance(true);

            // Paint the window OPAQUE for launch: the window is `"transparent": true` and a CGS
            // blur cannot fill the gap
            // before first paint. The frontend enables glass (`applyGlass`) on hydrate;
            // `--bg-primary` dark matches the boot default.
            #[cfg(target_os = "macos")]
            glass_macos::with_main(&app.handle().clone(), |window| {
                glass_macos::set_launch_background(window, 24, 24, 24);
            });

            // A raw CGS blur does not honour Reduce Transparency, so watch for it. The block is
            // leaked on purpose (see module doc).
            #[cfg(target_os = "macos")]
            glass_macos::install_accessibility_observer(&app.handle().clone());

            // Notification delegate — only valid inside the app bundle.
            notify_macos::init(&app.handle().clone());
            // The runner half posts through the platform-neutral hook, so the
            // app has to tell it what platform it is on.
            cxtasks_core::notify::set_notifier(Box::new(notify_macos::MacNotifier));
            // `dispatch` can no longer ask launchd directly — it has to build
            // for Linux. Unprobed it stays quiet; probed it tells the truth.
            cxtasks_core::platform::set_drain_probe(Box::new(launchd::is_installed));

            app.manage(AppState {
                db: Mutex::new(conn),
                db_path: db_path.clone(),
            });
            #[cfg(target_os = "macos")]
            dock_macos::install(&app.handle().clone());

            // MCP/runner to app live bridge: `cxtasks-mcp` writes one JSON Envelope per connection
            // on each task change,
            // re-emitted as an `mcp-activity` frontend event.
            {
                let socket = paths::socket_path();
                // Clear any stale socket from a previous (crashed) run.
                let _ = fs::remove_file(&socket);
                let bridge_handle = app.handle().clone();
                // CRITICAL: `UnixListener::bind` MUST run inside the Tokio runtime. `.setup()` is
                // outside it, and binding there
                // panics in a callback that cannot unwind, aborting the app.
                tauri::async_runtime::spawn(async move {
                    let listener = match tokio::net::UnixListener::bind(&socket) {
                        Ok(l) => {
                            log::info!("live bridge listening at {:?}", socket);
                            l
                        }
                        Err(e) => {
                            // EADDRINUSE → another app instance owns the socket.
                            // Non-fatal by design: the app still works, just
                            // without live refresh.
                            log::warn!("live bridge bind {socket:?} failed (another instance?): {e}");
                            return;
                        }
                    };
                    loop {
                        match listener.accept().await {
                            Ok((mut stream, _addr)) => {
                                let conn_handle = bridge_handle.clone();
                                tauri::async_runtime::spawn(async move {
                                    use tokio::io::AsyncReadExt;
                                    let mut buf = Vec::new();
                                    if let Err(e) = stream.read_to_end(&mut buf).await {
                                        log::debug!("bridge: read failed: {e}");
                                        return;
                                    }
                                    match serde_json::from_slice::<mcp::bridge::Envelope>(&buf) {
                                        Ok(env) => {
                                            log::info!(
                                                "bridge: received {} (tool={:?}, task={}) → emitting mcp-activity",
                                                env.kind, env.tool, env.task_id
                                            );
                                            if let Err(e) = conn_handle.emit("mcp-activity", &env) {
                                                log::warn!("bridge: emit failed: {e}");
                                            }
                                            // We post finished-run notices because we can word
                                            // them around what is already on screen.
                                            if env.kind == "run-finished" {
                                                let summary = env
                                                    .summary
                                                    .as_deref()
                                                    .unwrap_or("finished");
                                                notify_macos::show_notification(
                                                    &env.task_id,
                                                    "CXTasks — background run",
                                                    summary,
                                                );
                                            }
                                            // The runner records a tripwire transition; the app in
                                            // front of the user announces it.
                                            if env.kind == "tripwire-tripped"
                                                || env.kind == "tripwire-failed"
                                            {
                                                let summary = env
                                                    .summary
                                                    .as_deref()
                                                    .unwrap_or("tripwire");
                                                notify_macos::show_notification(
                                                    &env.task_id,
                                                    if env.kind == "tripwire-tripped" {
                                                        "CXTasks — tripwire tripped"
                                                    } else {
                                                        "CXTasks — tripwire check failed"
                                                    },
                                                    summary,
                                                );
                                            }
                                        }
                                        Err(e) => log::debug!("bridge: parse failed: {e}"),
                                    }
                                });
                            }
                            Err(e) => {
                                log::warn!("bridge: accept error: {e}");
                                tokio::time::sleep(std::time::Duration::from_millis(500)).await;
                            }
                        }
                    }
                });
            }

            // Due/reminder scan. `list_due_for_reminder` must wrap BOTH operands in datetime()
            // (gotcha #23),
            // or a task due at 9am fires at UTC midnight. Runs only while the app is open; a
            // missed reminder fires on wake.
            {
                let app_handle = app.handle().clone();
                tauri::async_runtime::spawn(async move {
                    let mut interval =
                        tokio::time::interval(std::time::Duration::from_secs(30));
                    loop {
                        interval.tick().await;

                        let Some(state) = app_handle.try_state::<AppState>() else {
                            continue;
                        };

                        // Small lock scope: collect, release, then notify.
                        let due = {
                            let conn = state.db.safe_lock();
                            db::tasks::list_due_for_reminder(&conn).unwrap_or_default()
                        };
                        if due.is_empty() {
                            continue;
                        }

                        for task in &due {
                            let body = match task.project.as_deref() {
                                Some(p) => format!("#{p} — due now"),
                                None => "Due now".to_string(),
                            };
                            notify_macos::show_notification(&task.id, &task.title, &body);

                            // Mark it BEFORE anything that could fail, so a
                            // hiccup can never re-notify the same task in a
                            // loop 30 seconds later.
                            let conn = state.db.safe_lock();
                            if let Err(e) = db::tasks::mark_reminded(&conn, &task.id) {
                                log::warn!("could not mark task {} reminded: {e}", task.id);
                            }
                        }

                        log::info!("fired {} due reminder(s)", due.len());
                        if let Err(e) = app_handle.emit("tasks-changed", ()) {
                            log::debug!("tasks-changed emit failed: {e}");
                        }
                    }
                });
            }

            // Periodic sync on a dedicated OS thread, not `async_runtime::spawn` or a frontend
            // `setInterval`:
            // `HttpPeer` blocks up to 120 seconds, and WKWebView throttles timers in a hidden
            // window (Cmd+W only hides it).
            // It opens its OWN connection, since holding `AppState.db` across a slow peer would
            // freeze the UI.
            {
                let app_handle = app.handle().clone();
                std::thread::spawn(move || {
                    std::thread::sleep(std::time::Duration::from_secs(
                        cxtasks_core::sync::auto::STARTUP_DELAY_SECONDS,
                    ));
                    let mut conn = match rusqlite::Connection::open(paths::db_path()) {
                        Ok(c) => c,
                        Err(e) => {
                            // Fatal to the loop, not the app: manual sync still works, and the log
                            // says automatic sync is lost.
                            log::error!(
                                "periodic sync could not open the database ({e}); \
                                 automatic reconcile is OFF for this session"
                            );
                            return;
                        }
                    };
                    // Another process (the app itself, the MCP, the runner) may
                    // hold the write lock while a snapshot is being applied.
                    if let Err(e) = conn.busy_timeout(std::time::Duration::from_secs(10)) {
                        log::warn!("periodic sync: busy_timeout failed: {e}");
                    }
                    loop {
                        match cxtasks_core::sync::auto::pass(&mut conn) {
                            // Not paired, paused, or canonical. Says nothing,
                            // every five minutes, deliberately.
                            Ok(None) => {}
                            Ok(Some(report)) => {
                                log::info!(
                                    "sync: swept {} pushed {} failed {} pulled {:?} held_back {}",
                                    report.swept,
                                    report.pushed,
                                    report.failed.len(),
                                    report.pulled,
                                    report.held_back
                                );
                                // Emit ONLY on `changed()`: a redraw resets in-progress edits
                                // (gotcha #24).
                                // The NAS `hosts` heartbeat makes most passes emit, which is safe
                                // because drafts reset on the selected task's `updated_at`.
                                // Don't narrow this to "tasks only": Mission Control is drawn from
                                // `hosts`.
                                if report.changed() {
                                    if let Err(e) = app_handle.emit("tasks-changed", ()) {
                                        log::debug!("tasks-changed emit failed: {e}");
                                    }
                                }
                            }
                            Err(e) => log::warn!("sync pass failed: {e}"),
                        }
                        std::thread::sleep(std::time::Duration::from_secs(
                            cxtasks_core::sync::auto::INTERVAL_SECONDS,
                        ));
                    }
                });
            }

            // Trash purge, the only automatic destroyer of user data, so it runs deliberately
            // slowly: at launch, then daily.
            // A purge missed while the Mac slept happens at next launch, erring toward keeping
            // data longer.
            {
                let app_handle = app.handle().clone();
                tauri::async_runtime::spawn(async move {
                    let mut interval = tokio::time::interval(
                        std::time::Duration::from_secs(60 * 60 * 24),
                    );
                    loop {
                        interval.tick().await; // fires immediately on the first pass
                        let Some(state) = app_handle.try_state::<AppState>() else {
                            continue;
                        };
                        let purged = {
                            let conn = state.db.safe_lock();
                            let purged = db::tasks::purge_expired(&conn).unwrap_or(0);
                            if purged > 0 {
                                if let Err(error) =
                                    cxtasks_core::attachments::prune_orphaned_files(&conn)
                                {
                                    log::warn!("attachment cleanup after purge failed: {error}");
                                }
                            }
                            purged
                        };
                        if purged > 0 {
                            if let Err(e) = app_handle.emit("tasks-changed", ()) {
                                log::debug!("tasks-changed emit failed: {e}");
                            }
                        }
                    }
                });
            }

            Ok(())
        })
        .on_window_event(|window, event| {
            // Cmd+W and the close button hide the window so the app, runner and live bridge keep
            // running; only Quit tears down.
            if let tauri::WindowEvent::CloseRequested { api, .. } = event {
                if window.label() == "main" {
                    api.prevent_close();
                    let _ = window.hide();
                }
                return;
            }
            if let tauri::WindowEvent::Destroyed = event {
                if window.label() == "main" {
                    let _ = fs::remove_file(paths::socket_path());
                }
            }
        })
        .build(tauri::generate_context!())
        .expect("error while building CXTasks")
        .run(|app_handle, event| match event {
            tauri::RunEvent::Reopen { .. } => {
                // Re-show the window when the dock icon is clicked while
                // hidden (no tray icon here, so this is the only way back in).
                if let Some(window) = app_handle.get_webview_window("main") {
                    let _ = window.show();
                    let _ = window.set_focus();
                }
            }
            // `cxtasks://task/<ref>` — see `links`. Several URLs in one event
            // is last-wins, like the latch it feeds.
            tauri::RunEvent::Opened { urls } => {
                for url in urls {
                    match links::task_ref(url.as_str()) {
                        Some(task_ref) => notify_macos::open_task(&task_ref),
                        None => log::warn!("ignored a link CXTasks can't open: {url}"),
                    }
                }
            }
            _ => {}
        });
}
