//! Link to a model running on this computer: Ollama, LM Studio, llama.cpp or
//! anything with the same chat API. Other addresses are refused.

use crate::analyze::{self, num};
use crate::store::{Settings, Store};
use anyhow::{Result, bail, ensure};
use serde_json::{Value, json};
use std::time::Duration;

const KNOWN: [&str; 3] = ["http://127.0.0.1:11434", "http://127.0.0.1:1234", "http://127.0.0.1:8080"];

/// Accept only http addresses on this computer.
pub fn check_url(url: &str) -> Result<String> {
    let rest = url.trim().trim_end_matches('/').strip_prefix("http://").unwrap_or("");
    let authority = rest.split('/').next().unwrap_or("");
    let host = if authority.starts_with('[') {
        authority.split_inclusive(']').next().unwrap_or("")
    } else {
        authority.split(':').next().unwrap_or("")
    };
    ensure!(
        matches!(host, "localhost" | "127.0.0.1" | "[::1]") && !authority.contains('@'),
        "the model must run on this computer, for example http://127.0.0.1:11434"
    );
    Ok(format!("http://{}", rest.trim_end_matches("/v1")))
}

/// Ollama can pass a request to its cloud. Those models are not local.
fn is_cloud(name: &str) -> bool {
    let n = name.to_lowercase();
    n.ends_with("-cloud") || n.ends_with(":cloud")
}

fn agent(secs: u64) -> ureq::Agent {
    ureq::Agent::config_builder()
        .timeout_global(Some(Duration::from_secs(secs)))
        .timeout_connect(Some(Duration::from_millis(400)))
        .max_redirects(0)
        .proxy(None) // never through a proxy
        .build()
        .into()
}

pub fn find(set: &Settings) -> Result<(String, String)> {
    let urls = if set.model_url.is_empty() { KNOWN.map(String::from).to_vec() } else { vec![check_url(&set.model_url)?] };
    let mut cloud_only = false;
    for url in urls {
        let Ok(mut r) = agent(3).get(format!("{url}/v1/models")).call() else { continue };
        let Ok(v) = r.body_mut().read_json::<Value>() else { continue };
        let names: Vec<&str> = v["data"].as_array().into_iter().flatten().filter_map(|m| m["id"].as_str()).collect();
        if !set.model_name.is_empty() {
            ensure!(!is_cloud(&set.model_name), "{} runs in the cloud, not on this computer", set.model_name);
            if names.contains(&set.model_name.as_str()) {
                return Ok((url, set.model_name.clone()));
            }
            continue;
        }
        if let Some(n) = names.iter().find(|n| !is_cloud(n) && !n.contains("embed")) {
            return Ok((url, n.to_string()));
        }
        cloud_only |= names.iter().any(|n| is_cloud(n));
    }
    if cloud_only {
        bail!("only cloud models were found. Install a local one, for example: ollama pull llama3.2");
    }
    bail!("no local model found. Start Ollama or LM Studio, then try again")
}

/// A short plain summary, small enough for a small model.
pub fn summary(s: &Store) -> Result<String> {
    let today = analyze::parse_day("today")?;
    let mut d = analyze::day(s, today)?;
    let mut label = "TODAY";
    // Early in the day there is little to say, so use the last day with readings.
    if d.readings.mental_strength.is_none() {
        for back in 1..=7 {
            let e = analyze::day(s, today - back)?;
            if e.readings.mental_strength.is_some() {
                (d, label) = (e, "MOST RECENT FULL DAY");
                break;
            }
        }
    }
    let p = analyze::patterns(s, 28)?;
    let mut o = format!(
        "{label} {}: active {} min, watching {} min, {} work laps, {} breaks, {} app switches, multitasking {}% of the time.\n",
        d.date, num(d.active_min), num(d.watching_min), d.laps.len(), d.breaks, num(d.switches), num(d.multitasking_pct)
    );
    let list = |v: Vec<String>| v.join("; ");
    o += &format!("Kinds of activity: {}\n", list(d.kinds.iter().map(|k| format!("{} {} min", k.0, num(k.1))).collect()));
    o += &format!("Top apps: {}\n", list(d.apps.iter().take(6).map(|a| format!("{} {} min", a.app, num(a.front_min))).collect()));
    for a in &d.readings.areas {
        o += &match a.pressure {
            Some(x) => format!("{}: {} of 100, {} (50 is usual, higher is more pressure)\n", a.name, num(x), a.level),
            None => format!("{}: not enough data yet\n", a.name),
        };
    }
    if let Some(m) = d.readings.mental_strength {
        o += &format!("Mental strength: {} of 100 (50 is usual, higher is stronger)\n", num(m));
    }
    if let Some(c) = d.checkins.last() {
        o += &format!("Their check-in: mood {}/5, energy {}/5, stress {}/5\n", c.mood, c.energy, c.stress);
    }
    o += &format!("Notes for that day: {}\nPatterns, last 28 days: {}\n", d.notes.join(" "), p.notes.join(" "));
    Ok(o)
}

pub fn ask(s: &Store, question: &str) -> Result<String> {
    let question: String = question.chars().take(2000).collect();
    ensure!(!question.trim().is_empty(), "ask a question");
    let (url, model) = find(&s.settings())?;
    let body = json!({
        "model": model,
        "stream": false,
        "temperature": 0.3,
        "messages": [
            {"role": "system", "content": "You help one person understand their own computer use and mental load. \
              Use only the data given. If the data does not answer the question, say so. Write short, plain sentences. \
              Never diagnose or name a condition. Suggest at most two small, practical steps. \
              If they mention wanting to hurt themselves, tell them to contact local emergency help or someone they trust now."},
            {"role": "user", "content": format!("DATA\n{}\nQUESTION\n{question}", summary(s)?)}
        ]
    });
    let mut r = agent(180).post(format!("{url}/v1/chat/completions")).send_json(&body)?;
    let v: Value = r.body_mut().read_json()?;
    match v["choices"][0]["message"]["content"].as_str() {
        Some(t) => Ok(t.trim().to_string()),
        None => bail!("the model gave no answer"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_this_computer() {
        assert_eq!(check_url("http://localhost:11434/v1/").unwrap(), "http://localhost:11434");
        assert!(check_url("http://[::1]:1234").is_ok());
        for bad in ["https://api.example.com", "http://localhost.evil.com", "http://localhost@evil.com", "http://10.0.0.5:1234", "", "http://127.0.0.1@evil.com:80"] {
            assert!(check_url(bad).is_err(), "{bad}");
        }
        assert!(is_cloud("gpt-oss:120b-cloud") && is_cloud("x:cloud") && !is_cloud("llama3.2:3b"));
    }
}
