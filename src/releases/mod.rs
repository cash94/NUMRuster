pub mod export;
mod filters;
mod kinopoisk;

use crate::{
    files::Paths,
    model::{Torrent, clean},
    search::Catalog,
    tmdb::{Entity, Kind, Tmdb},
};
use anyhow::{Result, ensure};
use futures_util::{StreamExt, stream};
use std::{
    cmp::Ordering,
    collections::{BTreeMap, HashSet},
    sync::Arc,
};

#[derive(Clone)]
pub struct Publisher {
    pub paths: Paths,
    pub catalog: Arc<Catalog>,
    pub tmdb: Tmdb,
}

pub struct Matched {
    pub entity: Entity,
    /// `None` when the title is known to TMDB but has no release.
    pub row: Option<Arc<Torrent>>,
}

/// Files hold at most this many titles.
const LIMIT: usize = 1000;
/// One series has many releases. 6000 of them gave only 969 suitable series.
const MAX_SERIES_ROWS: usize = 15_000;

type Filter = fn(&Entity, i32) -> bool;

#[derive(Clone, Copy)]
enum Group {
    Movies,
    FourK,
    Series,
    Cartoons,
    CartoonSeries,
    Anime,
}

impl Group {
    fn file(self) -> &'static str {
        match self {
            Self::Movies => "movies_id.json",
            Self::FourK => "4k_id.json",
            Self::Series => "tv_id.json",
            Self::Cartoons => "cartoons_id.json",
            Self::CartoonSeries => "cartoons_tv_id.json",
            Self::Anime => "anime_id.json",
        }
    }

    fn kind(self) -> Kind {
        match self {
            Self::Movies | Self::FourK | Self::Cartoons => Kind::Movie,
            _ => Kind::Tv,
        }
    }

    fn accepts(self, t: &Torrent, year: i32) -> bool {
        match self {
            Self::Movies => {
                t.categories == "Movie"
                    && filters::movie_years(year).contains(&t.year)
                    && t.video_quality >= 200
            }
            Self::FourK => t.categories == "Movie" && t.video_quality >= 300,
            Self::Series => t.categories == "Series",
            Self::Cartoons => {
                t.categories == "CartoonMovie" && filters::cartoon_years(year).contains(&t.year)
            }
            Self::CartoonSeries => t.categories == "CartoonSeries",
            Self::Anime => t.categories == "Anime",
        }
    }

    /// An extra condition on the TMDB record.
    fn filter(self) -> Option<Filter> {
        match self {
            Self::Movies => Some(filters::movie),
            Self::Series => Some(filters::series),
            _ => None,
        }
    }
}

fn preferred(a: &Torrent, b: &Torrent) -> Ordering {
    b.create_date
        .cmp(&a.create_date)
        .then_with(|| b.video_quality.cmp(&a.video_quality))
        .then_with(|| b.audio_quality.cmp(&a.audio_quality))
}

fn unique(rows: &mut Vec<Arc<Torrent>>) {
    let mut seen = HashSet::new();
    rows.retain(|row| seen.insert(row.key()));
}

fn rank_year(rows: &mut [Matched]) {
    // The legacy comparator used an epsilon and was non-transitive. Sort by
    // score first, then order each close group by popularity.
    rows.sort_by(|a, b| b.entity.score().total_cmp(&a.entity.score()));
    let mut start = 0;
    while start < rows.len() {
        let score = rows[start].entity.score();
        let n = rows[start..].partition_point(|m| score - m.entity.score() < 0.1);
        rows[start..start + n].sort_by(|a, b| b.entity.popularity.total_cmp(&a.entity.popularity));
        start += n;
    }
}

impl Publisher {
    /// Without a filter the limit counts matched releases, as in the Go version.
    /// With a filter it counts different suitable titles.
    async fn fill(
        &self,
        kind: Kind,
        rows: Vec<Arc<Torrent>>,
        filter: Option<(Filter, i32)>,
    ) -> Result<Vec<Matched>> {
        let mut seen = HashSet::new();
        let mut found = Vec::new();
        let mut pending = stream::iter(rows)
            .map(|row| async move {
                let entity = self.tmdb.resolve(kind, &row).await?;
                Ok::<_, anyhow::Error>(entity.map(|entity| Matched {
                    entity,
                    row: Some(row),
                }))
            })
            .buffered(20);
        let mut count = 0;
        while let Some(result) = pending.next().await {
            if let Some(m) = result? {
                if filter.is_some_and(|(fits, year)| !fits(&m.entity, year)) {
                    continue;
                }
                let new = seen.insert(m.entity.id);
                count += usize::from(new || filter.is_none());
                if new {
                    found.push(m);
                }
                if count == LIMIT {
                    break;
                }
            }
        }
        Ok(found)
    }

    /// A missing logo must not hold back a release. It is requested again later.
    pub async fn add_logos(&self, found: Vec<Matched>) -> Vec<Matched> {
        stream::iter(found)
            .map(|mut m| async move {
                if let Err(err) = self.tmdb.add_logo(&mut m.entity).await {
                    tracing::warn!(id = m.entity.id, %err, "logo unavailable");
                }
                m
            })
            .buffered(10)
            .collect()
            .await
    }

    async fn publish(&self, file: &str, found: Vec<Matched>) -> Result<()> {
        let found = self.add_logos(found).await;
        let path = self.paths.releases.join(file);
        let host = self.tmdb.http.host.clone();
        tracing::info!(file, count = found.len(), "release matches");
        tokio::task::spawn_blocking(move || export::save(&path, &found, &host)).await?
    }

    async fn group(&self, group: Group, year: i32) -> Result<()> {
        let mut rows: Vec<_> = self
            .catalog
            .rows
            .iter()
            .filter(|row| group.accepts(row, year))
            .cloned()
            .collect();
        let kind = group.kind();
        rows.sort_by(|a, b| match kind {
            Kind::Movie => preferred(a, b),
            Kind::Tv => b
                .create_date
                .cmp(&a.create_date)
                .then_with(|| b.title.cmp(&a.title)),
        });
        unique(&mut rows);
        if matches!(group, Group::Series) {
            rows.truncate(MAX_SERIES_ROWS);
        }
        let found = self
            .fill(kind, rows, group.filter().map(|fits| (fits, year)))
            .await?;
        self.publish(group.file(), found).await
    }

    pub async fn recent(&self, year: i32) -> Result<()> {
        let mut failed = 0;
        for group in [
            Group::Movies,
            Group::FourK,
            Group::Series,
            Group::Cartoons,
            Group::CartoonSeries,
            Group::Anime,
        ] {
            if let Err(err) = self.group(group, year).await {
                tracing::error!(file = group.file(), %err, "kept previous release");
                failed += 1;
            }
        }
        ensure!(failed == 0, "{failed} release groups failed");
        Ok(())
    }

    pub async fn years(&self, current: i32) -> Result<()> {
        let mut years = BTreeMap::<i32, Vec<_>>::new();
        for t in &self.catalog.rows {
            if matches!(t.categories.as_str(), "Movie" | "CartoonMovie")
                && (1980..=current).contains(&t.year)
                && t.video_quality >= 100
            {
                years.entry(t.year).or_default().push(t.clone());
            }
        }
        let mut failed = 0;
        for (year, mut rows) in years {
            rows.sort_by(|a, b| preferred(a, b));
            unique(&mut rows);
            match self.fill(Kind::Movie, rows, None).await {
                Ok(mut found) => {
                    rank_year(&mut found);
                    self.publish(&format!("movies_id_{year}.json"), found)
                        .await?;
                }
                Err(err) => {
                    failed += 1;
                    tracing::error!(year, %err, "kept previous yearly release");
                }
            }
        }
        ensure!(failed == 0, "{failed} yearly releases failed");
        Ok(())
    }

    pub async fn match_local(&self, entity: Entity) -> Matched {
        let lookup = |alias: &str| {
            let q = format!("{} {} {}", entity.title, alias, entity.year);
            self.catalog
                .find(&q)
                .into_iter()
                .min_by(|a, b| preferred(a, b))
        };
        let mut selected = lookup(&entity.original_title);
        if selected.is_none() {
            let alternatives = if entity.titles.is_empty() {
                self.tmdb
                    .alternatives(entity.kind, entity.id)
                    .await
                    .unwrap_or_default()
            } else {
                entity.titles.clone()
            };
            selected = alternatives
                .iter()
                .filter(|s| !clean(s).is_empty())
                .find_map(|s| lookup(s));
        }
        let row = selected.map(|row| Arc::new(row.clone()));
        Matched { entity, row }
    }

    pub async fn legends(&self) -> Result<()> {
        let entries = self.tmdb.legends().await?;
        let mut seen = HashSet::new();
        let entries = entries
            .into_iter()
            .filter(|e| !clean(&e.title).is_empty() && seen.insert(e.id))
            .take(520);
        let found = stream::iter(entries)
            .map(|e| self.match_local(e))
            .buffered(8)
            .collect()
            .await;
        self.publish("legends_id.json", found).await
    }
}
