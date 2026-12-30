//! The radio list behind the xng setup flow, and reclaiming radios from
//! other apps.
//!
//! `GET /api/v1/apps/xng/radios` lists every SDR with what xng can do with
//! it: the modes its hardware can tune, the mode xng would pick, the mode
//! and channels xng uses now, and who else uses it:
//!
//! - `free`: no app has it.
//! - `xng`: xng uses it.
//! - `reclaimable`: another app has it but isn't using it: its container is
//!   stopped or gone, or it has run for an hour without a single message
//!   (only for apps whose messages the manager counts).
//! - `in_use`: another app has it and is running.
//! - `conflict` / `ambiguous`: two apps claim it, or two radios share its
//!   serial; fix those on the Hardware page first.
//! - `unsupported`: xng has no driver for it.
//!
//! Installing or reconfiguring an app with `reclaim: [device ids]` frees
//! those radios for it: the other app is stopped, its SDR setting is cleared,
//! and its record notes where the radio went (`sdr_released`). It stays
//! installed, and starts again once it has a radio (its settings) or the
//! user gives the radio back. Only `reclaimable` radios can be taken; a
//! running app has to be stopped by the user first. xng is the exception,
//! because it runs many radios and its settings can turn one off: another
//! app can take xng's radios only all together, which stops xng.

use axum::extract::State;
use axum::Json;
use serde::Serialize;
use std::collections::HashMap;

use crate::domain::{AirwavesConfig, CatalogApp, ContainerInfo, SdrDevice, SdrType};
use crate::error::AppError;
use crate::ports::{ConfigPort, DockerPort, HardwarePort};
use crate::AppState;

/// A running app counts as idle after this long without messages.
const IDLE_MINUTES: i64 = 60;

#[derive(Debug, Serialize, Clone, PartialEq)]
pub struct Usage {
    /// free | xng | reclaimable | in_use | conflict | ambiguous | unsupported
    pub state: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub app_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub app_name: Option<String>,
    /// For reclaimable radios: stopped | missing | idle.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<&'static str>,
}

#[derive(Debug, Serialize, Clone)]
pub struct Current {
    /// The first (or only) mode.
    pub mode: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub gain: Option<f64>,
    pub channels: Vec<String>,
    /// More modes sharing the radio (`XNG_MODES` `acars+vdl2`).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub extra: Vec<ExtraMode>,
}

#[derive(Debug, Serialize, Clone)]
pub struct ExtraMode {
    pub mode: String,
    pub channels: Vec<String>,
}

#[derive(Debug, Serialize, Clone)]
pub struct Radio {
    pub id: String,
    pub name: String,
    pub device_type: SdrType,
    pub vendor_id: u16,
    pub product_id: u16,
    pub serial: Option<String>,
    /// The key xng settings use for this radio (serial, else the id).
    pub key: String,
    /// USB bus/device, for telling identical radios apart.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub usb: Option<String>,
    /// Physical USB port (`1-1.4`), for ordering radios.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub usb_port: Option<String>,
    pub modes: Vec<&'static str>,
    /// What the radio's model can capture at once (SDR catalog).
    pub capture: Capture,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub suggested_mode: Option<&'static str>,
    /// What xng runs on it now (from the saved settings), when xng has it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub current: Option<Current>,
    pub usage: Usage,
}

/// A radio's model and capture width, from `sdr_models`.
#[derive(Debug, Serialize, Clone, PartialEq)]
pub struct Capture {
    pub model: String,
    pub model_name: String,
    pub max_rate_msps: f64,
    /// Widest spread of channels one capture holds (MHz).
    pub usable_mhz: f64,
    /// USB traffic at the max rate (MB/s).
    pub usb_mbps: f64,
}

impl Capture {
    pub fn of(d: &SdrDevice) -> Self {
        let m = crate::sdr_models::for_device(d);
        Capture {
            model: m.id.clone(),
            model_name: m.name.clone(),
            max_rate_msps: m.max_rate_msps,
            usable_mhz: (m.usable_mhz() * 1000.0).round() / 1000.0,
            usb_mbps: (m.usb_mbps(m.max_rate_msps) * 10.0).round() / 10.0,
        }
    }
}

#[derive(Debug, Serialize)]
pub struct RadiosResponse {
    pub radios: Vec<Radio>,
    /// True when xng is installed (recorded).
    pub installed: bool,
    /// Minutes the manager has been counting messages; idle detection
    /// needs an hour.
    pub counting_minutes: i64,
    /// What the host can take, for planning several modes per radio.
    pub host: Host,
    /// The xng image can run several modes on one radio.
    pub shared_radios: bool,
    /// Any app can take radios with `reclaim`, not just xng.
    pub any_app_reclaims: bool,
}

/// The host's resources, as the setup sizes decoding against them.
#[derive(Debug, Serialize, Clone, PartialEq)]
pub struct Host {
    pub cpus: usize,
    pub memory_mb: u64,
    /// The kernel's usbfs buffer limit (MB, 0 = none). 16 MB, the default,
    /// runs out with several SDRs streaming.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub usbfs_memory_mb: Option<u32>,
}

impl Host {
    pub fn read() -> Self {
        let memory_mb = std::fs::read_to_string("/proc/meminfo")
            .ok()
            .and_then(|m| {
                m.lines()
                    .find(|l| l.starts_with("MemTotal:"))
                    .and_then(|l| l.split_whitespace().nth(1))
                    .and_then(|kb| kb.parse::<u64>().ok())
            })
            .map(|kb| kb / 1024)
            .unwrap_or(0);
        Host {
            cpus: std::thread::available_parallelism()
                .map(|n| n.get())
                .unwrap_or(1),
            memory_mb,
            usbfs_memory_mb: crate::sdr::usbfs_memory_mb(),
        }
    }
}

fn usb_label(id: &str) -> Option<String> {
    let rest = id.rsplit_once("-bus")?.1;
    let (bus, dev) = rest.split_once("-dev")?;
    Some(format!(
        "USB {}/{}",
        bus.trim_start_matches('0'),
        dev.trim_start_matches('0')
    ))
}

fn radio_key(d: &SdrDevice) -> String {
    d.configured_serial
        .as_deref()
        .or(d.serial.as_deref())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(&d.id)
        .to_string()
}

/// Has the container been up for an hour or more? Docker's status reads
/// "Up 59 minutes", "Up About an hour", "Up 3 hours", "Up 2 days".
fn up_an_hour(status: &str) -> bool {
    let s = status.to_ascii_lowercase();
    s.starts_with("up")
        && ["hour", "day", "week", "month", "year"]
            .iter()
            .any(|u| s.contains(u))
}

/// Inputs to [`usage_for`], gathered once per request.
pub struct Facts<'a> {
    pub containers: &'a [ContainerInfo],
    pub catalog: &'a [CatalogApp],
    /// Messages per app over the last hour.
    pub recent_messages: &'a HashMap<String, u64>,
    pub counting_minutes: i64,
}

pub fn usage_for(d: &SdrDevice, facts: &Facts) -> Usage {
    let mut u = Usage {
        state: "free",
        app_id: None,
        app_name: None,
        reason: None,
    };
    if crate::xng::driver(&d.device_type).is_none() {
        u.state = "unsupported";
        return u;
    }
    let owners: Vec<&str> = d
        .assigned_to
        .as_deref()
        .unwrap_or("")
        .split(',')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .collect();
    if d.status == "conflict" || owners.len() > 1 {
        u.state = "conflict";
        u.app_id = Some(owners.join(", "));
        return u;
    }
    if d.status == "ambiguous" {
        u.state = "ambiguous";
        u.app_id = owners.first().map(|s| s.to_string());
        return u;
    }
    let Some(owner) = owners.first().copied() else {
        return u;
    };
    u.app_id = Some(owner.to_string());
    let app = facts.catalog.iter().find(|a| a.id == owner);
    u.app_name = app.map(|a| a.name.clone());
    if owner == crate::xng::APP_ID {
        u.state = "xng";
        return u;
    }
    let container = facts
        .containers
        .iter()
        .find(|c| c.name == format!("airwaves-{owner}"));
    match container {
        None => {
            u.state = "reclaimable";
            u.reason = Some("missing");
        }
        Some(c) if c.state != "running" => {
            u.state = "reclaimable";
            u.reason = Some("stopped");
        }
        Some(c) => {
            let counted = app.is_some_and(|a| a.outputs.iter().any(|o| o.kind == "messages"));
            let quiet = facts.recent_messages.get(owner).copied().unwrap_or(0) == 0;
            if counted && quiet && facts.counting_minutes >= IDLE_MINUTES && up_an_hour(&c.status) {
                u.state = "reclaimable";
                u.reason = Some("idle");
            } else {
                u.state = "in_use";
            }
        }
    }
    u
}

/// xng's saved mode, gain and channels per radio key.
fn current_settings(config: &AirwavesConfig) -> HashMap<String, Current> {
    let env = crate::handlers::apps::recorded_app_env(config, crate::xng::APP_ID);
    let lists = crate::xng::parse_channel_lists(
        env.get(crate::xng::CHANNELS_KEY)
            .map(String::as_str)
            .unwrap_or(""),
    )
    .unwrap_or_default();
    let mut out = HashMap::new();
    for item in env
        .get(crate::xng::MODES_KEY)
        .map(String::as_str)
        .unwrap_or("")
        .split([',', '\n'])
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        let Some((key, value)) = item.split_once('=') else {
            continue;
        };
        let (mode, gain) = match value.split_once('@') {
            Some((m, g)) => (m, g.trim().parse().ok()),
            None => (value, None),
        };
        let key = key.trim().to_string();
        let mut modes = mode.split('+').map(|m| m.trim().to_ascii_lowercase());
        let first = modes.next().unwrap_or_default();
        let extra = modes
            .filter(|m| !m.is_empty())
            .map(|m| ExtraMode {
                channels: lists
                    .get(&format!("{key}+{m}"))
                    .cloned()
                    .unwrap_or_default(),
                mode: m,
            })
            .collect();
        out.insert(
            key.clone(),
            Current {
                channels: lists
                    .get(&format!("{key}+{first}"))
                    .or_else(|| lists.get(&key))
                    .cloned()
                    .unwrap_or_default(),
                mode: first,
                gain,
                extra,
            },
        );
    }
    out
}

/// Radios as the Hardware page shows them (labels and assignments applied).
async fn devices(state: &AppState, config: &AirwavesConfig) -> Result<Vec<SdrDevice>, AppError> {
    let mut devices = state.hardware.list_sdr_devices()?;
    crate::sdr::annotate_sdr_devices(&mut devices, config);
    crate::handlers::hardware::apply_sdr_overrides(&mut devices, config);
    Ok(devices)
}

pub async fn list(state: &AppState) -> Result<RadiosResponse, AppError> {
    let config = state.config.read_config().await?;
    let devices = devices(state, &config).await?;
    let containers = state.docker.list_containers().await.unwrap_or_default();
    let catalog = crate::handlers::apps::load_catalog().await;
    let stats = crate::message_stats::snapshot(IDLE_MINUTES, IDLE_MINUTES);
    let counting_minutes = chrono::DateTime::parse_from_rfc3339(&stats.since)
        .map(|t| (chrono::Utc::now() - t.with_timezone(&chrono::Utc)).num_minutes())
        .unwrap_or(0);
    let recent: HashMap<String, u64> = stats.window.by_decoder.into_iter().collect();
    let facts = Facts {
        containers: &containers,
        catalog: &catalog,
        recent_messages: &recent,
        counting_minutes,
    };
    let saved = current_settings(&config);
    let installed = crate::handlers::apps::recorded_app_ids(&config)
        .iter()
        .any(|id| id == crate::xng::APP_ID);

    let image = crate::handlers::apps::recorded_app_image(&config, crate::xng::APP_ID)
        .filter(|(_, pinned)| *pinned)
        .map(|(image, _)| image)
        .or_else(|| {
            catalog
                .iter()
                .find(|app| app.id == crate::xng::APP_ID)
                .map(|app| app.image.clone())
        });
    let missing_hf = image.as_deref().is_some_and(crate::xng::missing_hf_driver);
    let mut rtl_index = 0;
    let radios = devices
        .iter()
        .map(|d| {
            let mut usage = usage_for(d, &facts);
            let mut modes = crate::xng::supported_modes_for(d);
            if missing_hf && matches!(d.device_type, SdrType::AirspyHf) {
                modes.clear();
                usage.state = "unsupported";
                usage.reason = Some("missing_airspyhf_driver");
            }
            let suggested = (!modes.is_empty()).then(|| crate::xng::default_mode_for(d, rtl_index));
            if matches!(d.device_type, SdrType::RtlSdr) {
                rtl_index += 1;
            }
            let key = radio_key(d);
            let current = (usage.state == "xng")
                .then(|| saved.get(&key).or_else(|| saved.get(&d.id)).cloned())
                .flatten()
                .or_else(|| {
                    // xng runs it on the default mode.
                    (usage.state == "xng").then(|| Current {
                        mode: suggested.unwrap_or("off").to_string(),
                        gain: None,
                        channels: Vec::new(),
                        extra: Vec::new(),
                    })
                });
            Radio {
                id: d.id.clone(),
                name: d.configured_name.clone().unwrap_or_else(|| d.name.clone()),
                device_type: d.device_type.clone(),
                vendor_id: d.vendor_id,
                product_id: d.product_id,
                serial: d.serial.clone(),
                key,
                usb: usb_label(&d.id),
                usb_port: d.usb_port.clone(),
                modes,
                capture: Capture::of(d),
                suggested_mode: suggested,
                current,
                usage,
            }
        })
        .collect();
    Ok(RadiosResponse {
        radios,
        installed,
        counting_minutes,
        host: Host::read(),
        shared_radios: catalog
            .iter()
            .find(|a| a.id == crate::xng::APP_ID)
            .is_none_or(|a| crate::xng::image_shares_radios(&a.image)),
        any_app_reclaims: true,
    })
}

/// GET /api/v1/apps/xng/radios
pub async fn get_radios(State(state): State<AppState>) -> Result<Json<RadiosResponse>, AppError> {
    Ok(Json(list(&state).await?))
}

/// Clear the fields of `env` that point at `device` and return what they
/// held, so the record can say what was taken.
fn release_from_env(
    env: &mut HashMap<String, String>,
    device: &SdrDevice,
) -> serde_json::Map<String, serde_json::Value> {
    let mut taken = serde_json::Map::new();
    let serial = device.serial.as_deref().map(crate::sdr::serial_key);
    for r in crate::sdr::references_from_env(env) {
        let hit = r.device_id.as_deref() == Some(device.id.as_str())
            || (r.device_id.is_none()
                && r.serial.as_deref().map(crate::sdr::serial_key) == serial
                && serial.is_some());
        if !hit {
            continue;
        }
        if let Some(old) = env.get(&r.field_key).cloned() {
            if !old.is_empty() {
                taken.insert(r.field_key.clone(), serde_json::Value::String(old));
            }
            env.insert(r.field_key.clone(), String::new());
        }
        env.remove(&crate::sdr::sdr_id_env_key(&r.field_key));
    }
    taken
}

/// Which app gives up each radio `for_app` asks for. Radios that are free or
/// already its own need nothing.
fn owners_to_release(
    radios: &[Radio],
    device_ids: &[String],
    for_app: &str,
) -> Result<HashMap<String, Vec<String>>, String> {
    let mut by_app: HashMap<String, Vec<String>> = HashMap::new();
    for id in device_ids {
        let radio = radios
            .iter()
            .find(|r| &r.id == id)
            .ok_or_else(|| format!("Radio {id} isn't connected any more."))?;
        match (radio.usage.state, radio.usage.app_id.as_deref()) {
            ("free", _) => {}
            (_, Some(app)) if app == for_app => {}
            ("reclaimable" | "xng", Some(app)) => {
                by_app.entry(app.to_string()).or_default().push(id.clone())
            }
            (_, app) => {
                return Err(format!(
                    "{} is in use by {}. Stop that app first, then try again.",
                    radio.name,
                    app.unwrap_or("another app")
                ))
            }
        }
    }
    // xng keeps running on what is left, so a single radio is turned off in
    // its own settings, which rewrite its station file.
    if let Some(taken) = by_app.get(crate::xng::APP_ID) {
        // By owner, not state: a radio with a shared serial is still xng's.
        let on_xng = |r: &Radio| {
            r.usage.app_id.as_deref().is_some_and(|ids| ids.split(", ").any(|id| id == crate::xng::APP_ID))
        };
        if let Some(kept) = radios.iter().find(|r| on_xng(r) && !taken.contains(&r.id)) {
            return Err(format!(
                "xng still uses {}. Turn off the radio you want in xng's settings first, then try again.",
                kept.name
            ));
        }
    }
    Ok(by_app)
}

/// Stage releases on a private config until all route checks pass.
pub async fn plan_reclaim(
    state: &AppState,
    for_app: &str,
    device_ids: &[String],
    config: &mut AirwavesConfig,
) -> Result<Vec<String>, AppError> {
    if device_ids.is_empty() {
        return Ok(Vec::new());
    }
    let listing = list(state).await?;
    let by_app =
        owners_to_release(&listing.radios, device_ids, for_app).map_err(AppError::BadRequest)?;
    if by_app.contains_key(crate::xng::APP_ID) {
        crate::xng::check_can_stop(config).map_err(AppError::BadRequest)?;
    }

    let devices = devices(state, config).await?;
    let mut released = Vec::new();
    for (app_id, ids) in &by_app {
        if let serde_json::Value::Array(apps) = &mut config.apps {
            if let Some(rec) = apps
                .iter_mut()
                .find(|a| a.get("id").and_then(|v| v.as_str()) == Some(app_id.as_str()))
            {
                let mut env: HashMap<String, String> = rec
                    .get("env")
                    .cloned()
                    .and_then(|e| serde_json::from_value(e).ok())
                    .unwrap_or_default();
                let mut notes = rec
                    .get("sdr_released")
                    .and_then(|v| v.as_array())
                    .cloned()
                    .unwrap_or_default();
                for id in ids {
                    let Some(device) = devices.iter().find(|d| &d.id == id) else {
                        return Err(AppError::BadRequest(format!(
                            "Radio {id} is no longer connected."
                        )));
                    };
                    let fields = release_from_env(&mut env, device);
                    notes.push(serde_json::json!({
                        "to": for_app,
                        "device_id": id,
                        "serial": device.serial,
                        "fields": fields,
                        "at": chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, true),
                    }));
                }
                // Unplugged radios too, or xng could start on its old plan.
                if app_id == crate::xng::APP_ID {
                    crate::xng::clear_session_records(&mut env);
                }
                rec["env"] = serde_json::to_value(&env).unwrap_or_default();
                rec["sdr_released"] = serde_json::Value::Array(notes);
                released.push(app_id.clone());
            }
        }
    }
    if released.len() != by_app.len() {
        return Err(AppError::BadRequest(
            "Radio assignments changed. Review the radios and try again.".into(),
        ));
    }
    Ok(released)
}

/// An app can't take its radio from the app it reads from.
pub fn check_sources_stay(env: &HashMap<String, String>, released: &[String]) -> Result<(), String> {
    match released.iter().find(|id| env.values().any(|v| crate::app_sources::app_host(v, id))) {
        Some(id) => Err(format!(
            "This app reads from {id}, which would stop to give up its radio. Choose another source or another radio."
        )),
        None => Ok(()),
    }
}

pub async fn commit_reclaim(
    state: &AppState,
    before: &AirwavesConfig,
    planned: &AirwavesConfig,
    released: &[String],
) -> Result<(), AppError> {
    if released.is_empty() {
        return Ok(());
    }
    let mut config = state.config.edit_config().await?;
    if config.apps != before.apps || config.aggregators != before.aggregators {
        return Err(AppError::BadRequest(
            "Station settings changed. Review the radios and try again.".into(),
        ));
    }
    let containers = state.docker.list_containers().await?;
    for app_id in released {
        let cname = format!("airwaves-{app_id}");
        let running = containers
            .iter()
            .any(|c| c.name == cname && c.state == "running");
        if running {
            state.docker.stop_container(&cname).await?;
            tracing::info!("stopped {app_id} to hand over its radio");
        }
    }
    config.apps = planned.apps.clone();
    config.save().await?;
    Ok(())
}

/// Why an app may not start: it gave its radio to another app and has no other.
pub fn start_blocked(config: &AirwavesConfig, app_id: &str) -> Option<String> {
    let rec = config
        .apps
        .as_array()?
        .iter()
        .find(|a| a.get("id").and_then(|v| v.as_str()) == Some(app_id))?;
    let notes = rec.get("sdr_released")?.as_array()?;
    if notes.is_empty() {
        return None;
    }
    let env: HashMap<String, String> = rec
        .get("env")
        .cloned()
        .and_then(|e| serde_json::from_value(e).ok())
        .unwrap_or_default();
    if !crate::sdr::references_from_env(&env).is_empty() {
        return None;
    }
    let to = notes
        .last()
        .and_then(|n| n.get("to"))
        .and_then(|v| v.as_str())
        .unwrap_or("another app");
    Some(format!(
        "{app_id} gave its radio to {to}. Choose a radio for it in its settings, or give the radio back, before starting it."
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::AppOutput;

    fn dev(id: &str, t: SdrType, assigned: Option<&str>, status: &str) -> SdrDevice {
        SdrDevice {
            id: id.into(),
            name: "RTL2838".into(),
            device_type: t,
            vendor_id: 0x0bda,
            product_id: 0x2838,
            serial: Some("00000001".into()),
            status: status.into(),
            assigned_to: assigned.map(str::to_string),
            configured_name: None,
            configured_serial: None,
            usb_port: None,
            model: None,
        }
    }

    fn container(name: &str, state: &str, status: &str) -> ContainerInfo {
        ContainerInfo {
            id: name.into(),
            name: name.into(),
            image: String::new(),
            status: status.into(),
            state: state.into(),
            created: 0,
            ports: Vec::new(),
        }
    }

    fn app(id: &str, messages: bool) -> CatalogApp {
        let mut a: CatalogApp = serde_json::from_value(serde_json::json!({
            "id": id, "name": id, "version": "1", "category": "decoder",
            "description": "", "image": "x", "ports": [], "requires_sdr": true,
            "sdr_types": [], "env": {}
        }))
        .unwrap();
        if messages {
            a.outputs.push(AppOutput {
                kind: "messages".into(),
                label: "m".into(),
                description: None,
                protocol: None,
                port: None,
            });
        }
        a
    }

    fn facts<'a>(
        containers: &'a [ContainerInfo],
        catalog: &'a [CatalogApp],
        recent: &'a HashMap<String, u64>,
        minutes: i64,
    ) -> Facts<'a> {
        Facts {
            containers,
            catalog,
            recent_messages: recent,
            counting_minutes: minutes,
        }
    }

    #[test]
    fn free_xng_and_unsupported() {
        let none = HashMap::new();
        let f = facts(&[], &[], &none, 0);
        assert_eq!(
            usage_for(&dev("a", SdrType::RtlSdr, None, "available"), &f).state,
            "free"
        );
        assert_eq!(
            usage_for(&dev("a", SdrType::RtlSdr, Some("xng"), "assigned"), &f).state,
            "xng"
        );
        assert_eq!(
            usage_for(&dev("a", SdrType::FuncubeDongle, None, "available"), &f).state,
            "unsupported"
        );
        assert_eq!(
            usage_for(
                &dev("a", SdrType::RtlSdr, Some("acarsdec, xng"), "conflict"),
                &f
            )
            .state,
            "conflict"
        );
    }

    fn radio(id: &str, state: &'static str, app: Option<&str>) -> Radio {
        let d = dev(id, SdrType::RtlSdr, app, "assigned");
        Radio {
            id: d.id.clone(),
            name: format!("Radio {id}"),
            device_type: d.device_type.clone(),
            vendor_id: d.vendor_id,
            product_id: d.product_id,
            serial: d.serial.clone(),
            key: radio_key(&d),
            usb: None,
            usb_port: None,
            modes: Vec::new(),
            capture: Capture::of(&d),
            suggested_mode: None,
            current: None,
            usage: Usage { state, app_id: app.map(str::to_string), app_name: None, reason: None },
        }
    }

    #[test]
    fn any_app_can_take_idle_radios_but_not_running_ones() {
        let radios = [
            radio("a", "free", None),
            radio("b", "reclaimable", Some("acarsdec")),
            radio("c", "in_use", Some("ultrafeeder")),
            radio("d", "in_use", Some("readsb")),
        ];
        let ids = |l: &[&str]| l.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        let taken = owners_to_release(&radios, &ids(&["a", "b", "d"]), "readsb").unwrap();
        assert_eq!(taken, HashMap::from([("acarsdec".to_string(), ids(&["b"]))]));
        assert!(owners_to_release(&radios, &ids(&["c"]), "readsb").unwrap_err().contains("ultrafeeder"));
        assert!(owners_to_release(&radios, &ids(&["gone"]), "readsb").is_err());
    }

    #[test]
    fn xng_hands_over_all_its_radios_or_none() {
        let radios = [radio("a", "xng", Some("xng")), radio("b", "xng", Some("xng"))];
        let ids = |l: &[&str]| l.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        assert!(owners_to_release(&radios, &ids(&["a"]), "readsb").unwrap_err().contains("Radio b"));
        let taken = owners_to_release(&radios, &ids(&["a", "b"]), "readsb").unwrap();
        assert_eq!(taken["xng"].len(), 2);
        // Its own radios are nothing to give up.
        assert!(owners_to_release(&radios, &ids(&["a"]), "xng").unwrap().is_empty());
        // A radio whose serial another one shares is still xng's.
        for (state, owner) in [("ambiguous", "xng"), ("conflict", "readsb, xng")] {
            let radios = [radio("a", "xng", Some("xng")), radio("b", state, Some(owner))];
            assert!(owners_to_release(&radios, &ids(&["a"]), "readsb").unwrap_err().contains("Radio b"));
        }
    }

    #[test]
    fn an_app_cannot_stop_the_app_it_reads_from() {
        let env = |host: &str| HashMap::from([("BEASTHOST".to_string(), host.to_string())]);
        let released = ["xng".to_string()];
        assert!(check_sources_stay(&env("airwaves-xng"), &released).unwrap_err().contains("xng"));
        assert!(check_sources_stay(&env("airwaves-readsb"), &released).is_ok());
        assert!(check_sources_stay(&env("airwaves-xng"), &[]).is_ok());
    }

    #[test]
    fn a_released_xng_loses_its_radio_records() {
        let mut env = HashMap::from([
            ("XNG_SDR_1".to_string(), "driver=rtlsdr,serial=00000001".to_string()),
            (crate::sdr::sdr_id_env_key("XNG_SDR_1"), "a".to_string()),
            ("XNG_MODES".to_string(), "00000001=adsb".to_string()),
        ]);
        release_from_env(&mut env, &dev("a", SdrType::RtlSdr, Some("xng"), "assigned"));
        assert!(crate::sdr::references_from_env(&env).is_empty());
        assert_eq!(env["XNG_MODES"], "00000001=adsb");
    }

    #[test]
    fn stopped_or_missing_apps_give_their_radio_up() {
        let none = HashMap::new();
        let cat = vec![app("acarsdec", true)];
        let cs = vec![container(
            "airwaves-acarsdec",
            "exited",
            "Exited (0) 2 hours ago",
        )];
        let d = dev("a", SdrType::RtlSdr, Some("acarsdec"), "assigned");
        let u = usage_for(&d, &facts(&cs, &cat, &none, 0));
        assert_eq!((u.state, u.reason), ("reclaimable", Some("stopped")));
        let u = usage_for(&d, &facts(&[], &cat, &none, 0));
        assert_eq!((u.state, u.reason), ("reclaimable", Some("missing")));
    }

    #[test]
    fn running_apps_are_idle_only_after_a_quiet_hour() {
        let cat = vec![app("acarsdec", true), app("readsb", false)];
        let cs = vec![
            container("airwaves-acarsdec", "running", "Up 3 hours"),
            container("airwaves-readsb", "running", "Up 3 hours"),
        ];
        let quiet = HashMap::new();
        let busy = HashMap::from([("acarsdec".to_string(), 12u64)]);
        let d = dev("a", SdrType::RtlSdr, Some("acarsdec"), "assigned");
        assert_eq!(
            usage_for(&d, &facts(&cs, &cat, &quiet, 90)).reason,
            Some("idle")
        );
        assert_eq!(usage_for(&d, &facts(&cs, &cat, &busy, 90)).state, "in_use");
        // Manager just started: can't tell yet.
        assert_eq!(usage_for(&d, &facts(&cs, &cat, &quiet, 10)).state, "in_use");
        // Apps whose messages the manager doesn't count are never idle.
        let r = dev("a", SdrType::RtlSdr, Some("readsb"), "assigned");
        assert_eq!(usage_for(&r, &facts(&cs, &cat, &quiet, 90)).state, "in_use");
        // Recently started container.
        let fresh = vec![container("airwaves-acarsdec", "running", "Up 12 minutes")];
        assert_eq!(
            usage_for(&d, &facts(&fresh, &cat, &quiet, 90)).state,
            "in_use"
        );
    }

    #[test]
    fn release_clears_the_matching_fields_only() {
        let d = dev("usb-1-bus001-dev004", SdrType::RtlSdr, None, "available");
        let mut env = HashMap::from([
            (
                "SOAPYSDR".to_string(),
                "driver=rtlsdr,serial=00000001".to_string(),
            ),
            (
                crate::sdr::sdr_id_env_key("SOAPYSDR"),
                "usb-1-bus001-dev004".to_string(),
            ),
            ("FREQUENCIES".to_string(), "131.550".to_string()),
        ]);
        let taken = release_from_env(&mut env, &d);
        assert_eq!(taken["SOAPYSDR"], "driver=rtlsdr,serial=00000001");
        assert_eq!(env["SOAPYSDR"], "");
        assert!(!env.contains_key(&crate::sdr::sdr_id_env_key("SOAPYSDR")));
        assert_eq!(env["FREQUENCIES"], "131.550");
    }

    #[test]
    fn usb_labels() {
        assert_eq!(usb_label("usb-1-bus001-dev004").as_deref(), Some("USB 1/4"));
        assert_eq!(usb_label("serial-x"), None);
        assert!(up_an_hour("Up About an hour"));
        assert!(!up_an_hour("Up 59 minutes"));
        assert!(!up_an_hour("Exited (1) 3 hours ago"));
    }
}
