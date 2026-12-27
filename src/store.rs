//! One SQLite file holds everything.

use crate::tally::Tally;
use anyhow::{Context, Result};
use rusqlite::{Connection, OptionalExtension, params, params_from_iter};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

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
    /// Let MCP clients see the notes in your check-ins.
    pub mcp_notes: bool,
    /// Other programs must send the key from `neurotrack key`.
    pub require_key: bool,
    /// Titles with any of these words are never stored.
    pub never_record: Vec<String>,
    /// Suggest a break after a long stretch.
    pub break_reminders: bool,
    pub break_after_min: i64,
    /// Ask how you feel once a day.
    pub checkin_reminder: bool,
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
            mcp_notes: false,
            require_key: true,
            never_record: Vec::new(),
            break_reminders: false,
            break_after_min: 60,
            checkin_reminder: false,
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
            never: self.never_record.iter().map(|p| p.to_lowercase()).collect(),
            break_after: self.break_reminders.then_some(self.break_after_min.clamp(20, 240)),
            ask_checkin: self.checkin_reminder,
        }
    }
}

pub fn has_word(title: &str, words: &[String]) -> bool {
    let t = title.to_lowercase();
    words.iter().any(|w| !w.trim().is_empty() && t.contains(w.trim()))
}

pub struct Live {
    pub paused: bool,
    pub titles: bool,
    pub camera: bool,
    pub break_after: Option<i64>,
    pub ask_checkin: bool,
    private: Vec<String>,
    never: Vec<String>,
}

impl Live {
    pub fn is_private(&self, app: &str) -> bool {
        let a = app.to_lowercase();
        self.private.iter().any(|p| !p.is_empty() && a.contains(p))
    }

    /// The user asked never to store this title.
    pub fn is_never(&self, title: &str) -> bool {
        has_word(title, &self.never)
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
    /// Answers slower than 355 ms.
    pub lapses: i64,
    pub trials: i64,
    /// Average of 1000 / answer time in ms. Higher is faster. 0 for older checks.
    #[serde(default)]
    pub speed: f64,
}

/// Time away that the user explained.
#[derive(Serialize, Clone, Debug)]
pub struct Away {
    pub start: i64,
    pub end: i64,
    pub kind: String,
}
pub const AWAY: [&str; 5] = ["meeting", "reading", "work", "exercise", "rest"];
impl Away {
    pub fn is_work(&self) -> bool {
        matches!(self.kind.as_str(), "meeting" | "reading" | "work")
    }
}

#[derive(Serialize, Clone, Debug)]
pub struct Sleep {
    pub start: i64,
    pub end: i64,
    pub asleep_min: f64,
    pub source: String,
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
        Self::open_in(&dir)
    }

    #[cfg(windows)]
    pub fn open_in(dir: &Path) -> Result<Self> {
        let path = dir.join("data.db");
        let kind = header(&path)?;
        let key = crate::crypto::load_key(dir, kind != Header::Encrypted)?;
        if kind == Header::Plain {
            encrypt(&path, &key).context("could not encrypt the existing data file. Stop NeuroTrack if it is running, then try again")?;
        }
        let db = Connection::open(&path)?;
        db.execute_batch(&format!("PRAGMA key=\"x'{key}'\";"))?;
        db.query_row("SELECT count(*) FROM sqlite_master", [], |_| Ok(()))
            .context("the data file cannot be opened with this key")?;
        Self::init(db)
    }

    #[cfg(not(windows))]
    pub fn open_in(dir: &Path) -> Result<Self> {
        Self::init(Connection::open(dir.join("data.db"))?)
    }

    #[cfg(test)]
    pub fn memory() -> Self {
        Self::init(Connection::open_in_memory().unwrap()).unwrap()
    }

    fn init(db: Connection) -> Result<Self> {
        db.execute_batch(
            "PRAGMA journal_mode=WAL; PRAGMA synchronous=NORMAL; PRAGMA busy_timeout=4000;
             PRAGMA cache_size=-1024; PRAGMA secure_delete=ON;
             CREATE TABLE IF NOT EXISTS span(id INTEGER PRIMARY KEY, start_ms INTEGER NOT NULL, end_ms INTEGER NOT NULL,
               app TEXT NOT NULL, title TEXT NOT NULL);
             CREATE INDEX IF NOT EXISTS span_start ON span(start_ms);
             CREATE TABLE IF NOT EXISTS app_minute(minute INTEGER, app TEXT, focus_s REAL DEFAULT 0, visible_s REAL DEFAULT 0,
               audio_s REAL DEFAULT 0, PRIMARY KEY(minute, app)) WITHOUT ROWID;
             CREATE TABLE IF NOT EXISTS checkin(ts INTEGER PRIMARY KEY, mood INTEGER, energy INTEGER, stress INTEGER, note TEXT);
             CREATE TABLE IF NOT EXISTS reaction(ts INTEGER PRIMARY KEY, median_ms REAL, lapses INTEGER, trials INTEGER);
             CREATE TABLE IF NOT EXISTS setting(id INTEGER PRIMARY KEY CHECK(id=1), json TEXT NOT NULL);
             -- When tracking was on. Minutes. A gap between two rows is time we know nothing about.
             CREATE TABLE IF NOT EXISTS tracked(start INTEGER PRIMARY KEY, stop INTEGER NOT NULL, why TEXT NOT NULL DEFAULT '');
             -- Minutes to add to UTC for local time, from this minute on.
             CREATE TABLE IF NOT EXISTS zone(minute INTEGER PRIMARY KEY, off INTEGER NOT NULL);
             CREATE TABLE IF NOT EXISTS away(start_ms INTEGER PRIMARY KEY, end_ms INTEGER NOT NULL, kind TEXT NOT NULL);
             CREATE TABLE IF NOT EXISTS sleep(end_ms INTEGER PRIMARY KEY, start_ms INTEGER NOT NULL, asleep_min REAL NOT NULL, source TEXT NOT NULL);
             CREATE TABLE IF NOT EXISTS kv(k TEXT PRIMARY KEY, v TEXT NOT NULL);",
        )?;
        let cols: Vec<String> = Tally::COLS.iter().map(|c| format!("{c} REAL NOT NULL DEFAULT 0")).collect();
        db.execute_batch(&format!("CREATE TABLE IF NOT EXISTS minute(minute INTEGER PRIMARY KEY, {})", cols.join(",")))?;
        // Columns added in later versions.
        let columns = |table: &str| -> Result<Vec<String>> {
            Ok(db.prepare("SELECT name FROM pragma_table_info(?1)")?.query_map([table], |r| r.get(0))?.collect::<rusqlite::Result<_>>()?)
        };
        if !columns("reaction")?.iter().any(|c| c == "speed") {
            db.execute_batch("ALTER TABLE reaction ADD COLUMN speed REAL NOT NULL DEFAULT 0")?;
        }
        let have = columns("minute")?;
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
            "INSERT OR REPLACE INTO reaction(ts,median_ms,lapses,trials,speed) VALUES(?1,?2,?3,?4,?5)",
            params![now_ms(), r.median_ms, r.lapses, r.trials, r.speed.clamp(0.0, 12.0)],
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
        let mut q = self.db.prepare_cached("SELECT ts,median_ms,lapses,trials,speed FROM reaction WHERE ts>=?1 AND ts<?2 ORDER BY ts")?;
        let rows = q.query_map([from, to], |r| {
            Ok(Reaction { ts: r.get(0)?, median_ms: r.get(1)?, lapses: r.get(2)?, trials: r.get(3)?, speed: r.get(4)? })
        })?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    // ------------------------------------------------ when tracking was on

    /// Tracking begins. `awake` is the minute the user signed in to Windows. If tracking
    /// ran until the computer went off, the time before that was real time away.
    pub fn begin_tracking(&self, now: i64, awake: Option<i64>) -> Result<i64> {
        let last: Option<(i64, i64, String)> = self
            .db
            .query_row("SELECT start,stop,why FROM tracked ORDER BY start DESC LIMIT 1", [], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
            .optional()?;
        if let Some((start, stop, why)) = last {
            // Not stopped by hand: Windows closed it, or the power went.
            if let Some(a) = awake.filter(|a| !matches!(why.as_str(), "stopped" | "paused") && *a >= stop && *a <= now) {
                self.db.execute("UPDATE tracked SET stop=?2, why='off' WHERE start=?1", [start, a])?;
            }
            if now <= stop + 1 {
                self.db.execute("UPDATE tracked SET why='' WHERE start=?1", [start])?;
                return Ok(start);
            }
        }
        self.db.execute("INSERT OR REPLACE INTO tracked(start,stop) VALUES(?1,?1)", [now])?;
        Ok(now)
    }

    pub fn keep_tracking(&self, start: i64, now: i64, why: &str) -> Result<()> {
        self.db
            .prepare_cached("INSERT INTO tracked VALUES(?1,?2,?3) ON CONFLICT(start) DO UPDATE SET stop=max(stop,excluded.stop), why=excluded.why")?
            .execute(params![start, now, why])?;
        Ok(())
    }

    /// Tracked periods that touch a range of minutes. None means the record starts later.
    pub fn tracked(&self, from: i64, to: i64) -> Result<Vec<(i64, i64)>> {
        let mut q = self.db.prepare_cached("SELECT start,stop FROM tracked WHERE stop>=?1 AND start<?2 ORDER BY start")?;
        let rows = q.query_map([from, to], |r| Ok((r.get(0)?, r.get(1)?)))?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    pub fn first_tracked(&self) -> Result<Option<i64>> {
        Ok(self.db.query_row("SELECT min(start) FROM tracked", [], |r| r.get(0))?)
    }

    pub fn note_zone(&self, minute: i64, off: i64) -> Result<()> {
        let last: Option<i64> =
            self.db.query_row("SELECT off FROM zone ORDER BY minute DESC LIMIT 1", [], |r| r.get(0)).optional()?;
        if last != Some(off) {
            self.db.execute("INSERT OR REPLACE INTO zone VALUES(?1,?2)", [minute, off])?;
        }
        Ok(())
    }

    // ------------------------------------------------ what the user told us

    pub fn add_away(&self, a: &Away) -> Result<()> {
        anyhow::ensure!(AWAY.contains(&a.kind.as_str()), "use one of: {}", AWAY.join(", "));
        anyhow::ensure!(a.end > a.start && a.end - a.start <= 86_400_000 && a.end <= now_ms() + 60_000, "that time range is not usable");
        self.db.execute("DELETE FROM away WHERE start_ms<?2 AND end_ms>?1", [a.start, a.end])?;
        self.db.execute("INSERT OR REPLACE INTO away VALUES(?1,?2,?3)", params![a.start, a.end, a.kind])?;
        Ok(())
    }

    pub fn aways(&self, from: i64, to: i64) -> Result<Vec<Away>> {
        let mut q = self.db.prepare_cached("SELECT start_ms,end_ms,kind FROM away WHERE end_ms>?1 AND start_ms<?2 ORDER BY 1")?;
        let rows = q.query_map([from, to], |r| Ok(Away { start: r.get(0)?, end: r.get(1)?, kind: r.get(2)? }))?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    pub fn add_sleep(&self, s: &Sleep) -> Result<()> {
        let min = (s.end - s.start) as f64 / 60_000.0;
        anyhow::ensure!((30.0..=1200.0).contains(&min) && s.asleep_min > 0.0 && s.asleep_min <= min + 1.0, "that sleep time is not usable");
        // One record per night: a new one replaces any it overlaps.
        self.db.execute("DELETE FROM sleep WHERE start_ms<?2 AND end_ms>?1", [s.start, s.end])?;
        self.db.execute("INSERT OR REPLACE INTO sleep VALUES(?1,?2,?3,?4)", params![s.end, s.start, s.asleep_min, s.source])?;
        Ok(())
    }

    pub fn sleeps(&self, from: i64, to: i64) -> Result<Vec<Sleep>> {
        let mut q = self.db.prepare_cached("SELECT start_ms,end_ms,asleep_min,source FROM sleep WHERE end_ms>=?1 AND end_ms<?2 ORDER BY 2")?;
        let rows = q.query_map([from, to], |r| Ok(Sleep { start: r.get(0)?, end: r.get(1)?, asleep_min: r.get(2)?, source: r.get(3)? }))?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// Blank stored titles that contain a word. Returns how many.
    pub fn clean_titles(&self, words: &[String]) -> Result<usize> {
        let words: Vec<String> = words.iter().map(|w| w.to_lowercase()).collect();
        let titles: Vec<String> = self
            .db
            .prepare("SELECT DISTINCT title FROM span WHERE title<>''")?
            .query_map([], |r| r.get(0))?
            .filter(|t: &rusqlite::Result<String>| t.as_ref().map_or(true, |t| has_word(t, &words)))
            .collect::<rusqlite::Result<_>>()?;
        let mut n = 0;
        for t in titles {
            n += self.db.execute("UPDATE span SET title='' WHERE title=?1", [t])?;
        }
        self.db.execute_batch("PRAGMA wal_checkpoint(TRUNCATE)")?;
        Ok(n)
    }

    pub fn get(&self, k: &str) -> Option<String> {
        self.db.query_row("SELECT v FROM kv WHERE k=?1", [k], |r| r.get(0)).optional().ok().flatten()
    }

    pub fn put(&self, k: &str, v: &str) -> Result<()> {
        self.db.execute("INSERT INTO kv VALUES(?1,?2) ON CONFLICT(k) DO UPDATE SET v=excluded.v", [k, v])?;
        Ok(())
    }

    /// Delete records in a time range. Settings stay.
    pub fn delete(&self, from: i64, to: i64) -> Result<()> {
        // A window that was open across midnight belongs partly to each day.
        self.db.execute("DELETE FROM span WHERE start_ms>=?1 AND end_ms<=?2", [from, to])?;
        self.db.execute("DELETE FROM span WHERE start_ms>=?1 AND start_ms<?2", [from, to])?;
        self.db.execute("UPDATE span SET end_ms=?1 WHERE start_ms<?1 AND end_ms>?1", [from])?;
        self.db.execute("DELETE FROM away WHERE start_ms>=?1 AND start_ms<?2", [from, to])?;
        self.db.execute("DELETE FROM sleep WHERE end_ms>=?1 AND end_ms<?2", [from, to])?;
        self.db.execute("DELETE FROM checkin WHERE ts>=?1 AND ts<?2", [from, to])?;
        self.db.execute("DELETE FROM reaction WHERE ts>=?1 AND ts<?2", [from, to])?;
        let (a, b) = (from.div_euclid(60_000), to.div_euclid(60_000));
        self.db.execute("DELETE FROM minute WHERE minute>=?1 AND minute<?2", [a, b])?;
        self.db.execute("DELETE FROM app_minute WHERE minute>=?1 AND minute<?2", [a, b])?;
        self.db.execute("DELETE FROM tracked WHERE start>=?1 AND stop<?2", [a, b])?;
        self.db.execute_batch("PRAGMA wal_checkpoint(TRUNCATE)")?;
        Ok(())
    }
}

#[derive(PartialEq, Debug)]
enum Header {
    Missing,
    Plain,
    Encrypted,
}

fn header(path: &Path) -> Result<Header> {
    use std::io::Read;
    let mut b = Vec::new();
    match std::fs::File::open(path) {
        Ok(f) => f.take(16).read_to_end(&mut b)?,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Header::Missing),
        Err(e) => return Err(e.into()),
    };
    Ok(match b.as_slice() {
        [] => Header::Missing,
        b if b == b"SQLite format 3\0" => Header::Plain,
        _ => Header::Encrypted,
    })
}

/// Turn a data file from version 0.1 into an encrypted one. The old file is only
/// replaced after every table in the copy has the same number of rows.
#[cfg(windows)]
fn encrypt(path: &Path, key: &str) -> Result<()> {
    let new = path.with_extension("new");
    let _ = std::fs::remove_file(&new);
    {
        let db = Connection::open(path)?;
        db.execute_batch("PRAGMA locking_mode=EXCLUSIVE; PRAGMA journal_mode=DELETE; BEGIN EXCLUSIVE; COMMIT;")?;
        db.execute(&format!("ATTACH DATABASE ?1 AS safe KEY \"x'{key}'\""), [new.to_string_lossy()])?;
        db.query_row("SELECT sqlcipher_export('safe')", [], |_| Ok(()))?;
        let tables: Vec<String> = db
            .prepare("SELECT name FROM main.sqlite_master WHERE type='table' AND name NOT LIKE 'sqlite_%'")?
            .query_map([], |r| r.get(0))?
            .collect::<rusqlite::Result<_>>()?;
        for t in tables {
            let n = |d: &str| db.query_row(&format!("SELECT count(*) FROM {d}.\"{t}\""), [], |r| r.get::<_, i64>(0));
            anyhow::ensure!(n("main")? == n("safe")?, "the copy of {t} is not complete");
        }
        db.execute_batch("DETACH DATABASE safe")?;
    }
    std::fs::rename(&new, path)?;
    for ext in ["db-wal", "db-shm"] {
        let _ = std::fs::remove_file(path.with_extension(ext));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(windows)]
    #[test]
    fn the_data_file_is_encrypted_and_old_ones_are_converted() {
        let dir = std::env::temp_dir().join(format!("nt-test-{}-{}", std::process::id(), now_ms()));
        std::fs::create_dir_all(&dir).unwrap();
        {
            let old = Store::init(Connection::open(dir.join("data.db")).unwrap()).unwrap();
            old.start_span(1, "Editor", "my secret title").unwrap();
        }
        let plain = |d: &Path| {
            let b = std::fs::read(d.join("data.db")).unwrap();
            b.windows(9).any(|w| w == b"my secret")
        };
        assert_eq!(header(&dir.join("data.db")).unwrap(), Header::Plain);
        for _ in 0..2 {
            let s = Store::open_in(&dir).unwrap();
            let t: String = s.db.query_row("SELECT title FROM span", [], |r| r.get(0)).unwrap();
            assert_eq!(t, "my secret title");
        }
        assert_eq!(header(&dir.join("data.db")).unwrap(), Header::Encrypted);
        assert!(!plain(&dir));
        // A lost key is reported, never replaced by a new one.
        let key = crate::crypto::load_key(&dir, false).unwrap();
        std::fs::remove_file(dir.join("data.key")).unwrap();
        assert!(Store::open_in(&dir).is_err());
        assert!(!dir.join("data.key").exists());
        crate::crypto::restore_key(&dir, &"00".repeat(32)).unwrap();
        assert!(Store::open_in(&dir).is_err());
        crate::crypto::restore_key(&dir, &key).unwrap();
        assert!(Store::open_in(&dir).is_ok());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn time_off_is_told_apart_from_time_away() {
        let s = Store::memory();
        let a = s.begin_tracking(100, None).unwrap();
        s.keep_tracking(a, 200, "").unwrap();
        // The computer was turned off at 200 and the user signed in at 700.
        let b = s.begin_tracking(702, Some(700)).unwrap();
        assert_eq!(s.tracked(0, 9999).unwrap(), vec![(100, 700), (702, 702)]);
        // Stopped by hand: the next gap is unknown, even after a new sign-in.
        s.keep_tracking(b, 800, "stopped").unwrap();
        s.begin_tracking(1500, Some(1490)).unwrap();
        assert_eq!(s.tracked(0, 9999).unwrap()[1], (702, 800));
    }

    #[test]
    fn unwanted_titles_are_cleaned() {
        let s = Store::memory();
        s.start_span(1, "Chrome", "My Bank - Accounts").unwrap();
        s.start_span(2, "Chrome", "News").unwrap();
        assert_eq!(s.clean_titles(&["BANK".into()]).unwrap(), 1);
        let left: i64 = s.db.query_row("SELECT count(*) FROM span WHERE title<>''", [], |r| r.get(0)).unwrap();
        assert_eq!(left, 1);
    }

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
