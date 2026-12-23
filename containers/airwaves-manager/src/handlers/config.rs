use axum::extract::State;
use axum::Json;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::domain::AirwavesConfig;
use crate::ports::ConfigPort;
use crate::{AppError, AppState};

pub async fn get_config(
    State(state): State<AppState>,
) -> Result<Json<AirwavesConfig>, AppError> {
    let mut config = state.config.read_config().await?;
    super::feeds::hide_keys(&mut config.aggregators);
    redact_secrets(&mut config.apps);
    Ok(Json(config))
}

pub async fn update_config(
    State(state): State<AppState>,
    Json(config): Json<AirwavesConfig>,
) -> Result<Json<serde_json::Value>, AppError> {
    let _route_edit = crate::routes::EDIT.lock().await;
    state.config.replace_config(config, |next, current| {
        restore_redacted(&mut next.apps, current.map(|c| &c.apps).unwrap_or(&Value::Null));
        let old = current.map(|c| &c.aggregators).unwrap_or(&Value::Null);
        super::feeds::merge_keys(&mut next.aggregators, old, false)?;
        crate::routes::validate(current, next)
    }).await?;
    Ok(Json(serde_json::json!({"status": "updated"})))
}

/// Sentinel written into exported backups in place of secret values. On
/// restore, fields carrying this sentinel are merged back from the current
/// config so an exported backup can be re-imported without losing secrets.
pub const REDACTED: &str = "__REDACTED__";

/// Whether a JSON key names a secret (API keys, feeder sharing keys, WiFi
/// PSKs/passwords, tokens) rather than benign data like `hostname` or `id`.
pub(crate) fn is_sensitive_key(key: &str) -> bool {
    let k = key.to_ascii_lowercase();
    if k.contains("public") {
        return false;
    }
    k == "key"
        // ADS-B network clients: Flightradar24, Plane Finder, ADSBHub.
        || matches!(k.as_str(), "fr24key" | "fr24key_uat" | "sharecode" | "clientkey")
        || k == "psk"
        || k == "apikey"
        || k.ends_with("_pass")
        || k.ends_with("_key")
        || k.ends_with("-key")
        || k.contains("password")
        || k.contains("passphrase")
        || k.contains("secret")
        || k.contains("token")
}

/// Known credentials for a log request. Never format this list for diagnostics.
pub(super) struct LogFilter(Vec<String>);

fn short_code(secret: &str) -> bool {
    secret.len() < 6 && secret.bytes().all(|b| b.is_ascii_digit())
}

impl LogFilter {
    pub(super) fn new(config: &AirwavesConfig) -> Self {
        let mut values = Vec::new();
        for app in config.apps.as_array().into_iter().flatten() {
            if let Some(env) = app["env"].as_object() {
                for (key, value) in env {
                    if is_sensitive_key(key) {
                        if let Some(secret) = value.as_str().filter(|s| !s.is_empty()) {
                            values.push(secret.to_owned());
                        }
                    }
                }
            }
        }
        if let Some(feeds) = config.aggregators.as_object() {
            for row in feeds.values() {
                if let Some(secret) = row["api_key"].as_str().filter(|s| !s.is_empty()) {
                    values.push(secret.to_owned());
                }
            }
        }
        Self(values)
    }

    pub(super) fn filter(&self, logs: &str) -> String {
        let mut output = String::with_capacity(logs.len());
        for line in logs.split_inclusive('\n') {
            let lower = line.to_ascii_lowercase();
            if ["authorization:", "api_key", "api-key", "apikey", "password", "bearer ",
                "token=", "aprs_pass", "passcode", "smtp_pass", "/api/v1/feeders/"].iter().any(|s| lower.contains(s))
                || (line.contains("://") && line.contains(['@', '?']))
                || self.0.iter().any(|secret| line.contains(secret) && (
                    !short_code(secret) || [" pass ", "pass=", "auth ", "login ", "key="]
                        .iter().any(|key| lower.contains(key))
                ))
            {
                output.push_str(REDACTED);
                if line.ends_with('\n') {
                    output.push('\n');
                }
            } else if self.0.iter().any(|s| short_code(s) && line.contains(s)) {
                // A valid APRS code can be a single digit. Mask just the
                // matching token, preserving structured telemetry and the
                // surrounding message even when the value is ambiguous.
                let mut rest = line;
                while let Some(start) = rest.find(|c: char| c.is_ascii_digit()) {
                    output.push_str(&rest[..start]);
                    rest = &rest[start..];
                    let bytes = rest.as_bytes();
                    let mut end = 1;
                    while end < bytes.len() && (bytes[end].is_ascii_digit()
                        || (matches!(bytes[end], b'.' | b':') && bytes.get(end + 1).is_some_and(u8::is_ascii_digit))) {
                        end += 1;
                    }
                    let token = &rest[..end];
                    output.push_str(if self.0.iter().any(|s| short_code(s) && s == token) { REDACTED } else { token });
                    rest = &rest[end..];
                }
                output.push_str(rest);
            } else {
                output.push_str(line);
            }
        }
        output
    }
}

/// Secrets long enough to be found inside other values without false hits;
/// short codes (an APRS passcode) are only masked as whole values.
const MIN_EMBEDDED: usize = 12;

/// The secret values of one object (an app's env) that other settings next
/// to them may carry: the relay's `ULTRAFEEDER_CONFIG` holds a registered
/// station's key. Longest first, so one secret inside another can't leave
/// part of it showing.
pub(crate) fn embedded_secrets<'a>(settings: impl IntoIterator<Item = (&'a str, &'a str)>) -> Vec<String> {
    let mut secrets: Vec<String> = settings
        .into_iter()
        .filter(|(k, s)| is_sensitive_key(k) && *s != REDACTED && (s.len() >= MIN_EMBEDDED || station_key(k, s)))
        .map(|(_, s)| s.to_owned())
        .collect();
    secrets.sort_by_key(|s| std::cmp::Reverse(s.len()));
    secrets.dedup();
    secrets
}

/// A registered station's key (AussieADSB) is copied into the relay's
/// `ULTRAFEEDER_CONFIG` and may be as short as any feeder ID, so it is
/// masked there from the shortest length a station key can have.
fn station_key(key: &str, value: &str) -> bool {
    crate::adsb_networks::valid_feeder_id(value)
        && crate::adsb_networks::networks()
            .iter()
            .filter(|n| crate::adsb_networks::registered(n))
            .any(|n| crate::adsb_networks::station_key_setting(&n.id) == key)
}

fn object_secrets(map: &serde_json::Map<String, Value>) -> Vec<String> {
    embedded_secrets(map.iter().filter_map(|(k, v)| Some((k.as_str(), v.as_str()?))))
}

fn mask_embedded(value: &str, secrets: &[String]) -> String {
    secrets.iter().fold(value.to_owned(), |v, s| v.replace(s.as_str(), REDACTED))
}

/// A setting sent back with a sibling secret masked inside it, filled in
/// from what is stored: the stored value when that is what was masked, else
/// the one secret the settings hold, else the stored value as it is. `None`
/// when nothing is stored to fill it from.
pub(crate) fn unmask_embedded(sent: &str, stored: Option<&str>, secrets: &[String]) -> Option<String> {
    match stored {
        Some(cur) if mask_embedded(cur, secrets) == sent => Some(cur.to_owned()),
        _ if secrets.len() == 1 => Some(sent.replace(REDACTED, &secrets[0])),
        Some(cur) => Some(cur.to_owned()),
        None => None,
    }
}

fn redact_secrets(value: &mut Value) {
    match value {
        Value::Object(map) => {
            let secrets = object_secrets(map);
            for (k, v) in map.iter_mut() {
                if is_sensitive_key(k) && !v.is_null() && v != "" {
                    *v = Value::String(REDACTED.to_string());
                } else if let Some(s) = v.as_str().filter(|s| secrets.iter().any(|x| s.contains(x.as_str()))) {
                    *v = Value::String(mask_embedded(s, &secrets));
                } else {
                    redact_secrets(v);
                }
            }
        }
        Value::Array(items) => {
            for item in items.iter_mut() {
                redact_secrets(item);
            }
        }
        _ => {}
    }
}

/// Replace `__REDACTED__` sentinels in an uploaded config with the values
/// currently stored on the device; sentinels with no current counterpart are
/// dropped rather than persisted.
fn restore_redacted(uploaded: &mut Value, current: &Value) {
    match uploaded {
        Value::Object(map) => {
            let mut orphaned = Vec::new();
            for (k, v) in map.iter_mut() {
                if is_sensitive_key(k) && v.as_str() == Some(REDACTED) {
                    match current.get(k) {
                        Some(cur) => *v = cur.clone(),
                        None => orphaned.push(k.clone()),
                    }
                } else if let Some(s) = v.as_str().filter(|s| s.contains(REDACTED)) {
                    // A setting with a key masked inside it is never saved
                    // masked: it's filled in from the stored settings, or
                    // dropped when there is nothing to fill it from.
                    let secrets = current.as_object().map(object_secrets).unwrap_or_default();
                    match unmask_embedded(s, current.get(k).and_then(Value::as_str), &secrets) {
                        Some(full) => *v = Value::String(full),
                        None => orphaned.push(k.clone()),
                    }
                } else {
                    restore_redacted(v, current.get(k).unwrap_or(&Value::Null));
                }
            }
            for k in orphaned {
                map.remove(&k);
            }
        }
        Value::Array(items) => {
            for (i, item) in items.iter_mut().enumerate() {
                // App order changes when an app is removed or reinstalled.
                // Never resolve its credentials from a neighbor by index.
                let prior = if let Some(id) = item.get("id").and_then(Value::as_str) {
                    current.as_array().and_then(|rows| rows.iter().find(|r| r["id"] == id))
                } else {
                    current.get(i).filter(|r| r.get("id").is_none())
                };
                restore_redacted(item, prior.unwrap_or(&Value::Null));
            }
        }
        _ => {}
    }
}

/// Full system backup - exports config + catalog + feed configs
#[derive(Serialize, Deserialize)]
pub struct SystemBackup {
    pub version: String,
    pub timestamp: String,
    pub config: Value,
    pub catalog: Value,
}

pub async fn export_backup(
    State(state): State<AppState>,
) -> Result<Json<SystemBackup>, AppError> {
    let config = state.config.read_config().await?;
    let mut config_value = serde_json::to_value(&config)?;
    super::feeds::hide_keys(&mut config_value["aggregators"]);
    redact_secrets(&mut config_value);

    let catalog = tokio::fs::read_to_string("/etc/airwaves/catalog.json")
        .await
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or(serde_json::Value::Array(vec![]));

    Ok(Json(SystemBackup {
        version: "1".to_string(),
        timestamp: chrono::Utc::now().to_rfc3339(),
        config: config_value,
        catalog,
    }))
}

pub async fn import_backup(
    State(state): State<AppState>,
    Json(backup): Json<SystemBackup>,
) -> Result<Json<serde_json::Value>, AppError> {
    // Merge redacted secrets back from the current config, then validate
    // against the typed config structure before persisting anything.
    let _route_edit = crate::routes::EDIT.lock().await;
    let mut current = state.config.edit_config().await?;
    let current_value = serde_json::to_value(&*current)?;

    let mut uploaded = backup.config;
    if uploaded["device"]["id"].as_str() != Some(current.device.id.as_str()) {
        return Err(AppError::BadRequest(
            "This backup belongs to another device. Automatic station and feed transfer is unavailable. Set up the station and destinations on this receiver.".into()
        ));
    }
    if let Some(feeds) = uploaded.get_mut("aggregators") {
        super::feeds::merge_keys(feeds, &current.aggregators, true)?;
    }
    restore_redacted(&mut uploaded, &current_value);

    let config: AirwavesConfig = serde_json::from_value(uploaded)
        .map_err(|e| AppError::BadRequest(format!("Invalid config in backup: {}", e)))?;

    crate::routes::validate(Some(&current), &config)?;
    // Restore config
    *current = config;
    let saved = current.save().await?;
    crate::radio_settings::load_offsets(&saved);

    // The catalog in a backup is ignored: it chooses images, mounts and
    // privileges, so it only comes from the update channel.
    if backup.catalog.is_array() {
        tracing::info!("Ignoring the catalog in an uploaded backup");
    }

    Ok(Json(serde_json::json!({
        "status": "restored",
        "timestamp": backup.timestamp,
    })))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn logs_hide_known_credentials_headers_and_urls() {
        let filter = LogFilter(vec!["marked-key".into(), "1".into()]);
        assert_eq!(filter.filter("received 11 frames at 12:01"), "received 11 frames at 12:01");
        assert_eq!(filter.filter("user TEST pass 1 vers Client"), REDACTED);
        assert_eq!(filter.filter("client rejected (1)"), "client rejected (__REDACTED__)");
        let telemetry = "1:02:03 radio 1.25 at 10.0.0.1 v1.2.3";
        assert_eq!(filter.filter(telemetry), telemetry);
        let codes = LogFilter(vec!["12345".into(), "xyz".into()]);
        assert_eq!(codes.filter("reply:12345!"), "reply:__REDACTED__!");
        assert_eq!(codes.filter("client=abcxyz"), REDACTED);
        let out = filter.filter("connected\nmarked-key\nAuthorization: Basic abc\nhttps://a:b@host/\nAPI_KEY=key");
        assert_eq!(out, "connected\n__REDACTED__\n__REDACTED__\n__REDACTED__\n__REDACTED__");
    }

    #[test]
    fn saved_app_keys_follow_app_id_and_never_the_array_index() {
        let stored = json!([
            {"id":"plane-watch", "env":{"API_KEY":"marked-key"}},
            {"id":"radiosonde-auto-rx", "env":{"AUTORX_APRS_PASS":"12345","AUTORX_WEB_PASSWORD":""}}
        ]);
        let mut view = stored.clone();
        redact_secrets(&mut view);
        assert!(!view.to_string().contains("marked-key"));
        assert!(!view.to_string().contains("12345"));
        assert_eq!(view[1]["env"]["AUTORX_WEB_PASSWORD"], "");
        view.as_array_mut().unwrap().reverse();
        restore_redacted(&mut view, &stored);
        assert_eq!(view[0], stored[1]);
        assert_eq!(view[1], stored[0]);
    }

    #[test]
    fn redacts_secrets_but_not_benign_fields() {
        let mut value = json!({
            "device": {"id": "aw-123", "name": "Attic", "hostname": "airwaves-attic"},
            "aggregators": {
                "fr24": {"id": "fr24", "host": "feed.fr24.com", "api_key": "abc123"},
                "adsbx": {"id": "adsbx", "api_key": null}
            },
            "apps": {
                "installed": [{"id": "readsb", "env": {"FEEDER_KEY": "k1", "LAT": "37.0", "PUBLIC_KEY": "pk"}}]
            }
        });
        redact_secrets(&mut value);
        assert_eq!(value["device"]["hostname"], "airwaves-attic");
        assert_eq!(value["device"]["id"], "aw-123");
        assert_eq!(value["aggregators"]["fr24"]["api_key"], REDACTED);
        assert_eq!(value["aggregators"]["fr24"]["host"], "feed.fr24.com");
        assert!(value["aggregators"]["adsbx"]["api_key"].is_null());
        assert_eq!(value["apps"]["installed"][0]["env"]["FEEDER_KEY"], REDACTED);
        assert_eq!(value["apps"]["installed"][0]["env"]["LAT"], "37.0");
        assert_eq!(value["apps"]["installed"][0]["env"]["PUBLIC_KEY"], "pk");
    }

    #[test]
    fn restore_merges_sentinels_from_current_config() {
        let current = json!({
            "aggregators": {"fr24": {"id": "fr24", "api_key": "abc123"}}
        });
        let mut uploaded = json!({
            "aggregators": {
                "fr24": {"id": "fr24", "api_key": REDACTED},
                "new": {"id": "new", "api_key": REDACTED}
            }
        });
        restore_redacted(&mut uploaded, &current);
        assert_eq!(uploaded["aggregators"]["fr24"]["api_key"], "abc123");
        assert!(uploaded["aggregators"]["new"].get("api_key").is_none());
    }

    #[test]
    fn keys_copied_into_other_settings_are_masked_and_restored() {
        let key = "3f2a9c1e-77b0-4d1a-9b8e-0c5d2e6f1a44";
        let cfg = format!("adsb,aussieadsb.com,41234,beast_reduce_plus_out,uuid={key};mlat,aussieadsb.com,30000,name={key},uuid={key}");
        let stored = json!([{"id": "adsb-networks", "env": {
            "AUSSIEADSB_KEY": key,
            "ULTRAFEEDER_CONFIG": cfg,
            "APRS_PASS": "12345",
            "BEASTPORT": "12345",
        }}]);
        let mut view = stored.clone();
        redact_secrets(&mut view);
        let env = &view[0]["env"];
        assert_eq!(env["AUSSIEADSB_KEY"], REDACTED);
        let shown = env["ULTRAFEEDER_CONFIG"].as_str().unwrap();
        assert!(!shown.contains(key), "{shown}");
        assert!(shown.contains("aussieadsb.com,41234") && shown.contains("name=__REDACTED__"), "{shown}");
        // Short codes are only masked whole, never inside other values.
        assert_eq!(env["BEASTPORT"], "12345");

        // A station key as short as a feeder ID may be is masked inside too.
        let short = "a1b2c3d4";
        let mut view_short = json!([{"id": "adsb-networks", "env": {
            "AUSSIEADSB_KEY": short,
            "ULTRAFEEDER_CONFIG": cfg.replace(key, short),
        }}]);
        redact_secrets(&mut view_short);
        let shown_short = view_short[0]["env"]["ULTRAFEEDER_CONFIG"].as_str().unwrap();
        assert!(!shown_short.contains(short) && shown_short.contains("uuid=__REDACTED__"), "{shown_short}");

        // Saving the view back keeps the stored values.
        let mut back = view.clone();
        restore_redacted(&mut back, &stored);
        assert_eq!(back, stored);
        // A changed value (an older backup) gets the app's one key back.
        let mut edited = view.clone();
        edited[0]["env"]["ULTRAFEEDER_CONFIG"] = json!("adsb,example.org,30004,beast_out,uuid=__REDACTED__");
        restore_redacted(&mut edited, &stored);
        assert_eq!(edited[0]["env"]["ULTRAFEEDER_CONFIG"], format!("adsb,example.org,30004,beast_out,uuid={key}"));
        assert_eq!(edited[0]["env"]["AUSSIEADSB_KEY"], key);
        // With two keys it can't tell which went where: the stored value stays.
        let two = vec!["a".repeat(16), "b".repeat(16)];
        assert_eq!(unmask_embedded("x=__REDACTED__", Some("x=old"), &two).as_deref(), Some("x=old"));
        assert_eq!(unmask_embedded("x=__REDACTED__", None, &two), None);
    }
}
