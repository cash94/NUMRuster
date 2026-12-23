use crate::web::App;
use axum::{Json, Router, extract::State, routing::get};
use serde_json::{Value, json};
use std::time::Duration;
use tokio::{net::TcpListener, runtime::Handle};

fn snapshot(app: &App) -> Value {
    let status = std::fs::read_to_string("/proc/self/status").unwrap_or_default();
    let number = |key: &str| {
        status
            .lines()
            .find_map(|line| line.strip_prefix(key))?
            .split_whitespace()
            .next()?
            .parse::<u64>()
            .ok()
    };
    let metrics = Handle::current().metrics();
    json!({
        "version":env!("CARGO_PKG_VERSION"),
        "torrents":app.catalog.borrow().rows.len(),
        "rss_bytes":number("VmRSS:").map(|v|v*1024),
        "threads":number("Threads:"),
        "workers":metrics.num_workers(),
        "tasks":metrics.num_alive_tasks(),
    })
}

async fn metrics(State(app): State<App>) -> Json<Value> {
    Json(snapshot(&app))
}

pub async fn start(app: App) -> anyhow::Result<()> {
    let listener = TcpListener::bind("127.0.0.1:6060").await?;
    let router = Router::new()
        .route("/debug/metrics", get(metrics))
        .with_state(app.clone());
    tracing::info!("diagnostics at http://127.0.0.1:6060/debug/metrics");
    tokio::spawn(async move {
        if let Err(err) = axum::serve(listener, router).await {
            tracing::warn!(%err, "diagnostic HTTP server failed");
        }
    });
    tokio::spawn(async move {
        let mut timer = tokio::time::interval(Duration::from_secs(30));
        loop {
            timer.tick().await;
            tracing::info!(stats=%snapshot(&app), "runtime");
        }
    });
    Ok(())
}
