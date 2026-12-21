//! Commit a guarded receiver change by ID. Never adopt a name collision.
use super::*;
use bollard::models::ContainerInspectResponse;
use bollard::query_parameters::RenameContainerOptions;

fn verify(
    info: ContainerInspectResponse,
    app: &str,
    id: &str,
    state: &str,
) -> Result<(), AppError> {
    let labels = info.config.and_then(|c| c.labels).unwrap_or_default();
    if id.is_empty()
        || info.id.as_deref() != Some(id)
        || info.name.as_deref() != Some(&format!("/airwaves-{app}"))
        || labels.get("managed-by").map(String::as_str) != Some("airwaves")
        || labels.get("airwaves-app-id").map(String::as_str) != Some(app)
        || info
            .state
            .and_then(|s| s.status)
            .map(|s| s.to_string())
            .as_deref()
            != Some(state)
    {
        return Err(AppError::BadRequest(
            "Receiver changed. Refresh Feeds and review it again.".into(),
        ));
    }
    Ok(())
}

impl DockerAdapter {
    pub(crate) async fn replace_receiver(
        &self,
        app: &CatalogApp,
        previous: Option<&ContainerInfo>,
        save: impl std::future::Future<Output = Result<(), AppError>>,
    ) -> Result<ContainerInfo, AppError> {
        let (app, name, body) = self.prepare_app(app).await?;
        let running = previous.is_none_or(|old| old.state == "running");
        let state = if running { "running" } else { "created" };
        let id = self.swap_receiver(&app.id, previous, body, save).await?;
        Ok(ContainerInfo {
            id,
            name,
            image: app.image,
            status: if running { "Up" } else { "Created" }.into(),
            state: state.into(),
            created: chrono::Utc::now().timestamp(),
            ports: app.ports,
        })
    }

    async fn swap_receiver(
        &self,
        app: &str,
        previous: Option<&ContainerInfo>,
        body: ContainerCreateBody,
        save: impl std::future::Future<Output = Result<(), AppError>>,
    ) -> Result<String, AppError> {
        let name = format!("airwaves-{app}");
        let suffix = uuid::Uuid::new_v4();
        let staged = self
            .client
            .create_container(
                Some(CreateContainerOptions {
                    name: Some(format!("aw-stage-{suffix}")),
                    ..Default::default()
                }),
                body,
            )
            .await?
            .id;
        let mut stopped = false;
        let mut renamed = false;
        let change = async {
            // Image pulls may take minutes. Recheck ownership and state immediately
            // before touching the reviewed container, including paused clients.
            if let Some(old) = previous {
                verify(
                    self.inspect_sender(&old.id).await?,
                    app,
                    &old.id,
                    &old.state,
                )?;
                if old.state == "running" {
                    self.stop_container(&old.id).await?;
                    stopped = true;
                }
                self.client
                    .rename_container(
                        &old.id,
                        RenameContainerOptions {
                            name: format!("aw-previous-{suffix}"),
                        },
                    )
                    .await?;
                renamed = true;
            }
            self.client
                .rename_container(&staged, RenameContainerOptions { name: name.clone() })
                .await?;
            let running = previous.is_none_or(|old| old.state == "running");
            if running {
                self.start_container(&staged).await?;
            }
            verify(
                self.inspect_sender(&staged).await?,
                app,
                &staged,
                if running { "running" } else { "created" },
            )?;
            save.await
        }
        .await;
        if let Err(error) = change {
            self.client
                .remove_container(
                    &staged,
                    Some(RemoveContainerOptions {
                        force: true,
                        ..Default::default()
                    }),
                )
                .await?;
            if let Some(old) = previous {
                if renamed {
                    self.client
                        .rename_container(&old.id, RenameContainerOptions { name })
                        .await?;
                }
                if stopped {
                    self.start_container(&old.id).await?;
                }
            }
            return Err(error);
        }
        if let Some(old) = previous {
            if let Err(e) = self.client.remove_container(&old.id, None).await {
                tracing::warn!("Could not remove previous stopped receiver: {e}");
            }
        }
        Ok(staged)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{
        http::{StatusCode, Uri},
        response::IntoResponse,
        Json, Router,
    };
    use serde_json::json;
    use std::sync::{Arc, Mutex};

    fn inspect(id: &str, state: &str) -> serde_json::Value {
        json!({"Id": id, "Name": "/airwaves-plane-watch", "State": {"Status": state},
            "Config": {"Labels": {"managed-by": "airwaves", "airwaves-app-id": "plane-watch"}}})
    }

    #[test]
    fn rechecks_receiver_id_owner_name_and_state_after_image_pull() {
        let check = |v| {
            verify(
                serde_json::from_value(v).unwrap(),
                "plane-watch",
                "old",
                "running",
            )
        };
        assert!(check(inspect("old", "running")).is_ok());
        assert!(check(inspect("other", "running")).is_err());
        assert!(check(inspect("old", "exited")).is_err());
        for path in [
            "/Name",
            "/Config/Labels/managed-by",
            "/Config/Labels/airwaves-app-id",
        ] {
            let mut v = inspect("old", "running");
            *v.pointer_mut(path).unwrap() = "other".into();
            assert!(check(v).is_err());
        }
    }

    async fn run(previous: Option<&'static str>, conflict: bool, fail_save: bool) -> Vec<String> {
        let calls = Arc::new(Mutex::new(Vec::new()));
        let log = calls.clone();
        let router = Router::new().fallback(move |uri: Uri| {
            let log = log.clone();
            async move {
                let path = uri
                    .path()
                    .rsplit("/containers/")
                    .next()
                    .unwrap()
                    .to_string();
                log.lock().unwrap().push(path.clone());
                match path.as_str() {
                    "create" => (StatusCode::CREATED, Json(json!({"Id":"new","Warnings":[]})))
                        .into_response(),
                    "old/json" => Json(inspect("old", previous.unwrap())).into_response(),
                    "new/rename" if conflict => {
                        (StatusCode::CONFLICT, Json(json!({"message":"Name exists"})))
                            .into_response()
                    }
                    "new/json" => Json(inspect(
                        "new",
                        if previous == Some("exited") {
                            "created"
                        } else {
                            "running"
                        },
                    ))
                    .into_response(),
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
        let old = previous.map(|state| ContainerInfo {
            id: "old".into(),
            name: "airwaves-plane-watch".into(),
            state: state.into(),
            image: "test".into(),
            status: state.into(),
            created: 0,
            ports: vec![],
        });
        let result = docker
            .swap_receiver("plane-watch", old.as_ref(), Default::default(), async {
                calls.lock().unwrap().push("save".into());
                if fail_save {
                    Err(AppError::Internal("disk full".into()))
                } else {
                    Ok(())
                }
            })
            .await;
        server.abort();
        assert_eq!(result.is_err(), conflict || fail_save, "{result:?}");
        let paths = calls.lock().unwrap().clone();
        paths
    }

    #[tokio::test]
    async fn enrollment_conflict_removes_only_our_stage() {
        assert_eq!(
            run(None, true, false).await,
            ["create", "new/rename", "new"]
        );
    }

    #[tokio::test]
    async fn failed_save_restores_the_previous_receiver_and_removes_failed_enrollment() {
        assert_eq!(
            run(Some("running"), false, true).await,
            [
                "create",
                "old/json",
                "old/stop",
                "old/rename",
                "new/rename",
                "new/start",
                "new/json",
                "save",
                "new",
                "old/rename",
                "old/start"
            ]
        );
        assert_eq!(
            run(None, false, true).await,
            [
                "create",
                "new/rename",
                "new/start",
                "new/json",
                "save",
                "new"
            ]
        );
    }

    #[tokio::test]
    async fn paused_update_never_starts_and_removes_previous_only_after_save() {
        assert_eq!(
            run(Some("exited"), false, false).await,
            [
                "create",
                "old/json",
                "old/rename",
                "new/rename",
                "new/json",
                "save",
                "old"
            ]
        );
    }
}
