//! Collectors: input rhythm, windows, sound, microphone and camera use.

use crate::rhythm::Keyboard;
use crate::store::{AppUse, Settings, Store};
use crate::tally::Tally;
use crate::zone;
use std::collections::HashMap;
use std::sync::{Arc, Mutex, atomic::{AtomicBool, AtomicIsize}};

pub mod remind;

#[cfg(windows)]
pub mod camera;
#[cfg(windows)]
mod windows;
#[cfg(windows)]
pub use windows::{start, try_nudge};

#[cfg(not(windows))]
pub fn start(_: Arc<Shared>) -> anyhow::Result<Vec<std::thread::JoinHandle<()>>> {
    anyhow::bail!("tracking works on Windows only for now")
}

/// What is happening right now, for status requests.
#[derive(Default, Clone, serde::Serialize)]
pub struct Now {
    /// "active", "passive" (watching or in a call), "away" or "paused"
    pub state: &'static str,
    pub app: String,
    pub title: String,
    pub visible: Vec<String>,
    pub sound: Vec<String>,
    pub mic: bool,
    pub camera: bool,
}

pub struct Shared {
    pub store: Mutex<Store>,
    pub settings: Mutex<Settings>,
    pub tally: Mutex<Tally>,
    pub now: Mutex<Now>,
    /// The camera sees someone, so sitting still is reading, not away.
    pub present: AtomicBool,
    pub stop: AtomicBool,
    /// Windows is signing out or shutting down.
    pub closing: AtomicBool,
    /// Everything counted so far is in the file.
    pub saved: AtomicBool,
    /// Records were deleted: drop what is in memory too.
    pub forget: AtomicBool,
    pub display_on: AtomicBool,
    pub reminder: Mutex<remind::Reminder>,
    pub nudge: Mutex<Option<remind::Nudge>>,
    /// The hidden window that shows reminders.
    pub window: AtomicIsize,
}

impl Shared {
    pub fn new(store: Store) -> Arc<Self> {
        let settings = store.settings();
        Arc::new(Self {
            store: Mutex::new(store),
            settings: Mutex::new(settings),
            tally: Mutex::default(),
            now: Mutex::default(),
            present: AtomicBool::new(false),
            stop: AtomicBool::new(false),
            closing: AtomicBool::new(false),
            saved: AtomicBool::new(false),
            forget: AtomicBool::new(false),
            display_on: AtomicBool::new(true),
            reminder: Mutex::default(),
            nudge: Mutex::default(),
            window: AtomicIsize::new(0),
        })
    }
}

/// Longest time a session survives without input before it counts as away.
pub const IDLE_S: f64 = 60.0;

/// How long sitting still can count as watching, in seconds.
pub fn watch_limit(display_on: bool, seen: bool, front_sound: bool, mic: bool) -> f64 {
    match () {
        _ if !display_on => 0.0,
        _ if seen => f64::INFINITY, // the camera sees someone there
        _ if front_sound => 3.0 * 3600.0, // a long film or call
        _ if mic => 45.0 * 60.0, // an app may just have left it open
        _ => 0.0,
    }
}

/// One look at the desktop.
#[derive(Default, Clone)]
pub struct Look {
    pub app: String,
    pub title: String,
    pub idle_s: f64,
}

/// Turns looks at the desktop into spans and per-minute rows.
#[derive(Default)]
pub struct Recorder {
    minute: i64,
    apps: HashMap<String, AppUse>,
    span: Option<(i64, i64, String, String)>, // id, end, app, title
    last_app: String,
    last_title: String,
    day: i64,
    /// Start of the tracked period we are in.
    period: Option<i64>,
}

impl Recorder {
    /// `dt` is seconds since the previous look. `watch` is how long sitting still
    /// may count as watching, in seconds. Returns the state.
    pub fn look(&mut self, s: &Store, tally: &Mutex<Tally>, now: i64, dt: f64, l: &Look, watch: f64) -> &'static str {
        self.roll(s, tally, now);
        let state = match () {
            _ if l.app.is_empty() => "away",
            _ if l.idle_s < IDLE_S => "active",
            _ if l.idle_s < watch => "passive",
            _ => "away",
        };
        if state == "away" {
            self.close_span(s);
            self.last_app.clear();
            return state;
        }
        {
            let mut t = tally.lock().unwrap();
            if state == "active" { t.active_s += dt } else { t.passive_s += dt }
            if !self.last_app.is_empty() {
                if self.last_app != l.app {
                    t.switches += 1.0;
                } else if self.last_title != l.title && crate::category::is_browser(&l.app) {
                    t.tabs += 1.0;
                }
            }
        }
        self.last_app.clone_from(&l.app);
        self.last_title.clone_from(&l.title);
        self.apps.entry(l.app.clone()).or_default().focus_s += dt;

        let minute = now.div_euclid(60_000);
        let day = (minute + zone::system(now)).div_euclid(1440);
        let same_day = std::mem::replace(&mut self.day, day) == day;
        match &mut self.span {
            Some((_, end, app, title)) if same_day && *app == l.app && *title == l.title => *end = now,
            open => {
                // At midnight the same window goes on in a new record.
                if let Some((_, end, app, title)) = open
                    && !same_day && *app == l.app && *title == l.title
                {
                    *end = now;
                }
                self.close_span(s);
                if let Ok(id) = s.start_span(now, &l.app, &l.title) {
                    self.span = Some((id, now, l.app.clone(), l.title.clone()));
                }
            }
        }
        state
    }

    /// Everything on screen and everything making sound, seen every `secs` seconds.
    pub fn around(&mut self, visible: &[String], sound: &[String], secs: f64, tally: &Mutex<Tally>) {
        for a in visible {
            self.apps.entry(a.clone()).or_default().visible_s += secs;
        }
        for a in sound {
            self.apps.entry(a.clone()).or_default().audio_s += secs;
        }
        let extra = sound.iter().filter(|a| !visible.contains(a)).count();
        if visible.len() + extra > 1 {
            tally.lock().unwrap().multi_s += secs;
        }
    }

    fn close_span(&mut self, s: &Store) {
        if let Some((id, end, ..)) = self.span.take() {
            let _ = s.end_span(id, end);
        }
    }

    fn roll(&mut self, s: &Store, tally: &Mutex<Tally>, now: i64) {
        let m = now.div_euclid(60_000);
        if m != self.minute {
            self.flush(s, tally);
            self.minute = m;
        }
    }

    /// Write totals so far. Rows add up, so this can run at any time.
    pub fn flush(&mut self, s: &Store, tally: &Mutex<Tally>) {
        let mut t = std::mem::take(&mut *tally.lock().unwrap());
        if self.minute == 0 {
            return;
        }
        let period = self.period;
        let write = || -> anyhow::Result<()> {
            let tx = s.db.unchecked_transaction()?;
            s.add_minute(self.minute, &t)?;
            for (app, u) in &self.apps {
                s.add_app(self.minute, app, u)?;
            }
            if let Some((id, end, ..)) = &self.span {
                s.end_span(*id, *end)?;
            }
            if let Some(p) = period {
                s.keep_tracking(p, self.minute + 1, "")?;
            }
            Ok(tx.commit()?)
        };
        match write() {
            Ok(()) => self.apps.clear(),
            Err(e) => {
                // Keep it and try again with the next save.
                eprintln!("could not save, will try again: {e:#}");
                let mut now = tally.lock().unwrap();
                t.add(&now);
                *now = t;
            }
        }
    }

    /// Tracking begins or goes on after a pause.
    pub fn begin(&mut self, s: &Store, now: i64, awake: Option<i64>) {
        if self.period.is_none() {
            let m = now.div_euclid(60_000);
            let r = s.note_zone(m, zone::system(now)).and_then(|_| s.begin_tracking(m, awake));
            self.period = r.map_err(|e| eprintln!("could not note the start: {e:#}")).ok();
        }
    }

    /// Tracking ends. `why` is empty when Windows itself is closing.
    pub fn end(&mut self, s: &Store, tally: &Mutex<Tally>, now: i64, why: &str) {
        self.stop(s, tally);
        if let Some(p) = self.period.take() {
            let _ = s.keep_tracking(p, now.div_euclid(60_000), why);
        }
    }

    /// The user deleted records. Start again as if nothing was seen.
    pub fn forget(&mut self, tally: &Mutex<Tally>, now: i64) {
        *tally.lock().unwrap() = Tally::default();
        *self = Self { minute: now.div_euclid(60_000), ..Default::default() };
    }

    /// Save and close what is open, for example after the computer slept.
    fn stop(&mut self, s: &Store, tally: &Mutex<Tally>) {
        self.flush(s, tally);
        self.close_span(s);
        self.last_app.clear();
    }
}

/// Remove counters and spinners that change on their own, and the app's own name.
pub fn clean_title(title: &str, app: &str) -> String {
    let private = ["InPrivate", "Incognito", "Private Browsing"];
    if private.iter().any(|p| title.contains(p)) {
        return String::new();
    }
    let mut t = title.trim_start_matches(|c: char| !c.is_alphanumeric() && !"([\"'/#@.".contains(c));
    if let Some(rest) = t.strip_prefix('(').and_then(|r| r.split_once(") "))
        && rest.0.chars().all(|c| c.is_ascii_digit() || c == '+') {
            t = rest.1;
        }
    let t = t.strip_suffix(app).map(|t| t.trim_end_matches([' ', '-', '—', '|'])).unwrap_or(t);
    t.chars().filter(|c| *c != '\u{200b}').take(300).collect()
}

pub(crate) type SharedKeyboard = Mutex<Keyboard>;

#[cfg(test)]
mod tests {
    use super::*;

    fn look(app: &str, title: &str, idle: f64) -> Look {
        Look { app: app.into(), title: title.into(), idle_s: idle }
    }

    #[test]
    fn records_focus_switches_and_multitasking() {
        let (s, t, mut r) = (Store::memory(), Mutex::new(Tally::default()), Recorder::default());
        let t0 = 1_800_000_000_000;
        for i in 0..90 {
            let l = if i < 40 { look("Editor", "a", 0.0) } else { look("Chrome", "b", 0.0) };
            assert_eq!(r.look(&s, &t, t0 + i * 1000, 1.0, &l, 0.0), "active");
            if i % 5 == 0 {
                r.around(&["Editor".into(), "Chrome".into()], &["Spotify".into()], 5.0, &t);
            }
        }
        assert_eq!(r.look(&s, &t, t0 + 90_000, 1.0, &look("Chrome", "b", 90.0), 0.0), "away");
        r.stop(&s, &t);
        let one = |q: &str| s.db.query_row(q, [], |r| r.get::<_, f64>(0)).unwrap();
        assert_eq!(one("SELECT sum(active_s) FROM minute"), 90.0);
        assert_eq!(one("SELECT sum(switches) FROM minute"), 1.0);
        assert_eq!(one("SELECT sum(multi_s) FROM minute"), 90.0);
        assert_eq!(one("SELECT sum(focus_s) FROM app_minute WHERE app='Editor'"), 40.0);
        assert_eq!(one("SELECT sum(audio_s) FROM app_minute WHERE app='Spotify'"), 90.0);
        assert_eq!(one("SELECT count(*) FROM span"), 2.0);
        assert_eq!(one("SELECT end_ms-start_ms FROM span WHERE app='Chrome'"), 49_000.0);
    }

    #[test]
    fn watching_has_a_limit() {
        let (s, t, mut r) = (Store::memory(), Mutex::new(Tally::default()), Recorder::default());
        let mic = watch_limit(true, false, false, true);
        assert_eq!(r.look(&s, &t, 1_800_000_000_000, 1.0, &look("Meet", "", 600.0), mic), "passive");
        assert_eq!(r.look(&s, &t, 1_800_000_001_000, 1.0, &look("Meet", "", 3600.0), mic), "away");
        assert!(watch_limit(true, false, true, false) > mic);
        assert_eq!(watch_limit(false, true, true, true), 0.0); // the screen is off
    }

    #[test]
    fn a_window_open_at_midnight_is_split() {
        let (s, t, mut r) = (Store::memory(), Mutex::new(Tally::default()), Recorder::default());
        let day = 20_000 * 86_400_000 - zone::system(20_000 * 86_400_000) * 60_000;
        for i in -5..5 {
            r.look(&s, &t, day + i * 1000, 1.0, &look("Film", "x", 0.0), 0.0);
        }
        r.stop(&s, &t);
        let v: Vec<(i64, i64)> = s.db.prepare("SELECT start_ms,end_ms FROM span ORDER BY 1").unwrap()
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?))).unwrap().map(|r| r.unwrap()).collect();
        assert_eq!(v, vec![(day - 5000, day), (day, day + 4000)]);
        let sw: f64 = s.db.query_row("SELECT sum(switches) FROM minute", [], |r| r.get(0)).unwrap();
        assert_eq!(sw, 0.0);
    }

    #[test]
    fn a_failed_save_is_kept() {
        let (s, t, mut r) = (Store::memory(), Mutex::new(Tally::default()), Recorder::default());
        r.look(&s, &t, 1_800_000_000_000, 7.0, &look("A", "", 0.0), 0.0);
        s.db.execute_batch("PRAGMA query_only=ON").unwrap();
        r.flush(&s, &t);
        s.db.execute_batch("PRAGMA query_only=OFF").unwrap();
        r.flush(&s, &t);
        let one = |q: &str| s.db.query_row(q, [], |r| r.get::<_, f64>(0)).unwrap();
        assert_eq!((one("SELECT sum(active_s) FROM minute"), one("SELECT sum(focus_s) FROM app_minute")), (7.0, 7.0));
    }

    #[test]
    fn deleted_records_do_not_come_back() {
        let (s, t, mut r) = (Store::memory(), Mutex::new(Tally::default()), Recorder::default());
        r.look(&s, &t, 1_800_000_000_000, 5.0, &look("A", "x", 0.0), 0.0);
        s.delete(0, i64::MAX).unwrap();
        r.forget(&t, 1_800_000_000_500);
        r.look(&s, &t, 1_800_000_001_000, 1.0, &look("A", "x", 0.0), 0.0);
        r.stop(&s, &t);
        let one = |q: &str| s.db.query_row(q, [], |r| r.get::<_, f64>(0)).unwrap();
        assert_eq!((one("SELECT sum(active_s) FROM minute"), one("SELECT count(*) FROM span")), (1.0, 1.0));
    }

    #[test]
    fn titles_are_cleaned() {
        assert_eq!(clean_title("(3) Inbox - Google Chrome", "Google Chrome"), "Inbox");
        assert_eq!(clean_title("● main.rs - Visual Studio Code", "Visual Studio Code"), "main.rs");
        assert_eq!(clean_title("Bank - InPrivate - Edge", "Edge"), "");
        assert_eq!(clean_title("(draft) plan", "Word"), "(draft) plan");
    }
}
