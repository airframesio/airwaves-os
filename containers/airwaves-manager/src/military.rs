//! Local military view: the military aircraft and naval vessels this device
//! hears itself, with their tracks and the orbits they fly.
//!
//! Nothing here comes from the internet. Every 10 s the sampler reads the
//! same vehicles as the map (xng, readsb, AIS-catcher) and keeps:
//!
//! - aircraft that are military by the decoder's flag (xng and readsb mark
//!   the public military ICAO address blocks and their aircraft database),
//!   by the manager's own copy of those blocks, by a well-known military
//!   callsign, or because the user put the address on the watch list;
//! - vessels whose AIS ship type is 35 (military operations).
//!
//! Tracks are kept for two hours, sightings for a day, in memory only.
//!
//! Orbit detection follows the rule used by the Airframes service (count the
//! signed turn between consecutive track segments; a full 360 degree lap
//! within 90 minutes is a lap; laps whose centers are close are one orbit),
//! so a tanker track, an AEW racetrack or a surveillance circle shows up the
//! same way here and there.

use std::collections::{BTreeSet, HashMap, VecDeque};
use std::sync::{LazyLock, Mutex};
use std::time::Duration;

use axum::extract::State;
use axum::Json;
use serde::{Deserialize, Serialize};

use crate::handlers::tracking::Vehicle;
use crate::ports::ConfigPort;
use crate::{AppError, AppState};

const SAMPLE_EVERY: Duration = Duration::from_secs(10);
/// Track points older than this are dropped.
const TRACK_KEEP_S: i64 = 2 * 3600;
/// Sightings (and their orbits) are listed for a day.
const SIGHTING_KEEP_S: i64 = 24 * 3600;
/// Heard within this long counts as "now".
const CURRENT_S: i64 = 90;
/// AIS ship and cargo type "military operations" (ITU-R M.1371).
pub const SHIP_TYPE_MILITARY: u64 = 35;
const EARTH_RADIUS_NM: f64 = 3440.065;

/// Orbit rule.
const LAP_WINDOW_S: i64 = 90 * 60;
/// A gap longer than this in a track breaks the turn count.
const MAX_GAP_S: i64 = 5 * 60;
/// Segments shorter than this give no reliable heading.
const MIN_SEGMENT_NM: f64 = 0.05;
/// Below this ground speed the aircraft is taxiing or parked.
const MIN_SPEED_KT: f64 = 50.0;
/// A turn larger than this between two segments is noise.
const MAX_TURN_DEG: f64 = 150.0;
/// Laps smaller than this are not orbits (ground, bad positions).
const MIN_RADIUS_NM: f64 = 0.5;
/// Laps whose centers are this close (or within the larger radius) merge.
const MERGE_NM: f64 = 10.0;
/// ... when the second starts within this long of the first ending.
const MERGE_GAP_S: i64 = 30 * 60;
/// An orbit whose last lap ended this recently is still being flown.
const ACTIVE_S: i64 = 15 * 60;

// ── Classification ───────────────────────────────────────────────────────────

/// ICAO 24-bit address blocks allocated to military operators: public
/// allocation facts (ICAO Annex 10 Vol III national blocks as each state
/// subdivides them). Used for decoders that send no military flag.
const MILITARY_BLOCKS: &[(u32, u32, &str)] = &[
    (0xADF7C8, 0xAFFFFF, "United States"),
    (0x010070, 0x01008F, "Egypt"),
    (0x0A4000, 0x0A4FFF, "Algeria"),
    (0x33FF00, 0x33FFFF, "Italy"),
    (0x350000, 0x37FFFF, "Spain"),
    (0x3AA000, 0x3AFFFF, "France"),
    (0x3B7000, 0x3BFFFF, "France"),
    (0x3EA000, 0x3EBFFF, "Germany"),
    (0x3F4000, 0x3FBFFF, "Germany"),
    (0x400000, 0x40003F, "United Kingdom"),
    (0x43C000, 0x43CFFF, "United Kingdom"),
    (0x444000, 0x446FFF, "Austria"),
    (0x44F000, 0x44FFFF, "Belgium"),
    (0x457000, 0x457FFF, "Bulgaria"),
    (0x45F400, 0x45F4FF, "Denmark"),
    (0x468000, 0x4683FF, "Greece"),
    (0x473C00, 0x473C0F, "Hungary"),
    (0x478100, 0x4781FF, "Norway"),
    (0x480000, 0x480FFF, "Netherlands"),
    (0x48D800, 0x48D87F, "Poland"),
    (0x497C00, 0x497CFF, "Portugal"),
    (0x498420, 0x49842F, "Czech Republic"),
    (0x4B7000, 0x4B7FFF, "Switzerland"),
    (0x4B8200, 0x4B82FF, "Turkey"),
    (0x506F32, 0x506FFF, "Slovenia"),
    (0x70C070, 0x70C07F, "Oman"),
    (0x710258, 0x71028F, "Saudi Arabia"),
    (0x710380, 0x71039F, "Saudi Arabia"),
    (0x738A00, 0x738AFF, "Israel"),
    (0x7CF800, 0x7CFAFF, "Australia"),
    (0x800200, 0x8002FF, "India"),
    (0xC20000, 0xC3FFFF, "Canada"),
    (0xE40000, 0xE41FFF, "Brazil"),
    (0xE80600, 0xE806FF, "Chile"),
];

/// The military block an address is in, as its country.
pub fn military_block(hex: &str) -> Option<&'static str> {
    let icao = u32::from_str_radix(hex.trim(), 16).ok()?;
    MILITARY_BLOCKS
        .iter()
        .find(|(lo, hi, _)| (*lo..=*hi).contains(&icao))
        .map(|(_, _, c)| *c)
}

/// Callsign prefixes only military and state flights use (followed by
/// digits). Kept short on purpose: a civil flight must never match.
const MILITARY_CALLSIGNS: &[&str] = &[
    "RCH", "REACH", "SPAR", "SAM", "CNV", "PAT", "FORTE", "HOMER", "JAKE", "SNTRY", "NCHO",
    "ASCOT", "RRR", "QUID", "LAGR", "NATO", "GAF", "IAM", "CTM", "BAF", "CFC", "MMF", "DUKE",
    "EVAC",
];

fn callsign_prefix_match(cs: &str, prefixes: &[&str]) -> bool {
    let cs = cs.trim().to_uppercase();
    prefixes.iter().any(|p| {
        cs.strip_prefix(p).is_some_and(|rest| {
            !rest.is_empty()
                && rest.chars().all(|c| c.is_ascii_alphanumeric())
                && rest.starts_with(|c: char| c.is_ascii_digit())
        })
    })
}

/// Why an aircraft is listed.
#[derive(Debug, Clone, Copy, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Reason {
    /// On the user's watch list.
    Watchlist,
    /// The decoder flags it (address block or aircraft database).
    Decoder,
    /// In a public military ICAO address block.
    AddressBlock,
    /// A callsign only military flights use.
    Callsign,
}

pub fn classify(v: &Vehicle, watch: &HashMap<String, String>) -> Option<Reason> {
    if watch.contains_key(&v.id.to_lowercase()) {
        return Some(Reason::Watchlist);
    }
    if v.military {
        return Some(Reason::Decoder);
    }
    if military_block(&v.id).is_some() {
        return Some(Reason::AddressBlock);
    }
    if callsign_prefix_match(&v.callsign, MILITARY_CALLSIGNS) {
        return Some(Reason::Callsign);
    }
    None
}

/// What the aircraft is there for, from its ICAO type and callsign. Same
/// roles as the Airframes apps.
pub fn role(aircraft_type: Option<&str>, callsign: &str) -> &'static str {
    const VIP_CS: &[&str] = &["SAM", "SPAR", "VENUS", "EXEC", "AF", "KAF", "GAF"];
    const TANKER_CS: &[&str] = &[
        "QUID", "GOLD", "PEARL", "SHELL", "ETHYL", "NKAWTG", "BOLT", "LAGR", "TABOR", "PACK",
        "BLUE",
    ];
    const ISR_CS: &[&str] = &[
        "FORTE", "HOMER", "JAKE", "OLIVE", "COBRA", "NCHO", "SNTRY", "DRAGN", "MAGMA", "NATO",
    ];
    const AIRLIFT_CS: &[&str] = &[
        "RCH", "REACH", "PAT", "CNV", "CONVOY", "ASCOT", "RRR", "MMF", "CTM",
    ];
    const TYPES: &[(&str, &[&str])] = &[
        (
            "tanker",
            &[
                "K35R", "K35E", "K35T", "KC46", "K46", "KC10", "DC10", "A310", "MRTT", "K767",
                "KC2", "KC30", "A332M", "IL78", "KC39",
            ],
        ),
        (
            "isr",
            &[
                "R135", "E3TF", "E3CF", "E6", "E8", "E737", "E2", "E767", "U2", "RC12", "RC35",
                "SENT", "R1", "IL20", "A50", "SB39", "S100", "C30A", "AF2E",
            ],
        ),
        ("vip", &["C32", "C37", "C40", "VC25", "B748", "C20"]),
        ("bomber", &["B52", "B1", "B2", "TU95", "T160", "TU22", "H6"]),
        (
            "uav",
            &["Q4", "Q9", "Q1", "MQ9", "RQ4", "HRON", "TB2", "Q25"],
        ),
        (
            "fighter",
            &[
                "F15", "F16", "F18", "F18H", "F18S", "F22", "F35", "EUFI", "RFAL", "TOR", "GRIF",
                "MG29", "SU27", "SU30", "SU35", "M2000", "A10", "AV8B", "J39", "HAWK",
            ],
        ),
        (
            "airlift",
            &[
                "C17", "C5", "C5M", "C130", "C30J", "A400", "C2", "C27J", "C295", "CN35", "IL76",
                "Y20", "C160", "AN12", "AN26",
            ],
        ),
        ("patrol", &["P8", "P3", "P1", "ATL2"]),
        (
            "helicopter",
            &[
                "H60", "H47", "H64", "V22", "H53", "H53S", "UH1", "H1", "EH10", "NH90", "LYNX",
                "PUMA", "AS32", "EC45", "H72",
            ],
        ),
        (
            "trainer",
            &[
                "T38", "T6", "TEX2", "T45", "PC21", "PC9", "M346", "T7", "K8", "L39",
            ],
        ),
    ];
    // A VIP callsign wins over the airframe (a C-32 flying as SAM).
    if callsign_prefix_match(callsign, VIP_CS) {
        return "vip";
    }
    if let Some(t) = aircraft_type.map(|t| t.trim().to_uppercase()) {
        if let Some((role, _)) = TYPES.iter().find(|(_, list)| list.contains(&t.as_str())) {
            return role;
        }
    }
    for (role, list) in [
        ("tanker", TANKER_CS),
        ("isr", ISR_CS),
        ("airlift", AIRLIFT_CS),
    ] {
        if callsign_prefix_match(callsign, list) {
            return role;
        }
    }
    "other"
}

// ── Orbits ───────────────────────────────────────────────────────────────────

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq)]
pub struct Sample {
    /// Unix seconds.
    pub t: i64,
    pub lat: f64,
    pub lng: f64,
    /// Feet.
    pub alt: f64,
    /// Knots.
    pub speed: f64,
}

#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct Orbit {
    pub center_lat: f64,
    pub center_lng: f64,
    /// Mean distance of the track from the center, in nautical miles.
    pub radius_nm: f64,
    /// The longest way across the pattern, in nautical miles.
    pub length_nm: f64,
    pub laps: u32,
    pub started: i64,
    pub ended: i64,
    /// "clockwise", "counterclockwise" or "mixed".
    pub direction: &'static str,
    /// "circle" or "racetrack".
    pub shape: &'static str,
    /// Mean altitude in feet.
    pub altitude: f64,
}

fn to_rad(d: f64) -> f64 {
    d.to_radians()
}

pub fn distance_nm(lat1: f64, lng1: f64, lat2: f64, lng2: f64) -> f64 {
    let (p1, p2) = (to_rad(lat1), to_rad(lat2));
    let dp = p2 - p1;
    let dl = to_rad(lng2 - lng1);
    let a = (dp / 2.0).sin().powi(2) + p1.cos() * p2.cos() * (dl / 2.0).sin().powi(2);
    2.0 * EARTH_RADIUS_NM * a.sqrt().min(1.0).asin()
}

fn bearing(lat1: f64, lng1: f64, lat2: f64, lng2: f64) -> f64 {
    let (p1, p2) = (to_rad(lat1), to_rad(lat2));
    let dl = to_rad(lng2 - lng1);
    let y = dl.sin() * p2.cos();
    let x = p1.cos() * p2.sin() - p1.sin() * p2.cos() * dl.cos();
    (y.atan2(x).to_degrees() + 360.0) % 360.0
}

/// Signed difference b - a in (-180, 180]: positive is a right (clockwise) turn.
fn turn(a: f64, b: f64) -> f64 {
    let mut d = (b - a) % 360.0;
    if d > 180.0 {
        d -= 360.0;
    } else if d <= -180.0 {
        d += 360.0;
    }
    d
}

struct Lap {
    started: i64,
    ended: i64,
    points: Vec<Sample>,
    sign: f64,
}

/// The orbits in a track (oldest point first).
pub fn detect_orbits(points: &[Sample]) -> Vec<Orbit> {
    // Segments with a usable heading, airborne only.
    struct Seg {
        t: i64,
        heading: f64,
        /// Index of the segment's end point.
        end: usize,
        /// A gap before this segment: start counting again.
        restart: bool,
    }
    let mut segs: Vec<Seg> = Vec::new();
    let mut prev: Option<usize> = None;
    let mut gap = true;
    for (i, p) in points.iter().enumerate() {
        if p.speed < MIN_SPEED_KT {
            prev = None;
            gap = true;
            continue;
        }
        let Some(j) = prev else {
            prev = Some(i);
            continue;
        };
        let q = &points[j];
        if p.t - q.t > MAX_GAP_S {
            prev = Some(i);
            gap = true;
            continue;
        }
        if distance_nm(q.lat, q.lng, p.lat, p.lng) < MIN_SEGMENT_NM {
            continue;
        }
        segs.push(Seg {
            t: p.t,
            heading: bearing(q.lat, q.lng, p.lat, p.lng),
            end: i,
            restart: gap,
        });
        gap = false;
        prev = Some(i);
    }

    // Turns between consecutive segments, counted over a sliding window.
    let mut laps: Vec<Lap> = Vec::new();
    // (time, turn, start point index) of each turn in the window.
    let mut window: VecDeque<(i64, f64, usize)> = VecDeque::new();
    let mut sum = 0.0;
    for k in 1..segs.len() {
        if segs[k].restart {
            window.clear();
            sum = 0.0;
            continue;
        }
        let mut d = turn(segs[k - 1].heading, segs[k].heading);
        if d.abs() > MAX_TURN_DEG {
            d = 0.0;
        }
        window.push_back((segs[k].t, d, segs[k - 1].end));
        sum += d;
        while let Some(&(t0, d0, _)) = window.front() {
            if segs[k].t - t0 > LAP_WINDOW_S {
                sum -= d0;
                window.pop_front();
            } else {
                break;
            }
        }
        if sum.abs() >= 360.0 {
            let first = window.front().map(|w| w.2).unwrap_or(segs[k].end);
            let pts: Vec<Sample> = points[first.saturating_sub(1)..=segs[k].end]
                .iter()
                .copied()
                .filter(|p| p.speed >= MIN_SPEED_KT)
                .collect();
            laps.push(Lap {
                started: pts.first().map(|p| p.t).unwrap_or(segs[k].t),
                ended: segs[k].t,
                points: pts,
                sign: sum.signum(),
            });
            window.clear();
            sum = 0.0;
        }
    }

    // Laps around the same place are one orbit.
    let mut groups: Vec<Vec<Lap>> = Vec::new();
    for lap in laps {
        let (c_lat, c_lng, r) = center_radius(&lap.points);
        if r < MIN_RADIUS_NM {
            continue;
        }
        if let Some(g) = groups.last_mut() {
            let last = g.last().unwrap();
            let (l_lat, l_lng, l_r) = center_radius(&last.points);
            let near = distance_nm(c_lat, c_lng, l_lat, l_lng) <= MERGE_NM.max(r.max(l_r));
            if near && lap.started - last.ended <= MERGE_GAP_S {
                g.push(lap);
                continue;
            }
        }
        groups.push(vec![lap]);
    }

    groups
        .into_iter()
        .map(|g| {
            let all: Vec<Sample> = g.iter().flat_map(|l| l.points.iter().copied()).collect();
            let (c_lat, c_lng, r) = center_radius(&all);
            let dists: Vec<f64> = all
                .iter()
                .map(|p| distance_nm(c_lat, c_lng, p.lat, p.lng))
                .collect();
            let max_d = dists.iter().copied().fold(0.0, f64::max);
            let min_d = dists.iter().copied().fold(f64::INFINITY, f64::min);
            let signs: BTreeSet<i8> = g.iter().map(|l| l.sign as i8).collect();
            Orbit {
                center_lat: round(c_lat, 5),
                center_lng: round(c_lng, 5),
                radius_nm: round(r, 1),
                length_nm: round(2.0 * max_d, 1),
                laps: g.len() as u32,
                started: g.first().unwrap().started,
                ended: g.last().unwrap().ended,
                direction: match (signs.len(), signs.iter().next()) {
                    (1, Some(1)) => "clockwise",
                    (1, _) => "counterclockwise",
                    _ => "mixed",
                },
                // A racetrack has long straight legs: its near points come
                // much closer to the center than its far ends.
                shape: if max_d > 0.0 && min_d / max_d < 0.45 {
                    "racetrack"
                } else {
                    "circle"
                },
                altitude: (all.iter().map(|p| p.alt).sum::<f64>() / all.len().max(1) as f64)
                    .round(),
            }
        })
        .collect()
}

fn center_radius(points: &[Sample]) -> (f64, f64, f64) {
    if points.is_empty() {
        return (0.0, 0.0, 0.0);
    }
    let n = points.len() as f64;
    let lat = points.iter().map(|p| p.lat).sum::<f64>() / n;
    let lng = points.iter().map(|p| p.lng).sum::<f64>() / n;
    let r = points
        .iter()
        .map(|p| distance_nm(lat, lng, p.lat, p.lng))
        .sum::<f64>()
        / n;
    (lat, lng, r)
}

fn round(v: f64, places: i32) -> f64 {
    let f = 10f64.powi(places);
    (v * f).round() / f
}

// ── Store ────────────────────────────────────────────────────────────────────

#[derive(Debug, Clone)]
struct Track {
    kind: &'static str,
    id: String,
    callsign: String,
    callsigns: BTreeSet<String>,
    registration: Option<String>,
    aircraft_type: Option<String>,
    country: Option<String>,
    reason: Option<Reason>,
    squawk: Option<String>,
    length: Option<f64>,
    first_seen: i64,
    last_seen: i64,
    last: Sample,
    heading: f64,
    max_alt: f64,
    closest_nm: Option<f64>,
    points: VecDeque<Sample>,
    orbits: Vec<Orbit>,
}

#[derive(Default)]
struct Store {
    tracks: HashMap<(&'static str, String), Track>,
    aircraft_source: bool,
    ais_source: bool,
    sampled_at: i64,
}

static STORE: LazyLock<Mutex<Store>> = LazyLock::new(|| Mutex::new(Store::default()));

fn now_s() -> i64 {
    chrono::Utc::now().timestamp()
}

/// Adds one round of vehicles to the store.
fn ingest(
    store: &mut Store,
    vehicles: &[Vehicle],
    watch: &HashMap<String, String>,
    station: Option<(f64, f64)>,
    now: i64,
) {
    for v in vehicles {
        let (kind, reason) = match v.vehicle_type.as_str() {
            "aircraft" => match classify(v, watch) {
                Some(r) => ("aircraft", Some(r)),
                None => continue,
            },
            "ship" if v.ship_type == Some(SHIP_TYPE_MILITARY) => ("vessel", None),
            _ => continue,
        };
        if !(v.lat.is_finite() && v.lng.is_finite()) || (v.lat == 0.0 && v.lng == 0.0) {
            continue;
        }
        let t = now - v.seen.unwrap_or(0.0).max(0.0) as i64;
        let sample = Sample {
            t,
            lat: v.lat,
            lng: v.lng,
            alt: v.altitude,
            speed: v.speed,
        };
        let dist = station.map(|(la, lo)| distance_nm(la, lo, v.lat, v.lng));
        let id = v.id.to_lowercase();
        let tr = store
            .tracks
            .entry((kind, id.clone()))
            .or_insert_with(|| Track {
                kind,
                id: id.clone(),
                callsign: v.callsign.clone(),
                callsigns: BTreeSet::new(),
                registration: None,
                aircraft_type: None,
                country: None,
                reason,
                squawk: None,
                length: None,
                first_seen: t,
                last_seen: t,
                last: sample,
                heading: v.heading,
                max_alt: 0.0,
                closest_nm: None,
                points: VecDeque::new(),
                orbits: Vec::new(),
            });
        let cs = v.callsign.trim().to_uppercase();
        if !cs.is_empty() && cs != id.to_uppercase() {
            tr.callsigns.insert(cs);
        }
        tr.callsign = v.callsign.trim().to_string();
        tr.registration = v.registration.clone().or(tr.registration.take());
        tr.aircraft_type = v.aircraft_type.clone().or(tr.aircraft_type.take());
        tr.country = v.country.clone().or(tr.country.take()).or_else(|| {
            (kind == "aircraft")
                .then(|| military_block(&id).map(str::to_string))
                .flatten()
        });
        tr.squawk = v.squawk.clone();
        tr.length = v.length.or(tr.length);
        // The strongest reason wins (watch list first).
        tr.reason = match (tr.reason, reason) {
            (Some(Reason::Watchlist), _) | (_, Some(Reason::Watchlist)) => Some(Reason::Watchlist),
            (a, b) => b.or(a),
        };
        if t > tr.last_seen || tr.points.is_empty() {
            tr.last_seen = t;
            tr.last = sample;
            tr.heading = v.heading;
            if tr.points.back().is_none_or(|p| p.t < t) {
                tr.points.push_back(sample);
            }
        }
        tr.max_alt = tr.max_alt.max(v.altitude);
        if let Some(d) = dist {
            tr.closest_nm = Some(tr.closest_nm.map_or(d, |c| c.min(d)));
        }
    }

    // Age out, and look for orbits in the tracks that moved.
    store
        .tracks
        .retain(|_, tr| now - tr.last_seen <= SIGHTING_KEEP_S);
    for tr in store.tracks.values_mut() {
        while tr.points.front().is_some_and(|p| now - p.t > TRACK_KEEP_S) {
            tr.points.pop_front();
        }
        if tr.kind == "aircraft" && now - tr.last_seen <= CURRENT_S {
            let pts: Vec<Sample> = tr.points.iter().copied().collect();
            for o in detect_orbits(&pts) {
                // The same orbit seen again (it grew) replaces the old one.
                match tr
                    .orbits
                    .iter_mut()
                    .find(|x| x.started <= o.ended && o.started <= x.ended)
                {
                    Some(x) => {
                        if o.laps >= x.laps || o.ended > x.ended {
                            let started = x.started.min(o.started);
                            let laps = x.laps.max(o.laps);
                            *x = Orbit { started, laps, ..o };
                        }
                    }
                    None => tr.orbits.push(o),
                }
            }
        }
        tr.orbits.retain(|o| now - o.ended <= SIGHTING_KEEP_S);
    }
    store.sampled_at = now;
}

/// Starts the sampler.
pub fn spawn(state: AppState) {
    tokio::spawn(async move {
        let mut tick = tokio::time::interval(SAMPLE_EVERY);
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            tick.tick().await;
            let (vehicles, sources) = crate::handlers::tracking::collect_vehicles().await;
            let (watch, station) = match state.config.read_config().await {
                Ok(c) => (watchlist_of(&c.preferences), station_of(&c.station)),
                Err(_) => (HashMap::new(), None),
            };
            let mut store = STORE.lock().unwrap_or_else(|e| e.into_inner());
            store.aircraft_source = sources
                .iter()
                .any(|s| s.available && matches!(s.source_type.as_str(), "adsb" | "multi"));
            store.ais_source = sources
                .iter()
                .any(|s| s.available && s.source_type == "ais")
                || vehicles.iter().any(|v| v.vehicle_type == "ship");
            ingest(&mut store, &vehicles, &watch, station, now_s());
        }
    });
}

fn station_of(s: &crate::domain::StationConfig) -> Option<(f64, f64)> {
    (s.latitude != 0.0 || s.longitude != 0.0).then_some((s.latitude, s.longitude))
}

// ── Watch list ───────────────────────────────────────────────────────────────

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WatchEntry {
    /// ICAO 24-bit address, six hex digits.
    pub hex: String,
    #[serde(default)]
    pub label: String,
}

const WATCH_KEY: &str = "military_watchlist";
const WATCH_MAX: usize = 500;

fn watch_entries(prefs: &serde_json::Value) -> Vec<WatchEntry> {
    prefs
        .get(WATCH_KEY)
        .and_then(|v| serde_json::from_value::<Vec<WatchEntry>>(v.clone()).ok())
        .unwrap_or_default()
}

fn watchlist_of(prefs: &serde_json::Value) -> HashMap<String, String> {
    watch_entries(prefs)
        .into_iter()
        .map(|e| (e.hex.to_lowercase(), e.label))
        .collect()
}

fn valid_hex(h: &str) -> bool {
    h.len() == 6 && h.chars().all(|c| c.is_ascii_hexdigit())
}

#[derive(Debug, Deserialize)]
pub struct WatchUpdate {
    pub entries: Vec<WatchEntry>,
}

/// `PUT /api/v1/military/watchlist`: replaces the watch list.
pub async fn put_watchlist(
    State(state): State<AppState>,
    Json(body): Json<WatchUpdate>,
) -> Result<Json<Vec<WatchEntry>>, AppError> {
    let mut seen = BTreeSet::new();
    let mut entries = Vec::new();
    for e in body.entries {
        let hex = e.hex.trim().trim_start_matches('~').to_lowercase();
        if !valid_hex(&hex) {
            return Err(AppError::BadRequest(format!(
                "{} is not a six-digit ICAO address",
                e.hex.trim()
            )));
        }
        if seen.insert(hex.clone()) {
            entries.push(WatchEntry {
                hex,
                label: e.label.trim().chars().take(60).collect(),
            });
        }
    }
    if entries.len() > WATCH_MAX {
        return Err(AppError::BadRequest(format!(
            "The watch list holds at most {WATCH_MAX} addresses"
        )));
    }
    let mut config = state.config.read_config().await?;
    if !config.preferences.is_object() {
        config.preferences = serde_json::json!({});
    }
    config.preferences[WATCH_KEY] = serde_json::to_value(&entries).unwrap_or_default();
    state.config.write_config(&config).await?;
    Ok(Json(entries))
}

// ── API ──────────────────────────────────────────────────────────────────────

#[derive(Debug, Serialize)]
pub struct MilitaryAircraft {
    pub id: String,
    pub callsign: String,
    pub registration: Option<String>,
    pub aircraft_type: Option<String>,
    pub country: Option<String>,
    pub role: &'static str,
    pub reason: Option<Reason>,
    pub watch_label: Option<String>,
    pub lat: f64,
    pub lng: f64,
    pub altitude: f64,
    pub speed: f64,
    pub heading: f64,
    pub squawk: Option<String>,
    pub distance_nm: Option<f64>,
    pub first_seen: i64,
    pub last_seen: i64,
    /// `[lat, lng, altitude]`, oldest first.
    pub track: Vec<[f64; 3]>,
    /// The orbit being flown now, if any.
    pub orbit: Option<Orbit>,
}

#[derive(Debug, Serialize)]
pub struct MilitaryVessel {
    pub mmsi: String,
    pub name: String,
    pub country: Option<String>,
    pub lat: f64,
    pub lng: f64,
    pub speed: f64,
    pub heading: f64,
    pub length: Option<f64>,
    pub distance_nm: Option<f64>,
    pub first_seen: i64,
    pub last_seen: i64,
    pub track: Vec<[f64; 3]>,
}

#[derive(Debug, Serialize)]
pub struct OrbitSighting {
    pub id: String,
    pub callsign: String,
    pub aircraft_type: Option<String>,
    pub role: &'static str,
    pub active: bool,
    #[serde(flatten)]
    pub orbit: Orbit,
}

#[derive(Debug, Serialize)]
pub struct Sighting {
    pub kind: &'static str,
    pub id: String,
    pub callsign: String,
    pub callsigns: Vec<String>,
    pub registration: Option<String>,
    pub aircraft_type: Option<String>,
    pub country: Option<String>,
    pub role: Option<&'static str>,
    pub reason: Option<Reason>,
    pub first_seen: i64,
    pub last_seen: i64,
    pub max_altitude: Option<f64>,
    pub closest_nm: Option<f64>,
    pub orbits: usize,
    pub current: bool,
}

#[derive(Debug, Serialize)]
pub struct MilitaryResponse {
    pub generated_at: i64,
    /// When the sampler last ran (0 before its first round).
    pub sampled_at: i64,
    pub station: Option<[f64; 2]>,
    /// A decoder that hears aircraft is running.
    pub aircraft_source: bool,
    /// A decoder that hears AIS is running.
    pub ais_source: bool,
    pub aircraft: Vec<MilitaryAircraft>,
    pub vessels: Vec<MilitaryVessel>,
    pub orbits: Vec<OrbitSighting>,
    pub recent: Vec<Sighting>,
    pub watchlist: Vec<WatchEntry>,
}

fn track_points(tr: &Track, since: i64, every_s: i64) -> Vec<[f64; 3]> {
    let mut out = Vec::new();
    let mut last_t = i64::MIN;
    let n = tr.points.len();
    for (i, p) in tr.points.iter().enumerate() {
        if p.t < since {
            continue;
        }
        if p.t.saturating_sub(last_t) >= every_s || i + 1 == n {
            out.push([round(p.lat, 5), round(p.lng, 5), p.alt.round()]);
            last_t = p.t;
        }
    }
    out
}

fn build(
    store: &Store,
    watch: &[WatchEntry],
    station: Option<(f64, f64)>,
    now: i64,
) -> MilitaryResponse {
    let labels: HashMap<String, String> = watch
        .iter()
        .map(|e| (e.hex.clone(), e.label.clone()))
        .collect();
    let mut aircraft = Vec::new();
    let mut vessels = Vec::new();
    let mut orbits = Vec::new();
    let mut recent = Vec::new();
    for tr in store.tracks.values() {
        let current = now - tr.last_seen <= CURRENT_S;
        let distance_nm =
            station.map(|(la, lo)| round(distance_nm(la, lo, tr.last.lat, tr.last.lng), 1));
        let role = (tr.kind == "aircraft").then(|| role(tr.aircraft_type.as_deref(), &tr.callsign));
        for o in &tr.orbits {
            orbits.push(OrbitSighting {
                id: tr.id.clone(),
                callsign: tr.callsign.clone(),
                aircraft_type: tr.aircraft_type.clone(),
                role: role.unwrap_or("other"),
                active: current && now - o.ended <= ACTIVE_S,
                orbit: o.clone(),
            });
        }
        recent.push(Sighting {
            kind: tr.kind,
            id: tr.id.clone(),
            callsign: tr.callsign.clone(),
            callsigns: tr.callsigns.iter().cloned().collect(),
            registration: tr.registration.clone(),
            aircraft_type: tr.aircraft_type.clone(),
            country: tr.country.clone(),
            role,
            reason: tr.reason,
            first_seen: tr.first_seen,
            last_seen: tr.last_seen,
            max_altitude: (tr.kind == "aircraft").then_some(tr.max_alt),
            closest_nm: tr.closest_nm.map(|d| round(d, 1)),
            orbits: tr.orbits.len(),
            current,
        });
        if !current {
            continue;
        }
        if tr.kind == "aircraft" {
            aircraft.push(MilitaryAircraft {
                id: tr.id.clone(),
                callsign: tr.callsign.clone(),
                registration: tr.registration.clone(),
                aircraft_type: tr.aircraft_type.clone(),
                country: tr.country.clone(),
                role: role.unwrap_or("other"),
                reason: tr.reason,
                watch_label: labels.get(&tr.id).filter(|l| !l.is_empty()).cloned(),
                lat: tr.last.lat,
                lng: tr.last.lng,
                altitude: tr.last.alt,
                speed: tr.last.speed,
                heading: tr.heading,
                squawk: tr.squawk.clone(),
                distance_nm,
                first_seen: tr.first_seen,
                last_seen: tr.last_seen,
                track: track_points(tr, now - LAP_WINDOW_S, 30),
                orbit: tr
                    .orbits
                    .iter()
                    .rev()
                    .find(|o| now - o.ended <= ACTIVE_S)
                    .cloned(),
            });
        } else {
            vessels.push(MilitaryVessel {
                mmsi: tr.id.clone(),
                name: tr.callsign.clone(),
                country: tr.country.clone(),
                lat: tr.last.lat,
                lng: tr.last.lng,
                speed: tr.last.speed,
                heading: tr.heading,
                length: tr.length,
                distance_nm,
                first_seen: tr.first_seen,
                last_seen: tr.last_seen,
                track: track_points(tr, now - TRACK_KEEP_S, 120),
            });
        }
    }
    aircraft.sort_by(|a, b| {
        a.distance_nm
            .unwrap_or(f64::MAX)
            .total_cmp(&b.distance_nm.unwrap_or(f64::MAX))
    });
    vessels.sort_by(|a, b| {
        a.distance_nm
            .unwrap_or(f64::MAX)
            .total_cmp(&b.distance_nm.unwrap_or(f64::MAX))
    });
    orbits.sort_by(|a, b| {
        b.active
            .cmp(&a.active)
            .then(b.orbit.ended.cmp(&a.orbit.ended))
    });
    recent.sort_by_key(|s| std::cmp::Reverse(s.last_seen));
    MilitaryResponse {
        generated_at: now,
        sampled_at: store.sampled_at,
        station: station.map(|(a, b)| [a, b]),
        aircraft_source: store.aircraft_source,
        ais_source: store.ais_source,
        aircraft,
        vessels,
        orbits,
        recent,
        watchlist: watch.to_vec(),
    }
}

/// `GET /api/v1/military`.
pub async fn get_military(
    State(state): State<AppState>,
) -> Result<Json<MilitaryResponse>, AppError> {
    let config = state.config.read_config().await?;
    let watch = watch_entries(&config.preferences);
    let station = station_of(&config.station);
    let store = STORE.lock().unwrap_or_else(|e| e.into_inner());
    Ok(Json(build(&store, &watch, station, now_s())))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn veh(id: &str, cs: &str) -> Vehicle {
        Vehicle {
            id: id.into(),
            callsign: cs.into(),
            vehicle_type: "aircraft".into(),
            ..Default::default()
        }
    }

    #[test]
    fn classifies() {
        let mut watch = HashMap::new();
        assert_eq!(
            classify(&veh("ae144a", "RCH4177"), &watch),
            Some(Reason::AddressBlock)
        );
        assert_eq!(military_block("43c6f1"), Some("United Kingdom"));
        assert_eq!(classify(&veh("a9b27c", "UAL123"), &watch), None);
        assert_eq!(classify(&veh("a9b27c", "SAMSUNG"), &watch), None);
        assert_eq!(
            classify(&veh("4d03c2", "NATO01"), &watch),
            Some(Reason::Callsign)
        );
        assert_eq!(
            classify(&veh("a12345", "PAT21"), &watch),
            Some(Reason::Callsign)
        );
        let mut v = veh("a9b27c", "N123");
        v.military = true;
        assert_eq!(classify(&v, &watch), Some(Reason::Decoder));
        watch.insert("a9b27c".to_string(), "Guard C-12".to_string());
        assert_eq!(classify(&v, &watch), Some(Reason::Watchlist));
    }

    #[test]
    fn roles() {
        assert_eq!(role(Some("K35R"), "QUID41"), "tanker");
        assert_eq!(role(Some("C32"), "SAM44"), "vip");
        assert_eq!(role(Some("C17"), "SAM1"), "vip");
        assert_eq!(role(None, "FORTE11"), "isr");
        assert_eq!(role(Some("C17"), "RCH123"), "airlift");
        assert_eq!(role(None, "ZZZ1"), "other");
    }

    /// A circle flown every `period_s` seconds, sampled every 10 s.
    fn circle(
        lat: f64,
        lng: f64,
        r_nm: f64,
        period_s: i64,
        laps: f64,
        start: i64,
        cw: bool,
    ) -> Vec<Sample> {
        let n = (period_s as f64 * laps / 10.0) as i64;
        (0..=n)
            .map(|i| {
                let a = (i * 10) as f64 / period_s as f64 * std::f64::consts::TAU;
                let a = if cw { a } else { -a };
                let dlat = r_nm / 60.0 * a.cos();
                let dlng = r_nm / 60.0 * a.sin() / lat.to_radians().cos();
                Sample {
                    t: start + i * 10,
                    lat: lat + dlat,
                    lng: lng + dlng,
                    alt: 26000.0,
                    speed: 300.0,
                }
            })
            .collect()
    }

    #[test]
    fn finds_an_orbit() {
        let pts = circle(51.0, 1.0, 15.0, 20 * 60, 3.2, 0, true);
        let orbits = detect_orbits(&pts);
        assert_eq!(orbits.len(), 1, "{orbits:?}");
        let o = &orbits[0];
        assert_eq!(o.laps, 3);
        assert_eq!(o.direction, "clockwise");
        assert_eq!(o.shape, "circle");
        assert!((o.radius_nm - 15.0).abs() < 1.5, "{}", o.radius_nm);
        assert!(distance_nm(o.center_lat, o.center_lng, 51.0, 1.0) < 2.0);
        let ccw = detect_orbits(&circle(51.0, 1.0, 15.0, 20 * 60, 1.2, 0, false));
        assert_eq!(ccw[0].direction, "counterclockwise");
    }

    #[test]
    fn straight_flight_and_slow_laps_are_not_orbits() {
        let straight: Vec<Sample> = (0..600)
            .map(|i| Sample {
                t: i * 10,
                lat: 50.0 + i as f64 * 0.01,
                lng: 1.0,
                alt: 30000.0,
                speed: 450.0,
            })
            .collect();
        assert!(detect_orbits(&straight).is_empty());
        // One lap taking two hours is a long curve, not an orbit.
        assert!(detect_orbits(&circle(51.0, 1.0, 60.0, 120 * 60, 1.0, 0, true)).is_empty());
    }

    #[test]
    fn finds_a_racetrack() {
        // Two 40 nm legs joined by 180 degree turns of 5 nm radius.
        let mut pts = Vec::new();
        let (mut t, speed_nm_s) = (0i64, 300.0 / 3600.0);
        for _ in 0..3 {
            for leg in 0..2 {
                let sign = if leg == 0 { 1.0 } else { -1.0 };
                let x0 = if leg == 0 { 0.0 } else { 40.0 };
                let mut d = 0.0;
                while d < 40.0 {
                    pts.push((x0 + sign * d, if leg == 0 { 5.0 } else { -5.0 }, t));
                    d += speed_nm_s * 10.0;
                    t += 10;
                }
                let cx = if leg == 0 { 40.0 } else { 0.0 };
                let mut a: f64 = 0.0;
                while a < std::f64::consts::PI {
                    let (x, y) = if leg == 0 {
                        (cx + 5.0 * a.sin(), 5.0 * a.cos())
                    } else {
                        (cx - 5.0 * a.sin(), -5.0 * a.cos())
                    };
                    pts.push((x, y, t));
                    a += speed_nm_s * 10.0 / 5.0;
                    t += 10;
                }
            }
        }
        let samples: Vec<Sample> = pts
            .into_iter()
            .map(|(x, y, t)| Sample {
                t,
                lat: 50.0 + y / 60.0,
                lng: x / 60.0 / 50f64.to_radians().cos(),
                alt: 30000.0,
                speed: 300.0,
            })
            .collect();
        let orbits = detect_orbits(&samples);
        assert_eq!(orbits.len(), 1, "{orbits:?}");
        assert_eq!(orbits[0].shape, "racetrack");
        assert!(orbits[0].laps >= 2);
        assert!(orbits[0].length_nm > 40.0);
    }

    #[test]
    fn store_keeps_military_and_naval_only() {
        let mut store = Store::default();
        let mut a = veh("ae144a", "RCH4177");
        a.lat = 51.0;
        a.lng = 1.0;
        a.altitude = 30000.0;
        let mut civil = veh("a9b27c", "UAL1");
        civil.lat = 51.0;
        civil.lng = 1.0;
        let ship = Vehicle {
            id: "211000001".into(),
            callsign: "WARSHIP".into(),
            vehicle_type: "ship".into(),
            ship_type: Some(35),
            lat: 54.0,
            lng: 10.0,
            ..Default::default()
        };
        let cargo = Vehicle {
            id: "1".into(),
            vehicle_type: "ship".into(),
            ship_type: Some(70),
            lat: 54.0,
            lng: 10.0,
            ..Default::default()
        };
        ingest(
            &mut store,
            &[a, civil, ship, cargo],
            &HashMap::new(),
            Some((51.5, 1.0)),
            1000,
        );
        let r = build(&store, &[], Some((51.5, 1.0)), 1000);
        assert_eq!(r.aircraft.len(), 1);
        assert_eq!(r.aircraft[0].role, "airlift");
        assert_eq!(r.aircraft[0].country.as_deref(), Some("United States"));
        assert_eq!(r.aircraft[0].distance_nm, Some(30.0));
        assert_eq!(r.vessels.len(), 1);
        assert_eq!(r.recent.len(), 2);
        // A day later it is gone.
        ingest(
            &mut store,
            &[],
            &HashMap::new(),
            None,
            1000 + SIGHTING_KEEP_S + 1,
        );
        assert!(build(&store, &[], None, 1000 + SIGHTING_KEEP_S + 1)
            .recent
            .is_empty());
    }
}
