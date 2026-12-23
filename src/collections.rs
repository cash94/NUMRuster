use crate::{
    cover,
    files::{atomic_write, optional_file},
    http::Http,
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

/// Find a theme in the published file, together with the bytes of its cover.
/// Covers are numbered by position, so a kept theme may need a new number.
fn published(releases: &Path, title: &str) -> Result<Option<(Value, Option<Vec<u8>>)>> {
    let path = releases.join("colls_movie_ai.json");
    if !path.try_exists()? {
        return Ok(None);
    }
    let entries: Vec<Value> =
        serde_json::from_reader(BufReader::new(GzDecoder::new(File::open(path)?)))?;
    let Some(mut entry) = entries.into_iter().find(|e| e["name"] == title) else {
        return Ok(None);
    };
    let cover = entry["poster_path"]
        .as_str()
        .and_then(|s| s.strip_prefix("/releases/imgs/")?.strip_suffix(".png"))
        .and_then(|s| s.parse::<usize>().ok())
        .and_then(|n| fs::read(releases.join(format!("imgs/{n}.png"))).ok());
    entry["poster_path"] = "".into();
    Ok(Some((entry, cover)))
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
                Ok::<_, anyhow::Error>(self.match_local(entity).await)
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

    pub async fn collections(&self) -> Result<()> {
        let path = self.paths.state.join("collections.json");
        let mut config = Config::read(&path)?;
        if !config.due(Timestamp::now()) {
            return Ok(());
        }
        if self.catalog.rows.is_empty() {
            tracing::warn!("empty catalog, skipping collections");
            return Ok(());
        }
        config.update(&self.tmdb.http).await?;
        let mut releases = Vec::new();
        let mut posters = Vec::new();
        let mut fresh = 0;
        let mut failed = 0;
        for (idx, collection) in config.collections.iter().enumerate() {
            tracing::info!(
                collection = idx + 1,
                total = config.collections.len(),
                "building collection"
            );
            let poster_path = format!("/releases/imgs/{idx}.png");
            let poster_file = self.paths.releases.join(format!("imgs/{idx}.png"));
            let found = match self.parts(collection).await {
                Ok(found) => found,
                Err(err) => {
                    failed += 1;
                    let dir = self.paths.releases.clone();
                    let title = collection.title.clone();
                    let previous = tokio::task::spawn_blocking(move || published(&dir, &title))
                        .await?
                        .unwrap_or_else(|err| {
                            tracing::warn!(%err, "cannot read previous collections");
                            None
                        });
                    tracing::warn!(
                        collection = idx + 1,
                        error = %format!("{err:#}"),
                        kept_previous = previous.is_some(),
                        "collection failed"
                    );
                    if let Some((mut entry, cover)) = previous {
                        if let Some(bytes) = cover {
                            entry["poster_path"] = poster_path.into();
                            posters.push((poster_file, bytes));
                        }
                        releases.push(Entry::Kept(entry));
                    }
                    continue;
                }
            };
            if found.is_empty() {
                continue;
            }
            let mut release = Release {
                name: collection.title.clone(),
                overview: collection.overview.clone(),
                parts: found.iter().map(|m| m.item(&self.tmdb.http.host)).collect(),
                poster_path: String::new(),
                backdrop_path: String::new(),
            };
            match self.cover_bytes(&found).await {
                Ok(Some(bytes)) => {
                    release.poster_path = poster_path;
                    posters.push((poster_file, bytes));
                }
                Ok(None) => {}
                Err(err) => tracing::warn!(%err, "cover unavailable"),
            }
            releases.push(Entry::Fresh(release));
            fresh += 1;
        }
        ensure!(
            fresh > 0,
            "no collections built ({failed} failed), preserving previous collections"
        );
        tracing::info!(fresh, failed, "publishing collections");
        let dest = self.paths.releases.join("colls_movie_ai.json");
        tokio::task::spawn_blocking(move || {
            for (filename, png) in posters {
                atomic_write(&filename, true, |file| {
                    file.write_all(&png)?;
                    Ok(())
                })?;
            }
            export::gzip(&dest, &releases)?;
            config.last_updated = Timestamp::now().to_string();
            atomic_write(&path, false, |file| {
                serde_json::to_writer(file, &config)?;
                Ok(())
            })
        })
        .await?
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
        };
        assert!(!config.due("2026-01-07T16:00:00Z".parse().unwrap()));
        assert!(config.due("2026-01-07T16:00:01Z".parse().unwrap()));
    }
}
