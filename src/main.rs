//! Dropboard — self-hosted drag-and-drop whiteboard.
//!
//! Modules:
//! - `api`   : HTTP handlers and app state
//! - `db`    : SQLite access layer
//! - `store` : on-disk file storage
//! - `web`   : shared helpers: error type, response headers, input validation

mod api;
mod db;
mod store;
mod web;

use std::{path::PathBuf, sync::Arc, time::Duration};

use axum::{
    extract::DefaultBodyLimit,
    http::{header, HeaderValue},
    routing::{get, post, put},
    Router,
};
use rusqlite::params;
use tower_http::{set_header::SetResponseHeaderLayer, trace::TraceLayer};

use crate::{
    api::{App, MB},
    db::Db,
    store::Store,
};

/// Expired-item purge interval
const PURGE_INTERVAL: Duration = Duration::from_secs(60);

struct Config {
    data_dir: PathBuf,
    port: u16,
    max_upload: u64,
    max_text: usize,
}

impl Config {
    fn from_env() -> Self {
        fn env<T: std::str::FromStr>(key: &str) -> Option<T> {
            std::env::var(key).ok().and_then(|v| v.trim().parse().ok())
        }
        Self {
            data_dir: PathBuf::from(std::env::var("DATA_DIR").unwrap_or_else(|_| "/data".into())),
            port: env("PORT").unwrap_or(8080),
            max_upload: env::<u64>("MAX_UPLOAD_MB").filter(|v| *v > 0).unwrap_or(100) * MB,
            max_text: env::<usize>("MAX_TEXT_KB").filter(|v| *v > 0).unwrap_or(1024) * 1024,
        }
    }
}

fn fatal(msg: impl std::fmt::Display) -> ! {
    tracing::error!("{msg}");
    eprintln!("{msg}");
    std::process::exit(1);
}

#[tokio::main]
async fn main() {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| "info".into()),
        )
        .init();

    let cfg = Config::from_env();

    // ---- Storage init ----
    let files_dir = cfg.data_dir.join("files");
    if let Err(e) = std::fs::create_dir_all(&files_dir) {
        fatal(format!(
            "cannot create data dir {files_dir:?}: {e} \
             (容器以 UID 65534 运行，请先在宿主机执行 chown -R 65534:65534 ./data)"
        ));
    }
    let db = Db::open(&cfg.data_dir.join("dropboard.db"))
        .unwrap_or_else(|e| fatal(format!("open db: {e}")));

    // Single board: the page opens straight into it
    db.run_blocking(|c| {
        c.execute(
            "INSERT OR IGNORE INTO boards (id, name, created) VALUES ('default', '白板', ?1)",
            params![api::now()],
        )
    })
    .unwrap_or_else(|e| fatal(format!("init board: {e}")));
    if let Err(e) = std::fs::create_dir_all(files_dir.join("default")) {
        fatal(format!("create board dir: {e}"));
    }

    let store = Store::new(files_dir);
    if let Err(e) = store.prepare(&db) {
        // A failed storage check must not stop the server; just log it
        tracing::warn!("storage check failed: {e}");
    }

    let app = Arc::new(App::new(db, store, cfg.max_upload, cfg.max_text));

    // ---- Background purge ----
    {
        let app = Arc::clone(&app);
        tokio::spawn(async move {
            let mut tick = tokio::time::interval(PURGE_INTERVAL);
            loop {
                tick.tick().await;
                if let Err(e) = api::purge_expired(&app).await {
                    tracing::warn!("purge failed: {e:?}");
                }
            }
        });
    }

    // ---- Routes ----
    // Text endpoints get their own body limit; uploads are relaxed to "file limit + 1 MB form overhead"
    let text_limit = DefaultBodyLimit::max(cfg.max_text + 64 * 1024);
    let upload_limit = DefaultBodyLimit::max((cfg.max_upload + MB) as usize);

    let router = Router::new()
        .route("/", get(api::index))
        .route("/b/{id}", get(api::index)) // keep old links working
        .route("/logo.svg", get(api::logo))
        .route("/healthz", get(api::healthz))
        .route("/api/config", get(api::config))
        .route("/api/boards/{id}/items", get(api::list_items))
        .route("/api/boards/{id}/upload", post(api::upload).layer(upload_limit))
        .route("/api/text", post(api::create_text).layer(text_limit.clone()))
        .route(
            "/api/items/{board}/{id}",
            put(api::update_item).delete(api::delete_item),
        )
        .route(
            "/api/items/{board}/{id}/text",
            get(api::get_text).put(api::update_text).layer(text_limit),
        )
        .route("/api/items/{board}/{id}/name", put(api::rename_item))
        .route("/api/download/{board}/{id}", get(api::download))
        .route("/api/view/{board}/{id}", get(api::view))
        .route("/api/purge", post(api::purge_now))
        // Baseline security headers (a reverse proxy may override them; this covers direct access)
        .layer(SetResponseHeaderLayer::if_not_present(
            header::X_CONTENT_TYPE_OPTIONS,
            HeaderValue::from_static("nosniff"),
        ))
        .layer(SetResponseHeaderLayer::if_not_present(
            header::REFERRER_POLICY,
            HeaderValue::from_static("no-referrer"),
        ))
        .layer(SetResponseHeaderLayer::if_not_present(
            header::X_FRAME_OPTIONS,
            HeaderValue::from_static("DENY"),
        ))
        // Access log: emitted when RUST_LOG=info,tower_http=debug
        .layer(TraceLayer::new_for_http())
        .with_state(app);

    let addr = std::net::SocketAddr::from(([0, 0, 0, 0], cfg.port));
    let listener = tokio::net::TcpListener::bind(addr)
        .await
        .unwrap_or_else(|e| fatal(format!("bind {addr}: {e}")));
    tracing::info!(
        "dropboard {} listening on http://{addr} (data: {:?}, upload ≤ {} MB, text ≤ {} KB)",
        env!("CARGO_PKG_VERSION"),
        cfg.data_dir,
        cfg.max_upload / MB,
        cfg.max_text / 1024
    );

    if let Err(e) = axum::serve(listener, router)
        .with_graceful_shutdown(shutdown_signal())
        .await
    {
        fatal(format!("server error: {e}"));
    }
    tracing::info!("bye");
}

/// Exit gracefully on Ctrl-C or SIGTERM (docker stop),
/// instead of waiting the full 10 seconds and getting SIGKILLed.
async fn shutdown_signal() {
    let ctrl_c = async {
        let _ = tokio::signal::ctrl_c().await;
    };

    #[cfg(unix)]
    let terminate = async {
        use tokio::signal::unix::{signal, SignalKind};
        match signal(SignalKind::terminate()) {
            Ok(mut s) => {
                s.recv().await;
            }
            Err(_) => std::future::pending::<()>().await,
        }
    };
    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();

    tokio::select! {
        _ = ctrl_c => {},
        _ = terminate => {},
    }
    tracing::info!("shutdown signal received, draining connections…");
}
