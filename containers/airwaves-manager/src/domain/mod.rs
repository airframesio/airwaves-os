use serde::{Deserialize, Serialize};

fn empty_json_object() -> serde_json::Value {
    serde_json::Value::Object(serde_json::Map::new())
}

/// Container information as exposed by the API
#[derive(Debug, Serialize, Deserialize, Clone)]
pub struct ContainerInfo {
    pub id: String,
    pub name: String,
    pub image: String,
    pub status: String,
    pub state: String,
    pub created: i64,
    pub ports: Vec<PortBinding>,
}

#[derive(Debug, Serialize, Deserialize, Clone)]
pub struct PortBinding {
    pub container_port: u16,
    pub host_port: Option<u16>,
    pub protocol: String,
}

/// Live resource usage for a single running container.
#[derive(Debug, Serialize, Deserialize, Clone)]
pub struct ContainerStats {
    pub id: String,
    pub name: String,
    /// CPU usage as a percentage of total host CPU.
    pub cpu_percent: f64,
    /// Memory used in bytes.
    pub memory_used: u64,
    /// Memory limit in bytes (0 if unknown/unlimited).
    pub memory_limit: u64,
    /// Cumulative received network bytes across all container interfaces.
    #[serde(default)]
    pub network_rx_bytes: u64,
    /// Cumulative transmitted network bytes across all container interfaces.
    #[serde(default)]
    pub network_tx_bytes: u64,
    /// Cumulative block-device read bytes reported by Docker.
    #[serde(default)]
    pub block_read_bytes: u64,
    /// Cumulative block-device write bytes reported by Docker.
    #[serde(default)]
    pub block_write_bytes: u64,
    /// Number of active container processes, when reported by Docker.
    #[serde(default)]
    pub pids: u32,
}

/// System information
#[derive(Debug, Serialize, Deserialize)]
pub struct SystemInfo {
    pub hostname: String,
    /// Unique device ID (config `device.id`); empty when unavailable.
    #[serde(default)]
    pub device_id: String,
    /// Full OS name, e.g. "Debian GNU/Linux 13 (trixie)"
    pub os: String,
    /// OS codename, e.g. "trixie"
    pub os_codename: String,
    pub architecture: String,
    pub kernel: String,
    pub uptime: u64,
    /// Hardware model, e.g. "Raspberry Pi 4 Model B" or "QEMU Standard PC"
    pub model: String,
    /// CPU brand string, e.g. "Intel(R) Core(TM) i5"
    pub cpu_model: String,
    /// Number of logical CPU cores
    pub cpu_cores: usize,
    pub airwaves_version: String,
    pub airwaves_codename: String,
    pub airwaves_build_date: String,
    pub airwaves_board: String,
}

/// System resource stats
#[derive(Debug, Serialize, Deserialize)]
pub struct SystemStats {
    pub cpu_usage: f32,
    pub memory_total: u64,
    pub memory_used: u64,
    pub memory_percent: f32,
    pub disk_total: u64,
    pub disk_used: u64,
    pub disk_percent: f32,
    pub temperature: Option<f32>,
    pub load_average: [f64; 3],
}

/// USB device info
#[derive(Debug, Serialize, Deserialize)]
pub struct UsbDevice {
    pub vendor_id: u16,
    pub product_id: u16,
    pub vendor_name: Option<String>,
    pub product_name: Option<String>,
    pub serial: Option<String>,
    pub bus: u8,
    pub address: u8,
    /// sysfs name of the USB port (`1-1.4`): stays the same across replugs
    /// and serial changes, unlike the device address.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub port: Option<String>,
}

/// SDR device (identified USB device)
#[derive(Debug, Serialize, Deserialize)]
pub struct SdrDevice {
    pub id: String,
    pub name: String,
    pub device_type: SdrType,
    pub vendor_id: u16,
    pub product_id: u16,
    pub serial: Option<String>,
    pub status: String,
    pub assigned_to: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub configured_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub configured_serial: Option<String>,
    /// Physical USB port (`1-1.4`), for ordering radios and finding a radio
    /// again after its serial changes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub usb_port: Option<String>,
    /// Model id from the SDR catalog (`data/sdr-models.json`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
}

#[derive(Debug, Serialize, Deserialize, Clone)]
#[serde(rename_all = "snake_case")]
pub enum SdrType {
    RtlSdr,
    Airspy,
    AirspyHf,
    HackRf,
    SdrPlay,
    FuncubeDongle,
    Unknown,
}

/// Network interface info
#[derive(Debug, Serialize, Deserialize)]
pub struct NetworkInterface {
    pub name: String,
    pub mac_address: String,
    pub ip_addresses: Vec<String>,
    pub is_up: bool,
    pub interface_type: String,
}

/// Airwaves OS configuration
#[derive(Debug, Serialize, Deserialize, Clone)]
pub struct AirwavesConfig {
    pub version: u32,
    pub device: DeviceConfig,
    pub station: StationConfig,
    pub network: NetworkConfig,
    pub services: ServicesConfig,
    #[serde(default)]
    pub aggregators: serde_json::Value,
    #[serde(default)]
    pub apps: serde_json::Value,
    /// Persisted hardware metadata and user labels. Physical USB identifiers
    /// remain authoritative for device access; this is UI/configuration state.
    #[serde(default = "empty_json_object")]
    pub hardware: serde_json::Value,
    /// UI / user preferences (theme, etc). Free-form so the control app can
    /// extend it without a schema change; persisted and included in backups.
    #[serde(default)]
    pub preferences: serde_json::Value,
}

#[derive(Debug, Serialize, Deserialize, Clone)]
pub struct DeviceConfig {
    pub id: String,
    pub name: String,
    pub hostname: String,
}

#[derive(Debug, Serialize, Deserialize, Clone, Default)]
pub struct StationConfig {
    pub latitude: f64,
    pub longitude: f64,
    pub altitude_m: i32,
    pub operator: String,
    /// How the position was set: `browser`, `ip`, `search`, `map`,
    /// `manual` or `netinstall`. Empty for configs from before 1.0.50.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub source: String,
    /// Uncertainty of the position in metres, when known (browser and IP
    /// detection report one).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub accuracy_m: Option<f64>,
    /// What other services are told (see `location.rs`).
    #[serde(default)]
    pub sharing: LocationSharing,
}

/// How much of the station position a destination gets.
#[derive(Debug, Serialize, Deserialize, Clone, Copy, PartialEq, Eq, Default)]
#[serde(rename_all = "lowercase")]
pub enum ShareLevel {
    #[default]
    Precise,
    /// Snapped to the middle of a grid cell `approx_km` wide.
    Approximate,
    /// No position at all.
    Hidden,
}

#[derive(Debug, Serialize, Deserialize, Clone, PartialEq)]
pub struct LocationSharing {
    /// The station position Airwaves OS reports to Airframes (station
    /// registration and the ATC audio feed).
    #[serde(default)]
    pub airframes: ShareLevel,
    /// The position filled into feeder apps for other networks (category
    /// `feeder`). Never hidden; MLAT needs it precise.
    #[serde(default)]
    pub feeders: ShareLevel,
    /// Grid size for approximate positions, in km.
    #[serde(default = "default_approx_km")]
    pub approx_km: u32,
}

fn default_approx_km() -> u32 {
    5
}

impl Default for LocationSharing {
    fn default() -> Self {
        Self {
            airframes: ShareLevel::Precise,
            feeders: ShareLevel::Precise,
            approx_km: default_approx_km(),
        }
    }
}

#[derive(Debug, Serialize, Deserialize, Clone)]
pub struct NetworkConfig {
    pub mode: String,
}

#[derive(Debug, Serialize, Deserialize, Clone)]
pub struct ServicesConfig {
    pub gateway: ServiceState,
    pub manager: ServiceState,
}

#[derive(Debug, Serialize, Deserialize, Clone)]
pub struct ServiceState {
    pub enabled: bool,
}

/// Data feed / aggregator configuration
#[derive(Debug, Serialize, Deserialize, Clone)]
pub struct FeedConfig {
    pub id: String,
    pub name: String,
    pub feed_type: String,
    pub protocol: String,
    pub host: String,
    pub port: u16,
    pub enabled: bool,
    #[serde(default)]
    pub api_key: Option<String>,
    #[serde(default)]
    pub app_id: Option<String>,
}

/// What changed in one version of a catalog app.
#[derive(Debug, Serialize, Deserialize, Clone, Default, PartialEq)]
pub struct AppVersionNote {
    pub version: String,
    /// YYYY-MM-DD.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub released: String,
    #[serde(default)]
    pub changes: Vec<String>,
}

/// App catalog entry
#[derive(Debug, Serialize, Deserialize, Clone, Default)]
pub struct CatalogApp {
    pub id: String,
    pub name: String,
    pub description: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub long_description: Option<String>,
    pub version: String,
    pub category: String,
    pub image: String,
    pub icon: Option<String>,
    pub ports: Vec<PortBinding>,
    pub requires_sdr: bool,
    pub sdr_types: Vec<SdrType>,
    /// Default environment variables passed to the container at install. User
    /// overrides from the install wizard are merged on top of these.
    #[serde(default)]
    pub env: std::collections::HashMap<String, String>,
    /// Optional wizard schema: fields the install dialog should prompt for.
    /// Each maps to an environment variable (or the special SDR assignment).
    #[serde(default)]
    pub config_fields: Vec<ConfigField>,
    /// Optional container command (exec form) for apps that take the SDR/options
    /// as CLI args rather than env (e.g. rtl_433 `-d :<serial>`). Each element
    /// may contain `{{ENV_KEY}}` tokens, substituted from the resolved env at
    /// install time. Empty = use the image's default command.
    #[serde(default)]
    pub command: Vec<String>,
    #[serde(default)]
    pub install_notes: Vec<String>,
    #[serde(default)]
    pub outputs: Vec<AppOutput>,
    #[serde(default)]
    pub suggested_feeds: Vec<SuggestedFeed>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub value_page: Option<AppValuePage>,
    #[serde(default)]
    pub bundled_features: Vec<AppBundledFeature>,
    #[serde(default)]
    pub links: Vec<AppLink>,
    /// Screenshots of the app's own web UI and of the Airwaves OS screens it
    /// brings, shown as a filmstrip on the catalog page. See docs/APP-SDK.md.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub screenshots: Vec<AppScreenshot>,
    /// Plain-language changes per app version, newest first, so an update
    /// can list everything between the installed version and the new one.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub changelog: Vec<AppVersionNote>,
    /// Extra mounts, Docker bind syntax ("source:target[:ro]"). A source of
    /// `{{APP_DIR}}` becomes the app's host config directory
    /// (/etc/airwaves/apps/<id>), created on install; any other source without
    /// a leading "/" is a named Docker volume that survives reinstalls.
    #[serde(default)]
    pub volumes: Vec<String>,
    /// In-memory mounts, Docker `--tmpfs` syntax ("/run:exec,size=64M").
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tmpfs: Vec<String>,
    /// Data this app needs from another app on the device, such as an ADS-B
    /// Beast stream for a feeder. See `app_sources.rs` and docs/APP-SDK.md.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub requires: Vec<AppRequirement>,
    /// Data this app can also use when the owner picks a source, such as UAT
    /// (978 MHz) for an ADS-B feeder. Same shape as `requires`; a blank host
    /// means none. Kept apart from `requires` because managers before 1.0.85
    /// refuse an app with any unset requirement.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub optional_inputs: Vec<AppRequirement>,
    /// Data this app serves to other apps on the device (the other half of
    /// `requires`).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub provides: Vec<AppProvides>,
    /// Signals this app decodes with a radio of its own, by the mode ids
    /// `xng::MODES` uses (`adsb`, `acars`, `ais`...). Guided setup offers the
    /// app for them. xng leaves it empty: its modes depend on the radio.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub decodes: Vec<String>,
}

/// AW-101. The enclosing requires/provides list sets the direction.
/// The existing kind identifies the wire format.
#[derive(Debug, Serialize, Deserialize, Clone, PartialEq, Eq)]
pub struct StreamCapability {
    pub version: u32,
    pub transport: String,
    pub radio: String,
    pub mode: String,
    pub origin: String,
}

/// Something an app needs another app to serve, such as an ADS-B source.
#[derive(Debug, Serialize, Deserialize, Clone, Default)]
pub struct AppRequirement {
    /// What is needed: `beast` (Mode S / ADS-B in Beast binary format), `uat`
    /// (dump978's raw 978 MHz messages), `uat_json` (the same, decoded), ...
    pub kind: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub capability: Option<StreamCapability>,
    /// Shown in the install flow, e.g. "ADS-B source".
    pub label: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    /// Env key that gets the source's host (container name or address).
    pub host_key: String,
    /// Env key that gets the source's port.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub port_key: Option<String>,
    /// Catalog apps that can serve it, best first. The first is recommended.
    #[serde(default)]
    pub providers: Vec<String>,
    /// Whether a source elsewhere on the network (host and port typed in)
    /// may be used instead of an app on this device.
    #[serde(default)]
    pub allow_custom: bool,
}

/// Something an app serves to other apps on the device.
#[derive(Debug, Serialize, Deserialize, Clone, Default)]
pub struct AppProvides {
    /// Same vocabulary as [`AppRequirement::kind`].
    pub kind: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub capability: Option<StreamCapability>,
    /// SemVer range for the image that actually serves this output.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub image_versions: Option<String>,
    /// Port inside the app network (the container's own port).
    pub port: u16,
}

#[derive(Debug, Serialize, Deserialize, Clone, Default)]
pub struct AppOutput {
    pub kind: String,
    pub label: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub protocol: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub port: Option<u16>,
}

#[derive(Debug, Serialize, Deserialize, Clone, Default)]
pub struct SuggestedFeed {
    pub id: String,
    pub name: String,
    pub feed_type: String,
    pub protocol: String,
    pub host: String,
    pub port: u16,
    #[serde(default = "default_true")]
    pub enabled: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
}

#[derive(Debug, Serialize, Deserialize, Clone, Default)]
pub struct AppValuePage {
    pub label: String,
    pub path: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
}

#[derive(Debug, Serialize, Deserialize, Clone, Default)]
pub struct AppBundledFeature {
    pub id: String,
    pub kind: String,
    pub label: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub entrypoint: Option<String>,
    /// For kind "web_app": the host port the app's own web UI listens on.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub port: Option<u16>,
}

/// One screenshot on the catalog page. `src` is a path served by the control
/// app (`/app-screenshots/<app>/<file>`) or an https URL.
#[derive(Debug, Serialize, Deserialize, Clone, Default)]
pub struct AppScreenshot {
    pub src: String,
    pub caption: String,
    /// Alt text; the caption is used when absent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub alt: Option<String>,
    /// The bundled feature this shows (its `id`), when it shows one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub feature: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub width: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub height: Option<u32>,
}

#[derive(Debug, Serialize, Deserialize, Clone, Default)]
pub struct AppLink {
    pub label: String,
    pub url: String,
}

fn default_true() -> bool {
    true
}

/// One configurable field shown in the pre-install wizard.
#[derive(Debug, Serialize, Deserialize, Clone)]
pub struct ConfigField {
    /// Environment variable this field sets (ignored when kind == "sdr").
    pub key: String,
    /// Human label shown in the form.
    pub label: String,
    /// Optional helper text.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub help: Option<String>,
    /// Field kind: "text" | "number" | "select" | "sdr".
    #[serde(default = "default_field_kind")]
    pub kind: String,
    /// For kind == "sdr": how the picked device is encoded into the env value.
    /// "soapy" → "driver=<drv>,serial=<serial>" (SoapySDR apps); "serial" →
    /// the bare serial (readsb/dump978-style apps). Defaults to "soapy".
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub format: Option<String>,
    /// Default value (prefilled in the form).
    #[serde(default)]
    pub default: String,
    /// Options for kind == "select".
    #[serde(default)]
    pub options: Vec<String>,
    /// Whether the field must be non-empty to proceed.
    #[serde(default)]
    pub required: bool,
}

fn default_field_kind() -> String {
    "text".to_string()
}

/// Decoded message from a decoder container, forwarded between nodes
#[derive(Debug, Serialize, Deserialize, Clone)]
pub struct DecodedMessage {
    pub id: String,
    pub timestamp: String,
    pub source_node: String,
    pub decoder: String,
    pub message_type: String,
    pub frequency: Option<String>,
    pub signal_level: Option<f64>,
    pub raw: String,
    #[serde(default)]
    pub metadata: serde_json::Value,
}

/// Forwarding configuration
#[derive(Debug, Serialize, Deserialize, Clone)]
pub struct ForwardingConfig {
    #[serde(default)]
    pub persist_queue: bool,
    pub enabled: bool,
    pub target_ip: String,
    pub target_port: u16,
    pub mode: ForwardingMode,
    pub decoders: Vec<String>,
}

#[derive(Debug, Serialize, Deserialize, Clone, PartialEq)]
#[serde(rename_all = "snake_case")]
pub enum ForwardingMode {
    /// Forward all decoded messages to the target
    All,
    /// Only forward specific decoder types
    Selective,
    /// Don't forward (standalone mode)
    Disabled,
}

/// Forwarding stats
#[derive(Debug, Serialize, Clone, Default)]
pub struct ForwardingStats {
    pub messages_forwarded: u64,
    pub messages_received: u64,
    pub messages_failed: u64,
    pub last_forwarded: Option<String>,
    pub last_received: Option<String>,
    pub connected_peers: usize,
}

// ----------------------------------------------------------------------------
// System updater
// ----------------------------------------------------------------------------

/// How important an available update is.
#[derive(Debug, Default, Serialize, Deserialize, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
#[serde(rename_all = "kebab-case")]
pub enum Severity {
    /// Optional, quality-of-life improvement.
    #[default]
    NiceToHave,
    /// Preferred; should be applied soon.
    Recommended,
    /// Necessary (security/compatibility); strongly urged.
    Required,
}

/// A single component entry inside the remote release manifest.
#[derive(Debug, Serialize, Deserialize, Clone)]
pub struct ManifestComponent {
    pub version: String,
    #[serde(default)]
    pub severity: Severity,
    /// Container image (manager/gateway).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub image: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tag: Option<String>,
    /// Control-app version bundled in the gateway image.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub control_app_version: Option<String>,
    /// Download URL for file components (compose/catalog), pinned to a tag.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    /// Expected sha256 of the downloaded file (lowercase hex).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sha256: Option<String>,
}

/// Optional base-OS section of the manifest.
#[derive(Debug, Serialize, Deserialize, Clone, Default)]
pub struct ManifestOs {
    /// Present when an in-place major Debian upgrade is offered.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub major_upgrade: Option<MajorUpgrade>,
    #[serde(default)]
    pub reboot_expected: bool,
}

#[derive(Debug, Serialize, Deserialize, Clone)]
pub struct MajorUpgrade {
    pub from: String,
    pub to: String,
    #[serde(default)]
    pub severity: Severity,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub guide_url: Option<String>,
}

/// The remote release manifest (releases/<channel>.json).
#[derive(Debug, Serialize, Deserialize, Clone)]
pub struct UpdateManifest {
    #[serde(default = "default_schema")]
    pub schema: u32,
    pub channel: String,
    pub os_version: String,
    #[serde(default)]
    pub codename: String,
    #[serde(default)]
    pub released: String,
    #[serde(default)]
    pub severity: Severity,
    #[serde(default)]
    pub min_os_version: String,
    #[serde(default)]
    pub summary: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub notes_url: Option<String>,
    pub components: std::collections::HashMap<String, ManifestComponent>,
    #[serde(default)]
    pub os: ManifestOs,
    /// Host files (userpatch scripts, systemd units, config) to sync onto the
    /// device during an update, so changes to userpatches reach deployed
    /// devices without a reflash.
    #[serde(default)]
    pub host_files: Vec<HostFile>,
}

/// A file delivered to the host filesystem as part of an update.
#[derive(Debug, Serialize, Deserialize, Clone)]
pub struct HostFile {
    /// Download URL. MUST be pinned to an immutable ref (a release tag), never
    /// a branch like `main`, so a single branch commit cannot push arbitrary
    /// root-owned code to deployed devices.
    pub url: String,
    /// Absolute destination path on the host. The host updater additionally
    /// rejects traversal and confines this to an allow-list of roots.
    pub dest: String,
    /// Optional octal mode string (e.g. "0755"); applied after write.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mode: Option<String>,
    /// Mandatory sha256 (lowercase hex). These files land as host root, so
    /// integrity verification is required — a manifest entry without one fails
    /// to deserialize rather than silently shipping unverified content.
    pub sha256: String,
}

fn default_schema() -> u32 {
    1
}

/// Per-component comparison of installed vs available.
#[derive(Debug, Serialize, Clone)]
pub struct ComponentUpdate {
    /// Component key: manager | gateway | control-app | compose | catalog.
    pub name: String,
    pub installed: String,
    pub available: String,
    pub update_available: bool,
    pub severity: Severity,
    /// "image" | "file" | "os".
    pub kind: String,
}

/// Snapshot of what is installed right now.
#[derive(Debug, Serialize, Clone, Default)]
pub struct InstalledVersions {
    pub os_version: String,
    pub os_codename: String,
    pub manager: String,
    pub control_app: String,
    pub compose: u32,
    pub catalog: u32,
    pub channel: String,
}

/// Result of an update check: installed state + available components.
#[derive(Debug, Serialize, Clone)]
pub struct UpdateStatus {
    pub installed: InstalledVersions,
    /// Target release version, if the manifest was reachable.
    pub available_os_version: Option<String>,
    pub components: Vec<ComponentUpdate>,
    /// Highest severity among available updates.
    pub highest_severity: Option<Severity>,
    pub update_available: bool,
    /// Count of upgradable apt packages on the host (None if not checked).
    pub os_packages_upgradable: Option<u32>,
    /// Offered major OS upgrade, if any.
    pub major_upgrade: Option<MajorUpgrade>,
    /// RFC3339 timestamp of when this check ran.
    pub last_checked: Option<String>,
    /// Populated when the manifest could not be fetched.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    /// Release notes for every version after the oldest installed component
    /// up to the target release, newest first (from `releases/notes.json`).
    #[serde(default)]
    pub release_notes: Vec<ReleaseNote>,
    /// Apps the pending catalog update adds, removes or changes the version of
    /// (installed catalog compared with the manifest's catalog).
    #[serde(default)]
    pub catalog_changes: Vec<CatalogChange>,
}

/// `releases/notes.json`: plain-language notes for each release.
#[derive(Debug, Serialize, Deserialize, Clone, Default)]
pub struct ReleaseNotesFile {
    #[serde(default)]
    pub releases: Vec<ReleaseNote>,
}

#[derive(Debug, Serialize, Deserialize, Clone, Default)]
pub struct ReleaseNote {
    pub version: String,
    /// YYYY-MM-DD; empty while the version is unreleased (dev builds).
    #[serde(default)]
    pub released: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(default)]
    pub summary: String,
    #[serde(default)]
    pub changes: Vec<ReleaseChange>,
}

#[derive(Debug, Serialize, Deserialize, Clone, Default)]
pub struct ReleaseChange {
    /// manager, control, catalog or system.
    pub area: String,
    pub text: String,
}

/// One app's change in a catalog update.
#[derive(Debug, Serialize, Clone, PartialEq)]
pub struct CatalogChange {
    pub id: String,
    pub name: String,
    /// added, removed or updated.
    pub change: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub from: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub to: Option<String>,
    /// True when this app is installed on the device.
    pub installed: bool,
    /// Updates: the target catalog's changelog for every version after
    /// `from` up to `to`, newest first.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub notes: Vec<AppVersionNote>,
}

/// What the manager asks the host updater to do (written to request.json).
#[derive(Debug, Serialize, Deserialize, Clone, Default)]
pub struct UpdateRequest {
    /// RFC3339 timestamp.
    pub requested_at: String,
    /// Components to apply: manager,gateway,compose,catalog,os_packages,os_major.
    pub components: Vec<String>,
    /// Resolved download details for file components.
    #[serde(default)]
    pub compose_url: Option<String>,
    #[serde(default)]
    pub compose_sha256: Option<String>,
    #[serde(default)]
    pub compose_version: Option<u32>,
    #[serde(default)]
    pub catalog_url: Option<String>,
    #[serde(default)]
    pub catalog_sha256: Option<String>,
    #[serde(default)]
    pub catalog_version: Option<u32>,
    /// Target codename for a major OS upgrade.
    #[serde(default)]
    pub os_major_to: Option<String>,
    /// Pinned container image refs (image + tag) so updates pull immutable
    /// version tags rather than `:latest`.
    #[serde(default)]
    pub manager_image: Option<String>,
    #[serde(default)]
    pub manager_tag: Option<String>,
    #[serde(default)]
    pub gateway_image: Option<String>,
    #[serde(default)]
    pub gateway_tag: Option<String>,
    /// Host files (userpatches) to sync during this update.
    #[serde(default)]
    pub host_files: Vec<HostFile>,
    /// Repair mode: re-pull the images CURRENTLY pinned in docker-compose.yml
    /// and force-recreate the stack at the installed versions, without changing
    /// any image tags. Used by "Force refresh".
    #[serde(default)]
    pub recreate: bool,
    /// The release's OS version (manifest `os_version`). After a successful
    /// container update the host updater writes it to /etc/airwaves-release
    /// when it is newer, so the installed version follows OTA updates instead
    /// of keeping the version stamped into the image.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub os_version: Option<String>,
}

/// Progress written by the host updater (status.json).
#[derive(Debug, Serialize, Deserialize, Clone, Default)]
pub struct UpdateProgress {
    /// idle | running | success | failed | rolled_back.
    pub state: String,
    /// Current phase label.
    pub phase: String,
    /// 0-100 best-effort.
    #[serde(default)]
    pub percent: u8,
    #[serde(default)]
    pub log: Vec<String>,
    #[serde(default)]
    pub reboot_required: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub started_at: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub finished_at: Option<String>,
}

/// Progress written by airwaves-install (status.json) when installing the live
/// system onto an internal disk. Same shape as UpdateProgress plus the target.
#[derive(Debug, Serialize, Deserialize, Clone, Default)]
pub struct InstallProgress {
    /// idle | running | success | failed.
    pub state: String,
    pub phase: String,
    #[serde(default)]
    pub percent: u8,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target: Option<String>,
    #[serde(default)]
    pub log: Vec<String>,
    #[serde(default)]
    pub reboot_required: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub started_at: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub finished_at: Option<String>,
}
