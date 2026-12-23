mod html;
pub mod quality;

use crate::model::Torrent;
use anyhow::{Result, ensure};
use html::Event;
use jiff::{civil::Date, tz::TimeZone};
use regex::Regex;
use std::sync::LazyLock;
use url::Url;

pub const CATEGORIES: [&str; 11] = ["1", "5", "4", "16", "12", "6", "7", "10", "17", "13", "15"];

static TITLE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?s)^(.+)\(\s*([0-9]{4})(?:\s*[-–—][^)]*)?\s*\)(.*)$").unwrap());
static SEASON: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\[.*?\]").unwrap());
static NUMBERS: LazyLock<Regex> = LazyLock::new(|| Regex::new("[0-9]+").unwrap());

fn parse_title(row: &mut Torrent, cat: &str) {
    row.title = row.title.replace("&amp;", "&");
    let mut prefix = row.title.as_str();
    if let Some(parts) = TITLE.captures(&row.title) {
        prefix = parts.get(1).unwrap().as_str();
        row.year = parts[2].parse().unwrap_or_default();
        if prefix.contains("З/Л/О 94") {
            row.name = "З/Л/О 94".into();
            row.names = Some(vec!["V/H/S/94".into()]);
        } else {
            let mut names = prefix
                .split('/')
                .map(|s| SEASON.replace_all(s, "").trim().to_owned());
            row.name = names.next().unwrap_or_default();
            let aliases: Vec<_> = names.collect();
            row.names = (!aliases.is_empty()).then_some(aliases);
        }
        row.video_quality = quality::video(&parts[3]);
        row.audio_quality = quality::audio(&parts[3]);
    }
    row.categories = match cat {
        "1" | "5" | "17" => "Movie",
        "4" | "16" => "Series",
        "12" if SEASON.is_match(prefix) => "DocSeries",
        "12" => "DocMovie",
        "6" | "13" | "15" => "TVShow",
        "7" if SEASON.is_match(prefix) => "CartoonSeries",
        "7" => "CartoonMovie",
        "10" => "Anime",
        _ => "",
    }
    .to_owned();
}

fn parse_date(text: &str) -> Option<String> {
    const MONTHS: [&str; 12] = [
        "янв", "фев", "мар", "апр", "май", "июн", "июл", "авг", "сен", "окт", "ноя", "дек",
    ];
    let mut parts = text.split_whitespace();
    let day = parts.next()?.parse().ok()?;
    let month = parts.next()?.trim_end_matches('.').to_lowercase();
    let month = MONTHS.iter().position(|&m| m == month)? + 1;
    let year = parts.next()?;
    let year = match year.len() {
        2 => 2000 + year.parse::<i16>().ok()?,
        4 => year.parse().ok()?,
        _ => return None,
    };
    let date = Date::new(year, month as i8, day).ok()?;
    let time = date.to_zoned_datetime(TimeZone::system()).ok()?;
    Some(
        time.strftime("%Y-%m-%dT%H:%M:%S%:z")
            .to_string()
            .replace("+00:00", "Z"),
    )
}

#[derive(Default)]
struct Row {
    cells: Vec<String>,
    magnet: String,
    link: String,
    peers: Vec<i32>,
}

impl Row {
    fn finish(self, cat: &str) -> Option<Torrent> {
        let n = self.cells.len();
        if !(4..=5).contains(&n) || self.link.is_empty() {
            return None;
        }
        let hash = self
            .magnet
            .split_once("btih:")?
            .1
            .split('&')
            .next()?
            .trim()
            .to_ascii_lowercase();
        if hash.is_empty() {
            return None;
        }
        let cell = |i: usize| self.cells[i].trim().replace('\u{a0}', " ");
        let date = parse_date(&cell(0))?;
        let mut row = Torrent {
            title: cell(1),
            create_date: date,
            tracker: "Rutor".into(),
            magnet: self.magnet,
            hash,
            link: self.link,
            size: cell(n - 2),
            seed: self.peers.first().copied().unwrap_or_default(),
            peer: self.peers.get(1).copied().unwrap_or_default(),
            ..Torrent::default()
        };
        if row.title.is_empty() {
            return None;
        }
        parse_title(&mut row, cat);
        Some(row)
    }
}

pub struct Page {
    pub last_page: u32,
    pub items: Vec<Torrent>,
}

fn browse_page(href: &str, category: &str) -> Option<u32> {
    let mut parts = href.split("/browse/").nth(1)?.split('/');
    let page = parts.next()?.parse().ok()?;
    (parts.next()? == category && parts.next()? == "0" && parts.next()? == "0").then_some(page)
}

pub fn page(body: &str, category: &str) -> Result<Page> {
    let mut page = Page {
        last_page: 0,
        items: Vec::new(),
    };
    let mut index_depth: usize = 0;
    let mut row: Option<Row> = None;
    let mut in_cell = false;
    let mut in_title = false;
    let mut title = String::new();
    let mut saw_index = false;
    html::walk(body, |event| match event {
        Event::Text(text) => {
            if in_title {
                title.push_str(&text);
            }
            if in_cell && let Some(row) = row.as_mut() {
                if row.cells.len() >= 4 {
                    row.peers.extend(
                        NUMBERS
                            .find_iter(&text)
                            .filter_map(|n| n.as_str().parse::<i32>().ok()),
                    );
                }
                if let Some(cell) = row.cells.last_mut() {
                    cell.push_str(&text);
                }
            }
        }
        Event::Tag(tag) => match (tag.name.as_str(), tag.close) {
            ("title", _) => in_title = !tag.close,
            ("div", false) if index_depth > 0 || tag.id("index") => {
                index_depth += 1;
                saw_index = true;
            }
            ("div", true) => index_depth = index_depth.saturating_sub(1),
            ("tr", _) if index_depth > 0 => {
                if let Some(item) = row.take().and_then(|r| r.finish(category)) {
                    page.items.push(item);
                }
                in_cell = false;
                if !tag.close
                    && !tag
                        .attr("class")
                        .is_some_and(|v| v.split_whitespace().any(|c| c == "backgr"))
                {
                    row = Some(Row::default());
                }
            }
            ("td", _) if row.is_some() => {
                in_cell = !tag.close;
                if in_cell && let Some(r) = row.as_mut() {
                    r.cells.push(String::new());
                    r.peers.clear();
                }
            }
            ("a", false) => {
                let Some(href) = tag.attr("href") else { return };
                if let Some(last) = browse_page(&href, category) {
                    page.last_page = page.last_page.max(last);
                }
                if in_cell
                    && let Some(r) = row.as_mut()
                    && r.cells.len() == 2
                {
                    if href.starts_with("magnet:") {
                        r.magnet = href.into_owned();
                    } else if href.starts_with('/')
                        || href.starts_with("http://")
                        || href.starts_with("https://")
                    {
                        r.link = href.into_owned();
                    }
                }
            }
            _ => {}
        },
    });
    ensure!(
        saw_index && title.trim().to_ascii_lowercase().starts_with("rutor"),
        "unexpected tracker page"
    );
    Ok(page)
}

pub fn external_ids(body: &str) -> (String, String) {
    let (mut imdb, mut kp) = (String::new(), String::new());
    let mut depth = 0_usize;
    html::walk(body, |event| {
        let Event::Tag(tag) = event else { return };
        match (tag.name.as_str(), tag.close) {
            ("table", false) if depth > 0 || tag.id("details") => depth += 1,
            ("table", true) => depth = depth.saturating_sub(1),
            ("a", false) if depth > 0 => {
                let Some(link) = tag.attr("href") else { return };
                let Ok(url) = Url::parse(&link) else { return };
                let Some(id) = url.path().trim_end_matches('/').rsplit('/').next() else {
                    return;
                };
                if id.is_empty() {
                    return;
                }
                match url
                    .host_str()
                    .unwrap_or_default()
                    .trim_start_matches("www.")
                {
                    "imdb.com"
                        if id.strip_prefix("tt").is_some_and(|v| {
                            !v.is_empty() && v.bytes().all(|b| b.is_ascii_digit())
                        }) =>
                    {
                        imdb = id.to_owned()
                    }
                    "kinopoisk.ru" if id.bytes().all(|c| c.is_ascii_digit()) => kp = id.to_owned(),
                    _ => {}
                }
            }
            _ => {}
        }
    });
    (imdb, kp)
}
