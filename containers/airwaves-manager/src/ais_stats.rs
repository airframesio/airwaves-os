//! Stats for every AIS network this device feeds: `GET /api/v1/ais-networks`.
//!
//! The AIS Networks Feeder (AIS-catcher) runs a web server on the app
//! network only. Its `/api/output_stats.json` lists every output with its
//! label (the network id; the community hub calls itself "Community Feed")
//! and cumulative counters: bytes and messages sent, messages dropped,
//! connects that worked or failed, and whether a connection is up now.
//! `/api/stat.json` gives what the relay received from its source.
//!
//! What a network's status means depends on how it takes data: the hub
//! (aiscatcher.org) holds a connection, HTTP networks report each upload as
//! a connect that worked or failed, and UDP networks never answer, so for
//! them "sending" (bytes leaving) is all there is to know.
//!
//! A sampler reads it once a minute while the relay is installed and keeps
//! 24 hours in memory for uptime and data sent (nothing is written to disk).
//! Keys never leave the device's settings: the view shows which are saved,
//! not what they are.

use std::collections::HashMap;
use std::sync::LazyLock;
use std::time::{Duration, Instant};

use axum::extract::State;
use axum::Json;
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

use crate::ais_networks::{self, Network, RELAY_APP};
use crate::error::AppError;
use crate::feeder_stats::{self, fact, link, Bucket, Fact, History, Link, Rates};
use crate::handlers::apps::{recorded_app_env, recorded_app_ids};
use crate::planewatch::SourceStatus;
use crate::ports::{ConfigPort, DockerPort};
use crate::AppState;

const SAMPLE_EVERY: Duration = Duration::from_secs(60);
/// The API serves the sampler's snapshot while it is this fresh.
const FRESH_FOR: Duration = Duration::from_secs(75);
/// A relay younger than this is still starting.
const STARTING_SECS: i64 = 120;
const FETCH_TIMEOUT: Duration = Duration::from_secs(4);

/// One output's cumulative counters, as AIS-catcher reports them.
#[derive(Debug, Deserialize, Clone, Copy, Default, PartialEq)]
pub struct Counters {
    #[serde(default)]
    pub bytes_out: u64,
    #[serde(default)]
    pub connect_ok: u64,
    #[serde(default)]
    pub connect_fail: u64,
    #[serde(default)]
    pub reconnects: u64,
    #[serde(default)]
    pub connected: u64,
    #[serde(default)]
    pub dropped: u64,
    #[serde(default)]
    pub messages: u64,
}

#[derive(Debug, Deserialize, Clone, PartialEq)]
pub struct OutputStats {
    #[serde(rename = "type", default)]
    pub kind: String,
    #[serde(default)]
    pub description: String,
    #[serde(default)]
    pub link: Option<String>,
    #[serde(default)]
    pub stats: Counters,
}

#[derive(Debug, Deserialize)]
struct OutputList {
    #[serde(default)]
    outputs: Vec<OutputStats>,
}

pub fn parse_outputs(json: &str) -> Option<Vec<OutputStats>> {
    serde_json::from_str::<OutputList>(json).ok().map(|l| l.outputs)
}

/// Messages and vessels the relay has received since it started.
pub fn parse_received(json: &str) -> Option<(u64, u64)> {
    let v: serde_json::Value = serde_json::from_str(json).ok()?;
    let total = v.get("total")?;
    Some((total.get("count")?.as_u64()?, total.get("vessels").and_then(|x| x.as_u64()).unwrap_or(0)))
}

#[derive(Debug, Serialize, Clone)]
pub struct SavedField {
    pub name: String,
    /// The value, for settings that aren't secret.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub value: Option<String>,
    pub secret: bool,
}

#[derive(Debug, Serialize, Clone)]
pub struct NetworkView {
    #[serde(flatten)]
    pub network: Network,
    /// In the relay's list (and the relay installed).
    pub enabled: bool,
    pub app_installed: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub state: Option<String>,
    /// off, stopped, starting, connected, disconnected, sending, waiting or unknown.
    pub status: &'static str,
    pub status_text: String,
    /// Another app feeds this network (Airframes from xng).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub fed_by: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sent_bytes_per_s: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub messages_per_min: Option<f64>,
    /// Settings saved for this network (secrets by name only).
    pub saved: Vec<SavedField>,
    pub details: Vec<Fact>,
    pub identity: Vec<Fact>,
    pub links: Vec<Link>,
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
    /// AIS messages received from the source.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub messages_per_min: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub vessels: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sent_bytes_per_s: Option<f64>,
    pub networks: Vec<String>,
    pub problems: Vec<String>,
}

#[derive(Debug, Serialize, Clone, Default)]
pub struct Totals {
    pub available: usize,
    pub enabled: usize,
    pub connected: usize,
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
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Reading {
    pub up: Option<bool>,
    pub sent_bps: Option<f64>,
    pub messages_per_min: Option<f64>,
    pub link: Option<String>,
    pub details: Vec<Fact>,
    pub problems: Vec<String>,
}

#[derive(Debug, Clone, Default)]
struct Snapshot {
    at: Option<DateTime<Utc>>,
    taken: Option<Instant>,
    readings: HashMap<String, Reading>,
    /// The relay's container state and creation time.
    relay_state: Option<(String, i64)>,
    relay: RelayView,
}

#[derive(Default)]
struct Store {
    snapshot: Snapshot,
    history: History,
    /// The previous sample's counters per network, for changes.
    last: HashMap<String, Counters>,
}

static STORE: LazyLock<tokio::sync::Mutex<Store>> = LazyLock::new(Default::default);
static SAMPLING: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
static RATES: LazyLock<std::sync::Mutex<Rates>> = LazyLock::new(Default::default);

fn rate(key: &str, total: u64) -> Option<f64> {
    RATES.lock().unwrap_or_else(|e| e.into_inner()).rate(key, total)
}

fn round1(v: f64) -> f64 {
    (v * 10.0).round() / 10.0
}

/// Where a network's data goes, in words (no path: an HTTP path may hold a key).
fn destination(n: &Network, env: &HashMap<String, String>) -> String {
    match n.output.kind.as_str() {
        "udp" => {
            let host = Some(ais_networks::field_value(env, &n.id, "host"))
                .filter(|h| !h.is_empty())
                .map(str::to_string)
                .or_else(|| n.output.host.clone())
                .unwrap_or_default();
            let port = Some(ais_networks::field_value(env, &n.id, "port"))
                .filter(|p| !p.is_empty())
                .map(str::to_string)
                .or_else(|| n.output.port.map(|p| p.to_string()))
                .unwrap_or_default();
            format!("NMEA over UDP to {host}:{port}")
        }
        "http" => {
            let url = n.output.url.as_deref().unwrap_or_default();
            let scheme_end = url.find("://").map_or(0, |i| i + 3);
            let host = url[scheme_end..].split(['/', '?']).next().unwrap_or_default();
            let secure = if url.starts_with("https://") { "HTTPS" } else { "HTTP" };
            format!("{secure} upload to {host}")
        }
        "hub" => "AIS-catcher community hub".into(),
        other => other.into(),
    }
}

/// What one sample says about a network, from its counters now and before.
pub fn read_output(
    n: &Network,
    now: &Counters,
    before: Option<&Counters>,
    sent_bps: Option<f64>,
    messages_per_min: Option<f64>,
) -> Reading {
    let mut r = Reading {
        sent_bps,
        messages_per_min,
        ..Default::default()
    };
    let delta = |f: fn(&Counters) -> u64| before.map(|b| f(now).saturating_sub(f(b)));
    match n.output.kind.as_str() {
        "hub" => {
            r.up = Some(now.connected > 0);
            r.details.push(fact("Reconnects", now.reconnects.to_string()));
        }
        "http" => {
            let ok = delta(|c| c.connect_ok);
            let fail = delta(|c| c.connect_fail);
            r.up = match (ok, fail) {
                (Some(o), _) if o > 0 => Some(true),
                (_, Some(f)) if f > 0 => Some(false),
                // First sample: only when the totals so far all agree.
                (None, None) if now.connect_ok > 0 && now.connect_fail == 0 => Some(true),
                (None, None) if now.connect_fail > 0 && now.connect_ok == 0 => Some(false),
                _ => None,
            };
            if let Some(f) = fail.filter(|f| *f > 0) {
                r.problems.push(format!(
                    "{f} upload{} in the last minute failed. Check the network's settings.",
                    if f == 1 { "" } else { "s" }
                ));
            }
            r.details.push(fact("Uploads that worked", now.connect_ok.to_string()));
            r.details.push(fact("Uploads that failed", now.connect_fail.to_string()));
        }
        _ => {}
    }
    if let Some(d) = delta(|c| c.dropped).filter(|d| *d > 0) {
        r.problems.push(format!("{d} messages were dropped in the last minute."));
    }
    r.details.push(fact("Messages sent", now.messages.to_string()));
    r
}

async fn fetch(path: &str) -> Option<String> {
    let client = reqwest::Client::builder().timeout(FETCH_TIMEOUT).build().ok()?;
    let url = format!("http://airwaves-{RELAY_APP}:{}{path}", ais_networks::STATS_PORT);
    let res = client.get(url).send().await.ok()?;
    if !res.status().is_success() {
        return None;
    }
    res.text().await.ok()
}

/// Take a sample now.
async fn take(state: &AppState, last: &mut HashMap<String, Counters>) -> Result<Snapshot, AppError> {
    let config = state.config.read_config().await?;
    let mut out = Snapshot::default();
    if !recorded_app_ids(&config).iter().any(|a| a == RELAY_APP) {
        last.clear();
        return Ok(out);
    }
    out.relay.installed = true;
    let container = format!("airwaves-{RELAY_APP}");
    // A failed listing skips the sample rather than record the feeder as
    // stopped.
    for c in state.docker.list_containers().await? {
        if c.name.trim_start_matches('/') == container {
            out.relay_state = Some((c.state.clone(), c.created));
        }
    }
    out.relay.state = out.relay_state.as_ref().map(|(s, _)| s.clone());
    let running = out.relay.state.as_deref() == Some("running");
    let env = recorded_app_env(&config, RELAY_APP);
    let plan = ais_networks::plan(&env);
    out.relay.networks = plan.iter().map(|n| n.id.clone()).collect();

    let host = env.get(ais_networks::HOST_KEY).map(|h| h.trim().to_string()).unwrap_or_default();
    if !host.is_empty() {
        let port = env
            .get(ais_networks::PORT_KEY)
            .and_then(|p| p.trim().parse().ok())
            .unwrap_or(ais_networks::NMEA_PORT);
        out.relay.source = Some(SourceStatus {
            app_id: host
                .trim()
                .trim_end_matches('.')
                .to_ascii_lowercase()
                .strip_prefix("airwaves-")
                .map(str::to_string),
            reachable: crate::planewatch::reachable(&host, port).await,
            host,
            port,
        });
    }
    if !running {
        last.clear();
        return Ok(out);
    }
    if let Some(tx) = feeder_stats::bytes_sent(state, &container).await {
        out.relay.sent_bytes_per_s = rate("tx", tx);
    }
    if let Some((count, vessels)) = fetch("/api/stat.json").await.as_deref().and_then(parse_received) {
        out.relay.messages_per_min = rate("received", count).map(|r| round1(r * 60.0));
        out.relay.vessels = Some(vessels);
    }
    let Some(outputs) = fetch("/api/output_stats.json").await.as_deref().and_then(parse_outputs) else {
        out.relay
            .problems
            .push("The feeder's statistics couldn't be read. It may still be starting.".into());
        return Ok(out);
    };
    let mut seen = HashMap::new();
    for o in &outputs {
        let Some(n) = ais_networks::by_output(&o.description) else { continue };
        if !out.relay.networks.contains(&n.id) {
            continue;
        }
        let sent = rate(&format!("bytes:{}", n.id), o.stats.bytes_out);
        let msgs = rate(&format!("msgs:{}", n.id), o.stats.messages).map(|r| round1(r * 60.0));
        let mut r = read_output(n, &o.stats, last.get(&n.id), sent, msgs);
        r.link = o.link.clone().filter(|l| l.starts_with("https://"));
        r.details.insert(0, fact("Sends", destination(n, &env)));
        out.readings.insert(n.id.clone(), r);
        seen.insert(n.id.clone(), o.stats);
    }
    *last = seen;
    for n in &plan {
        out.readings.entry(n.id.clone()).or_insert_with(|| Reading {
            problems: vec!["The feeder isn't sending to this network. Save the networks again under Feeds, AIS.".into()],
            ..Default::default()
        });
    }
    Ok(out)
}

/// A UDP network counts as up while bytes leave, once the relay hears ships.
fn reading_up(r: &Reading, receiving: bool) -> Option<bool> {
    r.up.or_else(|| receiving.then(|| r.sent_bps.is_some_and(|b| b > 0.0)))
}

async fn sample(state: &AppState) -> Result<Snapshot, AppError> {
    let _one = SAMPLING.lock().await;
    let mut store = STORE.lock().await;
    if store.snapshot.taken.is_some_and(|t| t.elapsed() < Duration::from_secs(5)) {
        return Ok(store.snapshot.clone());
    }
    let mut last = std::mem::take(&mut store.last);
    drop(store);
    let mut snap = match take(state, &mut last).await {
        Ok(snap) => snap,
        Err(e) => {
            // Keep the counters for the next sample's deltas.
            STORE.lock().await.last = last;
            return Err(e);
        }
    };
    snap.at = Some(Utc::now());
    snap.taken = Some(Instant::now());
    let now = Utc::now().timestamp();
    let receiving = snap.relay.messages_per_min.is_some_and(|m| m > 0.0);
    let mut store = STORE.lock().await;
    store.last = last;
    record_history(&mut store.history, &snap, now, receiving);
    store.snapshot = snap.clone();
    Ok(snap)
}

/// One point per network the feeder is set to feed. A stopped or missing
/// feeder sends nothing, so it counts as down; when its statistics couldn't
/// be read the point is unknown. History is kept by the networks chosen,
/// not by the readings, so a stop or a failed read doesn't erase the day.
fn record_history(history: &mut History, snap: &Snapshot, now: i64, receiving: bool) {
    let running = snap.relay.state.as_deref() == Some("running");
    for id in &snap.relay.networks {
        match snap.readings.get(id) {
            Some(r) => history.record(id, now, reading_up(r, receiving), r.sent_bps),
            None => history.record(id, now, if running { None } else { Some(false) }, None),
        }
    }
    history.retain(|id| snap.relay.networks.iter().any(|n| n == id));
}

/// Every minute while the AIS Networks Feeder is installed.
pub fn spawn_sampler(state: AppState) {
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_secs(25)).await;
        loop {
            let installed = match state.config.read_config().await {
                Ok(c) => recorded_app_ids(&c).iter().any(|a| a == RELAY_APP),
                Err(_) => false,
            };
            if installed {
                if let Err(e) = sample(&state).await {
                    tracing::debug!("AIS network sample failed: {e}");
                }
            }
            tokio::time::sleep(SAMPLE_EVERY).await;
        }
    });
}

// ---------------------------------------------------------------- views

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

pub fn status_of(
    n: &Network,
    enabled: bool,
    relay_state: Option<&(String, i64)>,
    r: Option<&Reading>,
    receiving: Option<bool>,
    now: i64,
) -> (&'static str, String) {
    if !enabled {
        return ("off", "Not fed".into());
    }
    let Some((state, created)) = relay_state else {
        return ("stopped", "The feeder app isn't running".into());
    };
    if state != "running" {
        return ("stopped", format!("The feeder app is {state}"));
    }
    let starting = now - created < STARTING_SECS;
    match r.and_then(|r| r.up) {
        Some(true) => match n.output.kind.as_str() {
            "http" => ("connected", "Uploads are going through".into()),
            _ => ("connected", "Connected".into()),
        },
        _ if starting => ("starting", "Starting".into()),
        Some(false) => match n.output.kind.as_str() {
            "http" => ("disconnected", "Uploads are failing".into()),
            _ => ("disconnected", "Not connected".into()),
        },
        None if r.and_then(|r| r.sent_bps).is_some_and(|b| b > 0.0) => (
            "sending",
            "Sending data (this network doesn't report back)".into(),
        ),
        None if receiving == Some(false) => (
            "waiting",
            "No ships heard in the last minute, so there is nothing to send".into(),
        ),
        None => ("unknown", "No status yet".into()),
    }
}

fn links_for(n: &Network, env: &HashMap<String, String>, r: Option<&Reading>) -> Vec<Link> {
    let mut out = Vec::new();
    let candidates = [
        ("Your station", r.and_then(|r| r.link.clone())),
        ("Your station", ais_networks::stats_link(n, env)),
        ("Sign up", n.signup_url.clone()),
        ("Privacy and data use", n.privacy_url.clone()),
        ("Website", Some(n.website.clone())),
    ];
    for (label, url) in candidates {
        if let Some(l) = url.as_deref().and_then(|u| link(label, u)) {
            if !out.iter().any(|o: &Link| o.url == l.url || (o.label == l.label && label == "Your station")) {
                out.push(l);
            }
        }
    }
    out
}

fn saved_fields(n: &Network, env: &HashMap<String, String>) -> (Vec<SavedField>, Vec<Fact>) {
    let mut saved = Vec::new();
    let mut identity = Vec::new();
    for f in &n.fields {
        let v = ais_networks::field_value(env, &n.id, &f.name);
        if v.is_empty() {
            continue;
        }
        let secret = f.secret();
        saved.push(SavedField {
            name: f.name.clone(),
            value: (!secret).then(|| v.to_string()),
            secret,
        });
        identity.push(fact(&f.label, if secret { masked(v) } else { v.to_string() }));
    }
    (saved, identity)
}

/// Whether xng feeds Airframes with a radio on AIS.
fn xng_feeds_airframes(config: &crate::domain::AirwavesConfig) -> bool {
    let installed = recorded_app_ids(config).iter().any(|a| a == crate::xng::APP_ID);
    let env = recorded_app_env(config, crate::xng::APP_ID);
    installed
        && env.get("XNG_FEED_AIRFRAMES").is_some_and(|v| v.trim().eq_ignore_ascii_case("true"))
        && crate::xng::ais_state().ais
}

fn build(snap: &Snapshot, history: &History, config: &crate::domain::AirwavesConfig) -> Overview {
    let now = Utc::now().timestamp();
    let env = recorded_app_env(config, RELAY_APP);
    let installed = recorded_app_ids(config).iter().any(|a| a == RELAY_APP);
    let plan: Vec<String> = if installed {
        ais_networks::plan(&env).iter().map(|n| n.id.clone()).collect()
    } else {
        Vec::new()
    };
    let receiving = snap.relay.messages_per_min.map(|m| m > 0.0);
    let airframes_by_xng = xng_feeds_airframes(config);
    let mut totals = Totals {
        available: ais_networks::networks().len(),
        ..Default::default()
    };
    let mut networks = Vec::new();
    for n in ais_networks::networks() {
        let enabled = plan.contains(&n.id);
        let r = snap.readings.get(&n.id).filter(|_| enabled);
        let (mut status, mut status_text) = status_of(n, enabled, snap.relay_state.as_ref(), r, receiving, now);
        let fed_by = (n.id == "airframes" && airframes_by_xng).then(|| crate::xng::APP_ID.to_string());
        if !enabled && fed_by.is_some() {
            status_text = "Fed by xng (Feed Airframes page)".into();
            status = "off";
        }
        let (history, uptime) = if enabled { history.buckets(&n.id, now) } else { (Vec::new(), None) };
        let (saved, identity) = saved_fields(n, &env);
        if enabled {
            totals.enabled += 1;
            if status == "connected" || status == "sending" {
                totals.connected += 1;
            }
        }
        networks.push(NetworkView {
            network: n.clone(),
            enabled,
            app_installed: installed,
            state: snap.relay.state.clone(),
            status,
            status_text,
            fed_by,
            sent_bytes_per_s: r.and_then(|r| r.sent_bps),
            messages_per_min: r.and_then(|r| r.messages_per_min),
            saved,
            details: r.map(|r| r.details.clone()).unwrap_or_default(),
            identity,
            links: links_for(n, &env, r),
            uptime_24h: uptime,
            history,
            problems: r.map(|r| r.problems.clone()).unwrap_or_default(),
        });
    }
    let mut relay = snap.relay.clone();
    relay.installed = installed;
    totals.sent_bytes_per_s = (totals.enabled > 0).then(|| relay.sent_bytes_per_s.unwrap_or(0.0));
    Overview {
        sampled_at: snap.at.map(|t| t.to_rfc3339()),
        totals,
        relay,
        networks,
    }
}

/// `GET /api/v1/ais-networks`
pub async fn get_overview(State(state): State<AppState>) -> Result<Json<Overview>, AppError> {
    let config = state.config.read_config().await?;
    let installed = recorded_app_ids(&config).iter().any(|a| a == RELAY_APP);
    let fresh = {
        let store = STORE.lock().await;
        store.snapshot.taken.is_some_and(|t| t.elapsed() < FRESH_FOR)
    };
    if !installed {
        // Nothing from a removed feeder stays on show (or comes back if it
        // is installed again later). Wait for a sample in flight, which
        // would otherwise write its older snapshot back after the clear.
        let _one = SAMPLING.lock().await;
        let mut store = STORE.lock().await;
        if store.snapshot.taken.is_some() {
            *store = Store::default();
        }
    }
    if installed && !fresh {
        if let Err(e) = sample(&state).await {
            // With no sample yet there is nothing true to serve: an empty
            // snapshot would show the feeder as stopped.
            if STORE.lock().await.snapshot.taken.is_none() {
                return Err(e);
            }
            tracing::debug!("AIS network sample failed, serving the last one: {e}");
        }
    }
    let store = STORE.lock().await;
    Ok(Json(build(&store.snapshot, &store.history, &config)))
}

#[cfg(test)]
mod tests {
    use super::*;

    const OUTPUTS: &str = r#"{"tcp_clients":1,"outputs":[
        {"type":"UDP","description":"marinetraffic","stats":{"bytes_out":3185,"bytes_in":0,"connect_ok":0,"connect_fail":0,"reconnects":0,"connected":0,"dropped":0,"messages":65}},
        {"type":"HTTP","description":"aistrail","stats":{"bytes_out":2378,"bytes_in":190,"connect_ok":2,"connect_fail":0,"reconnects":0,"connected":0,"dropped":0,"messages":65}},
        {"type":"Hub","description":"Community Feed","link":"https://www.aiscatcher.org/station/abc","stats":{"bytes_out":100,"connect_ok":1,"connected":1,"reconnects":2,"messages":65}},
        {"type":"UDP","description":"someone-else","stats":{}}
    ]}"#;

    fn net(id: &str) -> &'static Network {
        ais_networks::by_id(id).unwrap()
    }

    #[test]
    fn history_survives_a_stop_and_a_failed_read() {
        let mut h = History::default();
        let now = 1_000_000;
        let snap = |state: &str, readings: &[(&str, Reading)]| Snapshot {
            relay: RelayView {
                installed: true,
                state: Some(state.into()),
                networks: vec!["marinetraffic".into(), "aistrail".into()],
                ..Default::default()
            },
            readings: readings.iter().map(|(id, r)| (id.to_string(), r.clone())).collect(),
            ..Default::default()
        };
        let up = Reading { up: Some(true), sent_bps: Some(50.0), ..Default::default() };
        record_history(&mut h, &snap("running", &[("marinetraffic", up.clone()), ("aistrail", up)]), now, true);
        // The statistics couldn't be read: unknown, and nothing is forgotten.
        record_history(&mut h, &snap("running", &[]), now + 60, true);
        assert_eq!(h.buckets("marinetraffic", now + 60).1, Some(1.0));
        // A stopped feeder sends nothing: down.
        record_history(&mut h, &snap("exited", &[]), now + 120, true);
        assert_eq!(h.buckets("aistrail", now + 120).1, Some(0.5));
        // A network taken off the list is forgotten.
        let mut fewer = snap("running", &[]);
        fewer.relay.networks.retain(|n| n == "aistrail");
        record_history(&mut h, &fewer, now + 180, true);
        assert_eq!(h.buckets("marinetraffic", now + 180).1, None);
        assert_eq!(h.buckets("aistrail", now + 180).1, Some(0.5));
    }

    #[test]
    fn parses_aiscatcher_output_stats() {
        let o = parse_outputs(OUTPUTS).unwrap();
        assert_eq!(o.len(), 4);
        assert_eq!(o[0].stats.bytes_out, 3185);
        assert_eq!(o[1].stats.connect_ok, 2);
        assert_eq!(ais_networks::by_output(&o[2].description).unwrap().id, "aiscatcher");
        assert!(ais_networks::by_output(&o[3].description).is_none());
        assert_eq!(o[3].stats, Counters::default());
        assert!(parse_outputs("not json").is_none());
        let stat = r#"{"total":{"count":21,"vessels":4,"errors":{}},"session":{"count":3}}"#;
        assert_eq!(parse_received(stat), Some((21, 4)));
        assert_eq!(parse_received("{}"), None);
    }

    #[test]
    fn http_status_follows_uploads() {
        let before = Counters { connect_ok: 2, ..Default::default() };
        let ok = Counters { connect_ok: 6, messages: 10, ..Default::default() };
        let r = read_output(net("aistrail"), &ok, Some(&before), Some(20.0), Some(30.0));
        assert_eq!(r.up, Some(true));
        assert!(r.problems.is_empty());
        let failing = Counters { connect_ok: 2, connect_fail: 3, ..Default::default() };
        let r = read_output(net("aistrail"), &failing, Some(&before), None, None);
        assert_eq!(r.up, Some(false));
        assert!(r.problems[0].starts_with("3 uploads"));
        // First sample: judged on the totals so far, when they agree.
        assert_eq!(read_output(net("aistrail"), &failing, None, None, None).up, None);
        let never = Counters { connect_fail: 3, ..Default::default() };
        assert_eq!(read_output(net("aistrail"), &never, None, None, None).up, Some(false));
        assert_eq!(read_output(net("aistrail"), &ok, None, None, None).up, Some(true));
        assert_eq!(read_output(net("aistrail"), &Counters::default(), None, None, None).up, None);
    }

    #[test]
    fn hub_and_udp_status() {
        let hub = Counters { connected: 1, reconnects: 2, ..Default::default() };
        assert_eq!(read_output(net("aiscatcher"), &hub, None, None, None).up, Some(true));
        let down = Counters { connected: 0, ..Default::default() };
        assert_eq!(read_output(net("aiscatcher"), &down, None, None, None).up, Some(false));
        let udp = Counters { bytes_out: 500, dropped: 4, ..Default::default() };
        let before = Counters { dropped: 1, ..Default::default() };
        let r = read_output(net("marinetraffic"), &udp, Some(&before), Some(12.0), None);
        assert_eq!(r.up, None, "UDP never answers");
        assert_eq!(r.problems, vec!["3 messages were dropped in the last minute.".to_string()]);
        assert_eq!(reading_up(&r, true), Some(true));
        assert_eq!(reading_up(&Reading::default(), true), Some(false));
        assert_eq!(reading_up(&Reading::default(), false), None, "no ships, no verdict");
    }

    #[test]
    fn statuses_in_words() {
        let now = 1_766_000_000;
        let running = ("running".to_string(), now - 600);
        let mt = net("marinetraffic");
        assert_eq!(status_of(mt, false, Some(&running), None, None, now).0, "off");
        assert_eq!(status_of(mt, true, None, None, None, now).0, "stopped");
        let exited = ("exited".to_string(), now - 600);
        assert_eq!(status_of(mt, true, Some(&exited), None, None, now).1, "The feeder app is exited");
        let sending = Reading { sent_bps: Some(15.0), ..Default::default() };
        assert_eq!(status_of(mt, true, Some(&running), Some(&sending), Some(true), now).0, "sending");
        assert_eq!(status_of(mt, true, Some(&running), Some(&Reading::default()), Some(false), now).0, "waiting");
        assert_eq!(status_of(mt, true, Some(&running), Some(&Reading::default()), None, now).0, "unknown");
        let young = ("running".to_string(), now - 30);
        let down = Reading { up: Some(false), ..Default::default() };
        assert_eq!(status_of(net("aistrail"), true, Some(&young), Some(&down), None, now).0, "starting");
        assert_eq!(
            status_of(net("aistrail"), true, Some(&running), Some(&down), None, now),
            ("disconnected", "Uploads are failing".to_string())
        );
        let up = Reading { up: Some(true), ..Default::default() };
        assert_eq!(status_of(net("aiscatcher"), true, Some(&young), Some(&up), None, now).0, "connected");
    }

    #[test]
    fn views_never_show_a_secret() {
        let env: HashMap<String, String> = [
            ("AIS_APRSFI_CALLSIGN", "N0CALL-10"),
            ("AIS_APRSFI_KEY", "supersecretpw"),
            ("AIS_MARINETRAFFIC_PORT", "10123"),
        ]
        .into_iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect();
        let (saved, identity) = saved_fields(net("aprsfi"), &env);
        let json = serde_json::to_string(&(&saved, &identity)).unwrap();
        assert!(!json.contains("supersecretpw"));
        assert!(json.contains("N0CALL-10") && json.contains("supe…etpw"));
        assert!(saved.iter().any(|s| s.name == "key" && s.secret && s.value.is_none()));
        assert_eq!(destination(net("aprsfi"), &env), "HTTPS upload to aprs.fi");
        assert_eq!(destination(net("marinetraffic"), &env), "NMEA over UDP to 5.9.207.224:10123");
        assert_eq!(destination(net("shipfinder"), &env), "NMEA over UDP to ais.shipfinder.co.uk:4001");
        let links = links_for(net("aprsfi"), &env, None);
        assert!(links.iter().all(|l| !l.url.contains("supersecretpw")));
        let hub = Reading { link: Some("https://www.aiscatcher.org/station/abc".into()), ..Default::default() };
        let links = links_for(net("aiscatcher"), &env, Some(&hub));
        assert_eq!(links[0].label, "Your station");
        assert_eq!(links.iter().filter(|l| l.label == "Your station").count(), 1);
    }
}
