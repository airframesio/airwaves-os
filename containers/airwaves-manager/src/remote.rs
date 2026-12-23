//! Remote control from the owner's Airframes account (optional, off by default).
//!
//! When the owner turns on "Allow remote control" here, and the device is
//! linked to an Airframes account on a plan that includes it, the manager
//! keeps one outbound WebSocket to `$AIRFRAMES_API/devices/connect`
//! (authenticated with the device token). The web app, Desktop and Mobile
//! send manager API requests through it; the manager runs them against its
//! own API on localhost and sends the answers back. Nothing listens for
//! inbound connections, so it works behind any router.
//!
//! Guard rails:
//! - The switch lives in /etc/airwaves/remote.json, only changes here (never
//!   through the relay, never from a backup restore) and is off by default.
//! - Some calls are refused even when Airframes sends them: this switch, the
//!   web terminal, turning SSH on, sign-in and sign-out, pairing fleet nodes,
//!   install to disk.
//! - The control app shows a banner while a remote session is active and
//!   lists recent remote changes; Airframes keeps an audit log too.
//!
//! Protocol (api-server src/devices/remote/remote-protocol.ts): JSON text
//! frames. We send `{t:"hello"}` and `{t:"res",id,status,content_type,body}`
//! for each `{t:"req",id,method,path,query,body,actor}`; bodies are base64.
//!
//! Routes:
//! - GET /api/v1/remote -> status (enabled, connected, session, recent)
//! - PUT /api/v1/remote { enabled } -> status

use std::collections::VecDeque;
use std::path::PathBuf;
use std::time::{Duration, Instant};

use axum::http::HeaderMap;
use axum::Json;
use base64::Engine;
use futures::{SinkExt, StreamExt};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use tokio::sync::{mpsc, Mutex, Notify};
use tokio_tungstenite::tungstenite::{self, client::IntoClientRequest, Message};

use crate::error::AppError;
use crate::AppState;

/// Header the relay sets on the requests it runs, so handlers can tell.
pub const REMOTE_HEADER: &str = "x-airwaves-remote";
/// A session counts as active this long after the last remote request.
const SESSION_WINDOW: Duration = Duration::from_secs(120);
/// Largest answer sent back (base64 grows it by a third; the server takes 4 MB).
const MAX_BODY: usize = 2_900_000;
const RECENT: usize = 20;

#[derive(Debug, Default, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct Settings {
    pub enabled: bool,
}

fn settings_path() -> PathBuf {
    std::env::var("AIRWAVES_CONFIG_DIR")
        .ok()
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("/etc/airwaves"))
        .join("remote.json")
}

pub async fn load_settings() -> Settings {
    match tokio::fs::read(settings_path()).await {
        Ok(b) => serde_json::from_slice(&b).unwrap_or_default(),
        Err(_) => Settings::default(),
    }
}

/// Serializes saves, so two writers never share or truncate a temporary file.
/// A plain mutex held inside one blocking task: cancelling the caller cannot
/// release it while a write is still running.
static SAVE: std::sync::Mutex<()> = std::sync::Mutex::new(());

async fn save_settings(s: &Settings) -> Result<(), AppError> {
    let bytes = serde_json::to_vec_pretty(s)?;
    let path = settings_path();
    tokio::task::spawn_blocking(move || -> Result<(), AppError> {
        let _guard = SAVE.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)
                .map_err(|e| AppError::Internal(format!("create {}: {e}", dir.display())))?;
        }
        let tmp = path.with_extension(format!("json.{}.tmp", std::process::id()));
        std::fs::write(&tmp, &bytes)
            .map_err(|e| AppError::Internal(format!("write {}: {e}", tmp.display())))?;
        std::fs::rename(&tmp, &path)
            .map_err(|e| AppError::Internal(format!("save {}: {e}", path.display())))?;
        Ok(())
    })
    .await
    .map_err(|e| AppError::Internal(format!("save settings: {e}")))?
}

#[derive(Debug, Clone, Serialize)]
struct RecentAction {
    at: chrono::DateTime<chrono::Utc>,
    method: String,
    path: String,
    status: u16,
    username: Option<String>,
    client: String,
}

#[derive(Default)]
struct Status {
    connected: bool,
    connected_at: Option<chrono::DateTime<chrono::Utc>>,
    /// Why the last connection attempt failed (shown in the control app).
    error: Option<&'static str>,
    last_request: Option<(
        Instant,
        chrono::DateTime<chrono::Utc>,
        Option<String>,
        String,
    )>,
    recent: VecDeque<RecentAction>,
}

static STATUS: Mutex<Option<Status>> = Mutex::const_new(None);
static WAKE: Notify = Notify::const_new();

async fn with_status<T>(f: impl FnOnce(&mut Status) -> T) -> T {
    let mut g = STATUS.lock().await;
    f(g.get_or_insert_with(Status::default))
}

/// Paths the relay never runs, whatever Airframes sends.
pub fn blocked(method: &str, path: &str) -> bool {
    let p = path;
    let under = |prefix: &str| p == prefix || p.starts_with(&format!("{prefix}/"));
    // Only plain paths: no query, fragment, percent-encoding, `.`/`..` or
    // empty segments that would reach a different route than the one checked.
    let plain = p
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || "/_-.".contains(c))
        && !p.contains("//")
        && p.split('/').skip(1).all(|s| s != "." && s != "..");
    if !p.starts_with("/api/v1/") || !plain {
        return true;
    }
    under("/api/v1/remote")
        || under("/api/v1/system/exec")
        || (method == "PUT" && p == "/api/v1/system/ssh")
        || under("/api/v1/airframes/signin")
        || (method == "DELETE" && p == "/api/v1/airframes/account")
        || (method == "POST" && p == "/api/v1/fleet/pair")
        || under("/api/v1/fleet/vpn/managed")
        || under("/api/v1/fleet/vpn/checkpoint")
        || under("/api/v1/fleet/vpn/resume")
        || (method == "PUT" && p == "/api/v1/forwarding/config" && crate::fleet_vpn::policy().is_some())
        || (method == "POST" && p == "/api/v1/system/install")
        || p == "/api/v1/messages/simulate"
        || p == "/api/v1/messages/ingest"
}

/// `https://api.airframes.io` -> `wss://api.airframes.io/devices/connect`.
pub fn relay_url(api_base: &str) -> String {
    let base = api_base.trim_end_matches('/');
    let ws = if let Some(rest) = base.strip_prefix("https://") {
        format!("wss://{rest}")
    } else if let Some(rest) = base.strip_prefix("http://") {
        format!("ws://{rest}")
    } else {
        base.to_string()
    };
    format!("{ws}/devices/connect")
}

fn local_base() -> String {
    std::env::var("AIRWAVES_MANAGER_URL")
        .ok()
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "http://127.0.0.1:8080".to_string())
        .trim_end_matches('/')
        .to_string()
}

// ── Routes ───────────────────────────────────────────────────────────────

async fn status_json() -> Value {
    let settings = load_settings().await;
    let linked = crate::netinstall::device_token().await.is_some();
    with_status(|s| {
        let session = s
            .last_request
            .as_ref()
            .filter(|(at, ..)| at.elapsed() < SESSION_WINDOW);
        json!({
            "enabled": settings.enabled,
            "linked": linked,
            "connected": settings.enabled && s.connected,
            "connected_at": if s.connected { s.connected_at } else { None },
            "error": if settings.enabled { s.error } else { None },
            "session": session.map(|(_, at, user, client)| json!({
                "active": true,
                "last_at": at,
                "username": user,
                "client": client,
            })),
            "recent": s.recent.iter().collect::<Vec<_>>(),
        })
    })
    .await
}

pub async fn get_remote() -> Result<Json<Value>, AppError> {
    Ok(Json(status_json().await))
}

/// Runs before every manager route. A request the relay forwarded (it carries
/// `REMOTE_HEADER`) is refused here if remote control is off by the time it
/// arrives, or if its path is one only the device may change. This closes the
/// gap between the relay loop's checks and the local call.
pub async fn guard(
    req: axum::extract::Request,
    next: axum::middleware::Next,
) -> axum::response::Response {
    use axum::response::IntoResponse;
    if req.headers().contains_key(REMOTE_HEADER) {
        let refuse = |message: &str| {
            (
                axum::http::StatusCode::FORBIDDEN,
                Json(json!({ "error": message })),
            )
                .into_response()
        };
        if blocked(req.method().as_str(), req.uri().path()) {
            return refuse("This can only be changed at the device");
        }
        if !load_settings().await.enabled {
            return refuse("Remote control is turned off at the device");
        }
        if crate::netinstall::device_token().await.is_none() {
            return refuse("This device is no longer linked to an Airframes account");
        }
    }
    next.run(req).await
}

#[derive(Deserialize)]
pub struct PutRemote {
    enabled: bool,
}

pub async fn put_remote(
    headers: HeaderMap,
    Json(req): Json<PutRemote>,
) -> Result<Json<Value>, AppError> {
    // Belt and braces: the relay refuses this path already.
    if headers.contains_key(REMOTE_HEADER) {
        return Err(AppError::BadRequest(
            "Remote control can only be turned on or off at the device".into(),
        ));
    }
    save_settings(&Settings {
        enabled: req.enabled,
    })
    .await?;
    tracing::info!(
        "Remote control {}",
        if req.enabled {
            "turned on"
        } else {
            "turned off"
        }
    );
    wake();
    Ok(Json(status_json().await))
}

/// Re-reads the switch and the device link now (sign-in, sign-out, toggle).
pub fn wake() {
    WAKE.notify_waiters();
    WAKE.notify_one();
}

// ── Relay connection ─────────────────────────────────────────────────────

#[derive(Deserialize)]
struct ReqFrame {
    id: String,
    method: String,
    path: String,
    #[serde(default)]
    query: Option<String>,
    #[serde(default)]
    body: Option<String>,
    #[serde(default)]
    actor: Actor,
}

#[derive(Deserialize, Default)]
struct Actor {
    #[serde(default)]
    username: Option<String>,
    #[serde(default)]
    client: Option<String>,
}

enum Outcome {
    /// Turned off, unlinked or told to stop: wait for a change.
    Idle,
    /// The plan has no remote control: try again much later.
    Plan,
    /// Token refused: wait for a new link.
    Unauthorized,
    /// Network trouble: back off and retry.
    Retry,
}

pub fn spawn(state: AppState) {
    tokio::spawn(async move {
        let mut failures = 0u32;
        loop {
            let enabled = load_settings().await.enabled;
            let token = crate::netinstall::device_token().await;
            let (Some(token), true) = (token, enabled) else {
                with_status(|s| {
                    s.connected = false;
                    s.error = None;
                })
                .await;
                let _ = tokio::time::timeout(Duration::from_secs(300), WAKE.notified()).await;
                continue;
            };
            let outcome = connect_once(&state, &token).await;
            with_status(|s| s.connected = false).await;
            let wait = match outcome {
                Outcome::Idle => {
                    failures = 0;
                    1
                }
                Outcome::Plan => {
                    with_status(|s| s.error = Some("plan")).await;
                    1800
                }
                Outcome::Unauthorized => {
                    with_status(|s| s.error = Some("unauthorized")).await;
                    1800
                }
                Outcome::Retry => {
                    failures += 1;
                    with_status(|s| s.error = Some("unreachable")).await;
                    (5u64 << failures.min(6)).min(300)
                }
            };
            let _ = tokio::time::timeout(Duration::from_secs(wait), WAKE.notified()).await;
        }
    });
}

async fn connect_once(state: &AppState, token: &str) -> Outcome {
    let url = relay_url(&crate::airframes::api_base());
    let mut request = match url.as_str().into_client_request() {
        Ok(r) => r,
        Err(e) => {
            tracing::warn!("Remote relay URL {url}: {e}");
            return Outcome::Retry;
        }
    };
    let headers = request.headers_mut();
    if let Ok(v) = format!("Bearer {token}").parse() {
        headers.insert("authorization", v);
    }
    if let Ok(v) = concat!("airwaves-manager/", env!("CARGO_PKG_VERSION")).parse() {
        headers.insert("user-agent", v);
    }
    let connect = tokio::time::timeout(
        Duration::from_secs(20),
        tokio_tungstenite::connect_async(request),
    )
    .await;
    let ws = match connect {
        Ok(Ok((ws, _))) => ws,
        Ok(Err(tungstenite::Error::Http(resp))) => {
            let code = resp.status().as_u16();
            tracing::info!("Remote relay refused the connection ({code})");
            return match code {
                401 | 403 => Outcome::Unauthorized,
                402 => Outcome::Plan,
                _ => Outcome::Retry,
            };
        }
        Ok(Err(e)) => {
            tracing::debug!("Remote relay connect failed: {e}");
            return Outcome::Retry;
        }
        Err(_) => return Outcome::Retry,
    };
    tracing::info!("Remote control connected to Airframes");
    with_status(|s| {
        s.connected = true;
        s.connected_at = Some(chrono::Utc::now());
        s.error = None;
    })
    .await;

    let (mut sink, mut stream) = ws.split();
    let (tx, mut rx) = mpsc::channel::<Message>(32);
    let hello = json!({
        "t": "hello",
        "agent_version": env!("CARGO_PKG_VERSION"),
        "capabilities": ["remote", "remote-actions"],
    });
    if sink
        .send(Message::Text(hello.to_string().into()))
        .await
        .is_err()
    {
        return Outcome::Retry;
    }
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(25))
        .build()
        .expect("http client");

    loop {
        tokio::select! {
            // Turning remote control off wins over a request arriving at the same time.
            biased;
            _ = WAKE.notified() => {
                // Turned off or unlinked while connected: hang up now.
                let still = load_settings().await.enabled
                    && crate::netinstall::device_token().await.as_deref() == Some(token);
                if !still {
                    let _ = sink.send(Message::Close(None)).await;
                    tracing::info!("Remote control disconnected (turned off)");
                    return Outcome::Idle;
                }
            }
            out = rx.recv() => {
                let Some(msg) = out else { return Outcome::Retry };
                if sink.send(msg).await.is_err() {
                    return Outcome::Retry;
                }
            }
            incoming = stream.next() => {
                let Some(incoming) = incoming else { return Outcome::Retry };
                match incoming {
                    Ok(Message::Text(text)) => {
                        let Ok(frame) = serde_json::from_str::<Value>(&text) else { continue };
                        match frame.get("t").and_then(Value::as_str) {
                            Some("req") => {
                                let Ok(req) = serde_json::from_value::<ReqFrame>(frame) else { continue };
                                // Re-read the switch and the link for every request: nothing runs
                                // once remote control is off or the device is unlinked.
                                let still = load_settings().await.enabled
                                    && crate::netinstall::device_token().await.as_deref() == Some(token);
                                if !still {
                                    let _ = sink.send(Message::Close(None)).await;
                                    return Outcome::Idle;
                                }
                                let tx = tx.clone();
                                let client = client.clone();
                                let events = state.events_tx.clone();
                                tokio::spawn(async move {
                                    let res = handle(&client, req, &events).await;
                                    let _ = tx.send(Message::Text(res.to_string().into())).await;
                                });
                            }
                            Some("bye") => return Outcome::Idle,
                            _ => {}
                        }
                    }
                    Ok(Message::Ping(p)) => {
                        let _ = sink.send(Message::Pong(p)).await;
                    }
                    Ok(Message::Close(frame)) => {
                        let code = frame.as_ref().map(|f| u16::from(f.code)).unwrap_or(0);
                        tracing::info!("Remote relay closed ({code})");
                        return match code {
                            4402 => Outcome::Plan,
                            4401 | 4410 => Outcome::Unauthorized,
                            _ => Outcome::Retry,
                        };
                    }
                    Ok(_) => {}
                    Err(_) => return Outcome::Retry,
                }
            }
        }
    }
}

/// Runs one relayed request against the local manager API.
async fn handle(
    client: &reqwest::Client,
    req: ReqFrame,
    events: &tokio::sync::broadcast::Sender<crate::ws::Event>,
) -> Value {
    let method = req.method.to_uppercase();
    let client_name = req.actor.client.clone().unwrap_or_else(|| "web".into());
    let respond = |status: u16, content_type: &str, body: &[u8]| {
        json!({
            "t": "res",
            "id": req.id,
            "status": status,
            "content_type": content_type,
            "body": base64::engine::general_purpose::STANDARD.encode(body),
        })
    };
    let error = |status: u16, message: &str| {
        respond(
            status,
            "application/json",
            json!({ "error": message }).to_string().as_bytes(),
        )
    };
    if blocked(&method, &req.path) {
        return error(403, "This can only be changed at the device");
    }
    let Ok(m) = reqwest::Method::from_bytes(method.as_bytes()) else {
        return error(400, "Invalid method");
    };
    let mut url = format!("{}{}", local_base(), req.path);
    if let Some(q) = req.query.as_deref().filter(|q| !q.is_empty()) {
        url.push('?');
        url.push_str(q);
    }
    let mut builder = client.request(m, &url).header(REMOTE_HEADER, "1");
    if let Some(body) = req.body.as_deref() {
        match base64::engine::general_purpose::STANDARD.decode(body) {
            Ok(bytes) => {
                builder = builder
                    .header("content-type", "application/json")
                    .body(bytes);
            }
            Err(_) => return error(400, "Invalid body"),
        }
    }

    let now = chrono::Utc::now();
    with_status(|s| {
        s.last_request = Some((
            Instant::now(),
            now,
            req.actor.username.clone(),
            client_name.clone(),
        ));
    })
    .await;

    // The manager's status (0 when the request went out but no answer came
    // back, so the change may have happened) and what to send to the relay.
    let (status, reply): (u16, Result<(String, Vec<u8>), &str>) = match builder.send().await {
        Ok(r) => {
            let status = r.status().as_u16();
            let ct = r
                .headers()
                .get("content-type")
                .and_then(|v| v.to_str().ok())
                .unwrap_or("application/octet-stream")
                .to_string();
            // Stop reading as soon as the answer is too large to relay.
            let mut r = r;
            let mut body = Vec::new();
            loop {
                match r.chunk().await {
                    Ok(Some(chunk)) => {
                        if body.len() + chunk.len() > MAX_BODY {
                            // The manager answered; only the relay cannot carry it.
                            break (status, Err("The answer is too large to send remotely"));
                        }
                        body.extend_from_slice(&chunk);
                    }
                    Ok(None) => break (status, Ok((ct, body))),
                    // A broken answer leaves the outcome unknown.
                    Err(_) => break (0, Err("The manager did not answer")),
                }
            }
        }
        // Nothing ran, so nothing is logged.
        Err(e) if e.is_connect() => return error(502, "The manager did not answer"),
        Err(_) => (0, Err("The manager did not answer")),
    };

    if method != "GET" {
        let action = RecentAction {
            at: now,
            method: method.clone(),
            path: req.path.clone(),
            status,
            username: req.actor.username.clone(),
            client: client_name.clone(),
        };
        tracing::info!(
            "Remote {} {} by {} ({}) -> {}",
            action.method,
            action.path,
            action.username.as_deref().unwrap_or("owner"),
            action.client,
            status
        );
        with_status(|s| {
            s.recent.push_front(action);
            s.recent.truncate(RECENT);
        })
        .await;
    }
    let _ = events.send(crate::ws::Event::RemoteSession {
        username: req.actor.username.clone(),
        client: client_name,
        method,
        path: req.path.clone(),
    });
    match reply {
        Ok((content_type, bytes)) => respond(status, &content_type, &bytes),
        Err(message) => error(502, message),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The manager itself refuses relayed requests once remote control is off.
    #[tokio::test]
    async fn guard_refuses_relayed_requests_when_off() {
        use tower::ServiceExt;
        let dir = std::env::temp_dir().join(format!("aw-remote-guard-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::env::set_var("AIRWAVES_CONFIG_DIR", &dir);
        let app = axum::Router::new()
            .route(
                "/api/v1/system/stats",
                axum::routing::get(|| async { "ok" }),
            )
            .route(
                "/api/v1/system/exec",
                axum::routing::post(|| async { "ran" }),
            )
            .layer(axum::middleware::from_fn(guard));
        let call = |method: &str, path: &str, relayed: bool| {
            let mut b = axum::http::Request::builder().method(method).uri(path);
            if relayed {
                b = b.header(REMOTE_HEADER, "1");
            }
            let req = b.body(axum::body::Body::empty()).unwrap();
            let app = app.clone();
            async move { app.oneshot(req).await.unwrap().status().as_u16() }
        };
        // Off (no settings file): relayed calls stop, local ones run.
        assert_eq!(call("GET", "/api/v1/system/stats", true).await, 403);
        assert_eq!(call("GET", "/api/v1/system/stats", false).await, 200);
        save_settings(&Settings { enabled: true }).await.unwrap();
        // On but not linked: still refused.
        assert_eq!(call("GET", "/api/v1/system/stats", true).await, 403);
        std::fs::write(dir.join("device.json"), r#"{"device_token":"afd_test"}"#).unwrap();
        assert_eq!(call("GET", "/api/v1/system/stats", true).await, 200);
        // Never remote, even when on.
        assert_eq!(call("POST", "/api/v1/system/exec", true).await, 403);
        assert_eq!(call("POST", "/api/v1/system/exec", false).await, 200);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// An answer too large to relay is refused, but the change is still logged.
    #[tokio::test]
    async fn logs_a_change_whose_answer_is_too_large() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            let mut buf = [0u8; 4096];
            let _ = sock.read(&mut buf).await;
            let body = vec![b'x'; MAX_BODY + 1];
            let head = format!(
                "HTTP/1.1 200 OK\r\ncontent-type: text/plain\r\ncontent-length: {}\r\nconnection: close\r\n\r\n",
                body.len()
            );
            let _ = sock.write_all(head.as_bytes()).await;
            let _ = sock.write_all(&body).await;
        });
        std::env::set_var("AIRWAVES_MANAGER_URL", format!("http://{addr}"));
        let (events, _rx) = tokio::sync::broadcast::channel(4);
        let req: ReqFrame = serde_json::from_value(json!({
            "id": "r1",
            "method": "POST",
            "path": "/api/v1/backups/run",
            "actor": { "username": "alice", "client": "web" },
        }))
        .unwrap();
        let res = handle(&reqwest::Client::new(), req, &events).await;
        assert_eq!(res["status"], 502);
        let logged = with_status(|s| s.recent.front().map(|a| (a.path.clone(), a.status))).await;
        assert_eq!(logged, Some(("/api/v1/backups/run".to_string(), 200)));
    }

    #[test]
    fn relay_url_follows_the_api_base() {
        assert_eq!(
            relay_url("https://api.airframes.io"),
            "wss://api.airframes.io/devices/connect"
        );
        assert_eq!(
            relay_url("http://localhost:3001/"),
            "ws://localhost:3001/devices/connect"
        );
    }

    #[test]
    fn blocks_what_only_the_device_may_change() {
        assert!(!blocked("POST", "/api/v1/fleet/vpn/pause"));
        assert!(blocked("POST", "/api/v1/fleet/vpn/resume"));
        assert!(blocked("POST", "/api/v1/fleet/vpn/managed"));
        assert!(blocked("PUT", "/api/v1/remote"));
        assert!(blocked("GET", "/api/v1/remote"));
        assert!(blocked("POST", "/api/v1/system/exec"));
        assert!(blocked("PUT", "/api/v1/system/ssh"));
        assert!(blocked("POST", "/api/v1/system/exec?x=1"));
        assert!(blocked("PUT", "/api/v1/system/ssh?x=1"));
        assert!(blocked("PUT", "/api/v1/system/ssh#x"));
        assert!(blocked("POST", "/api/v1/system/%65xec"));
        assert!(blocked("POST", "/api/v1/system/./exec"));
        assert!(blocked("POST", "/api/v1//system/exec"));
        assert!(!blocked("POST", "/api/v1/containers/airwaves-xng/restart"));
        assert!(blocked("POST", "/api/v1/airframes/signin/start"));
        assert!(blocked("DELETE", "/api/v1/airframes/account"));
        assert!(blocked("GET", "/ws/events"));
        assert!(blocked("GET", "/api/v1/../health"));
        assert!(!blocked("GET", "/api/v1/system/ssh"));
        assert!(!blocked("POST", "/api/v1/system/reboot"));
        assert!(!blocked("GET", "/api/v1/remoteish"));
    }

    #[test]
    fn settings_default_to_off() {
        let s: Settings = serde_json::from_str("{}").unwrap();
        assert!(!s.enabled);
    }
}
