//! Repeatable offline workload. Override the number of synthetic rows with NUMRUSTER_BENCH_ROWS.
use anyhow::Result;
use numruster::{model::Torrent, search::Catalog, store::Store};
use std::{hint::black_box, sync::Arc, time::Instant};

fn sample(id: usize) -> Torrent {
    let year = 2000 + (id % 25) as i32;
    let name = format!("Фильм {} Эпизод {}", id % 1000, id);
    let alias = format!("Story {id}");
    Torrent {
        title: format!("{name} / {alias} ({year}) WEB-DL 1080p | D"),
        name,
        names: Some(vec![alias]),
        year,
        categories: "Movie".into(),
        link: format!("/torrent/{id}"),
        hash: format!("{id:040x}"),
        seed: 10,
        magnet: format!("magnet:?xt=urn:btih:{id:040x}"),
        size: "4.2 GB".into(),
        tracker: "Rutor".into(),
        create_date: "2025-01-01T00:00:00Z".into(),
        video_quality: 200,
        audio_quality: 300,
        ..Torrent::default()
    }
}

fn main() -> Result<()> {
    let count = std::env::var("NUMRUSTER_BENCH_ROWS")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(100_000usize);
    assert!(count > 0);
    let tmp = tempfile::tempdir()?;
    let store = Store::open(&tmp.path().join("bench.sqlite3"))?;
    let start = Instant::now();
    for first in (0..count).step_by(100) {
        let batch: Vec<_> = (first..(first + 100).min(count)).map(sample).collect();
        store.merge(&batch)?;
    }
    let insert = start.elapsed();
    let start = Instant::now();
    let catalog = Catalog::new(store.take_changes()?);
    let index = start.elapsed();
    assert_eq!(catalog.rows.len(), count);
    let mut times = Vec::new();
    for n in 1..=2000 {
        let query = format!("Фильм {} эпизод", n * 101 % count);
        let start = Instant::now();
        let result = catalog.find(black_box(&query));
        times.push(start.elapsed());
        assert!(!result.is_empty());
        black_box(result);
    }
    times.sort_unstable();
    let start = Instant::now();
    let all = catalog.find("фильм");
    let broad = start.elapsed();
    assert_eq!(all.len(), count);

    let start = Instant::now();
    let mut row = sample(count - 1);
    row.seed = 9000;
    let updated = catalog.updated(vec![Arc::new(row)]);
    let refresh = start.elapsed();
    assert_eq!(updated.rows[count - 1].seed, 9000);
    println!(
        "rows={count} sqlite_write={insert:?} read_and_index={index:?} search_p50={:?} search_p95={:?} broad={broad:?} update={refresh:?}",
        times[1000], times[1900]
    );
    Ok(())
}
