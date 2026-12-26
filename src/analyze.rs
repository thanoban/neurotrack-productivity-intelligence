//! Turns stored totals into readings. Runs only when asked; SQLite does the summing.
//!
//! Every reading compares a person with their own last 28 days. 50 is usual and
//! higher means more pressure on that area. The weights are reasoned starting
//! points, not validated ones. See docs/RESEARCH.md.

use crate::category;
use crate::store::{Checkin, Reaction, Store, now_ms};
use crate::tally::Tally;
use anyhow::Result;
use jiff::{civil::Date, tz::TimeZone};
use serde::Serialize;
use std::collections::{BTreeMap, BTreeSet, HashMap};

const BASE_DAYS: i64 = 28;
const MIN_DAYS: usize = 3;
const MIN_HOURS: usize = 12;
const LAP_GAP: i64 = 5; // minutes away that end a lap
const NIGHT_GAP: i64 = 180; // minutes away that can be a night
const EPOCH: Date = jiff::civil::date(1970, 1, 1);

// ---------------------------------------------------------------- local days

/// Minutes to add to UTC for local time, at a moment.
fn offset(ms: i64) -> i64 {
    let ts = jiff::Timestamp::from_millisecond(ms).unwrap_or(jiff::Timestamp::UNIX_EPOCH);
    TimeZone::system().to_offset(ts).seconds() as i64 / 60
}

pub fn day_of(ms: i64) -> i64 {
    (ms.div_euclid(60_000) + offset(ms)).div_euclid(1440)
}

pub fn date_of(day: i64) -> Date {
    EPOCH.checked_add(jiff::Span::new().days(day)).unwrap_or(EPOCH)
}

pub fn parse_day(s: &str) -> Result<i64> {
    let today = day_of(now_ms());
    Ok(match s {
        "" | "today" => today,
        "yesterday" => today - 1,
        _ => {
            let d: Date = s.parse().map_err(|_| anyhow::anyhow!("use a date like 2026-01-31, today or yesterday"))?;
            let day = EPOCH.until(d)?.get_days() as i64;
            anyhow::ensure!((0..=today + 1).contains(&day), "that date is out of range");
            day
        }
    })
}

/// First and last UTC millisecond of a local day.
pub fn day_range(day: i64) -> (i64, i64) {
    let start = |d: i64| {
        let guess = d * 1440 * 60_000;
        guess - offset(guess - offset(guess) * 60_000) * 60_000
    };
    (start(day), start(day + 1))
}

fn clock(minute_of_day: i64) -> String {
    format!("{:02}:{:02}", minute_of_day / 60, minute_of_day % 60)
}

// ---------------------------------------------------------------- history

struct Hour {
    day: i64,
    hour: i64,
    t: Tally,
}

#[derive(Default, Clone)]
struct Day {
    t: Tally,
    first: i64,
    last: i64,
    late: i64,
    laps: Vec<(i64, i64, i64)>, // start, end, used minutes
    night: Option<i64>,
    steady: Option<f64>,
    longest: (i64, i64, String), // start, minutes, apps
    media_s: f64,
    focus_s: f64,
}

struct History {
    hours: Vec<Hour>,
    days: BTreeMap<i64, Day>,
}

fn sums() -> String {
    Tally::COLS.iter().map(|c| format!("sum({c})")).collect::<Vec<_>>().join(",")
}

impl History {
    fn load(s: &Store, from: i64, to: i64) -> Result<Self> {
        let off = offset(day_range(to).0 + 43_200_000);
        let (a, b) = (from * 1440 - off, (to + 1) * 1440 - off);
        let mut days: BTreeMap<i64, Day> = BTreeMap::new();

        let mut q = s.db.prepare(&format!(
            "SELECT (minute+?3)/60, {} FROM minute WHERE minute>=?1 AND minute<?2 GROUP BY 1 ORDER BY 1",
            sums()
        ))?;
        let mut hours = Vec::new();
        let mut rows = q.query([a, b, off])?;
        while let Some(r) = rows.next()? {
            let h: i64 = r.get(0)?;
            let v = (1..=Tally::COLS.len()).map(|i| r.get(i)).collect::<rusqlite::Result<Vec<f64>>>()?;
            let t = Tally::from_values(&v);
            let d = days.entry(h.div_euclid(24)).or_default();
            let sum: Vec<f64> = d.t.values().iter().zip(&v).map(|(x, y)| x + y).collect();
            d.t = Tally::from_values(&sum);
            hours.push(Hour { day: h.div_euclid(24), hour: h.rem_euclid(24), t });
        }

        // Minute by minute: laps, first and last use, nights. Rows are streamed.
        let mut q = s.db.prepare(
            "SELECT minute+?3 FROM minute WHERE minute>=?1 AND minute<?2 AND active_s+passive_s>=10 ORDER BY 1",
        )?;
        let mut rows = q.query([a, b, off])?;
        let mut prev: Option<i64> = None;
        while let Some(r) = rows.next()? {
            let m: i64 = r.get(0)?;
            let (day, at) = (m.div_euclid(1440), m.rem_euclid(1440));
            let gap = prev.map(|p| m - p - 1);
            let d = days.entry(day).or_default();
            if d.laps.is_empty() {
                d.first = at;
            }
            d.last = at;
            if !(300..1380).contains(&at) {
                d.late += 1;
            }
            match d.laps.last_mut() {
                Some(l) if gap.unwrap_or(0) < LAP_GAP => {
                    l.1 = at + 1;
                    l.2 += 1;
                }
                _ => d.laps.push((at, at + 1, 1)),
            }
            // A night is a long gap that ends before 14:00.
            if let Some(g) = gap.filter(|g| (NIGHT_GAP..=16 * 60).contains(g) && at < 840) {
                d.night = Some(d.night.unwrap_or(0).max(g));
            }
            prev = Some(m);
        }

        let mut q = s.db.prepare(
            "SELECT (minute+?3)/5, app, sum(focus_s) FROM app_minute
             WHERE minute>=?1 AND minute<?2 AND focus_s>0 GROUP BY 1,2 ORDER BY 1, 3 DESC",
        )?;
        let mut rows = q.query([a, b, off])?;
        let mut blocks = Blocks::default();
        while let Some(r) = rows.next()? {
            blocks.push(r.get(0)?, r.get(1)?, r.get(2)?, &mut days);
        }
        blocks.close_day(&mut days);
        for (idx, d) in days.iter_mut() {
            d.steady = blocks.score(*idx, &d.t);
        }

        // Time in each kind of activity needs titles, so it comes from spans.
        let own = s.settings().categories;
        let mut q = s.db.prepare("SELECT start_ms, end_ms, app, title FROM span WHERE start_ms>=?1 AND start_ms<?2")?;
        let mut rows = q.query([a * 60_000, b * 60_000])?;
        while let Some(r) = rows.next()? {
            let (st, en): (i64, i64) = (r.get(0)?, r.get(1)?);
            let day = (st.div_euclid(60_000) + off).div_euclid(1440);
            let secs = (en - st) as f64 / 1000.0;
            let app: String = r.get(2)?;
            let title: String = r.get(3)?;
            let d = days.entry(day).or_default();
            d.focus_s += secs;
            if category::of(&app, &title, &own) == "Media and social" {
                d.media_s += secs;
            }
        }
        Ok(Self { hours, days })
    }
}

/// Five-minute blocks. A block is settled when one or two apps fill it, so moving
/// between an editor and its documentation counts as one task.
#[derive(Default)]
struct Blocks {
    at: i64,
    apps: Vec<(String, f64)>,
    run: (i64, i64, Vec<String>), // first block, blocks, apps in the last one
    totals: HashMap<i64, (f64, f64)>, // day: settled, all
    best: HashMap<i64, (i64, i64, String)>,
}

impl Blocks {
    fn push(&mut self, block: i64, app: String, secs: f64, days: &mut BTreeMap<i64, Day>) {
        if block != self.at {
            self.close(block);
            if block.div_euclid(288) != self.at.div_euclid(288) {
                self.close_day(days);
            }
            self.at = block;
        }
        self.apps.push((app, secs));
    }

    fn close(&mut self, next: i64) {
        let apps = std::mem::take(&mut self.apps);
        let all: f64 = apps.iter().map(|a| a.1).sum();
        let top: f64 = apps.iter().take(2).map(|a| a.1).sum();
        let day = self.at.div_euclid(288);
        let settled = all >= 150.0 && top / all >= 0.8;
        let t = self.totals.entry(day).or_default();
        t.1 += all;
        if settled {
            t.0 += all;
            let names: Vec<String> = apps.into_iter().take(2).filter(|a| a.1 / all >= 0.15).map(|a| a.0).collect();
            let joins = self.run.1 > 0 && names.iter().any(|n| self.run.2.contains(n));
            if !joins {
                self.run = (self.at, 0, Vec::new());
            }
            self.run.1 += 1;
            self.run.2 = names;
            let b = self.best.entry(day).or_default();
            if self.run.1 * 5 > b.1 {
                *b = (self.run.0.rem_euclid(288) * 5, self.run.1 * 5, self.run.2.join(" and "));
            }
        }
        if !settled || next != self.at + 1 {
            self.run = Default::default();
        }
    }

    fn close_day(&mut self, days: &mut BTreeMap<i64, Day>) {
        if !self.apps.is_empty() {
            self.close(i64::MAX);
        }
        self.run = Default::default();
        for (day, b) in self.best.drain() {
            days.entry(day).or_default().longest = b;
        }
    }

    /// 0 to 100: how much time was settled, and how rarely the app changed.
    fn score(&self, day: i64, t: &Tally) -> Option<f64> {
        let (settled, all) = *self.totals.get(&day)?;
        let mins = (t.active_s + t.passive_s) / 60.0;
        (mins >= 15.0 && all > 0.0)
            .then(|| 100.0 * (0.6 * settled / all + 0.4 * (-(t.switches / mins) / 2.0).exp()))
    }
}

// ---------------------------------------------------------------- signals

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
enum Sig {
    Switches, Media, Gap, Corrections, Hold, Eyes, Reaction, Speed, Direct, Rhythm,
    Steady, LapLen, Active, Night, Start, Late, Breaks,
}
use Sig::*;

impl Sig {
    fn text(self) -> (&'static str, &'static str) {
        match self {
            Switches => ("App switches", "per hour"),
            Media => ("Time in media and social", "%"),
            Gap => ("Gap between keys", "ms"),
            Corrections => ("Corrections while typing", "%"),
            Hold => ("Key hold time", "ms"),
            Eyes => ("Eyes closed", "%"),
            Reaction => ("Reaction time", "ms"),
            Speed => ("Pointer speed", "px/s"),
            Direct => ("Pointer directness", "%"),
            Rhythm => ("Uneven typing", "%"),
            Steady => ("Steadiness", "of 100"),
            LapLen => ("Average lap", "min"),
            Active => ("Time at the computer", "min"),
            Night => ("Longest night gap", "min"),
            Start => ("Start time away from usual", "min"),
            Late => ("Use between 23:00 and 05:00", "min"),
            Breaks => ("Breaks per 3 hours", ""),
        }
    }
}

/// Signals with enough data in one hour to mean something.
fn hourly(t: &Tally) -> Vec<(Sig, f64)> {
    let mut v = Vec::new();
    let mut put = |ok: bool, s: Sig, x: f64| if ok && x.is_finite() { v.push((s, x)) };
    put(t.active_s >= 600.0, Switches, t.switches / (t.active_s / 3600.0));
    put(t.keys >= 150.0, Corrections, 100.0 * t.corrections / t.keys);
    let gap = t.gap_ms / t.gap_n;
    put(t.gap_n >= 100.0, Gap, gap);
    put(t.gap_n >= 100.0, Rhythm, 100.0 * (t.gap_sq / t.gap_n - gap * gap).max(0.0).sqrt() / gap);
    put(t.hold_n >= 100.0, Hold, t.hold_ms / t.hold_n);
    put(t.mouse_moves >= 30.0, Speed, 1000.0 * t.mouse_path / t.mouse_ms);
    put(t.mouse_moves >= 30.0, Direct, 100.0 * t.mouse_straight / t.mouse_path);
    put(t.face_s >= 120.0 && t.closed_ms > 0.0, Eyes, t.closed_ms / t.face_s / 10.0);
    v
}

fn daily(d: &Day) -> Vec<(Sig, f64)> {
    let used = (d.t.active_s + d.t.passive_s) / 60.0;
    let mut v = vec![(Active, used), (Late, d.late as f64)];
    if used >= 60.0 {
        v.extend(d.steady.map(|s| (Steady, s)));
        v.push((LapLen, used / d.laps.len().max(1) as f64));
        v.push((Breaks, breaks(d).len() as f64 / (used / 180.0)));
        if d.focus_s > 0.0 {
            v.push((Media, 100.0 * d.media_s / d.focus_s));
        }
    }
    v.extend(d.night.map(|n| (Night, n as f64)));
    v
}

fn breaks(d: &Day) -> Vec<i64> {
    d.laps.windows(2).map(|w| w[1].0 - w[0].1).filter(|g| *g < NIGHT_GAP).collect()
}

fn median(v: &mut [f64]) -> f64 {
    if v.is_empty() {
        return f64::NAN;
    }
    v.sort_by(f64::total_cmp);
    let m = v.len() / 2;
    if v.len() % 2 == 1 { v[m] } else { (v[m - 1] + v[m]) / 2.0 }
}

/// How far a value is from usual, in usual spreads, limited to 3 either way.
fn compare(now: f64, past: &[f64]) -> (f64, f64) {
    let mut p = past.to_vec();
    let mid = median(&mut p);
    let mut off: Vec<f64> = p.iter().map(|x| (x - mid).abs()).collect();
    let spread = (1.4826 * median(&mut off)).max(0.08 * mid.abs()).max(1.0);
    (mid, ((now - mid) / spread).clamp(-3.0, 3.0))
}

// ---------------------------------------------------------------- readings

#[derive(Serialize, Clone)]
pub struct Signal {
    pub name: &'static str,
    pub unit: &'static str,
    pub now: f64,
    pub usual: f64,
    /// Above 0 adds pressure, below 0 eases it. In usual spreads.
    pub push: f64,
}

#[derive(Serialize, Clone)]
pub struct Area {
    pub id: &'static str,
    pub name: &'static str,
    /// 0 to 100. 50 is usual, higher is more pressure. None means not enough data.
    pub pressure: Option<f64>,
    pub level: &'static str,
    pub signals: Vec<Signal>,
    pub try_this: &'static str,
}

#[derive(Serialize, Clone, Default)]
pub struct Readings {
    /// 0 to 100. 50 is usual, higher is stronger.
    pub mental_strength: Option<f64>,
    pub areas: Vec<Area>,
    /// Areas under clearly more pressure than usual, worst first.
    pub weak_points: Vec<&'static str>,
    pub days_learned: usize,
    pub days_needed: usize,
}

type Recipe = (&'static str, &'static str, &'static [(Sig, f64)], &'static str);
const AREAS: [Recipe; 6] = [
    ("attention", "Attention", &[(Switches, 1.0), (Steady, -1.0), (Media, 0.5)],
     "Close what you do not need and give one task 25 minutes."),
    ("tiredness", "Mental tiredness", &[(Gap, 1.0), (Corrections, 0.7), (Hold, 0.5), (Eyes, 1.0), (Reaction, 1.0)],
     "Take a real break of 10 minutes or more, away from the screen."),
    ("stress", "Stress", &[(Speed, 0.5), (Direct, -0.7), (Rhythm, 0.4), (Corrections, 0.4)],
     "Pause for two minutes and breathe slowly before the next task."),
    ("lowenergy", "Low energy and mood", &[(Rhythm, 1.0), (Gap, 0.5), (LapLen, -0.7), (Active, -0.5)],
     "Pick one small task, get daylight, and note how you feel in a check-in."),
    ("sleep", "Sleep and body clock", &[(Night, -1.0), (Start, 0.7), (Late, 0.8)],
     "Stop at a fixed time tonight and start tomorrow at your usual hour."),
    ("recovery", "Recovery", &[(Active, 1.0), (Breaks, -0.7), (Late, 0.8)],
     "Plan one evening this week with no computer."),
];

fn level(p: Option<f64>) -> &'static str {
    match p {
        None => "not enough data",
        Some(p) if p >= 75.0 => "much more pressure than usual",
        Some(p) if p >= 62.0 => "more pressure than usual",
        Some(p) if p <= 38.0 => "less pressure than usual",
        _ => "usual",
    }
}

fn readings(h: &History, day: i64, today: bool, checkins: &[Checkin], reactions: &[Reaction]) -> Readings {
    let mut past: HashMap<Sig, Vec<f64>> = HashMap::new();
    let mut now: HashMap<Sig, Vec<f64>> = HashMap::new();
    let mut seen = BTreeSet::new();
    let mut hours = 0;
    for x in h.hours.iter().filter(|x| x.day <= day && x.day >= day - BASE_DAYS) {
        let v = hourly(&x.t);
        if x.day < day && !v.is_empty() {
            seen.insert(x.day);
            hours += 1;
        }
        let into = if x.day == day { &mut now } else { &mut past };
        v.into_iter().for_each(|(s, x)| into.entry(s).or_default().push(x));
    }
    let mut starts: Vec<f64> = Vec::new();
    for (_, d) in h.days.range(day - BASE_DAYS..day).filter(|(_, d)| !d.laps.is_empty()) {
        daily(d).into_iter().for_each(|(s, x)| past.entry(s).or_default().push(x));
        starts.push(d.first as f64);
    }
    if starts.len() >= 5 {
        let mid = median(&mut starts.clone());
        past.insert(Start, starts.iter().map(|s| (s - mid).abs()).collect());
        if let Some(d) = h.days.get(&day).filter(|d| !d.laps.is_empty()) {
            now.insert(Start, vec![(d.first as f64 - mid).abs()]);
        }
    }
    for r in reactions {
        let d = day_of(r.ts);
        let into = if d == day { &mut now } else { &mut past };
        if d <= day {
            into.entry(Reaction).or_default().push(r.median_ms);
        }
    }
    if let Some(d) = h.days.get(&day) {
        daily(d).into_iter().for_each(|(s, x)| now.entry(s).or_default().push(x));
    }

    let ready = seen.len() >= MIN_DAYS && hours >= MIN_HOURS;
    let is_daily = |s: Sig| matches!(s, Steady | LapLen | Active | Night | Start | Late | Breaks | Media);
    let areas: Vec<Area> = AREAS
        .iter()
        .map(|(id, name, recipe, try_this)| {
            let (mut signals, mut sum, mut weight) = (Vec::new(), 0.0, 0.0);
            for &(s, w) in recipe.iter().filter(|_| ready) {
                let (Some(n), Some(p)) = (now.get(&s), past.get(&s)) else { continue };
                if p.len() < if is_daily(s) || s == Reaction { 5 } else { MIN_HOURS } {
                    continue;
                }
                let v = median(&mut n.clone());
                let (usual, z) = compare(v, p);
                // Part of a day always looks like less than a full one.
                if today && s == Active && z < 0.0 {
                    continue;
                }
                let push = z * w.signum();
                sum += z * w;
                weight += w.abs();
                let (name, unit) = s.text();
                signals.push(Signal { name, unit, now: r1(v), usual: r1(usual), push: r1(push) });
            }
            let pressure = (signals.len() >= 2).then(|| r0((50.0 + 18.0 * sum / weight).clamp(0.0, 100.0)));
            signals.sort_by(|a, b| b.push.total_cmp(&a.push));
            Area { id, name, pressure, level: level(pressure), signals, try_this }
        })
        .collect();

    let rated: Vec<f64> = areas.iter().filter_map(|a| a.pressure).collect();
    let mental_strength = (rated.len() >= 3).then(|| {
        let s = 100.0 - rated.iter().sum::<f64>() / rated.len() as f64;
        match checkins.iter().rfind(|c| day_of(c.ts) == day) {
            Some(c) => r0(0.75 * s + 0.25 * (c.mood - 1 + c.energy - 1 + 5 - c.stress) as f64 / 12.0 * 100.0),
            None => r0(s),
        }
    });
    let mut weak: Vec<(&'static str, f64)> =
        areas.iter().filter_map(|a| Some((a.name, a.pressure.filter(|p| *p >= 62.0)?))).collect();
    weak.sort_by(|a, b| b.1.total_cmp(&a.1));
    Readings {
        mental_strength,
        areas,
        weak_points: weak.into_iter().map(|w| w.0).collect(),
        days_learned: seen.len(),
        days_needed: MIN_DAYS,
    }
}

fn r0(x: f64) -> f64 { x.round() }
fn r1(x: f64) -> f64 { (x * 10.0).round() / 10.0 }

// ---------------------------------------------------------------- one day

#[derive(Serialize)]
pub struct Lap { pub start: String, pub end: String, pub minutes: i64, pub mostly: String }
#[derive(Serialize)]
pub struct AppRow { pub app: String, pub kind: &'static str, pub front_min: f64, pub visible_min: f64, pub sound_min: f64 }
#[derive(Serialize)]
pub struct Pair { pub apps: [String; 2], pub minutes: i64 }
#[derive(Serialize)]
pub struct HourRow { pub hour: i64, pub active_min: f64, pub keys: f64, pub switches: f64 }

#[derive(Serialize)]
pub struct DayReport {
    pub date: String,
    pub active_min: f64,
    pub watching_min: f64,
    pub first_use: Option<String>,
    pub last_use: Option<String>,
    pub keys: f64,
    pub corrections_pct: Option<f64>,
    pub clicks: f64,
    pub shortcuts: f64,
    pub switches: f64,
    pub mic_min: f64,
    pub camera_min: f64,
    pub multitasking_pct: f64,
    pub steadiness: Option<f64>,
    pub longest_stretch: Option<Lap>,
    pub laps: Vec<Lap>,
    pub breaks: usize,
    pub since_break_min: Option<i64>,
    pub peak_hour: Option<i64>,
    pub hours: Vec<HourRow>,
    pub kinds: Vec<(String, f64)>,
    pub apps: Vec<AppRow>,
    pub used_together: Vec<Pair>,
    pub readings: Readings,
    pub checkins: Vec<Checkin>,
    pub reactions: Vec<Reaction>,
    pub notes: Vec<String>,
}

pub fn day(s: &Store, day: i64) -> Result<DayReport> {
    let now = now_ms();
    let today = day == day_of(now);
    let h = History::load(s, day - BASE_DAYS, day)?;
    let (from, to) = day_range(day);
    let (m0, m1) = (from / 60_000, to / 60_000);
    let checkins = s.checkins(from, to)?;
    let reactions = s.reactions(day_range(day - BASE_DAYS).0, to)?;
    let own = s.settings().categories;
    let empty = Day::default();
    let d = h.days.get(&day).unwrap_or(&empty);
    let t = &d.t;
    let used = t.active_s + t.passive_s;

    let mut kinds: BTreeMap<&str, f64> = BTreeMap::new();
    let mut app_kind: HashMap<String, HashMap<&'static str, f64>> = HashMap::new();
    let mut q = s.db.prepare(
        "SELECT app, title, sum(end_ms-start_ms)/60000.0 FROM span WHERE start_ms>=?1 AND start_ms<?2 GROUP BY 1,2",
    )?;
    let mut rows = q.query([from, to])?;
    while let Some(r) = rows.next()? {
        let (app, title, min): (String, String, f64) = (r.get(0)?, r.get(1)?, r.get(2)?);
        let k = category::of(&app, &title, &own);
        *kinds.entry(k).or_default() += min;
        *app_kind.entry(app).or_default().entry(k).or_default() += min;
    }
    let mut kinds: Vec<(String, f64)> = kinds.into_iter().map(|(k, v)| (k.to_string(), r1(v))).filter(|k| k.1 > 0.0).collect();
    kinds.sort_by(|a, b| b.1.total_cmp(&a.1));

    let mut q = s.db.prepare(
        "SELECT app, sum(focus_s)/60, sum(visible_s)/60, sum(audio_s)/60 FROM app_minute
         WHERE minute>=?1 AND minute<?2 GROUP BY 1 ORDER BY 2 DESC, 3 DESC LIMIT 25",
    )?;
    let apps = q
        .query_map([m0, m1], |r| Ok((r.get::<_, String>(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))?
        .map(|r| {
            let (app, f, v, a): (String, f64, f64, f64) = r?;
            let kind = app_kind
                .get(&app)
                .and_then(|k| k.iter().max_by(|a, b| a.1.total_cmp(b.1)).map(|k| *k.0))
                .unwrap_or_else(|| category::of(&app, "", &own));
            Ok(AppRow { app, kind, front_min: r1(f), visible_min: r1(v), sound_min: r1(a) })
        })
        .collect::<Result<Vec<_>>>()?;

    let mut q = s.db.prepare(
        "SELECT a.app, b.app, count(*) FROM app_minute a JOIN app_minute b ON a.minute=b.minute AND a.app<b.app
         WHERE a.minute>=?1 AND a.minute<?2 AND a.visible_s+a.audio_s>=20 AND b.visible_s+b.audio_s>=20
         GROUP BY 1,2 HAVING count(*)>=3 ORDER BY 3 DESC LIMIT 6",
    )?;
    let used_together = q
        .query_map([m0, m1], |r| Ok(Pair { apps: [r.get(0)?, r.get(1)?], minutes: r.get(2)? }))?
        .collect::<rusqlite::Result<Vec<_>>>()?;

    let mut top = s.db.prepare(
        "SELECT app FROM app_minute WHERE minute>=?1 AND minute<?2 GROUP BY 1 ORDER BY sum(focus_s) DESC LIMIT 1",
    )?;
    let laps = d
        .laps
        .iter()
        .filter(|l| l.2 >= 2)
        .map(|&(a, b, _)| Lap {
            start: clock(a),
            end: clock(b),
            minutes: b - a,
            mostly: top.query_row([m0 + a, m0 + b], |r| r.get(0)).unwrap_or_default(),
        })
        .collect();

    let minute_now = (now - from) / 60_000;
    let since_break_min = d.laps.last().filter(|l| today && minute_now - l.1 < LAP_GAP).map(|l| minute_now - l.0);
    let hours: Vec<HourRow> = h
        .hours
        .iter()
        .filter(|x| x.day == day)
        .map(|x| HourRow { hour: x.hour, active_min: r1(x.t.active_s / 60.0), keys: x.t.keys, switches: x.t.switches })
        .collect();
    let readings = readings(&h, day, today, &checkins, &reactions);
    let mut out = DayReport {
        date: date_of(day).to_string(),
        active_min: r1(t.active_s / 60.0),
        watching_min: r1(t.passive_s / 60.0),
        first_use: (!d.laps.is_empty()).then(|| clock(d.first)),
        last_use: (!d.laps.is_empty()).then(|| clock(d.last)),
        keys: t.keys,
        corrections_pct: (t.keys >= 100.0).then(|| r1(100.0 * t.corrections / t.keys)),
        clicks: t.clicks,
        shortcuts: t.shortcuts,
        switches: t.switches,
        mic_min: r1(t.mic_s / 60.0),
        camera_min: r1(t.cam_s / 60.0),
        multitasking_pct: if used > 0.0 { r0((100.0 * t.multi_s / used).min(100.0)) } else { 0.0 },
        steadiness: d.steady.map(r0),
        longest_stretch: (d.longest.1 >= 10).then(|| Lap {
            start: clock(d.longest.0),
            end: clock((d.longest.0 + d.longest.1) % 1440),
            minutes: d.longest.1,
            mostly: d.longest.2.clone(),
        }),
        laps,
        breaks: breaks(d).len(),
        since_break_min,
        peak_hour: hours.iter().filter(|h| h.active_min >= 5.0).max_by(|a, b| a.active_min.total_cmp(&b.active_min)).map(|h| h.hour),
        hours,
        kinds,
        apps,
        used_together,
        readings,
        checkins,
        reactions: reactions.into_iter().filter(|r| r.ts >= from).collect(),
        notes: Vec::new(),
    };
    out.notes = notes(&out, d);
    Ok(out)
}

fn notes(r: &DayReport, d: &Day) -> Vec<String> {
    let mut n = Vec::new();
    let learned = r.readings.days_learned;
    if learned < r.readings.days_needed {
        n.push(format!("Still learning your normal: {learned} of {} days. Readings start after that.", r.readings.days_needed));
    }
    if let Some(l) = &r.longest_stretch {
        n.push(format!("Your longest settled stretch was {} minutes from {}, in {}.", l.minutes, l.start, l.mostly));
    }
    if let Some(m) = r.since_break_min.filter(|m| *m >= 90) {
        n.push(format!("You have worked {m} minutes since your last real break."));
    }
    if d.late >= 20 {
        n.push(format!("You used the computer for {} minutes between 23:00 and 05:00.", d.late));
    }
    if let Some(n1) = d.night.filter(|n| *n < 420) {
        n.push(format!("Your longest gap last night was {}h {:02}m, so sleep was shorter than that.", n1 / 60, n1 % 60));
    }
    for a in r.readings.areas.iter().filter(|a| a.pressure.is_some_and(|p| p >= 62.0)) {
        let why = a.signals.iter().filter(|s| s.push >= 0.5).take(2)
            .map(|s| format!("{} {} (usual {})", s.name.to_lowercase(), num(s.now), num(s.usual)))
            .collect::<Vec<_>>().join(", ");
        n.push(format!("{} is under {}: {why}. {}", a.name, a.level, a.try_this));
    }
    n
}

pub fn num(x: f64) -> String {
    if x.fract() == 0.0 || x.abs() >= 100.0 { format!("{x:.0}") } else { format!("{x:.1}") }
}

// ---------------------------------------------------------------- timeline

#[derive(Serialize)]
pub struct Item { pub start: String, pub minutes: f64, pub app: String, pub kind: &'static str, #[serde(skip_serializing_if = "Option::is_none")] pub title: Option<String> }

pub fn timeline(s: &Store, day: i64, titles: bool, min_s: i64) -> Result<Vec<Item>> {
    let (from, to) = day_range(day);
    let own = s.settings().categories;
    let mut q = s.db.prepare(
        "SELECT start_ms,end_ms,app,title FROM span WHERE start_ms>=?1 AND start_ms<?2 AND end_ms-start_ms>=?3 ORDER BY 1",
    )?;
    let rows = q.query_map([from, to, min_s * 1000], |r| {
        let (a, b, app, title): (i64, i64, String, String) = (r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?);
        Ok(Item {
            start: clock((a - from) / 60_000),
            minutes: r1((b - a) as f64 / 60_000.0),
            kind: category::of(&app, &title, &own),
            app,
            title: titles.then_some(title),
        })
    })?;
    Ok(rows.collect::<rusqlite::Result<_>>()?)
}

// ---------------------------------------------------------------- patterns

#[derive(Serialize)]
pub struct DayRow {
    pub date: String,
    pub active_min: f64,
    pub steadiness: Option<f64>,
    pub mental_strength: Option<f64>,
    pub areas: BTreeMap<&'static str, f64>,
    pub late_min: i64,
    pub night_gap_min: Option<i64>,
}
#[derive(Serialize)]
pub struct WeakPoint { pub area: &'static str, pub name: &'static str, pub days_high: usize, pub days_rated: usize }
#[derive(Serialize)]
pub struct Link { pub signal: &'static str, pub with: &'static str, pub correlation: f64, pub checkins: usize }

#[derive(Serialize)]
pub struct Patterns {
    pub from: String,
    pub to: String,
    pub days: Vec<DayRow>,
    /// Average active minutes, Monday first, then hour 0 to 23.
    pub week: Vec<Vec<f64>>,
    pub busiest_hour: Option<i64>,
    pub steadiest_hour: Option<i64>,
    pub slowest_hour: Option<i64>,
    pub weak_points: Vec<WeakPoint>,
    /// Signals that follow your own check-ins. Empty until there are 14 check-ins.
    pub links: Vec<Link>,
    pub checkins: usize,
    pub notes: Vec<String>,
}

pub fn patterns(s: &Store, days: i64) -> Result<Patterns> {
    let days = days.clamp(7, 90);
    let end = day_of(now_ms());
    let start = end - days + 1;
    let h = History::load(s, start - BASE_DAYS, end)?;
    let (from, to) = (day_range(start - BASE_DAYS).0, day_range(end).1);
    let checkins = s.checkins(from, to)?;
    let reactions = s.reactions(from, to)?;

    let mut high: HashMap<&'static str, (usize, usize)> = HashMap::new();
    let mut rows = Vec::new();
    for (&i, d) in h.days.range(start..=end).filter(|(_, d)| !d.laps.is_empty()) {
        let r = readings(&h, i, i == end, &checkins, &reactions);
        let areas: BTreeMap<_, _> = r.areas.iter().filter_map(|a| Some((a.id, a.pressure?))).collect();
        for (id, p) in &areas {
            let e = high.entry(*id).or_default();
            e.1 += 1;
            e.0 += (*p >= 62.0) as usize;
        }
        rows.push(DayRow {
            date: date_of(i).to_string(),
            active_min: r0(d.t.active_s / 60.0),
            steadiness: d.steady.map(r0),
            mental_strength: r.mental_strength,
            areas,
            late_min: d.late,
            night_gap_min: d.night,
        });
    }
    let mut weak_points: Vec<WeakPoint> = AREAS
        .iter()
        .filter_map(|a| high.get(a.0).map(|h| WeakPoint { area: a.0, name: a.1, days_high: h.0, days_rated: h.1 }))
        .collect();
    weak_points.sort_by(|a, b| (b.days_high * a.days_rated.max(1)).cmp(&(a.days_high * b.days_rated.max(1))));

    // Days that count per weekday, so averages include hours with no use.
    let mut week = vec![vec![0.0; 24]; 7];
    let mut count = [0f64; 7];
    let weekday = |d: i64| (d + 3).rem_euclid(7) as usize; // 1970-01-01 was a Thursday
    h.days.range(start..=end).for_each(|(d, _)| count[weekday(*d)] += 1.0);
    let mut by_hour: BTreeMap<i64, (f64, f64, Vec<f64>, usize)> = BTreeMap::new();
    let recent: Vec<&Hour> = h.hours.iter().filter(|x| x.day >= start).collect();
    let gaps: Vec<f64> = recent.iter().flat_map(|x| hourly(&x.t)).filter(|s| s.0 == Gap).map(|s| s.1).collect();
    for x in &recent {
        week[weekday(x.day)][x.hour as usize] += x.t.active_s / 60.0;
        let e = by_hour.entry(x.hour).or_default();
        e.0 += x.t.active_s;
        e.1 += x.t.switches;
        e.3 += 1;
        e.2.extend(hourly(&x.t).into_iter().filter(|s| s.0 == Gap).map(|s| s.1));
    }
    for (row, n) in week.iter_mut().zip(count) {
        row.iter_mut().for_each(|v| *v = r1(*v / n.max(1.0)));
    }
    let enough = |e: &(f64, f64, Vec<f64>, usize)| e.3 >= MIN_DAYS && e.0 >= 3600.0;
    let busiest_hour = by_hour.iter().filter(|(_, e)| enough(e)).max_by(|a, b| a.1.0.total_cmp(&b.1.0)).map(|x| *x.0);
    let steadiest_hour = by_hour.iter().filter(|(_, e)| enough(e)).min_by(|a, b| (a.1.1 / a.1.0).total_cmp(&(b.1.1 / b.1.0))).map(|x| *x.0);
    let slowest_hour = by_hour
        .iter()
        .filter(|(_, e)| e.2.len() >= MIN_DAYS && gaps.len() >= MIN_HOURS)
        .map(|(h, e)| (*h, compare(median(&mut e.2.clone()), &gaps).1))
        .filter(|x| x.1 >= 0.5)
        .max_by(|a, b| a.1.total_cmp(&b.1))
        .map(|x| x.0);

    let links = links(s, &checkins)?;
    let mut notes = Vec::new();
    let at = |h: i64| format!("{h:02}:00");
    if let Some(h) = busiest_hour { notes.push(format!("You are most active around {}.", at(h))); }
    if let Some(h) = steadiest_hour { notes.push(format!("You switch least around {}. Keep that hour for hard work.", at(h))); }
    if let Some(h) = slowest_hour { notes.push(format!("Your typing is slowest around {}.", at(h))); }
    if let Some(w) = weak_points.first().filter(|w| w.days_high >= 2) {
        notes.push(format!("{} is your most frequent weak point: high on {} of {} days.", w.name, w.days_high, w.days_rated));
    }
    let late = rows.iter().rev().take(7).filter(|d| d.late_min >= 20).count();
    if late >= 3 { notes.push(format!("You worked late on {late} of your last 7 active days.")); }
    if let Some(l) = links.first() {
        notes.push(format!("In your own data, {} moves with your {} ({:+.2}, {} check-ins).", l.signal.to_lowercase(), l.with, l.correlation, l.checkins));
    }
    if checkins.len() < 14 {
        notes.push(format!("{} of 14 check-ins done. After that, the signals are tested against how you really felt.", checkins.len()));
    }
    let low = checkins.iter().rev().take(7).filter(|c| c.mood <= 2).count();
    if low >= 5 {
        notes.push("Your mood has been low in most recent check-ins. Talking to someone you trust, or a doctor, can help.".into());
    }
    Ok(Patterns {
        from: date_of(start).to_string(),
        to: date_of(end).to_string(),
        days: rows, week, busiest_hour, steadiest_hour, slowest_hour, weak_points, links,
        checkins: checkins.len(), notes,
    })
}

/// Which signals follow the user's own check-ins, using the two hours before each.
fn links(s: &Store, checkins: &[Checkin]) -> Result<Vec<Link>> {
    if checkins.len() < 14 {
        return Ok(Vec::new());
    }
    let mut q = s.db.prepare(&format!("SELECT {} FROM minute WHERE minute>=?1 AND minute<?2", sums()))?;
    let mut seen: HashMap<Sig, Vec<(f64, f64, f64)>> = HashMap::new();
    for c in checkins {
        let m = c.ts / 60_000;
        let v: Vec<f64> = q.query_row([m - 120, m], |r| {
            (0..Tally::COLS.len()).map(|i| Ok(r.get::<_, Option<f64>>(i)?.unwrap_or(0.0))).collect()
        })?;
        for (sig, x) in hourly(&Tally::from_values(&v)) {
            seen.entry(sig).or_default().push((x, c.stress as f64, c.energy as f64));
        }
    }
    let mut out = Vec::new();
    for (sig, v) in seen.into_iter().filter(|(_, v)| v.len() >= 14) {
        let x: Vec<f64> = v.iter().map(|p| p.0).collect();
        for (with, y) in [("stress", v.iter().map(|p| p.1).collect::<Vec<_>>()), ("energy", v.iter().map(|p| p.2).collect())] {
            let rho = spearman(&x, &y);
            // About 1 in 250 by chance, because many pairs are tested.
            if rho.abs() >= 2.9 / (v.len() as f64).sqrt() {
                out.push(Link { signal: sig.text().0, with, correlation: (rho * 100.0).round() / 100.0, checkins: v.len() });
            }
        }
    }
    out.sort_by(|a, b| b.correlation.abs().total_cmp(&a.correlation.abs()));
    Ok(out)
}

fn ranks(v: &[f64]) -> Vec<f64> {
    v.iter().map(|x| {
        let less = v.iter().filter(|y| *y < x).count() as f64;
        let same = v.iter().filter(|y| *y == x).count() as f64;
        less + (same + 1.0) / 2.0
    }).collect()
}

fn spearman(x: &[f64], y: &[f64]) -> f64 {
    let (a, b) = (ranks(x), ranks(y));
    let m = (a.len() as f64 + 1.0) / 2.0;
    let (mut ab, mut aa, mut bb) = (0.0, 0.0, 0.0);
    for (p, q) in a.iter().zip(&b) {
        ab += (p - m) * (q - m);
        aa += (p - m).powi(2);
        bb += (q - m).powi(2);
    }
    if aa == 0.0 || bb == 0.0 { 0.0 } else { ab / (aa * bb).sqrt() }
}

#[cfg(test)]
pub mod tests {
    use super::*;
    use crate::store::AppUse;

    /// Made-up history: working days from 09:00, with a break at noon.
    /// `bad` days have slow, uneven typing, many switches and a late night.
    pub fn fake(s: &Store, days: i64, bad: impl Fn(i64) -> bool) {
        let today = day_of(now_ms());
        for i in 1..=days {
            let day = today - i;
            let base = day_range(day).0 / 60_000;
            let b = bad(i);
            let wobble = ((i * 7) % 5) as f64;
            let mut mins: Vec<i64> = (540..720).chain(765..1020).collect();
            if b { mins.extend(1380..1439) }
            for m in mins {
                let gap = if b { 260.0 } else { 180.0 + wobble };
                let sd = if b { 160.0 } else { 80.0 + wobble };
                let t = Tally {
                    active_s: 60.0, keys: 60.0, corrections: if b { 9.0 } else { 3.0 },
                    gap_n: 50.0, gap_ms: 50.0 * gap, gap_sq: 50.0 * (gap * gap + sd * sd),
                    hold_n: 50.0, hold_ms: 50.0 * 95.0,
                    mouse_moves: 5.0, mouse_path: 2000.0, mouse_straight: if b { 1200.0 } else { 1700.0 }, mouse_ms: 2000.0,
                    switches: if b { 3.0 } else { 0.4 },
                    ..Default::default()
                };
                s.add_minute(base + m, &t).unwrap();
                for (app, f) in [("Editor", if b { 20.0 } else { 45.0 }), ("Browser", 15.0), ("Chat", if b { 25.0 } else { 0.0 })] {
                    if f > 0.0 {
                        s.add_app(base + m, app, &AppUse { focus_s: f, visible_s: 60.0, audio_s: 0.0 }).unwrap();
                    }
                }
            }
        }
    }

    #[test]
    fn day_ranges_line_up() {
        let d = day_of(now_ms());
        let (a, b) = day_range(d);
        assert!(a <= now_ms() && now_ms() < b);
        assert_eq!((day_of(a), day_of(b - 1), day_of(b)), (d, d, d + 1));
        assert_eq!(parse_day(&date_of(d - 5).to_string()).unwrap(), d - 5);
        assert!(parse_day("nonsense").is_err());
    }

    #[test]
    fn nothing_is_rated_before_your_normal_is_known() {
        let s = Store::memory();
        fake(&s, 3, |_| false);
        let r = day(&s, day_of(now_ms()) - 1).unwrap(); // only two earlier days
        assert_eq!(r.readings.days_learned, 2);
        assert!(r.readings.mental_strength.is_none());
        assert!(r.readings.areas.iter().all(|a| a.pressure.is_none()));
        assert!(r.notes[0].contains("learning"));
        assert_eq!(r.active_min, 435.0); // facts work from day one
        assert_eq!(r.laps.len(), 2);
        assert_eq!((r.laps[0].start.as_str(), r.laps[0].end.as_str(), r.breaks), ("09:00", "12:00", 1));
    }

    #[test]
    fn a_usual_day_is_usual_and_a_bad_day_is_not() {
        let s = Store::memory();
        fake(&s, 15, |i| i == 1);
        let today = day_of(now_ms());
        let good = day(&s, today - 2).unwrap().readings;
        assert!(good.weak_points.is_empty(), "{:?}", good.weak_points);
        assert!((good.mental_strength.unwrap() - 50.0).abs() <= 12.0);

        let bad = day(&s, today - 1).unwrap();
        assert!(bad.readings.mental_strength.unwrap() < 30.0);
        for a in ["Attention", "Mental tiredness", "Stress", "Recovery"] {
            assert!(bad.readings.weak_points.contains(&a), "{a} missing from {:?}", bad.readings.weak_points);
        }
        assert!(bad.steadiness.unwrap() < day(&s, today - 2).unwrap().steadiness.unwrap());
        assert_eq!(bad.used_together[0].minutes, 494);
    }

    #[test]
    fn patterns_find_the_frequent_weak_point() {
        let s = Store::memory();
        fake(&s, 25, |i| i % 6 == 1);
        let p = patterns(&s, 28).unwrap();
        assert_eq!(p.days.len(), 25);
        assert!(p.weak_points[0].days_high >= 2);
        assert!(p.links.is_empty());
        assert_eq!(p.week.len(), 7);
    }

    #[test]
    fn two_apps_for_one_task_stay_settled() {
        let s = Store::memory();
        fake(&s, 1, |_| false);
        let r = day(&s, day_of(now_ms()) - 1).unwrap();
        let l = r.longest_stretch.unwrap();
        assert!(l.minutes >= 180 && l.mostly.contains("Editor"), "{} {}", l.minutes, l.mostly);
    }

    #[test]
    fn rank_correlation() {
        assert!((spearman(&[1., 2., 3., 4.], &[10., 20., 30., 40.]) - 1.0).abs() < 1e-9);
        assert!((spearman(&[1., 2., 3., 4.], &[4., 3., 2., 1.]) + 1.0).abs() < 1e-9);
        assert_eq!(spearman(&[1., 1., 1.], &[1., 2., 3.]), 0.0);
    }
}
