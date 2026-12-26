//! Local HTTP API and MCP over HTTP. Listens on this computer only.

use crate::collect::Shared;
use crate::store::{Checkin, Reaction, Settings, Store, now_ms};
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

async fn guard(State((app, port)): State<(App, u16)>, req: Request, next: Next) -> Response {
    let docker = app.settings.lock().unwrap().docker;
    if !allowed(req.headers(), port, docker) {
        return Fail(StatusCode::FORBIDDEN, "only this computer may ask".into()).into_response();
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

GET  /api/now                      what is happening right now
GET  /api/day?date=today           one day: laps, apps, multitasking, six readings
GET  /api/patterns?days=28         weak points, peak hours, trends
GET  /api/timeline?date=today      what was in front, in order
GET  /api/evidence                 the studies behind the readings
GET  /api/settings                 settings
POST /api/settings                 change settings, for example {\"camera\": true}
POST /api/pause                    {\"minutes\": 30}, or {} until resumed
POST /api/resume
POST /api/checkin                  {\"mood\": 4, \"energy\": 3, \"stress\": 2, \"note\": \"\"}
POST /api/reaction                 {\"median_ms\": 280, \"lapses\": 0, \"trials\": 10}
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
    store.save_settings(&set)?;
    if let Some(app) = app {
        *app.settings.lock().unwrap() = set.clone();
    }
    Ok(set)
}

fn router(app: App, port: u16) -> Router {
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
        .route("/api/ask", post(|Json(p): Json<Value>| async move {
            with(move |s| Ok(json!({ "answer": model::ask(s, p["question"].as_str().unwrap_or(""))? }))).await
        }))
        .route("/api/delete", post(|Json(p): Json<Value>| async move { with(move |s| delete(s, p["date"].as_str().unwrap_or("?"))).await }))
        .route("/api/stop", post(|State(a): State<App>, Json(_): Json<Value>| async move {
            a.stop.store(true, Ordering::Relaxed);
            Json(json!({ "stopping": true }))
        }))
        .nest_service("/mcp", mcp)
        .layer(from_fn_with_state((app.clone(), port), guard))
        .with_state(app)
}

pub fn delete(s: &Store, date: &str) -> Result<()> {
    if date == "all" {
        s.delete(0, i64::MAX)?;
        s.db.execute_batch("VACUUM")?;
        return Ok(());
    }
    let (a, b) = analyze::day_range(analyze::parse_day(date)?);
    s.delete(a, b)
}

pub async fn run(app: App, listener: tokio::net::TcpListener) -> Result<()> {
    let port = listener.local_addr()?.port();
    let stop = app.clone();
    let wait = async move {
        loop {
            tokio::select! {
                _ = tokio::signal::ctrl_c() => stop.stop.store(true, Ordering::Relaxed),
                _ = tokio::time::sleep(std::time::Duration::from_millis(500)) => {}
            }
            if stop.stop.load(Ordering::Relaxed) {
                break;
            }
        }
    };
    axum::serve(listener, router(app, port)).with_graceful_shutdown(wait).await?;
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
    fn settings_are_checked() {
        let s = Store::memory();
        assert!(change(None, &s, &json!({ "camera": true })).unwrap().camera);
        assert!(s.settings().camera);
        assert!(change(None, &s, &json!({ "nope": 1 })).is_err());
        assert!(change(None, &s, &json!({ "model_url": "https://example.com" })).is_err());
        assert!(change(None, &s, &json!({ "categories": { "X": "Fun" } })).is_err());
    }
}
