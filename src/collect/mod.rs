//! Collectors: input rhythm, windows, sound, microphone and camera use.

use crate::rhythm::Keyboard;
use crate::store::{AppUse, Settings, Store};
use crate::tally::Tally;
use std::collections::HashMap;
use std::sync::{Arc, Mutex, atomic::AtomicBool};

#[cfg(windows)]
pub mod camera;
#[cfg(windows)]
mod windows;
#[cfg(windows)]
pub use windows::start;

#[cfg(not(windows))]
pub fn start(_: Arc<Shared>) -> anyhow::Result<()> {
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
        })
    }
}

/// Longest time a session survives without input before it counts as away.
pub const IDLE_S: f64 = 60.0;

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
}

impl Recorder {
    /// `dt` is seconds since the previous look. Returns the state.
    pub fn look(&mut self, s: &Store, tally: &Mutex<Tally>, now: i64, dt: f64, l: &Look, passive: bool) -> &'static str {
        self.roll(s, tally, now);
        let state = match () {
            _ if l.app.is_empty() => "away",
            _ if l.idle_s < IDLE_S => "active",
            _ if passive => "passive",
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

        match &mut self.span {
            Some((_, end, app, title)) if *app == l.app && *title == l.title => *end = now,
            _ => {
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
        let t = std::mem::take(&mut *tally.lock().unwrap());
        if self.minute == 0 {
            return;
        }
        let write = || -> anyhow::Result<()> {
            let tx = s.db.unchecked_transaction()?;
            s.add_minute(self.minute, &t)?;
            for (app, u) in &self.apps {
                s.add_app(self.minute, app, u)?;
            }
            if let Some((id, end, ..)) = &self.span {
                s.end_span(*id, *end)?;
            }
            Ok(tx.commit()?)
        };
        if let Err(e) = write() {
            eprintln!("could not save: {e:#}");
        }
        self.apps.clear();
    }

    /// Stop recording, for example on pause or after the computer slept.
    pub fn stop(&mut self, s: &Store, tally: &Mutex<Tally>) {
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
            assert_eq!(r.look(&s, &t, t0 + i * 1000, 1.0, &l, false), "active");
            if i % 5 == 0 {
                r.around(&["Editor".into(), "Chrome".into()], &["Spotify".into()], 5.0, &t);
            }
        }
        assert_eq!(r.look(&s, &t, t0 + 90_000, 1.0, &look("Chrome", "b", 90.0), false), "away");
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
    fn titles_are_cleaned() {
        assert_eq!(clean_title("(3) Inbox - Google Chrome", "Google Chrome"), "Inbox");
        assert_eq!(clean_title("● main.rs - Visual Studio Code", "Visual Studio Code"), "main.rs");
        assert_eq!(clean_title("Bank - InPrivate - Edge", "Edge"), "");
        assert_eq!(clean_title("(draft) plan", "Word"), "(draft) plan");
    }
}
