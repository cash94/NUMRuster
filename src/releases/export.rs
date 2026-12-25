use super::Matched;
use crate::{
    files::{Paths, atomic_write},
    model::PublicRows,
    search::Catalog,
    tmdb::{Logo, image_size},
};
use anyhow::Result;
use flate2::{
    Compression,
    write::{DeflateEncoder, GzEncoder},
};
use jiff::ZonedDateTime;
use serde::Serialize;
use std::{
    fs::File,
    io::{self, BufWriter, Write},
    path::Path,
};

fn zero<T: Default + PartialEq>(v: &T) -> bool {
    *v == T::default()
}

#[derive(Serialize)]
pub struct Link {
    #[serde(skip_serializing_if = "String::is_empty")]
    name: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    date: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    magnet: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    size: String,
    upload: String,
    download: String,
    source: &'static str,
    #[serde(skip_serializing_if = "String::is_empty")]
    link: String,
    #[serde(skip_serializing_if = "zero")]
    quality: i32,
    #[serde(skip_serializing_if = "zero")]
    voice: i32,
}

#[derive(Serialize)]
pub struct Item {
    id: i64,
    media_type: &'static str,
    /// Clients take the title from the release, so it is needed without one.
    #[serde(skip_serializing_if = "Option::is_none")]
    title: Option<String>,
    torrent: Vec<Link>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    genre_ids: Vec<i64>,
    #[serde(skip_serializing_if = "zero")]
    vote_average: f64,
    #[serde(skip_serializing_if = "zero")]
    vote_count: i64,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    countries: Vec<String>,
    #[serde(skip_serializing_if = "String::is_empty")]
    release_date: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    poster_path: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    backdrop_path: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    logo: Option<Logo>,
}

#[derive(Serialize)]
struct Release {
    date: String,
    time: String,
    items: Vec<Item>,
}

impl Matched {
    pub fn item(&self, host: &str) -> Item {
        let e = &self.entity;
        let link = self.row.as_ref().map(|t| Link {
            name: t.name.clone(),
            date: t.display_date(),
            magnet: t.magnet.clone(),
            size: t.size.clone(),
            upload: t.seed.to_string(),
            download: t.peer.to_string(),
            source: "Rutor",
            link: t.absolute_link(host),
            quality: t.video_quality,
            voice: t.audio_quality,
        });
        Item {
            id: e.id,
            media_type: e.kind.name(),
            title: link.is_none().then(|| e.title.clone()),
            torrent: link.into_iter().collect(),
            genre_ids: e.genres.clone(),
            vote_average: e.vote_average,
            vote_count: e.vote_count,
            countries: e.countries.clone(),
            release_date: e.release_date.clone(),
            poster_path: image_size(&e.poster, "w342"),
            backdrop_path: e.backdrop.clone(),
            logo: e.logo.clone(),
        }
    }
}

pub fn gzip(path: &Path, data: &impl Serialize) -> Result<()> {
    atomic_write(path, true, |file| {
        let mut out = BufWriter::new(GzEncoder::new(file, Compression::default()));
        serde_json::to_writer(&mut out, data)?;
        out.write_all(b"\n")?;
        out.into_inner().map_err(|err| err.into_error())?.finish()?;
        Ok(())
    })
}

pub fn save(path: &Path, found: &[Matched], host: &str) -> Result<()> {
    if found.is_empty() {
        return Ok(());
    }
    let now = ZonedDateTime::now();
    let release = Release {
        date: now.strftime("%d.%m.%Y").to_string(),
        time: now.strftime("%H:%M:%S").to_string(),
        items: found.iter().map(|m| m.item(host)).collect(),
    };
    gzip(path, &release)
}

/// Go consumers expect raw DEFLATE for rutor.ls. Finish the stream before
/// copying it, including the final block even for a very small catalogue.
pub fn save_catalog(paths: &Paths, catalog: &Catalog, host: &str) -> Result<()> {
    let source = paths.state.join("rutor.ls");
    atomic_write(&source, true, |file| {
        let mut out = BufWriter::new(DeflateEncoder::new(file, Compression::best()));
        serde_json::to_writer(
            &mut out,
            &PublicRows {
                rows: &catalog.rows,
                host,
            },
        )?;
        out.write_all(b"\n")?;
        out.into_inner().map_err(|err| err.into_error())?.finish()?;
        Ok(())
    })?;
    atomic_write(&paths.releases.join("rutor.ls"), true, |file| {
        io::copy(&mut File::open(&source)?, file)?;
        Ok(())
    })
}
