use crate::model::{Torrent, clean};
use std::{collections::HashMap, sync::Arc};

fn tokens(text: &str) -> impl Iterator<Item = String> + '_ {
    text.split(|c: char| !c.is_alphanumeric())
        .filter(|t| !t.is_empty())
        .map(|t| t.to_lowercase().replace('ё', "е"))
        .filter(|w| {
            !matches!(
                w.as_str(),
                "a" | "am"
                    | "an"
                    | "and"
                    | "are"
                    | "as"
                    | "at"
                    | "be"
                    | "by"
                    | "did"
                    | "do"
                    | "is"
                    | "of"
                    | "or"
                    | "s"
                    | "so"
                    | "t"
                    | "и"
                    | "в"
                    | "с"
                    | "со"
                    | "а"
                    | "но"
                    | "к"
                    | "у"
                    | "же"
                    | "бы"
                    | "по"
                    | "от"
                    | "о"
                    | "из"
                    | "ну"
                    | "ли"
                    | "ни"
                    | "нибудь"
                    | "уж"
                    | "ведь"
                    | "ж"
                    | "об"
            )
        })
}

/// One immutable snapshot keeps postings and their row numbers consistent during scans.
#[derive(Default)]
pub struct Catalog {
    pub rows: Vec<Arc<Torrent>>,
    index: Arc<HashMap<String, Vec<u32>>>,
}

impl Catalog {
    pub fn new(rows: Vec<Arc<Torrent>>) -> Self {
        let mut index: HashMap<String, Vec<u32>> = HashMap::new();
        for (i, row) in rows.iter().enumerate() {
            for token in tokens(&row.title) {
                let ids = index.entry(token).or_default();
                let id = u32::try_from(i).expect("catalog exceeds 4 billion rows");
                if ids.last() != Some(&id) {
                    ids.push(id);
                }
            }
        }
        Self {
            rows,
            index: Arc::new(index),
        }
    }

    pub fn updated(&self, changed: Vec<Arc<Torrent>>) -> Self {
        if self.rows.is_empty() {
            return Self::new(changed);
        }
        let mut rows = self.rows.clone();
        let mut updated: HashMap<_, _> = changed.iter().map(|r| (r.hash.as_str(), r)).collect();
        let mut reindex = false;
        for row in &mut rows {
            if let Some(new) = updated.remove(row.hash.as_str()) {
                reindex |= new.title != row.title;
                *row = new.clone();
            }
        }
        if !updated.is_empty() {
            rows.extend(
                changed
                    .iter()
                    .filter(|r| updated.contains_key(r.hash.as_str()))
                    .cloned(),
            );
            reindex = true;
        }
        if reindex {
            Self::new(rows)
        } else {
            Self {
                rows,
                index: self.index.clone(),
            }
        }
    }

    pub fn find(&self, query: &str) -> Vec<&Torrent> {
        self.find_ids(query)
            .into_iter()
            .map(|id| self.rows[id as usize].as_ref())
            .collect()
    }

    pub(crate) fn find_ids(&self, query: &str) -> Vec<u32> {
        let mut lists = Vec::new();
        for token in tokens(query) {
            let Some(ids) = self.index.get(&token) else {
                return vec![];
            };
            lists.push(ids);
        }
        lists.sort_unstable_by_key(|v| v.len());
        lists.dedup_by(|x, y| std::ptr::eq(*x, *y));
        let Some((first, rest)) = lists.split_first() else {
            return vec![];
        };
        let mut matches = (*first).clone();
        for list in rest {
            // A unique film title often intersects with a very common year
            // or quality tag. Probe those lists instead of traversing all rows.
            if list.len() > matches.len().saturating_mul(16) {
                matches.retain(|id| list.binary_search(id).is_ok());
                if matches.is_empty() {
                    return vec![];
                }
                continue;
            }
            let mut iter = list.iter().peekable();
            matches.retain(|id| {
                while iter.peek().is_some_and(|x| *x < id) {
                    iter.next();
                }
                iter.peek() == Some(&id)
            });
            if matches.is_empty() {
                break;
            }
        }

        if matches.len() < 2 {
            return matches;
        }
        let key: Vec<char> = clean(query).chars().collect();
        // A broad query may match the entire catalogue. Reuse both temporary
        // buffers across all sort keys without adding a per-torrent cache.
        let mut scratch = vec![0; key.len() + 1];
        let mut title = String::new();
        matches.sort_by_cached_key(|&id| {
            let row = &self.rows[id as usize];
            row.write_key(&mut title);
            (
                distance(&key, &title, &mut scratch),
                std::cmp::Reverse(&row.create_date),
            )
        });
        matches
    }
}

/// Levenshtein distance over Unicode code points, using one row of the matrix.
fn distance(mut a: &[char], mut b: &str, row: &mut [usize]) -> usize {
    while let Some((&head, tail)) = a.split_first()
        && let Some(suffix) = b.strip_prefix(head)
    {
        a = tail;
        b = suffix;
    }
    if a.is_empty() {
        return b.chars().count();
    }
    for (i, v) in row[..=a.len()].iter_mut().enumerate() {
        *v = i;
    }
    for (j, y) in b.chars().enumerate() {
        let mut diag = row[0];
        row[0] = j + 1;
        for (i, &x) in a.iter().enumerate() {
            let prev = row[i + 1];
            row[i + 1] = (diag + usize::from(x != y)).min(1 + row[i].min(prev));
            diag = prev;
        }
    }
    row[a.len()]
}

#[cfg(test)]
mod tests {
    use super::*;

    fn item(title: &str, name: &str, day: &str) -> Arc<Torrent> {
        Arc::new(Torrent {
            title: title.into(),
            name: name.into(),
            create_date: day.into(),
            year: 2025,
            ..Torrent::default()
        })
    }

    #[test]
    fn intersects_normalized_tokens_and_skips_stopwords() {
        let c = Catalog::new(vec![
            item("Ёж и ёж / Hedgehog 2025", "Ёж", "2025-01-01"),
            item("Поезд 2025", "Поезд", "2025-02-01"),
        ]);
        assert_eq!(c.find("ЕЖ и hedgehog the").len(), 0);
        assert_eq!(c.find("ЕЖ и hedgehog").len(), 1);
        assert_eq!(c.find("ёж еж 2025").len(), 1);
        assert_eq!(c.find("ёж поезд").len(), 0);
        assert!(c.find("и OF and").is_empty());
        assert!(c.find("").is_empty());
    }

    #[test]
    fn sorts_by_distance_then_descending_date() {
        let c = Catalog::new(vec![
            item("Кот", "Коты", "2025-03-01"),
            item("Кот", "Кот", "2025-01-01"),
            item("Кот", "Кот", "2025-02-01"),
        ]);
        let list = c.find("Кот");
        assert_eq!(list[0].create_date, "2025-02-01");
        assert_eq!(list[2].name, "Коты");
        assert_eq!(distance(&['ё', 'ж'], "еж", &mut [0; 3]), 1);
    }

    #[test]
    fn shared_ranking_buffer_handles_different_unicode_prefixes() {
        let query = ['с', 'н', 'е', 'г'];
        let mut scratch = [usize::MAX; 5];
        for (s, cost) in [
            ("снег", 0),
            ("снега", 1),
            ("снегёж", 2),
            ("лёд", 4),
            ("снегирь", 3),
            ("сн", 2),
            ("", 4),
            ("стег", 1),
        ] {
            assert_eq!(distance(&query, s, &mut scratch), cost, "{s}");
        }
    }
}
