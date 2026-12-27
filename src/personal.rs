//! Learns which signals follow a person's own check-ins.
//!
//! It starts from the general weights and moves away from them only as far as the
//! check-ins support. The result is used only if, on later days it has not seen, it
//! guesses check-ins better than both the person's own average and the general weights.

use crate::analyze::{self, BASE_DAYS, History, Sig};
use crate::store::{Checkin, Store};
use crate::zone::Zones;
use anyhow::Result;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

pub const NEED: usize = 60;
const LOOK_BACK: i64 = 240;
const HOLD: f64 = 20.0; // how strongly to stay near the general weights
const BETTER: f64 = 0.95;

#[derive(Serialize, Deserialize, Clone, Default, Debug)]
pub struct Personal {
    /// Days with a check-in and enough signals.
    pub days: usize,
    pub days_needed: usize,
    pub in_use: bool,
    /// How much smaller the error is than guessing your average, in %.
    pub better_pct: f64,
    /// Signal name to how much more (above 1) or less (below 1) it counts for you.
    pub factors: BTreeMap<String, f64>,
    day: i64,
    checkins: usize,
}

impl Personal {
    pub fn active(&self) -> Option<&Self> {
        self.in_use.then_some(self)
    }

    pub fn factor(&self, s: Sig) -> f64 {
        self.factors.get(s.text().0).copied().unwrap_or(1.0)
    }

    pub fn note(&self) -> Option<String> {
        if self.in_use {
            Some(format!("Personal weights are on. On days it had not seen, they guessed your check-ins {:.0}% better than your own average would.", self.better_pct))
        } else if self.days >= NEED {
            Some("Personal weights were tested and did not predict your check-ins better, so the general weights stay.".into())
        } else if self.days >= 14 {
            Some(format!("{} of {NEED} check-in days done before the weights can be fitted to you.", self.days))
        } else {
            None
        }
    }
}

/// The latest result. Worked out again at most once a day.
pub fn load(s: &Store) -> Result<Personal> {
    let today = analyze::today();
    let n: usize = s.db.query_row("SELECT count(*) FROM checkin", [], |r| r.get::<_, i64>(0))? as usize;
    if n < 14 {
        return Ok(Personal { days: n, days_needed: NEED, ..Default::default() });
    }
    if let Some(p) = s.get("personal").and_then(|t| serde_json::from_str::<Personal>(&t).ok())
        && p.day == today
        && (p.checkins == n || p.days >= NEED)
    {
        return Ok(p);
    }
    let mut p = learn(s, today)?;
    (p.day, p.checkins, p.days_needed) = (today, n, NEED);
    let _ = s.put("personal", &serde_json::to_string(&p)?);
    Ok(p)
}

/// 0 is a very good day, 12 a very hard one.
fn strain(c: &Checkin) -> f64 {
    ((5 - c.mood) + (5 - c.energy) + (c.stress - 1)) as f64
}

fn learn(s: &Store, today: i64) -> Result<Personal> {
    let z = Zones::load(s)?;
    let (from, to) = (z.range(today - LOOK_BACK).0, z.range(today).1);
    let mut by_day: BTreeMap<i64, f64> = BTreeMap::new();
    for c in s.checkins(from, to)? {
        by_day.insert(z.day_of(c.ts), strain(&c)); // the last one of a day counts
    }
    if by_day.len() < NEED {
        return Ok(Personal { days: by_day.len(), ..Default::default() });
    }
    let h = History::load(s, today - LOOK_BACK - BASE_DAYS, today)?;
    let reactions = s.reactions(from - BASE_DAYS * 86_400_000, to)?;
    let general = analyze::general_weights();
    let sigs: Vec<Sig> = general.keys().copied().collect();
    let base: Vec<f64> = general.values().copied().collect();
    let (mut x, mut y) = (Vec::new(), Vec::new());
    for (day, v) in by_day {
        if let Some(p) = analyze::pushes(&h, day, &reactions) {
            x.push(sigs.iter().map(|s| p.get(s).copied().unwrap_or(0.0)).collect::<Vec<f64>>());
            y.push(v);
        }
    }
    let mut out = Personal { days: x.len(), ..Default::default() };
    if x.len() < NEED {
        return Ok(out);
    }
    // Walk forward: learn from earlier days only, then guess the next ones.
    let first = x.len() * 2 / 3;
    let (mut own, mut avg, mut gen_) = (0.0, 0.0, 0.0);
    let mut fit = Fit::new(&x[..first], &y[..first], &base);
    for i in first..x.len() {
        if (i - first) % 5 == 0 {
            fit = Fit::new(&x[..i], &y[..i], &base);
        }
        own += (y[i] - fit.guess(&x[i], &fit.w)).powi(2);
        gen_ += (y[i] - fit.guess(&x[i], &fit.start)).powi(2);
        avg += (y[i] - fit.mean).powi(2);
    }
    if avg > 0.0 && own < BETTER * avg && own < gen_ {
        let f = Fit::new(&x, &y, &base);
        out.in_use = f.scale > 0.0;
        out.better_pct = (100.0 * (1.0 - own / avg)).round();
        for (i, s) in sigs.iter().enumerate().filter(|(i, _)| f.start[*i] > 0.0) {
            let k = (f.w[i] / f.start[i]).clamp(0.25, 2.5);
            out.factors.insert(s.text().0.to_string(), (k * 100.0).round() / 100.0);
        }
    }
    Ok(out)
}

struct Fit {
    mean: f64,
    scale: f64,
    centre: Vec<f64>,
    start: Vec<f64>, // general weights in check-in units
    w: Vec<f64>,
}

impl Fit {
    fn new(x: &[Vec<f64>], y: &[f64], base: &[f64]) -> Self {
        let (n, k) = (x.len() as f64, base.len());
        let mean = y.iter().sum::<f64>() / n;
        let centre: Vec<f64> = (0..k).map(|j| x.iter().map(|r| r[j]).sum::<f64>() / n).collect();
        let row = |r: &Vec<f64>| -> Vec<f64> { r.iter().zip(&centre).map(|(a, c)| a - c).collect() };
        // How many check-in points one unit of general pressure is worth.
        let (mut sy, mut ss) = (0.0, 0.0);
        for (r, y) in x.iter().zip(y) {
            let p: f64 = row(r).iter().zip(base).map(|(a, b)| a * b).sum();
            sy += p * (y - mean);
            ss += p * p;
        }
        let scale = if ss > 1e-9 { (sy / ss).max(0.0) } else { 0.0 };
        let start: Vec<f64> = base.iter().map(|b| b * scale).collect();
        // Ridge regression around `start`: (X'X + HOLD) d = X'(y - X start)
        let mut a = vec![vec![0.0; k + 1]; k];
        for (r, y) in x.iter().zip(y) {
            let r = row(r);
            let left = y - mean - r.iter().zip(&start).map(|(a, b)| a * b).sum::<f64>();
            for i in 0..k {
                for j in 0..k {
                    a[i][j] += r[i] * r[j];
                }
                a[i][k] += r[i] * left;
            }
        }
        (0..k).for_each(|i| a[i][i] += HOLD);
        let w = solve(a).iter().zip(&start).map(|(d, s)| s + d).collect();
        Self { mean, scale, centre, start, w }
    }

    fn guess(&self, x: &[f64], w: &[f64]) -> f64 {
        self.mean + x.iter().zip(&self.centre).zip(w).map(|((x, c), w)| (x - c) * w).sum::<f64>()
    }
}

/// Gaussian elimination. The matrix is positive definite, so no pivoting is needed.
fn solve(mut a: Vec<Vec<f64>>) -> Vec<f64> {
    let k = a.len();
    for i in 0..k {
        for r in i + 1..k {
            let f = a[r][i] / a[i][i];
            let top = a[i].clone();
            a[r].iter_mut().zip(&top).skip(i).for_each(|(x, t)| *x -= f * t);
        }
    }
    let mut v = vec![0.0; k];
    for i in (0..k).rev() {
        v[i] = (a[i][k] - (i + 1..k).map(|j| a[i][j] * v[j]).sum::<f64>()) / a[i][i];
    }
    v
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::now_ms;

    fn data(follow: bool) -> Store {
        let s = Store::memory();
        // Hard days come in no simple order.
        let hard = |i: i64| (i * i * 7 + i * 3) % 11 < 4;
        crate::analyze::tests::fake(&s, 130, hard);
        let today = analyze::today();
        for i in 1..=95 {
            let bad = if follow { hard(i) } else { (i * 13 + i * i * 5) % 7 < 3 };
            let ts = Zones::rules().range(today - i).0 + 17 * 3_600_000;
            assert!(ts < now_ms());
            let v = if bad { (2, 2, 4) } else { (4, 4, 2) };
            s.db.execute("INSERT INTO checkin VALUES(?1,?2,?3,?4,'')", (ts, v.0, v.1, v.2)).unwrap();
        }
        s
    }

    #[test]
    fn weights_are_used_only_when_they_predict() {
        let p = load(&data(true)).unwrap();
        assert!(p.days >= NEED && p.in_use && p.better_pct > 20.0, "{p:?}");
        assert!(p.factors.values().all(|f| (0.25..=2.5).contains(f)));
        let p = load(&data(false)).unwrap();
        assert!(!p.in_use, "{p:?}");
        assert!(p.note().unwrap().contains("general weights stay"));
    }

    #[test]
    fn too_few_checkins_change_nothing() {
        let p = load(&Store::memory()).unwrap();
        assert!(p.active().is_none() && p.note().is_none());
    }

    #[test]
    fn equations_are_solved() {
        let v = solve(vec![vec![2.0, 1.0, 5.0], vec![1.0, 3.0, 10.0]]);
        assert!((v[0] - 1.0).abs() < 1e-9 && (v[1] - 3.0).abs() < 1e-9);
    }
}
