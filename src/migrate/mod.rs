//! One-time import of the NUMParser database.

mod bolt;

use crate::{
    model::Torrent,
    store::{Import, Store},
    tmdb::{Entity, Kind},
};
use anyhow::{Context, Result, ensure};
use bolt::Bolt;
use jiff::Timestamp;
use serde_json::Value;
use std::path::Path;

/// Copy releases, TMDB records and their links. Rows that already exist stay as
/// they are, apart from missing IMDb and Kinopoisk IDs. The import is a single
/// transaction, so an error leaves the new database unchanged.
pub fn run(source: &Path, target: &Path) -> Result<String> {
    let mut old = Bolt::open(source)?;
    ensure!(
        old.bucket(&["Rutor", "Torrents"])?.is_some(),
        "{} has no NUMParser releases",
        source.display()
    );
    let store = Store::open(target)?;
    let before = store.counts()?;
    let mut read = [0_u64; 3];
    let mut damaged = 0_u64;
    store
        .import(|out| {
            old.each(&["Rutor", "Torrents"], |_, value| {
                read[0] += 1;
                match torrent(value) {
                    Some(row) => out.torrent(&row),
                    None => {
                        damaged += 1;
                        Ok(())
                    }
                }
            })?;
            for (name, kind) in [("Movies", Kind::Movie), ("TV", Kind::Tv)] {
                old.each(&["TMDB", "Ents", name], |_, value| {
                    read[1] += 1;
                    match entity(kind, value) {
                        Some(e) => {
                            out.entity(kind.name(), e.id, &e.imdb_id, &serde_json::to_string(&e)?)
                        }
                        None => {
                            damaged += 1;
                            Ok(())
                        }
                    }
                })?;
            }
            old.each(&["TMDB", "Index"], |hash, id| {
                read[2] += 1;
                link(out, hash, id, &mut damaged)
            })
        })
        .with_context(|| format!("import {}", source.display()))?;
    let after = store.counts()?;
    let mut report = String::from("Перенос из NUMParser завершён, добавлено:");
    for (i, name) in ["релизы", "записи TMDB", "связи с TMDB"].iter().enumerate()
    {
        report += &format!("\n  {name}: {} из {}", after[i] - before[i], read[i]);
    }
    if damaged > 0 {
        report += &format!("\nПропущено повреждённых записей: {damaged}");
    }
    Ok(report)
}

fn link(out: &mut Import<'_>, hash: &[u8], id: &[u8], damaged: &mut u64) -> Result<()> {
    // The Go code stores IDs as big-endian on every platform.
    let id = id.try_into().map(i64::from_be_bytes);
    match (std::str::from_utf8(hash), id) {
        (Ok(hash), Ok(id)) if !hash.contains('\0') => out.associate(hash, id),
        _ => {
            *damaged += 1;
            Ok(())
        }
    }
}

fn digits(id: &str) -> bool {
    !id.is_empty() && id.bytes().all(|b| b.is_ascii_digit())
}

fn imdb(id: &str) -> bool {
    id.strip_prefix("tt").is_some_and(digits)
}

fn torrent(value: &[u8]) -> Option<Torrent> {
    let mut row: Torrent = serde_json::from_slice(value).ok()?;
    // Go stored any last path segment as an ID, for example a person's page.
    if !imdb(&row.imdb_id) {
        row.imdb_id.clear();
    }
    if !digits(&row.kp_id) {
        row.kp_id.clear();
    }
    // Old versions saved the tracker address together with the path.
    if let Some((_, rest)) = row.link.split_once("://") {
        row.link = rest.find('/').map(|at| rest[at..].to_owned())?;
    }
    let valid = |s: &str| !s.is_empty() && !s.contains('\0');
    (valid(&row.hash) && valid(&row.link)).then_some(row)
}

/// Go saved dates as DD.MM.YYYY and images as full URLs. Restore the TMDB form
/// and reuse the usual parser.
fn entity(kind: Kind, value: &[u8]) -> Option<Entity> {
    let mut data: Value = serde_json::from_slice(value).ok()?;
    for field in ["release_date", "first_air_date", "last_air_date"] {
        let date = data[field].as_str().unwrap_or_default().to_owned();
        let parts: Vec<_> = date.split('.').collect();
        if let [day, month, year] = parts[..] {
            data[field] = format!("{year}-{month}-{day}").into();
        }
    }
    for field in ["poster_path", "backdrop_path"] {
        let image = data[field].as_str().unwrap_or_default().to_owned();
        if let Some(at) = image.rfind('/') {
            data[field] = image[at..].into();
        }
    }
    let mut entity = Entity::parse(kind, &data)?;
    if !imdb(&entity.imdb_id) {
        entity.imdb_id.clear();
    }
    // Go stored search results as well. Only full records have a status.
    entity.detailed = data["status"].as_str().is_some_and(|s| !s.is_empty());
    entity.updated = data["update_date"]
        .as_str()
        .and_then(|s| s.parse::<Timestamp>().ok())
        .map_or(0, Timestamp::as_second);
    entity.logo = serde_json::from_value(data["logo"].take()).unwrap_or_default();
    entity.logo_checked = data["logo_checked"] == true;
    entity.titles = data["titles"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|title| title.as_str().map(str::to_owned))
        .collect();
    Some(entity)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keeps_logos_episode_dates_and_record_age() {
        let full = br#"{"id":5, "name":"S", "status":"Ended", "first_air_date":"01.02.2014",
            "last_air_date":"03.04.2025", "update_date":"2026-12-24T03:00:00.5+03:00",
            "logo":{"file_path":"/l.png","lang":"ru"}, "logo_checked":true}"#;
        let e = entity(Kind::Tv, full).unwrap();
        assert_eq!((&*e.last_air_date, e.year), ("03.04.2025", 2014));
        assert_eq!(e.logo.unwrap().file_path, "/l.png");
        assert!(e.logo_checked && e.detailed);
        assert_eq!(e.updated, 1_798_070_400);

        let found = br#"{"id":6, "title":"F", "status":"", "update_date":"0001-01-01T00:00:00Z"}"#;
        let e = entity(Kind::Movie, found).unwrap();
        assert!(e.logo.is_none() && !e.logo_checked && !e.detailed);
    }
}
