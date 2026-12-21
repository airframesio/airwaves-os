//! Replace a managed output owner without pulling a different image.
//! Retain the original stopped container until both readbacks pass.
use super::*;
use crate::routes::lifecycle::Output;
use bollard::models::{ContainerInspectResponse, RestartPolicyNameEnum};
use bollard::query_parameters::RenameContainerOptions;
use tokio::time::{sleep, timeout, Duration};

fn stale() -> AppError {
    AppError::BadRequest(
        "The app changed or is not running with the recorded settings. Check My Apps.".into(),
    )
}

fn body(
    info: ContainerInspectResponse,
    expected: &Output,
    next: &Output,
) -> Result<ContainerCreateBody, AppError> {
    let cfg = info.config.ok_or_else(stale)?;
    let labels = cfg.labels.as_ref().ok_or_else(stale)?;
    let mut host = info.host_config.ok_or_else(stale)?;
    if labels.get("managed-by").map(String::as_str) != Some("airwaves")
        || labels.get("airwaves-app-id").map(String::as_str) != Some(expected.app)
        || info.name.as_deref() != Some(&format!("/airwaves-{}", expected.app))
        || info
            .state
            .and_then(|s| s.status)
            .map(|s| s.to_string())
            .as_deref()
            != Some("running")
        || host.network_mode.as_deref() != Some(APPS_NETWORK)
        || host.restart_policy.as_ref().and_then(|p| p.name.as_ref())
            != Some(&RestartPolicyNameEnum::UNLESS_STOPPED)
        || info
            .network_settings
            .and_then(|s| s.networks)
            .is_some_and(|n| n.len() > 1)
    {
        return Err(stale());
    }
    // Reuse Docker-created volumes too, including image-declared volumes.
    for m in info.mounts.unwrap_or_default() {
        if m.typ.as_deref() == Some("volume") {
            let dest = m.destination.ok_or_else(stale)?;
            let binds = host.binds.get_or_insert_default();
            if !binds.iter().any(|b| b.split(':').nth(1) == Some(&dest)) {
                if host.mounts.as_ref().is_some_and(|ms| !ms.is_empty()) {
                    return Err(stale());
                }
                let mode = if m.rw == Some(true) { "rw" } else { "ro" };
                binds.push(format!("{}:{dest}:{mode}", m.name.ok_or_else(stale)?));
            }
        }
    }
    let mut result: ContainerCreateBody = serde_json::from_value(serde_json::to_value(cfg)?)?;
    if expected.app != next.app
        || expected.fields.is_empty()
        || expected.fields.len() != next.fields.len()
    {
        return Err(stale());
    }
    let mut remaining = expected.fields.clone();
    for item in result.env.as_mut().ok_or_else(stale)? {
        if let Some((k, old)) = item.split_once('=') {
            if expected.fields.contains_key(k) {
                if remaining.remove(k).as_deref() != Some(old) {
                    return Err(stale());
                }
                let replacement = next.fields.get(k).ok_or_else(stale)?;
                *item = format!("{k}={replacement}");
            }
        }
    }
    if !remaining.is_empty() {
        return Err(stale());
    }
    result.host_config = Some(host);
    Ok(result)
}

impl DockerAdapter {
    pub(crate) async fn output_snapshot(&self, expected: &Output) -> Result<String, AppError> {
        let info = timeout(
            Duration::from_secs(3),
            self.inspect_sender(&format!("airwaves-{}", expected.app)),
        )
        .await
        .map_err(|_| stale())??;
        let id = info.id.clone().ok_or_else(stale)?;
        body(info, expected, expected)?;
        Ok(id)
    }

    pub(crate) async fn change_output(
        &self,
        old: &str,
        expected: &Output,
        next: &Output,
        save: impl std::future::Future<Output = Result<(), AppError>>,
    ) -> Result<(), AppError> {
        let info = self.inspect_sender(old).await?;
        let image = info.image.clone().ok_or_else(stale)?;
        let spec = body(info, expected, next)?;
        let suffix = uuid::Uuid::new_v4();
        let staged = self
            .client
            .create_container(
                Some(CreateContainerOptions {
                    name: Some(format!("aw-stage-{suffix}")),
                    ..Default::default()
                }),
                spec,
            )
            .await?
            .id;
        let mut stopped = false;
        let mut renamed = false;
        let change = async {
            if self.inspect_sender(&staged).await?.image.as_deref() != Some(&image) {
                return Err(stale());
            }
            self.stop_container(old).await?;
            stopped = true;
            self.client
                .rename_container(
                    old,
                    RenameContainerOptions {
                        name: format!("aw-previous-{suffix}"),
                    },
                )
                .await?;
            renamed = true;
            self.client
                .rename_container(
                    &staged,
                    RenameContainerOptions {
                        name: format!("airwaves-{}", expected.app),
                    },
                )
                .await?;
            self.start_container(&staged).await?;
            for delay in [100, 300, 900] {
                sleep(Duration::from_millis(delay)).await;
                if self
                    .output_snapshot(next)
                    .await
                    .is_ok_and(|id| id == staged)
                {
                    return save.await;
                }
            }
            Err(stale())
        }
        .await;
        if let Err(error) = change {
            let cleanup = self
                .client
                .remove_container(
                    &staged,
                    Some(RemoveContainerOptions {
                        force: true,
                        ..Default::default()
                    }),
                )
                .await;
            if renamed {
                self.client
                    .rename_container(
                        old,
                        RenameContainerOptions {
                            name: format!("airwaves-{}", expected.app),
                        },
                    )
                    .await?;
            }
            if stopped {
                self.start_container(old).await?;
            }
            cleanup?;
            return Err(error);
        }
        if self.client.remove_container(old, None).await.is_err() {
            tracing::warn!("Previous stopped output owner needs cleanup");
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{
        body::Bytes,
        http::{StatusCode, Uri},
        response::IntoResponse,
        Json, Router,
    };
    use serde_json::json;
    use std::sync::{Arc, Mutex};

    fn ultra(s: &str) -> Output {
        Output {
            app: "ultrafeeder",
            fields: HashMap::from([("ULTRAFEEDER_CONFIG".into(), s.into())]),
        }
    }

    fn inspect(id: &str, setting: &str) -> serde_json::Value {
        json!({"Name":"/airwaves-ultrafeeder","Id":id,"Image":"sha256:test",
        "State":{"Status":"running"},
        "Config":{"Image":"example:1","Env":[format!("ULTRAFEEDER_CONFIG={setting}"),"TZ=UTC"],
            "Labels":{"managed-by":"airwaves","airwaves-app-id":"ultrafeeder"}},
        "HostConfig":{"NetworkMode":"airwaves-apps","RestartPolicy":{"Name":"unless-stopped"}}})
    }

    #[test]
    fn decoder_swap_requires_each_field_once_and_keeps_extra_outputs() {
        let mut info = inspect("decoder", "unused");
        info["Name"] = "/airwaves-acarsdec".into();
        info["Config"]["Labels"]["airwaves-app-id"] = "acarsdec".into();
        info["Config"]["Env"] = json!([
            "OUTPUT_SERVER=rx",
            "OUTPUT_SERVER_MODE=udp",
            "OUTPUT_SERVER_PORT=5550",
            "ACARSDEC_COMMAND_EXTRA=--output=json:udp:host=manager"
        ]);
        let before = Output {
            app: "acarsdec",
            fields: HashMap::from([
                ("OUTPUT_SERVER".into(), "rx".into()),
                ("OUTPUT_SERVER_MODE".into(), "udp".into()),
                ("OUTPUT_SERVER_PORT".into(), "5550".into()),
            ]),
        };
        let after = Output {
            app: "acarsdec",
            fields: before
                .fields
                .keys()
                .map(|k| (k.clone(), String::new()))
                .collect(),
        };
        let swap = |v| body(serde_json::from_value(v).unwrap(), &before, &after);
        let env = swap(info.clone()).unwrap().env.unwrap();
        assert_eq!(
            env,
            [
                "OUTPUT_SERVER=",
                "OUTPUT_SERVER_MODE=",
                "OUTPUT_SERVER_PORT=",
                "ACARSDEC_COMMAND_EXTRA=--output=json:udp:host=manager"
            ]
        );
        info["Config"]["Env"][1] = "OUTPUT_SERVER_PORT=5550".into();
        assert!(swap(info).is_err());
    }

    #[test]
    fn rejects_drift_and_unmanaged_containers() {
        let mut v = inspect("old", "previous");
        assert!(body(
            serde_json::from_value(v.clone()).unwrap(),
            &ultra("different"),
            &ultra("next")
        )
        .is_err());
        v["Config"]["Labels"]["managed-by"] = "other".into();
        assert!(body(
            serde_json::from_value(v).unwrap(),
            &ultra("previous"),
            &ultra("next")
        )
        .is_err());
    }

    #[tokio::test]
    async fn failed_config_commit_restores_previous_container() {
        let calls = Arc::new(Mutex::new(Vec::new()));
        let log = calls.clone();
        let router = Router::new().fallback(move |uri: Uri, bytes: Bytes| {
            let log = log.clone();
            async move {
                let path = uri.path().split("/containers/").last().unwrap().to_string();
                log.lock().unwrap().push(path.clone());
                match path.as_str() {
                    "old/json" => Json(inspect("old", "previous")).into_response(),
                    "create" => {
                        let cfg: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
                        assert_eq!(cfg["Env"], json!(["ULTRAFEEDER_CONFIG=next", "TZ=UTC"]));
                        (StatusCode::CREATED, Json(json!({"Id":"new","Warnings":[]})))
                            .into_response()
                    }
                    "new/json" | "airwaves-ultrafeeder/json" => {
                        Json(inspect("new", "next")).into_response()
                    }
                    _ => StatusCode::NO_CONTENT.into_response(),
                }
            }
        });
        let socket = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = socket.local_addr().unwrap();
        let server = tokio::spawn(async move { axum::serve(socket, router).await.unwrap() });
        let docker = DockerAdapter {
            client: Docker::connect_with_http(
                &format!("http://{addr}"),
                3,
                bollard::API_DEFAULT_VERSION,
            )
            .unwrap(),
        };
        let result = docker
            .change_output("old", &ultra("previous"), &ultra("next"), async {
                Err(AppError::Internal("save failed".into()))
            })
            .await;
        server.abort();
        assert!(
            matches!(result,Err(AppError::Internal(ref m)) if m=="save failed"),
            "{result:?}"
        );
        assert_eq!(
            *calls.lock().unwrap(),
            [
                "old/json",
                "create",
                "new/json",
                "old/stop",
                "old/rename",
                "new/rename",
                "new/start",
                "airwaves-ultrafeeder/json",
                "new",
                "old/rename",
                "old/start"
            ]
        );
    }
}
