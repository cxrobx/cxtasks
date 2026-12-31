//! Host registry wrappers. None create a host row: only the runner may, or machines with no runner
//! would claim work and drain nothing.

use serde_json::json;
use tauri::State;

use crate::{AppState, LockExt};
use cxtasks_core::api;
use cxtasks_core::db::hosts::HostPolicy;
use cxtasks_core::error::AppError;

#[tauri::command]
pub async fn list_hosts(state: State<'_, AppState>) -> Result<serde_json::Value, AppError> {
    let mut conn = state.db.safe_lock();
    api::dispatch(&mut conn, "list_hosts", &json!({}))
}

/// Change what a host is ALLOWED to do. Never what it reported about itself —
/// there is no way to hand-edit `executors_ready`, because a settable "Claude
/// is installed" checkbox is a lie waiting to be believed by the router.
#[tauri::command]
pub async fn set_host_policy(
    state: State<'_, AppState>,
    host_id: String,
    policy: HostPolicy,
) -> Result<(), AppError> {
    let mut conn = state.db.safe_lock();
    api::dispatch_synced(
        &mut conn,
        "set_host_policy",
        &json!({ "host_id": host_id, "policy": policy }),
    )?;
    Ok(())
}

/// This machine's mirror destination for a host (e.g. `nas-ts:/volume2/cxtasks/mirrors`); clearing
/// it stops mirroring without disabling the host.
#[tauri::command]
pub async fn set_host_mirror_remote(
    state: State<'_, AppState>,
    host_id: String,
    remote: Option<String>,
) -> Result<(), AppError> {
    let mut conn = state.db.safe_lock();
    api::dispatch_synced(
        &mut conn,
        "set_host_mirror_remote",
        &json!({ "host_id": host_id, "remote": remote }),
    )?;
    Ok(())
}

/// A hard delete: a gone host must stop being offered work, and its row is re-declarable. Past runs
/// keep `task_runs.host`.
#[tauri::command]
pub async fn remove_host(state: State<'_, AppState>, host_id: String) -> Result<bool, AppError> {
    let mut conn = state.db.safe_lock();
    let out = api::dispatch_synced(&mut conn, "remove_host", &json!({ "host_id": host_id }))?;
    Ok(out.as_bool().unwrap_or(false))
}

/// Make this the one machine that takes tasks not assigned to any machine.
#[tauri::command]
pub async fn set_default_host(state: State<'_, AppState>, host_id: String) -> Result<(), AppError> {
    let mut conn = state.db.safe_lock();
    api::dispatch_synced(&mut conn, "set_default_host", &json!({ "host_id": host_id }))?;
    Ok(())
}

/// "4 runs finished on the NAS while you were away."
///
/// The gap this closes predates multi-host: if the app was closed when a run
/// finished, it learned nothing on next launch. With another machine executing
/// it stops being an annoyance and becomes the normal case.
#[tauri::command]
pub async fn runs_finished_elsewhere(
    state: State<'_, AppState>,
    since: String,
    limit: Option<u32>,
) -> Result<serde_json::Value, AppError> {
    let mut conn = state.db.safe_lock();
    api::dispatch(
        &mut conn,
        "runs_finished_elsewhere",
        &json!({ "since": since, "limit": limit.unwrap_or(20) }),
    )
}
