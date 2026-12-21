//! Plane.Watch feeder status (`GET /api/v1/apps/plane-watch/status`).
//!
//! The Plane.Watch feeder app (catalog id `plane-watch`) forwards a Beast
//! stream from an ADS-B source on the device (xng, readsb, Ultrafeeder, or a
//! host typed in) to Plane.Watch, with MLAT when the station location is
//! exact. This endpoint puts together what the person needs to know it
//! works:
//!
//! - the container's state,
//! - whether the manager can open the Beast source,
//! - what Plane.Watch itself says about the feeder: its ATC service answers
//!   `GET https://atc.plane.watch/api/v1/feeders/<api key>/status.json` with
//!   `{"status": {"adsb": {"connected", "last_seen"}, "mlat": {...}}}`, the
//!   same check pw-feeder makes. Asked at most once a minute per key.
//! - whether MLAT is on and what the station location still lacks for it.
//!
//! The API key is a UUID made on atc.plane.watch (Feeders, New Feeder);
//! pw-feeder refuses anything else, so installs check it first
//! ([`check_api_key`]).

use std::time::{Duration, Instant};

use axum::extract::State;
use axum::Json;
use serde::{Deserialize, Serialize};
use tokio::sync::Mutex;

use crate::error::AppError;
use crate::ports::{ConfigPort, DockerPort};
use crate::AppState;

pub const APP_ID: &str = "plane-watch";
pub const API_KEY: &str = "API_KEY";
const ATC_URL: &str = "https://atc.plane.watch";
const CACHE_FOR: Duration = Duration::from_secs(60);

/// Plane.Watch API keys are UUIDs, never the nil one.
pub fn check_api_key(raw: &str) -> Result<(), String> {
    let key = raw.trim();
    match uuid::Uuid::parse_str(key) {
        Ok(u) if !u.is_nil() => Ok(()),
        _ => Err(
            "That doesn't look like a Plane.Watch API key. Copy the key shown for your feeder on atc.plane.watch (Feeders); it looks like 0a1b2c3d-1234-5678-9abc-0123456789ab."
                .into(),
        ),
    }
}

#[derive(Debug, Deserialize, Serialize, Clone, Default, PartialEq)]
pub struct ProtocolStatus {
    #[serde(default)]
    pub connected: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_seen: Option<String>,
}

#[derive(Debug, Deserialize, Serialize, Clone, Default, PartialEq)]
pub struct NetworkStatus {
    #[serde(default)]
    pub adsb: ProtocolStatus,
    #[serde(default)]
    pub mlat: ProtocolStatus,
}

#[derive(Debug, Deserialize)]
struct AtcResponse {
    status: NetworkStatus,
}

pub fn parse_atc(body: &str) -> Option<NetworkStatus> {
    serde_json::from_str::<AtcResponse>(body)
        .ok()
        .map(|r| r.status)
}

#[derive(Debug, Serialize, Clone, Default)]
pub struct SourceStatus {
    pub host: String,
    pub port: u16,
    /// The app on this device that serves it, if it is one.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub app_id: Option<String>,
    /// The manager could open a connection to it just now.
    pub reachable: bool,
}

#[derive(Debug, Serialize, Clone, Default)]
pub struct Status {
    pub receiver_revision: String,
    pub installed: bool,
    /// Container state ("running", "exited", ...), when it has one.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub state: Option<String>,
    pub api_key_set: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source: Option<SourceStatus>,
    /// What Plane.Watch reports for this feeder's key.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub network: Option<NetworkStatus>,
    /// Why Plane.Watch couldn't be asked, in words.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub network_error: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub checked_at: Option<String>,
    pub mlat_enabled: bool,
    /// What the station location lacks for MLAT (empty when it is fine).
    pub mlat_problems: Vec<String>,
}

struct Cached {
    key: String,
    at: Instant,
    checked_at: String,
    result: Result<NetworkStatus, String>,
}

static CACHE: Mutex<Option<Cached>> = Mutex::const_new(None);

async fn ask_plane_watch(key: &str) -> (Result<NetworkStatus, String>, String) {
    let mut cache = CACHE.lock().await;
    if let Some(c) = cache.as_ref() {
        if c.key == key && c.at.elapsed() < CACHE_FOR {
            return (c.result.clone(), c.checked_at.clone());
        }
    }
    let url = format!("{ATC_URL}/api/v1/feeders/{key}/status.json");
    let result = async {
        let client = reqwest::Client::builder()
            .timeout(Duration::from_secs(8))
            .user_agent(concat!("airwaves-manager/", env!("CARGO_PKG_VERSION")))
            .build()
            .map_err(|e| e.to_string())?;
        let res = client
            .get(&url)
            .send()
            .await
            .map_err(|_| "Plane.Watch couldn't be reached. Check this device's internet connection.".to_string())?;
        match res.status().as_u16() {
            200 => {}
            401 | 403 | 404 => {
                return Err("Plane.Watch doesn't know this API key. Check it against your feeder on atc.plane.watch.".into())
            }
            code => return Err(format!("Plane.Watch answered with HTTP {code}; try again in a minute.")),
        }
        let body = res.text().await.map_err(|_| "Could not read the Plane.Watch status response.".to_string())?;
        parse_atc(&body).ok_or_else(|| "Plane.Watch sent a status this version doesn't understand.".to_string())
    }
    .await;
    let checked_at = chrono::Utc::now().to_rfc3339();
    *cache = Some(Cached {
        key: key.to_string(),
        at: Instant::now(),
        checked_at: checked_at.clone(),
        result: result.clone(),
    });
    (result, checked_at)
}

pub(crate) async fn reachable(host: &str, port: u16) -> bool {
    let addr = format!("{host}:{port}");
    matches!(
        tokio::time::timeout(Duration::from_secs(2), tokio::net::TcpStream::connect(addr)).await,
        Ok(Ok(_))
    )
}

/// `GET /api/v1/apps/plane-watch/status`
pub async fn get_status(State(state): State<AppState>) -> Result<Json<Status>, AppError> {
    let config = state.config.read_config().await?;
    let installed = crate::handlers::apps::recorded_app_ids(&config)
        .iter()
        .any(|id| id == APP_ID);
    let mut out = Status {
        installed,
        ..Default::default()
    };

    out.state = state
        .docker
        .list_containers()
        .await
        .unwrap_or_default()
        .into_iter()
        .find(|c| c.name.trim_start_matches('/') == format!("airwaves-{APP_ID}"))
        .map(|c| c.state);
    out.receiver_revision = crate::routes::receiver::revision(&config, APP_ID, out.state.as_deref())?;
    if !installed {
        return Ok(Json(out));
    }

    let env = crate::handlers::apps::recorded_app_env(&config, APP_ID);
    let get = |k: &str| env.get(k).map(|v| v.trim().to_string()).unwrap_or_default();
    let host = get("BEASTHOST");
    if !host.is_empty() {
        let port = get("BEASTPORT").parse().unwrap_or(30005);
        out.source = Some(SourceStatus {
            app_id: host.strip_prefix("airwaves-").map(str::to_string),
            reachable: reachable(&host, port).await,
            host,
            port,
        });
    }
    out.mlat_enabled = crate::location::mlat_enabled(&env);
    if out.mlat_enabled && crate::location::uses_station(&env) {
        out.mlat_problems = crate::location::mlat_problems(&config.station);
    }
    let key = get(API_KEY);
    out.api_key_set = !key.is_empty();
    if check_api_key(&key).is_ok() {
        let (result, checked_at) = ask_plane_watch(&key).await;
        out.checked_at = Some(checked_at);
        match result {
            Ok(n) => out.network = Some(n),
            Err(e) => out.network_error = Some(e),
        }
    }
    Ok(Json(out))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn api_keys() {
        assert!(check_api_key("0a1b2c3d-1234-5678-9abc-0123456789ab").is_ok());
        assert!(check_api_key(" 0A1B2C3D-1234-5678-9ABC-0123456789AB ").is_ok());
        assert!(check_api_key("00000000-0000-0000-0000-000000000000").is_err());
        assert!(check_api_key("").is_err());
        assert!(check_api_key("my-feeder").is_err());
    }

    #[test]
    fn atc_status() {
        let s = parse_atc(
            r#"{"status":{"adsb":{"connected":true,"last_seen":"2026-12-09T12:00:00Z"},"mlat":{"connected":false,"last_seen":"0001-01-01T00:00:00Z"}}}"#,
        )
        .unwrap();
        assert!(s.adsb.connected);
        assert!(!s.mlat.connected);
        assert_eq!(s.adsb.last_seen.as_deref(), Some("2026-12-09T12:00:00Z"));
        assert!(parse_atc(r#"{"nope":1}"#).is_none());
    }
}
