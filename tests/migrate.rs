use numruster::{migrate, model::Torrent, store::Store};
use serde_json::json;
use std::{
    fs,
    path::{Path, PathBuf},
};

/// Written by the Go version with bbolt, on little-endian and big-endian CPUs.
const FIXTURES: [&str; 2] = ["numparser-le.db", "numparser-be.db"];

fn fixture(name: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures")
        .join(name)
}

fn hash(n: u32) -> String {
    format!("{n:040x}")
}

#[test]
fn imports_go_database_and_leaves_it_unchanged() {
    for name in FIXTURES {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("db/new.sqlite3");
        let source = fixture(name);
        let original = fs::read(&source).unwrap();
        let report = migrate::run(&source, &target).unwrap();
        assert!(report.contains("релизы: 40 из 40"), "{report}");
        assert!(report.contains("записи TMDB: 2 из 2"), "{report}");
        // One link points to a TMDB record that is not in the database.
        assert!(report.contains("связи с TMDB: 2 из 3"), "{report}");
        assert_eq!(fs::read(&source).unwrap(), original);

        let store = Store::open(&target).unwrap();
        let rows = store.load().unwrap();
        assert_eq!(rows.len(), 40);
        assert_eq!(rows[0].name, "Фильм 0");
        assert_eq!(rows[0].create_date, "2020-01-02T00:00:00+03:00");
        assert_eq!(rows[1].names, None);
        assert_eq!(rows[2].link, "/torrent/2/film");
        assert!(rows[3].title.chars().count() > 3000);
        assert_eq!((&*rows[4].imdb_id, &*rows[4].kp_id), ("tt0000603", "301"));
        assert_eq!((&*rows[5].imdb_id, &*rows[5].kp_id), ("", ""));

        let movie = store.by_hash("movie", &hash(0)).unwrap().unwrap();
        assert_eq!(
            movie,
            json!({
                "id": 603, "kind": "movie", "imdb_id": "tt0000603",
                "title": "Матрица", "original_title": "Матрица original",
                "titles": ["Другое имя"], "year": 1999, "release_date": "14.10.1999",
                "genres": [18, 35], "countries": ["US"],
                "vote_average": 7.5, "vote_count": 1200, "popularity": 12.25,
                "poster": "https://image.tmdb.org/t/p/w500/poster.jpg",
                "backdrop": "https://image.tmdb.org/t/p/w1280/back.jpg",
                "last_air_date": "", "logo": null, "logo_checked": false,
                "detailed": false, "updated": movie["updated"],
            })
        );
        assert!(movie["updated"].as_i64().unwrap() > 0);
        let tv = store.by_hash("tv", &hash(1)).unwrap().unwrap();
        assert_eq!(tv["title"], "Сериал");
        assert_eq!(tv["year"], 2015);
        assert_eq!(tv["countries"], json!(["GB"]));
        assert_eq!(store.by_hash("movie", &hash(2)).unwrap(), None);
    }
}

#[test]
fn import_keeps_newer_rows_and_can_be_repeated() {
    let dir = tempfile::tempdir().unwrap();
    let target = dir.path().join("new.sqlite3");
    let store = Store::open(&target).unwrap();
    let row = |hash: String, link: &str| Torrent {
        hash,
        link: link.into(),
        seed: 500,
        ..Torrent::default()
    };
    // Row 6 was replaced on the tracker: the same page, another hash.
    store
        .merge(&[
            row(hash(4), "/torrent/4/film"),
            row(hash(1000), "/torrent/6/film"),
        ])
        .unwrap();
    let cached = json!({"title": "newer"});
    store.cache("movie", 603, "tt0000603", &cached).unwrap();
    drop(store);
    let first = migrate::run(&fixture(FIXTURES[0]), &target).unwrap();
    assert!(first.contains("релизы: 38 из 40"), "{first}");
    let again = migrate::run(&fixture(FIXTURES[0]), &target).unwrap();
    assert!(again.contains("релизы: 0 из 40"), "{again}");
    assert!(again.contains("связи с TMDB: 0 из 3"), "{again}");

    let store = Store::open(&target).unwrap();
    let rows = store.load().unwrap();
    assert_eq!(rows.len(), 40);
    let kept = rows.iter().find(|r| r.hash == hash(4)).unwrap();
    assert_eq!((kept.seed, &*kept.imdb_id), (500, "tt0000603"));
    assert!(rows.iter().all(|r| r.hash != hash(6)));
    assert_eq!(store.by_hash("movie", &hash(0)).unwrap(), Some(cached));
}

#[test]
fn rejects_missing_foreign_and_damaged_files_without_partial_import() {
    let dir = tempfile::tempdir().unwrap();
    let source = dir.path().join("old.db");
    let target = dir.path().join("new.sqlite3");
    assert!(migrate::run(&source, &target).is_err());
    for content in [&b""[..], b"SQLite format 3\0", &[0; 8192]] {
        fs::write(&source, content).unwrap();
        assert!(migrate::run(&source, &target).is_err());
    }
    assert!(!target.exists());

    let good = fs::read(fixture(FIXTURES[0])).unwrap();
    // One damaged header is not a problem: bbolt keeps two.
    let mut data = good.clone();
    data[20..40].fill(0xff);
    fs::write(&source, &data).unwrap();
    let _ = migrate::run(&source, &dir.path().join("header.sqlite3")).unwrap();
    // Any damage must end with an error or a count, never with a panic.
    for start in (2048..good.len()).step_by(3 * 1024) {
        for (offset, byte) in [(0, 0xff), (8, 0xff), (10, 0xff), (20, 0xff), (24, 0x02)] {
            let mut data = good.clone();
            data[start + offset..start + offset + 2].fill(byte);
            fs::write(&source, &data).unwrap();
            let path = dir.path().join("damaged.sqlite3");
            if migrate::run(&source, &path).is_err() && path.exists() {
                assert_eq!(Store::open(&path).unwrap().counts().unwrap(), [0; 3]);
            }
            let _ = fs::remove_file(&path);
        }
    }
    fs::write(&source, &good[..good.len() / 2]).unwrap();
    assert!(migrate::run(&source, &target).is_err());
}

#[test]
fn refuses_database_that_is_in_use() {
    let dir = tempfile::tempdir().unwrap();
    let source = dir.path().join("old.db");
    fs::copy(fixture(FIXTURES[0]), &source).unwrap();
    let running = fs::File::open(&source).unwrap();
    running.lock().unwrap();
    let error = migrate::run(&source, &dir.path().join("new.sqlite3")).unwrap_err();
    assert!(error.to_string().contains("stop NUMParser"), "{error}");
}
