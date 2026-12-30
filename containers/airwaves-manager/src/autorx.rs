//! radiosonde_auto_rx (catalog id `radiosonde-auto-rx`): its settings file,
//! and following it so its sondes show up on the Map, the Radiosondes page
//! and Live messages.
//!
//! auto_rx (Project Horus, GPL) runs as its own container; nothing of it is
//! built into the manager. The manager only:
//!
//! - writes `station.cfg` from the app settings before the container starts
//!   ([`prepare`]). auto_rx reads it from `/opt/auto_rx/config` (the app
//!   directory) because the catalog starts it with `-c`.
//! - reads auto_rx's web interface inside the Docker network
//!   (`http://airwaves-radiosonde-auto-rx:5000`): `GET /get_telemetry_archive`
//!   (each sonde heard in the last two hours: latest frame and the path as
//!   `[lat, lon, alt]`), `GET /get_task_list` (what each SDR is doing) and
//!   `GET /get_version`.
//!
//! Every new frame seen in a poll becomes a Live messages row. The path has
//! no times, so the manager keeps its own timed track per sonde (points in
//! the archive that arrived between two polls share the time between them)
//! for the climb rate, the winds and the landing prediction. Predictions are
//! made on the device from the flight's own winds ([`predict`], the same
//! model as xng's sonde page); with SondeHub uploads on, SondeHub's
//! model-wind prediction is fetched too and shown in its place.

use std::collections::{BTreeMap, HashMap, VecDeque};
use std::sync::{LazyLock, Mutex};
use std::time::{Duration, Instant};

use axum::extract::State;
use axum::Json;
use chrono::{DateTime, Utc};
use serde::Serialize;
use serde_json::Value;

use crate::domain::{AirwavesConfig, CatalogApp, DecodedMessage};
use crate::error::AppError;
use crate::handlers::tracking::Vehicle;
use crate::ports::{ConfigPort, DockerPort};
use crate::ws::Event;
use crate::AppState;

pub const APP_ID: &str = "radiosonde-auto-rx";
/// Settings file name in the app directory.
pub const STATION_FILE: &str = "station.cfg";

pub const SDR_KEYS: [&str; 3] = [
    "AUTORX_SDR_SERIAL",
    "AUTORX_SDR2_SERIAL",
    "AUTORX_SDR3_SERIAL",
];
const SONDEHUB_KEY: &str = "AUTORX_SONDEHUB";
const CALLSIGN_KEY: &str = "AUTORX_CALLSIGN";
/// Keys that hold secrets: written to station.cfg only, never passed to the
/// container's environment (where `docker inspect` would show them).
const SECRET_KEYS: [&str; 3] = [
    "AUTORX_APRS_PASS",
    "AUTORX_SMTP_PASSWORD",
    "AUTORX_WEB_PASSWORD",
];

/// The only APRS servers auto_rx sends to (it refuses the wider APRS-IS).
const APRS_SERVERS: [&str; 2] = ["radiosondy.info", "wettersonde.net"];
const SONDEHUB_URL: &str = "https://api.v2.sondehub.org";
const POLL_ACTIVE: Duration = Duration::from_secs(3);
const POLL_IDLE: Duration = Duration::from_secs(10);
const POLL_OFFLINE: Duration = Duration::from_secs(30);
/// Sondes not heard for this long leave the Map (auto_rx keeps them two hours).
const MAP_MAX_AGE_S: i64 = 30 * 60;
/// Frames kept for the Radiosondes page.
const FRAMES_CAP: usize = 300;
const BUFFER_CAP: usize = 1000;
const FEET_PER_METER: f64 = 3.28084;
const KNOTS_PER_MS: f64 = 1.943_84;

/// auto_rx's web interface inside the Docker network; `AIRWAVES_AUTORX_URL`
/// overrides it (development outside Docker).
fn base_url() -> String {
    std::env::var("AIRWAVES_AUTORX_URL")
        .ok()
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| format!("http://airwaves-{APP_ID}:5000"))
}

// ---------------------------------------------------------------------------
// Settings
// ---------------------------------------------------------------------------

fn get(env: &HashMap<String, String>, k: &str) -> String {
    env.get(k).map(|v| v.trim().to_string()).unwrap_or_default()
}

fn on(env: &HashMap<String, String>, k: &str) -> bool {
    matches!(
        get(env, k).to_ascii_lowercase().as_str(),
        "true" | "1" | "yes" | "on"
    )
}

fn number(env: &HashMap<String, String>, k: &str, default: f64) -> Result<f64, String> {
    let v = get(env, k);
    if v.is_empty() {
        return Ok(default);
    }
    v.parse::<f64>()
        .ok()
        .filter(|x| x.is_finite())
        .ok_or_else(|| format!("{k}: \"{v}\" is not a number."))
}

/// A comma separated list of MHz values as auto_rx's JSON list.
fn freq_list(env: &HashMap<String, String>, k: &str, label: &str) -> Result<String, String> {
    let mut out = Vec::new();
    for part in get(env, k)
        .split([',', ' ', ';'])
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        let f: f64 = part
            .parse()
            .ok()
            .filter(|f: &f64| (24.0..=1800.0).contains(f))
            .ok_or_else(|| {
                format!("{label}: \"{part}\" is not a frequency in MHz, e.g. 401.500.")
            })?;
        out.push(format!("{f:.3}"));
    }
    Ok(format!("[{}]", out.join(", ")))
}

/// Values go into an INI file one per line, so no line breaks. auto_rx reads
/// it with `RawConfigParser`, which doesn't interpolate: `%` stays as is.
fn ini_safe(label: &str, v: &str) -> Result<String, String> {
    if v.contains(['\n', '\r']) {
        return Err(format!("{label} can't contain line breaks."));
    }
    Ok(v.to_string())
}

fn host_ok(v: &str) -> bool {
    !v.is_empty()
        && v.len() <= 253
        && v.chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | ':' | '[' | ']' | '_'))
}

fn port(env: &HashMap<String, String>, k: &str, default: u16, label: &str) -> Result<u16, String> {
    let v = get(env, k);
    if v.is_empty() {
        return Ok(default);
    }
    v.parse::<u16>()
        .ok()
        .filter(|p| *p > 0)
        .ok_or_else(|| format!("{label}: \"{v}\" is not a port number."))
}

fn email_ok(v: &str) -> bool {
    let v = v.trim();
    v.len() <= 254
        && v.split_once('@')
            .is_some_and(|(a, b)| !a.is_empty() && b.contains('.'))
}

/// Callsigns that mean "not set".
fn placeholder_call(c: &str) -> bool {
    matches!(
        c.to_ascii_uppercase().as_str(),
        "" | "CHANGEME" | "N0CALL" | "NOCALL" | "MYCALL" | "AUTO_RX"
    )
}

/// APRS-IS takes CALL or CALL-SSID; a licensed call has a digit.
fn amateur_call(c: &str) -> bool {
    let (base, ssid) = c.split_once('-').unwrap_or((c, "A"));
    (3..=6).contains(&base.len())
        && base.chars().all(|c| c.is_ascii_alphanumeric())
        && base.chars().any(|c| c.is_ascii_digit())
        && (1..=2).contains(&ssid.len())
        && ssid.chars().all(|c| c.is_ascii_alphanumeric())
        && !placeholder_call(base)
}

/// The radios auto_rx is given, in order (bare serials).
pub fn radios(env: &HashMap<String, String>) -> Vec<String> {
    SDR_KEYS
        .iter()
        .map(|k| get(env, k))
        .filter(|s| !s.is_empty())
        .collect()
}

/// Where the station is, as auto_rx gets it, and whether auto_rx may upload it.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct StationPosition {
    pub lat: f64,
    pub lon: f64,
    pub alt: f64,
    /// SondeHub and APRS see it (feeder sharing is not hidden).
    pub share: bool,
}

/// The station position for auto_rx. Uploads see what feeder networks are
/// allowed to see; with every upload off it is only used on the device
/// (distances, the rotator, landing alerts), so the exact one is given.
pub fn station_position(
    env: &HashMap<String, String>,
    config: &AirwavesConfig,
) -> Option<StationPosition> {
    use crate::domain::ShareLevel;
    use crate::location::shared_position;
    let s = &config.station;
    let uploads = on(env, SONDEHUB_KEY) || on(env, "AUTORX_APRS");
    let (level, share) = if uploads {
        match s.sharing.feeders {
            ShareLevel::Hidden => (ShareLevel::Precise, false),
            l => (l, true),
        }
    } else {
        (ShareLevel::Precise, false)
    };
    let (lat, lon) = shared_position(s, level)?;
    Some(StationPosition {
        lat,
        lon,
        alt: f64::from(s.altitude_m),
        share,
    })
}

/// auto_rx's `station.cfg` for these settings. Every option auto_rx reads is
/// written, so its own defaults never surprise anyone.
pub fn render_station_cfg(
    env: &HashMap<String, String>,
    pos: Option<StationPosition>,
) -> Result<String, String> {
    let sdrs = radios(env);
    if sdrs.is_empty() {
        return Err("Pick the RTL-SDR auto_rx should use.".into());
    }
    let mut seen = std::collections::HashSet::new();
    for s in &sdrs {
        if !seen.insert(s.to_ascii_lowercase()) {
            return Err(format!("SDR {s} is picked twice."));
        }
        if !s
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.' | ':'))
        {
            return Err(format!("\"{s}\" is not an SDR serial."));
        }
    }
    let gain = number(env, "AUTORX_GAIN", -1.0)?;
    if !(-1.0..=60.0).contains(&gain) {
        return Err("Gain is -1 (automatic) or 0 to 60 dB.".into());
    }
    let ppm = number(env, "AUTORX_PPM", 0.0)?;
    if !(-200.0..=200.0).contains(&ppm) {
        return Err("Frequency correction is -200 to 200 ppm.".into());
    }
    // Compared as written to station.cfg (3 decimals), so 400.0001 and
    // 400.0004 can't pass as a range and land as the same frequency.
    let mhz3 = |f: f64| (f * 1000.0).round() / 1000.0;
    let min_f = mhz3(number(env, "AUTORX_MIN_FREQ", 400.05)?);
    let max_f = mhz3(number(env, "AUTORX_MAX_FREQ", 406.0)?);
    if !(min_f < max_f && (24.0..=1800.0).contains(&min_f) && (24.0..=1800.0).contains(&max_f)) {
        return Err("The scan range needs a lowest frequency below the highest, in MHz (e.g. 400.05 to 406.0).".into());
    }
    let only_scan = freq_list(env, "AUTORX_ONLY_SCAN", "Only these frequencies")?;
    let never_scan = freq_list(env, "AUTORX_NEVER_SCAN", "Skip these frequencies")?;
    let always_scan = freq_list(env, "AUTORX_ALWAYS_SCAN", "Also check these frequencies")?;

    let callsign = get(env, CALLSIGN_KEY).to_ascii_uppercase();
    if callsign.len() > 20
        || !callsign
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '/'))
    {
        return Err("The callsign or station name can have letters, digits, - _ and /, up to 20 characters.".into());
    }
    let sondehub = on(env, SONDEHUB_KEY);
    if sondehub && placeholder_call(&callsign) {
        return Err("Set a callsign or station name for SondeHub uploads.".into());
    }
    let sondehub_email = get(env, "AUTORX_SONDEHUB_EMAIL");
    if !sondehub_email.is_empty() && !email_ok(&sondehub_email) {
        return Err("The SondeHub contact e-mail doesn't look like an address.".into());
    }

    let aprs = on(env, "AUTORX_APRS");
    let mut aprs_user = get(env, "AUTORX_APRS_USER").to_ascii_uppercase();
    if aprs_user.is_empty() {
        aprs_user = callsign.clone();
    }
    let aprs_pass = get(env, "AUTORX_APRS_PASS");
    let aprs_server = {
        let s = get(env, "AUTORX_APRS_SERVER");
        if s.is_empty() {
            "radiosondy.info".to_string()
        } else {
            s
        }
    };
    if aprs {
        if !amateur_call(&aprs_user) {
            return Err(format!("APRS needs an amateur radio callsign, for example KE7ABC-11 (got \"{aprs_user}\")."));
        }
        if aprs_pass.is_empty()
            || !aprs_pass.chars().all(|c| c.is_ascii_digit())
            || aprs_pass.len() > 5
        {
            return Err("APRS needs your APRS-IS passcode (a number of up to 5 digits).".into());
        }
        if !APRS_SERVERS.contains(&aprs_server.as_str()) {
            return Err(format!("auto_rx sends APRS only to {} (got \"{aprs_server}\").", APRS_SERVERS.join(" or ")));
        }
    }

    let summary_host = get(env, "AUTORX_SUMMARY_HOST");
    if !summary_host.is_empty() && !host_ok(&summary_host) {
        return Err(
            "The ChaseMapper / OziMux address isn't a valid host name or IP address.".into(),
        );
    }
    let summary_port = port(
        env,
        "AUTORX_SUMMARY_PORT",
        55673,
        "ChaseMapper / OziMux port",
    )?;

    let email = on(env, "AUTORX_EMAIL");
    let email_to = get(env, "AUTORX_EMAIL_TO");
    let email_from = get(env, "AUTORX_EMAIL_FROM");
    let smtp = get(env, "AUTORX_SMTP_SERVER");
    let smtp_port = port(env, "AUTORX_SMTP_PORT", 587, "SMTP port")?;
    let security = match get(env, "AUTORX_SMTP_SECURITY")
        .to_ascii_uppercase()
        .as_str()
    {
        "" | "TLS" => "TLS",
        "SSL" => "SSL",
        "NONE" => "None",
        other => {
            return Err(format!(
                "SMTP security is TLS, SSL or None (got \"{other}\")."
            ))
        }
    };
    let smtp_login = get(env, "AUTORX_SMTP_LOGIN");
    let smtp_password = get(env, "AUTORX_SMTP_PASSWORD");
    let landing_km = number(env, "AUTORX_EMAIL_LANDING_KM", 30.0)?;
    if email {
        if email_to.is_empty() || !email_to.split(',').all(email_ok) {
            return Err("Give the address the alerts go to.".into());
        }
        if !email_ok(&email_from) {
            return Err("Give the address the alerts come from.".into());
        }
        if !host_ok(&smtp) {
            return Err("Give the SMTP server that sends the alerts.".into());
        }
        if !(1.0..=1000.0).contains(&landing_km) {
            return Err("The nearby landing distance is 1 to 1000 km.".into());
        }
    }

    let rotator = on(env, "AUTORX_ROTATOR");
    let rot_host = get(env, "AUTORX_ROTATOR_HOST");
    let rot_port = port(env, "AUTORX_ROTATOR_PORT", 4533, "rotctld port")?;
    let home_az = number(env, "AUTORX_ROTATOR_HOME_AZ", 0.0)?;
    let home_el = number(env, "AUTORX_ROTATOR_HOME_EL", 0.0)?;
    if rotator {
        if sdrs.len() > 1 {
            // auto_rx refuses to start with a rotator and more than one SDR.
            return Err("The rotator works only with one SDR: pick a single radio or turn the rotator off.".into());
        }
        if !host_ok(&rot_host) {
            return Err("Give the address of the computer running rotctld.".into());
        }
        if !(0.0..=360.0).contains(&home_az) || !(0.0..=90.0).contains(&home_el) {
            return Err(
                "The rotator's home is 0-360 degrees azimuth and 0-90 degrees elevation.".into(),
            );
        }
    }

    let web_control = on(env, "AUTORX_WEB_CONTROL");
    let web_password = get(env, "AUTORX_WEB_PASSWORD");
    if web_control && web_password.len() < 6 {
        return Err("Web control needs a password of at least 6 characters.".into());
    }

    let (lat, lon, alt, share) = match pos {
        Some(p) => (p.lat, p.lon, p.alt, p.share),
        None => (0.0, 0.0, 0.0, false),
    };
    if pos.is_none() && (sondehub || aprs) {
        return Err(
            "Set the station location in Settings first: SondeHub and APRS uploads need it.".into(),
        );
    }
    let tf = |b: bool| if b { "True" } else { "False" };
    let callsign_cfg = if placeholder_call(&callsign) {
        "AIRWAVES".to_string()
    } else {
        callsign.clone()
    };

    let mut s = String::new();
    let mut line = |l: &str| {
        s.push_str(l);
        s.push('\n');
    };
    line("# Written by Airwaves OS from the radiosonde_auto_rx app settings.");
    line("# Change them in Airwaves OS: edits here are replaced when the app is re-applied.");
    line("");
    line("[sdr]");
    line("sdr_type = RTLSDR");
    line(&format!("sdr_quantity = {}", sdrs.len()));
    line("sdr_hostname = localhost");
    line("sdr_port = 5555");
    for (i, serial) in sdrs.iter().enumerate() {
        line("");
        line(&format!("[sdr_{}]", i + 1));
        line(&format!("device_idx = {serial}"));
        line(&format!("ppm = {}", ppm.round() as i64));
        line(&format!(
            "gain = {}",
            if gain < 0.0 {
                "-1".to_string()
            } else {
                format!("{gain:.1}")
            }
        ));
        line(&format!("bias = {}", tf(on(env, "AUTORX_BIAS"))));
    }
    line("");
    line("[search_params]");
    line(&format!("min_freq = {min_f:.3}"));
    line(&format!("max_freq = {max_f:.3}"));
    line("rx_timeout = 180");
    line(&format!("only_scan = {only_scan}"));
    line(&format!("never_scan = {never_scan}"));
    line(&format!("always_scan = {always_scan}"));
    line("always_decode = []");
    line("");
    line("[location]");
    line(&format!("station_lat = {lat:.6}"));
    line(&format!("station_lon = {lon:.6}"));
    line(&format!("station_alt = {alt:.0}"));
    line("gpsd_enabled = False");
    line("gpsd_host = localhost");
    line("gpsd_port = 2947");
    line("");
    line("[habitat]");
    line(&format!(
        "uploader_callsign = {}",
        ini_safe("Callsign", &callsign_cfg)?
    ));
    line(&format!("upload_listener_position = {}", tf(share)));
    line("uploader_antenna = Airwaves OS");
    line("");
    line("[sondehub]");
    line(&format!("sondehub_enabled = {}", tf(sondehub)));
    line("sondehub_upload_rate = 15");
    line(&format!(
        "sondehub_contact_email = {}",
        if sondehub_email.is_empty() {
            "none@none.com".to_string()
        } else {
            ini_safe("Contact e-mail", &sondehub_email)?
        }
    ));
    line("");
    line("[aprs]");
    line(&format!("aprs_enabled = {}", tf(aprs)));
    line(&format!(
        "aprs_user = {}",
        if aprs_user.is_empty() {
            "N0CALL".to_string()
        } else {
            ini_safe("APRS callsign", &aprs_user)?
        }
    ));
    line(&format!(
        "aprs_pass = {}",
        // Checked above when APRS is on; with APRS off a value that isn't a
        // passcode is never written.
        if aprs_pass.is_empty() || !aprs_pass.chars().all(|c| c.is_ascii_digit()) || aprs_pass.len() > 5 {
            "00000"
        } else {
            &aprs_pass
        }
    ));
    line("upload_rate = 30");
    line(&format!(
        "aprs_server = {}",
        if APRS_SERVERS.contains(&aprs_server.as_str()) {
            aprs_server.as_str()
        } else {
            APRS_SERVERS[0]
        }
    ));
    line("aprs_port = 14580");
    line(&format!(
        "station_beacon_enabled = {}",
        tf(aprs && share && on(env, "AUTORX_APRS_BEACON"))
    ));
    line("station_beacon_rate = 30");
    line("station_beacon_comment = radiosonde_auto_rx SondeGate v<version>");
    line("station_beacon_icon = /`");
    line("aprs_object_id = <id>");
    line("aprs_use_custom_object_id = False");
    line("aprs_custom_comment = Clb=<vel_v> t=<temp> h=<humidity> p=<pressure> <freq> Type=<type> ser=<id> Radiosonde");
    line("");
    line("[oziplotter]");
    line(&format!(
        "payload_summary_enabled = {}",
        tf(!summary_host.is_empty())
    ));
    line(&format!(
        "payload_summary_host = {}",
        if summary_host.is_empty() {
            "<broadcast>"
        } else {
            &summary_host
        }
    ));
    line(&format!("payload_summary_port = {summary_port}"));
    line("");
    line("[email]");
    line(&format!("email_enabled = {}", tf(email)));
    line(&format!(
        "launch_notifications = {}",
        tf(on(env, "AUTORX_EMAIL_LAUNCH") || get(env, "AUTORX_EMAIL_LAUNCH").is_empty())
    ));
    line(&format!(
        "landing_notifications = {}",
        tf(on(env, "AUTORX_EMAIL_LANDING") || get(env, "AUTORX_EMAIL_LANDING").is_empty())
    ));
    line("encrypted_sonde_notifications = True");
    line(&format!(
        "landing_range_threshold = {}",
        landing_km.round() as i64
    ));
    line("landing_altitude_threshold = 1000");
    line("error_notifications = False");
    line(&format!(
        "smtp_server = {}",
        if host_ok(&smtp) { &smtp } else { "localhost" }
    ));
    line(&format!("smtp_port = {smtp_port}"));
    line(&format!(
        "smtp_authentication = {}",
        if smtp_login.is_empty() && security == "None" {
            "None"
        } else {
            security
        }
    ));
    line(&format!(
        "smtp_login = {}",
        if smtp_login.is_empty() {
            "None".to_string()
        } else {
            ini_safe("SMTP user name", &smtp_login)?
        }
    ));
    line(&format!(
        "smtp_password = {}",
        if smtp_password.is_empty() {
            "None".to_string()
        } else {
            ini_safe("SMTP password", &smtp_password)?
        }
    ));
    line(&format!(
        "from = {}",
        if email_from.is_empty() {
            "sonde@localhost".to_string()
        } else {
            ini_safe("From address", &email_from)?
        }
    ));
    line(&format!(
        "to = {}",
        if email_to.is_empty() {
            "someone@example.com".to_string()
        } else {
            ini_safe("To address", &email_to)?
        }
    ));
    line("subject = <type> Sonde launch detected on <freq>: <id>");
    line("nearby_landing_subject = Nearby Radiosonde Landing Detected - <id>");
    line("");
    line("[rotator]");
    line(&format!("rotator_enabled = {}", tf(rotator)));
    line("update_rate = 30");
    line("rotation_threshold = 5.0");
    line(&format!(
        "rotator_hostname = {}",
        if !host_ok(&rot_host) {
            "127.0.0.1"
        } else {
            &rot_host
        }
    ));
    line(&format!("rotator_port = {rot_port}"));
    line(&format!(
        "rotator_homing_enabled = {}",
        tf(on(env, "AUTORX_ROTATOR_HOMING"))
    ));
    line("rotator_homing_delay = 10");
    line(&format!("rotator_home_azimuth = {home_az:.1}"));
    line(&format!("rotator_home_elevation = {home_el:.1}"));
    line(&format!(
        "azimuth_only = {}",
        tf(on(env, "AUTORX_ROTATOR_AZ_ONLY"))
    ));
    line("");
    line("[logging]");
    line("per_sonde_log = True");
    line("save_system_log = False");
    line("enable_debug_logging = False");
    line("save_cal_data = False");
    line("");
    line("[web]");
    line("web_host = 0.0.0.0");
    line("web_port = 5000");
    line("archive_age = 120");
    line(&format!("web_control = {}", tf(web_control)));
    line(&format!(
        "web_password = {}",
        if web_password.is_empty() {
            "none".to_string()
        } else {
            ini_safe("Web control password", &web_password)?
        }
    ));
    line("kml_refresh_rate = 10");
    line("");
    line("[debugging]");
    line("save_detection_audio = False");
    line("save_decode_audio = False");
    line("save_decode_iq = False");
    line("save_raw_hex = False");
    line("");
    line("[advanced]");
    line("search_step = 800");
    line("snr_threshold = 10");
    line("max_peaks = 10");
    line("min_distance = 1000");
    line("scan_dwell_time = 20");
    line("detect_dwell_time = 5");
    line("scan_delay = 10");
    line("quantization = 10000");
    line("decoder_spacing_limit = 15000");
    line("temporary_block_time = 120");
    line("max_async_scan_workers = 4");
    line("synchronous_upload = True");
    line("payload_id_valid = 3");
    line("sdr_fm_path = rtl_fm");
    line("sdr_power_path = rtl_power");
    line("ss_iq_path = ./ss_iq");
    line("ss_power_path = ./ss_power");
    for t in ["rs41", "rs92", "dfm", "m10", "lms6-400", "imet54", "meisei"] {
        line(&format!("{t}_experimental = True"));
    }
    line("lms6-1680_experimental = False");
    line("mrz_experimental = False");
    line("ngp_tweak = False");
    line("wideband_sondes = False");
    line("close_on_encrypted = True");
    line("exclude_types = [\"IMET1AB\",\"C34C50\"]");
    line("");
    line("[filtering]");
    line("max_altitude = 50000");
    line("max_radius_km = 1000");
    line("min_radius_km = 0");
    line("radius_temporary_block = False");
    line("sonde_time_threshold = 3");
    line("enable_realtime_filter = True");
    line("max_velocity = 300");
    Ok(s)
}

/// One install or re-apply of auto_rx at a time: each writes station.cfg
/// and then re-creates the container from it.
static APPLY: LazyLock<std::sync::Arc<tokio::sync::Mutex<()>>> =
    LazyLock::new(Default::default);

/// station.cfg as written for one install or re-apply. Until [`commit`]
/// (called once the container is up), dropping it puts the previous file
/// back, so a failed Docker step leaves the running container's settings on
/// disk. It holds the apply lock for that time.
///
/// [`commit`]: StationCfg::commit
pub struct StationCfg {
    path: std::path::PathBuf,
    previous: Option<Vec<u8>>,
    done: bool,
    _lock: tokio::sync::OwnedMutexGuard<()>,
}

impl StationCfg {
    pub fn commit(mut self) {
        self.done = true;
    }
}

impl Drop for StationCfg {
    fn drop(&mut self) {
        if self.done {
            return;
        }
        let restored = match &self.previous {
            Some(bytes) => write_private(&self.path, bytes),
            None => std::fs::remove_file(&self.path).or_else(|e| {
                if e.kind() == std::io::ErrorKind::NotFound {
                    Ok(())
                } else {
                    Err(e)
                }
            }),
        };
        match restored {
            Ok(()) => tracing::info!("auto_rx: kept the previous station.cfg (the container was not re-created)"),
            Err(e) => tracing::warn!("auto_rx: restoring the previous station.cfg failed: {e}"),
        }
    }
}

/// Replace `path` atomically with `bytes`, readable only by its owner: a new
/// file of our own (unique name, created exclusively, mode 0600 from the
/// start), synced, then renamed over `path`.
pub(crate) fn write_private(path: &std::path::Path, bytes: &[u8]) -> std::io::Result<()> {
    use std::io::Write;
    static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let dir = path.parent().unwrap_or(std::path::Path::new("."));
    let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("file");
    let tmp = dir.join(format!(
        ".{name}.{}.{}.tmp",
        std::process::id(),
        SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
    ));
    let mut opts = std::fs::OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let result = (|| {
        let mut f = opts.open(&tmp)?;
        f.write_all(bytes)?;
        f.sync_all()?;
        std::fs::rename(&tmp, path)
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    result
}

/// The station.cfg these settings make, or why they can't be used. Writes
/// nothing, so it can run before a radio is taken from another app.
pub fn check(app: &CatalogApp, config: &AirwavesConfig) -> Result<String, AppError> {
    render_station_cfg(&app.env, station_position(&app.env, config)).map_err(AppError::BadRequest)
}

/// Write auto_rx's station.cfg before its container is (re)created. Errors
/// are the person's to fix (a missing callsign, a bad address). Commit the
/// result once the container is up; dropping it restores the old file.
pub async fn prepare(app: &CatalogApp, config: &AirwavesConfig) -> Result<StationCfg, AppError> {
    let cfg = check(app, config)?;
    let lock = APPLY.clone().lock_owned().await;
    let dir = crate::xng::apps_dir().join(APP_ID);
    std::fs::create_dir_all(&dir)
        .map_err(|e| AppError::Internal(format!("create {}: {e}", dir.display())))?;
    let path = dir.join(STATION_FILE);
    let previous = match std::fs::read(&path) {
        Ok(b) => Some(b),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
        Err(e) => return Err(AppError::Internal(format!("read {}: {e}", path.display()))),
    };
    write_private(&path, cfg.as_bytes())
        .map_err(|e| AppError::Internal(format!("write {}: {e}", path.display())))?;
    crate::sdr::raise_usbfs_limit();
    Ok(StationCfg {
        path,
        previous,
        done: false,
        _lock: lock,
    })
}

/// The app's environment without its secrets (they live in station.cfg).
pub fn strip_secrets(env: &mut HashMap<String, String>) {
    env.retain(|k, _| !SECRET_KEYS.contains(&k.as_str()));
}

// ---------------------------------------------------------------------------
// Sonde ids
// ---------------------------------------------------------------------------

/// The serial SondeHub (and xng) use for a sonde auto_rx names `id`: auto_rx
/// puts a type prefix in front of several types (`DFM-12345678`,
/// `M10-...`, `IMET-...`); Vaisala ids have none.
pub fn serial_of(id: &str) -> String {
    let id = id.trim();
    match id.split_once('-') {
        Some((prefix, rest))
            if !rest.is_empty()
                && prefix.len() <= 7
                && prefix.chars().any(|c| c.is_ascii_alphabetic())
                && !prefix.chars().all(|c| c.is_ascii_digit()) =>
        {
            rest.to_string()
        }
        _ => id.to_string(),
    }
}

/// Key for matching one sonde across decoders: the serial, upper case,
/// letters and digits only.
pub fn match_key(id: &str) -> String {
    serial_of(id)
        .chars()
        .filter(|c| c.is_ascii_alphanumeric())
        .collect::<String>()
        .to_ascii_uppercase()
}

// ---------------------------------------------------------------------------
// Landing prediction (from the flight's own track)
// ---------------------------------------------------------------------------

pub mod predict {
    //! Offline landing prediction: winds from the flight's own track
    //! (250 m layers), a parachute whose fall rate grows with thinner air,
    //! and a climbing sonde carried up to an assumed burst first. The same
    //! model as xng's sonde page, so both show the same kind of answer.

    use chrono::{DateTime, Duration, Utc};
    use serde::Serialize;

    const LAYER_M: f64 = 250.0;
    const STEP_S: f64 = 10.0;
    const KEEP_EVERY: usize = 3;
    pub const DEFAULT_DESCENT_MS: f64 = 5.0;
    pub const DEFAULT_BURST_M: f64 = 30_000.0;
    const EARTH_R: f64 = 6_371_000.0;

    #[derive(Debug, Clone, Copy, PartialEq)]
    pub struct Point {
        pub t: DateTime<Utc>,
        pub lat: f64,
        pub lon: f64,
        pub alt: f64,
    }

    #[derive(Debug, Clone, Serialize, PartialEq)]
    pub struct Prediction {
        /// `local` (this device) or `sondehub`.
        pub source: String,
        pub made_at: DateTime<Utc>,
        pub landing_lat: f64,
        pub landing_lon: f64,
        pub landing_alt: f64,
        #[serde(skip_serializing_if = "Option::is_none")]
        pub landing_time: Option<DateTime<Utc>>,
        #[serde(skip_serializing_if = "Option::is_none")]
        pub burst_alt: Option<f64>,
        #[serde(skip_serializing_if = "Option::is_none")]
        pub burst_lat: Option<f64>,
        #[serde(skip_serializing_if = "Option::is_none")]
        pub burst_lon: Option<f64>,
        #[serde(skip_serializing_if = "Option::is_none")]
        pub descent_rate: Option<f64>,
        /// `[lat, lon, alt]` along the predicted path.
        pub path: Vec<[f64; 3]>,
    }

    /// Air density relative to sea level (International Standard Atmosphere).
    pub fn density_ratio(alt_m: f64) -> f64 {
        let h = alt_m.clamp(-500.0, 50_000.0);
        let trop = |h: f64| (1.0f64 - 2.255_77e-5 * h).powf(4.255_88);
        if h <= 11_000.0 {
            trop(h)
        } else {
            trop(11_000.0) * (-(h - 11_000.0) / 6_341.6).exp()
        }
    }

    fn descent_at(sea_ms: f64, alt: f64) -> f64 {
        sea_ms / density_ratio(alt).sqrt()
    }

    pub fn offset_m(lat1: f64, lon1: f64, lat2: f64, lon2: f64) -> (f64, f64) {
        let mut dlon = lon2 - lon1;
        if dlon > 180.0 {
            dlon -= 360.0;
        } else if dlon < -180.0 {
            dlon += 360.0;
        }
        let lat_mid = ((lat1 + lat2) / 2.0).to_radians();
        (
            dlon.to_radians() * EARTH_R * lat_mid.cos(),
            (lat2 - lat1).to_radians() * EARTH_R,
        )
    }

    pub fn move_by(lat: f64, lon: f64, east: f64, north: f64) -> (f64, f64) {
        let lat2 = lat + (north / EARTH_R).to_degrees();
        let mut lon2 = lon + (east / (EARTH_R * lat.to_radians().cos().max(0.01))).to_degrees();
        if lon2 > 180.0 {
            lon2 -= 360.0;
        } else if lon2 < -180.0 {
            lon2 += 360.0;
        }
        (lat2.clamp(-90.0, 90.0), lon2)
    }

    /// Mean wind (east, north m/s) per altitude layer.
    struct Winds(Vec<Option<(f64, f64)>>);

    impl Winds {
        fn from_track(points: &[Point]) -> Self {
            let mut sum: Vec<(f64, f64, u32)> = Vec::new();
            let mut i = 0;
            while i < points.len() {
                let a = &points[i];
                // Pairs at least 20 s apart, so GPS noise averages out.
                let Some(j) = (i + 1..points.len())
                    .find(|&j| (points[j].t - a.t).num_milliseconds() >= 20_000)
                else {
                    break;
                };
                let b = &points[j];
                let dt = (b.t - a.t).num_milliseconds() as f64 / 1000.0;
                if dt > 0.0 && dt < 600.0 {
                    let (e, n) = offset_m(a.lat, a.lon, b.lat, b.lon);
                    let (u, v) = (e / dt, n / dt);
                    if u.hypot(v) < 120.0 {
                        let layer = (((a.alt + b.alt) / 2.0).max(0.0) / LAYER_M) as usize;
                        if sum.len() <= layer {
                            sum.resize(layer + 1, (0.0, 0.0, 0));
                        }
                        sum[layer].0 += u;
                        sum[layer].1 += v;
                        sum[layer].2 += 1;
                    }
                }
                i = j;
            }
            Winds(
                sum.into_iter()
                    .map(|(u, v, n)| (n > 0).then(|| (u / n as f64, v / n as f64)))
                    .collect(),
            )
        }

        fn at(&self, alt: f64) -> (f64, f64) {
            let want = (alt.max(0.0) / LAYER_M) as usize;
            let mut best: Option<(usize, (f64, f64))> = None;
            for (k, w) in self.0.iter().enumerate() {
                if let Some(w) = w {
                    let d = k.abs_diff(want);
                    if best.is_none_or(|(bd, _)| d < bd) {
                        best = Some((d, *w));
                    }
                }
            }
            best.map(|(_, w)| w).unwrap_or((0.0, 0.0))
        }
    }

    /// Mean vertical rate over the last `secs` of the track.
    pub fn recent_rate(points: &[Point], secs: i64) -> Option<f64> {
        let last = points.last()?;
        let first = points
            .iter()
            .rev()
            .take_while(|p| (last.t - p.t).num_seconds() <= secs)
            .last()?;
        let dt = (last.t - first.t).num_milliseconds() as f64 / 1000.0;
        (dt >= 5.0).then(|| (last.alt - first.alt) / dt)
    }

    fn round6(x: f64) -> f64 {
        (x * 1e6).round() / 1e6
    }

    /// Predict the landing, or `None` with too little track.
    pub fn predict(
        points: &[Point],
        descending: bool,
        ground_alt: f64,
        burst_alt: f64,
    ) -> Option<Prediction> {
        let last = points.last()?;
        if points.len() < 10 {
            return None;
        }
        let winds = Winds::from_track(points);
        let rate = recent_rate(points, if descending { 20 } else { 60 })?;
        let mut path = Vec::new();
        let (mut lat, mut lon, mut alt) = (last.lat, last.lon, last.alt);
        let mut t = last.t;
        let mut steps = 0usize;
        let push = |path: &mut Vec<[f64; 3]>, lat: f64, lon: f64, alt: f64| {
            path.push([round6(lat), round6(lon), alt.round()])
        };
        push(&mut path, lat, lon, alt);
        let mut burst = None;
        if !descending {
            let up = if rate > 1.0 { rate } else { 5.0 };
            let top = burst_alt.max(alt + 100.0);
            while alt < top && steps < 50_000 {
                let (u, v) = winds.at(alt);
                (lat, lon) = move_by(lat, lon, u * STEP_S, v * STEP_S);
                alt = (alt + up * STEP_S).min(top);
                t += Duration::milliseconds((STEP_S * 1000.0) as i64);
                steps += 1;
                if steps.is_multiple_of(KEEP_EVERY) {
                    push(&mut path, lat, lon, alt);
                }
            }
            burst = Some((lat, lon, alt));
            push(&mut path, lat, lon, alt);
        }
        let sea = if descending && rate < -1.0 {
            (-rate * density_ratio(last.alt).sqrt()).clamp(2.0, 15.0)
        } else {
            DEFAULT_DESCENT_MS
        };
        while alt > ground_alt && steps < 100_000 {
            let (u, v) = winds.at(alt);
            let down = descent_at(sea, alt);
            let step = STEP_S.min((alt - ground_alt) / down);
            (lat, lon) = move_by(lat, lon, u * step, v * step);
            alt -= down * step;
            t += Duration::milliseconds((step * 1000.0) as i64);
            steps += 1;
            if steps.is_multiple_of(KEEP_EVERY) {
                push(&mut path, lat, lon, alt);
            }
        }
        push(&mut path, lat, lon, ground_alt);
        Some(Prediction {
            source: "local".into(),
            made_at: Utc::now(),
            landing_lat: round6(lat),
            landing_lon: round6(lon),
            landing_alt: ground_alt,
            landing_time: Some(t),
            burst_alt: burst.map(|b| b.2),
            burst_lat: burst.map(|b| round6(b.0)),
            burst_lon: burst.map(|b| round6(b.1)),
            descent_rate: Some((sea * 10.0).round() / 10.0),
            path,
        })
    }
}

/// One sonde from SondeHub's `GET /predictions?vehicles=...` answer.
pub fn parse_sondehub_prediction(body: &Value, serial: &str) -> Option<predict::Prediction> {
    let item = body
        .as_array()?
        .iter()
        .find(|p| p["vehicle"].as_str() == Some(serial))?;
    if item["landed"].as_i64() == Some(1) || item["landed"].as_bool() == Some(true) {
        return None;
    }
    let data: Value = match &item["data"] {
        Value::String(s) => serde_json::from_str(s).ok()?,
        v @ (Value::Array(_) | Value::Object(_)) => v.clone(),
        _ => return None,
    };
    let stages: Vec<&Value> = match &data {
        Value::Object(o) if o.contains_key("prediction") => {
            o["prediction"].as_array()?.iter().collect()
        }
        Value::Array(a) => a.iter().collect(),
        _ => return None,
    };
    let mut path = Vec::new();
    let mut last_time = None;
    let mut burst: Option<(f64, f64, f64)> = None;
    for stage in stages {
        let traj: Vec<&Value> = match stage.get("trajectory") {
            Some(Value::Array(t)) => t.iter().collect(),
            _ => vec![stage],
        };
        for p in traj {
            let (Some(lat), Some(mut lon), Some(alt)) = (
                p.get("latitude").or(p.get("lat")).and_then(Value::as_f64),
                p.get("longitude").or(p.get("lon")).and_then(Value::as_f64),
                p.get("altitude").or(p.get("alt")).and_then(Value::as_f64),
            ) else {
                continue;
            };
            if lon > 180.0 {
                lon -= 360.0;
            }
            if burst.is_none_or(|b| alt > b.2) {
                burst = Some((lat, lon, alt));
            }
            path.push([lat, lon, alt.round()]);
            let t = p.get("datetime").or(p.get("time"));
            if let Some(s) = t.and_then(Value::as_str) {
                last_time = DateTime::parse_from_rfc3339(s)
                    .ok()
                    .map(|t| t.with_timezone(&Utc));
            } else if let Some(x) = t.and_then(Value::as_f64) {
                last_time = DateTime::from_timestamp(x as i64, 0);
            }
        }
    }
    let last = *path.last()?;
    let descending =
        item["descending"].as_i64() == Some(1) || item["descending"].as_bool() == Some(true);
    let burst_alt = item["burst_altitude"].as_f64().or(burst.map(|b| b.2));
    Some(predict::Prediction {
        source: "sondehub".into(),
        made_at: item["time"]
            .as_str()
            .and_then(|t| DateTime::parse_from_rfc3339(t).ok())
            .map(|t| t.with_timezone(&Utc))
            .unwrap_or_else(Utc::now),
        landing_lat: last[0],
        landing_lon: last[1],
        landing_alt: last[2],
        landing_time: last_time,
        burst_alt: (!descending).then_some(burst_alt).flatten(),
        burst_lat: (!descending).then_some(burst.map(|b| b.0)).flatten(),
        burst_lon: (!descending).then_some(burst.map(|b| b.1)).flatten(),
        descent_rate: item["descent_rate"].as_f64(),
        path,
    })
}

// ---------------------------------------------------------------------------
// Following auto_rx
// ---------------------------------------------------------------------------

/// One sonde as the manager follows it.
#[derive(Debug, Clone)]
struct Sonde {
    id: String,
    latest: Value,
    /// Timed track built from the archive's path.
    points: Vec<predict::Point>,
    /// Altitudes along the path, for the profile.
    path_len: usize,
    last_frame: i64,
    frame_cycle: u64,
    max_alt: f64,
    burst: Option<predict::Point>,
    first_heard: DateTime<Utc>,
    last_heard: DateTime<Utc>,
    frames: u64,
    local: Option<predict::Prediction>,
    sondehub: Option<predict::Prediction>,
}

#[derive(Debug, Default)]
struct Snapshot {
    at: Option<Instant>,
    version: Option<String>,
    latest_version: Option<String>,
    tasks: Value,
    sondes: BTreeMap<String, Sonde>,
    frames: VecDeque<Frame>,
    error: Option<String>,
    sondehub_checked: Option<DateTime<Utc>>,
    sondehub_error: Option<String>,
}

/// A decoded frame as the Radiosondes page lists it.
#[derive(Debug, Clone, Serialize)]
pub struct Frame {
    pub id: String,
    pub serial: String,
    pub sonde_type: Option<String>,
    pub frame: i64,
    pub time: String,
    #[serde(skip)]
    has_archive_time: bool,
    #[serde(skip)]
    frame_cycle: u64,
    pub lat: f64,
    pub lon: f64,
    pub alt: f64,
    pub vel_v: Option<f64>,
    pub vel_h: Option<f64>,
    pub temp: Option<f64>,
    pub humidity: Option<f64>,
    pub pressure: Option<f64>,
    pub batt: Option<f64>,
    pub sats: Option<i64>,
    pub freq: Option<String>,
    pub snr: Option<f64>,
}

static STATE: LazyLock<Mutex<Snapshot>> = LazyLock::new(|| Mutex::new(Snapshot::default()));

fn num(v: &Value) -> Option<f64> {
    v.as_f64()
        .or_else(|| v.as_str().and_then(|s| s.trim().parse().ok()))
        .filter(|x| x.is_finite())
}

fn text(v: &Value) -> Option<String> {
    v.as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
}

/// auto_rx's `datetime` (ISO 8601, usually with Z) as UTC.
fn frame_time(v: &Value) -> Option<DateTime<Utc>> {
    let s = v.as_str()?.trim();
    DateTime::parse_from_rfc3339(s)
        .map(|t| t.with_timezone(&Utc))
        .ok()
        .or_else(|| {
            chrono::NaiveDateTime::parse_from_str(s.trim_end_matches('Z'), "%Y-%m-%dT%H:%M:%S%.f")
                .ok()
                .map(|n| n.and_utc())
        })
}

/// Placeholder values auto_rx sends for sensors a type lacks.
fn sensor(v: &Value, invalid: f64) -> Option<f64> {
    num(v).filter(|x| (*x - invalid).abs() > 1e-6)
}

fn frame_of(id: &str, t: &Value) -> Option<Frame> {
    let archive_time = text(&t["datetime"]);
    Some(Frame {
        id: id.to_string(),
        serial: serial_of(id),
        sonde_type: text(&t["type"]),
        frame: t["frame"]
            .as_i64()
            .or_else(|| num(&t["frame"]).map(|f| f as i64))
            .unwrap_or(0),
        has_archive_time: archive_time.is_some(),
        frame_cycle: 0,
        time: archive_time.unwrap_or_else(|| Utc::now().to_rfc3339()),
        lat: num(&t["lat"])?,
        lon: num(&t["lon"])?,
        alt: num(&t["alt"]).unwrap_or(0.0),
        vel_v: num(&t["vel_v"]),
        vel_h: num(&t["vel_h"]),
        temp: sensor(&t["temp"], -273.0),
        humidity: sensor(&t["humidity"], -1.0),
        pressure: sensor(&t["pressure"], -1.0),
        batt: sensor(&t["batt"], -1.0),
        sats: t["sats"].as_i64(),
        freq: text(&t["freq"]),
        snr: sensor(&t["snr"], -1.0),
    })
}

fn frame_message(f: &Frame, hostname: &str) -> DecodedMessage {
    let mut parts = vec![format!(
        "{} {}",
        f.sonde_type.as_deref().unwrap_or("Sonde"),
        f.id
    )];
    parts.push(format!("frame {}", f.frame));
    parts.push(format!("{:.5},{:.5} {:.0} m", f.lat, f.lon, f.alt));
    if let Some(v) = f.vel_v {
        parts.push(format!("{v:+.1} m/s"));
    }
    if let Some(t) = f.temp {
        parts.push(format!("{t:.1} °C"));
    }
    if let Some(h) = f.humidity {
        parts.push(format!("{h:.0}% RH"));
    }
    if let Some(p) = f.pressure {
        parts.push(format!("{p:.1} hPa"));
    }
    // The display falls back to the poll time. Never key a frame on it.
    let record = if f.has_archive_time {
        format!("{}:{}", f.frame, f.time)
    } else {
        format!("{}:{}:{}:{}:{}", f.frame, f.frame_cycle, f.lat, f.lon, f.alt)
    };
    DecodedMessage {
        id: crate::event_id::observation(APP_ID, "archive", &f.id, &record),
        timestamp: f.time.clone(),
        source_node: hostname.to_string(),
        decoder: APP_ID.to_string(),
        message_type: "sonde".to_string(),
        frequency: f.freq.clone(),
        signal_level: f.snr,
        raw: parts.join(" · "),
        metadata: serde_json::to_value(f).unwrap_or(Value::Null),
    }
}

/// Fold one telemetry archive answer into the followed sondes. Returns the
/// new frames, oldest first.
/// Frames newest first by their own time (frames without one last, in the
/// order received, newest first).
fn newest_first(mut frames: Vec<Frame>) -> Vec<Frame> {
    frames.reverse();
    frames.sort_by(|a, b| {
        let ta = frame_time(&Value::from(a.time.as_str()));
        let tb = frame_time(&Value::from(b.time.as_str()));
        tb.cmp(&ta)
    });
    frames
}

/// Drop the sondes that are not in auto_rx's telemetry archive.
fn forget_missing(sondes: &mut BTreeMap<String, Sonde>, archive: &Value) {
    match archive.as_object() {
        Some(map) => sondes.retain(|id, _| map.contains_key(id)),
        None => sondes.clear(),
    }
}

fn absorb(sondes: &mut BTreeMap<String, Sonde>, archive: &Value, now: DateTime<Utc>) -> Vec<Frame> {
    let mut new_frames = Vec::new();
    let Some(map) = archive.as_object() else {
        return new_frames;
    };
    for (id, entry) in map {
        let t = &entry["latest_telem"];
        let Some(mut frame) = frame_of(id, t) else {
            continue;
        };
        let heard = frame_time(&t["datetime"]).unwrap_or(now).min(now);
        let path: Vec<[f64; 3]> = entry["path"]
            .as_array()
            .map(|a| {
                a.iter()
                    .filter_map(|p| {
                        Some([
                            num(p.get(0)?)?,
                            num(p.get(1)?)?,
                            num(p.get(2)?).unwrap_or(0.0),
                        ])
                    })
                    .collect()
            })
            .unwrap_or_default();
        let s = sondes.entry(id.clone()).or_insert_with(|| Sonde {
            id: id.clone(),
            latest: Value::Null,
            points: Vec::new(),
            path_len: 0,
            last_frame: -1,
            frame_cycle: 0,
            max_alt: f64::MIN,
            burst: None,
            first_heard: heard,
            last_heard: heard,
            frames: 0,
            local: None,
            sondehub: None,
        });
        // auto_rx restarted (shorter path): start the track again.
        if path.len() < s.path_len {
            s.points.clear();
            s.path_len = 0;
        }
        let added = &path[s.path_len..];
        if !added.is_empty() {
            // Points that came in since the last poll share the time between
            // the previous point and this frame; at first sight, one a second.
            let n = added.len() as i64;
            let start = s
                .points
                .last()
                .map(|p| p.t)
                .unwrap_or_else(|| heard - chrono::Duration::seconds(n.min(7200)));
            let span = (heard - start).num_milliseconds().max(0);
            for (k, p) in added.iter().enumerate() {
                let tt = if k as i64 == n - 1 {
                    heard
                } else {
                    start + chrono::Duration::milliseconds(span * (k as i64 + 1) / n)
                };
                s.points.push(predict::Point {
                    t: tt,
                    lat: p[0],
                    lon: p[1],
                    alt: p[2],
                });
                if p[2] > s.max_alt {
                    s.max_alt = p[2];
                }
            }
            s.path_len = path.len();
        }
        if frame.frame != s.last_frame || s.last_frame < 0 {
            if s.last_frame >= 0 && frame.frame > s.last_frame {
                s.frames += (frame.frame - s.last_frame) as u64;
            } else {
                s.frames += 1;
            }
            if frame.frame < s.last_frame {
                s.frame_cycle += 1;
            }
            frame.frame_cycle = s.frame_cycle;
            s.last_frame = frame.frame;
            s.last_heard = heard;
            new_frames.push(frame);
        }
        s.latest = t.clone();
        // Burst: a sonde that reached 3 km and is now 300 m under its peak,
        // falling.
        if s.burst.is_none() && s.max_alt > 3000.0 {
            let falling = num(&t["vel_v"]).is_some_and(|v| v < -3.0);
            let cur = num(&t["alt"]).unwrap_or(0.0);
            if falling && cur < s.max_alt - 300.0 {
                s.burst = s
                    .points
                    .iter()
                    .copied()
                    .max_by(|a, b| a.alt.total_cmp(&b.alt));
            }
        }
    }
    // Sondes auto_rx no longer reports are dropped with it.
    sondes.retain(|id, _| map.contains_key(id));
    new_frames
}

/// Recompute the local predictions (cheap: a few thousand steps each).
fn predict_all(sondes: &mut BTreeMap<String, Sonde>, ground_alt: f64, now: DateTime<Utc>) {
    for s in sondes.values_mut() {
        let alt = num(&s.latest["alt"]).unwrap_or(0.0);
        let stale = (now - s.last_heard).num_seconds() > 120;
        // On the ground (or never left it): nothing to predict.
        if stale || alt < ground_alt + 150.0 && s.max_alt < ground_alt + 300.0 {
            s.local = None;
            continue;
        }
        let descending = s.burst.is_some() || num(&s.latest["vel_v"]).is_some_and(|v| v < -2.0);
        s.local = predict::predict(&s.points, descending, ground_alt, predict::DEFAULT_BURST_M);
    }
}

fn vehicle_of(s: &Sonde, now: DateTime<Utc>) -> Option<Vehicle> {
    let t = &s.latest;
    let lat = num(&t["lat"])?;
    let lon = num(&t["lon"])?;
    let age = (now - s.last_heard).num_seconds().max(0);
    if age > MAP_MAX_AGE_S {
        return None;
    }
    let mut details = serde_json::Map::new();
    let mut put = |k: &str, v: Option<Value>| {
        if let Some(v) = v.filter(|v| !v.is_null()) {
            details.insert(k.to_string(), v);
        }
    };
    let f = |x: Option<f64>| x.map(|v| Value::from((v * 100.0).round() / 100.0));
    put("serial", Some(Value::from(serial_of(&s.id))));
    put("sonde_type", t.get("type").cloned());
    put("subtype", t.get("subtype").cloned());
    put("frame", t.get("frame").cloned());
    put("frequency", t.get("freq").cloned());
    put("altitude_m", f(num(&t["alt"])));
    put("vel_v", f(num(&t["vel_v"])));
    put("vel_h", f(num(&t["vel_h"])));
    put("temp", f(sensor(&t["temp"], -273.0)));
    put("humidity", f(sensor(&t["humidity"], -1.0)));
    put("pressure", f(sensor(&t["pressure"], -1.0)));
    put("batt", f(sensor(&t["batt"], -1.0)));
    put("sats", t.get("sats").cloned());
    put("snr", f(sensor(&t["snr"], -1.0)));
    put(
        "burst_timer",
        t.get("bt")
            .cloned()
            .filter(|v| num(v).is_some_and(|x| x > 0.0 && x < 65535.0)),
    );
    put(
        "encrypted",
        t.get("encrypted")
            .cloned()
            .filter(|v| v.as_bool() == Some(true)),
    );
    put(
        "max_alt_m",
        (s.max_alt > f64::MIN).then(|| Value::from(s.max_alt.round())),
    );
    put("frames", Some(Value::from(s.frames)));
    put("first_heard", Some(Value::from(s.first_heard.to_rfc3339())));
    put("last_heard", Some(Value::from(s.last_heard.to_rfc3339())));
    if let Some(b) = s.burst {
        put(
            "burst",
            Some(
                serde_json::json!({ "lat": b.lat, "lon": b.lon, "alt": b.alt.round(), "time": b.t.to_rfc3339() }),
            ),
        );
    }
    let phase = if age > 120 && num(&t["alt"]).unwrap_or(0.0) < 3000.0 && s.burst.is_some() {
        "landed"
    } else if s.burst.is_some() || num(&t["vel_v"]).is_some_and(|v| v < -2.0) {
        "descending"
    } else if num(&t["vel_v"]).is_some_and(|v| v > 1.0) {
        "ascending"
    } else {
        "floating"
    };
    put("phase", Some(Value::from(phase)));
    // SondeHub's model-wind prediction when there is one, else the device's own.
    let prediction = s.sondehub.as_ref().or(s.local.as_ref());
    if let Some(p) = prediction {
        put("prediction", serde_json::to_value(p).ok());
    }
    put("heard_by", Some(serde_json::json!([APP_ID])));
    // Thin the trail to at most ~600 points for the Map.
    let step = (s.points.len() / 600).max(1);
    let mut trail: Vec<[f64; 2]> = s
        .points
        .iter()
        .step_by(step)
        .map(|p| [p.lat, p.lon])
        .collect();
    if let Some(p) = s.points.last() {
        if trail.last() != Some(&[p.lat, p.lon]) {
            trail.push([p.lat, p.lon]);
        }
    }
    let profile: Vec<Value> = s
        .points
        .iter()
        .step_by(step)
        .map(|p| Value::from(p.alt.round()))
        .collect();
    put("trail_alt_m", Some(Value::Array(profile)));
    Some(Vehicle {
        id: format!("sonde-{}", serial_of(&s.id)),
        callsign: s.id.clone(),
        vehicle_type: "sonde".to_string(),
        lat,
        lng: lon,
        altitude: num(&t["alt"]).map(|m| m * FEET_PER_METER).unwrap_or(0.0),
        speed: num(&t["vel_h"]).map(|v| v * KNOTS_PER_MS).unwrap_or(0.0),
        heading: num(&t["heading"]).unwrap_or(0.0),
        source: APP_ID.to_string(),
        subtype: text(&t["type"]),
        rssi: sensor(&t["snr"], -1.0),
        seen: Some(age as f64),
        trail: (trail.len() > 1).then_some(trail),
        details: Some(details),
        ..Default::default()
    })
}

/// The Map's sondes from auto_rx, or None when it isn't running.
pub fn vehicles() -> Option<Vec<Vehicle>> {
    let st = STATE.lock().unwrap_or_else(|e| e.into_inner());
    st.at.filter(|a| a.elapsed() < POLL_OFFLINE * 2)?;
    let now = Utc::now();
    Some(
        st.sondes
            .values()
            .filter_map(|s| vehicle_of(s, now))
            .collect(),
    )
}

/// Fold another decoder's sonde into the auto_rx record of the same sonde,
/// or say it is a different one.
pub fn same_sonde(a: &Vehicle, b: &Vehicle) -> bool {
    a.vehicle_type == "sonde"
        && b.vehicle_type == "sonde"
        && match_key(&a.callsign) == match_key(&b.callsign)
        && !match_key(&a.callsign).is_empty()
}

/// auto_rx's record stays while it is no more than this many seconds older
/// than xng's copy of the same sonde.
const MERGE_STALE_S: f64 = 30.0;

/// One sonde heard by auto_rx (`kept`) and by xng: the newer record wins.
/// auto_rx's is kept unless xng heard the sonde more than
/// [`MERGE_STALE_S`] later; then xng's record replaces it whole, so auto_rx's
/// prediction (made from an older position) is not shown with it.
pub fn merge_xng(kept: &mut Vehicle, xng: Vehicle) {
    let age = |v: &Vehicle| v.seen.unwrap_or(f64::INFINITY);
    if age(&xng) + MERGE_STALE_S < age(kept) {
        *kept = xng;
        note_heard_by(kept, APP_ID);
    }
    note_heard_by(kept, "xng");
}

/// Notes that `other` (e.g. xng) heard this sonde too.
pub fn note_heard_by(kept: &mut Vehicle, other: &str) {
    let details = kept.details.get_or_insert_with(Default::default);
    let list = details
        .entry("heard_by".to_string())
        .or_insert_with(|| Value::Array(Vec::new()));
    if let Value::Array(a) = list {
        if !a.iter().any(|v| v.as_str() == Some(other)) {
            a.push(Value::from(other));
        }
    }
}

async fn get_json(client: &reqwest::Client, path: &str) -> Result<Value, String> {
    let resp = client
        .get(format!("{}{path}", base_url()))
        .send()
        .await
        .map_err(|e| e.to_string())?
        .error_for_status()
        .map_err(|e| e.to_string())?;
    // auto_rx answers with text/html content types; parse the body itself.
    let body = resp.text().await.map_err(|e| e.to_string())?;
    serde_json::from_str(&body).map_err(|e| e.to_string())
}

pub fn spawn(state: AppState) {
    tokio::spawn(async move {
        let client = match reqwest::Client::builder()
            .timeout(Duration::from_secs(5))
            .build()
        {
            Ok(c) => c,
            Err(e) => {
                tracing::error!("auto_rx follower disabled: {e}");
                return;
            }
        };
        let hostname = crate::forwarding::device_hostname();
        let mut following = false;
        let mut last_sondehub = Instant::now() - Duration::from_secs(3600);
        loop {
            let wait = match poll(&client, &state, &hostname, &mut following).await {
                Ok(active) => {
                    if last_sondehub.elapsed() >= Duration::from_secs(60) {
                        last_sondehub = Instant::now();
                        refresh_sondehub(&client, &state).await;
                    }
                    if active {
                        POLL_ACTIVE
                    } else {
                        POLL_IDLE
                    }
                }
                Err(e) => {
                    if following {
                        tracing::info!("auto_rx follower: auto_rx stopped answering ({e})");
                    }
                    following = false;
                    let mut st = STATE.lock().unwrap_or_else(|e| e.into_inner());
                    st.error = Some(e);
                    st.at = None;
                    POLL_OFFLINE
                }
            };
            tokio::time::sleep(wait).await;
        }
    });
}

/// One poll. Ok(true) while sondes are being heard.
async fn poll(
    client: &reqwest::Client,
    state: &AppState,
    hostname: &str,
    following: &mut bool,
) -> Result<bool, String> {
    let archive = get_json(client, "/get_telemetry_archive").await?;
    let tasks = get_json(client, "/get_task_list")
        .await
        .unwrap_or(Value::Null);
    let version = if *following {
        None
    } else {
        get_json(client, "/get_version").await.ok()
    };
    let ground = match state.config.read_config().await {
        Ok(c) => f64::from(c.station.altitude_m),
        Err(_) => 0.0,
    };
    let now = Utc::now();
    let frames = {
        let mut st = STATE.lock().unwrap_or_else(|e| e.into_inner());
        if !*following {
            // Back after a gap (or at start): forget sondes auto_rx no longer
            // has, but keep the rest with their last frame numbers, so frames
            // seen before the gap are not counted or shown again.
            forget_missing(&mut st.sondes, &archive);
        }
        let frames = absorb(&mut st.sondes, &archive, now);
        predict_all(&mut st.sondes, ground, now);
        st.at = Some(Instant::now());
        st.tasks = tasks;
        st.error = None;
        if let Some(v) = version {
            st.version = text(&v["current"]);
            st.latest_version = text(&v["latest"]);
        }
        // One poll gives frames in serial order: keep the list in time order.
        let mut by_time = frames.clone();
        by_time.sort_by_key(|f| frame_time(&Value::from(f.time.as_str())));
        for f in by_time {
            st.frames.push_back(f);
            while st.frames.len() > FRAMES_CAP {
                st.frames.pop_front();
            }
        }
        frames
    };
    if !*following {
        tracing::info!("auto_rx follower: following radiosonde_auto_rx");
        *following = true;
    }
    let active = {
        let st = STATE.lock().unwrap_or_else(|e| e.into_inner());
        st.sondes
            .values()
            .any(|s| (now - s.last_heard).num_seconds() < 120)
    };
    if frames.is_empty() {
        return Ok(active);
    }
    crate::message_stats::record(APP_ID, "sonde", frames.len() as u64);
    for f in &frames {
        crate::message_stats::record_signal(APP_ID, f.snr);
    }
    {
        let mut s = state
            .forwarding_stats
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        s.messages_received += frames.len() as u64;
        s.last_received = Some(now.to_rfc3339());
    }
    let _ = state.events_tx.send(Event::MessageReceived {
        source_node: hostname.to_string(),
        decoder: APP_ID.to_string(),
        message_type: "sonde".to_string(),
    });
    let mut b = state
        .message_buffer
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    for f in &frames {
        let msg = frame_message(f, hostname);
        crate::fleet_feed::local(&msg);
        b.push_back(msg);
        while b.len() > BUFFER_CAP {
            b.pop_front();
        }
    }
    Ok(active)
}

/// SondeHub predictions for the sondes in the air, when SondeHub uploads are
/// on (the person chose to talk to SondeHub; otherwise nothing leaves).
async fn refresh_sondehub(client: &reqwest::Client, state: &AppState) {
    let enabled = match state.config.read_config().await {
        Ok(c) => on(
            &crate::handlers::apps::recorded_app_env(&c, APP_ID),
            SONDEHUB_KEY,
        ),
        Err(_) => false,
    };
    let serials: Vec<String> = {
        let mut st = STATE.lock().unwrap_or_else(|e| e.into_inner());
        if !enabled {
            for s in st.sondes.values_mut() {
                s.sondehub = None;
            }
            st.sondehub_checked = None;
            st.sondehub_error = None;
            return;
        }
        let now = Utc::now();
        st.sondes
            .values()
            .filter(|s| (now - s.last_heard).num_seconds() < 600)
            .map(|s| serial_of(&s.id))
            .collect()
    };
    if serials.is_empty() {
        return;
    }
    let url = format!("{SONDEHUB_URL}/predictions?vehicles={}", serials.join(","));
    let result = async {
        let r = client.get(&url).send().await.map_err(|e| e.to_string())?;
        let r = r.error_for_status().map_err(|e| e.to_string())?;
        r.json::<Value>().await.map_err(|e| e.to_string())
    }
    .await;
    let mut st = STATE.lock().unwrap_or_else(|e| e.into_inner());
    st.sondehub_checked = Some(Utc::now());
    match result {
        Ok(body) => {
            st.sondehub_error = None;
            for s in st.sondes.values_mut() {
                s.sondehub = parse_sondehub_prediction(&body, &serial_of(&s.id));
            }
        }
        Err(e) => {
            // A prediction is only shown while SondeHub keeps answering:
            // after a failed refresh the device's own one is used.
            for s in st.sondes.values_mut() {
                s.sondehub = None;
            }
            st.sondehub_error = Some(e);
        }
    }
}

// ---------------------------------------------------------------------------
// Status endpoint
// ---------------------------------------------------------------------------

#[derive(Debug, Serialize, Default)]
pub struct RadioTask {
    /// auto_rx's SDR key (the serial).
    pub sdr: String,
    /// scanning | decoding | idle
    pub task: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub freq_mhz: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sonde_type: Option<String>,
}

#[derive(Debug, Serialize, Default)]
pub struct Settings {
    pub radios: Vec<String>,
    pub scan_min_mhz: Option<f64>,
    pub scan_max_mhz: Option<f64>,
    pub only_scan: String,
    pub callsign: String,
    pub sondehub: bool,
    pub aprs: bool,
    pub aprs_server: String,
    pub summary_target: Option<String>,
    pub email: bool,
    pub rotator: Option<String>,
    pub web_control: bool,
    /// Where uploads place the station: exact, approximate or hidden.
    pub position_shared: String,
}

#[derive(Debug, Serialize, Default)]
pub struct Status {
    pub installed: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub state: Option<String>,
    /// The manager is reading auto_rx's web interface.
    pub reachable: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub version: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub latest_version: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    pub radios: Vec<RadioTask>,
    pub sondes: Vec<Vehicle>,
    /// Newest first.
    pub frames: Vec<Frame>,
    pub settings: Settings,
    /// Sondes xng is hearing as well (shown once on the Map).
    pub also_heard_by_xng: usize,
    /// xng has a radio on sonde: both decode the same band.
    pub xng_decodes_sondes: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sondehub_checked: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sondehub_error: Option<String>,
    pub station_set: bool,
}

fn radio_tasks(tasks: &Value) -> Vec<RadioTask> {
    let Some(map) = tasks.as_object() else {
        return Vec::new();
    };
    map.iter()
        .map(|(sdr, t)| {
            let label = t["task"].as_str().unwrap_or("");
            let freq = num(&t["freq"])
                .filter(|f| *f > 0.0)
                .map(|hz| (hz / 1e3).round() / 1e3);
            let task = if label.starts_with("Scanning") {
                "scanning"
            } else if label.starts_with("Decoding") {
                "decoding"
            } else {
                "idle"
            };
            RadioTask {
                sdr: sdr.clone(),
                task: task.into(),
                freq_mhz: freq,
                sonde_type: text(&t["type"]),
            }
        })
        .collect()
}

fn settings_of(env: &HashMap<String, String>, config: &AirwavesConfig) -> Settings {
    use crate::domain::ShareLevel;
    let uploads = on(env, SONDEHUB_KEY) || on(env, "AUTORX_APRS");
    let position_shared = if !uploads {
        "not uploaded"
    } else {
        match config.station.sharing.feeders {
            ShareLevel::Precise => "exact",
            ShareLevel::Approximate => "approximate",
            ShareLevel::Hidden => "hidden",
        }
    };
    let summary = get(env, "AUTORX_SUMMARY_HOST");
    let rot = get(env, "AUTORX_ROTATOR_HOST");
    Settings {
        radios: radios(env),
        scan_min_mhz: number(env, "AUTORX_MIN_FREQ", 400.05).ok(),
        scan_max_mhz: number(env, "AUTORX_MAX_FREQ", 406.0).ok(),
        only_scan: get(env, "AUTORX_ONLY_SCAN"),
        callsign: get(env, CALLSIGN_KEY).to_ascii_uppercase(),
        sondehub: on(env, SONDEHUB_KEY),
        aprs: on(env, "AUTORX_APRS"),
        aprs_server: get(env, "AUTORX_APRS_SERVER"),
        summary_target: (!summary.is_empty())
            .then(|| format!("{summary}:{}", get(env, "AUTORX_SUMMARY_PORT"))),
        email: on(env, "AUTORX_EMAIL"),
        rotator: (on(env, "AUTORX_ROTATOR") && !rot.is_empty())
            .then(|| format!("{rot}:{}", get(env, "AUTORX_ROTATOR_PORT"))),
        web_control: on(env, "AUTORX_WEB_CONTROL"),
        position_shared: position_shared.into(),
    }
}

/// `GET /api/v1/apps/radiosonde-auto-rx/status`
pub async fn get_status(State(state): State<AppState>) -> Result<Json<Status>, AppError> {
    let config = state.config.read_config().await?;
    let installed = crate::handlers::apps::recorded_app_ids(&config)
        .iter()
        .any(|id| id == APP_ID);
    let mut out = Status {
        installed,
        station_set: crate::location::shared_position(
            &config.station,
            crate::domain::ShareLevel::Precise,
        )
        .is_some(),
        ..Default::default()
    };
    if !installed {
        return Ok(Json(out));
    }
    out.state = state
        .docker
        .list_containers()
        .await
        .unwrap_or_default()
        .into_iter()
        .find(|c| c.name.trim_start_matches('/') == format!("airwaves-{APP_ID}"))
        .map(|c| c.state);
    let env = crate::handlers::apps::recorded_app_env(&config, APP_ID);
    out.settings = settings_of(&env, &config);
    let xng_env = crate::handlers::apps::recorded_app_env(&config, crate::xng::APP_ID);
    out.xng_decodes_sondes = get(&xng_env, "XNG_MODES")
        .to_ascii_lowercase()
        .contains("=sonde");
    let xng_sondes: Vec<Vehicle> = crate::xng_live::vehicles()
        .unwrap_or_default()
        .into_iter()
        .filter(|v| v.vehicle_type == "sonde")
        .collect();
    out.xng_decodes_sondes |= !xng_sondes.is_empty();
    {
        let st = STATE.lock().unwrap_or_else(|e| e.into_inner());
        out.reachable = st.at.is_some();
        out.version = st.version.clone();
        out.latest_version = st.latest_version.clone();
        out.error = if out.reachable {
            None
        } else {
            st.error.clone()
        };
        out.radios = radio_tasks(&st.tasks);
        out.frames = newest_first(st.frames.iter().cloned().collect());
        out.sondehub_checked = st.sondehub_checked.map(|t| t.to_rfc3339());
        out.sondehub_error = st.sondehub_error.clone();
    }
    let mut sondes = vehicles().unwrap_or_default();
    for s in &mut sondes {
        if xng_sondes.iter().any(|x| same_sonde(s, x)) {
            note_heard_by(s, crate::xng::APP_ID);
            out.also_heard_by_xng += 1;
        }
    }
    sondes.sort_by(|a, b| {
        a.seen
            .unwrap_or(f64::MAX)
            .total_cmp(&b.seen.unwrap_or(f64::MAX))
    });
    out.sondes = sondes;
    Ok(Json(out))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn env(pairs: &[(&str, &str)]) -> HashMap<String, String> {
        pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect()
    }

    fn pos() -> Option<StationPosition> {
        Some(StationPosition {
            lat: 47.6,
            lon: -122.3,
            alt: 120.0,
            share: true,
        })
    }

    #[test]
    fn renders_a_minimal_station_file() {
        let cfg = render_station_cfg(&env(&[("AUTORX_SDR_SERIAL", "00000001")]), None).unwrap();
        assert!(cfg.contains("sdr_quantity = 1"));
        assert!(cfg.contains("[sdr_1]\ndevice_idx = 00000001\nppm = 0\ngain = -1\nbias = False"));
        assert!(
            cfg.contains("sondehub_enabled = False"),
            "SondeHub is opt-in"
        );
        assert!(cfg.contains("aprs_enabled = False"));
        assert!(cfg.contains("payload_summary_enabled = False"));
        assert!(cfg.contains("upload_listener_position = False"));
        assert!(cfg.contains("min_freq = 400.050\nmax_freq = 406.000"));
        assert!(cfg.contains("only_scan = []"));
        assert!(cfg.contains("web_port = 5000"));
        // Every section auto_rx reads.
        for sec in [
            "sdr",
            "search_params",
            "location",
            "habitat",
            "sondehub",
            "aprs",
            "oziplotter",
            "email",
            "rotator",
            "logging",
            "web",
            "debugging",
            "advanced",
            "filtering",
        ] {
            assert!(cfg.contains(&format!("[{sec}]")), "{sec}");
        }
    }

    #[test]
    fn several_radios_and_frequency_lists() {
        let cfg = render_station_cfg(
            &env(&[
                ("AUTORX_SDR_SERIAL", "SONDE1"),
                ("AUTORX_SDR2_SERIAL", "SONDE2"),
                ("AUTORX_GAIN", "38.6"),
                ("AUTORX_BIAS", "true"),
                ("AUTORX_ONLY_SCAN", "401.5, 402.7"),
                ("AUTORX_NEVER_SCAN", "403.000"),
            ]),
            None,
        )
        .unwrap();
        assert!(cfg.contains("sdr_quantity = 2"));
        assert!(cfg.contains("[sdr_2]\ndevice_idx = SONDE2"));
        assert!(cfg.contains("gain = 38.6"));
        assert!(cfg.contains("bias = True"));
        assert!(cfg.contains("only_scan = [401.500, 402.700]"));
        assert!(cfg.contains("never_scan = [403.000]"));
        assert!(render_station_cfg(
            &env(&[("AUTORX_SDR_SERIAL", "A"), ("AUTORX_SDR2_SERIAL", "a")]),
            None
        )
        .is_err());
        assert!(render_station_cfg(
            &env(&[("AUTORX_SDR_SERIAL", "A"), ("AUTORX_ONLY_SCAN", "abc")]),
            None
        )
        .is_err());
        assert!(
            render_station_cfg(&env(&[]), None).is_err(),
            "needs a radio"
        );
    }

    #[test]
    fn uploads_need_what_they_need() {
        let base = [("AUTORX_SDR_SERIAL", "1"), ("AUTORX_SONDEHUB", "true")];
        assert!(
            render_station_cfg(&env(&base), pos()).is_err(),
            "SondeHub needs a callsign"
        );
        let mut e = env(&base);
        e.insert("AUTORX_CALLSIGN".into(), "ke7abc".into());
        assert!(
            render_station_cfg(&e, None).is_err(),
            "and a station location"
        );
        let cfg = render_station_cfg(&e, pos()).unwrap();
        assert!(cfg.contains("sondehub_enabled = True"));
        assert!(cfg.contains("uploader_callsign = KE7ABC"));
        assert!(cfg.contains("station_lat = 47.600000"));
        assert!(cfg.contains("upload_listener_position = True"));

        e.insert("AUTORX_APRS".into(), "true".into());
        assert!(
            render_station_cfg(&e, pos()).is_err(),
            "APRS needs a passcode"
        );
        e.insert("AUTORX_APRS_PASS".into(), "12345".into());
        let cfg = render_station_cfg(&e, pos()).unwrap();
        assert!(cfg.contains("aprs_user = KE7ABC\naprs_pass = 12345"));
        e.insert("AUTORX_APRS_USER".into(), "NOCALL".into());
        assert!(render_station_cfg(&e, pos()).is_err());
    }

    #[test]
    fn outputs_alerts_and_rotator() {
        let mut e = env(&[
            ("AUTORX_SDR_SERIAL", "1"),
            ("AUTORX_SUMMARY_HOST", "192.168.1.40"),
            ("AUTORX_SUMMARY_PORT", "55673"),
        ]);
        let cfg = render_station_cfg(&e, None).unwrap();
        assert!(cfg.contains("payload_summary_enabled = True\npayload_summary_host = 192.168.1.40\npayload_summary_port = 55673"));
        e.insert("AUTORX_SUMMARY_HOST".into(), "bad host!".into());
        assert!(render_station_cfg(&e, None).is_err());
        e.remove("AUTORX_SUMMARY_HOST");

        e.insert("AUTORX_EMAIL".into(), "true".into());
        assert!(
            render_station_cfg(&e, None).is_err(),
            "alerts need addresses"
        );
        e.insert("AUTORX_EMAIL_TO".into(), "me@example.com".into());
        e.insert("AUTORX_EMAIL_FROM".into(), "sondes@example.com".into());
        e.insert("AUTORX_SMTP_SERVER".into(), "smtp.example.com".into());
        e.insert("AUTORX_SMTP_LOGIN".into(), "me".into());
        e.insert("AUTORX_SMTP_PASSWORD".into(), "p%ss".into());
        let cfg = render_station_cfg(&e, None).unwrap();
        assert!(cfg.contains("email_enabled = True"));
        assert!(cfg.contains("smtp_authentication = TLS"));
        assert!(
            cfg.contains("smtp_password = p%ss"),
            "RawConfigParser keeps % as is"
        );

        e.insert("AUTORX_ROTATOR".into(), "true".into());
        assert!(
            render_station_cfg(&e, None).is_err(),
            "rotator needs rotctld"
        );
        e.insert("AUTORX_ROTATOR_HOST".into(), "rotator.local".into());
        let cfg = render_station_cfg(&e, None).unwrap();
        assert!(cfg.contains("rotator_enabled = True\nupdate_rate = 30\nrotation_threshold = 5.0\nrotator_hostname = rotator.local\nrotator_port = 4533"));

        e.insert("AUTORX_WEB_CONTROL".into(), "true".into());
        assert!(
            render_station_cfg(&e, None).is_err(),
            "web control needs a password"
        );
        e.insert("AUTORX_WEB_PASSWORD".into(), "line\nbreak".into());
        assert!(render_station_cfg(&e, None).is_err());
    }

    #[test]
    fn secrets_stay_out_of_the_container_env() {
        let mut e = env(&[
            ("AUTORX_SDR_SERIAL", "1"),
            ("AUTORX_SMTP_PASSWORD", "x"),
            ("AUTORX_APRS_PASS", "1"),
            ("AUTORX_WEB_PASSWORD", "y"),
        ]);
        strip_secrets(&mut e);
        assert_eq!(e.len(), 1);
    }

    #[test]
    fn serials_match_across_decoders() {
        assert_eq!(serial_of("DFM-12345678"), "12345678");
        assert_eq!(serial_of("S1234567"), "S1234567");
        assert_eq!(serial_of("M10-012-2-34567"), "012-2-34567");
        assert_eq!(serial_of("IMET-ABCDEF12"), "ABCDEF12");
        assert_eq!(match_key("DFM-12345678"), match_key("12345678"));
        assert_eq!(match_key("m20-123-4-56789"), "123456789");
    }

    fn archive(frames: &[(i64, f64, f64, f64)], id: &str, start: DateTime<Utc>) -> Value {
        let path: Vec<Value> = frames
            .iter()
            .map(|(_, lat, lon, alt)| json!([lat, lon, alt]))
            .collect();
        let (n, lat, lon, alt) = *frames.last().unwrap();
        let t = start + chrono::Duration::seconds(n);
        json!({ id: {
            "timestamp": 0,
            "latest_telem": {
                "id": id, "type": "RS41", "subtype": "RS41-SGP", "frame": n, "datetime": t.to_rfc3339(),
                "lat": lat, "lon": lon, "alt": alt, "vel_v": 5.1, "vel_h": 8.0, "heading": 90.0,
                "temp": -12.4, "humidity": 55.0, "pressure": 700.2, "batt": 2.9, "sats": 9, "freq": "401.500 MHz", "snr": 21.3
            },
            "path": path
        }})
    }

    #[test]
    fn follows_frames_and_builds_a_timed_track() {
        let start = Utc::now() - chrono::Duration::seconds(600);
        let mut sondes = BTreeMap::new();
        let pts: Vec<(i64, f64, f64, f64)> = (0..300)
            .map(|s| (s, 47.0, 8.0 + s as f64 * 1e-4, 500.0 + s as f64 * 5.0))
            .collect();
        let now = start + chrono::Duration::seconds(300);
        let frames = absorb(&mut sondes, &archive(&pts[..200], "S1234567", start), now);
        assert_eq!(frames.len(), 1);
        assert_eq!(frames[0].frame, 199);
        assert_eq!(sondes["S1234567"].points.len(), 200);
        // Same frame again: no new message.
        assert!(absorb(&mut sondes, &archive(&pts[..200], "S1234567", start), now).is_empty());
        let frames = absorb(&mut sondes, &archive(&pts, "S1234567", start), now);
        assert_eq!(frames.len(), 1);
        let s = &sondes["S1234567"];
        assert_eq!(s.points.len(), 300);
        assert!(
            s.points.windows(2).all(|w| w[0].t <= w[1].t),
            "times never go back"
        );
        predict_all(&mut sondes, 100.0, now);
        let v = vehicle_of(&sondes["S1234567"], now).unwrap();
        assert_eq!(v.vehicle_type, "sonde");
        assert_eq!(v.id, "sonde-S1234567");
        assert_eq!(v.source, APP_ID);
        let d = v.details.unwrap();
        assert_eq!(d["temp"], json!(-12.4));
        assert_eq!(d["phase"], json!("ascending"));
        let p = &d["prediction"];
        assert_eq!(p["source"], json!("local"));
        assert_eq!(p["burst_alt"], json!(30000.0));
        assert!(
            p["landing_lon"].as_f64().unwrap() > 8.0,
            "drifts east like the climb"
        );
        // auto_rx forgets the sonde: so does the manager.
        absorb(&mut sondes, &json!({}), now);
        assert!(sondes.is_empty());
    }

    #[test]
    fn untimed_repeated_frame_number_starts_a_new_cycle() {
        let mut sondes = BTreeMap::new();
        let mut receive = |n: i64| {
            let archive = json!({"DFM-123":{"latest_telem":{"frame":n,"lat":1.0,"lon":2.0}}});
            let frames = absorb(&mut sondes, &archive, Utc::now());
            frame_message(&frames[0], "host").id
        };
        let first = receive(27);
        receive(28);
        assert_ne!(first, receive(27));
    }

    #[test]
    fn archive_ids_ignore_synthetic_display_times() {
        let mut f = frame_of("DFM-123", &json!({"frame": 27, "lat": 1, "lon": 2})).unwrap();
        let first = frame_message(&f, "host");
        f.time = "2026-12-21T08:00:00Z".into();
        assert_eq!(first.id, frame_message(&f, "host").id);
        f.frame += 1;
        assert_ne!(first.id, frame_message(&f, "host").id);
    }

    #[test]
    fn frame_rows_for_live_messages() {
        let t = json!({ "type": "DFM", "frame": 1234, "datetime": "2026-12-14T06:00:00Z", "lat": 50.1, "lon": 8.6, "alt": 12000.5, "vel_v": -14.2, "temp": -273.0, "humidity": -1.0, "freq": "403.010 MHz", "snr": 18.0 });
        let f = frame_of("DFM-12345678", &t).unwrap();
        assert_eq!(f.serial, "12345678");
        assert_eq!(f.temp, None, "auto_rx's placeholder for no sensor");
        let m = frame_message(&f, "airwaves-test");
        assert_eq!(m.decoder, APP_ID);
        assert_eq!(m.message_type, "sonde");
        assert_eq!(m.id, frame_message(&f, "renamed").id);
        assert!(m.raw.contains("DFM DFM-12345678"));
        assert!(m.raw.contains("-14.2 m/s"));
        assert_eq!(m.frequency.as_deref(), Some("403.010 MHz"));
    }

    #[test]
    fn task_list() {
        let t = json!({ "SONDE1": { "task": "Scanning", "freq": 0 }, "SONDE2": { "task": "Decoding (401.500 MHz)", "freq": 401500000, "type": "RS41" } });
        let r = radio_tasks(&t);
        assert_eq!(r.len(), 2);
        assert_eq!(r[0].task, "scanning");
        assert_eq!(r[1].task, "decoding");
        assert_eq!(r[1].freq_mhz, Some(401.5));
        assert_eq!(r[1].sonde_type.as_deref(), Some("RS41"));
    }

    #[test]
    fn sondehub_prediction() {
        let data = json!({ "prediction": [
            { "stage": "ascent", "trajectory": [ { "latitude": 47.0, "longitude": 8.0, "altitude": 1000.0, "datetime": "2026-12-14T06:00:00Z" }, { "latitude": 47.1, "longitude": 8.2, "altitude": 31000.0, "datetime": "2026-12-14T07:30:00Z" } ] },
            { "stage": "descent", "trajectory": [ { "latitude": 47.2, "longitude": 368.5, "altitude": 400.0, "datetime": "2026-12-14T08:10:00Z" } ] }
        ]});
        let body = json!([{ "vehicle": "S1234567", "time": "2026-12-14T06:05:00Z", "descending": 0, "landed": 0, "data": data.to_string() }]);
        let p = parse_sondehub_prediction(&body, "S1234567").unwrap();
        assert_eq!(p.source, "sondehub");
        assert_eq!(p.landing_lon, 8.5);
        assert_eq!(p.burst_alt, Some(31000.0));
        assert!(parse_sondehub_prediction(&body, "OTHER").is_none());
    }

    #[test]
    fn same_sonde_from_two_decoders() {
        let a = Vehicle {
            vehicle_type: "sonde".into(),
            callsign: "DFM-12345678".into(),
            ..Default::default()
        };
        let b = Vehicle {
            vehicle_type: "sonde".into(),
            callsign: "12345678".into(),
            ..Default::default()
        };
        let c = Vehicle {
            vehicle_type: "sonde".into(),
            callsign: "S7654321".into(),
            ..Default::default()
        };
        assert!(same_sonde(&a, &b));
        assert!(!same_sonde(&a, &c));
        let mut k = a;
        note_heard_by(&mut k, "xng");
        note_heard_by(&mut k, "xng");
        assert_eq!(k.details.unwrap()["heard_by"], json!(["xng"]));
    }

    #[test]
    fn rotator_needs_a_single_sdr() {
        let mut e = env(&[
            ("AUTORX_SDR_SERIAL", "00000001"),
            ("AUTORX_ROTATOR", "true"),
            ("AUTORX_ROTATOR_HOST", "rotator.local"),
        ]);
        assert!(render_station_cfg(&e, None).is_ok());
        e.insert(SDR_KEYS[1].into(), "00000002".into());
        let err = render_station_cfg(&e, None).unwrap_err();
        assert!(err.contains("one SDR"), "{err}");
    }

    #[test]
    fn frequencies_compared_as_written() {
        let e = env(&[
            ("AUTORX_SDR_SERIAL", "00000001"),
            ("AUTORX_MIN_FREQ", "400.0001"),
            ("AUTORX_MAX_FREQ", "400.0004"),
        ]);
        assert!(render_station_cfg(&e, None).is_err());
    }

    #[test]
    fn unused_values_never_written_raw() {
        let e = env(&[
            ("AUTORX_SDR_SERIAL", "00000001"),
            ("AUTORX_APRS_PASS", "1\n[sdr]"),
            ("AUTORX_APRS_SERVER", "evil\nx = 1"),
            ("AUTORX_SMTP_SERVER", "a b\nc"),
            ("AUTORX_ROTATOR_HOST", "r\nx"),
        ]);
        let cfg = render_station_cfg(&e, None).unwrap();
        assert!(cfg.contains("aprs_pass = 00000\n"));
        assert!(cfg.contains("aprs_server = radiosondy.info\n"));
        assert!(cfg.contains("smtp_server = localhost\n"));
        assert!(cfg.contains("rotator_hostname = 127.0.0.1\n"));
        assert!(!cfg.contains("evil"));
    }

    fn frame(id: &str, time: &str) -> Frame {
        Frame {
            id: id.into(),
            serial: id.into(),
            sonde_type: None,
            frame: 1,
            has_archive_time: true,
            frame_cycle: 0,
            time: time.into(),
            lat: 0.0,
            lon: 0.0,
            alt: 0.0,
            vel_v: None,
            vel_h: None,
            temp: None,
            humidity: None,
            pressure: None,
            batt: None,
            sats: None,
            freq: None,
            snr: None,
        }
    }

    #[test]
    fn status_frames_newest_first() {
        let got = newest_first(vec![
            frame("A", "2026-12-14T10:00:05Z"),
            frame("B", "2026-12-14T10:00:09Z"),
            frame("C", ""),
            frame("D", "2026-12-14T10:00:01Z"),
        ]);
        let ids: Vec<_> = got.iter().map(|f| f.id.as_str()).collect();
        assert_eq!(ids, ["B", "A", "D", "C"]);
    }

    #[test]
    fn reconnect_keeps_known_sondes() {
        let now = Utc::now();
        let t = now.to_rfc3339();
        let archive = json!({
            "RS41-S1": {"latest_telem": {"id": "RS41-S1", "frame": 10, "lat": 1.0, "lon": 2.0, "alt": 500.0, "datetime": t}, "path": [[1.0, 2.0, 500.0]]},
            "DFM-2": {"latest_telem": {"id": "DFM-2", "frame": 3, "lat": 1.0, "lon": 2.0, "alt": 500.0, "datetime": t}, "path": [[1.0, 2.0, 500.0]]},
        });
        let mut sondes = BTreeMap::new();
        assert_eq!(absorb(&mut sondes, &archive, now).len(), 2);
        // auto_rx goes away and comes back with one sonde fewer.
        let back = json!({"RS41-S1": archive["RS41-S1"].clone()});
        forget_missing(&mut sondes, &back);
        assert_eq!(sondes.len(), 1);
        assert!(absorb(&mut sondes, &back, now).is_empty(), "frame 10 was seen before the gap");
    }

    fn sonde_vehicle(source: &str, seen: f64) -> Vehicle {
        Vehicle {
            id: "sonde-S1".into(),
            callsign: "S1".into(),
            vehicle_type: "sonde".into(),
            source: source.into(),
            seen: Some(seen),
            ..Default::default()
        }
    }

    #[test]
    fn merge_keeps_the_newer_record() {
        let mut kept = sonde_vehicle(APP_ID, 5.0);
        kept.details = Some(serde_json::Map::from_iter([("prediction".to_string(), json!({}))]));
        merge_xng(&mut kept, sonde_vehicle("xng", 1.0));
        assert_eq!(kept.source, APP_ID, "auto_rx is current");

        merge_xng(&mut kept, sonde_vehicle("xng", 1.0));
        let mut stale = sonde_vehicle(APP_ID, 300.0);
        stale.details = kept.details.clone();
        merge_xng(&mut stale, sonde_vehicle("xng", 2.0));
        assert_eq!(stale.source, "xng");
        let d = stale.details.unwrap();
        assert!(d.get("prediction").is_none(), "no auto_rx prediction on xng's position");
        assert_eq!(d["heard_by"], json!([APP_ID, "xng"]));
    }

    #[test]
    fn private_write_replaces_the_file() {
        let dir = std::env::temp_dir().join(format!("autorx-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("station.cfg");
        write_private(&path, b"one").unwrap();
        write_private(&path, b"two").unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), b"two");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);
        }
        let leftovers = std::fs::read_dir(&dir).unwrap().count();
        assert_eq!(leftovers, 1, "no temporary files left");
        std::fs::remove_dir_all(&dir).unwrap();
    }
}

