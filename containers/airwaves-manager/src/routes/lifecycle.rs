//! Inspect sender ownership separately from delivery.
mod sender;
pub(crate) mod station;
use super::*;
use crate::ports::DockerPort;
use axum::extract::Path;
use serde::Deserialize;
use std::sync::LazyLock;
use tokio::time::{sleep, timeout, Duration};

#[derive(Deserialize, Serialize, Copy, Clone, PartialEq, Debug)]
#[serde(rename_all = "snake_case")]
pub enum Action {
    Pause,
    Resume,
    Remove,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Request {
    action: Action,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Apply {
    action: Action,
    revision: String,
}

#[derive(Serialize)]
pub struct Detail {
    route: Route,
    owner_app: Option<String>,
    same_owner: Vec<String>,
    container_state: Option<String>,
}

fn owner(row: &Route) -> Option<&str> {
    match row.adapter {
        "dedicated" => Some(&row.destination),
        "relay" => Some(crate::adsb_networks::RELAY_APP),
        "native" if row.destination == "ultrafeeder" => Some("ultrafeeder"),
        "native" => row.source_app.as_deref(),
        _ => None,
    }
}

fn detail(config: &AirwavesConfig, id: &str) -> Result<Detail, AppError> {
    let mut rows = inventory(config);
    conflicts(&mut rows);
    let idx = rows
        .iter()
        .position(|r| r.id == id)
        .ok_or_else(|| AppError::NotFound("Unknown feed route.".into()))?;
    let route = rows.remove(idx);
    let owner_app = owner(&route).map(str::to_owned);
    let same_owner = rows
        .iter()
        .filter(|r| owner_app.is_some() && owner(r) == owner_app.as_deref())
        .map(|r| r.id.clone())
        .collect();
    Ok(Detail {
        route,
        owner_app,
        same_owner,
        container_state: None,
    })
}

pub async fn inspect(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> Result<Json<Detail>, AppError> {
    let mut result = detail(&state.config.read_config().await?, &id)?;
    if let Some(app) = &result.owner_app {
        let name = format!("airwaves-{app}");
        let mut status = "unknown".to_string();
        for delay in [0, 100, 250] {
            if delay != 0 {
                sleep(Duration::from_millis(delay)).await;
            }
            if let Ok(Ok(rows)) =
                timeout(Duration::from_secs(1), state.docker.list_containers()).await
            {
                status = rows
                    .into_iter()
                    .find(|r| r.name == name)
                    .map(|r| r.state)
                    .unwrap_or_else(|| "missing".into());
                break;
            }
        }
        result.container_state = Some(status);
    }
    Ok(Json(result))
}

#[derive(Serialize)]
pub struct Plan {
    current: Detail,
    action: Action,
    effect: &'static str,
    revision: Option<String>,
}

#[derive(PartialEq)]
pub(crate) struct Output {
    pub app: &'static str,
    pub fields: Env,
}

fn output(config: &AirwavesConfig, row: &Route) -> Output {
    if acars::owns(row) {
        Output {
            app: acars::APP,
            fields: acars::render(config),
        }
    } else {
        Output {
            app: beast::APP,
            fields: Env::from([(beast::FIELD.into(), beast::render(config))]),
        }
    }
}

fn shared(row: &Route) -> bool {
    beast::owns(row) || acars::owns(row)
}

fn plan(
    config: &AirwavesConfig,
    id: &str,
    action: Action,
) -> Result<(Plan, Option<AirwavesConfig>), AppError> {
    let current = detail(config, id)?;
    let mut plan = Plan {
        current,
        action,
        effect: "requires_app_settings",
        revision: None,
    };
    let session = station::owns(&plan.current.route) && action != Action::Remove;
    if shared(&plan.current.route) || session {
        if action != Action::Remove && plan.current.route.enabled == (action == Action::Resume) {
            plan.effect = "unchanged";
            return Ok((plan, None));
        }
        let row = &plan.current.route;
        let next = if session {
            station::edit(config, row, action)?
        } else if acars::owns(row) {
            acars::edit(config, action)?
        } else {
            beast::edit(config, row, action)?
        };
        plan.effect = if session {
            "restart_xng_keep_other_sessions"
        } else if output(config, row) == output(&next, row) {
            "remove_paused_output"
        } else if acars::owns(row) {
            "restart_acarsdec_keep_other_outputs"
        } else {
            "restart_ultrafeeder_keep_mlat_settings"
        };
        static SALT: LazyLock<String> = LazyLock::new(|| uuid::Uuid::new_v4().to_string());
        plan.revision = Some(key(&[
            &SALT,
            id,
            plan.effect,
            &serde_json::to_string(&action)?,
            &serde_json::to_string(&config.apps)?,
            &serde_json::to_string(&plan.current.route)?,
        ]));
        return Ok((plan, Some(next)));
    }
    let Some(slot) = &plan.current.route.saved_id else {
        return Ok((plan, None));
    };
    let enabled = action == Action::Resume;
    if action != Action::Remove && plan.current.route.enabled == enabled {
        plan.effect = "unchanged";
        return Ok((plan, None));
    }
    if enabled && plan.current.route.issues.contains("needs_review") {
        return Err(AppError::BadRequest(
            "Review the saved source and destination before enabling this record.".into(),
        ));
    }
    let mut next = config.clone();
    let rows = next
        .aggregators
        .as_object_mut()
        .ok_or_else(|| AppError::BadRequest("Invalid saved feeds.".into()))?;
    if action == Action::Remove {
        rows.remove(slot);
    } else {
        rows[slot]["enabled"] = enabled.into();
    }
    validate(Some(config), &next)?;
    // Bind the preview to the full stored row (including key rotation),
    // source identities and action without publishing a reusable key digest.
    static NONCE: LazyLock<String> = LazyLock::new(|| uuid::Uuid::new_v4().to_string());
    plan.revision = Some(key(&[
        &NONCE,
        id,
        &serde_json::to_string(&action)?,
        &serde_json::to_string(&config.aggregators[slot])?,
        &serde_json::to_string(&plan.current.route)?,
    ]));
    plan.effect = if action == Action::Remove {
        "remove_saved_record"
    } else {
        "update_saved_record"
    };
    Ok((plan, Some(next)))
}

async fn bind_client(
    docker: &crate::adapters::DockerAdapter,
    config: &AirwavesConfig,
    p: &mut Plan,
) -> Result<Option<String>, AppError> {
    if !matches!(
        p.effect,
        "restart_ultrafeeder_keep_mlat_settings" | "restart_acarsdec_keep_other_outputs"
    ) {
        return Ok(None);
    }
    let client = docker
        .output_snapshot(&output(config, &p.current.route))
        .await?;
    p.current.container_state = Some("running".into());
    p.revision = p.revision.as_ref().map(|rev| key(&[rev, &client]));
    Ok(Some(client))
}

pub async fn preview(
    State(state): State<AppState>,
    Path(id): Path<String>,
    Json(req): Json<Request>,
) -> Result<Json<Plan>, AppError> {
    let config = state.config.read_config().await?;
    let (mut result, _) = plan(&config, &id, req.action)?;
    if sender::supported(&result) {
        sender::prepare(state.docker.as_ref(), &config, &mut result).await?;
    }
    if result.effect == "restart_xng_keep_other_sessions" {
        station::prepare(&state.docker, &mut result).await?;
    }
    bind_client(&state.docker, &config, &mut result).await?;
    Ok(Json(result))
}

async fn commit(
    adapter: &crate::adapters::ConfigAdapter,
    docker: Option<&crate::adapters::DockerAdapter>,
    id: &str,
    req: Apply,
) -> Result<Json<Option<Route>>, AppError> {
    let _edit = EDIT.lock().await;
    let mut config = adapter.edit_config().await?;
    let (mut plan, next) = plan(&config, id, req.action)?;
    if let Some(docker) = docker.filter(|_| sender::supported(&plan)) {
        let snapshot = config.clone();
        drop(config);
        sender::execute(docker, &snapshot, &mut plan, &req.revision).await?;
        return Ok(Json(Some(plan.current.route)));
    }
    let is_shared = shared(&plan.current.route);
    let session = station::owns(&plan.current.route) && req.action != Action::Remove;
    if !plan.current.route.saved_only && !is_shared && !session {
        return Err(AppError::BadRequest(
            "Use the owning app to change this route.".into(),
        ));
    }
    let Some(next) = next else {
        return Ok(Json(Some(plan.current.route)));
    };
    if session {
        let d = docker.ok_or_else(|| AppError::Internal("Docker unavailable.".into()))?;
        let change = station::prepare(d, &mut plan).await?;
        if plan.revision.as_deref() != Some(req.revision.as_str()) {
            return Err(AppError::BadRequest("XNG changed. Preview again.".into()));
        }
        let route = detail(&next, id)?.route;
        config.apps = next.apps;
        station::apply(d, change, config.save_verified()).await?;
        return Ok(Json(Some(route)));
    }
    let client = if let Some(d) = docker {
        bind_client(d, &config, &mut plan).await?
    } else {
        None
    };
    if plan.revision.as_deref() != Some(req.revision.as_str()) {
        return Err(AppError::BadRequest(
            "Settings changed. Preview the route again.".into(),
        ));
    }
    let result = if req.action == Action::Remove {
        None
    } else {
        Some(detail(&next, id)?.route)
    };
    if is_shared {
        let current = output(&config, &plan.current.route);
        let target = output(&next, &plan.current.route);
        config.apps = next.apps;
        if current == target {
            config.save_verified().await?;
        } else if let (Some(d), Some(old)) = (docker, client) {
            d.change_output(&old, &current, &target, config.save_verified())
                .await?;
        } else {
            return Err(AppError::BadRequest(
                "Check the app before applying.".into(),
            ));
        }
    } else {
        config.save_verified_feeds(next.aggregators).await?;
    }
    Ok(Json(result))
}

pub async fn apply(
    State(state): State<AppState>,
    Path(id): Path<String>,
    Json(req): Json<Apply>,
) -> Result<Json<Option<Route>>, AppError> {
    tokio::spawn(async move { commit(&state.config, Some(&state.docker), &id, req).await })
        .await
        .map_err(|_| AppError::Internal("Check the route before retrying.".into()))?
}

#[cfg(test)]
mod tests {
    use super::super::tests::{feed, station};
    use super::*;
    use crate::adapters::ConfigAdapter;
    use serde_json::json;

    fn decoder(host: &str, mode: &str, hub: bool) -> AirwavesConfig {
        let mut c = station();
        c.apps = json!([{"id":"acarsdec","env":{
            "OUTPUT_SERVER":host,"OUTPUT_SERVER_PORT":"5550","OUTPUT_SERVER_MODE":mode,
            "AIRWAVES_FORWARD_TO_ACARSHUB":hub.to_string(),
            "ACARSDEC_COMMAND_EXTRA":"--output=json:udp:host=airwaves-manager,port=5555"
        }}]);
        c
    }

    #[test]
    fn acars_output_round_trip_keeps_manager_stream() {
        for protocol in ["tcp", "udp", "zmq"] {
            let c = decoder("example.test", protocol, false);
            let id = inventory(&c)[0].id.clone();
            let (preview, next) = plan(&c, &id, Action::Pause).unwrap();
            assert_eq!(preview.effect, "restart_acarsdec_keep_other_outputs");
            let paused: AirwavesConfig =
                serde_json::from_slice(&serde_json::to_vec(&next.unwrap()).unwrap()).unwrap();
            assert!(!detail(&paused, &id).unwrap().route.enabled);
            assert!(plan(&paused, &id, Action::Pause).unwrap().1.is_none());
            let mut env = recorded_app_env(&paused, "acarsdec");
            acars::filter_runtime(&mut env);
            assert_eq!(env["OUTPUT_SERVER"], "");
            assert_eq!(env["OUTPUT_SERVER_MODE"], "");
            assert_eq!(env["OUTPUT_SERVER_PORT"], "");
            assert_eq!(
                env["ACARSDEC_COMMAND_EXTRA"],
                c.apps[0]["env"]["ACARSDEC_COMMAND_EXTRA"]
            );
            let restored = plan(&paused, &id, Action::Resume).unwrap().1.unwrap();
            assert_eq!(restored.apps, c.apps);
            let (remove, removed) = plan(&paused, &id, Action::Remove).unwrap();
            assert_eq!(remove.effect, "remove_paused_output");
            assert!(inventory(&removed.unwrap()).is_empty());
        }
    }

    #[test]
    fn hub_resume_checks_installation_and_custom_resume_checks_duplicates() {
        let mut c = decoder("airwaves-acarshub", "udp", true);
        c.apps
            .as_array_mut()
            .unwrap()
            .push(json!({"id":"acarshub"}));
        let id = inventory(&c)[0].id.clone();
        let mut paused = plan(&c, &id, Action::Pause).unwrap().1.unwrap();
        assert_eq!(
            acars::render(&paused)["AIRWAVES_FORWARD_TO_ACARSHUB"],
            "false"
        );
        assert!(plan(&paused, &id, Action::Resume).is_ok());
        paused.apps.as_array_mut().unwrap().pop();
        assert!(plan(&paused, &id, Action::Resume).is_err());
        let c = decoder("feed.airframes.io", "udp", false);
        let mut paused = plan(&c, &id, Action::Pause).unwrap().1.unwrap();
        let mut custom = feed("copy", "acarsdec", "feed.airframes.io");
        custom["protocol"] = "udp".into();
        custom["port"] = 5550.into();
        paused.aggregators = json!({"copy":custom});
        assert!(plan(&paused, &id, Action::Resume).is_err());
    }

    #[test]
    fn all_beast_connectors_belong_to_the_relay_even_for_remote_inputs() {
        let mut c = station();
        c.apps = json!([
          {"id":"ultrafeeder","env":{"ULTRAFEEDER_CONFIG":"adsb,remote,30005,beast_in;adsb,feed.airplanes.live,30004,beast_out"}},
          {"id":"plane-watch","env":{"BEASTHOST":"airwaves-ultrafeeder","API_KEY":"private-key"}}
        ]);
        for row in inventory(&c) {
            let (p, next) = plan(&c, &row.id, Action::Pause).unwrap();
            assert_eq!(next.is_some() && p.revision.is_some(), beast::owns(&row));
            let dedicated = row.adapter == "dedicated";
            assert_eq!(
                p.current.owner_app.as_deref(),
                Some(if dedicated {
                    "plane-watch"
                } else {
                    "ultrafeeder"
                })
            );
            assert_eq!(p.current.same_owner.len(), usize::from(!dedicated));
            assert!(!serde_json::to_string(&p).unwrap().contains("private-key"));
        }
    }

    #[test]
    fn resume_revalidates_the_graph_and_pause_can_repair_it() {
        let mut c = station();
        c.aggregators = json!({"one":feed("one","readsb","feed.airplanes.live"),"two":feed("two","readsb","feed.airplanes.live")});
        let id = inventory(&c)[0].id.clone();
        let paused = plan(&c, &id, Action::Pause).unwrap().1.unwrap();
        assert!(plan(&paused, &id, Action::Resume).is_err());
        assert!(plan(&paused, &id, Action::Pause).unwrap().1.is_none());
    }

    #[tokio::test]
    async fn saved_edits_survive_reload_and_reject_stale_or_wrong_actions() {
        let mut c = station();
        c.aggregators = json!({"slot":feed("one","readsb","feed.airplanes.live")});
        c.aggregators["slot"]["extra"] = true.into();
        let id = inventory(&c)[0].id.clone();
        let path = std::env::temp_dir().join(format!("aw-{}.json", uuid::Uuid::new_v4()));
        let adapter = ConfigAdapter::new(path.to_str().unwrap());
        let p = plan(&c, &id, Action::Pause).unwrap().0;
        assert!(!serde_json::to_string(&p)
            .unwrap()
            .contains("test-private-key"));
        c.aggregators["slot"]["api_key"] = "replacement".into();
        std::fs::write(&path, serde_json::to_vec(&c).unwrap()).unwrap();
        assert!(commit(
            &adapter,
            None,
            &id,
            Apply {
                action: Action::Pause,
                revision: p.revision.unwrap()
            }
        )
        .await
        .is_err());
        for action in [Action::Pause, Action::Resume, Action::Remove] {
            let revision = plan(&c, &id, action).unwrap().0.revision.unwrap();
            if action == Action::Pause {
                assert!(commit(
                    &adapter,
                    None,
                    &id,
                    Apply {
                        action: Action::Remove,
                        revision: revision.clone()
                    }
                )
                .await
                .is_err());
            }
            let Json(result) = commit(&adapter, None, &id, Apply { action, revision })
                .await
                .unwrap();
            c = adapter.read_config().await.unwrap();
            if action == Action::Remove {
                assert!(result.is_none() && inventory(&c).is_empty());
            } else {
                assert_eq!(result.unwrap().enabled, action == Action::Resume);
                assert_eq!(c.aggregators["slot"]["enabled"], action == Action::Resume);
                assert_eq!(c.aggregators["slot"]["api_key"], "replacement");
                assert_eq!(c.aggregators["slot"]["extra"], true);
            }
        }
        std::fs::remove_file(path).unwrap();
    }
}
