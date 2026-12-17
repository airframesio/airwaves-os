//! Hardware sensors: temperatures, fans, voltages, power and current.
//!
//! `GET /api/v1/hardware/sensors` reads, in this order:
//! 1. lm-sensors on the host (`sensors -j` through nsenter; images from
//!    1.0.73 ship it, with drivers probed at first boot by
//!    `airwaves-sensors-setup`),
//! 2. lm-sensors in this container (same JSON, the container's chip
//!    configs; it sees the host's sysfs because it is privileged),
//! 3. `/sys/class/hwmon` directly,
//!
//! and adds `/sys/class/thermal` zones that no hwmon chip already covers
//! (and their trip points as limits for the chip that does). On a
//! Raspberry Pi the firmware's under-voltage and throttling flags are read
//! too. Every reading gets a status (`ok`, `warn`, `crit`) from the chip's
//! own limits when it sends sane ones, else from defaults per kind of chip.
//!
//! `POST /api/v1/hardware/sensors/detect` runs `airwaves-sensors-setup
//! --force` on the host (x86 only probes; ARM boards get their sensors from
//! the device tree). Images older than 1.0.73 don't have the script; there it
//! loads the CPU and drive temperature drivers.

use axum::extract::State;
use axum::Json;
use serde::Serialize;
use serde_json::Value;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};

use crate::error::AppError;
use crate::AppState;

/// Temperature limits (warn, crit) used when a chip sends none.
fn default_temp_limits(category: Category) -> (f64, f64) {
    match category {
        Category::Storage => (60.0, 70.0),
        Category::Power => (70.0, 85.0),
        _ => (80.0, 90.0),
    }
}

/// Chip limits outside this range are firmware placeholders (0, 127, 255).
fn sane_temp_limit(v: f64) -> bool {
    (30.0..=125.0).contains(&v)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, PartialOrd, Ord)]
#[serde(rename_all = "snake_case")]
pub enum Category {
    Cpu,
    Gpu,
    Storage,
    Board,
    Power,
    Network,
    Other,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Kind {
    Temperature,
    Fan,
    Voltage,
    Power,
    Current,
    Humidity,
}

impl Kind {
    fn from_prefix(p: &str) -> Option<Self> {
        Some(match p {
            "temp" => Self::Temperature,
            "fan" => Self::Fan,
            "in" => Self::Voltage,
            "power" => Self::Power,
            "curr" => Self::Current,
            "humidity" => Self::Humidity,
            _ => return None,
        })
    }

    fn unit(self) -> &'static str {
        match self {
            Self::Temperature => "°C",
            Self::Fan => "RPM",
            Self::Voltage => "V",
            Self::Power => "W",
            Self::Current => "A",
            Self::Humidity => "%",
        }
    }

    /// sysfs stores milli-units (power in micro-watts, fans in RPM).
    fn sysfs_scale(self) -> f64 {
        match self {
            Self::Fan => 1.0,
            Self::Power => 1_000_000.0,
            _ => 1000.0,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Status {
    Ok,
    Warn,
    Crit,
}

#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct Reading {
    pub kind: Kind,
    pub label: String,
    /// None when the chip has the input but it can't be read now
    /// (a voltage alarm without a value, a disconnected probe).
    pub value: Option<f64>,
    pub unit: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub min: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub crit: Option<f64>,
    /// Where the status turns `warn` / `crit` (temperatures).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub warn_at: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub crit_at: Option<f64>,
    /// True when warn_at / crit_at are our defaults, not the chip's.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub default_limits: bool,
    /// Alarm flags the chip raised (`alarm`, `min_alarm`, `lcrit_alarm`...).
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub alarms: Vec<String>,
    pub status: Status,
    /// Why the status is not ok, in words.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
}

#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct Chip {
    /// lm-sensors chip id (`coretemp-isa-0000`) or `hwmon3` / `thermal_zone0`.
    pub id: String,
    /// Driver name (`coretemp`, `nvme`, `cpu_thermal`).
    pub name: String,
    /// A plain name for people (`CPU`, `NVMe drive`).
    pub title: String,
    pub category: Category,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub adapter: Option<String>,
    pub readings: Vec<Reading>,
    pub status: Status,
}

#[derive(Debug, Clone, Serialize, PartialEq, Default)]
pub struct Throttling {
    pub under_voltage_now: bool,
    pub frequency_capped_now: bool,
    pub throttled_now: bool,
    pub soft_temperature_limit_now: bool,
    pub under_voltage_since_boot: bool,
    pub frequency_capped_since_boot: bool,
    pub throttled_since_boot: bool,
    pub soft_temperature_limit_since_boot: bool,
}

#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct Summary {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cpu_temperature: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub hottest: Option<Hottest>,
    pub temperatures: usize,
    pub fans: usize,
    pub voltages: usize,
    pub warnings: usize,
    pub critical: usize,
    pub status: Status,
}

#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct Hottest {
    pub chip: String,
    pub label: String,
    pub value: f64,
}

#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct SensorsReport {
    /// `lm-sensors` (host), `lm-sensors-container`, `sysfs` or `none`.
    pub source: String,
    /// lm-sensors is installed on the host (images from 1.0.73).
    pub host_lm_sensors: bool,
    pub arch: String,
    pub chips: Vec<Chip>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub throttling: Option<Throttling>,
    pub summary: Summary,
    pub read_at: String,
}

// ---------------------------------------------------------------------------
// Chip names

fn chip_title(name: &str) -> (&'static str, Category) {
    let n = name.to_ascii_lowercase();
    let starts = |p: &str| n.starts_with(p);
    match () {
        _ if n == "coretemp"
            || n == "k10temp"
            || n == "zenpower"
            || n == "cpu_thermal"
            || starts("cpu")
            || n == "soc_thermal"
            || starts("bigcore")
            || starts("littlecore")
            || n == "x86_pkg_temp"
            || n == "center_thermal" =>
        {
            ("CPU", Category::Cpu)
        }
        _ if starts("gpu")
            || n == "amdgpu"
            || n == "nouveau"
            || n == "radeon"
            || n == "i915"
            || n == "xe" =>
        {
            ("GPU", Category::Gpu)
        }
        _ if n == "nvme" => ("NVMe drive", Category::Storage),
        _ if n == "drivetemp" => ("Drive", Category::Storage),
        _ if n == "rpi_volt" => ("Power supply", Category::Power),
        _ if starts("rp1_adc") => ("RP1 I/O chip", Category::Board),
        _ if n == "acpitz" || n == "acpi" => ("ACPI thermal zone", Category::Board),
        _ if starts("pch_") => ("Chipset", Category::Board),
        _ if starts("nct")
            || starts("it8")
            || starts("f71")
            || starts("w83")
            || starts("asus")
            || n == "dell_smm"
            || n == "thinkpad"
            || starts("gigabyte") =>
        {
            ("Motherboard", Category::Board)
        }
        _ if starts("iwlwifi")
            || starts("mt79")
            || starts("ath")
            || starts("r8169")
            || starts("rtl")
            || starts("igc")
            || starts("phy")
            || n.contains("wifi") =>
        {
            ("Network", Category::Network)
        }
        _ if n.contains("fan") => ("Fan", Category::Board),
        _ if starts("bat")
            || n.contains("battery")
            || starts("ina")
            || n.contains("pmic")
            || starts("ucsi")
            || n == "ac" =>
        {
            ("Power", Category::Power)
        }
        _ if starts("ddr") || starts("jc42") || starts("spd5118") => ("Memory", Category::Board),
        _ if n.contains("ddr") || n.contains("npu") || n.contains("ve") => ("SoC", Category::Cpu),
        _ => ("Sensor", Category::Other),
    }
}

/// `pch_cannonlake` -> `pch cannonlake`, for chips we don't have a name for.
fn humanize(name: &str) -> String {
    name.replace('_', " ")
}

// ---------------------------------------------------------------------------
// Building readings

#[derive(Debug, Default, Clone)]
struct Raw {
    label: Option<String>,
    attrs: BTreeMap<String, f64>,
}

/// Splits `temp1_input` into (`temp`, `1`, `input`).
fn split_attr(name: &str) -> Option<(&str, &str, &str)> {
    let (head, attr) = name.split_once('_')?;
    let digits = head.find(|c: char| c.is_ascii_digit())?;
    let (prefix, index) = head.split_at(digits);
    if index.chars().all(|c| c.is_ascii_digit()) {
        Some((prefix, index, attr))
    } else {
        None
    }
}

fn reading_from(kind: Kind, label: String, raw: &Raw, category: Category) -> Option<Reading> {
    let a = &raw.attrs;
    // A disconnected probe reports `fault` 1 (sysfs and `sensors -j` alike).
    if a.get("fault").is_some_and(|f| *f != 0.0) {
        return None;
    }
    let value = a.get("input").or_else(|| a.get("average")).copied();
    // Unconnected motherboard inputs read -128 or 127 °C.
    if kind == Kind::Temperature && value.is_some_and(|v| !(-40.0..=125.0).contains(&v)) {
        return None;
    }
    let alarms: Vec<String> = a
        .iter()
        .filter(|(k, v)| (k.as_str() == "alarm" || k.ends_with("_alarm")) && **v != 0.0)
        .map(|(k, _)| k.clone())
        .collect();
    if value.is_none()
        && alarms.is_empty()
        && !a.contains_key("lcrit_alarm")
        && !a.contains_key("alarm")
    {
        return None;
    }
    let (min, max, crit) = (
        a.get("min").copied(),
        a.get("max").or_else(|| a.get("high")).copied(),
        a.get("crit").or_else(|| a.get("emergency")).copied(),
    );
    let mut r = Reading {
        kind,
        label,
        value,
        unit: kind.unit(),
        min,
        max,
        crit,
        warn_at: None,
        crit_at: None,
        default_limits: false,
        alarms,
        status: Status::Ok,
        note: None,
    };
    r.status = judge(&mut r, category);
    Some(r)
}

/// Sets warn_at/crit_at/note and returns the status.
fn judge(r: &mut Reading, category: Category) -> Status {
    let crit_alarm = r
        .alarms
        .iter()
        .any(|a| a == "crit_alarm" || a == "lcrit_alarm" || a == "emergency_alarm");
    match r.kind {
        Kind::Temperature => {
            let crit = r.crit.filter(|v| sane_temp_limit(*v));
            let high = r.max.filter(|v| sane_temp_limit(*v));
            let (dw, dc) = default_temp_limits(category);
            let crit_at = crit.or(high.map(|h| h + 10.0)).unwrap_or(dc);
            let warn_at = match (high, crit) {
                (Some(h), Some(c)) if h < c => h,
                (Some(h), None) => h,
                (_, Some(c)) => c - 10.0,
                _ => dw,
            }
            .min(crit_at);
            r.default_limits = crit.is_none() && high.is_none();
            r.warn_at = Some(warn_at);
            r.crit_at = Some(crit_at);
            if crit_alarm {
                r.note = Some("At its critical temperature".into());
                return Status::Crit;
            }
            match r.value {
                Some(v) if v >= crit_at => {
                    r.note = Some("At its critical temperature".into());
                    Status::Crit
                }
                Some(v) if v >= warn_at => {
                    r.note = Some("Running hot".into());
                    Status::Warn
                }
                _ if !r.alarms.is_empty() => {
                    r.note = Some("The chip raised an alarm".into());
                    Status::Warn
                }
                _ => Status::Ok,
            }
        }
        Kind::Voltage => {
            if r.alarms.iter().any(|a| a == "lcrit_alarm") {
                r.note = Some("Under-voltage: the power supply can't keep up".into());
                return Status::Crit;
            }
            if crit_alarm {
                r.note = Some("Voltage at a critical limit".into());
                return Status::Crit;
            }
            if !r.alarms.is_empty() {
                r.note = Some("Voltage out of range".into());
                return Status::Warn;
            }
            if let (Some(v), Some(lo), Some(hi)) = (r.value, r.min, r.max) {
                if hi > lo && hi > 0.0 && (v < lo || v > hi) {
                    r.note = Some("Voltage out of range".into());
                    return Status::Warn;
                }
            }
            Status::Ok
        }
        Kind::Fan => {
            if let (Some(v), Some(lo)) = (r.value, r.min) {
                if lo > 0.0 && v < lo {
                    r.note = Some(if v == 0.0 {
                        "Fan stopped".into()
                    } else {
                        "Fan below its minimum speed".into()
                    });
                    return Status::Warn;
                }
            }
            if !r.alarms.is_empty() {
                r.note = Some("The fan raised an alarm".into());
                return Status::Warn;
            }
            Status::Ok
        }
        _ => {
            if crit_alarm {
                r.note = Some("At a critical limit".into());
                Status::Crit
            } else if !r.alarms.is_empty() {
                r.note = Some("The chip raised an alarm".into());
                Status::Warn
            } else {
                Status::Ok
            }
        }
    }
}

fn default_label(kind: Kind, index: &str, title: &str) -> String {
    match kind {
        Kind::Temperature if index == "1" => title.to_string(),
        Kind::Temperature => format!("Temperature {index}"),
        Kind::Fan => format!("Fan {index}"),
        Kind::Voltage => format!("Voltage {index}"),
        Kind::Power => format!("Power {index}"),
        Kind::Current => format!("Current {index}"),
        Kind::Humidity => format!("Humidity {index}"),
    }
}

fn make_chip(
    id: String,
    name: String,
    adapter: Option<String>,
    groups: BTreeMap<(String, u32), Raw>,
) -> Option<Chip> {
    let (title, category) = chip_title(&name);
    let title = if category == Category::Other {
        humanize(&name)
    } else {
        title.to_string()
    };
    let mut readings: Vec<(Kind, u32, Reading)> = groups
        .into_iter()
        .filter_map(|((prefix, idx), raw)| {
            let kind = Kind::from_prefix(&prefix)?;
            let label = raw
                .label
                .clone()
                .unwrap_or_else(|| default_label(kind, &idx.to_string(), &title));
            reading_from(kind, label, &raw, category).map(|r| (kind, idx, r))
        })
        .collect();
    if readings.is_empty() {
        return None;
    }
    readings.sort_by_key(|(k, i, _)| (*k as u8, *i));
    let mut readings: Vec<Reading> = readings.into_iter().map(|(_, _, r)| r).collect();
    if name == "cpu_thermal" {
        pi_cpu_limits(&mut readings, category);
    }
    // The Pi's supply monitor only says whether the input dropped too low.
    if name == "rpi_volt" {
        for r in readings.iter_mut().filter(|r| r.kind == Kind::Voltage) {
            r.label = "Supply voltage".into();
        }
    }
    let status = readings
        .iter()
        .map(|r| r.status)
        .max()
        .unwrap_or(Status::Ok);
    Some(Chip {
        id,
        name,
        title,
        category,
        adapter,
        readings,
        status,
    })
}

/// Raspberry Pi (and most ARM boards' `cpu_thermal`): the critical trip is
/// 110 °C, but the firmware starts slowing the CPU at 80 °C and throttles
/// hard at 85 °C, so those are the limits that matter.
fn pi_cpu_limits(readings: &mut [Reading], category: Category) {
    for r in readings.iter_mut().filter(|r| r.kind == Kind::Temperature) {
        r.max = Some(r.max.map_or(80.0, |m| m.min(80.0)));
        r.crit = Some(r.crit.map_or(85.0, |c| c.min(85.0)));
        r.note = None;
        r.status = judge(r, category);
    }
}

// ---------------------------------------------------------------------------
// lm-sensors JSON (`sensors -j`)

/// `{"coretemp-isa-0000": {"Adapter": "ISA adapter", "Package id 0":
/// {"temp1_input": 45.0, "temp1_crit": 100.0}}}`
pub fn parse_lm_sensors(json: &Value) -> Vec<Chip> {
    let Some(obj) = json.as_object() else {
        return vec![];
    };
    let mut chips = vec![];
    for (id, body) in obj {
        let Some(body) = body.as_object() else {
            continue;
        };
        // Chip id is `<name>-<bus>-<addr>`; names may contain '-' rarely.
        let name = id.rsplitn(3, '-').last().unwrap_or(id).to_string();
        let adapter = body
            .get("Adapter")
            .and_then(Value::as_str)
            .map(str::to_string);
        let mut groups: BTreeMap<(String, u32), Raw> = BTreeMap::new();
        for (label, feature) in body {
            let Some(feature) = feature.as_object() else {
                continue;
            };
            for (sub, v) in feature {
                let Some((prefix, idx, attr)) = split_attr(sub) else {
                    continue;
                };
                let Some(v) = v.as_f64() else { continue };
                let Ok(idx) = idx.parse::<u32>() else {
                    continue;
                };
                let raw = groups.entry((prefix.to_string(), idx)).or_default();
                raw.label.get_or_insert_with(|| label.clone());
                raw.attrs.insert(attr.to_string(), v);
            }
        }
        if let Some(chip) = make_chip(id.clone(), name, adapter, groups) {
            chips.push(chip);
        }
    }
    chips
}

// ---------------------------------------------------------------------------
// sysfs

fn read_trim(p: &Path) -> Option<String> {
    std::fs::read_to_string(p)
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

/// Reads every chip under `<sys>/class/hwmon`.
pub fn read_hwmon(sys: &Path) -> Vec<Chip> {
    let Ok(dir) = std::fs::read_dir(sys.join("class/hwmon")) else {
        return vec![];
    };
    let mut entries: Vec<PathBuf> = dir.flatten().map(|e| e.path()).collect();
    entries.sort_by_key(|p| {
        let n = p
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("")
            .trim_start_matches("hwmon")
            .to_string();
        n.parse::<u32>().unwrap_or(u32::MAX)
    });
    let mut chips = vec![];
    for path in entries {
        let id = path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("hwmon")
            .to_string();
        // Old drivers keep the attributes on the device, not the hwmon node.
        let base = if path.join("name").exists() {
            path.clone()
        } else {
            path.join("device")
        };
        let name = read_trim(&base.join("name")).unwrap_or_else(|| id.clone());
        let Ok(files) = std::fs::read_dir(&base) else {
            continue;
        };
        let mut groups: BTreeMap<(String, u32), Raw> = BTreeMap::new();
        for f in files.flatten() {
            let fname = f.file_name().to_string_lossy().to_string();
            let Some((prefix, idx, attr)) = split_attr(&fname) else {
                continue;
            };
            let Some(kind) = Kind::from_prefix(prefix) else {
                continue;
            };
            let Ok(idx) = idx.parse::<u32>() else {
                continue;
            };
            let Some(text) = read_trim(&f.path()) else {
                continue;
            };
            let raw = groups.entry((prefix.to_string(), idx)).or_default();
            if attr == "label" {
                raw.label = Some(text);
            } else if let Ok(n) = text.parse::<f64>() {
                let scaled = if attr.ends_with("alarm")
                    || attr == "enable"
                    || attr == "type"
                    || attr == "fault"
                {
                    n
                } else {
                    n / kind.sysfs_scale()
                };
                raw.attrs.insert(attr.to_string(), scaled);
            }
        }
        // A disconnected probe reads `fault` 1: `reading_from` drops the
        // whole channel (its alarms too), as for `sensors -j`.
        for raw in groups.values_mut() {
            raw.attrs.remove("enable");
            raw.attrs.remove("type");
        }
        if let Some(chip) = make_chip(id, name, None, groups) {
            chips.push(chip);
        }
    }
    chips
}

#[derive(Debug, Clone)]
struct Zone {
    id: String,
    kind: String,
    temp: f64,
    hot: Option<f64>,
    crit: Option<f64>,
}

fn read_zones(sys: &Path) -> Vec<Zone> {
    let Ok(dir) = std::fs::read_dir(sys.join("class/thermal")) else {
        return vec![];
    };
    let mut zones = vec![];
    let mut paths: Vec<PathBuf> = dir
        .flatten()
        .map(|e| e.path())
        .filter(|p| {
            p.file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.starts_with("thermal_zone"))
        })
        .collect();
    paths.sort();
    for p in paths {
        let Some(kind) = read_trim(&p.join("type")) else {
            continue;
        };
        let Some(temp) = read_trim(&p.join("temp")).and_then(|t| t.parse::<f64>().ok()) else {
            continue;
        };
        let (mut hot, mut crit) = (None, None);
        for i in 0..16 {
            let Some(t) = read_trim(&p.join(format!("trip_point_{i}_type"))) else {
                break;
            };
            let v = read_trim(&p.join(format!("trip_point_{i}_temp")))
                .and_then(|t| t.parse::<f64>().ok());
            let Some(v) = v.map(|v| v / 1000.0).filter(|v| sane_temp_limit(*v)) else {
                continue;
            };
            match t.as_str() {
                "critical" => crit = Some(crit.map_or(v, |c: f64| c.min(v))),
                "hot" => hot = Some(hot.map_or(v, |h: f64| h.min(v))),
                "passive" if hot.is_none() => hot = Some(v),
                _ => {}
            }
        }
        zones.push(Zone {
            id: p
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or("thermal")
                .to_string(),
            kind,
            temp: temp / 1000.0,
            hot,
            crit,
        });
    }
    zones
}

/// Adds thermal zones no chip covers, and their trip points as limits for
/// the chip that does (Raspberry Pi `cpu_thermal` has no limits of its own).
fn merge_zones(chips: &mut Vec<Chip>, zones: Vec<Zone>) {
    let norm = |s: &str| s.replace('-', "_").to_ascii_lowercase();
    let has_cpu = chips.iter().any(|c| c.category == Category::Cpu);
    // Zones only lend limits to hwmon/lm-sensors chips. Two zones of one
    // type (several `acpitz`) are separate sensors, each its own chip.
    let hw_chips = chips.len();
    for z in zones {
        // The Intel package zone repeats coretemp's package reading.
        if z.kind == "x86_pkg_temp" && has_cpu {
            continue;
        }
        if let Some(chip) = chips[..hw_chips]
            .iter_mut()
            .find(|c| norm(&c.name) == norm(&z.kind))
        {
            for r in chip
                .readings
                .iter_mut()
                .filter(|r| r.kind == Kind::Temperature)
            {
                if r.crit.is_none() && r.max.is_none() && (z.crit.is_some() || z.hot.is_some()) {
                    r.crit = z.crit;
                    r.max = z.hot;
                    r.note = None;
                    r.status = judge(r, chip.category);
                }
            }
            if chip.name == "cpu_thermal" {
                pi_cpu_limits(&mut chip.readings, chip.category);
            }
            chip.status = chip
                .readings
                .iter()
                .map(|r| r.status)
                .max()
                .unwrap_or(Status::Ok);
            continue;
        }
        let mut groups = BTreeMap::new();
        let mut raw = Raw {
            label: None,
            attrs: BTreeMap::new(),
        };
        raw.attrs.insert("input".into(), z.temp);
        if let Some(c) = z.crit {
            raw.attrs.insert("crit".into(), c);
        }
        if let Some(h) = z.hot {
            raw.attrs.insert("max".into(), h);
        }
        groups.insert(("temp".to_string(), 1), raw);
        if let Some(chip) = make_chip(z.id, z.kind, Some("Thermal zone".into()), groups) {
            chips.push(chip);
        }
    }
}

/// Raspberry Pi firmware flags (`vcgencmd get_throttled`).
pub fn parse_throttled(raw: &str) -> Option<Throttling> {
    let v = u32::from_str_radix(raw.trim().trim_start_matches("0x"), 16).ok()?;
    let bit = |n: u32| v & (1 << n) != 0;
    Some(Throttling {
        under_voltage_now: bit(0),
        frequency_capped_now: bit(1),
        throttled_now: bit(2),
        soft_temperature_limit_now: bit(3),
        under_voltage_since_boot: bit(16),
        frequency_capped_since_boot: bit(17),
        throttled_since_boot: bit(18),
        soft_temperature_limit_since_boot: bit(19),
    })
}

// ---------------------------------------------------------------------------
// Summary

fn cpu_reading(chips: &[Chip]) -> Option<f64> {
    let cpu: Vec<&Chip> = chips
        .iter()
        .filter(|c| c.category == Category::Cpu)
        .collect();
    let temps = || {
        cpu.iter()
            .flat_map(|c| c.readings.iter())
            .filter(|r| r.kind == Kind::Temperature)
    };
    // Package / Tctl is the whole CPU; else the hottest CPU reading.
    temps()
        .find(|r| {
            let l = r.label.to_ascii_lowercase();
            l.starts_with("package") || l == "tctl" || l == "tdie" || l == "cpu"
        })
        .and_then(|r| r.value)
        .or_else(|| temps().filter_map(|r| r.value).reduce(f64::max))
}

pub fn summarize(chips: &[Chip], throttling: Option<&Throttling>) -> Summary {
    let all = || {
        chips
            .iter()
            .flat_map(|c| c.readings.iter().map(move |r| (c, r)))
    };
    let count = |k: Kind| all().filter(|(_, r)| r.kind == k).count();
    let hottest = all()
        .filter(|(_, r)| r.kind == Kind::Temperature)
        .filter_map(|(c, r)| r.value.map(|v| (c, r, v)))
        .max_by(|a, b| a.2.total_cmp(&b.2))
        .map(|(c, r, v)| Hottest {
            chip: c.title.clone(),
            label: r.label.clone(),
            value: v,
        });
    let mut warnings = all().filter(|(_, r)| r.status == Status::Warn).count();
    let mut critical = all().filter(|(_, r)| r.status == Status::Crit).count();
    // On a Pi, under-voltage already shows as `rpi_volt`'s lcrit alarm.
    let low_voltage_reading =
        all().any(|(_, r)| r.kind == Kind::Voltage && r.alarms.iter().any(|a| a == "lcrit_alarm"));
    if let Some(t) = throttling {
        if (t.under_voltage_now && !low_voltage_reading) || t.throttled_now {
            critical += 1;
        } else if t.frequency_capped_now
            || t.soft_temperature_limit_now
            || t.under_voltage_since_boot
            || t.throttled_since_boot
        {
            warnings += 1;
        }
    }
    let status = if critical > 0 {
        Status::Crit
    } else if warnings > 0 {
        Status::Warn
    } else {
        Status::Ok
    };
    Summary {
        cpu_temperature: cpu_reading(chips),
        hottest,
        temperatures: count(Kind::Temperature),
        fans: count(Kind::Fan),
        voltages: count(Kind::Voltage),
        warnings,
        critical,
        status,
    }
}

fn sort_chips(chips: &mut [Chip]) {
    chips.sort_by(|a, b| a.category.cmp(&b.category).then_with(|| a.id.cmp(&b.id)));
}

/// Builds the report from what was read. `lm` is `sensors -j` output and
/// where it came from; `sys` is the sysfs root.
pub fn build(
    lm: Option<(&str, Value)>,
    sys: &Path,
    throttled: Option<&str>,
    host_lm: bool,
) -> SensorsReport {
    let (source, mut chips) = match lm {
        Some((src, json)) => {
            let chips = parse_lm_sensors(&json);
            if chips.is_empty() {
                ("sysfs".to_string(), read_hwmon(sys))
            } else {
                (src.to_string(), chips)
            }
        }
        None => ("sysfs".to_string(), read_hwmon(sys)),
    };
    merge_zones(&mut chips, read_zones(sys));
    sort_chips(&mut chips);
    let throttling = throttled.and_then(parse_throttled);
    let summary = summarize(&chips, throttling.as_ref());
    SensorsReport {
        source: if chips.is_empty() {
            "none".into()
        } else {
            source
        },
        host_lm_sensors: host_lm,
        arch: std::env::consts::ARCH.to_string(),
        chips,
        throttling,
        summary,
        read_at: chrono::Utc::now().to_rfc3339(),
    }
}

/// The CPU temperature from sysfs alone (no commands), for the system stats
/// when sysinfo finds no CPU sensor (Intel N100 `coretemp` labels).
pub fn cpu_temperature_sysfs() -> Option<f32> {
    let sys = Path::new("/sys");
    let mut chips = read_hwmon(sys);
    merge_zones(&mut chips, read_zones(sys));
    cpu_reading(&chips).map(|v| v as f32)
}

fn sensors_json(out: &str) -> Option<Value> {
    serde_json::from_str::<Value>(out)
        .ok()
        .filter(|v| v.as_object().is_some_and(|o| !o.is_empty()))
}

/// Runs `sensors -j` in the container (lm-sensors is in the manager image).
async fn container_sensors() -> Option<Value> {
    let out = tokio::time::timeout(
        std::time::Duration::from_secs(5),
        tokio::process::Command::new("sensors")
            .arg("-j")
            .kill_on_drop(true)
            .stdin(std::process::Stdio::null())
            .output(),
    )
    .await
    .ok()?
    .ok()?;
    // `sensors` exits 1 when one chip fails but still prints the rest.
    sensors_json(&String::from_utf8_lossy(&out.stdout))
}

/// One collection at a time: several open pages polling every few seconds
/// share the host's `sensors` run instead of starting one each.
static COLLECT: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// Set while a sysfs read runs on a blocking thread (it may outlive its timeout).
static SYSFS_BUSY: AtomicBool = AtomicBool::new(false);

pub async fn get_sensors(State(state): State<AppState>) -> Result<Json<SensorsReport>, AppError> {
    Ok(Json(read(&state).await?))
}

/// Reads every sensor now (the Sensors page and hardware profiling).
pub async fn read(state: &AppState) -> Result<SensorsReport, AppError> {
    let _guard = COLLECT.lock().await;
    let host_out = state.host.sensors_json().await;
    // A host `sensors` that timed out means a wedged bus: the container's
    // copy would hang on it too, so go straight to sysfs (time-limited below).
    let timed_out = matches!(host_out, Err(crate::adapters::host::TimedOut));
    let host_out = host_out.ok().flatten();
    let host_lm = host_out.is_some() || timed_out || state.host.has_command("sensors").await;
    let lm = match host_out.as_deref().and_then(sensors_json) {
        Some(v) => Some(("lm-sensors", v)),
        None if timed_out => None,
        None => container_sensors()
            .await
            .map(|v| ("lm-sensors-container", v)),
    };
    // sysfs reads can block on a wedged bus too: give up after 10 s so the
    // lock is released. The blocked read keeps its thread until it returns,
    // so no new one starts while it is stuck (blocking threads would pile up).
    if SYSFS_BUSY.swap(true, Ordering::AcqRel) {
        return Err(AppError::Internal(
            "sensors: an earlier sensor read is still blocked".into(),
        ));
    }
    let report = tokio::time::timeout(
        std::time::Duration::from_secs(10),
        tokio::task::spawn_blocking(move || {
            struct Done;
            impl Drop for Done {
                fn drop(&mut self) {
                    SYSFS_BUSY.store(false, Ordering::Release);
                }
            }
            let _done = Done;
            let throttled = read_trim(Path::new(
                "/sys/devices/platform/soc/soc:firmware/get_throttled",
            ))
            .or_else(|| {
                let root = std::env::var("HOST_ROOT").unwrap_or_default();
                read_trim(Path::new(&format!(
                    "{root}/sys/devices/platform/soc/soc:firmware/get_throttled"
                )))
            });
            build(lm, Path::new("/sys"), throttled.as_deref(), host_lm)
        }),
    )
    .await
    .map_err(|_| AppError::Internal("sensors: reading the sensors timed out".into()))?
    .map_err(|e| AppError::Internal(format!("sensors: {e}")))?;
    Ok(report)
}

pub async fn detect(State(state): State<AppState>) -> Result<Json<Value>, AppError> {
    let result = state.host.sensors_setup().await?;
    let report = read(&state).await?;
    Ok(Json(serde_json::json!({
        "status": "ok",
        "method": result.method,
        "loaded": result.loaded,
        "sensors": report,
    })))
}

pub struct SetupResult {
    pub method: &'static str,
    pub loaded: Vec<String>,
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::fs;

    fn tmp(name: &str) -> PathBuf {
        let p = std::env::temp_dir().join(format!("aw-sensors-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&p);
        fs::create_dir_all(&p).unwrap();
        p
    }

    fn write(dir: &Path, files: &[(&str, &str)]) {
        fs::create_dir_all(dir).unwrap();
        for (f, v) in files {
            fs::write(dir.join(f), format!("{v}\n")).unwrap();
        }
    }

    #[test]
    fn lm_sensors_n100() {
        let j = json!({
            "coretemp-isa-0000": {
                "Adapter": "ISA adapter",
                "Package id 0": {"temp1_input": 52.0, "temp1_max": 105.0, "temp1_crit": 105.0, "temp1_crit_alarm": 0.0},
                "Core 0": {"temp2_input": 50.0, "temp2_max": 105.0, "temp2_crit": 105.0, "temp2_crit_alarm": 0.0}
            },
            "nvme-pci-0100": {
                "Adapter": "PCI adapter",
                "Composite": {"temp1_input": 41.85, "temp1_max": 83.85, "temp1_min": -273.15, "temp1_crit": 84.85, "temp1_alarm": 0.0}
            },
            "acpitz-acpi-0": {"Adapter": "ACPI interface", "temp1": {"temp1_input": 27.8}},
            "nct6798-isa-0290": {
                "Adapter": "ISA adapter",
                "in0": {"in0_input": 0.84, "in0_min": 0.0, "in0_max": 1.74, "in0_alarm": 0.0},
                "fan2": {"fan2_input": 1012.0, "fan2_min": 0.0, "fan2_alarm": 0.0},
                "SYSTIN": {"temp1_input": 127.0, "temp1_max": 0.0, "temp1_max_hyst": 0.0, "temp1_alarm": 1.0}
            }
        });
        let chips = parse_lm_sensors(&j);
        assert_eq!(chips.len(), 4);
        let cpu = chips.iter().find(|c| c.name == "coretemp").unwrap();
        assert_eq!(cpu.title, "CPU");
        assert_eq!(cpu.readings[0].label, "Package id 0");
        assert_eq!(cpu.readings[0].warn_at, Some(95.0));
        assert_eq!(cpu.readings[0].crit_at, Some(105.0));
        assert_eq!(cpu.status, Status::Ok);
        let nvme = chips.iter().find(|c| c.name == "nvme").unwrap();
        assert_eq!(nvme.category, Category::Storage);
        assert_eq!(nvme.readings[0].warn_at, Some(83.85));
        // A Super I/O input with no probe (127 °C) is left out.
        let board = chips.iter().find(|c| c.name == "nct6798").unwrap();
        assert_eq!(board.title, "Motherboard");
        assert_eq!(
            board
                .readings
                .iter()
                .filter(|r| r.kind == Kind::Fan)
                .count(),
            1
        );
        assert!(board.readings.iter().all(|r| r.kind != Kind::Temperature));
        let s = summarize(&chips, None);
        assert_eq!(s.cpu_temperature, Some(52.0));
        assert_eq!(s.fans, 1);
        assert_eq!(s.voltages, 1);
    }

    #[test]
    fn hwmon_raspberry_pi() {
        let sys = tmp("pi");
        write(
            &sys.join("class/hwmon/hwmon0"),
            &[("name", "cpu_thermal"), ("temp1_input", "61300")],
        );
        write(
            &sys.join("class/hwmon/hwmon1"),
            &[("name", "rpi_volt"), ("in0_lcrit_alarm", "1")],
        );
        write(
            &sys.join("class/hwmon/hwmon2"),
            &[("name", "pwmfan"), ("fan1_input", "3100")],
        );
        write(
            &sys.join("class/thermal/thermal_zone0"),
            &[
                ("type", "cpu_thermal"),
                ("temp", "61300"),
                ("trip_point_0_type", "critical"),
                ("trip_point_0_temp", "110000"),
                ("trip_point_1_type", "active"),
                ("trip_point_1_temp", "50000"),
            ],
        );
        let r = build(None, &sys, Some("0x50005"), false);
        assert_eq!(r.source, "sysfs");
        assert_eq!(
            r.chips.len(),
            3,
            "zone merged into cpu_thermal: {:?}",
            r.chips
        );
        let cpu = &r.chips[0];
        assert_eq!(cpu.title, "CPU");
        assert_eq!(cpu.readings[0].value, Some(61.3));
        assert_eq!(cpu.readings[0].crit_at, Some(85.0), "Pi throttles at 85");
        assert_eq!(cpu.readings[0].warn_at, Some(80.0));
        assert!(!cpu.readings[0].default_limits);
        let volt = r.chips.iter().find(|c| c.name == "rpi_volt").unwrap();
        assert_eq!(volt.readings[0].status, Status::Crit);
        assert_eq!(volt.readings[0].label, "Supply voltage");
        assert_eq!(volt.readings[0].value, None);
        let t = r.throttling.unwrap();
        assert!(
            t.under_voltage_now
                && t.throttled_now
                && t.under_voltage_since_boot
                && !t.frequency_capped_now
        );
        assert_eq!(r.summary.status, Status::Crit);
        assert_eq!(r.summary.cpu_temperature, Some(61.3));
        assert_eq!(r.summary.fans, 1);
        let _ = fs::remove_dir_all(&sys);
    }

    #[test]
    fn hwmon_defaults_and_faults() {
        let sys = tmp("x86");
        write(
            &sys.join("class/hwmon/hwmon0"),
            &[
                ("name", "coretemp"),
                ("temp1_label", "Package id 0"),
                ("temp1_input", "91000"),
                ("temp1_crit", "100000"),
                ("temp1_max", "100000"),
            ],
        );
        write(
            &sys.join("class/hwmon/hwmon1"),
            &[("name", "drivetemp"), ("temp1_input", "62000")],
        );
        write(
            &sys.join("class/hwmon/hwmon2"),
            &[
                ("name", "it8613"),
                ("temp3_input", "-128000"),
                ("temp3_fault", "1"),
                ("fan1_input", "0"),
                ("fan1_min", "500"),
            ],
        );
        write(
            &sys.join("class/thermal/thermal_zone0"),
            &[("type", "acpitz"), ("temp", "27800")],
        );
        write(
            &sys.join("class/thermal/thermal_zone1"),
            &[("type", "x86_pkg_temp"), ("temp", "86000")],
        );
        let r = build(None, &sys, None, false);
        let cpu = r.chips.iter().find(|c| c.name == "coretemp").unwrap();
        assert_eq!(cpu.readings[0].status, Status::Warn, "91 is past 100 - 10");
        assert_eq!(
            r.chips
                .iter()
                .filter(|c| c.category == Category::Cpu)
                .count(),
            1,
            "x86_pkg_temp skipped"
        );
        let drive = r.chips.iter().find(|c| c.name == "drivetemp").unwrap();
        assert!(drive.readings[0].default_limits);
        assert_eq!(drive.readings[0].status, Status::Warn);
        let board = r.chips.iter().find(|c| c.name == "it8613").unwrap();
        let fan = board.readings.iter().find(|r| r.kind == Kind::Fan).unwrap();
        assert_eq!(fan.note.as_deref(), Some("Fan stopped"));
        assert!(
            board.readings.iter().all(|r| r.kind != Kind::Temperature),
            "faulted probe dropped"
        );
        assert!(r.chips.iter().any(|c| c.name == "acpitz"));
        let _ = fs::remove_dir_all(&sys);
    }

    #[test]
    fn zones_alarms_and_json_faults() {
        let sys = tmp("zones");
        write(
            &sys.join("class/thermal/thermal_zone0"),
            &[("type", "acpitz"), ("temp", "27800")],
        );
        write(
            &sys.join("class/thermal/thermal_zone1"),
            &[("type", "acpitz"), ("temp", "45000")],
        );
        let lm = json!({
            "nct6798-isa-0290": {
                "Adapter": "ISA adapter",
                "AUXTIN0": {"temp4_input": 30.0, "temp4_fault": 1.0},
                "SYSTIN": {"temp1_crit_alarm": 1.0},
                "CPUTIN": {"temp2_input": 40.0, "temp2_max": 80.0, "temp2_alarm": 1.0}
            }
        });
        let r = build(Some(("lm-sensors", lm)), &sys, None, true);
        let acpi: Vec<_> = r.chips.iter().filter(|c| c.name == "acpitz").collect();
        assert_eq!(acpi.len(), 2, "two zones of one type stay separate");
        assert_ne!(acpi[0].id, acpi[1].id);
        let board = r
            .chips
            .iter()
            .find(|c| c.name.starts_with("nct6798"))
            .unwrap();
        assert!(
            board.readings.iter().all(|r| r.label != "AUXTIN0"),
            "faulted JSON input dropped"
        );
        let sys_t = board.readings.iter().find(|r| r.label == "SYSTIN").unwrap();
        assert_eq!(sys_t.status, Status::Crit, "crit alarm without a value");
        let cpu_t = board.readings.iter().find(|r| r.label == "CPUTIN").unwrap();
        assert_eq!(cpu_t.status, Status::Warn);
        let _ = fs::remove_dir_all(&sys);
    }

    #[test]
    fn empty_is_none() {
        let sys = tmp("none");
        let r = build(Some(("lm-sensors", json!({}))), &sys, None, true);
        assert_eq!(r.source, "none");
        assert_eq!(r.summary.status, Status::Ok);
        assert!(r.host_lm_sensors);
        let _ = fs::remove_dir_all(&sys);
    }

    #[test]
    fn split_attrs() {
        assert_eq!(split_attr("temp1_input"), Some(("temp", "1", "input")));
        assert_eq!(
            split_attr("in0_lcrit_alarm"),
            Some(("in", "0", "lcrit_alarm"))
        );
        assert_eq!(split_attr("name"), None);
        assert_eq!(
            split_attr("power1_average"),
            Some(("power", "1", "average"))
        );
    }
}
