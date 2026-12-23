use std::{collections::HashSet, sync::LazyLock};

fn normalize(s: &str) -> String {
    s.to_lowercase()
        .chars()
        .filter(|c| matches!(c, 'a'..='z' | 'а'..='я' | 'ё' | '0'..='9' | ' '))
        .collect()
}

pub fn video(params: &str) -> i32 {
    let info = normalize(params).replace("вdrip", "bdrip");
    let has = |s: &str| info.contains(s);
    let web = has("webdl") || has("webrip");
    let hevc = i32::from(has("hevc"));
    let dynamic_range = if has("dolby vision") {
        2
    } else {
        i32::from(has("hdr"))
    };
    match () {
        _ if has("2160") && (has("bdremux") || has("bluray")) => 306 + dynamic_range,
        _ if has("2160") && has("bdrip") => 303 + dynamic_range,
        _ if has("2160") && web => 300 + dynamic_range,
        _ if has("1080") && (has("remux") || has("bluray")) => 203,
        _ if has("1080") && has("bdrip") => 201 + hevc,
        _ if has("1080") && (web || has("hdrip") || has("hybrid")) => 200,
        _ if has("720") && has("bdrip") => 101 + hevc,
        _ if has("720") && (web || has("dvd") || has("hdrip")) => 100,
        _ => 0,
    }
}

struct Studios {
    licensed: Vec<String>,
    words: HashSet<String>,
    phrases: Vec<String>,
    amateur: Vec<String>,
}

static STUDIOS: LazyLock<Studios> = LazyLock::new(|| {
    let lines = include_str!("../../assets/professional.txt")
        .lines()
        .map(normalize);
    let (phrases, words): (Vec<_>, Vec<_>) = lines.partition(|name| name.contains(' '));
    Studios {
        licensed: include_str!("../../assets/license.txt")
            .lines()
            .map(normalize)
            .collect(),
        words: words.into_iter().collect(),
        phrases,
        amateur: include_str!("../../assets/amateur.txt")
            .lines()
            .map(normalize)
            .collect(),
    }
});

pub fn audio(params: &str) -> i32 {
    let mut best = 0;
    for part in params.split('|') {
        let text = normalize(part);
        if STUDIOS.licensed.iter().any(|s| text.contains(s)) {
            return 301;
        }
        for word in text.split_whitespace() {
            best = best.max(match word {
                "d" => 300,
                "p" => 202,
                "p2" => 201,
                "p1" => 200,
                "l" => 102,
                "l2" => 101,
                "l1" => 100,
                "a" => 1,
                _ if STUDIOS.words.contains(word) => 203,
                _ => 0,
            });
        }
        if best < 203 && STUDIOS.phrases.iter().any(|s| text.contains(s)) {
            best = 203;
        }
        if best < 103 && STUDIOS.amateur.iter().any(|s| text.contains(s)) {
            best = 103;
        }
    }
    best
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ranks_video_with_the_same_priorities_as_go() {
        for (s, rank) in [
            ("CAMRip", 0),
            ("DVD 720p", 100),
            ("BDRip 720p", 101),
            ("BDRip 720p HEVC", 102),
            ("WEB-DL 1080p", 200),
            ("ВDRip 1080p", 201),
            ("BDRip 1080p HEVC", 202),
            ("BDRemux 1080p", 203),
            ("WEBRip 2160p", 300),
            ("WEB-DL 2160p HDR", 301),
            ("WEB-DL 2160 Dolby Vision", 302),
            ("BDRip 2160p", 303),
            ("BDRip 2160p HDR", 304),
            ("BDRip 2160 Dolby Vision", 305),
            ("Blu-ray 2160p", 306),
            ("BDRemux 2160 HDR", 307),
            ("UHD BDRemux 2160p HDR Dolby Vision", 308),
        ] {
            assert_eq!(video(s), rank, "{s}");
        }
    }

    #[test]
    fn prefers_the_best_audio_and_uses_word_boundaries() {
        for (s, rank) in [
            ("noLostFilm", 0),
            ("A", 1),
            ("L1", 100),
            ("L2", 101),
            ("L", 102),
            ("L | AniDub", 103),
            ("P1", 200),
            ("P2", 201),
            ("P", 202),
            ("LostFilm | P2", 203),
            ("Кубик в Кубе", 203),
            ("D | P", 300),
            ("D | Лицензия", 301),
            ("iTunes", 301),
            ("Netflix", 301),
        ] {
            assert_eq!(audio(s), rank, "{s}");
        }
    }
}
