//! Apps that need data from another app on the device.
//!
//! A catalog entry lists what it needs in `requires` (for example a feeder
//! that needs an ADS-B Beast stream) and what it serves in `provides`. The
//! install flow asks the person to pick a source:
//!
//! - an app on this device that serves it (`providers`, best first: the
//!   first is the recommended one), reached on the app network as
//!   `airwaves-<id>:<port>`, or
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

use crate::domain::{AirwavesConfig, AppRequirement, CatalogApp};
use crate::error::AppError;
use crate::ports::{ConfigPort, DockerPort};
use crate::xng::AdsbState;
use crate::AppState;

/// Container name prefix of every app on the app network.
const PREFIX: &str = "airwaves-";
/// The port xng opens its Beast output on (`xng::Outputs.beast`).
const BEAST_PORT: u16 = 30005;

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
    /// xng's ADS-B radios and Beast output.
    pub xng: AdsbState,
}

/// Apps that can serve `req`, in the order the entry lists them, then any
/// other catalog app that `provides` the kind. The app itself is left out.
fn providers<'a>(
    req: &AppRequirement,
    catalog: &'a [CatalogApp],
    for_app: &str,
) -> Vec<(&'a CatalogApp, u16)> {
    let port_of = |a: &CatalogApp| {
        a.provides
            .iter()
            .find(|p| p.kind == req.kind)
            .map(|p| p.port)
    };
    let mut out: Vec<(&CatalogApp, u16)> = Vec::new();
    for id in &req.providers {
        if let Some(a) = catalog.iter().find(|a| &a.id == id) {
            if let Some(port) = port_of(a) {
                out.push((a, port));
            }
        }
    }
    for a in catalog {
        if let Some(port) = port_of(a) {
            if !out.iter().any(|(b, _)| b.id == a.id) {
                out.push((a, port));
            }
        }
    }
    out.retain(|(a, _)| a.id != for_app);
    out
}

pub fn candidates(
    req: &AppRequirement,
    catalog: &[CatalogApp],
    for_app: &str,
    facts: &Facts,
) -> Vec<Candidate> {
    providers(req, catalog, for_app)
        .into_iter()
        .enumerate()
        .map(|(i, (a, port))| {
            let installed = facts.installed.iter().any(|id| id == &a.id);
            let running = facts.states.get(&a.id).is_some_and(|s| s == "running");
            let mut c = Candidate {
                app_id: a.id.clone(),
                name: a.name.clone(),
                host: format!("{PREFIX}{}", a.id),
                port,
                installed,
                running,
                ready: installed && running,
                recommended: i == 0,
                note: None,
                action: None,
                action_path: None,
            };
            if !installed {
                c.note = Some(format!("{} isn't installed yet.", a.name));
                c.action = Some("install");
            } else if !running {
                c.note = Some(format!(
                    "{} is installed but not running. Start it in My Apps first.",
                    a.name
                ));
                c.action = Some("configure");
                c.action_path = Some("/apps");
            } else if a.id == crate::xng::APP_ID && req.kind == "beast" {
                if facts.xng.unsafe_source {
                    c.ready = false;
                    c.note = Some("Use one live 1090 MHz receiver without UAT or HFDL in xng, or choose another ADS-B source. Mixed display frames cannot be forwarded.".into());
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
                } else if !facts.xng.beast {
                    c.note = Some("xng restarts once to turn on its Beast output.".into());
                }
            }
            c
        })
        .collect()
}

fn env_value<'a>(env: &'a HashMap<String, String>, key: &str) -> &'a str {
    env.get(key).map(|v| v.trim()).unwrap_or("")
}

pub fn xng_host(host: &str) -> bool {
    host.trim().trim_end_matches('.').eq_ignore_ascii_case("airwaves-xng")
}

fn valid_host(h: &str) -> bool {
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
    let mut reapply = Vec::new();
    for req in app.requires.clone() {
        let host = env_value(&app.env, &req.host_key).to_string();
        let host = if req.kind == "beast" && xng_host(&host) {
            app.env.insert(req.host_key.clone(), "airwaves-xng".into());
            "airwaves-xng".to_string()
        } else {
            host
        };
        let cands = candidates(&req, catalog, &app.id, facts);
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
                app.env.insert(pk.clone(), c.port.to_string());
            }
            if c.app_id == crate::xng::APP_ID && req.kind == "beast" && !facts.xng.beast {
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
    Ok(reapply)
}

/// The installed app ids and container states the checks need.
pub async fn facts(state: &AppState, config: &AirwavesConfig) -> Facts {
    let states: HashMap<String, String> = state
        .docker
        .list_containers()
        .await
        .unwrap_or_default()
        .into_iter()
        .filter_map(|c| {
            let name = c.name.trim_start_matches('/');
            name.strip_prefix(PREFIX)
                .map(|id| (id.to_string(), c.state.clone()))
        })
        .collect();
    let mut xng = crate::xng::adsb_state();
    // The station file says what xng starts with, not what the running xng
    // does (a re-apply can write the file and then fail to pull the image):
    // count Beast as on only when the running xng answers on its port.
    if xng.beast {
        let running = states
            .get(crate::xng::APP_ID)
            .is_some_and(|s| s == "running");
        xng.beast = running
            && crate::planewatch::reachable(&format!("{PREFIX}{}", crate::xng::APP_ID), BEAST_PORT)
                .await;
    }
    Facts {
        installed: crate::handlers::apps::recorded_app_ids(config),
        states,
        xng,
    }
}

/// `GET /api/v1/apps/{id}/sources`
pub async fn get_sources(
    State(state): State<AppState>,
    Path(id): Path<String>,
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
        app.requires
            .iter()
            .map(|req| {
                let candidates = candidates(req, &catalog, &app.id, &facts);
                let current = installed.then(|| {
                    let host = env_value(&env, &req.host_key).to_string();
                    Current {
                        app_id: host
                            .strip_prefix(PREFIX)
                            .filter(|id| candidates.iter().any(|c| &c.app_id == id))
                            .map(str::to_string),
                        port: req
                            .port_key
                            .as_ref()
                            .map(|k| env_value(&env, k).to_string()),
                        host,
                    }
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
    use crate::domain::AppProvides;

    fn app(id: &str, provides: Option<u16>) -> CatalogApp {
        CatalogApp {
            id: id.into(),
            name: id.to_uppercase(),
            provides: provides
                .map(|port| {
                    vec![AppProvides {
                        kind: "beast".into(),
                        port,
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

    #[test]
    fn candidates_follow_the_entry_order_then_other_providers() {
        let f = feeder("", "");
        let c = candidates(&f.requires[0], &catalog(), "feeder", &Facts::default());
        let ids: Vec<&str> = c.iter().map(|c| c.app_id.as_str()).collect();
        assert_eq!(ids, ["xng", "readsb", "ultrafeeder"]);
        assert!(c[0].recommended && !c[1].recommended);
        assert!(c.iter().all(|c| !c.ready && c.action == Some("install")));
        assert_eq!(c[0].host, "airwaves-xng");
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
    fn check_reapplies_xng_without_beast() {
        let mut facts = Facts {
            installed: vec!["xng".into()],
            xng: AdsbState {
                adsb: true,
                beast: false,
                unsafe_source: false,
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
