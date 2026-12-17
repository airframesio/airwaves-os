use std::collections::VecDeque;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};

use axum::Router;
use tokio::sync::broadcast;
use tower_http::trace::TraceLayer;
use tracing_subscriber::{layer::SubscriberExt, util::SubscriberInitExt};

mod adapters;
mod airframes;
mod airplaneslive;
mod airspy_probe;
mod app_sources;
mod auto_update;
mod autorx;
mod backup;
mod device_analytics;
mod domain;
mod error;
mod forwarding;
mod handlers;
mod link;
mod location;
mod message_stats;
mod military;
mod netinstall;
mod planewatch;
mod ports;
mod profiling;
mod radio_settings;
mod remote;
mod same_origin;
mod sdr;
mod sdr_diagnostics;
mod sdr_models;
mod sdr_serials;
mod sensors;
mod signal_check;
mod sonde_scan;
mod usb_buses;
mod ws;
mod xng;
mod xng_gateway;
mod xng_live;
mod xng_radios;

pub use error::AppError;

/// Shared application state
#[derive(Clone)]
pub struct AppState {
    pub docker: Arc<adapters::DockerAdapter>,
    pub system: Arc<adapters::SystemAdapter>,
    pub hardware: Arc<adapters::HardwareAdapter>,
    pub config: Arc<adapters::ConfigAdapter>,
    pub host: Arc<adapters::HostAdapter>,
    pub updater: Arc<adapters::UpdaterAdapter>,
    pub events_tx: broadcast::Sender<ws::Event>,
    pub forwarding_stats: Arc<Mutex<domain::ForwardingStats>>,
    pub message_buffer: Arc<Mutex<VecDeque<domain::DecodedMessage>>>,
}

fn api_router(state: AppState) -> Router {
    Router::new()
        // System endpoints
        .route(
            "/api/v1/system/info",
            axum::routing::get(handlers::system::get_info),
        )
        .route(
            "/api/v1/system/stats",
            axum::routing::get(handlers::system::get_stats),
        )
        .route(
            "/api/v1/system/overview",
            axum::routing::get(handlers::system::get_overview),
        )
        // Host control (privileged operations on the host)
        .route(
            "/api/v1/system/hostname",
            axum::routing::post(handlers::host::set_hostname),
        )
        .route(
            "/api/v1/system/reboot",
            axum::routing::post(handlers::host::reboot),
        )
        .route(
            "/api/v1/system/shutdown",
            axum::routing::post(handlers::host::shutdown),
        )
        .route(
            "/api/v1/system/timezone",
            axum::routing::post(handlers::host::set_timezone),
        )
        .route(
            "/api/v1/system/service/restart",
            axum::routing::post(handlers::host::restart_service),
        )
        // Host SSH server on/off
        .route(
            "/api/v1/system/ssh",
            axum::routing::get(handlers::ssh::get_ssh),
        )
        .route(
            "/api/v1/system/ssh",
            axum::routing::put(handlers::ssh::set_ssh),
        )
        // System updater
        .route(
            "/api/v1/system/update/status",
            axum::routing::get(handlers::update::get_status),
        )
        .route(
            "/api/v1/system/update/check",
            axum::routing::post(handlers::update::check),
        )
        .route(
            "/api/v1/system/update/apply",
            axum::routing::post(handlers::update::apply),
        )
        .route(
            "/api/v1/system/update/progress",
            axum::routing::get(handlers::update::progress),
        )
        .route(
            "/api/v1/system/update/channel",
            axum::routing::post(handlers::update::set_channel),
        )
        .route(
            "/api/v1/system/update/refresh",
            axum::routing::post(handlers::update::refresh),
        )
        // Install-to-disk (live USB -> internal disk)
        .route(
            "/api/v1/system/disks",
            axum::routing::get(handlers::install::get_disks),
        )
        .route(
            "/api/v1/system/install",
            axum::routing::post(handlers::install::start_install),
        )
        .route(
            "/api/v1/system/install/progress",
            axum::routing::get(handlers::install::get_progress),
        )
        // Container endpoints
        .route(
            "/api/v1/containers",
            axum::routing::get(handlers::containers::list),
        )
        .route(
            "/api/v1/containers/stats",
            axum::routing::get(handlers::containers::stats),
        )
        .route(
            "/api/v1/containers/{id}/start",
            axum::routing::post(handlers::containers::start),
        )
        .route(
            "/api/v1/containers/{id}/stop",
            axum::routing::post(handlers::containers::stop),
        )
        .route(
            "/api/v1/containers/{id}/restart",
            axum::routing::post(handlers::containers::restart),
        )
        .route(
            "/api/v1/containers/{id}/logs",
            axum::routing::get(handlers::containers::logs),
        )
        // Hardware endpoints
        .route(
            "/api/v1/hardware/devices",
            axum::routing::get(handlers::hardware::list_devices),
        )
        .route(
            "/api/v1/hardware/sdr",
            axum::routing::get(handlers::hardware::list_sdr),
        )
        .route(
            "/api/v1/hardware/sdr/serials",
            axum::routing::post(sdr_serials::write_serials),
        )
        .route(
            "/api/v1/hardware/sdr/models",
            axum::routing::get(sdr_models::list_models),
        )
        .route(
            "/api/v1/hardware/sdr/signal-checks",
            axum::routing::get(signal_check::list_checks),
        )
        .route(
            "/api/v1/hardware/sdr/{id}/signal-check",
            axum::routing::post(signal_check::run_check),
        )
        .route(
            "/api/v1/hardware/sensors",
            axum::routing::get(sensors::get_sensors),
        )
        .route(
            "/api/v1/hardware/sensors/detect",
            axum::routing::post(sensors::detect),
        )
        .route(
            "/api/v1/hardware/usb/buses",
            axum::routing::get(usb_buses::get_buses),
        )
        .route(
            "/api/v1/hardware/sdr/diagnostics",
            axum::routing::get(sdr_diagnostics::get_diagnostics),
        )
        .route(
            "/api/v1/hardware/sdr/sonde-scan",
            axum::routing::get(sonde_scan::get_sonde_scan),
        )
        .route(
            "/api/v1/hardware/sdr/{id}",
            axum::routing::put(handlers::hardware::update_sdr),
        )
        .route(
            "/api/v1/hardware/sdr/{id}/model",
            axum::routing::put(handlers::hardware::set_sdr_model),
        )
        .route(
            "/api/v1/hardware/sdr/settings",
            axum::routing::get(handlers::hardware::list_sdr_settings),
        )
        .route(
            "/api/v1/hardware/sdr/{id}/settings",
            axum::routing::put(handlers::hardware::set_sdr_settings),
        )
        .route(
            "/api/v1/hardware/sdrplay-license",
            axum::routing::put(handlers::hardware::set_sdrplay_license),
        )
        // Network endpoints
        .route(
            "/api/v1/network/interfaces",
            axum::routing::get(handlers::network::list_interfaces),
        )
        // WiFi endpoints
        .route(
            "/api/v1/wifi/status",
            axum::routing::get(handlers::wifi::get_status),
        )
        .route(
            "/api/v1/wifi/scan",
            axum::routing::get(handlers::wifi::scan_networks),
        )
        .route(
            "/api/v1/wifi/connect",
            axum::routing::post(handlers::wifi::connect),
        )
        // App proxy management
        .route(
            "/api/v1/proxy/list",
            axum::routing::get(handlers::proxy::list_proxies),
        )
        .route(
            "/api/v1/proxy/generate",
            axum::routing::post(handlers::proxy::generate_nginx_config),
        )
        // Config endpoints
        .route(
            "/api/v1/config",
            axum::routing::get(handlers::config::get_config),
        )
        .route(
            "/api/v1/location",
            axum::routing::get(location::get_location).put(location::put_location),
        )
        .route(
            "/api/v1/location/detect",
            axum::routing::get(location::detect_location),
        )
        .route(
            "/api/v1/config",
            axum::routing::put(handlers::config::update_config),
        )
        .route(
            "/api/v1/config/backup",
            axum::routing::get(handlers::config::export_backup),
        )
        .route(
            "/api/v1/config/restore",
            axum::routing::post(handlers::config::import_backup),
        )
        // App catalog endpoints
        .route(
            "/api/v1/apps/catalog",
            axum::routing::get(handlers::apps::list_catalog),
        )
        .route(
            "/api/v1/apps/install",
            axum::routing::post(handlers::apps::install_app),
        )
        .route(
            "/api/v1/apps/xng/radios",
            axum::routing::get(xng_radios::get_radios),
        )
        .route(
            "/api/v1/apps/xng/airframes",
            axum::routing::get(xng_gateway::get_gateway),
        )
        .route(
            "/api/v1/apps/plane-watch/status",
            axum::routing::get(planewatch::get_status),
        )
        .route(
            "/api/v1/apps/airplanes-live/status",
            axum::routing::get(airplaneslive::get_status),
        )
        .route(
            "/api/v1/apps/radiosonde-auto-rx/status",
            axum::routing::get(autorx::get_status),
        )
        .route(
            "/api/v1/apps/{id}/sources",
            axum::routing::get(app_sources::get_sources),
        )
        .route(
            "/api/v1/apps/{id}/config",
            axum::routing::put(handlers::apps::update_app_config),
        )
        .route(
            "/api/v1/apps/{id}",
            axum::routing::delete(handlers::apps::uninstall_app),
        )
        // Automatic app updates
        .route(
            "/api/v1/apps/auto-update",
            axum::routing::get(handlers::auto_update::get_auto_update),
        )
        .route(
            "/api/v1/apps/auto-update",
            axum::routing::put(handlers::auto_update::set_auto_update),
        )
        .route(
            "/api/v1/apps/auto-update/run",
            axum::routing::post(handlers::auto_update::run_auto_update),
        )
        // Tracking (aircraft/ship positions from decoder containers)
        .route(
            "/api/v1/tracking/vehicles",
            axum::routing::get(handlers::tracking::get_vehicles),
        )
        .route(
            "/api/v1/military",
            axum::routing::get(military::get_military),
        )
        .route(
            "/api/v1/military/watchlist",
            axum::routing::put(military::put_watchlist),
        )
        // Fleet management (multi-node)
        .route(
            "/api/v1/fleet",
            axum::routing::get(handlers::fleet::get_fleet),
        )
        .route(
            "/api/v1/fleet/discover",
            axum::routing::get(handlers::fleet::discover_nodes),
        )
        .route(
            "/api/v1/fleet/pair",
            axum::routing::post(handlers::fleet::pair_node),
        )
        .route(
            "/api/v1/fleet/{id}",
            axum::routing::delete(handlers::fleet::unpair_node),
        )
        // Feed management endpoints
        .route(
            "/api/v1/airframes/account",
            axum::routing::get(airframes::get_account).delete(airframes::sign_out),
        )
        .route(
            "/api/v1/airframes/device",
            axum::routing::get(link::get_device),
        )
        // Device analytics sent to Airframes on plans that include them (docs/AIRFRAMES.md)
        .route(
            "/api/v1/analytics/status",
            axum::routing::get(device_analytics::get_status),
        )
        .route(
            "/api/v1/analytics/settings",
            axum::routing::put(device_analytics::put_settings),
        )
        .route(
            "/api/v1/analytics/preview",
            axum::routing::get(device_analytics::get_preview),
        )
        .route(
            "/api/v1/airframes/signin/start",
            axum::routing::post(airframes::start_signin),
        )
        .route(
            "/api/v1/airframes/signin/poll",
            axum::routing::post(airframes::poll_signin),
        )
        .route(
            "/api/v1/airframes/atc/frequencies",
            axum::routing::get(airframes::atc_frequencies),
        )
        .route(
            "/api/v1/airframes/atc/frequency-reports",
            axum::routing::post(airframes::atc_frequency_report),
        )
        // Backups (docs/AIRFRAMES.md)
        .route(
            "/api/v1/backups",
            axum::routing::get(handlers::backups::get_backups),
        )
        .route(
            "/api/v1/backups/settings",
            axum::routing::put(handlers::backups::put_settings),
        )
        .route(
            "/api/v1/backups/cloud",
            axum::routing::post(handlers::backups::start_cloud),
        )
        .route(
            "/api/v1/backups/cloud/{id}",
            axum::routing::delete(handlers::backups::delete_cloud),
        )
        .route(
            "/api/v1/backups/local",
            axum::routing::post(handlers::backups::download_local),
        )
        .route(
            "/api/v1/backups/restore/local",
            axum::routing::post(handlers::backups::restore_local).layer(
                axum::extract::DefaultBodyLimit::max(handlers::backups::MAX_UPLOAD),
            ),
        )
        .route(
            "/api/v1/backups/restore/cloud/{id}",
            axum::routing::post(handlers::backups::restore_cloud),
        )
        .route(
            "/api/v1/backups/restore/apply",
            axum::routing::post(handlers::backups::apply_restore),
        )
        .route(
            "/api/v1/backups/restore",
            axum::routing::delete(handlers::backups::discard_restore),
        )
        // Remote control from the owner's Airframes account (remote.rs)
        .route(
            "/api/v1/remote",
            axum::routing::get(remote::get_remote).put(remote::put_remote),
        )
        // Opt-in hardware profiling (docs/PROFILING.md)
        .route(
            "/api/v1/profiling",
            axum::routing::get(profiling::get_status).put(profiling::put_settings),
        )
        .route(
            "/api/v1/profiling/preview",
            axum::routing::get(profiling::get_preview),
        )
        .route(
            "/api/v1/profiling/send",
            axum::routing::post(profiling::send_now),
        )
        .route(
            "/api/v1/profiling/forget",
            axum::routing::post(profiling::forget),
        )
        .route(
            "/api/v1/feeds",
            axum::routing::get(handlers::feeds::list_feeds),
        )
        .route(
            "/api/v1/feeds",
            axum::routing::post(handlers::feeds::upsert_feed),
        )
        .route(
            "/api/v1/feeds/{id}",
            axum::routing::delete(handlers::feeds::delete_feed),
        )
        // Message forwarding (multi-node)
        .route(
            "/api/v1/messages/ingest",
            axum::routing::post(handlers::forwarding::ingest_messages),
        )
        .route(
            "/api/v1/messages",
            axum::routing::get(handlers::forwarding::get_messages),
        )
        .route(
            "/api/v1/messages/stats",
            axum::routing::get(handlers::forwarding::get_message_stats),
        )
        .route(
            "/api/v1/forwarding/config",
            axum::routing::get(handlers::forwarding::get_forwarding_config),
        )
        .route(
            "/api/v1/forwarding/config",
            axum::routing::put(handlers::forwarding::set_forwarding_config),
        )
        .route(
            "/api/v1/forwarding/stats",
            axum::routing::get(handlers::forwarding::get_forwarding_stats),
        )
        .route(
            "/api/v1/messages/simulate",
            axum::routing::post(handlers::forwarding::simulate_messages),
        )
        // Command execution (web terminal)
        .route(
            "/api/v1/system/exec",
            axum::routing::post(handlers::exec::exec_command),
        )
        // WebSocket
        .route(
            "/ws/events",
            axum::routing::get(handlers::ws_handler::ws_handler),
        )
        .route(
            "/ws/logs/{id}",
            axum::routing::get(handlers::ws_handler::ws_logs_handler),
        )
        // Health
        .route("/health", axum::routing::get(handlers::health))
        .layer(axum::extract::DefaultBodyLimit::max(1024 * 1024)) // 1MB max request body
        // Relayed requests stop here once remote control is off.
        .layer(axum::middleware::from_fn(remote::guard))
        // Same origin only: the control app is served from this address, and
        // no CORS headers means other sites can't read the answers.
        .layer(axum::middleware::from_fn(same_origin::guard))
        .layer(TraceLayer::new_for_http())
        .with_state(state)
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    tracing_subscriber::registry()
        .with(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| "airwaves_manager=info,tower_http=info".into()),
        )
        .with(tracing_subscriber::fmt::layer())
        .init();

    tracing::info!("Starting Airwaves OS Manager");

    // Initialize adapters
    let docker = Arc::new(adapters::DockerAdapter::new().await?);
    let system = Arc::new(adapters::SystemAdapter::new());
    let hardware = Arc::new(adapters::HardwareAdapter::new());
    let config = Arc::new(adapters::ConfigAdapter::new("/etc/airwaves/config.json"));
    let host = Arc::new(adapters::HostAdapter::new());
    let updater = Arc::new(adapters::UpdaterAdapter::new(host.clone(), docker.clone()));
    let (events_tx, _) = broadcast::channel(256);
    let forwarding_stats = Arc::new(Mutex::new(domain::ForwardingStats::default()));
    let message_buffer = Arc::new(Mutex::new(VecDeque::with_capacity(1000)));

    let state = AppState {
        docker,
        system,
        hardware,
        config,
        host,
        updater,
        events_tx,
        forwarding_stats,
        message_buffer,
    };

    /// Join the apps network (see `DockerAdapter::join_apps_network`), retrying
    /// while Docker or the network isn't ready. Inside Docker the hostname is the
    /// container id; outside Docker (development) there is nothing to join.
    fn spawn_apps_network_join(docker: Arc<adapters::DockerAdapter>) {
        if !std::path::Path::new("/.dockerenv").exists() {
            return;
        }
        let me = std::env::var("HOSTNAME")
            .ok()
            .filter(|h| !h.is_empty())
            .unwrap_or_else(|| "airwaves-manager".to_string());
        tokio::spawn(async move {
            for attempt in 1..=10u64 {
                match docker.join_apps_network(&me).await {
                    Ok(true) => {
                        tracing::info!("Joined the {} network", adapters::docker::APPS_NETWORK);
                        return;
                    }
                    Ok(false) => return,
                    Err(e) => {
                        tracing::warn!("Could not join the apps network (try {attempt}): {e}");
                        tokio::time::sleep(std::time::Duration::from_secs(5 * attempt)).await;
                    }
                }
            }
        });
    }

    // Spawn background event broadcasters
    spawn_stats_broadcaster(state.system.clone(), state.events_tx.clone());
    spawn_docker_event_watcher(state.docker.clone(), state.events_tx.clone());
    spawn_update_checker(state.updater.clone(), state.events_tx.clone());
    spawn_app_reconciler(state.clone());
    auto_update::spawn_auto_updater(state.clone());
    // First boot after a network install: enroll with Desktop, register the
    // station; then the device heartbeat (docs/NETBOOT.md).
    netinstall::spawn(state.clone());
    device_analytics::spawn(state.clone());
    handlers::backups::spawn_scheduler(state.clone());
    // Remote control relay: only connects once the owner turns it on here.
    remote::spawn(state.clone());
    // Opt-in hardware profiling: does nothing until the owner turns it on.
    profiling::spawn(state.clone());
    military::spawn(state.clone());
    // Follow radiosonde_auto_rx when it is installed: its sondes on the Map,
    // its frames on Live messages.
    autorx::spawn(state.clone());
    // Several SDRs need more usbfs buffer memory than the kernel default.
    sdr::raise_usbfs_limit();
    spawn_apps_network_join(state.docker.clone());

    // Models the user picked for radios USB can't tell apart.
    if let Ok(config) = ports::ConfigPort::read_config(state.config.as_ref()).await {
        sdr_models::load_choices(&config);
        radio_settings::load_offsets(&config);
    }

    // Spawn message forwarding service
    forwarding::spawn_forwarding_service(
        state.docker.clone(),
        state.config.clone(),
        state.forwarding_stats.clone(),
        state.message_buffer.clone(),
    );

    // Spawn the UDP ingest listener: local decoders push decoded messages here
    // (over the network), which populates the Live Messages buffer.
    forwarding::spawn_message_ingest(
        state.message_buffer.clone(),
        state.forwarding_stats.clone(),
        state.events_tx.clone(),
    );

    // Follow the xng app (the default decoder): its messages, aircraft and
    // vessels, and message counts.
    xng_live::spawn(
        state.message_buffer.clone(),
        state.forwarding_stats.clone(),
        state.events_tx.clone(),
    );

    let app = api_router(state);

    let addr = SocketAddr::from(([0, 0, 0, 0], 8080));
    tracing::info!("Listening on {}", addr);

    let listener = tokio::net::TcpListener::bind(addr).await?;
    axum::serve(listener, app)
        .with_graceful_shutdown(shutdown_signal())
        .await?;

    tracing::info!("Airwaves OS Manager stopped");
    Ok(())
}

async fn shutdown_signal() {
    tokio::signal::ctrl_c()
        .await
        .expect("failed to install Ctrl+C handler");
    tracing::info!("Shutdown signal received");
}

/// Broadcasts system stats to WebSocket clients every 5 seconds
fn spawn_stats_broadcaster(system: Arc<adapters::SystemAdapter>, tx: broadcast::Sender<ws::Event>) {
    use crate::ports::SystemPort;

    tokio::spawn(async move {
        let mut interval = tokio::time::interval(std::time::Duration::from_secs(5));
        loop {
            interval.tick().await;
            if tx.receiver_count() == 0 {
                continue; // No clients connected, skip
            }
            if let Ok(stats) = system.get_stats() {
                let _ = tx.send(ws::Event::SystemStats {
                    cpu_usage: stats.cpu_usage,
                    memory_percent: stats.memory_percent,
                    disk_percent: stats.disk_percent,
                    temperature: stats.temperature,
                });
            }
        }
    });
}

/// On startup, reconcile installed apps: any app recorded in config.json whose
/// container is missing is re-created. Docker's restart policy already brings
/// apps back after a reboot; this is the backstop for cases where a container
/// was pruned or failed to be recreated, so the recorded app set is authoritative.
fn spawn_app_reconciler(state: AppState) {
    use crate::ports::{ConfigPort, DockerPort};

    tokio::spawn(async move {
        // Give Docker a moment to bring restart-policy containers back first.
        tokio::time::sleep(std::time::Duration::from_secs(20)).await;

        if let Err(e) = handlers::apps::migrate_acarsdec_output_policy(&state).await {
            tracing::warn!(
                "App reconcile: failed ACARS decoder output migration: {}",
                e
            );
        }

        if let Err(e) = handlers::apps::migrate_sdr_assignment_metadata(&state).await {
            tracing::warn!("App reconcile: failed SDR assignment migration: {}", e);
        }

        let config = match state.config.read_config().await {
            Ok(c) => c,
            Err(e) => {
                tracing::warn!("App reconcile: cannot read config: {}", e);
                return;
            }
        };
        let recorded = handlers::apps::recorded_app_ids(&config);
        let recorded_set: std::collections::HashSet<String> = recorded.iter().cloned().collect();
        match state
            .docker
            .prune_unrecorded_app_containers(&recorded_set)
            .await
        {
            Ok(removed) => {
                for name in removed {
                    tracing::info!("Reconcile: removed unrecorded app container {}", name);
                }
            }
            Err(e) => tracing::warn!("App reconcile: failed to prune unrecorded apps: {}", e),
        }

        if recorded.is_empty() {
            return;
        }

        let existing: std::collections::HashSet<String> = state
            .docker
            .list_containers()
            .await
            .unwrap_or_default()
            .into_iter()
            .map(|c| c.name.trim_start_matches('/').to_string())
            .collect();

        let catalog = handlers::apps::load_catalog().await;
        for id in recorded {
            let cname = format!("airwaves-{id}");
            if existing.contains(&cname) {
                continue;
            }
            if let Some(why) = xng_radios::start_blocked(&config, &id) {
                tracing::info!("Reconcile: not re-creating {}: {}", cname, why);
                continue;
            }
            match catalog.iter().find(|a| a.id == id) {
                Some(app) => {
                    tracing::info!("Reconcile: re-creating missing app container {}", cname);
                    // Re-apply the user's stored configuration (e.g. assigned
                    // SDR) on top of the catalog defaults, so a recreated app
                    // keeps the radio/settings it was installed with instead of
                    // reverting to the generic default.
                    let mut app = app.clone();
                    for (k, v) in handlers::apps::recorded_app_env(&config, &id) {
                        app.env.insert(k, v);
                    }
                    location::fill_position(&mut app, &config);
                    // auto_rx reads its settings from station.cfg, written
                    // from the recorded settings like on install.
                    let station_cfg = if app.id == autorx::APP_ID {
                        match autorx::prepare(&app, &config).await {
                            Ok(c) => Some(c),
                            Err(e) => {
                                tracing::warn!("Reconcile: not re-creating {}: {}", cname, e);
                                continue;
                            }
                        }
                    } else {
                        None
                    };
                    match state.docker.install_app(&app).await {
                        Ok(_) => {
                            if let Some(c) = station_cfg {
                                c.commit();
                            }
                        }
                        Err(e) => tracing::warn!("Reconcile: failed to re-create {}: {}", cname, e),
                    }
                }
                None => tracing::warn!("Reconcile: app {} not in catalog; skipping", id),
            }
        }
    });
}

/// Periodically checks for system updates and broadcasts when one is available.
fn spawn_update_checker(updater: Arc<adapters::UpdaterAdapter>, tx: broadcast::Sender<ws::Event>) {
    use crate::ports::UpdatePort;

    tokio::spawn(async move {
        // Small startup delay so the gateway is reachable first.
        tokio::time::sleep(std::time::Duration::from_secs(30)).await;
        let mut interval = tokio::time::interval(std::time::Duration::from_secs(12 * 60 * 60));
        loop {
            interval.tick().await;
            let status = updater.check().await;
            if status.update_available {
                if let Some(sev) = status.highest_severity {
                    let severity = serde_json::to_value(sev)
                        .ok()
                        .and_then(|v| v.as_str().map(String::from))
                        .unwrap_or_else(|| "nice-to-have".to_string());
                    let _ = tx.send(ws::Event::UpdateAvailable {
                        severity,
                        os_version: status.available_os_version.clone(),
                    });
                }
            }
        }
    });
}

/// Watches Docker events and broadcasts container state changes
fn spawn_docker_event_watcher(
    docker: Arc<adapters::DockerAdapter>,
    tx: broadcast::Sender<ws::Event>,
) {
    use futures::StreamExt;

    tokio::spawn(async move {
        loop {
            let mut stream = docker.watch_events().await;
            while let Some(event) = stream.next().await {
                if let Ok(evt) = event {
                    if let Some(action) = evt.action {
                        let actor = evt.actor.unwrap_or_default();
                        let id = actor.id.unwrap_or_default();
                        let name = actor
                            .attributes
                            .as_ref()
                            .and_then(|a| a.get("name").cloned())
                            .unwrap_or_default();

                        let status = action.to_string();
                        tracing::debug!("Docker event: {} {} {}", name, status, id);

                        let _ = tx.send(ws::Event::ContainerStatusChanged {
                            id: id[..12.min(id.len())].to_string(),
                            name,
                            status,
                        });
                    }
                }
            }
            // Stream ended (Docker daemon restarted?), retry after delay
            tracing::warn!("Docker event stream ended, reconnecting in 5s...");
            tokio::time::sleep(std::time::Duration::from_secs(5)).await;
        }
    });
}
