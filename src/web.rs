use crate::{config::Config, files::Paths, model::PublicRows, search::Catalog};
use axum::{
    Json, Router,
    body::Body,
    extract::{ConnectInfo, DefaultBodyLimit, Query, Request, State, rejection::JsonRejection},
    http::{StatusCode, Uri, header},
    middleware::{self, Next},
    response::{Html, IntoResponse, Response},
    routing::get,
};
use futures_util::{StreamExt, stream};
use serde_json::json;
use std::{
    collections::HashMap,
    net::{IpAddr, SocketAddr},
    sync::Arc,
};
use tokio::sync::{Mutex, Semaphore, watch};
mod download;

include!(concat!(env!("OUT_DIR"), "/assets.rs"));
const HOME: &str = include_str!("../web/public/index.html");
const SETTINGS: &str = include_str!("../web/public/settings.html");

#[derive(Clone)]
pub struct App {
    pub paths: Paths,
    pub catalog: watch::Sender<Arc<Catalog>>,
    pub port: String,
    saving: Arc<Mutex<()>>,
    searches: Arc<Semaphore>,
}

impl App {
    pub fn new(paths: Paths, catalog: Arc<Catalog>, port: String) -> Self {
        Self {
            paths,
            catalog: watch::channel(catalog).0,
            port,
            saving: Arc::default(),
            searches: Arc::new(Semaphore::new(
                std::thread::available_parallelism()
                    .map(usize::from)
                    .unwrap_or(2),
            )),
        }
    }

    pub fn router(self) -> Router {
        let admin = Router::new()
            .route("/settings", get(|| async { Html(SETTINGS) }))
            .route("/settings/", get(|| async { Html(SETTINGS) }))
            .route("/api/settings", get(load).post(save))
            .layer(DefaultBodyLimit::max(64 * 1024))
            .route_layer(middleware::from_fn(local_only));
        Router::new()
            .merge(admin)
            .route("/", get(home))
            .route("/search", get(search))
            .route("/releases/{*path}", get(download::release))
            .fallback(get(static_file))
            .with_state(self)
    }
}

fn error(status: StatusCode, message: &str) -> Response {
    (status, Json(json!({"error":message}))).into_response()
}

fn is_local(request: &Request) -> bool {
    let Some(ConnectInfo(peer)) = request.extensions().get::<ConnectInfo<SocketAddr>>() else {
        return false;
    };
    let headers = request.headers();
    if !peer.ip().to_canonical().is_loopback()
        || headers.keys().any(|k| {
            matches!(k.as_str(), "forwarded" | "x-real-ip")
                || k.as_str().starts_with("x-forwarded-")
        })
    {
        return false;
    }
    let Some(host) = headers.get(header::HOST).and_then(|h| h.to_str().ok()) else {
        return false;
    };
    let Ok(authority) = host.parse::<axum::http::uri::Authority>() else {
        return false;
    };
    let name = authority.host().trim_matches(['[', ']']);
    if !name.eq_ignore_ascii_case("localhost")
        && !name
            .parse::<IpAddr>()
            .is_ok_and(|ip| ip.to_canonical().is_loopback())
    {
        return false;
    }
    if let Some(origin) = headers.get(header::ORIGIN)
        && origin.to_str().ok() != Some(&format!("http://{host}"))
    {
        return false;
    }
    !headers
        .get("sec-fetch-site")
        .is_some_and(|v| v == "cross-site")
}

async fn local_only(request: Request, next: Next) -> Response {
    if !is_local(&request) {
        return error(
            StatusCode::FORBIDDEN,
            "settings are only available on localhost",
        );
    }
    let mut response = next.run(request).await;
    let headers = response.headers_mut();
    headers.insert(header::CACHE_CONTROL, "no-store".parse().unwrap());
    headers.insert("x-frame-options", "DENY".parse().unwrap());
    response
}

async fn home(req: Request) -> Response {
    if is_local(&req) {
        Html(HOME).into_response()
    } else {
        Html(HOME.replace(
            r#"<a class="nav-button" href="/settings">Настройки</a>"#,
            "",
        ))
        .into_response()
    }
}

async fn static_file(uri: Uri) -> Response {
    match asset(uri.path()) {
        Some((mime, bytes)) => ([(header::CONTENT_TYPE, mime)], bytes).into_response(),
        None => StatusCode::NOT_FOUND.into_response(),
    }
}

async fn search(State(app): State<App>, Query(params): Query<HashMap<String, String>>) -> Response {
    let Some(query) = params.get("query").cloned() else {
        return StatusCode::BAD_REQUEST.into_response();
    };
    let Ok(permit) = app.searches.acquire_owned().await else {
        return StatusCode::SERVICE_UNAVAILABLE.into_response();
    };
    let catalog = app.catalog.borrow().clone();
    let result = tokio::task::spawn_blocking(move || {
        let _permit = permit;
        let Ok(cfg) = Config::read(&app.paths.config) else {
            return error(StatusCode::INTERNAL_SERVER_ERROR, "cannot read config.yml");
        };
        if cfg.validate_host().is_err() {
            return error(StatusCode::INTERNAL_SERVER_ERROR, "invalid tracker host");
        }
        let ids = catalog.find_ids(&query);
        search_response(catalog, ids, cfg.host)
    })
    .await;
    result.unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())
}

fn search_response(catalog: Arc<Catalog>, ids: Vec<u32>, host: String) -> Response {
    const CHUNK: usize = 128;
    let rows = |ids: &[u32]| {
        ids.iter()
            .map(|&i| catalog.rows[i as usize].as_ref())
            .collect::<Vec<_>>()
    };
    if ids.len() <= CHUNK {
        return Json(PublicRows {
            rows: &rows(&ids),
            host: &host,
        })
        .into_response();
    }
    // Stream one JSON array, keeping the original snapshot alive as long as
    // the client needs it. No blocking worker is held by a slow reader.
    let chunks = stream::iter((0..ids.len()).step_by(CHUNK)).map(move |start| {
        let end = (start + CHUNK).min(ids.len());
        let refs: Vec<_> = ids[start..end]
            .iter()
            .map(|&i| catalog.rows[i as usize].as_ref())
            .collect();
        let mut bytes = serde_json::to_vec(&PublicRows {
            rows: &refs,
            host: &host,
        })?;
        if start > 0 {
            bytes[0] = b',';
        }
        if end < ids.len() {
            bytes.pop();
        }
        Ok::<_, serde_json::Error>(bytes)
    });
    (
        [(header::CONTENT_TYPE, "application/json")],
        Body::from_stream(chunks),
    )
        .into_response()
}

fn settings_response(port: &str, settings: Config) -> Response {
    Json(json!({ "restart_required": port != settings.port, "settings": settings })).into_response()
}

async fn load(State(app): State<App>) -> Response {
    match Config::read(&app.paths.config) {
        Ok(cfg) => settings_response(&app.port, cfg),
        Err(_) => error(StatusCode::INTERNAL_SERVER_ERROR, "cannot read config.yml"),
    }
}

async fn save(State(app): State<App>, payload: Result<Json<Config>, JsonRejection>) -> Response {
    let Ok(Json(mut cfg)) = payload else {
        return error(StatusCode::BAD_REQUEST, "invalid settings payload");
    };
    cfg.normalize();
    if let Err(err) = cfg
        .validate()
        .and_then(|_| cfg.clone().require_keys(&app.paths))
    {
        return error(StatusCode::BAD_REQUEST, &err.to_string());
    }
    let guard = app.saving.lock_owned().await;
    tokio::task::spawn_blocking(move || {
        let _guard = guard;
        match cfg.save(&app.paths.config) {
            Ok(()) => settings_response(&app.port, cfg),
            Err(_) => error(StatusCode::INTERNAL_SERVER_ERROR, "cannot write config.yml"),
        }
    })
    .await
    .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())
}
