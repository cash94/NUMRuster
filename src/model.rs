use serde::{Deserialize, Serialize};

/// The original search API encodes Go field names, including both capitalized IDs.
/// A missing list of alternative names must round-trip as JSON null.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, rename_all = "PascalCase")]
pub struct Torrent {
    pub title: String,
    pub name: String,
    pub names: Option<Vec<String>>,
    pub categories: String,
    pub size: String,
    pub create_date: String,
    pub tracker: String,
    pub link: String,
    pub year: i32,
    pub peer: i32,
    pub seed: i32,
    pub magnet: String,
    pub hash: String,
    #[serde(rename = "IMDBID")]
    pub imdb_id: String,
    #[serde(rename = "KPID")]
    pub kp_id: String,
    pub video_quality: i32,
    pub audio_quality: i32,
}

impl Torrent {
    pub fn aliases(&self) -> &[String] {
        self.names.as_deref().unwrap_or_default()
    }

    pub fn key(&self) -> String {
        let mut key = String::new();
        self.write_key(&mut key);
        key
    }

    pub(crate) fn write_key(&self, key: &mut String) {
        use std::fmt::Write;
        key.clear();
        key.extend(cleaned(&self.name));
        for name in self.aliases() {
            key.extend(cleaned(name));
        }
        write!(key, "{}", self.year).expect("writing to a String cannot fail");
    }

    pub fn absolute_link(&self, host: &str) -> String {
        if self.link.is_empty()
            || self.link.starts_with("http://")
            || self.link.starts_with("https://")
        {
            return self.link.clone();
        }
        format!(
            "{}/{}",
            host.trim_end_matches('/'),
            self.link.trim_start_matches('/')
        )
    }

    pub fn display_date(&self) -> String {
        self.create_date
            .get(..10)
            .and_then(|s| s.parse::<jiff::civil::Date>().ok())
            .map(|d| d.strftime("%d.%m.%Y").to_string())
            .unwrap_or_default()
    }
}

fn cleaned(s: &str) -> impl Iterator<Item = char> + '_ {
    s.chars()
        .flat_map(char::to_lowercase)
        .filter(|ch| matches!(ch, '0'..='9' | 'a'..='z' | 'а'..='я' | 'ё'))
}

pub fn clean(s: &str) -> String {
    cleaned(s).collect()
}

/// The search API and the DEFLATE export use exactly the same public schema.
/// Materialize at most one absolute-link copy at a time.
pub(crate) struct PublicRows<'a, T> {
    pub rows: &'a [T],
    pub host: &'a str,
}

impl<T: std::ops::Deref<Target = Torrent>> Serialize for PublicRows<'_, T> {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_seq(self.rows.iter().map(|row| {
            let mut copy = (**row).clone();
            copy.link = row.absolute_link(self.host);
            copy
        }))
    }
}
