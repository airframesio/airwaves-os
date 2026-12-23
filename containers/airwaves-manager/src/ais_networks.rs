//! AIS networks this device can share with (`data/ais-networks.json`).
//!
//! One app feeds them all: the AIS Networks Feeder (catalog id
//! `ais-networks`), the AIS-catcher image with no radio. It reads AIS as
//! NMEA text over TCP from an AIS source (xng, the AIS-catcher app, or a
//! receiver elsewhere on the network: the `nmea` source kind) and sends each
//! network the person picks its own copy, the way that network takes it:
//! UDP to a port the network hands out, an HTTP upload with a station name
//! and key, or AIS-catcher's community hub.
//!
//! The relay is configured by a file, not a command line: [`write_config`]
//! renders `ais-networks.json` (AIS-catcher's own config format) into the
//! app's directory, mounted read-only at `/config`. Keys and passwords stay
//! in that file (mode 0600) and out of the container's environment, and a
//! container re-created from the catalog alone (reconcile, radio changes)
//! still finds its settings. Every output is labelled with its network id, so
//! the relay's `/api/output_stats.json` gives per-network stats
//! (`ais_stats.rs`).
//!
//! The person's entries are recorded as `AIS_<ID>_<FIELD>` settings
//! (`AIS_MARINETRAFFIC_PORT`, `AIS_APRSFI_KEY`, ...); `KEY` fields are
//! secrets (masked by the config API and in logs).

use std::collections::{BTreeSet, HashMap};
use std::sync::{Arc, LazyLock, OnceLock};

use serde::{Deserialize, Serialize};

use crate::domain::CatalogApp;
use crate::error::AppError;

/// Catalog id of the relay app.
pub const RELAY_APP: &str = "ais-networks";
/// Networks the relay feeds, by id, comma separated (manager-only key).
pub const NETWORKS_KEY: &str = "AIRWAVES_AIS_NETWORKS";
/// Where the AIS comes from (NMEA over TCP).
pub const HOST_KEY: &str = "NMEAHOST";
pub const PORT_KEY: &str = "NMEAPORT";
/// The port xng and the AIS-catcher app serve NMEA on, on the app network.
pub const NMEA_PORT: u16 = 10110;
/// The relay's web server (stats only; not published on the device).
pub const STATS_PORT: u16 = 8100;
pub const CONFIG_FILE: &str = "ais-networks.json";
/// Prefix of the per-network settings.
const FIELD_PREFIX: &str = "AIS_";
/// How the community hub output names itself in AIS-catcher's stats.
pub const HUB_LABEL: &str = "Community Feed";

const RAW: &str = include_str!("../data/ais-networks.json");

/// How a network takes data.
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct Output {
    /// `udp`, `http` or `hub` (AIS-catcher's community hub).
    #[serde(rename = "type")]
    pub kind: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub host: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub port: Option<u16>,
    /// HTTP only, may hold `{key}` and the other field names.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub userpwd: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub protocol: Option<String>,
    /// Seconds between HTTP uploads.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub interval: Option<u32>,
    #[serde(default)]
    pub gzip: bool,
}

/// Something the person enters for a network.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Field {
    /// `port`, `host`, `key` (a secret), `station` or `callsign`.
    pub name: String,
    pub label: String,
    #[serde(default)]
    pub required: bool,
    pub help: String,
}

impl Field {
    pub fn secret(&self) -> bool {
        self.name == "key"
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Network {
    pub id: String,
    pub name: String,
    pub website: String,
    pub summary: String,
    pub output: Output,
    #[serde(default)]
    pub fields: Vec<Field>,
    /// `community`, `nonprofit` or `commercial`.
    pub operator: String,
    /// `none`, `optional` or `required`.
    pub account: String,
    pub region: String,
    /// May hold `{station}` or `{callsign}` (never a secret: the API is open to the LAN).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stats_url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub signup_url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub privacy_url: Option<String>,
    pub data_use: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub setup_note: Option<String>,
}

impl Network {
    #[cfg(test)]
    pub fn field(&self, name: &str) -> Option<&Field> {
        self.fields.iter().find(|f| f.name == name)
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
            .expect("data/ais-networks.json is valid")
            .networks
    })
}

pub fn by_id(id: &str) -> Option<&'static Network> {
    networks().iter().find(|n| n.id == id)
}

/// The network an output in AIS-catcher's stats belongs to.
pub fn by_output(description: &str) -> Option<&'static Network> {
    if description == HUB_LABEL {
        return networks().iter().find(|n| n.output.kind == "hub");
    }
    by_id(description)
}

/// The setting a network's field is recorded under: `AIS_MLAT_UK_PORT`.
pub fn env_key(network: &str, field: &str) -> String {
    format!(
        "{FIELD_PREFIX}{}_{}",
        network.to_ascii_uppercase().replace('-', "_"),
        field.to_ascii_uppercase()
    )
}

fn value<'a>(env: &'a HashMap<String, String>, key: &str) -> &'a str {
    env.get(key).map(|v| v.trim()).unwrap_or("")
}

/// A field's recorded value (trimmed, empty when unset).
pub fn field_value<'a>(env: &'a HashMap<String, String>, network: &str, field: &str) -> &'a str {
    value(env, &env_key(network, field))
}

/// A comma (or space) separated id list, in order, without repeats.
pub fn id_list(raw: &str) -> Vec<String> {
    let mut seen = BTreeSet::new();
    raw.split(|c: char| c == ',' || c == ';' || c.is_whitespace())
        .map(|s| s.trim().to_ascii_lowercase())
        .filter(|s| !s.is_empty() && seen.insert(s.clone()))
        .collect()
}

/// The networks the relay feeds, in the order they were picked.
pub fn plan(env: &HashMap<String, String>) -> Vec<&'static Network> {
    id_list(value(env, NETWORKS_KEY))
        .iter()
        .filter_map(|id| by_id(id))
        .collect()
}

fn valid_host(h: &str) -> bool {
    !h.is_empty()
        && h.len() <= 253
        && !h.starts_with('-')
        && h.chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | ':' | '[' | ']'))
}

fn valid_uuid(v: &str) -> bool {
    uuid::Uuid::parse_str(v).is_ok() && v.len() == 36
}

/// Check and tidy one field. Returns the value to record.
fn check_field(n: &Network, f: &Field, raw: &str) -> Result<String, String> {
    let v = raw.trim();
    if v.is_empty() {
        return if f.required {
            Err(format!("{} needs its {}.", n.name, f.label.to_lowercase()))
        } else {
            Ok(String::new())
        };
    }
    let bad = |what: &str| Err(format!("The {} for {} {what}.", f.label.to_lowercase(), n.name));
    match f.name.as_str() {
        "port" => match v.parse::<u16>() {
            Ok(p) if p > 0 => Ok(p.to_string()),
            _ => bad("must be a port number (1-65535)"),
        },
        "host" => {
            let h = v.trim_end_matches('.').to_ascii_lowercase();
            if valid_host(&h) {
                Ok(h)
            } else {
                bad("must be a host name or IP address")
            }
        }
        "key" if n.output.kind == "hub" => {
            let k = v.to_ascii_lowercase();
            if valid_uuid(&k) {
                Ok(k)
            } else {
                bad("looks like 12345678-abcd-4ef0-9876-0123456789ab")
            }
        }
        "key" => {
            if v.len() <= 200 && v.bytes().all(|b| b.is_ascii_graphic()) {
                Ok(v.to_string())
            } else {
                bad("can't hold spaces or characters outside plain ASCII")
            }
        }
        "callsign" => {
            let c = v.to_ascii_uppercase();
            let (call, ssid) = c.split_once('-').unwrap_or((&c, ""));
            let call_ok = (3..=7).contains(&call.len())
                && call.bytes().all(|b| b.is_ascii_alphanumeric())
                && call.bytes().any(|b| b.is_ascii_digit());
            let ssid_ok = ssid.is_empty() || (ssid.len() <= 2 && ssid.bytes().all(|b| b.is_ascii_alphanumeric()));
            if call_ok && ssid_ok {
                Ok(c)
            } else {
                bad("must be an amateur radio callsign, like N0CALL or N0CALL-10")
            }
        }
        "station" if n.id == "airframes" => {
            let mut s = v.to_ascii_uppercase();
            if !s.ends_with("-AIS") {
                s.push_str("-AIS");
            }
            if s.len() <= 64 && s.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_')) {
                Ok(s)
            } else {
                bad("can only hold letters, digits, - and _")
            }
        }
        _ => {
            if v.len() <= 64 && v.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.')) {
                Ok(v.to_string())
            } else {
                bad("can only hold letters, digits, -, _ and .")
            }
        }
    }
}

/// Settle the relay's settings before it is created. The result is what
/// gets recorded. Other apps pass through.
pub fn prepare(app: &mut CatalogApp) -> Result<(), AppError> {
    if app.id != RELAY_APP {
        return Ok(());
    }
    let requested = id_list(value(&app.env, NETWORKS_KEY));
    if let Some(bad) = requested.iter().find(|id| by_id(id).is_none()) {
        return Err(AppError::BadRequest(format!("{bad} isn't a network this feeder knows.")));
    }
    if requested.is_empty() {
        return Err(AppError::BadRequest(
            "Pick at least one network to feed on the AIS Networks page.".into(),
        ));
    }
    let from_xng = crate::app_sources::xng_host(value(&app.env, HOST_KEY));
    for id in &requested {
        let n = by_id(id).expect("checked above");
        if n.id == "airframes" && from_xng {
            return Err(AppError::BadRequest(
                "xng sends AIS to Airframes itself. Turn on Feed Airframes for xng instead, so Airframes doesn't get every message twice.".into(),
            ));
        }
        for f in &n.fields {
            let key = env_key(&n.id, &f.name);
            let checked = check_field(n, f, value(&app.env, &key)).map_err(AppError::BadRequest)?;
            app.env.insert(key, checked);
        }
    }
    // Settings of networks turned off are kept, so turning one back on finds them.
    app.env.insert(NETWORKS_KEY.into(), requested.join(","));
    Ok(())
}

/// Fill `{name}` placeholders from a network's fields; `None` when one is empty.
fn fill(template: &str, n: &Network, env: &HashMap<String, String>, encode: bool) -> Option<String> {
    let mut out = String::new();
    let mut rest = template;
    while let Some(start) = rest.find('{') {
        let end = rest[start..].find('}')? + start;
        out.push_str(&rest[..start]);
        let v = field_value(env, &n.id, &rest[start + 1..end]);
        if v.is_empty() {
            return None;
        }
        if encode {
            for b in v.bytes() {
                if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
                    out.push(b as char);
                } else {
                    out.push_str(&format!("%{b:02X}"));
                }
            }
        } else {
            out.push_str(v);
        }
        rest = &rest[end + 1..];
    }
    out.push_str(rest);
    Some(out)
}

/// A network's public link with its station filled in (never a secret).
pub fn stats_link(n: &Network, env: &HashMap<String, String>) -> Option<String> {
    let t = n.stats_url.as_deref()?;
    if t.contains("{key}") {
        return None;
    }
    fill(t, n, env, true)
}

// AIS-catcher's config file (`-C`), version 1. Field order is kept: an
// output's keys are applied in order.

#[derive(Debug, Serialize)]
struct TxtInput {
    protocol: &'static str,
    host: String,
    port: String,
}

#[derive(Debug, Serialize)]
struct Receiver {
    input: &'static str,
    rtltcp: TxtInput,
}

#[derive(Debug, Serialize)]
struct UdpOut {
    description: String,
    host: String,
    port: String,
}

#[derive(Debug, Serialize)]
struct HttpOut {
    description: String,
    url: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    protocol: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    userpwd: Option<String>,
    interval: String,
    gzip: &'static str,
    response: &'static str,
}

#[derive(Debug, Serialize)]
struct Server {
    port: String,
}

#[derive(Debug, Serialize)]
struct RelayFile {
    config: &'static str,
    version: u32,
    receiver: Vec<Receiver>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    udp: Vec<UdpOut>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    http: Vec<HttpOut>,
    sharing: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    sharing_key: Option<String>,
    server: Vec<Server>,
}

/// The relay's config file for settings [`prepare`] has settled.
pub fn render(env: &HashMap<String, String>) -> Result<String, String> {
    let host = value(env, HOST_KEY);
    if host.is_empty() {
        return Err("The AIS Networks Feeder needs an AIS source.".into());
    }
    let port = value(env, PORT_KEY);
    let port = if port.is_empty() { NMEA_PORT.to_string() } else { port.to_string() };
    let mut file = RelayFile {
        config: "aiscatcher",
        version: 1,
        receiver: vec![Receiver {
            input: "rtltcp",
            rtltcp: TxtInput {
                protocol: "txt",
                host: host.to_string(),
                port,
            },
        }],
        udp: Vec::new(),
        http: Vec::new(),
        sharing: false,
        sharing_key: None,
        server: vec![Server {
            port: STATS_PORT.to_string(),
        }],
    };
    for n in plan(env) {
        let missing = || format!("{} is missing a setting. Open it on the AIS Networks page.", n.name);
        match n.output.kind.as_str() {
            "udp" => {
                let host = Some(field_value(env, &n.id, "host"))
                    .filter(|h| !h.is_empty())
                    .map(str::to_string)
                    .or_else(|| n.output.host.clone())
                    .ok_or_else(missing)?;
                let port = Some(field_value(env, &n.id, "port"))
                    .filter(|p| !p.is_empty())
                    .map(str::to_string)
                    .or_else(|| n.output.port.map(|p| p.to_string()))
                    .ok_or_else(missing)?;
                file.udp.push(UdpOut {
                    description: n.id.clone(),
                    host,
                    port,
                });
            }
            "http" => {
                let url = n.output.url.as_deref().ok_or_else(missing)?;
                let opt = |t: &Option<String>| -> Result<Option<String>, String> {
                    t.as_deref().map(|t| fill(t, n, env, false).ok_or_else(missing)).transpose()
                };
                file.http.push(HttpOut {
                    description: n.id.clone(),
                    url: fill(url, n, env, true).ok_or_else(missing)?,
                    protocol: n.output.protocol.clone(),
                    id: opt(&n.output.id)?,
                    userpwd: opt(&n.output.userpwd)?,
                    interval: n.output.interval.unwrap_or(30).to_string(),
                    gzip: if n.output.gzip { "on" } else { "off" },
                    response: "off",
                });
            }
            "hub" => {
                file.sharing = true;
                let key = field_value(env, &n.id, "key");
                file.sharing_key = (!key.is_empty()).then(|| key.to_string());
            }
            other => return Err(format!("{}: unknown output type {other}", n.id)),
        }
    }
    serde_json::to_string_pretty(&file).map_err(|e| e.to_string())
}

/// The settings that reach the relay's container: none of the manager's
/// own (the relay reads its file; keys stay out of `docker inspect`).
pub fn runtime_env(env: &mut HashMap<String, String>) {
    env.retain(|k, _| {
        !(k == NETWORKS_KEY || k == HOST_KEY || k == PORT_KEY || k.starts_with(FIELD_PREFIX))
    });
}

static APPLY: LazyLock<Arc<tokio::sync::Mutex<()>>> = LazyLock::new(Default::default);

/// The relay's config file, written before its container is (re)created.
/// [`commit`](ConfigFile::commit) once the container is up; dropping it puts
/// the previous file back, so a failed Docker step leaves the running
/// relay's settings on disk.
pub struct ConfigFile {
    path: std::path::PathBuf,
    previous: Option<Vec<u8>>,
    done: bool,
    _lock: tokio::sync::OwnedMutexGuard<()>,
}

impl ConfigFile {
    pub fn commit(mut self) {
        self.done = true;
    }
}

impl Drop for ConfigFile {
    fn drop(&mut self) {
        if self.done {
            return;
        }
        let restored = match &self.previous {
            Some(bytes) => crate::autorx::write_private(&self.path, bytes),
            None => std::fs::remove_file(&self.path).or_else(|e| {
                if e.kind() == std::io::ErrorKind::NotFound {
                    Ok(())
                } else {
                    Err(e)
                }
            }),
        };
        if let Err(e) = restored {
            tracing::warn!("AIS Networks Feeder: restoring the previous {CONFIG_FILE} failed: {e}");
        }
    }
}

/// Write the relay's config file from its settled settings.
pub async fn write_config(app: &CatalogApp) -> Result<ConfigFile, AppError> {
    let body = render(&app.env).map_err(AppError::BadRequest)?;
    let lock = APPLY.clone().lock_owned().await;
    let dir = crate::xng::apps_dir().join(RELAY_APP);
    std::fs::create_dir_all(&dir)
        .map_err(|e| AppError::Internal(format!("create {}: {e}", dir.display())))?;
    let path = dir.join(CONFIG_FILE);
    let previous = match std::fs::read(&path) {
        Ok(b) => Some(b),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
        Err(e) => return Err(AppError::Internal(format!("read {}: {e}", path.display()))),
    };
    crate::autorx::write_private(&path, body.as_bytes())
        .map_err(|e| AppError::Internal(format!("write {}: {e}", path.display())))?;
    Ok(ConfigFile {
        path,
        previous,
        done: false,
        _lock: lock,
    })
}

/// [`write_config`] for the relay, nothing for other apps.
pub async fn write_config_for(app: &CatalogApp) -> Result<Option<ConfigFile>, AppError> {
    if app.id == RELAY_APP {
        write_config(app).await.map(Some)
    } else {
        Ok(None)
    }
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

    fn relay(env: &[(&str, &str)]) -> CatalogApp {
        let mut a = catalog().into_iter().find(|a| a.id == RELAY_APP).expect("relay app");
        for (k, v) in env {
            a.env.insert(k.to_string(), v.to_string());
        }
        a
    }

    #[test]
    fn registry_is_complete_and_consistent() {
        let all = networks();
        assert!(all.len() >= 20);
        let ids: BTreeSet<_> = all.iter().map(|n| n.id.as_str()).collect();
        assert_eq!(ids.len(), all.len(), "network ids are unique");
        assert_eq!(all.iter().filter(|n| n.output.kind == "hub").count(), 1);
        for n in all {
            assert!(
                n.id.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-'),
                "{}",
                n.id
            );
            assert!(matches!(n.operator.as_str(), "community" | "nonprofit" | "commercial"), "{}", n.id);
            assert!(matches!(n.account.as_str(), "none" | "optional" | "required"), "{}", n.id);
            assert!(n.website.starts_with("https://"), "{}", n.id);
            for url in [&n.stats_url, &n.signup_url, &n.privacy_url].into_iter().flatten() {
                assert!(url.starts_with("https://"), "{}: {url}", n.id);
                assert!(!url.contains("{key}"), "{}: a link never carries a secret", n.id);
            }
            let names: Vec<&str> = n.fields.iter().map(|f| f.name.as_str()).collect();
            for name in &names {
                assert!(matches!(*name, "port" | "host" | "key" | "station" | "callsign"), "{}", n.id);
                // The config API masks *_KEY settings; only `key` fields are secret.
                assert_eq!(
                    crate::handlers::config::is_sensitive_key(&env_key(&n.id, name)),
                    *name == "key",
                    "{} {name}",
                    n.id
                );
            }
            match n.output.kind.as_str() {
                "udp" => {
                    assert!(n.output.host.is_some() || names.contains(&"host"), "{} needs a host", n.id);
                    assert!(n.output.port.is_some() || names.contains(&"port"), "{} needs a port", n.id);
                }
                "http" => {
                    let url = n.output.url.as_deref().unwrap();
                    assert!(url.starts_with("http://") || url.starts_with("https://"), "{}", n.id);
                    for t in [Some(url), n.output.id.as_deref(), n.output.userpwd.as_deref()].into_iter().flatten() {
                        let mut rest = t;
                        while let Some(s) = rest.find('{') {
                            let e = rest[s..].find('}').unwrap() + s;
                            let field = n.field(&rest[s + 1..e]).unwrap_or_else(|| panic!("{}: {t}", n.id));
                            assert!(field.required, "{}: {} fills a template", n.id, field.name);
                            rest = &rest[e + 1..];
                        }
                    }
                }
                "hub" => {}
                other => panic!("{}: {other}", n.id),
            }
        }
    }

    #[test]
    fn prepare_checks_and_tidies_settings() {
        let mut a = relay(&[
            (NETWORKS_KEY, "marinetraffic, aiscatcher,aprsfi,airframes,marinetraffic"),
            (HOST_KEY, "airwaves-ais-catcher"),
            ("AIS_MARINETRAFFIC_PORT", " 10123 "),
            ("AIS_AISCATCHER_KEY", "0A1B2C3D-1234-4ABC-9DEF-00112233AABB"),
            ("AIS_APRSFI_CALLSIGN", "n0call-10"),
            ("AIS_APRSFI_KEY", "s3cret"),
            ("AIS_AIRFRAMES_STATION", "xx-ksea"),
        ]);
        prepare(&mut a).unwrap();
        assert_eq!(a.env[NETWORKS_KEY], "marinetraffic,aiscatcher,aprsfi,airframes");
        assert_eq!(a.env["AIS_MARINETRAFFIC_PORT"], "10123");
        assert_eq!(a.env["AIS_MARINETRAFFIC_HOST"], "");
        assert_eq!(a.env["AIS_AISCATCHER_KEY"], "0a1b2c3d-1234-4abc-9def-00112233aabb");
        assert_eq!(a.env["AIS_APRSFI_CALLSIGN"], "N0CALL-10");
        assert_eq!(a.env["AIS_AIRFRAMES_STATION"], "XX-KSEA-AIS");

        // A network turned off keeps its settings.
        a.env.insert(NETWORKS_KEY.into(), "aiscatcher".into());
        prepare(&mut a).unwrap();
        assert_eq!(a.env["AIS_MARINETRAFFIC_PORT"], "10123");

        // Anonymous hub sharing needs nothing.
        let mut anon = relay(&[(NETWORKS_KEY, "aiscatcher,shipfinder")]);
        prepare(&mut anon).unwrap();
    }

    #[test]
    fn prepare_refuses_what_it_cant_feed() {
        for env in [
            vec![(NETWORKS_KEY, "")],
            vec![(NETWORKS_KEY, "nowhere")],
            vec![(NETWORKS_KEY, "marinetraffic")],
            vec![(NETWORKS_KEY, "marinetraffic"), ("AIS_MARINETRAFFIC_PORT", "70000")],
            vec![(NETWORKS_KEY, "gangway"), ("AIS_GANGWAY_PORT", "1"), ("AIS_GANGWAY_HOST", "bad host")],
            vec![(NETWORKS_KEY, "aiscatcher"), ("AIS_AISCATCHER_KEY", "not-a-uuid")],
            vec![(NETWORKS_KEY, "aprsfi"), ("AIS_APRSFI_CALLSIGN", "N0CALL"), ("AIS_APRSFI_KEY", "has space")],
            vec![(NETWORKS_KEY, "aprsfi"), ("AIS_APRSFI_CALLSIGN", "callsign"), ("AIS_APRSFI_KEY", "x")],
            vec![(NETWORKS_KEY, "aistrail"), ("AIS_AISTRAIL_STATION", "a:b"), ("AIS_AISTRAIL_KEY", "x")],
            vec![(NETWORKS_KEY, "airframes"), ("AIS_AIRFRAMES_STATION", "XX-KSEA"), (HOST_KEY, "airwaves-xng")],
        ] {
            let mut a = relay(&env);
            assert!(prepare(&mut a).is_err(), "{env:?}");
        }
    }

    #[test]
    fn config_file_has_one_labelled_output_per_network() {
        let mut a = relay(&[
            (NETWORKS_KEY, "marinetraffic,gangway,aiscatcher,aprsfi,aistrail,airframes,mlat-uk"),
            (HOST_KEY, "airwaves-ais-catcher"),
            (PORT_KEY, "10110"),
            ("AIS_MARINETRAFFIC_PORT", "10123"),
            ("AIS_GANGWAY_HOST", "feed.example.net"),
            ("AIS_GANGWAY_PORT", "4321"),
            ("AIS_AISCATCHER_KEY", "0a1b2c3d-1234-4abc-9def-00112233aabb"),
            ("AIS_APRSFI_CALLSIGN", "N0CALL-10"),
            ("AIS_APRSFI_KEY", "p/w"),
            ("AIS_AISTRAIL_STATION", "harbor"),
            ("AIS_AISTRAIL_KEY", "k3y"),
            ("AIS_AIRFRAMES_STATION", "XX-KSEA"),
        ]);
        prepare(&mut a).unwrap();
        let body = render(&a.env).unwrap();
        let v: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(v["config"], "aiscatcher");
        assert_eq!(v["version"], 1);
        assert_eq!(v["receiver"][0]["input"], "rtltcp");
        assert_eq!(v["receiver"][0]["rtltcp"]["protocol"], "txt");
        assert_eq!(v["receiver"][0]["rtltcp"]["host"], "airwaves-ais-catcher");
        assert_eq!(v["receiver"][0]["rtltcp"]["port"], "10110");
        let udp = v["udp"].as_array().unwrap();
        assert_eq!(udp.len(), 3);
        assert_eq!(udp[0]["description"], "marinetraffic");
        assert_eq!(udp[0]["host"], "5.9.207.224");
        assert_eq!(udp[0]["port"], "10123");
        assert_eq!(udp[1]["host"], "feed.example.net");
        assert_eq!(udp[2]["description"], "mlat-uk");
        assert_eq!(udp[2]["port"], "50001");
        let http = v["http"].as_array().unwrap();
        assert_eq!(http.len(), 3);
        assert_eq!(http[0]["description"], "aprsfi");
        assert_eq!(http[0]["url"], "https://aprs.fi/jsonais/post/p%2Fw");
        assert_eq!(http[0]["protocol"], "APRS");
        assert_eq!(http[0]["id"], "N0CALL-10");
        assert_eq!(http[0]["response"], "off");
        assert_eq!(http[1]["userpwd"], "harbor:k3y");
        assert_eq!(http[1]["gzip"], "on");
        assert_eq!(http[2]["url"], "http://feed.airframes.io:5599");
        assert_eq!(http[2]["id"], "XX-KSEA-AIS");
        assert_eq!(http[2]["interval"], "15");
        assert_eq!(v["sharing"], true);
        assert_eq!(v["sharing_key"], "0a1b2c3d-1234-4abc-9def-00112233aabb");
        assert_eq!(v["server"][0]["port"], STATS_PORT.to_string());
        // Outputs map back to their networks for the stats.
        for o in udp.iter().chain(http) {
            assert!(by_output(o["description"].as_str().unwrap()).is_some());
        }
        assert_eq!(by_output(HUB_LABEL).map(|n| n.id.as_str()), Some("aiscatcher"));

        // Without the hub, sharing is off explicitly.
        let mut b = relay(&[(NETWORKS_KEY, "shipfinder"), (HOST_KEY, "airwaves-xng")]);
        prepare(&mut b).unwrap();
        let v: serde_json::Value = serde_json::from_str(&render(&b.env).unwrap()).unwrap();
        assert_eq!(v["sharing"], false);
        assert!(v.get("sharing_key").is_none());
        assert!(v.get("http").is_none());
        assert_eq!(v["receiver"][0]["rtltcp"]["port"], NMEA_PORT.to_string());
        assert!(render(&relay(&[(NETWORKS_KEY, "shipfinder")]).env).is_err(), "no source");
    }

    #[test]
    fn container_gets_none_of_the_managers_settings() {
        let mut env: HashMap<String, String> = [
            (NETWORKS_KEY, "aprsfi"),
            (HOST_KEY, "airwaves-xng"),
            (PORT_KEY, "10110"),
            ("AIS_APRSFI_KEY", "secret"),
            ("TZ", "UTC"),
        ]
        .into_iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect();
        runtime_env(&mut env);
        assert_eq!(env.keys().collect::<Vec<_>>(), vec!["TZ"]);
    }

    #[test]
    fn stats_links_carry_no_secret() {
        let env: HashMap<String, String> = [("AIS_AIRFRAMES_STATION", "XX-KSEA-AIS")]
            .into_iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect();
        assert_eq!(
            stats_link(by_id("airframes").unwrap(), &env).as_deref(),
            Some("https://app.airframes.io/stations/XX-KSEA-AIS")
        );
        assert_eq!(stats_link(by_id("airframes").unwrap(), &HashMap::new()), None);
        assert_eq!(
            stats_link(by_id("oarc").unwrap(), &env).as_deref(),
            Some("https://ais.oarc.uk/metrics/receiver.html")
        );
    }
}
