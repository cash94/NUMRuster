mod common;

use anyhow::Result;
use common::{Fake, FakeWithLogos, movie, ok};
use flate2::read::{DeflateDecoder, GzDecoder};
use numruster::{
    collections::unfinished,
    files::Paths,
    http::{Http, Reply, Request, Service},
    model::Torrent,
    releases::{Publisher, export},
    scan::scan,
    search::Catalog,
    store::Store,
    tmdb::{Kind, Tmdb},
};
use serde_json::{Value, json};
use std::{
    fs::{self, File},
    path::Path,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
};

fn html(text: &str) -> Reply {
    Reply {
        status: 200,
        body: text.as_bytes().to_vec(),
    }
}

fn read(path: &Path) -> Value {
    serde_json::from_reader(GzDecoder::new(File::open(path).unwrap())).unwrap()
}

#[tokio::test]
async fn full_scan_exports_go_compatible_catalog_and_release_files() -> Result<()> {
    let root = tempfile::tempdir()?;
    let paths = Paths::new(root.path(), root.path());
    let store = Arc::new(Store::open(&paths.db())?);
    let calls = Arc::new(AtomicUsize::new(0));
    let log = calls.clone();
    let http = Http::with_transport(
        "https://fixture.test/",
        Arc::new(Fake(move |req: &Request| {
            if req.service == Service::Tmdb {
                log.fetch_add(1, Ordering::SeqCst);
            }
            match req.url.path() {
                "/browse/0/1/0/0" => html(include_str!("fixtures/list.html")),
                "/browse/1/1/0/0" => html("<title>rutor.info</title><div id=index></div>"),
                p if p.starts_with("/browse/0/") => {
                    html("<title>rutor.info</title><div id=index></div>")
                }
                "/torrent/1" => html(
                    "<table id=details><a href='https://www.imdb.com/title/tt123/'></a><a href='https://www.kinopoisk.ru/film/99/'></a></table>",
                ),
                "/torrent/2" => html("<table id=details></table>"),
                "/3/find/tt123" => ok(json!({"movie_results":[{"id":77}]})),
                "/3/movie/77" => ok(movie()),
                "/3/movie/77/alternative_titles" => ok(json!({"titles":[{"title":"Pines"}]})),
                "/3/search/movie" => ok(json!({"results":[], "total_pages":1})),
                "/3/movie/top_rated" => ok(json!({"results":[movie()],"total_pages":1})),
                path => panic!("unexpected request {path}"),
            }
        })),
    );
    let report = scan(&http, &store, &Catalog::default()).await?;
    assert_eq!((report.rows, report.pages, report.failed), (2, 12, 0));
    let catalog = Arc::new(Catalog::new(store.load()?));
    let incremental = scan(&http, &store, &catalog).await?;
    assert_eq!((incremental.rows, incremental.pages), (2, 11));
    assert_eq!(store.load()?.len(), 2);
    let tmdb = Tmdb {
        http,
        store: store.clone(),
    };
    let publisher = Publisher {
        paths: paths.clone(),
        tmdb,
        catalog: catalog.clone(),
    };
    publisher.recent(2026).await?;
    publisher.years(2026).await?;
    publisher.legends().await?;
    let mut expected: Value = serde_json::from_str(include_str!("fixtures/movies.go.json"))?;
    for name in [
        "movies_id.json",
        "4k_id.json",
        "movies_id_2026.json",
        "legends_id.json",
    ] {
        let data = read(&paths.releases.join(name));
        expected["date"] = data["date"].clone();
        expected["time"] = data["time"].clone();
        assert_eq!(data, expected, "{name}");
    }
    assert!(!paths.releases.join("movies_id_2025.json").exists());
    let catalog = Catalog::new(store.load()?);
    let first = catalog.find("Pines")[0];
    assert_eq!(first.imdb_id, "tt123");
    assert_eq!(first.kp_id, "99");
    let count = calls.load(Ordering::SeqCst);
    assert_eq!(
        publisher
            .tmdb
            .resolve(Kind::Movie, first)
            .await?
            .unwrap()
            .id,
        77
    );
    assert_eq!(count, calls.load(Ordering::SeqCst));
    export::save_catalog(&paths, &catalog, "https://fixture.test")?;
    let source = paths.state.join("rutor.ls");
    let copy = paths.releases.join("rutor.ls");
    assert_eq!(fs::read(&source)?, fs::read(&copy)?);
    let all: Vec<Torrent> = serde_json::from_reader(DeflateDecoder::new(File::open(copy)?))?;
    assert_eq!(all.len(), 2);
    assert_eq!(all[0].link, "https://fixture.test/torrent/1");
    assert_eq!(all[0].imdb_id, "tt123");
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn retries_only_transient_errors_and_never_requests_foreign_details() -> Result<()> {
    let count = Arc::new(AtomicUsize::new(0));
    let log = count.clone();
    let client = Http::with_transport(
        "https://fixture.test",
        Arc::new(Fake(move |req: &Request| {
            let i = log.fetch_add(1, Ordering::SeqCst);
            if req.url.path() == "/missing" {
                return Reply {
                    status: 404,
                    body: vec![],
                };
            }
            if i == 0 {
                return Reply {
                    status: 429,
                    body: vec![],
                };
            }
            html("ok")
        })),
    );
    assert_eq!(client.tracker("/").await?, "ok");
    assert!(client.tracker("/missing").await.is_err());
    assert!(client.tracker("https://other.test/").await.is_err());
    assert_eq!(count.load(Ordering::SeqCst), 3);
    Ok(())
}

#[tokio::test]
async fn tv_alias_search_stays_in_tv_and_disambiguates_by_year() -> Result<()> {
    let root = tempfile::tempdir()?;
    let store = Arc::new(Store::open(&root.path().join("db.sqlite3"))?);
    let row = Torrent {
        title: "Мир / World (2020)".into(),
        name: "Мир".into(),
        names: Some(vec!["World".into()]),
        hash: "x".into(),
        link: "/torrent/x".into(),
        year: 2020,
        ..Torrent::default()
    };
    store.merge(std::slice::from_ref(&row))?;
    let http = Http::with_transport(
        "https://fixture.test",
        Arc::new(Fake(|req: &Request| {
            if req.service == Service::Tracker {
                return html("");
            }
            match req.url.path() {
                "/3/tv/4" => return ok(json!({"id":4, "last_air_date":"2025-02-03"})),
                "/3/tv/4/alternative_titles" => return ok(json!({"results":[]})),
                path => assert_eq!(path, "/3/search/tv"),
            }
            let args: std::collections::HashMap<_, _> = req.url.query_pairs().collect();
            if args["query"] == "Мир" {
                return ok(json!({"results":[]}));
            }
            assert_eq!(args["query"], "World");
            match &*args["page"] {
                "1" => {
                    ok(json!({"total_pages":2,"results":[{"id":3,"first_air_date":"1998-01-01"}]}))
                }
                _ => ok(
                    json!({"total_pages":2,"results":[{"id":4,"name":"Мир","original_name":"World","first_air_date":"2019-01-01"}]}),
                ),
            }
        })),
    );
    let tmdb = Tmdb { http, store };
    let entity = tmdb.resolve(Kind::Tv, &row).await?.unwrap();
    assert_eq!((entity.id, entity.detailed), (4, true));
    assert_eq!(entity.last_air_date, "03.02.2025");
    Ok(())
}

#[tokio::test]
async fn generates_fifty_collections_rotates_and_preserves_last_good_file() -> Result<()> {
    let root = tempfile::tempdir()?;
    let paths = Paths::new(root.path(), root.path());
    let store = Arc::new(Store::open(&paths.db())?);
    let rows: Vec<Torrent> = serde_json::from_str(include_str!("fixtures/list.go.json"))?;
    store.merge(&rows)?;
    let catalog = Arc::new(Catalog::new(store.load()?));
    let calls = Arc::new(AtomicUsize::new(0));
    let log = calls.clone();
    let http = Http::with_transport(
        "https://fixture.test",
        Arc::new(Fake(move |req: &Request| match req.service {
            Service::Gemini => {
                log.fetch_add(1, Ordering::SeqCst);
                let text = req.body.as_ref().unwrap()["contents"][0]["parts"][0]["text"]
                    .as_str()
                    .unwrap();
                let answer = if text.starts_with("Ответь только JSON") {
                    if text.contains("50 уникальных") {
                        let mut batch = vec![
                            json!({"Title":"Зима","Overview":"Зимние истории","Prompt":"Зимняя тема"}),
                        ];
                        for i in 1..50 {
                            batch.push(json!({"Title":format!("Тема {i}"), "Overview":"Описание", "Prompt":"Другое"}));
                        }
                        serde_json::to_string(&batch).unwrap()
                    } else {
                        json!([{"Title":"Новая тема","Overview":"Описание","Prompt":"Другое"}])
                            .to_string()
                    }
                } else if text.ends_with("Зимняя тема") {
                    "Pines (2026)".into()
                } else {
                    "No match (2000)".into()
                };
                ok(json!({"candidates":[{"content":{"parts":[{"text":answer}]}}]}))
            }
            Service::Tmdb => {
                if req
                    .url
                    .query_pairs()
                    .any(|(k, v)| k == "query" && v == "Pines")
                {
                    ok(json!({"results":[movie()]}))
                } else {
                    ok(json!({"results":[]}))
                }
            }
            _ => panic!("unexpected request"),
        })),
    );
    let mut publisher = Publisher {
        paths: paths.clone(),
        tmdb: Tmdb { http, store },
        catalog,
    };
    publisher.collections().await?;
    let config = paths.state.join("collections.json");
    let release = paths.releases.join("colls_movie_ai.json");
    let expected: Value = serde_json::from_str(include_str!("fixtures/collections.go.json"))?;
    assert_eq!(read(&release), expected);
    let mut state: Value = serde_json::from_slice(&fs::read(&config)?)?;
    assert_eq!(state["Collections"].as_array().unwrap().len(), 50);
    assert_eq!(calls.load(Ordering::SeqCst), 51);
    publisher.collections().await?;
    assert_eq!(calls.load(Ordering::SeqCst), 51);
    state["LastUpdated"] = json!("2001-01-01T00:00:00Z");
    fs::write(&config, state.to_string())?;
    publisher.collections().await?;
    let updated: Value = serde_json::from_slice(&fs::read(&config)?)?;
    assert_eq!(updated["Collections"][0]["Title"], "Новая тема");
    assert_eq!(updated["Collections"][1]["Title"], "Зима");
    assert_eq!(updated["Collections"].as_array().unwrap().len(), 50);
    fs::write(&config, state.to_string())?;
    let old = fs::read(&release)?;
    publisher.tmdb.http = Http::with_transport(
        "https://fixture.test",
        Arc::new(Fake(|_: &Request| ok(json!({"candidates":[]})))),
    );
    assert!(publisher.collections().await.is_err());
    assert_eq!(fs::read(&release)?, old);
    assert_eq!(fs::read_to_string(&config)?, state.to_string());
    Ok(())
}

#[tokio::test]
async fn failed_collections_keep_previous_versions_without_blocking_others() -> Result<()> {
    let root = tempfile::tempdir()?;
    let paths = Paths::new(root.path(), root.path());
    let store = Arc::new(Store::open(&paths.db())?);
    let rows: Vec<Torrent> = serde_json::from_str(include_str!("fixtures/list.go.json"))?;
    store.merge(&rows)?;
    let catalog = Arc::new(Catalog::new(store.load()?));

    let mut themes = vec![
        json!({"Title":"Зима","Overview":"О","Prompt":"Зимняя тема"}),
        json!({"Title":"Старая","Overview":"О","Prompt":"Сбой"}),
        json!({"Title":"Без копии","Overview":"О","Prompt":"Сбой"}),
    ];
    for i in 3..50 {
        themes.push(json!({"Title":format!("Тема {i}"),"Overview":"О","Prompt":"Другое"}));
    }
    let config = paths.state.join("collections.json");
    let state = json!({"Collections":themes,"LastUpdated":"2001-01-01T00:00:00Z"}).to_string();
    fs::write(&config, &state)?;
    let release = paths.releases.join("colls_movie_ai.json");
    let previous = json!([{
        "name":"Старая", "overview":"О", "parts":[{"id":5}],
        "poster_path":"/releases/imgs/7.png", "backdrop_path":""
    }]);
    export::gzip(&release, &previous)?;
    fs::create_dir_all(paths.releases.join("imgs"))?;
    fs::write(paths.releases.join("imgs/7.png"), b"old cover")?;
    let old = fs::read(&release)?;

    let client = |working: bool| {
        Http::with_transport(
            "https://fixture.test",
            Arc::new(Fake(move |req: &Request| {
                if req.service == Service::Tmdb {
                    let pines = req.url.query_pairs().any(|(_, v)| v == "Pines");
                    let found = if pines { vec![movie()] } else { vec![] };
                    return ok(json!({"results":found}));
                }
                let text = req.body.as_ref().unwrap()["contents"][0]["parts"][0]["text"]
                    .as_str()
                    .unwrap();
                let answer = if text.starts_with("Ответь только JSON") {
                    r#"[{"Title":"Новая","Overview":"О","Prompt":"Другое"}]"#
                } else if !working || text.ends_with("Сбой") {
                    return Reply {
                        status: 400,
                        body: vec![],
                    };
                } else if text.ends_with("Зимняя тема") {
                    "Pines (2026)"
                } else {
                    "No match (2000)"
                };
                ok(json!({"candidates":[{"content":{"parts":[{"text":answer}]}}]}))
            })),
        )
    };
    let mut publisher = Publisher {
        paths: paths.clone(),
        tmdb: Tmdb {
            http: client(false),
            store,
        },
        catalog,
    };
    assert!(publisher.collections().await.is_err());
    assert_eq!(fs::read(&release)?, old);
    assert_eq!(fs::read_to_string(&config)?, state);

    publisher.tmdb.http = client(true);
    publisher.collections().await?;
    let data = read(&release);
    let names: Vec<_> = data
        .as_array()
        .unwrap()
        .iter()
        .map(|c| c["name"].as_str().unwrap())
        .collect();
    assert_eq!(names, ["Зима", "Старая"]);
    assert_eq!(data[1]["parts"], previous[0]["parts"]);
    // The rotated theme shifted every position by one.
    assert_eq!(data[1]["poster_path"], "/releases/imgs/2.png");
    assert_eq!(fs::read(paths.releases.join("imgs/2.png"))?, b"old cover");

    // The next run asks Gemini only for the two failed themes.
    let saved: Value = serde_json::from_slice(&fs::read(&config)?)?;
    assert_eq!(saved["Pending"], json!(["Старая", "Без копии"]));
    assert!(unfinished(&paths));
    let retry = |answers: [Option<&'static str>; 2]| {
        let calls = Arc::new(AtomicUsize::new(0));
        let log = calls.clone();
        let http = Http::with_transport(
            "https://fixture.test",
            Arc::new(Fake(move |req: &Request| {
                if req.service == Service::Tmdb {
                    let pines = req.url.query_pairs().any(|(_, v)| v == "Pines");
                    let found = if pines { vec![movie()] } else { vec![] };
                    return ok(json!({"results":found}));
                }
                match answers[log.fetch_add(1, Ordering::SeqCst)] {
                    Some(text) => ok(json!({"candidates":[{"content":{"parts":[{"text":text}]}}]})),
                    None => Reply {
                        status: 400,
                        body: vec![],
                    },
                }
            })),
        );
        (http, calls)
    };
    let before = (fs::read(&release)?, fs::read(&config)?);
    let (http, calls) = retry([None, None]);
    publisher.tmdb.http = http;
    assert!(publisher.collections().await.is_err());
    assert_eq!(calls.load(Ordering::SeqCst), 2);
    assert_eq!((fs::read(&release)?, fs::read(&config)?), before);

    let (http, calls) = retry([None, Some("Pines (2026)")]);
    publisher.tmdb.http = http;
    publisher.collections().await?;
    assert_eq!(calls.load(Ordering::SeqCst), 2);
    let data = read(&release);
    assert_eq!(data.as_array().unwrap().len(), 3);
    assert_eq!(data[0]["name"], "Зима");
    assert_eq!(data[1]["poster_path"], "/releases/imgs/2.png");
    assert_eq!(data[2]["name"], "Без копии");
    assert_eq!(data[2]["parts"][0]["id"], 77);
    let state: Value = serde_json::from_slice(&fs::read(&config)?)?;
    assert_eq!(state["Pending"], json!(["Старая"]));
    assert_eq!(state["LastUpdated"], saved["LastUpdated"]);
    assert_eq!(state["Collections"], saved["Collections"]);

    // A theme without local films is finished too, and leaves the release.
    let (http, calls) = retry([Some("No match (2000)"), None]);
    publisher.tmdb.http = http;
    publisher.collections().await?;
    publisher.collections().await?;
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    assert_eq!(read(&release).as_array().unwrap().len(), 2);
    assert!(!unfinished(&paths));
    Ok(())
}

#[tokio::test]
async fn daily_quota_spreads_collections_over_several_runs_before_the_next_update() -> Result<()> {
    let root = tempfile::tempdir()?;
    let paths = Paths::new(root.path(), root.path());
    let store = Arc::new(Store::open(&paths.db())?);
    let rows: Vec<Torrent> = serde_json::from_str(include_str!("fixtures/list.go.json"))?;
    store.merge(&rows)?;
    let catalog = Arc::new(Catalog::new(store.load()?));
    let themes: Vec<_> = (0..50)
        .map(|i| json!({"Title":format!("Тема {i}"),"Overview":"О","Prompt":"П"}))
        .collect();
    let config = paths.state.join("collections.json");
    let old = "2001-01-01T00:00:00Z";
    fs::write(
        &config,
        json!({"Collections":themes,"LastUpdated":old}).to_string(),
    )?;
    let release = paths.releases.join("colls_movie_ai.json");

    // Each run has a new daily quota: (quota, requests made, pending themes).
    for (day, (quota, requests, left)) in [(20, 21, 31), (0, 1, 31), (20, 21, 11), (100, 62, 0)]
        .into_iter()
        .enumerate()
    {
        let calls = Arc::new(AtomicUsize::new(0));
        let log = calls.clone();
        let http = Http::with_transport(
            "https://fixture.test",
            Arc::new(Fake(move |req: &Request| {
                if req.service == Service::Tmdb {
                    return ok(json!({"results":[movie()]}));
                }
                if log.fetch_add(1, Ordering::SeqCst) >= quota {
                    return Reply {
                        status: 429,
                        ..ok(json!({"error":{"details":[
                            {"violations":[{"quotaId":"GenerateRequestsPerDayPerProjectPerModel-FreeTier"}]},
                            {"retryDelay":"12s"}
                        ]}}))
                    };
                }
                let text = req.body.as_ref().unwrap()["contents"][0]["parts"][0]["text"]
                    .as_str()
                    .unwrap();
                let answer = if text.starts_with("Ответь только JSON") {
                    json!([{"Title":format!("Новая {day}"),"Overview":"О","Prompt":"П"}])
                        .to_string()
                } else {
                    "Pines (2026)".into()
                };
                ok(json!({"candidates":[{"content":{"parts":[{"text":answer}]}}]}))
            })),
        );
        if day == 3 {
            // A week has passed. Complete the old release, then start a new one.
            let mut state: Value = serde_json::from_slice(&fs::read(&config)?)?;
            state["LastUpdated"] = json!(old);
            fs::write(&config, state.to_string())?;
        }
        let publisher = Publisher {
            paths: paths.clone(),
            tmdb: Tmdb {
                http,
                store: store.clone(),
            },
            catalog: catalog.clone(),
        };
        assert_eq!(publisher.collections().await.is_ok(), quota > 0);
        assert_eq!(calls.load(Ordering::SeqCst), requests, "day {day}");
        let state: Value = serde_json::from_slice(&fs::read(&config)?)?;
        assert_eq!(state["Pending"].as_array().map_or(0, Vec::len), left);
        assert_eq!(unfinished(&paths), left > 0);
        assert_eq!(read(&release).as_array().unwrap().len(), 50 - left);
        let first = if day == 3 {
            "Новая 3"
        } else {
            "Новая 0"
        };
        assert_eq!(state["Collections"][0]["Title"], first);
    }
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn waits_as_long_as_gemini_asks_after_a_minute_limit() -> Result<()> {
    let count = Arc::new(AtomicUsize::new(0));
    let log = count.clone();
    let http = Http::with_transport(
        "https://fixture.test",
        Arc::new(Fake(move |_: &Request| {
            if log.fetch_add(1, Ordering::SeqCst) == 0 {
                return Reply {
                    status: 429,
                    ..ok(json!({"error":{"details":[
                        {"violations":[{"quotaId":"GenerateRequestsPerMinutePerProjectPerModel"}]},
                        {"retryDelay":"34.2s"}
                    ]}}))
                };
            }
            ok(json!({"candidates":[{"content":{"parts":[{"text":"done"}]}}]}))
        })),
    );
    let start = tokio::time::Instant::now();
    assert_eq!(http.generate("test").await?, "done");
    assert_eq!(start.elapsed().as_secs(), 36);
    assert_eq!(count.load(Ordering::SeqCst), 2);
    Ok(())
}

#[tokio::test]
async fn skips_isolated_empty_pages_but_stops_and_resumes_at_an_outage() -> Result<()> {
    // Category 1 has pages 0 to 9. Only the listed ones contain rows.
    async fn run(filled: &'static [u32], store: &Arc<Store>) -> Result<(usize, usize)> {
        let http = Http::with_transport(
            "https://fixture.test",
            Arc::new(Fake(move |req: &Request| {
                let mut parts = req.url.path().split('/').skip(2);
                let page: u32 = parts.next().unwrap().parse().unwrap();
                if parts.next() != Some("1") {
                    return html("<title>rutor.info</title><div id=index></div>");
                }
                if !filled.contains(&page) {
                    return html(
                        "<title>rutor.info</title><a href='/browse/9/1/0/0'></a><div id=index></div>",
                    );
                }
                html(&format!(
                    "<title>rutor.info</title><a href='/browse/9/1/0/0'></a><div id=index><table><tr>\
                     <td>02 Янв 26</td><td><a href='magnet:?xt=urn:btih:{page}a'></a>\
                     <a href='/torrent/{page}'>Film {page} (2026) WEB-DL</a></td>\
                     <td>1 GB</td><td>1 2</td></tr></table></div>"
                ))
            })),
        );
        let report = scan(&http, store, &Catalog::new(store.load()?)).await?;
        Ok((report.rows, report.failed))
    }

    let root = tempfile::tempdir()?;
    let store = Arc::new(Store::open(&root.path().join("gap.sqlite3"))?);
    assert_eq!(run(&[0, 1, 3, 4, 8, 9], &store).await?, (6, 0));
    assert_eq!(store.resume_at("1")?, 0);

    let store = Arc::new(Store::open(&root.path().join("outage.sqlite3"))?);
    assert_eq!(run(&[0, 1, 9], &store).await?, (2, 1));
    assert_eq!(store.resume_at("1")?, 2);
    assert_eq!(
        run(&[0, 1, 2, 3, 4, 5, 6, 7, 8, 9], &store).await?,
        (9, 0),
        "page 0 is checked again, then the scan resumes at page 2"
    );
    assert_eq!(store.load()?.len(), 10);
    assert_eq!(store.resume_at("1")?, 0);

    let store = Arc::new(Store::open(&root.path().join("first.sqlite3"))?);
    assert_eq!(run(&[1, 2, 3], &store).await?, (0, 1));
    Ok(())
}

#[tokio::test]
async fn jobs_publish_consistent_search_snapshots_without_restarting() -> Result<()> {
    use numruster::{
        config::{Config, Overrides},
        jobs::{Job, Jobs},
    };

    let root = tempfile::tempdir()?;
    let paths = Paths::new(root.path(), root.path());
    let jobs = Jobs::open(
        paths.clone(),
        Overrides::default(),
        Config::default().ports(),
    )?;
    let initial = jobs.app.catalog.borrow().clone();
    let round = Arc::new(AtomicUsize::new(0));
    let seq = round.clone();
    let http = Http::with_transport(
        "https://fixture.test",
        Arc::new(Fake(move |r: &Request| match r.url.path() {
            "/browse/0/1/0/0" => {
                let data = include_str!("fixtures/list.html");
                match seq.fetch_add(1, Ordering::SeqCst) {
                    0 => html(data),
                    1 => html(&data.replace("<b>15</b>", "<b>38</b>")),
                    _ => html(&data.replace("Pines", "Trees")),
                }
            }
            p if p.starts_with("/browse/") => html("<title>rutor.info</title><div id=index></div>"),
            "/torrent/1" => {
                html("<table id=details><a href='https://www.imdb.com/title/tt123/'></a></table>")
            }
            "/torrent/2" => html("<table id=details></table>"),
            "/3/find/tt123" => ok(json!({"movie_results":[{"id":77}]})),
            "/3/movie/77" => ok(movie()),
            "/3/movie/77/alternative_titles" => ok(json!({"titles":[]})),
            "/3/search/movie" => ok(json!({"results":[]})),
            path => panic!("unexpected request {path}"),
        })),
    );
    jobs.process(Job::Releases, http.clone()).await?;
    let first = jobs.app.catalog.borrow().clone();
    assert!(initial.rows.is_empty());
    assert_eq!(first.find("pines")[0].imdb_id, "tt123");
    assert_eq!(first.find("pines")[0].seed, 15);
    jobs.process(Job::Releases, http.clone()).await?;
    let second = jobs.app.catalog.borrow().clone();
    assert_eq!(first.find("Pines")[0].seed, 15);
    assert_eq!(second.find("Pines")[0].seed, 38);
    assert_eq!(second.find("Pines")[0].imdb_id, "tt123");
    jobs.process(Job::Releases, http).await?;
    let third = jobs.app.catalog.borrow().clone();
    assert!(third.find("Pines").is_empty());
    assert_eq!(third.find("Trees")[0].imdb_id, "tt123");
    assert_eq!(third.rows.len(), 2);
    drop(jobs);
    let reopened = Jobs::open(paths, Overrides::default(), Config::default().ports())?;
    assert_eq!(
        reopened.app.catalog.borrow().find("Trees")[0].imdb_id,
        "tt123"
    );
    Ok(())
}

#[tokio::test]
async fn restarts_interrupted_initial_scan_without_skipping_older_pages() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("resume.sqlite3");
    let page = include_str!("fixtures/list.html");
    let second = page
        .replace("ABC123", "ABC999")
        .replace("/torrent/1", "/torrent/3");
    let transport = |recover: bool| {
        let second = second.clone();
        Http::with_transport(
            "https://fixture.test",
            Arc::new(Fake(move |r: &Request| match r.url.path() {
                "/browse/0/1/0/0" => html(page),
                "/browse/1/1/0/0" if recover => html(&second),
                "/browse/1/1/0/0" => Reply {
                    status: 404,
                    body: vec![],
                },
                _ => html("<title>rutor.info</title><div id=index></div>"),
            })),
        )
    };
    {
        let store = Arc::new(Store::open(&path)?);
        let report = scan(&transport(false), &store, &Catalog::default()).await?;
        assert_eq!(report.failed, 1);
        assert_eq!(store.resume_at("1")?, 1);
        assert_eq!(store.load()?.len(), 2);
    }
    let store = Arc::new(Store::open(&path)?);
    let previous = Catalog::new(store.load()?);
    let report = scan(&transport(true), &store, &previous).await?;
    assert_eq!((report.failed, report.pages), (0, 12));
    assert_eq!(store.resume_at("1")?, 0);
    assert_eq!(store.load()?.len(), 3);
    Ok(())
}

#[tokio::test]
async fn exports_every_release_group_and_prefers_best_version_on_same_day() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let paths = Paths::new(dir.path(), dir.path());
    let store = Arc::new(Store::open(&paths.db())?);
    let cases = [
        ("Movie", Kind::Movie, "movies_id.json"),
        ("Series", Kind::Tv, "tv_id.json"),
        ("CartoonMovie", Kind::Movie, "cartoons_id.json"),
        ("CartoonSeries", Kind::Tv, "cartoons_tv_id.json"),
        ("Anime", Kind::Tv, "anime_id.json"),
    ];
    for (category, kind, _) in cases {
        let mut item = movie();
        item["genre_ids"] = json!([]);
        item["vote_count"] = json!(0);
        let mut entity = numruster::tmdb::Entity::parse(kind, &item).unwrap();
        entity.detailed = true;
        entity.updated = jiff::Timestamp::now().as_second();
        store.cache(kind.name(), 77, "", &serde_json::to_value(&entity)?)?;
        for quality in [200, 308] {
            let hash = format!("{category}{quality}");
            let row = Torrent {
                name: "Ёлки".into(),
                title: format!("Ёлки (2026) {quality}"),
                year: 2026,
                categories: category.into(),
                hash: hash.clone(),
                link: format!("/torrent/{hash}"),
                video_quality: quality,
                create_date: "2026-01-13T00:00:00Z".into(),
                ..Torrent::default()
            };
            store.merge(&[row])?;
            store.associate(&hash, kind.name(), 77)?;
        }
    }
    let catalog = Arc::new(Catalog::new(store.load()?));
    let http = Http::with_transport(
        "https://fixture.test",
        Arc::new(Fake(|_: &Request| -> Reply {
            panic!("unexpected cache miss")
        })),
    );
    let publisher = Publisher {
        paths: paths.clone(),
        catalog,
        tmdb: Tmdb { http, store },
    };
    publisher.recent(2026).await?;
    for (_, kind, file) in cases
        .into_iter()
        .chain([("Movie", Kind::Movie, "4k_id.json")])
    {
        let data = read(&paths.releases.join(file));
        assert_eq!(data["items"].as_array().unwrap().len(), 1);
        let item = &data["items"][0];
        assert_eq!(item["media_type"], kind.name());
        assert!(item.get("genre_ids").is_none());
        assert!(item.get("vote_count").is_none());
        assert_eq!(item["torrent"][0]["quality"], 308);
        assert!(item["torrent"][0].get("voice").is_none());
    }
    Ok(())
}

#[tokio::test]
async fn stale_external_id_falls_back_to_title_but_unauthorized_keeps_good_release() -> Result<()> {
    let root = tempfile::tempdir()?;
    let paths = Paths::new(root.path(), root.path());
    let store = Arc::new(Store::open(&paths.db())?);
    let mut row: Torrent =
        serde_json::from_str::<Vec<Torrent>>(include_str!("fixtures/list.go.json"))?.remove(0);
    row.imdb_id = "tt999".into();
    store.merge(&[row])?;
    let catalog = Arc::new(Catalog::new(store.load()?));
    let failed = Http::with_transport(
        "https://fixture.test",
        Arc::new(Fake(|_: &Request| Reply {
            status: 401,
            body: vec![],
        })),
    );
    let mut publisher = Publisher {
        paths: paths.clone(),
        catalog,
        tmdb: Tmdb {
            http: failed,
            store,
        },
    };
    fs::create_dir_all(&paths.releases)?;
    let release = paths.releases.join("movies_id.json");
    fs::write(&release, "last-good")?;
    assert!(publisher.recent(2026).await.is_err());
    assert_eq!(fs::read_to_string(&release)?, "last-good");
    publisher.tmdb.http = Http::with_transport(
        "https://fixture.test",
        Arc::new(Fake(|req: &Request| match req.url.path() {
            "/3/find/tt999" => Reply {
                status: 404,
                body: vec![],
            },
            "/3/search/movie" => ok(json!({"results":[movie()]})),
            "/3/movie/77" => ok(movie()),
            "/3/movie/77/alternative_titles" => ok(json!({"titles":[]})),
            p => panic!("unexpected path {p}"),
        })),
    );
    publisher.recent(2026).await?;
    assert_eq!(read(&release)["items"][0]["id"], 77);
    Ok(())
}

fn release(hash: &str, category: &str, name: &str, year: i32) -> Torrent {
    Torrent {
        name: name.into(),
        title: format!("{name} ({year})"),
        year,
        categories: category.into(),
        hash: hash.into(),
        link: format!("/torrent/{hash}"),
        video_quality: 200,
        create_date: "2026-01-13T00:00:00Z".into(),
        ..Torrent::default()
    }
}

fn ids(release: &Value) -> Vec<i64> {
    let items = release["items"].as_array().unwrap();
    items.iter().map(|i| i["id"].as_i64().unwrap()).collect()
}

#[tokio::test]
async fn publishes_kinopoisk_collections_with_local_releases() -> Result<()> {
    let root = tempfile::tempdir()?;
    let paths = Paths::new(root.path(), root.path());
    let store = Arc::new(Store::open(&paths.db())?);
    let by_kp = Torrent {
        kp_id: "11".into(),
        ..release("a", "Movie", "Other name", 2020)
    };
    // The same ID on a release of the wrong kind must not be used.
    let wrong = Torrent {
        kp_id: "12".into(),
        ..release("b", "Series", "Soundtrack", 2021)
    };
    let by_title = release("c", "Movie", "Second", 2021);
    let show = release("d", "TVShow", "Show", 2019);
    store.merge(&[by_kp, wrong, by_title, show])?;
    let catalog = Arc::new(Catalog::new(store.load()?));
    let transport = |quota: bool| {
        let mut http = Http::with_transport(
            "https://fixture.test",
            Arc::new(Fake(move |req: &Request| {
                let args: std::collections::HashMap<_, _> = req.url.query_pairs().collect();
                if req.service == Service::Kinopoisk {
                    if !quota {
                        return Reply {
                            status: 402,
                            body: vec![],
                        };
                    }
                    let reality = args.contains_key("countries");
                    let item = |id: i64, imdb: &str, name: &str, year: i64| {
                        json!({"kinopoiskId":id, "imdbId":imdb, "nameRu":name, "year":year,
                               "nameOriginal":null})
                    };
                    let items = match (&*args["type"], &*args["page"]) {
                        ("TV_SHOW", "1") if reality => vec![item(20, "", "Show", 2020)],
                        ("TOP_POPULAR_ALL", "1") => {
                            vec![item(11, "tt1", "First", 2020), item(12, "", "Second", 2022)]
                        }
                        ("TOP_POPULAR_ALL", "2") => {
                            let mut series = item(15, "tt15", "Second", 2021);
                            series["type"] = json!("TV_SERIES");
                            vec![
                                item(13, "", "No release", 2020),
                                item(14, "", "Unknown", 2020),
                                series,
                            ]
                        }
                        _ => vec![],
                    };
                    return ok(json!({"totalPages":2, "items":items}));
                }
                let found = |id: i64, name: &str, date: &str| json!({"id":id, "title":name, "original_title":name, "release_date":date});
                match req.url.path() {
                    "/3/find/tt1" => ok(json!({"movie_results":[{"id":1}]})),
                    "/3/find/tt15" => ok(json!({"movie_results":[]})),
                    "/3/movie/1" => ok(found(1, "First", "2020-01-01")),
                    "/3/movie/2" => ok(found(2, "Second", "2021-01-01")),
                    "/3/movie/3" => ok(found(3, "No release", "2020-01-01")),
                    "/3/tv/4" => ok(found(4, "Show", "2019-01-01")),
                    p if p.ends_with("/alternative_titles") => ok(json!({"titles":[]})),
                    "/3/search/movie" => ok(json!({"results": match &*args["query"] {
                        "Second" => vec![found(9, "Second", "1990-01-01"),
                                         found(2, "Second", "2021-01-01")],
                        // The exact title wins over the first result.
                        "No release" => vec![found(9, "No release 2", "2020-01-01"),
                                             found(3, "No release", "2020-01-01")],
                        _ => vec![],
                    }})),
                    "/3/search/tv" => ok(json!({"results":[found(4, "Show", "2019-01-01")]})),
                    path => panic!("unexpected request {path}"),
                }
            })),
        );
        http.kinopoisk = true;
        http
    };
    let mut publisher = Publisher {
        paths: paths.clone(),
        catalog,
        tmdb: Tmdb {
            http: transport(true),
            store,
        },
    };
    // Seven collections are empty in this test. They do not stop the others.
    let error = publisher.kinopoisk().await.unwrap_err();
    assert!(error.to_string().starts_with("7 "), "{error}");
    let path = paths.releases.join("kp_popular_id.json");
    let popular = read(&path);
    assert_eq!(ids(&popular), [1, 2, 3]);
    // Without a release the item keeps its title and an empty list.
    assert_eq!(popular["items"][2]["torrent"], json!([]));
    assert_eq!(popular["items"][2]["title"], "No release");
    assert!(popular["items"][0].get("title").is_none());
    assert_eq!(popular["items"][0]["torrent"][0]["name"], "Other name");
    assert_eq!(popular["items"][1]["torrent"][0]["name"], "Second");
    let reality = read(&paths.releases.join("kp_reality_id.json"));
    assert_eq!(ids(&reality), [4]);
    assert_eq!(reality["items"][0]["media_type"], "tv");
    assert!(!paths.releases.join("kp_love_id.json").exists());

    // Without quota nothing is replaced, and the rest is not requested.
    let old = fs::read(&path)?;
    publisher.tmdb.http = transport(false);
    let error = publisher.kinopoisk().await.unwrap_err();
    assert!(error.to_string().starts_with("1 "), "{error}");
    assert_eq!(fs::read(&path)?, old);
    Ok(())
}

#[tokio::test]
async fn adds_images_once_refreshes_series_and_drops_finished_ones() -> Result<()> {
    let root = tempfile::tempdir()?;
    let paths = Paths::new(root.path(), root.path());
    let store = Arc::new(Store::open(&paths.db())?);
    let now = jiff::Timestamp::now().as_second();
    let mut rows = Vec::new();
    // Series 1 returned with a new season after its record had expired.
    // Series 2 is finished, series 3 cannot be updated and keeps its record.
    for (id, last, age) in [
        (1, "2019-01-01", 8),
        (2, "2019-01-01", 1),
        (3, "2026-01-01", 8),
    ] {
        let mut entity = numruster::tmdb::Entity::parse(
            Kind::Tv,
            &json!({"id":id, "name":"S", "first_air_date":"2014-01-01", "last_air_date":last}),
        )
        .unwrap();
        entity.imdb_id = format!("tt{id}");
        entity.detailed = true;
        entity.updated = now - age * 24 * 3600;
        store.cache("tv", id, &entity.imdb_id, &serde_json::to_value(&entity)?)?;
        rows.push(release(
            &format!("h{id}"),
            "Series",
            &format!("S{id}"),
            2014,
        ));
    }
    store.merge(&rows)?;
    for id in 1..=3 {
        store.associate(&format!("h{id}"), "tv", id)?;
    }
    let images = Arc::new(AtomicUsize::new(0));
    let log = images.clone();
    let http = Http::with_transport(
        "https://fixture.test",
        Arc::new(FakeWithLogos(move |req: &Request| match req.url.path() {
            "/3/tv/1" => ok(json!({
                "id":1, "name":"S", "first_air_date":"2014-01-01", "last_air_date":"2026-02-01",
                "poster_path":"/p.jpg", "backdrop_path":"/b.jpg"
            })),
            "/3/tv/3" => Reply {
                status: 404,
                body: vec![],
            },
            "/3/tv/1/alternative_titles" => ok(json!({"results":[]})),
            "/3/tv/1/images" => {
                log.fetch_add(1, Ordering::SeqCst);
                ok(json!({"logos":[{"file_path":"/l.png","iso_639_1":"ru","aspect_ratio":2.5}]}))
            }
            "/3/tv/3/images" => {
                log.fetch_add(1, Ordering::SeqCst);
                ok(json!({"logos":[]}))
            }
            path => panic!("unexpected request {path}"),
        })),
    );
    let publisher = Publisher {
        paths: paths.clone(),
        catalog: Arc::new(Catalog::new(store.load()?)),
        tmdb: Tmdb {
            http,
            store: store.clone(),
        },
    };
    for _ in 0..2 {
        publisher.recent(2026).await?;
        let data = read(&paths.releases.join("tv_id.json"));
        assert_eq!(ids(&data), [3, 1]);
        let item = &data["items"][1];
        assert_eq!(item["poster_path"], "https://image.tmdb.org/t/p/w342/p.jpg");
        assert_eq!(
            item["backdrop_path"],
            "https://image.tmdb.org/t/p/w1280/b.jpg"
        );
        assert_eq!(
            item["logo"],
            json!({"file_path":"/l.png", "aspect_ratio":2.5, "lang":"ru"})
        );
        assert!(data["items"][0].get("logo").is_none());
        assert_eq!(images.load(Ordering::SeqCst), 2);
    }
    assert_eq!(store.by_id("tv", 1)?.unwrap()["imdb_id"], "tt1");
    Ok(())
}

#[tokio::test]
async fn collections_can_be_switched_off_together_with_their_key() -> Result<()> {
    use numruster::{
        config::{Config, Overrides},
        jobs::{Job, Jobs},
    };

    let root = tempfile::tempdir()?;
    let paths = Paths::new(root.path(), root.path());
    let ports = Config::default().ports();
    fs::write(&paths.config, "tmdbtoken: test\ncollections: false\n")?;
    let jobs = Jobs::open(paths.clone(), Overrides::default(), ports)?;
    jobs.run_all(&[Job::Collections]).await?;
    assert!(!paths.state.join("collections.json").exists());
    fs::write(&paths.config, "tmdbtoken: test\n")?;
    assert!(jobs.run_all(&[Job::Collections]).await.is_err());
    Ok(())
}

#[tokio::test]
async fn legends_include_films_without_releases() -> Result<()> {
    let root = tempfile::tempdir()?;
    let paths = Paths::new(root.path(), root.path());
    let store = Arc::new(Store::open(&paths.db())?);
    let http = Http::with_transport(
        "https://fixture.test",
        Arc::new(Fake(|req: &Request| match req.url.path() {
            "/3/movie/top_rated" => ok(json!({"results":[movie()]})),
            "/3/movie/77/alternative_titles" => ok(json!({"titles":[]})),
            path => panic!("unexpected request {path}"),
        })),
    );
    let publisher = Publisher {
        paths: paths.clone(),
        catalog: Arc::new(Catalog::default()),
        tmdb: Tmdb { http, store },
    };
    publisher.legends().await?;
    let item = &read(&paths.releases.join("legends_id.json"))["items"][0];
    assert_eq!(item["title"], "Ёлки");
    assert_eq!(item["torrent"], json!([]));
    Ok(())
}
