//! The canonical role over HTTP: only transport, auth and framing. Every verb comes from
//! `cxtasks_core::api::dispatch`, so it can't drift from the app.

mod attachments;
mod auth;
mod config;
mod push;
mod rpc;
mod sync;

use std::sync::{Arc, Mutex};

use anyhow::{Context, Result};
use axum::routing::{get, post};
use axum::Router;

pub struct ServerState {
    pub db: Mutex<rusqlite::Connection>,
    pub config: config::Config,
    /// `None` when this node has no APNs key — phones then keep their own
    /// local reminders. See `push.rs`.
    pub push: Option<Arc<push::Push>>,
}

#[tokio::main]
async fn main() -> Result<()> {
    env_logger::Builder::from_env(env_logger::Env::default().default_filter_or("info")).init();

    // reqwest is built without a default TLS provider (see Cargo.toml), so the
    // process-wide one is installed before any client exists.
    let _ = rustls::crypto::ring::default_provider().install_default();

    let config = config::Config::from_env()?;

    let db_path = cxtasks_core::paths::db_path();
    if let Some(parent) = db_path.parent() {
        std::fs::create_dir_all(parent).ok();
    }
    let conn = rusqlite::Connection::open(&db_path)
        .with_context(|| format!("could not open {}", db_path.display()))?;
    conn.busy_timeout(std::time::Duration::from_secs(10))?;
    conn.execute_batch("PRAGMA foreign_keys = ON;")?;
    cxtasks_core::db::schema::initialize(&conn).context("schema migration failed")?;

    // Applied on every start, so the container's configuration is the truth
    // rather than whatever the database was last told. Turning it OFF is
    // deliberate too: a node demoted back to local must stop claiming the role.
    cxtasks_core::sync::state::set_canonical(&conn, config.canonical)
        .context("could not record this node's role")?;

    log::info!(
        "cxtasks-server: host {} · db {} · schema v{} · wire v{} · TZ {} · role {}",
        cxtasks_core::host::host_id(),
        db_path.display(),
        cxtasks_core::db::schema::CURRENT_VERSION,
        cxtasks_core::db::schema::SYNC_PROTOCOL_VERSION,
        config.config_tz(),
        if config.canonical { "canonical" } else { "local" },
    );

    let push = push::Push::from_env(db_path.parent().unwrap_or(std::path::Path::new(".")));

    // `cxtasks-server --push-check [development|production]`: ask Apple whether
    // the key, team and topic are accepted, then exit. Reaches no phone.
    let argv: Vec<String> = std::env::args().collect();
    if argv.get(1).map(String::as_str) == Some("--push-check") {
        let Some(push) = push else {
            anyhow::bail!("push is not configured (CXTASKS_APNS_KEY_FILE / CXTASKS_APNS_KEY_ID)");
        };
        let env = argv.get(2).map(String::as_str).unwrap_or("development");
        println!("{env}: {}", push.check(env).await);
        return Ok(());
    }

    let bind = config.bind.clone();
    let state = Arc::new(ServerState { db: Mutex::new(conn), config, push: push.clone() });
    if let Some(push) = push {
        tokio::spawn(push::run(state.clone(), push));
    }

    let app = Router::new()
        // Auth-OPTIONAL on purpose: a client has to be able to tell "sync is
        // turned off here" from "I am not paired", and asking it to
        // authenticate before it can learn that makes the two indistinguishable.
        .route("/health", get(rpc::health))
        .route("/rpc", post(rpc::rpc))
        // Replication. Full scope only — a board token edits tasks, it does not
        // overwrite the database or mint T-number ranges.
        .route("/sync/info", get(sync::info))
        .route("/sync/snapshot", get(sync::snapshot))
        .route("/sync/push", post(sync::push))
        .route("/sync/seed", post(sync::seed))
        .route("/sync/reconcile", post(sync::reconcile_now))
        .route("/sync/pair", post(sync::pair_with))
        .route("/sync/lease", post(sync::lease))
        // Attachment BYTES, outside `/sync/*`; GET takes a board token, POST full (see
        // `attachments.rs`).
        // `missing` is declared first so it stays a route, not a filename.
        .route("/attachments/missing", get(attachments::missing))
        .route(
            "/attachments/{stored_name}",
            get(attachments::get).post(attachments::put),
        )
        // The snapshot is ~850 KB of JSON and compresses about 2.6x. Applied
        // to every route rather than just that one: it is negotiated, so a
        // client that does not ask still gets plain bytes.
        .layer(tower_http::compression::CompressionLayer::new().gzip(true))
        .with_state(state);

    let listener = tokio::net::TcpListener::bind(&bind)
        .await
        .with_context(|| format!("could not bind {bind}"))?;
    log::info!("listening on {bind}");
    axum::serve(listener, app).await?;
    Ok(())
}
