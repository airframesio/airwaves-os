use axum::extract::State;
use axum::Json;
use prost::Message;
use serde::{Deserialize, Serialize};

use crate::ports::ConfigPort;
use crate::{AppError, AppState};

/// Aircraft position from readsb's aircraft.json
#[derive(Debug, Serialize, Deserialize, Clone)]
pub struct Aircraft {
    pub hex: String,
    #[serde(default)]
    pub flight: Option<String>,
    #[serde(default)]
    pub lat: Option<f64>,
    #[serde(default)]
    pub lon: Option<f64>,
    #[serde(default)]
    pub alt_baro: Option<serde_json::Value>,
    #[serde(default)]
    pub gs: Option<f64>,
    #[serde(default)]
    pub track: Option<f64>,
    #[serde(default)]
    pub squawk: Option<String>,
    #[serde(default)]
    pub seen: Option<f64>,
    #[serde(default)]
    pub rssi: Option<f64>,
    /// ADS-B emitter category (A1 to C7), when sent.
    #[serde(default)]
    pub category: Option<String>,
    /// ICAO aircraft type designator, when readsb has its aircraft database.
    #[serde(default)]
    pub t: Option<String>,
    /// readsb database flags; bit 0 marks a military aircraft.
    #[serde(default, rename = "dbFlags")]
    pub db_flags: Option<u64>,
}

#[derive(Debug, Serialize, Deserialize)]
struct ReadsbResponse {
    #[serde(default)]
    aircraft: Vec<Aircraft>,
    #[serde(default)]
    messages: Option<u64>,
    #[serde(default)]
    now: Option<f64>,
}

/// Minimal readsb protobuf model for /data/aircraft.pb.
///
/// The full schema is larger; tracking only needs the fields that overlap with
/// aircraft.json. Unknown fields are ignored by prost, so this stays compatible
/// with newer readsb-protobuf images.
#[derive(Clone, PartialEq, Message)]
struct ReadsbAircraftsUpdate {
    #[prost(uint64, tag = "1")]
    now: u64,
    #[prost(uint64, tag = "2")]
    messages: u64,
    #[prost(message, repeated, tag = "15")]
    aircraft: Vec<ReadsbAircraftMeta>,
}

#[derive(Clone, PartialEq, Message)]
struct ReadsbAircraftMeta {
    #[prost(uint32, tag = "1")]
    addr: u32,
    #[prost(string, tag = "2")]
    flight: String,
    #[prost(uint32, tag = "3")]
    squawk: u32,
    #[prost(int32, tag = "5")]
    alt_baro: i32,
    #[prost(double, tag = "8")]
    lat: f64,
    #[prost(double, tag = "9")]
    lon: f64,
    #[prost(uint64, tag = "10")]
    messages: u64,
    #[prost(uint64, tag = "11")]
    seen: u64,
    #[prost(float, tag = "12")]
    rssi: f32,
    #[prost(uint32, tag = "23")]
    gs: u32,
    #[prost(int32, tag = "27")]
    track: i32,
}

/// Vehicle unified format for the frontend map
///
/// `vehicle_type` is "aircraft", "ship", "sonde" (radiosondes and other
/// balloons), "beacon" (COSPAS-SARSAT and DSC distress positions), "mesh"
/// (Meshtastic and MeshCore nodes) or "iridium" (Iridium satellites,
/// ring-alert beams and terminal fixes; see `subtype`).
/// Altitudes are in feet.
#[derive(Debug, Serialize, Default)]
pub struct Vehicle {
    pub id: String,
    pub callsign: String,
    pub vehicle_type: String,
    pub lat: f64,
    pub lng: f64,
    pub altitude: f64,
    pub speed: f64,
    pub heading: f64,
    pub source: String,
    /// Ships: the MMSI, whose leading digits say what kind of station it is
    /// (aid to navigation, base station, SART, ...). The map picks its icon
    /// from this and `ship_type`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mmsi: Option<String>,
    /// Ships: the AIS ship and cargo type code (ITU-R M.1371), when known.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ship_type: Option<u64>,
    /// Aircraft: ADS-B emitter category (A1 to C7), when known.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub category: Option<String>,
    /// Aircraft: ICAO type designator (B738, A21N, ...), when known.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub aircraft_type: Option<String>,
    /// Ships: length in meters (AIS dimension to bow plus to stern), when known.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub length: Option<f64>,
    /// What kind within `vehicle_type`: the beacon mode ("sarsat", "dsc"),
    /// "ads-l" for ADS-L aircraft, the mesh protocol ("meshtastic",
    /// "meshcore") or the Iridium kind ("satellite", "beam", "terminal").
    #[serde(skip_serializing_if = "Option::is_none")]
    pub subtype: Option<String>,
    /// Aircraft: registration, when known.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub registration: Option<String>,
    /// Aircraft: transponder code, when sent.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub squawk: Option<String>,
    /// Signal strength in dBFS, when the decoder reports it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rssi: Option<f64>,
    /// Seconds since the last message, when the decoder reports it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub seen: Option<f64>,
    /// Recent positions as `[lat, lng]`, oldest first, when the decoder keeps them.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub trail: Option<Vec<[f64; 2]>>,
    /// Country of registration (aircraft: ICAO address block; ships: MMSI
    /// country code), when the decoder names it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub country: Option<String>,
    /// Aircraft: the decoder flags it military (address block or its
    /// aircraft database).
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub military: bool,
    /// Other fields worth showing (mesh hardware and hops, message counts, ...).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub details: Option<serde_json::Map<String, serde_json::Value>>,
}

#[derive(Debug, Serialize)]
pub struct TrackingResponse {
    pub vehicles: Vec<Vehicle>,
    pub station: StationLocation,
    pub sources: Vec<TrackingSource>,
}

#[derive(Debug, Serialize)]
pub struct StationLocation {
    pub lat: f64,
    pub lng: f64,
}

#[derive(Debug, Serialize)]
pub struct TrackingSource {
    pub name: String,
    pub source_type: String,
    pub vehicle_count: usize,
    pub available: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub status: Option<String>,
}

/// Fetch real-time vehicle positions from running decoder containers.
/// Tries to reach readsb (aircraft) and ais-catcher (ships) via Docker network.
pub async fn get_vehicles(
    State(state): State<AppState>,
) -> Result<Json<TrackingResponse>, AppError> {
    let config = state.config.read_config().await?;
    let station = StationLocation {
        lat: config.station.latitude,
        lng: config.station.longitude,
    };
    let (vehicles, sources) = collect_vehicles().await;
    Ok(Json(TrackingResponse {
        vehicles,
        station,
        sources,
    }))
}

/// Everything the device's decoders hear right now: readsb, AIS-catcher,
/// radiosonde_auto_rx and xng, with an aircraft, ship or sonde heard by two
/// of them listed once.
pub(crate) async fn collect_vehicles() -> (Vec<Vehicle>, Vec<TrackingSource>) {
    let mut vehicles = Vec::new();
    let mut sources = Vec::new();

    // Try fetching from readsb (aircraft.json)
    match fetch_readsb_aircraft().await {
        Ok(aircraft) => {
            let count = aircraft.len();
            for ac in aircraft {
                if let (Some(lat), Some(lon)) = (ac.lat, ac.lon) {
                    let alt = match &ac.alt_baro {
                        Some(serde_json::Value::Number(n)) => n.as_f64().unwrap_or(0.0),
                        _ => 0.0,
                    };
                    vehicles.push(Vehicle {
                        id: ac.hex.clone(),
                        callsign: ac
                            .flight
                            .unwrap_or_else(|| ac.hex.clone())
                            .trim()
                            .to_string(),
                        vehicle_type: "aircraft".to_string(),
                        lat,
                        lng: lon,
                        altitude: alt,
                        speed: ac.gs.unwrap_or(0.0),
                        heading: ac.track.unwrap_or(0.0),
                        source: "readsb".to_string(),
                        mmsi: None,
                        ship_type: None,
                        category: ac.category.filter(|c| !c.is_empty()),
                        aircraft_type: ac.t.filter(|t| !t.is_empty()),
                        squawk: ac.squawk.filter(|s| !s.is_empty()),
                        rssi: ac.rssi.filter(|r| r.is_finite()),
                        seen: ac.seen,
                        military: ac.db_flags.is_some_and(|f| f & 1 == 1),
                        ..Default::default()
                    });
                }
            }
            sources.push(TrackingSource {
                name: "readsb".to_string(),
                source_type: "adsb".to_string(),
                vehicle_count: count,
                available: true,
                status: None,
            });
        }
        Err(_) => {
            sources.push(TrackingSource {
                name: "readsb".to_string(),
                source_type: "adsb".to_string(),
                vehicle_count: 0,
                available: false,
                status: None,
            });
        }
    }

    let ais = fetch_ais_vessels("http://airwaves-ais-catcher:8100").await;
    let available = ais.is_ok();
    let (ships, status) = match ais {
        Ok((ships, status)) => (ships, status.to_string()),
        Err(reason) => (Vec::new(), reason),
    };
    sources.push(TrackingSource {
        name: "ais-catcher".to_string(),
        source_type: "ais".to_string(),
        vehicle_count: ships.len(),
        available,
        status: Some(status),
    });
    vehicles.extend(ships);

    // radiosonde_auto_rx's sondes, with their telemetry and predictions.
    let autorx_count = match crate::autorx::vehicles() {
        Some(list) => {
            let count = list.len();
            vehicles.extend(list);
            sources.push(TrackingSource {
                name: crate::autorx::APP_ID.to_string(),
                source_type: "sonde".to_string(),
                vehicle_count: count,
                available: true,
                status: None,
            });
            count
        }
        None => 0,
    };

    // The xng app's aircraft and vessels (kept fresh by the xng follower).
    match crate::xng_live::vehicles() {
        Some(mut list) => {
            list.retain(current_position);
            sources.push(TrackingSource {
                name: "xng".to_string(),
                source_type: "multi".to_string(),
                vehicle_count: list.len(),
                available: true,
                status: None,
            });
            // Prefer readsb for aircraft and the most recent report for ships.
            let mut known: std::collections::HashMap<(String, String), usize> = vehicles
                .iter()
                .enumerate()
                .map(|(i, v)| ((v.vehicle_type.clone(), v.id.clone()), i))
                .collect();
            for v in list {
                // A sonde auto_rx hears too is shown once: from auto_rx (it
                // has the telemetry and the prediction) while auto_rx is
                // current, else from xng, whose newer position never gets
                // auto_rx's older prediction attached.
                if autorx_count > 0 && v.vehicle_type == "sonde" {
                    if let Some(kept) = vehicles.iter_mut().find(|k| {
                        k.source == crate::autorx::APP_ID && crate::autorx::same_sonde(k, &v)
                    }) {
                        crate::autorx::merge_xng(kept, v);
                        continue;
                    }
                }
                let key = (v.vehicle_type.clone(), v.id.clone());
                match known.get(&key) {
                    Some(&i) => merge_metadata(&mut vehicles[i], v),
                    None => {
                        known.insert(key, vehicles.len());
                        vehicles.push(v);
                    }
                }
            }
        }
        None => sources.push(TrackingSource {
            name: "xng".to_string(),
            source_type: "multi".to_string(),
            vehicle_count: 0,
            available: false,
            status: None,
        }),
    }

    (vehicles, sources)
}

const MAX_VESSEL_AGE_S: u64 = 600;

/// Older decoders omit age. Keep those positions without asserting freshness.
fn current_position(v: &Vehicle) -> bool {
    v.vehicle_type != "ship"
        || v.seen
            .is_none_or(|age| (0.0..=MAX_VESSEL_AGE_S as f64).contains(&age))
}

/// Fills what `kept` lacks from another decoder's record of the same vehicle.
fn merge_metadata(kept: &mut Vehicle, mut other: Vehicle) {
    if kept.vehicle_type == "ship"
        && current_position(&other)
        && other.seen.zip(kept.seen).is_some_and(|(new, old)| new < old)
    {
        std::mem::swap(kept, &mut other);
    }
    if kept.vehicle_type == "ship" && kept.callsign == kept.id && !other.callsign.is_empty() {
        kept.callsign = other.callsign;
    }
    kept.military |= other.military;
    kept.country = kept.country.take().or(other.country);
    kept.ship_type = kept.ship_type.or(other.ship_type);
    kept.aircraft_type = kept.aircraft_type.take().or(other.aircraft_type);
    kept.registration = kept.registration.take().or(other.registration);
    kept.category = kept.category.take().or(other.category);
    kept.length = kept.length.or(other.length);
}

/// Fetch aircraft from readsb container's HTTP endpoint
async fn fetch_readsb_aircraft() -> Result<Vec<Aircraft>, AppError> {
    match fetch_readsb_aircraft_json().await {
        Ok(aircraft) => Ok(aircraft),
        Err(json_err) => match fetch_readsb_aircraft_protobuf().await {
            Ok(aircraft) => Ok(aircraft),
            Err(pb_err) => Err(AppError::Internal(format!(
                "readsb aircraft unavailable: json={json_err}; protobuf={pb_err}"
            ))),
        },
    }
}

async fn fetch_readsb_aircraft_json() -> Result<Vec<Aircraft>, AppError> {
    // Some readsb/tar1090 deployments expose aircraft.json on port 8080 inside
    // the Docker network.
    let url = "http://airwaves-readsb:8080/data/aircraft.json";
    let client = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(3))
        .build()
        .map_err(|e| AppError::Internal(e.to_string()))?;

    let resp = client
        .get(url)
        .send()
        .await
        .map_err(|e| AppError::Internal(format!("readsb unreachable: {}", e)))?;

    let data: ReadsbResponse = resp
        .json()
        .await
        .map_err(|e| AppError::Internal(format!("readsb parse error: {}", e)))?;

    Ok(data.aircraft)
}

async fn fetch_readsb_aircraft_protobuf() -> Result<Vec<Aircraft>, AppError> {
    // docker-readsb-protobuf exposes aircraft.pb instead of aircraft.json.
    let url = "http://airwaves-readsb:8080/data/aircraft.pb";
    let client = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(3))
        .build()
        .map_err(|e| AppError::Internal(e.to_string()))?;

    let resp = client
        .get(url)
        .send()
        .await
        .map_err(|e| AppError::Internal(format!("readsb protobuf unreachable: {}", e)))?;

    let bytes = resp
        .error_for_status()
        .map_err(|e| AppError::Internal(format!("readsb protobuf HTTP error: {}", e)))?
        .bytes()
        .await
        .map_err(|e| AppError::Internal(format!("readsb protobuf read error: {}", e)))?;

    let data = ReadsbAircraftsUpdate::decode(bytes)
        .map_err(|e| AppError::Internal(format!("readsb protobuf parse error: {}", e)))?;

    Ok(data
        .aircraft
        .into_iter()
        .map(|ac| {
            let squawk = if ac.squawk == 0 {
                None
            } else {
                Some(format!("{:04o}", ac.squawk))
            };
            Aircraft {
                hex: format!("{:06x}", ac.addr),
                flight: (!ac.flight.trim().is_empty()).then_some(ac.flight),
                lat: (ac.lat != 0.0).then_some(ac.lat),
                lon: (ac.lon != 0.0).then_some(ac.lon),
                alt_baro: (ac.alt_baro != 0).then_some(serde_json::json!(ac.alt_baro)),
                gs: (ac.gs != 0).then_some(ac.gs as f64),
                track: (ac.track != 0).then_some(ac.track as f64),
                squawk,
                seen: Some(ac.seen as f64 / 1000.0),
                rssi: Some(ac.rssi as f64),
                category: None,
                t: None,
                db_flags: None,
            }
        })
        .collect())
}

// v0.71 enables the legacy object list for the catalog's -N 8100 server.
// A service without api_v0 may serve an HTML page or a 404 instead.
async fn fetch_ais_vessels(base: &str) -> Result<(Vec<Vehicle>, &'static str), String> {
    let client = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(3))
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .map_err(|_| "unreachable")?;
    let resp = client
        .get(format!("{base}/api/ships.json"))
        .send()
        .await
        .map_err(|_| "unreachable")?;
    if !resp.status().is_success() {
        return Err(format!("http_{}", resp.status().as_u16()));
    }
    let data = resp.json().await.map_err(|_| "invalid_json")?;
    ships_from_json(&data).map_err(String::from)
}

fn ships_from_json(data: &serde_json::Value) -> Result<(Vec<Vehicle>, &'static str), &'static str> {
    if data["error"] == true {
        return Err("decoder_error");
    }
    let list = data
        .as_array()
        .or_else(|| data["ships"].as_array())
        .ok_or("invalid_schema")?;
    let mut ships = Vec::new();
    let mut stale = false;
    for ship in list {
        let number = ship["mmsi"]
            .as_u64()
            .or_else(|| ship["mmsi"].as_str()?.trim().parse().ok())
            .filter(|n| (1..=999_999_999).contains(n))
            .ok_or("invalid_schema")?;
        let mmsi = format!("{number:09}");
        let lat = ship
            .get("lat")
            .or_else(|| ship.get("latitude"))
            .ok_or("invalid_schema")?;
        let lon = ship
            .get("lon")
            .or_else(|| ship.get("longitude"))
            .ok_or("invalid_schema")?;
        // A valid static report has an identity but no position yet.
        if lat.is_null() && lon.is_null() {
            continue;
        }
        let lat = lat
            .as_f64()
            .filter(|v| (-90.0..=90.0).contains(v))
            .ok_or("invalid_schema")?;
        let lon = lon
            .as_f64()
            .filter(|v| (-180.0..=180.0).contains(v))
            .ok_or("invalid_schema")?;
        // UiFormat reports seconds since reception. Do not let an old AIS
        // position take precedence over a fresh xng position for the same ship.
        let seen = ship
            .get("last_signal")
            .map(|v| v.as_u64().ok_or("invalid_schema"))
            .transpose()?;
        if seen.is_some_and(|age| age > MAX_VESSEL_AGE_S) {
            stale = true;
            continue;
        }
        // AIS "not available": heading 511, course 360.
        let heading = ship["heading"]
            .as_f64()
            .filter(|h| *h < 360.0)
            .or(ship["cog"].as_f64().filter(|c| *c < 360.0))
            .or(ship["course"].as_f64().filter(|c| *c < 360.0))
            .unwrap_or(0.0);
        let name = ship["shipname"]
            .as_str()
            .map(str::trim)
            .filter(|s| !s.is_empty());
        ships.push(Vehicle {
            id: mmsi.clone(),
            callsign: name.unwrap_or(&mmsi).to_string(),
            vehicle_type: "ship".to_string(),
            lat,
            lng: lon,
            altitude: 0.0,
            speed: ship["speed"].as_f64().unwrap_or(0.0),
            heading,
            source: "ais-catcher".to_string(),
            seen: seen.map(|age| age as f64),
            mmsi: (!mmsi.is_empty()).then(|| mmsi.clone()),
            ship_type: ship["shiptype"].as_u64().filter(|t| *t > 0),
            category: None,
            aircraft_type: None,
            length: Some(
                ship["to_bow"].as_f64().unwrap_or(0.0) + ship["to_stern"].as_f64().unwrap_or(0.0),
            )
            .filter(|l| *l > 0.0 && *l < 1000.0),
            ..Default::default()
        });
    }
    let status = if !ships.is_empty() {
        "positions"
    } else if stale {
        "stale"
    } else if list.is_empty() {
        "empty"
    } else {
        "no_position"
    };
    Ok((ships, status))
}

#[cfg(test)]
mod ship_tests {
    use super::*;

    #[test]
    fn merges_metadata_from_a_second_decoder() {
        let mut kept = Vehicle {
            id: "ae144a".into(),
            vehicle_type: "aircraft".into(),
            ..Default::default()
        };
        let other = Vehicle {
            military: true,
            country: Some("United States".into()),
            aircraft_type: Some("C17".into()),
            ..Default::default()
        };
        merge_metadata(&mut kept, other);
        assert!(kept.military);
        assert_eq!(kept.country.as_deref(), Some("United States"));
        assert_eq!(kept.aircraft_type.as_deref(), Some("C17"));
        let mut ship = Vehicle {
            ship_type: Some(70),
            ..Default::default()
        };
        merge_metadata(
            &mut ship,
            Vehicle {
                ship_type: Some(35),
                ..Default::default()
            },
        );
        assert_eq!(ship.ship_type, Some(70));
    }

    #[test]
    fn matching_vessels_prefer_the_latest_known_report() {
        let ship = |age, lat| Vehicle {
            vehicle_type: "ship".into(),
            seen: age,
            lat,
            ..Default::default()
        };
        assert!(!current_position(&ship(Some(601.0), 1.0)));
        assert!(current_position(&ship(None, 1.0)));
        let mut unknown = ship(None, 1.0);
        merge_metadata(&mut unknown, ship(Some(200.0), 2.0));
        assert_eq!(unknown.lat, 1.0);
        let mut kept = ship(Some(32.0), 2.0);
        merge_metadata(&mut kept, ship(None, 9.0));
        assert_eq!(kept.lat, 2.0);
        merge_metadata(&mut kept, ship(Some(48.0), 3.0));
        assert_eq!(kept.lat, 2.0);
        merge_metadata(&mut kept, ship(Some(2.0), 4.0));
        assert_eq!(kept.lat, 4.0);
        assert_eq!(kept.seen, Some(2.0));
    }

    #[tokio::test]
    async fn ais_catcher_http_contract() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(async move {
            // Reduced v0.71 -N response after replaying upstream SAMPLE_A.
            let vessel = r#"{"count":1,"ships":[{"mmsi":366730000,"lat":37.803802,"lon":-122.392532,"heading":null,"cog":51.299999,"speed":20.800001,"last_signal":1}],"error":false}"#;
            for (code, body) in [
                ("404 Not Found", "[]"),
                ("200 OK", "<html>"),
                ("200 OK", vessel),
            ] {
                let (mut socket, _) = listener.accept().await.unwrap();
                let mut buffer = [0; 24];
                socket.read_exact(&mut buffer).await.unwrap();
                assert!(buffer.starts_with(b"GET /api/ships.json "));
                let response = format!(
                    "HTTP/1.1 {code}\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{body}",
                    body.len()
                );
                socket.write_all(response.as_bytes()).await.unwrap();
            }
        });
        assert_eq!(fetch_ais_vessels(&base).await.unwrap_err(), "http_404");
        assert_eq!(fetch_ais_vessels(&base).await.unwrap_err(), "invalid_json");
        let (ships, _) = fetch_ais_vessels(&base).await.unwrap();
        assert_eq!(ships[0].id, "366730000");
        assert_eq!(ships[0].seen, Some(1.0));
        assert_eq!(ships[0].heading, 51.299999);
        assert_eq!(ships[0].speed, 20.800001);
        server.await.unwrap();
    }

    #[test]
    fn ship_list_distinguishes_empty_stale_and_changed_formats() {
        use serde_json::json;
        assert_eq!(
            ships_from_json(&json!({"ships": [], "error": false}))
                .unwrap()
                .1,
            "empty"
        );
        for bad in [
            json!({}),
            json!({"ships": {}}),
            json!([[1, 2]]),
            json!([{"mmsi": 1, "lat": 91, "lon": 181}]),
        ] {
            assert_eq!(ships_from_json(&bad).unwrap_err(), "invalid_schema");
        }
        assert_eq!(
            ships_from_json(&json!({"ships": [], "error": true})).unwrap_err(),
            "decoder_error"
        );
        let mut data =
            json!({"ships":[{"mmsi": 123456789, "lat": 1, "lon": 2, "last_signal": 601}]});
        let (ships, status) = ships_from_json(&data).unwrap();
        assert!(ships.is_empty());
        assert_eq!(status, "stale");
        data["ships"][0]["last_signal"] = json!(7);
        assert_eq!(ships_from_json(&data).unwrap().0[0].seen, Some(7.0));
    }

    #[test]
    fn reads_ais_catcher_ships() {
        let data = serde_json::json!({ "ships": [
            { "mmsi": 2573000, "lat": 59.9, "lon": 10.7, "heading": 511, "cog": 360 },
            { "mmsi": "366998410", "lat": 37.8, "lon": -122.4, "shiptype": 70, "heading": 511, "cog": 91.5, "speed": 12.1, "shipname": "BAY TRADER " },
            { "mmsi": 1, "shiptype": 30, "lat": null, "lon": null }
        ]});
        let (ships, status) = ships_from_json(&data).unwrap();
        assert_eq!(status, "positions");
        assert_eq!(ships[1].speed, 12.1);
        assert_eq!(ships.len(), 2);
        assert_eq!(ships[0].mmsi.as_deref(), Some("002573000"));
        assert_eq!(ships[0].heading, 0.0);
        assert_eq!(ships[0].ship_type, None);
        assert_eq!(ships[1].callsign, "BAY TRADER");
        assert_eq!(ships[1].ship_type, Some(70));
        assert_eq!(ships[1].heading, 91.5);
    }
}
