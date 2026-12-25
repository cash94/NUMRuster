use crate::{
    http::Http,
    model::{Torrent, clean},
    parser,
    store::Store,
};
use anyhow::{Context, Result, ensure};
use jiff::{Timestamp, civil::Date};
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

/// Series change while they run, so their records expire. Films do not.
const TV_REFRESH_SECONDS: i64 = 7 * 24 * 3600;

/// Title artwork in the form that TorrStream uses for its own TMDB details.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Logo {
    pub file_path: String,
    #[serde(skip_serializing_if = "is_zero")]
    pub aspect_ratio: f64,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub lang: String,
}

fn is_zero(v: &f64) -> bool {
    *v == 0.0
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
    /// Series only: when the latest episode was aired, as DD.MM.YYYY.
    #[serde(default)]
    pub last_air_date: String,
    #[serde(default)]
    pub logo: Option<Logo>,
    /// Many titles have no logo. Do not ask for them again.
    #[serde(default)]
    pub logo_checked: bool,
    /// Search results lack countries and the last air date.
    #[serde(default)]
    pub detailed: bool,
    /// Unix time of the last details request.
    #[serde(default)]
    pub updated: i64,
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

fn date(text: &str) -> Option<Date> {
    text.parse().ok()
}

fn display(date: Option<Date>) -> String {
    date.map(|d| d.strftime("%d.%m.%Y").to_string())
        .unwrap_or_default()
}

fn now() -> i64 {
    Timestamp::now().as_second()
}

/// Prefer Russian, then English, then textless logos. PNG wins over SVG, then
/// the vote and the width decide. The TorrStream server uses the same rules.
fn pick_logo(images: &Value) -> Option<Logo> {
    let rank = |v: &Value| {
        let png = !string(&v["file_path"]).to_lowercase().ends_with(".svg");
        let vote = v["vote_average"].as_f64().unwrap_or_default();
        (png, vote, v["width"].as_i64().unwrap_or_default())
    };
    ["ru", "en", ""].into_iter().find_map(|lang| {
        array(&images["logos"])
            .filter(|v| !string(&v["file_path"]).is_empty() && string(&v["iso_639_1"]) == lang)
            // The first of equal logos wins, as TMDB lists them by relevance.
            .reduce(|best, v| {
                let ((a, b, c), (x, y, z)) = (rank(best), rank(v));
                let order = x.cmp(&a).then(y.total_cmp(&b)).then(z.cmp(&c));
                if order.is_gt() { v } else { best }
            })
            .map(|v| Logo {
                file_path: string(&v["file_path"]).into(),
                aspect_ratio: v["aspect_ratio"].as_f64().unwrap_or_default(),
                lang: lang.into(),
            })
    })
}

/// The same TMDB image in another size.
pub fn image_size(url: &str, size: &str) -> String {
    let resized = url.split_once("/t/p/").and_then(|(base, rest)| {
        let (_, file) = rest.split_once('/')?;
        Some(format!("{base}/t/p/{size}/{file}"))
    });
    resized.unwrap_or_else(|| url.to_owned())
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
        let released = date(first(v, "release_date", "first_air_date"));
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
            year: released.map(|d| i32::from(d.year())).unwrap_or_default(),
            release_date: display(released),
            genres,
            countries,
            vote_average: v["vote_average"].as_f64().unwrap_or_default(),
            vote_count: v["vote_count"].as_i64().unwrap_or_default(),
            popularity: v["popularity"].as_f64().unwrap_or_default(),
            poster: image_url(&v["poster_path"], "w500"),
            backdrop: image_url(&v["backdrop_path"], "w1280"),
            last_air_date: display(date(string(&v["last_air_date"]))),
            logo: None,
            logo_checked: false,
            detailed: false,
            updated: 0,
        })
    }

    pub fn score(&self) -> f64 {
        self.vote_average * (self.vote_count.max(1) as f64).ln()
    }

    fn stale(&self) -> bool {
        !self.detailed || (self.kind == Kind::Tv && now() - self.updated >= TV_REFRESH_SECONDS)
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
            return self.fresh(data).await;
        }
        let entity = self.request_details(kind, id).await?;
        self.cache(&entity)?;
        Ok(entity)
    }

    /// Update an expired record. The old one is better than nothing.
    async fn fresh(&self, data: Value) -> Result<Entity> {
        let old: Entity = serde_json::from_value(data)?;
        if !old.stale() {
            return Ok(old);
        }
        let mut entity = match self.request_details(old.kind, old.id).await {
            Ok(entity) => entity,
            Err(err) => {
                tracing::warn!(id = old.id, %err, "kept previous TMDB record");
                return Ok(old);
            }
        };
        // TMDB details of a series have no IMDb ID.
        if entity.imdb_id.is_empty() {
            entity.imdb_id = old.imdb_id;
        }
        if entity.titles.is_empty() {
            entity.titles = old.titles;
        }
        entity.logo = old.logo;
        entity.logo_checked = old.logo_checked;
        self.cache(&entity)?;
        Ok(entity)
    }

    async fn request_details(&self, kind: Kind, id: i64) -> Result<Entity> {
        let v = self
            .http
            .tmdb(&format!("{}/{id}", kind.name()), &[("language", "ru")])
            .await?;
        let mut e = Entity::parse(kind, &v).context("TMDB details missing id")?;
        ensure!(e.id == id, "unexpected TMDB detail id");
        e.titles = self.alternatives(kind, id).await.unwrap_or_default();
        e.detailed = true;
        e.updated = now();
        Ok(e)
    }

    /// Search results are incomplete, so replace them with the full record.
    pub async fn complete(&self, entity: Entity) -> Entity {
        match self.details(entity.kind, entity.id).await {
            Ok(full) => full,
            Err(err) => {
                tracing::warn!(id = entity.id, %err, "TMDB details unavailable");
                entity
            }
        }
    }

    /// Ask for the logo once per title and remember the answer.
    pub async fn add_logo(&self, entity: &mut Entity) -> Result<()> {
        // The entity may be a bare search result. Do not replace a full record.
        let stored = self.store.by_id(entity.kind.name(), entity.id)?;
        let mut record = match stored {
            Some(data) => serde_json::from_value(data)?,
            None => entity.clone(),
        };
        if !record.logo_checked {
            let images = self
                .http
                .tmdb(
                    &format!("{}/{}/images", entity.kind.name(), entity.id),
                    &[("include_image_language", "ru,en,null")],
                )
                .await?;
            record.logo = pick_logo(&images);
            record.logo_checked = true;
            self.cache(&record)?;
        }
        entity.logo = record.logo;
        entity.logo_checked = true;
        Ok(())
    }

    /// Find a title by its IMDb ID. An ID unknown to TMDB is not an error.
    pub async fn external(&self, kind: Kind, imdb: &str) -> Result<Option<Entity>> {
        match self.find_external(kind, imdb).await {
            Err(err) if crate::http::not_found(&err) => Ok(None),
            found => found,
        }
    }

    async fn find_external(&self, kind: Kind, imdb: &str) -> Result<Option<Entity>> {
        if let Some(data) = self.store.by_imdb(kind.name(), imdb)? {
            return Ok(Some(self.fresh(data).await?));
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
            self.cache(&entity)?;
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
            return Ok(Some(self.fresh(v).await?));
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
            entity = self.external(kind, &imdb).await?;
        }
        if entity.is_none()
            && let Some(found) = self.by_name(kind, row).await?
        {
            entity = Some(self.complete(found).await);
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

    #[test]
    fn prefers_russian_png_logos_and_accepts_textless_ones() {
        let logo = pick_logo(&json!({"logos":[
            {"file_path":"/en.png","iso_639_1":"en","vote_average":9,"width":500},
            {"file_path":"/ru.svg","iso_639_1":"ru","vote_average":9,"width":900},
            {"file_path":"/ru_low.png","iso_639_1":"ru","vote_average":1,"width":300},
            {"file_path":"/ru_hi.png","iso_639_1":"ru","vote_average":5,"width":300,"aspect_ratio":2.5},
            {"file_path":"/ru_same.png","iso_639_1":"ru","vote_average":5,"width":300},
            {"file_path":"/null.png","iso_639_1":null,"vote_average":10}
        ]}))
        .unwrap();
        assert_eq!((&*logo.file_path, &*logo.lang), ("/ru_hi.png", "ru"));
        assert_eq!(logo.aspect_ratio, 2.5);
        let textless = json!({"logos":[{"file_path":"/n.png","iso_639_1":null}]});
        let logo = serde_json::to_value(pick_logo(&textless)).unwrap();
        assert_eq!(logo, json!({"file_path":"/n.png"}));
        assert_eq!(pick_logo(&json!({"logos":[]})), None);
        assert_eq!(pick_logo(&json!({})), None);
    }

    #[test]
    fn changes_only_the_size_of_tmdb_images() {
        assert_eq!(
            image_size("https://image.tmdb.org/t/p/w500/abc.jpg", "w342"),
            "https://image.tmdb.org/t/p/w342/abc.jpg"
        );
        for url in ["", "/abc.jpg"] {
            assert_eq!(image_size(url, "w342"), url);
        }
    }

    #[test]
    fn only_series_and_search_results_expire() {
        let mut entity = Entity::parse(Kind::Movie, &json!({"id":1})).unwrap();
        assert!(entity.stale());
        entity.detailed = true;
        assert!(!entity.stale());
        entity.kind = Kind::Tv;
        entity.updated = now() - TV_REFRESH_SECONDS + 60;
        assert!(!entity.stale());
        entity.updated -= 120;
        assert!(entity.stale());
    }
}
