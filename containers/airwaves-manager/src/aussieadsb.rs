//! AussieADSB station registration.
//!
//! AussieADSB takes Beast like the other relay networks, but each station
//! gets its own key and its own feed port when it registers. Registering and
//! asking for a station's status are one JSON object each way over TCP to
//! `aussieadsb.com:5000`:
//!
//! - request: `ReceiverToken` (null to register), `ClientVersion`,
//!   `MessageType` (`register` or `status`) and `Data` (the station details
//!   for a registration, null for a status);
//! - reply: `MessageType` and `Data`, which for a registration holds
//!   `ReceiverToken`, `ReceiverName` and `Port`, and for a status `Name`,
//!   `Port` and `Connected`.
//!
//! The person's name, email and suburb go to AussieADSB only. The relay
//! keeps the key (the network's feeder ID, also its MLAT name) in the secret
//! setting `AUSSIEADSB_KEY` and the port in `AIRWAVES_FEED_PORTS`.

use std::collections::HashMap;
use std::sync::LazyLock;
use std::time::{Duration, Instant};

use axum::http::header::{HeaderName, CACHE_CONTROL};
use axum::Json;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::sync::{watch, Mutex};

use crate::error::AppError;

/// Registry id of the network.
pub const NETWORK: &str = "aussieadsb";
const SERVER: &str = "aussieadsb.com:5000";
const TIMEOUT: Duration = Duration::from_secs(10);
/// How long a status answer is reused for the Feeds page.
const STATUS_CACHE: Duration = Duration::from_secs(300);
/// A failed answer (timeout, outage) is asked again sooner.
const ERROR_CACHE: Duration = Duration::from_secs(30);
/// A reply is one small JSON object.
const MAX_REPLY: usize = 64 * 1024;
/// Most status answers kept at once (one per key looked up).
const MAX_KEPT: usize = 32;

fn client_version() -> String {
    concat!("airwaves-os/", env!("CARGO_PKG_VERSION")).to_string()
}

#[derive(Deserialize)]
pub struct RegisterRequest {
    #[serde(default)]
    pub consent: bool,
    #[serde(default)]
    pub mlat: bool,
    pub suburb: String,
    pub postcode: String,
    pub name: String,
    pub email: String,
}

#[derive(Deserialize)]
pub struct LookupRequest {
    #[serde(default)]
    pub consent: bool,
    pub key: String,
}

/// A registered station.
#[derive(Serialize, Clone, PartialEq)]
#[cfg_attr(test, derive(Debug))]
pub struct Station {
    pub key: String,
    pub port: u16,
    /// The name AussieADSB shows (it renames new stations after their suburb).
    pub name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub connected: Option<bool>,
}

fn plain(v: &str, max: usize) -> Option<String> {
    let v = v.trim();
    (!v.is_empty() && v.chars().count() <= max && !v.chars().any(char::is_control))
        .then(|| v.to_string())
}

fn require_consent(consent: bool) -> Result<(), String> {
    consent.then_some(()).ok_or_else(|| {
        "Confirm that you want to send these details to AussieADSB over unencrypted TCP.".into()
    })
}

/// Check the details and build the registration message.
fn register_message(req: &RegisterRequest, mac: &str) -> Result<Value, String> {
    require_consent(req.consent)?;
    let suburb = plain(&req.suburb, 60).ok_or("Enter the suburb the antenna is in.")?;
    let postcode = req.postcode.trim();
    if postcode.len() != 4 || !postcode.bytes().all(|b| b.is_ascii_digit()) {
        return Err("Enter the suburb's 4-digit postcode.".into());
    }
    let name = plain(&req.name, 80).ok_or("Enter your first and last name.")?;
    let email = plain(&req.email, 120)
        .filter(|e| {
            let mut parts = e.split('@');
            matches!((parts.next(), parts.next(), parts.next()), (Some(u), Some(d), None) if !u.is_empty() && d.contains('.'))
                && !e.contains(char::is_whitespace)
        })
        .ok_or("Enter a valid email address.")?;
    Ok(json!({
        "ReceiverToken": null,
        "ClientVersion": client_version(),
        "MessageType": "register",
        "Data": {
            "LocalSourcePort": 30005,
            "OSDescription": concat!("Airwaves OS ", env!("CARGO_PKG_VERSION")),
            "MacAddress": mac,
            "Suburb": format!("{suburb} {postcode}"),
            "Email": email,
            "Name": name,
            "IsMlatEnabled": req.mlat,
        }
    }))
}

fn status_message(key: &str) -> Value {
    json!({
        "ReceiverToken": key,
        "ClientVersion": client_version(),
        "MessageType": "status",
        "Data": null,
    })
}

fn port_of(v: &Value) -> Option<u16> {
    match v {
        Value::Number(n) => n.as_u64().and_then(|p| u16::try_from(p).ok()),
        Value::String(s) => s.trim().parse().ok(),
        _ => None,
    }
    .filter(|p| *p > 0)
}

fn text_of(v: &Value) -> Option<String> {
    v.as_str().map(str::trim).filter(|s| !s.is_empty()).map(str::to_string)
}

fn parse_register(reply: &Value) -> Option<Station> {
    let d = reply.get("Data")?;
    let key = text_of(d.get("ReceiverToken")?)?;
    crate::adsb_networks::valid_feeder_id(&key).then_some(())?;
    Some(Station {
        key,
        port: port_of(d.get("Port")?)?,
        name: text_of(d.get("ReceiverName")?)?,
        connected: None,
    })
}

fn parse_status(key: &str, reply: &Value) -> Option<Station> {
    if reply.get("MessageType").and_then(Value::as_str) != Some("statusresponse") {
        return None;
    }
    let d = reply.get("Data")?;
    Some(Station {
        key: key.to_string(),
        port: port_of(d.get("Port")?)?,
        name: text_of(d.get("Name")?)?,
        connected: d.get("Connected").and_then(Value::as_bool),
    })
}

/// The first whole JSON value in what has arrived so far.
fn first_value(buf: &[u8]) -> Option<Value> {
    serde_json::Deserializer::from_slice(buf)
        .into_iter::<Value>()
        .next()
        .and_then(Result::ok)
}

/// Send one message and read the reply (the server answers with one object).
async fn exchange(msg: &Value) -> Result<Value, String> {
    let unreachable = || "AussieADSB couldn't be reached. Check the device's internet connection and try again.".to_string();
    let run = async {
        let mut stream = tokio::net::TcpStream::connect(SERVER).await.map_err(|_| unreachable())?;
        stream
            .write_all(msg.to_string().as_bytes())
            .await
            .map_err(|_| unreachable())?;
        let mut buf = Vec::new();
        let mut chunk = [0u8; 4096];
        loop {
            let n = stream.read(&mut chunk).await.map_err(|_| unreachable())?;
            if n == 0 {
                break;
            }
            buf.extend_from_slice(&chunk[..n]);
            if let Some(v) = first_value(&buf) {
                return Ok(v);
            }
            if buf.len() > MAX_REPLY {
                break;
            }
        }
        first_value(&buf).ok_or_else(|| "AussieADSB sent an answer this version doesn't understand.".to_string())
    };
    tokio::time::timeout(TIMEOUT, run)
        .await
        .map_err(|_| "AussieADSB didn't answer in time. Try again in a minute.".to_string())?
}

/// TTLs use the monotonic clock. The public timestamp is when the answer
/// arrived, never the time an overview happened to read it.
#[derive(Clone)]
pub struct Answer {
    at: Instant,
    pub checked_at: chrono::DateTime<chrono::Utc>,
    pub result: Result<Station, String>,
}

impl Answer {
    pub(crate) fn now(result: Result<Station, String>) -> Self {
        Self { at: Instant::now(), checked_at: chrono::Utc::now(), result }
    }
}

#[derive(Default)]
struct CacheEntry {
    answer: Option<Answer>,
    pending: Option<watch::Receiver<Option<Answer>>>,
}

static STATUS: LazyLock<Mutex<HashMap<String, CacheEntry>>> = LazyLock::new(Mutex::default);

fn still_good(age: Duration, r: &Result<Station, String>) -> bool {
    age < if r.is_ok() { STATUS_CACHE } else { ERROR_CACHE }
}

async fn fetch_status(key: String) -> Result<Station, String> {
    let reply = exchange(&status_message(&key)).await?;
    parse_status(&key, &reply).ok_or_else(|| "AussieADSB doesn't know that key.".to_string())
}

/// The overview never waits on an external request. An explicit lookup
/// skips the previous answer but can join an already running refresh.
pub async fn status(key: &str) -> Option<Answer> {
    ask_status(key, false, fetch_status).await
}

async fn ask_status<F>(
    key: &str,
    fresh: bool,
    fetch: impl FnOnce(String) -> F + Send + 'static,
) -> Option<Answer>
where
    F: std::future::Future<Output = Result<Station, String>> + Send + 'static,
{
    let key = key.trim();
    if !crate::adsb_networks::valid_feeder_id(key) {
        return Some(Answer::now(Err("That isn't an AussieADSB key: it has 8 to 64 letters, digits and dashes.".into())));
    }
    let mut cache = STATUS.lock().await;
    cache.retain(|_, entry| {
        entry.answer = entry.answer.take().filter(|a| still_good(a.at.elapsed(), &a.result));
        entry.pending = entry.pending.take().filter(|r| r.has_changed().is_ok());
        entry.answer.is_some() || entry.pending.is_some()
    });
    // Bound retained credentials without dropping in-flight work. A dropped
    // entry could let an older completion replace a newer reply for its key.
    if cache.len() >= MAX_KEPT && !cache.contains_key(key) {
        let oldest = cache.iter()
            .filter(|(_, e)| e.pending.is_none())
            .min_by_key(|(_, e)| e.answer.as_ref().map(|a| a.at))
            .map(|(k, _)| k.clone());
        let Some(oldest) = oldest else {
            return Some(Answer::now(Err("AussieADSB lookups are busy. Try again later.".into())));
        };
        cache.remove(&oldest);
    }
    let entry = cache.entry(key.to_string()).or_default();
    if !fresh && entry.answer.is_some() {
        return entry.answer.clone();
    }
    let mut rx = entry.pending.get_or_insert_with(|| {
        let key = key.to_string();
        let (tx, rx) = watch::channel(None);
        // The task owns the request even if the originating page closes.
        tokio::spawn(async move {
            let answer = Answer::now(fetch(key.clone()).await);
            let mut cache = STATUS.lock().await;
            if let Some(entry) = cache.get_mut(&key) {
                let kept = entry.answer.as_ref().map(|a| (a.at.elapsed(), &a.result));
                if replaces(kept, &answer.result) {
                    entry.answer = Some(answer.clone());
                }
                entry.pending = None;
            }
            let _ = tx.send(Some(answer));
        });
        rx
    }).clone();
    drop(cache);
    if !fresh {
        return None;
    }
    let answer = rx.wait_for(Option::is_some).await.ok()?;
    answer.clone()
}

/// Whether a new answer is kept: a failure doesn't replace a good answer
/// that is still fresh (a lookup that timed out says nothing new).
fn replaces(kept: Option<(Duration, &Result<Station, String>)>, new: &Result<Station, String>) -> bool {
    new.is_ok() || !kept.is_some_and(|(age, old)| old.is_ok() && still_good(age, old))
}

/// A key is shown on registration or echoed after explicit lookup, never cached by HTTP.
type StationResponse = ([(HeaderName, &'static str); 1], Json<Station>);

fn station_response(station: Station) -> StationResponse {
    ([(CACHE_CONTROL, "no-store")], Json(station))
}

/// `POST /api/v1/adsb-networks/aussieadsb/register`
pub async fn post_register(Json(req): Json<RegisterRequest>) -> Result<StationResponse, AppError> {
    let mac = crate::netinstall::primary_mac().await.unwrap_or_default();
    let msg = register_message(&req, &mac).map_err(AppError::BadRequest)?;
    let reply = exchange(&msg).await.map_err(AppError::BadRequest)?;
    let station = parse_register(&reply).ok_or_else(|| {
        AppError::BadRequest("AussieADSB didn't register the station. Try again later.".into())
    })?;
    tracing::info!("Registered with AussieADSB");
    Ok(station_response(station))
}

/// `POST /api/v1/adsb-networks/aussieadsb/lookup`: an existing key's port.
/// Always asks AussieADSB, so a retry after an outage isn't answered from
/// the kept failure.
pub async fn post_lookup(Json(req): Json<LookupRequest>) -> Result<StationResponse, AppError> {
    require_consent(req.consent).map_err(AppError::BadRequest)?;
    ask_status(&req.key, true, fetch_status).await
        .ok_or_else(|| AppError::BadRequest("The AussieADSB lookup was interrupted.".into()))?
        .result.map(station_response).map_err(AppError::BadRequest)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn request(postcode: &str, email: &str) -> RegisterRequest {
        RegisterRequest {
            consent: true,
            mlat: true,
            suburb: " Toowoomba ".into(),
            postcode: postcode.into(),
            name: "Sam Lee".into(),
            email: email.into(),
        }
    }

    #[test]
    fn registration_carries_the_station_details() {
        let m = register_message(&request("4350", "sam@example.com"), "02:42:ac:11:00:02").unwrap();
        assert_eq!(m["MessageType"], "register");
        assert!(m["ReceiverToken"].is_null());
        assert_eq!(m["Data"]["Suburb"], "Toowoomba 4350");
        assert_eq!(m["Data"]["LocalSourcePort"], 30005);
        assert_eq!(m["Data"]["IsMlatEnabled"], true);
        assert_eq!(m["Data"]["MacAddress"], "02:42:ac:11:00:02");
        assert!(m["ClientVersion"].as_str().unwrap().starts_with("airwaves-os/"));
    }

    #[test]
    fn registration_requires_consent_and_defaults_to_no_mlat() {
        let mut req: RegisterRequest = serde_json::from_value(json!({
            "name": "Sam", "email": "sam@example.com", "suburb": "Toowoomba", "postcode": "4350"
        })).unwrap();
        assert!(register_message(&req, "").is_err());
        req.consent = true;
        let msg = register_message(&req, "").unwrap();
        assert_eq!(msg["Data"]["IsMlatEnabled"], false);
        let lookup: LookupRequest = serde_json::from_value(json!({"key":"example-key"})).unwrap();
        assert!(require_consent(lookup.consent).is_err());
    }

    #[test]
    fn registration_details_are_checked() {
        assert!(register_message(&request("435", "sam@example.com"), "").is_err());
        assert!(register_message(&request("43a0", "sam@example.com"), "").is_err());
        assert!(register_message(&request("4350", "sam@example"), "").is_err());
        assert!(register_message(&request("4350", "sam@@example.com"), "").is_err());
        let mut r = request("4350", "sam@example.com");
        r.name = "\n".into();
        assert!(register_message(&r, "").is_err());
    }

    #[test]
    fn replies_are_read() {
        let reg = json!({"MessageType": "registerresponse", "Data": {"ReceiverToken": "3f2a9c1e-77b0-4d1a-9b8e-0c5d2e6f1a44", "ReceiverName": "NewReceiver123", "Port": 41234}});
        assert_eq!(
            parse_register(&reg),
            Some(Station {
                key: "3f2a9c1e-77b0-4d1a-9b8e-0c5d2e6f1a44".into(),
                port: 41234,
                name: "NewReceiver123".into(),
                connected: None
            })
        );
        let failed = json!({"MessageType": "registerresponse", "Data": {"ReceiverToken": null, "ReceiverName": null, "Port": null}});
        assert_eq!(parse_register(&failed), None);
        let st = json!({"MessageType": "statusresponse", "Data": {"Name": "Toowoomba", "Port": "41234", "Connected": true, "ConnectedIP": "203.0.113.7"}});
        let s = parse_status("3f2a9c1e", &st).unwrap();
        assert_eq!((s.port, s.connected, s.name.as_str()), (41234, Some(true), "Toowoomba"));
        let unknown = json!({"MessageType": "error", "Data": "Unknown receiver"});
        assert_eq!(parse_status("3f2a9c1e", &unknown), None);
    }

    #[test]
    fn a_reply_is_read_once_whole() {
        assert_eq!(first_value(br#"{"MessageType":"statusre"#), None);
        assert!(first_value(br#"{"MessageType":"statusresponse","Data":null}"#).is_some());
        assert!(first_value(b"{\"a\":1}\r\n").is_some());
    }

    #[tokio::test]
    async fn overview_and_simultaneous_lookups_share_one_background_request() {
        use tokio::sync::oneshot;
        let key = "offline-test-registration";
        let (send, receive) = oneshot::channel::<()>();
        let load = move |id| async move {
            receive.await.unwrap();
            Ok(Station { key: id, port: 41234, name: "Mock".into(), connected: Some(true) })
        };
        let no_duplicate = |_| async { panic!("started a second status exchange") };
        // Do not release the first request until the overview has returned
        // twice and both interactive lookups have joined the same task.
        let first = tokio::time::timeout(Duration::from_secs(1), ask_status(key, false, load));
        assert!(first.await.unwrap().is_none());
        assert!(ask_status(key, false, no_duplicate).await.is_none());
        let first = ask_status(key, true, no_duplicate);
        let second = ask_status(key, true, no_duplicate);
        tokio::pin!(first, second);
        assert!(futures::poll!(&mut first).is_pending());
        assert!(futures::poll!(&mut second).is_pending());
        send.send(()).unwrap();
        let answer = first.await.unwrap();
        let also = second.await.unwrap();
        assert_eq!(answer.at, also.at);
        assert_eq!(answer.result.unwrap().connected, Some(true));
        let cached = ask_status(key, false, no_duplicate).await.unwrap();
        assert_eq!(cached.checked_at, answer.checked_at);
        assert_eq!(cached.at, answer.at);

        // An explicit lookup bypasses completed answers. A failed lookup
        // should not invalidate a still-good status or reset its timestamp.
        let failed = ask_status(key, true, |_| async { Err("timeout".into()) }).await.unwrap();
        assert!(failed.result.is_err());
        let cached = ask_status(key, false, no_duplicate).await.unwrap();
        assert_eq!(cached.checked_at, answer.checked_at);
        assert!(cached.result.is_ok());
        STATUS.lock().await.remove(key);
    }

    #[test]
    fn failures_are_kept_for_less_time_than_answers() {
        let ok: Result<Station, String> = Ok(Station {
            key: "a1b2c3d4e5f6".into(),
            port: 41234,
            name: "Toowoomba".into(),
            connected: Some(true),
        });
        let err: Result<Station, String> = Err("AussieADSB didn't answer in time.".into());
        let minute = Duration::from_secs(60);
        assert!(still_good(minute, &ok));
        assert!(!still_good(minute, &err));
        assert!(still_good(Duration::from_secs(10), &err));
        assert!(!still_good(Duration::from_secs(301), &ok));
    }

    #[test]
    fn a_failure_does_not_replace_a_fresh_answer() {
        let ok: Result<Station, String> = Ok(Station {
            key: "a1b2c3d4e5f6".into(),
            port: 41234,
            name: "Toowoomba".into(),
            connected: Some(true),
        });
        let err: Result<Station, String> = Err("AussieADSB didn't answer in time.".into());
        let minute = Duration::from_secs(60);
        assert!(!replaces(Some((minute, &ok)), &err));
        assert!(replaces(Some((Duration::from_secs(301), &ok)), &err));
        assert!(replaces(Some((minute, &err)), &err));
        assert!(replaces(Some((minute, &ok)), &ok));
        assert!(replaces(None, &err));
    }
}
