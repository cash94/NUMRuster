//! Kinopoisk collections. Their titles are matched to TMDB and to releases in
//! the local catalog. A title without a release has an empty list of torrents.

use super::{Matched, Publisher, preferred};
use crate::{
    http::out_of_quota,
    model::{Torrent, clean},
    tmdb::{Entity, Kind},
};
use anyhow::{Result, ensure};
use futures_util::{StreamExt, stream};
use serde::Deserialize;
use std::{
    collections::{HashMap, HashSet},
    sync::Arc,
    time::Duration,
};

const PAGE: usize = 20;

struct Collection {
    file: &'static str,
    source: Source,
    kind: Kind,
    limit: usize,
}

enum Source {
    Collection(&'static str),
    /// Russian (country 34) reality TV (genre 30).
    Reality,
}

const fn collection(
    file: &'static str,
    name: &'static str,
    kind: Kind,
    limit: usize,
) -> Collection {
    Collection {
        file,
        source: Source::Collection(name),
        kind,
        limit,
    }
}

const COLLECTIONS: [Collection; 9] = [
    collection("kp_popular_id.json", "TOP_POPULAR_ALL", Kind::Movie, 700),
    collection(
        "kp_pop_movies_id.json",
        "TOP_POPULAR_MOVIES",
        Kind::Movie,
        700,
    ),
    collection("kp_pop_series_id.json", "POPULAR_SERIES", Kind::Tv, 700),
    Collection {
        file: "kp_reality_id.json",
        source: Source::Reality,
        kind: Kind::Tv,
        limit: 400,
    },
    collection("kp_top250_id.json", "TOP_250_MOVIES", Kind::Movie, 250),
    collection("kp_top250_tv_id.json", "TOP_250_TV_SHOWS", Kind::Tv, 250),
    collection("kp_family_id.json", "FAMILY", Kind::Movie, 230),
    collection("kp_comics_id.json", "COMICS_THEME", Kind::Movie, 100),
    collection("kp_love_id.json", "LOVE_THEME", Kind::Movie, 70),
];

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Page {
    #[serde(default)]
    total_pages: usize,
    items: Vec<Item>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Item {
    kinopoisk_id: Option<i64>,
    imdb_id: Option<String>,
    name_ru: Option<String>,
    name_original: Option<String>,
    name_en: Option<String>,
    year: Option<i32>,
    #[serde(rename = "type")]
    format: Option<String>,
}

impl Item {
    /// The popular collection mixes films and series.
    fn fits(&self, kind: Kind) -> bool {
        match self.format.as_deref() {
            Some("FILM" | "VIDEO") => kind == Kind::Movie,
            Some("TV_SERIES" | "MINI_SERIES" | "TV_SHOW") => kind == Kind::Tv,
            _ => true,
        }
    }
}

/// Releases by the IDs found on their tracker pages.
struct Index<'a> {
    kinopoisk: HashMap<&'a str, Vec<&'a Arc<Torrent>>>,
    imdb: HashMap<&'a str, Vec<&'a Arc<Torrent>>>,
}

impl<'a> Index<'a> {
    fn new(rows: &'a [Arc<Torrent>]) -> Self {
        let mut index = Self {
            kinopoisk: HashMap::new(),
            imdb: HashMap::new(),
        };
        for row in rows {
            for (map, id) in [
                (&mut index.kinopoisk, &row.kp_id),
                (&mut index.imdb, &row.imdb_id),
            ] {
                if !id.is_empty() {
                    map.entry(id.as_str()).or_default().push(row);
                }
            }
        }
        index
    }
}

fn fits(row: &Torrent, kind: Kind) -> bool {
    match row.categories.as_str() {
        "Movie" | "DocMovie" | "CartoonMovie" => kind == Kind::Movie,
        "Series" | "DocSeries" | "CartoonSeries" | "TVShow" | "Anime" => kind == Kind::Tv,
        _ => true,
    }
}

impl Publisher {
    pub async fn kinopoisk(&self) -> Result<()> {
        if !self.tmdb.http.kinopoisk {
            tracing::info!("no kptoken, skipping Kinopoisk collections");
            return Ok(());
        }
        let index = Index::new(&self.catalog.rows);
        let mut failed = 0;
        for c in &COLLECTIONS {
            if let Err(err) = self.kinopoisk_collection(c, &index).await {
                tracing::error!(file = c.file, %err, "kept previous release");
                failed += 1;
                if out_of_quota(&err) {
                    break;
                }
            }
        }
        ensure!(failed == 0, "{failed} Kinopoisk collections failed");
        Ok(())
    }

    async fn kinopoisk_collection(&self, c: &Collection, index: &Index<'_>) -> Result<()> {
        let items = self.kinopoisk_items(c).await?;
        ensure!(!items.is_empty(), "Kinopoisk returned no titles");
        let mut pending = stream::iter(items)
            .map(|item| async move {
                let entity = self.kinopoisk_entity(c.kind, &item).await?;
                Ok::<_, anyhow::Error>(entity.map(|entity| Matched {
                    row: self.kinopoisk_release(c.kind, &item, &entity, index),
                    entity,
                }))
            })
            .buffered(4);
        let mut seen = HashSet::new();
        let mut found = Vec::new();
        while let Some(result) = pending.next().await {
            if let Some(m) = result?
                && seen.insert(m.entity.id)
            {
                found.push(m);
            }
        }
        drop(pending);
        self.publish(c.file, found).await
    }

    async fn kinopoisk_items(&self, c: &Collection) -> Result<Vec<Item>> {
        let mut items = Vec::new();
        for page in 1..=c.limit.div_ceil(PAGE) {
            if page > 1 {
                tokio::time::sleep(Duration::from_millis(300)).await;
            }
            let number = page.to_string();
            let (path, mut params) = match c.source {
                Source::Collection(name) => ("/collections", vec![("type", name)]),
                Source::Reality => (
                    "",
                    vec![
                        ("countries", "34"),
                        ("genres", "30"),
                        ("type", "TV_SHOW"),
                        ("order", "NUM_VOTE"),
                    ],
                ),
            };
            params.push(("page", &number));
            let data = self.tmdb.http.kinopoisk(path, &params).await?;
            let page_data: Page = serde_json::from_value(data)?;
            let last = page_data.items.is_empty() || page >= page_data.total_pages;
            items.extend(page_data.items);
            if last {
                break;
            }
        }
        items.truncate(c.limit);
        Ok(items)
    }

    /// Try the IMDb ID, then the titles. The year may differ by one.
    async fn kinopoisk_entity(&self, kind: Kind, item: &Item) -> Result<Option<Entity>> {
        if let Some(imdb) = item.imdb_id.as_deref().filter(|id| !id.is_empty())
            && let Some(entity) = self.tmdb.external(kind, imdb).await?
        {
            return Ok(Some(entity));
        }
        // A search would find a film with the same title as the series.
        if !item.fits(kind) {
            return Ok(None);
        }
        let year = item.year.filter(|y| *y > 0);
        for name in [&item.name_ru, &item.name_original, &item.name_en]
            .into_iter()
            .flatten()
        {
            let mut found = self.tmdb.search(kind, name).await?;
            found.retain(|e| year.is_none_or(|y| e.year > 0 && e.year.abs_diff(y) <= 1));
            let title = clean(name);
            let exact = found
                .iter()
                .position(|e| clean(&e.title) == title || clean(&e.original_title) == title);
            if !found.is_empty() {
                let entity = found.swap_remove(exact.unwrap_or(0));
                return Ok(Some(self.tmdb.complete(entity).await));
            }
        }
        Ok(None)
    }

    fn kinopoisk_release(
        &self,
        kind: Kind,
        item: &Item,
        entity: &Entity,
        index: &Index<'_>,
    ) -> Option<Arc<Torrent>> {
        let best = |rows: Option<&Vec<&Arc<Torrent>>>| {
            rows?
                .iter()
                .filter(|row| fits(row, kind))
                .min_by(|a, b| preferred(a, b))
                .map(|row| Arc::clone(row))
        };
        let kp = item.kinopoisk_id.unwrap_or_default().to_string();
        let imdb = item.imdb_id.as_deref().unwrap_or_default();
        if let Some(row) = best(index.kinopoisk.get(kp.as_str()))
            .or_else(|| best(index.imdb.get(imdb)))
            .or_else(|| best(index.imdb.get(entity.imdb_id.as_str())))
        {
            return Some(row);
        }
        let year = match entity.year {
            0 => item.year.unwrap_or_default(),
            year => year,
        };
        let year = if year > 0 {
            year.to_string()
        } else {
            String::new()
        };
        std::iter::once(&entity.original_title)
            .chain(entity.titles.iter().filter(|s| !clean(s).is_empty()))
            .find_map(|alias| {
                self.catalog
                    .find(&format!("{} {alias} {year}", entity.title))
                    .into_iter()
                    .filter(|row| fits(row, kind))
                    .min_by(|a, b| preferred(a, b))
            })
            .map(|row| Arc::new(row.clone()))
    }
}
