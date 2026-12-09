//! SDR diagnostics: how loaded each USB bus is, how each radio is doing, and
//! what to change.
//!
//! `GET /api/v1/hardware/sdr/diagnostics` joins
//! - the radio list (`xng_radios::list`: model, capture width, who uses it,
//!   the modes and channels xng runs on it),
//! - the USB buses (`usb_buses`),
//! - xng's per-radio health (`GET /api/radios` on xng 0.32+: samples lost,
//!   USB overflows, read errors, decoder CPU, noise floor and signals heard),
//! - xng restarts seen by the follower and host CPU,
//!
//! and marks every radio `over`, `ok`, `under` or `unused` with the issues
//! behind it and suggestions. Bus load adds up what each radio streams:
//! the live sample rate from xng when there is one, else what it is planned
//! at (RTL-SDRs 2.4 MS/s, other radios their catalog rate).

use axum::extract::State;
use axum::Json;
use serde::{Deserialize, Serialize};
use std::path::Path;
use std::time::Duration;

use crate::domain::SdrType;
use crate::error::AppError;
use crate::ports::{DockerPort, SystemPort};
use crate::usb_buses::UsbBus;
use crate::xng_radios::Radio;
use crate::AppState;

/// Bus load above this share of its budget is `busy`.
const BUS_BUSY: f64 = 0.8;
/// Overflows or losses per minute that make a radio `over`.
const LOSS_BAD_PER_MIN: u64 = 6;
/// Decoder CPU (percent of one core) that leaves no headroom.
const CPU_FULL: f64 = 90.0;
/// A wide radio using less than this share of its capture has room.
const UNDER_USE: f64 = 0.4;

/// One radio's health as xng reports it (`/api/radios`).
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct RadioHealth {
    #[serde(default)]
    pub sdr: String,
    #[serde(default)]
    pub serial: Option<String>,
    #[serde(default)]
    pub driver: String,
    #[serde(default)]
    pub sample_rate: f64,
    #[serde(default)]
    pub center_hz: u64,
    #[serde(default)]
    pub opened_at: Option<String>,
    #[serde(default)]
    pub achieved_rate: Option<f64>,
    #[serde(default)]
    pub dropped_samples: u64,
    #[serde(default)]
    pub dropped_samples_recent: u64,
    #[serde(default)]
    pub overflows: u64,
    #[serde(default)]
    pub overflows_recent: u64,
    #[serde(default)]
    pub timeouts: u64,
    #[serde(default)]
    pub errors: u64,
    #[serde(default)]
    pub errors_recent: u64,
    #[serde(default)]
    pub recent_seconds: u64,
    #[serde(default)]
    pub last_error: Option<String>,
    #[serde(default)]
    pub last_error_at: Option<String>,
    #[serde(default)]
    pub cpu_percent: Option<f64>,
    #[serde(default)]
    pub modes: Vec<ModeHealth>,
    #[serde(default)]
    pub signal: Option<SignalHealth>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct ModeHealth {
    pub mode: String,
    #[serde(default)]
    pub cpu_percent: Option<f64>,
    /// Since xng started.
    #[serde(default)]
    pub behind_samples: u64,
    /// Over xng's last few seconds: what says whether it keeps up now.
    #[serde(default)]
    pub behind_samples_recent: u64,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct SignalHealth {
    pub noise_floor_dbfs: f64,
    pub peak_dbfs: f64,
    pub signal_margin_db: f64,
    pub wide_signals: u32,
    pub bursts_per_s: f64,
    #[serde(default)]
    pub clipped_percent: f64,
    #[serde(default)]
    pub seconds: u32,
    #[serde(default)]
    pub updated_at: Option<String>,
}

impl SignalHealth {
    /// Anything heard: a wide signal, or bursts (ADS-B, VDL2) at least twice
    /// a second. Same rule as the setup wizard's antenna check.
    pub fn heard(&self) -> bool {
        self.wide_signals > 0 || self.bursts_per_s >= 2.0
    }
}

#[derive(Debug, Deserialize)]
struct RadiosDoc {
    #[serde(default)]
    radios: Vec<RadioHealth>,
}

/// What xng said about its radios.
#[derive(Debug, Clone, PartialEq)]
pub enum XngHealth {
    /// xng answered `/api/radios`.
    Radios(Vec<RadioHealth>),
    /// xng answered, but this release has no `/api/radios`.
    Unsupported,
    /// xng didn't answer.
    Unreachable,
}

/// xng's per-radio health, for the diagnostics page and the setup wizard.
pub async fn fetch_radio_health() -> XngHealth {
    let Ok(client) = reqwest::Client::builder()
        .timeout(Duration::from_secs(3))
        .build()
    else {
        return XngHealth::Unreachable;
    };
    let base = crate::xng_live::base_url();
    match client.get(format!("{base}/api/radios")).send().await {
        Ok(r) if r.status().is_success() => {
            // Older releases serve the dashboard page for unknown paths.
            match r.json::<RadiosDoc>().await {
                Ok(doc) => XngHealth::Radios(doc.radios),
                Err(_) => XngHealth::Unsupported,
            }
        }
        // Only a missing route means an older release; 5xx and the like are
        // a passing failure.
        Ok(r) if r.status() == reqwest::StatusCode::NOT_FOUND => XngHealth::Unsupported,
        Ok(_) => XngHealth::Unreachable,
        Err(_) => XngHealth::Unreachable,
    }
}

#[derive(Debug, Serialize, Clone, PartialEq)]
pub struct Issue {
    /// bad | warn | info
    pub level: &'static str,
    pub text: String,
}

fn issue(level: &'static str, text: impl Into<String>) -> Issue {
    Issue {
        level,
        text: text.into(),
    }
}

#[derive(Debug, Serialize, Clone)]
pub struct BusDiag {
    #[serde(flatten)]
    pub bus: UsbBus,
    /// What the radios on it stream (MB/s).
    pub load_mbps: f64,
    pub load_percent: f64,
    /// ok | busy | over | empty
    pub status: &'static str,
    /// USB overflows and lost-sample events on its radios in the last minute.
    pub overflows_recent: u64,
    pub issues: Vec<Issue>,
    pub suggestions: Vec<String>,
}

#[derive(Debug, Serialize, Clone)]
pub struct ModeDiag {
    pub mode: String,
    pub channels: Vec<String>,
    /// Percent of one core.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cpu_percent: Option<f64>,
    pub behind_samples: u64,
}

#[derive(Debug, Serialize, Clone)]
pub struct RadioDiag {
    pub id: String,
    pub name: String,
    pub key: String,
    pub device_type: SdrType,
    pub model: String,
    pub model_name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub serial: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub usb_port: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub bus: Option<u16>,
    /// free | xng | in_use | reclaimable | ...
    pub used_by: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub app_name: Option<String>,
    pub modes: Vec<ModeDiag>,
    /// The rate it streams at (MS/s).
    pub sample_rate_msps: f64,
    /// True when `sample_rate_msps` comes from xng, false when planned.
    pub rate_live: bool,
    pub max_rate_msps: f64,
    pub usb_mbps: f64,
    /// Widest channel spread its capture holds, and what its channels span.
    pub usable_mhz: f64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub span_mhz: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub capture_used_percent: Option<f64>,
    /// Decoder CPU on this radio, percent of one core.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cpu_percent: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub health: Option<RadioHealth>,
    /// over | ok | under | unused | unknown
    pub capacity: &'static str,
    /// good | warn | bad | idle | unknown
    pub status: &'static str,
    pub issues: Vec<Issue>,
    pub suggestions: Vec<String>,
}

#[derive(Debug, Serialize, Clone)]
pub struct XngDiag {
    pub installed: bool,
    pub running: bool,
    /// radios | unsupported | unreachable
    pub health: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub container_status: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cpu_percent: Option<f64>,
    pub restarts_last_hour: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_restart: Option<String>,
}

#[derive(Debug, Serialize, Clone)]
pub struct HostDiag {
    pub cpus: usize,
    pub cpu_percent: f64,
    pub load_average: [f64; 3],
    #[serde(skip_serializing_if = "Option::is_none")]
    pub usbfs_memory_mb: Option<u32>,
}

#[derive(Debug, Serialize, Clone)]
pub struct Summary {
    pub radios: usize,
    pub over: usize,
    pub under: usize,
    pub unused: usize,
    pub with_issues: usize,
    pub buses_over: usize,
}

#[derive(Debug, Serialize, Clone)]
pub struct DiagnosticsResponse {
    pub generated_at: String,
    pub summary: Summary,
    pub xng: XngDiag,
    pub host: HostDiag,
    pub buses: Vec<BusDiag>,
    pub radios: Vec<RadioDiag>,
    pub issues: Vec<Issue>,
    pub suggestions: Vec<String>,
}

/// Everything `evaluate` reads, gathered by the handler.
pub struct Inputs {
    pub radios: Vec<Radio>,
    pub buses: Vec<UsbBus>,
    pub health: XngHealth,
    pub xng: XngDiag,
    pub host: HostDiag,
}

/// Does xng's `sdr` selector or serial name this radio?
fn health_for<'a>(r: &Radio, health: &'a [RadioHealth], all: &[Radio]) -> Option<&'a RadioHealth> {
    let serial = crate::sdr::driver_serial(&r.key).to_ascii_lowercase();
    let by_serial = health.iter().find(|h| {
        h.serial
            .clone()
            .or_else(|| selector_value(&h.sdr, "serial"))
            .is_some_and(|s| s.trim().to_ascii_lowercase() == serial)
    });
    if by_serial.is_some() {
        return by_serial;
    }
    // No serial: `driver=rtlsdr` opens the only radio of its kind.
    let drv = crate::xng::driver(&r.device_type)?;
    let same_kind = all
        .iter()
        .filter(|o| crate::xng::driver(&o.device_type) == Some(drv) && o.usage.state == "xng")
        .count();
    if same_kind != 1 {
        return None;
    }
    health.iter().find(|h| {
        h.serial.is_none()
            && selector_value(&h.sdr, "serial").is_none()
            && selector_value(&h.sdr, "driver").is_some_and(|d| d.eq_ignore_ascii_case(drv))
    })
}

/// One `key=value` of an SDR selector, compared whole.
pub fn selector_value(selector: &str, key: &str) -> Option<String> {
    selector.split(',').find_map(|kv| {
        let (k, v) = kv.split_once('=')?;
        (k.trim() == key).then(|| v.trim().to_string())
    })
}

/// The rate a radio runs at when xng doesn't say (MS/s).
fn planned_rate(r: &Radio) -> f64 {
    match r.device_type {
        SdrType::RtlSdr => r.capture.max_rate_msps.min(2.4),
        _ => r.capture.max_rate_msps,
    }
}

fn parse_mhz(c: &str) -> Option<f64> {
    let t = c.trim().to_ascii_lowercase();
    let t = t.split(['@', ':', ' ']).next().unwrap_or("");
    if let Some(k) = t.strip_suffix("khz") {
        return k.parse::<f64>().ok().map(|v| v / 1000.0);
    }
    let t = t.trim_end_matches("mhz");
    let v: f64 = t.parse().ok()?;
    // Bare numbers above 10000 are Hz.
    Some(if v > 10_000.0 { v / 1e6 } else { v })
}

fn span_of(modes: &[ModeDiag]) -> Option<f64> {
    let mhz: Vec<f64> = modes
        .iter()
        .flat_map(|m| m.channels.iter().filter_map(|c| parse_mhz(c)))
        .collect();
    if mhz.len() < 2 {
        return None;
    }
    let lo = mhz.iter().copied().fold(f64::INFINITY, f64::min);
    let hi = mhz.iter().copied().fold(f64::NEG_INFINITY, f64::max);
    Some(round(hi - lo, 3))
}

fn round(v: f64, places: i32) -> f64 {
    let f = 10f64.powi(places);
    (v * f).round() / f
}

/// What to do about a mode whose decoders can't keep up. Iridium and ADS-B
/// decode the whole capture rather than channels, so fewer channels doesn't
/// apply to them.
fn decoders_behind_suggestion(mode: &str) -> String {
    match mode.to_ascii_lowercase().as_str() {
        "iridium" => "Iridium decodes every burst in the whole capture, so it needs more CPU when the sky is busy and at higher sample rates: use the radio's lowest rate (2.5 MS/s on an Airspy R2) and keep xng up to date.".into(),
        "adsb" => "ADS-B decodes the whole capture: lower this radio's sample rate, or move other modes off this host.".into(),
        other => format!(
            "Give {} fewer channels, or move a mode to another radio, so its decoders keep up.",
            other.to_ascii_uppercase()
        ),
    }
}

fn per_minute(count: u64, seconds: u64) -> u64 {
    if seconds == 0 || seconds >= 60 {
        count
    } else {
        count * 60 / seconds
    }
}

fn radio_diag(r: &Radio, all: &[Radio], health: &XngHealth, xng_running: bool) -> RadioDiag {
    let bus = crate::usb_buses::radio_bus_of(&r.id, r.usb_port.as_deref());
    let h = match health {
        XngHealth::Radios(list) if r.usage.state == "xng" => health_for(r, list, all).cloned(),
        _ => None,
    };
    let mut modes: Vec<ModeDiag> = Vec::new();
    if let Some(c) = &r.current {
        modes.push(ModeDiag {
            mode: c.mode.clone(),
            channels: c.channels.clone(),
            cpu_percent: None,
            behind_samples: 0,
        });
        for e in &c.extra {
            modes.push(ModeDiag {
                mode: e.mode.clone(),
                channels: e.channels.clone(),
                cpu_percent: None,
                behind_samples: 0,
            });
        }
    }
    if let Some(h) = &h {
        for m in &h.modes {
            match modes.iter_mut().find(|d| d.mode == m.mode) {
                Some(d) => {
                    d.cpu_percent = m.cpu_percent;
                    d.behind_samples = m.behind_samples_recent;
                }
                None => modes.push(ModeDiag {
                    mode: m.mode.clone(),
                    channels: Vec::new(),
                    cpu_percent: m.cpu_percent,
                    behind_samples: m.behind_samples_recent,
                }),
            }
        }
    }
    // A stopped xng streams nothing, whatever radios it keeps.
    let in_use = r.usage.state == "in_use" || (r.usage.state == "xng" && xng_running);
    let (rate, live) = match &h {
        Some(h) if h.sample_rate > 0.0 => (h.sample_rate / 1e6, true),
        _ if in_use => (planned_rate(r), false),
        _ => (0.0, false),
    };
    let model = crate::sdr_models::by_id(&r.capture.model);
    let bytes = model.map(|m| m.bytes_per_sample).unwrap_or(2.0);
    let usb_mbps = round(rate * bytes, 1);
    let usable = if live {
        rate * 0.8
    } else {
        r.capture.usable_mhz
    };
    let span = span_of(&modes);
    let used = span
        .filter(|_| usable > 0.0)
        .map(|s| round(s / usable * 100.0, 0));
    let cpu = h.as_ref().and_then(|h| h.cpu_percent);

    let mut issues = Vec::new();
    let mut suggestions = Vec::new();
    let mut over = false;

    match r.usage.state {
        "free" | "reclaimable" => {}
        "xng" => {
            if let Some(h) = &h {
                let secs = h.recent_seconds.max(1);
                let overflows = per_minute(h.overflows_recent, secs);
                if overflows > 0 {
                    let level = if overflows >= LOSS_BAD_PER_MIN {
                        "bad"
                    } else {
                        "warn"
                    };
                    over |= level == "bad";
                    issues.push(issue(
                        level,
                        format!(
                            "{overflows} USB overflow{} in the last minute",
                            if overflows == 1 { "" } else { "s" }
                        ),
                    ));
                }
                if h.dropped_samples_recent > 0 {
                    let rate_sps = (rate * 1e6).max(1.0);
                    let lost_ms = h.dropped_samples_recent as f64 / rate_sps * 1000.0;
                    let level = if lost_ms >= 100.0 { "bad" } else { "warn" };
                    over |= level == "bad";
                    issues.push(issue(
                        level,
                        format!("Lost {lost_ms:.0} ms of samples in the last minute"),
                    ));
                }
                if let Some(a) = h.achieved_rate {
                    if h.sample_rate > 0.0 && a < h.sample_rate * 0.97 {
                        issues.push(issue(
                            "warn",
                            format!("Delivers {:.2} of {:.2} MS/s", a / 1e6, h.sample_rate / 1e6),
                        ));
                    }
                }
                let errors = per_minute(h.errors_recent, secs);
                if errors > 0 {
                    issues.push(issue(
                        if errors >= LOSS_BAD_PER_MIN {
                            "bad"
                        } else {
                            "warn"
                        },
                        match &h.last_error {
                            Some(e) => format!(
                                "{errors} read error{} in the last minute ({e})",
                                if errors == 1 { "" } else { "s" }
                            ),
                            None => format!("{errors} read errors in the last minute"),
                        },
                    ));
                }
                let mut decoders_behind = false;
                for m in &modes {
                    if m.behind_samples > 0 || m.cpu_percent.is_some_and(|c| c >= CPU_FULL) {
                        over = true;
                        decoders_behind = true;
                        issues.push(issue(
                            "bad",
                            format!(
                                "{} decoders can't keep up ({}% of a core)",
                                m.mode.to_ascii_uppercase(),
                                m.cpu_percent
                                    .map(|c| format!("{c:.0}"))
                                    .unwrap_or_else(|| "?".into())
                            ),
                        ));
                        suggestions.push(decoders_behind_suggestion(&m.mode));
                    }
                }
                if let Some(s) = &h.signal {
                    if s.clipped_percent >= 1.0 {
                        issues.push(issue(
                            "warn",
                            format!("{:.1}% of samples at full scale", s.clipped_percent),
                        ));
                        suggestions.push("Lower the gain: strong signals are clipping.".into());
                    }
                    if s.seconds >= 5 && !s.heard() {
                        issues.push(issue(
                            "warn",
                            format!(
                                "Quiet: no signals heard (floor {:.0} dBFS)",
                                s.noise_floor_dbfs
                            ),
                        ));
                        suggestions.push("Check the antenna and its cable, and that the radio is tuned to an active band.".into());
                    }
                }
                if overflows > 0 || h.dropped_samples_recent > 0 {
                    // xng drops what its decoders can't take as overflows,
                    // so busy decoders explain the losses better than USB.
                    suggestions.push(if decoders_behind {
                        "These samples are lost because the decoders fall behind, not because of USB: xng drops what they can't take."
                            .into()
                    } else {
                        "Losing samples usually means the USB bus or the host can't keep up: see the bus above, or lower this radio's sample rate."
                            .into()
                    });
                }
            } else if !xng_running {
                issues.push(issue("warn", "xng isn't running"));
            } else if matches!(health, XngHealth::Unsupported) {
                issues.push(issue(
                    "info",
                    "Update xng to see live health for this radio",
                ));
            } else if matches!(health, XngHealth::Radios(_)) {
                issues.push(issue("warn", "xng hasn't opened this radio"));
            }
            if used.is_some_and(|u| u > 100.0) {
                over = true;
                issues.push(issue(
                    "bad",
                    format!(
                        "Channels span {:.2} MHz; its capture holds {:.2} MHz",
                        span.unwrap_or(0.0),
                        usable
                    ),
                ));
            }
        }
        "in_use" => issues.push(issue(
            "info",
            format!(
                "Used by {}; only xng reports radio health",
                r.usage.app_name.as_deref().unwrap_or("another app")
            ),
        )),
        "conflict" | "ambiguous" => {
            issues.push(issue(
                "bad",
                "Two apps or two radios claim this radio; fix it on the Radios page",
            ));
        }
        _ => {}
    }

    let capacity = match r.usage.state {
        "free" | "reclaimable" => {
            suggestions
                .push("Free radio: add it to xng in Guided setup or on the Radios page.".into());
            "unused"
        }
        _ if over => "over",
        "xng" => {
            let wide = r.capture.usable_mhz >= 4.0;
            // Only a measured span: airband channels can be spread wide
            // without being in the saved channel lists.
            if wide && modes.len() <= 1 && used.is_some_and(|u| u < UNDER_USE * 100.0) {
                suggestions.push(format!(
                    "Room for more: this {} captures {:.1} MHz. Add another mode or more channels here instead of using a second radio.",
                    r.capture.model_name, r.capture.usable_mhz
                ));
                "under"
            } else if h.is_none() {
                "unknown"
            } else {
                "ok"
            }
        }
        _ => "unknown",
    };
    let status = if issues.iter().any(|i| i.level == "bad") {
        "bad"
    } else if issues.iter().any(|i| i.level == "warn") {
        "warn"
    } else if capacity == "unused" {
        "idle"
    } else if r.usage.state == "xng" && h.is_some() {
        "good"
    } else {
        "unknown"
    };
    RadioDiag {
        id: r.id.clone(),
        name: r.name.clone(),
        key: r.key.clone(),
        device_type: r.device_type.clone(),
        model: r.capture.model.clone(),
        model_name: r.capture.model_name.clone(),
        serial: r.serial.clone(),
        usb_port: r.usb_port.clone(),
        bus,
        used_by: r.usage.state.to_string(),
        app_name: r.usage.app_name.clone(),
        modes,
        sample_rate_msps: round(rate, 3),
        rate_live: live,
        max_rate_msps: r.capture.max_rate_msps,
        usb_mbps,
        usable_mhz: round(usable, 2),
        span_mhz: span,
        capture_used_percent: used,
        cpu_percent: cpu,
        health: h,
        capacity,
        status,
        issues,
        suggestions,
    }
}

pub fn evaluate(inputs: Inputs) -> DiagnosticsResponse {
    let Inputs {
        radios,
        mut buses,
        health,
        xng,
        host,
    } = inputs;
    let mut diags: Vec<RadioDiag> = radios
        .iter()
        .map(|r| radio_diag(r, &radios, &health, xng.running))
        .collect();

    // Radios on a bus sysfs didn't list still get one.
    for d in &diags {
        if let Some(n) = d.bus {
            if !buses.iter().any(|b| b.bus == n) {
                buses.push(UsbBus {
                    bus: n,
                    speed_mbps: 480,
                    version: "2.0".into(),
                    controller: String::new(),
                    controller_name: "USB host controller".into(),
                    ports: 0,
                    budget_mbps: crate::usb_buses::USB2_BUDGET_MBPS,
                    radios: Vec::new(),
                });
            }
        }
    }
    buses.sort_by_key(|b| b.bus);

    let mut bus_diags: Vec<BusDiag> = buses
        .into_iter()
        .map(|mut b| {
            let on: Vec<&RadioDiag> = diags.iter().filter(|d| d.bus == Some(b.bus)).collect();
            b.radios = on.iter().map(|d| d.id.clone()).collect();
            let load: f64 = on.iter().map(|d| d.usb_mbps).sum();
            let pct = if b.budget_mbps > 0.0 {
                load / b.budget_mbps * 100.0
            } else {
                0.0
            };
            let overflows: u64 = on
                .iter()
                .filter_map(|d| d.health.as_ref())
                .map(|h| per_minute(h.overflows_recent, h.recent_seconds.max(1)))
                .sum();
            let status = if on.is_empty() {
                "empty"
            } else if pct > 100.0 {
                "over"
            } else if pct >= BUS_BUSY * 100.0 {
                "busy"
            } else {
                "ok"
            };
            let mut issues = Vec::new();
            if status == "over" {
                issues.push(issue(
                    "bad",
                    format!(
                        "Carries {load:.1} MB/s; a USB {} bus moves about {:.0} MB/s",
                        b.version, b.budget_mbps
                    ),
                ));
            } else if status == "busy" {
                issues.push(issue(
                    "warn",
                    format!("{pct:.0}% of what the bus moves in practice"),
                ));
            }
            if overflows > 0 {
                issues.push(issue(
                    if overflows >= LOSS_BAD_PER_MIN {
                        "bad"
                    } else {
                        "warn"
                    },
                    format!("{overflows} USB overflows a minute across its radios"),
                ));
            }
            BusDiag {
                load_mbps: round(load, 1),
                load_percent: round(pct, 0),
                status,
                overflows_recent: overflows,
                issues,
                suggestions: Vec::new(),
                bus: b,
            }
        })
        .collect();

    // Bus suggestions: move radios to a USB 2.0 bus on another controller.
    // Headroom (MB/s) below the busy line on each USB 2.0 bus; a move
    // suggested for one bus uses it up for the next.
    let mut spare: Vec<(u16, String, f64)> = bus_diags
        .iter()
        .filter(|b| b.bus.speed_mbps <= 480 && b.bus.speed_mbps > 12)
        .map(|b| {
            (
                b.bus.bus,
                b.bus.controller.clone(),
                b.bus.budget_mbps * BUS_BUSY - b.load_mbps,
            )
        })
        .collect();
    for b in bus_diags
        .iter_mut()
        .filter(|b| b.status == "over" || (b.status == "busy" && b.overflows_recent > 0))
    {
        let excess = (b.load_mbps - b.bus.budget_mbps * BUS_BUSY).max(0.0);
        let on: Vec<&RadioDiag> = diags.iter().filter(|d| d.bus == Some(b.bus.bus)).collect();
        // The fewest radios that free enough, biggest streams first.
        let mut streams: Vec<(f64, &str)> = on
            .iter()
            .filter(|d| d.usb_mbps > 0.0)
            .map(|d| (d.usb_mbps, d.name.as_str()))
            .collect();
        streams.sort_by(|a, b| b.0.total_cmp(&a.0));
        let (mut picked, mut moved) = (Vec::<&str>::new(), 0.0f64);
        for (m, name) in &streams {
            if moved >= excess && !picked.is_empty() {
                break;
            }
            picked.push(name);
            moved += m;
        }
        let count = picked.len().max(1);
        let which = if picked.is_empty() {
            String::new()
        } else {
            format!(" ({})", picked.join(", "))
        };
        let dest = spare.iter_mut().find(|(n, c, room)| {
            *n != b.bus.bus && (c.is_empty() || *c != b.bus.controller) && *room >= moved
        });
        match dest {
            Some((n, _, room)) => {
                b.suggestions.push(format!(
                    "Move {count} radio{}{which}, {moved:.0} MB/s, to bus {n}, on another USB controller with {room:.0} MB/s free. A hub on the same port doesn't add bandwidth.",
                    if count == 1 { "" } else { "s" }
                ));
                *room -= moved;
            }
            None => b.suggestions.push(format!(
                "No other USB controller here has room, and hubs and blue USB 3 ports don't add any for USB 2.0 radios. Free about {excess:.0} MB/s: run fewer radios here, lower wideband radios' sample rate, or put {count} radio{}{which} on another device.",
                if count == 1 { "" } else { "s" }
            )),
        }
        let wide: Vec<&&RadioDiag> = on.iter().filter(|d| d.usb_mbps >= 8.0).collect();
        for d in wide {
            b.suggestions.push(format!(
                "{} streams {:.0} MB/s on its own; a lower sample rate (if its channels allow) frees the most room.",
                d.name, d.usb_mbps
            ));
        }
    }

    // Radios on an overloaded bus are over capacity too.
    for d in diags.iter_mut() {
        let Some(n) = d.bus else { continue };
        let Some(b) = bus_diags.iter().find(|b| b.bus.bus == n) else {
            continue;
        };
        if b.status == "over" && d.usb_mbps > 0.0 {
            if d.capacity != "over" {
                d.capacity = "over";
            }
            d.issues.push(issue(
                "warn",
                format!("On bus {n}, which carries more than it can move"),
            ));
            if d.status == "good" || d.status == "unknown" {
                d.status = "warn";
            }
        }
    }

    let mut issues = Vec::new();
    let mut suggestions = Vec::new();
    if xng.installed && !xng.running {
        issues.push(issue("bad", "xng isn't running"));
    }
    if xng.restarts_last_hour > 0 {
        issues.push(issue(
            if xng.restarts_last_hour >= 3 {
                "bad"
            } else {
                "warn"
            },
            format!(
                "xng restarted {} time{} in the last hour",
                xng.restarts_last_hour,
                if xng.restarts_last_hour == 1 { "" } else { "s" }
            ),
        ));
        suggestions.push("Repeated restarts usually mean one radio fails to open: check the xng log on the Apps page.".into());
    }
    if matches!(health, XngHealth::Unsupported) && xng.running {
        issues.push(issue("info", "This xng release doesn't report radio health; update xng for overflows, CPU and signal levels."));
    }
    if host.cpu_percent >= 85.0 {
        issues.push(issue(
            "bad",
            format!("Host CPU at {:.0}%", host.cpu_percent),
        ));
        suggestions.push("The host is short of CPU: decoders fall behind and radios overflow. Run fewer channels or modes.".into());
    }
    if host.usbfs_memory_mb.is_some_and(|m| m > 0 && m < 64)
        && diags.iter().filter(|d| d.usb_mbps > 0.0).count() > 2
    {
        issues.push(issue(
            "warn",
            format!(
                "The kernel's USB buffer limit is {} MB",
                host.usbfs_memory_mb.unwrap_or(0)
            ),
        ));
        suggestions
            .push("Restart the manager so it lifts the usbfs buffer limit, or reboot.".into());
    }

    let summary = Summary {
        radios: diags.len(),
        over: diags.iter().filter(|d| d.capacity == "over").count(),
        under: diags.iter().filter(|d| d.capacity == "under").count(),
        unused: diags.iter().filter(|d| d.capacity == "unused").count(),
        with_issues: diags
            .iter()
            .filter(|d| matches!(d.status, "bad" | "warn"))
            .count(),
        buses_over: bus_diags.iter().filter(|b| b.status == "over").count(),
    };
    // Worst first, then in bus order.
    let rank = |s: &str| match s {
        "bad" => 0,
        "warn" => 1,
        "good" => 2,
        "unknown" => 3,
        _ => 4,
    };
    diags.sort_by(|a, b| {
        rank(a.status)
            .cmp(&rank(b.status))
            .then(a.bus.cmp(&b.bus))
            .then(a.usb_port.cmp(&b.usb_port))
    });
    DiagnosticsResponse {
        generated_at: chrono::Utc::now().to_rfc3339(),
        summary,
        xng,
        host,
        buses: bus_diags,
        radios: diags,
        issues,
        suggestions,
    }
}

/// GET /api/v1/hardware/sdr/diagnostics
pub async fn get_diagnostics(
    State(state): State<AppState>,
) -> Result<Json<DiagnosticsResponse>, AppError> {
    let list = crate::xng_radios::list(&state).await?;
    let (health, containers, stats) = tokio::join!(
        fetch_radio_health(),
        state.docker.list_containers(),
        state.docker.container_stats(),
    );
    let containers = containers.unwrap_or_default();
    let container = containers
        .iter()
        .find(|c| c.name.trim_start_matches('/') == "airwaves-xng");
    let running =
        container.is_some_and(|c| c.state == "running") || matches!(health, XngHealth::Radios(_));
    let cpu = stats
        .unwrap_or_default()
        .into_iter()
        .find(|s| s.name.trim_start_matches('/') == "airwaves-xng")
        .map(|s| round(s.cpu_percent, 1));
    let (restarts, last) = crate::xng_live::restarts(chrono::Duration::hours(1));
    let sys = state.system.get_stats().ok();
    let mut buses = crate::usb_buses::read_buses(Path::new("/sys/bus/usb/devices"));
    // Radios go on buses in `evaluate`.
    for b in &mut buses {
        b.radios.clear();
    }
    let inputs = Inputs {
        xng: XngDiag {
            installed: list.installed,
            running,
            health: match health {
                XngHealth::Radios(_) => "radios",
                XngHealth::Unsupported => "unsupported",
                XngHealth::Unreachable => "unreachable",
            },
            container_status: container.map(|c| c.status.clone()),
            cpu_percent: cpu,
            restarts_last_hour: restarts,
            last_restart: last.map(|t| t.to_rfc3339()),
        },
        host: HostDiag {
            cpus: list.host.cpus,
            cpu_percent: sys
                .as_ref()
                .map(|s| round(s.cpu_usage as f64, 1))
                .unwrap_or(0.0),
            load_average: sys.as_ref().map(|s| s.load_average).unwrap_or([0.0; 3]),
            usbfs_memory_mb: list.host.usbfs_memory_mb,
        },
        radios: list.radios,
        buses,
        health,
    };
    Ok(Json(evaluate(inputs)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::xng_radios::{Capture, Current, Usage};

    fn radio(id: &str, serial: &str, port: &str, model: &str, mode: Option<&str>) -> Radio {
        let m = crate::sdr_models::by_id(model).unwrap();
        let device_type = if model.starts_with("airspy") {
            SdrType::Airspy
        } else {
            SdrType::RtlSdr
        };
        Radio {
            id: id.into(),
            name: format!("Radio {serial}"),
            device_type,
            vendor_id: 0,
            product_id: 0,
            serial: Some(serial.into()),
            key: serial.into(),
            usb: None,
            usb_port: Some(port.into()),
            modes: vec!["acars"],
            capture: Capture {
                model: m.id.clone(),
                model_name: m.name.clone(),
                max_rate_msps: m.max_rate_msps,
                usable_mhz: m.usable_mhz(),
                usb_mbps: m.usb_mbps(m.max_rate_msps),
            },
            suggested_mode: Some("acars"),
            current: mode.map(|m| Current {
                mode: m.into(),
                gain: None,
                channels: vec!["130.025".into(), "131.550".into()],
                extra: Vec::new(),
            }),
            usage: Usage {
                state: if mode.is_some() { "xng" } else { "free" },
                app_id: None,
                app_name: None,
                reason: None,
            },
        }
    }

    fn bus(n: u16) -> UsbBus {
        UsbBus {
            bus: n,
            speed_mbps: 480,
            version: "2.0".into(),
            controller: "0000:00:14.0".into(),
            controller_name: "xHCI Host Controller".into(),
            ports: 4,
            budget_mbps: 35.0,
            radios: Vec::new(),
        }
    }

    fn health(serial: &str, rate: f64, overflows: u64, heard: bool) -> RadioHealth {
        RadioHealth {
            sdr: format!("driver=rtlsdr,serial={serial}"),
            serial: Some(serial.into()),
            sample_rate: rate,
            achieved_rate: Some(rate),
            overflows_recent: overflows,
            recent_seconds: 60,
            cpu_percent: Some(12.0),
            modes: vec![ModeHealth {
                mode: "acars".into(),
                cpu_percent: Some(12.0),
                behind_samples: 0,
                behind_samples_recent: 0,
            }],
            signal: Some(SignalHealth {
                noise_floor_dbfs: -45.0,
                peak_dbfs: if heard { -20.0 } else { -42.0 },
                signal_margin_db: if heard { 25.0 } else { 3.0 },
                wide_signals: u32::from(heard),
                bursts_per_s: 0.0,
                clipped_percent: 0.0,
                seconds: 10,
                updated_at: None,
            }),
            ..Default::default()
        }
    }

    fn inputs(radios: Vec<Radio>, health: XngHealth) -> Inputs {
        Inputs {
            radios,
            buses: vec![bus(1)],
            health,
            xng: XngDiag {
                installed: true,
                running: true,
                health: "radios",
                container_status: None,
                cpu_percent: None,
                restarts_last_hour: 0,
                last_restart: None,
            },
            host: HostDiag {
                cpus: 4,
                cpu_percent: 30.0,
                load_average: [1.0; 3],
                usbfs_memory_mb: Some(0),
            },
        }
    }

    #[test]
    fn nine_radios_on_one_usb2_bus_are_over() {
        // Kevin's Hangar Test box: 8 RTL-SDRs and an Airspy Mini on bus 1.
        let mut radios: Vec<Radio> = (1..=8)
            .map(|i| {
                radio(
                    &format!("rtl{i}"),
                    &format!("0000010{i}"),
                    &format!("1-1.{i}"),
                    "rtl-sdr-blog-v3",
                    Some("acars"),
                )
            })
            .collect();
        radios.push(radio(
            "airspy",
            "AIRSPY SN:26A464DC28874393",
            "1-2",
            "airspy-mini",
            Some("airband"),
        ));
        let mut h: Vec<RadioHealth> = (1..=8)
            .map(|i| {
                health(
                    &format!("0000010{i}"),
                    2_400_000.0,
                    if i == 3 { 60 } else { 0 },
                    true,
                )
            })
            .collect();
        let mut a = health("26A464DC28874393", 6_000_000.0, 0, true);
        a.sdr = "driver=airspy,serial=26A464DC28874393".into();
        h.push(a);
        let out = evaluate(inputs(radios, XngHealth::Radios(h)));
        let b = &out.buses[0];
        // 8 x 2.4 x 2 + 6 x 3 = 56.4 MB/s on a 35 MB/s bus.
        assert_eq!(b.load_mbps, 56.4);
        assert_eq!(b.status, "over");
        assert_eq!(b.overflows_recent, 60);
        assert!(
            b.suggestions[0].contains("put 4 radios ("),
            "{:?}",
            b.suggestions
        );
        assert!(
            b.suggestions.iter().any(|s| s.contains("Radio AIRSPY")),
            "{:?}",
            b.suggestions
        );
        assert_eq!(out.summary.buses_over, 1);
        assert_eq!(out.summary.over, 9);
        // The overflowing radio sorts first, with its overflows.
        assert_eq!(out.radios[0].id, "rtl3");
        assert_eq!(out.radios[0].status, "bad");
        assert!(out.radios[0].issues[0].text.contains("60 USB overflows"));
        // The Airspy was matched by its driver serial.
        let airspy = out.radios.iter().find(|r| r.id == "airspy").unwrap();
        assert!(airspy.rate_live);
        assert_eq!(airspy.usb_mbps, 18.0);
    }

    #[test]
    fn another_controller_gets_suggested() {
        let radios: Vec<Radio> = (1..=8)
            .map(|i| {
                radio(
                    &format!("rtl{i}"),
                    &format!("{i}"),
                    &format!("1-1.{i}"),
                    "rtl-sdr-blog-v3",
                    Some("acars"),
                )
            })
            .collect();
        let mut i = inputs(radios, XngHealth::Unsupported);
        let mut other = bus(3);
        other.controller = "0000:05:00.0".into();
        i.buses.push(other);
        let out = evaluate(i);
        let b = out.buses.iter().find(|b| b.bus.bus == 1).unwrap();
        // 8 x 4.8 MB/s planned.
        assert_eq!(b.status, "over");
        assert!(
            b.suggestions[0].starts_with("Move 3 radios (")
                && b.suggestions[0].contains(", 14 MB/s, to bus 3"),
            "{:?}",
            b.suggestions
        );
        assert!(out
            .issues
            .iter()
            .any(|i| i.text.contains("doesn't report radio health")));
        assert!(out.radios.iter().all(|r| !r.rate_live));
    }

    #[test]
    fn quiet_radio_and_free_radio() {
        let radios = vec![
            radio("a", "101", "1-1", "rtl-sdr-blog-v3", Some("acars")),
            radio("b", "102", "1-2", "rtl-sdr-blog-v3", None),
        ];
        let out = evaluate(inputs(
            radios,
            XngHealth::Radios(vec![health("101", 2_400_000.0, 0, false)]),
        ));
        let a = out.radios.iter().find(|r| r.id == "a").unwrap();
        assert_eq!(a.status, "warn");
        assert_eq!(a.capacity, "ok");
        assert!(a.issues.iter().any(|i| i.text.starts_with("Quiet")));
        let b = out.radios.iter().find(|r| r.id == "b").unwrap();
        assert_eq!(b.capacity, "unused");
        assert_eq!(b.status, "idle");
        assert_eq!(b.usb_mbps, 0.0);
        assert_eq!(out.buses[0].status, "ok");
    }

    #[test]
    fn wide_radio_with_one_narrow_mode_has_room() {
        let radios = vec![radio(
            "s",
            "AIRSPY SN:AB",
            "2-1",
            "airspy-mini",
            Some("acars"),
        )];
        let mut h = health("AB", 6_000_000.0, 0, true);
        h.sdr = "driver=airspy,serial=AB".into();
        let out = evaluate(inputs(radios, XngHealth::Radios(vec![h])));
        assert_eq!(out.radios[0].capacity, "under");
        assert_eq!(out.radios[0].span_mhz, Some(1.525));
        assert!(out.radios[0].suggestions[0].starts_with("Room for more"));
    }

    #[test]
    fn decoders_behind_mark_over() {
        let radios = vec![radio("a", "101", "1-1", "rtl-sdr-blog-v3", Some("acars"))];
        let mut h = health("101", 2_400_000.0, 0, true);
        h.modes[0].cpu_percent = Some(97.0);
        let out = evaluate(inputs(radios, XngHealth::Radios(vec![h])));
        assert_eq!(out.radios[0].capacity, "over");
        assert!(out.radios[0]
            .issues
            .iter()
            .any(|i| i.text.contains("can't keep up")));
    }

    #[test]
    fn iridium_behind_blames_decoders_not_usb() {
        let radios = vec![radio("a", "101", "1-1", "airspy-r2", Some("iridium"))];
        let mut h = health("101", 2_500_000.0, 150, true);
        h.sdr = "driver=airspy,serial=101".into();
        h.modes[0].mode = "iridium".into();
        h.modes[0].cpu_percent = Some(97.0);
        let out = evaluate(inputs(radios, XngHealth::Radios(vec![h])));
        let s = &out.radios[0].suggestions;
        assert!(s
            .iter()
            .any(|t| t.starts_with("Iridium decodes every burst")));
        assert!(s.iter().any(|t| t.contains("not because of USB")));
        assert!(!s.iter().any(|t| t.contains("fewer channels")));
        assert!(!s.iter().any(|t| t.contains("USB bus or the host")));
    }

    #[test]
    fn serials_match_whole() {
        let radios = vec![
            radio("a", "101", "1-1", "rtl-sdr-blog-v3", Some("acars")),
            radio("b", "1010", "1-2", "rtl-sdr-blog-v3", Some("acars")),
        ];
        let mut h1010 = health("1010", 2_400_000.0, 30, true);
        h1010.serial = None;
        let h101 = health("101", 2_400_000.0, 0, true);
        let out = evaluate(inputs(radios, XngHealth::Radios(vec![h1010, h101])));
        let a = out.radios.iter().find(|r| r.id == "a").unwrap();
        assert_eq!(a.health.as_ref().unwrap().overflows_recent, 0);
        let b = out.radios.iter().find(|r| r.id == "b").unwrap();
        assert_eq!(b.health.as_ref().unwrap().overflows_recent, 30);
        assert_eq!(out.buses[0].overflows_recent, 30);
    }

    #[test]
    fn stopped_xng_streams_nothing() {
        let radios: Vec<Radio> = (1..=8)
            .map(|i| {
                radio(
                    &format!("rtl{i}"),
                    &format!("{i}"),
                    &format!("1-1.{i}"),
                    "rtl-sdr-blog-v3",
                    Some("acars"),
                )
            })
            .collect();
        let mut i = inputs(radios, XngHealth::Unreachable);
        i.xng.running = false;
        let out = evaluate(i);
        assert_eq!(out.buses[0].load_mbps, 0.0);
        assert!(out.issues.iter().any(|i| i.text == "xng isn't running"));
    }

    #[test]
    fn parses_channel_frequencies() {
        assert_eq!(parse_mhz("131.550"), Some(131.55));
        assert_eq!(parse_mhz("136975000"), Some(136.975));
        assert_eq!(parse_mhz("118.1@TWR"), Some(118.1));
        assert_eq!(parse_mhz("5451khz"), Some(5.451));
    }
}
