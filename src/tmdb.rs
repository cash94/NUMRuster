use crate::{
    http::Http,
    model::{Torrent, clean},
    parser,
    store::Store,
};
use anyhow::{Context, Result, ensure};
use jiff::civil::Date;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{collections::HashSet, sync::Arc};

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum Kind {
    Movie,
    Tv,
}

impl Kind {
    pub fn name(self) -> &'static str {
        match self {
            Self::Movie => "movie",
            Self::Tv => "tv",
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Entity {
    pub id: i64,
    pub kind: Kind,
    pub imdb_id: String,
    pub title: String,
    pub original_title: String,
    pub titles: Vec<String>,
    pub year: i32,
    pub release_date: String,
    pub genres: Vec<i64>,
    pub countries: Vec<String>,
    pub vote_average: f64,
    pub vote_count: i64,
    pub popularity: f64,
    pub poster: String,
    pub backdrop: String,
}

fn array(v: &Value) -> impl Iterator<Item = &Value> {
    v.as_array().into_iter().flatten()
}

fn string(v: &Value) -> &str {
    v.as_str().unwrap_or_default()
}

fn first<'a>(v: &'a Value, main: &str, fallback: &str) -> &'a str {
    match string(&v[main]) {
        "" => string(&v[fallback]),
        s => s,
    }
}

fn image_url(value: &Value, size: &str) -> String {
    let path = string(value);
    if path.starts_with('/') && !path.starts_with("//") {
        format!("https://image.tmdb.org/t/p/{size}{path}")
    } else {
        String::new()
    }
}

impl Entity {
    pub fn parse(kind: Kind, v: &Value) -> Option<Self> {
        let id = v["id"].as_i64().filter(|id| *id > 0)?;
        let date = first(v, "release_date", "first_air_date")
            .parse::<Date>()
            .ok();
        let mut countries: Vec<_> = array(&v["production_countries"])
            .filter_map(|c| c["iso_3166_1"].as_str().map(str::to_owned))
            .collect();
        if countries.is_empty() {
            countries
                .extend(array(&v["origin_country"]).filter_map(|c| c.as_str().map(str::to_owned)));
        }
        let mut genres: Vec<_> = array(&v["genre_ids"]).filter_map(Value::as_i64).collect();
        if genres.is_empty() {
            genres.extend(array(&v["genres"]).filter_map(|g| g["id"].as_i64()));
        }
        Some(Self {
            id,
            kind,
            imdb_id: string(&v["imdb_id"]).into(),
            title: first(v, "title", "name").into(),
            original_title: first(v, "original_title", "original_name").into(),
            titles: vec![],
            year: date.map(|d| i32::from(d.year())).unwrap_or_default(),
            release_date: date
                .map(|d| d.strftime("%d.%m.%Y").to_string())
                .unwrap_or_default(),
            genres,
            countries,
            vote_average: v["vote_average"].as_f64().unwrap_or_default(),
            vote_count: v["vote_count"].as_i64().unwrap_or_default(),
            popularity: v["popularity"].as_f64().unwrap_or_default(),
            poster: image_url(&v["poster_path"], "w500"),
            backdrop: image_url(&v["backdrop_path"], "w1280"),
        })
    }

    pub fn score(&self) -> f64 {
        self.vote_average * (self.vote_count.max(1) as f64).ln()
    }

    fn near(&self, year: i32) -> bool {
        self.year > 0 && self.year.abs_diff(year) <= 1
    }
}

#[derive(Clone)]
pub struct Tmdb {
    pub http: Http,
    pub store: Arc<Store>,
}

impl Tmdb {
    async fn list(&self, kind: Kind, path: &str, query: Option<&str>) -> Result<Vec<Entity>> {
        let mut out = Vec::new();
        let mut page = 1;
        loop {
            let number = page.to_string();
            let mut params = vec![("language", "ru"), ("page", &number)];
            if let Some(query) = query {
                params.push(("query", query));
            }
            let data = self.http.tmdb(path, &params).await?;
            ensure!(data["results"].is_array(), "TMDB results missing");
            out.extend(array(&data["results"]).filter_map(|v| Entity::parse(kind, v)));
            if page >= data["total_pages"].as_u64().unwrap_or(1).min(10) {
                break;
            }
            page += 1;
        }
        Ok(out)
    }

    pub async fn search(&self, kind: Kind, title: &str) -> Result<Vec<Entity>> {
        if title.trim().is_empty() {
            return Ok(Vec::new());
        }
        self.list(kind, &format!("search/{}", kind.name()), Some(title))
            .await
    }

    pub async fn legends(&self) -> Result<Vec<Entity>> {
        self.list(Kind::Movie, "movie/top_rated", None).await
    }

    pub async fn alternatives(&self, kind: Kind, id: i64) -> Result<Vec<String>> {
        let path = format!("{}/{id}/alternative_titles", kind.name());
        let data = self.http.tmdb(&path, &[]).await?;
        Ok(array(&data["titles"])
            .chain(array(&data["results"]))
            .filter_map(|v| {
                v["title"]
                    .as_str()
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned)
            })
            .collect())
    }

    fn cache(&self, e: &Entity) -> Result<()> {
        self.store
            .cache(e.kind.name(), e.id, &e.imdb_id, &serde_json::to_value(e)?)
    }

    async fn details(&self, kind: Kind, id: i64) -> Result<Entity> {
        if let Some(data) = self.store.by_id(kind.name(), id)? {
            return Ok(serde_json::from_value(data)?);
        }
        let v = self
            .http
            .tmdb(&format!("{}/{id}", kind.name()), &[("language", "ru")])
            .await?;
        let mut e = Entity::parse(kind, &v).context("TMDB details missing id")?;
        ensure!(e.id == id, "unexpected TMDB detail id");
        e.titles = self.alternatives(kind, id).await.unwrap_or_default();
        Ok(e)
    }

    async fn find_external(&self, kind: Kind, imdb: &str) -> Result<Option<Entity>> {
        if let Some(data) = self.store.by_imdb(kind.name(), imdb)? {
            return Ok(Some(serde_json::from_value(data)?));
        }
        let data = self
            .http
            .tmdb(
                &format!("find/{imdb}"),
                &[("external_source", "imdb_id"), ("language", "ru")],
            )
            .await?;
        let field = match kind {
            Kind::Movie => "movie_results",
            Kind::Tv => "tv_results",
        };
        let Some(id) = data[field][0]["id"].as_i64() else {
            return Ok(None);
        };
        let mut entity = self.details(kind, id).await?;
        if entity.imdb_id.is_empty() {
            entity.imdb_id = imdb.into();
        }
        Ok(Some(entity))
    }

    async fn by_name(&self, kind: Kind, row: &Torrent) -> Result<Option<Entity>> {
        let mut candidates = self.search(kind, &row.name).await?;
        candidates.retain(|e| e.near(row.year));
        if candidates.len() == 1 {
            return Ok(candidates.pop());
        }
        for name in row.aliases() {
            candidates.extend(
                self.search(kind, name)
                    .await?
                    .into_iter()
                    .filter(|e| e.near(row.year)),
            );
        }
        let mut seen = HashSet::new();
        candidates.retain(|e| seen.insert(e.id));
        if candidates.len() > 1 {
            let names: Vec<_> = std::iter::once(&row.name)
                .chain(row.aliases())
                .map(|s| clean(s))
                .collect();
            candidates.retain(|e| {
                let title = clean(&e.title);
                let original = clean(&e.original_title);
                if names.len() == 1 {
                    return title == original && title == names[0];
                }
                names
                    .iter()
                    .filter(|&n| n == &title || n == &original)
                    .count()
                    > 1
                    || e.titles.iter().any(|s| names.contains(&clean(s)))
            });
        }
        Ok((candidates.len() == 1).then(|| candidates.pop().unwrap()))
    }

    pub async fn resolve(&self, kind: Kind, row: &Torrent) -> Result<Option<Entity>> {
        if let Some(v) = self.store.by_hash(kind.name(), &row.hash)? {
            return Ok(Some(serde_json::from_value(v)?));
        }
        let mut imdb = row.imdb_id.clone();
        if imdb.is_empty()
            && let Ok(body) = self.http.tracker(&row.link).await
        {
            let (id, kp) = parser::external_ids(&body);
            if !id.is_empty() || !kp.is_empty() {
                self.store.set_ids(&row.hash, &id, &kp)?;
                imdb = id;
            }
        }
        let mut entity = None;
        if !imdb.is_empty() {
            entity = match self.find_external(kind, &imdb).await {
                Ok(found) => found,
                Err(err) if crate::http::not_found(&err) => None,
                Err(err) => return Err(err),
            };
        }
        if entity.is_none() {
            entity = self.by_name(kind, row).await?;
        }
        if let Some(e) = &entity {
            self.cache(e)?;
            self.store.associate(&row.hash, kind.name(), e.id)?;
        }
        Ok(entity)
    }

    pub async fn collection_movie(&self, name: &str, year: i32) -> Result<Option<Entity>> {
        let mut found = self.search(Kind::Movie, name).await?;
        let mut ids = HashSet::new();
        found.retain(|e| e.near(year) && ids.insert(e.id));
        if found.len() > 1 {
            let title = clean(name);
            found.retain(|e| clean(&e.title) == title || clean(&e.original_title) == title);
        }
        Ok((found.len() == 1).then(|| found.pop().unwrap()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    #[test]
    fn normalizes_nullable_fields_genres_and_tv_dates() {
        let entity = Entity::parse(
            Kind::Tv,
            &json!({
                "id":1, "name":"Имя", "original_name":"Name", "first_air_date":"2024-03-07",
                "origin_country":["JP"], "genres":[{"id":9}], "poster_path":null,
                "vote_average": 6.5, "vote_count":0
            }),
        )
        .unwrap();
        assert_eq!(entity.title, "Имя");
        assert_eq!(entity.original_title, "Name");
        assert_eq!(entity.release_date, "07.03.2024");
        assert_eq!(entity.genres, [9]);
        assert_eq!(entity.countries, ["JP"]);
        assert_eq!(entity.score(), 0.0);
        assert!(entity.poster.is_empty());
    }
}
