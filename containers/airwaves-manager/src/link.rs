//! Linking the device to an Airframes account (optional).
//!
//! Airwaves OS works fully without an account. When the owner signs in on
//! the Airframes page, the manager links the device right after the sign-in
//! (api `POST /feeder/device`, with the one feeder access token it sees) and
//! keeps the device token in /etc/airwaves/device.json, the same file a
//! network install writes. Every later call uses that device token, never an
//! account token:
//!
//! - heartbeat with health, apps and feeds (netinstall.rs heartbeat loop)
//! - `GET /devices/self`: the device name, the owner's plan and what it
//!   allows (backups, remote control, analytics), the account's stations
//! - `DELETE /devices/self` on sign-out
//!
//! Nothing here runs unless the owner signed in. Feeds to other aggregators
//! are reported by name and host only (never keys) and are never changed.
//!
//! Routes (under /api/v1/airframes):
//! - GET  /device   -> { linked, device_id, device?, account?, entitlements?, stations?, error? }
//!   (`?refresh=1` skips the 5-minute cache). Linking itself happens on
//!   sign-in (`POST /signin/poll`), since the access token is seen only once.

use axum::extract::Query;
use axum::Json;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::time::{Duration, Instant};
use tokio::sync::Mutex;

use crate::error::AppError;
use crate::ports::{ConfigPort, SystemPort};
use crate::AppState;

const SELF_TTL: Duration = Duration::from_secs(300);

static SELF_CACHE: Mutex<Option<(Instant, String, Value)>> = Mutex::const_new(None);

/// The body for `POST /feeder/device`, or None without a MAC address.
pub(crate) fn link_body(
    hostname: &str,
    mac: Option<&str>,
    info: Option<&crate::domain::SystemInfo>,
) -> Option<Value> {
    let mac = mac.filter(|m| !m.is_empty())?;
    let name = hostname.trim();
    let mut body = json!({
        "name": if name.is_empty() { "Airwaves OS" } else { name },
        "mac_address": mac,
        "agent_version": env!("CARGO_PKG_VERSION"),
    });
    if let Some(info) = info {
        let short = |s: &str| {
            let s = s.trim();
            (!s.is_empty()
                && s.len() <= 40
                && s.chars()
                    .all(|c| c.is_ascii_alphanumeric() || "._+-".contains(c)))
            .then(|| s.to_string())
        };
        if let Some(v) = short(&info.airwaves_version) {
            body["os_version"] = json!(v);
        }
        if let Some(v) = short(&info.airwaves_board) {
            body["board"] = json!(v);
        }
        if !info.model.trim().is_empty() {
            body["model"] = json!(info.model.trim().chars().take(120).collect::<String>());
        }
    }
    Some(body)
}

/// Links this device to the account that just signed in. Never fails the
/// sign-in: the outcome is only reported to the control app. A device that
/// already has a device token (network install, or linked before) keeps it.
pub(crate) async fn link_after_signin(state: &AppState, access_token: &str) -> Value {
    if let Some(token) = crate::netinstall::device_token().await {
        // Keep a working link; replace one Airframes revoked (removed on the
        // web or in Desktop), which the heartbeat no longer uses.
        let check = crate::airframes::http()
            .get(format!("{}/devices/self", crate::airframes::api_base()))
            .bearer_auth(&token)
            .send()
            .await;
        match check {
            Ok(r) if matches!(r.status().as_u16(), 401 | 403) => {
                *SELF_CACHE.lock().await = None;
                if let Err(e) = crate::netinstall::clear_device_file().await {
                    return json!({ "status": "failed", "reason": e.to_string() });
                }
            }
            _ => return json!({ "status": "linked" }),
        }
    }
    let info = state.system.get_info().ok();
    let hostname = match state.config.read_config().await {
        Ok(c) if !c.device.hostname.trim().is_empty() => c.device.hostname,
        _ => info
            .as_ref()
            .map(|i| i.hostname.clone())
            .unwrap_or_default(),
    };
    let mac = crate::netinstall::primary_mac().await;
    let Some(body) = link_body(&hostname, mac.as_deref(), info.as_ref()) else {
        return json!({ "status": "skipped", "reason": "no network address to identify the device" });
    };
    let resp = crate::airframes::http()
        .post(format!("{}/feeder/device", crate::airframes::api_base()))
        .bearer_auth(access_token)
        .json(&body)
        .send()
        .await;
    let resp = match resp {
        Ok(r) => r,
        Err(e) => {
            tracing::warn!("Airframes device link failed: {e}");
            return json!({ "status": "error", "message": "Airframes API unreachable" });
        }
    };
    let code = resp.status().as_u16();
    let v = resp.json::<Value>().await.unwrap_or(Value::Null);
    let token = v.get("device_token").and_then(|t| t.as_str());
    match token {
        Some(token) if code < 300 && token.starts_with("afd_") => {
            let file = crate::netinstall::DeviceFile {
                device_id: v.get("device_id").cloned(),
                device_token: Some(token.to_string()),
            };
            if let Err(e) = crate::netinstall::save_device_file(&file).await {
                tracing::warn!("Could not save the device link: {e}");
                return json!({ "status": "error", "message": e.to_string() });
            }
            *SELF_CACHE.lock().await = None;
            crate::netinstall::wake_heartbeat();
            tracing::info!("Linked to Airframes as device {}", v["device_id"]);
            json!({ "status": "linked", "device_id": v["device_id"] })
        }
        _ => {
            let message = v
                .get("message")
                .and_then(|m| m.as_str())
                .unwrap_or("unknown error");
            tracing::warn!("Airframes device link refused ({code}): {message}");
            json!({ "status": "error", "message": message })
        }
    }
}

/// Unlinks on sign-out: tells Airframes (best effort) and forgets the
/// device token, which stops the heartbeat.
pub(crate) async fn unlink() -> Result<bool, AppError> {
    *SELF_CACHE.lock().await = None;
    let Some(token) = crate::netinstall::device_token().await else {
        return Ok(false);
    };
    let resp = crate::airframes::http()
        .delete(format!("{}/devices/self", crate::airframes::api_base()))
        .bearer_auth(&token)
        .send()
        .await;
    match resp {
        Ok(r) if r.status().is_success() || r.status().as_u16() == 401 => {}
        Ok(r) => tracing::warn!("Airframes unlink answered {}", r.status()),
        Err(e) => tracing::warn!("Airframes unlink failed: {e}"),
    }
    // The remote call is best effort; removing the token here is what stops
    // the heartbeat, so its failure fails the sign-out.
    crate::netinstall::clear_device_file().await?;
    Ok(true)
}

/// GET /api/v1/airframes/device
pub async fn get_device(Query(q): Query<HashMap<String, String>>) -> Result<Json<Value>, AppError> {
    let Some(token) = crate::netinstall::device_token().await else {
        return Ok(Json(json!({ "linked": false })));
    };
    let refresh = q.get("refresh").is_some_and(|v| v == "1" || v == "true");
    {
        let cache = SELF_CACHE.lock().await;
        if let Some((at, t, v)) = cache.as_ref() {
            if !refresh && t == &token && at.elapsed() < SELF_TTL {
                return Ok(Json(v.clone()));
            }
        }
    }
    let resp = crate::airframes::http()
        .get(format!("{}/devices/self", crate::airframes::api_base()))
        .bearer_auth(&token)
        .send()
        .await;
    let out = match resp {
        Ok(r) if r.status().is_success() => {
            let v = match r.json::<Value>().await {
                Ok(v) => v,
                // Not cached: only a complete answer is.
                Err(_) => {
                    return Ok(Json(
                        json!({ "linked": true, "error": "Airframes sent an incomplete answer" }),
                    ))
                }
            };
            let mut out = json!({ "linked": true, "device_id": v.pointer("/device/id") });
            for k in ["device", "account", "entitlements", "stations"] {
                if let Some(x) = v.get(k) {
                    out[k] = x.clone();
                }
            }
            out
        }
        Ok(r) if r.status().as_u16() == 401 => {
            // Removed from the account on the web or in Desktop.
            json!({ "linked": false, "revoked": true })
        }
        Ok(r) => json!({ "linked": true, "error": format!("Airframes answered {}", r.status()) }),
        Err(_) => json!({ "linked": true, "error": "Airframes API unreachable" }),
    };
    if out.get("error").is_none() {
        *SELF_CACHE.lock().await = Some((Instant::now(), token, out.clone()));
    }
    Ok(Json(out))
}

/// What the device feeds, for the heartbeat: the xng Airframes station and
/// every configured aggregator feed, by name and host only (no keys).
pub(crate) fn feeds(config: &crate::domain::AirwavesConfig) -> Vec<Value> {
    let mut out = Vec::new();
    let env = crate::handlers::apps::recorded_app_env(config, crate::xng::APP_ID);
    if let Ok(ident) = crate::xng::normalize_station_id(
        env.get(crate::xng::STATION_ID_KEY)
            .map(String::as_str)
            .unwrap_or(""),
    ) {
        out.push(json!({ "app": crate::xng::APP_ID, "target": "airframes", "ident": ident }));
    }
    if let Some(obj) = config.aggregators.as_object() {
        for v in obj.values() {
            let Ok(f) = serde_json::from_value::<crate::domain::FeedConfig>(v.clone()) else {
                continue;
            };
            let target = if f.host.trim().is_empty() {
                f.name
            } else {
                f.host
            };
            out.push(json!({
                "app": f.app_id.unwrap_or(f.feed_type),
                "target": target,
                "state": if f.enabled { "enabled" } else { "disabled" },
            }));
        }
    }
    out.truncate(16);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn link_body_needs_a_mac_and_names_the_device() {
        assert_eq!(link_body("airwaves-3f2a", None, None), None);
        let b = link_body("  ", Some("dc:a6:32:01:02:03"), None).unwrap();
        assert_eq!(b["name"], "Airwaves OS");
        assert_eq!(b["mac_address"], "dc:a6:32:01:02:03");
        let b = link_body("airwaves-3f2a", Some("dc:a6:32:01:02:03"), None).unwrap();
        assert_eq!(b["name"], "airwaves-3f2a");
    }

    #[test]
    fn feeds_list_names_and_hosts_without_keys() {
        let mut config: crate::domain::AirwavesConfig = serde_json::from_value(json!({
            "version": 1,
            "device": { "id": "d", "name": "n", "hostname": "h" },
            "station": { "latitude": 0.0, "longitude": 0.0, "altitude_m": 0, "operator": "" },
            "network": { "mode": "dhcp" },
            "services": { "gateway": { "enabled": true }, "manager": { "enabled": true } },
            "aggregators": {
                "adsbfi": { "id": "adsbfi", "name": "adsb.fi", "feed_type": "beast", "protocol": "tcp",
                            "host": "feed.adsb.fi", "port": 30004, "enabled": true, "api_key": "secret" }
            },
            "apps": [{ "id": "xng", "env": { "XNG_STATION_ID": "xx-ksea" } }],
            "hardware": {},
            "preferences": {}
        }))
        .unwrap();
        let f = feeds(&config);
        assert_eq!(
            f[0],
            json!({ "app": "xng", "target": "airframes", "ident": "XX-KSEA" })
        );
        assert_eq!(
            f[1],
            json!({ "app": "beast", "target": "feed.adsb.fi", "state": "enabled" })
        );
        assert!(!serde_json::to_string(&f).unwrap().contains("secret"));
        config.aggregators = Value::Null;
        config.apps = json!([]);
        assert!(feeds(&config).is_empty());
    }
}
