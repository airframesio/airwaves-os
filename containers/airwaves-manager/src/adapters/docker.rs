mod output;
mod exec;
mod receiver;
use bollard::container::LogOutput;
use bollard::models::{ContainerCreateBody, NetworkConnectRequest, NetworkCreateRequest};
use bollard::query_parameters::{
    CreateContainerOptions, CreateImageOptions, EventsOptions, ListContainersOptions, LogsOptions,
    RemoveContainerOptions, RestartContainerOptions, StartContainerOptions, StatsOptions,
    StopContainerOptions,
};
use bollard::Docker;
use futures::StreamExt;
use std::collections::{HashMap, HashSet};
use std::pin::Pin;

use crate::domain::*;
use crate::error::AppError;
use crate::ports::DockerPort;

pub struct DockerAdapter {
    client: Docker,
}

fn runtime_env_for_app(app: &CatalogApp) -> HashMap<String, String> {
    let mut env = app.env.clone();
    if app.id == crate::xng::APP_ID {
        env.remove(crate::xng::PAUSED);
    }

    // The sdr-enthusiasts acarsdec image supports native RTL-SDR selection via
    // RTL_SERIAL. With KerberosSDR-style multi-tuner devices, SoapySDR can open
    // the selected exact USB node, but it logs alarming probe errors for the
    // intentionally hidden sibling tuners. Use the native path for RTL serials
    // and grant full USB bus access; the serial still pins the intended tuner.
    if app.id == "acarsdec" {
        normalize_acarsdec_gain(&mut env);

        if let Some(soapy) = env.get("SOAPYSDR").cloned() {
            let driver =
                crate::sdr::driver_from_sdr_value(&soapy).unwrap_or_else(|| "rtlsdr".to_string());
            if driver.eq_ignore_ascii_case("rtlsdr") {
                if let Some(serial) = crate::sdr::serial_from_sdr_value(&soapy) {
                    env.remove("SOAPYSDR");
                    env.insert("RTL_SERIAL".to_string(), serial);
                    env.insert(
                        crate::sdr::SDR_USB_ACCESS_ENV_KEY.to_string(),
                        "full-bus".to_string(),
                    );
                }
            }
        }
    }

    if app.id == "dumphfdl" {
        dumphfdl_env(&mut env);
    }

    // airspy_adsb reads the serial as a number, hex only with 0x in front.
    if app.id == "airspy-adsb" {
        if let Some(serial) = env.get_mut("AIRSPY_ADSB_SERIAL") {
            let hex = crate::sdr::driver_serial(serial);
            if !hex.is_empty() && !hex.to_ascii_lowercase().starts_with("0x") {
                *serial = format!("0x{hex}");
            }
        }
    }

    if app.id == crate::routes::acars::APP {
        crate::routes::acars::filter_runtime(&mut env);
    }
    if app.id == "ultrafeeder" {
        crate::routes::beast::filter_runtime(&mut env);
    }

    // auto_rx reads its settings from station.cfg; its passwords stay there.
    if app.id == crate::autorx::APP_ID {
        crate::autorx::strip_secrets(&mut env);
    }
    // Ultrafeeder only needs the active connectors. Keep saved station
    // credentials out of its environment while their networks are off.
    if app.id == crate::adsb_networks::RELAY_APP {
        env.remove(crate::adsb_networks::IDS_KEY);
        env.remove(&crate::adsb_networks::station_key_setting(crate::aussieadsb::NETWORK));
    }
    // The AIS relay reads its file; its networks and keys stay out of the container.
    if app.id == crate::ais_networks::RELAY_APP {
        crate::ais_networks::runtime_env(&mut env);
    }

    env
}

/// docker-dumphfdl won't start without its own name for the radio, a sample
/// rate and a feed ID. Fill in what the settings leave out.
fn dumphfdl_env(env: &mut HashMap<String, String>) {
    let set = |env: &HashMap<String, String>, k: &str| env.get(k).is_some_and(|v| !v.trim().is_empty());
    if let Some(soapy) = env.get("SOAPYSDR").cloned() {
        if !set(env, "SOAPYSDRDRIVER") {
            env.insert("SOAPYSDRDRIVER".into(), soapy);
        }
    }
    if !set(env, "SOAPYSAMPLERATE") {
        let driver = env
            .get("SOAPYSDRDRIVER")
            .and_then(|v| crate::sdr::driver_from_sdr_value(v))
            .unwrap_or_default()
            .to_ascii_lowercase();
        let rate = match driver.as_str() {
            "airspyhf" => "768000",
            "airspy" => "3000000",
            _ => "2400000",
        };
        env.insert("SOAPYSAMPLERATE".into(), rate.into());
    }
    if !set(env, "FEED_ID") {
        env.insert("FEED_ID".into(), "airwaves-dumphfdl".into());
    }
}

fn normalize_acarsdec_gain(env: &mut HashMap<String, String>) {
    let Some(gain) = env.get("GAIN").cloned() else {
        return;
    };

    let normalized = gain.trim();
    if normalized.is_empty() {
        env.remove("GAIN");
        return;
    }

    // docker-acarsdec uses -10 for AGC/autogain. The image rejects textual
    // aliases such as "auto", which older Airwaves catalog defaults used.
    if matches!(
        normalized.to_ascii_lowercase().as_str(),
        "auto" | "autogain" | "agc"
    ) {
        env.insert("GAIN".to_string(), "-10".to_string());
    }
}

impl DockerAdapter {
    pub async fn new() -> anyhow::Result<Self> {
        let client = Docker::connect_with_socket_defaults()?;
        // Verify connection
        client.ping().await?;
        tracing::info!("Connected to Docker daemon");
        Ok(Self { client })
    }
}

/// Catalog `tmpfs` entries ("/run:exec,size=64M") as Docker wants them:
/// mount point to options. Entries that aren't absolute paths are dropped.
pub(crate) fn tmpfs_mounts(entries: &[String]) -> Option<HashMap<String, String>> {
    let mounts: HashMap<String, String> = entries
        .iter()
        .filter_map(|e| {
            let (path, opts) = e.split_once(':').unwrap_or((e.as_str(), ""));
            let path = path.trim();
            (path.starts_with('/') && !path.contains("..")).then(|| (path.to_string(), opts.trim().to_string()))
        })
        .collect();
    (!mounts.is_empty()).then_some(mounts)
}

/// The Docker network apps run on (`network_mode` of every app container).
pub const APPS_NETWORK: &str = "airwaves-apps";

impl DockerAdapter {
    /// Put the manager's own container on the apps network, so it reaches
    /// apps by name (xng's dashboard at `airwaves-xng:8080`) and they reach
    /// its ingest. Compose names its networks after the project
    /// (`airwaves_airwaves-apps`), while apps are created on the plain
    /// `airwaves-apps` network, so the manager is not on it by default.
    /// Returns true when it joined now; Ok(false) when it was already on it.
    pub async fn join_apps_network(&self, container: &str) -> Result<bool, AppError> {
        self.ensure_network(APPS_NETWORK).await?;
        let info = self
            .client
            .inspect_container(container, None)
            .await
            .map_err(AppError::Docker)?;
        let on_it = info
            .network_settings
            .and_then(|n| n.networks)
            .is_some_and(|n| n.contains_key(APPS_NETWORK));
        if on_it {
            return Ok(false);
        }
        match self
            .client
            .connect_network(
                APPS_NETWORK,
                NetworkConnectRequest {
                    container: container.to_string(),
                    endpoint_config: None,
                },
            )
            .await
        {
            Ok(()) => Ok(true),
            // Already connected (raced with another start).
            Err(bollard::errors::Error::DockerResponseServerError { status_code: 403, .. })
            | Err(bollard::errors::Error::DockerResponseServerError { status_code: 409, .. }) => Ok(false),
            Err(e) => Err(AppError::Docker(e)),
        }
    }

    /// Create a bridge network if it doesn't already exist (idempotent).
    async fn ensure_network(&self, name: &str) -> Result<(), AppError> {
        if self.client.inspect_network(name, None).await.is_ok() {
            return Ok(());
        }
        match self
            .client
            .create_network(NetworkCreateRequest {
                name: name.to_string(),
                driver: Some("bridge".to_string()),
                ..Default::default()
            })
            .await
        {
            Ok(_) => {
                tracing::info!("Created Docker network: {}", name);
                Ok(())
            }
            // Race: another caller created it between inspect and create.
            Err(bollard::errors::Error::DockerResponseServerError {
                status_code: 409, ..
            }) => Ok(()),
            Err(e) => Err(AppError::Docker(e)),
        }
    }

    pub(crate) async fn inspect_sender(
        &self,
        name: &str,
    ) -> Result<bollard::models::ContainerInspectResponse, AppError> {
        Ok(self.client.inspect_container(name, None).await?)
    }

    /// Read a single label value from a container's image config (via the
    /// Docker socket). Returns None if the container/label is absent.
    pub async fn container_label(&self, name: &str, label: &str) -> Option<String> {
        let info = self.client.inspect_container(name, None).await.ok()?;
        info.config?.labels?.get(label).cloned()
    }

    /// Pull an image reference and return the local image ID it now resolves
    /// to (e.g. "sha256:…"). Used by app auto-update to see whether a tag moved.
    pub async fn pull_image(&self, image: &str) -> Result<String, AppError> {
        let mut stream = self.client.create_image(
            Some(CreateImageOptions {
                from_image: Some(image.to_string()),
                ..Default::default()
            }),
            None,
            None,
        );
        while let Some(result) = stream.next().await {
            result.map_err(AppError::Docker)?;
        }
        let inspected = self.client.inspect_image(image).await.map_err(AppError::Docker)?;
        inspected
            .id
            .ok_or_else(|| AppError::Internal(format!("Pulled {image} but it has no image ID")))
    }

    /// The image ID (not reference) a container was created from.
    pub async fn container_image_id(&self, name: &str) -> Option<String> {
        self.client.inspect_container(name, None).await.ok()?.image
    }

    /// The tag portion of a running container's image reference, e.g. the
    /// "1.0.10-dev.60" of "ghcr.io/airframesio/airwaves-manager:1.0.10-dev.60".
    /// This is the concrete version actually deployed, which is more precise than
    /// any version baked into the binary. Returns None if absent or untagged
    /// (e.g. pinned by digest), or for the non-informative "latest" tag.
    pub async fn container_image_tag(&self, name: &str) -> Option<String> {
        let info = self.client.inspect_container(name, None).await.ok()?;
        let image = info.config?.image?;
        // Strip any registry host (which may contain a port colon) before
        // taking the tag after the final ':'. "host:5000/img:tag" -> "tag".
        let last = image.rsplit('/').next().unwrap_or(&image);
        let (_, tag) = last.rsplit_once(':')?;
        let tag = tag.trim();
        if tag.is_empty() || tag == "latest" || tag.starts_with("sha256") {
            return None;
        }
        Some(tag.to_string())
    }

    /// Returns a stream of Docker daemon events (container start/stop/die/etc.)
    pub async fn watch_events(
        &self,
    ) -> Pin<
        Box<
            dyn futures::Stream<
                    Item = Result<bollard::models::EventMessage, bollard::errors::Error>,
                > + Send
                + '_,
        >,
    > {
        let opts = EventsOptions {
            filters: {
                let mut f = HashMap::new();
                f.insert("type".to_string(), vec!["container".to_string()]);
                Some(f)
            },
            ..Default::default()
        };
        Box::pin(self.client.events(Some(opts)))
    }

    /// Returns a stream of log lines from a container (for WebSocket streaming)
    pub async fn stream_logs(
        &self,
        id: &str,
        opts: LogsOptions,
    ) -> Pin<Box<dyn futures::Stream<Item = Result<String, bollard::errors::Error>> + Send + '_>>
    {
        let stream = self.client.logs(id, Some(opts));
        Box::pin(stream.map(|result| {
            result.map(|output| match output {
                LogOutput::StdOut { message } | LogOutput::StdErr { message } => {
                    String::from_utf8_lossy(&message).to_string()
                }
                _ => String::new(),
            })
        }))
    }
}

impl DockerPort for DockerAdapter {
    async fn list_containers(&self) -> Result<Vec<ContainerInfo>, AppError> {
        // List all containers (both airwaves-managed and others)
        let opts = ListContainersOptions {
            all: true,
            ..Default::default()
        };

        let containers = self.client.list_containers(Some(opts)).await?;

        let result: Vec<ContainerInfo> = containers
            .into_iter()
            .map(|c| {
                let name = c
                    .names
                    .as_ref()
                    .and_then(|n| n.first())
                    .map(|n| n.trim_start_matches('/').to_string())
                    .unwrap_or_default();

                let ports = c
                    .ports
                    .unwrap_or_default()
                    .into_iter()
                    .map(|p| PortBinding {
                        container_port: p.private_port,
                        host_port: p.public_port,
                        protocol: p
                            .typ
                            .map(|t| format!("{:?}", t))
                            .unwrap_or_else(|| "tcp".to_string()),
                    })
                    .collect();

                ContainerInfo {
                    id: c.id.unwrap_or_default(),
                    name,
                    image: c.image.unwrap_or_default(),
                    status: c.status.unwrap_or_default(),
                    state: c.state.map(|st| st.to_string()).unwrap_or_default(),
                    created: c.created.unwrap_or(0),
                    ports,
                }
            })
            .collect();

        Ok(result)
    }

    async fn prune_unrecorded_app_containers(
        &self,
        recorded_ids: &HashSet<String>,
    ) -> Result<Vec<String>, AppError> {
        let opts = ListContainersOptions {
            all: true,
            ..Default::default()
        };
        let containers = self.client.list_containers(Some(opts)).await?;
        let mut removed = Vec::new();

        for container in containers {
            let name = container
                .names
                .as_ref()
                .and_then(|names| names.first())
                .map(|name| name.trim_start_matches('/').to_string())
                .unwrap_or_default();
            if !name.starts_with("airwaves-")
                || name == "airwaves-manager"
                || name == "airwaves-gateway"
            {
                continue;
            }

            let Some(id) = container.id else {
                continue;
            };
            let labels = container.labels.unwrap_or_default();
            if labels.get("managed-by").map(String::as_str) != Some("airwaves") {
                continue;
            }
            let app_id = labels
                .get("airwaves-app-id")
                .cloned()
                .unwrap_or_else(|| name.trim_start_matches("airwaves-").to_string());
            if recorded_ids.contains(&app_id) {
                continue;
            }

            self.client
                .remove_container(
                    &id,
                    Some(RemoveContainerOptions {
                        force: true,
                        ..Default::default()
                    }),
                )
                .await?;
            removed.push(name);
        }

        Ok(removed)
    }

    async fn start_container(&self, id: &str) -> Result<(), AppError> {
        self.client
            .start_container(id, None::<StartContainerOptions>)
            .await?;
        Ok(())
    }

    async fn stop_container(&self, id: &str) -> Result<(), AppError> {
        self.client
            .stop_container(
                id,
                Some(StopContainerOptions {
                    t: Some(10),
                    ..Default::default()
                }),
            )
            .await?;
        Ok(())
    }

    async fn restart_container(&self, id: &str) -> Result<(), AppError> {
        self.client
            .restart_container(
                id,
                Some(RestartContainerOptions {
                    t: Some(10),
                    ..Default::default()
                }),
            )
            .await?;
        Ok(())
    }

    async fn get_logs(&self, id: &str, tail: usize) -> Result<String, AppError> {
        let opts = LogsOptions {
            stdout: true,
            stderr: true,
            tail: tail.to_string(),
            ..Default::default()
        };

        let mut stream = self.client.logs(id, Some(opts));
        let mut output = String::new();

        while let Some(msg) = stream.next().await {
            match msg {
                Ok(LogOutput::StdOut { message }) | Ok(LogOutput::StdErr { message }) => {
                    output.push_str(&String::from_utf8_lossy(&message));
                }
                _ => {}
            }
        }

        Ok(output)
    }

    async fn container_stats(&self) -> Result<Vec<ContainerStats>, AppError> {
        // List running containers, then sample one non-streaming stats point each.
        let opts = ListContainersOptions {
            all: false,
            ..Default::default()
        };
        let containers = self.client.list_containers(Some(opts)).await?;

        let mut results = Vec::new();
        for c in containers {
            let id = match c.id {
                Some(id) => id,
                None => continue,
            };
            let name = c
                .names
                .as_ref()
                .and_then(|n| n.first())
                .map(|n| n.trim_start_matches('/').to_string())
                .unwrap_or_default();

            let mut stream = self.client.stats(
                &id,
                // one_shot:false so Docker takes two samples internally and
                // populates precpu_stats, making the CPU% delta meaningful.
                Some(StatsOptions {
                    stream: false,
                    one_shot: false,
                }),
            );

            if let Some(Ok(s)) = stream.next().await {
                let cpu = s.cpu_stats.unwrap_or_default();
                let precpu = s.precpu_stats.unwrap_or_default();
                let total = |c: &bollard::models::ContainerCpuStats| {
                    c.cpu_usage
                        .as_ref()
                        .and_then(|u| u.total_usage)
                        .unwrap_or(0)
                };
                // CPU%: delta of container CPU vs system CPU, scaled by online CPUs.
                let cpu_delta = total(&cpu) as f64 - total(&precpu) as f64;
                let sys_delta = cpu
                    .system_cpu_usage
                    .unwrap_or(0)
                    .saturating_sub(precpu.system_cpu_usage.unwrap_or(0))
                    as f64;
                let online = cpu.online_cpus.map(u64::from).unwrap_or_else(|| {
                    cpu.cpu_usage
                        .as_ref()
                        .and_then(|u| u.percpu_usage.as_ref())
                        .map(|v| v.len() as u64)
                        .unwrap_or(1)
                }) as f64;
                let cpu_percent = if sys_delta > 0.0 && cpu_delta > 0.0 {
                    (cpu_delta / sys_delta) * online * 100.0
                } else {
                    0.0
                };

                // Memory usage vs limit (bytes).
                let memory = s.memory_stats.unwrap_or_default();
                let memory_used = memory.usage.unwrap_or(0);
                let memory_limit = memory.limit.unwrap_or(0);
                let (network_rx_bytes, network_tx_bytes) = s
                    .networks
                    .as_ref()
                    .map(|networks| {
                        networks.values().fold((0_u64, 0_u64), |(rx, tx), n| {
                            (
                                rx.saturating_add(n.rx_bytes.unwrap_or(0)),
                                tx.saturating_add(n.tx_bytes.unwrap_or(0)),
                            )
                        })
                    })
                    .unwrap_or((0, 0));
                let (block_read_bytes, block_write_bytes) = s
                    .blkio_stats
                    .as_ref()
                    .and_then(|b| b.io_service_bytes_recursive.as_ref())
                    .map(|entries| {
                        entries.iter().fold((0_u64, 0_u64), |(read, write), e| {
                            let v = e.value.unwrap_or(0);
                            match e.op.as_deref() {
                                Some(op) if op.eq_ignore_ascii_case("read") => {
                                    (read.saturating_add(v), write)
                                }
                                Some(op) if op.eq_ignore_ascii_case("write") => {
                                    (read, write.saturating_add(v))
                                }
                                _ => (read, write),
                            }
                        })
                    })
                    .unwrap_or((0, 0));

                results.push(ContainerStats {
                    id: id[..12.min(id.len())].to_string(),
                    name,
                    cpu_percent: (cpu_percent * 10.0).round() / 10.0,
                    memory_used,
                    memory_limit,
                    network_rx_bytes,
                    network_tx_bytes,
                    block_read_bytes,
                    block_write_bytes,
                    pids: s
                        .pids_stats
                        .as_ref()
                        .and_then(|p| p.current)
                        .map(|n| n as u32)
                        .or(s.num_procs)
                        .unwrap_or(0),
                });
            }
        }

        Ok(results)
    }

    async fn install_app(&self, app: &CatalogApp) -> Result<ContainerInfo, AppError> {
        self.replace_app(app, None).await
    }

    async fn uninstall_app(&self, id: &str) -> Result<(), AppError> {
        // Stop first
        let _ = self
            .client
            .stop_container(
                id,
                Some(StopContainerOptions {
                    t: Some(5),
                    ..Default::default()
                }),
            )
            .await;

        // Remove
        self.client
            .remove_container(
                id,
                Some(RemoveContainerOptions {
                    force: true,
                    ..Default::default()
                }),
            )
            .await?;

        Ok(())
    }
}

impl DockerAdapter {
    /// Stage a new container without starting it. Only swap names once
    /// Docker has accepted the entire replacement configuration.
    async fn swap_stopped(
        &self,
        old: &str,
        name: &str,
        body: ContainerCreateBody,
    ) -> Result<(), AppError> {
        use bollard::query_parameters::RenameContainerOptions;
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
        let result = async {
            let info = self.inspect_sender(old).await?;
            let labels = info.config.and_then(|c| c.labels).unwrap_or_default();
            if labels.get("managed-by").map(String::as_str) != Some("airwaves")
                || labels.get("airwaves-app-id").map(String::as_str)
                    != name.strip_prefix("airwaves-")
                || info.name.as_deref() != Some(&format!("/{name}"))
                || info.state.and_then(|s| s.running) != Some(false)
            {
                return Err(AppError::BadRequest("Feeder changed during update.".into()));
            }
            self.client
                .rename_container(
                    old,
                    RenameContainerOptions {
                        name: format!("aw-previous-{suffix}"),
                    },
                )
                .await?;
            if let Err(e) = self
                .client
                .rename_container(&staged, RenameContainerOptions { name: name.into() })
                .await
            {
                self.client
                    .rename_container(old, RenameContainerOptions { name: name.into() })
                    .await?;
                return Err(e.into());
            }
            if let Err(e) = self.client.remove_container(old, None).await {
                tracing::warn!("Could not remove previous stopped client: {e}");
            }
            Ok(())
        }
        .await;
        if result.is_err() {
            let _ = self.client.remove_container(&staged, None).await;
        }
        result
    }

    async fn prepare_app(
        &self,
        app: &CatalogApp,
    ) -> Result<(CatalogApp, String, ContainerCreateBody), AppError> {
        // xng's web interface is published on the host only while its
        // setting is on; every path that creates the container comes here.
        let mut prepared = app.clone();
        if prepared.id == crate::xng::APP_ID {
            crate::xng::apply_web_ui(&mut prepared);
        }
        let app = &prepared;
        // Pull image
        let mut stream = self.client.create_image(
            Some(CreateImageOptions {
                from_image: Some(app.image.clone()),
                ..Default::default()
            }),
            None,
            None,
        );

        while let Some(result) = stream.next().await {
            match result {
                Ok(info) => {
                    if let Some(status) = info.status {
                        tracing::info!("Pull: {}", status);
                    }
                }
                Err(e) => return Err(AppError::Docker(e)),
            }
        }

        // Ensure the apps network exists (self-healing: devices provisioned via
        // bootstrap, or where the network was pruned, won't have it otherwise).
        self.ensure_network(APPS_NETWORK).await?;

        // Create container
        let container_name = format!("airwaves-{}", app.id);

        // Pre-flight: reject if any requested host port is already published by
        // another container, so the user gets a clear message instead of a raw
        // "port is already allocated" 500 (common when two ADS-B apps overlap).
        let wanted_ports: Vec<u16> = app.ports.iter().filter_map(|p| p.host_port).collect();
        if !wanted_ports.is_empty() {
            let existing = self.list_containers().await.unwrap_or_default();
            for ec in &existing {
                if ec.name == container_name {
                    continue; // our own (about to be replaced)
                }
                for p in &ec.ports {
                    if let Some(hp) = p.host_port {
                        if wanted_ports.contains(&hp) {
                            return Err(AppError::BadRequest(format!(
                                "Host port {hp} is already in use by {}. Stop or uninstall it first (apps that share ports, like ultrafeeder and readsb, can't run together).",
                                ec.name
                            )));
                        }
                    }
                }
            }
        }

        let mut labels = HashMap::new();
        labels.insert("managed-by".to_string(), "airwaves".to_string());
        labels.insert("airwaves-app-id".to_string(), app.id.clone());
        let runtime_env = runtime_env_for_app(app);

        // Publish catalog-declared ports on the host.
        let mut port_bindings: HashMap<String, Option<Vec<bollard::models::PortBinding>>> =
            HashMap::new();
        let mut exposed_ports: Vec<String> = Vec::new();
        for p in &app.ports {
            let key = format!("{}/{}", p.container_port, p.protocol);
            exposed_ports.push(key.clone());
            if let Some(host_port) = p.host_port {
                port_bindings.insert(
                    key,
                    Some(vec![bollard::models::PortBinding {
                        host_ip: Some("0.0.0.0".to_string()),
                        host_port: Some(host_port.to_string()),
                    }]),
                );
            }
        }

        // SDR apps need USB access. Most apps get only the selected USB node
        // when the UI recorded an exact Airwaves SDR id. Apps that need to
        // enumerate the bus, such as acarsdec's native RTL path, get a bus
        // bind plus the USB character-device cgroup rule.
        let (devices, binds, device_cgroup_rules) = if app.requires_sdr
            || crate::sdr::requires_full_usb_bus_access(&runtime_env)
        {
            let selected_paths = crate::sdr::usb_device_paths_for_env(&runtime_env);
            if crate::sdr::requires_full_usb_bus_access(&runtime_env) || selected_paths.is_empty() {
                (
                    None,
                    Some(vec!["/dev/bus/usb:/dev/bus/usb".to_string()]),
                    Some(vec!["c 189:* rwm".to_string()]),
                )
            } else {
                (
                    Some(
                        selected_paths
                            .into_iter()
                            .map(|path| bollard::models::DeviceMapping {
                                path_on_host: Some(path.clone()),
                                path_in_container: Some(path),
                                cgroup_permissions: Some("rwm".to_string()),
                            })
                            .collect(),
                    ),
                    None,
                    None,
                )
            }
        } else {
            (None, None, None)
        };

        // Catalog-declared mounts: {{APP_DIR}} is the app's config directory,
        // other relative sources are named volumes.
        let mut binds = binds;
        if !app.volumes.is_empty() {
            let host_dir = crate::xng::host_apps_dir().join(&app.id);
            let local_dir = crate::xng::apps_dir().join(&app.id);
            if app.volumes.iter().any(|v| v.contains("{{APP_DIR}}")) {
                std::fs::create_dir_all(&local_dir).map_err(|e| {
                    AppError::Internal(format!("create {}: {e}", local_dir.display()))
                })?;
            }
            let extra = app
                .volumes
                .iter()
                .map(|v| v.replace("{{APP_DIR}}", &host_dir.to_string_lossy()));
            binds = Some(binds.unwrap_or_default().into_iter().chain(extra).collect());
        }

        let host_config = bollard::models::HostConfig {
            restart_policy: Some(bollard::models::RestartPolicy {
                name: Some(bollard::models::RestartPolicyNameEnum::UNLESS_STOPPED),
                ..Default::default()
            }),
            network_mode: Some(APPS_NETWORK.to_string()),
            port_bindings: if port_bindings.is_empty() {
                None
            } else {
                Some(port_bindings)
            },
            devices,
            binds,
            device_cgroup_rules,
            tmpfs: tmpfs_mounts(&app.tmpfs),
            ..Default::default()
        };

        // Inject the app's environment (defaults merged with the install
        // wizard's overrides by the handler) as KEY=VALUE. This is how SDR
        // assignment, frequencies, gain, lat/lon, etc. actually reach the
        // container — without this the configuration is silently dropped.
        let env_vars: Vec<String> = {
            let mut e: Vec<String> = runtime_env
                .iter()
                .filter(|(k, _)| !crate::sdr::is_internal_sdr_env_key(k))
                .map(|(k, v)| format!("{k}={v}"))
                .collect();
            e.sort(); // stable ordering for reproducible container specs
            e
        };

        // Optional command (exec form) for apps that take options as CLI args
        // (e.g. rtl_433 `-d :<serial>`). Substitute {{ENV_KEY}} tokens from the
        // resolved env so the picked SDR flows into the command line too.
        let cmd: Option<Vec<String>> = if app.command.is_empty() {
            None
        } else {
            Some(
                app.command
                    .iter()
                    .map(|arg| {
                        let mut out = arg.clone();
                        for (k, v) in &runtime_env {
                            out = out.replace(&format!("{{{{{k}}}}}"), v);
                        }
                        out
                    })
                    .collect(),
            )
        };

        let config = ContainerCreateBody {
            image: Some(app.image.clone()),
            labels: Some(labels),
            env: if env_vars.is_empty() {
                None
            } else {
                Some(env_vars)
            },
            cmd,
            exposed_ports: if exposed_ports.is_empty() {
                None
            } else {
                Some(exposed_ports)
            },
            host_config: Some(host_config),
            ..Default::default()
        };

        Ok((prepared, container_name, config))
    }

    pub(crate) async fn replace_app(
        &self,
        app: &CatalogApp,
        stopped: Option<&str>,
    ) -> Result<ContainerInfo, AppError> {
        let (app, container_name, config) = self.prepare_app(app).await?;
        if stopped.is_none() {
            // Make install idempotent: remove any pre-existing container with the
            // same name (e.g. a stale/failed prior attempt) so retries succeed.
            let _ = self
                .client
                .remove_container(
                    &container_name,
                    Some(RemoveContainerOptions {
                        force: true,
                        ..Default::default()
                    }),
                )
                .await;
        }

        if let Some(old) = stopped {
            self.swap_stopped(old, &container_name, config).await?;
            return Ok(ContainerInfo {
                id: container_name.clone(),
                name: container_name,
                image: app.image.clone(),
                status: "Created".into(),
                state: "created".into(),
                created: chrono::Utc::now().timestamp(),
                ports: app.ports.clone(),
            });
        }

        let opts = CreateContainerOptions {
            name: Some(container_name.clone()),
            ..Default::default()
        };

        self.client.create_container(Some(opts), config).await?;

        // If start fails (e.g. networking error), remove the created container
        // so a failed install doesn't leave a stopped container that the UI
        // would show as "installed". Keeps install atomic.
        if let Err(e) = self
            .client
            .start_container(&container_name, None::<StartContainerOptions>)
            .await
        {
            let _ = self
                .client
                .remove_container(
                    &container_name,
                    Some(RemoveContainerOptions {
                        force: true,
                        ..Default::default()
                    }),
                )
                .await;
            return Err(AppError::Docker(e));
        }

        // Return info about the created container
        Ok(ContainerInfo {
            id: container_name.clone(),
            name: container_name,
            image: app.image.clone(),
            status: "Up".to_string(),
            state: "running".to_string(),
            created: chrono::Utc::now().timestamp(),
            ports: app.ports.clone(),
        })
    }

}

impl DockerAdapter {
    /// A container's logs since `since` (Unix seconds), at most `max_bytes`
    /// (the newest part is kept). For backups.
    pub async fn logs_since(&self, id: &str, since: i64, max_bytes: usize) -> String {
        let opts = LogsOptions {
            stdout: true,
            stderr: true,
            timestamps: true,
            since: since as _,
            ..Default::default()
        };
        let mut stream = self.client.logs(id, Some(opts));
        let mut output: Vec<u8> = Vec::new();
        while let Some(msg) = stream.next().await {
            match msg {
                Ok(LogOutput::StdOut { message }) | Ok(LogOutput::StdErr { message }) => {
                    output.extend_from_slice(&message);
                    if output.len() > max_bytes * 2 {
                        let cut = output.len() - max_bytes;
                        output.drain(..cut);
                    }
                }
                Err(_) => break,
                _ => {}
            }
        }
        if output.len() > max_bytes {
            let cut = output.len() - max_bytes;
            output.drain(..cut);
        }
        String::from_utf8_lossy(&output).into_owned()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn adsb_relay_does_not_pass_disabled_station_keys_to_the_container() {
        let app = CatalogApp {
            id: crate::adsb_networks::RELAY_APP.into(),
            env: HashMap::from([
                ("AUSSIEADSB_KEY".into(), "station-key".into()),
                ("AIRWAVES_FEEDER_IDS".into(), "aussieadsb=station-key".into()),
                ("ULTRAFEEDER_CONFIG".into(), "adsb,feed.adsb.fi,30004,beast_reduce_plus_out".into()),
            ]),
            ..Default::default()
        };
        let env = runtime_env_for_app(&app);
        assert!(!env.values().any(|v| v.contains("station-key")));
        assert_eq!(env["ULTRAFEEDER_CONFIG"], app.env["ULTRAFEEDER_CONFIG"]);
    }

    fn acarsdec_with_gain(gain: &str) -> CatalogApp {
        let mut app = CatalogApp {
            id: "acarsdec".to_string(),
            ..Default::default()
        };
        app.env.insert("GAIN".to_string(), gain.to_string());
        app
    }

    #[test]
    fn airspy_adsb_gets_its_serial_as_hex() {
        let mut app = acarsdec_with_gain("48");
        app.id = "airspy-adsb".into();
        for (saved, want) in [
            ("AIRSPY SN:26A464DC28874393", "0x26A464DC28874393"),
            ("26a464dc28874393", "0x26a464dc28874393"),
            ("0x26a464dc28874393", "0x26a464dc28874393"),
            ("", ""),
        ] {
            app.env.insert("AIRSPY_ADSB_SERIAL".into(), saved.into());
            assert_eq!(runtime_env_for_app(&app)["AIRSPY_ADSB_SERIAL"], want);
        }
    }

    #[test]
    fn acarsdec_runtime_env_converts_auto_gain_aliases_to_agc_value() {
        for alias in ["auto", "autogain", "AGC"] {
            let env = runtime_env_for_app(&acarsdec_with_gain(alias));
            assert_eq!(env.get("GAIN").map(String::as_str), Some("-10"));
        }
    }

    #[test]
    fn dumphfdl_gets_what_its_image_needs_to_start() {
        let run = |pairs: &[(&str, &str)]| {
            runtime_env_for_app(&CatalogApp {
                id: "dumphfdl".into(),
                env: pairs.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect(),
                ..Default::default()
            })
        };
        let env = run(&[("SOAPYSDR", "driver=airspyhf,serial=3b52")]);
        assert_eq!(env["SOAPYSDRDRIVER"], "driver=airspyhf,serial=3b52");
        assert_eq!(env["SOAPYSAMPLERATE"], "768000");
        assert_eq!(env["FEED_ID"], "airwaves-dumphfdl");
        let env = run(&[("SOAPYSDR", "driver=airspy"), ("SOAPYSAMPLERATE", "2500000"), ("FEED_ID", "XX-HFDL")]);
        assert_eq!(env["SOAPYSAMPLERATE"], "2500000");
        assert_eq!(env["FEED_ID"], "XX-HFDL");
    }

    #[test]
    fn acarsdec_runtime_env_preserves_numeric_gain() {
        let env = runtime_env_for_app(&acarsdec_with_gain("48"));
        assert_eq!(env.get("GAIN").map(String::as_str), Some("48"));
    }

    #[test]
    fn acarsdec_runtime_env_drops_blank_gain() {
        let env = runtime_env_for_app(&acarsdec_with_gain("  "));
        assert!(!env.contains_key("GAIN"));
    }

    #[test]
    fn tmpfs_entries() {
        let m = tmpfs_mounts(&["/run:exec,size=64M".into(), "/var/log".into(), "relative:x".into()]).unwrap();
        assert_eq!(m.len(), 2);
        assert_eq!(m["/run"], "exec,size=64M");
        assert_eq!(m["/var/log"], "");
        assert!(tmpfs_mounts(&[]).is_none());
    }
}
