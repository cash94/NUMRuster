use axum::{
    Router,
    body::{Body, to_bytes},
    extract::ConnectInfo,
    http::{Request, StatusCode, request::Builder},
    response::Response,
};
use numruster::{config::Config, files::Paths, https, search::Catalog, web::App};
use serde_json::Value;
use std::{fs, net::SocketAddr, sync::Arc};
use tempfile::TempDir;
use tower::ServiceExt;

const HOST: &str = "media.example.test:8443";
const FORM: &str = "application/x-www-form-urlencoded";

fn setup() -> (TempDir, Paths, Router, String) {
    let tmp = tempfile::tempdir().unwrap();
    let paths = Paths::new(tmp.path(), tmp.path());
    Config {
        host: "https://tracker.test".into(),
        proxy: "socks5://user:proxy-secret@proxy.test:1080".into(),
        tmdbtoken: "Bearer tmdb-secret".into(),
        aigkey: "gemini-secret".into(),
        ..Config::default()
    }
    .save(&paths.config)
    .unwrap();
    let password = https::new_password(&paths).unwrap();
    let app = App::new(
        paths.clone(),
        Arc::new(Catalog::default()),
        Config::default().ports(),
    );
    (tmp, paths.clone(), https::router(app, paths), password)
}

/// The peer is a LAN address, as a router with address translation shows it.
fn request(path: &str) -> Builder {
    let peer: SocketAddr = "192.168.1.1:3001".parse().unwrap();
    Request::builder()
        .uri(path)
        .header("host", HOST)
        .extension(ConnectInfo(peer))
}

async fn send(router: &Router, builder: Builder, body: impl Into<Body>) -> Response {
    let request = builder.body(body.into()).unwrap();
    router.clone().oneshot(request).await.unwrap()
}

async fn get(router: &Router, path: &str, cookie: &str) -> Response {
    send(router, request(path).header("cookie", cookie), "").await
}

async fn login(router: &Router, password: &str) -> Response {
    let builder = request("/login")
        .method("POST")
        .header("origin", format!("https://{HOST}"))
        .header("content-type", FORM);
    send(router, builder, format!("password={password}")).await
}

async fn session(router: &Router, password: &str) -> String {
    let response = login(router, password).await;
    assert_eq!(response.status(), StatusCode::SEE_OTHER);
    let cookie = response.headers()["set-cookie"].to_str().unwrap();
    for attribute in ["__Host-", "Secure", "HttpOnly", "SameSite=Strict", "Path=/"] {
        assert!(cookie.contains(attribute), "{cookie}");
    }
    cookie.split(';').next().unwrap().to_owned()
}

async fn text(response: Response) -> String {
    let bytes = to_bytes(response.into_body(), 1_000_000).await.unwrap();
    String::from_utf8(bytes.to_vec()).unwrap()
}

#[tokio::test]
async fn requires_a_password_for_everything_even_from_the_local_network() {
    let (_tmp, _, router, _) = setup();
    for path in ["/", "/settings", "/settings/"] {
        let response = get(&router, path, "").await;
        assert_eq!(response.status(), StatusCode::SEE_OTHER);
        assert_eq!(response.headers()["location"], "/login");
    }
    for path in [
        "/api/settings",
        "/search?query=a",
        "/releases/rutor.ls",
        "/js/jquery.min.js",
        "/missing",
    ] {
        for cookie in ["", "__Host-numruster=", "__Host-numruster=00"] {
            let response = get(&router, path, cookie).await;
            assert_eq!(response.status(), StatusCode::UNAUTHORIZED, "{path}");
        }
    }
    let page = get(&router, "/login", "").await;
    assert_eq!(page.status(), StatusCode::OK);
    assert_eq!(page.headers()["x-frame-options"], "DENY");
    assert_eq!(page.headers()["cache-control"], "no-store");
    assert!(page.headers().contains_key("content-security-policy"));
}

#[tokio::test(start_paused = true)]
async fn rejects_wrong_passwords_and_foreign_origins() {
    let (_tmp, paths, router, password) = setup();
    assert!(password.len() >= 25);
    let config = fs::read(&paths.config).unwrap();
    https::ensure_password(&paths).unwrap();
    assert_eq!(fs::read(&paths.config).unwrap(), config);
    for wrong in ["", "wrong", &password[1..]] {
        let response = login(&router, wrong).await;
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
        assert!(!response.headers().contains_key("set-cookie"));
    }
    for (name, value) in [
        ("origin", "https://outside.test"),
        ("origin", "null"),
        ("origin", "http://media.example.test:8443"),
        ("sec-fetch-site", "cross-site"),
    ] {
        let builder = request("/login")
            .method("POST")
            .header(name, value)
            .header("content-type", FORM);
        let response = send(&router, builder, format!("password={password}")).await;
        assert_eq!(response.status(), StatusCode::FORBIDDEN);
    }
}

#[tokio::test]
async fn opens_the_site_after_login_until_logout_or_a_new_password() {
    let (_tmp, paths, router, password) = setup();
    let cookie = session(&router, &password).await;
    let home = text(get(&router, "/", &cookie).await).await;
    assert!(home.contains("href=\"/settings\"") && home.contains("action=\"/logout\""));
    let search = get(&router, "/search?query=a", &cookie).await;
    assert_eq!(text(search).await, "[]");

    let logout = request("/logout").method("POST").header("cookie", &cookie);
    let response = send(&router, logout, "").await;
    assert_eq!(response.status(), StatusCode::SEE_OTHER);
    let response = get(&router, "/api/settings", &cookie).await;
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);

    let cookie = session(&router, &password).await;
    let next = https::new_password(&paths).unwrap();
    assert_ne!(next, password);
    let response = get(&router, "/api/settings", &cookie).await;
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    session(&router, &next).await;
    for weak in ["", "short"] {
        Config::store_password(&paths.config, weak).unwrap();
        let response = login(&router, weak).await;
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    }
    Config::store_password(&paths.config, "").unwrap();
    https::ensure_password(&paths).unwrap();
    let created = Config::read(&paths.config).unwrap().httpspassword;
    session(&router, &created).await;
}

#[tokio::test]
async fn never_sends_stored_secrets_and_keeps_them_when_saved_unchanged() {
    let (_tmp, paths, router, password) = setup();
    let cookie = session(&router, &password).await;
    let loaded = text(get(&router, "/api/settings", &cookie).await).await;
    assert!(!loaded.contains("secret"), "{loaded}");
    let mut settings = serde_json::from_str::<Value>(&loaded).unwrap()["settings"].clone();
    let save = |settings: &Value| {
        let builder = request("/api/settings")
            .method("POST")
            .header("cookie", &cookie)
            .header("origin", format!("https://{HOST}"))
            .header("content-type", "application/json");
        send(&router, builder, settings.to_string())
    };
    settings["host"] = "https://next.test".into();
    let saved = save(&settings).await;
    assert_eq!(saved.status(), StatusCode::OK);
    assert!(!text(saved).await.contains("secret"));
    let stored = Config::read(&paths.config).unwrap();
    assert_eq!(stored.host, "https://next.test");
    assert_eq!(stored.proxy, "socks5://user:proxy-secret@proxy.test:1080");
    assert_eq!(stored.tmdbtoken, "Bearer tmdb-secret");
    assert_eq!(stored.aigkey, "gemini-secret");

    settings["aigkey"] = "replaced".into();
    settings["proxy"] = "".into();
    assert_eq!(save(&settings).await.status(), StatusCode::OK);
    let stored = Config::read(&paths.config).unwrap();
    assert_eq!(
        (stored.aigkey.as_str(), stored.proxy.as_str()),
        ("replaced", "")
    );
    assert_eq!(stored.tmdbtoken, "Bearer tmdb-secret");
}
