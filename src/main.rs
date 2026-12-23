use anyhow::{Context, Result};
use numruster::{
    cli::{self, Mode},
    config::Config,
    diagnostics,
    jobs::Jobs,
};
use std::{future::IntoFuture, net::SocketAddr};
use tokio::{net::TcpListener, signal};
use tracing_subscriber::EnvFilter;

#[tokio::main]
async fn main() -> Result<()> {
    let Some(options) = cli::parse(std::env::args().skip(1))? else {
        return Ok(());
    };
    tracing_subscriber::fmt()
        .with_env_filter(
            EnvFilter::try_from_default_env().unwrap_or_else(|_| "numruster=info".into()),
        )
        .with_target(false)
        .with_ansi(false)
        .init();
    let cfg = Config::runtime(&options.paths, &options.overrides)?;
    if options.mode == Mode::Check {
        numruster::http::Http::new(&cfg, &options.paths)?;
        println!("Configuration OK, port {}", cfg.port);
        return Ok(());
    }

    let addr = SocketAddr::new(options.bind, cfg.port.parse()?);
    tracing::info!(version = env!("CARGO_PKG_VERSION"), "starting NUMRuster");
    let jobs = Jobs::open(options.paths, options.overrides, cfg.port)?;
    if options.profile {
        diagnostics::start(jobs.app.clone())
            .await
            .context("start diagnostics")?;
    }
    if let Mode::Once(selection) = options.mode {
        return jobs.run_all(&selection).await;
    }

    let listener = TcpListener::bind(addr)
        .await
        .with_context(|| format!("listen on {addr}"))?;
    tracing::info!(%addr, "web server ready");
    let service = jobs
        .app
        .clone()
        .router()
        .into_make_service_with_connect_info::<SocketAddr>();
    let web = axum::serve(listener, service)
        .with_graceful_shutdown(shutdown())
        .into_future();
    tokio::select! {
        result = web => result.context("HTTP server"),
        result = jobs.schedule(), if options.mode == Mode::Server => result,
    }
}

async fn shutdown() {
    #[cfg(unix)]
    {
        let mut term = signal::unix::signal(signal::unix::SignalKind::terminate())
            .expect("register SIGTERM handler");
        tokio::select! { _ = signal::ctrl_c() => {}, _ = term.recv() => {} }
    }
    #[cfg(not(unix))]
    let _ = signal::ctrl_c().await;
    tracing::info!("stopping NUMRuster");
}
