//! NeuroTrack: a private, local view of how you work and how it affects your mind.

mod analyze;
mod category;
mod collect;
mod mcp;
mod model;
mod rhythm;
mod server;
mod store;
mod tally;

use analyze::{DayReport, num};
use anyhow::{Context, Result, bail};
use clap::{Parser, Subcommand};
use serde_json::{Value, json};
use std::io::{BufRead, Write};
use std::time::{Duration, Instant};
use store::{Checkin, Store};

pub const EVIDENCE: &str = include_str!("../data/evidence.json");
const PORT: u16 = 4747;

#[derive(Parser)]
#[command(name = "neurotrack", version, about = "A private, local view of how you work and how it affects your mind")]
struct Cli {
    #[command(subcommand)]
    cmd: Option<Cmd>,
    /// Port of the local API
    #[arg(long, global = true, default_value_t = PORT, env = "NEUROTRACK_PORT")]
    port: u16,
}

#[derive(Subcommand)]
enum Cmd {
    /// Start tracking (this is the default)
    Start,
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
    /// Pause tracking, for some minutes or until you resume
    Pause { minutes: Option<i64> },
    /// Resume tracking
    Resume,
    /// Turn the camera on or off (off by default)
    Camera { switch: Switch },
    /// Save how you feel, each from 1 to 5: mood energy stress
    Checkin {
        /// 1 very low, 5 very good
        mood: i64,
        /// 1 empty, 5 full
        energy: i64,
        /// 1 calm, 5 very stressed
        stress: i64,
        /// Anything you want to remember
        #[arg(default_value = "")]
        note: String,
    },
    /// One-minute reaction check
    React,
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
    match cli.cmd.unwrap_or(Cmd::Start) {
        Cmd::Start => start(port),
        Cmd::Mcp => runtime()?.block_on(mcp::stdio()),
        Cmd::Stop => {
            call(port, "stop", Some(json!({})))?;
            println!("Stopped.");
            Ok(())
        }
        Cmd::Status => {
            let v = call(port, "now", None)?;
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
        Cmd::Pause { minutes } => {
            let until = minutes.filter(|m| *m > 0).map_or(-1, |m| store::now_ms() + m * 60_000);
            set(port, json!({ "paused_until": until }))?;
            println!("{}", minutes.map_or("Paused until you resume.".into(), |m| format!("Paused for {m} minutes.")));
            Ok(())
        }
        Cmd::Resume => {
            set(port, json!({ "paused_until": 0 }))?;
            println!("Tracking again.");
            Ok(())
        }
        Cmd::Camera { switch } => {
            let on = switch == Switch::On;
            set(port, json!({ "camera": on }))?;
            println!("{}", if on {
                "Camera on. It only notes if someone is there and how close. No pictures are kept."
            } else {
                "Camera off."
            });
            Ok(())
        }
        Cmd::Checkin { mood, energy, stress, note } => {
            Store::open()?.add_checkin(&Checkin { ts: 0, mood, energy, stress, note })?;
            println!("Saved.");
            Ok(())
        }
        Cmd::React => react(),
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
            set(port, json!({ n: v }))?;
            println!("Saved.");
            Ok(())
        }
        Cmd::Export { file } => export(&file),
        Cmd::Delete { date, yes } => {
            if !yes {
                bail!("this cannot be undone. Run it again with --yes to delete {date}");
            }
            server::delete(&Store::open()?, &date)?;
            println!("Deleted {date}.");
            Ok(())
        }
    }
}

fn start(port: u16) -> Result<()> {
    let rt = runtime()?;
    let listener = match rt.block_on(tokio::net::TcpListener::bind(("127.0.0.1", port))) {
        Ok(l) => l,
        Err(_) if call(port, "now", None).is_ok() => {
            println!("NeuroTrack is already running on http://localhost:{port}");
            return Ok(());
        }
        Err(e) => return Err(e).with_context(|| format!("port {port} is taken. Try --port {}", port + 1)),
    };
    let shared = collect::Shared::new(Store::open()?);
    let threads = collect::start(shared.clone())?;
    let set = shared.settings.lock().unwrap().clone();
    println!("NeuroTrack is running. Everything stays on this computer.\n");
    println!("  API    http://localhost:{port}");
    println!("  MCP    http://localhost:{port}/mcp   or the command: neurotrack mcp");
    println!("  Data   {}", store::home().join("data.db").display());
    println!("  Camera {}", if set.camera { "on" } else { "off" });
    if set.is_paused(store::now_ms()) {
        println!("\nTracking is paused. To resume: neurotrack resume");
    }
    println!("\nIn another terminal: neurotrack day");
    println!("Press Ctrl+C to stop.");
    let r = rt.block_on(server::run(shared, listener));
    for t in threads {
        let _ = t.join(); // saves the last minute
    }
    r
}

/// Ask the running program.
fn call(port: u16, path: &str, body: Option<Value>) -> Result<Value> {
    let agent: ureq::Agent = ureq::Agent::config_builder()
        .timeout_global(Some(Duration::from_secs(5)))
        .proxy(None)
        .http_status_as_error(false)
        .build()
        .into();
    let url = format!("http://127.0.0.1:{port}/api/{path}");
    let r = match body {
        Some(b) => agent.post(url).send_json(b),
        None => agent.get(url).call(),
    };
    let v: Value = r.ok().context("NeuroTrack is not running. Start it with: neurotrack")?.body_mut().read_json()?;
    match v["error"].as_str() {
        Some(e) => bail!("{e}"),
        None => Ok(v),
    }
}

/// Change a setting in the running program, or in the file when it is not running.
fn set(port: u16, patch: Value) -> Result<()> {
    if call(port, "now", None).is_ok() {
        call(port, "settings", Some(patch))?;
    } else {
        server::change(None, &Store::open()?, &patch)?;
    }
    Ok(())
}

fn export(file: &std::path::Path) -> Result<()> {
    let s = Store::open()?;
    anyhow::ensure!(!file.exists(), "{} already exists", file.display());
    let mut out = std::io::BufWriter::new(std::fs::File::create(file)?);
    // Rows are written one at a time, so a large history needs little memory.
    write!(out, "{{")?;
    for (i, table) in ["span", "minute", "app_minute", "checkin", "reaction"].iter().enumerate() {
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

fn react() -> Result<()> {
    println!("Press Enter as soon as you see NOW. It takes about a minute. Press Enter to begin.");
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        for _ in std::io::stdin().lock().lines().map_while(Result::ok) {
            if tx.send(Instant::now()).is_err() {
                break;
            }
        }
    });
    rx.recv()?;
    let mut seed = store::now_ms() as u64 | 1;
    let mut times = Vec::new();
    let begin = Instant::now();
    while times.len() < 12 && begin.elapsed() < Duration::from_secs(90) {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        match rx.recv_timeout(Duration::from_millis(1500 + seed % 4500)) {
            Ok(_) => {
                println!("Too early. Wait for NOW.");
                continue;
            }
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
            Err(e) => return Err(e.into()),
        }
        print!("NOW ");
        std::io::stdout().flush()?;
        let shown = Instant::now();
        let ms = rx.recv_timeout(Duration::from_secs(3)).map(|t| (t - shown).as_secs_f64() * 1000.0).unwrap_or(3000.0);
        if ms >= 100.0 {
            println!("{ms:.0} ms");
            times.push(ms);
        }
    }
    anyhow::ensure!(times.len() >= 5, "not enough answers, nothing saved");
    times.sort_by(f64::total_cmp);
    let r = store::Reaction {
        ts: 0,
        median_ms: times[times.len() / 2],
        lapses: times.iter().filter(|t| **t > 500.0).count() as i64,
        trials: times.len() as i64,
    };
    Store::open()?.add_reaction(&r)?;
    println!("\nYour middle time was {:.0} ms, with {} slow answers. Compare it only with your own earlier results.", r.median_ms, r.lapses);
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
