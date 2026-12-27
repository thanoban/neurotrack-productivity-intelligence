//! NeuroTrack: a private, local view of how you work and how it affects your mind.

mod analyze;
mod category;
mod collect;
#[cfg(windows)]
mod crypto;
mod mcp;
mod model;
mod personal;
#[cfg(windows)]
mod react;
mod rhythm;
mod server;
mod sleep;
mod store;
#[cfg(windows)]
mod system;
mod tally;
mod zone;

use analyze::{DayReport, num};
use anyhow::{Context, Result, bail};
use clap::{Parser, Subcommand};
use serde_json::{Value, json};
use std::io::{BufRead, Write};
use std::time::Duration;
use store::{Checkin, Sleep, Store};

pub const EVIDENCE: &str = include_str!("../data/evidence.json");
const PORT: u16 = 4747;

#[derive(Parser)]
#[command(name = "neurotrack", version, about = "A private, local view of how you work and how it affects your mind")]
struct Cli {
    #[command(subcommand)]
    cmd: Option<Cmd>,
    /// Port of the local API, when starting
    #[arg(long, global = true, default_value_t = PORT, env = "NEUROTRACK_PORT")]
    port: u16,
}

#[derive(Subcommand)]
enum Cmd {
    /// Start tracking (this is the default)
    Start {
        /// Run without a window
        #[arg(long)]
        background: bool,
    },
    /// Start with Windows: on or off
    Autostart { switch: Switch },
    /// Stop tracking
    Stop,
    /// What is happening right now
    Status,
    /// Show a day: laps, apps, multitasking and weak points
    Day {
        /// today, yesterday or a date like 2026-01-31
        #[arg(default_value = "today")]
        date: String,
    },
    /// Show your weak points, peak hours and trends over weeks
    Patterns {
        #[arg(default_value_t = 28)]
        days: i64,
    },
    /// This week against the weeks before, and one thing to try
    Week,
    /// Pause tracking, for some minutes or until you resume
    Pause { minutes: Option<i64> },
    /// Resume tracking
    Resume,
    /// Turn the camera on or off (off by default)
    Camera { switch: Switch },
    /// Save how you feel, each from 1 to 5: mood energy stress. Asks if you give none
    Checkin {
        /// 1 very low, 5 very good
        #[arg(requires = "stress")]
        mood: Option<i64>,
        /// 1 empty, 5 full
        energy: Option<i64>,
        /// 1 calm, 5 very stressed
        stress: Option<i64>,
        /// Anything you want to remember
        #[arg(default_value = "")]
        note: String,
        #[arg(long, hide = true)]
        wait: bool,
    },
    /// Three-minute reaction check in a small window
    React {
        #[arg(long, hide = true, default_value_t = 180)]
        seconds: u64,
    },
    /// Turn reminders on or off, or show one now
    Remind { what: Remind, switch: Remindable },
    /// Say what your last time away was: meeting, reading, work, exercise or rest
    Away {
        kind: String,
        /// For another time than the last gap, like 14:00
        #[arg(long, requires = "to")]
        from: Option<String>,
        #[arg(long, requires = "from")]
        to: Option<String>,
    },
    /// Save your sleep: "sleep 23:30 07:10", or "sleep import FILE" from a watch
    Sleep {
        #[arg(num_args = 2, value_names = ["ASLEEP", "AWAKE"])]
        times: Vec<String>,
    },
    /// Words that must never be stored in a title: never add bank
    Never { action: Option<Change>, word: Vec<String> },
    /// Show the key other programs need for the local API and MCP over HTTP
    Key,
    /// Show or restore the key that opens your data file. Keep it somewhere safe
    RecoveryKey { action: Option<Recovery> },
    /// Ask your local model about your data
    Ask { question: Vec<String> },
    /// Show or change a setting, for example: set titles false
    Set { name: Option<String>, value: Option<String> },
    /// Run as an MCP server over standard input and output
    Mcp,
    /// Copy all your data to a JSON file
    Export { file: std::path::PathBuf },
    /// Delete a day, or everything with "all"
    Delete {
        date: String,
        /// Confirm the deletion
        #[arg(long)]
        yes: bool,
    },
}

#[derive(clap::ValueEnum, Clone, PartialEq)]
enum Switch {
    On,
    Off,
}
#[derive(clap::ValueEnum, Clone, PartialEq)]
enum Remind {
    Breaks,
    Checkin,
}
#[derive(clap::ValueEnum, Clone, PartialEq)]
enum Remindable {
    On,
    Off,
    /// Show it now
    Test,
}
#[derive(clap::ValueEnum, Clone, PartialEq)]
enum Change {
    Add,
    Remove,
}
#[derive(clap::ValueEnum, Clone, PartialEq)]
enum Recovery {
    Restore,
}

fn main() {
    if let Err(e) = run(Cli::parse()) {
        eprintln!("{e:#}");
        std::process::exit(1);
    }
}

fn runtime() -> Result<tokio::runtime::Runtime> {
    Ok(tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .max_blocking_threads(4)
        .thread_stack_size(1024 * 1024)
        .thread_keep_alive(Duration::from_secs(5))
        .build()?)
}

fn run(cli: Cli) -> Result<()> {
    let port = cli.port;
    match cli.cmd.unwrap_or(Cmd::Start { background: false }) {
        Cmd::Start { background: false } => start(port),
        #[cfg(windows)]
        Cmd::Start { background: true } => {
            if running().is_none() {
                system::background(port)?;
            }
            println!("NeuroTrack is running in the background. To stop it: neurotrack stop");
            Ok(())
        }
        #[cfg(windows)]
        Cmd::Autostart { switch } => {
            system::autostart(switch == Switch::On)?;
            println!("{}", if system::autostarts() { "NeuroTrack will start when you sign in to Windows." } else { "NeuroTrack will not start with Windows." });
            Ok(())
        }
        Cmd::Mcp => runtime()?.block_on(mcp::stdio()),
        Cmd::Stop => {
            call("stop", Some(json!({})))?;
            for _ in 0..100 {
                if running().is_none() {
                    println!("Stopped.");
                    return Ok(());
                }
                std::thread::sleep(Duration::from_millis(100));
            }
            bail!("it was asked to stop, but is still running")
        }
        Cmd::Status => {
            let v = call("now", None)?;
            let n = &v["now"];
            println!("State:    {}", n["state"].as_str().filter(|s| !s.is_empty()).unwrap_or("starting"));
            println!("In front: {}  {}", text(&n["app"]), text(&n["title"]));
            println!("Visible:  {}", names(&n["visible"]));
            println!("Sound:    {}", names(&n["sound"]));
            println!("Mic in use: {}   Camera in use: {}", yes(&n["mic"]), yes(&n["camera"]));
            Ok(())
        }
        Cmd::Day { date } => {
            let s = Store::open()?;
            print_day(&analyze::day(&s, analyze::parse_day(&date)?)?);
            Ok(())
        }
        Cmd::Patterns { days } => {
            print_patterns(&analyze::patterns(&Store::open()?, days)?);
            Ok(())
        }
        Cmd::Week => {
            print_week(&analyze::week(&Store::open()?)?);
            Ok(())
        }
        Cmd::Pause { minutes } => {
            let until = minutes.filter(|m| *m > 0).map_or(-1, |m| store::now_ms() + m * 60_000);
            set(json!({ "paused_until": until }))?;
            println!("{}", minutes.map_or("Paused until you resume.".into(), |m| format!("Paused for {m} minutes.")));
            Ok(())
        }
        Cmd::Resume => {
            set(json!({ "paused_until": 0 }))?;
            println!("Tracking again.");
            Ok(())
        }
        Cmd::Camera { switch } => {
            let on = switch == Switch::On;
            set(json!({ "camera": on }))?;
            println!("{}", if on {
                "Camera on. It only notes if someone is there and how close. No pictures are kept."
            } else {
                "Camera off."
            });
            Ok(())
        }
        Cmd::Checkin { mood, energy, stress, note, wait } => {
            let r = checkin(mood, energy, stress, note);
            if wait {
                println!("{}", r.as_ref().map_or_else(|e| format!("{e:#}"), |_| "Thank you.".into()));
                std::thread::sleep(Duration::from_millis(1500));
            }
            r
        }
        #[cfg(windows)]
        Cmd::React { seconds } => {
            let r = react::run(seconds)?;
            let s = Store::open()?;
            if seconds >= react::SECONDS {
                s.add_reaction(&r)?;
            }
            println!("Speed {:.2} answers per second, middle time {:.0} ms, {} slow of {}.", r.speed, r.median_ms, r.lapses, r.trials);
            println!("Compare it only with your own earlier checks, best at the same time of day. It does not say if you are safe to drive.");
            Ok(())
        }
        Cmd::Remind { what, switch: Remindable::Test } => {
            call("remind", Some(json!({ "show": if what == Remind::Checkin { "checkin" } else { "break" } })))?;
            println!("Look at the corner of your screen. Windows hides it while Do not disturb is on.");
            Ok(())
        }
        Cmd::Remind { what, switch } => {
            let on = switch == Remindable::On;
            let name = if what == Remind::Checkin { "checkin_reminder" } else { "break_reminders" };
            set(json!({ name: on }))?;
            println!("{} reminders are {}.", if what == Remind::Checkin { "Check-in" } else { "Break" }, if on { "on" } else { "off" });
            Ok(())
        }
        Cmd::Away { kind, from, to } => {
            let times = from.zip(to).map(|(a, b)| past_times(&a, &b)).transpose()?;
            let s = Store::open()?;
            let a = server::away(&s, &kind, times)?;
            let z = zone::Zones::load(&s)?;
            println!("Saved: {} from {} to {}.", a.kind, z.clock(a.start), z.clock(a.end));
            Ok(())
        }
        Cmd::Sleep { times } => {
            let s = Store::open()?;
            if times[0] == "import" {
                let (n, bad) = sleep::import(&s, std::path::Path::new(&times[1]))?;
                println!("Saved {n} nights.{}", if bad > 0 { format!(" {bad} rows could not be used.") } else { String::new() });
            } else {
                let (start, end) = past_times(&times[0], &times[1])?;
                s.add_sleep(&Sleep { start, end, asleep_min: (end - start) as f64 / 60_000.0, source: "you".into() })?;
                println!("Saved {} of sleep.", hm((end - start) as f64 / 60_000.0));
            }
            Ok(())
        }
        Cmd::Never { action, word } => {
            let word = word.join(" ").trim().to_lowercase();
            let mut words = Store::open()?.settings().never_record;
            if let Some(a) = action {
                anyhow::ensure!(word.chars().count() >= 2, "give a word of two letters or more, for example: never add bank");
                words.retain(|w| *w != word);
                if a == Change::Add {
                    words.push(word);
                }
                set(json!({ "never_record": words }))?;
                println!("Saved. Older titles with these words were cleaned too.");
            }
            println!("Never stored: {}", if words.is_empty() { "-".into() } else { words.join(", ") });
            Ok(())
        }
        #[cfg(windows)]
        Cmd::Key => {
            std::fs::create_dir_all(store::home())?;
            println!("{}", crypto::api_key(&store::home())?);
            Ok(())
        }
        #[cfg(windows)]
        Cmd::RecoveryKey { action: None } => {
            drop(Store::open()?);
            println!("{}", crypto::load_key(&store::home(), false)?);
            eprintln!("Keep this somewhere safe, not on this computer. Anyone with it and your data file can read everything.");
            Ok(())
        }
        #[cfg(windows)]
        Cmd::RecoveryKey { action: Some(Recovery::Restore) } => {
            anyhow::ensure!(running().is_none(), "stop NeuroTrack first");
            crypto::restore_key(&store::home(), &ask_line("Recovery key: ")?)?;
            Store::open()?;
            println!("Your data file opens again.");
            Ok(())
        }
        #[cfg(not(windows))]
        _ => bail!("this works on Windows only for now"),
        Cmd::Ask { question } => {
            println!("{}", model::ask(&Store::open()?, &question.join(" "))?);
            Ok(())
        }
        Cmd::Set { name: None, .. } => {
            println!("{}", serde_json::to_string_pretty(&Store::open()?.settings())?);
            Ok(())
        }
        Cmd::Set { name: Some(n), value } => {
            let v = value.context("give a value too, for example: set titles false")?;
            // Words that are not JSON are plain text.
            let v = serde_json::from_str::<Value>(&v).unwrap_or(Value::String(v));
            set(json!({ n: v }))?;
            println!("Saved.");
            Ok(())
        }
        Cmd::Export { file } => export(&file),
        Cmd::Delete { date, yes } => {
            if !yes {
                bail!("this cannot be undone. Run it again with --yes to delete {date}");
            }
            if running().is_some() {
                call("delete", Some(json!({ "date": date })))?;
            } else {
                server::delete(&Store::open()?, &date)?;
            }
            println!("Deleted {date}.");
            Ok(())
        }
    }
}

/// The port of the copy that is running now, if there is one.
pub fn running() -> Option<u16> {
    let home = store::home();
    // The running copy keeps this file locked.
    match std::fs::File::open(home.join("lock")) {
        Err(e) if e.raw_os_error() == Some(32) => std::fs::read_to_string(home.join("port")).ok()?.trim().parse().ok(),
        _ => None,
    }
}

fn start(port: u16) -> Result<()> {
    let home = store::home();
    #[cfg(windows)]
    let _lock = {
        // Another command may be looking at the lock for a moment.
        let mut lock = system::lock(&home)?;
        for _ in 0..5 {
            if lock.is_some() {
                break;
            }
            std::thread::sleep(Duration::from_millis(100));
            lock = system::lock(&home)?;
        }
        match lock {
            Some(l) => l,
            None => {
                println!("NeuroTrack is already running. To see it: neurotrack status");
                return Ok(());
            }
        }
    };
    let _ = std::fs::remove_file(home.join("port"));
    let rt = runtime()?;
    let listener = rt
        .block_on(tokio::net::TcpListener::bind(("127.0.0.1", port)))
        .with_context(|| format!("port {port} is taken. Try --port {}", port.wrapping_add(1)))?;
    let shared = collect::Shared::new(Store::open()?);
    #[cfg(windows)]
    let key = crypto::api_key(&home)?;
    #[cfg(not(windows))]
    let key = String::new();
    let threads = collect::start(shared.clone())?;
    std::fs::write(home.join("port"), port.to_string())?;
    let set = shared.settings.lock().unwrap().clone();
    println!("NeuroTrack is running. Everything stays on this computer.\n");
    println!("  API    http://localhost:{port}");
    println!("  MCP    http://localhost:{port}/mcp   or the command: neurotrack mcp");
    println!("  Data   {}", store::home().join("data.db").display());
    let on = |b: bool| if b { "on" } else { "off" };
    println!("  Key    neurotrack key   (other programs need it)");
    println!("  Camera {}   Break reminders {}   Check-in reminder {}", on(set.camera), on(set.break_reminders), on(set.checkin_reminder));
    if set.is_paused(store::now_ms()) {
        println!("\nTracking is paused. To resume: neurotrack resume");
    }
    println!("\nIn another terminal: neurotrack day");
    println!("Press Ctrl+C to stop.");
    let r = rt.block_on(server::run(shared, listener, key));
    for t in threads {
        let _ = t.join(); // saves the last minute
    }
    let _ = std::fs::remove_file(home.join("port"));
    r
}

/// Ask the running program.
fn call(path: &str, body: Option<Value>) -> Result<Value> {
    let port = running().context("NeuroTrack is not running. Start it with: neurotrack")?;
    #[cfg(windows)]
    let key = crypto::api_key(&store::home())?;
    #[cfg(not(windows))]
    let key = String::new();
    let agent: ureq::Agent = ureq::Agent::config_builder()
        .timeout_global(Some(Duration::from_secs(10)))
        .proxy(None)
        .http_status_as_error(false)
        .build()
        .into();
    let url = format!("http://127.0.0.1:{port}/api/{path}");
    let auth = format!("Bearer {key}");
    let r = match body {
        Some(b) => agent.post(url).header("authorization", auth).send_json(b),
        None => agent.get(url).header("authorization", auth).call(),
    };
    let v: Value = r.context("NeuroTrack is running but does not answer, so nothing was changed")?.body_mut().read_json()?;
    match v["error"].as_str() {
        Some(e) => bail!("{e}"),
        None => Ok(v),
    }
}

/// Change a setting in the running program, or in the file when nothing runs.
fn set(patch: Value) -> Result<()> {
    if running().is_some() {
        call("settings", Some(patch))?;
    } else {
        server::change(None, &Store::open()?, &patch)?;
    }
    Ok(())
}

fn ask_line(question: &str) -> Result<String> {
    print!("{question}");
    std::io::stdout().flush()?;
    let mut line = String::new();
    anyhow::ensure!(std::io::stdin().lock().read_line(&mut line)? > 0, "no answer, nothing saved");
    Ok(line.trim().to_string())
}

fn checkin(mood: Option<i64>, energy: Option<i64>, stress: Option<i64>, note: String) -> Result<()> {
    let ask = |have: Option<i64>, question: &str| -> Result<i64> {
        if let Some(v) = have {
            return Ok(v);
        }
        loop {
            match ask_line(question)?.parse() {
                Ok(v @ 1..=5) => return Ok(v),
                _ => println!("Type a number from 1 to 5."),
            }
        }
    };
    let asked = mood.is_none();
    let mood = ask(mood, "Mood, 1 very low to 5 very good: ")?;
    let energy = ask(energy, "Energy, 1 empty to 5 full: ")?;
    let stress = ask(stress, "Stress, 1 calm to 5 very stressed: ")?;
    let note = if asked { ask_line("Note, or Enter to skip: ")? } else { note };
    Store::open()?.add_checkin(&Checkin { ts: 0, mood, energy, stress, note })?;
    println!("Saved.");
    Ok(())
}

/// Two clock times, the last time they happened. The first may be the evening before.
fn past_times(from: &str, to: &str) -> Result<(i64, i64)> {
    let min = |t: &str| -> Result<i64> {
        let (h, m) = t.split_once(':').context("use times like 23:30")?;
        let (h, m): (i64, i64) = (h.parse()?, m.parse()?);
        anyhow::ensure!((0..24).contains(&h) && (0..60).contains(&m), "use times like 23:30");
        Ok(h * 60 + m)
    };
    let (a, b) = (min(from)?, min(to)?);
    let now = store::now_ms();
    let local = now / 60_000 + zone::system(now);
    let mut end = local.div_euclid(1440) * 1440 + b;
    if end > local {
        end -= 1440;
    }
    let start = end - (b - a).rem_euclid(1440);
    let utc = |m: i64| (m - zone::system((m - zone::system(now)) * 60_000)) * 60_000;
    Ok((utc(start), utc(end)))
}

fn export(file: &std::path::Path) -> Result<()> {
    let s = Store::open()?;
    anyhow::ensure!(!file.exists(), "{} already exists", file.display());
    let mut out = std::io::BufWriter::new(std::fs::File::create(file)?);
    // Rows are written one at a time, so a large history needs little memory.
    write!(out, "{{")?;
    for (i, table) in ["span", "minute", "app_minute", "checkin", "reaction", "away", "sleep", "tracked", "zone"].iter().enumerate() {
        write!(out, "{}\n\"{table}\":[", if i > 0 { "," } else { "" })?;
        let mut q = s.db.prepare(&format!("SELECT * FROM {table}"))?;
        let cols: Vec<String> = q.column_names().map(String::from).collect();
        let mut rows = q.query([])?;
        let mut first = true;
        while let Some(r) = rows.next()? {
            let mut o = serde_json::Map::new();
            for (i, c) in cols.iter().enumerate() {
                use rusqlite::types::ValueRef::*;
                o.insert(c.clone(), match r.get_ref(i)? {
                    Integer(x) => json!(x),
                    Real(x) => json!(x),
                    Text(t) => json!(String::from_utf8_lossy(t)),
                    _ => Value::Null,
                });
            }
            writeln!(out, "{}", if first { "" } else { "," })?;
            serde_json::to_writer(&mut out, &o)?;
            first = false;
        }
        write!(out, "]")?;
    }
    writeln!(out, "\n}}")?;
    out.flush()?;
    println!("Saved to {}. It holds your private data, so keep it safe.", file.display());
    Ok(())
}

// ---------------------------------------------------------------- printing

fn text(v: &Value) -> &str {
    v.as_str().filter(|s| !s.is_empty()).unwrap_or("-")
}
fn yes(v: &Value) -> &'static str {
    if v.as_bool() == Some(true) { "yes" } else { "no" }
}
fn names(v: &Value) -> String {
    let n: Vec<&str> = v.as_array().into_iter().flatten().filter_map(Value::as_str).collect();
    if n.is_empty() { "-".into() } else { n.join(", ") }
}
fn hm(min: f64) -> String {
    let m = min.round() as i64;
    if m < 60 { format!("{m}m") } else { format!("{}h {:02}m", m / 60, m % 60) }
}
fn bar(share: f64, width: usize) -> String {
    "█".repeat((share.clamp(0.0, 1.0) * width as f64).round() as usize)
}

fn print_day(d: &DayReport) {
    println!("\n{}   {} active, {} watching", d.date, hm(d.active_min), hm(d.watching_min));
    if let (Some(a), Some(b)) = (&d.first_use, &d.last_use) {
        println!("First use {a}, last use {b}, {} breaks, {} app switches", d.breaks, num(d.switches));
    }
    print!("Several things at once: {}% of the time", num(d.multitasking_pct));
    println!("{}", d.steadiness.map_or(String::new(), |s| format!("   Steadiness: {} of 100", num(s))));

    if d.readings.areas.iter().any(|a| a.pressure.is_some()) {
        println!("\nWeak points   (50 is your usual, higher is more pressure)");
        for a in &d.readings.areas {
            match a.pressure {
                Some(p) => println!("  {:<22} {:>3}  {:<20} {}", a.name, num(p), bar(p / 100.0, 20), a.level),
                None => println!("  {:<22}   -  {}", a.name, a.level),
            }
        }
        if let Some(m) = d.readings.mental_strength {
            println!("  Mental strength today: {} of 100 (higher is stronger)", num(m));
        }
    }
    if !d.laps.is_empty() {
        println!("\nLaps");
        for l in &d.laps {
            println!("  {} to {}  {:>7}  {}", l.start, l.end, hm(l.minutes as f64), l.mostly);
        }
    }
    for (title, list) in [("Not tracked", &d.not_tracked), ("Away", &d.away)] {
        if !list.is_empty() {
            println!("\n{title}");
            list.iter().for_each(|l| println!("  {} to {}  {:>7}  {}", l.start, l.end, hm(l.minutes as f64), l.mostly));
        }
    }
    if let Some(m) = d.asleep_min {
        println!("\nAsleep: {}", hm(m));
    }
    if !d.hours.is_empty() {
        println!("\nHours{}", d.peak_hour.map_or(String::new(), |h| format!("   (peak at {h:02}:00)")));
        for h in &d.hours {
            println!("  {:02}:00  {:<30} {}", h.hour, bar(h.active_min / 60.0, 30), hm(h.active_min));
        }
    }
    if !d.kinds.is_empty() {
        println!("\nKinds of activity");
        d.kinds.iter().for_each(|k| println!("  {:<22} {:>7}", k.0, hm(k.1)));
    }
    if !d.apps.is_empty() {
        println!("\nApps                      in front  visible    sound");
        for a in d.apps.iter().take(12) {
            let name: String = a.app.chars().take(24).collect();
            println!("  {:<24}{:>8} {:>8} {:>8}", name, hm(a.front_min), hm(a.visible_min), hm(a.sound_min));
        }
    }
    if !d.used_together.is_empty() {
        println!("\nUsed together");
        d.used_together.iter().for_each(|p| println!("  {} + {}  {}", p.apps[0], p.apps[1], hm(p.minutes as f64)));
    }
    if !d.notes.is_empty() {
        println!();
        d.notes.iter().for_each(|n| println!("- {n}"));
    }
    println!("\nThese are hints from your own data, not a diagnosis.\n");
}

fn print_patterns(p: &analyze::Patterns) {
    println!("\n{} to {}   {} days with data, {} check-ins", p.from, p.to, p.days.len(), p.checkins);
    if !p.weak_points.is_empty() {
        println!("\nHow often each area was under more pressure than usual");
        for w in &p.weak_points {
            println!("  {:<22} {:>2} of {:<2} days  {}", w.name, w.days_high, w.days_rated, bar(w.days_high as f64 / w.days_rated.max(1) as f64, 20));
        }
    }
    if !p.days.is_empty() {
        println!("\nDay          active  steady  strength");
        for d in p.days.iter().rev().take(14) {
            let n = |x: Option<f64>| x.map_or("-".into(), num);
            println!("  {}  {:>7} {:>6} {:>8}", d.date, hm(d.active_min), n(d.steadiness), n(d.mental_strength));
        }
    }
    if !p.notes.is_empty() {
        println!();
        p.notes.iter().for_each(|n| println!("- {n}"));
    }
    println!("\nThese are hints from your own data, not a diagnosis.\n");
}

fn print_week(w: &analyze::Week) {
    println!("\nWeek {} to {}   {} days with data", w.from, w.to, w.days_with_data);
    let before = |x: Option<String>| x.map_or(String::new(), |x| format!("   (before: {x})"));
    println!("  Active a day      {}{}", hm(w.active_min_a_day), before(w.active_min_a_day_before.map(hm)));
    if let Some(m) = w.mental_strength {
        println!("  Mental strength   {}{}", num(m), before(w.mental_strength_before.map(num)));
    }
    if let Some(m) = w.asleep_min {
        println!("  Asleep a night    {}", hm(m));
    }
    if !w.areas.is_empty() {
        println!("\nPressure                 this week  before");
        w.areas.iter().for_each(|a| println!("  {:<22} {:>9} {:>7}", a.name, num(a.this_week), num(a.before)));
    }
    if let Some(h) = w.steadiest_hour {
        println!("\nBest hour for hard work: {h:02}:00");
    }
    println!();
    w.notes.iter().chain(&w.last_week).for_each(|n| println!("- {n}"));
    if let Some(t) = &w.try_this {
        println!("\nOne thing to try. {t}");
    }
    println!("\nThese are hints from your own data, not a diagnosis.\n");
}

#[cfg(test)]
mod tests {
    #[test]
    fn clock_times_mean_the_last_time_they_happened() {
        let (a, b) = super::past_times("23:30", "07:10").unwrap();
        assert_eq!((b - a) / 60_000, 460);
        let now = super::store::now_ms();
        assert!(b <= now && now - b < 90_000_000);
        assert!(super::past_times("25:00", "07:10").is_err());
    }
}
