//! Sends what decoders other than xng decode to the datalink networks
//! (`data/datalink-networks.json`).
//!
//! The person picks, for each network, which decoders supply it. Unlike xng,
//! these decoders can't all send to several places (docker-dumpvdl2 only
//! serves ZeroMQ, docker-acarsdec takes one extra output), so the manager
//! reads their messages and sends each network its own copy, in the format
//! the decoder wrote, over the transport the network takes:
//!
//! - acarsdec and dumphfdl already push JSON to the manager
//!   (`forwarding::spawn_message_ingest`), which hands it to [`offer`].
//! - dumpvdl2 and ACARS Router publish over ZeroMQ ([`crate::zmq_sub`]).
//!   ACARS Router brings in anything it can read: vdlm2dec, and decoders on
//!   other computers.
//!
//! Every message carries the station ID (`XX-KSEA-ACARS`), because decoders
//! ship with the same default on every device. Messages from ACARS Router
//! keep the ID their own decoder gave them.
//!
//! The picks are `preferences.datalink_feeds`:
//! `{"station_id": "XX-KSEA", "networks": {"adsbitalia": ["acarsdec"]}}`.
//! xng's own picks stay in its settings (`datalink_networks::NETWORKS_KEY`).

use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};
use std::sync::{Mutex, MutexGuard, OnceLock};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{lookup_host, TcpStream, UdpSocket};
use tokio::sync::{mpsc, Notify};

use crate::datalink_networks::{by_id, Endpoint};
use crate::domain::AirwavesConfig;
use crate::handlers::apps::{recorded_app_env, recorded_app_ids};
use crate::ports::{ConfigPort, DockerPort};
use crate::AppState;

pub const PREF_KEY: &str = "datalink_feeds";
const ROUTER: &str = "acars-router";

/// Messages waiting for one network address. New ones are dropped after that.
const QUEUE: usize = 500;
/// A message that couldn't be delivered for this long is dropped.
const MAX_AGE: Duration = Duration::from_secs(300);
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
/// A publisher this quiet is connected to again, in case it is gone.
const IDLE: Duration = Duration::from_secs(600);
/// How long a looked-up address is used.
const ADDRESS_TTL: Duration = Duration::from_secs(300);

/// How the manager gets a decoder's messages.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Reads {
    /// The decoder pushes them to the manager; the setting that says so.
    Pushed(&'static str),
    /// The manager subscribes, by mode and port.
    Zmq(&'static [(&'static str, u16)]),
}

/// An app that can supply the networks.
#[derive(Debug)]
pub struct Decoder {
    pub app: &'static str,
    pub modes: &'static [&'static str],
    pub reads: Reads,
}

pub const DECODERS: &[Decoder] = &[
    Decoder { app: "acarsdec", modes: &["acars"], reads: Reads::Pushed("ACARSDEC_COMMAND_EXTRA") },
    Decoder { app: "dumpvdl2", modes: &["vdl2"], reads: Reads::Zmq(&[("vdl2", 5555)]) },
    Decoder { app: "dumphfdl", modes: &["hfdl"], reads: Reads::Pushed("DUMP_HFDL_COMMAND_EXTRA") },
    Decoder {
        app: ROUTER,
        modes: &["acars", "vdl2", "hfdl"],
        reads: Reads::Zmq(&[("acars", 45550), ("vdl2", 45555), ("hfdl", 45556)]),
    },
];

pub fn decoder(app: &str) -> Option<&'static Decoder> {
    DECODERS.iter().find(|d| d.app == app)
}

/// The recorded picks.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Picks {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub station_id: Option<String>,
    /// Decoder apps by network id.
    #[serde(default)]
    pub networks: BTreeMap<String, BTreeSet<String>>,
}

pub fn picks(config: &AirwavesConfig) -> Picks {
    config
        .preferences
        .get(PREF_KEY)
        .and_then(|v| serde_json::from_value(v.clone()).ok())
        .unwrap_or_default()
}

pub fn store(config: &mut AirwavesConfig, picks: &Picks) {
    if !config.preferences.is_object() {
        config.preferences = serde_json::json!({});
    }
    config.preferences[PREF_KEY] = serde_json::to_value(picks).unwrap_or_default();
}

/// Drop a removed app from every network.
pub fn forget(config: &mut AirwavesConfig, app: &str) {
    let mut p = picks(config);
    let before = p.clone();
    p.networks.retain(|_, apps| {
        apps.remove(app);
        !apps.is_empty()
    });
    if p != before {
        store(config, &p);
    }
}

/// The ID these messages are sent under: the one set for them, else xng's.
pub fn station_id(config: &AirwavesConfig, picks: &Picks) -> Option<String> {
    let xng = recorded_app_env(config, crate::xng::APP_ID);
    let clean = |id: &String| crate::xng::normalize_station_id(id).ok();
    picks.station_id.as_ref().and_then(clean).or_else(|| xng.get(crate::xng::STATION_ID_KEY).and_then(clean))
}

/// One decoder's messages on one mode, to one network.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct Key {
    pub network: String,
    pub app: &'static str,
    pub mode: &'static str,
}

/// What is sent where. Empty until a network is picked.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Plan {
    pub station: String,
    pub sends: BTreeMap<Key, Endpoint>,
}

/// Installed decoders only, and nothing without a station ID.
pub fn plan(config: &AirwavesConfig) -> Plan {
    let picks = picks(config);
    let Some(station) = station_id(config, &picks) else {
        return Plan::default();
    };
    let installed = recorded_app_ids(config);
    let mut sends = BTreeMap::new();
    for (id, apps) in &picks.networks {
        let Some(network) = by_id(id) else { continue };
        for d in DECODERS.iter().filter(|d| apps.contains(d.app) && installed.iter().any(|i| i == d.app)) {
            for mode in d.modes {
                if let Some(e) = network.feeds.get(*mode) {
                    sends.insert(Key { network: id.clone(), app: d.app, mode }, e.clone());
                }
            }
        }
    }
    Plan { station, sends }
}

/// Why an installed, running decoder can't supply a network, if it can't.
pub fn blocked(d: &Decoder, env: &HashMap<String, String>) -> Option<String> {
    let Reads::Pushed(setting) = d.reads else { return None };
    let here = env.get(setting).is_some_and(|v| v.contains("airwaves-manager"));
    (!here).then(|| {
        format!("Its {setting} setting no longer sends messages to Airwaves OS. Reinstall it to bring that back.")
    })
}

/// Two picks for one network that would send it the same messages twice:
/// ACARS Router, and a decoder that supplies it.
pub fn doubled(config: &AirwavesConfig, apps: &BTreeSet<String>) -> Option<&'static str> {
    if !apps.contains(ROUTER) {
        return None;
    }
    let names = |env: &HashMap<String, String>, app: &str| {
        env.values().any(|v| v.to_ascii_lowercase().contains(&format!("airwaves-{app}")))
    };
    let router = recorded_app_env(config, ROUTER);
    DECODERS
        .iter()
        .filter(|d| d.app != ROUTER && apps.contains(d.app))
        .find(|d| names(&router, d.app) || names(&recorded_app_env(config, d.app), ROUTER))
        .map(|d| d.app)
}

/// Refuse a change (to the picks or to an app's settings) that would start
/// sending a network the same messages twice.
pub fn check_doubled(old: Option<&AirwavesConfig>, next: &AirwavesConfig) -> Result<(), crate::AppError> {
    let find = |c: &AirwavesConfig| -> BTreeSet<(String, &'static str)> {
        picks(c).networks.into_iter().filter_map(|(id, apps)| Some((id, doubled(c, &apps)?))).collect()
    };
    let before = old.map(find).unwrap_or_default();
    let Some((id, app)) = find(next).into_iter().find(|d| !before.contains(d)) else {
        return Ok(());
    };
    let network = by_id(&id).map_or(id.as_str(), |n| n.name.as_str());
    Err(crate::AppError::BadRequest(format!(
        "ACARS Router would pass on what {app} decodes, so {network} would get it twice. Send from only one of them (Feeds, Datalink networks)."
    )))
}

/// `line` as the networks get it: the decoder's JSON under the station ID.
/// None when it isn't a JSON object.
fn stamped(app: &str, mode: &str, line: &str, station: &str) -> Option<String> {
    let mut json: serde_json::Value = serde_json::from_str(line.trim_matches(|c: char| c == '\0' || c.is_whitespace())).ok()?;
    let root = json.as_object_mut()?;
    // dumpvdl2 and dumphfdl nest everything; acarsdec and vdlm2dec are flat.
    let (object, field) = if root.get(mode).is_some_and(|v| v.is_object()) {
        (root.get_mut(mode)?.as_object_mut()?, "station")
    } else {
        (root, "station_id")
    };
    let own = object.get(field).and_then(|v| v.as_str()).unwrap_or("").trim();
    let keep = app == ROUTER && !own.is_empty() && !own.starts_with("airwaves-");
    if !keep {
        object.insert(field.into(), format!("{station}-{}", mode.to_ascii_uppercase()).into());
    }
    serde_json::to_string(&json).ok()
}

// ---- state --------------------------------------------------------------

/// Messages by minute over the last hour.
#[derive(Debug, Default, Clone)]
struct Hour(VecDeque<(i64, u64)>);

impl Hour {
    fn add(&mut self, minute: i64) {
        match self.0.back_mut() {
            Some((m, n)) if *m == minute => *n += 1,
            _ => self.0.push_back((minute, 1)),
        }
        while self.0.front().is_some_and(|(m, _)| *m <= minute - 60) {
            self.0.pop_front();
        }
    }

    fn total(&self, minute: i64) -> u64 {
        self.0.iter().filter(|(m, _)| *m > minute - 60).map(|(_, n)| n).sum()
    }
}

#[derive(Debug, Default)]
struct Counter {
    sent: Hour,
    error: Option<String>,
}

struct Item {
    key: Key,
    line: String,
    at: Instant,
}

#[derive(Default)]
struct Shared {
    plan: Plan,
    counters: HashMap<Key, Counter>,
    /// Trouble reading a decoder, by app and mode.
    readers: HashMap<(&'static str, &'static str), String>,
    workers: HashMap<String, mpsc::Sender<Item>>,
}

fn shared() -> MutexGuard<'static, Shared> {
    static SHARED: OnceLock<Mutex<Shared>> = OnceLock::new();
    SHARED.get_or_init(Default::default).lock().unwrap_or_else(|e| e.into_inner())
}

fn changed() -> &'static Notify {
    static CHANGED: OnceLock<Notify> = OnceLock::new();
    CHANGED.get_or_init(Notify::new)
}

fn minute() -> i64 {
    chrono::Utc::now().timestamp().div_euclid(60)
}

/// Use these settings from now on. Turning a network off takes effect here,
/// for messages already waiting too.
pub fn apply(config: &AirwavesConfig) {
    let next = plan(config);
    let mut s = shared();
    if s.plan == next {
        return;
    }
    s.counters.retain(|k, _| next.sends.contains_key(k));
    s.plan = next;
    drop(s);
    changed().notify_one();
}

fn is_on(key: &Key, endpoint: &Endpoint) -> bool {
    shared().plan.sends.get(key) == Some(endpoint)
}

fn sent(key: &Key) {
    let mut s = shared();
    let c = s.counters.entry(key.clone()).or_default();
    c.sent.add(minute());
    c.error = None;
}

fn failed(key: &Key, error: String) {
    shared().counters.entry(key.clone()).or_default().error = Some(error);
}

/// What a network got from a decoder on a mode, for the API.
#[derive(Debug, Default, PartialEq)]
pub struct Delivery {
    pub sent_last_hour: u64,
    pub error: Option<String>,
}

pub fn delivery(network: &str, app: &'static str, mode: &'static str) -> Delivery {
    let s = shared();
    let key = Key { network: network.into(), app, mode };
    let c = s.counters.get(&key);
    Delivery {
        sent_last_hour: c.map_or(0, |c| c.sent.total(minute())),
        error: s.readers.get(&(app, mode)).cloned().or_else(|| c.and_then(|c| c.error.clone())),
    }
}

/// A message a decoder made. Queued for every network picked for it.
pub fn offer(app: &str, mode: &str, line: &str) {
    let mut s = shared();
    let targets: Vec<(Key, Endpoint)> = s
        .plan
        .sends
        .iter()
        .filter(|(k, _)| k.app == app && k.mode == mode)
        .map(|(k, e)| (k.clone(), e.clone()))
        .collect();
    if targets.is_empty() {
        return;
    }
    let Some(line) = stamped(app, mode, line, &s.plan.station) else {
        return;
    };
    for (key, endpoint) in targets {
        let item = Item { key, line: line.clone(), at: Instant::now() };
        let id = crate::datalink_networks::target(&endpoint);
        let worker = s.workers.entry(id).or_insert_with(|| {
            let (tx, rx) = mpsc::channel(QUEUE);
            tokio::spawn(send_all(endpoint, rx));
            tx
        });
        if let Err(mpsc::error::TrySendError::Full(item)) = worker.try_send(item) {
            s.counters.entry(item.key).or_default().error =
                Some("Messages come in faster than this network takes them.".into());
        }
    }
}

// ---- sending ------------------------------------------------------------

/// One network address: its queue, one at a time.
async fn send_all(endpoint: Endpoint, mut rx: mpsc::Receiver<Item>) {
    if endpoint.protocol == "tcp" {
        send_tcp(endpoint, &mut rx).await
    } else {
        send_udp(endpoint, &mut rx).await
    }
}

async fn send_udp(e: Endpoint, rx: &mut mpsc::Receiver<Item>) {
    let mut to: Option<(UdpSocket, Instant)> = None;
    while let Some(item) = rx.recv().await {
        if item.at.elapsed() > MAX_AGE || !is_on(&item.key, &e) {
            continue;
        }
        if to.as_ref().is_none_or(|(_, at)| at.elapsed() > ADDRESS_TTL) {
            match udp_socket(&e).await {
                Ok(s) => to = Some((s, Instant::now())),
                // Keep the old address while the lookup fails.
                Err(err) if to.is_none() => {
                    failed(&item.key, format!("Can't reach {}: {err}", e.host));
                    continue;
                }
                Err(_) => {
                    if let Some((_, at)) = &mut to {
                        *at = Instant::now();
                    }
                }
            }
        }
        let Some((socket, _)) = &to else { continue };
        // The lookup takes time: check again that it is still wanted.
        if !is_on(&item.key, &e) {
            continue;
        }
        match socket.send(item.line.as_bytes()).await {
            Ok(_) => sent(&item.key),
            Err(err) => {
                failed(&item.key, format!("Can't send to {}: {err}", e.host));
                to = None;
            }
        }
    }
}

async fn udp_socket(e: &Endpoint) -> std::io::Result<UdpSocket> {
    let mut last = std::io::Error::other("no address found");
    for addr in lookup_host((e.host.as_str(), e.port)).await? {
        let any = if addr.is_ipv4() { "0.0.0.0:0" } else { "[::]:0" };
        let socket = UdpSocket::bind(any).await?;
        match socket.connect(addr).await {
            Ok(()) => return Ok(socket),
            Err(err) => last = err,
        }
    }
    Err(last)
}

async fn send_tcp(e: Endpoint, rx: &mut mpsc::Receiver<Item>) {
    let mut conn: Option<TcpStream> = None;
    let mut tick = tokio::time::interval(Duration::from_secs(5));
    let mut buf = [0u8; 256];
    loop {
        let item = tokio::select! {
            item = rx.recv() => match item { Some(i) => i, None => return },
            // The network hung up, or sent something (ignored).
            closed = async {
                match conn.as_mut() {
                    Some(c) => !matches!(c.read(&mut buf).await, Ok(n) if n > 0),
                    None => std::future::pending().await,
                }
            } => {
                if closed { conn = None; }
                continue;
            }
            // Hang up once nothing is sent here anymore.
            _ = tick.tick() => {
                if conn.is_some() && !shared().plan.sends.values().any(|x| *x == e) {
                    conn = None;
                }
                continue;
            }
        };
        let mut wait = Duration::from_secs(2);
        let line = format!("{}\n", item.line);
        while item.at.elapsed() < MAX_AGE && is_on(&item.key, &e) {
            let error = match conn.as_mut() {
                Some(c) => match tokio::time::timeout(CONNECT_TIMEOUT, c.write_all(line.as_bytes())).await {
                    Ok(Ok(())) => {
                        sent(&item.key);
                        break;
                    }
                    Ok(Err(err)) => err.to_string(),
                    Err(_) => "it stopped answering".into(),
                },
                None => {
                    let to = (e.host.as_str(), e.port);
                    match tokio::time::timeout(CONNECT_TIMEOUT, TcpStream::connect(to)).await {
                        Ok(Ok(c)) => {
                            conn = Some(c);
                            continue;
                        }
                        Ok(Err(err)) => err.to_string(),
                        Err(_) => "no answer".into(),
                    }
                }
            };
            conn = None;
            failed(&item.key, format!("Can't reach {}: {error}", e.host));
            tokio::time::sleep(wait).await;
            wait = (wait * 2).min(Duration::from_secs(60));
        }
    }
}

// ---- reading ------------------------------------------------------------

/// Follow one ZeroMQ output, connecting again whenever it drops.
async fn read_zmq(app: &'static str, mode: &'static str, host: String, port: u16) {
    loop {
        let error = match read_once(app, mode, &host, port).await {
            Ok(()) => continue, // Quiet for long: connect again.
            Err(e) => e,
        };
        shared().readers.insert((app, mode), format!("Can't read messages from {app}: {error}"));
        tokio::time::sleep(Duration::from_secs(5)).await;
    }
}

async fn read_once(app: &'static str, mode: &'static str, host: &str, port: u16) -> std::io::Result<()> {
    let late = |_| std::io::Error::other("no answer");
    let io = tokio::time::timeout(CONNECT_TIMEOUT, TcpStream::connect((host, port))).await.map_err(late)??;
    let mut sub = tokio::time::timeout(CONNECT_TIMEOUT, crate::zmq_sub::Subscriber::open(io)).await.map_err(late)??;
    shared().readers.remove(&(app, mode));
    while let Ok(message) = tokio::time::timeout(IDLE, sub.next()).await {
        for line in String::from_utf8_lossy(&message?).lines() {
            offer(app, mode, line);
        }
    }
    Ok(())
}

/// The ZeroMQ outputs the plan reads.
fn wanted(plan: &Plan) -> BTreeMap<(&'static str, &'static str), u16> {
    plan.sends
        .keys()
        .filter_map(|k| match decoder(k.app)?.reads {
            Reads::Zmq(ports) => ports.iter().find(|(m, _)| *m == k.mode).map(|(_, p)| ((k.app, k.mode), *p)),
            Reads::Pushed(_) => None,
        })
        .collect()
}

/// Follow the settings: at start, on every change made here, and every few
/// seconds for changes made elsewhere (an app removed, a restore).
pub fn spawn(state: AppState) {
    tokio::spawn(async move {
        let mut readers: HashMap<(&'static str, &'static str), tokio::task::JoinHandle<()>> = HashMap::new();
        loop {
            if let Ok(config) = state.config.read_config().await {
                apply(&config);
            }
            let wanted = wanted(&shared().plan);
            readers.retain(|k, task| {
                let keep = wanted.contains_key(k);
                if !keep {
                    task.abort();
                    shared().readers.remove(k);
                }
                keep
            });
            for (k, port) in wanted {
                readers
                    .entry(k)
                    .or_insert_with(|| tokio::spawn(read_zmq(k.0, k.1, format!("airwaves-{}", k.0), port)));
            }
            tokio::select! {
                _ = changed().notified() => {}
                _ = tokio::time::sleep(Duration::from_secs(15)) => {}
            }
        }
    });
}

/// Container state by app id ("running", "exited", ...).
pub async fn states(state: &AppState) -> HashMap<String, String> {
    state
        .docker
        .list_containers()
        .await
        .unwrap_or_default()
        .into_iter()
        .filter_map(|c| {
            let id = c.name.trim_start_matches('/').strip_prefix("airwaves-")?.to_string();
            Some((id, c.state))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use tokio::io::AsyncBufReadExt;

    fn config(apps: serde_json::Value, feeds: serde_json::Value) -> AirwavesConfig {
        serde_json::from_value(json!({
            "version":1,"device":{"id":"node1","name":"station","hostname":"host"},
            "station":{"latitude":0.0,"longitude":0.0,"altitude_m":0,"operator":""},
            "network":{"mode":"dhcp"},
            "services":{"gateway":{"enabled":true},"manager":{"enabled":true}},
            "apps":apps,"preferences":{PREF_KEY:feeds}
        }))
        .unwrap()
    }

    fn all() -> serde_json::Value {
        json!([{"id":"acarsdec"},{"id":"dumpvdl2"},{"id":"dumphfdl"},{"id":"acars-router"}])
    }

    #[test]
    fn plan_needs_a_pick_an_installed_app_and_a_station_id() {
        assert_eq!(plan(&config(all(), json!(null))), Plan::default());
        let feeds = json!({"station_id":"xx-test","networks":{"adsbitalia":["acarsdec","dumphfdl"]}});
        let p = plan(&config(all(), feeds.clone()));
        assert_eq!(p.station, "XX-TEST");
        let sends: Vec<_> = p.sends.iter().map(|(k, e)| (k.app, k.mode, crate::datalink_networks::target(e))).collect();
        assert_eq!(
            sends,
            [
                ("acarsdec", "acars", "udp://feed.adsbitalia.it:5550".to_string()),
                ("dumphfdl", "hfdl", "tcp://feed.adsbitalia.it:5556".to_string()),
            ]
        );
        assert_eq!(plan(&config(json!([{"id":"acarsdec"}]), feeds)).sends.len(), 1);
        let unnamed = json!({"networks":{"adsbitalia":["acarsdec"]}});
        assert!(plan(&config(all(), unnamed.clone())).sends.is_empty());
        // xng's station ID is used when none is set here.
        let apps = json!([{"id":"acarsdec"},{"id":"xng","env":{"XNG_STATION_ID":"xx-ours"}}]);
        assert_eq!(plan(&config(apps, unnamed)).station, "XX-OURS");
    }

    #[test]
    fn router_brings_every_mode_over_zeromq() {
        let p = plan(&config(all(), json!({"station_id":"XX","networks":{"adsbitalia":["acars-router","dumpvdl2"]}})));
        assert_eq!(p.sends.len(), 4);
        assert_eq!(
            wanted(&p).into_iter().collect::<Vec<_>>(),
            [
                (("acars-router", "acars"), 45550),
                (("acars-router", "hfdl"), 45556),
                (("acars-router", "vdl2"), 45555),
                (("dumpvdl2", "vdl2"), 5555),
            ]
        );
    }

    #[test]
    fn removed_apps_are_forgotten() {
        let mut c = config(all(), json!({"station_id":"XX","networks":{"adsbitalia":["acarsdec","dumpvdl2"]}}));
        forget(&mut c, "acarsdec");
        assert_eq!(picks(&c).networks["adsbitalia"], BTreeSet::from(["dumpvdl2".to_string()]));
        forget(&mut c, "dumpvdl2");
        assert!(picks(&c).networks.is_empty());
        assert_eq!(picks(&c).station_id.as_deref(), Some("XX"));
    }

    #[test]
    fn a_decoder_behind_the_router_is_not_sent_twice() {
        let both = BTreeSet::from(["acars-router".to_string(), "acarsdec".to_string(), "dumpvdl2".to_string()]);
        assert_eq!(doubled(&config(all(), json!(null)), &both), None);
        let pushes = json!([{"id":"acarsdec","env":{"OUTPUT_SERVER":"airwaves-acars-router"}},{"id":"acars-router"}]);
        assert_eq!(doubled(&config(pushes, json!(null)), &both), Some("acarsdec"));
        let pulls = json!([{"id":"dumpvdl2"},{"id":"acars-router","env":{"AR_RECV_ZMQ_VDLM2":"airwaves-dumpvdl2:5555"}}]);
        assert_eq!(doubled(&config(pulls.clone(), json!(null)), &both), Some("dumpvdl2"));
        let alone = BTreeSet::from(["dumpvdl2".to_string()]);
        assert_eq!(doubled(&config(pulls.clone(), json!(null)), &alone), None);

        // Connecting the two later is refused as well, through any settings change.
        let feeds = json!({"station_id":"XX","networks":{"adsbitalia":["acars-router","dumpvdl2"]}});
        let apart = config(json!([{"id":"dumpvdl2"},{"id":"acars-router"}]), feeds.clone());
        let router = |source: &str| crate::domain::CatalogApp {
            id: "acars-router".into(),
            env: HashMap::from([("AR_RECV_ZMQ_VDLM2".to_string(), source.to_string())]),
            ..Default::default()
        };
        let err = crate::routes::check_apps(&apart, &router("airwaves-dumpvdl2:5555"), &[]).unwrap_err();
        assert!(err.to_string().contains("ADSB Italia would get it twice"), "{err}");
        assert!(crate::routes::check_apps(&apart, &router("192.168.1.20:45555"), &[]).is_ok());
        // One that is already there doesn't block other changes.
        let joined = config(pulls, feeds);
        assert!(check_doubled(Some(&joined), &joined).is_ok());
    }

    #[test]
    fn messages_go_out_under_the_station_id() {
        let get = |app: &str, mode: &str, line: &str| -> serde_json::Value {
            serde_json::from_str(&stamped(app, mode, line, "XX-TEST").unwrap()).unwrap()
        };
        let acars = get("acarsdec", "acars", r#"{"timestamp":1623948123.5,"station_id":"airwaves-acarsdec","freq":131.55,"text":"HI"}"#);
        assert_eq!(acars, json!({"timestamp":1623948123.5,"station_id":"XX-TEST-ACARS","freq":131.55,"text":"HI"}));
        let vdl2 = get("dumpvdl2", "vdl2", "{\"vdl2\":{\"freq\":136975000,\"station\":\"airwaves-dumpvdl2\"}}\n\0");
        assert_eq!(vdl2["vdl2"], json!({"freq":136975000,"station":"XX-TEST-VDL2"}));
        // dumphfdl without a station of its own.
        assert_eq!(get("dumphfdl", "hfdl", r#"{"hfdl":{}}"#)["hfdl"]["station"], "XX-TEST-HFDL");
        // ACARS Router keeps the names its decoders gave, but not our defaults.
        assert_eq!(get("acars-router", "vdl2", r#"{"station_id":"KE-ROOF","text":""}"#)["station_id"], "KE-ROOF");
        assert_eq!(get("acars-router", "acars", r#"{"station_id":"airwaves-acarsdec"}"#)["station_id"], "XX-TEST-ACARS");
        assert!(stamped("acarsdec", "acars", "not json", "XX").is_none());
        assert!(stamped("acarsdec", "acars", "[1]", "XX").is_none());
    }

    #[test]
    fn changed_output_settings_are_named() {
        let env = |v: &str| HashMap::from([("ACARSDEC_COMMAND_EXTRA".to_string(), v.to_string())]);
        let d = decoder("acarsdec").unwrap();
        assert_eq!(blocked(d, &env("--output=json:udp:host=airwaves-manager,port=5555")), None);
        assert!(blocked(d, &env("")).unwrap().contains("ACARSDEC_COMMAND_EXTRA"));
        assert_eq!(blocked(decoder("dumpvdl2").unwrap(), &HashMap::new()), None);
    }

    #[test]
    fn an_hour_forgets() {
        let mut h = Hour::default();
        h.add(100);
        h.add(100);
        h.add(130);
        assert_eq!(h.total(130), 3);
        assert_eq!(h.total(160), 1);
        assert_eq!(h.total(200), 0);
    }

    /// The one test that uses the shared state: UDP, TCP across a reconnect,
    /// a ZeroMQ publisher, and turning a network off.
    #[tokio::test]
    async fn delivers_over_udp_and_tcp_until_turned_off() {
        async fn soon<F: std::future::Future>(f: F) -> F::Output {
            tokio::time::timeout(Duration::from_secs(20), f).await.expect("timed out")
        }
        let udp = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let tcp = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let publisher = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let at = |port: u16, protocol: &str| Endpoint { host: "127.0.0.1".into(), port, protocol: protocol.into() };
        let key = |app, mode| Key { network: "adsbitalia".into(), app, mode };
        let udp_at = at(udp.local_addr().unwrap().port(), "udp");
        shared().plan = Plan {
            station: "XX".into(),
            sends: BTreeMap::from([
                (key("acarsdec", "acars"), udp_at.clone()),
                (key("dumpvdl2", "vdl2"), udp_at),
                (key("dumphfdl", "hfdl"), at(tcp.local_addr().unwrap().port(), "tcp")),
            ]),
        };

        offer("acarsdec", "acars", r#"{"text":"one"}"#);
        offer("ais-catcher", "ais", r#"{"mmsi":1}"#);
        let mut buf = [0u8; 2048];
        let n = soon(udp.recv(&mut buf)).await.unwrap();
        assert_eq!(&buf[..n], br#"{"text":"one","station_id":"XX-ACARS"}"#);

        offer("dumphfdl", "hfdl", r#"{"hfdl":{"n":1}}"#);
        let (c, _) = soon(tcp.accept()).await.unwrap();
        let mut lines = tokio::io::BufReader::new(c).lines();
        assert!(soon(lines.next_line()).await.unwrap().unwrap().contains("XX-HFDL"));
        // The network hangs up. The next message goes out on a new connection.
        drop(lines);
        tokio::time::sleep(Duration::from_millis(200)).await;
        offer("dumphfdl", "hfdl", r#"{"hfdl":{"n":2}}"#);
        let (c, _) = soon(tcp.accept()).await.unwrap();
        let mut lines = tokio::io::BufReader::new(c).lines();
        assert!(soon(lines.next_line()).await.unwrap().unwrap().contains("\"n\":2"));

        let port = publisher.local_addr().unwrap().port();
        let reader = tokio::spawn(read_zmq("dumpvdl2", "vdl2", "127.0.0.1".into(), port));
        let (mut p, _) = soon(publisher.accept()).await.unwrap();
        let mut hello = [0u8; 64];
        p.read_exact(&mut hello).await.unwrap();
        p.write_all(&hello).await.unwrap();
        let mut ready = [0u8; 27];
        p.read_exact(&mut ready).await.unwrap();
        p.write_all(&ready).await.unwrap();
        let message = br#"{"vdl2":{"n":3}}"#;
        p.write_all(&[0, message.len() as u8]).await.unwrap();
        p.write_all(message).await.unwrap();
        let n = soon(udp.recv(&mut buf)).await.unwrap();
        assert!(String::from_utf8_lossy(&buf[..n]).contains("XX-VDL2"));
        reader.abort();
        assert_eq!(delivery("adsbitalia", "dumphfdl", "hfdl"), Delivery { sent_last_hour: 2, error: None });

        shared().plan = Plan::default();
        offer("acarsdec", "acars", r#"{"text":"two"}"#);
        assert!(tokio::time::timeout(Duration::from_millis(300), udp.recv(&mut buf)).await.is_err());
    }

    /// Against a real libzmq publisher: `ZMQ_TEST_PORT=... cargo test -- --ignored libzmq`.
    #[tokio::test]
    #[ignore]
    async fn reads_a_libzmq_publisher() {
        let port: u16 = std::env::var("ZMQ_TEST_PORT").unwrap().parse().unwrap();
        let io = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
        let mut sub = crate::zmq_sub::Subscriber::open(io).await.unwrap();
        for size in [2usize, 5000] {
            loop {
                let m = tokio::time::timeout(Duration::from_secs(20), sub.next()).await.unwrap().unwrap();
                if m.len() == size { break; }
            }
        }
    }
}
