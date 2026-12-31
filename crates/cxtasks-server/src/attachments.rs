//! Attachment bytes over HTTP (design in `cxtasks_core::sync::blobs`).
//!  *Reading is board scope; writing is full scope**, deliberately: the master store is canonical
//! *(invariant 23), so a lost phone must not write to it.
//! Names are checked with an **allowlist** (`cxtasks_core::attachments::is_safe_stored_name`)
//! inside `managed_path`, against path traversal.
//! `POST` refuses an unknown `stored_name`, which keeps orphan-file pruning sound.

use std::sync::Arc;

use axum::extract::{Path, State};
use axum::http::{header, HeaderValue, Request, StatusCode};
use axum::response::IntoResponse;
use axum::Json;
use serde_json::json;

use crate::auth::{self, Scope};
use crate::ServerState;

/// Any authenticated caller may READ; `scope_for` still makes a missing or wrong bearer a 401.
fn require_read<B>(req: &Request<B>, state: &ServerState) -> Result<Scope, axum::response::Response> {
    auth::scope_for(req, &state.config.token_full, state.config.token_board.as_deref())
        .ok_or_else(|| refuse(auth::UNAUTHORIZED, "not authorized".into()))
}

/// Only full scope may WRITE bytes. Its own gate, so the message says a board token may read the
/// image but not replace it.
fn require_write<B>(req: &Request<B>, state: &ServerState) -> Result<(), axum::response::Response> {
    match require_read(req, state)? {
        Scope::Full => Ok(()),
        Scope::Board => Err(refuse(
            StatusCode::FORBIDDEN,
            "a board token may read an attachment but not write bytes into the store \
             every other node treats as canonical"
                .into(),
        )),
    }
}

/// Filenames this node has a row but no file for; only this end knows its rows (see `sync::blobs`).
pub async fn missing(
    State(state): State<Arc<ServerState>>,
    req: Request<axum::body::Body>,
) -> axum::response::Response {
    if let Err(refusal) = require_read(&req, &state) {
        return refusal;
    }
    let conn = match state.db.lock() {
        Ok(c) => c,
        Err(poisoned) => poisoned.into_inner(),
    };
    match cxtasks_core::sync::blobs::wanted_here(&conn) {
        Ok(names) => Json(json!({ "ok": names })).into_response(),
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({ "err": e.to_string() })),
        )
            .into_response(),
    }
}

/// Serves one file as raw bytes, the only success without the `{ok|err}` envelope; refusals still
/// use it, told apart by status.
pub async fn get(
    State(state): State<Arc<ServerState>>,
    Path(stored_name): Path<String>,
    req: Request<axum::body::Body>,
) -> axum::response::Response {
    if let Err(refusal) = require_read(&req, &state) {
        return refusal;
    }
    let record = {
        let conn = match state.db.lock() {
            Ok(c) => c,
            Err(poisoned) => poisoned.into_inner(),
        };
        match cxtasks_core::db::attachments::by_stored_name(&conn, &stored_name) {
            Ok(Some(record)) => record,
            Ok(None) => return not_found(&stored_name),
            Err(e) => return refuse(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
        }
    };

    match cxtasks_core::attachments::read_bytes(&stored_name) {
        Ok(bytes) => {
            // Validate the MIME type from the database: an invalid header fails the response,
            // which looks like the peer is down.
            let content_type = HeaderValue::from_str(&record.mime_type)
                .unwrap_or_else(|_| HeaderValue::from_static("application/octet-stream"));
            ([(header::CONTENT_TYPE, content_type)], bytes).into_response()
        }
        // A row whose file this node does not hold. Ordinary rather than
        // exceptional — it is exactly the state `missing` reports — and the
        // caller retries on its next pass.
        Err(e) => refuse(StatusCode::NOT_FOUND, e.to_string()),
    }
}

/// Accept one managed file.
pub async fn put(
    State(state): State<Arc<ServerState>>,
    Path(stored_name): Path<String>,
    req: Request<axum::body::Body>,
) -> axum::response::Response {
    if let Err(refusal) = require_write(&req, &state) {
        return refusal;
    }
    // The row is fetched BEFORE the body is read, so an upload for a row this
    // node does not have costs nothing and cannot be a way to make it allocate.
    let record = {
        let conn = match state.db.lock() {
            Ok(c) => c,
            Err(poisoned) => poisoned.into_inner(),
        };
        match cxtasks_core::db::attachments::by_stored_name(&conn, &stored_name) {
            Ok(Some(record)) => record,
            Ok(None) => return not_found(&stored_name),
            Err(e) => return refuse(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
        }
    };

    // The importer's cap, shared rather than re-typed: a server that accepted
    // more would be accepting bytes no row could ever have described, and one
    // that accepted less would refuse an attachment the app had already stored.
    let cap = cxtasks_core::attachments::MAX_IMAGE_BYTES as usize;
    let bytes = match axum::body::to_bytes(req.into_body(), cap).await {
        Ok(b) => b,
        Err(e) => {
            return refuse(
                StatusCode::PAYLOAD_TOO_LARGE,
                format!("could not read the body (limit {cap} bytes): {e}"),
            )
        }
    };

    match cxtasks_core::attachments::store_bytes(&stored_name, &bytes, record.sha256.as_deref()) {
        Ok(()) => Json(json!({ "ok": { "stored_name": stored_name, "bytes": bytes.len() } }))
            .into_response(),
        // A digest mismatch is a `Validation` error, and it says both digests.
        Err(e) => refuse(StatusCode::BAD_REQUEST, e.to_string()),
    }
}

fn not_found(stored_name: &str) -> axum::response::Response {
    refuse(
        StatusCode::NOT_FOUND,
        format!(
            "no attachment row names {stored_name} on this node — \
             bytes are never stored for a row that does not exist"
        ),
    )
}

fn refuse(status: StatusCode, err: String) -> axum::response::Response {
    (status, Json(json!({ "err": err }))).into_response()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Config;
    use std::sync::Mutex;

    fn state() -> ServerState {
        ServerState {
            db: Mutex::new(rusqlite::Connection::open_in_memory().unwrap()),
            config: Config {
                bind: "127.0.0.1:0".into(),
                token_full: "f".repeat(64),
                token_board: Some("b".repeat(64)),
                tz: "UTC".into(),
                canonical: true,
            },
            push: None,
        }
    }

    fn presenting(token: Option<&str>) -> Request<()> {
        let mut builder = Request::builder();
        if let Some(token) = token {
            builder = builder.header(header::AUTHORIZATION, format!("Bearer {token}"));
        }
        builder.body(()).unwrap()
    }

    fn status(refusal: Result<(), axum::response::Response>) -> Option<StatusCode> {
        refusal.err().map(|r| r.status())
    }

    ///  *The split, asserted both ways**: denying too much pushes the full token onto the phone;
    /// *too little hands a lost device the master store.
    #[test]
    fn a_board_token_may_read_an_attachment_and_may_not_write_one() {
        let state = state();
        let board = presenting(Some(&state.config.token_board.clone().unwrap()));

        assert!(
            require_read(&board, &state).is_ok(),
            "a board token already reads titles, bodies and comments — an image \
             attached to one of those is the same class of thing, and refusing \
             it is a broken image on the phone, not a tighter posture"
        );
        assert_eq!(
            status(require_write(&board, &state)),
            Some(StatusCode::FORBIDDEN),
            "writing bytes into the store every other node treats as canonical \
             is not something a lost phone may do"
        );
    }

    /// Full scope does both, or the test above passes by refusing everything.
    #[test]
    fn a_full_token_may_both_read_and_write() {
        let state = state();
        let full = presenting(Some(&state.config.token_full.clone()));

        assert!(require_read(&full, &state).is_ok());
        assert!(require_write(&full, &state).is_ok());
    }

    /// Widening READ to the board scope must not widen it to NO scope. The
    /// route is "either of the two tokens", never "open".
    #[test]
    fn no_token_reads_nothing() {
        let state = state();
        for req in [presenting(None), presenting(Some("wrong"))] {
            assert_eq!(status(require_read(&req, &state).map(|_| ())), Some(StatusCode::UNAUTHORIZED));
            assert_eq!(status(require_write(&req, &state)), Some(StatusCode::UNAUTHORIZED));
        }
    }

    /// A node with no board token configured must not let the board VALUE
    /// become a second key — the same property `auth`'s own test pins one
    /// layer down, re-checked here because this gate resolves the scope itself.
    #[test]
    fn an_unconfigured_board_token_is_not_a_skeleton_key() {
        let mut state = state();
        let board_value = state.config.token_board.take().unwrap();

        assert_eq!(
            status(require_read(&presenting(Some(&board_value)), &state).map(|_| ())),
            Some(StatusCode::UNAUTHORIZED)
        );
    }
}
