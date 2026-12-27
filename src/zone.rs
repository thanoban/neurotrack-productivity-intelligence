//! Local time. The offset is saved when it changes, so a trip or a clock change
//! does not move older days. For data older than that, the computer's own rules are used.

use crate::store::Store;
use anyhow::Result;
use jiff::{civil::Date, tz::TimeZone};

const EPOCH: Date = jiff::civil::date(1970, 1, 1);

/// Minutes to add to UTC for local time, by this computer's rules.
pub fn system(ms: i64) -> i64 {
    let ts = jiff::Timestamp::from_millisecond(ms).unwrap_or(jiff::Timestamp::UNIX_EPOCH);
    TimeZone::system().to_offset(ts).seconds() as i64 / 60
}

pub fn date_of(day: i64) -> Date {
    EPOCH.checked_add(jiff::Span::new().days(day)).unwrap_or(EPOCH)
}

pub fn parse_date(s: &str) -> Result<i64> {
    let d: Date = s.parse().map_err(|_| anyhow::anyhow!("use a date like 2026-01-31, today or yesterday"))?;
    Ok(EPOCH.until(d)?.get_days() as i64)
}

pub struct Zones {
    rows: Vec<(i64, i64)>, // from this minute, offset
    rule: fn(i64) -> i64,
}

impl Zones {
    pub fn load(s: &Store) -> Result<Self> {
        let rows = s
            .db
            .prepare_cached("SELECT minute,off FROM zone ORDER BY minute")?
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
            .collect::<rusqlite::Result<_>>()?;
        Ok(Self { rows, rule: system })
    }

    /// Only this computer's rules, with no saved changes.
    #[cfg(test)]
    pub fn rules() -> Self {
        Self { rows: Vec::new(), rule: system }
    }

    pub fn off(&self, minute: i64) -> i64 {
        match self.rows.partition_point(|r| r.0 <= minute) {
            0 => (self.rule)(minute * 60_000),
            n => self.rows[n - 1].1,
        }
    }

    pub fn day_of(&self, ms: i64) -> i64 {
        let m = ms.div_euclid(60_000);
        (m + self.off(m)).div_euclid(1440)
    }

    /// Minute of the local day.
    pub fn at(&self, ms: i64) -> i64 {
        let m = ms.div_euclid(60_000);
        (m + self.off(m)).rem_euclid(1440)
    }

    pub fn clock(&self, ms: i64) -> String {
        clock(self.at(ms))
    }

    /// Stretches of minutes that share one offset.
    pub fn segments(&self, from: i64, to: i64) -> Vec<(i64, i64, i64)> {
        let mut cuts = vec![from];
        let known = self.rows.first().map_or(i64::MAX, |r| r.0);
        let mut m = from.div_euclid(60) * 60 + 60;
        while m < to.min(known) {
            cuts.push(m);
            m += 60;
        }
        cuts.extend(self.rows.iter().map(|r| r.0).filter(|m| *m > from && *m < to));
        let mut out: Vec<(i64, i64, i64)> = Vec::new();
        for (i, &a) in cuts.iter().enumerate() {
            let b = cuts.get(i + 1).copied().unwrap_or(to);
            let off = self.off(a);
            match out.last_mut() {
                Some(l) if l.2 == off => l.1 = b,
                _ if b > a => out.push((a, b, off)),
                _ => {}
            }
        }
        out
    }

    /// First UTC minute of a local day.
    pub fn start(&self, day: i64) -> i64 {
        let want = day * 1440;
        let (a, b) = (want - 15 * 60, want + 15 * 60);
        self.segments(a, b).into_iter().map(|(a, b, off)| (a.max(want - off), b)).find(|(m, b)| m < b).map_or(want, |x| x.0)
    }

    /// First and last UTC millisecond of a local day.
    pub fn range(&self, day: i64) -> (i64, i64) {
        (self.start(day) * 60_000, self.start(day + 1) * 60_000)
    }
}

pub fn clock(minute_of_day: i64) -> String {
    format!("{:02}:{:02}", minute_of_day / 60, minute_of_day % 60)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Berlin in 2026: +60 in winter, +120 from 29 March 01:00 UTC to 25 October 01:00 UTC.
    fn berlin(ms: i64) -> i64 {
        let at = |s: &str| s.parse::<jiff::Timestamp>().unwrap().as_millisecond();
        if (at("2026-03-29T01:00:00Z")..at("2026-10-25T01:00:00Z")).contains(&ms) { 120 } else { 60 }
    }

    #[test]
    fn clock_changes_do_not_move_other_days() {
        let z = Zones { rows: vec![], rule: berlin };
        let len = |s: &str| {
            let (a, b) = z.range(parse_date(s).unwrap());
            (b - a) / 3_600_000
        };
        assert_eq!((len("2026-03-28"), len("2026-03-29"), len("2026-03-30")), (24, 23, 24));
        assert_eq!((len("2026-10-24"), len("2026-10-25"), len("2026-10-26")), (24, 25, 24));
        for d in ["2026-03-28", "2026-03-29", "2026-03-30", "2026-10-25"] {
            let d = parse_date(d).unwrap();
            let (a, b) = z.range(d);
            assert_eq!((z.day_of(a), z.day_of(b - 1), z.clock(a)), (d, d, "00:00".into()));
        }
        // 09:00 local on both sides of the change
        assert_eq!(z.clock("2026-03-28T08:00:00Z".parse::<jiff::Timestamp>().unwrap().as_millisecond()), "09:00");
        assert_eq!(z.clock("2026-03-30T07:00:00Z".parse::<jiff::Timestamp>().unwrap().as_millisecond()), "09:00");
    }

    #[test]
    fn a_trip_keeps_older_days_where_they_were() {
        let trip = parse_date("2026-06-10").unwrap() * 1440;
        let z = Zones { rows: vec![(0, 120), (trip, 330)], rule: berlin };
        assert_eq!(z.off(trip - 1), 120);
        assert_eq!(z.off(trip + 1), 330);
        assert_eq!(z.segments(trip - 100, trip + 100), vec![(trip - 100, trip, 120), (trip, trip + 100, 330)]);
    }
}
