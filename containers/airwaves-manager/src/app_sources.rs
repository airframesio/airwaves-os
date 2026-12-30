//! Apps that need data from another app on the device.
//!
//! A catalog entry lists what it needs in `requires` (for example a feeder
//! that needs an ADS-B Beast stream) and what it serves in `provides`. The
//! install flow asks the person to pick a source:
//!
//! - an app on this device that serves it (any catalog app whose `provides`
//!   matches), reached on the app network as `airwaves-<id>:<port>`, or
//! - when the entry allows it, a host and port elsewhere on the network.
//!
//! `GET /api/v1/apps/{id}/sources` lists the candidates with what each still
//! needs (install it, or for xng put a radio on ADS-B). Installs and config
//! changes are refused while the chosen source can't serve the data
//! ([`check`]); a source that only needs restarting (an xng whose station
//! file predates its Beast output) is re-applied after the install.

use std::collections::HashMap;

use axum::extract::{Path, State};
use axum::Json;
use serde::Serialize;

use crate::domain::{AirwavesConfig, AppProvides, AppRequirement, CatalogApp};
use crate::error::AppError;
use crate::ports::{ConfigPort, DockerPort};
use crate::xng::AdsbState;
use crate::AppState;

/// Container name prefix of every app on the app network.
const PREFIX: &str = "airwaves-";
/// The port xng opens its Beast output on (`xng::Outputs.beast`).
const BEAST_PORT: u16 = 30005;
/// The port xng opens its SBS output on (`xng::Outputs.sbs`).
const SBS_PORT: u16 = 30003;

/// Apps that serve AIS as NMEA over TCP on [`crate::ais_networks::NMEA_PORT`].
const NMEA_APPS: &[&str] = &["xng", "ais-catcher"];

/// Kinds xng serves from its own ADS-B decoding (readiness depends on its radios).
fn xng_kind(kind: &str) -> bool {
    matches!(kind, "beast" | "sbs")
}

#[derive(Debug, Serialize, Clone, PartialEq)]
pub struct Candidate {
    pub app_id: String,
    pub name: String,
    /// Where the source is reached on the app network.
    pub host: String,
    pub port: u16,
    pub installed: bool,
    pub running: bool,
    /// Can be picked now.
    pub ready: bool,
    /// Always false: no decoder is favored over another. Kept for control
    /// apps that read it.
    pub recommended: bool,
    /// What keeps it from being picked, or what will happen when it is.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
    /// `install` (not installed) or `configure` (installed, needs a setting).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub action: Option<&'static str>,
    /// Control app page for `configure`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub action_path: Option<&'static str>,
}

#[derive(Debug, Serialize, Clone)]
pub struct Current {
    pub host: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub port: Option<String>,
    /// The candidate it points at, when it points at one.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub app_id: Option<String>,
}

#[derive(Debug, Serialize, Clone)]
pub struct RequirementView {
    #[serde(flatten)]
    pub requirement: AppRequirement,
    pub candidates: Vec<Candidate>,
    /// What the installed app uses now (None when not installed).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub current: Option<Current>,
}

/// What the device knows about the apps that could serve a requirement.
#[derive(Debug, Default, Clone)]
pub struct Facts {
    /// Recorded installed app ids.
    pub installed: Vec<String>,
    /// Container state by app id ("running", "exited", ...).
    pub states: HashMap<String, String>,
    /// Actual container images, including any pinned versions.
    pub images: HashMap<String, String>,
    /// xng's ADS-B radios and Beast output.
    pub xng: AdsbState,
    /// xng has a radio on AIS (its station file).
    pub xng_ais: bool,
    /// Apps whose NMEA output answers now (xng, the AIS-catcher app).
    pub nmea_open: Vec<String>,
    /// xng's radios on UAT, and whether its UAT outputs answer now.
    pub xng_uat: crate::xng::UatState,
}

/// Kinds xng serves from its own UAT decoding.
fn uat_kind(kind: &str) -> bool {
    matches!(kind, "uat" | "uat_json")
}

/// The radio an app can't do without, when an RTL-SDR won't do.
fn special_radio(app: &CatalogApp) -> Option<&'static str> {
    use crate::domain::SdrType::*;
    match app.sdr_types.as_slice() {
        [Airspy] => Some("an Airspy R2 or Mini"),
        [SdrPlay] => Some("an SDRplay"),
        _ => None,
    }
}

fn compatible(req: &AppRequirement, output: &AppProvides) -> bool {
    if req.kind.is_empty() || output.kind != req.kind || output.port == 0 {
        return false;
    }
    match (&req.capability, &output.capability) {
        (None, None) => true, // Pre-v1 catalog.
        (Some(input), Some(source)) => {
            input.version == 1
                && input == source
                && ["tcp", "udp", "http"].contains(&input.transport.as_str())
                && [&input.mode, &input.radio, &input.origin]
                    .iter()
                    .all(|s| !s.trim().is_empty())
        }
        _ => false,
    }
}

fn supports_image(output: &AppProvides, image: &str) -> bool {
    let Some(range) = &output.image_versions else {
        return true;
    };
    // A digest alone carries no version. Keep an explicit tag before @.
    let name = image.split('@').next().unwrap_or_default();
    let Some((_, tag)) = name.rsplit_once(':') else {
        return false;
    };
    let Ok(version) = semver::Version::parse(tag.strip_prefix('v').unwrap_or(tag)) else {
        return false;
    };
    semver::VersionReq::parse(range).is_ok_and(|req| req.matches(&version))
}

/// Resolve one output per app, in catalog order. Keep ports stable across manager and decoder upgrades.
fn providers<'a>(
    req: &AppRequirement,
    catalog: &'a [CatalogApp],
    for_app: &str,
    facts: &Facts,
) -> Vec<(&'a CatalogApp, &'a AppProvides, bool)> {
    let mut out = Vec::new();
    for a in catalog {
        if a.id == for_app || a.category == "visualization" {
            continue;
        }
        // Earlier managers select the first same-kind port. An image update
        // does not rewrite dependent feeders. Never offer a variable port.
        let mut ports = a.provides.iter().filter(|p| p.kind == req.kind).map(|p| p.port);
        if let Some(first) = ports.next() {
            if ports.any(|port| port != first) {
                continue;
            }
        }
        let installed = facts.installed.contains(&a.id);
        let image = if installed {
            facts
                .images
                .get(&a.id)
                .map(String::as_str)
                .unwrap_or_default()
        } else {
            &a.image
        };
        let mut matches = a.provides.iter().filter(|p| compatible(req, p));
        if let Some(output) = matches.clone().find(|p| supports_image(p, image)) {
            out.push((a, output, true));
        } else if installed {
            if let Some(output) = matches.next() {
                out.push((a, output, false));
            }
        }
    }
    out
}

pub fn candidates(
    req: &AppRequirement,
    catalog: &[CatalogApp],
    for_app: &str,
    facts: &Facts,
) -> Vec<Candidate> {
    let mut out: Vec<Candidate> = providers(req, catalog, for_app, facts)
        .into_iter()
        .map(|(a, output, supported)| {
            let installed = facts.installed.iter().any(|id| id == &a.id);
            let running = facts.states.get(&a.id).is_some_and(|s| s == "running");
            let mut c = Candidate {
                app_id: a.id.clone(),
                name: a.name.clone(),
                host: format!("{PREFIX}{}", a.id),
                port: output.port,
                installed,
                running,
                ready: installed && running && supported,
                recommended: false,
                note: None,
                action: None,
                action_path: None,
            };
            if !installed {
                c.note = Some(match special_radio(a) {
                    Some(radio) => format!("{} isn't installed yet. It needs {radio}.", a.name),
                    None => format!("{} isn't installed yet.", a.name),
                });
                c.action = Some("install");
            } else if !supported {
                c.note = Some(format!(
                    "Check the installed version of {}. This output requires {}.",
                    a.name, output.image_versions.as_deref().unwrap_or_default()
                ));
                c.action = Some("configure");
                c.action_path = Some("/apps");
            } else if !running {
                c.note = Some(format!(
                    "{} is installed but not running. Start it in My Apps first.",
                    a.name
                ));
                c.action = Some("configure");
                c.action_path = Some("/apps");
            } else if a.id == crate::xng::APP_ID && xng_kind(&req.kind) {
                if facts.xng.unsafe_source {
                    c.ready = false;
                    let image = facts.images.get(&a.id).map(String::as_str).unwrap_or_default();
                    c.note = Some(if crate::xng::image_splits_feeds(image) {
                        "xng can feed ADS-B from one live 1090 MHz radio. Leave only one on ADS-B, or choose another source."
                    } else {
                        "Use one live 1090 MHz receiver without UAT or HFDL in xng, or choose another ADS-B source. Mixed display frames cannot be forwarded."
                    }.into());
                    c.action = Some("configure");
                    c.action_path = Some("/airframes");
                } else if !facts.xng.adsb {
                    c.ready = false;
                    c.note = Some(
                        "None of xng's radios is on ADS-B (1090 MHz). Set one to ADS-B in xng's radio settings first."
                            .into(),
                    );
                    c.action = Some("configure");
                    c.action_path = Some("/airframes");
                } else if req.kind == "sbs" && !facts.xng.only_adsb {
                    c.ready = false;
                    c.note = Some("xng decodes other modes here too and would put their positions on its SBS output. Choose readsb, Ultrafeeder or the ADS-B Networks Feeder, or make ADS-B xng's only mode.".into());
                    c.action = Some("configure");
                    c.action_path = Some("/airframes");
                } else if req.kind == "beast" && !facts.xng.beast {
                    c.note = Some("xng restarts once to turn on its Beast output.".into());
                } else if req.kind == "sbs" && !facts.xng.sbs {
                    c.note = Some("xng restarts once to turn on its SBS output.".into());
                }
            } else if a.id == crate::xng::APP_ID && uat_kind(&req.kind) {
                if !facts.xng_uat.uat {
                    c.ready = false;
                    c.note = Some(
                        "None of xng's radios is on UAT (978 MHz). Set one to UAT in xng's radio settings first."
                            .into(),
                    );
                    c.action = Some("configure");
                    c.action_path = Some("/airframes");
                } else if !facts.xng_uat.serving {
                    c.note = Some("xng restarts once to turn on its UAT output.".into());
                }
            } else if req.kind == "nmea" {
                if a.id == crate::xng::APP_ID && !facts.xng_ais {
                    c.ready = false;
                    c.note = Some(
                        "None of xng's radios is on AIS (162 MHz). Set one to AIS in xng's radio settings first."
                            .into(),
                    );
                    c.action = Some("configure");
                    c.action_path = Some("/airframes");
                } else if !facts.nmea_open.contains(&a.id) {
                    c.note = Some(format!("{} restarts once to turn on its NMEA output.", a.name));
                }
            }
            c
        })
        .collect();
    // What can be picked now comes first, then what is installed; within
    // each, by name.
    out.sort_by_key(|c| (!c.ready, !c.installed, c.name.to_lowercase()));
    out
}

fn env_value<'a>(env: &'a HashMap<String, String>, key: &str) -> &'a str {
    env.get(key).map(|v| v.trim()).unwrap_or("")
}

fn normalized_host(host: &str) -> String {
    host.trim().trim_end_matches('.').to_ascii_lowercase()
}

pub fn xng_host(host: &str) -> bool {
    app_host(host, crate::xng::APP_ID)
}

/// The host is this app's container.
pub fn app_host(host: &str, app_id: &str) -> bool {
    normalized_host(host).strip_prefix("airwaves-") == Some(app_id)
}

fn current_source(host: &str, port: Option<String>, candidates: &[Candidate]) -> Current {
    let normalized = normalized_host(host);
    let matched = candidates.iter().find(|c| c.host == normalized);
    Current {
        app_id: matched.map(|c| c.app_id.clone()),
        host: matched.map_or_else(|| host.to_owned(), |c| c.host.clone()),
        port,
    }
}

pub(crate) fn valid_host(h: &str) -> bool {
    !h.is_empty()
        && h.len() <= 253
        && h.chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_' | ':' | '[' | ']'))
}

/// Check the app's chosen sources and fill the port of an app source.
/// Returns the source apps that must be re-applied after the install
/// (xng without its Beast output yet).
pub fn check(
    app: &mut CatalogApp,
    catalog: &[CatalogApp],
    facts: &Facts,
) -> Result<Vec<String>, AppError> {
    // Maintenance can continue with the recorded endpoint on error.
    // Commit host and port normalization only after every input passes.
    let mut env = app.env.clone();
    let mut reapply = Vec::new();
    let inputs = app.requires.iter().map(|r| (r, false)).chain(app.optional_inputs.iter().map(|r| (r, true)));
    for (req, optional) in inputs {
        let host = env_value(&app.env, &req.host_key).to_string();
        if optional && host.is_empty() {
            // Spaces alone would reach the container and count as a host.
            env.insert(req.host_key.clone(), String::new());
            continue;
        }
        let normalized = normalized_host(&host);
        let host = if normalized
            .strip_prefix(PREFIX)
            .is_some_and(|id| catalog.iter().any(|a| a.id == id))
        {
            env.insert(req.host_key.clone(), normalized.clone());
            normalized
        } else if (xng_kind(&req.kind) || uat_kind(&req.kind)) && xng_host(&host) {
            env.insert(req.host_key.clone(), "airwaves-xng".into());
            "airwaves-xng".to_string()
        } else {
            host
        };
        let cands = candidates(req, catalog, &app.id, facts);
        if host.is_empty() {
            let names: Vec<&str> = cands.iter().map(|c| c.name.as_str()).collect();
            return Err(AppError::BadRequest(format!(
                "{} needs an {}. Pick one: {}{}.",
                app.name,
                req.label,
                names.join(", "),
                if req.allow_custom {
                    ", or a source elsewhere on your network"
                } else {
                    ""
                }
            )));
        }
        // A host named after a catalog app's container is that app; any other
        // name (even one starting with "airwaves-") is the user's own receiver.
        let app_id = host
            .strip_prefix(PREFIX)
            .filter(|id| catalog.iter().any(|a| &a.id == id));
        if let Some(id) = app_id {
            let Some(c) = cands.iter().find(|c| c.app_id == id) else {
                return Err(AppError::BadRequest(format!(
                    "{host} can't be the {} for {}: it doesn't serve that data.",
                    req.label, app.name
                )));
            };
            if !c.ready {
                return Err(AppError::BadRequest(format!(
                    "{} can't be the {} for {} yet. {}",
                    c.name,
                    req.label,
                    app.name,
                    c.note.clone().unwrap_or_default()
                )));
            }
            if let Some(pk) = &req.port_key {
                env.insert(pk.clone(), c.port.to_string());
            }
            let on_xng = c.app_id == crate::xng::APP_ID;
            let output_off = match req.kind.as_str() {
                "beast" => on_xng && !facts.xng.beast,
                "sbs" => on_xng && !facts.xng.sbs,
                "nmea" => !facts.nmea_open.contains(&c.app_id),
                "uat" | "uat_json" => on_xng && !facts.xng_uat.serving,
                _ => false,
            };
            if output_off && !reapply.contains(&c.app_id) {
                reapply.push(c.app_id.clone());
            }
            continue;
        }
        if !req.allow_custom {
            return Err(AppError::BadRequest(format!(
                "Pick one of the apps on this device as the {} for {}.",
                req.label, app.name
            )));
        }
        if !valid_host(&host) {
            return Err(AppError::BadRequest(format!(
                "{host} isn't a host name or address."
            )));
        }
        if let Some(pk) = &req.port_key {
            let port = env_value(&app.env, pk);
            if !port.is_empty() && !port.parse::<u16>().is_ok_and(|p| p > 0) {
                return Err(AppError::BadRequest(format!(
                    "{port} isn't a port number (1-65535)."
                )));
            }
        }
    }
    app.env = env;
    Ok(reapply)
}

/// The installed app ids and container states the checks need.
pub async fn facts(state: &AppState, config: &AirwavesConfig) -> Facts {
    let mut images = HashMap::new();
    let states: HashMap<String, String> = state
        .docker
        .list_containers()
        .await
        .unwrap_or_default()
        .into_iter()
        .filter_map(|c| {
            let name = c.name.trim_start_matches('/');
            let id = name.strip_prefix(PREFIX)?;
            images.insert(id.to_string(), c.image);
            Some((id.to_string(), c.state))
        })
        .collect();
    let mut xng = crate::xng::adsb_state(images.get(crate::xng::APP_ID).map(String::as_str).unwrap_or_default());
    // The station file says what xng starts with, not what the running xng
    // does (a re-apply can write the file and then fail to pull the image):
    // count Beast as on only when the running xng answers on its port.
    let running = states
        .get(crate::xng::APP_ID)
        .is_some_and(|s| s == "running");
    let host = format!("{PREFIX}{}", crate::xng::APP_ID);
    if xng.beast {
        xng.beast = running && crate::planewatch::reachable(&host, BEAST_PORT).await;
    }
    if xng.sbs {
        xng.sbs = running && crate::planewatch::reachable(&host, SBS_PORT).await;
    }
    let mut xng_uat = crate::xng::uat_state();
    if xng_uat.serving {
        xng_uat.serving = running && crate::planewatch::reachable(&host, crate::adsb_networks::UAT_PORT).await;
    }
    // Same for NMEA: xng's file must name the output and the port must answer;
    // the AIS-catcher app serves it once re-created with the current catalog.
    let ais = crate::xng::ais_state();
    let mut nmea_open = Vec::new();
    for id in NMEA_APPS {
        let up = states.get(*id).is_some_and(|s| s == "running")
            && (*id != crate::xng::APP_ID || ais.nmea)
            && crate::planewatch::reachable(&format!("{PREFIX}{id}"), crate::ais_networks::NMEA_PORT).await;
        if up {
            nmea_open.push(id.to_string());
        }
    }
    Facts {
        installed: crate::handlers::apps::recorded_app_ids(config),
        states,
        images,
        xng,
        xng_ais: ais.ais,
        nmea_open,
        xng_uat,
    }
}

/// `GET /api/v1/apps/{id}/sources`
pub async fn get_sources(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> Result<Json<Vec<RequirementView>>, AppError> {
    views(state, id, |a| &a.requires).await
}

/// `GET /api/v1/apps/{id}/optional-sources`: the same for `optional_inputs`.
/// Separate, because control apps treat every entry of `sources` as needed.
pub async fn get_optional_sources(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> Result<Json<Vec<RequirementView>>, AppError> {
    views(state, id, |a| &a.optional_inputs).await
}

async fn views(
    state: AppState,
    id: String,
    inputs: fn(&CatalogApp) -> &Vec<AppRequirement>,
) -> Result<Json<Vec<RequirementView>>, AppError> {
    let catalog = crate::handlers::apps::load_catalog().await;
    let app = catalog
        .iter()
        .find(|a| a.id == id)
        .ok_or_else(|| AppError::NotFound(format!("App '{id}' not found in catalog")))?;
    let config = state.config.read_config().await?;
    let facts = facts(&state, &config).await;
    let installed = facts.installed.iter().any(|i| i == &app.id);
    let env = crate::handlers::apps::recorded_app_env(&config, &app.id);
    Ok(Json(
        inputs(app)
            .iter()
            .map(|req| {
                let candidates = candidates(req, &catalog, &app.id, &facts);
                let current = installed.then(|| {
                    current_source(
                        env_value(&env, &req.host_key),
                        req.port_key
                            .as_ref()
                            .map(|k| env_value(&env, k).to_string()),
                        &candidates,
                    )
                });
                RequirementView {
                    requirement: req.clone(),
                    candidates,
                    current,
                }
            })
            .collect(),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn app(id: &str, provides: Option<u16>) -> CatalogApp {
        CatalogApp {
            id: id.into(),
            name: id.to_uppercase(),
            provides: provides
                .map(|port| {
                    vec![AppProvides {
                        kind: "beast".into(),
                        port,
                        ..Default::default()
                    }]
                })
                .unwrap_or_default(),
            ..Default::default()
        }
    }

    fn feeder(host: &str, port: &str) -> CatalogApp {
        let mut a = app("feeder", None);
        a.requires = vec![AppRequirement {
            kind: "beast".into(),
            label: "ADS-B source".into(),
            host_key: "BEASTHOST".into(),
            port_key: Some("BEASTPORT".into()),
            providers: vec!["xng".into(), "readsb".into()],
            allow_custom: true,
            ..Default::default()
        }];
        a.env.insert("BEASTHOST".into(), host.into());
        a.env.insert("BEASTPORT".into(), port.into());
        a
    }

    fn catalog() -> Vec<CatalogApp> {
        vec![
            app("readsb", Some(30005)),
            app("ultrafeeder", Some(30005)),
            app("xng", Some(30005)),
            app("acarsdec", None),
        ]
    }

    fn baked() -> Vec<CatalogApp> {
        serde_json::from_str(include_str!(
            "../../../armbian/userpatches/extensions/airwaves-os/config/catalog.json"
        ))
        .unwrap()
    }

    #[test]
    fn picker_and_config_agree_on_local_dns_names() {
        let mut app = feeder("AIRWAVES-ReadSB.", "");
        let mut facts = Facts::default();
        facts.installed.push("readsb".into());
        facts.states.insert("readsb".into(), "running".into());
        let options = candidates(&app.requires[0], &catalog(), &app.id, &facts);
        let view = current_source(&app.env["BEASTHOST"], None, &options);
        assert_eq!(view.app_id.as_deref(), Some("readsb"));
        check(&mut app, &catalog(), &facts).unwrap();
        assert_eq!(view.host, app.env["BEASTHOST"]);
        let custom = current_source("Receiver.LAN.", None, &options);
        assert_eq!(custom.host, "Receiver.LAN.");
        assert!(custom.app_id.is_none());
    }

    #[test]
    fn baked_beast_matches_real_image_and_keeps_readiness_checks() {
        let apps = baked();
        for id in ["plane-watch", "airplanes-live"] {
            let mut app = apps.iter().find(|a| a.id == id).unwrap().clone();
            let req = app.requires[0].clone();
            let mut facts = Facts::default();
            let choices = candidates(&req, &apps, id, &facts);
            assert_eq!(
                choices
                    .iter()
                    .map(|c| c.app_id.as_str())
                    .collect::<Vec<_>>(),
                ["ultrafeeder", "airspy-adsb", "readsb", "xng"]
            );
            assert!(choices.iter().all(|c| !c.recommended));
            assert!(choices[1].note.as_deref().unwrap().contains("needs an Airspy R2 or Mini"));
            assert_eq!(choices[0].action, Some("install"));
            app.env.insert(req.host_key.clone(), "airwaves-xng".into());
            facts.installed.push("xng".into());
            facts.states.insert("xng".into(), "running".into());
            facts.xng.adsb = true;
            facts.xng.beast = true;
            for tag in ["0.14.0", "latest", "0.15.0-beta.1", "latest@sha256:abc"] {
                facts
                    .images
                    .insert("xng".into(), format!("registry:5000/xng:{tag}"));
                let c = candidates(&req, &apps, id, &facts);
                let xng = c.iter().find(|c| c.app_id == "xng").unwrap();
                assert_eq!(xng.action, Some("configure"));
                assert!(check(&mut app, &apps, &facts).is_err());
            }
            facts
                .images
                .insert("xng".into(), "registry:5000/xng:v0.15.0@sha256:abc".into());
            assert!(check(&mut app, &apps, &facts).is_ok());
            facts.xng.unsafe_source = true;
            assert!(check(&mut app, &apps, &facts).is_err());
        }
    }

    #[test]
    fn versioned_inputs_reject_partial_or_incompatible_streams() {
        let apps = baked();
        let req = &apps
            .iter()
            .find(|a| a.id == "plane-watch")
            .unwrap()
            .requires[0];
        let mut source = app("display", Some(30005));
        let matches = |a: &CatalogApp| {
            !candidates(req, std::slice::from_ref(a), "feeder", &Facts::default()).is_empty()
        };
        assert!(!matches(&source));
        source.provides[0].capability = req.capability.clone();
        assert!(matches(&source));
        source.category = "visualization".into();
        assert!(!matches(&source));
        source.category = "decoder".into();
        for (field, value) in [
            ("transport", "udp"),
            ("origin", "replay"),
            ("mode", "uat"),
            ("radio", "978mhz"),
        ] {
            let mut data = serde_json::to_value(&source).unwrap();
            data["provides"][0]["capability"][field] = value.into();
            assert!(!matches(&serde_json::from_value(data).unwrap()));
        }
        source.provides[0].capability.as_mut().unwrap().version = 2;
        assert!(!matches(&source));
    }

    #[test]
    fn different_versions_must_keep_a_stable_port() {
        let f = feeder("airwaves-readsb", "");
        let mut a = app("readsb", Some(30005));
        a.provides[0].image_versions = Some("<2".into());
        let mut second = a.provides[0].clone();
        second.image_versions = Some(">=2".into());
        second.port = 30006;
        a.provides.push(second);
        let mut facts = Facts::default();
        facts.installed.push(a.id.clone());
        facts.states.insert(a.id.clone(), "running".into());
        facts.images.insert(a.id.clone(), "example:2.0.0".into());
        assert!(candidates(&f.requires[0], std::slice::from_ref(&a), "feeder", &facts).is_empty());
        a.provides[1].port = 30005;
        let c = candidates(&f.requires[0], &[a], "feeder", &facts);
        assert_eq!(c.len(), 1);
        assert!(c[0].ready);
        assert_eq!(c[0].port, 30005);
    }

    #[test]
    fn rejected_source_preserves_recorded_host_and_port() {
        let mut app = feeder("AIRWAVES-ReadSB.", "30123");
        let saved = app.env.clone();
        assert!(check(&mut app, &catalog(), &Facts::default()).is_err());
        assert_eq!(app.env, saved);
    }

    #[test]
    fn candidates_favor_no_decoder() {
        let f = feeder("", "");
        let c = candidates(&f.requires[0], &catalog(), "feeder", &Facts::default());
        let ids: Vec<&str> = c.iter().map(|c| c.app_id.as_str()).collect();
        // By name, whatever order the entry lists them in.
        assert_eq!(ids, ["readsb", "ultrafeeder", "xng"]);
        assert!(c.iter().all(|c| !c.recommended && !c.ready && c.action == Some("install")));
        assert_eq!(c[2].host, "airwaves-xng");
        // One that can be picked now comes first.
        let mut facts = Facts { installed: vec!["ultrafeeder".into(), "xng".into()], ..Default::default() };
        facts.states.insert("ultrafeeder".into(), "running".into());
        let c = candidates(&f.requires[0], &catalog(), "feeder", &facts);
        let ids: Vec<&str> = c.iter().map(|c| c.app_id.as_str()).collect();
        assert_eq!(ids, ["ultrafeeder", "xng", "readsb"]);
    }

    #[test]
    fn xng_needs_an_adsb_radio() {
        let f = feeder("", "");
        let mut facts = Facts {
            installed: vec!["xng".into()],
            ..Default::default()
        };
        facts.states.insert("xng".into(), "running".into());
        let c = &candidates(&f.requires[0], &catalog(), "feeder", &facts)[0];
        assert!(!c.ready);
        assert_eq!(c.action, Some("configure"));
        facts.xng = AdsbState {
            adsb: true,
            beast: false,
            unsafe_source: false,
            ..Default::default()
        };
        let c = &candidates(&f.requires[0], &catalog(), "feeder", &facts)[0];
        assert!(c.ready && c.note.is_some());
        facts.xng.beast = true;
        let c = &candidates(&f.requires[0], &catalog(), "feeder", &facts)[0];
        assert!(c.ready && c.note.is_none());
        facts.xng.unsafe_source = true;
        let mut mixed = feeder("airwaves-xng", "");
        assert!(check(&mut mixed, &catalog(), &facts).is_err());
    }

    #[test]
    fn check_refuses_missing_or_unready_sources() {
        let mut facts = Facts {
            installed: vec!["xng".into(), "readsb".into()],
            ..Default::default()
        };
        facts.states.insert("xng".into(), "running".into());
        // readsb installed but stopped.
        assert!(check(&mut feeder("airwaves-readsb", ""), &catalog(), &facts).is_err());
        facts.states.insert("readsb".into(), "running".into());
        assert!(check(&mut feeder("", ""), &catalog(), &facts).is_err());
        // Not installed.
        assert!(check(&mut feeder("airwaves-ultrafeeder", ""), &catalog(), &facts).is_err());
        // Doesn't serve Beast.
        assert!(check(&mut feeder("airwaves-acarsdec", ""), &catalog(), &facts).is_err());
        // xng without an ADS-B radio.
        assert!(check(&mut feeder("airwaves-xng", ""), &catalog(), &facts).is_err());
        // readsb is fine, and its port is filled in.
        let mut f = feeder("airwaves-readsb", "1234");
        assert_eq!(
            check(&mut f, &catalog(), &facts).unwrap(),
            Vec::<String>::new()
        );
        assert_eq!(f.env["BEASTPORT"], "30005");
    }

    #[test]
    fn optional_uat_source_is_checked_only_when_picked() {
        let apps = baked();
        for (id, port) in [("adsb-networks", "30978"), ("airplanes-live", "30978"), ("flightaware", "30978"), ("airnav-radar", "30979")] {
            let mut app = apps.iter().find(|a| a.id == id).unwrap().clone();
            let req = app.optional_inputs[0].clone();
            app.env.insert("BEASTHOST".into(), "airwaves-readsb".into());
            let mut facts = Facts { installed: vec!["readsb".into()], ..Default::default() };
            facts.states.insert("readsb".into(), "running".into());
            check(&mut app, &apps, &facts).unwrap();
            assert_eq!(app.env[&req.host_key], "", "{id}: UAT is off by default");
            app.env.insert(req.host_key.clone(), "  ".into());
            check(&mut app, &apps, &facts).unwrap();
            assert_eq!(app.env[&req.host_key], "", "{id}: spaces are no source");
            // dump978 must be installed and running once it is picked.
            app.env.insert(req.host_key.clone(), "airwaves-dump978".into());
            assert!(check(&mut app, &apps, &facts).is_err(), "{id}");
            facts.installed.push("dump978".into());
            facts.states.insert("dump978".into(), "running".into());
            app.env.insert(req.port_key.clone().unwrap(), "1".into());
            check(&mut app, &apps, &facts).unwrap();
            assert_eq!(app.env[req.port_key.as_ref().unwrap()], port, "{id}");
            // A 1090 MHz decoder isn't a UAT source.
            app.env.insert(req.host_key.clone(), "airwaves-readsb".into());
            assert!(check(&mut app, &apps, &facts).is_err(), "{id}");
        }
    }

    #[test]
    fn xng_supplies_uat_once_a_radio_is_on_it() {
        let apps = baked();
        for id in ["adsb-networks", "airplanes-live", "flightaware", "airnav-radar"] {
            let mut app = apps.iter().find(|a| a.id == id).unwrap().clone();
            let req = app.optional_inputs[0].clone();
            let mut facts = Facts { installed: vec!["readsb".into(), "xng".into()], ..Default::default() };
            facts.states.insert("readsb".into(), "running".into());
            facts.states.insert("xng".into(), "running".into());
            let pick = |facts: &Facts| {
                candidates(&req, &apps, id, facts).into_iter().find(|c| c.app_id == "xng").unwrap()
            };
            app.env.insert("BEASTHOST".into(), "airwaves-readsb".into());
            app.env.insert(req.host_key.clone(), "airwaves-xng".into());
            // An xng without the output can't be picked, whatever its radios do.
            facts.xng_uat.uat = true;
            facts.images.insert("xng".into(), "ghcr.io/airframesio/xng:0.47.0".into());
            assert!(!pick(&facts).ready, "{id}");
            assert!(check(&mut app, &apps, &facts).is_err(), "{id}");
            facts.images.insert("xng".into(), "ghcr.io/airframesio/xng:0.48.0".into());
            facts.xng_uat.uat = false;
            let c = pick(&facts);
            assert!(!c.ready && c.action_path == Some("/airframes"), "{id}");
            assert!(check(&mut app, &apps, &facts).is_err(), "{id}");
            // A radio on 978 MHz: xng restarts once to serve it, then not again.
            facts.xng_uat.uat = true;
            assert!(pick(&facts).ready && pick(&facts).note.unwrap().contains("restarts once"));
            assert_eq!(check(&mut app, &apps, &facts).unwrap(), vec!["xng".to_string()], "{id}");
            facts.xng_uat.serving = true;
            assert!(pick(&facts).note.is_none());
            assert!(check(&mut app, &apps, &facts).unwrap().is_empty(), "{id}");
        }
    }

    #[test]
    fn check_reapplies_xng_without_beast() {
        let mut facts = Facts {
            installed: vec!["xng".into()],
            xng: AdsbState {
                adsb: true,
                beast: false,
                unsafe_source: false,
                ..Default::default()
            },
            ..Default::default()
        };
        facts.states.insert("xng".into(), "running".into());
        let mut f = feeder("airwaves-xng", "");
        assert_eq!(
            check(&mut f, &catalog(), &facts).unwrap(),
            vec!["xng".to_string()]
        );
        facts.xng.beast = true;
        assert!(check(&mut f, &catalog(), &facts).unwrap().is_empty());
    }

    #[test]
    fn ais_relay_takes_nmea_from_xng_or_ais_catcher() {
        let catalog = baked();
        let relay = catalog.iter().find(|a| a.id == crate::ais_networks::RELAY_APP).unwrap();
        let req = &relay.requires[0];
        let mut facts = Facts {
            installed: vec!["xng".into(), "ais-catcher".into()],
            ..Default::default()
        };
        facts.states.insert("xng".into(), "running".into());
        facts.states.insert("ais-catcher".into(), "running".into());
        facts.images.insert("xng".into(), "ghcr.io/airframesio/xng:0.43.2".into());
        let c = candidates(req, &catalog, &relay.id, &facts);
        assert_eq!(c.iter().map(|c| c.app_id.as_str()).collect::<Vec<_>>(), ["ais-catcher", "xng"]);
        assert!(c.iter().all(|c| c.port == crate::ais_networks::NMEA_PORT));
        // xng without a radio on AIS can't serve it; AIS-catcher restarts once.
        assert!(!c[1].ready && c[1].action == Some("configure"));
        assert!(c[0].ready && c[0].note.as_deref().unwrap().contains("restarts once"));

        let mut app = relay.clone();
        app.env.insert("NMEAHOST".into(), "airwaves-xng".into());
        assert!(check(&mut app, &catalog, &facts).is_err());
        app.env.insert("NMEAHOST".into(), "AIRWAVES-AIS-CATCHER".into());
        assert_eq!(check(&mut app, &catalog, &facts).unwrap(), vec!["ais-catcher".to_string()]);
        assert_eq!(app.env["NMEAHOST"], "airwaves-ais-catcher");
        assert_eq!(app.env["NMEAPORT"], "10110");

        facts.xng_ais = true;
        facts.nmea_open = vec!["ais-catcher".into()];
        let c = candidates(req, &catalog, &relay.id, &facts);
        assert!(c[1].ready && c[1].note.as_deref().unwrap().contains("restarts once"));
        assert!(c[0].ready && c[0].note.is_none());
        assert!(check(&mut app, &catalog, &facts).unwrap().is_empty());
        app.env.insert("NMEAHOST".into(), "airwaves-xng".into());
        assert_eq!(check(&mut app, &catalog, &facts).unwrap(), vec!["xng".to_string()]);
        // A receiver elsewhere on the network.
        app.env.insert("NMEAHOST".into(), "boat-pi.local".into());
        app.env.insert("NMEAPORT".into(), "2000".into());
        assert!(check(&mut app, &catalog, &facts).unwrap().is_empty());
        assert_eq!(app.env["NMEAPORT"], "2000");
    }

    #[test]
    fn custom_sources() {
        let facts = Facts::default();
        assert!(check(&mut feeder("192.168.1.20", "30005"), &catalog(), &facts).is_ok());
        assert!(check(&mut feeder("pi.local", ""), &catalog(), &facts).is_ok());
        // A receiver of the user's own named airwaves-*, not a catalog app.
        assert!(check(
            &mut feeder("airwaves-roof.local", "30005"),
            &catalog(),
            &facts
        )
        .is_ok());
        assert!(check(&mut feeder("bad host", "30005"), &catalog(), &facts).is_err());
        assert!(check(&mut feeder("pi.local", "99999"), &catalog(), &facts).is_err());
        let mut f = feeder("pi.local", "30005");
        f.requires[0].allow_custom = false;
        assert!(check(&mut f, &catalog(), &facts).is_err());
    }
}
