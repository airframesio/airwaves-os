//! Device analytics for linked devices on plans that include them.
//!
//! When the device is linked to an Airframes account whose plan keeps device
//! analytics (`entitlements.analytics.historyDays > 0` from `GET
//! /devices/self`), the manager adds up every 5 minutes what it already
//! measures: decoded messages (total, by decoder app and by message type,
//! from `message_stats`), average signal level by decoder, CPU, memory, load,
//! temperature, disk, SDRs seen, apps running and app exits. The buckets go
//! to `POST /devices/self/stats` with the device token, so the owner sees
//! long history in the web app and Desktop/Mobile. Nothing that names an
//! aircraft, a vessel, a position or another aggregator's feed is sent.
//!
//! Without a link, on a plan without analytics, or with the switch off
//! (`preferences.device_analytics.upload = false`), nothing is sent and
//! nothing is queued. Buckets that could not be sent wait in memory (up to
//! two days) and go with the next send; Airframes skips buckets it already
//! has, so a retry never counts twice.
//!
//! Routes (under /api/v1/analytics):
//! - GET  /status   -> { linked, available, history_days, upload, queued, last_sent_at, last_error, sent }
//! - PUT  /settings { upload } -> status
//! - GET  /preview  -> the next bucket as it would be sent

use std::collections::{BTreeMap, HashMap, VecDeque};
use std::sync::{LazyLock, Mutex};
use std::time::Duration;

use axum::extract::State;
use axum::Json;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::error::AppError;
use crate::ports::{ConfigPort, DockerPort, HardwarePort, SystemPort};
use crate::AppState;

pub const BUCKET_SECS: i64 = 300;
const SAMPLE: Duration = Duration::from_secs(30);
/// Two days of 5-minute buckets.
const MAX_QUEUE: usize = 576;
/// Airframes takes at most 300 per request.
const MAX_SEND: usize = 288;
const PREF_KEY: &str = "device_analytics";
/// After a refusal for the plan, ask `GET /devices/self` again this often.
const PLAN_RECHECK_SECS: i64 = 3600;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Settings {
    #[serde(default = "yes")]
    pub upload: bool,
}

fn yes() -> bool {
    true
}

impl Default for Settings {
    fn default() -> Self {
        Self { upload: true }
    }
}

fn settings_of(config: &crate::domain::AirwavesConfig) -> Settings {
    config
        .preferences
        .get(PREF_KEY)
        .and_then(|v| serde_json::from_value(v.clone()).ok())
        .unwrap_or_default()
}

fn now() -> i64 {
    chrono::Utc::now().timestamp()
}

fn rfc3339(secs: i64) -> String {
    chrono::DateTime::from_timestamp(secs, 0)
        .unwrap_or_default()
        .to_rfc3339_opts(chrono::SecondsFormat::Secs, true)
}

fn round1(v: f64) -> f64 {
    (v * 10.0).round() / 10.0
}

fn is_key(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 40
        && s.chars()
            .all(|c| c.is_ascii_alphanumeric() || "._+-".contains(c))
}

/// One look at the device.
#[derive(Debug, Default, Clone, PartialEq)]
pub struct Sample {
    pub cpu: f64,
    pub memory: f64,
    pub load: f64,
    pub temperature: Option<f64>,
    pub disk: f64,
    pub sdrs: Option<u32>,
    pub apps_running: Option<u32>,
    pub apps_total: Option<u32>,
}

/// Samples of one 5-minute bucket.
#[derive(Debug, Default, Clone)]
pub struct Acc {
    /// Bucket start (Unix seconds).
    pub start: i64,
    n: u32,
    cpu_sum: f64,
    cpu_max: f64,
    memory_sum: f64,
    memory_max: f64,
    load_sum: f64,
    load_max: f64,
    temp_sum: f64,
    temp_n: u32,
    temp_max: Option<f64>,
    disk_max: f64,
    sdrs_min: Option<u32>,
    apps_running_min: Option<u32>,
    apps_total_max: Option<u32>,
    exits: u32,
}

fn min_opt(a: Option<u32>, b: Option<u32>) -> Option<u32> {
    match (a, b) {
        (Some(a), Some(b)) => Some(a.min(b)),
        (a, b) => a.or(b),
    }
}

impl Acc {
    pub fn new(start: i64) -> Self {
        Self {
            start,
            ..Default::default()
        }
    }

    pub fn add(&mut self, s: &Sample) {
        self.n += 1;
        self.cpu_sum += s.cpu;
        self.cpu_max = self.cpu_max.max(s.cpu);
        self.memory_sum += s.memory;
        self.memory_max = self.memory_max.max(s.memory);
        self.load_sum += s.load;
        self.load_max = self.load_max.max(s.load);
        if let Some(t) = s.temperature {
            self.temp_sum += t;
            self.temp_n += 1;
            self.temp_max = Some(self.temp_max.map_or(t, |m| m.max(t)));
        }
        self.disk_max = self.disk_max.max(s.disk);
        self.sdrs_min = min_opt(self.sdrs_min, s.sdrs);
        self.apps_running_min = min_opt(self.apps_running_min, s.apps_running);
        self.apps_total_max = match (self.apps_total_max, s.apps_total) {
            (Some(a), Some(b)) => Some(a.max(b)),
            (a, b) => a.or(b),
        };
    }

    /// The bucket as Airframes takes it, with the messages counted in it.
    pub fn to_json(
        &self,
        messages: &crate::message_stats::Counts,
        signal: &BTreeMap<String, f64>,
    ) -> Option<Value> {
        if self.n == 0 {
            return None;
        }
        let n = f64::from(self.n);
        let keys = |m: &BTreeMap<String, u64>| -> BTreeMap<String, u64> {
            m.iter()
                .filter(|(k, v)| is_key(k) && **v > 0)
                .take(24)
                .map(|(k, v)| (k.to_lowercase(), *v))
                .collect()
        };
        let mut b = json!({
            "t": rfc3339(self.start),
            "messages": messages.total,
            "by_decoder": keys(&messages.by_decoder),
            "by_type": keys(&messages.by_type),
            "cpu_avg": round1(self.cpu_sum / n),
            "cpu_max": round1(self.cpu_max),
            "memory_percent": round1(self.memory_sum / n),
            "memory_max": round1(self.memory_max),
            "load_1m": (self.load_sum / n * 100.0).round() / 100.0,
            "load_max": (self.load_max * 100.0).round() / 100.0,
            "disk_percent": round1(self.disk_max),
            "app_restarts": self.exits,
        });
        if self.temp_n > 0 {
            b["temperature_c"] = json!(round1(self.temp_sum / f64::from(self.temp_n)));
            b["temperature_max"] = json!(self.temp_max.map(round1));
        }
        for (k, v) in [
            ("sdrs", self.sdrs_min),
            ("apps_running", self.apps_running_min),
            ("apps_total", self.apps_total_max),
        ] {
            if let Some(v) = v {
                b[k] = json!(v);
            }
        }
        let signal: BTreeMap<_, _> = signal
            .iter()
            .filter(|(k, _)| is_key(k))
            .map(|(k, v)| (k.to_lowercase(), *v))
            .collect();
        if !signal.is_empty() {
            b["signal"] = json!(signal);
        }
        Some(b)
    }
}

#[derive(Debug, Default)]
struct Runtime {
    acc: Option<Acc>,
    queue: VecDeque<Value>,
    /// Whether the plan includes analytics, from the last `GET /devices/self`.
    history_days: Option<i64>,
    plan_checked_at: i64,
    last_sent_at: Option<i64>,
    last_error: Option<String>,
    sent: u64,
}

static RUNTIME: LazyLock<Mutex<Runtime>> = LazyLock::new(|| Mutex::new(Runtime::default()));

fn runtime() -> std::sync::MutexGuard<'static, Runtime> {
    RUNTIME.lock().unwrap_or_else(|e| e.into_inner())
}

/// App container exits seen in the running bucket (Docker `die` events).
static EXITS: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);

async fn sample(state: &AppState) -> Sample {
    let mut s = Sample::default();
    if let Ok(stats) = state.system.get_stats() {
        s.cpu = f64::from(stats.cpu_usage);
        s.memory = f64::from(stats.memory_percent);
        s.load = stats.load_average[0];
        s.temperature = stats.temperature.map(f64::from);
        s.disk = f64::from(stats.disk_percent);
    }
    if let Ok(sdrs) = state.hardware.list_sdr_devices() {
        s.sdrs = Some(sdrs.len() as u32);
    }
    if let Ok(containers) = state.docker.list_containers().await {
        let apps: Vec<_> = containers
            .iter()
            .filter(|c| {
                let name = c.name.trim_start_matches('/');
                name.starts_with("airwaves-")
                    && !matches!(name, "airwaves-manager" | "airwaves-gateway")
            })
            .collect();
        s.apps_total = Some(apps.len() as u32);
        s.apps_running = Some(apps.iter().filter(|c| c.state == "running").count() as u32);
    }
    s
}

/// Closes the bucket that ended before `at`, if any, and queues it.
fn roll(rt: &mut Runtime, at: i64) {
    let start = at - at.rem_euclid(BUCKET_SECS);
    let Some(acc) = rt.acc.as_ref() else {
        rt.acc = Some(Acc::new(start));
        return;
    };
    if acc.start == start {
        return;
    }
    let mut done = rt.acc.replace(Acc::new(start)).expect("checked above");
    done.exits = EXITS.swap(0, std::sync::atomic::Ordering::Relaxed);
    let (messages, signal) =
        crate::message_stats::counts_between(done.start / 60, (done.start + BUCKET_SECS) / 60);
    if let Some(b) = done.to_json(&messages, &signal) {
        rt.queue.push_back(b);
        while rt.queue.len() > MAX_QUEUE {
            rt.queue.pop_front();
        }
    }
}

/// Days of history the plan keeps (0 = no analytics), or None when the
/// device is not linked or Airframes could not be asked.
async fn plan_history_days() -> Option<i64> {
    let v = crate::link::get_device(axum::extract::Query(HashMap::new()))
        .await
        .ok()?
        .0;
    if v.get("linked").and_then(Value::as_bool) != Some(true) {
        return None;
    }
    v.pointer("/entitlements/analytics/historyDays")
        .and_then(Value::as_i64)
}

/// Sends what is queued. On success the sent buckets leave the queue.
async fn send(token: &str) {
    let batch: Vec<Value> = {
        let rt = runtime();
        rt.queue.iter().take(MAX_SEND).cloned().collect()
    };
    if batch.is_empty() {
        return;
    }
    let resp = crate::airframes::http()
        .post(format!(
            "{}/devices/self/stats",
            crate::airframes::api_base()
        ))
        .bearer_auth(token)
        .json(&json!({ "buckets": batch }))
        .send()
        .await;
    let mut rt = runtime();
    match resp {
        Ok(r) if r.status().is_success() => {
            let n = batch.len().min(rt.queue.len());
            rt.queue.drain(..n);
            rt.sent += n as u64;
            rt.last_sent_at = Some(now());
            rt.last_error = None;
        }
        Ok(r) if r.status().as_u16() == 403 => {
            // The plan no longer includes analytics: stop and forget.
            rt.history_days = Some(0);
            rt.plan_checked_at = now();
            rt.queue.clear();
            rt.last_error = Some("Your Airframes plan does not include device analytics".into());
        }
        Ok(r) if r.status().as_u16() == 400 => {
            // Something in the batch was refused; do not send it forever.
            let n = batch.len().min(rt.queue.len());
            rt.queue.drain(..n);
            rt.last_error = Some(format!("Airframes refused the stats ({})", r.status()));
            tracing::warn!("Device stats refused: {}", r.status());
        }
        Ok(r) => rt.last_error = Some(format!("Airframes answered {}", r.status())),
        Err(_) => rt.last_error = Some("Airframes API unreachable".into()),
    }
}

async fn tick(state: &AppState) {
    let upload = match state.config.read_config().await {
        Ok(c) => settings_of(&c).upload,
        Err(_) => true,
    };
    let token = crate::netinstall::device_token().await;
    let Some(token) = token.filter(|_| upload) else {
        // Not linked or switched off: keep nothing.
        let mut rt = runtime();
        rt.acc = None;
        rt.queue.clear();
        EXITS.store(0, std::sync::atomic::Ordering::Relaxed);
        return;
    };
    let t = now();
    let recheck = {
        let rt = runtime();
        rt.history_days.is_none()
            || (rt.history_days == Some(0) && t - rt.plan_checked_at >= PLAN_RECHECK_SECS)
            || t - rt.plan_checked_at >= 6 * 3600
    };
    if recheck {
        let days = plan_history_days().await;
        let mut rt = runtime();
        if days.is_some() {
            rt.history_days = days;
            rt.plan_checked_at = t;
        }
    }
    if runtime().history_days.unwrap_or(0) <= 0 {
        let mut rt = runtime();
        rt.acc = None;
        rt.queue.clear();
        return;
    }
    let s = sample(state).await;
    let ready = {
        let mut rt = runtime();
        let before = rt.queue.len();
        roll(&mut rt, t);
        if let Some(acc) = rt.acc.as_mut() {
            acc.add(&s);
        }
        rt.queue.len() > before
    };
    if ready {
        send(&token).await;
    }
}

pub fn spawn(state: AppState) {
    // Count app container exits for the running bucket.
    let mut events = state.events_tx.subscribe();
    tokio::spawn(async move {
        loop {
            match events.recv().await {
                Ok(crate::ws::Event::ContainerStatusChanged { name, status, .. })
                    if status == "die"
                        && name.starts_with("airwaves-")
                        && !matches!(name.as_str(), "airwaves-manager" | "airwaves-gateway") =>
                {
                    EXITS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                }
                Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                _ => {}
            }
        }
    });
    tokio::spawn(async move {
        let mut interval = tokio::time::interval(SAMPLE);
        interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            interval.tick().await;
            tick(&state).await;
        }
    });
}

#[derive(Debug, Serialize)]
pub struct Status {
    pub linked: bool,
    /// The plan keeps device analytics.
    pub available: bool,
    pub history_days: i64,
    pub upload: bool,
    pub queued: usize,
    pub last_sent_at: Option<String>,
    pub last_error: Option<String>,
    pub sent: u64,
}

async fn status_of(state: &AppState) -> Result<Status, AppError> {
    let config = state.config.read_config().await?;
    let linked = crate::netinstall::device_token().await.is_some();
    let days = if linked {
        plan_history_days().await
    } else {
        None
    };
    let rt = runtime();
    let history_days = days.or(rt.history_days).unwrap_or(0).max(0);
    Ok(Status {
        linked,
        available: linked && history_days > 0,
        history_days,
        upload: settings_of(&config).upload,
        queued: rt.queue.len(),
        last_sent_at: rt.last_sent_at.map(rfc3339),
        last_error: rt.last_error.clone(),
        sent: rt.sent,
    })
}

/// GET /api/v1/analytics/status
pub async fn get_status(State(state): State<AppState>) -> Result<Json<Status>, AppError> {
    Ok(Json(status_of(&state).await?))
}

#[derive(Debug, Deserialize)]
pub struct UpdateRequest {
    pub upload: Option<bool>,
}

/// PUT /api/v1/analytics/settings
pub async fn put_settings(
    State(state): State<AppState>,
    Json(req): Json<UpdateRequest>,
) -> Result<Json<Status>, AppError> {
    let mut config = state.config.read_config().await?;
    let mut s = settings_of(&config);
    if let Some(v) = req.upload {
        s.upload = v;
    }
    if !config.preferences.is_object() {
        config.preferences = json!({});
    }
    config.preferences[PREF_KEY] = serde_json::to_value(&s)?;
    state.config.write_config(&config).await?;
    if !s.upload {
        let mut rt = runtime();
        rt.acc = None;
        rt.queue.clear();
    }
    Ok(Json(status_of(&state).await?))
}

/// GET /api/v1/analytics/preview: what the next bucket would carry so far.
pub async fn get_preview(State(state): State<AppState>) -> Result<Json<Value>, AppError> {
    let t = now();
    let mut acc = runtime()
        .acc
        .clone()
        .unwrap_or_else(|| Acc::new(t - t.rem_euclid(BUCKET_SECS)));
    if acc.n == 0 {
        acc.add(&sample(&state).await);
    }
    acc.exits = EXITS.load(std::sync::atomic::Ordering::Relaxed);
    let (messages, signal) =
        crate::message_stats::counts_between(acc.start / 60, (acc.start + BUCKET_SECS) / 60);
    Ok(Json(acc.to_json(&messages, &signal).unwrap_or(Value::Null)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::message_stats::Counts;

    fn sample(cpu: f64, temp: Option<f64>, sdrs: u32) -> Sample {
        Sample {
            cpu,
            memory: 40.0,
            load: 0.5,
            temperature: temp,
            disk: 20.0,
            sdrs: Some(sdrs),
            apps_running: Some(3),
            apps_total: Some(3),
        }
    }

    #[test]
    fn bucket_averages_peaks_and_lowest_counts() {
        let mut a = Acc::new(1_800_000_000);
        a.add(&sample(10.0, Some(50.0), 2));
        a.add(&sample(30.0, None, 1));
        a.add(&sample(20.0, Some(54.0), 2));
        let mut m = Counts {
            total: 12,
            ..Default::default()
        };
        m.by_decoder.insert("acarsdec".into(), 12);
        m.by_decoder.insert("bad key".into(), 1);
        m.by_type.insert("acars".into(), 12);
        let signal = BTreeMap::from([("acarsdec".to_string(), -14.2)]);
        let b = a.to_json(&m, &signal).unwrap();
        assert_eq!(b["t"], "2027-01-15T08:00:00Z");
        assert_eq!(b["messages"], 12);
        assert_eq!(b["by_decoder"], json!({ "acarsdec": 12 }));
        assert_eq!(b["cpu_avg"], 20.0);
        assert_eq!(b["cpu_max"], 30.0);
        assert_eq!(b["temperature_c"], 52.0);
        assert_eq!(b["temperature_max"], 54.0);
        assert_eq!(b["sdrs"], 1);
        assert_eq!(b["signal"], json!({ "acarsdec": -14.2 }));
        assert_eq!(b["app_restarts"], 0);
    }

    #[test]
    fn empty_bucket_is_not_sent() {
        assert!(Acc::new(0)
            .to_json(&Counts::default(), &BTreeMap::new())
            .is_none());
    }

    #[test]
    fn roll_queues_a_bucket_when_the_next_one_starts() {
        let mut rt = Runtime::default();
        let t0 = 1_800_000_000; // a 5-minute boundary
        roll(&mut rt, t0 + 10);
        rt.acc.as_mut().unwrap().add(&sample(10.0, None, 1));
        roll(&mut rt, t0 + 290);
        assert!(rt.queue.is_empty());
        roll(&mut rt, t0 + 301);
        assert_eq!(rt.queue.len(), 1);
        assert_eq!(rt.queue[0]["t"], rfc3339(t0));
        assert_eq!(rt.acc.as_ref().unwrap().start, t0 + 300);
    }

    #[test]
    fn queue_keeps_two_days() {
        let mut rt = Runtime::default();
        let t0 = 1_800_000_000;
        for i in 0..(MAX_QUEUE as i64 + 10) {
            roll(&mut rt, t0 + i * BUCKET_SECS);
            rt.acc.as_mut().unwrap().add(&sample(1.0, None, 1));
        }
        assert_eq!(rt.queue.len(), MAX_QUEUE);
    }

    #[test]
    fn upload_is_on_by_default() {
        assert!(Settings::default().upload);
        let s: Settings = serde_json::from_value(json!({})).unwrap();
        assert!(s.upload);
    }
}
