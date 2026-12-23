mod sqlite;

use crate::model::Torrent;
use anyhow::{Context, Result, anyhow, ensure};
use serde_json::Value;
use sqlite::{Connection, Statement};
use std::{
    fs,
    path::Path,
    sync::{Arc, Mutex, MutexGuard},
};

pub struct Store(Mutex<Connection>);

impl Store {
    pub fn open(path: &Path) -> Result<Self> {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        let db = Connection::open(path).with_context(|| format!("open {}", path.display()))?;
        for sql in [
            "PRAGMA journal_mode=WAL", "PRAGMA synchronous=NORMAL",
            "PRAGMA foreign_keys=ON", "PRAGMA trusted_schema=OFF",
            "CREATE TABLE IF NOT EXISTS torrents (
             hash TEXT PRIMARY KEY COLLATE NOCASE, link TEXT NOT NULL UNIQUE, data TEXT NOT NULL)",
            "CREATE TABLE IF NOT EXISTS scans(category TEXT PRIMARY KEY, next_page INTEGER NOT NULL)",
            "CREATE TEMP TABLE changed(id INTEGER PRIMARY KEY)",
            "CREATE TEMP TRIGGER torrent_insert AFTER INSERT ON torrents BEGIN
              INSERT INTO changed SELECT NEW.rowid WHERE NOT EXISTS (SELECT 1 FROM changed WHERE id=NEW.rowid); END",
            "CREATE TEMP TRIGGER torrent_update AFTER UPDATE ON torrents
              WHEN NEW.data<>OLD.data BEGIN INSERT INTO changed SELECT NEW.rowid WHERE NOT EXISTS (SELECT 1 FROM changed WHERE id=NEW.rowid); END",
            "CREATE TABLE IF NOT EXISTS entities (
             kind TEXT NOT NULL, id INTEGER NOT NULL, imdb TEXT NOT NULL, data TEXT NOT NULL,
             PRIMARY KEY (kind,id))",
            "CREATE INDEX IF NOT EXISTS external_id ON entities(kind,imdb)",
            "CREATE TABLE IF NOT EXISTS matches (
             hash TEXT PRIMARY KEY COLLATE NOCASE REFERENCES torrents(hash) ON DELETE CASCADE,
             kind TEXT NOT NULL, id INTEGER NOT NULL, FOREIGN KEY(kind,id) REFERENCES entities(kind,id))",
        ] { db.exec(sql, &[])?; }
        Ok(Self(Mutex::new(db)))
    }

    fn lock(&self) -> Result<MutexGuard<'_, Connection>> {
        self.0.lock().map_err(|_| anyhow!("database lock poisoned"))
    }

    pub fn load(&self) -> Result<Vec<Arc<Torrent>>> {
        let db = self.lock()?;
        let mut stmt = db.prepare("SELECT data FROM torrents ORDER BY rowid")?;
        let mut rows = Vec::new();
        while let Some(data) = stmt.next()? {
            rows.push(Arc::new(serde_json::from_slice(data)?));
        }
        Ok(rows)
    }

    /// Drain the rows changed by this connection since the last snapshot.
    pub fn take_changes(&self) -> Result<Vec<Arc<Torrent>>> {
        let db = self.lock()?;
        db.transaction(|| {
            let mut rows = Vec::new();
            {
                let mut stmt = db.prepare("SELECT data FROM torrents WHERE rowid IN (SELECT id FROM changed) ORDER BY rowid")?;
                while let Some(data) = stmt.next()? {
                    rows.push(Arc::new(serde_json::from_slice(data)?));
                }
            }
            db.exec("DELETE FROM changed",&[])?;
            Ok(rows)
        })
    }

    /// Commit one page at a time. An existing hash keeps its discovered IDs even
    /// when a tracker refresh only changes the peer counts.
    pub fn merge(&self, rows: &[Torrent]) -> Result<()> {
        self.save_page(rows, None)
    }

    pub fn resume_at(&self, category: &str) -> Result<u32> {
        let db = self.lock()?;
        let mut statement = db.prepare("SELECT next_page FROM scans WHERE category=?1")?;
        statement.bind(&[category])?;
        match statement.next()? {
            Some(bytes) => Ok(std::str::from_utf8(bytes)?.parse()?),
            None => Ok(0),
        }
    }

    /// The cursor must advance in the same transaction as the page itself.
    pub fn save_page(&self, rows: &[Torrent], cursor: Option<(&str, u32)>) -> Result<()> {
        let db = self.lock()?;
        db.transaction(|| {
            let mut statement = db.prepare(
                "INSERT INTO torrents(hash,link,data) VALUES (?1,?2,?3)
                 ON CONFLICT(hash) DO UPDATE SET link=excluded.link,
                    data=json_set(excluded.data,
                        '$.IMDBID', COALESCE(NULLIF(json_extract(torrents.data,'$.IMDBID'),''),json_extract(excluded.data,'$.IMDBID')),
                        '$.KPID', COALESCE(NULLIF(json_extract(torrents.data,'$.KPID'),''),json_extract(excluded.data,'$.KPID')))
                   WHERE NOT EXISTS (SELECT 1 FROM torrents AS t WHERE t.link=excluded.link AND t.hash!=excluded.hash)
                 ON CONFLICT(link) DO NOTHING"
            )?;
            for row in rows {
                ensure!(!row.hash.is_empty() && !row.link.is_empty(), "torrent missing hash or link");
                statement.execute(&[&row.hash, &row.link, &serde_json::to_string(row)?])?;
            }
            if let Some((cat,next)) = cursor {
                if next == 0 {
                    db.exec("DELETE FROM scans WHERE category=?1", &[cat])?;
                } else {
                    db.exec("INSERT INTO scans(category,next_page) VALUES (?1,?2)
                            ON CONFLICT(category) DO UPDATE SET next_page=excluded.next_page",
                            &[cat,&next.to_string()])?;
                }
            }
            Ok(())
        })
    }

    /// Number of torrents, TMDB entities and matches.
    pub fn counts(&self) -> Result<[u64; 3]> {
        let db = self.lock()?;
        let count = |sql| -> Result<u64> {
            let mut statement = db.prepare(sql)?;
            let bytes = statement.next()?.context("no count")?;
            Ok(std::str::from_utf8(bytes)?.parse()?)
        };
        Ok([
            count("SELECT COUNT(*) FROM torrents")?,
            count("SELECT COUNT(*) FROM entities")?,
            count("SELECT COUNT(*) FROM matches")?,
        ])
    }

    /// Add older data in one transaction. Existing rows are newer and win.
    pub fn import(&self, work: impl FnOnce(&mut Import<'_>) -> Result<()>) -> Result<()> {
        let db = self.lock()?;
        db.transaction(|| {
            work(&mut Import {
                torrents: db.prepare(
                    "INSERT INTO torrents(hash,link,data) VALUES (?1,?2,?3)
                     ON CONFLICT(hash) DO UPDATE SET data=json_set(data,
                        '$.IMDBID', COALESCE(NULLIF(json_extract(data,'$.IMDBID'),''),json_extract(excluded.data,'$.IMDBID')),
                        '$.KPID', COALESCE(NULLIF(json_extract(data,'$.KPID'),''),json_extract(excluded.data,'$.KPID')))
                     ON CONFLICT(link) DO NOTHING",
                )?,
                entities: db.prepare(
                    "INSERT INTO entities(kind,id,imdb,data) VALUES (?1,?2,?3,?4)
                     ON CONFLICT(kind,id) DO NOTHING",
                )?,
                // Go keeps only the ID, and movies and series share the numbers.
                matches: db.prepare(
                    "INSERT INTO matches(hash,kind,id)
                     SELECT t.hash,e.kind,e.id FROM torrents AS t JOIN entities AS e
                     ON e.id=?2 AND e.kind=CASE WHEN json_extract(t.data,'$.Categories')
                        IN ('Movie','CartoonMovie','DocMovie') THEN 'movie' ELSE 'tv' END
                     WHERE t.hash=?1
                     ON CONFLICT(hash) DO NOTHING",
                )?,
            })
        })
    }

    pub fn set_ids(&self, hash: &str, imdb: &str, kp: &str) -> Result<()> {
        self.lock()?.exec(
            "UPDATE torrents SET data=json_set(data,
                '$.IMDBID',COALESCE(NULLIF(?2,''),json_extract(data,'$.IMDBID')),
                '$.KPID',COALESCE(NULLIF(?3,''),json_extract(data,'$.KPID'))) WHERE hash=?1",
            &[hash, imdb, kp],
        )
    }

    pub fn cache(&self, kind: &str, id: i64, imdb: &str, data: &Value) -> Result<()> {
        self.lock()?.exec(
            "INSERT INTO entities(kind,id,imdb,data) VALUES (?1,?2,?3,?4)
             ON CONFLICT(kind,id) DO UPDATE SET imdb=excluded.imdb,data=excluded.data",
            &[kind, &id.to_string(), imdb, &data.to_string()],
        )
    }

    pub fn associate(&self, hash: &str, kind: &str, id: i64) -> Result<()> {
        self.lock()?.exec(
            "INSERT INTO matches(hash,kind,id) VALUES (?1,?2,?3)
             ON CONFLICT(hash) DO UPDATE SET kind=excluded.kind,id=excluded.id",
            &[hash, kind, &id.to_string()],
        )
    }

    fn lookup(&self, sql: &'static str, values: &[&str]) -> Result<Option<Value>> {
        let db = self.lock()?;
        let mut stmt = db.prepare(sql)?;
        stmt.bind(values)?;
        Ok(stmt.next()?.map(serde_json::from_slice).transpose()?)
    }

    pub fn by_imdb(&self, kind: &str, imdb: &str) -> Result<Option<Value>> {
        if imdb.is_empty() {
            return Ok(None);
        }
        self.lookup(
            "SELECT data FROM entities WHERE kind=?1 AND imdb=?2",
            &[kind, imdb],
        )
    }

    pub fn by_id(&self, kind: &str, id: i64) -> Result<Option<Value>> {
        self.lookup(
            "SELECT data FROM entities WHERE kind=?1 AND id=?2",
            &[kind, &id.to_string()],
        )
    }

    pub fn by_hash(&self, kind: &str, hash: &str) -> Result<Option<Value>> {
        self.lookup(
            "SELECT data FROM entities JOIN matches USING(kind,id) WHERE kind=?1 AND hash=?2",
            &[kind, hash],
        )
    }
}

pub struct Import<'c> {
    torrents: Statement<'c>,
    entities: Statement<'c>,
    matches: Statement<'c>,
}

impl Import<'_> {
    pub fn torrent(&mut self, row: &Torrent) -> Result<()> {
        self.torrents
            .execute(&[&row.hash, &row.link, &serde_json::to_string(row)?])
    }

    pub fn entity(&mut self, kind: &str, id: i64, imdb: &str, data: &str) -> Result<()> {
        self.entities.execute(&[kind, &id.to_string(), imdb, data])
    }

    /// Needs the torrent and the TMDB record of the same kind.
    pub fn associate(&mut self, hash: &str, id: i64) -> Result<()> {
        self.matches.execute(&[hash, &id.to_string()])
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn row(hash: &str) -> Torrent {
        Torrent {
            hash: hash.into(),
            link: format!("/torrent/{hash}"),
            ..Torrent::default()
        }
    }

    #[test]
    fn refresh_preserves_ids_and_propagates_seeds_across_restart() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("db.sqlite3");
        let db = Store::open(&path)?;
        db.merge(&[row("abc")])?;
        db.set_ids("abc", "tt12", "34")?;
        db.merge(&[Torrent {
            seed: 20,
            ..row("abc")
        }])?;
        db.merge(&[Torrent {
            hash: "extra".into(),
            ..row("abc")
        }])?;
        drop(db);
        let rows = Store::open(&path)?.load()?;
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].seed, 20);
        assert_eq!(rows[0].imdb_id, "tt12");
        assert_eq!(rows[0].kp_id, "34");
        Ok(())
    }

    #[test]
    fn failed_page_rolls_back_and_cache_uses_media_type() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let db = Store::open(&dir.path().join("db.sqlite3"))?;
        assert!(db.merge(&[row("foo"), row("")]).is_err());
        assert!(db.load()?.is_empty());
        db.merge(&[row("foo")])?;
        let data = json!({"title":"A 'quote'", "id":7});
        db.cache("movie", 7, "tt123", &data)?;
        db.associate("foo", "movie", 7)?;
        assert_eq!(db.by_hash("movie", "foo")?, Some(data.clone()));
        assert_eq!(db.by_imdb("movie", "tt123")?, Some(data));
        assert_eq!(db.by_id("tv", 7)?, None);
        Ok(())
    }
}
