//! AW-102. A read-only projection of station settings, never a second sender.
//! Identity follows the owning record. Equivalence follows the actual stream.
pub mod acars;
pub mod beast;
pub(crate) mod receiver;
pub mod lifecycle;
use crate::domain::{AirwavesConfig, CatalogApp, FeedConfig};
use crate::handlers::apps::recorded_app_env;
use crate::ports::ConfigPort;
use crate::{AppError, AppState};
use axum::{extract::State, Json};
use serde::Serialize;
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet, HashMap};

// Acquire before reading config and release before recursively reapplying
// a source. The config writer alone cannot serialize the Docker preflight.
pub(crate) static EDIT: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

type Env = HashMap<String, String>;

pub(crate) fn key(parts: &[&str]) -> String {
    let mut hash = Sha256::new();
    for p in parts {
        hash.update((p.len() as u64).to_be_bytes());
        hash.update(p.as_bytes());
    }
    format!("{:x}", hash.finalize())
}

fn normalize(s: &str) -> String {
    let s = s.trim().trim_end_matches('.').to_ascii_lowercase();
    s.trim_start_matches('[')
        .trim_end_matches(']')
        .parse::<std::net::IpAddr>()
        .map(|ip| ip.to_string())
        .unwrap_or(s)
}

fn local<'a>(host: &'a str, installed: &[String]) -> Option<&'a str> {
    host.strip_prefix("airwaves-").filter(|id| {
        installed.iter().any(|app| app == *id)
            && !id.is_empty()
            && id
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
    })
}

fn endpoint(host: &str, port: u16, protocol: &str) -> (String, &'static str) {
    let protocol = protocol.trim().to_ascii_lowercase();
    if protocol == "tcp" {
        if let Some(network) = crate::adsb_networks::network_at(host, port) {
            return (network.to_string(), "adsb");
        }
    }
    if let Some((network, class)) = crate::datalink_networks::network_at(host, port, &protocol) {
        return (network.to_string(), class);
    }
    let (network, class) = match (host, port, protocol.as_str()) {
        ("feed.airframes.io", 5550, "udp") => ("airframes", "acars"),
        ("feed.airframes.io", 5552, "udp") | ("feed.airframes.io", 5553, "tcp") => {
            ("airframes", "vdl2")
        }
        ("feed.airframes.io", 5556, "tcp") => ("airframes", "hfdl"),
        _ => {
            return (
                format!("endpoint:{}", key(&[host, &port.to_string(), &protocol])),
                "stream",
            )
        }
    };
    (network.to_string(), class)
}

fn physical(env: &Env) -> Option<String> {
    let mut ids = crate::sdr::references_from_env(env)
        .into_iter()
        .filter_map(|r| {
            r.serial
                .map(|s| format!("serial:{}", crate::sdr::serial_key(&s)))
                .or_else(|| r.device_id.map(|id| format!("device:{id}")))
        })
        .collect::<BTreeSet<_>>();
    if ids.len() == 1 {
        ids.pop_first()
    } else {
        None
    }
}

#[derive(Serialize, Debug)]
pub struct Route {
    id: String,
    node: String,
    sources: BTreeSet<String>,
    source_app: Option<String>,
    saved_id: Option<String>,
    data_class: String,
    destination: String,
    account_ref: Option<String>,
    secret_ref: Option<String>,
    // No legacy setting proves a specific version of a consent prompt.
    consent_revision: Option<u64>,
    adapter: &'static str,
    enabled: bool,
    saved_only: bool,
    issues: BTreeSet<&'static str>,
    #[serde(skip)]
    edge: Option<(String, String)>,
}

impl Route {
    fn new(
        node: &str,
        adapter: &'static str,
        slot: &str,
        source: &str,
        class: &str,
        destination: String,
    ) -> Self {
        Self {
            id: key(&[node, adapter, slot]),
            node: node.to_owned(),
            sources: BTreeSet::from([key(&[node, source])]),
            source_app: None,
            saved_id: None,
            data_class: class.into(),
            destination,
            adapter,
            account_ref: None,
            secret_ref: None,
            consent_revision: None,
            enabled: true,
            saved_only: adapter == "saved",
            issues: BTreeSet::new(),
            edge: None,
        }
    }

    fn bindings(&self) -> impl Iterator<Item = String> + '_ {
        self.sources
            .iter()
            .map(|source| key(&[source, &self.data_class, &self.destination]))
    }
}

fn value<'a>(env: &'a Env, k: &str) -> &'a str {
    env.get(k).map(|s| s.trim()).unwrap_or_default()
}

fn inventory(config: &AirwavesConfig) -> Vec<Route> {
    let node = key(&[&config.device.id]);
    let mut rows = Vec::new();
    let mut sources = HashMap::new();
    let installed = crate::handlers::apps::recorded_app_ids(config);
    for app in &installed {
        if let Some(radio) = physical(&recorded_app_env(config, app)) {
            sources.insert(app.clone(), radio);
        }
    }
    let xng = recorded_app_env(config, "xng");
    let sharing = crate::xng::sharing_records(&xng);
    let source = |app: &str| {
        sources
            .get(app)
            .cloned()
            .unwrap_or_else(|| format!("app:{app}"))
    };
    for (id, raw) in config.aggregators.as_object().into_iter().flatten() {
        let Ok(feed) = serde_json::from_value::<FeedConfig>(raw.clone()) else {
            continue;
        };
        let app = normalize(feed.app_id.as_deref().unwrap_or_default());
        let host = normalize(&feed.host);
        let (dest, class) = endpoint(&host, feed.port, &feed.protocol);
        let class = match (class, app.as_str()) {
            ("stream", "acarsdec") => "acars",
            ("stream", "readsb" | "ultrafeeder") => "adsb",
            _ => class,
        };
        let mut radio = source(&app);
        let mut ambiguous = false;
        // xng's sharing records say which radio carries each mode, for
        // Airframes and the other datalink networks alike.
        if app == "xng"
            && (dest == "airframes" || crate::datalink_networks::by_id(&dest).is_some())
        {
            let mut matching = sharing.iter().filter(|(_, mode)| mode == class);
            if let Some((serial, _)) = matching.next() {
                if matching.next().is_some() {
                    ambiguous = true;
                } else {
                    radio = format!("serial:{}", crate::sdr::serial_key(serial));
                }
            }
        }
        let mut row = Route::new(&node, "saved", id, &radio, class, dest);
        row.saved_id = Some(id.clone());
        row.source_app = feed.app_id.map(|_| app.clone());
        row.enabled = feed.enabled;
        if ambiguous
            || app.is_empty()
            || host.is_empty()
            || feed.port == 0
            || host.contains(['@', '/', '?', '#'])
        {
            row.issues.insert("needs_review");
        }
        if feed.api_key.is_some_and(|s| !s.is_empty()) {
            row.secret_ref = Some(format!("feed:{}:api_key", row.id));
        }
        row.edge = local(&host, &installed).map(|target| (app, target.to_owned()));
        rows.push(row);
    }
    for id in crate::adsb_networks::feeder_apps() {
        if !installed.iter().any(|a| a == id) {
            continue;
        }
        let env = recorded_app_env(config, id);
        // ADSBHub reads SBS; every other feeder reads Beast.
        let (host_key, port_key) = if value(&env, "SBSHOST").is_empty() {
            ("BEASTHOST", "BEASTPORT")
        } else {
            ("SBSHOST", "SBSPORT")
        };
        let host = normalize(value(&env, host_key));
        if host.is_empty() {
            continue;
        }
        let upstream = local(&host, &installed);
        let radio = upstream
            .map(&source)
            .unwrap_or_else(|| key(&[&host, value(&env, port_key)]));
        if id == crate::adsb_networks::RELAY_APP {
            // One connection per network, each under its own feeder ID.
            let plan = crate::adsb_networks::relay_plan(&env);
            for network in &plan.networks {
                let slot = format!("{id}/{network}");
                let mut row = Route::new(&node, "relay", &slot, &radio, "adsb", network.clone());
                row.source_app = upstream.map(str::to_owned);
                row.edge = upstream.map(|a| (a.to_owned(), id.to_owned()));
                if let Some(feeder) = plan.ids.get(network) {
                    row.account_ref = Some(key(&[network, feeder]));
                }
                rows.push(row);
            }
            continue;
        }
        let mut row = Route::new(&node, "dedicated", id, &radio, "adsb", id.into());
        row.source_app = upstream.map(str::to_owned);
        row.edge = upstream.map(|a| (a.to_owned(), id.to_owned()));
        if id == "plane-watch" && !value(&env, "API_KEY").is_empty() {
            row.secret_ref = Some("apps/plane-watch/API_KEY".into());
            row.account_ref = row.secret_ref.clone();
        }
        if id == "airplanes-live" && !value(&env, "UUID").is_empty() {
            row.account_ref = Some(key(&[id, value(&env, "UUID")]));
        }
        rows.push(row);
    }
    let acars = recorded_app_env(config, "acarsdec");
    let host = normalize(value(&acars, "OUTPUT_SERVER"));
    if let Ok(port) = value(&acars, "OUTPUT_SERVER_PORT").parse::<u16>() {
        if !host.is_empty() && port != 0 {
            let (dest, _) = endpoint(&host, port, value(&acars, "OUTPUT_SERVER_MODE"));
            let mut row = Route::new(
                &node,
                "native",
                "acarsdec/output",
                &source("acarsdec"),
                "acars",
                dest,
            );
            row.enabled = !acars::paused(&acars);
            row.source_app = Some("acarsdec".into());
            row.edge = local(&host, &installed).map(|to| ("acarsdec".into(), to.into()));
            rows.push(row);
        }
    }
    let ultra = recorded_app_env(config, "ultrafeeder");
    // A Beast relay can mix its own radio with one or more remote inputs.
    // Compare each contributing receiver, independent of connector order.
    let mut relayed = BTreeSet::new();
    let mut occurrences = BTreeMap::new();
    for record in value(&ultra, "ULTRAFEEDER_CONFIG").split(';') {
        let fields: Vec<_> = record.split(',').map(str::trim).collect();
        let ["adsb", host, port, format, ..] = fields.as_slice() else {
            continue;
        };
        if *format == "beast_in" {
            let Ok(port) = port.parse::<u16>() else {
                continue;
            };
            let host = normalize(host);
            let upstream = local(&host, &installed);
            let radio = upstream
                .map(&source)
                .unwrap_or_else(|| key(&[&host, &port.to_string()]));
            relayed.insert(key(&[&node, &radio]));
            let input = key(&["beast_in", &host, &port.to_string()]);
            let occurrence = occurrences.entry(input.clone()).or_insert(0usize);
            *occurrence += 1;
            let mut row = Route::new(
                &node,
                "native",
                &key(&[&input, &occurrence.to_string()]),
                &radio,
                "adsb",
                "ultrafeeder".into(),
            );
            row.source_app = upstream.map(str::to_owned);
            row.edge = upstream.map(|app| (app.to_owned(), "ultrafeeder".into()));
            rows.push(row);
            continue;
        }
        let Some((host, dest)) = beast::output(record) else {
            continue;
        };
        let occurrence = occurrences.entry(dest.clone()).or_insert(0usize);
        *occurrence += 1;
        let enabled = !beast::paused(&ultra, record);
        let slot = key(&["ultrafeeder", &dest, &occurrence.to_string()]);
        let mut row = Route::new(&node, "native", &slot, &source("ultrafeeder"), "adsb", dest);
        row.enabled = enabled;
        row.source_app = Some("ultrafeeder".into());
        row.edge = local(&host, &installed).map(|to| ("ultrafeeder".into(), to.into()));
        rows.push(row);
    }
    if !relayed.is_empty() {
        if let Some(own) = sources.get("ultrafeeder") {
            relayed.insert(key(&[&node, own]));
        }
        for row in &mut rows {
            if row.source_app.as_deref() == Some("ultrafeeder") && row.data_class == "adsb" {
                row.sources = relayed.clone();
            }
        }
    }
    if let Some(account) = crate::xng::shared_station_id(&xng) {
        for (radio, mode) in sharing {
            let enabled = !crate::xng::session_paused(value(&xng, crate::xng::PAUSED), &radio, &mode);
            let radio = format!("serial:{}", crate::sdr::serial_key(&radio));
            let mut row = Route::new(
                &node,
                "native",
                &key(&["xng", &radio, &mode]),
                &radio,
                &mode,
                "airframes".into(),
            );
            row.enabled = enabled;
            row.source_app = Some("xng".into());
            row.account_ref = Some(key(&["airframes", &account]));
            rows.push(row);
        }
    }
    // Other networks xng sends ACARS, VDL2 and HFDL to (station file rules
    // in `xng::datalink_plan`). Read-only here: they change in the Feeds page.
    // An image older than MIN_XNG is started without them (`xng::prepare`).
    let networks = crate::datalink_networks::chosen(&xng).unwrap_or_default();
    let named = crate::xng::normalize_station_id(value(&xng, crate::xng::STATION_ID_KEY)).is_ok();
    let supported = crate::handlers::apps::recorded_app_image(config, "xng").is_none_or(
        |(image, _)| crate::xng::image_at_least(&image, crate::datalink_networks::MIN_XNG),
    );
    if installed.iter().any(|a| a == "xng") && named && supported && !networks.is_empty() {
        let feed = crate::xng::shared_station_id(&xng).is_some();
        let mask = value(&xng, crate::xng::PAUSED);
        let fed = |radio: &str, mode: &str| feed && !crate::xng::session_paused(mask, radio, mode);
        let sharing = crate::xng::sharing_records(&xng);
        for (radio, mode) in &sharing {
            let via_airframes = sharing.iter().any(|(r, m)| m == mode && fed(r, m));
            let serial = format!("serial:{}", crate::sdr::serial_key(radio));
            for n in networks.iter().filter(|n| n.feeds.contains_key(mode.as_str())) {
                let mut row = Route::new(
                    &node,
                    "network",
                    &key(&["xng", &serial, mode, &n.id]),
                    &serial,
                    mode,
                    n.id.clone(),
                );
                row.enabled = !via_airframes || fed(radio, mode);
                row.source_app = Some("xng".into());
                rows.push(row);
            }
        }
    }
    // The same networks fed by other decoders, through the manager.
    let picks = crate::datalink_feed::plan(config);
    for key in picks.sends.keys() {
        let radio = source(key.app);
        let slot = crate::routes::key(&[key.app, key.mode, &key.network]);
        let mut row = Route::new(&node, "network", &slot, &radio, key.mode, key.network.clone());
        row.source_app = Some(key.app.into());
        rows.push(row);
    }
    rows.sort_by(|a, b| a.id.cmp(&b.id));
    rows
}

type Conflicts = BTreeSet<(String, String, &'static str)>;

fn conflicts(rows: &mut [Route]) -> Conflicts {
    let mut graph: HashMap<String, Vec<String>> = HashMap::new();
    let mut counts = BTreeMap::new();
    for r in rows.iter().filter(|r| r.enabled) {
        for binding in r.bindings() {
            *counts.entry(binding).or_insert(0usize) += 1;
        }
        if let Some((from, to)) = &r.edge {
            graph.entry(from.clone()).or_default().push(to.clone());
        }
    }
    let mut found = BTreeSet::new();
    for r in rows.iter_mut().filter(|r| r.enabled) {
        let mut duplicate = false;
        for binding in r.bindings().filter(|b| counts[b] > 1) {
            found.insert((r.id.clone(), binding, "duplicate"));
            duplicate = true;
        }
        if duplicate {
            r.issues.insert("duplicate");
        }
        if let Some((from, to)) = &r.edge {
            let mut pending = vec![to];
            let mut seen = BTreeSet::new();
            while let Some(next) = pending.pop() {
                if next == from {
                    r.issues.insert("cycle");
                    found.insert((r.id.clone(), key(&[from, to]), "cycle"));
                    break;
                }
                if seen.insert(next) {
                    pending.extend(graph.get(next).into_iter().flatten());
                }
            }
        }
    }
    found
}

pub fn validate(old: Option<&AirwavesConfig>, next: &AirwavesConfig) -> Result<(), AppError> {
    crate::datalink_feed::check_doubled(old, next)?;
    let after = conflicts(&mut inventory(next));
    if after.is_empty() {
        return Ok(());
    }
    let before = old
        .map(|c| conflicts(&mut inventory(c)))
        .unwrap_or_default();
    if let Some((_, _, issue)) = after.difference(&before).next() {
        return Err(AppError::BadRequest(if *issue == "cycle" {
            "This feed would send data back to its source. Choose a different destination."
        } else {
            "This source already has a route to that destination. Edit the existing route or disable it first."
        }.into()));
    }
    Ok(())
}

pub fn check_apps(
    config: &AirwavesConfig,
    app: &CatalogApp,
    bundled: &[CatalogApp],
) -> Result<(), AppError> {
    let mut next = config.clone();
    let mut apps = next.apps.as_array().cloned().unwrap_or_default();
    for candidate in std::iter::once(app).chain(bundled) {
        apps.retain(|a| a["id"] != candidate.id);
        // The image too: what xng sends can depend on its version.
        apps.push(serde_json::json!({"id":candidate.id,"env":candidate.env,"image":candidate.image}));
    }
    next.apps = apps.into();
    validate(Some(config), &next)
}

pub async fn list(State(state): State<AppState>) -> Result<Json<Vec<Route>>, AppError> {
    let config = state.config.read_config().await?;
    let mut rows = inventory(&config);
    conflicts(&mut rows);
    Ok(Json(rows))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    pub(super) fn station() -> AirwavesConfig {
        serde_json::from_value(json!({
            "version":1,"device":{"id":"node1","name":"station","hostname":"host"},
            "station":{"latitude":0.0,"longitude":0.0,"altitude_m":0,"operator":""},
            "network":{"mode":"dhcp"},
            "services":{"gateway":{"enabled":true},"manager":{"enabled":true}},
            "apps":[],"aggregators":{}
        }))
        .unwrap()
    }

    pub(super) fn feed(id: &str, app: &str, host: &str) -> serde_json::Value {
        json!({"id":id,"name":"Test","app_id":app,"feed_type":"raw_stream","protocol":"TCP",
            "host":host,"port":30004,"enabled":true,"api_key":"test-private-key"})
    }

    #[test]
    fn external_beast_receivers_with_airwaves_prefix_remain_distinct_by_port() {
        let mut c = station();
        c.apps = json!([
            {"id":"ultrafeeder","env":{"ULTRAFEEDER_CONFIG":"adsb,airwaves-pi,30005,beast_in;adsb,feed.airplanes.live,30004,beast_out"}},
            {"id":"airplanes-live","env":{"BEASTHOST":"airwaves-pi","BEASTPORT":"30006"}}
        ]);
        assert!(validate(None, &c).is_ok());
        c.apps[1]["env"]["BEASTPORT"] = "30005".into();
        assert!(validate(None, &c).is_err());
    }

    #[test]
    fn relayed_receivers_match_direct_feeders_even_in_a_mixed_stream() {
        let mut c = station();
        c.apps = json!([
            {"id":"readsb","env":{"READSB_RTLSDR_DEVICE":"A"}},
            {"id":"ultrafeeder","env":{"ULTRAFEEDER_CONFIG":"adsb,feed.airplanes.live,30004,beast_out;adsb,AIRWAVES-READSB.,30005,beast_in"}},
            {"id":"airplanes-live","env":{"BEASTHOST":"airwaves-readsb"}}
        ]);
        assert!(validate(None, &c).is_err());
        c.apps[1]["env"]["READSB_RTLSDR_DEVICE"] = "B".into();
        assert!(validate(None, &c).is_err());
        c.apps[1]["env"]["ULTRAFEEDER_CONFIG"] = "adsb,airwaves-readsb,30005,beast_in".into();
        c.aggregators = json!({"a":feed("a"," UltraFeeder ","feed.airplanes.live")});
        assert!(validate(None, &c).is_err());
        c.aggregators = json!({});
        c.apps[1]["env"]["ULTRAFEEDER_CONFIG"] = "adsb,feed.airplanes.live,30004,beast_out".into();
        assert!(validate(None, &c).is_ok());
        c.apps[1]["env"]["ULTRAFEEDER_CONFIG"] =
            "adsb,airwaves-readsb,30005,beast_in;adsb,airwaves-readsb,31000,beast_out".into();
        assert!(conflicts(&mut inventory(&c))
            .iter()
            .any(|(_, _, issue)| *issue == "cycle"));
    }

    #[test]
    fn airframes_alternate_transports_match_the_same_xng_session() {
        let mut c = station();
        c.apps = json!([{"id":"xng","env":{"XNG_MODES":"A=vdl2,B=acars",
            "XNG_STATION_ID":"TEST","XNG_FEED_AIRFRAMES":"true"}}]);
        let before = c.clone();
        for (port, proto) in [(5552, "udp"), (5553, "tcp")] {
            let mut f = feed("saved", "xng", "feed.airframes.io");
            f["port"] = port.into();
            f["protocol"] = proto.into();
            c.aggregators["saved"] = f;
            assert!(validate(Some(&before), &c).is_err());
        }
        c.aggregators["saved"]["protocol"] = "udp".into();
        assert!(validate(Some(&before), &c).is_ok());
    }

    #[test]
    fn native_beast_output_and_dedicated_feeder_cannot_double_send() {
        let mut c = station();
        c.apps = json!([
            {"id":"ultrafeeder","env":{"ULTRAFEEDER_CONFIG":"adsb,feed.airplanes.live,30004,beast_reduce_plus_out;mlat,feed.airplanes.live,31090,39003"}},
            {"id":"airplanes-live","env":{"BEASTHOST":"airwaves-ultrafeeder"}}
        ]);
        assert_eq!(inventory(&c).len(), 2);
        assert!(validate(None, &c).is_err());
        c.apps[0]["env"]["ULTRAFEEDER_CONFIG"] = "adsb,feed.airplanes.live,30004,beast_in".into();
        assert!(validate(None, &c).is_ok());
    }

    #[test]
    fn existing_duplicates_are_reviewable_without_mutation() {
        let mut c = station();
        c.aggregators =
            json!({"a":feed("a","readsb","Example.com."),"b":feed("b","readsb","example.com")});
        let prior = c.clone();
        c.aggregators["a"]["name"] = "new name".into();
        c.aggregators["a"]["api_key"] = "replacement".into();
        let mut rows = inventory(&c);
        assert_eq!(conflicts(&mut rows).len(), 2);
        assert_eq!(inventory(&prior)[0].id, rows[0].id);
        assert!(validate(Some(&prior), &c).is_ok());
        assert!(rows.iter().all(|r| r.saved_only && r.secret_ref.is_some()));
        let out = serde_json::to_string(&rows).unwrap();
        assert!(!out.contains("test-private-key") && !out.contains("replacement"));
        c.aggregators["b"]["enabled"] = false.into();
        assert!(conflicts(&mut inventory(&c)).is_empty());
        assert!(validate(Some(&c), &prior).is_err());
        c.aggregators["b"]["enabled"] = true.into();
        c.aggregators["b"]["port"] = 30005.into();
        assert!(validate(None, &c).is_ok());
    }

    #[test]
    fn cycles_are_directed_and_disabled_edges_break_them() {
        let mut c = station();
        c.apps = json!([{"id":"one"},{"id":"two"},{"id":"three"}]);
        c.aggregators =
            json!({"a":feed("a","one","airwaves-two"),"b":feed("b","two","airwaves-three")});
        assert!(validate(None, &c).is_ok());
        let prior = c.clone();
        c.aggregators["c"] = feed("c", "three", "AIRWAVES-ONE.");
        assert!(validate(Some(&prior), &c).is_err());
        c.aggregators["b"]["enabled"] = false.into();
        assert!(validate(None, &c).is_ok());
        c.aggregators["c"] = feed("c", "three", "airwaves-three");
        assert!(validate(None, &c).is_err());
    }

    #[test]
    fn staged_release_cannot_grandfather_a_new_duplicate() {
        let mut before = station();
        before.apps = json!([
            {"id":"readsb","env":{"READSB_RTLSDR_DEVICE":"A","SECOND_RTLSDR_DEVICE":"B"}},
            {"id":"ultrafeeder","env":{"READSB_RTLSDR_DEVICE":"A"}},
            {"id":"airplanes-live","env":{"BEASTHOST":"airwaves-readsb"}}
        ]);
        before.aggregators = json!({"a":feed("a","ultrafeeder","feed.airplanes.live")});
        assert!(validate(None, &before).is_ok());
        let mut staged = before.clone();
        staged.apps[0]["env"]["SECOND_RTLSDR_DEVICE"] = "".into();
        assert!(validate(Some(&before), &staged).is_err());
        assert_eq!(before.apps[0]["env"]["SECOND_RTLSDR_DEVICE"], "B");
    }

    #[test]
    fn dedicated_feed_and_custom_copy_share_one_physical_source() {
        let mut c = station();
        c.apps = json!([
            {"id":"readsb","env":{"READSB_RTLSDR_DEVICE":"A"}},
            {"id":"ultrafeeder","env":{"READSB_RTLSDR_DEVICE":"B"}},
            {"id":"airplanes-live","env":{"BEASTHOST":"airwaves-readsb","UUID":"original-uuid"}}
        ]);
        c.aggregators = json!({"a":feed("a","ultrafeeder","feed.airplanes.live.")});
        assert!(validate(None, &c).is_ok());
        let before = c.clone();
        c.apps[1]["env"]["READSB_RTLSDR_DEVICE"] = "A".into();
        assert!(validate(Some(&before), &c).is_err());
        assert_eq!(c.apps[2]["env"]["UUID"], "original-uuid");
        assert!(!serde_json::to_string(&inventory(&c))
            .unwrap()
            .contains("original-uuid"));
    }

    #[test]
    fn xng_tracks_independent_radios_and_respects_session_opt_ins() {
        let mut c = station();
        c.apps = json!([{"id":"xng","env":{"XNG_MODES":"A=acars+vdl2,B=acars,C=std-c,D=off",
            "XNG_STATION_ID":"TEST","XNG_FEED_AIRFRAMES":"true"}}]);
        let rows = inventory(&c);
        assert_eq!(rows.len(), 3);
        assert!(validate(None, &c).is_ok());
        c.apps[0]["env"]["XNG_MODES"] = "B=acars,A=acars+vdl2".into();
        assert_eq!(
            serde_json::to_value(rows).unwrap(),
            serde_json::to_value(inventory(&c)).unwrap()
        );
        c.apps[0]["env"]["XNG_FEED_AIRFRAMES"] = "false".into();
        assert!(inventory(&c).is_empty());
    }

    #[test]
    fn xng_routes_to_other_networks_follow_the_station_file_rules() {
        let mut c = station();
        c.apps = json!([{"id":"xng","env":{"XNG_MODES":"A=acars+vdl2,B=acars,C=ais",
            "XNG_STATION_ID":"TEST","XNG_FEED_AIRFRAMES":"true",
            "XNG_DATALINK_NETWORKS":"adsbitalia"}}]);
        let rows = inventory(&c);
        let italia: Vec<_> = rows.iter().filter(|r| r.destination == "adsbitalia").collect();
        assert_eq!(italia.len(), 3, "ACARS on A and B, VDL2 on A; not AIS");
        assert!(italia.iter().all(|r| r.adapter == "network" && r.enabled));
        assert!(validate(None, &c).is_ok());
        // A paused for Airframes while B still feeds it: A's ACARS goes nowhere.
        let token = crate::xng::session_token("A", "acars");
        c.apps[0]["env"][crate::xng::PAUSED] = token.into();
        let a_acars = inventory(&c)
            .into_iter()
            .find(|r| r.destination == "adsbitalia" && r.data_class == "acars" && !r.enabled);
        assert!(a_acars.is_some());
        // Airframes off: the networks only, every radio.
        c.apps[0]["env"]["XNG_FEED_AIRFRAMES"] = "false".into();
        let rows = inventory(&c);
        assert_eq!(rows.len(), 3);
        assert!(rows.iter().all(|r| r.destination == "adsbitalia" && r.enabled));
        // A saved record to the same address names the network, and is tied
        // to the radio carrying that mode, so it collides with the row above.
        assert_eq!(endpoint("feed.adsbitalia.it", 5555, "UDP"), ("adsbitalia".into(), "vdl2"));
        let mut f = feed("italia", "xng", "feed.adsbitalia.it");
        f["protocol"] = "udp".into();
        f["port"] = 5555.into();
        c.aggregators = json!({"italia":f});
        let rows = inventory(&c);
        let saved = rows.iter().find(|r| r.adapter == "saved").unwrap();
        let vdl2 = rows
            .iter()
            .find(|r| r.adapter == "network" && r.data_class == "vdl2")
            .unwrap();
        assert_eq!(saved.sources, vdl2.sources);
        assert!(validate(None, &c).is_err());
        // An image too old for network targets lists no network rows, also
        // when the change being checked is the one that pins it.
        let saved = c.clone();
        c.aggregators = json!({});
        c.apps[0]["image"] = "ghcr.io/airframesio/xng:v0.36.4".into();
        assert!(inventory(&c).is_empty());
        let mut base = saved.clone();
        base.apps[0]["env"][crate::datalink_networks::NETWORKS_KEY] = "".into();
        let env = serde_json::from_value(saved.apps[0]["env"].clone()).unwrap();
        let mut app = CatalogApp { id: "xng".into(), env, ..Default::default() };
        app.image = "ghcr.io/airframesio/xng:v0.36.4".into();
        assert!(check_apps(&base, &app, &[]).is_ok());
        app.image = "ghcr.io/airframesio/xng:v0.43.2".into();
        assert!(check_apps(&base, &app, &[]).is_err());
    }

    #[test]
    fn native_output_collides_with_equivalent_saved_route() {
        let mut c = station();
        let mut f = feed("custom", "acarsdec", "AIRWAVES-ACARSHUB.");
        f["protocol"] = "udp".into();
        f["port"] = 5550.into();
        c.aggregators = json!({"custom":f});
        let app = CatalogApp {
            id: "acarsdec".into(),
            env: HashMap::from([
                ("OUTPUT_SERVER".into(), "airwaves-acarshub".into()),
                ("OUTPUT_SERVER_PORT".into(), "5550".into()),
                ("OUTPUT_SERVER_MODE".into(), "udp".into()),
            ]),
            ..Default::default()
        };
        assert!(check_apps(&c, &app, &[]).is_err());
    }
}
