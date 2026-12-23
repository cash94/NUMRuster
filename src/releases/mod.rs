pub mod export;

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
    pub row: Arc<Torrent>,
}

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
        let recent = t.year.abs_diff(year) < 2;
        match self {
            Self::Movies => t.categories == "Movie" && recent && t.video_quality >= 200,
            Self::FourK => t.categories == "Movie" && t.video_quality >= 300,
            Self::Series => t.categories == "Series",
            Self::Cartoons => t.categories == "CartoonMovie" && recent,
            Self::CartoonSeries => t.categories == "CartoonSeries",
            Self::Anime => t.categories == "Anime",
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
    async fn fill(&self, kind: Kind, rows: Vec<Arc<Torrent>>) -> Result<Vec<Matched>> {
        let mut seen = HashSet::new();
        let mut found = Vec::new();
        let mut pending = stream::iter(rows)
            .map(|row| async move {
                let entity = self.tmdb.resolve(kind, &row).await?;
                Ok::<_, anyhow::Error>(entity.map(|entity| Matched { entity, row }))
            })
            .buffered(20);
        let mut count = 0;
        while let Some(result) = pending.next().await {
            if let Some(m) = result? {
                count += 1;
                if seen.insert(m.entity.id) {
                    found.push(m);
                }
                if count == 1000 {
                    break;
                }
            }
        }
        Ok(found)
    }

    async fn publish(&self, file: &str, found: Vec<Matched>) -> Result<()> {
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
            rows.truncate(2000);
        }
        let found = self.fill(kind, rows).await?;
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
            match self.fill(Kind::Movie, rows).await {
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

    pub async fn match_local(&self, entity: Entity) -> Option<Matched> {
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
        selected.map(|row| Matched {
            entity,
            row: Arc::new(row.clone()),
        })
    }

    pub async fn legends(&self) -> Result<()> {
        let entries = self.tmdb.legends().await?;
        let mut seen = HashSet::new();
        let entries = entries
            .into_iter()
            .filter(|e| !clean(&e.title).is_empty() && seen.insert(e.id))
            .take(520);
        let mut pending = stream::iter(entries)
            .map(|e| self.match_local(e))
            .buffered(8);
        let mut found = Vec::new();
        while let Some(m) = pending.next().await {
            if let Some(m) = m {
                found.push(m);
            }
        }
        self.publish("legends_id.json", found).await
    }
}
