//! One SQLite file holds everything.

use crate::tally::Tally;
use anyhow::{Context, Result};
use rusqlite::{Connection, OptionalExtension, params, params_from_iter};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::PathBuf;

pub fn home() -> PathBuf {
    if let Some(p) = std::env::var_os("NEUROTRACK_HOME") {
        return p.into();
    }
    let base = std::env::var_os("USERPROFILE").or_else(|| std::env::var_os("HOME"));
    PathBuf::from(base.unwrap_or_else(|| ".".into())).join(".neurotrack")
}

pub fn now_ms() -> i64 {
    jiff::Timestamp::now().as_millisecond()
}

#[derive(Serialize, Deserialize, Clone, Debug)]
#[serde(default)]
pub struct Settings {
    /// Store window titles.
    pub titles: bool,
    /// Apps whose name and titles are never stored.
    pub private_apps: Vec<String>,
    /// Paused until this time in ms. 0 is running, -1 is paused until resumed.
    pub paused_until: i64,
    /// Use the camera to see if you are there. Off until turned on.
    pub camera: bool,
    /// Address of a model server on this computer. Empty means look for one.
    pub model_url: String,
    pub model_name: String,
    /// Let MCP clients see window titles.
    pub mcp_titles: bool,
    /// Accept requests from Docker containers on this computer.
    pub docker: bool,
    pub keep_days: i64,
    /// App name to category, set by the user.
    pub categories: BTreeMap<String, String>,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            titles: true,
            private_apps: ["1Password", "Bitwarden", "KeePass", "KeePassXC", "LastPass"].map(String::from).to_vec(),
            paused_until: 0,
            camera: false,
            model_url: String::new(),
            model_name: String::new(),
            mcp_titles: false,
            docker: false,
            keep_days: 365,
            categories: BTreeMap::new(),
        }
    }
}

impl Settings {
    pub fn is_paused(&self, now: i64) -> bool {
        self.paused_until < 0 || self.paused_until > now
    }

    /// The few values the collectors need every second.
    pub fn clone_light(&self) -> Live {
        Live {
            paused: self.is_paused(now_ms()),
            titles: self.titles,
            camera: self.camera,
            private: self.private_apps.iter().map(|p| p.to_lowercase()).collect(),
        }
    }
}

pub struct Live {
    pub paused: bool,
    pub titles: bool,
    pub camera: bool,
    private: Vec<String>,
}

impl Live {
    pub fn is_private(&self, app: &str) -> bool {
        let a = app.to_lowercase();
        self.private.iter().any(|p| !p.is_empty() && a.contains(p))
    }
}

#[derive(Serialize, Deserialize, schemars::JsonSchema, Clone, Debug)]
pub struct Checkin {
    #[serde(default)]
    pub ts: i64,
    /// 1 (very low) to 5 (very good)
    pub mood: i64,
    /// 1 (empty) to 5 (full)
    pub energy: i64,
    /// 1 (calm) to 5 (very stressed)
    pub stress: i64,
    #[serde(default)]
    pub note: String,
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct Reaction {
    #[serde(default)]
    pub ts: i64,
    pub median_ms: f64,
    pub lapses: i64,
    pub trials: i64,
}

#[derive(Default, Clone, Debug)]
pub struct AppUse {
    pub focus_s: f64,
    pub visible_s: f64,
    pub audio_s: f64,
}

pub struct Store {
    pub db: Connection,
}

impl Store {
    pub fn open() -> Result<Self> {
        let dir = home();
        std::fs::create_dir_all(&dir).with_context(|| format!("cannot create {}", dir.display()))?;
        Self::init(Connection::open(dir.join("data.db"))?)
    }

    #[cfg(test)]
    pub fn memory() -> Self {
        Self::init(Connection::open_in_memory().unwrap()).unwrap()
    }

    fn init(db: Connection) -> Result<Self> {
        db.execute_batch(
            "PRAGMA journal_mode=WAL; PRAGMA synchronous=NORMAL; PRAGMA busy_timeout=4000;
             PRAGMA cache_size=-1024; PRAGMA temp_store=FILE; PRAGMA secure_delete=ON;
             CREATE TABLE IF NOT EXISTS span(id INTEGER PRIMARY KEY, start_ms INTEGER NOT NULL, end_ms INTEGER NOT NULL,
               app TEXT NOT NULL, title TEXT NOT NULL);
             CREATE INDEX IF NOT EXISTS span_start ON span(start_ms);
             CREATE TABLE IF NOT EXISTS app_minute(minute INTEGER, app TEXT, focus_s REAL DEFAULT 0, visible_s REAL DEFAULT 0,
               audio_s REAL DEFAULT 0, PRIMARY KEY(minute, app)) WITHOUT ROWID;
             CREATE TABLE IF NOT EXISTS checkin(ts INTEGER PRIMARY KEY, mood INTEGER, energy INTEGER, stress INTEGER, note TEXT);
             CREATE TABLE IF NOT EXISTS reaction(ts INTEGER PRIMARY KEY, median_ms REAL, lapses INTEGER, trials INTEGER);
             CREATE TABLE IF NOT EXISTS setting(id INTEGER PRIMARY KEY CHECK(id=1), json TEXT NOT NULL);",
        )?;
        let cols: Vec<String> = Tally::COLS.iter().map(|c| format!("{c} REAL NOT NULL DEFAULT 0")).collect();
        db.execute_batch(&format!("CREATE TABLE IF NOT EXISTS minute(minute INTEGER PRIMARY KEY, {})", cols.join(",")))?;
        // Columns added in later versions.
        let have: Vec<String> = db
            .prepare("SELECT name FROM pragma_table_info('minute')")?
            .query_map([], |r| r.get(0))?
            .collect::<rusqlite::Result<_>>()?;
        for c in Tally::COLS.iter().filter(|c| !have.iter().any(|h| h == *c)) {
            db.execute_batch(&format!("ALTER TABLE minute ADD COLUMN {c} REAL NOT NULL DEFAULT 0"))?;
        }
        Ok(Self { db })
    }

    pub fn add_minute(&self, minute: i64, t: &Tally) -> Result<()> {
        if t.is_empty() {
            return Ok(());
        }
        let marks: Vec<String> = (2..Tally::COLS.len() + 2).map(|i| format!("?{i}")).collect();
        let sums: Vec<String> = Tally::COLS.iter().map(|c| format!("{c}={c}+excluded.{c}")).collect();
        let sql = format!(
            "INSERT INTO minute(minute,{}) VALUES(?1,{}) ON CONFLICT(minute) DO UPDATE SET {}",
            Tally::COLS.join(","),
            marks.join(","),
            sums.join(",")
        );
        let vals = std::iter::once(minute as f64).chain(t.values());
        self.db.prepare_cached(&sql)?.execute(params_from_iter(vals))?;
        Ok(())
    }

    pub fn add_app(&self, minute: i64, app: &str, u: &AppUse) -> Result<()> {
        self.db
            .prepare_cached(
                "INSERT INTO app_minute VALUES(?1,?2,?3,?4,?5) ON CONFLICT(minute,app) DO UPDATE SET
                 focus_s=focus_s+excluded.focus_s, visible_s=visible_s+excluded.visible_s, audio_s=audio_s+excluded.audio_s",
            )?
            .execute(params![minute, app, u.focus_s, u.visible_s, u.audio_s])?;
        Ok(())
    }

    pub fn start_span(&self, start: i64, app: &str, title: &str) -> Result<i64> {
        self.db
            .prepare_cached("INSERT INTO span(start_ms,end_ms,app,title) VALUES(?1,?1,?2,?3)")?
            .execute(params![start, app, title])?;
        Ok(self.db.last_insert_rowid())
    }

    pub fn end_span(&self, id: i64, end: i64) -> Result<()> {
        self.db.prepare_cached("UPDATE span SET end_ms=?2 WHERE id=?1")?.execute(params![id, end])?;
        Ok(())
    }

    pub fn settings(&self) -> Settings {
        self.db
            .query_row("SELECT json FROM setting WHERE id=1", [], |r| r.get::<_, String>(0))
            .optional()
            .ok()
            .flatten()
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or_default()
    }

    pub fn save_settings(&self, s: &Settings) -> Result<()> {
        self.db.execute(
            "INSERT INTO setting VALUES(1,?1) ON CONFLICT(id) DO UPDATE SET json=excluded.json",
            [serde_json::to_string(s)?],
        )?;
        Ok(())
    }

    pub fn add_checkin(&self, c: &Checkin) -> Result<()> {
        let ok = |v: i64| (1..=5).contains(&v);
        anyhow::ensure!(ok(c.mood) && ok(c.energy) && ok(c.stress), "mood, energy and stress must be 1 to 5");
        let note: String = c.note.chars().take(2000).collect();
        self.db.execute(
            "INSERT OR REPLACE INTO checkin VALUES(?1,?2,?3,?4,?5)",
            params![now_ms(), c.mood, c.energy, c.stress, note],
        )?;
        Ok(())
    }

    pub fn add_reaction(&self, r: &Reaction) -> Result<()> {
        anyhow::ensure!(r.median_ms > 80.0 && r.median_ms < 5000.0 && r.trials >= 5, "not a usable result");
        self.db.execute(
            "INSERT OR REPLACE INTO reaction VALUES(?1,?2,?3,?4)",
            params![now_ms(), r.median_ms, r.lapses, r.trials],
        )?;
        Ok(())
    }

    pub fn checkins(&self, from: i64, to: i64) -> Result<Vec<Checkin>> {
        let mut q = self.db.prepare_cached("SELECT * FROM checkin WHERE ts>=?1 AND ts<?2 ORDER BY ts")?;
        let rows = q.query_map([from, to], |r| {
            Ok(Checkin { ts: r.get(0)?, mood: r.get(1)?, energy: r.get(2)?, stress: r.get(3)?, note: r.get(4)? })
        })?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    pub fn reactions(&self, from: i64, to: i64) -> Result<Vec<Reaction>> {
        let mut q = self.db.prepare_cached("SELECT * FROM reaction WHERE ts>=?1 AND ts<?2 ORDER BY ts")?;
        let rows = q.query_map([from, to], |r| {
            Ok(Reaction { ts: r.get(0)?, median_ms: r.get(1)?, lapses: r.get(2)?, trials: r.get(3)? })
        })?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// Delete records in a time range. Settings stay.
    pub fn delete(&self, from: i64, to: i64) -> Result<()> {
        self.db.execute("DELETE FROM span WHERE start_ms>=?1 AND start_ms<?2", [from, to])?;
        self.db.execute("DELETE FROM checkin WHERE ts>=?1 AND ts<?2", [from, to])?;
        self.db.execute("DELETE FROM reaction WHERE ts>=?1 AND ts<?2", [from, to])?;
        let (a, b) = (from.div_euclid(60_000), to.div_euclid(60_000));
        self.db.execute("DELETE FROM minute WHERE minute>=?1 AND minute<?2", [a, b])?;
        self.db.execute("DELETE FROM app_minute WHERE minute>=?1 AND minute<?2", [a, b])?;
        self.db.execute_batch("PRAGMA wal_checkpoint(TRUNCATE)")?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn minutes_add_up_and_delete_clears() {
        let s = Store::memory();
        let t = Tally { keys: 3.0, active_s: 15.0, ..Default::default() };
        s.add_minute(100, &t).unwrap();
        s.add_minute(100, &t).unwrap();
        let k: f64 = s.db.query_row("SELECT keys FROM minute WHERE minute=100", [], |r| r.get(0)).unwrap();
        assert_eq!(k, 6.0);
        s.delete(0, i64::MAX).unwrap();
        let n: i64 = s.db.query_row("SELECT count(*) FROM minute", [], |r| r.get(0)).unwrap();
        assert_eq!(n, 0);
    }

    #[test]
    fn checkin_range_is_checked() {
        let bad = Checkin { ts: 0, mood: 9, energy: 1, stress: 1, note: String::new() };
        assert!(Store::memory().add_checkin(&bad).is_err());
    }
}
