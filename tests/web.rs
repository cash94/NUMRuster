use axum::{
    Router,
    body::{Body, to_bytes},
    extract::ConnectInfo,
    http::{Request, StatusCode, request::Builder},
    response::Response,
};
use numruster::{config::Config, files::Paths, parser, search::Catalog, web::App};
use serde_json::{Value, json};
use std::{fs, net::SocketAddr, sync::Arc};
use tempfile::TempDir;
use tower::ServiceExt;

fn setup() -> (TempDir, Paths, Router) {
    let tmp = tempfile::tempdir().unwrap();
    let paths = Paths::new(tmp.path(), tmp.path());
    Config {
        host: "https://tracker.test/".into(),
        tmdbtoken: "Bearer testing".into(),
        aigkey: "test".into(),
        ..Config::default()
    }
    .save(&paths.config)
    .unwrap();
    let page = parser::page(include_str!("fixtures/list.html"), "1").unwrap();
    let catalog = Catalog::new(page.items.into_iter().map(Arc::new).collect());
    let app = App::new(paths.clone(), Arc::new(catalog), Config::default().ports());
    (tmp, paths, app.router())
}

fn request(path: &str, peer: &str, host: &str) -> Builder {
    Request::builder()
        .uri(path)
        .header("host", host)
        .extension(ConnectInfo(peer.parse::<SocketAddr>().unwrap()))
}

fn local(path: &str) -> Builder {
    request(path, "127.0.0.1:3001", "localhost:38888")
}

async fn get(router: &Router, builder: Builder) -> Response {
    router
        .clone()
        .oneshot(builder.body(Body::empty()).unwrap())
        .await
        .unwrap()
}

async fn post(router: &Router, builder: Builder, payload: Value) -> Response {
    router
        .clone()
        .oneshot(
            builder
                .method("POST")
                .header("content-type", "application/json")
                .body(Body::from(payload.to_string()))
                .unwrap(),
        )
        .await
        .unwrap()
}

async fn body(response: Response) -> Vec<u8> {
    to_bytes(response.into_body(), 1_000_000)
        .await
        .unwrap()
        .to_vec()
}

async fn data(response: Response) -> Value {
    serde_json::from_slice(&body(response).await).unwrap()
}

#[tokio::test]
async fn remote_search_matches_contract() {
    let (_tmp, _, router) = setup();
    let remote = |path| request(path, "192.0.2.2:3001", "lan.test");
    let result = get(&router, remote("/search?query=Pines")).await;
    assert_eq!(result.status(), StatusCode::OK);
    let rows = data(result).await;
    assert_eq!(rows[0]["Link"], "https://tracker.test/torrent/1");
    assert_eq!(rows[0]["IMDBID"], "");
    assert_eq!(rows[0]["VideoQuality"], 301);
    assert_eq!(
        get(&router, remote("/search")).await.status(),
        StatusCode::BAD_REQUEST
    );
    assert_eq!(
        data(get(&router, remote("/search?query=")).await).await,
        json!([])
    );
    assert_eq!(
        data(get(&router, remote("/search?query=missing")).await).await,
        json!([])
    );
    let main = String::from_utf8(body(get(&router, remote("/")).await).await).unwrap();
    assert!(!main.contains("href=\"/settings\""));
}

#[tokio::test]
async fn rejects_remote_forwarded_and_cross_origin_admin_requests() {
    let (_tmp, paths, router) = setup();
    let config = fs::read(&paths.config).unwrap();
    for path in ["/settings", "/settings/", "/api/settings"] {
        for r in [
            request(path, "192.0.2.2:3001", "localhost:38888"),
            request(path, "127.0.0.1:3001", "outside.test"),
            local(path).header("x-forwarded-for", "192.0.2.1"),
            local(path).header("origin", "https://outside.test"),
            local(path).header("sec-fetch-site", "cross-site"),
            Request::builder().uri(path),
        ] {
            let res = get(&router, r).await;
            assert_eq!(res.status(), StatusCode::FORBIDDEN);
            assert!(
                !String::from_utf8(body(res).await)
                    .unwrap()
                    .contains("Bearer testing")
            );
        }
        assert_eq!(get(&router, local(path)).await.status(), StatusCode::OK);
    }
    let r = request("/api/settings", "192.0.2.2:3001", "localhost");
    let res = post(&router, r, json!({"port":"3001"})).await;
    assert_eq!(res.status(), StatusCode::FORBIDDEN);
    assert_eq!(fs::read(&paths.config).unwrap(), config);
    assert_eq!(
        get(&router, request("/settings", "[::1]:4321", "[::1]:38888"))
            .await
            .status(),
        StatusCode::OK
    );
}

#[tokio::test]
async fn allows_settings_from_the_local_network() {
    let (_tmp, _, router) = setup();
    for (peer, host) in [
        ("192.168.1.20:3001", "192.168.1.2:38888"),
        ("10.0.0.5:3001", "10.0.0.2:38888"),
        ("172.31.0.5:3001", "media:38888"),
        ("169.254.3.4:3001", "media.local:38888"),
        ("192.168.1.20:3001", "Media.LAN:38888"),
        ("[::ffff:192.168.1.20]:3001", "192.168.1.2:38888"),
        ("[fd00::20]:3001", "[fd00::2]:38888"),
        ("[fe80::20]:3001", "[fe80::2]:38888"),
    ] {
        for path in ["/settings", "/api/settings"] {
            let res = get(&router, request(path, peer, host)).await;
            assert_eq!(res.status(), StatusCode::OK, "{peer} {host}");
        }
        let main = body(get(&router, request("/", peer, host)).await).await;
        assert!(
            String::from_utf8(main)
                .unwrap()
                .contains("href=\"/settings\"")
        );
    }
    let lan = || request("/api/settings", "192.168.1.20:3001", "192.168.1.2:38888");
    let settings = data(get(&router, lan()).await).await["settings"].clone();
    let own = lan().header("origin", "http://192.168.1.2:38888");
    let saved = post(&router, own, settings.clone()).await;
    assert_eq!(saved.status(), StatusCode::OK);
    for foreign in ["http://192.168.1.3", "http://outside.test"] {
        let rejected = post(&router, lan().header("origin", foreign), settings.clone()).await;
        assert_eq!(rejected.status(), StatusCode::FORBIDDEN);
    }
}

#[tokio::test]
async fn rejects_settings_requests_from_outside_the_local_network() {
    let (_tmp, _, router) = setup();
    for (peer, host) in [
        ("8.8.8.8:3001", "192.168.1.2:38888"),
        ("172.32.0.1:3001", "192.168.1.2:38888"),
        ("[2001:db8::20]:3001", "[fd00::2]:38888"),
        ("[::ffff:8.8.8.8]:3001", "192.168.1.2:38888"),
        // A public name that resolves to the server is DNS rebinding.
        ("192.168.1.20:3001", "outside.test:38888"),
        ("192.168.1.20:3001", "192.168.1.2.outside.test"),
        ("192.168.1.20:3001", "local.outside.test"),
        ("192.168.1.20:3001", "8.8.8.8:38888"),
    ] {
        let res = get(&router, request("/api/settings", peer, host)).await;
        assert_eq!(res.status(), StatusCode::FORBIDDEN, "{peer} {host}");
    }
    let proxied = request("/api/settings", "192.168.1.20:3001", "192.168.1.2:38888")
        .header("x-real-ip", "192.168.1.30");
    assert_eq!(get(&router, proxied).await.status(), StatusCode::FORBIDDEN);
}

#[tokio::test]
async fn applies_settings_without_mutating_the_catalog() {
    let (_tmp, paths, router) = setup();
    let cfg = get(&router, local("/api/settings")).await;
    assert_eq!(cfg.headers()["cache-control"], "no-store");
    let cfg = data(cfg).await;
    assert_eq!(cfg["restart_required"], false);
    let mut new = cfg["settings"].clone();
    new["host"] = json!("https://next.test");
    new["port"] = json!("3333");
    let changed = post(
        &router,
        local("/api/settings").header("origin", "http://localhost:38888"),
        new,
    )
    .await;
    assert_eq!(changed.status(), StatusCode::OK);
    assert_eq!(data(changed).await["restart_required"], true);
    assert_eq!(
        data(get(&router, local("/search?query=pines")).await).await[0]["Link"],
        "https://next.test/torrent/1"
    );
    let saved = fs::read(&paths.config).unwrap();
    for invalid in [
        json!({"port":"0"}),
        json!({"host":"file:///dev/null"}),
        json!(["bad"]),
        json!({"port":"29999"}),
    ] {
        let result = post(&router, local("/api/settings"), invalid).await;
        assert_eq!(result.status(), StatusCode::BAD_REQUEST);
        assert!(data(result).await["error"].is_string());
        assert_eq!(fs::read(&paths.config).unwrap(), saved);
    }
}

#[tokio::test]
async fn password_is_neither_shown_nor_changed_by_the_settings_api() {
    let (_tmp, paths, router) = setup();
    Config::store_password(&paths.config, "stored-password-123").unwrap();
    let loaded = data(get(&router, local("/api/settings")).await).await;
    assert!(!loaded.to_string().contains("password"));
    assert_eq!(loaded["settings"]["httpsport"], "8443");
    let mut new = loaded["settings"].clone();
    new["httpsport"] = json!("9443");
    new["httpspassword"] = json!("attacker-password-1");
    let saved = data(post(&router, local("/api/settings"), new.clone()).await).await;
    assert_eq!(saved["restart_required"], true);
    assert!(!saved.to_string().contains("password"));
    let stored = Config::read(&paths.config).unwrap();
    assert_eq!(stored.httpspassword, "stored-password-123");
    assert_eq!(stored.httpsport, "9443");
    new["httpsport"] = new["port"].clone();
    let same = post(&router, local("/api/settings"), new).await;
    assert_eq!(same.status(), StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn public_search_never_publishes_credentials_from_an_edited_config() {
    let (_tmp, paths, router) = setup();
    let original = data(get(&router, local("/api/settings")).await).await;
    for invalid in [
        "https://user:secret@tracker.test/",
        "https://tracker.test/?key=secret",
        "https://tracker.test/#secret",
    ] {
        let mut cfg = original["settings"].clone();
        cfg["host"] = json!(invalid);
        let rejected = post(&router, local("/api/settings"), cfg.clone()).await;
        assert_eq!(rejected.status(), StatusCode::BAD_REQUEST);
        assert!(!data(rejected).await.to_string().contains("secret"));
        fs::write(&paths.config, cfg.to_string()).unwrap();
        let remote = request("/search?query=Pines", "192.0.2.2:3333", "lan.test");
        let response = get(&router, remote).await;
        assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
        assert!(!data(response).await.to_string().contains("secret"));
    }
}

#[tokio::test]
async fn local_settings_require_keys_but_keep_file_key_out_of_yaml_and_api() {
    let (_tmp, paths, router) = setup();
    fs::write(paths.state.join("aig.key"), "separate-key\n").unwrap();
    let config = json!({"host":"https://tracker.test", "port":"38888",
                        "tmdbtoken":"Bearer test", "aigkey":""});
    let saved = post(&router, local("/api/settings"), config.clone()).await;
    assert_eq!(saved.status(), StatusCode::OK);
    assert_eq!(data(saved).await["settings"]["aigkey"], "");
    let stored = fs::read_to_string(&paths.config).unwrap();
    assert!(!stored.contains("separate-key"));
    let loaded = data(get(&router, local("/api/settings")).await).await;
    assert_eq!(loaded["settings"]["aigkey"], "");
    fs::remove_file(paths.state.join("aig.key")).unwrap();
    for payload in [
        config,
        json!({"tmdbtoken":"", "aigkey":"test"}),
        json!({"tmdbtoken":"Bearer test", "aigkey":"test\u{7f}"}),
    ] {
        let result = post(&router, local("/api/settings"), payload).await;
        assert_eq!(result.status(), StatusCode::BAD_REQUEST);
        assert_eq!(fs::read_to_string(&paths.config).unwrap(), stored);
    }
}

#[tokio::test]
async fn serves_embedded_assets_and_only_public_release_paths() {
    let (_tmp, paths, router) = setup();
    for url in [
        "/css/styles.css?v=1",
        "/js/jquery.min.js",
        "/img/ico/rutor.ico",
        "/img/favicon.ico",
    ] {
        let res = get(&router, local(url)).await;
        assert_eq!(res.status(), StatusCode::OK);
        assert!(!body(res).await.is_empty());
    }
    fs::create_dir_all(&paths.releases).unwrap();
    let gzip = [31u8, 139, 8, 0];
    fs::write(paths.releases.join("movies_id.json"), gzip).unwrap();
    let res = get(&router, local("/releases/movies_id.json")).await;
    assert!(!res.headers().contains_key("content-encoding"));
    assert_eq!(body(res).await, gzip);
    #[cfg(unix)]
    std::os::unix::fs::symlink(paths.config, paths.releases.join("leak.json")).unwrap();
    for path in [
        "/settings.html",
        "/config.yml",
        "/releases/leak.json",
        "/releases/..%2f..%2fconfig.yml",
        "/releases/.private.json",
    ] {
        assert_eq!(
            get(&router, local(path)).await.status(),
            StatusCode::NOT_FOUND
        );
    }
}

#[tokio::test]
async fn supports_conditional_requests_and_resuming_a_catalog_download() {
    let (_tmp, paths, router) = setup();
    fs::create_dir_all(&paths.releases).unwrap();
    let file = paths.releases.join("rutor.ls");
    fs::write(&file, b"0123456789").unwrap();
    let download = || request("/releases/rutor.ls", "192.0.2.2:4567", "lan.test");
    let headers = get(&router, download().method("HEAD")).await;
    assert_eq!(headers.status(), StatusCode::OK);
    assert_eq!(headers.headers()["accept-ranges"], "bytes");
    assert_eq!(headers.headers()["content-length"], "10");
    let modified = headers.headers()["last-modified"].clone();
    assert!(body(headers).await.is_empty());
    let unchanged = get(&router, download().header("if-modified-since", &modified)).await;
    assert_eq!(unchanged.status(), StatusCode::NOT_MODIFIED);
    assert!(body(unchanged).await.is_empty());
    for (range, expected, bytes) in [
        ("bytes=1-3", "bytes 1-3/10", "123"),
        ("bytes=7-", "bytes 7-9/10", "789"),
        ("bytes=-2", "bytes 8-9/10", "89"),
        ("bytes=9-18", "bytes 9-9/10", "9"),
    ] {
        let res = get(
            &router,
            download()
                .header("range", range)
                .header("if-range", &modified),
        )
        .await;
        assert_eq!(res.status(), StatusCode::PARTIAL_CONTENT);
        assert_eq!(res.headers()["content-range"], expected);
        assert_eq!(body(res).await, bytes.as_bytes());
    }
    for invalid in ["bytes=10-", "bytes=4-1", "bytes=-0"] {
        let response = get(&router, download().header("range", invalid)).await;
        assert_eq!(response.status(), StatusCode::RANGE_NOT_SATISFIABLE);
        assert_eq!(response.headers()["content-range"], "bytes */10");
    }
    let res = get(
        &router,
        download()
            .header("range", "bytes=1-")
            .header("if-range", "Sat, 01 Jan 2000 00:00:00 GMT"),
    )
    .await;
    assert_eq!(res.status(), StatusCode::OK);
    // A second generation replaces the path before the first client drains its body.
    let next = paths.releases.join("next");
    fs::write(&next, b"new").unwrap();
    fs::rename(next, file).unwrap();
    assert_eq!(body(res).await, b"0123456789");
    assert_eq!(body(get(&router, download()).await).await, b"new");
}

// Exercise Axum's HTTP/1.1 parser, connection info, routing and body output
// without opening a network socket or requiring a free port.
struct LocalListener(tokio::sync::mpsc::Receiver<(tokio::io::DuplexStream, SocketAddr)>);

impl axum::serve::Listener for LocalListener {
    type Io = tokio::io::DuplexStream;
    type Addr = SocketAddr;

    async fn accept(&mut self) -> (Self::Io, Self::Addr) {
        self.0.recv().await.unwrap()
    }

    fn local_addr(&self) -> std::io::Result<Self::Addr> {
        Ok("127.0.0.1:38888".parse().unwrap())
    }
}

#[tokio::test]
async fn wire_http_uses_the_actual_peer_for_admin_access() {
    use axum::serve::ListenerExt;
    use std::{future::IntoFuture, time::Duration};
    use tokio::{
        io::{AsyncReadExt, AsyncWriteExt},
        sync::{mpsc, oneshot},
    };

    let (_tmp, _, router) = setup();
    let (tx, rx) = mpsc::channel(1);
    let (stop, shutdown) = oneshot::channel();
    let listener = LocalListener(rx).tap_io(|_| {});
    let serve = axum::serve(
        listener,
        router.into_make_service_with_connect_info::<SocketAddr>(),
    )
    .with_graceful_shutdown(async {
        let _ = shutdown.await;
    });
    let server = tokio::spawn(serve.into_future());
    for (peer, path, expected, needle) in [
        ("192.0.2.5:98", "/search?query=Pines", 200, "ABC123"),
        ("192.0.2.5:98", "/api/settings", 403, "local network"),
        ("127.0.0.1:88", "/api/settings", 200, "restart_required"),
        ("127.0.0.1:88", "/search", 400, "Bad Request"),
    ] {
        let (mut client, socket) = tokio::io::duplex(4096);
        tx.send((socket, peer.parse().unwrap())).await.unwrap();
        let request =
            format!("GET {path} HTTP/1.1\r\nHost: localhost:38888\r\nConnection: close\r\n\r\n");
        client.write_all(request.as_bytes()).await.unwrap();
        let mut response = String::new();
        tokio::time::timeout(Duration::from_secs(5), client.read_to_string(&mut response))
            .await
            .unwrap()
            .unwrap();
        assert!(
            response.starts_with(&format!("HTTP/1.1 {expected} ")),
            "{response}"
        );
        assert!(response.contains(needle));
    }
    stop.send(()).unwrap();
    server.await.unwrap().unwrap();
}

#[tokio::test]
async fn streams_large_searches_as_one_array_from_one_consistent_snapshot() {
    let (_tmp, paths, _) = setup();
    let example = parser::page(include_str!("fixtures/list.html"), "1")
        .unwrap()
        .items
        .remove(0);
    for count in [128, 129, 256, 257, 1025] {
        let rows = (0..count)
            .map(|n| {
                let mut row = example.clone();
                row.link = format!("/torrent/{n}");
                row.hash = n.to_string();
                Arc::new(row)
            })
            .collect();
        let app = App::new(
            paths.clone(),
            Arc::new(Catalog::new(rows)),
            Config::default().ports(),
        );
        let res = get(&app.clone().router(), local("/search?query=pines")).await;
        app.catalog.send_replace(Arc::new(Catalog::default()));
        let array = data(res).await;
        assert_eq!(array.as_array().unwrap().len(), count);
        for (n, item) in array.as_array().unwrap().iter().enumerate() {
            assert_eq!(item["Link"], format!("https://tracker.test/torrent/{n}"));
        }
    }
}
