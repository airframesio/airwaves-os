use super::*;
use crate::adapters::DockerAdapter;
use bollard::models::{ContainerInspectResponse, RestartPolicyNameEnum};

pub(super) trait Runtime {
    async fn inspect(&self, name: &str) -> Result<ContainerInspectResponse, AppError>;
    async fn start(&self, id: &str) -> Result<(), AppError>;
    async fn stop(&self, id: &str) -> Result<(), AppError>;
}

impl Runtime for DockerAdapter {
    async fn inspect(&self, name: &str) -> Result<ContainerInspectResponse, AppError> {
        self.inspect_sender(name).await
    }
    async fn start(&self, id: &str) -> Result<(), AppError> {
        self.start_container(id).await
    }
    async fn stop(&self, id: &str) -> Result<(), AppError> {
        self.stop_container(id).await
    }
}

pub(super) fn supported(p: &Plan) -> bool {
    p.current.route.adapter == "dedicated"
        && crate::adsb_networks::is_client_app(&p.current.route.destination)
        && p.current.same_owner.is_empty()
        && p.action != Action::Remove
}

pub(super) struct Sender {
    id: String,
    generation: String,
    status: String,
    running: bool,
}

fn invalid() -> AppError {
    AppError::BadRequest("Check the dedicated feeder in My Apps before changing it.".into())
}

fn identify(
    info: ContainerInspectResponse,
    app: &str,
    env: &Env,
    resume: bool,
) -> Result<Sender, AppError> {
    let cfg = info.config.ok_or_else(invalid)?;
    let labels = cfg.labels.ok_or_else(invalid)?;
    if info.name != Some(format!("/airwaves-{app}"))
        || value(&labels, "managed-by") != "airwaves"
        || value(&labels, "airwaves-app-id") != app
        || info
            .host_config
            .and_then(|h| h.restart_policy)
            .ok_or_else(invalid)?
            .name
            != Some(RestartPolicyNameEnum::UNLESS_STOPPED)
    {
        return Err(invalid());
    }
    if resume {
        let runtime = cfg.env.unwrap_or_default();
        // A value the client made for itself and the manager recorded later
        // was blank when this container was made.
        let learned_since = |k: &str| {
            crate::adsb_networks::learned_setting(app) == Some(k)
                && !runtime.iter().any(|e| e.strip_prefix(&format!("{k}=")).is_some_and(|v| !v.is_empty()))
        };
        if env.is_empty()
            || env.iter().any(|(k, v)| {
                !crate::sdr::is_internal_sdr_env_key(k)
                    && !learned_since(k)
                    && !runtime.contains(&format!("{k}={v}"))
            })
        {
            return Err(invalid());
        }
    }
    let state = info.state.ok_or_else(invalid)?;
    let status = state.status.ok_or_else(invalid)?.to_string();
    let running = match status.as_str() {
        "running" => true,
        "created" | "exited" => false,
        _ => return Err(invalid()),
    };
    Ok(Sender {
        id: info.id.filter(|s| !s.is_empty()).ok_or_else(invalid)?,
        status,
        generation: format!("{:?}/{:?}", state.started_at, state.finished_at),
        running,
    })
}

async fn read(
    docker: &impl Runtime,
    app: &str,
    env: &Env,
    resume: bool,
) -> Result<Sender, AppError> {
    let name = format!("airwaves-{app}");
    for delay in [0, 100, 250] {
        if delay > 0 {
            sleep(Duration::from_millis(delay)).await;
        }
        if let Ok(Ok(info)) = timeout(Duration::from_secs(1), docker.inspect(&name)).await {
            return identify(info, app, env, resume);
        }
    }
    Err(invalid())
}

fn expected(config: &AirwavesConfig, app: &str, resume: bool) -> Result<Env, AppError> {
    let mut client = CatalogApp {
        id: app.to_owned(),
        name: app.to_owned(),
        category: "feeder".into(),
        env: recorded_app_env(config, app),
        ..Default::default()
    };
    if resume {
        crate::location::check_mlat_install(&client, config)?;
    }
    crate::location::fill_position(&mut client, config);
    Ok(client.env)
}

pub(super) async fn prepare(
    docker: &impl Runtime,
    config: &AirwavesConfig,
    p: &mut Plan,
) -> Result<Sender, AppError> {
    let app = &p.current.route.destination;
    let resume = p.action == Action::Resume;
    let env = expected(config, app, resume)?;
    if resume && !p.current.route.issues.is_empty() {
        return Err(invalid());
    }
    let sender = read(docker, app, &env, resume).await?;
    p.current.container_state = Some(sender.status.clone());
    if sender.running == resume {
        p.effect = "unchanged";
        return Ok(sender);
    }
    p.effect = if resume {
        "resume_client_including_configured_mlat"
    } else {
        "pause_client_including_mlat"
    };
    static NONCE: LazyLock<String> = LazyLock::new(|| uuid::Uuid::new_v4().to_string());
    p.revision = Some(key(&[
        &NONCE,
        &sender.id,
        &sender.generation,
        p.effect,
        &serde_json::to_string(&p.current.route)?,
        &serde_json::to_string(&config.apps)?,
        &serde_json::to_string(&config.station)?,
    ]));
    Ok(sender)
}

pub(super) async fn execute(
    docker: &impl Runtime,
    config: &AirwavesConfig,
    p: &mut Plan,
    revision: &str,
) -> Result<(), AppError> {
    let prior = prepare(docker, config, p).await?;
    let resume = p.action == Action::Resume;
    if prior.running == resume {
        return Ok(());
    }
    if p.revision.as_deref() != Some(revision) {
        return Err(AppError::BadRequest(
            "Feeder changed. Preview it again.".into(),
        ));
    }
    // Address the inspected container ID, never a replacement with the same name.
    let command = async {
        if resume {
            docker.start(&prior.id).await
        } else {
            docker.stop(&prior.id).await
        }
    };
    let _ = timeout(Duration::from_secs(14), command).await;
    let app = &p.current.route.destination;
    let env = expected(config, app, resume)?;
    if read(docker, app, &env, resume)
        .await
        .is_ok_and(|now| now.id == prior.id && now.running == resume)
    {
        return Ok(());
    }
    // A failed pause must never restart a sender against the user's intent.
    if resume {
        let _ = timeout(Duration::from_secs(14), docker.stop(&prior.id)).await;
    }
    Err(AppError::Internal(
        "Could not verify the feeder change. Check the client in My Apps.".into(),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::routes::tests::station;
    use serde_json::json;
    use std::cell::{Cell, RefCell};

    #[derive(Default)]
    struct Fake {
        running: Cell<bool>,
        replaced: Cell<bool>,
        fail: Cell<bool>,
        calls: RefCell<Vec<bool>>,
    }
    impl Runtime for Fake {
        async fn inspect(&self, name: &str) -> Result<ContainerInspectResponse, AppError> {
            assert_eq!(name, "airwaves-plane-watch");
            Ok(serde_json::from_value(json!({
                "Id":if self.replaced.get() {"other"} else {"client"},
                "Name":"/airwaves-plane-watch",
                "Config":{"Labels":{"managed-by":"airwaves","airwaves-app-id":"plane-watch"},
                    "Env":["BEASTHOST=airwaves-readsb","API_KEY=secret"]},
                "HostConfig":{"RestartPolicy":{"Name":"unless-stopped"}},
                "State":{"Status":if self.running.get() {"running"}else{"exited"}}
            }))
            .unwrap())
        }
        async fn start(&self, id: &str) -> Result<(), AppError> {
            assert_eq!(id, "client");
            self.calls.borrow_mut().push(true);
            self.running.set(!self.fail.get());
            Ok(())
        }
        async fn stop(&self, id: &str) -> Result<(), AppError> {
            assert_eq!(id, "client");
            self.calls.borrow_mut().push(false);
            self.running.set(false);
            Ok(())
        }
    }

    fn fixture() -> (AirwavesConfig, String) {
        let mut c = station();
        c.apps = json!([{"id":"readsb"},{"id":"plane-watch","env":{"BEASTHOST":"airwaves-readsb","API_KEY":"secret"}}]);
        let id = inventory(&c)[0].id.clone();
        (c, id)
    }

    #[tokio::test]
    async fn staged_location_update_is_still_stopped() {
        let (c, _) = fixture();
        let mut info = Fake::default()
            .inspect("airwaves-plane-watch")
            .await
            .unwrap();
        info.state.as_mut().unwrap().status =
            Some(bollard::models::ContainerStateStatusEnum::CREATED);
        let sender = identify(
            info,
            "plane-watch",
            &expected(&c, "plane-watch", true).unwrap(),
            true,
        )
        .unwrap();
        assert!(!sender.running);
        assert_eq!(sender.status, "created");
    }

    #[test]
    fn a_key_the_client_made_later_does_not_block_resume() {
        let info = |env: &[&str]| -> ContainerInspectResponse {
            serde_json::from_value(json!({
                "Id":"client",
                "Name":"/airwaves-airnav-radar",
                "Config":{"Labels":{"managed-by":"airwaves","airwaves-app-id":"airnav-radar"},"Env":env},
                "HostConfig":{"RestartPolicy":{"Name":"unless-stopped"}},
                "State":{"Status":"exited"}
            }))
            .unwrap()
        };
        let env: Env = [("BEASTHOST", "airwaves-readsb"), ("SHARING_KEY", "0123456789abcdef")]
            .into_iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect();
        let made_blank = info(&["BEASTHOST=airwaves-readsb", "SHARING_KEY="]);
        assert!(identify(made_blank, "airnav-radar", &env, true).is_ok());
        let other_key = info(&["BEASTHOST=airwaves-readsb", "SHARING_KEY=fedcba9876543210"]);
        assert!(identify(other_key, "airnav-radar", &env, true).is_err());
    }

    #[tokio::test]
    async fn inherited_position_matches_installation_and_respects_privacy() {
        let (mut c, _) = fixture();
        c.station.latitude = 47.4502;
        c.station.longitude = -122.3088;
        c.station.altitude_m = 130;
        let mut info = Fake::default()
            .inspect("airwaves-plane-watch")
            .await
            .unwrap();
        info.config.as_mut().unwrap().env.as_mut().unwrap().extend([
            "LAT=47.450200".into(),
            "LONG=-122.308800".into(),
            "ALT=130m".into(),
        ]);
        for k in ["LAT", "LONG", "ALT"] {
            c.apps[1]["env"][k] = "".into();
        }
        let env = expected(&c, "plane-watch", true).unwrap();
        assert!(identify(info.clone(), "plane-watch", &env, true).is_ok());
        c.station.sharing.feeders = crate::domain::ShareLevel::Approximate;
        let approx = expected(&c, "plane-watch", true).unwrap();
        assert_eq!(approx["ALT"], "");
        assert!(identify(info, "plane-watch", &approx, true).is_err());
        c.apps[1]["env"]["ENABLE_MLAT"] = "true".into();
        assert!(expected(&c, "plane-watch", true).is_err());
        assert!(expected(&c, "plane-watch", false).is_ok());
    }

    #[tokio::test]
    async fn changes_only_the_client_and_repeats_do_nothing() {
        let (c, id) = fixture();
        let d = Fake::default();
        for action in [Action::Resume, Action::Pause] {
            let mut p = plan(&c, &id, action).unwrap().0;
            assert!(supported(&p));
            prepare(&d, &c, &mut p).await.unwrap();
            let rev = p.revision.unwrap();
            for _ in 0..2 {
                execute(&d, &c, &mut plan(&c, &id, action).unwrap().0, &rev)
                    .await
                    .unwrap();
            }
        }
        assert_eq!(*d.calls.borrow(), [true, false]);
        assert!(!supported(&plan(&c, &id, Action::Remove).unwrap().0));
    }

    #[tokio::test]
    async fn rejects_replacements_and_compensates_unverified_resume() {
        let (mut c, id) = fixture();
        let d = Fake::default();
        let mut p = plan(&c, &id, Action::Resume).unwrap().0;
        prepare(&d, &c, &mut p).await.unwrap();
        let rev = p.revision.clone().unwrap();
        d.replaced.set(true);
        assert!(execute(&d, &c, &mut p, &rev).await.is_err());
        assert!(d.calls.borrow().is_empty());
        d.replaced.set(false);
        d.fail.set(true);
        assert!(execute(&d, &c, &mut p, &rev).await.is_err());
        assert_eq!(*d.calls.borrow(), [true, false]);
        c.apps[1]["env"]["API_KEY"] = "changed".into();
        assert!(prepare(&d, &c, &mut p).await.is_err());
    }
}
