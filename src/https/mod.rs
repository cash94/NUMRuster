//! HTTPS listener for access from outside the local network.
mod acme;
mod certificate;

use crate::{config::Config, files::Paths, web::App};
use anyhow::{Context, Result, ensure};
use axum::{
    Extension, Form, Router,
    extract::{ConnectInfo, Request, State},
    http::{HeaderMap, HeaderValue, Method, StatusCode, header},
    middleware::{self, Next},
    response::{Html, IntoResponse, Redirect, Response},
    routing::get,
};
pub use certificate::Own;
use certificate::{Certificates, acme_file, days_left};
use hyper_util::{
    rt::{TokioIo, TokioTimer},
    service::TowerToHyperService,
};
use ring::{
    digest::{SHA256, digest},
    rand::{SecureRandom, SystemRandom},
};
use rustls::{ServerConfig, crypto::CryptoProvider};
use serde::Deserialize;
use std::{
    collections::HashMap,
    net::{IpAddr, SocketAddr},
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};
use tokio::{net::TcpListener, time::timeout};
use tokio_rustls::TlsAcceptor;

const LOGIN: &str = include_str!("../../web/public/login.html");
const COOKIE: &str = "__Host-numruster";
const SESSION: Duration = Duration::from_secs(12 * 60 * 60);
const MAX_SESSIONS: usize = 64;
const SLOW_CLIENT: Duration = Duration::from_secs(10);
const MAX_CONNECTIONS: usize = 128;
const MAX_PER_CLIENT: usize = 16;

/// Marks a request that passed the password check on the HTTPS listener.
#[derive(Clone, Copy)]
pub struct Remote;

/// rustls prefers aws-lc for its post-quantum key exchange, but only ring builds
/// for every supported platform.
#[allow(deprecated)]
fn provider() -> CryptoProvider {
    rustls::crypto::ring::default_provider()
}

fn random<const N: usize>() -> Result<[u8; N]> {
    let mut bytes = [0; N];
    SystemRandom::new()
        .fill(&mut bytes)
        .ok()
        .context("system random generator failed")?;
    Ok(bytes)
}

fn hash(text: &str) -> String {
    hex(digest(&SHA256, text.as_bytes()).as_ref())
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// Create a password with 125 random bits and store it in the configuration.
pub fn new_password(paths: &Paths) -> Result<String> {
    const ALPHABET: &[u8; 32] = b"abcdefghijkmnpqrstuvwxyz23456789";
    let mut password = String::new();
    for (i, byte) in random::<25>()?.into_iter().enumerate() {
        if i > 0 && i % 5 == 0 {
            password.push('-');
        }
        password.push(ALPHABET[usize::from(byte) % ALPHABET.len()].into());
    }
    Config::store_password(&paths.config, &password)?;
    Ok(password)
}

/// The first start creates a password. Later only `--new-password` changes it.
pub fn ensure_password(paths: &Paths) -> Result<()> {
    if Config::read(&paths.config)?.httpspassword.is_empty() {
        new_password(paths).context("cannot store a new HTTPS password")?;
        tracing::info!("new HTTPS password created, see httpspassword in config.yml");
    }
    Ok(())
}

/// Session tokens are kept in memory as hashes. Each one is tied to the
/// password, so replacing or deleting the password ends every session.
#[derive(Clone)]
struct Access {
    paths: Paths,
    sessions: Arc<Mutex<HashMap<String, (Instant, String)>>>,
}

impl Access {
    fn password(&self) -> Option<String> {
        let cfg = Config::read(&self.paths.config).ok()?;
        cfg.strong_password().map(hash)
    }

    fn login(&self, password: &str) -> Result<Option<String>> {
        // Both sides are SHA-256 results, so comparison time reveals nothing useful.
        let Some(current) = self.password().filter(|p| *p == hash(password.trim())) else {
            return Ok(None);
        };
        let token = hex(&random::<32>()?);
        let now = Instant::now();
        let mut sessions = self.sessions.lock().unwrap();
        sessions.retain(|_, (expires, _)| *expires > now);
        if sessions.len() >= MAX_SESSIONS
            && let Some(oldest) = sessions
                .iter()
                .min_by_key(|(_, (expires, _))| *expires)
                .map(|(key, _)| key.clone())
        {
            sessions.remove(&oldest);
        }
        sessions.insert(hash(&token), (now + SESSION, current));
        Ok(Some(token))
    }

    fn allows(&self, headers: &HeaderMap) -> bool {
        let Some(token) = session_token(headers) else {
            return false;
        };
        let session = self.sessions.lock().unwrap().get(&hash(token)).cloned();
        session.is_some_and(|(expires, password)| {
            expires > Instant::now() && self.password() == Some(password)
        })
    }
}

fn session_token(headers: &HeaderMap) -> Option<&str> {
    headers
        .get_all(header::COOKIE)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .flat_map(|v| v.split(';'))
        .find_map(|c| c.trim().strip_prefix(COOKIE)?.strip_prefix('='))
}

fn same_origin(headers: &HeaderMap) -> bool {
    let host = headers.get(header::HOST).and_then(|h| h.to_str().ok());
    let origin = headers.get(header::ORIGIN).map(HeaderValue::to_str);
    match (host, origin) {
        (Some(_), None) => !headers
            .get("sec-fetch-site")
            .is_some_and(|site| site != "same-origin" && site != "none"),
        (Some(host), Some(Ok(origin))) => origin == format!("https://{host}"),
        _ => false,
    }
}

pub fn router(app: App, paths: Paths) -> Router {
    let access = Access {
        paths,
        sessions: Arc::default(),
    };
    app.remote_routes()
        .merge(
            Router::new()
                .route("/login", get(login_page).post(login))
                .route("/logout", axum::routing::post(logout))
                .with_state(access.clone()),
        )
        .layer(middleware::from_fn_with_state(access, guard))
}

async fn guard(State(access): State<Access>, mut request: Request, next: Next) -> Response {
    let path = request.uri().path();
    let reads = matches!(*request.method(), Method::GET | Method::HEAD);
    let public =
        path == "/login" || (reads && (path.starts_with("/css/") || path.starts_with("/img/")));
    let mut response = if !reads && !same_origin(request.headers()) {
        StatusCode::FORBIDDEN.into_response()
    } else if public || access.allows(request.headers()) {
        if !public {
            request.extensions_mut().insert(Remote);
        }
        if reads {
            next.run(request).await
        } else {
            timeout(SLOW_CLIENT, next.run(request))
                .await
                .unwrap_or_else(|_| StatusCode::REQUEST_TIMEOUT.into_response())
        }
    } else if matches!(path, "/" | "/settings" | "/settings/") {
        Redirect::to("/login").into_response()
    } else {
        StatusCode::UNAUTHORIZED.into_response()
    };
    let headers = response.headers_mut();
    for (name, value) in [
        ("cache-control", "no-store"),
        ("x-frame-options", "DENY"),
        ("x-content-type-options", "nosniff"),
        // "no-referrer" would make browsers send "Origin: null" with forms.
        ("referrer-policy", "same-origin"),
        (
            "content-security-policy",
            "default-src 'self'; script-src 'self' 'unsafe-inline'; \
             style-src 'self' 'unsafe-inline' https://fonts.googleapis.com; \
             font-src https://fonts.gstatic.com; img-src 'self' data:; object-src 'none'; \
             base-uri 'none'; form-action 'self'; frame-ancestors 'none'",
        ),
    ] {
        headers.insert(name, HeaderValue::from_static(value));
    }
    response
}

async fn login_page() -> Html<String> {
    Html(LOGIN.replace("<!-- message -->", ""))
}

#[derive(Deserialize)]
struct Login {
    password: String,
}

async fn login(
    State(access): State<Access>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    Form(form): Form<Login>,
) -> Response {
    match access.login(&form.password) {
        Ok(Some(token)) => {
            tracing::info!(ip = %peer.ip(), "HTTPS login");
            let age = SESSION.as_secs();
            let cookie = format!(
                "{COOKIE}={token}; Path=/; Max-Age={age}; Secure; HttpOnly; SameSite=Strict"
            );
            ([(header::SET_COOKIE, cookie)], Redirect::to("/")).into_response()
        }
        Ok(None) => {
            tracing::warn!(ip = %peer.ip(), "HTTPS login rejected");
            tokio::time::sleep(Duration::from_secs(1)).await;
            let page = LOGIN.replace("<!-- message -->", "Неверный пароль");
            (StatusCode::UNAUTHORIZED, Html(page)).into_response()
        }
        Err(_) => StatusCode::INTERNAL_SERVER_ERROR.into_response(),
    }
}

async fn logout(State(access): State<Access>, headers: HeaderMap) -> Response {
    if let Some(token) = session_token(&headers) {
        access.sessions.lock().unwrap().remove(&hash(token));
    }
    let cookie = format!("{COOKIE}=; Path=/; Max-Age=0; Secure; HttpOnly; SameSite=Strict");
    ([(header::SET_COOKIE, cookie)], Redirect::to("/login")).into_response()
}

/// Counts open connections per client. An IPv6 client usually owns a whole /64.
#[derive(Clone, Default)]
struct Connections(Arc<Mutex<HashMap<IpAddr, usize>>>);

struct Slot(Connections, IpAddr);

impl Connections {
    fn slot(&self, ip: IpAddr) -> Option<Slot> {
        let client = match ip.to_canonical() {
            IpAddr::V6(ip) => IpAddr::V6((u128::from(ip) >> 64 << 64).into()),
            ip => ip,
        };
        let mut open = self.0.lock().unwrap();
        let own = open.get(&client).copied().unwrap_or(0);
        if own >= MAX_PER_CLIENT || open.values().sum::<usize>() >= MAX_CONNECTIONS {
            return None;
        }
        open.insert(client, own + 1);
        Some(Slot(self.clone(), client))
    }
}

impl Drop for Slot {
    fn drop(&mut self) {
        let mut open = self.0.0.lock().unwrap();
        if let Some(count) = open.get_mut(&self.1) {
            *count -= 1;
            if *count == 0 {
                open.remove(&self.1);
            }
        }
    }
}

pub struct Server {
    listener: TcpListener,
    tls: TlsAcceptor,
    certificates: Arc<Certificates>,
    router: Router,
}

impl Server {
    pub async fn bind(addr: SocketAddr, app: App, paths: Paths, own: Option<Own>) -> Result<Self> {
        ensure!(
            Config::read(&paths.config)?.strong_password().is_some(),
            "httpspassword is shorter than 16 characters, create one with --new-password"
        );
        Self::listen(addr, own, &paths, router(app, paths.clone())).await
    }

    async fn listen(
        addr: SocketAddr,
        own: Option<Own>,
        paths: &Paths,
        router: Router,
    ) -> Result<Self> {
        let certificates =
            Certificates::open(paths.state.join("tls"), paths.config.clone(), own.clone())?;
        let certificates = Arc::new(certificates);
        let mut config = ServerConfig::builder_with_provider(Arc::new(provider()))
            .with_protocol_versions(&[&rustls::version::TLS13])?
            .with_no_client_auth()
            .with_cert_resolver(certificates.clone());
        config.alpn_protocols = vec![b"http/1.1".to_vec(), acme::ALPN.to_vec()];
        let listener = TcpListener::bind(addr)
            .await
            .with_context(|| format!("listen on {addr}"))?;
        tracing::info!(%addr, sha256 = certificates.fingerprint(), "HTTPS server ready");
        Ok(Self {
            listener,
            tls: TlsAcceptor::from(Arc::new(config)),
            certificates,
            router,
        })
    }

    pub async fn run(self) {
        let certificates = self.certificates.clone();
        tokio::join!(self.accept(), certificates.maintain());
    }

    async fn accept(self) {
        let connections = Connections::default();
        loop {
            let Ok((stream, peer)) = self.listener.accept().await else {
                // For example, too many open files. Do not spin.
                tokio::time::sleep(Duration::from_millis(100)).await;
                continue;
            };
            let Some(slot) = connections.slot(peer.ip()) else {
                continue;
            };
            let tls = self.tls.clone();
            let router = self.router.clone().layer(Extension(ConnectInfo(peer)));
            tokio::spawn(async move {
                let _slot = slot;
                let Ok(Ok(stream)) = timeout(SLOW_CLIENT, tls.accept(stream)).await else {
                    return;
                };
                // The certificate check of Let's Encrypt ends with the handshake.
                if stream.get_ref().1.alpn_protocol() == Some(acme::ALPN) {
                    return;
                }
                let _ = hyper::server::conn::http1::Builder::new()
                    .timer(TokioTimer::new())
                    .header_read_timeout(SLOW_CLIENT)
                    .max_buf_size(32 * 1024)
                    .serve_connection(TokioIo::new(stream), TowerToHyperService::new(router))
                    .await;
            });
        }
    }
}

/// Replace the Let's Encrypt certificate now. A running server answers the
/// validation request and loads the new file by itself. Otherwise listen here.
pub async fn new_certificate(addr: SocketAddr, paths: &Paths) -> Result<String> {
    let name = Config::read(&paths.config)?
        .certificate_name()?
        .context("set domain in config.yml or in the settings first")?;
    let dir = paths.state.join("tls");
    let listener = match Server::listen(addr, None, paths, Router::new()).await {
        Ok(server) => Some(server.accept()),
        Err(error)
            if error
                .downcast_ref::<std::io::Error>()
                .is_some_and(|e| e.kind() == std::io::ErrorKind::AddrInUse) =>
        {
            None
        }
        Err(error) => return Err(error),
    };
    let listener = async {
        match listener {
            Some(accept) => accept.await,
            None => std::future::pending().await,
        }
    };
    tokio::select! {
        result = acme::obtain(&dir, &name) => result?,
        () = listener => {}
    }
    let days = days_left(&acme_file(&dir, &name))?;
    Ok(format!(
        "{name}: сертификат получен, действует дней: {days}"
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn limits_connections_per_client_and_releases_them() {
        let open = Connections::default();
        let ip = |s: &str| s.parse::<IpAddr>().unwrap();
        let mut slots: Vec<_> = (0..MAX_PER_CLIENT)
            .map(|n| open.slot(ip(&format!("2001:db8::{n:x}"))).unwrap())
            .collect();
        assert!(open.slot(ip("2001:db8::ffff")).is_none());
        assert!(open.slot(ip("2001:db8:0:1::1")).is_some());
        slots.pop();
        assert!(open.slot(ip("2001:db8::ffff")).is_some());
        drop(slots);
        assert!(open.0.lock().unwrap().is_empty());
        let all: Vec<_> = (0..MAX_CONNECTIONS)
            .map(|n| open.slot(ip(&format!("192.0.2.{n}"))).unwrap())
            .collect();
        assert!(open.slot(ip("198.51.100.1")).is_none());
        drop(all);
    }
}
