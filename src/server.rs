//! Local HTTP API and MCP over HTTP. Listens on this computer only.

use crate::collect::Shared;
use crate::collect::remind::Nudge;
use crate::store::{Away, Checkin, Reaction, Settings, Sleep, Store, now_ms};
use crate::zone::Zones;
use crate::{analyze, model};
use anyhow::Result;
use axum::extract::{Query, Request, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::middleware::{Next, from_fn_with_state};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use serde::Deserialize;
use serde_json::{Value, json};
use std::sync::{Arc, atomic::Ordering};

type App = Arc<Shared>;

pub struct Fail(StatusCode, String);
impl<E: Into<anyhow::Error>> From<E> for Fail {
    fn from(e: E) -> Self {
        Self(StatusCode::BAD_REQUEST, format!("{:#}", e.into()))
    }
}
impl IntoResponse for Fail {
    fn into_response(self) -> Response {
        (self.0, Json(json!({ "error": self.1 }))).into_response()
    }
}
type Reply = Result<Json<Value>, Fail>;

/// Run blocking work away from the async thread, with its own database connection.
async fn with<T: serde::Serialize + Send + 'static>(f: impl FnOnce(&Store) -> Result<T> + Send + 'static) -> Reply {
    let out = tokio::task::spawn_blocking(move || f(&Store::open()?)).await??;
    Ok(Json(serde_json::to_value(out)?))
}

/// Other websites must not be able to read this data through the browser.
pub fn allowed(h: &HeaderMap, port: u16, docker: bool) -> bool {
    let ok = |host: &str| {
        ["localhost", "127.0.0.1", "[::1]"].iter().any(|n| host == format!("{n}:{port}"))
            || (docker && host == format!("host.docker.internal:{port}"))
    };
    let text = |n: header::HeaderName| h.get(n).map(|v| v.to_str().unwrap_or("?"));
    let host = text(header::HOST).is_some_and(ok);
    let origin = text(header::ORIGIN).is_none_or(|o| o.strip_prefix("http://").is_some_and(ok));
    let site = h.get("sec-fetch-site").is_none_or(|s| s == "same-origin" || s == "none");
    host && origin && site
}

/// The key may come as `Authorization: Bearer KEY` or `X-API-Key: KEY`.
fn has_key(h: &HeaderMap, key: &str) -> bool {
    let text = |n: &str| h.get(n).and_then(|v| v.to_str().ok());
    let given = text("authorization").and_then(|v| v.strip_prefix("Bearer ")).or_else(|| text("x-api-key")).unwrap_or("").trim();
    // Takes the same time however much of it is right.
    given.len() == key.len() && given.bytes().zip(key.bytes()).fold(0, |a, (x, y)| a | (x ^ y)) == 0
}

#[derive(Clone)]
struct Gate {
    app: App,
    port: u16,
    key: Arc<str>,
}

async fn guard(State(Gate { app, port, key }): State<Gate>, req: Request, next: Next) -> Response {
    let (docker, need) = {
        let s = app.settings.lock().unwrap();
        (s.docker, s.require_key)
    };
    if !allowed(req.headers(), port, docker) {
        return Fail(StatusCode::FORBIDDEN, "only this computer may ask".into()).into_response();
    }
    if need && req.uri().path() != "/" && !has_key(req.headers(), &key) {
        return Fail(StatusCode::UNAUTHORIZED, "send the key from: neurotrack key".into()).into_response();
    }
    let mut r = next.run(req).await;
    let h = r.headers_mut();
    h.insert(header::CACHE_CONTROL, "no-store".parse().unwrap());
    h.insert(header::X_CONTENT_TYPE_OPTIONS, "nosniff".parse().unwrap());
    h.insert(header::CONTENT_SECURITY_POLICY, "default-src 'self'; frame-ancestors 'none'".parse().unwrap());
    r
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct Ask {
    date: String,
    days: Option<i64>,
    min_seconds: Option<i64>,
}

const HELP: &str = "NeuroTrack is running.

Send your key with every request: Authorization: Bearer KEY
To see the key, run: neurotrack key

GET  /api/now                      what is happening right now
GET  /api/day?date=today           one day: laps, apps, multitasking, six readings
GET  /api/patterns?days=28         weak points, peak hours, trends
GET  /api/week                     this week against the weeks before
GET  /api/timeline?date=today      what was in front, in order
GET  /api/evidence                 the studies behind the readings
GET  /api/settings                 settings
POST /api/settings                 change settings, for example {\"camera\": true}
POST /api/pause                    {\"minutes\": 30}, or {} until resumed
POST /api/resume
POST /api/checkin                  {\"mood\": 4, \"energy\": 3, \"stress\": 2, \"note\": \"\"}
POST /api/reaction                 {\"median_ms\": 280, \"lapses\": 0, \"trials\": 40, \"speed\": 3.6}
POST /api/away                     {\"kind\": \"meeting\", \"start\": ms, \"end\": ms}, or no times for the last gap
POST /api/sleep                    {\"start\": ms, \"end\": ms}
POST /api/ask                      {\"question\": \"...\"} to your local model
POST /api/delete                   {\"date\": \"2026-01-31\"} or {\"date\": \"all\"}
POST /api/stop
     /mcp                          MCP over HTTP
";

/// Merge changes into the settings, check them, save them and apply them now.
pub fn change(app: Option<&Shared>, store: &Store, patch: &Value) -> Result<Settings> {
    let mut v = serde_json::to_value(store.settings())?;
    let (Some(all), Some(new)) = (v.as_object_mut(), patch.as_object()) else { anyhow::bail!("send a JSON object") };
    for (k, x) in new {
        anyhow::ensure!(all.contains_key(k), "there is no setting called {k}");
        all.insert(k.clone(), x.clone());
    }
    let mut set: Settings = serde_json::from_value(v)?;
    if !set.model_url.is_empty() {
        set.model_url = model::check_url(&set.model_url)?;
    }
    for c in set.categories.values() {
        anyhow::ensure!(crate::category::ALL.contains(&c.as_str()), "use one of: {}", crate::category::ALL.join(", "));
    }
    anyhow::ensure!((20..=240).contains(&set.break_after_min), "break_after_min must be 20 to 240");
    if set.never_record != store.settings().never_record {
        store.clean_titles(&set.never_record)?;
    }
    store.save_settings(&set)?;
    if let Some(app) = app {
        *app.settings.lock().unwrap() = set.clone();
    }
    Ok(set)
}

fn router(app: App, port: u16, key: Arc<str>) -> Router {
    use rmcp::transport::streamable_http_server::{StreamableHttpServerConfig, StreamableHttpService, session::local::LocalSessionManager};
    let mut cfg = StreamableHttpServerConfig::default();
    // No sessions: nothing to keep in memory between calls. The guard below checks hosts.
    cfg.legacy_session_mode = false;
    cfg.json_response = true;
    cfg.allowed_hosts.push("host.docker.internal".into());
    let mcp = StreamableHttpService::new(|| Ok(crate::mcp::Tools), Arc::new(LocalSessionManager::default()), cfg);

    Router::new()
        .route("/", get(|| async { HELP }))
        .route("/api/now", get(|State(a): State<App>| async move {
            let paused_until = a.settings.lock().unwrap().paused_until;
            Json(json!({ "now": *a.now.lock().unwrap(), "paused_until": paused_until, "version": env!("CARGO_PKG_VERSION") }))
        }))
        .route("/api/day", get(|Query(q): Query<Ask>| async move { with(move |s| analyze::day(s, analyze::parse_day(&q.date)?)).await }))
        .route("/api/patterns", get(|Query(q): Query<Ask>| async move { with(move |s| analyze::patterns(s, q.days.unwrap_or(28))).await }))
        .route("/api/week", get(|| async { with(analyze::week).await }))
        .route("/api/timeline", get(|Query(q): Query<Ask>| async move {
            with(move |s| analyze::timeline(s, analyze::parse_day(&q.date)?, true, q.min_seconds.unwrap_or(0))).await
        }))
        .route("/api/evidence", get(|| async { ([(header::CONTENT_TYPE, "application/json")], crate::EVIDENCE) }))
        .route("/api/settings", get(|State(a): State<App>| async move { Json(a.settings.lock().unwrap().clone()) })
            .post(|State(a): State<App>, Json(p): Json<Value>| async move { with(move |s| change(Some(&a), s, &p)).await }))
        .route("/api/pause", post(|State(a): State<App>, Json(p): Json<Value>| async move {
            let until = p["minutes"].as_i64().filter(|m| *m > 0).map_or(-1, |m| now_ms() + m * 60_000);
            with(move |s| change(Some(&a), s, &json!({ "paused_until": until }))).await
        }))
        .route("/api/resume", post(|State(a): State<App>| async move { with(move |s| change(Some(&a), s, &json!({ "paused_until": 0 }))).await }))
        .route("/api/checkin", post(|Json(c): Json<Checkin>| async move { with(move |s| s.add_checkin(&c)).await }))
        .route("/api/reaction", post(|Json(r): Json<Reaction>| async move { with(move |s| s.add_reaction(&r)).await }))
        .route("/api/away", post(|Json(p): Json<Value>| async move {
            let times = p["start"].as_i64().zip(p["end"].as_i64());
            with(move |s| away(s, p["kind"].as_str().unwrap_or(""), times)).await
        }))
        .route("/api/sleep", post(|Json(p): Json<Value>| async move {
            with(move |s| {
                let (Some(start), Some(end)) = (p["start"].as_i64(), p["end"].as_i64()) else { anyhow::bail!("send start and end") };
                s.add_sleep(&Sleep { start, end, asleep_min: (end - start) as f64 / 60_000.0, source: "you".into() })
            }).await
        }))
        .route("/api/remind", post(|State(a): State<App>, Json(p): Json<Value>| async move {
            #[cfg(windows)]
            crate::collect::try_nudge(&a, if p["show"] == "checkin" { Nudge::Checkin } else { Nudge::Break(60) });
            Json(json!({ "shown": true }))
        }))
        .route("/api/ask", post(|Json(p): Json<Value>| async move {
            with(move |s| Ok(json!({ "answer": model::ask(s, p["question"].as_str().unwrap_or(""))? }))).await
        }))
        .route("/api/delete", post(|State(a): State<App>, Json(p): Json<Value>| async move {
            with(move |_| {
                let date = p["date"].as_str().unwrap_or("?");
                // Hold the recorder's own connection, so nothing is written in between.
                let s = a.store.lock().unwrap();
                delete(&s, date)?;
                if date == "all" || analyze::parse_day(date)? == analyze::today() {
                    a.forget.store(true, Ordering::Relaxed);
                }
                Ok(())
            }).await
        }))
        .route("/api/stop", post(|State(a): State<App>, Json(_): Json<Value>| async move {
            a.stop.store(true, Ordering::Relaxed);
            Json(json!({ "stopping": true }))
        }))
        .nest_service("/mcp", mcp)
        .layer(from_fn_with_state(Gate { app: app.clone(), port, key }, guard))
        .with_state(app)
}

pub fn delete(s: &Store, date: &str) -> Result<()> {
    if date == "all" {
        s.delete(0, i64::MAX)?;
        s.db.execute_batch("DELETE FROM kv; DELETE FROM zone; VACUUM")?;
        return Ok(());
    }
    let (a, b) = Zones::load(s)?.range(analyze::parse_day(date)?);
    s.delete(a, b)?;
    s.db.execute("DELETE FROM kv WHERE k='personal'", [])?;
    Ok(())
}

/// Say what a time away was. Without times, the last gap is meant.
pub fn away(s: &Store, kind: &str, times: Option<(i64, i64)>) -> Result<Away> {
    let (start, end) = match times {
        Some(t) => t,
        None => analyze::last_gap(s)?.ok_or_else(|| anyhow::anyhow!("no time away of 5 minutes or more in the last day"))?,
    };
    let a = Away { start, end, kind: kind.to_string() };
    s.add_away(&a)?;
    Ok(a)
}

pub async fn run(app: App, listener: tokio::net::TcpListener, key: String) -> Result<()> {
    let port = listener.local_addr()?.port();
    let stop = app.clone();
    #[cfg(windows)]
    let (mut close, mut off) = (tokio::signal::windows::ctrl_close()?, tokio::signal::windows::ctrl_shutdown()?);
    #[cfg(windows)]
    let closing = async move {
        tokio::select! { _ = close.recv() => {}, _ = off.recv() => {} }
    };
    #[cfg(not(windows))]
    let closing = std::future::pending::<()>();
    let wait = async move {
        tokio::pin!(closing);
        loop {
            tokio::select! {
                _ = tokio::signal::ctrl_c() => stop.stop.store(true, Ordering::Relaxed),
                _ = &mut closing => stop.stop.store(true, Ordering::Relaxed),
                _ = tokio::time::sleep(std::time::Duration::from_millis(500)) => {}
            }
            if stop.stop.load(Ordering::Relaxed) {
                break;
            }
        }
    };
    axum::serve(listener, router(app, port, key.into())).with_graceful_shutdown(wait).await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn h(v: &[(&'static str, &str)]) -> HeaderMap {
        v.iter().map(|(k, v)| (header::HeaderName::from_static(k), v.parse().unwrap())).collect()
    }

    #[test]
    fn other_sites_are_refused() {
        let ok = |v: &[(&'static str, &str)]| allowed(&h(v), 4747, false);
        assert!(ok(&[("host", "localhost:4747")]));
        assert!(ok(&[("host", "127.0.0.1:4747"), ("origin", "http://127.0.0.1:4747"), ("sec-fetch-site", "same-origin")]));
        assert!(!ok(&[]));
        assert!(!ok(&[("host", "evil.com:4747")])); // DNS rebinding
        assert!(!ok(&[("host", "localhost:4747"), ("origin", "https://evil.com")]));
        assert!(!ok(&[("host", "localhost:4747"), ("origin", "null")]));
        assert!(!ok(&[("host", "localhost:4747"), ("sec-fetch-site", "cross-site")]));
        assert!(!ok(&[("host", "localhost:4747"), ("origin", "http://localhost:3000")]));
        assert!(!ok(&[("host", "host.docker.internal:4747")]));
        assert!(allowed(&h(&[("host", "host.docker.internal:4747")]), 4747, true));
    }

    #[test]
    fn a_wrong_key_is_refused() {
        assert!(has_key(&h(&[("authorization", "Bearer abc123")]), "abc123"));
        assert!(has_key(&h(&[("x-api-key", "abc123")]), "abc123"));
        for bad in [&[][..], &[("authorization", "Bearer abc124")], &[("authorization", "abc123")], &[("x-api-key", "abc")]] {
            assert!(!has_key(&h(bad), "abc123"));
        }
    }

    #[test]
    fn new_words_clean_old_titles() {
        let s = Store::memory();
        s.start_span(1, "Chrome", "My Bank").unwrap();
        change(None, &s, &json!({ "never_record": ["bank"] })).unwrap();
        let t: String = s.db.query_row("SELECT title FROM span", [], |r| r.get(0)).unwrap();
        assert_eq!(t, "");
    }

    #[test]
    fn settings_are_checked() {
        let s = Store::memory();
        assert!(change(None, &s, &json!({ "camera": true })).unwrap().camera);
        assert!(s.settings().camera);
        assert!(change(None, &s, &json!({ "nope": 1 })).is_err());
        assert!(change(None, &s, &json!({ "model_url": "https://example.com" })).is_err());
        assert!(change(None, &s, &json!({ "categories": { "X": "Fun" } })).is_err());
    }
}
