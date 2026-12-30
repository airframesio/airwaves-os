//! Networks other than Airframes that take ACARS, VDL2 and HFDL
//! (`data/datalink-networks.json`).
//!
//! xng sends each mode to every target listed for it under
//! `[outputs.airframes.<mode>] targets` (xng 0.37+), in the format that
//! mode's decoder writes: acarsdec JSON for ACARS, dumpvdl2 JSON for VDL2,
//! dumphfdl JSON over TCP for HFDL. The person picks networks in
//! `XNG_DATALINK_NETWORKS` (ids, comma separated) and [`crate::xng::prepare`]
//! lists their endpoints next to Airframes' for every mode a network takes.
//! Airframes stays its own switch: with it off, only the networks get the
//! messages, over plain ports (no feed gateway connection).
//!
//! Other decoders (acarsdec, dumpvdl2, dumphfdl, ACARS Router) supply the
//! same networks through the manager: see [`crate::datalink_feed`].
//!
//! `GET /api/v1/datalink-networks` says which networks are picked, which of
//! their modes xng runs and sends (read back from the station file the
//! manager wrote), and how many messages xng decoded on each mode in the
//! last hour. Delivery itself can't be read back: UDP has no answer, so the
//! network's own status page is linked instead.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::OnceLock;

use axum::extract::{Path, State};
use axum::Json;
use serde::{Deserialize, Serialize};

use crate::handlers::apps::{recorded_app_env, recorded_app_ids};
use crate::ports::ConfigPort;
use crate::{AppError, AppState};

/// The xng setting that lists the networks, by id.
pub const NETWORKS_KEY: &str = "XNG_DATALINK_NETWORKS";
/// First xng that reads per-mode `targets`.
pub const MIN_XNG: (u32, u32, u32) = (0, 37, 0);
/// The modes these networks take, in the order they are shown.
pub const MODES: [&str; 3] = ["acars", "vdl2", "hfdl"];

const RAW: &str = include_str!("../data/datalink-networks.json");

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq)]
pub struct Endpoint {
    pub host: String,
    pub port: u16,
    pub protocol: String,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct Network {
    pub id: String,
    pub name: String,
    pub website: String,
    pub summary: String,
    /// Endpoint by mode (`acars`, `vdl2`, `hfdl`).
    pub feeds: BTreeMap<String, Endpoint>,
    #[serde(default)]
    pub check_url: Option<String>,
    pub identified_by: String,
    pub data_use: String,
}

#[derive(Deserialize)]
struct Registry {
    networks: Vec<Network>,
}

pub fn networks() -> &'static [Network] {
    static NETWORKS: OnceLock<Vec<Network>> = OnceLock::new();
    NETWORKS.get_or_init(|| {
        serde_json::from_str::<Registry>(RAW)
            .expect("data/datalink-networks.json is valid")
            .networks
    })
}

pub fn by_id(id: &str) -> Option<&'static Network> {
    networks().iter().find(|n| n.id == id)
}

/// The networks picked in the xng settings, in registry order. An id this
/// release doesn't know is refused rather than dropped, so a setting never
/// looks saved while nothing is sent.
pub fn chosen(
    env: &std::collections::HashMap<String, String>,
) -> Result<Vec<&'static Network>, String> {
    let raw = env.get(NETWORKS_KEY).map(String::as_str).unwrap_or("");
    let mut ids = Vec::new();
    for id in raw
        .split(|c: char| c == ',' || c == ';' || c.is_whitespace())
        .map(|s| s.trim().to_ascii_lowercase())
        .filter(|s| !s.is_empty())
    {
        if by_id(&id).is_none() {
            return Err(format!(
                "XNG can't send to the network '{id}': this Airwaves OS doesn't know it. Update Airwaves OS or turn it off."
            ));
        }
        if !ids.contains(&id) {
            ids.push(id);
        }
    }
    Ok(networks().iter().filter(|n| ids.contains(&n.id)).collect())
}

/// An endpoint as xng's `targets` take it, with its transport in front.
pub fn target(e: &Endpoint) -> String {
    format!("{}://{}:{}", e.protocol, e.host, e.port)
}

/// The network and mode a feed address belongs to.
pub fn network_at(host: &str, port: u16, protocol: &str) -> Option<(&'static str, &'static str)> {
    let host = host.trim().trim_end_matches('.').to_ascii_lowercase();
    // ADSB Italia takes these on its bare domain too.
    let host = match host.as_str() {
        "adsbitalia.it" => "feed.adsbitalia.it",
        other => other,
    };
    let protocol = protocol.trim().to_ascii_lowercase();
    networks().iter().find_map(|n| {
        n.feeds
            .iter()
            .find(|(_, e)| e.host == host && e.port == port && e.protocol == protocol)
            .and_then(|(mode, _)| MODES.iter().find(|m| **m == mode.as_str()))
            .map(|mode| (n.id.as_str(), *mode))
    })
}

// ---- status -------------------------------------------------------------

#[derive(Serialize, Debug, PartialEq)]
pub struct ModeStatus {
    pub mode: &'static str,
    /// xng has a radio on this mode (in the station file).
    pub decoding: bool,
    /// The station file sends this mode to the network.
    pub sending: bool,
    /// Messages xng decoded on this mode in the last hour, on this device.
    pub messages_last_hour: u64,
}

#[derive(Serialize, Debug)]
pub struct NetworkStatus {
    #[serde(flatten)]
    pub network: Network,
    /// Picked in xng's settings.
    pub chosen: bool,
    pub modes: Vec<ModeStatus>,
    /// The other decoders that can supply it.
    pub decoders: Vec<Supply>,
}

/// What one decoder (not xng) sends one network.
#[derive(Serialize, Debug, PartialEq)]
pub struct Supply {
    pub app_id: &'static str,
    pub chosen: bool,
    pub modes: Vec<SupplyMode>,
}

#[derive(Serialize, Debug, PartialEq)]
pub struct SupplyMode {
    pub mode: &'static str,
    /// Messages sent to the network in the last hour.
    pub sent_last_hour: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

/// A decoder other than xng that can supply these networks.
#[derive(Serialize, Debug)]
pub struct DecoderStatus {
    pub app_id: &'static str,
    pub name: String,
    pub modes: &'static [&'static str],
    pub installed: bool,
    pub running: bool,
    /// Can be picked now.
    pub ready: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
}

#[derive(Serialize, Debug)]
pub struct XngStatus {
    pub installed: bool,
    /// The xng image reads per-mode targets.
    pub supported: bool,
    pub feeds_airframes: bool,
    pub station_id: Option<String>,
}

#[derive(Serialize, Debug)]
pub struct Overview {
    pub xng: XngStatus,
    /// The ID the other decoders' messages are sent under.
    pub station_id: Option<String>,
    pub decoders: Vec<DecoderStatus>,
    pub networks: Vec<NetworkStatus>,
}

/// What a written station file runs and sends.
#[derive(Default, Debug)]
pub(crate) struct Written {
    /// Modes with a session.
    pub decoding: Vec<String>,
    /// Targets by mode, for modes with a session that is fed.
    pub targets: BTreeMap<String, Vec<String>>,
}

pub(crate) fn read_station(text: &str) -> Written {
    let Ok(v) = text.parse::<toml::Table>() else {
        return Written::default();
    };
    let sessions = v
        .get("session")
        .and_then(|s| s.as_array())
        .cloned()
        .unwrap_or_default();
    let mut w = Written::default();
    let af = v.get("outputs").and_then(|o| o.get("airframes"));
    let enabled = af.and_then(|a| a.get("enabled")).and_then(|e| e.as_bool()) == Some(true);
    for s in &sessions {
        let Some(mode) = s.get("mode").and_then(|m| m.as_str()) else {
            continue;
        };
        if !w.decoding.iter().any(|m| m == mode) {
            w.decoding.push(mode.to_string());
        }
        let fed = s.get("feed").and_then(|f| f.as_bool()) != Some(false);
        if !(enabled && fed) || w.targets.contains_key(mode) {
            continue;
        }
        let targets = af
            .and_then(|a| a.get(mode))
            .and_then(|m| m.get("targets"))
            .and_then(|t| t.as_array())
            .map(|t| {
                t.iter()
                    .filter_map(|x| x.as_str().map(str::to_owned))
                    .collect()
            })
            .unwrap_or_default();
        w.targets.insert(mode.to_string(), targets);
    }
    w
}

pub(crate) fn build(
    chosen: &[&'static Network],
    written: &Written,
    count: impl Fn(&str) -> u64,
) -> Vec<NetworkStatus> {
    networks()
        .iter()
        .map(|n| NetworkStatus {
            network: n.clone(),
            chosen: chosen.iter().any(|c| c.id == n.id),
            modes: MODES
                .iter()
                .filter_map(|mode| {
                    let e = n.feeds.get(*mode)?;
                    let decoding = written.decoding.iter().any(|m| m == mode);
                    Some(ModeStatus {
                        mode,
                        decoding,
                        sending: written
                            .targets
                            .get(*mode)
                            .is_some_and(|t| t.iter().any(|x| *x == target(e))),
                        messages_last_hour: if decoding { count(mode) } else { 0 },
                    })
                })
                .collect(),
            decoders: Vec::new(),
        })
        .collect()
}

fn supplies(n: &Network, picks: &crate::datalink_feed::Picks) -> Vec<Supply> {
    crate::datalink_feed::DECODERS
        .iter()
        .filter_map(|d| {
            let modes: Vec<SupplyMode> = d
                .modes
                .iter()
                .filter(|m| n.feeds.contains_key(**m))
                .map(|mode| {
                    let got = crate::datalink_feed::delivery(&n.id, d.app, mode);
                    SupplyMode { mode, sent_last_hour: got.sent_last_hour, error: got.error }
                })
                .collect();
            (!modes.is_empty()).then(|| Supply {
                app_id: d.app,
                chosen: picks.networks.get(&n.id).is_some_and(|apps| apps.contains(d.app)),
                modes,
            })
        })
        .collect()
}

async fn decoder_statuses(state: &AppState, config: &crate::domain::AirwavesConfig) -> Vec<DecoderStatus> {
    let catalog = crate::handlers::apps::load_catalog().await;
    let states = crate::datalink_feed::states(state).await;
    let ids = recorded_app_ids(config);
    crate::datalink_feed::DECODERS
        .iter()
        .map(|d| {
            let name = catalog.iter().find(|a| a.id == d.app).map_or(d.app, |a| a.name.as_str()).to_string();
            let installed = ids.iter().any(|i| i == d.app);
            let running = states.get(d.app).is_some_and(|s| s == "running");
            let note = if !installed {
                Some(format!("{name} isn't installed yet."))
            } else if let Some(why) = crate::datalink_feed::blocked(d, &recorded_app_env(config, d.app)) {
                Some(why)
            } else if !running {
                Some(format!("{name} is installed but not running. Start it in My Apps."))
            } else {
                None
            };
            DecoderStatus { app_id: d.app, name, modes: d.modes, installed, running, ready: note.is_none(), note }
        })
        .collect()
}

#[derive(Deserialize)]
pub struct DecodersUpdate {
    /// The decoders that supply this network from now on (not xng, which has
    /// its own setting). None turns it off.
    pub decoders: BTreeSet<String>,
    /// The ID to send under. Left out: the one already set, else xng's.
    #[serde(default)]
    pub station_id: Option<String>,
}

/// The settings with one network's decoders replaced. Decoders already
/// picked can stay whatever their state; a new one has to be installed.
fn with_decoders(
    config: &crate::domain::AirwavesConfig,
    network: &Network,
    update: &DecodersUpdate,
) -> Result<crate::domain::AirwavesConfig, AppError> {
    let bad = |m: String| Err(AppError::BadRequest(m));
    let mut picks = crate::datalink_feed::picks(config);
    let before = picks.networks.remove(&network.id).unwrap_or_default();
    let installed = recorded_app_ids(config);
    for app in &update.decoders {
        let Some(d) = crate::datalink_feed::decoder(app) else {
            return bad(format!("{app} can't send to {}.", network.name));
        };
        if !d.modes.iter().any(|m| network.feeds.contains_key(*m)) {
            return bad(format!("{} doesn't take what {app} decodes.", network.name));
        }
        if !before.contains(app) {
            if !installed.contains(app) {
                return bad(format!("Install {app} before sending its messages to {}.", network.name));
            }
            if let Some(why) = crate::datalink_feed::blocked(d, &recorded_app_env(config, app)) {
                return bad(format!("{app} can't send to {} yet. {why}", network.name));
            }
        }
    }
    if let Some(app) = crate::datalink_feed::doubled(config, &update.decoders) {
        return bad(format!(
            "ACARS Router already passes on what {app} decodes, so {} would get it twice. Pick one of them.",
            network.name
        ));
    }
    if let Some(id) = update.station_id.as_deref().filter(|id| !id.trim().is_empty()) {
        picks.station_id = Some(crate::xng::normalize_station_id(id).map_err(AppError::BadRequest)?);
    }
    if !update.decoders.is_empty() {
        if crate::datalink_feed::station_id(config, &picks).is_none() {
            return bad(format!(
                "Set a station ID (for example XX-KSEA) so {} can tell your feed apart.",
                network.name
            ));
        }
        picks.networks.insert(network.id.clone(), update.decoders.clone());
    }
    let mut next = config.clone();
    crate::datalink_feed::store(&mut next, &picks);
    crate::routes::validate(Some(config), &next)?;
    Ok(next)
}

/// `PUT /api/v1/datalink-networks/{id}/decoders`
pub async fn put_decoders(
    State(state): State<AppState>,
    Path(id): Path<String>,
    Json(update): Json<DecodersUpdate>,
) -> Result<Json<Overview>, AppError> {
    let network = by_id(&id).ok_or_else(|| AppError::NotFound(format!("No datalink network '{id}'")))?;
    {
        let _route_edit = crate::routes::EDIT.lock().await;
        let mut config = state.config.edit_config().await?;
        let next = with_decoders(&config, network, &update)?;
        config.preferences = next.preferences;
        crate::datalink_feed::apply(&config.save().await?);
    }
    get_overview(State(state)).await
}

pub async fn get_overview(State(state): State<AppState>) -> Result<Json<Overview>, AppError> {
    let config = state.config.read_config().await?;
    let installed = recorded_app_ids(&config)
        .iter()
        .any(|a| a == crate::xng::APP_ID);
    let env = recorded_app_env(&config, crate::xng::APP_ID);
    // A setting this release doesn't know reads as nothing picked here; the
    // save that wrote it was refused anyway.
    let chosen = chosen(&env).unwrap_or_default();
    let image = config
        .apps
        .as_array()
        .into_iter()
        .flatten()
        .find(|a| a["id"] == crate::xng::APP_ID)
        .and_then(|a| a["image"].as_str())
        .unwrap_or("");
    let written = if installed {
        let path = crate::xng::apps_dir()
            .join(crate::xng::APP_ID)
            .join("station.toml");
        tokio::fs::read_to_string(path)
            .await
            .map(|t| read_station(&t))
            .unwrap_or_default()
    } else {
        Written::default()
    };
    let picks = crate::datalink_feed::picks(&config);
    let networks = build(&chosen, &written, |mode| {
        crate::message_stats::decoder_type_count(crate::xng::APP_ID, mode, 60)
    });
    Ok(Json(Overview {
        xng: XngStatus {
            installed,
            supported: crate::xng::image_at_least(image, MIN_XNG),
            feeds_airframes: crate::xng::shared_station_id(&env).is_some(),
            station_id: env
                .get(crate::xng::STATION_ID_KEY)
                .and_then(|id| crate::xng::normalize_station_id(id).ok()),
        },
        station_id: crate::datalink_feed::station_id(&config, &picks),
        decoders: decoder_statuses(&state, &config).await,
        networks: networks
            .into_iter()
            .map(|mut n| {
                n.decoders = supplies(&n.network, &picks);
                n
            })
            .collect(),
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    #[test]
    fn registry_is_complete() {
        assert!(!networks().is_empty());
        for n in networks() {
            assert!(!n.feeds.is_empty(), "{}: no feeds", n.id);
            for (mode, e) in &n.feeds {
                assert!(
                    MODES.contains(&mode.as_str()),
                    "{}: unknown mode {mode}",
                    n.id
                );
                assert!(
                    matches!(e.protocol.as_str(), "udp" | "tcp"),
                    "{}: {mode} protocol",
                    n.id
                );
                assert!(e.port > 0 && !e.host.is_empty());
                // Never Airframes: xng feeds Airframes itself.
                assert_ne!(e.host, "feed.airframes.io");
            }
            assert!(n.website.starts_with("https://"));
            assert!(n
                .check_url
                .as_deref()
                .is_none_or(|u| u.starts_with("https://")));
            assert_eq!(n.id, n.id.to_ascii_lowercase());
        }
    }

    #[test]
    fn adsb_italia_endpoints() {
        let n = by_id("adsbitalia").unwrap();
        assert_eq!(target(&n.feeds["acars"]), "udp://feed.adsbitalia.it:5550");
        assert_eq!(target(&n.feeds["vdl2"]), "udp://feed.adsbitalia.it:5555");
        assert_eq!(target(&n.feeds["hfdl"]), "tcp://feed.adsbitalia.it:5556");
        assert_eq!(
            network_at("feed.adsbitalia.it", 5550, "UDP"),
            Some(("adsbitalia", "acars"))
        );
        assert_eq!(
            network_at("adsbitalia.it.", 5556, "tcp"),
            Some(("adsbitalia", "hfdl"))
        );
        assert_eq!(network_at("feed.adsbitalia.it", 5556, "udp"), None);
        // The ADS-B port belongs to the ADS-B registry, not this one.
        assert_eq!(network_at("feed.adsbitalia.it", 31108, "tcp"), None);
    }

    #[test]
    fn chosen_parses_and_refuses_unknown_ids() {
        let env = |v: &str| HashMap::from([(NETWORKS_KEY.to_string(), v.to_string())]);
        assert!(chosen(&HashMap::new()).unwrap().is_empty());
        assert!(chosen(&env(" ")).unwrap().is_empty());
        let picked = chosen(&env("ADSBItalia, adsbitalia")).unwrap();
        assert_eq!(
            picked.iter().map(|n| n.id.as_str()).collect::<Vec<_>>(),
            ["adsbitalia"]
        );
        let err = chosen(&env("adsbitalia,nowhere")).unwrap_err();
        assert!(err.contains("'nowhere'"), "{err}");
    }

    #[test]
    fn status_reads_the_station_file() {
        let text = r#"
station-id = "XX-TEST"
[outputs.airframes]
enabled = true
auto-suffix = true
[outputs.airframes.acars]
targets = ["feed.airframes.io:5550", "udp://feed.adsbitalia.it:5550"]
[[session]]
feed = true
sdr = "driver=rtlsdr,serial=1"
mode = "acars"
[[session]]
feed = true
sdr = "driver=rtlsdr,serial=2"
mode = "vdl2"
[[session]]
feed = false
sdr = "driver=rtlsdr,serial=3"
mode = "hfdl"
"#;
        let written = read_station(text);
        assert_eq!(written.decoding, ["acars", "vdl2", "hfdl"]);
        let picked = vec![by_id("adsbitalia").unwrap()];
        let rows = build(&picked, &written, |m| if m == "acars" { 7 } else { 3 });
        let modes = &rows
            .iter()
            .find(|r| r.network.id == "adsbitalia")
            .unwrap()
            .modes;
        let get = |m: &str| modes.iter().find(|s| s.mode == m).unwrap();
        assert_eq!(
            get("acars"),
            &ModeStatus {
                mode: "acars",
                decoding: true,
                sending: true,
                messages_last_hour: 7
            }
        );
        // VDL2 runs but has no ADSB Italia target; HFDL isn't fed at all.
        assert!(get("vdl2").decoding && !get("vdl2").sending);
        assert!(get("hfdl").decoding && !get("hfdl").sending);
        assert!(rows[0].chosen);
        // Garbage reads as nothing running.
        assert!(read_station("not = [toml").decoding.is_empty());
    }

    #[test]
    fn decoders_are_picked_per_network() {
        let config = |apps: serde_json::Value| -> crate::domain::AirwavesConfig {
            serde_json::from_value(serde_json::json!({
                "version":1,"device":{"id":"node1","name":"station","hostname":"host"},
                "station":{"latitude":0.0,"longitude":0.0,"altitude_m":0,"operator":""},
                "network":{"mode":"dhcp"},
                "services":{"gateway":{"enabled":true},"manager":{"enabled":true}},
                "apps":apps
            }))
            .unwrap()
        };
        let italia = by_id("adsbitalia").unwrap();
        let update = |apps: &[&str], id: Option<&str>| DecodersUpdate {
            decoders: apps.iter().map(|a| a.to_string()).collect(),
            station_id: id.map(str::to_owned),
        };
        let refused = |c: &crate::domain::AirwavesConfig, u: DecodersUpdate| {
            with_decoders(c, italia, &u).unwrap_err().to_string()
        };
        let extra = "--output=json:udp:host=airwaves-manager,port=5555";
        let c = config(serde_json::json!([
            {"id":"acarsdec","env":{"ACARSDEC_COMMAND_EXTRA":extra,"SOAPYSDR":"driver=rtlsdr,serial=A"}},
            {"id":"dumpvdl2","env":{"SOAPYSDR":"driver=rtlsdr,serial=B"}},
            {"id":"dumphfdl","env":{}}
        ]));
        assert!(refused(&c, update(&["acarsdec"], None)).contains("station ID"));
        assert!(refused(&c, update(&["acarsdec"], Some("no spaces"))).contains("may only use"));
        assert!(refused(&c, update(&["readsb"], Some("XX"))).contains("can't send"));
        assert!(refused(&c, update(&["acars-router"], Some("XX"))).contains("Install"));
        assert!(refused(&c, update(&["dumphfdl"], Some("XX"))).contains("DUMP_HFDL_COMMAND_EXTRA"));

        let on = with_decoders(&c, italia, &update(&["acarsdec", "dumpvdl2"], Some("xx-test"))).unwrap();
        let picks = crate::datalink_feed::picks(&on);
        assert_eq!(picks.station_id.as_deref(), Some("XX-TEST"));
        let rows = supplies(italia, &picks);
        let chosen: Vec<_> = rows.iter().filter(|r| r.chosen).map(|r| r.app_id).collect();
        assert_eq!(chosen, ["acarsdec", "dumpvdl2"]);
        assert_eq!(rows.len(), 4);

        // The station ID stays, and off is off.
        let off = with_decoders(&on, italia, &update(&[], None)).unwrap();
        assert!(crate::datalink_feed::picks(&off).networks.is_empty());
        assert!(with_decoders(&off, italia, &update(&["acarsdec"], None)).is_ok());

        // acarsdec already sends there with its own output setting.
        let mut own = c.clone();
        own.apps[0]["env"]["OUTPUT_SERVER"] = "feed.adsbitalia.it".into();
        own.apps[0]["env"]["OUTPUT_SERVER_PORT"] = "5550".into();
        own.apps[0]["env"]["OUTPUT_SERVER_MODE"] = "udp".into();
        assert!(refused(&own, update(&["acarsdec"], Some("XX"))).contains("already has a route"));
    }
}
