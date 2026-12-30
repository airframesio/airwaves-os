//! Airplanes.live feeder (catalog id `airplanes-live`).
//!
//! Airplanes.live publishes no feeder image of its own; the documented
//! container route is the sdr-enthusiasts Ultrafeeder image with no radio,
//! reading Beast from another app (`BEASTHOST`/`BEASTPORT`) and sending it
//! on with `ULTRAFEEDER_CONFIG`: Beast to `feed.airplanes.live:30004`, MLAT
//! to `feed.airplanes.live:31090`.
//!
//! [`prepare`] fills in what the image can't be told through the install
//! form: a feeder UUID that stays the same across re-creates, a feeder name
//! the MLAT client accepts, and an `ULTRAFEEDER_CONFIG` with or without the
//! MLAT part, after `ENABLE_MLAT`.
//!
//! `GET /api/v1/apps/airplanes-live/status` says whether it works: the
//! container's state, whether the manager can open the Beast source, and
//! what Airplanes.live sees. Its `https://api.airplanes.live/feed-status`
//! answers for the caller's public address with
//! `{"host", "beast_clients": [...], "mlat_clients": [...], "map_link"}`
//! (the data behind airplanes.live/myfeed), so another feeder behind the
//! same address counts too. Asked at most once a minute.

use std::time::{Duration, Instant};

use axum::extract::State;
use axum::Json;
use serde::{Deserialize, Serialize};
use tokio::sync::Mutex;

use crate::domain::CatalogApp;
use crate::error::AppError;
use crate::planewatch::SourceStatus;
use crate::ports::ConfigPort;
use crate::AppState;

pub const APP_ID: &str = "airplanes-live";
const FEED_HOST: &str = "feed.airplanes.live";
const STATUS_URL: &str = "https://api.airplanes.live/feed-status";
const CACHE_FOR: Duration = Duration::from_secs(60);

/// The `ULTRAFEEDER_CONFIG` that feeds Airplanes.live.
pub fn feed_config(mlat: bool) -> String {
    let mut c = format!("adsb,{FEED_HOST},30004,beast_reduce_plus_out");
    if mlat {
        c.push_str(&format!(";mlat,{FEED_HOST},31090,39003"));
    }
    c
}

/// mlat-client takes letters, digits, `-` and `_` only.
fn clean_name(raw: &str) -> String {
    raw.trim()
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() || c == '-' || c == '_' { c } else { '_' })
        .collect()
}

/// Settle the settings the container is created with. The result is what
/// gets recorded, so the UUID made here is kept.
pub fn prepare(app: &mut CatalogApp) {
    let uuid = app.env.get("UUID").map(|v| v.trim().to_string()).unwrap_or_default();
    let uuid = if uuid.is_empty() {
        uuid::Uuid::new_v4().to_string()
    } else {
        uuid
    };
    let mut name = clean_name(app.env.get("MLAT_USER").map(String::as_str).unwrap_or(""));
    if name.is_empty() {
        name = format!("airwaves-{}", &uuid[..8.min(uuid.len())]);
    }
    // ENABLE_MLAT alone decides: the config carried over from the catalog or
    // the last install names MLAT whether or not it is wanted now.
    let mlat = app.env.get("ENABLE_MLAT").is_none_or(|v| {
        matches!(v.trim().to_ascii_lowercase().as_str(), "" | "true" | "1" | "yes" | "on" | "enabled")
    });
    app.env.insert("UUID".into(), uuid);
    app.env.insert("MLAT_USER".into(), name);
    let mut config = feed_config(mlat);
    // `adsb_networks::prepare` has refused a source that isn't usable.
    if let Ok(Some(uat)) = crate::adsb_networks::uat_source(&app.env) {
        config = format!("{};{config}", crate::adsb_networks::uat_record(&uat));
    }
    app.env.insert("ULTRAFEEDER_CONFIG".into(), config);
}

#[derive(Debug, Serialize, Clone, Default, PartialEq)]
pub struct NetworkStatus {
    /// Airplanes.live has a Beast connection from this address.
    pub adsb_connected: bool,
    /// Airplanes.live has an MLAT connection from this address.
    pub mlat_connected: bool,
    /// The public address Airplanes.live saw the question come from.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub address: Option<String>,
    /// The Airplanes.live map centered on this feeder, when it gives one.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub map_link: Option<String>,
}

#[derive(Debug, Deserialize)]
struct FeedStatus {
    #[serde(default)]
    host: Option<String>,
    beast_clients: Vec<serde_json::Value>,
    mlat_clients: Vec<serde_json::Value>,
    #[serde(default)]
    map_link: Option<String>,
}

pub fn parse_feed_status(body: &str) -> Option<NetworkStatus> {
    let s: FeedStatus = serde_json::from_str(body).ok()?;
    Some(NetworkStatus {
        adsb_connected: !s.beast_clients.is_empty(),
        mlat_connected: !s.mlat_clients.is_empty(),
        address: s.host.filter(|h| !h.is_empty()),
        map_link: s.map_link.filter(|l| l.starts_with("https://")),
    })
}

#[derive(Debug, Serialize, Clone, Default)]
pub struct Status {
    pub receiver_revision: String,
    pub installed: bool,
    /// Container state ("running", "exited", ...), when it has one.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub state: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source: Option<SourceStatus>,
    /// What Airplanes.live reports for this device's public address.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub network: Option<NetworkStatus>,
    /// Why Airplanes.live couldn't be asked, in words.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub network_error: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub checked_at: Option<String>,
    /// The name shown on Airplanes.live's MLAT map.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub feeder_name: Option<String>,
    pub mlat_enabled: bool,
    /// What the station location lacks for MLAT (empty when it is fine).
    pub mlat_problems: Vec<String>,
}

struct Cached {
    at: Instant,
    checked_at: String,
    result: Result<NetworkStatus, String>,
}

static CACHE: Mutex<Option<Cached>> = Mutex::const_new(None);

pub(crate) async fn ask_airplanes_live() -> (Result<NetworkStatus, String>, String) {
    let mut cache = CACHE.lock().await;
    if let Some(c) = cache.as_ref() {
        if c.at.elapsed() < CACHE_FOR {
            return (c.result.clone(), c.checked_at.clone());
        }
    }
    let result = async {
        let client = reqwest::Client::builder()
            .timeout(Duration::from_secs(8))
            .user_agent(concat!("airwaves-manager/", env!("CARGO_PKG_VERSION")))
            .build()
            .map_err(|e| e.to_string())?;
        let res = client.get(STATUS_URL).send().await.map_err(|_| {
            "Airplanes.live couldn't be reached. Check this device's internet connection.".to_string()
        })?;
        if !res.status().is_success() {
            return Err(format!(
                "Airplanes.live answered with HTTP {}; try again in a minute.",
                res.status().as_u16()
            ));
        }
        let body = res.text().await.map_err(|e| e.to_string())?;
        parse_feed_status(&body)
            .ok_or_else(|| "Airplanes.live sent a status this version doesn't understand.".to_string())
    }
    .await;
    let checked_at = chrono::Utc::now().to_rfc3339();
    *cache = Some(Cached {
        at: Instant::now(),
        checked_at: checked_at.clone(),
        result: result.clone(),
    });
    (result, checked_at)
}

/// `GET /api/v1/apps/airplanes-live/status`
pub async fn get_status(State(state): State<AppState>) -> Result<Json<Status>, AppError> {
    let config = state.config.read_config().await?;
    let installed = crate::handlers::apps::recorded_app_ids(&config)
        .iter()
        .any(|id| id == APP_ID);
    let mut out = Status {
        installed,
        ..Default::default()
    };

    let client = crate::routes::receiver::find(&state, APP_ID).await?;
    out.receiver_revision = crate::routes::receiver::revision(&config, APP_ID, client.as_ref())?;
    out.state = client.map(|c| c.state);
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
            reachable: crate::planewatch::reachable(&host, port).await,
            host,
            port,
        });
    }
    out.feeder_name = Some(get("MLAT_USER")).filter(|n| !n.is_empty());
    out.mlat_enabled = crate::location::mlat_enabled(&env);
    if out.mlat_enabled && crate::location::uses_station(&env) {
        out.mlat_problems = crate::location::mlat_problems(&config.station);
    }
    let (result, checked_at) = ask_airplanes_live().await;
    out.checked_at = Some(checked_at);
    match result {
        Ok(n) => out.network = Some(n),
        Err(e) => out.network_error = Some(e),
    }
    Ok(Json(out))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn app(env: &[(&str, &str)]) -> CatalogApp {
        let raw = include_str!(
            "../../../armbian/userpatches/extensions/airwaves-os/config/catalog.json"
        );
        let mut app = serde_json::from_str::<Vec<CatalogApp>>(raw)
            .unwrap()
            .into_iter()
            .find(|a| a.id == APP_ID)
            .expect("airplanes-live in the catalog");
        for (k, v) in env {
            app.env.insert(k.to_string(), v.to_string());
        }
        app
    }

    #[test]
    fn catalog_default_feeds_with_mlat() {
        // The entry works as written, for anything that runs it without the manager.
        let a = app(&[]);
        assert_eq!(a.env["ULTRAFEEDER_CONFIG"], feed_config(true));
        assert!(crate::location::mlat_enabled(&a.env));
    }

    #[test]
    fn prepare_settles_uuid_name_and_mlat() {
        let mut a = app(&[("ENABLE_MLAT", "false"), ("MLAT_USER", "Kevin's roof!")]);
        prepare(&mut a);
        assert_eq!(a.env["ULTRAFEEDER_CONFIG"], "adsb,feed.airplanes.live,30004,beast_reduce_plus_out");
        assert_eq!(a.env["MLAT_USER"], "Kevin_s_roof_");
        assert!(!crate::location::mlat_enabled(&a.env), "MLAT off must not ask for an exact location");
        let made = a.env["UUID"].clone();
        assert!(uuid::Uuid::parse_str(&made).is_ok_and(|u| !u.is_nil()));

        // A second pass (re-apply, update) keeps the UUID.
        a.env.insert("ENABLE_MLAT".into(), "true".into());
        a.env.insert("MLAT_USER".into(), "".into());
        prepare(&mut a);
        assert_eq!(a.env["UUID"], made);
        assert_eq!(a.env["MLAT_USER"], format!("airwaves-{}", &made[..8]));
        assert!(a.env["ULTRAFEEDER_CONFIG"].ends_with(";mlat,feed.airplanes.live,31090,39003"));
    }

    #[test]
    fn feed_status() {
        let idle = parse_feed_status(
            r#"{"host":"203.0.113.7","beast_clients":[],"mlat_clients":[],"map_link":""}"#,
        )
        .unwrap();
        assert!(!idle.adsb_connected && !idle.mlat_connected);
        assert_eq!(idle.address.as_deref(), Some("203.0.113.7"));
        assert_eq!(idle.map_link, None);
        let up = parse_feed_status(
            r#"{"host":"203.0.113.7","beast_clients":[{"uuid":"x"}],"mlat_clients":[{"user":"a"}],"map_link":"https://globe.airplanes.live/?feed=x"}"#,
        )
        .unwrap();
        assert!(up.adsb_connected && up.mlat_connected);
        assert!(up.map_link.is_some());
        assert!(parse_feed_status(r#"{"nope":1}"#).is_none());
    }
}
