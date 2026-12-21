//! Follows the running xng app, so the default decoder shows up everywhere in
//! the control app: its decoded messages go to Live Messages and the message
//! stats, and its aircraft, vessels, radiosondes, beacons, mesh nodes and
//! Iridium satellites, ring-alert beams and terminal fixes go to the map.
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
pub(crate) fn base_url() -> String {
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
/// Log entries per `/api/messages` call (xng's maximum), and pages per poll.
const PAGE: usize = 500;
const MAX_PAGES: usize = 4;

struct Entities {
    at: Instant,
    aircraft: Vec<Value>,
    vessels: Vec<Value>,
    /// Radiosondes, ADS-L, COSPAS-SARSAT and DSC positions.
    beacons: Vec<Value>,
    mesh_nodes: Vec<Value>,
    iridium_devices: Vec<Value>,
    /// Satellites from Iridium ring alerts (xng `iridium_sats`).
    iridium_sats: Vec<Value>,
    /// Ring-alert beam footprints on the ground (xng `iridium_rings`).
    iridium_rings: Vec<Value>,
}

static LATEST: LazyLock<Mutex<Option<Entities>>> = LazyLock::new(|| Mutex::new(None));

/// The map's vehicles from xng's last answer, or None when xng isn't running
/// (or hasn't answered recently).
pub fn vehicles() -> Option<Vec<Vehicle>> {
    let latest = LATEST.lock().unwrap_or_else(|e| e.into_inner());
    let e = latest.as_ref().filter(|e| e.at.elapsed() < STALE_AFTER)?;
    let mut out: Vec<Vehicle> = e.aircraft.iter().filter_map(aircraft_vehicle).collect();
    out.extend(e.vessels.iter().filter_map(vessel_vehicle));
    let now = now_s();
    out.extend(e.beacons.iter().filter_map(|b| beacon_vehicle(b, now)));
    out.extend(e.mesh_nodes.iter().filter_map(|m| mesh_vehicle(m, now)));
    out.extend(
        e.iridium_devices
            .iter()
            .filter_map(|i| iridium_vehicle(i, now)),
    );
    out.extend(e.iridium_sats.iter().filter_map(|i| iridium_sat_vehicle(i, now)));
    out.extend(e.iridium_rings.iter().filter_map(|i| iridium_beam_vehicle(i, now)));
    Some(out)
}

/// xng's start time as last seen, and when it was seen to change (kept
/// across the follower's resets, so a crash between polls still counts).
type Starts = (Option<u64>, VecDeque<chrono::DateTime<chrono::Utc>>);
static STARTS: LazyLock<Mutex<Starts>> =
    LazyLock::new(|| Mutex::new((None, VecDeque::new())));

fn note_start(started: Option<u64>) {
    let Some(started) = started else { return };
    let mut s = STARTS.lock().unwrap_or_else(|e| e.into_inner());
    if s.0.is_some_and(|before| before != started) {
        // xng's own start time (Unix seconds), so a late poll doesn't move
        // the restart; the poll time if it doesn't look like one.
        let now = chrono::Utc::now();
        let at = i64::try_from(started)
            .ok()
            .and_then(|t| chrono::DateTime::from_timestamp(t, 0))
            .filter(|t| *t <= now && t.timestamp() > 1_600_000_000)
            .unwrap_or(now);
        s.1.push_back(at);
        while s.1.len() > 500 {
            s.1.pop_front();
        }
    }
    s.0 = Some(started);
}

/// How often xng restarted within `window`, and when it last did.
pub fn restarts(window: chrono::Duration) -> (usize, Option<chrono::DateTime<chrono::Utc>>) {
    let s = STARTS.lock().unwrap_or_else(|e| e.into_inner());
    let since = chrono::Utc::now() - window;
    (s.1.iter().filter(|t| **t >= since).count(), s.1.back().copied())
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
    note_start(started);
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
        beacons: state["beacons"].as_array().cloned().unwrap_or_default(),
        mesh_nodes: state["mesh_nodes"].as_array().cloned().unwrap_or_default(),
        iridium_devices: state["iridium_devices"]
            .as_array()
            .cloned()
            .unwrap_or_default(),
        iridium_sats: state["iridium_sats"].as_array().cloned().unwrap_or_default(),
        iridium_rings: state["iridium_rings"].as_array().cloned().unwrap_or_default(),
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
            format!("/api/messages?after={}&limit={PAGE}", f.last_id)
        };
        match get_json(client, &path).await {
            Ok(v) if v.get("last_id").is_some() => {
                let mut list = v["messages"].as_array().cloned().unwrap_or_default();
                // A busy xng (Iridium ring alerts, ADS-B) logs more than one
                // page per poll: read on, so the follower doesn't fall
                // further behind each poll until xng's log drops entries.
                let mut pages = 1;
                while !first && list.len() == PAGE * pages && pages < MAX_PAGES {
                    let after = list.last().and_then(|e| e["id"].as_u64()).unwrap_or(f.last_id);
                    let more = match get_json(client, &format!("/api/messages?after={after}&limit={PAGE}")).await {
                        Ok(v) => v["messages"].as_array().cloned().unwrap_or_default(),
                        Err(_) => break,
                    };
                    if more.is_empty() {
                        break;
                    }
                    list.extend(more);
                    pages += 1;
                }
                list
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
        crate::fleet_feed::local(&m);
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
        id: crate::event_id::observation(
            "xng",
            e.pointer("/detail/source/sdr/id").and_then(Value::as_str).unwrap_or(""),
            &started.to_string(),
            &format!("{id}:{}", e["t"].as_str().unwrap_or_default()),
        ),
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
        registration: text(&a["reg"]),
        squawk: text(&a["squawk"]).or_else(|| a["squawk"].as_u64().map(|n| format!("{n:04}"))),
        seen: age(&a["seen"], now_s()),
        trail: trail(&a["trail"]),
        country: text(&a["country"]),
        military: a["military"].as_bool().unwrap_or(false),
        ..Default::default()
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
        seen: age(&v["seen"], now_s()),
        trail: trail(&v["trail"]),
        country: text(&v["country"]),
        ..Default::default()
    })
}

fn now_s() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// Seconds since xng's `seen` (a Unix time in seconds).
fn age(seen: &Value, now: u64) -> Option<f64> {
    seen.as_u64().map(|s| now.saturating_sub(s) as f64)
}

/// xng's `trail`: `[[lat, lon], ...]`, oldest first.
fn trail(v: &Value) -> Option<Vec<[f64; 2]>> {
    let points: Vec<[f64; 2]> = v
        .as_array()?
        .iter()
        .filter_map(|p| Some([p.get(0)?.as_f64()?, p.get(1)?.as_f64()?]))
        .collect();
    (points.len() > 1).then_some(points)
}

const FEET_PER_METER: f64 = 3.28084;

/// Copies the named fields that are present into a details map.
fn details_of(v: &Value, keys: &[&str]) -> Option<serde_json::Map<String, Value>> {
    let map: serde_json::Map<String, Value> = keys
        .iter()
        .filter_map(|k| {
            v.get(*k)
                .filter(|x| !x.is_null())
                .map(|x| (k.to_string(), x.clone()))
        })
        .collect();
    (!map.is_empty()).then_some(map)
}

/// One of xng's position beacons: a radiosonde, an ADS-L aircraft, or a
/// COSPAS-SARSAT or DSC distress position. Their altitudes are in meters.
fn beacon_vehicle(b: &Value, now: u64) -> Option<Vehicle> {
    let lat = num(&b["lat"])?;
    let lon = num(&b["lon"])?;
    let mode = text(&b["mode"])?.to_ascii_lowercase();
    let id = text(&b["id"]).filter(|i| i != "?")?;
    let vehicle_type = match mode.as_str() {
        "sonde" => "sonde",
        "ads-l" => "aircraft",
        _ => "beacon",
    };
    Some(Vehicle {
        id: format!("{mode}-{id}"),
        callsign: id.clone(),
        vehicle_type: vehicle_type.to_string(),
        lat,
        lng: lon,
        altitude: num(&b["alt"]).map(|m| m * FEET_PER_METER).unwrap_or(0.0),
        source: "xng".to_string(),
        subtype: Some(mode),
        seen: age(&b["seen"], now),
        trail: trail(&b["trail"]),
        details: details_of(b, &["msgs"]),
        ..Default::default()
    })
}

/// A Meshtastic or MeshCore node that has sent its position.
fn mesh_vehicle(m: &Value, now: u64) -> Option<Vehicle> {
    let lat = num(&m["lat"])?;
    let lon = num(&m["lon"])?;
    let id = text(&m["id"])?;
    let proto = text(&m["proto"]).unwrap_or_else(|| "mesh".to_string());
    Some(Vehicle {
        id: format!("{proto}-{id}"),
        callsign: text(&m["name"])
            .or_else(|| text(&m["short"]))
            .unwrap_or_else(|| id.clone()),
        vehicle_type: "mesh".to_string(),
        lat,
        lng: lon,
        altitude: num(&m["alt"]).map(|a| a * FEET_PER_METER).unwrap_or(0.0),
        source: "xng".to_string(),
        subtype: Some(proto),
        seen: age(&m["seen"], now),
        details: details_of(m, &["short", "hw", "hops", "channel", "msgs"]),
        ..Default::default()
    })
}

/// An Iridium terminal's position fix (xng keys them by position, rounded).
fn iridium_vehicle(i: &Value, now: u64) -> Option<Vehicle> {
    let lat = num(&i["lat"])?;
    let lon = num(&i["lon"])?;
    Some(Vehicle {
        id: format!("iridium-{lat:.2},{lon:.2}"),
        callsign: "Iridium terminal".to_string(),
        vehicle_type: "iridium".to_string(),
        lat,
        lng: lon,
        altitude: num(&i["alt_km"])
            .map(|km| km * 1000.0 * FEET_PER_METER)
            .unwrap_or(0.0),
        source: "xng".to_string(),
        subtype: Some("terminal".to_string()),
        seen: age(&i["seen"], now),
        details: details_of(i, &["msg_type"]),
        ..Default::default()
    })
}

/// An Iridium satellite, placed by the ring alerts it broadcasts (`alt` in
/// km; `name` from the TLEs when xng could match it).
fn iridium_sat_vehicle(i: &Value, now: u64) -> Option<Vehicle> {
    let lat = num(&i["lat"])?;
    let lon = num(&i["lon"])?;
    let sat = num(&i["sat"])? as u64;
    Some(Vehicle {
        id: format!("iridium-sat-{sat}"),
        callsign: text(&i["name"]).unwrap_or_else(|| format!("Iridium satellite {sat}")),
        vehicle_type: "iridium".to_string(),
        lat,
        lng: lon,
        altitude: num(&i["alt"])
            .map(|km| km * 1000.0 * FEET_PER_METER)
            .unwrap_or(0.0),
        source: "xng".to_string(),
        subtype: Some("satellite".to_string()),
        seen: age(&i["seen"], now),
        trail: trail(&i["trail"]),
        details: details_of(i, &["sat", "beam"]),
        ..Default::default()
    })
}

/// Where a satellite's ring-alert beam points on the ground.
fn iridium_beam_vehicle(i: &Value, now: u64) -> Option<Vehicle> {
    let lat = num(&i["lat"])?;
    let lon = num(&i["lon"])?;
    let sat = num(&i["sat"])? as u64;
    let beam = num(&i["beam"]).unwrap_or(0.0) as u64;
    Some(Vehicle {
        id: format!("iridium-beam-{sat}-{beam}"),
        callsign: format!("Satellite {sat} beam {beam}"),
        vehicle_type: "iridium".to_string(),
        lat,
        lng: lon,
        source: "xng".to_string(),
        subtype: Some("beam".to_string()),
        seen: age(&i["seen"], now),
        details: details_of(i, &["sat", "beam"]),
        ..Default::default()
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
        assert_eq!(m.id, to_decoded(&e, 1700, "renamed").unwrap().id);
        assert_ne!(m.id, to_decoded(&e, 1701, "airwaves-abc").unwrap().id);
        let mut other = e.clone();
        other["detail"]["source"] = json!({"sdr":{"id":"radio-a"}});
        let a = to_decoded(&other, 1700, "airwaves-abc").unwrap();
        other["detail"]["source"]["sdr"]["id"] = "radio-b".into();
        assert_ne!(a.id, to_decoded(&other, 1700, "airwaves-abc").unwrap().id);
        let forwarded: DecodedMessage = serde_json::from_slice(&serde_json::to_vec(&a).unwrap()).unwrap();
        assert_eq!(forwarded.id, a.id);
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
    fn maps_beacons_mesh_and_iridium() {
        let now = 1_000;
        let sonde = json!({ "mode": "sonde", "id": "V1234567", "lat": 38.1, "lon": -121.9, "alt": 10000.0, "seen": 990, "msgs": 4, "trail": [[38.0, -121.9], [38.1, -121.9]] });
        let v = beacon_vehicle(&sonde, now).unwrap();
        assert_eq!(v.vehicle_type, "sonde");
        assert_eq!(v.id, "sonde-V1234567");
        assert!((v.altitude - 32808.4).abs() < 0.1);
        assert_eq!(v.seen, Some(10.0));
        assert_eq!(v.trail.as_ref().map(Vec::len), Some(2));
        let adsl = json!({ "mode": "ads-l", "id": "3F1234", "lat": 47.0, "lon": 8.0 });
        assert_eq!(beacon_vehicle(&adsl, now).unwrap().vehicle_type, "aircraft");
        let epirb =
            json!({ "mode": "sarsat", "id": "ADCD0228C500401", "lat": 36.0, "lon": -122.5 });
        let v = beacon_vehicle(&epirb, now).unwrap();
        assert_eq!(v.vehicle_type, "beacon");
        assert_eq!(v.subtype.as_deref(), Some("sarsat"));
        // No id, no marker.
        assert!(beacon_vehicle(
            &json!({ "mode": "dsc", "id": "?", "lat": 1.0, "lon": 2.0 }),
            now
        )
        .is_none());

        let node = json!({ "proto": "meshtastic", "id": "!a1b2c3d4", "name": "Ridge Repeater", "short": "RDG", "hw": "RAK4631", "hops": 2, "lat": 37.9, "lon": -122.1 });
        let v = mesh_vehicle(&node, now).unwrap();
        assert_eq!(v.vehicle_type, "mesh");
        assert_eq!(v.callsign, "Ridge Repeater");
        assert_eq!(v.details.as_ref().unwrap()["hw"], "RAK4631");
        // Nodes without a position stay off the map.
        assert!(mesh_vehicle(&json!({ "proto": "meshcore", "id": "abcd" }), now).is_none());

        let fix = json!({ "lat": 40.123, "lon": -70.456, "alt_km": 0, "msg_type": 3 });
        let v = iridium_vehicle(&fix, now).unwrap();
        assert_eq!(v.id, "iridium-40.12,-70.46");
        assert_eq!(v.subtype.as_deref(), Some("terminal"));
        assert_eq!(v.details.as_ref().unwrap()["msg_type"], 3);

        // xng's iridium_sats and iridium_rings entries (altitudes in km).
        let sat = json!({ "sat": 44, "beam": 5, "lat": 52.1, "lon": -7.9, "alt": 799.0, "seen": 995, "name": "IRIDIUM 106", "trail": [[51.0, -8.0], [52.1, -7.9]] });
        let v = iridium_sat_vehicle(&sat, now).unwrap();
        assert_eq!(v.id, "iridium-sat-44");
        assert_eq!(v.callsign, "IRIDIUM 106");
        assert_eq!(v.subtype.as_deref(), Some("satellite"));
        assert!((v.altitude - 799_000.0 * FEET_PER_METER).abs() < 1.0);
        assert_eq!(v.trail.as_ref().map(Vec::len), Some(2));
        let unnamed = iridium_sat_vehicle(&json!({ "sat": 7, "lat": 1.0, "lon": 2.0, "alt": 790.0 }), now).unwrap();
        assert_eq!(unnamed.callsign, "Iridium satellite 7");

        let ring = json!({ "sat": 44, "beam": 12, "lat": 53.0, "lon": -8.5, "seen": 990 });
        let v = iridium_beam_vehicle(&ring, now).unwrap();
        assert_eq!(v.id, "iridium-beam-44-12");
        assert_eq!(v.subtype.as_deref(), Some("beam"));
        assert_eq!(v.altitude, 0.0);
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
