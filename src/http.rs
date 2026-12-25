use crate::{
    config::{Config, validate_proxy},
    files::{Paths, optional_file},
};
use anyhow::{Context, Result, anyhow, ensure};
use axum::http::HeaderValue;
use futures_util::{StreamExt, future::BoxFuture};
use reqwest::{Client, Proxy, redirect::Policy};
use serde_json::{Value, json};
use std::{
    sync::{
        Arc, OnceLock,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};
use url::Url;

const TMDB: &str = "https://api.themoviedb.org/3/";
const KINOPOISK: &str = "https://kinopoiskapiunofficial.tech/api/v2.2/films";
const DEFAULT_MODEL: &str = "gemini-3.5-flash-lite";

fn model_url(model: &str) -> Result<Url> {
    ensure!(
        !model.is_empty()
            && model
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'-' | b'.' | b'_')),
        "invalid GEMINI_MODEL name"
    );
    Ok(Url::parse(&format!(
        "https://generativelanguage.googleapis.com/v1beta/models/{model}:generateContent"
    ))?)
}

fn secret(text: &str) -> Result<HeaderValue> {
    let mut value = HeaderValue::from_str(text).context("invalid key header")?;
    value.set_sensitive(true);
    Ok(value)
}
const BODY_LIMIT: usize = 16 * 1024 * 1024;

#[derive(Debug, Copy, Clone, PartialEq, Eq)]
pub enum Service {
    Tracker,
    Tmdb,
    Gemini,
    Image,
    Kinopoisk,
}

#[derive(Debug)]
struct HttpStatus(Service, u16);

impl std::fmt::Display for HttpStatus {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{:?} HTTP {}", self.0, self.1)
    }
}

impl std::error::Error for HttpStatus {}

pub(crate) fn not_found(err: &anyhow::Error) -> bool {
    matches!(err.downcast_ref::<HttpStatus>(), Some(HttpStatus(_, 404)))
}

/// Kinopoisk answers 402 when the quota of the key is used up.
pub(crate) fn out_of_quota(err: &anyhow::Error) -> bool {
    matches!(err.downcast_ref::<HttpStatus>(), Some(HttpStatus(_, 402)))
}

/// The Gemini requests-per-day quota is used up. Retrying before the reset is useless.
#[derive(Debug)]
pub(crate) struct DailyQuota;

impl std::fmt::Display for DailyQuota {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Gemini daily quota exhausted until midnight Pacific time")
    }
}

impl std::error::Error for DailyQuota {}

/// Read a Gemini 429 body: whether the daily quota is exhausted, and otherwise
/// how many seconds the service asks to wait.
fn rate_limit(body: &[u8]) -> (bool, Option<u64>) {
    let data: Value = serde_json::from_slice(body).unwrap_or_default();
    let details = || data["error"]["details"].as_array().into_iter().flatten();
    let daily = details()
        .filter_map(|d| d["violations"].as_array())
        .flatten()
        .filter_map(|v| v["quotaId"].as_str())
        .any(|id| id.contains("PerDay"));
    let delay = details()
        .find_map(|d| {
            d["retryDelay"]
                .as_str()?
                .strip_suffix('s')?
                .parse::<f64>()
                .ok()
        })
        .map(|s| (s.ceil() as u64).saturating_add(1).min(120));
    (daily, delay)
}

pub struct Request {
    pub service: Service,
    pub url: Url,
    pub body: Option<Value>,
}

pub struct Reply {
    pub status: u16,
    pub body: Vec<u8>,
}

pub trait Transport: Send + Sync {
    fn execute<'a>(&'a self, req: &'a Request) -> BoxFuture<'a, Result<Reply>>;
}

/// One way out, with its own connection pools. Proxy lists can be long, so
/// clients are created on first use.
#[derive(Default)]
struct Route {
    proxy: Option<Proxy>,
    following: OnceLock<Client>,
    direct: OnceLock<Client>,
}

struct Network {
    resolver: Option<Arc<crate::nic::NicResolver>>,
    /// Used for services that never go through a proxy.
    plain: Route,
    proxies: Vec<Route>,
    next: AtomicUsize,
    token: HeaderValue,
    key: HeaderValue,
    kinopoisk: HeaderValue,
}

fn proxy_urls(cfg: &Config, list: &str) -> Result<Vec<String>> {
    let mut urls = Vec::new();
    if cfg.useproxy {
        for entry in list
            .lines()
            .map(str::trim)
            .filter(|s| !s.is_empty() && !s.starts_with('#'))
        {
            let url = if entry.contains("://") {
                entry.to_owned()
            } else {
                format!("http://{}", entry.trim_start_matches('/'))
            };
            validate_proxy(&url)?;
            urls.push(url);
        }
    }
    if urls.is_empty() && !cfg.proxy.is_empty() {
        urls.push(cfg.proxy.clone());
    }
    Ok(urls)
}

impl Network {
    fn new(cfg: &Config, paths: &Paths) -> Result<Self> {
        let list = if cfg.useproxy {
            optional_file(&paths.state.join("proxy.list"))?
        } else {
            String::new()
        };
        let proxies = proxy_urls(cfg, &list)?
            .into_iter()
            .map(|url| {
                Ok(Route {
                    proxy: Some(Proxy::all(url).map_err(|_| anyhow!("invalid proxy URL"))?),
                    ..Route::default()
                })
            })
            .collect::<Result<Vec<_>>>()?;
        let resolver = (Url::parse(&cfg.host)?.host_str() == Some(crate::nic::HOST))
            .then(|| Arc::new(crate::nic::NicResolver::default()));
        Ok(Self {
            resolver,
            plain: Route::default(),
            proxies,
            next: AtomicUsize::new(0),
            token: secret(&cfg.tmdbtoken)?,
            key: secret(&cfg.aigkey)?,
            kinopoisk: secret(&cfg.kptoken)?,
        })
    }

    fn client(&self, service: Service) -> Result<&Client> {
        let proxied = matches!(service, Service::Tracker | Service::Tmdb);
        let route = if proxied && !self.proxies.is_empty() {
            let i = self.next.fetch_add(1, Ordering::Relaxed) % self.proxies.len();
            &self.proxies[i]
        } else {
            &self.plain
        };
        // Only the tracker request carries no credentials and may be redirected.
        let (cell, policy) = if service == Service::Tracker {
            (&route.following, Policy::limited(5))
        } else {
            (&route.direct, Policy::none())
        };
        if let Some(client) = cell.get() {
            return Ok(client);
        }
        let mut builder = Client::builder()
            .no_proxy()
            .redirect(policy)
            .connect_timeout(Duration::from_secs(15))
            .timeout(Duration::from_secs(120))
            .pool_max_idle_per_host(20)
            .user_agent(concat!("NUMRuster/", env!("CARGO_PKG_VERSION")));
        if let Some(proxy) = &route.proxy {
            builder = builder.proxy(proxy.clone());
        }
        if let Some(resolver) = &self.resolver {
            builder = builder.dns_resolver(resolver.clone());
        }
        let client = builder
            .build()
            .map_err(|_| anyhow!("cannot create HTTP client"))?;
        Ok(cell.get_or_init(|| client))
    }

    fn prepare(&self, req: &Request) -> Result<reqwest::RequestBuilder> {
        let client = self.client(req.service)?;
        let url = req.url.as_str();
        let builder = match &req.body {
            Some(data) => client.post(url).json(data),
            None => client.get(url),
        };
        Ok(match req.service {
            Service::Tracker => builder.timeout(Duration::from_secs(30)),
            Service::Tmdb => builder
                .header("authorization", &self.token)
                .header("accept", "application/json"),
            Service::Gemini => builder.header("x-goog-api-key", &self.key),
            Service::Image => builder.timeout(Duration::from_secs(60)),
            Service::Kinopoisk => builder
                .timeout(Duration::from_secs(20))
                .header("x-api-key", &self.kinopoisk)
                .header("accept", "application/json"),
        })
    }

    async fn send(&self, req: &Request) -> Result<Reply> {
        let response = self.prepare(req)?.send().await.map_err(|err| {
            if err.is_timeout() {
                anyhow!("HTTP timeout")
            } else {
                anyhow!("HTTP request failed")
            }
        })?;
        let status = response.status().as_u16();
        let mut body = Vec::new();
        if status == 200 || (status == 429 && req.service == Service::Gemini) {
            ensure!(
                response.content_length().unwrap_or(0) <= BODY_LIMIT as u64,
                "HTTP response too large"
            );
            let mut stream = std::pin::pin!(response.bytes_stream());
            while let Some(bytes) = stream.next().await {
                let bytes = bytes.map_err(|_| anyhow!("HTTP body read failed"))?;
                ensure!(
                    body.len() + bytes.len() <= BODY_LIMIT,
                    "uncompressed response too large"
                );
                body.extend_from_slice(&bytes);
            }
        }
        Ok(Reply { status, body })
    }
}

impl Transport for Network {
    fn execute<'a>(&'a self, req: &'a Request) -> BoxFuture<'a, Result<Reply>> {
        Box::pin(self.send(req))
    }
}

#[derive(Clone)]
pub struct Http {
    pub host: String,
    /// Whether a Kinopoisk key is configured.
    pub kinopoisk: bool,
    transport: Arc<dyn Transport>,
    gemini: Url,
}

impl Http {
    pub fn new(cfg: &Config, paths: &Paths) -> Result<Self> {
        let mut http = Self::with_transport(&cfg.host, Arc::new(Network::new(cfg, paths)?));
        if let Ok(name) = std::env::var("GEMINI_MODEL") {
            http.gemini = model_url(name.trim())?;
        }
        http.kinopoisk = !cfg.kptoken.is_empty();
        Ok(http)
    }

    pub fn with_transport(host: &str, transport: Arc<dyn Transport>) -> Self {
        Self {
            host: host.trim_end_matches('/').to_owned(),
            kinopoisk: false,
            transport,
            gemini: model_url(DEFAULT_MODEL).expect("valid model name"),
        }
    }

    async fn fetch(&self, service: Service, url: Url, body: Option<Value>) -> Result<Vec<u8>> {
        let req = Request { service, url, body };
        let attempts = match service {
            Service::Tracker => 10,
            Service::Tmdb => 6,
            Service::Image | Service::Gemini | Service::Kinopoisk => 3,
        };
        for attempt in 1..=attempts {
            let mut requested = None;
            let failure = match self.transport.execute(&req).await {
                Ok(Reply { status: 200, body }) => return Ok(body),
                Ok(Reply { status: 429, body }) if service == Service::Gemini => {
                    let (daily, delay) = rate_limit(&body);
                    if daily {
                        return Err(DailyQuota.into());
                    }
                    requested = delay;
                    anyhow!("HTTP 429")
                }
                Ok(Reply { status, .. }) if status == 429 || (500..=504).contains(&status) => {
                    anyhow!("HTTP {status}")
                }
                Ok(Reply { status, .. }) => return Err(HttpStatus(service, status).into()),
                Err(e) => e,
            };
            if attempt == attempts {
                return Err(failure.context(format!("{service:?} after {attempt} attempts")));
            }
            let seconds = requested.unwrap_or(match service {
                Service::Tracker if attempt > 5 => 600,
                Service::Tracker => 60,
                Service::Tmdb => 20,
                _ => 5,
            });
            tracing::warn!(
                ?service,
                attempt,
                seconds,
                error = %failure,
                "request failed, retry scheduled"
            );
            tokio::time::sleep(Duration::from_secs(seconds)).await;
        }
        unreachable!()
    }

    pub async fn tracker(&self, link: &str) -> Result<String> {
        let link = link.replace('\t', "%20");
        let url = if link.starts_with("http://") || link.starts_with("https://") {
            let url = Url::parse(&link)?;
            ensure!(
                url.origin() == Url::parse(&self.host)?.origin(),
                "foreign tracker link"
            );
            url
        } else {
            Url::parse(&format!("{}/{}", self.host, link.trim_start_matches('/')))?
        };
        let bytes = self.fetch(Service::Tracker, url, None).await?;
        Ok(String::from_utf8_lossy(&bytes).into_owned())
    }

    pub async fn tmdb(&self, path: &str, params: &[(&str, &str)]) -> Result<Value> {
        let mut url = Url::parse(&format!("{TMDB}{path}"))?;
        url.query_pairs_mut().extend_pairs(params);
        let buf = self.fetch(Service::Tmdb, url, None).await?;
        serde_json::from_slice(&buf).context("invalid TMDB response")
    }

    /// `path` follows the address of the films endpoint and may be empty.
    pub async fn kinopoisk(&self, path: &str, params: &[(&str, &str)]) -> Result<Value> {
        let mut url = Url::parse(&format!("{KINOPOISK}{path}"))?;
        url.query_pairs_mut().extend_pairs(params);
        let buf = self.fetch(Service::Kinopoisk, url, None).await?;
        serde_json::from_slice(&buf).context("invalid Kinopoisk response")
    }

    pub async fn generate(&self, text: &str) -> Result<String> {
        let body = json!({"contents":[{"role":"user","parts":[{"text":text}]}]});
        let bytes = self
            .fetch(Service::Gemini, self.gemini.clone(), Some(body))
            .await?;
        let response: Value = serde_json::from_slice(&bytes)?;
        let parts = response
            .pointer("/candidates/0/content/parts")
            .and_then(Value::as_array)
            .context("empty Gemini response")?;
        let value: String = parts
            .iter()
            .filter(|p| p["thought"] != true)
            .filter_map(|v| v["text"].as_str())
            .collect();
        ensure!(!value.trim().is_empty(), "empty Gemini response");
        Ok(value)
    }

    pub async fn image(&self, path: &str) -> Result<Vec<u8>> {
        let url = Url::parse(path)?;
        ensure!(
            url.scheme() == "https" && url.host_str() == Some("image.tmdb.org"),
            "unexpected image URL"
        );
        self.fetch(Service::Image, url, None).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn proxy_rotation_input_and_fallback() {
        let mut cfg = Config {
            proxy: "https://fallback.test:3128".into(),
            useproxy: true,
            ..Config::default()
        };
        assert_eq!(
            proxy_urls(&cfg, "\nserver:80\n#x\n socks5h://test:1234\n").unwrap(),
            ["http://server:80", "socks5h://test:1234"]
        );
        assert_eq!(proxy_urls(&cfg, "").unwrap(), [cfg.proxy.clone()]);
        cfg.useproxy = false;
        assert_eq!(proxy_urls(&cfg, "bad").unwrap(), [cfg.proxy.clone()]);
        assert!(
            proxy_urls(
                &Config {
                    useproxy: true,
                    ..cfg
                },
                "file:///test"
            )
            .is_err()
        );
    }

    #[tokio::test]
    async fn isolates_credentials_and_constructs_real_requests() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let paths = Paths::new(dir.path(), dir.path());
        let cfg = Config {
            tmdbtoken: "Bearer test".into(),
            aigkey: "key".into(),
            kptoken: "kp".into(),
            proxy: "socks5h://user:pass@localhost:1080".into(),
            ..Config::default()
        };
        let client = Network::new(&cfg, &paths)?;
        for service in [
            Service::Tracker,
            Service::Tmdb,
            Service::Gemini,
            Service::Image,
            Service::Kinopoisk,
        ] {
            let url = if service == Service::Gemini {
                model_url(DEFAULT_MODEL)?
            } else {
                Url::parse("https://fixture.test/")?
            };
            let req = Request {
                service,
                url,
                body: (service == Service::Gemini).then(|| json!({"contents":[]})),
            };
            let request = client.prepare(&req)?.build()?;
            let hdrs = request.headers();
            assert_eq!(
                hdrs.get("authorization").map(HeaderValue::is_sensitive),
                (service == Service::Tmdb).then_some(true)
            );
            assert_eq!(
                hdrs.get("x-goog-api-key").map(HeaderValue::is_sensitive),
                (service == Service::Gemini).then_some(true)
            );
            assert_eq!(
                hdrs.get("x-api-key").map(HeaderValue::is_sensitive),
                (service == Service::Kinopoisk).then_some(true)
            );
            assert_eq!(
                request.method().as_str(),
                if service == Service::Gemini {
                    "POST"
                } else {
                    "GET"
                }
            );
        }
        assert!(model_url("other/host").is_err());
        Ok(())
    }
}
