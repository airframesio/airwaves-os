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
//! Track points are kept for six hours (the API returns the last 90 minutes
//! for aircraft, six hours for vessels), sightings for a day, in memory only.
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
const TRACK_KEEP_S: i64 = 6 * 3600;
/// Sightings (and their orbits) are listed for a day.
const SIGHTING_KEEP_S: i64 = 24 * 3600;
/// Heard within this long counts as "now".
const CURRENT_S: i64 = 90;
/// AIS ship and cargo type "military operations" (ITU-R M.1371).
pub const SHIP_TYPE_MILITARY: u64 = 35;
const EARTH_RADIUS_NM: f64 = 3440.065;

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
//
// A port of api-server `src/military/orbits.ts` (same constants, same steps);
// change them together.

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq)]
pub struct Sample {
    /// Unix seconds.
    pub t: i64,
    pub lat: f64,
    pub lng: f64,
    /// Feet; None when unknown.
    pub alt: Option<f64>,
    /// Knots; None when unknown.
    pub speed: Option<f64>,
}

#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct Orbit {
    /// "orbit", or "holding" for a small, quick pattern.
    pub kind: &'static str,
    /// "racetrack" or "circle".
    pub shape: &'static str,
    /// "right" (clockwise) or "left".
    pub direction: &'static str,
    pub laps: u32,
    /// Unix seconds.
    pub started: i64,
    pub ended: i64,
    pub duration_minutes: i64,
    pub center_lat: f64,
    pub center_lng: f64,
    pub length_nm: f64,
    pub width_nm: f64,
    /// Compass bearing of the long axis, 0-179.
    pub axis_bearing: i64,
    /// Feet.
    pub altitude_min: Option<f64>,
    pub altitude_max: Option<f64>,
    pub altitude_median: Option<f64>,
    /// Knots (median).
    pub ground_speed: Option<f64>,
    /// `[lat, lng]`, at most 200 points.
    pub path: Vec<[f64; 2]>,
}

const MIN_STEP_NM: f64 = 0.25;
const MAX_GAP_S: i64 = 6 * 60;
const MAX_LAP_S: i64 = 90 * 60;
const MAX_LAP_EXTENT_NM: f64 = 180.0;
const MIN_LAP_EXTENT_NM: f64 = 1.5;
const MERGE_GAP_S: i64 = 10 * 60;
const MERGE_DISTANCE_NM: f64 = 40.0;
/// Turns sharper than this between two kept points are glitches.
const MAX_STEP_TURN: f64 = 150.0;
/// Below this ground speed or altitude the aircraft is on the ground.
const MIN_AIRBORNE_KT: f64 = 60.0;
const MIN_AIRBORNE_FT: f64 = 500.0;
const MAX_PATH_POINTS: usize = 200;

pub fn distance_nm(lat1: f64, lng1: f64, lat2: f64, lng2: f64) -> f64 {
    let d_lat = (lat2 - lat1).to_radians();
    let d_lng = (lng2 - lng1).to_radians();
    let h = (d_lat / 2.0).sin().powi(2)
        + lat1.to_radians().cos() * lat2.to_radians().cos() * (d_lng / 2.0).sin().powi(2);
    2.0 * EARTH_RADIUS_NM * h.sqrt().min(1.0).asin()
}

fn bearing(lat1: f64, lng1: f64, lat2: f64, lng2: f64) -> f64 {
    let y = (lng2 - lng1).to_radians().sin() * lat2.to_radians().cos();
    let x = lat1.to_radians().cos() * lat2.to_radians().sin()
        - lat1.to_radians().sin() * lat2.to_radians().cos() * (lng2 - lng1).to_radians().cos();
    (y.atan2(x).to_degrees() + 360.0) % 360.0
}

/// Signed difference b - a in (-180, 180]: positive is a right turn.
fn turn(a: f64, b: f64) -> f64 {
    let mut d = (b - a) % 360.0;
    if d > 180.0 {
        d -= 360.0;
    }
    if d <= -180.0 {
        d += 360.0;
    }
    d
}

fn median(values: &[f64]) -> Option<f64> {
    if values.is_empty() {
        return None;
    }
    let mut s = values.to_vec();
    s.sort_by(f64::total_cmp);
    let m = s.len() / 2;
    Some(if s.len() % 2 == 1 {
        s[m]
    } else {
        (s[m - 1] + s[m]) / 2.0
    })
}

struct Lap {
    from: usize,
    to: usize,
    sign: i8,
}

/// Airborne points, time ordered, thinned to MIN_STEP_NM steps.
fn prepare(points: &[Sample]) -> Vec<Sample> {
    let mut sorted: Vec<Sample> = points
        .iter()
        .copied()
        .filter(|p| {
            p.lat.is_finite()
                && p.lng.is_finite()
                && !(p.lat == 0.0 && p.lng == 0.0)
                && !p.speed.is_some_and(|s| s < MIN_AIRBORNE_KT)
                && !p.alt.is_some_and(|a| a < MIN_AIRBORNE_FT)
        })
        .collect();
    sorted.sort_by_key(|p| p.t);
    let mut kept: Vec<Sample> = Vec::new();
    for p in sorted {
        if let Some(last) = kept.last() {
            if p.t - last.t < MAX_GAP_S
                && distance_nm(last.lat, last.lng, p.lat, p.lng) < MIN_STEP_NM
            {
                continue;
            }
        }
        kept.push(p);
    }
    kept
}

/// Largest distance between any two points, sampling at most 60 points.
fn extent_nm(pts: &[Sample]) -> f64 {
    let step = pts.len().div_ceil(60).max(1);
    let sample: Vec<&Sample> = pts.iter().step_by(step).collect();
    let mut max: f64 = 0.0;
    for i in 0..sample.len() {
        for j in i + 1..sample.len() {
            max = max.max(distance_nm(
                sample[i].lat,
                sample[i].lng,
                sample[j].lat,
                sample[j].lng,
            ));
        }
    }
    max
}

fn find_laps(pts: &[Sample]) -> Vec<Lap> {
    let mut laps = Vec::new();
    // cum[i]: the summed signed turn up to the heading into point i.
    let mut cum = vec![0.0; pts.len()];
    let mut start = 1usize;
    for i in 2..pts.len() {
        let gap = pts[i].t - pts[i - 1].t > MAX_GAP_S;
        let prev_gap = pts[i - 1].t - pts[i - 2].t > MAX_GAP_S;
        if gap {
            cum[i] = cum[i - 1];
            start = i + 1;
            continue;
        }
        if prev_gap {
            cum[i] = cum[i - 1];
            continue;
        }
        let h1 = bearing(
            pts[i - 2].lat,
            pts[i - 2].lng,
            pts[i - 1].lat,
            pts[i - 1].lng,
        );
        let h2 = bearing(pts[i - 1].lat, pts[i - 1].lng, pts[i].lat, pts[i].lng);
        let mut t = turn(h1, h2);
        if t.abs() > MAX_STEP_TURN {
            t = 0.0;
        }
        cum[i] = cum[i - 1] + t;

        // Drop the start of the window while it is longer than a lap may take.
        while start < i && pts[i].t - pts[start - 1].t > MAX_LAP_S {
            start += 1;
        }
        if start >= i {
            continue;
        }
        let mut total = cum[i] - cum[start];
        if total.abs() >= 360.0 {
            // Start the lap where the turning starts: a straight leg flown
            // into the orbit belongs to the transit, not to the lap.
            while start + 1 < i && (cum[i] - cum[start + 1]).abs() >= 360.0 {
                start += 1;
            }
            total = cum[i] - cum[start];
            let extent = extent_nm(&pts[start - 1..=i]);
            if (MIN_LAP_EXTENT_NM..=MAX_LAP_EXTENT_NM).contains(&extent) {
                laps.push(Lap {
                    from: start - 1,
                    to: i,
                    sign: if total > 0.0 { 1 } else { -1 },
                });
                start = i;
            } else {
                start += 1;
            }
        }
    }
    laps
}

fn centroid(pts: &[Sample]) -> (f64, f64) {
    let (mut x, mut y, mut z) = (0.0, 0.0, 0.0);
    for p in pts {
        let (la, lo) = (p.lat.to_radians(), p.lng.to_radians());
        x += la.cos() * lo.cos();
        y += la.cos() * lo.sin();
        z += la.sin();
    }
    let n = pts.len().max(1) as f64;
    let (x, y, z) = (x / n, y / n, z / n);
    (z.atan2(x.hypot(y)).to_degrees(), y.atan2(x).to_degrees())
}

/// Length, width and compass bearing of the major axis, from the covariance
/// of the points on a local flat plane (NM east/north of the center).
fn axes(pts: &[Sample], c: (f64, f64)) -> (f64, f64, i64) {
    let k = c.0.to_radians().cos();
    let xy: Vec<(f64, f64)> = pts
        .iter()
        .map(|p| ((p.lng - c.1) * 60.0 * k, (p.lat - c.0) * 60.0))
        .collect();
    let (mut sxx, mut syy, mut sxy) = (0.0, 0.0, 0.0);
    for (x, y) in &xy {
        sxx += x * x;
        syy += y * y;
        sxy += x * y;
    }
    let theta = 0.5 * (2.0 * sxy).atan2(sxx - syy);
    let (ux, uy) = (theta.cos(), theta.sin());
    let (mut min_a, mut max_a, mut min_b, mut max_b) = (
        f64::INFINITY,
        f64::NEG_INFINITY,
        f64::INFINITY,
        f64::NEG_INFINITY,
    );
    for (x, y) in &xy {
        let a = x * ux + y * uy;
        let b = -x * uy + y * ux;
        min_a = min_a.min(a);
        max_a = max_a.max(a);
        min_b = min_b.min(b);
        max_b = max_b.max(b);
    }
    let compass = (90.0 - theta.to_degrees() + 360.0) % 180.0;
    (max_a - min_a, max_b - min_b, (compass.round() as i64) % 180)
}

fn thin(pts: &[Sample], max: usize) -> Vec<[f64; 2]> {
    let n = pts.len();
    // At most `max` points, first and last kept (same as orbits.ts thin()).
    let step = if n <= max || max < 2 {
        1
    } else {
        (n - 1).div_ceil(max - 1)
    };
    let mut out: Vec<[f64; 2]> = pts
        .iter()
        .step_by(step)
        .map(|p| [round(p.lat, 4), round(p.lng, 4)])
        .collect();
    if let Some(last) = pts.last() {
        if !(n - 1).is_multiple_of(step) {
            out.push([round(last.lat, 4), round(last.lng, 4)]);
        }
    }
    out
}

fn round(v: f64, places: i32) -> f64 {
    let f = 10f64.powi(places);
    (v * f).round() / f
}

fn describe(pts: &[Sample], laps: &[Lap]) -> Orbit {
    let part = &pts[laps[0].from..=laps[laps.len() - 1].to];
    let c = centroid(part);
    let (length_nm, width_nm, axis_bearing) = axes(part, c);
    let started = part[0].t;
    let ended = part[part.len() - 1].t;
    let minutes = (ended - started) as f64 / 60.0;
    let per_lap = minutes / laps.len() as f64;
    let alts: Vec<f64> = part
        .iter()
        .filter_map(|p| p.alt)
        .filter(|a| a.is_finite())
        .collect();
    let speeds: Vec<f64> = part
        .iter()
        .filter_map(|p| p.speed)
        .filter(|s| s.is_finite())
        .collect();
    let right = laps.iter().filter(|l| l.sign > 0).count();
    let med = median(&alts);
    Orbit {
        kind: if length_nm < 15.0 && per_lap < 12.0 {
            "holding"
        } else {
            "orbit"
        },
        shape: if width_nm > 0.0 && length_nm / width_nm >= 1.8 {
            "racetrack"
        } else {
            "circle"
        },
        direction: if right * 2 >= laps.len() {
            "right"
        } else {
            "left"
        },
        laps: laps.len() as u32,
        started,
        ended,
        duration_minutes: minutes.round() as i64,
        center_lat: round(c.0, 4),
        center_lng: round(c.1, 4),
        length_nm: round(length_nm, 1),
        width_nm: round(width_nm, 1),
        axis_bearing,
        altitude_min: med.map(|_| alts.iter().copied().fold(f64::INFINITY, f64::min)),
        altitude_max: med.map(|_| alts.iter().copied().fold(f64::NEG_INFINITY, f64::max)),
        altitude_median: med.map(f64::round),
        ground_speed: median(&speeds).map(f64::round),
        path: thin(part, MAX_PATH_POINTS),
    }
}

/// Orbits in one aircraft's track, oldest first.
pub fn detect_orbits(points: &[Sample]) -> Vec<Orbit> {
    let pts = prepare(points);
    if pts.len() < 8 {
        return Vec::new();
    }
    let laps = find_laps(&pts);
    let mut groups: Vec<Vec<Lap>> = Vec::new();
    for lap in laps {
        if let Some(group) = groups.last_mut() {
            let prev = group.last().unwrap();
            let gap = pts[lap.from].t - pts[prev.to].t;
            let a = centroid(&pts[prev.from..=prev.to]);
            let b = centroid(&pts[lap.from..=lap.to]);
            if gap <= MERGE_GAP_S && distance_nm(a.0, a.1, b.0, b.1) <= MERGE_DISTANCE_NM {
                group.push(lap);
                continue;
            }
        }
        groups.push(vec![lap]);
    }
    groups.iter().map(|g| describe(&pts, g)).collect()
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
            alt: Some(v.altitude),
            speed: (v.speed > 0.0).then_some(v.speed),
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
        // Why it is listed now (a watch-list entry can be removed).
        if reason.is_some() {
            tr.reason = reason;
        }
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
                            // Laps that left the kept track still count, and
                            // the duration runs from the first lap seen.
                            let laps = x.laps.max(o.laps);
                            let duration_minutes =
                                ((o.ended - started) as f64 / 60.0).round() as i64;
                            *x = Orbit {
                                started,
                                laps,
                                duration_minutes,
                                ..o
                            };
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
            out.push([
                round(p.lat, 5),
                round(p.lng, 5),
                p.alt.unwrap_or(0.0).round(),
            ]);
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
                altitude: tr.last.alt.unwrap_or(0.0),
                speed: tr.last.speed.unwrap_or(0.0),
                heading: tr.heading,
                squawk: tr.squawk.clone(),
                distance_nm,
                first_seen: tr.first_seen,
                last_seen: tr.last_seen,
                track: track_points(tr, now - MAX_LAP_S, 30),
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
                speed: tr.last.speed.unwrap_or(0.0),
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

        // Taken off the watch list, the decoder's reason shows.
        let mut store = Store::default();
        v.lat = 51.0;
        v.lng = 1.0;
        ingest(&mut store, std::slice::from_ref(&v), &watch, None, 100);
        assert_eq!(
            build(&store, &[], None, 100).aircraft[0].reason,
            Some(Reason::Watchlist)
        );
        ingest(
            &mut store,
            std::slice::from_ref(&v),
            &HashMap::new(),
            None,
            110,
        );
        assert_eq!(
            build(&store, &[], None, 110).aircraft[0].reason,
            Some(Reason::Decoder)
        );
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

    /// Moves `nm` nautical miles on `brg` degrees (flat earth).
    fn step(lat: f64, lng: f64, brg: f64, nm: f64) -> (f64, f64) {
        let r = brg.to_radians();
        (
            lat + r.cos() * nm / 60.0,
            lng + r.sin() * nm / 60.0 / lat.to_radians().cos(),
        )
    }

    /// A flown path from (steps, turn per step) segments, one point every
    /// `step_s` seconds at `kt` knots (the api-server spec's `fly`).
    fn fly(
        start: (f64, f64),
        heading: f64,
        segs: &[(u32, f64)],
        kt: f64,
        step_s: i64,
        t0: i64,
        alt: f64,
    ) -> Vec<Sample> {
        let (mut lat, mut lng) = start;
        let (mut h, mut t) = (heading, t0);
        let mut pts = vec![Sample {
            t,
            lat,
            lng,
            alt: Some(alt),
            speed: Some(kt),
        }];
        for &(n, turn_deg) in segs {
            for _ in 0..n {
                h = (h + turn_deg + 360.0) % 360.0;
                (lat, lng) = step(lat, lng, h, kt * step_s as f64 / 3600.0);
                t += step_s;
                pts.push(Sample {
                    t,
                    lat,
                    lng,
                    alt: Some(alt),
                    speed: Some(kt),
                });
            }
        }
        pts
    }

    fn fly_default(start: (f64, f64), heading: f64, segs: &[(u32, f64)]) -> Vec<Sample> {
        fly(start, heading, segs, 420.0, 15, 1_800_000_000, 22000.0)
    }

    fn racetrack_lap(leg: u32, dir: f64) -> Vec<(u32, f64)> {
        vec![(leg, 0.0), (12, 15.0 * dir), (leg, 0.0), (12, 15.0 * dir)]
    }

    #[test]
    fn finds_a_racetrack_after_a_transit() {
        let lap = racetrack_lap(40, 1.0);
        let mut segs = vec![(120, 0.0)];
        for _ in 0..4 {
            segs.extend(lap.iter().copied());
        }
        segs.push((80, 0.0));
        let pts = fly_default((29.0, -82.0), 150.0, &segs);
        let orbits = detect_orbits(&pts);
        assert_eq!(orbits.len(), 1, "{orbits:?}");
        let o = &orbits[0];
        assert_eq!(o.kind, "orbit");
        assert_eq!(o.shape, "racetrack");
        assert_eq!(o.direction, "right");
        assert!((3..=4).contains(&o.laps), "{}", o.laps);
        assert!(o.started - pts[0].t >= 29 * 60);
        assert!(o.length_nm > o.width_nm * 1.8);
        assert_eq!(o.altitude_median, Some(22000.0));
        assert_eq!(o.ground_speed, Some(420.0));
        assert!(o.path.len() <= 200);
        assert!((o.axis_bearing - 150).abs() <= 5, "{}", o.axis_bearing);
    }

    #[test]
    fn marks_left_hand_circles() {
        let pts = fly_default((26.0, -80.0), 0.0, &[(24 * 5, -15.0)]);
        let o = &detect_orbits(&pts)[0];
        assert_eq!(o.direction, "left");
        assert_eq!(o.laps, 4);
        assert_eq!(o.shape, "circle");
    }

    #[test]
    fn small_quick_racetrack_is_a_holding_pattern() {
        let lap = [(4, 0.0), (4, 45.0), (4, 0.0), (4, 45.0)];
        let segs: Vec<(u32, f64)> = lap
            .iter()
            .chain(lap.iter())
            .chain(lap.iter())
            .copied()
            .collect();
        let pts = fly((51.5, -0.4), 90.0, &segs, 210.0, 15, 1_800_000_000, 9000.0);
        let o = &detect_orbits(&pts)[0];
        assert_eq!(o.kind, "holding");
        assert_eq!(o.laps, 3);
    }

    #[test]
    fn transits_and_turnbacks_are_not_orbits() {
        let mut segs = Vec::new();
        for i in 0..20 {
            segs.push((20, 0.0));
            segs.push((3, if i % 2 == 1 { 10.0 } else { -10.0 }));
        }
        assert!(detect_orbits(&fly_default((40.0, -100.0), 80.0, &segs)).is_empty());
        let back = fly_default((40.0, -100.0), 90.0, &[(170, 0.0), (12, 15.0), (170, 0.0)]);
        assert!(detect_orbits(&back).is_empty());
    }

    #[test]
    fn ignores_ground_points_and_starts_over_after_a_gap() {
        let circle = fly_default((26.0, -80.0), 0.0, &[(12, 15.0)]);
        let later = fly(
            (27.0, -79.0),
            180.0,
            &[(12, 15.0)],
            420.0,
            15,
            circle.last().unwrap().t + 20 * 60,
            22000.0,
        );
        let both: Vec<Sample> = circle.iter().chain(later.iter()).copied().collect();
        assert!(detect_orbits(&both).is_empty());
        let ground: Vec<Sample> = circle
            .iter()
            .map(|p| Sample {
                speed: Some(10.0),
                alt: Some(0.0),
                ..*p
            })
            .collect();
        let twice: Vec<Sample> = ground.iter().chain(ground.iter()).copied().collect();
        assert!(detect_orbits(&twice).is_empty());
    }

    #[test]
    fn keeps_orbits_in_different_places_apart() {
        let a = fly_default((26.0, -80.0), 0.0, &[(48, 15.0)]);
        let last = *a.last().unwrap();
        let transit = fly(
            (last.lat, last.lng),
            90.0,
            &[(60, 0.0)],
            420.0,
            15,
            last.t,
            22000.0,
        );
        let end = *transit.last().unwrap();
        let b = fly(
            (end.lat, end.lng),
            0.0,
            &[(48, 15.0)],
            420.0,
            15,
            end.t,
            22000.0,
        );
        let pts: Vec<Sample> = a
            .iter()
            .chain(transit[1..].iter())
            .chain(b[1..].iter())
            .copied()
            .collect();
        assert_eq!(detect_orbits(&pts).len(), 2);
    }

    #[test]
    fn thin_caps_points_and_keeps_ends() {
        for n in [1usize, 150, 200, 201, 399, 400, 401, 1000] {
            let pts: Vec<Sample> = (0..n)
                .map(|i| Sample {
                    t: i as i64,
                    lat: i as f64 * 0.001,
                    lng: 0.0,
                    alt: None,
                    speed: None,
                })
                .collect();
            let out = thin(&pts, 200);
            assert!(out.len() <= 200, "n={n} gave {}", out.len());
            assert_eq!(out[0][0], round(pts[0].lat, 4));
            assert_eq!(out[out.len() - 1][0], round(pts[n - 1].lat, 4), "n={n}");
        }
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

    #[test]
    fn store_finds_an_orbit_as_it_is_flown() {
        let mut store = Store::default();
        let lap = racetrack_lap(30, -1.0);
        let segs: Vec<(u32, f64)> = (0..3).flat_map(|_| lap.iter().copied()).collect();
        let pts = fly((51.0, 1.5), 60.0, &segs, 420.0, 10, 1_800_000_000, 26000.0);
        for p in &pts {
            let mut v = veh("43c123", "ASCOT11");
            (v.lat, v.lng, v.altitude, v.speed) = (p.lat, p.lng, 26000.0, 420.0);
            ingest(&mut store, &[v], &HashMap::new(), Some((51.5, 0.0)), p.t);
        }
        let now = pts.last().unwrap().t;
        let r = build(&store, &[], Some((51.5, 0.0)), now);
        assert_eq!(r.orbits.len(), 1, "{:?}", r.orbits);
        assert!(r.orbits[0].active);
        assert_eq!(r.orbits[0].orbit.direction, "left");
        assert!(r.orbits[0].orbit.laps >= 2);
        assert!(r.aircraft[0].orbit.is_some());
        assert_eq!(r.recent[0].orbits, 1);
    }
}
