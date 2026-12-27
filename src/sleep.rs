//! Reads sleep times from a file exported by a watch or phone app.
//! Works with CSV files that have a start and an end column, Fitbit JSON, and the
//! Apple Health export.xml. Files are read line by line, because they can be very large.

use crate::store::{Sleep, Store, now_ms};
use anyhow::{Context, Result, bail, ensure};
use jiff::{Timestamp, civil::DateTime, tz::TimeZone};
use std::io::{BufRead, BufReader, Read};
use std::path::Path;

/// Returns how many nights were saved and how many rows could not be used.
pub fn import(s: &Store, path: &Path) -> Result<(usize, usize)> {
    let mut f = BufReader::new(std::fs::File::open(path).with_context(|| format!("cannot open {}", path.display()))?);
    let kind = path.extension().unwrap_or_default().to_string_lossy().to_lowercase();
    let (parts, bad) = match kind.as_str() {
        "xml" => apple(&mut f)?,
        "json" => fitbit(&mut f)?,
        "csv" | "txt" => csv(&mut f)?,
        _ => bail!("use a .csv, .json (Fitbit) or .xml (Apple Health) file"),
    };
    ensure!(!parts.is_empty(), "no sleep times were found in that file");
    let (mut saved, mut skipped) = (0, bad);
    let tx = s.db.unchecked_transaction()?;
    for n in nights(parts) {
        match s.add_sleep(&n) {
            Ok(()) => saved += 1,
            Err(_) => skipped += 1,
        }
    }
    tx.commit()?;
    Ok((saved, skipped))
}

/// Join parts of one night that are less than an hour apart, and count overlaps once.
fn nights(mut parts: Vec<Sleep>) -> Vec<Sleep> {
    parts.sort_by_key(|p| p.start);
    let mut out: Vec<Sleep> = Vec::new();
    for p in parts {
        match out.last_mut() {
            Some(l) if p.start - l.end < 3_600_000 => {
                let len = (p.end - p.start).max(1) as f64;
                let new = (p.end - p.start.max(l.end)).max(0) as f64 / len;
                l.asleep_min += p.asleep_min * new;
                l.end = l.end.max(p.end);
            }
            _ => out.push(p),
        }
    }
    out
}

fn time(text: &str) -> Option<i64> {
    let t = text.trim().trim_matches('"').trim();
    if let Ok(n) = t.parse::<i64>() {
        return match n {
            1_000_000_000..=9_999_999_999 => Some(n * 1000), // seconds
            1_000_000_000_000..=9_999_999_999_999 => Some(n),
            _ => None,
        };
    }
    if let Ok(z) = t.parse::<Timestamp>() {
        return Some(z.as_millisecond());
    }
    for f in ["%Y-%m-%d %H:%M:%S %z", "%Y-%m-%d %H:%M:%S%:z", "%Y-%m-%dT%H:%M:%S%.f%:z"] {
        if let Ok(z) = Timestamp::strptime(f, t) {
            return Some(z.as_millisecond());
        }
    }
    let local = |d: DateTime| TimeZone::system().to_timestamp(d).ok().map(|t| t.as_millisecond());
    if let Ok(d) = t.parse::<DateTime>() {
        return local(d);
    }
    ["%Y-%m-%d %H:%M", "%Y/%m/%d %H:%M", "%Y/%m/%d %H:%M:%S", "%Y-%m-%d %I:%M %p", "%Y-%m-%d %I:%M:%S %p"]
        .iter()
        .find_map(|f| DateTime::strptime(f, t).ok())
        .and_then(local)
}

fn part(start: &str, end: &str, asleep: Option<f64>, source: &str) -> Option<Sleep> {
    let (a, b) = (time(start)?, time(end)?);
    let min = (b - a) as f64 / 60_000.0;
    (min > 0.0 && min <= 1200.0 && b <= now_ms()).then(|| Sleep {
        start: a, end: b, asleep_min: asleep.filter(|m| *m > 0.0 && *m <= min).unwrap_or(min), source: source.into(),
    })
}

fn cells(line: &str, sep: char) -> Vec<String> {
    let (mut out, mut cur, mut quoted) = (Vec::new(), String::new(), false);
    for c in line.chars() {
        match c {
            '"' => quoted = !quoted,
            c if c == sep && !quoted => out.push(std::mem::take(&mut cur)),
            c => cur.push(c),
        }
    }
    out.push(cur);
    out
}

fn csv(f: &mut impl BufRead) -> Result<(Vec<Sleep>, usize)> {
    let (mut out, mut bad) = (Vec::new(), 0);
    let mut head: Option<(char, usize, usize, Option<usize>)> = None;
    for line in f.lines() {
        let line = line.context("the file is not plain text")?;
        let Some((sep, a, b, asleep)) = head else {
            // Some apps put a title or two above the column names.
            let sep = *[',', ';', '\t'].iter().max_by_key(|s| line.matches(**s).count()).unwrap();
            let names: Vec<String> = cells(&line, sep).iter().map(|c| c.trim_start_matches('\u{feff}').trim().to_lowercase()).collect();
            let find = |words: &[&str]| words.iter().find_map(|w| names.iter().position(|n| n.contains(w)));
            if let (Some(a), Some(b)) = (
                find(&["start", "bedtime", "fell asleep", "asleep at", "from"]),
                find(&["end", "wake", "woke", "awake at", "to"]),
            ) && a != b
            {
                head = Some((sep, a, b, find(&["minutes asleep", "asleep_min", "asleep min"])));
            }
            continue;
        };
        if line.trim().is_empty() {
            continue;
        }
        let c = cells(&line, sep);
        let got = c.get(a).zip(c.get(b)).and_then(|(x, y)| {
            part(x, y, asleep.and_then(|i| c.get(i)).and_then(|m| m.trim().parse().ok()), "file")
        });
        match got {
            Some(p) => out.push(p),
            None => bad += 1,
        }
    }
    ensure!(head.is_some(), "the file needs a column for the start and one for the end of sleep");
    Ok((out, bad))
}

fn fitbit(f: &mut impl Read) -> Result<(Vec<Sleep>, usize)> {
    let v: serde_json::Value = serde_json::from_reader(f).context("that is not a JSON file")?;
    let list = v.as_array().or_else(|| v["sleep"].as_array()).context("no list of sleep records in that file")?;
    let (mut out, mut bad) = (Vec::new(), 0);
    for n in list {
        let t = |k: &str| n[k].as_str().unwrap_or("");
        match part(t("startTime"), t("endTime"), n["minutesAsleep"].as_f64(), "fitbit") {
            Some(p) => out.push(p),
            None => bad += 1,
        }
    }
    Ok((out, bad))
}

fn apple(f: &mut impl BufRead) -> Result<(Vec<Sleep>, usize)> {
    let (mut out, mut bad) = (Vec::new(), 0);
    let mut line = Vec::new();
    loop {
        line.clear();
        if f.read_until(b'>', &mut line)? == 0 {
            break;
        }
        let l = String::from_utf8_lossy(&line);
        // "InBed" and "Awake" are not sleep.
        if !l.contains("HKCategoryTypeIdentifierSleepAnalysis") || !l.contains("SleepAnalysisAsleep") {
            continue;
        }
        let get = |k: &str| l.split_once(&format!("{k}=\"")).and_then(|x| x.1.split_once('"')).map_or("", |x| x.0);
        match part(get("startDate"), get("endDate"), None, "apple") {
            Some(p) => out.push(p),
            None => bad += 1,
        }
    }
    Ok((out, bad))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_the_three_kinds() {
        let (v, bad) = csv(&mut "Sleep as CSV\nDate;Sleep start;Sleep end;Minutes asleep\nx;2026-03-01 23:10;2026-03-02 07:00;440\nx;;;\n".as_bytes()).unwrap();
        assert_eq!((v.len(), bad, v[0].asleep_min), (1, 1, 440.0));
        assert_eq!((v[0].end - v[0].start) / 60_000, 470);

        let j = r#"[{"startTime":"2026-03-01T23:10:30.000","endTime":"2026-03-02T07:00:00.000","minutesAsleep":401}]"#;
        assert_eq!(fitbit(&mut j.as_bytes()).unwrap().0[0].asleep_min, 401.0);

        let row = |v: &str, a: &str, b: &str| format!(r#"<Record type="HKCategoryTypeIdentifierSleepAnalysis" sourceName="Watch" startDate="2026-03-{a} +0100" endDate="2026-03-{b} +0100" value="HKCategoryValueSleepAnalysis{v}"/>"#);
        let x = format!("<HealthData>\n{}\n{}\n{}\n</HealthData>",
            row("InBed", "01 22:30:00", "02 07:30:00"), row("AsleepCore", "01 23:00:00", "02 03:00:00"), row("AsleepREM", "02 03:20:00", "02 07:00:00"));
        let (v, _) = apple(&mut x.as_bytes()).unwrap();
        let n = nights(v);
        assert_eq!((n.len(), n[0].asleep_min, (n[0].end - n[0].start) / 60_000), (1, 460.0, 480));
    }

    #[test]
    fn overlapping_parts_count_once() {
        let p = |a: i64, b: i64| Sleep { start: a * 60_000, end: b * 60_000, asleep_min: (b - a) as f64, source: String::new() };
        let n = nights(vec![p(0, 100), p(50, 150)]);
        assert_eq!((n.len(), n[0].asleep_min), (1, 150.0));
    }
}
