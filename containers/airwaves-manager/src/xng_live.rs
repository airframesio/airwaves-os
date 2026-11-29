//! Follows the running xng app, so the default decoder shows up everywhere in
//! the control app: its decoded messages go to Live Messages and the message
//! stats, and its aircraft and vessels go to the map.
//!
//! xng serves its own dashboard on port 8080 inside the Docker network
//! (`outputs.http` in the station file the manager writes). The manager reads:
//!
//! - `GET /api/state?messages=0`: the entities and per-mode totals, without
//!   the message log. Message counts come from the totals, so they include
//!   messages the log leaves out (Iridium link housekeeping).
//! - `GET /api/messages?after=<id>`: new log entries since the last poll.
//!
//! xng releases without `/api/messages` ignore `messages=0` and return the
//! whole log with the state; the manager then reads new entries from that
//! instead, polling less often since the response is much larger.

use std::collections::{BTreeMap, VecDeque};
use std::sync::{Arc, LazyLock, Mutex};
use std::time::{Duration, Instant};

use serde_json::Value;
use tokio::sync::broadcast;

use crate::domain::{DecodedMessage, ForwardingStats};
use crate::handlers::tracking::Vehicle;
use crate::ws::Event;

/// xng's HTTP output inside the Docker network; `AIRWAVES_XNG_URL`
/// overrides it (development outside Docker).
fn base_url() -> String {
    std::env::var("AIRWAVES_XNG_URL")
        .ok()
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "http://airwaves-xng:8080".to_string())
}
const POLL: Duration = Duration::from_secs(5);
const LEGACY_POLL: Duration = Duration::from_secs(15);
const OFFLINE_POLL: Duration = Duration::from_secs(30);
/// Entities older than this (xng stopped answering) are not shown.
const STALE_AFTER: Duration = Duration::from_secs(45);
/// Log entries taken when following starts or xng restarts.
const BACKFILL: u64 = 50;
const BUFFER_CAP: usize = 1000;

struct Entities {
    at: Instant,
    aircraft: Vec<Value>,
    vessels: Vec<Value>,
}

static LATEST: LazyLock<Mutex<Option<Entities>>> = LazyLock::new(|| Mutex::new(None));

/// The map's vehicles from xng's last answer, or None when xng isn't running
/// (or hasn't answered recently).
pub fn vehicles() -> Option<Vec<Vehicle>> {
    let latest = LATEST.lock().unwrap_or_else(|e| e.into_inner());
    let e = latest.as_ref().filter(|e| e.at.elapsed() < STALE_AFTER)?;
    let mut out: Vec<Vehicle> = e.aircraft.iter().filter_map(aircraft_vehicle).collect();
    out.extend(e.vessels.iter().filter_map(vessel_vehicle));
    Some(out)
}

#[derive(Default)]
struct Follower {
    /// xng's start time; a change means it restarted and ids began again.
    started: Option<u64>,
    last_id: u64,
    totals: BTreeMap<String, u64>,
    legacy: bool,
}

pub fn spawn(
    buffer: Arc<Mutex<VecDeque<DecodedMessage>>>,
    stats: Arc<Mutex<ForwardingStats>>,
    events_tx: broadcast::Sender<Event>,
) {
    tokio::spawn(async move {
        let client = match reqwest::Client::builder()
            .timeout(Duration::from_secs(4))
            .build()
        {
            Ok(c) => c,
            Err(e) => {
                tracing::error!("xng follower disabled: {e}");
                return;
            }
        };
        let hostname = crate::forwarding::device_hostname();
        let mut f = Follower::default();
        loop {
            let wait = match poll(&client, &mut f, &hostname, &buffer, &stats, &events_tx).await {
                Ok(()) if f.legacy => LEGACY_POLL,
                Ok(()) => POLL,
                Err(e) => {
                    if f.started.is_some() {
                        tracing::info!("xng follower: xng stopped answering ({e})");
                    }
                    f = Follower::default();
                    OFFLINE_POLL
                }
            };
            tokio::time::sleep(wait).await;
        }
    });
}

async fn get_json(client: &reqwest::Client, path: &str) -> Result<Value, String> {
    let resp = client
        .get(format!("{}{path}", base_url()))
        .send()
        .await
        .map_err(|e| e.to_string())?
        .error_for_status()
        .map_err(|e| e.to_string())?;
    resp.json::<Value>().await.map_err(|e| e.to_string())
}

async fn poll(
    client: &reqwest::Client,
    f: &mut Follower,
    hostname: &str,
    buffer: &Arc<Mutex<VecDeque<DecodedMessage>>>,
    stats: &Arc<Mutex<ForwardingStats>>,
    events_tx: &broadcast::Sender<Event>,
) -> Result<(), String> {
    let state = get_json(client, "/api/state?messages=0").await?;
    let started = state["started"].as_u64();
    if f.started.is_some() && started != f.started {
        tracing::info!("xng follower: xng restarted");
        *f = Follower {
            legacy: f.legacy,
            ..Follower::default()
        };
    }
    let first = f.started.is_none();
    if first {
        tracing::info!(
            "xng follower: following xng {}",
            state["version"].as_str().unwrap_or("?")
        );
    }
    f.started = started;

    *LATEST.lock().unwrap_or_else(|e| e.into_inner()) = Some(Entities {
        at: Instant::now(),
        aircraft: state["aircraft"].as_array().cloned().unwrap_or_default(),
        vessels: state["vessels"].as_array().cloned().unwrap_or_default(),
    });

    // Counts: the growth of xng's per-mode totals since the last poll.
    let totals = totals_of(&state["totals"]);
    if !first {
        for (mode, n) in &totals {
            let before = f.totals.get(mode).copied().unwrap_or(0);
            crate::message_stats::record("xng", mode, n.saturating_sub(before));
        }
    }
    f.totals = totals;

    // The message log: a cursor on xng releases that have one, else the log
    // that came with the state.
    let entries: Vec<Value> = if f.legacy {
        legacy_entries(&state, f, first)
    } else {
        let path = if first {
            format!("/api/messages?limit={BACKFILL}")
        } else {
            format!("/api/messages?after={}&limit=500", f.last_id)
        };
        match get_json(client, &path).await {
            Ok(v) if v.get("last_id").is_some() => {
                v["messages"].as_array().cloned().unwrap_or_default()
            }
            _ => {
                tracing::info!(
                    "xng follower: this xng has no message cursor; reading the state log"
                );
                f.legacy = true;
                let full = get_json(client, "/api/state").await?;
                legacy_entries(&full, f, true)
            }
        }
    };

    let messages: Vec<DecodedMessage> = entries
        .iter()
        .filter(|e| e["id"].as_u64().is_some_and(|id| id > f.last_id))
        .filter_map(|e| to_decoded(e, f.started.unwrap_or(0), hostname))
        .collect();
    if let Some(max) = entries.iter().filter_map(|e| e["id"].as_u64()).max() {
        f.last_id = f.last_id.max(max);
    }
    if messages.is_empty() {
        return Ok(());
    }

    {
        let mut s = stats.lock().unwrap_or_else(|e| e.into_inner());
        s.messages_received += messages.len() as u64;
        s.last_received = Some(chrono::Utc::now().to_rfc3339());
    }
    // One event per message type and poll is enough for the UI to refresh.
    let mut announced = std::collections::HashSet::new();
    for m in &messages {
        if announced.insert(m.message_type.clone()) {
            let _ = events_tx.send(Event::MessageReceived {
                source_node: m.source_node.clone(),
                decoder: m.decoder.clone(),
                message_type: m.message_type.clone(),
            });
        }
    }
    let mut b = buffer.lock().unwrap_or_else(|e| e.into_inner());
    for m in messages {
        b.push_back(m);
        while b.len() > BUFFER_CAP {
            b.pop_front();
        }
    }
    Ok(())
}

/// New entries from a full `/api/state` (newest first there), oldest first.
fn legacy_entries(state: &Value, f: &Follower, first: bool) -> Vec<Value> {
    let mut list: Vec<Value> = state["messages"].as_array().cloned().unwrap_or_default();
    list.reverse();
    if first {
        let skip = list.len().saturating_sub(BACKFILL as usize);
        list.drain(..skip);
        list
    } else {
        list.into_iter()
            .filter(|e| e["id"].as_u64().is_some_and(|id| id > f.last_id))
            .collect()
    }
}

fn totals_of(v: &Value) -> BTreeMap<String, u64> {
    v.as_object()
        .map(|o| {
            o.iter()
                .filter_map(|(k, v)| Some((k.clone(), v.as_u64()?)))
                .collect()
        })
        .unwrap_or_default()
}

/// One xng log entry (`{id, t, mode, freq, text, detail}`) as a Live Messages row.
fn to_decoded(e: &Value, started: u64, hostname: &str) -> Option<DecodedMessage> {
    let id = e["id"].as_u64()?;
    let mode = e["mode"].as_str().unwrap_or("unknown").to_ascii_lowercase();
    let frequency = e["freq"]
        .as_f64()
        .filter(|hz| *hz > 0.0)
        .map(|hz| format!("{:.3} MHz", hz / 1e6));
    let signal_level = e
        .pointer("/detail/signal/rssi_db")
        .and_then(Value::as_f64)
        .map(|v| (v * 10.0).round() / 10.0);
    Some(DecodedMessage {
        id: format!("xng-{started}-{id}"),
        timestamp: e["t"]
            .as_str()
            .map(str::to_string)
            .unwrap_or_else(|| chrono::Utc::now().to_rfc3339()),
        source_node: hostname.to_string(),
        decoder: "xng".to_string(),
        message_type: mode,
        frequency,
        signal_level,
        raw: e["text"].as_str().unwrap_or_default().to_string(),
        metadata: e.get("detail").cloned().unwrap_or(Value::Null),
    })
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

fn aircraft_vehicle(a: &Value) -> Option<Vehicle> {
    let lat = num(&a["lat"])?;
    let lon = num(&a["lon"])?;
    let id = text(&a["icao"])
        .map(|s| s.to_lowercase())
        .or_else(|| text(&a["id"]))?;
    Some(Vehicle {
        callsign: text(&a["flight"])
            .or_else(|| text(&a["reg"]))
            .unwrap_or_else(|| id.to_uppercase()),
        id,
        vehicle_type: "aircraft".to_string(),
        lat,
        lng: lon,
        // "ground" and other non-numbers count as 0 ft.
        altitude: num(&a["alt"]).unwrap_or(0.0),
        speed: num(&a["spd"]).unwrap_or(0.0),
        heading: num(&a["trk"]).unwrap_or(0.0),
        source: "xng".to_string(),
        mmsi: None,
        ship_type: None,
        category: text(&a["category"]),
        aircraft_type: text(&a["actype"]),
        length: None,
    })
}

fn vessel_vehicle(v: &Value) -> Option<Vehicle> {
    let lat = num(&v["lat"])?;
    let lon = num(&v["lon"])?;
    let mmsi = v["mmsi"]
        .as_u64()
        .map(|n| format!("{n:09}"))
        .or_else(|| text(&v["mmsi"]))?;
    Some(Vehicle {
        callsign: text(&v["name"]).unwrap_or_else(|| mmsi.clone()),
        id: mmsi.clone(),
        vehicle_type: "ship".to_string(),
        lat,
        lng: lon,
        altitude: 0.0,
        speed: num(&v["sog"]).unwrap_or(0.0),
        // AIS "not available" course is 360.
        heading: num(&v["cog"]).filter(|c| *c < 360.0).unwrap_or(0.0),
        source: "xng".to_string(),
        mmsi: Some(mmsi),
        ship_type: v["shiptype"].as_u64().filter(|t| *t > 0),
        category: None,
        aircraft_type: None,
        length: num(&v["length"]).filter(|l| *l > 0.0 && *l < 1000.0),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn maps_log_entries() {
        let e = json!({
            "id": 7, "t": "2026-11-29T01:00:00+00:00", "mode": "ACARS", "freq": 131550000u64,
            "text": "ACARS .N123AB H1 ...", "detail": { "signal": { "rssi_db": -21.5 } }
        });
        let m = to_decoded(&e, 1700, "airwaves-abc").unwrap();
        assert_eq!(m.id, "xng-1700-7");
        assert_eq!(m.decoder, "xng");
        assert_eq!(m.message_type, "acars");
        assert_eq!(m.frequency.as_deref(), Some("131.550 MHz"));
        assert_eq!(m.signal_level, Some(-21.5));
        assert_eq!(m.source_node, "airwaves-abc");
    }

    #[test]
    fn maps_entities() {
        let a = json!({ "id": "A1B2C3", "icao": "A1B2C3", "flight": "UAL1 ", "lat": 37.6, "lon": -122.4, "alt": 12000, "spd": 250.0, "trk": 90.0, "actype": "B738" });
        let v = aircraft_vehicle(&a).unwrap();
        assert_eq!(v.id, "a1b2c3");
        assert_eq!(v.callsign, "UAL1");
        assert_eq!(v.altitude, 12000.0);
        assert_eq!(v.aircraft_type.as_deref(), Some("B738"));
        // ACARS-only aircraft have no position and stay off the map.
        assert!(aircraft_vehicle(&json!({ "id": "N123AB", "reg": "N123AB" })).is_none());
        // On the ground.
        let g =
            aircraft_vehicle(&json!({ "icao": "ABC123", "lat": 1.0, "lon": 2.0, "alt": "ground" }))
                .unwrap();
        assert_eq!(g.altitude, 0.0);

        let s = json!({ "mmsi": 366998410u64, "name": "BAY TRADER", "lat": 37.8, "lon": -122.4, "sog": 12.1, "cog": 360.0, "shiptype": 70, "length": 180 });
        let v = vessel_vehicle(&s).unwrap();
        assert_eq!(v.mmsi.as_deref(), Some("366998410"));
        assert_eq!(v.heading, 0.0);
        assert_eq!(v.ship_type, Some(70));
        assert_eq!(v.length, Some(180.0));
    }

    #[test]
    fn legacy_log_is_reversed_and_filtered() {
        let state = json!({ "messages": [ { "id": 3 }, { "id": 2 }, { "id": 1 } ] });
        let f = Follower {
            last_id: 1,
            ..Follower::default()
        };
        let ids: Vec<u64> = legacy_entries(&state, &f, false)
            .iter()
            .map(|e| e["id"].as_u64().unwrap())
            .collect();
        assert_eq!(ids, vec![2, 3]);
        let ids: Vec<u64> = legacy_entries(&state, &Follower::default(), true)
            .iter()
            .map(|e| e["id"].as_u64().unwrap())
            .collect();
        assert_eq!(ids, vec![1, 2, 3]);
    }
}
