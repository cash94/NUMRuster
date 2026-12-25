//! Which TMDB records belong to the "Movies" and "Series" lists.

use crate::tmdb::Entity;
use std::ops::RangeInclusive;

/// New releases of old titles keep appearing, so check the titles themselves:
/// they must be from this year or the two before it.
const RECENT_YEARS: i32 = 2;
/// Few animated films come out, and one year either way gave only about 100.
const CARTOON_YEARS: i32 = 5;
const MIN_RATING: f64 = 6.0;

pub fn movie_years(year: i32) -> RangeInclusive<i32> {
    year - RECENT_YEARS..=year
}

pub fn cartoon_years(year: i32) -> RangeInclusive<i32> {
    year - CARTOON_YEARS..=year + 1
}

/// The TMDB rating is above 6, or nobody has voted yet.
fn rated(e: &Entity) -> bool {
    let votes = e.vote_count > 0 && e.vote_average > 0.0;
    !votes || e.vote_average > MIN_RATING
}

/// An unknown year does not exclude a title.
fn recent(title: i32, year: i32) -> bool {
    title == 0 || title >= year - RECENT_YEARS
}

pub fn movie(e: &Entity, year: i32) -> bool {
    rated(e) && recent(e.year, year)
}

/// A series is current while its episodes come out, whenever it started.
pub fn series(e: &Entity, year: i32) -> bool {
    let last = e
        .last_air_date
        .rsplit('.')
        .next()
        .and_then(|y| y.parse().ok())
        .unwrap_or(e.year);
    rated(e) && recent(last, year)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tmdb::Kind;
    use serde_json::json;

    fn entity(kind: Kind, first: &str, last: &str, vote: f64, count: i64) -> Entity {
        let data = json!({"id":1, "release_date":first, "last_air_date":last,
                          "vote_average":vote, "vote_count":count});
        Entity::parse(kind, &data).unwrap()
    }

    #[test]
    fn keeps_recent_films_rated_above_six_or_not_rated() {
        for (date, vote, count, expected) in [
            ("2026-06-01", 7.1, 50, true),
            ("2026-06-01", 6.0, 50, false),
            ("2026-06-01", 5.2, 3, false),
            ("2026-06-01", 0.0, 0, true),
            ("2024-06-01", 8.0, 900, true),
            ("2023-06-01", 8.0, 900, false),
            ("", 8.0, 900, true),
        ] {
            let e = entity(Kind::Movie, date, "", vote, count);
            assert_eq!(movie(&e, 2026), expected, "{date} {vote}");
        }
        assert_eq!(movie_years(2026), 2024..=2026);
        assert_eq!(cartoon_years(2026), 2021..=2027);
    }

    #[test]
    fn keeps_series_whose_last_episode_is_recent() {
        for (first, last, vote, expected) in [
            ("2014-04-06", "2019-12-08", 9.0, false),
            ("2014-04-06", "2026-02-01", 9.0, true),
            ("2014-04-06", "2024-12-31", 9.0, true),
            ("2014-04-06", "2023-12-31", 9.0, false),
            ("2026-01-01", "", 9.0, true),
            ("2014-04-06", "", 9.0, false),
            ("", "", 9.0, true),
            ("2026-01-01", "2026-02-01", 5.9, false),
        ] {
            let e = entity(Kind::Tv, first, last, vote, 10);
            assert_eq!(series(&e, 2026), expected, "{first} {last} {vote}");
        }
    }
}
