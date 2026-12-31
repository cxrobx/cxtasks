//! The two routes that matter: the handshake, and the verb table over HTTP.

use std::sync::Arc;

use axum::extract::State;
use axum::http::{Request, StatusCode};
use axum::response::IntoResponse;
use axum::Json;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::auth;
use crate::ServerState;

/// Auth-optional, so a client can tell "sync is off" from "not paired" and word each correctly.
#[derive(Serialize)]
pub struct Health {
    pub ok: bool,
    pub host: String,
    pub schema_version: i32,
    /// Bumped on any breaking change to a request or response shape. Two
    /// separately deployed artifacts WILL skew; this turns that into a refusal
    /// that names both numbers instead of fields silently not arriving.
    pub protocol_version: u32,
    /// What this process thinks "today" means. A client comparing it against
    /// its own can explain a board that looks a few hours out of step, which is
    /// otherwise an unfalsifiable complaint.
    pub tz: String,
    /// This node pushes due reminders through APNs. Additive: an older client
    /// ignores it.
    pub push: bool,
}

pub async fn health(State(state): State<Arc<ServerState>>) -> Json<Health> {
    Json(Health {
        ok: true,
        host: cxtasks_core::host::host_id(),
        schema_version: cxtasks_core::db::schema::CURRENT_VERSION,
        protocol_version: cxtasks_core::db::schema::SYNC_PROTOCOL_VERSION,
        tz: state.config.config_tz().to_string(),
        push: state.push.is_some(),
    })
}

#[derive(Deserialize)]
pub struct RpcRequest {
    pub cmd: String,
    #[serde(default)]
    pub args: Value,
}

/// One verb against this database. Errors are `{ "err": "..." }` with a status, never a panic or
/// bare 500.
pub async fn rpc(
    State(state): State<Arc<ServerState>>,
    req: Request<axum::body::Body>,
) -> axum::response::Response {
    let Some(scope) = auth::scope_for(
        &req,
        &state.config.token_full,
        state.config.token_board.as_deref(),
    ) else {
        return (auth::UNAUTHORIZED, Json(json!({ "err": "not authorized" }))).into_response();
    };

    let body = match axum::body::to_bytes(req.into_body(), 8 * 1024 * 1024).await {
        Ok(b) => b,
        Err(e) => {
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({ "err": format!("could not read body: {e}") })),
            )
                .into_response()
        }
    };
    let call: RpcRequest = match serde_json::from_slice(&body) {
        Ok(c) => c,
        Err(e) => {
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({ "err": format!("bad request: {e}") })),
            )
                .into_response()
        }
    };

    // Push registration is this NODE's business, not a verb: a device token
    // must never enter the synced database (see `push.rs`). Either scope may
    // register — a phone holds the board token.
    if call.cmd == "register_push_device" || call.cmd == "unregister_push_device" {
        return push_registration(&state, &call).into_response();
    }

    // Refuse host-local verbs here so the status carries meaning; running one would act on THIS
    // disk (e.g. `restore_checkpoint` on the wrong tree).
    if cxtasks_core::api::is_host_local(&call.cmd) {
        return (
            StatusCode::CONFLICT,
            Json(json!({
                "err": format!(
                    "'{}' only runs on the host that owns the files", call.cmd
                )
            })),
        )
            .into_response();
    }

    if !scope.may_call(&call.cmd) {
        return (
            StatusCode::FORBIDDEN,
            Json(json!({
                // Name only what is still refused; `Scope::Board` can queue an agent.
                "err": format!(
                    "this token may not call '{}' — it changes what this account may spend",
                    call.cmd
                )
            })),
        )
            .into_response();
    }

    let result = {
        let mut conn = match state.db.lock() {
            Ok(c) => c,
            // A poisoned mutex means a previous request panicked mid-write. The
            // connection is still usable and the alternative is refusing every
            // request thereafter, so recover — same posture as the app.
            Err(poisoned) => {
                log::warn!("recovered a poisoned DB mutex");
                poisoned.into_inner()
            }
        };
        // Synced, so a server pointed at a LOCAL-role database records what it
        // does. On the canonical node the wrapper records nothing — that node
        // is what everyone else reconciles against.
        cxtasks_core::api::dispatch_synced(&mut conn, &call.cmd, &call.args)
    };

    match result {
        Ok(value) => Json(json!({ "ok": value })).into_response(),
        Err(e) => {
            let status = match &e {
                cxtasks_core::error::AppError::NotFound(_) => StatusCode::NOT_FOUND,
                cxtasks_core::error::AppError::Validation(_) => StatusCode::BAD_REQUEST,
                _ => StatusCode::INTERNAL_SERVER_ERROR,
            };
            (status, Json(json!({ "err": e.to_string() }))).into_response()
        }
    }
}

/// `register_push_device {token, environment, name?}` → `{push}`; a phone keeps local reminders
/// unless it is `true`.
/// `unregister_push_device {token}` forgets one.
fn push_registration(state: &ServerState, call: &RpcRequest) -> (StatusCode, Json<Value>) {
    let token = call.args.get("token").and_then(Value::as_str).unwrap_or_default();
    let Some(push) = state.push.as_ref() else {
        return (StatusCode::OK, Json(json!({ "ok": { "push": false } })));
    };
    let result = if call.cmd == "unregister_push_device" {
        push.unregister(token)
    } else {
        let environment = call.args.get("environment").and_then(Value::as_str).unwrap_or_default();
        let name = call.args.get("name").and_then(Value::as_str);
        push.register(token, environment, name)
    };
    match result {
        Ok(()) => (StatusCode::OK, Json(json!({ "ok": { "push": true } }))),
        Err(e) => (StatusCode::BAD_REQUEST, Json(json!({ "err": format!("{e:#}") }))),
    }
}
