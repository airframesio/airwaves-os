//! Stats for every ADS-B network this device feeds: `GET /api/v1/adsb-networks`.
//!
//! Where each number comes from:
//!
//! - Networks fed by the ADS-B Networks Feeder (relay): readsb's
//!   `/run/readsb/stats.prom` inside the container gives each outgoing
//!   connection's state (`readsb_net_connector_status{host,port}` is the
//!   seconds it has been up, 0 while down) plus messages and aircraft;
//!   mlat-client's `/run/mlat-client/<host>:<port>.json` gives MLAT peers and
//!   sync per network.
//! - Client apps report their own state: Flightradar24 `/dev/shm/decoder.txt`,
//!   PiAware `/run/piaware/status.json`, Plane Finder `:30053/ajax/stats`,
//!   AirNav `/etc/rbfeeder.ini` and `/var/log/rbfeeder.log`, sdrmap
//!   `/run/feed_ok`, RadarVirtuel `/data`, OpenSky and ADSBHub their logs.
//!   Plane.Watch and Airplanes.live are asked over their APIs.
//! - adsb.lol and adsb.fi say which feeds reach them from this device's
//!   public address.
//! - Every app: bytes sent per second, from Docker's network counters.
//!
//! A sampler reads all of it once a minute and keeps 24 hours in memory for
//! uptime and data sent (nothing is written to disk). IDs some clients make
//! for themselves on first start (AirNav sharing key, OpenSky serial) are
//! written into the app's recorded settings, so re-creating the container
//! keeps the same station.

use std::collections::HashMap;
use std::sync::LazyLock;
use std::time::{Duration, Instant};

use axum::extract::State;
use axum::Json;
use chrono::{DateTime, TimeZone, Utc};
use serde::Serialize;

use crate::adsb_networks::{self, Network, RELAY_APP};
use crate::error::AppError;
use crate::feeder_stats::{self, describe_duration, fact, link, Bucket, Fact, History, Link, Rates};
use crate::handlers::apps::{recorded_app_env, recorded_app_ids};
use crate::planewatch::SourceStatus;
use crate::ports::{ConfigPort, DockerPort};
use crate::AppState;

const SAMPLE_EVERY: Duration = Duration::from_secs(60);
/// A snapshot younger than this answers the API without a new sample.
const FRESH_FOR: Duration = Duration::from_secs(75);
/// A client with no status of its own counts as feeding above this rate.
const SENDING_BPS: f64 = 40.0;
/// mlat-client rewrites its stats about once a minute.
const MLAT_STALE_SECS: i64 = 180;
/// Containers younger than this are still connecting.
const STARTING_SECS: i64 = 120;
const CHECK_CACHE: Duration = Duration::from_secs(60);

#[derive(Debug, Serialize, Clone, Default, PartialEq)]
pub struct MlatView {
    pub connected: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub peers: Option<u32>,
    /// Share of the last hour in good sync (mlat-client).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sync_percent: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub bad_sync_percent: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub outlier_percent: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub updated_at: Option<String>,
}

/// What the network itself says about feeds from this device.
#[derive(Debug, Serialize, Clone, Default, PartialEq)]
pub struct NetworkCheck {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub feed: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mlat: Option<bool>,
    pub checked_at: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

#[derive(Debug, Serialize, Clone)]
pub struct NetworkView {
    #[serde(flatten)]
    pub network: Network,
    /// Set up to be fed (in the relay's list, or its app installed).
    pub enabled: bool,
    pub app_installed: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub state: Option<String>,
    /// off, stopped, starting, connected, disconnected, sending or unknown.
    pub status: &'static str,
    pub status_text: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub connected_for_s: Option<u64>,
    pub mlat_enabled: bool,
    /// MLAT as mlat-client or the network reports it (`mlat` is the
    /// registry's server address).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mlat_state: Option<MlatView>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sent_bytes_per_s: Option<f64>,
    pub details: Vec<Fact>,
    pub identity: Vec<Fact>,
    pub links: Vec<Link>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub network_check: Option<NetworkCheck>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub uptime_24h: Option<f64>,
    pub history: Vec<Bucket>,
    pub problems: Vec<String>,
}

#[derive(Debug, Serialize, Clone, Default)]
pub struct RelayView {
    pub installed: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub state: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source: Option<SourceStatus>,
    /// The UAT (978 MHz) source, when one is picked.
    pub uat_source: Option<SourceStatus>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sent_bytes_per_s: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub messages_per_s: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub aircraft: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub aircraft_with_position: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub feeder_name: Option<String>,
    pub networks: Vec<String>,
    pub mlat_networks: Vec<String>,
    pub mlat_problems: Vec<String>,
}

#[derive(Debug, Serialize, Clone, Default)]
pub struct Totals {
    pub available: usize,
    pub enabled: usize,
    pub connected: usize,
    pub mlat_in_sync: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sent_bytes_per_s: Option<f64>,
}

#[derive(Debug, Serialize, Clone, Default)]
pub struct Overview {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sampled_at: Option<String>,
    pub totals: Totals,
    pub relay: RelayView,
    pub networks: Vec<NetworkView>,
}

/// One network's reading in a sample.
#[derive(Debug, Clone, Default)]
struct Reading {
    up: Option<bool>,
    connected_for_s: Option<u64>,
    mlat: Option<MlatView>,
    sent_bps: Option<f64>,
    details: Vec<Fact>,
    identity: Vec<Fact>,
    /// Values for the network's `stats_url` template.
    values: HashMap<&'static str, String>,
    links: Vec<Link>,
    problems: Vec<String>,
}

#[derive(Debug, Clone, Default)]
struct Snapshot {
    at: Option<DateTime<Utc>>,
    taken: Option<Instant>,
    readings: HashMap<String, Reading>,
    /// Container state and creation time by app id.
    states: HashMap<String, (String, i64)>,
    relay: RelayView,
}

#[derive(Default)]
struct Store {
    snapshot: Snapshot,
    history: History,
}

static STORE: LazyLock<tokio::sync::Mutex<Store>> = LazyLock::new(Default::default);
/// One sample at a time (the API and the sampler share it).
static SAMPLING: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
/// Previous cumulative counters, for rates.
static RATES: LazyLock<std::sync::Mutex<Rates>> = LazyLock::new(Default::default);
/// IDs read from client logs, which are too long to read every minute, with
/// the creation time of the container they came from: a re-created container
/// (reinstall, new settings) is read again.
static LEARNED: LazyLock<std::sync::Mutex<HashMap<String, (i64, String)>>> =
    LazyLock::new(Default::default);
static CHECKS: LazyLock<tokio::sync::Mutex<HashMap<String, (Instant, NetworkCheck)>>> =
    LazyLock::new(Default::default);

fn rate(key: &str, total: u64) -> Option<f64> {
    RATES.lock().unwrap_or_else(|e| e.into_inner()).rate(key, total)
}

/// Keys are `<app>:<setting>`.
fn learned(key: &str) -> Option<String> {
    LEARNED.lock().unwrap_or_else(|e| e.into_inner()).get(key).map(|(_, v)| v.clone())
}

fn learn(key: &str, created: Option<i64>, value: &str) {
    if let Some(created) = created {
        LEARNED
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(key.to_string(), (created, value.to_string()));
    }
}

/// Drop IDs whose container is gone or was re-created since.
fn forget_stale(states: &HashMap<String, (String, i64)>) {
    LEARNED.lock().unwrap_or_else(|e| e.into_inner()).retain(|key, (created, _)| {
        let app = key.split(':').next().unwrap_or_default();
        states.get(app).is_some_and(|(_, c)| c == created)
    });
}

// ---------------------------------------------------------------- parsers

/// readsb's Prometheus text: connector seconds by (host, port), and values.
#[derive(Debug, Default, PartialEq)]
pub struct Prom {
    pub connectors: HashMap<(String, String), u64>,
    pub values: HashMap<String, f64>,
}

pub fn parse_prom(text: &str) -> Prom {
    let mut out = Prom::default();
    for line in text.lines().map(str::trim).filter(|l| !l.is_empty() && !l.starts_with('#')) {
        let Some((name, value)) = line.rsplit_once(' ') else { continue };
        let Ok(value) = value.trim().parse::<f64>() else { continue };
        if let Some(labels) = name
            .strip_prefix("readsb_net_connector_status{")
            .and_then(|l| l.strip_suffix('}'))
        {
            let mut host = None;
            let mut port = None;
            for pair in labels.split(',') {
                let Some((k, v)) = pair.split_once('=') else { continue };
                let v = v.trim().trim_matches('"').to_ascii_lowercase();
                match k.trim() {
                    "host" => host = Some(v),
                    "port" => port = Some(v),
                    _ => {}
                }
            }
            if let (Some(h), Some(p)) = (host, port) {
                out.connectors.insert((h, p), value.max(0.0) as u64);
            }
        } else if !name.contains('{') {
            out.values.insert(name.to_string(), value);
        }
    }
    out
}

/// mlat-client's stats file. `now` is the time to judge staleness by.
pub fn parse_mlat(json: &str, now: i64) -> Option<MlatView> {
    let v: serde_json::Value = serde_json::from_str(json).ok()?;
    let written = v.get("now").and_then(|n| n.as_i64())?;
    let peers = v.get("peer_count").and_then(|n| n.as_u64()).map(|n| n as u32);
    let pct = |k: &str| v.get(k).and_then(|n| n.as_i64()).filter(|p| *p >= 0);
    Some(MlatView {
        connected: now - written <= MLAT_STALE_SECS,
        peers,
        sync_percent: pct("good_sync_percentage_last_hour"),
        bad_sync_percent: pct("bad_sync_percentage_last_hour"),
        outlier_percent: v
            .get("outlier_percent")
            .and_then(|n| n.as_f64())
            .map(|p| (p * 10.0).round() / 10.0),
        message: None,
        updated_at: Utc.timestamp_opt(written, 0).single().map(|t| t.to_rfc3339()),
    })
}

/// `@@<path>` separated mlat files, keyed by `host:port` (the file name).
pub fn parse_mlat_files(text: &str, now: i64) -> HashMap<String, MlatView> {
    let mut out = HashMap::new();
    for chunk in text.split("\n@@").map(|c| c.trim_start_matches("@@")) {
        let Some((path, body)) = chunk.split_once('\n') else { continue };
        let Some(name) = path.trim().rsplit('/').next().and_then(|n| n.strip_suffix(".json")) else {
            continue;
        };
        if let Some(view) = parse_mlat(body, now) {
            out.insert(name.to_ascii_lowercase(), view);
        }
    }
    out
}

/// `key=value` lines (Flightradar24's decoder.txt, rbfeeder.ini).
pub fn parse_kv(text: &str) -> HashMap<String, String> {
    text.lines()
        .filter_map(|l| l.split_once('='))
        .map(|(k, v)| (k.trim().to_string(), v.trim().to_string()))
        .filter(|(k, _)| !k.is_empty())
        .collect()
}

/// The number after `marker`, up to the next non-digit.
fn number_after(line: &str, marker: &str) -> Option<i64> {
    let rest = &line[line.find(marker)? + marker.len()..];
    let rest = rest.trim_start();
    let end = rest
        .char_indices()
        .find(|(i, c)| !(c.is_ascii_digit() || (*i == 0 && *c == '-')))
        .map_or(rest.len(), |(i, _)| i);
    rest[..end].parse().ok()
}

/// The last word after `marker` on the last line holding it.
fn word_after(text: &str, marker: &str) -> Option<String> {
    let line = text.lines().rev().find(|l| l.contains(marker))?;
    let rest = &line[line.find(marker)? + marker.len()..];
    let word = rest
        .split_whitespace()
        .next()?
        .trim_end_matches(['.', ',', ';', ')']);
    (!word.is_empty()).then(|| word.to_string())
}

/// AirNav's rbfeeder log: packets sent in the last minute.
pub fn airnav_packets(log: &str) -> Option<i64> {
    let line = log
        .lines()
        .rev()
        .find(|l| l.contains("Packets sent in the last 60 seconds:"))?;
    number_after(line, "Packets sent in the last 60 seconds:")
}

/// ADSBHub's client logs "connected" or "not connected" after each check.
pub fn adsbhub_connected(log: &str) -> Option<bool> {
    log.lines().rev().find_map(|l| {
        let l = l.trim().to_ascii_lowercase();
        if l.ends_with("not connected") {
            Some(false)
        } else if l.ends_with("connected") && !l.ends_with("disconnected") {
            Some(true)
        } else {
            None
        }
    })
}

/// What adsb.lol / adsb.fi report for the caller's address.
pub fn parse_myip(body: &str) -> Option<(bool, bool)> {
    let v: serde_json::Value = serde_json::from_str(body).ok()?;
    let root = v.get("clients").unwrap_or(&v);
    let beast = root.get("beast")?.as_array()?;
    let mlat = root.get("mlat").and_then(|m| m.as_array());
    Some((!beast.is_empty(), mlat.is_some_and(|m| !m.is_empty())))
}

fn f64_at(v: &serde_json::Value, key: &str) -> Option<f64> {
    v.get(key).and_then(|n| n.as_f64().or_else(|| n.as_str().and_then(|s| s.parse().ok())))
}

// ---------------------------------------------------------------- readers

async fn exec(state: &AppState, app: &str, cmd: &[&str]) -> Option<String> {
    feeder_stats::exec(state, &format!("airwaves-{app}"), cmd).await
}

async fn logs(state: &AppState, app: &str, tail: usize) -> String {
    feeder_stats::logs(state, &format!("airwaves-{app}"), tail).await
}

/// The relay: one reading per network it feeds.
async fn read_relay(
    state: &AppState,
    env: &HashMap<String, String>,
    running: bool,
    out: &mut Snapshot,
) {
    let plan = adsb_networks::relay_plan(env);
    let now = Utc::now().timestamp();
    let (prom, mlat) = if running {
        // No stats file yet (or a failed read) is unknown, not "every network down".
        let prom = exec(state, RELAY_APP, &["cat", "/run/readsb/stats.prom"])
            .await
            .filter(|t| t.contains("readsb_"))
            .map(|t| parse_prom(&t));
        let mlat = exec(
            state,
            RELAY_APP,
            &["sh", "-c", "for f in /run/mlat-client/*.json; do [ -f \"$f\" ] && printf '\\n@@%s\\n' \"$f\" && cat \"$f\"; done; true"],
        )
        .await
        .map(|t| parse_mlat_files(&t, now))
        .unwrap_or_default();
        (prom, mlat)
    } else {
        (None, HashMap::new())
    };
    let host = env.get("BEASTHOST").map(|h| h.trim().to_string()).unwrap_or_default();
    if !host.is_empty() {
        let port: u16 = env.get("BEASTPORT").and_then(|p| p.trim().parse().ok()).unwrap_or(30005);
        let from_prom = prom.as_ref().and_then(|p| {
            p.connectors
                .get(&(host.to_ascii_lowercase(), port.to_string()))
                .map(|s| *s > 0)
        });
        let reachable = match from_prom {
            Some(up) => up,
            None => crate::planewatch::reachable(&host, port).await,
        };
        out.relay.source = Some(SourceStatus {
            app_id: host.strip_prefix("airwaves-").map(str::to_string),
            reachable,
            host,
            port,
        });
    }
    if let Some(uat) = &plan.uat {
        let from_prom = prom.as_ref().and_then(|p| {
            p.connectors.get(&(uat.host.to_ascii_lowercase(), uat.port.to_string())).map(|s| *s > 0)
        });
        out.relay.uat_source = Some(SourceStatus {
            app_id: uat.host.strip_prefix("airwaves-").map(str::to_string),
            reachable: match from_prom {
                Some(up) => up,
                None => crate::planewatch::reachable(&uat.host, uat.port).await,
            },
            host: uat.host.clone(),
            port: uat.port,
        });
    }
    if let Some(p) = &prom {
        let v = |k: &str| p.values.get(k).copied();
        out.relay.messages_per_s = v("readsb_messages_valid").map(|m| (m / 60.0 * 10.0).round() / 10.0);
        out.relay.aircraft = v("readsb_aircraft_total").map(|a| a as u64);
        out.relay.aircraft_with_position = v("readsb_aircraft_with_position").map(|a| a as u64);
    }
    for id in &plan.networks {
        let Some(n) = adsb_networks::by_id(id) else { continue };
        if station_problem(n, &plan).is_some() {
            continue;
        }
        let mut r = Reading::default();
        if let (Some(p), Some(b)) = (&prom, adsb_networks::beast_endpoint(n, &plan)) {
            let secs = p.connectors.get(&(b.host.clone(), b.port.to_string())).copied();
            r.up = Some(secs.is_some_and(|s| s > 0));
            r.connected_for_s = secs.filter(|s| *s > 0);
        }
        if plan.mlat.contains(id) {
            if let Some(m) = &n.mlat {
                r.mlat = Some(
                    mlat.get(&format!("{}:{}", m.host, m.port))
                        .cloned()
                        .unwrap_or_default(),
                );
            }
        }
        if let Some(feeder_id) = plan.ids.get(id) {
            relay_identity(n, feeder_id, &mut r);
        }
        out.readings.insert(id.clone(), r);
    }
}

/// How the overview names a relay network's feeder ID. A registered
/// station's key is a credential, so only its ends are shown; the status
/// lookup and the feeder config read the whole key from the plan.
fn relay_identity(n: &Network, feeder_id: &str, r: &mut Reading) {
    if adsb_networks::registered(n) {
        r.identity.push(fact("Station key", masked(feeder_id)));
    } else {
        r.identity.push(fact("Feeder ID", feeder_id.to_string()));
        r.values.insert("uuid", feeder_id.to_string());
    }
}

/// A dedicated client app.
async fn read_client(
    state: &AppState,
    n: &Network,
    env: &HashMap<String, String>,
    running: bool,
    created: Option<i64>,
) -> Reading {
    let app = n.app();
    let get = |k: &str| env.get(k).map(|v| v.trim().to_string()).unwrap_or_default();
    let mut r = Reading::default();
    // A stopped client sends nothing, whatever a network's status cache says.
    if !running {
        return r;
    }
    match (app, n.client_status.as_deref()) {
        ("plane-watch", _) => {
            let key = get(crate::planewatch::API_KEY);
            if !key.is_empty() {
                let (result, _) = crate::planewatch::ask_plane_watch(&key).await;
                match result {
                    Ok(s) => {
                        r.up = Some(s.adsb.connected);
                        if crate::location::mlat_enabled(env) {
                            r.mlat = Some(MlatView { connected: s.mlat.connected, ..Default::default() });
                        }
                    }
                    Err(e) => r.problems.push(e),
                }
            }
        }
        ("airplanes-live", _) => {
            let (result, _) = crate::airplaneslive::ask_airplanes_live().await;
            match result {
                Ok(s) => {
                    r.up = Some(s.adsb_connected);
                    if crate::location::mlat_enabled(env) {
                        r.mlat = Some(MlatView { connected: s.mlat_connected, ..Default::default() });
                    }
                    if let Some(l) = s.map_link.as_deref().and_then(|u| link("Your feed on the map", u)) {
                        r.links.push(l);
                    }
                }
                Err(e) => r.problems.push(e),
            }
            let uuid = get("UUID");
            if !uuid.is_empty() {
                r.identity.push(fact("Feeder ID", uuid));
            }
        }
        (_, Some("fr24")) => {
            if let Some(text) = exec(state, app, &["cat", "/dev/shm/decoder.txt"]).await {
                let kv = parse_kv(&text);
                if let Some(s) = kv.get("feed_status") {
                    r.up = Some(s == "connected");
                    if s != "connected" {
                        if let Some(m) = kv.get("feed_status_message").filter(|m| !m.is_empty()) {
                            r.problems.push(format!("Flightradar24 says: {m}"));
                        }
                    }
                }
                if let Some(alias) = kv.get("feed_alias").filter(|a| !a.is_empty()) {
                    r.identity.push(fact("Radar code", alias.clone()));
                }
                if let Some(ac) = kv.get("feed_num_ac_tracked") {
                    r.details.push(fact("Aircraft tracked", ac.clone()));
                }
                if let Some(rx) = kv.get("rx_connected") {
                    r.details.push(fact("ADS-B source", if rx == "1" { "Connected" } else { "Not connected" }));
                }
            }
        }
        (_, Some("piaware")) => {
            if let Some(text) = exec(state, app, &["cat", "/run/piaware/status.json"]).await {
                if let Ok(v) = serde_json::from_str::<serde_json::Value>(&text) {
                    let part = |k: &str| {
                        let p = v.get(k)?;
                        Some((
                            p.get("status").and_then(|s| s.as_str()).unwrap_or("").to_string(),
                            p.get("message").and_then(|s| s.as_str()).unwrap_or("").to_string(),
                        ))
                    };
                    if let Some((status, message)) = part("adept") {
                        r.up = Some(status == "green");
                        if !message.is_empty() {
                            r.details.push(fact("FlightAware", message));
                        }
                    }
                    if crate::location::mlat_enabled(env) {
                        if let Some((status, message)) = part("mlat") {
                            r.mlat = Some(MlatView {
                                connected: status == "green",
                                message: (!message.is_empty()).then_some(message),
                                ..Default::default()
                            });
                        }
                    }
                    if let Some(url) = v.get("site_url").and_then(|s| s.as_str()) {
                        r.links.extend(link("Your FlightAware stats", url));
                    }
                    if let Some(id) = v.get("unclaimed_feeder_id").and_then(|s| s.as_str()).filter(|s| !s.is_empty()) {
                        r.problems.push("Not claimed yet: open the claim page from this network to add it to your FlightAware account.".into());
                        r.identity.push(fact("Feeder ID", id));
                    }
                }
            }
            if r.identity.is_empty() {
                if let Some(id) = exec(state, app, &["cat", "/var/cache/piaware/feeder_id"]).await {
                    let id = id.trim();
                    if uuid::Uuid::parse_str(id).is_ok() {
                        r.identity.push(fact("Feeder ID", id));
                    }
                }
            }
        }
        (_, Some("planefinder")) => {
            let url = format!("http://airwaves-{app}:30053/ajax/stats");
            let body = async {
                reqwest::Client::builder()
                    .timeout(feeder_stats::EXEC_TIMEOUT)
                    .build()
                    .ok()?
                    .get(&url)
                    .send()
                    .await
                    .ok()?
                    .text()
                    .await
                    .ok()
            }
            .await;
            if let Some(v) = body.and_then(|b| serde_json::from_str::<serde_json::Value>(&b).ok()) {
                if let Some(out) = f64_at(&v, "master_server_bytes_out") {
                    if let Some(bps) = rate(&format!("pf:{app}"), out as u64) {
                        r.up = Some(bps > 0.0);
                    }
                }
                if let Some(ps) = f64_at(&v, "total_modes_packets_ps") {
                    r.details.push(fact("Messages per second", format!("{ps:.0}")));
                }
                if let Some(total) = f64_at(&v, "total_modes_packets") {
                    r.details.push(fact("Messages since start", format!("{total:.0}")));
                }
            }
        }
        (_, Some("airnav")) => {
            let text = exec(
                state,
                app,
                &["sh", "-c", "grep -E '^(key|sn)=' /etc/rbfeeder.ini; tail -n 50 /var/log/rbfeeder.log"],
            )
            .await
            .unwrap_or_default();
            let kv = parse_kv(&text);
            if let Some(packets) = airnav_packets(&text) {
                r.up = Some(packets > 0);
                r.details.push(fact("Packets sent last minute", packets.to_string()));
            }
            let key = Some(get("SHARING_KEY"))
                .filter(|k| !k.is_empty())
                .or_else(|| kv.get("key").cloned().filter(|k| !k.is_empty()));
            if let Some(key) = key {
                if get("SHARING_KEY").is_empty() {
                    learn("airnav-radar:SHARING_KEY", created, &key);
                }
                r.identity.push(fact("Sharing key", masked(&key)));
            }
            let serial = kv.get("sn").cloned().filter(|s| !s.is_empty()).or_else(|| learned("airnav-radar:serial"));
            let serial = match serial {
                Some(s) => Some(s),
                None => {
                    let found = word_after(&logs(state, app, 3000).await, "This is your station serial number:");
                    if let Some(s) = &found {
                        learn("airnav-radar:serial", created, s);
                    }
                    found
                }
            };
            if let Some(s) = serial {
                r.values.insert("serial", s.clone());
                r.identity.push(fact("Station serial", s));
            }
        }
        (_, Some("opensky")) => {
            let serial = Some(get("OPENSKY_SERIAL")).filter(|s| !s.is_empty()).or_else(|| learned("opensky-network:OPENSKY_SERIAL"));
            let serial = match serial {
                Some(s) => Some(s),
                None => {
                    let log = logs(state, app, 3000).await;
                    let found = log
                        .lines()
                        .rev()
                        .find(|l| l.contains("Got a new serial number"))
                        .and_then(|l| number_after(l, "Got a new serial number:"))
                        .map(|n| n.to_string());
                    if let Some(s) = &found {
                        learn("opensky-network:OPENSKY_SERIAL", created, s);
                    }
                    found
                }
            };
            if let Some(s) = serial {
                r.identity.push(fact("Receiver serial", s));
            }
            let user = get("OPENSKY_USERNAME");
            if !user.is_empty() {
                r.identity.push(fact("OpenSky user", user));
            }
        }
        (_, Some("adsbhub")) => {
            let log = logs(state, app, 200).await;
            r.up = adsbhub_connected(&log);
        }
        (_, Some("radarvirtuel")) => {
            if let Some(text) = exec(state, app, &["sh", "-c", "cat /data/station_id.txt 2>/dev/null"]).await {
                let station = text.trim();
                if !station.is_empty() && station.len() < 64 {
                    r.values.insert("station", station.to_string());
                    r.identity.push(fact("Station", station));
                }
            }
            let claim = match learned("radarvirtuel:claim") {
                Some(c) => Some(c),
                None => {
                    let found = word_after(&logs(state, app, 3000).await, "claim your station here:");
                    if let Some(c) = &found {
                        learn("radarvirtuel:claim", created, c);
                    }
                    found
                }
            };
            if let Some(l) = claim.as_deref().and_then(|c| link("Claim your station", c)) {
                r.links.push(l);
            }
        }
        (_, Some("sdrmap")) => {
            if let Some(text) = exec(state, app, &["sh", "-c", "test -e /run/feed_ok && echo ok || echo no"]).await {
                r.up = Some(text.trim() == "ok");
            }
            let user = get("SMUSERNAME");
            if !user.is_empty() {
                r.values.insert("user", user.clone());
                r.identity.push(fact("sdrmap user", user));
            }
        }
        _ => {}
    }
    r
}

/// Take a sample now.
async fn take(state: &AppState) -> Result<Snapshot, AppError> {
    let config = state.config.read_config().await?;
    let installed = recorded_app_ids(&config);
    let mut out = Snapshot::default();
    // Without the container list nothing can be told apart from stopped:
    // skip this sample rather than record every feeder as down.
    for c in state.docker.list_containers().await? {
        if let Some(id) = c.name.trim_start_matches('/').strip_prefix("airwaves-") {
            out.states.insert(id.to_string(), (c.state.clone(), c.created));
        }
    }
    forget_stale(&out.states);
    for app in adsb_networks::feeder_apps().filter(|a| installed.iter().any(|i| i == a)) {
        let running = out.states.get(app).is_some_and(|(s, _)| s == "running");
        let env = recorded_app_env(&config, app);
        let sent_bps = if running {
            match feeder_stats::bytes_sent(state, &format!("airwaves-{app}")).await {
                Some(tx) => rate(&format!("tx:{app}"), tx),
                None => None,
            }
        } else {
            None
        };
        if app == RELAY_APP {
            out.relay.installed = true;
            out.relay.sent_bytes_per_s = sent_bps;
            read_relay(state, &env, running, &mut out).await;
            continue;
        }
        let Some(n) = adsb_networks::networks().iter().find(|n| n.app() == app) else { continue };
        let created = out.states.get(app).map(|(_, c)| *c);
        let mut r = read_client(state, n, &env, running, created).await;
        r.sent_bps = sent_bps;
        out.readings.insert(n.id.clone(), r);
    }
    out.relay.state = out.states.get(RELAY_APP).map(|(s, _)| s.clone());
    out.at = Some(Utc::now());
    out.taken = Some(Instant::now());
    Ok(out)
}

/// A key shown only by its ends (the page is open to the whole network).
fn masked(key: &str) -> String {
    let chars: Vec<char> = key.chars().collect();
    if chars.len() <= 8 {
        return "•".repeat(chars.len());
    }
    let head: String = chars[..4].iter().collect();
    let tail: String = chars[chars.len() - 4..].iter().collect();
    format!("{head}…{tail}")
}

fn reading_up(r: &Reading) -> Option<bool> {
    r.up.or_else(|| r.sent_bps.map(|b| b > SENDING_BPS))
}

/// Sample, keep the snapshot and add a history point per network.
async fn sample(state: &AppState) -> Result<Snapshot, AppError> {
    let _one = SAMPLING.lock().await;
    {
        let store = STORE.lock().await;
        if store.snapshot.taken.is_some_and(|t| t.elapsed() < Duration::from_secs(5)) {
            return Ok(store.snapshot.clone());
        }
    }
    let snap = take(state).await?;
    let now = Utc::now().timestamp();
    let mut store = STORE.lock().await;
    for (id, r) in &snap.readings {
        // A stopped or missing feeder is down, not unknown.
        let app = adsb_networks::by_id(id).map(|n| n.app());
        let running = app.and_then(|a| snap.states.get(a)).is_some_and(|(s, _)| s == "running");
        let up = if running { reading_up(r) } else { Some(false) };
        store.history.record(id, now, up, r.sent_bps);
    }
    store.history.retain(|id| snap.readings.contains_key(id));
    store.snapshot = snap.clone();
    Ok(snap)
}

/// Every minute while any ADS-B feeder is installed.
pub fn spawn_sampler(state: AppState) {
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_secs(20)).await;
        loop {
            let installed = match state.config.read_config().await {
                Ok(c) => recorded_app_ids(&c),
                Err(_) => Vec::new(),
            };
            if installed.iter().any(|a| adsb_networks::is_feeder_app(a)) {
                if let Err(e) = sample(&state).await {
                    tracing::debug!("ADS-B network sample failed: {e}");
                }
                for (app, key, learned_key) in [
                    ("airnav-radar", "SHARING_KEY", "airnav-radar:SHARING_KEY"),
                    ("opensky-network", "OPENSKY_SERIAL", "opensky-network:OPENSKY_SERIAL"),
                ] {
                    if installed.iter().any(|a| a == app) {
                        if let Some(v) = learned(learned_key) {
                            feeder_stats::record_learned(&state, app, key, &v).await;
                        }
                    }
                }
            }
            tokio::time::sleep(SAMPLE_EVERY).await;
        }
    });
}

// ---------------------------------------------------------------- views

/// Status and its words from what was read.
fn status_of(
    enabled: bool,
    state: Option<&(String, i64)>,
    r: Option<&Reading>,
    check: Option<&NetworkCheck>,
    now: i64,
) -> (&'static str, String) {
    if !enabled {
        return ("off", "Not fed".into());
    }
    let Some((state, created)) = state else {
        return ("stopped", "The feeder app isn't running".into());
    };
    if state != "running" {
        return ("stopped", format!("The feeder app is {state}"));
    }
    let up = r.and_then(|r| r.up).or_else(|| check.and_then(|c| c.feed));
    match up {
        Some(true) => {
            let since = r.and_then(|r| r.connected_for_s).map(describe_duration);
            ("connected", since.map_or("Connected".into(), |s| format!("Connected for {s}")))
        }
        _ if now - created < STARTING_SECS => ("starting", "Starting".into()),
        Some(false) => ("disconnected", "Not connected".into()),
        None if r.and_then(|r| r.sent_bps).is_some_and(|b| b > SENDING_BPS) => (
            "sending",
            "Sending data (this network doesn't report back)".into(),
        ),
        None => ("unknown", "No status yet".into()),
    }
}

async fn network_check(url: &'static str) -> NetworkCheck {
    let mut cache = CHECKS.lock().await;
    if let Some((at, c)) = cache.get(url) {
        if at.elapsed() < CHECK_CACHE {
            return c.clone();
        }
    }
    let result = async {
        let client = reqwest::Client::builder()
            .timeout(Duration::from_secs(8))
            .user_agent(concat!("airwaves-manager/", env!("CARGO_PKG_VERSION")))
            .build()
            .map_err(|e| e.to_string())?;
        let res = client.get(url).send().await.map_err(|_| "The network couldn't be reached.".to_string())?;
        if !res.status().is_success() {
            return Err(format!("The network answered with HTTP {}.", res.status().as_u16()));
        }
        let body = res.text().await.map_err(|e| e.to_string())?;
        parse_myip(&body).ok_or_else(|| "The network sent an answer this version doesn't understand.".to_string())
    }
    .await;
    let mut check = NetworkCheck {
        checked_at: Utc::now().to_rfc3339(),
        ..Default::default()
    };
    match result {
        Ok((feed, mlat)) => {
            check.feed = Some(feed);
            check.mlat = Some(mlat);
        }
        Err(e) => check.error = Some(e),
    }
    cache.insert(url.to_string(), (Instant::now(), check.clone()));
    check
}

/// A saved registration alone is not evidence of a route on this device.
/// Incomplete or older backups may have lost the assigned port.
fn station_problem(n: &Network, plan: &adsb_networks::RelayPlan) -> Option<&'static str> {
    if adsb_networks::registered(n) && plan.networks.contains(&n.id)
        && (adsb_networks::beast_endpoint(n, plan).is_none()
            || !plan.ids.get(&n.id).is_some_and(|key| adsb_networks::valid_feeder_id(key)))
    {
        return Some("Station key or feed port missing. Look up the key again under Choose networks.");
    }
    None
}

/// Report the time of the actual check, including when it's cached.
fn aussieadsb_check(answer: crate::aussieadsb::Answer, port: u16) -> NetworkCheck {
    let mut check = NetworkCheck {
        checked_at: answer.checked_at.to_rfc3339(),
        ..Default::default()
    };
    match answer.result {
        Ok(s) if s.port == port => check.feed = s.connected,
        Ok(_) => {
            check.feed = Some(false);
            check.error = Some("The station's assigned port has changed. Look up the key again.".into());
        }
        Err(e) => check.error = Some(e),
    }
    check
}

fn check_url(kind: &str) -> Option<&'static str> {
    match kind {
        "adsb_lol" => Some("https://api.adsb.lol/0/me"),
        "adsb_fi" => Some("https://api.adsb.fi/v1/myip"),
        _ => None,
    }
}

fn links_for(n: &Network, r: Option<&Reading>) -> Vec<Link> {
    let mut out: Vec<Link> = r.map(|r| r.links.clone()).unwrap_or_default();
    let values = r.map(|r| r.values.clone()).unwrap_or_default();
    let fill = |t: &Option<String>| t.as_deref().and_then(|t| adsb_networks::fill_link(t, &values));
    for (label, url) in [
        ("Check your feed", fill(&n.check_url)),
        ("Your station", fill(&n.stats_url)),
        ("Claim your feeder", fill(&n.claim_url)),
        ("Sign up", fill(&n.signup_url)),
        ("Privacy and data use", fill(&n.privacy_url)),
        ("Website", Some(n.website.clone())),
    ] {
        if let Some(l) = url.as_deref().and_then(|u| link(label, u)) {
            if !out.iter().any(|o| o.url == l.url) {
                out.push(l);
            }
        }
    }
    out
}

fn build(
    snap: &Snapshot,
    history: &History,
    config: &crate::domain::AirwavesConfig,
    checks: &HashMap<String, NetworkCheck>,
) -> Overview {
    let installed = recorded_app_ids(config);
    let now = Utc::now().timestamp();
    let relay_env = recorded_app_env(config, RELAY_APP);
    let plan = adsb_networks::relay_plan(&relay_env);
    let relay_installed = installed.iter().any(|a| a == RELAY_APP);
    let mut totals = Totals {
        available: adsb_networks::networks().len(),
        ..Default::default()
    };
    let mut networks = Vec::new();
    for n in adsb_networks::networks() {
        let app = n.app();
        let app_installed = installed.iter().any(|a| a == app);
        let problem = station_problem(n, &plan).filter(|_| app_installed);
        let enabled = app_installed && problem.is_none() && (!n.is_relay() || plan.networks.contains(&n.id));
        let state = snap.states.get(app);
        let r = snap.readings.get(&n.id).filter(|_| enabled);
        let check = checks.get(&n.id).filter(|_| enabled);
        let (status, status_text) = status_of(enabled, state, r, check, now);
        let mlat_enabled = enabled
            && if n.is_relay() {
                plan.mlat.contains(&n.id)
            } else {
                crate::location::mlat_enabled(&recorded_app_env(config, app))
            };
        let mut mlat = r.and_then(|r| r.mlat.clone()).filter(|_| mlat_enabled);
        if let (Some(m), Some(c)) = (mlat.as_mut(), check) {
            if !m.connected && c.mlat == Some(true) {
                m.connected = true;
            }
        }
        let (history, uptime) = if enabled {
            history.buckets(&n.id, now)
        } else {
            (Vec::new(), None)
        };
        let mut problems = r.map(|r| r.problems.clone()).unwrap_or_default();
        if let Some(problem) = problem {
            problems.push(problem.into());
        }
        if let Some(e) = check.and_then(|c| c.error.clone()) {
            problems.push(e);
        }
        if enabled {
            totals.enabled += 1;
            if status == "connected" || status == "sending" {
                totals.connected += 1;
            }
            if mlat.as_ref().is_some_and(|m| m.connected) {
                totals.mlat_in_sync += 1;
            }
        }
        networks.push(NetworkView {
            network: n.clone(),
            enabled,
            app_installed,
            state: state.map(|(s, _)| s.clone()),
            status,
            status_text,
            connected_for_s: r.and_then(|r| r.connected_for_s),
            mlat_enabled,
            mlat_state: mlat,
            sent_bytes_per_s: r.and_then(|r| r.sent_bps),
            details: r.map(|r| r.details.clone()).unwrap_or_default(),
            identity: r.map(|r| r.identity.clone()).unwrap_or_default(),
            links: links_for(n, r),
            network_check: check.cloned(),
            uptime_24h: uptime,
            history,
            problems,
        });
    }
    let mut relay = snap.relay.clone();
    relay.installed = relay_installed;
    // Settings can change between samples. Use the current registration,
    // even if an older snapshot still contains a connected station.
    let configured = |id: &&String| {
        relay_installed && adsb_networks::by_id(id).is_some_and(|n| station_problem(n, &plan).is_none())
    };
    relay.networks = plan.networks.iter().filter(configured).cloned().collect();
    relay.mlat_networks = plan.mlat.iter().filter(configured).cloned().collect();
    relay.feeder_name = relay_env.get("MLAT_USER").filter(|n| !n.is_empty()).cloned();
    if !relay.mlat_networks.is_empty() && crate::location::uses_station(&relay_env) {
        relay.mlat_problems = crate::location::mlat_problems(&config.station);
    }
    let sent: f64 = snap.readings.values().filter_map(|r| r.sent_bps).sum::<f64>()
        + relay.sent_bytes_per_s.unwrap_or(0.0);
    totals.sent_bytes_per_s = (totals.enabled > 0).then_some(sent);
    Overview {
        sampled_at: snap.at.map(|t| t.to_rfc3339()),
        totals,
        relay,
        networks,
    }
}

/// `GET /api/v1/adsb-networks`
pub async fn get_overview(State(state): State<AppState>) -> Result<Json<Overview>, AppError> {
    let config = state.config.read_config().await?;
    let installed = recorded_app_ids(&config);
    let any = installed.iter().any(|a| adsb_networks::is_feeder_app(a));
    let fresh = {
        let store = STORE.lock().await;
        store.snapshot.taken.is_some_and(|t| t.elapsed() < FRESH_FOR)
    };
    if any && !fresh {
        if let Err(e) = sample(&state).await {
            // With no sample yet there is nothing true to serve: an empty
            // snapshot would show every feeder as stopped.
            if STORE.lock().await.snapshot.taken.is_none() {
                return Err(e);
            }
            tracing::debug!("ADS-B network sample failed, serving the last one: {e}");
        }
    }
    let plan = adsb_networks::relay_plan(&recorded_app_env(&config, RELAY_APP));
    let relay_installed = installed.iter().any(|a| a == RELAY_APP);
    let mut checks = HashMap::new();
    for n in adsb_networks::networks().iter().filter(|n| n.is_relay()) {
        if !(relay_installed && plan.networks.contains(&n.id)) {
            continue;
        }
        if n.network_status.as_deref() == Some(crate::aussieadsb::NETWORK) {
            if station_problem(n, &plan).is_some() {
                continue;
            }
            if let (Some(key), Some(port)) = (plan.ids.get(&n.id), plan.ports.get(&n.id)) {
                if let Some(answer) = crate::aussieadsb::status(key).await {
                    checks.insert(n.id.clone(), aussieadsb_check(answer, *port));
                }
            }
        } else if let Some(url) = n.network_status.as_deref().and_then(check_url) {
            checks.insert(n.id.clone(), network_check(url).await);
        }
    }
    let store = STORE.lock().await;
    Ok(Json(build(&store.snapshot, &store.history, &config, &checks)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn learned_ids_go_with_their_container() {
        learn("learn-test:SERIAL", Some(100), "-1408234");
        learn("learn-test:SKIPPED", None, "x");
        assert_eq!(learned("learn-test:SERIAL").as_deref(), Some("-1408234"));
        assert_eq!(learned("learn-test:SKIPPED"), None);
        let mut states = HashMap::from([("learn-test".to_string(), ("running".to_string(), 100))]);
        forget_stale(&states);
        assert!(learned("learn-test:SERIAL").is_some());
        // Reinstalled: a new container, read again.
        states.insert("learn-test".into(), ("running".into(), 200));
        forget_stale(&states);
        assert_eq!(learned("learn-test:SERIAL"), None);
    }

    #[test]
    fn prom_connectors_and_values() {
        let p = parse_prom(
            "# HELP x\nreadsb_messages_valid 1200\nreadsb_aircraft_total 31\n\
             readsb_net_connector_status{host=\"feed.adsb.lol\",port=\"30004\"} 3605\n\
             readsb_net_connector_status{host=\"feed.adsb.fi\",port=\"30004\"} 0\n\
             readsb_net_connector_status{host=\"airwaves-xng\",port=\"30005\"} 7200\n",
        );
        assert_eq!(p.connectors[&("feed.adsb.lol".into(), "30004".into())], 3605);
        assert_eq!(p.connectors[&("feed.adsb.fi".into(), "30004".into())], 0);
        assert_eq!(p.values["readsb_messages_valid"], 1200.0);
        assert_eq!(p.values["readsb_aircraft_total"], 31.0);
    }

    #[test]
    fn mlat_files_by_server() {
        let now = 1_766_000_000;
        let text = format!(
            "\n@@/run/mlat-client/feed.adsb.fi:31090.json\n{{\"now\": {}, \"peer_count\": 14, \"outlier_percent\": 2.345, \"good_sync_percentage_last_hour\": 96, \"bad_sync_percentage_last_hour\": 1}}\n@@/run/mlat-client/feed.adsb.lol:31090.json\n{{\"now\": {}, \"peer_count\": 3, \"good_sync_percentage_last_hour\": -1}}",
            now - 30,
            now - 900
        );
        let m = parse_mlat_files(&text, now);
        let fi = &m["feed.adsb.fi:31090"];
        assert!(fi.connected);
        assert_eq!(fi.peers, Some(14));
        assert_eq!(fi.sync_percent, Some(96));
        assert_eq!(fi.outlier_percent, Some(2.3));
        let lol = &m["feed.adsb.lol:31090"];
        assert!(!lol.connected, "stale stats mean MLAT is down");
        assert_eq!(lol.sync_percent, None);
    }

    #[test]
    fn client_logs_and_files() {
        assert_eq!(
            airnav_packets("[2025-11-22 22:05:29]  Packets sent in the last 60 seconds: 1342, Total packets sent since startup: 99\n"),
            Some(1342)
        );
        assert_eq!(airnav_packets("nothing"), None);
        assert_eq!(masked("0123456789abcdef0123456789abcdef"), "0123…cdef");
        assert_eq!(masked("short"), "•••••");
        assert_eq!(
            word_after("x\n[rbfeeder] This is your station serial number: EXTRPI012345.\n", "This is your station serial number:").as_deref(),
            Some("EXTRPI012345")
        );
        assert_eq!(
            number_after("[SERIAL] Got a new serial number: -1408234269", "Got a new serial number:"),
            Some(-1408234269)
        );
        assert_eq!(adsbhub_connected("[x] connected\n[y] not connected\n"), Some(false));
        assert_eq!(adsbhub_connected("[y] not connected\n[x] connected\n"), Some(true));
        assert_eq!(adsbhub_connected("starting"), None);
        let kv = parse_kv("feed_status=connected\nfeed_alias=T-EGLL123\nrx_connected=1\n");
        assert_eq!(kv["feed_alias"], "T-EGLL123");
        assert_eq!(
            word_after("claim your station here: https://radarvirtuel.com/claim-station?uid=a&email=b", "claim your station here:").as_deref(),
            Some("https://radarvirtuel.com/claim-station?uid=a&email=b")
        );
    }

    #[test]
    fn network_side_answers() {
        assert_eq!(parse_myip(r#"{"clients":{"beast":[{"uuid":"x"}],"mlat":[]},"global":{}}"#), Some((true, false)));
        assert_eq!(parse_myip(r#"{"beast":[],"mlat":[{"user":"a"}]}"#), Some((false, true)));
        assert_eq!(parse_myip(r#"{"other":1}"#), None);
    }

    #[test]
    fn status_words() {
        let now = 10_000;
        let running = ("running".to_string(), 0);
        let mut r = Reading { up: Some(true), connected_for_s: Some(4000), ..Default::default() };
        assert_eq!(status_of(false, Some(&running), Some(&r), None, now).0, "off");
        assert_eq!(status_of(true, None, Some(&r), None, now).0, "stopped");
        let (s, text) = status_of(true, Some(&running), Some(&r), None, now);
        assert_eq!((s, text.as_str()), ("connected", "Connected for 66 min"));
        r.up = Some(false);
        assert_eq!(status_of(true, Some(&("running".into(), now - 30)), Some(&r), None, now).0, "starting");
        assert_eq!(status_of(true, Some(&running), Some(&r), None, now).0, "disconnected");
        r.up = None;
        r.sent_bps = Some(900.0);
        assert_eq!(status_of(true, Some(&running), Some(&r), None, now).0, "sending");
        r.sent_bps = None;
        assert_eq!(status_of(true, Some(&running), Some(&r), None, now).0, "unknown");
        let check = NetworkCheck { feed: Some(true), ..Default::default() };
        assert_eq!(status_of(true, Some(&running), Some(&r), Some(&check), now).0, "connected");
    }

    #[test]
    fn registered_station_keys_are_masked() {
        let key = "a1b2c3d4e5f60718293a4b5c6d7e8f90";
        let mut r = Reading::default();
        relay_identity(adsb_networks::by_id("aussieadsb").unwrap(), key, &mut r);
        assert_eq!(r.identity.len(), 1);
        assert_eq!(r.identity[0].label, "Station key");
        assert_eq!(r.identity[0].value, "a1b2…8f90");
        assert!(!r.values.contains_key("uuid"));

        let uuid = "11111111-2222-3333-4444-555555555555";
        let mut r = Reading::default();
        relay_identity(adsb_networks::by_id("adsb-lol").unwrap(), uuid, &mut r);
        assert_eq!(r.identity[0].label, "Feeder ID");
        assert_eq!(r.identity[0].value, uuid);
        assert_eq!(r.values["uuid"], uuid);
    }

    #[test]
    fn links_fill_templates_and_skip_unknown_values() {
        let n = adsb_networks::by_id("airnav-radar").unwrap();
        assert!(links_for(n, None).iter().all(|l| !l.url.contains('{')));
        let mut r = Reading::default();
        r.values.insert("serial", "EXTRPI000001".into());
        assert!(links_for(n, Some(&r))
            .iter()
            .any(|l| l.url == "https://www.airnavradar.com/stations/EXTRPI000001"));
    }

    #[test]
    fn aussieadsb_checks_preserve_the_actual_timestamp_and_require_matching_port() {
        let mut answer = crate::aussieadsb::Answer::now(Ok(crate::aussieadsb::Station {
            key: "example-key".into(), port: 41234, name: "Mock".into(), connected: Some(true),
        }));
        answer.checked_at = "2026-12-01T01:02:03Z".parse().unwrap();
        let check = aussieadsb_check(answer.clone(), 41234);
        assert_eq!(check.checked_at, answer.checked_at.to_rfc3339());
        assert_eq!(check.feed, Some(true));
        let mismatched = aussieadsb_check(answer, 39000);
        assert_eq!(mismatched.feed, Some(false));
        assert!(mismatched.error.is_some());
    }

    #[test]
    fn aussieadsb_missing_port_overrides_a_previous_connection_and_mlat() {
        let id = crate::aussieadsb::NETWORK;
        let config: crate::domain::AirwavesConfig = serde_json::from_value(serde_json::json!({
            "version":1, "device":{"id":"n","name":"s","hostname":"h"},
            "station":{"latitude":0.0,"longitude":0.0,"altitude_m":0,"operator":""},
            "network":{"mode":"dhcp"},
            "services":{"gateway":{"enabled":true},"manager":{"enabled":true}},
            "apps":[{"id":RELAY_APP,"env":{"AIRWAVES_NETWORKS":id,"AIRWAVES_MLAT_NETWORKS":id,
                     "AIRWAVES_FEEDER_IDS":"aussieadsb=example-key"}}],
            "aggregators":{}
        })).unwrap();
        let mut snap = Snapshot::default();
        snap.states.insert(RELAY_APP.into(), ("running".into(), 0));
        snap.relay.networks.push(id.into());
        snap.relay.mlat_networks.push(id.into());
        snap.readings.insert(id.into(), Reading {
            up: Some(true), mlat: Some(MlatView { connected: true, ..Default::default() }),
            ..Default::default()
        });
        let checks = HashMap::from([(id.into(), NetworkCheck { feed: Some(true), ..Default::default() })]);
        let view = build(&snap, &History::default(), &config, &checks);
        let row = view.networks.iter().find(|n| n.network.id == id).unwrap();
        assert!(!row.enabled && !row.mlat_enabled);
        assert_eq!(row.status, "off");
        assert!(row.network_check.is_none() && row.mlat_state.is_none());
        assert!(row.problems.iter().any(|p| p.contains("port")));
        assert!(view.relay.networks.is_empty() && view.relay.mlat_networks.is_empty());
        assert_eq!((view.totals.enabled, view.totals.connected, view.totals.mlat_in_sync), (0, 0, 0));
    }

    #[test]
    fn overview_lists_every_network() {
        let config: crate::domain::AirwavesConfig = serde_json::from_value(serde_json::json!({
            "version":1,"device":{"id":"n","name":"s","hostname":"h"},
            "station":{"latitude":0.0,"longitude":0.0,"altitude_m":0,"operator":""},
            "network":{"mode":"dhcp"},
            "services":{"gateway":{"enabled":true},"manager":{"enabled":true}},
            "apps":[{"id":"adsb-networks","env":{"AIRWAVES_NETWORKS":"adsb-lol,adsb-fi","AIRWAVES_MLAT_NETWORKS":"adsb-fi"}},
                    {"id":"flightradar24","env":{"FR24KEY":"0123456789abcdef"}}],
            "aggregators":{}
        }))
        .unwrap();
        let mut snap = Snapshot::default();
        snap.states.insert(RELAY_APP.into(), ("running".into(), 0));
        snap.readings.insert("adsb-lol".into(), Reading { up: Some(true), connected_for_s: Some(100), ..Default::default() });
        snap.readings.insert(
            "adsb-fi".into(),
            Reading { up: Some(true), mlat: Some(MlatView { connected: true, peers: Some(9), ..Default::default() }), ..Default::default() },
        );
        let o = build(&snap, &History::default(), &config, &HashMap::new());
        assert_eq!(o.networks.len(), adsb_networks::networks().len());
        assert_eq!(o.totals.enabled, 3);
        assert_eq!(o.totals.connected, 2);
        assert_eq!(o.totals.mlat_in_sync, 1);
        let fr = o.networks.iter().find(|n| n.network.id == "flightradar24").unwrap();
        assert_eq!(fr.status, "stopped");
        let ex = o.networks.iter().find(|n| n.network.id == "adsbexchange").unwrap();
        assert_eq!(ex.status, "off");
        assert!(!ex.enabled && ex.app_installed);
        let json = serde_json::to_value(&o).unwrap();
        assert_eq!(json["networks"][0]["id"], "adsb-lol");
        assert_eq!(json["networks"][0]["status"], "connected");
        let fi = json["networks"].as_array().unwrap().iter().find(|n| n["id"] == "adsb-fi").unwrap();
        assert_eq!(fi["mlat"]["host"], "feed.adsb.fi", "the server address keeps its key");
        assert_eq!(fi["mlat_state"]["peers"], 9);
        let text = serde_json::to_string(&o).unwrap();
        assert!(!text.contains("\"mlat\":{\"connected\""), "no duplicate mlat key");
    }
}
