use crate::{
    cover,
    files::{Paths, atomic_write, optional_file},
    http::{DailyQuota, Http},
    model::clean,
    releases::{
        Matched, Publisher,
        export::{self, Item},
    },
};
use anyhow::{Context, Result, bail, ensure};
use flate2::read::GzDecoder;
use futures_util::{StreamExt, stream};
use jiff::Timestamp;
use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{
    collections::HashSet,
    fs::{self, File},
    io::{BufReader, Write},
    path::Path,
    sync::LazyLock,
};

const SIZE: usize = 50;
const RENEW_SECONDS: i64 = 160 * 3600;

#[derive(Clone, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase")]
struct Collection {
    #[serde(alias = "title")]
    title: String,
    #[serde(alias = "overview")]
    overview: String,
    #[serde(alias = "prompt")]
    prompt: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    image: String,
}

#[derive(Default, Serialize, Deserialize)]
#[serde(default, rename_all = "PascalCase")]
struct Config {
    collections: Vec<Collection>,
    last_updated: String,
    /// Titles that failed in the last release. NUMParser ignores this field.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pending: Vec<String>,
}

/// Whether themes are missing or overdue, so the job should not wait for Friday.
pub fn unfinished(paths: &Paths) -> bool {
    Config::read(&paths.state.join("collections.json"))
        .is_ok_and(|config| !config.pending.is_empty() || config.due(Timestamp::now()))
}

impl Config {
    fn read(path: &Path) -> Result<Self> {
        let content = optional_file(path)?;
        if content.trim().is_empty() {
            return Ok(Self::default());
        }
        serde_json::from_str(&content).context("invalid collections.json")
    }

    fn due(&self, now: Timestamp) -> bool {
        self.collections.len() < SIZE
            || self.last_updated.parse::<Timestamp>().map_or(true, |then| {
                now.as_second() - then.as_second() > RENEW_SECONDS
            })
    }

    async fn update(&mut self, http: &Http) -> Result<()> {
        let rotate = self.collections.len() >= SIZE;
        let mut need = if rotate {
            1
        } else {
            SIZE - self.collections.len()
        };
        let mut seen: HashSet<_> = self.collections.iter().map(|c| clean(&c.title)).collect();
        for _ in 0..5 {
            let existing = serde_json::to_string(&self.collections)?;
            let prompt = format!(
                "Ответь только JSON-кодом. Сгенерируй {need} уникальных коллекций фильмов. \
                 Исключи темы из списка {existing}. Верни JSON-массив объектов с тремя строковыми \
                 полями Title, Overview и Prompt на русском языке. Prompt должен задавать критерии \
                 подбора фильмов. По возможности включай современные фильмы."
            );
            let answer = http.generate(&prompt).await?;
            let Ok(batch) = decode_collections(&answer) else {
                continue;
            };
            for c in batch {
                if c.title.trim().is_empty()
                    || c.overview.trim().is_empty()
                    || c.prompt.trim().is_empty()
                    || !seen.insert(clean(&c.title))
                {
                    continue;
                }
                if rotate {
                    self.collections.insert(0, c);
                    self.collections.truncate(SIZE);
                } else {
                    self.collections.push(c);
                }
                need -= 1;
                if need == 0 {
                    return Ok(());
                }
            }
        }
        bail!("Gemini did not supply enough distinct collections ({need} missing)")
    }
}

fn decode_collections(answer: &str) -> Result<Vec<Collection>> {
    let answer = answer.trim();
    let answer = answer
        .strip_prefix("\x60\x60\x60json")
        .or_else(|| answer.strip_prefix("\x60\x60\x60"))
        .unwrap_or(answer)
        .trim();
    let answer = answer.strip_suffix("\x60\x60\x60").unwrap_or(answer).trim();
    Ok(serde_json::from_str(answer)?)
}

fn parse_titles(text: &str) -> Vec<(String, i32)> {
    static FILM: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"^\s*(.+?)\s*\(([0-9]{4})\)\s*$").unwrap());
    let mut seen = HashSet::new();
    text.split([';', '\n'])
        .filter_map(|s| {
            let parts = FILM.captures(s)?;
            let title = parts[1].trim().trim_matches(['"', '\'']).to_owned();
            let year = parts[2].parse().ok()?;
            (!title.is_empty() && seen.insert((title.to_lowercase(), year)))
                .then_some((title, year))
        })
        .take(30)
        .collect()
}

#[derive(Serialize)]
struct Release {
    name: String,
    overview: String,
    parts: Vec<Item>,
    poster_path: String,
    backdrop_path: String,
}

#[derive(Serialize)]
#[serde(untagged)]
enum Entry {
    Fresh(Release),
    Kept(Value),
}

fn published(releases: &Path) -> Result<Option<Vec<Value>>> {
    let path = releases.join("colls_movie_ai.json");
    if !path.try_exists()? {
        return Ok(None);
    }
    let input = BufReader::new(GzDecoder::new(File::open(path)?));
    Ok(Some(serde_json::from_reader(input)?))
}

/// Reuse a published theme. Covers are numbered by position, so return the
/// bytes to publish again if the theme has moved.
fn keep(releases: &Path, mut entry: Value, idx: usize) -> (Value, Option<Vec<u8>>) {
    let old = entry["poster_path"]
        .as_str()
        .and_then(|s| s.strip_prefix("/releases/imgs/")?.strip_suffix(".png"))
        .and_then(|s| s.parse::<usize>().ok());
    if old == Some(idx) {
        return (entry, None);
    }
    let cover = old.and_then(|n| fs::read(releases.join(format!("imgs/{n}.png"))).ok());
    entry["poster_path"] = match cover {
        Some(_) => format!("/releases/imgs/{idx}.png").into(),
        None => "".into(),
    };
    (entry, cover)
}

impl Publisher {
    async fn parts(&self, collection: &Collection) -> Result<Vec<Matched>> {
        let prompt = format!(
            "Ты кинокритик. Дай подборку до 30 реально существующих полнометражных фильмов. \
            Ответь только списком оригинальных названий в формате Title1 (Year1); Title2 (Year2). \
            Не повторяй названия. Исключи сериалы и короткометражные фильмы. Для фильмов СССР \
            или России используй русские названия. {}",
            collection.prompt
        );
        let mut titles = Vec::new();
        for _ in 0..3 {
            titles = parse_titles(&self.tmdb.http.generate(&prompt).await?);
            if !titles.is_empty() {
                break;
            }
        }
        ensure!(!titles.is_empty(), "Gemini returned no movie titles");
        let mut seen = HashSet::new();
        let mut pending = stream::iter(titles)
            .map(|(name, year)| async move {
                let Some(entity) = self.tmdb.collection_movie(&name, year).await? else {
                    return Ok(None);
                };
                let found = self.match_local(entity).await;
                Ok::<_, anyhow::Error>(found.row.is_some().then_some(found))
            })
            .buffered(4);
        let mut rows = Vec::new();
        while let Some(result) = pending.next().await {
            if let Some(row) = result?
                && seen.insert(row.entity.id)
            {
                rows.push(row);
            }
        }
        rows.sort_by(|a, b| b.entity.score().total_cmp(&a.entity.score()));
        Ok(rows)
    }

    async fn cover_bytes(&self, rows: &[Matched]) -> Result<Option<Vec<u8>>> {
        let mut posters = Vec::new();
        for url in rows
            .iter()
            .map(|r| &r.entity.poster)
            .filter(|s| !s.is_empty())
            .take(4)
        {
            if let Ok(data) = self.tmdb.http.image(url).await {
                posters.push(data);
            }
        }
        if posters.is_empty() {
            return Ok(None);
        }
        let backdrop = match rows
            .iter()
            .map(|m| &m.entity.backdrop)
            .find(|s| !s.is_empty())
        {
            Some(path) => self.tmdb.http.image(path).await.ok(),
            None => None,
        };
        Ok(Some(
            tokio::task::spawn_blocking(move || cover::render(posters, backdrop)).await??,
        ))
    }

    /// Build one theme. `None` means that no film is available locally.
    async fn collection(
        &self,
        idx: usize,
        collection: &Collection,
    ) -> Result<Option<(Release, Option<Vec<u8>>)>> {
        let found = self.add_logos(self.parts(collection).await?).await;
        if found.is_empty() {
            return Ok(None);
        }
        let cover = self.cover_bytes(&found).await.unwrap_or_else(|err| {
            tracing::warn!(%err, "cover unavailable");
            None
        });
        let release = Release {
            name: collection.title.clone(),
            overview: collection.overview.clone(),
            parts: found.iter().map(|m| m.item(&self.tmdb.http.host)).collect(),
            poster_path: match cover {
                Some(_) => format!("/releases/imgs/{idx}.png"),
                None => String::new(),
            },
            backdrop_path: String::new(),
        };
        Ok(Some((release, cover)))
    }

    /// Complete the failed themes first, then rebuild everything once a week.
    pub async fn collections(&self) -> Result<()> {
        let path = self.paths.state.join("collections.json");
        let mut config = Config::read(&path)?;
        config
            .pending
            .retain(|title| config.collections.iter().any(|c| c.title == *title));
        let weekly = config.due(Timestamp::now());
        if !weekly && config.pending.is_empty() {
            return Ok(());
        }
        if self.catalog.rows.is_empty() {
            tracing::warn!("empty catalog, skipping collections");
            return Ok(());
        }
        if !config.pending.is_empty() {
            match self.build(&path, config, false).await {
                Ok(exhausted) if exhausted || !weekly => return Ok(()),
                Ok(_) => {}
                Err(err) if !weekly || err.is::<DailyQuota>() => return Err(err),
                // One broken theme must not block the weekly release forever.
                Err(err) => tracing::warn!(%err, "failed collections not completed"),
            }
            config = Config::read(&path)?;
        }
        self.build(&path, config, true).await.map(drop)
    }

    /// Publish all themes, or only the pending ones next to the published rest.
    /// Returns whether the daily quota ran out before the end.
    async fn build(&self, path: &Path, mut config: Config, weekly: bool) -> Result<bool> {
        let pending: HashSet<_> = std::mem::take(&mut config.pending).into_iter().collect();
        if weekly {
            config.update(&self.tmdb.http).await?;
        }
        let dir = self.paths.releases.clone();
        let previous = tokio::task::spawn_blocking(move || published(&dir))
            .await?
            .unwrap_or_else(|err| {
                tracing::warn!(%err, "cannot read previous collections");
                None
            });
        // Without the published file there is nothing to keep for the others.
        let rebuild_all = weekly || previous.is_none();
        let previous = previous.unwrap_or_default();

        let mut releases = Vec::new();
        let mut posters = Vec::new();
        let (mut fresh, mut empty) = (0, 0);
        let mut exhausted = false;
        for (idx, collection) in config.collections.iter().enumerate() {
            let wanted = rebuild_all || pending.contains(&collection.title);
            if wanted && exhausted {
                config.pending.push(collection.title.clone());
            } else if wanted {
                tracing::info!(
                    collection = idx + 1,
                    total = config.collections.len(),
                    "building collection"
                );
                match self.collection(idx, collection).await {
                    Ok(Some((release, cover))) => {
                        fresh += 1;
                        releases.push(Entry::Fresh(release));
                        posters.extend(cover.map(|bytes| (idx, bytes)));
                        continue;
                    }
                    Ok(None) => {
                        empty += 1;
                        continue;
                    }
                    Err(err) => {
                        exhausted = err.is::<DailyQuota>();
                        tracing::warn!(
                            collection = idx + 1,
                            error = %format!("{err:#}"),
                            "collection failed"
                        );
                        config.pending.push(collection.title.clone());
                    }
                }
            }
            if let Some(entry) = previous.iter().find(|e| e["name"] == collection.title) {
                let dir = self.paths.releases.clone();
                let entry = entry.clone();
                let (entry, cover) =
                    tokio::task::spawn_blocking(move || keep(&dir, entry, idx)).await?;
                releases.push(Entry::Kept(entry));
                posters.extend(cover.map(|bytes| (idx, bytes)));
            }
        }
        let failed = config.pending.len();
        if fresh + empty == 0 && exhausted {
            return Err(DailyQuota.into());
        }
        // A retry may also finish by learning that a theme has no local films.
        ensure!(
            fresh > 0 || (!rebuild_all && empty > 0 && !releases.is_empty()),
            "no collections built ({failed} failed), preserving previous collections"
        );
        tracing::info!(fresh, failed, "publishing collections");
        if weekly {
            config.last_updated = Timestamp::now().to_string();
        }
        let dir = self.paths.releases.clone();
        let path = path.to_owned();
        tokio::task::spawn_blocking(move || {
            for (idx, png) in posters {
                atomic_write(&dir.join(format!("imgs/{idx}.png")), true, |file| {
                    file.write_all(&png)?;
                    Ok(())
                })?;
            }
            export::gzip(&dir.join("colls_movie_ai.json"), &releases)?;
            atomic_write(&path, false, |file| {
                serde_json::to_writer(file, &config)?;
                Ok(())
            })
        })
        .await??;
        Ok(exhausted)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_structured_prompts_and_movie_lists() {
        let result =
            parse_titles(" 'First film' (1999); Мир (2005); Мир (2005); Bad (x)\nOther (2023)");
        assert_eq!(
            result,
            [
                ("First film".into(), 1999),
                ("Мир".into(), 2005),
                ("Other".into(), 2023)
            ]
        );
        let v = decode_collections("\x60\x60\x60json\n[{\"Title\":\"T\",\"Overview\":\"O\",\"Prompt\":\"P\"}]\n\x60\x60\x60").unwrap();
        assert_eq!(v[0].title, "T");
    }

    #[test]
    fn gates_refresh_by_160_hours() {
        let config = Config {
            collections: vec![
                Collection {
                    title: "x".into(),
                    overview: "o".into(),
                    prompt: "p".into(),
                    image: String::new()
                };
                SIZE
            ],
            last_updated: "2026-01-01T00:00:00Z".into(),
            pending: vec![],
        };
        assert!(!config.due("2026-01-07T16:00:00Z".parse().unwrap()));
        assert!(config.due("2026-01-07T16:00:01Z".parse().unwrap()));
    }
}
