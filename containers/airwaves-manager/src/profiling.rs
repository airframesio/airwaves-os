//! Opt-in hardware profiling (docs/PROFILING.md).
//!
//! Off by default. When the owner turns it on, the manager samples the
//! device's load in the background and, once per chosen interval (hourly to
//! weekly, daily by default), sends one anonymous summary: the hardware
//! (board, CPU, memory, disk size), CPU, memory, load and temperature
//! (average, 95th percentile and peak), power or heat throttling, the
//! hardware sensors (hottest reading per kind of part, the slowest fan,
//! how often a reading was past its warning or critical limit, the sensor
//! driver names), the SDR
//! models and which app uses each, and every app's CPU, memory and message
//! rate. The summaries let the project say which hardware handles which
//! decoders and radios.
//!
//! Never sent: the hostname, station name or location, SDR serials, user
//! labels, network addresses, feed targets or keys, messages, or anything
//! from an account. Only catalog app ids are named. The report goes to
//! `{AIRFRAMES_API}/hardware-profiles/report` with a random profile id that
//! the owner can reset (which also deletes the reports sent with it). It
//! needs no sign-in; on a linked device the owner may choose to attach it.
//!
//! Routes (under /api/v1/profiling):
//! - GET    /          -> status (settings, what has been collected, last send)
//! - PUT    /          -> { enabled?, interval_hours?, attach_device? }
//! - GET    /preview   -> the exact JSON the next report would send
//! - POST   /send      -> send a report now (only when enabled)
//! - POST   /forget    -> delete the sent reports and start a new profile id

use std::collections::BTreeMap;
use std::sync::{LazyLock, Mutex};
use std::time::Duration;

use axum::extract::State;
use axum::Json;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::ports::{ConfigPort, DockerPort, HardwarePort, SystemPort};
use crate::{AppError, AppState};

/// Report intervals the owner can pick, in hours.
pub const INTERVALS: [u32; 5] = [1, 6, 12, 24, 168];
pub const DEFAULT_INTERVAL_HOURS: u32 = 24;
const PREF_KEY: &str = "hardware_profiling";
const REPORT_PATH: &str = "/hardware-profiles/report";
const SCHEMA: u32 = 1;
/// Samples kept per series; older ones are thinned out beyond this.
const MAX_SAMPLES: usize = 1100;
/// Reports need at least this many samples.
const MIN_SAMPLES: u32 = 3;
/// The first report waits at most this long after turning profiling on.
const FIRST_REPORT_SECS: i64 = 3600;
const RETRY_SECS: i64 = 30 * 60;
const TICK: Duration = Duration::from_secs(60);
/// Containers that are part of the OS rather than catalog apps.
const SYSTEM_APPS: [&str; 2] = ["manager", "gateway"];

// ── Settings ───────────────────────────────────────────────────────────────

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ProfilingSettings {
    #[serde(default)]
    pub enabled: bool,
    #[serde(default = "default_interval")]
    pub interval_hours: u32,
    /// Send the device token so the reports are tied to the linked device.
    #[serde(default)]
    pub attach_device: bool,
    /// Random id sent with every report (not the device id).
    #[serde(default)]
    pub profile_id: Option<String>,
    /// RFC 3339 UTC.
    #[serde(default)]
    pub enabled_at: Option<String>,
    #[serde(default)]
    pub last_sent_at: Option<String>,
}

fn default_interval() -> u32 {
    DEFAULT_INTERVAL_HOURS
}

impl Default for ProfilingSettings {
    fn default() -> Self {
        Self {
            enabled: false,
            interval_hours: DEFAULT_INTERVAL_HOURS,
            attach_device: false,
            profile_id: None,
            enabled_at: None,
            last_sent_at: None,
        }
    }
}

pub fn settings_from_config(config: &crate::domain::AirwavesConfig) -> ProfilingSettings {
    let mut s = config
        .preferences
        .get(PREF_KEY)
        .and_then(|v| serde_json::from_value::<ProfilingSettings>(v.clone()).ok())
        .unwrap_or_default();
    if !INTERVALS.contains(&s.interval_hours) {
        s.interval_hours = DEFAULT_INTERVAL_HOURS;
    }
    s
}

async fn save_settings(state: &AppState, settings: &ProfilingSettings) -> Result<(), AppError> {
    let mut config = state.config.edit_config().await?;
    if !config.preferences.is_object() {
        config.preferences = json!({});
    }
    config.preferences[PREF_KEY] = serde_json::to_value(settings)?;
    config.save().await.map(drop)
}

async fn load_settings(state: &AppState) -> Result<ProfilingSettings, AppError> {
    Ok(settings_from_config(&state.config.read_config().await?))
}

/// Seconds between samples: about 720 per interval, between 1 and 10 minutes.
pub fn sample_seconds(interval_hours: u32) -> i64 {
    (interval_hours as i64 * 3600 / 720).clamp(60, 600)
}

fn now() -> i64 {
    chrono::Utc::now().timestamp()
}

fn rfc3339(secs: i64) -> String {
    chrono::DateTime::from_timestamp(secs, 0)
        .unwrap_or_default()
        .to_rfc3339_opts(chrono::SecondsFormat::Secs, true)
}

fn parse_time(s: &Option<String>) -> Option<i64> {
    s.as_deref()
        .and_then(|t| chrono::DateTime::parse_from_rfc3339(t).ok())
        .map(|t| t.timestamp())
}

// ── Collected samples ──────────────────────────────────────────────────────

/// A metric over the window. The average and peak cover every sample; the
/// kept values (thinned past MAX_SAMPLES) are only used for the percentile.
#[derive(Debug, Default, Clone)]
struct Series {
    kept: Vec<f32>,
    count: u64,
    sum: f64,
    max: Option<f32>,
    /// One value is kept every `stride` samples, so each kept value stands
    /// for the same number of samples and the percentile is not weighted
    /// toward recent values after thinning. 0 means 1.
    stride: u32,
    /// Samples since the last kept one.
    skip: u32,
}

#[derive(Debug, Serialize, PartialEq, Clone, Copy)]
pub struct Stat {
    pub avg: f64,
    pub p95: f64,
    pub max: f64,
}

/// One decimal, computed in f64 so the JSON shows 9.8 rather than 9.800000190734863.
fn round1(v: f32) -> f64 {
    (v as f64 * 10.0).round() / 10.0
}

impl Series {
    fn push(&mut self, v: f32) {
        if !v.is_finite() {
            return;
        }
        self.count += 1;
        self.sum += v as f64;
        self.max = Some(self.max.map_or(v, |m| m.max(v)));
        self.keep(v, 1);
    }

    /// Feed `weight` samples of value `v` to the kept values, one kept every
    /// `stride` samples. Count, sum and peak are tracked by the caller.
    fn keep(&mut self, v: f32, weight: u32) {
        for _ in 0..weight {
            if self.skip == 0 {
                if self.kept.len() >= MAX_SAMPLES {
                    self.thin();
                }
                self.kept.push(v);
            }
            self.skip = (self.skip + 1) % self.stride.max(1);
        }
    }

    /// Keep every other value and double the stride, so the kept values
    /// still sample the whole window evenly.
    fn thin(&mut self) {
        self.kept = self.kept.iter().copied().step_by(2).collect();
        self.stride = self.stride.max(1) * 2;
    }

    /// Append a later series (used to put back a window whose send failed).
    fn extend(&mut self, newer: Series) {
        self.count += newer.count;
        self.sum += newer.sum;
        self.max = match (self.max, newer.max) {
            (Some(a), Some(b)) => Some(a.max(b)),
            (a, b) => a.or(b),
        };
        // Each newer kept value stands for `stride` samples; feed them in
        // with that weight so merged windows keep an even sample.
        let weight = newer.stride.max(1);
        for v in newer.kept {
            self.keep(v, weight);
        }
    }

    fn stat(&self) -> Option<Stat> {
        if self.count == 0 || self.kept.is_empty() {
            return None;
        }
        let mut v = self.kept.clone();
        v.sort_by(|a, b| a.total_cmp(b));
        let idx = ((v.len() as f32 * 0.95).ceil() as usize).clamp(1, v.len()) - 1;
        Some(Stat {
            avg: round1((self.sum / self.count as f64) as f32),
            p95: round1(v[idx]),
            max: round1(self.max.unwrap_or(0.0)),
        })
    }
}

/// The hardware sensors at one point in time (`crate::sensors`).
#[derive(Debug, Default, Clone)]
pub struct SensorPoint {
    /// Hottest temperature per kind of part (`cpu`, `storage`, `board`...).
    pub hottest: BTreeMap<String, f32>,
    /// The slowest fan that is spinning (stopped headers are often unused).
    pub slowest_fan_rpm: Option<f32>,
    /// A reading was past its warning limit (or a fan stopped).
    pub warn: bool,
    /// A reading was past its critical limit.
    pub crit: bool,
    /// Under-voltage now (a voltage's low-critical alarm or the Pi flag).
    pub under_voltage: bool,
    /// Driver names (`coretemp`, `nvme`, `cpu_thermal`): no ids or serials.
    pub chips: Vec<String>,
    /// `lm-sensors`, `lm-sensors-container` or `sysfs`.
    pub source: String,
}

impl SensorPoint {
    pub fn from_report(r: &crate::sensors::SensorsReport) -> Option<SensorPoint> {
        use crate::sensors::{Kind, Status};
        if r.chips.is_empty() {
            return None;
        }
        let mut p = SensorPoint {
            source: r.source.clone(),
            under_voltage: r.throttling.as_ref().is_some_and(|t| t.under_voltage_now),
            ..Default::default()
        };
        for chip in &r.chips {
            if is_word(&chip.name, 32) && !p.chips.contains(&chip.name) {
                p.chips.push(chip.name.clone());
            }
            let cat = serde_json::to_value(chip.category)
                .ok()
                .and_then(|v| v.as_str().map(str::to_string))
                .unwrap_or_else(|| "other".into());
            for reading in &chip.readings {
                match reading.status {
                    Status::Crit => p.crit = true,
                    Status::Warn => p.warn = true,
                    Status::Ok => {}
                }
                // Only a low-critical alarm is under-voltage; crit/emergency
                // alarms on a voltage are over-voltage.
                if reading.kind == Kind::Voltage
                    && reading.alarms.iter().any(|a| a == "lcrit_alarm")
                {
                    p.under_voltage = true;
                }
                let Some(v) = reading.value else { continue };
                match reading.kind {
                    Kind::Temperature => {
                        let e = p.hottest.entry(cat.clone()).or_insert(v as f32);
                        *e = e.max(v as f32);
                    }
                    Kind::Fan if v > 0.0 => {
                        p.slowest_fan_rpm =
                            Some(p.slowest_fan_rpm.map_or(v as f32, |m| m.min(v as f32)));
                    }
                    _ => {}
                }
            }
        }
        p.chips.sort();
        Some(p)
    }
}

/// Everything the sensors told over the window.
#[derive(Debug, Default, Clone)]
struct SensorWindow {
    samples: u32,
    hottest: BTreeMap<String, Series>,
    fan: Series,
    fan_min: Option<f32>,
    warn: u32,
    crit: u32,
    under_voltage: u32,
    chips: std::collections::BTreeSet<String>,
    source: Option<String>,
}

impl SensorWindow {
    fn add(&mut self, p: &SensorPoint) {
        self.samples += 1;
        for (k, v) in &p.hottest {
            self.hottest.entry(k.clone()).or_default().push(*v);
        }
        if let Some(f) = p.slowest_fan_rpm {
            self.fan.push(f);
            self.fan_min = Some(self.fan_min.map_or(f, |m| m.min(f)));
        }
        self.warn += (p.warn && !p.crit) as u32;
        self.crit += p.crit as u32;
        self.under_voltage += p.under_voltage as u32;
        self.chips.extend(p.chips.iter().cloned());
        self.source = Some(p.source.clone());
    }

    fn extend(&mut self, newer: SensorWindow) {
        if newer.samples == 0 {
            return;
        }
        self.samples += newer.samples;
        for (k, v) in newer.hottest {
            self.hottest.entry(k).or_default().extend(v);
        }
        self.fan.extend(newer.fan);
        self.fan_min = match (self.fan_min, newer.fan_min) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (a, b) => a.or(b),
        };
        self.warn += newer.warn;
        self.crit += newer.crit;
        self.under_voltage += newer.under_voltage;
        self.chips.extend(newer.chips);
        self.source = newer.source.or(self.source.take());
    }

    fn json(&self) -> Value {
        if self.samples == 0 {
            return Value::Null;
        }
        // One decimal, but a share above zero never rounds down to 0.
        let pct = |n: u32| match n {
            0 => 0.0,
            _ => ((n as f64 / self.samples as f64 * 1000.0).round() / 10.0).max(0.1),
        };
        let hottest: BTreeMap<&String, Value> = self
            .hottest
            .iter()
            .map(|(k, s)| (k, stat_json(s)))
            .collect();
        json!({
            "source": self.source,
            "chips": self.chips,
            "samples": self.samples,
            "temperature_c": hottest,
            "slowest_fan_rpm": stat_json(&self.fan),
            "slowest_fan_rpm_min": self.fan_min.map(round1),
            "warn_percent": pct(self.warn),
            "crit_percent": pct(self.crit),
            "under_voltage_percent": pct(self.under_voltage),
        })
    }
}

/// One point in time.
#[derive(Debug, Default, Clone)]
pub struct Sample {
    pub at: i64,
    pub cpu_percent: f32,
    pub memory_percent: f32,
    pub load_1m: f32,
    pub temperature_c: Option<f32>,
    pub disk_percent: f32,
    pub sensors: Option<SensorPoint>,
    /// (app id, CPU percent of the whole host, memory MB)
    pub apps: Vec<(String, f32, f32)>,
    pub messages_per_minute: f64,
    pub messages_by_decoder: BTreeMap<String, f64>,
    pub messages_by_type: BTreeMap<String, f64>,
}

#[derive(Debug, Default, Clone)]
struct AppSeries {
    cpu: Series,
    memory_mb: Series,
    seen: u32,
}

/// Everything sampled since the last report.
#[derive(Debug, Default, Clone)]
pub struct Window {
    started: Option<i64>,
    last_sample: i64,
    samples: u32,
    cpu: Series,
    memory: Series,
    load: Series,
    temperature: Series,
    sensors: SensorWindow,
    disk_percent: f32,
    apps: BTreeMap<String, AppSeries>,
    messages: Series,
    by_decoder: BTreeMap<String, f64>,
    by_type: BTreeMap<String, f64>,
}

impl Window {
    pub fn add(&mut self, s: &Sample) {
        self.started.get_or_insert(s.at);
        self.last_sample = s.at;
        self.samples += 1;
        self.cpu.push(s.cpu_percent);
        self.memory.push(s.memory_percent);
        self.load.push(s.load_1m);
        if let Some(t) = s.temperature_c {
            self.temperature.push(t);
        }
        if let Some(p) = &s.sensors {
            self.sensors.add(p);
        }
        self.disk_percent = s.disk_percent;
        for (id, cpu, mem) in &s.apps {
            let a = self.apps.entry(id.clone()).or_default();
            a.cpu.push(*cpu);
            a.memory_mb.push(*mem);
            a.seen += 1;
        }
        self.messages.push(s.messages_per_minute as f32);
        for (k, v) in &s.messages_by_decoder {
            *self.by_decoder.entry(k.clone()).or_default() += v;
        }
        for (k, v) in &s.messages_by_type {
            *self.by_type.entry(k.clone()).or_default() += v;
        }
    }

    /// Append a later window (used to put back a window whose send failed).
    fn extend(&mut self, newer: Window) {
        if newer.samples == 0 {
            return;
        }
        if self.samples == 0 {
            *self = newer;
            return;
        }
        self.last_sample = newer.last_sample;
        self.samples += newer.samples;
        self.cpu.extend(newer.cpu);
        self.memory.extend(newer.memory);
        self.load.extend(newer.load);
        self.temperature.extend(newer.temperature);
        self.sensors.extend(newer.sensors);
        self.disk_percent = newer.disk_percent;
        for (id, a) in newer.apps {
            let mine = self.apps.entry(id).or_default();
            mine.cpu.extend(a.cpu);
            mine.memory_mb.extend(a.memory_mb);
            mine.seen += a.seen;
        }
        self.messages.extend(newer.messages);
        for (k, v) in newer.by_decoder {
            *self.by_decoder.entry(k).or_default() += v;
        }
        for (k, v) in newer.by_type {
            *self.by_type.entry(k).or_default() += v;
        }
    }

    fn avg_rate(&self, sum: f64) -> f64 {
        if self.samples == 0 {
            return 0.0;
        }
        (sum / self.samples as f64 * 10.0).round() / 10.0
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct LastResult {
    pub at: String,
    pub ok: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub status: Option<u16>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

#[derive(Default)]
struct Runtime {
    window: Window,
    last_result: Option<LastResult>,
    retry_at: Option<i64>,
    /// Bumped whenever profiling is turned on or off or reset. Samples and
    /// sends that started under an older generation are dropped.
    generation: u64,
}

impl Runtime {
    /// Drop everything collected and start a new generation.
    fn reset(&mut self) {
        let generation = self.generation + 1;
        *self = Runtime {
            generation,
            ..Default::default()
        };
    }
}

/// Serializes every change to the stored profiling settings.
static SETTINGS_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// Held for the whole of a send. Turning profiling off, changing it and
/// deleting sent reports wait for an in-flight send to finish, so a report
/// taken before the change is never sent after it (or after its profile was
/// deleted). Always taken before `SETTINGS_LOCK`.
static SEND_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// Lock for changing the settings: waits for an in-flight send first.
async fn lock_for_change() -> (
    tokio::sync::MutexGuard<'static, ()>,
    tokio::sync::MutexGuard<'static, ()>,
) {
    let send = SEND_LOCK.lock().await;
    let settings = SETTINGS_LOCK.lock().await;
    (send, settings)
}

/// Add a sample unless profiling was turned off or reset while it was taken.
fn add_sample(generation: u64, sample: &Sample) {
    let mut rt = runtime();
    if rt.generation == generation {
        rt.window.add(sample);
    }
}

static RUNTIME: LazyLock<Mutex<Runtime>> = LazyLock::new(|| Mutex::new(Runtime::default()));

fn runtime() -> std::sync::MutexGuard<'static, Runtime> {
    RUNTIME.lock().unwrap_or_else(|e| e.into_inner())
}

/// App ids that may be named in a report: catalog apps and the OS's own.
async fn known_app_ids() -> Vec<String> {
    let mut ids: Vec<String> = crate::handlers::apps::load_catalog()
        .await
        .into_iter()
        .map(|a| a.id)
        .collect();
    ids.extend(SYSTEM_APPS.iter().map(|s| s.to_string()));
    ids
}

/// Take one sample of the device.
async fn collect(state: &AppState) -> Sample {
    let mut s = Sample {
        at: now(),
        ..Default::default()
    };
    if let Ok(stats) = state.system.get_stats() {
        s.cpu_percent = stats.cpu_usage;
        s.memory_percent = stats.memory_percent;
        s.load_1m = stats.load_average[0] as f32;
        s.temperature_c = stats.temperature;
        s.disk_percent = stats.disk_percent;
    }
    s.sensors = crate::sensors::read(state)
        .await
        .ok()
        .and_then(|r| SensorPoint::from_report(&r));
    let known = known_app_ids().await;
    if let Ok(containers) = state.docker.container_stats().await {
        for c in containers {
            let Some(id) = c.name.trim_start_matches('/').strip_prefix("airwaves-") else {
                continue;
            };
            if !known.iter().any(|k| k == id) {
                continue;
            }
            s.apps.push((
                id.to_string(),
                c.cpu_percent as f32,
                (c.memory_used as f64 / 1_048_576.0) as f32,
            ));
        }
    }
    let rate = crate::message_stats::snapshot(5, 5).per_minute;
    s.messages_per_minute = rate.total;
    s.messages_by_decoder = rate
        .by_decoder
        .into_iter()
        .filter(|(k, _)| known.iter().any(|id| id == k))
        .collect();
    s.messages_by_type = rate
        .by_type
        .into_iter()
        .filter(|(k, _)| is_word(k, 24))
        .collect();
    s
}

fn is_word(s: &str, max: usize) -> bool {
    !s.is_empty()
        && s.len() <= max
        && s.chars()
            .all(|c| c.is_ascii_alphanumeric() || "._+-".contains(c))
}

// ── The report ─────────────────────────────────────────────────────────────

/// Read a host file (HOST_ROOT prefix when running in a container).
fn host_file(path: &str) -> Option<String> {
    let root = std::env::var("HOST_ROOT").unwrap_or_default();
    std::fs::read_to_string(format!("{root}{path}"))
        .or_else(|_| std::fs::read_to_string(path))
        .ok()
}

fn cpu_max_mhz() -> Option<u32> {
    host_file("/sys/devices/system/cpu/cpu0/cpufreq/cpuinfo_max_freq")
        .and_then(|s| s.trim().parse::<u64>().ok())
        .map(|khz| (khz / 1000) as u32)
        .filter(|m| *m > 0)
}

/// Raspberry Pi firmware flags since boot (`vcgencmd get_throttled`).
pub fn throttle_flags(raw: &str) -> Option<Value> {
    let raw = raw.trim().trim_start_matches("0x");
    let v = u32::from_str_radix(raw, 16).ok()?;
    Some(json!({
        "under_voltage": v & (1 << 16) != 0,
        "frequency_capped": v & (1 << 17) != 0,
        "throttled": v & (1 << 18) != 0,
        "soft_temperature_limit": v & (1 << 19) != 0,
    }))
}

fn throttling() -> Option<Value> {
    host_file("/sys/devices/platform/soc/soc:firmware/get_throttled")
        .and_then(|s| throttle_flags(&s))
}

fn clip(s: &str, max: usize) -> String {
    s.trim().chars().take(max).collect()
}

fn sdr_type(t: &crate::domain::SdrType) -> String {
    serde_json::to_value(t)
        .ok()
        .and_then(|v| v.as_str().map(String::from))
        .unwrap_or_else(|| "unknown".into())
}

fn stat_json(s: &Series) -> Value {
    s.stat().map(|s| json!(s)).unwrap_or(Value::Null)
}

/// Inputs to the report that do not come from the samples.
pub struct Facts {
    pub info: Option<crate::domain::SystemInfo>,
    pub memory_total: u64,
    pub disk_total: u64,
    pub cpu_max_mhz: Option<u32>,
    pub throttling: Option<Value>,
    pub sdrs: Vec<crate::domain::SdrDevice>,
    /// app id -> version (image tag)
    pub versions: BTreeMap<String, String>,
    pub known_apps: Vec<String>,
}

/// The report body. Only the fields listed here are ever sent.
pub fn build_report(settings: &ProfilingSettings, w: &Window, f: &Facts, now: i64) -> Value {
    let info = f.info.as_ref();
    let text = |pick: fn(&crate::domain::SystemInfo) -> &str, max: usize| {
        info.map(|i| clip(pick(i), max))
            .filter(|s| !s.is_empty() && s != "unknown" && s != "Unknown")
    };
    let known = |id: &str| f.known_apps.iter().any(|k| k == id);

    let sdrs: Vec<Value> = f
        .sdrs
        .iter()
        .take(16)
        .map(|d| {
            json!({
                "type": sdr_type(&d.device_type),
                "name": clip(&d.name, 60),
                "usb_id": format!("{:04x}:{:04x}", d.vendor_id, d.product_id),
                "app": d.assigned_to.as_deref().filter(|a| known(a)),
            })
        })
        .collect();

    let apps: Vec<Value> = w
        .apps
        .iter()
        .take(32)
        .map(|(id, a)| {
            let running = if w.samples > 0 {
                (a.seen as f64 / w.samples as f64 * 100.0)
                    .min(100.0)
                    .round()
            } else {
                0.0
            };
            json!({
                "id": id,
                "version": f.versions.get(id),
                "running_percent": running,
                "cpu_percent": stat_json(&a.cpu),
                "memory_mb": stat_json(&a.memory_mb),
                "messages_per_minute": w.by_decoder.get(id).map(|s| w.avg_rate(*s)),
                "sdrs": f.sdrs.iter().filter(|d| d.assigned_to.as_deref() == Some(id)).count(),
            })
        })
        .collect();

    let modes: BTreeMap<&String, f64> = w
        .by_type
        .iter()
        .take(16)
        .map(|(k, v)| (k, w.avg_rate(*v)))
        .collect();

    let gb = |b: u64| ((b as f64 / 1e9) * 10.0).round() / 10.0;
    json!({
        "schema": SCHEMA,
        "profile_id": settings.profile_id,
        "agent_version": env!("CARGO_PKG_VERSION"),
        "os_version": text(|i| &i.airwaves_version, 20),
        "board": text(|i| &i.airwaves_board, 40),
        "model": text(|i| &i.model, 120),
        "os": text(|i| &i.os, 80),
        "kernel": text(|i| &i.kernel, 60),
        "arch": text(|i| &i.architecture, 16),
        "cpu": {
            "model": text(|i| &i.cpu_model, 80),
            "cores": info.map(|i| i.cpu_cores),
            "max_mhz": f.cpu_max_mhz,
        },
        "memory_total_mb": f.memory_total / 1_048_576,
        "disk_total_gb": gb(f.disk_total),
        "uptime_hours": info.map(|i| i.uptime / 3600),
        "interval_hours": settings.interval_hours,
        "period": {
            "start": w.started.map(rfc3339),
            "end": rfc3339(if w.samples > 0 { w.last_sample } else { now }),
            "samples": w.samples,
            "sample_seconds": sample_seconds(settings.interval_hours),
        },
        "load": {
            "cpu_percent": stat_json(&w.cpu),
            "memory_percent": stat_json(&w.memory),
            "load_1m": stat_json(&w.load),
            "temperature_c": stat_json(&w.temperature),
            "disk_percent": round1(w.disk_percent),
        },
        "throttling": f.throttling,
        "sensors": w.sensors.json(),
        "sdrs": sdrs,
        "apps": apps,
        "messages_per_minute": stat_json(&w.messages),
        "modes": modes,
    })
}

async fn facts(state: &AppState) -> Facts {
    let config = state.config.read_config().await.ok();
    let known_apps = known_app_ids().await;
    let mut versions = BTreeMap::new();
    if let Some(c) = &config {
        for id in crate::handlers::apps::recorded_app_ids(c) {
            if let Some((image, _)) = crate::handlers::apps::recorded_app_image(c, &id) {
                let tag = crate::auto_update::image_tag(&image).unwrap_or_else(|| "digest".into());
                if is_word(&tag, 40) {
                    versions.insert(id, tag);
                }
            }
        }
    }
    for id in SYSTEM_APPS {
        versions.insert(id.to_string(), env!("CARGO_PKG_VERSION").to_string());
    }
    let stats = state.system.get_stats().ok();
    Facts {
        info: state.system.get_info().ok(),
        memory_total: stats.as_ref().map(|s| s.memory_total).unwrap_or(0),
        disk_total: stats.as_ref().map(|s| s.disk_total).unwrap_or(0),
        cpu_max_mhz: cpu_max_mhz(),
        throttling: throttling(),
        sdrs: state.hardware.list_sdr_devices().unwrap_or_default(),
        versions,
        known_apps,
    }
}

async fn current_report(state: &AppState, settings: &ProfilingSettings) -> Value {
    let mut window = runtime().window.clone();
    if window.samples == 0 {
        // Nothing collected yet: show what one sample looks like.
        window.add(&collect(state).await);
    }
    build_report(settings, &window, &facts(state).await, now())
}

// ── Sending ────────────────────────────────────────────────────────────────

fn report_url() -> String {
    format!("{}{REPORT_PATH}", crate::airframes::api_base())
}

/// Take the window being reported, but only if profiling has not been
/// turned off or reset since `expected` was read with the settings; samples
/// taken during the send start a new window.
fn take_window(expected: u64) -> Option<Window> {
    let mut rt = runtime();
    (rt.generation == expected).then(|| std::mem::take(&mut rt.window))
}

/// The settings a send uses: the current ones, as long as profiling is still
/// on with the profile id the send was scheduled for.
fn settings_for_send(
    scheduled: &ProfilingSettings,
    current: ProfilingSettings,
) -> Option<ProfilingSettings> {
    (current.enabled && current.profile_id.is_some() && current.profile_id == scheduled.profile_id)
        .then_some(current)
}

/// Send one report. `None` when profiling was turned off or reset after
/// `generation` and `settings` were read, so nothing is sent.
async fn send(
    state: &AppState,
    generation: u64,
    settings: ProfilingSettings,
) -> Option<LastResult> {
    let _sending = SEND_LOCK.lock().await;
    // Read the settings again under the send lock: a change that finished
    // while this send waited (turned off, deleted, or "attach to my linked
    // device" turned off) must apply to it. No change can land after this
    // until the send is done.
    let settings = {
        let _guard = SETTINGS_LOCK.lock().await;
        let fresh = load_settings(state).await.ok()?;
        settings_for_send(&settings, fresh)?
    };
    let window = take_window(generation)?;
    let body = build_report(&settings, &window, &facts(state).await, now());
    let mut req = crate::airframes::http().post(report_url()).json(&body);
    if settings.attach_device {
        if let Some(token) = crate::netinstall::device_token().await {
            req = req.bearer_auth(token);
        }
    }
    let at = rfc3339(now());
    let result = match req.send().await {
        Ok(r) if r.status().is_success() => LastResult {
            at: at.clone(),
            ok: true,
            status: Some(r.status().as_u16()),
            error: None,
        },
        Ok(r) => {
            let status = r.status().as_u16();
            let text = r.text().await.unwrap_or_default();
            let msg = serde_json::from_str::<Value>(&text)
                .ok()
                .and_then(|v| v.get("message").and_then(|m| m.as_str()).map(String::from))
                .unwrap_or_else(|| format!("HTTP {status}"));
            LastResult {
                at: at.clone(),
                ok: false,
                status: Some(status),
                error: Some(clip(&msg, 200)),
            }
        }
        Err(e) => LastResult {
            at: at.clone(),
            ok: false,
            status: None,
            error: Some(if e.is_timeout() {
                "The profiling service did not answer in time".into()
            } else {
                "The profiling service could not be reached".into()
            }),
        },
    };
    let current = {
        let mut rt = runtime();
        let current = rt.generation == generation;
        if current {
            if result.ok {
                rt.retry_at = None;
            } else {
                // Put the reported samples back in front of the newer ones.
                let newer = std::mem::take(&mut rt.window);
                let mut restored = window.clone();
                restored.extend(newer);
                rt.window = restored;
                rt.retry_at = Some(now() + RETRY_SECS);
            }
            rt.last_result = Some(result.clone());
        }
        current
    };
    if result.ok && current {
        // Only record the send time, and only if profiling is still on with
        // the same profile id; never write back the settings read earlier.
        let _guard = SETTINGS_LOCK.lock().await;
        let still_on = runtime().generation == generation;
        match load_settings(state).await {
            Ok(mut now_settings)
                if still_on
                    && now_settings.enabled
                    && now_settings.profile_id == settings.profile_id =>
            {
                now_settings.last_sent_at = Some(at);
                if let Err(e) = save_settings(state, &now_settings).await {
                    tracing::warn!("Profiling: could not save the send time: {e}");
                }
            }
            Ok(_) => {}
            Err(e) => tracing::warn!("Profiling: could not read settings: {e}"),
        }
        tracing::info!("Profiling: report sent ({} samples)", window.samples);
    } else {
        tracing::warn!("Profiling: report not sent: {:?}", result.error);
    }
    Some(result)
}

/// When the next report is due (Unix seconds).
pub fn next_due(settings: &ProfilingSettings) -> Option<i64> {
    if !settings.enabled {
        return None;
    }
    let interval = settings.interval_hours as i64 * 3600;
    match parse_time(&settings.last_sent_at) {
        Some(last) => Some(last + interval),
        None => parse_time(&settings.enabled_at).map(|on| on + interval.min(FIRST_REPORT_SECS)),
    }
}

/// Samples in the background and sends reports when due.
pub fn spawn(state: AppState) {
    tokio::spawn(async move {
        loop {
            tokio::time::sleep(TICK).await;
            // Read the generation and the settings together, so a toggle
            // cannot land between them.
            let (generation, settings) = {
                let _guard = SETTINGS_LOCK.lock().await;
                let generation = runtime().generation;
                let Ok(settings) = load_settings(&state).await else {
                    continue;
                };
                (generation, settings)
            };
            if !settings.enabled {
                continue;
            }
            let t = now();
            let last = runtime().window.last_sample;
            if t - last >= sample_seconds(settings.interval_hours) - 5 {
                let sample = collect(&state).await;
                add_sample(generation, &sample);
            }
            let (samples, retry_at) = {
                let rt = runtime();
                (rt.window.samples, rt.retry_at)
            };
            let due = next_due(&settings).is_some_and(|d| t >= d);
            if due && samples >= MIN_SAMPLES && retry_at.is_none_or(|r| t >= r) {
                send(&state, generation, settings).await;
            }
        }
    });
}

// ── Routes ─────────────────────────────────────────────────────────────────

#[derive(Serialize)]
pub struct ProfilingStatus {
    #[serde(flatten)]
    pub settings: ProfilingSettings,
    pub intervals: Vec<u32>,
    /// Where reports go.
    pub endpoint: String,
    /// A device token exists (the device is linked to an account).
    pub linked: bool,
    pub collecting_since: Option<String>,
    pub samples: u32,
    pub sample_seconds: i64,
    pub next_report_at: Option<String>,
    pub last_result: Option<LastResult>,
}

async fn status_of(state: &AppState) -> Result<ProfilingStatus, AppError> {
    let settings = load_settings(state).await?;
    let (started, samples, last_result, retry_at) = {
        let rt = runtime();
        (
            rt.window.started,
            rt.window.samples,
            rt.last_result.clone(),
            rt.retry_at,
        )
    };
    let next = next_due(&settings).map(|d| d.max(retry_at.unwrap_or(0)).max(now()));
    Ok(ProfilingStatus {
        sample_seconds: sample_seconds(settings.interval_hours),
        next_report_at: next.map(rfc3339),
        settings,
        intervals: INTERVALS.to_vec(),
        endpoint: report_url(),
        linked: crate::netinstall::device_token().await.is_some(),
        collecting_since: started.map(rfc3339),
        samples,
        last_result,
    })
}

pub async fn get_status(State(state): State<AppState>) -> Result<Json<ProfilingStatus>, AppError> {
    Ok(Json(status_of(&state).await?))
}

#[derive(Deserialize)]
pub struct UpdateRequest {
    pub enabled: Option<bool>,
    pub interval_hours: Option<u32>,
    pub attach_device: Option<bool>,
}

pub async fn put_settings(
    State(state): State<AppState>,
    Json(req): Json<UpdateRequest>,
) -> Result<Json<ProfilingStatus>, AppError> {
    let guard = lock_for_change().await;
    let mut s = load_settings(&state).await?;
    if let Some(h) = req.interval_hours {
        if !INTERVALS.contains(&h) {
            return Err(AppError::BadRequest(format!(
                "interval_hours must be one of {INTERVALS:?}"
            )));
        }
        s.interval_hours = h;
    }
    if let Some(a) = req.attach_device {
        s.attach_device = a;
    }
    match req.enabled {
        Some(true) if !s.enabled => {
            s.enabled = true;
            s.enabled_at = Some(rfc3339(now()));
            s.last_sent_at = None;
            if s.profile_id.is_none() {
                s.profile_id = Some(uuid::Uuid::new_v4().to_string());
            }
            runtime().reset();
        }
        Some(false) if s.enabled => {
            // Stop at once and drop what was collected; the profile id stays
            // so the reports already sent can still be deleted.
            s.enabled = false;
            s.enabled_at = None;
            runtime().reset();
        }
        _ => {}
    }
    save_settings(&state, &s).await?;
    drop(guard);
    Ok(Json(status_of(&state).await?))
}

pub async fn get_preview(State(state): State<AppState>) -> Result<Json<Value>, AppError> {
    let mut settings = load_settings(&state).await?;
    if settings.profile_id.is_none() {
        // Shown as it would be sent; a real id is made when turned on.
        settings.profile_id = Some("00000000-0000-4000-8000-000000000000".into());
    }
    Ok(Json(current_report(&state, &settings).await))
}

pub async fn send_now(State(state): State<AppState>) -> Result<Json<Value>, AppError> {
    let guard = SETTINGS_LOCK.lock().await;
    let generation = runtime().generation;
    let settings = load_settings(&state).await;
    drop(guard);
    let settings = settings?;
    if !settings.enabled {
        return Err(AppError::BadRequest("Hardware profiling is off".into()));
    }
    if runtime().window.samples == 0 {
        let sample = collect(&state).await;
        add_sample(generation, &sample);
    }
    let Some(result) = send(&state, generation, settings).await else {
        return Err(AppError::BadRequest(
            "Hardware profiling was turned off".into(),
        ));
    };
    Ok(Json(
        json!({ "result": result, "status": status_of(&state).await? }),
    ))
}

/// Delete the reports sent with this profile id and start a new one.
pub async fn forget(State(state): State<AppState>) -> Result<Json<Value>, AppError> {
    let guard = lock_for_change().await;
    let mut s = load_settings(&state).await?;
    let mut deleted: Option<u64> = None;
    if let Some(id) = &s.profile_id {
        let resp = crate::airframes::http()
            .delete(format!(
                "{}/hardware-profiles/{id}",
                crate::airframes::api_base()
            ))
            .send()
            .await
            .map_err(|_| AppError::Internal("The profiling service could not be reached".into()))?;
        if !resp.status().is_success() {
            return Err(AppError::Internal(format!(
                "The profiling service answered HTTP {}",
                resp.status().as_u16()
            )));
        }
        deleted = resp
            .json::<Value>()
            .await
            .ok()
            .and_then(|v| v.get("deleted").and_then(|d| d.as_u64()));
    }
    s.profile_id = s.enabled.then(|| uuid::Uuid::new_v4().to_string());
    s.last_sent_at = None;
    if s.enabled {
        s.enabled_at = Some(rfc3339(now()));
    }
    runtime().reset();
    save_settings(&state, &s).await?;
    drop(guard);
    Ok(Json(
        json!({ "deleted": deleted.unwrap_or(0), "status": status_of(&state).await? }),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::{SdrDevice, SdrType, SystemInfo};

    #[test]
    fn a_send_uses_the_settings_current_when_it_starts() {
        let scheduled = ProfilingSettings {
            enabled: true,
            attach_device: true,
            profile_id: Some("p-1".into()),
            ..Default::default()
        };
        // "Attach to my linked device" turned off while the send waited.
        let detached = ProfilingSettings {
            attach_device: false,
            ..scheduled.clone()
        };
        let used = settings_for_send(&scheduled, detached).expect("still on");
        assert!(!used.attach_device, "the device token must not be sent");
        // Turned off, or reports deleted (new profile id): nothing is sent.
        let off = ProfilingSettings {
            enabled: false,
            ..scheduled.clone()
        };
        assert!(settings_for_send(&scheduled, off).is_none());
        let forgotten = ProfilingSettings {
            profile_id: Some("p-2".into()),
            ..scheduled.clone()
        };
        assert!(settings_for_send(&scheduled, forgotten).is_none());
    }

    #[tokio::test]
    async fn turning_off_or_forgetting_waits_for_an_in_flight_send() {
        // A send in progress holds the send lock until its request is done.
        let sending = SEND_LOCK.lock().await;
        let change = tokio::spawn(async {
            let _guards = lock_for_change().await;
        });
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        assert!(!change.is_finished(), "a change must wait for the send");
        // The settings lock stays free meanwhile, so the scheduler and
        // send_now can still read the settings.
        drop(
            SETTINGS_LOCK
                .try_lock()
                .expect("settings lock free during a send"),
        );
        drop(sending);
        tokio::time::timeout(std::time::Duration::from_secs(1), change)
            .await
            .expect("the change goes ahead once the send is done")
            .unwrap();
    }

    fn info() -> SystemInfo {
        SystemInfo {
            hostname: "kitchen-pi".into(),
            device_id: "d-123".into(),
            os: "Debian GNU/Linux 13 (trixie)".into(),
            os_codename: "trixie".into(),
            architecture: "aarch64".into(),
            kernel: "6.12.20".into(),
            uptime: 7200,
            model: "Raspberry Pi 4 Model B Rev 1.4".into(),
            cpu_model: "Cortex-A72".into(),
            cpu_cores: 4,
            airwaves_version: "1.0.47".into(),
            airwaves_codename: "".into(),
            airwaves_build_date: "".into(),
            airwaves_board: "rpi4b".into(),
        }
    }

    fn sdr(serial: &str, app: Option<&str>) -> SdrDevice {
        SdrDevice {
            id: format!("0bda:2838-{serial}"),
            name: "RTL-SDR Blog V4".into(),
            device_type: SdrType::RtlSdr,
            vendor_id: 0x0bda,
            product_id: 0x2838,
            serial: Some(serial.into()),
            status: "in_use".into(),
            assigned_to: app.map(String::from),
            configured_name: Some("Roof antenna".into()),
            configured_serial: Some(serial.into()),
            usb_port: None,
            model: None,
        }
    }

    fn facts() -> Facts {
        Facts {
            info: Some(info()),
            memory_total: 4 * 1024 * 1024 * 1024,
            disk_total: 32_000_000_000,
            cpu_max_mhz: Some(1800),
            throttling: throttle_flags("0x50000"),
            sdrs: vec![
                sdr("00000101", Some("xng")),
                sdr("00000102", Some("my-secret-app")),
            ],
            versions: [("xng".to_string(), "0.30.0".to_string())].into(),
            known_apps: vec!["xng".into(), "manager".into()],
        }
    }

    fn sample(at: i64, cpu: f32) -> Sample {
        Sample {
            at,
            cpu_percent: cpu,
            memory_percent: 40.0,
            load_1m: 1.0,
            temperature_c: Some(55.0),
            disk_percent: 20.0,
            sensors: None,
            apps: vec![("xng".into(), cpu / 2.0, 120.0)],
            messages_per_minute: 30.0,
            messages_by_decoder: [("xng".to_string(), 30.0)].into(),
            messages_by_type: [("acars".to_string(), 20.0), ("vdl2".to_string(), 10.0)].into(),
        }
    }

    fn settings() -> ProfilingSettings {
        ProfilingSettings {
            enabled: true,
            profile_id: Some("6f1c2b8e-0000-4000-8000-000000000001".into()),
            ..Default::default()
        }
    }

    #[test]
    fn stats_are_avg_p95_and_max() {
        let mut s = Series::default();
        for v in 1..=100 {
            s.push(v as f32);
        }
        assert_eq!(
            s.stat(),
            Some(Stat {
                avg: 50.5,
                p95: 95.0,
                max: 100.0
            })
        );
        assert_eq!(Series::default().stat(), None);
    }

    #[test]
    fn long_series_are_thinned_not_cut() {
        let mut s = Series::default();
        for v in 0..(MAX_SAMPLES * 3) {
            s.push(v as f32);
        }
        assert!(s.kept.len() <= MAX_SAMPLES);
        assert_eq!(s.kept[0], 0.0);
        assert_eq!(s.stat().unwrap().max, (MAX_SAMPLES * 3 - 1) as f64);
    }

    #[test]
    fn thinning_keeps_the_whole_window_average_and_peak() {
        let mut s = Series::default();
        s.push(0.0);
        s.push(99.0); // a lone peak at an odd index, dropped by thinning
        for _ in 2..MAX_SAMPLES {
            s.push(0.0);
        }
        for _ in 0..(MAX_SAMPLES / 2) {
            s.push(100.0);
        }
        let stat = s.stat().unwrap();
        assert_eq!(stat.max, 100.0);
        let n = (MAX_SAMPLES + MAX_SAMPLES / 2) as f64;
        let expected = ((99.0 + 100.0 * (MAX_SAMPLES / 2) as f64) / n * 10.0).round() / 10.0;
        assert_eq!(stat.avg, expected);

        let mut peak = Series::default();
        for i in 0..(MAX_SAMPLES * 2) {
            peak.push(if i == 1 { 500.0 } else { 1.0 });
        }
        assert_eq!(peak.stat().unwrap().max, 500.0);
    }

    #[test]
    fn thinning_does_not_weight_the_percentile_toward_recent_values() {
        let mut s = Series::default();
        for _ in 0..MAX_SAMPLES {
            s.push(0.0);
        }
        for _ in 0..40 {
            s.push(100.0);
        }
        // 40 of 1,140 samples are 100: the whole-window p95 is 0.
        assert_eq!(s.stat().unwrap().p95, 0.0);

        let mut ramp = Series::default();
        let n = MAX_SAMPLES * 5;
        for i in 0..n {
            ramp.push(i as f32);
        }
        let p95 = ramp.stat().unwrap().p95;
        let exact = (n as f64 * 0.95).ceil() - 1.0;
        assert!((p95 - exact).abs() <= 8.0, "p95 {p95} vs {exact}");
    }

    #[test]
    fn merging_many_small_windows_keeps_the_percentile_even() {
        let mut s = Series::default();
        for _ in 0..(MAX_SAMPLES + 1) {
            s.push(0.0);
        }
        for _ in 0..40 {
            let mut newer = Series::default();
            newer.push(100.0);
            s.extend(newer);
        }
        assert_eq!(s.count, (MAX_SAMPLES + 41) as u64);
        assert_eq!(s.stat().unwrap().p95, 0.0);
        assert_eq!(s.stat().unwrap().max, 100.0);
    }

    #[test]
    fn a_failed_window_goes_back_before_newer_samples() {
        let mut old = Window::default();
        old.add(&sample(1_800_000_000, 10.0));
        old.add(&sample(1_800_000_060, 20.0));
        let mut newer = Window::default();
        newer.add(&sample(1_800_000_120, 90.0));
        old.extend(newer);
        assert_eq!(old.samples, 3);
        assert_eq!(old.started, Some(1_800_000_000));
        assert_eq!(old.last_sample, 1_800_000_120);
        assert_eq!(old.cpu.stat().unwrap().avg, 40.0);
        assert_eq!(old.cpu.stat().unwrap().max, 90.0);
        assert_eq!(old.apps["xng"].seen, 3);
    }

    #[test]
    fn samples_from_an_old_generation_are_dropped() {
        let generation = runtime().generation;
        runtime().reset();
        add_sample(generation, &sample(1_800_000_000, 10.0));
        assert_eq!(runtime().window.samples, 0);
        let generation = runtime().generation;
        add_sample(generation, &sample(1_800_000_000, 10.0));
        assert_eq!(runtime().window.samples, 1);

        // Turned off during collection: a send read under the old generation
        // takes nothing and sends nothing.
        let before_off = runtime().generation;
        runtime().reset();
        let after_off = runtime().generation;
        add_sample(after_off, &sample(1_800_000_060, 10.0));
        assert!(take_window(before_off).is_none());
        assert_eq!(
            runtime().window.samples,
            1,
            "the current window is left alone"
        );
        let current = runtime().generation;
        assert_eq!(take_window(current).map(|w| w.samples), Some(1));
        runtime().reset();
    }

    #[test]
    fn report_has_the_load_apps_and_sdrs() {
        let mut w = Window::default();
        w.add(&sample(1_800_000_000, 20.0));
        w.add(&sample(1_800_000_120, 40.0));
        let r = build_report(&settings(), &w, &facts(), 1_800_000_200);
        assert_eq!(r["schema"], 1);
        assert_eq!(r["board"], "rpi4b");
        assert_eq!(r["cpu"]["cores"], 4);
        assert_eq!(r["cpu"]["max_mhz"], 1800);
        assert_eq!(r["memory_total_mb"], 4096);
        assert_eq!(r["load"]["cpu_percent"]["avg"], 30.0);
        assert_eq!(r["load"]["cpu_percent"]["max"], 40.0);
        assert_eq!(r["period"]["samples"], 2);
        assert_eq!(r["apps"][0]["id"], "xng");
        assert_eq!(r["apps"][0]["version"], "0.30.0");
        assert_eq!(r["apps"][0]["running_percent"], 100.0);
        assert_eq!(r["apps"][0]["messages_per_minute"], 30.0);
        assert_eq!(r["apps"][0]["sdrs"], 1);
        assert_eq!(r["modes"]["acars"], 20.0);
        assert_eq!(r["sdrs"][0]["usb_id"], "0bda:2838");
        assert_eq!(r["sdrs"][0]["app"], "xng");
        assert_eq!(r["throttling"]["under_voltage"], true);
        assert_eq!(r["throttling"]["throttled"], true);
        assert_eq!(r["throttling"]["frequency_capped"], false);
    }

    #[test]
    fn report_leaves_out_anything_identifying() {
        let mut w = Window::default();
        w.add(&sample(1_800_000_000, 20.0));
        let body = build_report(&settings(), &w, &facts(), 1_800_000_100).to_string();
        for secret in [
            "kitchen-pi",
            "d-123",
            "00000101",
            "00000102",
            "Roof antenna",
            "my-secret-app",
        ] {
            assert!(!body.contains(secret), "report contains {secret}: {body}");
        }
    }

    #[test]
    fn first_report_comes_within_an_hour_then_per_interval() {
        let mut s = settings();
        s.enabled_at = Some(rfc3339(1_800_000_000));
        assert_eq!(next_due(&s), Some(1_800_000_000 + 3600));
        s.interval_hours = 1;
        assert_eq!(next_due(&s), Some(1_800_000_000 + 3600));
        s.interval_hours = 168;
        s.last_sent_at = Some(rfc3339(1_800_000_000));
        assert_eq!(next_due(&s), Some(1_800_000_000 + 168 * 3600));
        s.enabled = false;
        assert_eq!(next_due(&s), None);
    }

    #[test]
    fn sampling_is_one_to_ten_minutes() {
        assert_eq!(sample_seconds(1), 60);
        assert_eq!(sample_seconds(24), 120);
        assert_eq!(sample_seconds(168), 600);
    }

    #[test]
    fn unknown_intervals_fall_back_to_daily() {
        let mut c: crate::domain::AirwavesConfig = serde_json::from_value(json!({
            "version": 1,
            "device": { "id": "x", "name": "x", "hostname": "x" },
            "station": { "latitude": 0.0, "longitude": 0.0, "altitude_m": 0, "operator": "" },
            "network": { "mode": "dhcp" },
            "services": { "gateway": { "enabled": true }, "manager": { "enabled": true } },
        }))
        .unwrap();
        assert_eq!(settings_from_config(&c), ProfilingSettings::default());
        c.preferences = json!({ "hardware_profiling": { "enabled": true, "interval_hours": 5 } });
        let s = settings_from_config(&c);
        assert!(s.enabled);
        assert_eq!(s.interval_hours, DEFAULT_INTERVAL_HOURS);
    }

    #[test]
    fn sensors_summary_in_report() {
        let lm = json!({
            "coretemp-isa-0000": {"Package id 0": {"temp1_input": 52.0, "temp1_max": 105.0, "temp1_crit": 105.0}},
            "nvme-pci-0100": {"Composite": {"temp1_input": 41.0, "temp1_max": 83.0, "temp1_crit": 85.0}},
            "it8613-isa-0a30": {"fan1": {"fan1_input": 1200.0}, "fan2": {"fan2_input": 0.0}}
        });
        let sys = std::env::temp_dir().join(format!("aw-prof-sensors-{}", std::process::id()));
        let report = crate::sensors::build(Some(("lm-sensors", lm)), &sys, None, true);
        let p = SensorPoint::from_report(&report).unwrap();
        assert_eq!(p.chips, vec!["coretemp", "it8613", "nvme"]);
        assert_eq!(p.slowest_fan_rpm, Some(1200.0), "stopped fan left out");
        let mut w = Window::default();
        let mut a = sample(1_000, 20.0);
        a.sensors = Some(p.clone());
        w.add(&a);
        let mut b = sample(1_120, 20.0);
        let mut hot = p.clone();
        hot.hottest.insert("cpu".into(), 99.0);
        hot.warn = true;
        b.sensors = Some(hot);
        w.add(&b);
        w.add(&sample(1_240, 20.0));
        let r = build_report(&settings(), &w, &facts(), 1_300);
        let sn = &r["sensors"];
        assert_eq!(sn["samples"], 2);
        assert_eq!(sn["temperature_c"]["cpu"]["max"], 99.0);
        assert_eq!(sn["temperature_c"]["storage"]["max"], 41.0);
        assert_eq!(sn["warn_percent"], 50.0);
        assert_eq!(sn["slowest_fan_rpm_min"], 1200.0);
        assert!(!r.to_string().contains("isa-0"), "no chip ids or addresses");
        assert!(
            build_report(&settings(), &Window::default(), &facts(), 1_300)["sensors"].is_null()
        );
    }
}
