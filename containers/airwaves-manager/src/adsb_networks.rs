//! ADS-B networks this device can share with (`data/adsb-networks.json`).
//!
//! Two kinds:
//!
//! - **relay** networks take a Beast stream on a TCP port, and optionally
//!   MLAT through mlat-client. One app, the ADS-B Networks Feeder (catalog
//!   id `adsb-networks`, the Ultrafeeder image with no radio), feeds every
//!   relay network the person picks, each over its own connection with its
//!   own feeder ID. [`prepare`] turns the picks into `ULTRAFEEDER_CONFIG`.
//! - **app** networks need their own client software (Flightradar24,
//!   FlightAware, ...). Each has a catalog app whose id is the network id,
//!   so a route's destination names the app that owns it.
//!
//! The registry also tells the route inventory which feed addresses belong
//! to which network, so a network fed from Ultrafeeder, the relay app and a
//! dedicated app at once is caught as a duplicate. Stats are in
//! `adsb_stats.rs`.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::sync::OnceLock;

use serde::{Deserialize, Serialize};

use crate::domain::CatalogApp;
use crate::error::AppError;

/// Catalog id of the relay app.
pub const RELAY_APP: &str = "adsb-networks";
/// Networks the relay feeds, by id, comma separated (manager-only key).
pub const NETWORKS_KEY: &str = "AIRWAVES_NETWORKS";
/// The subset that also gets MLAT.
pub const MLAT_KEY: &str = "AIRWAVES_MLAT_NETWORKS";
/// Feeder ID per network: `adsb-lol=<uuid>;adsb-fi=<uuid>`.
pub const IDS_KEY: &str = "AIRWAVES_FEEDER_IDS";
/// Feed port per network that assigns one at registration: `aussieadsb=41234`.
pub const PORTS_KEY: &str = "AIRWAVES_FEED_PORTS";

/// Where the relay and the Airplanes.live feeder take UAT (978 MHz) from:
/// dump978's raw output. Blank host = 1090 MHz only (manager-only keys).
pub const UAT_HOST_KEY: &str = "AIRWAVES_UAT_HOST";
pub const UAT_PORT_KEY: &str = "AIRWAVES_UAT_PORT";
/// dump978's raw output port.
pub const UAT_PORT: u16 = 30978;

/// The secret setting that holds a registered station's key
/// (`AUSSIEADSB_KEY`). Like other networks' keys it is masked in the
/// config, backups and app logs, so it is kept out of [`IDS_KEY`].
pub fn station_key_setting(id: &str) -> String {
    format!("{}_KEY", id.to_ascii_uppercase().replace('-', "_"))
}

const RAW: &str = include_str!("../data/adsb-networks.json");

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Endpoint {
    pub host: String,
    pub port: u16,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Network {
    pub id: String,
    pub name: String,
    pub website: String,
    pub summary: String,
    /// `relay` or `app`.
    pub feed: String,
    /// The catalog app of an `app` network.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub app_id: Option<String>,
    #[serde(default)]
    pub beast: Option<Endpoint>,
    #[serde(default)]
    pub mlat: Option<Endpoint>,
    /// Extra mlat-client arguments the network asks for (`--no-udp`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mlat_args: Option<String>,
    /// `community`, `nonprofit` or `commercial`.
    pub operator: String,
    /// `none`, `optional` or `required`.
    pub account: String,
    /// Who makes the feeder ID: `from_site` when the network hands it out
    /// and feeding needs it (none is made); `site_optional` when the network
    /// can hand one out (for an account or perks) and one is made otherwise;
    /// `registered` when the manager registers the station with the network,
    /// which answers with the key and the station's own Beast port (the
    /// registry's port is 0; the key is also the MLAT name).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub feeder_id: Option<String>,
    /// Only enforce UUID syntax for operators that use UUIDs. Others issue opaque IDs.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub feeder_id_format: Option<String>,
    pub region: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub check_url: Option<String>,
    /// May hold `{uuid}`, `{serial}`, `{user}` or `{station}` (never a secret: the API is open to the LAN).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stats_url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub claim_url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub signup_url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub privacy_url: Option<String>,
    pub data_use: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub claim_note: Option<String>,
    /// How the network itself reports this feeder, when it can.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub network_status: Option<String>,
    /// How the app network's client reports its state.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub client_status: Option<String>,
}

impl Network {
    pub fn is_relay(&self) -> bool {
        self.feed == "relay"
    }

    /// The catalog app that feeds this network.
    pub fn app(&self) -> &str {
        if self.is_relay() {
            RELAY_APP
        } else {
            self.app_id.as_deref().unwrap_or(&self.id)
        }
    }
}

#[derive(Debug, Deserialize)]
struct Registry {
    networks: Vec<Network>,
}

pub fn networks() -> &'static [Network] {
    static NETWORKS: OnceLock<Vec<Network>> = OnceLock::new();
    NETWORKS.get_or_init(|| {
        serde_json::from_str::<Registry>(RAW)
            .expect("data/adsb-networks.json is valid")
            .networks
    })
}

pub fn by_id(id: &str) -> Option<&'static Network> {
    networks().iter().find(|n| n.id == id)
}

/// Apps that feed ADS-B networks: the relay and every dedicated client.
pub fn feeder_apps() -> impl Iterator<Item = &'static str> {
    std::iter::once(RELAY_APP).chain(
        networks()
            .iter()
            .filter(|n| !n.is_relay())
            .map(|n| n.app()),
    )
}

/// The setting a client fills in for itself on first start (AirNav's sharing
/// key, OpenSky's serial). The manager records it afterwards, so the running
/// container was made with it blank.
pub fn learned_setting(app_id: &str) -> Option<&'static str> {
    match app_id {
        "airnav-radar" => Some("SHARING_KEY"),
        "opensky-network" => Some("OPENSKY_SERIAL"),
        _ => None,
    }
}

pub fn is_feeder_app(id: &str) -> bool {
    feeder_apps().any(|a| a == id)
}

/// A dedicated client app (one container per network).
pub fn is_client_app(id: &str) -> bool {
    id != RELAY_APP && is_feeder_app(id)
}

/// The network fed at a Beast address, for the route inventory.
pub fn network_at(host: &str, port: u16) -> Option<&'static str> {
    let host = host.trim().trim_end_matches('.').to_ascii_lowercase();
    // adsb.lol also takes feeds on in.adsb.lol; ADS-B Italia on its bare domain.
    let host = match host.as_str() {
        "in.adsb.lol" => "feed.adsb.lol",
        "adsbitalia.it" => "feed.adsbitalia.it",
        "in.bharatradar.com" => "feed.bharatradar.com",
        other => other,
    };
    networks()
        .iter()
        // A port of 0 is assigned per station: any port on that host is it.
        .find(|n| n.beast.as_ref().is_some_and(|b| b.host == host && (b.port == port || b.port == 0)))
        .map(|n| n.id.as_str())
}

/// Apps that need the antenna altitude as a plain number of meters.
pub fn plain_altitude(app_id: &str) -> bool {
    matches!(app_id, "airnav-radar" | "opensky-network" | "sdrmap" | "radarvirtuel")
}

/// Apps that won't start without an altitude: it is filled even when feeders
/// only get an approximate location (an altitude alone places nothing).
pub fn needs_altitude(app_id: &str) -> bool {
    matches!(app_id, "airnav-radar" | "opensky-network")
}

fn value<'a>(env: &'a HashMap<String, String>, key: &str) -> &'a str {
    env.get(key).map(|v| v.trim()).unwrap_or("")
}

/// A comma (or space) separated id list, in order, without repeats.
pub fn id_list(raw: &str) -> Vec<String> {
    let mut seen = BTreeSet::new();
    raw.split(|c: char| c == ',' || c == ';' || c.is_whitespace())
        .map(|s| s.trim().to_ascii_lowercase())
        .filter(|s| !s.is_empty() && seen.insert(s.clone()))
        .collect()
}

/// `id=ID;id=ID` (newlines and commas also separate entries).
pub fn feeder_ids(raw: &str) -> BTreeMap<String, String> {
    raw.split([';', ',', '\n'])
        .filter_map(|e| {
            let (k, v) = e.split_once('=')?;
            let (k, v) = (k.trim().to_ascii_lowercase(), v.trim().to_string());
            (!k.is_empty() && !v.is_empty()).then_some((k, v))
        })
        .collect()
}

pub(crate) fn format_ids(ids: &BTreeMap<String, String>) -> String {
    ids.iter()
        .map(|(k, v)| format!("{k}={v}"))
        .collect::<Vec<_>>()
        .join(";")
}

/// A feeder ID goes into `uuid=` of a comma separated record.
pub fn valid_feeder_id(v: &str) -> bool {
    (8..=64).contains(&v.len()) && v.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
}

/// mlat-client takes letters, digits, `-` and `_` only.
fn clean_name(raw: &str) -> String {
    raw.trim()
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() || c == '-' || c == '_' { c } else { '_' })
        .collect()
}

/// What the relay feeds after [`prepare`].
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct RelayPlan {
    pub networks: Vec<String>,
    pub mlat: Vec<String>,
    pub ids: BTreeMap<String, String>,
    /// Beast ports the networks assigned (`registered` feeder IDs).
    pub ports: BTreeMap<String, u16>,
    /// dump978's raw output, when UAT is fed too.
    pub uat: Option<Endpoint>,
}

/// The UAT source in an app's settings: `Ok(None)` when none is set. The
/// value goes into `ULTRAFEEDER_CONFIG`, so anything but a plain host and
/// port is refused.
pub fn uat_source(env: &HashMap<String, String>) -> Result<Option<Endpoint>, AppError> {
    let host = value(env, UAT_HOST_KEY);
    if host.is_empty() {
        return Ok(None);
    }
    if !crate::app_sources::valid_host(host) {
        return Err(AppError::BadRequest(format!("{host} isn't a host name or address.")));
    }
    let port = value(env, UAT_PORT_KEY);
    let local = host.trim_end_matches('.').to_ascii_lowercase();
    if local == "airwaves-dump978" {
        return Ok(Some(Endpoint { host: local, port: UAT_PORT }));
    }
    let port = match port {
        "" => UAT_PORT,
        p => p.parse().ok().filter(|p| *p > 0).ok_or_else(|| {
            AppError::BadRequest(format!("{p} isn't a port number (1-65535)."))
        })?,
    };
    Ok(Some(Endpoint { host: host.to_string(), port }))
}

/// The `ULTRAFEEDER_CONFIG` record that reads UAT. readsb turns each message
/// into its 1090 MHz equivalent (marked as UAT-derived) and sends it to every
/// network it feeds.
pub fn uat_record(uat: &Endpoint) -> String {
    format!("adsb,{},{},uat_in", uat.host, uat.port)
}

pub fn relay_plan(env: &HashMap<String, String>) -> RelayPlan {
    let networks: Vec<String> = id_list(value(env, NETWORKS_KEY))
        .into_iter()
        .filter(|id| by_id(id).is_some_and(Network::is_relay))
        .collect();
    let mlat = id_list(value(env, MLAT_KEY))
        .into_iter()
        .filter(|id| networks.contains(id) && by_id(id).is_some_and(|n| n.mlat.is_some()))
        .collect();
    let mut ids = feeder_ids(value(env, IDS_KEY));
    ids.retain(|_, v| !v.contains(crate::handlers::config::REDACTED));
    for n in self::networks().iter().filter(|n| registered(n)) {
        if let Some(key) = env.get(&station_key_setting(&n.id)) {
            // An explicit clear or a masked setting must not resurrect a
            // legacy registration from the packed public IDs.
            let key = key.trim();
            if key.is_empty() || key.contains(crate::handlers::config::REDACTED) {
                ids.remove(&n.id);
            } else {
                // A freshly typed legacy ID supersedes the stored setting.
                // prepare_relay moves it into the private field on save.
                ids.entry(n.id.clone()).or_insert_with(|| key.to_string());
            }
        }
    }
    RelayPlan {
        networks,
        mlat,
        ids,
        ports: feeder_ids(value(env, PORTS_KEY))
            .into_iter()
            .filter_map(|(k, v)| Some((k, v.parse::<u16>().ok().filter(|p| *p > 0)?)))
            .collect(),
        // `prepare` refuses a bad source; here it only means no UAT.
        uat: uat_source(env).unwrap_or_default(),
    }
}

/// Where the relay sends a network's Beast: the registry's address, or for a
/// network that assigns ports, the port it gave this station.
pub fn beast_endpoint(n: &Network, plan: &RelayPlan) -> Option<Endpoint> {
    let b = n.beast.as_ref()?;
    let port = if b.port == 0 { *plan.ports.get(&n.id)? } else { b.port };
    Some(Endpoint { host: b.host.clone(), port })
}

/// A station the network registered: its key is both the feeder ID and a
/// credential, so it is never shown whole.
pub fn registered(n: &Network) -> bool {
    n.feeder_id.as_deref() == Some("registered")
}

/// The `ULTRAFEEDER_CONFIG` for a plan whose IDs are settled.
pub fn relay_config(plan: &RelayPlan) -> String {
    let mut records: Vec<String> = plan.uat.iter().map(uat_record).collect();
    for id in &plan.networks {
        let Some(n) = by_id(id) else { continue };
        let uuid = plan.ids.get(id).map(|u| format!(",uuid={u}")).unwrap_or_default();
        if let Some(b) = beast_endpoint(n, plan) {
            records.push(format!("adsb,{},{},beast_reduce_plus_out{uuid}", b.host, b.port));
        }
        if plan.mlat.contains(id) {
            if let Some(m) = &n.mlat {
                // A registered station is known to MLAT by its key.
                let name = match plan.ids.get(id) {
                    Some(key) if registered(n) => format!(",name={key}"),
                    _ => String::new(),
                };
                let args = n.mlat_args.as_ref().map(|a| format!(",{a}")).unwrap_or_default();
                records.push(format!("mlat,{},{}{name}{uuid}{args}", m.host, m.port));
            }
        }
    }
    records.join(";")
}

fn prepare_relay(app: &mut CatalogApp) -> Result<(), AppError> {
    let requested = id_list(value(&app.env, NETWORKS_KEY));
    if let Some(bad) = requested.iter().find(|id| !by_id(id).is_some_and(Network::is_relay)) {
        return Err(AppError::BadRequest(match by_id(bad) {
            Some(n) => format!("{} has its own app ({}). Install that instead.", n.name, n.app()),
            None => format!("{bad} isn't a network this feeder knows."),
        }));
    }
    uat_source(&app.env)?;
    let mut plan = relay_plan(&app.env);
    if plan.networks.is_empty() {
        return Err(AppError::BadRequest(
            "Pick at least one network to feed in Feeds, ADS-B networks.".into(),
        ));
    }
    // Keep IDs of networks turned off, so turning one back on finds the
    // same feeder. Make one for each new network the network doesn't issue.
    for id in &plan.networks {
        let n = by_id(id).expect("checked above");
        match plan.ids.get(id) {
            Some(v) if n.feeder_id_format.as_deref() == Some("uuid") => {
                if v.len() != 36 || !uuid::Uuid::parse_str(v).is_ok_and(|id| !id.is_nil()) {
                    return Err(AppError::BadRequest(format!(
                        "Use a valid receiver UUID for {} (8-4-4-4-12).", n.name
                    )));
                }
            }
            Some(v) if valid_feeder_id(v) => {}
            Some(_) => {
                return Err(AppError::BadRequest(format!(
                    "The feeder ID for {} can only hold letters, digits and dashes.",
                    n.name
                )))
            }
            None if registered(n) => {
                return Err(AppError::BadRequest(format!(
                    "Register the station with {} under Choose networks, or paste the key it gave you.",
                    n.name
                )))
            }
            None if n.feeder_id.as_deref() == Some("from_site") => {
                return Err(AppError::BadRequest(format!(
                    "{} needs the feeder ID registered on its site.",
                    n.name
                )))
            }
            None => {
                plan.ids.insert(id.clone(), uuid::Uuid::new_v4().to_string());
            }
        }
        if beast_endpoint(n, &plan).is_none() {
            return Err(AppError::BadRequest(format!(
                "{}'s feed port is missing. Look up the station's key again under Choose networks.",
                n.name
            )));
        }
    }
    let mut name = clean_name(value(&app.env, "MLAT_USER"));
    if name.is_empty() {
        let seed = uuid::Uuid::new_v4().simple().to_string();
        name = format!("airwaves-{}", &seed[..8]);
    }
    app.env.insert(NETWORKS_KEY.into(), plan.networks.join(","));
    app.env.insert(MLAT_KEY.into(), plan.mlat.join(","));
    // Registered stations' keys go in their own secret settings.
    let mut ids = plan.ids.clone();
    for n in networks().iter().filter(|n| registered(n)) {
        let setting = station_key_setting(&n.id);
        match ids.remove(&n.id) {
            Some(key) => {
                app.env.insert(setting, key);
            }
            // Never drop a key only because it arrived masked.
            None if value(&app.env, &setting) == crate::handlers::config::REDACTED => {}
            None => {
                app.env.remove(&setting);
            }
        }
    }
    app.env.insert(IDS_KEY.into(), format_ids(&ids));
    let ports = plan.ports.iter().map(|(k, v)| (k.clone(), v.to_string())).collect();
    app.env.insert(PORTS_KEY.into(), format_ids(&ports));
    app.env.insert("MLAT_USER".into(), name);
    app.env.insert("ULTRAFEEDER_CONFIG".into(), relay_config(&plan));
    // ADS-B Exchange's extra statistics upload is off unless asked for.
    app.env.entry("ADSBX_STATS".into()).or_insert_with(|| "disabled".into());
    // ADS-B Italia registers the feeder's name and location when it starts.
    if plan.networks.iter().any(|n| n == "adsbitalia") {
        app.env.insert("ADSBITALIA_REGISTRATION".into(), "enabled".into());
    } else {
        app.env.remove("ADSBITALIA_REGISTRATION");
    }
    Ok(())
}

fn trim(app: &mut CatalogApp, key: &str) -> String {
    let v = value(&app.env, key).to_string();
    if app.env.contains_key(key) {
        app.env.insert(key.into(), v.clone());
    }
    v
}

fn yes_no(app: &mut CatalogApp, key: &str, on: &str, off: &str) {
    let v = value(&app.env, key).to_ascii_lowercase();
    let enabled = matches!(v.as_str(), "true" | "1" | "yes" | "on" | "enabled");
    app.env.insert(key.into(), if enabled { on } else { off }.into());
}

/// Settle the settings an ADS-B feeder app is created with. The result is
/// what gets recorded, so IDs made here are kept. Other apps pass through.
pub fn prepare(app: &mut CatalogApp) -> Result<(), AppError> {
    if app.id != RELAY_APP && is_feeder_app(&app.id) {
        // A client with a blank key starts and then fails at the network;
        // refuse it before the working container is replaced.
        if let Some(f) = app
            .config_fields
            .iter()
            .find(|f| f.required && f.kind != "sdr" && value(&app.env, &f.key).is_empty())
        {
            return Err(AppError::BadRequest(format!("{} needs {}.", app.name, f.label)));
        }
    }
    match app.id.as_str() {
        RELAY_APP => prepare_relay(app)?,
        crate::airplaneslive::APP_ID => {
            uat_source(&app.env)?;
            crate::airplaneslive::prepare(app)
        }
        "flightradar24" => {
            let key = trim(app, "FR24KEY").to_ascii_lowercase();
            if !key.is_empty() && !(key.len() == 16 && key.bytes().all(|b| b.is_ascii_hexdigit())) {
                return Err(AppError::BadRequest(
                    "A Flightradar24 sharing key is 16 characters: digits and the letters a to f.".into(),
                ));
            }
            app.env.insert("FR24KEY".into(), key);
            // fr24feed only takes MLAT from Flightradar24's own receivers.
            app.env.insert("MLAT".into(), "no".into());
        }
        "flightaware" => {
            yes_no(app, "ALLOW_MLAT", "yes", "no");
            app.env.insert("RECEIVER_TYPE".into(), "relay".into());
        }
        "radar1090-uk" => {
            let key = trim(app, "RADAR1090_KEY");
            let hex = key.strip_prefix("0x").or_else(|| key.strip_prefix("0X")).unwrap_or(&key);
            if !key.is_empty() && !(hex.len() == 16 && hex.bytes().all(|b| b.is_ascii_hexdigit())) {
                return Err(AppError::BadRequest(
                    "A 1090MHz UK sharing key looks like 0x7A3DF151D95F3E9A.".into(),
                ));
            }
            if !key.is_empty() {
                app.env.insert("RADAR1090_KEY".into(), format!("0x{}", hex.to_ascii_uppercase()));
            }
        }
        "radarvirtuel" => {
            let email = trim(app, "RV_CONTRIB_EMAIL");
            trim(app, "RV_CONTRIB_NAME");
            if !email.is_empty() && !email.contains('@') {
                return Err(AppError::BadRequest(
                    "RadarVirtuel needs a contributor email address.".into(),
                ));
            }
            yes_no(app, "ENABLE_MLAT", "on", "off");
        }
        "airnav-radar" | "opensky-network" => {
            for k in ["SHARING_KEY", "OPENSKY_USERNAME", "OPENSKY_SERIAL"] {
                trim(app, k);
            }
            yes_no(app, "ENABLE_MLAT", "true", "false");
        }
        "sdrmap" => {
            trim(app, "SMUSERNAME");
            yes_no(app, "MLAT", "true", "false");
        }
        "planefinder" => {
            trim(app, "SHARECODE");
        }
        "adsbhub" => {
            trim(app, "CLIENTKEY");
        }
        _ => {}
    }
    Ok(())
}

/// Turn MLAT off in a feeder's own setting (an xng source has no verified
/// sample clock). The relay keeps its networks and drops only MLAT.
pub fn mlat_off(app: &mut CatalogApp) {
    let (key, off) = match app.id.as_str() {
        RELAY_APP => {
            app.env.insert(MLAT_KEY.into(), String::new());
            if app.env.contains_key("ULTRAFEEDER_CONFIG") {
                let plan = relay_plan(&app.env);
                app.env.insert("ULTRAFEEDER_CONFIG".into(), relay_config(&plan));
            }
            return;
        }
        "flightaware" => ("ALLOW_MLAT", "no"),
        "flightradar24" => ("MLAT", "no"),
        "sdrmap" => ("MLAT", "false"),
        "radarvirtuel" => ("ENABLE_MLAT", "off"),
        id if is_feeder_app(id) => ("ENABLE_MLAT", "false"),
        _ => return,
    };
    app.env.insert(key.into(), off.into());
}

/// Fill a `{uuid}`-style link template, or drop it when the value is unknown.
pub fn fill_link(template: &str, values: &HashMap<&str, String>) -> Option<String> {
    let mut out = template.to_string();
    while let Some(start) = out.find('{') {
        let end = out[start..].find('}')? + start;
        let key = &out[start + 1..end];
        let v = values.get(key).filter(|v| !v.is_empty())?;
        let encoded: String = v
            .bytes()
            .map(|b| {
                if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.') {
                    (b as char).to_string()
                } else {
                    format!("%{b:02X}")
                }
            })
            .collect();
        out.replace_range(start..=end, &encoded);
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn catalog() -> Vec<CatalogApp> {
        serde_json::from_str(include_str!(
            "../../../armbian/userpatches/extensions/airwaves-os/config/catalog.json"
        ))
        .unwrap()
    }

    /// The catalog app with its required fields filled in, then `env`.
    fn app(id: &str, env: &[(&str, &str)]) -> CatalogApp {
        let mut a = catalog().into_iter().find(|a| a.id == id).expect(id);
        for f in a.config_fields.clone() {
            if f.required && f.kind != "sdr" {
                let v = match f.key.as_str() {
                    "FR24KEY" => "0123456789abcdef",
                    "RADAR1090_KEY" => "0x0123456789ABCDEF",
                    "RV_CONTRIB_EMAIL" => "a@b.c",
                    _ => "x",
                };
                a.env.insert(f.key, v.into());
            }
        }
        for (k, v) in env {
            a.env.insert(k.to_string(), v.to_string());
        }
        a
    }

    #[test]
    fn clients_need_their_required_fields() {
        let err = prepare(&mut app("flightradar24", &[("FR24KEY", "  ")])).unwrap_err();
        assert!(err.to_string().contains("Flightradar24"), "{err}");
        assert!(prepare(&mut app("sdrmap", &[("SMPASSWORD", "")])).is_err());
        assert!(prepare(&mut app("adsbhub", &[])).is_ok());
    }

    #[test]
    fn readsb_and_ultrafeeder_suggest_no_network_the_feeder_serves() {
        // Each network is one pick in the ADS-B Networks Feeder (with its
        // own feeder ID, MLAT and stats); a second, bare entry on the
        // decoders would feed it twice.
        for app in catalog().iter().filter(|a| matches!(a.id.as_str(), "readsb" | "ultrafeeder")) {
            for f in &app.suggested_feeds {
                assert_eq!(network_at(&f.host, f.port), None, "{}: {}", app.id, f.id);
            }
        }
    }

    #[test]
    fn registry_is_complete_and_consistent() {
        let all = networks();
        assert!(all.len() >= 49);
        let ids: BTreeSet<_> = all.iter().map(|n| n.id.as_str()).collect();
        assert_eq!(ids.len(), all.len(), "network ids are unique");
        let apps: BTreeSet<_> = catalog().into_iter().map(|a| a.id).collect();
        assert!(apps.contains(RELAY_APP));
        for n in all {
            assert!(matches!(n.feed.as_str(), "relay" | "app"), "{}", n.id);
            assert!(matches!(n.operator.as_str(), "community" | "nonprofit" | "commercial"), "{}", n.id);
            assert!(matches!(n.account.as_str(), "none" | "optional" | "required"), "{}", n.id);
            if let Some(fmt) = &n.feeder_id_format {
                assert!(n.is_relay() && fmt == "uuid", "{}", n.id);
            }
            if let Some(f) = &n.feeder_id {
                assert!(matches!(f.as_str(), "from_site" | "site_optional" | "registered"), "{}: {f}", n.id);
                assert!(n.is_relay(), "{} feeder IDs are the relay's", n.id);
                if f == "site_optional" {
                    assert!(n.claim_note.is_some(), "{} says what its own feeder ID gets you", n.id);
                }
            }
            assert!(n.website.starts_with("https://"), "{}", n.id);
            for url in [&n.check_url, &n.stats_url, &n.claim_url, &n.signup_url, &n.privacy_url]
                .into_iter()
                .flatten()
            {
                assert!(url.starts_with("https://"), "{}: {url}", n.id);
            }
            // Goes into a comma and semicolon separated record.
            assert!(n.mlat_args.as_ref().is_none_or(|a| n.mlat.is_some() && a.starts_with("--") && !a.contains([',', ';'])), "{}", n.id);
            if n.is_relay() {
                assert!(n.beast.is_some(), "{} needs a Beast address", n.id);
                let assigned = n.beast.as_ref().is_some_and(|b| b.port == 0);
                assert_eq!(assigned, registered(n), "{}: only registered stations get their port later", n.id);
                assert!(n.app_id.is_none());
            } else {
                // Route owners are found by destination == app id.
                assert_eq!(n.app(), n.id, "{}", n.id);
                assert!(apps.contains(n.app()), "{} has a catalog app", n.id);
                let a = catalog().into_iter().find(|a| a.id == n.app()).unwrap();
                assert_eq!(a.category, "feeder");
                assert!(!a.requires.is_empty(), "{} needs a source", a.id);
                assert!(!a.install_notes.is_empty() && a.long_description.is_some());
            }
        }
        // Every catalog feeder that forwards ADS-B is a known network app.
        for a in catalog() {
            if a.requires.iter().any(|r| matches!(r.kind.as_str(), "beast" | "sbs")) {
                assert!(is_feeder_app(&a.id), "{} is missing from the registry", a.id);
            }
        }
    }

    #[test]
    fn beast_addresses_map_to_networks() {
        assert_eq!(network_at("feed.adsb.lol", 30004), Some("adsb-lol"));
        assert_eq!(network_at("IN.ADSB.LOL.", 30004), Some("adsb-lol"));
        assert_eq!(network_at("feed.airplanes.live", 30004), Some("airplanes-live"));
        assert_eq!(network_at("feed.push.plane.watch", 12345), Some("plane-watch"));
        assert_eq!(network_at("dati.flyitalyadsb.com", 4905), Some("flyitalyadsb"));
        assert_eq!(network_at("feed.skytrackinsights.com", 32004), Some("skytrack"));
        assert_eq!(network_at("feed.skystackaviation.com", 30004), Some("yonder"));
        assert_eq!(network_at("feed.bharatradar.com", 30004), Some("bharatradar"));
        assert_eq!(network_at("feed.adsb.co", 30004), Some("adsb-co"));
        assert_eq!(network_at("feed.adsb.lol", 30005), None);
        let mut seen = BTreeSet::new();
        for n in networks() {
            if let Some(b) = &n.beast {
                assert!(seen.insert((b.host.clone(), b.port)), "{} shares a feed address", n.id);
            }
        }
    }

    #[test]
    fn relay_prepare_builds_one_connection_per_network() {
        let mut a = app(RELAY_APP, &[
            (NETWORKS_KEY, "adsb-lol, adsb-fi,flyoverhead,adsb-lol"),
            (MLAT_KEY, "adsb-fi,flyoverhead,adsbexchange"),
            ("MLAT_USER", "Roof antenna!"),
        ]);
        prepare(&mut a).unwrap();
        assert_eq!(a.env[NETWORKS_KEY], "adsb-lol,adsb-fi,flyoverhead");
        // FlyOverhead has no MLAT; ADS-B Exchange isn't fed.
        assert_eq!(a.env[MLAT_KEY], "adsb-fi");
        assert_eq!(a.env["MLAT_USER"], "Roof_antenna_");
        let ids = feeder_ids(&a.env[IDS_KEY]);
        assert_eq!(ids.len(), 3);
        assert_ne!(ids["adsb-lol"], ids["adsb-fi"], "networks can't link feeds by ID");
        let cfg = a.env["ULTRAFEEDER_CONFIG"].clone();
        assert_eq!(
            cfg,
            format!(
                "adsb,feed.adsb.lol,30004,beast_reduce_plus_out,uuid={};adsb,feed.adsb.fi,30004,beast_reduce_plus_out,uuid={b};mlat,feed.adsb.fi,31090,uuid={b};adsb,feed.flyoverhead.com,30004,beast_reduce_plus_out,uuid={}",
                ids["adsb-lol"], ids["flyoverhead"], b = ids["adsb-fi"]
            )
        );
        assert!(crate::location::mlat_enabled(&a.env));
        assert!(!a.env.contains_key("ADSBITALIA_REGISTRATION"));
        assert_eq!(a.env["ADSBX_STATS"], "disabled");

        // A re-apply keeps every ID, also for a network turned off and on.
        a.env.insert(NETWORKS_KEY.into(), "adsb-fi,adsbitalia".into());
        prepare(&mut a).unwrap();
        let again = feeder_ids(&a.env[IDS_KEY]);
        assert_eq!(again["adsb-fi"], ids["adsb-fi"]);
        assert_eq!(again["adsb-lol"], ids["adsb-lol"]);
        assert_eq!(a.env["ADSBITALIA_REGISTRATION"], "enabled");
        a.env.insert(NETWORKS_KEY.into(), "adsb-lol".into());
        prepare(&mut a).unwrap();
        assert!(a.env["ULTRAFEEDER_CONFIG"].ends_with(&format!("uuid={}", ids["adsb-lol"])));
        assert!(!crate::location::mlat_enabled(&a.env));
    }

    #[test]
    fn uat_is_read_once_for_every_network() {
        let mut a = app(RELAY_APP, &[(NETWORKS_KEY, "adsb-lol,crosswind")]);
        prepare(&mut a).unwrap();
        assert!(!a.env["ULTRAFEEDER_CONFIG"].contains("uat_in"), "off unless picked");
        a.env.insert(UAT_HOST_KEY.into(), "Airwaves-dump978.".into());
        a.env.insert(UAT_PORT_KEY.into(), "1".into());
        prepare(&mut a).unwrap();
        let cfg = &a.env["ULTRAFEEDER_CONFIG"];
        assert!(cfg.starts_with("adsb,airwaves-dump978,30978,uat_in;adsb,feed.adsb.lol,30004,"), "{cfg}");
        assert_eq!(cfg.matches("uat_in").count(), 1);
        // Turning MLAT off rebuilds the config and keeps UAT.
        mlat_off(&mut a);
        assert!(a.env["ULTRAFEEDER_CONFIG"].contains("30978,uat_in"));
        a.env.insert(UAT_HOST_KEY.into(), "192.168.1.20".into());
        a.env.insert(UAT_PORT_KEY.into(), "".into());
        prepare(&mut a).unwrap();
        assert!(a.env["ULTRAFEEDER_CONFIG"].starts_with("adsb,192.168.1.20,30978,uat_in;"));
        // Nothing else can be smuggled into the config.
        for (host, port) in [("x,1,beast_out;adsb,evil", ""), ("pi.local", "0"), ("pi.local", "1,uuid=x")] {
            a.env.insert(UAT_HOST_KEY.into(), host.into());
            a.env.insert(UAT_PORT_KEY.into(), port.into());
            assert!(prepare(&mut a).is_err(), "{host} {port}");
        }
    }

    #[test]
    fn san_network_mlat_stays_on_tcp() {
        let id = "0a1b2c3d-1234-4678-9abc-0123456789ab";
        let mut a = app(RELAY_APP, &[(NETWORKS_KEY, "sannetwork"), (MLAT_KEY, "sannetwork")]);
        assert!(prepare(&mut a).is_err(), "needs the UUID SAN issues");
        a.env.insert(IDS_KEY.into(), format!("sannetwork={id}"));
        prepare(&mut a).unwrap();
        assert_eq!(a.env["ULTRAFEEDER_CONFIG"], format!(
            "adsb,ingest.sannetwork.net,30004,beast_reduce_plus_out,uuid={id};mlat,ingest.sannetwork.net,31093,uuid={id},--no-udp"
        ));
    }

    #[test]
    fn registered_and_generated_uuid_routes_are_distinct_and_persistent() {
        let routes = [
            ("aerodatabox", "feed.aerodatabox.com", 30004, true),
            ("airport-frequencies", "feed.airport-frequencies.com", 30004, true),
            ("arksignal", "feed.arksignal.net", 30004, true),
            ("bharatradar", "feed.bharatradar.com", 30004, true),
            ("skytrack", "feed.skytrackinsights.com", 32004, false),
            ("yonder", "feed.skystackaviation.com", 30004, false),
        ];
        let names = routes.iter().map(|r| r.0).collect::<Vec<_>>().join(",");
        let sky = uuid::Uuid::new_v4().to_string();
        let yonder = uuid::Uuid::new_v4().to_string();
        let registered = format!("skytrack={sky};yonder={yonder}");
        let mut a = app(RELAY_APP, &[(NETWORKS_KEY, &names), (IDS_KEY, &registered)]);
        prepare(&mut a).unwrap();
        assert!(!a.env["ULTRAFEEDER_CONFIG"].contains("mlat,"));
        let ids = feeder_ids(&a.env[IDS_KEY]);
        assert_eq!(ids["skytrack"], sky);
        assert_eq!(ids["yonder"], yonder);
        assert_eq!(ids.values().collect::<BTreeSet<_>>().len(), routes.len());
        a.env.insert(MLAT_KEY.into(), names);
        prepare(&mut a).unwrap();
        assert_eq!(ids, feeder_ids(&a.env[IDS_KEY]));
        let mut expected = Vec::new();
        for (id, host, port, mlat) in routes {
            assert_eq!(network_at(host, port), Some(id));
            let uuid = &ids[id];
            expected.push(format!("adsb,{host},{port},beast_reduce_plus_out,uuid={uuid}"));
            if mlat {
                expected.push(format!("mlat,{host},31090,uuid={uuid}"));
            }
        }
        assert_eq!(a.env["ULTRAFEEDER_CONFIG"], expected.join(";"));
        assert_eq!(network_at("in.bharatradar.com", 30004), Some("bharatradar"));
    }

    #[test]
    fn refuse_missing_registered_ids_and_malformed_receiver_uuids() {
        for id in ["skytrack", "yonder"] {
            assert!(prepare(&mut app(RELAY_APP, &[(NETWORKS_KEY, id)])).is_err());
        }
        for id in ["skytrack", "yonder", "aerodatabox", "airport-frequencies", "arksignal", "bharatradar"] {
            for bad in ["not-a-uuid", "00000000-0000-0000-0000-000000000000", "11111111222233334444555555555555"] {
                let mut a = app(RELAY_APP, &[(NETWORKS_KEY, id), (IDS_KEY, &format!("{id}={bad}"))]);
                assert!(prepare(&mut a).is_err(), "{id}: {bad}");
            }
        }
    }

    #[test]
    fn relay_refuses_what_it_cant_feed() {
        for (nets, ids) in [
            ("", ""),
            ("flightradar24", ""),
            ("nowhere", ""),
            ("skydex", ""),
            ("yonder", ""),
            ("adsb-lol", "adsb-lol=bad id,with=comma"),
        ] {
            let mut a = app(RELAY_APP, &[(NETWORKS_KEY, nets), (IDS_KEY, ids)]);
            assert!(prepare(&mut a).is_err(), "{nets} {ids}");
        }
        let mut a = app(RELAY_APP, &[(NETWORKS_KEY, "skydex"), (IDS_KEY, "skydex=0a1b2c3d-1234")]);
        prepare(&mut a).unwrap();
        assert!(a.env["ULTRAFEEDER_CONFIG"].contains("uuid=0a1b2c3d-1234"));
    }

    #[test]
    fn site_optional_ids_are_made_or_pasted() {
        // FlightDeck feeds without its own ID; one is made.
        let mut a = app(RELAY_APP, &[(NETWORKS_KEY, "flightdeck")]);
        prepare(&mut a).unwrap();
        let made = feeder_ids(&a.env[IDS_KEY])["flightdeck"].clone();
        assert!(uuid::Uuid::parse_str(&made).is_ok());
        // The ID FlightDeck hands out replaces it and is kept.
        a.env.insert(IDS_KEY.into(), "flightdeck=fd-7Q2K9X4M".into());
        prepare(&mut a).unwrap();
        assert_eq!(feeder_ids(&a.env[IDS_KEY])["flightdeck"], "fd-7Q2K9X4M");
        assert!(a.env["ULTRAFEEDER_CONFIG"].ends_with("beast_reduce_plus_out,uuid=fd-7Q2K9X4M"));
        a.env.insert(IDS_KEY.into(), "flightdeck=fd 7Q2K9X4M".into());
        assert!(prepare(&mut a).is_err());
        for id in ["flightdeck", "planetrack"] {
            assert_eq!(by_id(id).unwrap().feeder_id.as_deref(), Some("site_optional"), "{id}");
        }
    }

    #[test]
    fn registered_stations_feed_their_own_port() {
        let key = "3f2a9c1e-77b0-4d1a-9b8e-0c5d2e6f1a44";
        let mut a = app(RELAY_APP, &[(NETWORKS_KEY, "aussieadsb,adsb-lol"), (MLAT_KEY, "aussieadsb")]);
        // No key: nothing is made up, the station has to be registered.
        assert!(prepare(&mut a).is_err());
        // A key without its port (typed into the app settings by hand).
        a.env.insert(IDS_KEY.into(), format!("aussieadsb={key}"));
        assert!(prepare(&mut a).is_err());
        a.env.insert(PORTS_KEY.into(), "aussieadsb=41234".into());
        prepare(&mut a).unwrap();
        // The key moves to its own secret setting, out of the feeder IDs.
        assert_eq!(a.env["AUSSIEADSB_KEY"], key);
        assert!(crate::handlers::config::is_sensitive_key("AUSSIEADSB_KEY"));
        assert!(!a.env[IDS_KEY].contains(key));
        let cfg = &a.env["ULTRAFEEDER_CONFIG"];
        assert!(cfg.contains(&format!("adsb,aussieadsb.com,41234,beast_reduce_plus_out,uuid={key}")), "{cfg}");
        assert!(cfg.contains(&format!("mlat,aussieadsb.com,30000,name={key},uuid={key}")), "{cfg}");
        assert_eq!(a.env[PORTS_KEY], "aussieadsb=41234");
        // Other networks' MLAT records carry no name of their own.
        a.env.insert(MLAT_KEY.into(), "aussieadsb,adsb-lol".into());
        prepare(&mut a).unwrap();
        assert!(a.env["ULTRAFEEDER_CONFIG"].contains("mlat,feed.adsb.lol,31090,uuid="));
        // Turned off, the key and port are kept for next time.
        a.env.insert(NETWORKS_KEY.into(), "adsb-lol".into());
        prepare(&mut a).unwrap();
        assert!(!a.env["ULTRAFEEDER_CONFIG"].contains("aussieadsb"));
        assert_eq!(a.env[PORTS_KEY], "aussieadsb=41234");
        assert_eq!(a.env["AUSSIEADSB_KEY"], key);
        // A key typed into the feeder IDs replaces the stored one.
        let other = "7c1d2e3f-0000-4a1b-8c2d-3e4f5a6b7c8d";
        a.env.insert(IDS_KEY.into(), format!("aussieadsb={other}"));
        prepare(&mut a).unwrap();
        assert_eq!(a.env["AUSSIEADSB_KEY"], other);
        assert!(!a.env[IDS_KEY].contains(other));
        // A masked key sent back from the settings page isn't a key.
        a.env.insert("AUSSIEADSB_KEY".into(), crate::handlers::config::REDACTED.into());
        assert!(!relay_plan(&a.env).ids.contains_key("aussieadsb"));
        // Cleared, it's gone.
        a.env.insert("AUSSIEADSB_KEY".into(), String::new());
        prepare(&mut a).unwrap();
        assert!(!a.env.contains_key("AUSSIEADSB_KEY"));
        // The route inventory knows the station's port belongs to AussieADSB.
        assert_eq!(network_at("aussieadsb.com", 41234), Some("aussieadsb"));
    }

    #[test]
    fn mlat_off_keeps_networks() {
        let mut a = app(RELAY_APP, &[(NETWORKS_KEY, "adsb-lol,adsb-fi"), (MLAT_KEY, "adsb-lol,adsb-fi")]);
        prepare(&mut a).unwrap();
        assert!(crate::location::mlat_enabled(&a.env));
        mlat_off(&mut a);
        assert!(!crate::location::mlat_enabled(&a.env));
        assert_eq!(a.env["ULTRAFEEDER_CONFIG"].matches("adsb,").count(), 2);
        for (id, key) in [
            ("flightaware", "ALLOW_MLAT"),
            ("airnav-radar", "ENABLE_MLAT"),
            ("opensky-network", "ENABLE_MLAT"),
            ("sdrmap", "MLAT"),
            ("radarvirtuel", "ENABLE_MLAT"),
            ("plane-watch", "ENABLE_MLAT"),
        ] {
            let mut c = app(id, &[(key, "yes")]);
            prepare(&mut c).unwrap();
            assert!(crate::location::mlat_enabled(&c.env), "{id}");
            mlat_off(&mut c);
            prepare(&mut c).unwrap();
            assert!(!crate::location::mlat_enabled(&c.env), "{id}");
        }
    }

    #[test]
    fn client_keys_are_checked_and_normalized() {
        let mut fr = app("flightradar24", &[("FR24KEY", " A1B2C3D4E5F6A7B8 "), ("MLAT", "yes")]);
        prepare(&mut fr).unwrap();
        assert_eq!(fr.env["FR24KEY"], "a1b2c3d4e5f6a7b8");
        assert_eq!(fr.env["MLAT"], "no");
        assert!(prepare(&mut app("flightradar24", &[("FR24KEY", "my-email@example.com")])).is_err());

        let mut uk = app("radar1090-uk", &[("RADAR1090_KEY", "7a3df151d95f3e9a")]);
        prepare(&mut uk).unwrap();
        assert_eq!(uk.env["RADAR1090_KEY"], "0x7A3DF151D95F3E9A");
        assert!(prepare(&mut app("radar1090-uk", &[("RADAR1090_KEY", "0x123")])).is_err());

        assert!(prepare(&mut app("radarvirtuel", &[("RV_CONTRIB_EMAIL", "nobody")])).is_err());
        let mut rv = app("radarvirtuel", &[("RV_CONTRIB_EMAIL", "a@b.c"), ("ENABLE_MLAT", "true")]);
        prepare(&mut rv).unwrap();
        assert_eq!(rv.env["ENABLE_MLAT"], "on");
    }

    #[test]
    fn links_fill_or_drop() {
        let mut v = HashMap::new();
        v.insert("serial", "EXTRPI012345".to_string());
        assert_eq!(
            fill_link("https://www.airnavradar.com/stations/{serial}", &v).as_deref(),
            Some("https://www.airnavradar.com/stations/EXTRPI012345")
        );
        assert_eq!(fill_link("https://sdrmap.org/?station={user}", &v), None);
        v.insert("user", "a b&c".to_string());
        assert_eq!(
            fill_link("https://sdrmap.org/?station={user}", &v).as_deref(),
            Some("https://sdrmap.org/?station=a%20b%26c")
        );
    }
}
