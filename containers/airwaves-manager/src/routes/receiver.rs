//! Optimistic concurrency for dedicated receiver enrollment and MLAT.
use crate::{
    domain::{AirwavesConfig, ContainerInfo},
    handlers::apps::recorded_app_ids,
    ports::DockerPort,
    AppError, AppState,
};
use std::sync::LazyLock;

// Like route apply, keep the lock, Docker swap, save and any rollback alive
// when the caller closes its HTTP connection partway through a guarded edit.
pub(crate) async fn finish<T: Send + 'static>(
    guarded: bool,
    write: impl std::future::Future<Output = Result<T, AppError>> + Send + 'static,
) -> Result<T, AppError> {
    if !guarded {
        return write.await;
    }
    tokio::spawn(write)
        .await
        .map_err(|_| AppError::Internal("Check the receiver in My Apps before retrying.".into()))?
}

pub(crate) async fn find(state: &AppState, id: &str) -> Result<Option<ContainerInfo>, AppError> {
    let name = format!("airwaves-{id}");
    Ok(state
        .docker
        .list_containers()
        .await?
        .into_iter()
        .find(|c| c.name.trim_start_matches('/') == name))
}

pub(crate) fn revision(
    config: &AirwavesConfig,
    id: &str,
    client: Option<&ContainerInfo>,
) -> Result<String, AppError> {
    static SALT: LazyLock<String> = LazyLock::new(|| uuid::Uuid::new_v4().to_string());
    Ok(super::key(&[
        &SALT,
        &config.device.id,
        id,
        client.map_or("", |c| &c.id),
        client.map_or("missing", |c| &c.state),
        &serde_json::to_string(&config.apps)?,
        &serde_json::to_string(&config.station)?,
    ]))
}

pub(crate) fn check(
    config: &AirwavesConfig,
    id: &str,
    client: Option<&ContainerInfo>,
    expected: &str,
    install: bool,
) -> Result<(), AppError> {
    let count = recorded_app_ids(config)
        .iter()
        .filter(|a| a.as_str() == id)
        .count();
    let valid = if install {
        count == 0 && client.is_none()
    } else {
        count == 1
            && client.is_some_and(|c| {
                !c.id.is_empty() && matches!(c.state.as_str(), "created" | "exited" | "running")
            })
    };
    if !matches!(id, "plane-watch" | "airplanes-live")
        || !valid
        || revision(config, id, client)? != expected
    {
        return Err(AppError::BadRequest(
            "Receiver changed. Refresh Feeds and review it again.".into(),
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::routes::tests::station;
    use serde_json::json;

    fn client(id: &str, state: &str) -> ContainerInfo {
        ContainerInfo {
            id: id.into(),
            state: state.into(),
            name: "airwaves-plane-watch".into(),
            image: "test".into(),
            status: state.into(),
            created: 0,
            ports: vec![],
        }
    }

    #[tokio::test]
    async fn disconnected_request_still_finishes_guarded_write() {
        use tokio::sync::oneshot;
        let (started, begin) = oneshot::channel();
        let (resume, wait) = oneshot::channel();
        let (saved, done) = oneshot::channel();
        let request = tokio::spawn(finish(true, async move {
            let _edit = super::super::EDIT.lock().await;
            started.send(()).unwrap();
            wait.await.unwrap();
            saved.send(()).unwrap();
            Ok(())
        }));
        begin.await.unwrap();
        request.abort();
        assert!(request.await.is_err());
        resume.send(()).unwrap();
        done.await.unwrap();
    }

    #[test]
    fn same_state_replacement_is_stale() {
        for id in ["plane-watch", "airplanes-live"] {
            let mut c = station();
            c.apps = json!([{"id":id}]);
            for state in ["running", "created", "exited"] {
                let previous = client("original", state);
                let rev = revision(&c, id, Some(&previous)).unwrap();
                assert!(check(&c, id, Some(&previous), &rev, false).is_ok());
                assert!(check(&c, id, Some(&client("other", state)), &rev, false).is_err());
                let unknown = client("", state);
                let rev = revision(&c, id, Some(&unknown)).unwrap();
                assert!(check(&c, id, Some(&unknown), &rev, false).is_err());
            }
        }
    }

    #[test]
    fn guard_enrollment_and_settings() {
        let mut c = station();
        let id = "plane-watch";
        c.apps = json!([]);
        let initial = revision(&c, id, None).unwrap();
        assert!(check(&c, id, None, &initial, true).is_ok());
        assert!(check(&c, id, Some(&client("abc", "exited")), &initial, true).is_err());
        assert!(check(&c, "airplanes-live", None, &initial, true).is_err());
        c.apps = json!([{"id":id,"env":{"API_KEY":"secret"}}]);
        assert!(check(&c, id, None, &initial, true).is_err());
        let stopped = client("abc", "exited");
        let paused = Some(&stopped);
        let rev = revision(&c, id, paused).unwrap();
        assert!(check(&c, id, paused, &rev, false).is_ok());
        assert!(check(&c, id, Some(&client("abc", "running")), &rev, false).is_err());
        c.station.altitude_m += 1;
        assert!(check(&c, id, paused, &rev, false).is_err());
        c.station.altitude_m -= 1;
        c.apps[0]["env"]["API_KEY"] = json!("other");
        assert!(check(&c, id, paused, &rev, false).is_err());
    }
}
