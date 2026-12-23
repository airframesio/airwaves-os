//! Station location: where the antenna is, and how much of that other
//! services are told.
//!
//! The position in config.json `station` is always the real one. Local apps
//! (xng, readsb, tar1090, ACARS Hub) get it as is. What leaves the device
//! depends on `station.sharing`:
//!
//! - `airframes`: the position registered with Airframes (`POST
//!   /feeder/station`, `PUT /devices/self/location`) and the ATC audio feed.
//!   `approximate` snaps it to the middle of a grid cell `approx_km` wide
//!   before it is sent, so Airframes never sees the precise one; `hidden`
//!   sends none (Airframes then places the station from its internet
//!   address, like any feeder without a location).
//! - `feeders`: the position filled into feeder apps for other networks
//!   (catalog category `feeder`, e.g. Plane.Watch). `precise` or
//!   `approximate`.
//!
//! MLAT works out aircraft positions from the time a signal reaches several
//! receivers, so each receiver's position must be exact (metres, with
//! altitude). While an app with MLAT on uses the station location, the
//! location must be precise: set from the browser, the map or typed (not
//! from the internet address), with an altitude, and not approximated for
//! feeders. [`mlat_problems`] lists what is missing; installs and location
//! changes that break it are refused.
//!
//! Apps get the position in the env keys they declare ([`LAT_KEYS`] ...)
//! when those are left blank. The filled values are not recorded, so a
//! location change reaches them on the next (re)create; saving a new
//! location re-creates the apps that use it.

use std::collections::HashMap;
use std::time::Duration;

use axum::extract::State;
use axum::Json;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use tokio::sync::Mutex;

use crate::domain::{AirwavesConfig, CatalogApp, LocationSharing, ShareLevel, StationConfig};
use crate::error::AppError;
use crate::ports::ConfigPort;
use crate::AppState;

/// Env keys apps read the antenna latitude, longitude and altitude from.
pub const LAT_KEYS: &[&str] = &["READSB_LAT", "LAT", "ADSB_LAT", "LATITUDE"];
pub const LON_KEYS: &[&str] = &["READSB_LON", "LONG", "LON", "ADSB_LON", "LONGITUDE"];
/// Altitudes are written with a unit (`36m`), which readsb, ultrafeeder
/// and most sdr-enthusiasts feeders accept; the clients in
/// [`crate::adsb_networks::plain_altitude`] get plain meters.
pub const ALT_KEYS: &[&str] = &["READSB_ALT", "ALT", "ALT_M"];

/// Positions worse than this (metres) are not precise enough for MLAT.
pub const MLAT_MAX_ACCURACY_M: f64 = 100.0;
/// ATC feed rounding (metres) for each Airframes share level. 500 m is what
/// the feed used before location sharing existed.
const ATC_PRECISE_M: u32 = 500;
const ATC_HIDDEN_M: u32 = 111_000;

const APPROX_KM: std::ops::RangeInclusive<u32> = 1..=50;

/// True when the station has a usable position (not unset 0,0).
pub fn is_set(s: &StationConfig) -> bool {
    s.latitude.is_finite()
        && s.longitude.is_finite()
        && (-90.0..=90.0).contains(&s.latitude)
        && (-180.0..=180.0).contains(&s.longitude)
        && !(s.latitude == 0.0 && s.longitude == 0.0)
}

/// The middle of the grid cell `km` wide that holds (lat, lon). The same
/// position always gives the same answer, so repeated reports cannot be
/// averaged back to the real one.
pub fn approximate(lat: f64, lon: f64, km: u32) -> (f64, f64) {
    let km = f64::from(km.clamp(*APPROX_KM.start(), *APPROX_KM.end()));
    let step_lat = km / 111.32;
    let cell_lat = (((lat + 90.0) / step_lat).floor() + 0.5) * step_lat - 90.0;
    let cell_lat = cell_lat.clamp(-89.9, 89.9);
    let step_lon = km / (111.32 * cell_lat.to_radians().cos().max(0.01));
    let mut cell_lon = (((lon + 180.0) / step_lon).floor() + 0.5) * step_lon - 180.0;
    if cell_lon > 180.0 {
        cell_lon -= 360.0;
    }
    let round = |v: f64| (v * 1e5).round() / 1e5;
    (round(cell_lat), round(cell_lon))
}

/// The position a destination with `level` gets, if any.
pub fn shared_position(s: &StationConfig, level: ShareLevel) -> Option<(f64, f64)> {
    if !is_set(s) {
        return None;
    }
    match level {
        ShareLevel::Precise => Some((s.latitude, s.longitude)),
        ShareLevel::Approximate => Some(approximate(s.latitude, s.longitude, s.sharing.approx_km)),
        ShareLevel::Hidden => None,
    }
}

/// The position registered with Airframes.
pub fn airframes_position(config: &AirwavesConfig) -> Option<(f64, f64)> {
    shared_position(&config.station, config.station.sharing.airframes)
}

/// How finely the xng ATC feed reports the station position, in metres.
pub fn atc_precision_m(config: &AirwavesConfig) -> u32 {
    match config.station.sharing.airframes {
        ShareLevel::Precise => ATC_PRECISE_M,
        ShareLevel::Approximate => (config.station.sharing.approx_km * 1000).max(ATC_PRECISE_M),
        ShareLevel::Hidden => ATC_HIDDEN_M,
    }
}

fn truthy(v: &str) -> bool {
    matches!(
        v.trim().to_ascii_lowercase().as_str(),
        "true" | "1" | "yes" | "on" | "enabled"
    )
}

/// Whether an app's env turns MLAT on.
pub fn mlat_enabled(env: &HashMap<String, String>) -> bool {
    env.iter().any(|(k, v)| {
        let k = k.to_ascii_uppercase();
        match k.as_str() {
            // ALLOW_MLAT: PiAware.
            "ENABLE_MLAT" | "MLAT" | "MLAT_ENABLED" | "MLAT_ENABLE" | "ALLOW_MLAT" => truthy(v),
            // ultrafeeder: `adsb,host,port,beast_reduce_plus_out;mlat,host,port,...`
            "ULTRAFEEDER_CONFIG" => v
                .to_ascii_lowercase()
                .split(';')
                .any(|e| e.trim().starts_with("mlat,")),
            _ => false,
        }
    })
}

fn blank_key<'a>(env: &HashMap<String, String>, keys: &'a [&'a str]) -> Option<&'a str> {
    keys.iter()
        .copied()
        .find(|k| env.get(*k).is_some_and(|v| v.trim().is_empty()))
}

/// Whether the app takes its position from the station location: it has a
/// latitude key and leaves it blank.
pub fn uses_station(env: &HashMap<String, String>) -> bool {
    blank_key(env, LAT_KEYS).is_some()
}

/// Fill the app's blank position keys from the station location (feeder
/// apps get the `feeders` share level). Run on a copy just before the
/// container is created; the recorded env keeps the blanks.
pub fn fill_position(app: &mut CatalogApp, config: &AirwavesConfig) {
    let s = &config.station;
    let level = if app.category == "feeder" {
        match s.sharing.feeders {
            ShareLevel::Hidden => ShareLevel::Approximate,
            l => l,
        }
    } else {
        ShareLevel::Precise
    };
    let Some((lat, lon)) = shared_position(s, level) else {
        return;
    };
    let digits = if level == ShareLevel::Precise { 6 } else { 4 };
    let lat_key = blank_key(&app.env, LAT_KEYS);
    let lon_key = blank_key(&app.env, LON_KEYS);
    let filled = if let (Some(lk), Some(ok)) = (lat_key, lon_key) {
        app.env.insert(lk.to_string(), format!("{lat:.digits$}"));
        app.env.insert(ok.to_string(), format!("{lon:.digits$}"));
        true
    } else {
        false
    };
    // Clients that won't start without an altitude get it even when the
    // owner typed the coordinates; others only with precise coordinates.
    let needed = crate::adsb_networks::needs_altitude(&app.id);
    if (needed || (filled && level == ShareLevel::Precise)) && s.altitude_m != 0 {
        if let Some(ak) = blank_key(&app.env, ALT_KEYS) {
            let alt = if crate::adsb_networks::plain_altitude(&app.id) {
                s.altitude_m.to_string()
            } else {
                format!("{}m", s.altitude_m)
            };
            app.env.insert(ak.to_string(), alt);
        }
    }
}

/// What keeps the station location from being good enough for MLAT, in
/// words for the person. Empty when it is fine.
pub fn mlat_problems(s: &StationConfig) -> Vec<String> {
    let mut out = Vec::new();
    if !is_set(s) {
        out.push("Set the antenna's location.".to_string());
        return out;
    }
    if s.source == "ip" {
        out.push(
            "The location was guessed from your internet address, which is only accurate to a town or region. Place the antenna on the map, use your browser's location or type its coordinates."
                .to_string(),
        );
    } else if s.accuracy_m.is_some_and(|a| a > MLAT_MAX_ACCURACY_M) {
        out.push(format!(
            "The location is only accurate to about {} m. MLAT needs it to within {} m: place the antenna on the map or type its coordinates.",
            s.accuracy_m.unwrap_or_default().round(),
            MLAT_MAX_ACCURACY_M
        ));
    }
    if s.altitude_m == 0 {
        out.push("Set the antenna's altitude above sea level.".to_string());
    }
    if s.sharing.feeders != ShareLevel::Precise {
        out.push(
            "Feeder apps are given an approximate location. MLAT needs the exact one.".to_string(),
        );
    }
    out
}

/// Installed apps with MLAT on that take the station location: (id, name).
pub fn mlat_apps(config: &AirwavesConfig) -> Vec<(String, String)> {
    config
        .apps
        .as_array()
        .map(|apps| {
            apps.iter()
                .filter_map(|a| {
                    let id = a.get("id")?.as_str()?.to_string();
                    let env: HashMap<String, String> =
                        serde_json::from_value(a.get("env")?.clone()).ok()?;
                    (mlat_enabled(&env) && uses_station(&env)).then(|| {
                        let name = a
                            .get("name")
                            .and_then(|n| n.as_str())
                            .unwrap_or(&id)
                            .to_string();
                        (id, name)
                    })
                })
                .collect()
        })
        .unwrap_or_default()
}

fn uses_xng(app: &CatalogApp) -> bool {
    app.env.get("BEASTHOST").is_some_and(|h| crate::app_sources::xng_host(h))
}

pub fn migrate_xng_mlat(app: &mut CatalogApp) {
    if crate::adsb_networks::is_feeder_app(&app.id) && uses_xng(app) {
        crate::adsb_networks::mlat_off(app);
    }
}

/// Refuse to install or reconfigure an app with MLAT on that takes the
/// station location while that location is not precise enough.
pub fn check_mlat_install(app: &CatalogApp, config: &AirwavesConfig) -> Result<(), AppError> {
    if mlat_enabled(&app.env) && uses_xng(app) {
        return Err(AppError::BadRequest(
            "Turn off MLAT for xng or choose a receiver with a verified sample clock. ADS-B forwarding can run without MLAT.".into(),
        ));
    }
    if !(mlat_enabled(&app.env) && uses_station(&app.env)) {
        return Ok(());
    }
    let problems = mlat_problems(&config.station);
    if problems.is_empty() {
        return Ok(());
    }
    Err(AppError::BadRequest(format!(
        "MLAT needs the antenna's exact position, and {} takes it from the station location in Settings. {}",
        app.name,
        problems.join(" ")
    )))
}

// ---------- HTTP ----------

/// `GET/PUT /api/v1/location` body.
#[derive(Debug, Deserialize)]
pub struct LocationUpdate {
    pub latitude: Option<f64>,
    pub longitude: Option<f64>,
    #[serde(default)]
    pub altitude_m: Option<f64>,
    #[serde(default)]
    pub source: Option<String>,
    #[serde(default)]
    pub accuracy_m: Option<f64>,
    #[serde(default)]
    pub sharing: Option<LocationSharing>,
}

#[derive(Debug, Serialize)]
struct Shared {
    level: ShareLevel,
    latitude: Option<f64>,
    longitude: Option<f64>,
}

fn shared_json(s: &StationConfig, level: ShareLevel) -> Shared {
    let pos = shared_position(s, level);
    Shared {
        level,
        latitude: pos.map(|p| p.0),
        longitude: pos.map(|p| p.1),
    }
}

fn view(config: &AirwavesConfig, extra: Value) -> Value {
    let s = &config.station;
    let mlat: Vec<Value> = mlat_apps(config)
        .into_iter()
        .map(|(id, name)| json!({ "id": id, "name": name }))
        .collect();
    let mut v = json!({
        "set": is_set(s),
        "latitude": is_set(s).then_some(s.latitude),
        "longitude": is_set(s).then_some(s.longitude),
        "altitude_m": s.altitude_m,
        "source": s.source,
        "accuracy_m": s.accuracy_m,
        "sharing": s.sharing,
        "shared": {
            "airframes": shared_json(s, s.sharing.airframes),
            "feeders": shared_json(s, match s.sharing.feeders { ShareLevel::Hidden => ShareLevel::Approximate, l => l }),
        },
        "mlat": {
            "apps": mlat,
            "problems": mlat_problems(s),
            "max_accuracy_m": MLAT_MAX_ACCURACY_M,
        },
    });
    if let (Some(obj), Value::Object(extra)) = (v.as_object_mut(), extra) {
        obj.extend(extra);
    }
    v
}

pub async fn get_location(State(state): State<AppState>) -> Result<Json<Value>, AppError> {
    let config = state.config.read_config().await?;
    Ok(Json(view(&config, json!({}))))
}

const SOURCES: &[&str] = &["browser", "ip", "search", "map", "manual", "netinstall"];

/// Apply `u` to `s`, checking ranges. Pure, for tests.
pub fn apply_update(s: &StationConfig, u: &LocationUpdate) -> Result<StationConfig, String> {
    let mut next = s.clone();
    match (u.latitude, u.longitude) {
        (Some(lat), Some(lon)) => {
            if !(lat.is_finite() && lon.is_finite() && lat.abs() <= 90.0 && lon.abs() <= 180.0) {
                return Err(
                    "Latitude must be between -90 and 90 and longitude between -180 and 180."
                        .into(),
                );
            }
            next.latitude = lat;
            next.longitude = lon;
        }
        (None, None) => {}
        _ => return Err("Send both latitude and longitude.".into()),
    }
    if let Some(alt) = u.altitude_m {
        if !alt.is_finite() || !(-500.0..=9000.0).contains(&alt) {
            return Err("Altitude must be between -500 and 9000 m.".into());
        }
        next.altitude_m = alt.round() as i32;
    }
    if let Some(src) = &u.source {
        let src = src.trim().to_ascii_lowercase();
        if !src.is_empty() && !SOURCES.contains(&src.as_str()) {
            return Err(format!("source must be one of {}", SOURCES.join(", ")));
        }
        next.source = src;
        // A new source replaces the old accuracy; the body sends the new one.
        next.accuracy_m = None;
    }
    if let Some(acc) = u.accuracy_m {
        next.accuracy_m = (acc.is_finite() && acc > 0.0).then_some(acc);
    }
    if let Some(sharing) = &u.sharing {
        if !APPROX_KM.contains(&sharing.approx_km) {
            return Err(format!(
                "approx_km must be between {} and {}",
                APPROX_KM.start(),
                APPROX_KM.end()
            ));
        }
        if sharing.feeders == ShareLevel::Hidden {
            return Err("Feeder apps need a location; choose precise or approximate.".into());
        }
        next.sharing = sharing.clone();
    }
    if !is_set(&next) {
        next.latitude = 0.0;
        next.longitude = 0.0;
    }
    Ok(next)
}

/// Whether a station change reaches the apps (their filled position).
fn apps_affected(a: &StationConfig, b: &StationConfig) -> bool {
    a.latitude != b.latitude
        || a.longitude != b.longitude
        || a.altitude_m != b.altitude_m
        || a.sharing != b.sharing
}

pub async fn put_location(
    State(state): State<AppState>,
    Json(u): Json<LocationUpdate>,
) -> Result<Json<Value>, AppError> {
    // Serialize the position and privacy decision with an in-flight receiver edit.
    let route_edit = crate::routes::EDIT.lock().await;
    let mut config = state.config.edit_config().await?;
    let before = config.station.clone();
    let next = apply_update(&before, &u).map_err(AppError::BadRequest)?;
    config.station = next.clone();
    let mlat = mlat_apps(&config);
    if !mlat.is_empty() {
        let problems = mlat_problems(&next);
        if !problems.is_empty() {
            let names: Vec<_> = mlat.iter().map(|(_, n)| n.as_str()).collect();
            return Err(AppError::BadRequest(format!(
                "MLAT is on in {}, which needs the antenna's exact position. {} Turn MLAT off in the app first to use a rougher location.",
                names.join(", "),
                problems.join(" ")
            )));
        }
    }
    if apps_affected(&before, &next) {
        // auto_rx's station.cfg must still be valid with the new location
        // (SondeHub and APRS uploads need one): say so now rather than save
        // a location its re-apply would then refuse.
        if position_apps(&config).iter().any(|id| id == crate::autorx::APP_ID) {
            let env = crate::handlers::apps::recorded_app_env(&config, crate::autorx::APP_ID);
            crate::autorx::render_station_cfg(&env, crate::autorx::station_position(&env, &config))
                .map_err(|e| AppError::BadRequest(format!("radiosonde_auto_rx: {e}")))?;
        }
    }
    let config = config.save().await?;
    drop(route_edit);

    let restart: Vec<String> = if apps_affected(&before, &next) {
        position_apps(&config)
    } else {
        Vec::new()
    };
    if !restart.is_empty() {
        let st = state.clone();
        let ids = restart.clone();
        tokio::spawn(async move {
            for id in ids {
                // Keep a version the user pinned.
                let tag = crate::handlers::apps::pinned_image_tag(&st, &id).await;
                if let Err(e) =
                    crate::handlers::apps::reapply_app(&st, &id, HashMap::new(), tag).await
                {
                    tracing::warn!("Location changed, but re-creating {id} failed: {e}");
                }
            }
        });
    }
    wake_sync();
    Ok(Json(view(&config, json!({ "restarting": restart }))))
}

/// Installed apps whose container uses the station position: xng,
/// radiosonde_auto_rx (its station.cfg) and apps that leave a position key
/// blank.
fn position_apps(config: &AirwavesConfig) -> Vec<String> {
    config
        .apps
        .as_array()
        .map(|apps| {
            apps.iter()
                .filter_map(|a| {
                    let id = a.get("id")?.as_str()?.to_string();
                    if id == crate::xng::APP_ID || id == crate::autorx::APP_ID {
                        return Some(id);
                    }
                    let env: HashMap<String, String> =
                        serde_json::from_value(a.get("env")?.clone()).ok()?;
                    uses_station(&env).then_some(id)
                })
                .collect()
        })
        .unwrap_or_default()
}

// ---------- Detection from the internet address ----------

#[derive(Debug, Serialize, PartialEq)]
pub struct Detected {
    pub latitude: f64,
    pub longitude: f64,
    /// Rough uncertainty: IP locations are good to a town at best.
    pub accuracy_m: f64,
    pub city: Option<String>,
    pub region: Option<String>,
    pub country: Option<String>,
    pub provider: &'static str,
}

fn num(v: &Value) -> Option<f64> {
    v.as_f64()
        .or_else(|| v.as_str().and_then(|s| s.trim().parse().ok()))
}

fn text(v: &Value) -> Option<String> {
    v.as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
}

/// Read one provider's answer.
pub fn parse_detected(provider: &'static str, v: &Value) -> Option<Detected> {
    if v.get("success").and_then(Value::as_bool) == Some(false)
        || v.get("error").and_then(Value::as_bool) == Some(true)
    {
        return None;
    }
    let lat = num(v.get("latitude")?)?;
    let lon = num(v.get("longitude")?)?;
    if !(lat.abs() <= 90.0 && lon.abs() <= 180.0) || (lat == 0.0 && lon == 0.0) {
        return None;
    }
    let accuracy_km = v
        .get("accuracy")
        .and_then(num)
        .filter(|a| *a > 0.0)
        .unwrap_or(25.0);
    Some(Detected {
        latitude: lat,
        longitude: lon,
        accuracy_m: accuracy_km * 1000.0,
        city: v.get("city").and_then(text),
        region: v.get("region").and_then(text),
        country: v
            .get("country_name")
            .and_then(text)
            .or_else(|| v.get("country").and_then(text)),
        provider,
    })
}

/// Free IP location services that need no key, tried in order.
const PROVIDERS: &[(&str, &str)] = &[
    ("geojs.io", "https://get.geojs.io/v1/ip/geo.json"),
    ("ipwho.is", "https://ipwho.is/"),
    ("ipapi.co", "https://ipapi.co/json/"),
];

/// `GET /api/v1/location/detect`: the device's rough position from its
/// public internet address. Works where the browser cannot share its
/// location (the control app over plain HTTP).
pub async fn detect_location() -> Result<Json<Detected>, AppError> {
    let client = crate::airframes::http();
    for (name, url) in PROVIDERS {
        let resp = client
            .get(*url)
            .timeout(Duration::from_secs(8))
            .send()
            .await;
        let Ok(resp) = resp else { continue };
        if !resp.status().is_success() {
            continue;
        }
        let Ok(v) = resp.json::<Value>().await else {
            continue;
        };
        if let Some(d) = parse_detected(name, &v) {
            return Ok(Json(d));
        }
    }
    Err(AppError::Internal(
        "Could not look up this device's location from its internet address. Check that it is online, or place it on the map."
            .into(),
    ))
}

// ---------- Airframes station sync ----------

/// The last body Airframes accepted, so the heartbeat only sends changes.
static SYNCED: Mutex<Option<Value>> = Mutex::const_new(None);

/// Make the next heartbeat send the location again.
pub fn wake_sync() {
    crate::netinstall::wake_heartbeat();
}

/// `PUT /devices/self/location` body for the station linked to this device.
pub fn sync_body(config: &AirwavesConfig) -> Value {
    let s = &config.station;
    let level = s.sharing.airframes;
    let mut body = json!({ "privacy": level });
    if let Some((lat, lon)) = shared_position(s, level) {
        body["latitude"] = json!(lat);
        body["longitude"] = json!(lon);
        if level == ShareLevel::Precise && s.altitude_m != 0 {
            body["altitude_m"] = json!(s.altitude_m);
        }
    }
    body
}

/// Tell Airframes the station location when it changed since the last
/// accepted report (called after each heartbeat). Older api-servers answer
/// 404; that is remembered like a success so it is not retried every minute.
pub async fn sync_airframes(state: &AppState, device_token: &str) {
    let Ok(config) = state.config.read_config().await else {
        return;
    };
    let body = sync_body(&config);
    if SYNCED.lock().await.as_ref() == Some(&body) {
        return;
    }
    let resp = crate::airframes::http()
        .put(format!(
            "{}/devices/self/location",
            crate::airframes::api_base()
        ))
        .bearer_auth(device_token)
        .json(&body)
        .send()
        .await;
    match resp {
        Ok(r) if r.status().is_success() || r.status().as_u16() == 404 => {
            tracing::info!(
                "Airframes station location: {} ({})",
                body["privacy"].as_str().unwrap_or("?"),
                r.status()
            );
            *SYNCED.lock().await = Some(body);
        }
        Ok(r) => tracing::warn!("Airframes station location refused ({})", r.status()),
        Err(e) => tracing::warn!("Airframes station location not sent: {e}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn station(lat: f64, lon: f64) -> StationConfig {
        StationConfig {
            latitude: lat,
            longitude: lon,
            altitude_m: 40,
            source: "map".into(),
            ..Default::default()
        }
    }

    #[test]
    fn approximate_is_stable_and_within_the_cell() {
        for (lat, lon) in [
            (47.4502, -122.3088),
            (-33.9461, 151.1772),
            (64.1, -21.9),
            (0.01, 179.99),
        ] {
            for km in [1, 5, 10, 25] {
                let (a, b) = approximate(lat, lon, km);
                assert_eq!((a, b), approximate(lat, lon, km));
                let dlat = (a - lat).abs() * 111.32;
                let dlon = (b - lon).abs() * 111.32 * a.to_radians().cos();
                assert!(
                    dlat <= f64::from(km) / 2.0 + 0.01,
                    "{lat},{lon} {km}: dlat {dlat}"
                );
                assert!(
                    dlon <= f64::from(km) / 2.0 + 0.05 || (b - lon).abs() > 180.0,
                    "{lat},{lon} {km}: dlon {dlon}"
                );
            }
        }
        // Two points in one cell report the same position.
        assert_eq!(
            approximate(47.4502, -122.3088, 25),
            approximate(47.4509, -122.3081, 25)
        );
    }

    #[test]
    fn share_levels() {
        let mut s = station(47.4502, -122.3088);
        assert_eq!(
            shared_position(&s, ShareLevel::Precise),
            Some((47.4502, -122.3088))
        );
        assert_eq!(shared_position(&s, ShareLevel::Hidden), None);
        s.sharing.approx_km = 10;
        let (lat, lon) = shared_position(&s, ShareLevel::Approximate).unwrap();
        assert!((lat - 47.4502).abs() > 1e-4 || (lon + 122.3088).abs() > 1e-4);
        assert_eq!(
            shared_position(&station(0.0, 0.0), ShareLevel::Precise),
            None
        );
    }

    #[test]
    fn sync_body_follows_the_airframes_level() {
        let mut c = test_config();
        c.station = station(47.4502, -122.3088);
        assert_eq!(
            sync_body(&c),
            json!({ "privacy": "precise", "latitude": 47.4502, "longitude": -122.3088, "altitude_m": 40 })
        );
        c.station.sharing.airframes = ShareLevel::Hidden;
        assert_eq!(sync_body(&c), json!({ "privacy": "hidden" }));
        c.station.sharing.airframes = ShareLevel::Approximate;
        let b = sync_body(&c);
        assert_eq!(b["privacy"], "approximate");
        assert!(b.get("altitude_m").is_none());
        assert_ne!(b["latitude"], json!(47.4502));
    }

    #[test]
    fn mlat_detection() {
        let env = |pairs: &[(&str, &str)]| {
            pairs
                .iter()
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .collect::<HashMap<_, _>>()
        };
        assert!(mlat_enabled(&env(&[("ENABLE_MLAT", "true")])));
        assert!(!mlat_enabled(&env(&[("ENABLE_MLAT", "false")])));
        assert!(mlat_enabled(&env(&[(
            "ULTRAFEEDER_CONFIG",
            "adsb,feed.x,30004,beast_reduce_plus_out;mlat,feed.x,31090,39000"
        )])));
        assert!(!mlat_enabled(&env(&[(
            "ULTRAFEEDER_CONFIG",
            "adsb,feed.x,30004,beast_reduce_plus_out"
        )])));
        assert!(uses_station(&env(&[("LAT", ""), ("LONG", "")])));
        assert!(!uses_station(&env(&[("LAT", "47.1"), ("LONG", "-122")])));
    }

    #[test]
    fn mlat_needs_a_precise_location_with_altitude() {
        let mut s = station(47.4502, -122.3088);
        assert!(mlat_problems(&s).is_empty());
        s.source = "ip".into();
        assert_eq!(mlat_problems(&s).len(), 1);
        s.source = "browser".into();
        s.accuracy_m = Some(1500.0);
        assert_eq!(mlat_problems(&s).len(), 1);
        s.accuracy_m = Some(12.0);
        s.altitude_m = 0;
        s.sharing.feeders = ShareLevel::Approximate;
        assert_eq!(mlat_problems(&s).len(), 2);
        // Airframes sharing never matters for MLAT.
        let mut s = station(47.4502, -122.3088);
        s.sharing.airframes = ShareLevel::Hidden;
        assert!(mlat_problems(&s).is_empty());
        assert_eq!(mlat_problems(&station(0.0, 0.0)).len(), 1);
    }

    #[test]
    fn fill_position_by_category() {
        let mut c = test_config();
        c.station = station(47.4502, -122.3088);
        c.station.sharing.feeders = ShareLevel::Approximate;
        let mut app = test_app(
            "plane-watch",
            "feeder",
            &[
                ("LAT", ""),
                ("LONG", ""),
                ("ALT", ""),
                ("ENABLE_MLAT", "false"),
            ],
        );
        fill_position(&mut app, &c);
        assert_ne!(app.env["LAT"], "47.450200");
        assert_eq!(app.env["ALT"], "");
        let mut app = test_app(
            "readsb",
            "decoder",
            &[("READSB_LAT", ""), ("READSB_LON", ""), ("READSB_ALT", "")],
        );
        fill_position(&mut app, &c);
        assert_eq!(app.env["READSB_LAT"], "47.450200");
        assert_eq!(app.env["READSB_LON"], "-122.308800");
        assert_eq!(app.env["READSB_ALT"], "40m");
        // A position the person typed stays.
        let mut app = test_app(
            "tar1090",
            "visualization",
            &[("LAT", "1.5"), ("LONG", "2.5")],
        );
        fill_position(&mut app, &c);
        assert_eq!(app.env["LAT"], "1.5");
        // A client that needs an altitude gets it with typed coordinates too.
        let mut app = test_app(
            "opensky-network",
            "feeder",
            &[("LAT", "47.45"), ("LONG", "-122.3"), ("ALT", "")],
        );
        fill_position(&mut app, &c);
        assert_eq!(app.env["LAT"], "47.45");
        assert_ne!(app.env["ALT"], "");
    }

    #[test]
    fn xng_clock_is_unverified_even_with_manual_coordinates() {
        let mut app = test_app("plane-watch", "feeder", &[
            ("BEASTHOST", "Airwaves-XNG."), ("ENABLE_MLAT", "true"),
            ("LAT", "47.45"), ("LONG", "-122.3"),
        ]);
        assert!(check_mlat_install(&app, &test_config()).is_err());
        migrate_xng_mlat(&mut app);
        assert!(check_mlat_install(&app, &test_config()).is_ok());
        assert_eq!(app.env["BEASTHOST"], "Airwaves-XNG.");
        app.id = crate::airplaneslive::APP_ID.to_string();
        app.env.insert("ENABLE_MLAT".into(), "true".into());
        migrate_xng_mlat(&mut app);
        crate::airplaneslive::prepare(&mut app);
        assert!(!mlat_enabled(&app.env));
    }

    #[test]
    fn check_mlat_install_refuses_rough_locations() {
        let mut c = test_config();
        c.station = station(47.4502, -122.3088);
        c.station.source = "ip".into();
        let app = test_app(
            "plane-watch",
            "feeder",
            &[("LAT", ""), ("LONG", ""), ("ENABLE_MLAT", "true")],
        );
        assert!(check_mlat_install(&app, &c).is_err());
        let typed = test_app(
            "plane-watch",
            "feeder",
            &[
                ("LAT", "47.45"),
                ("LONG", "-122.3"),
                ("ENABLE_MLAT", "true"),
            ],
        );
        assert!(check_mlat_install(&typed, &c).is_ok());
        c.station.source = "map".into();
        assert!(check_mlat_install(&app, &c).is_ok());
    }

    #[test]
    fn apply_update_checks_ranges() {
        let s = station(1.0, 2.0);
        let u = |v: Value| serde_json::from_value::<LocationUpdate>(v).unwrap();
        assert!(apply_update(&s, &u(json!({ "latitude": 91.0, "longitude": 0.0 }))).is_err());
        assert!(apply_update(&s, &u(json!({ "latitude": 9.0 }))).is_err());
        assert!(apply_update(&s, &u(json!({ "source": "gps" }))).is_err());
        assert!(apply_update(
            &s,
            &u(
                json!({ "sharing": { "airframes": "hidden", "feeders": "hidden", "approx_km": 5 } })
            )
        )
        .is_err());
        let n = apply_update(&s, &u(json!({ "latitude": 47.0, "longitude": -122.0, "altitude_m": 12.4, "source": "ip", "accuracy_m": 25000.0, "sharing": { "airframes": "approximate", "feeders": "precise", "approx_km": 10 } }))).unwrap();
        assert_eq!((n.latitude, n.longitude, n.altitude_m), (47.0, -122.0, 12));
        assert_eq!(n.accuracy_m, Some(25000.0));
        assert_eq!(n.sharing.airframes, ShareLevel::Approximate);
        // A new source without an accuracy clears the old one.
        let m = apply_update(&n, &u(json!({ "source": "map" }))).unwrap();
        assert_eq!(m.accuracy_m, None);
    }

    #[test]
    fn old_configs_read_with_default_sharing() {
        let s: StationConfig = serde_json::from_value(
            json!({ "latitude": 1.0, "longitude": 2.0, "altitude_m": 0, "operator": "" }),
        )
        .unwrap();
        assert_eq!(s.sharing, LocationSharing::default());
        assert_eq!(s.sharing.airframes, ShareLevel::Precise);
        assert!(s.source.is_empty());
    }

    #[test]
    fn parse_providers() {
        let g = parse_detected("geojs.io", &json!({ "latitude": "47.6", "longitude": "-122.3", "city": "Seattle", "region": "Washington", "country": "United States", "accuracy": 20 })).unwrap();
        assert_eq!(
            (g.latitude, g.longitude, g.accuracy_m),
            (47.6, -122.3, 20000.0)
        );
        assert_eq!(g.city.as_deref(), Some("Seattle"));
        let w = parse_detected("ipwho.is", &json!({ "success": true, "latitude": 52.5, "longitude": 13.4, "city": "Berlin", "country": "Germany" })).unwrap();
        assert_eq!(w.country.as_deref(), Some("Germany"));
        assert!(parse_detected("ipwho.is", &json!({ "success": false, "message": "x" })).is_none());
        assert!(parse_detected(
            "ipapi.co",
            &json!({ "error": true, "reason": "RateLimited" })
        )
        .is_none());
        assert!(parse_detected("x", &json!({ "latitude": 0, "longitude": 0 })).is_none());
    }

    fn test_app(id: &str, category: &str, env: &[(&str, &str)]) -> CatalogApp {
        serde_json::from_value(json!({
            "id": id, "name": id, "description": "", "version": "1", "category": category, "image": "x",
            "ports": [], "requires_sdr": false, "sdr_types": [], "config_fields": [], "command": [],
            "install_notes": [], "outputs": [], "suggested_feeds": [], "bundled_features": [],
            "links": [], "volumes": [],
            "env": env.iter().map(|(k, v)| (k.to_string(), json!(v))).collect::<serde_json::Map<_, _>>(),
        }))
        .unwrap()
    }

    fn test_config() -> AirwavesConfig {
        serde_json::from_value(json!({
            "version": 1,
            "device": { "id": "d", "name": "n", "hostname": "h" },
            "station": { "latitude": 0.0, "longitude": 0.0, "altitude_m": 0, "operator": "" },
            "network": { "mode": "dhcp" },
            "services": { "gateway": { "enabled": true }, "manager": { "enabled": true } },
            "aggregators": {},
            "apps": [],
        }))
        .unwrap()
    }
}
