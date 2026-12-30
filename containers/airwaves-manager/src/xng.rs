//! xng: one decoder process for every SDR and mode, fed to Airframes.
//!
//! The catalog app runs `xng station /etc/xng/station.toml`. Before each
//! install or reconfigure the manager writes that file from the attached SDRs
//! and the app's settings, so the user never edits TOML:
//!
//! - `XNG_STATION_ID`: base station ident. xng appends the mode
//!   (`-ACARS`, `-VDL2`, ...) and feeds each mode to its own Airframes ingest.
//! - `XNG_MODES`: optional per-SDR overrides, `<serial|id>=<mode>[@<gain>]`
//!   separated by commas or newlines. `off` leaves an SDR alone. SDRs not
//!   listed get a mode suited to their hardware (see [`default_mode`]).
//! - `XNG_CHANNELS`: optional per-SDR channel lists for plan modes,
//!   `<serial|id>=<mhz>/<mhz>/...`. They must sit in the mode's band and
//!   within one capture ([`max_span_mhz`]). SDRs not listed use xng's plan.
//! - Several modes on one SDR: `XNG_MODES` takes `<serial>=acars+vdl2@30`
//!   and `XNG_CHANNELS` `<serial>+vdl2=136.725/136.975` for each extra mode
//!   (a bare `<serial>=` list is the first mode's). xng opens the radio once
//!   for all of them, so every mode's channels must fit one capture of the
//!   radio ([`crate::sdr_models`] `usable_mhz`); see [`check_shared_fit`].
//! - `XNG_FEED_AIRFRAMES`: `true` (default) or `false`.
//! - Airband voice: set one or more SDRs to `airband` in `XNG_MODES` and
//!   list the channels in `XNG_AIRBAND_CHANNELS` (`120.500=SFO Tower,
//!   121.800`). The channels are shared out across the airband SDRs, each
//!   hearing channels within its own span ([`airband_span_mhz`]: RTL-SDR 2 MHz,
//!   Airspy Mini 4.8, R2 8; xng picks the rate to match; see
//!   [`allocate_airband`]). When
//!   the device is signed in to Airframes (`atc.json`, written by the
//!   manager's device sign-in) and `XNG_ATC_FEED` isn't `false`, the channels
//!   are fed to the Airframes ATC network. `XNG_TRANSCRIBE=true` adds
//!   on-device transcripts (amd64/arm64 images only).
//!
//! The SDRs xng opens are recorded as `XNG_SDR_<n>` so they show as used by
//! xng. The setup flow's radio list (with radios other apps could give up)
//! is in `xng_radios.rs`.
//!
//! The station position comes from the device settings (config.json
//! `station.latitude/longitude`) when set. xng uses it as is on the device;
//! the ATC feed rounds it per the Airframes location sharing level
//! (`location.rs`).

use serde::Serialize;
use std::collections::HashMap;
use std::path::PathBuf;

use crate::domain::{AirwavesConfig, CatalogApp, SdrDevice, SdrType};
use crate::error::AppError;

pub const APP_ID: &str = "xng";
pub const STATION_ID_KEY: &str = "XNG_STATION_ID";
pub const MODES_KEY: &str = "XNG_MODES";
pub const FEED_KEY: &str = "XNG_FEED_AIRFRAMES";
pub const AIRBAND_CHANNELS_KEY: &str = "XNG_AIRBAND_CHANNELS";
pub const ATC_FEED_KEY: &str = "XNG_ATC_FEED";
pub const ATC_NAME_KEY: &str = "XNG_ATC_STATION_NAME";
pub const TRANSCRIBE_KEY: &str = "XNG_TRANSCRIBE";
/// Sonde radios scan 400-406 MHz for sondes (`true`, the default) or only
/// decode their listed channels (`false`).
pub const SONDE_SCAN_KEY: &str = "XNG_SONDE_SCAN";
/// Sonde frequencies or ranges (MHz) the scanner never decodes, comma
/// separated: `403.500, 401.100-401.200`.
pub const SONDE_LOCKOUT_KEY: &str = "XNG_SONDE_LOCKOUT";
/// Amateur callsign or station name for radiosonde uploads.
pub const SONDE_CALLSIGN_KEY: &str = "XNG_SONDE_CALLSIGN";
/// Upload radiosondes to SondeHub (`true`/`false`, default off).
pub const SONDEHUB_KEY: &str = "XNG_SONDEHUB";
/// Optional contact e-mail SondeHub admins can use.
pub const SONDEHUB_EMAIL_KEY: &str = "XNG_SONDEHUB_EMAIL";
/// Send radiosondes to APRS-IS (`true`/`false`, default off).
pub const APRS_KEY: &str = "XNG_APRS";
/// APRS callsign with SSID (default the sonde callsign).
pub const APRS_CALLSIGN_KEY: &str = "XNG_APRS_CALLSIGN";
/// Radiosonde history inside the container (the cache volume).
/// Publish xng's own web interface (dashboard, airband and sonde pages) on
/// the device's port 8090. Off keeps it on the app network, where Airwaves
/// OS still reads it.
pub const WEB_UI_KEY: &str = "XNG_WEB_UI";
/// Feed drone detections to Airframes (`[outputs.airframes] drones`).
pub const STDC_KEY: &str = "XNG_AIRFRAMES_STDC";
pub const DRONES_KEY: &str = "XNG_AIRFRAMES_DRONES";
/// The station file the running xng had, kept by [`prepare`] until the
/// install that follows it succeeds.
const STATION_PREV: &str = "station.toml.prev";

/// After the install that followed [`prepare`]: on success forget the old
/// station file; on failure put it back (or remove the new one when there
/// was none), so the container still running keeps a file it can start with.
pub async fn finish_station(installed: bool) {
    finish_station_in(&apps_dir().join(APP_ID), installed).await
}

async fn finish_station_in(dir: &std::path::Path, installed: bool) {
    let (path, prev) = (dir.join("station.toml"), dir.join(STATION_PREV));
    let had_prev = tokio::fs::try_exists(&prev).await.unwrap_or(false);
    let r = match (installed, had_prev) {
        (true, true) => tokio::fs::remove_file(&prev).await,
        (true, false) => Ok(()),
        (false, true) => tokio::fs::rename(&prev, &path).await,
        (false, false) => match tokio::fs::remove_file(&path).await {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
            r => r,
        },
    };
    if let Err(e) = r {
        tracing::warn!("xng station file in {}: {e}", dir.display());
    }
}

/// Modes whose whole output is drone detections (xng's
/// `airframes_quic::is_drone_mode`); `ble`/`ble5` are general Bluetooth.
pub fn is_drone_mode(mode: &str) -> bool {
    matches!(mode, "rid-wifi" | "dji-droneid" | "drone-link" | "fpv" | "analog-video")
}

/// First xng that reads `drones` under `[outputs.airframes]`; older images
/// refuse a station file that has it.
pub const DRONES_XNG: (u32, u32, u32) = (0, 37, 0);
/// The container port xng serves its web interface and API on.
pub const HTTP_CONTAINER_PORT: u16 = 8080;
pub const CONTAINER_SONDE_HISTORY: &str = "/var/cache/xng/sondes";
/// Optional per-SDR channel lists for plan modes,
/// `<serial|id>=<mhz>/<mhz>/...` separated by commas or newlines. SDRs not
/// listed use the mode's built-in plan (xng picks the busiest window).
pub const CHANNELS_KEY: &str = "XNG_CHANNELS";
/// xng's Beast output inside the app network (dump1090 style), for feeder
/// apps that need an ADS-B source (`provides: beast` in the catalog).
const BEAST_LISTEN: &str = "0.0.0.0:30005";
/// xng's SBS (BaseStation) output inside the app network, for feeders that
/// read SBS (ADSBHub). xng puts every mode's positions on it, so it is only
/// on when ADS-B is xng's only mode, or the image can keep the others off it
/// ([`image_splits_feeds`]).
const SBS_LISTEN: &str = "0.0.0.0:30003";
/// xng's NMEA (AIVDM) TCP output inside the app network, for the AIS Networks
/// Feeder (`provides: nmea`). On whenever a radio is on AIS.
const NMEA_LISTEN: &str = "0.0.0.0:10110";
/// xng's UAT (978 MHz) outputs inside the app network, in dump978's formats
/// and on its ports (`provides: uat`, `uat_json`). On whenever a radio is on
/// UAT and the image has them.
const UAT_RAW_LISTEN: &str = "0.0.0.0:30978";
const UAT_JSON_LISTEN: &str = "0.0.0.0:30979";
/// First xng with `uat-raw`, `uat-json` and `mode-s-only`. Older images
/// refuse a station file that has them.
pub const FEED_OUTPUTS_XNG: (u32, u32, u32) = (0, 48, 0);

/// True when the image serves UAT to feeders and can keep positions converted
/// from UAT, HFDL and ACARS off its Beast and SBS outputs.
pub fn image_splits_feeds(image: &str) -> bool {
    image_at_least(image, FEED_OUTPUTS_XNG)
}

/// What the station file the manager last wrote says about ADS-B: whether a
/// radio is on adsb, and whether the Beast output is on (files written by
/// managers before 1.0.65 have no Beast output; re-applying xng adds it).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct AdsbState {
    pub adsb: bool,
    pub beast: bool,
    pub unsafe_source: bool,
    /// The SBS output is on (Beast is safe and every radio is on ADS-B).
    pub sbs: bool,
    /// An SBS output would carry nothing but ADS-B: every radio is on it, or
    /// xng keeps the other modes off.
    pub only_adsb: bool,
}

/// xng's Beast server shares a bus with display traffic: UAT and HFDL can
/// synthesize squitters, unless xng keeps them off (`split`: the station
/// file's `mode-s-only`). Multiple 1090 receivers mix clocks either way.
fn beast_source<'a>(sessions: impl Iterator<Item = (&'a str, &'a str)>, split: bool) -> AdsbState {
    let mut state = AdsbState::default();
    let mut only_adsb = true;
    for (mode, sdr) in sessions {
        only_adsb &= mode == "adsb";
        if mode == "adsb" {
            state.unsafe_source |= state.adsb || !matches!(
                sdr.split(',').next(),
                Some("driver=rtlsdr" | "driver=airspy" | "driver=hackrf" | "driver=sdrplay")
            );
            state.adsb = true;
        } else if !split && (matches!(mode, "uat" | "hfdl") || !MODES.contains(&mode)) {
            state.unsafe_source = true;
        }
    }
    state.unsafe_source &= state.adsb;
    state.beast = state.adsb && !state.unsafe_source;
    state.only_adsb = state.adsb && (only_adsb || split);
    state.sbs = state.beast && state.only_adsb;
    state
}

/// The ADS-B outputs a plan gets; `split` as in [`beast_source`].
fn planned_adsb(sessions: &[Session], split: bool) -> AdsbState {
    beast_source(sessions.iter().map(|s| (s.mode.as_str(), s.sdr.as_str())), split)
}

fn planned_uat(sessions: &[Session], split: bool) -> bool {
    split && sessions.iter().any(|s| s.mode == "uat")
}

fn planned_nmea(sessions: &[Session]) -> bool {
    sessions.iter().any(|s| s.mode == "ais")
}

/// Whether an xng change must be checked against the feeders that read its
/// outputs: when XNG_MODES changed, or when the plan drops an output the
/// running station has (the same modes plan differently once a radio is
/// added, removed or taken by another app).
fn sources_need_check(modes_changed: bool, running: Serving, planned: Serving) -> bool {
    modes_changed
        || (running.beast && !planned.beast)
        || (running.sbs && !planned.sbs)
        || (running.nmea && !planned.nmea)
        || (running.uat && !planned.uat)
}

/// The outputs feeders can read from xng.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
struct Serving {
    beast: bool,
    sbs: bool,
    nmea: bool,
    uat: bool,
}

/// What the station file the manager last wrote says about UAT: whether a
/// radio is on it, and whether xng serves it to feeders.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct UatState {
    pub uat: bool,
    pub serving: bool,
}

pub fn uat_state_of(station_toml: &str) -> UatState {
    let Ok(v) = toml::from_str::<toml::Table>(station_toml) else {
        return UatState::default();
    };
    let uat = v
        .get("session")
        .and_then(|s| s.as_array())
        .is_some_and(|s| s.iter().any(|s| s.get("mode").and_then(|m| m.as_str()) == Some("uat")));
    let output = |name: &str| v.get("outputs").and_then(|o| o.get(name)).is_some();
    UatState { uat, serving: uat && output("uat-raw") && output("uat-json") }
}

/// [`uat_state_of`] for the installed xng's station file.
pub fn uat_state() -> UatState {
    std::fs::read_to_string(apps_dir().join(APP_ID).join("station.toml"))
        .map(|t| uat_state_of(&t))
        .unwrap_or_default()
}

/// What the station file the manager last wrote says about AIS: whether a
/// radio is on AIS, and whether the NMEA output is on (files written before
/// the AIS Networks Feeder have none; re-applying xng adds it).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct AisState {
    pub ais: bool,
    pub nmea: bool,
}

pub fn ais_state_of(station_toml: &str) -> AisState {
    let Ok(v) = toml::from_str::<toml::Table>(station_toml) else {
        return AisState::default();
    };
    let ais = v
        .get("session")
        .and_then(|s| s.as_array())
        .is_some_and(|s| s.iter().any(|s| s.get("mode").and_then(|m| m.as_str()) == Some("ais")));
    let nmea = v
        .get("outputs")
        .and_then(|o| o.get("nmea-tcp"))
        .and_then(|b| b.as_str())
        .is_some_and(|b| !b.trim().is_empty());
    AisState { ais, nmea: ais && nmea }
}

/// [`ais_state_of`] for the installed xng's station file.
pub fn ais_state() -> AisState {
    std::fs::read_to_string(apps_dir().join(APP_ID).join("station.toml"))
        .map(|t| ais_state_of(&t))
        .unwrap_or_default()
}

/// `image` is the one xng runs: an image that can split its feeds serves
/// ADS-B from any plan once it is re-applied, even if the file predates that.
pub fn adsb_state_of(station_toml: &str, image: &str) -> AdsbState {
    let Ok(v) = toml::from_str::<toml::Table>(station_toml) else {
        return AdsbState::default();
    };
    let Some(sessions) = v.get("session").and_then(|s| s.as_array()) else {
        return AdsbState::default();
    };
    let source = |split| beast_source(sessions.iter().map(|s| (
        s.get("mode").and_then(|m| m.as_str()).unwrap_or(""),
        s.get("sdr").and_then(|m| m.as_str()).unwrap_or(""),
    )), split);
    let split = v
        .get("outputs")
        .and_then(|o| o.get("mode-s-only"))
        .and_then(|b| b.as_bool())
        .unwrap_or(false);
    // What the running xng serves safely, and what a re-applied one could.
    let now = source(split);
    let mut state = source(split || image_splits_feeds(image));
    state.beast &= now.beast;
    state.sbs &= now.sbs;
    let output = |name: &str| {
        v.get("outputs")
            .and_then(|o| o.get(name))
            .and_then(|b| b.as_str())
            .is_some_and(|b| !b.trim().is_empty())
    };
    state.beast &= output("beast");
    state.sbs &= output("sbs");
    state
}

/// [`adsb_state_of`] for the installed xng's station file.
pub fn adsb_state(image: &str) -> AdsbState {
    std::fs::read_to_string(apps_dir().join(APP_ID).join("station.toml"))
        .map(|t| adsb_state_of(&t, image))
        .unwrap_or_default()
}

/// Prefix of the keys that record which SDRs xng opened
/// (`XNG_SDR_1=driver=rtlsdr,serial=...`), so other apps and the radio list
/// see them as taken by xng. Written by [`prepare`]; never set by hand.
pub const SDR_RECORD_PREFIX: &str = "XNG_SDR_";
/// ATC credentials inside the container (the app dir is mounted at /etc/xng).
pub const CONTAINER_ATC_CREDENTIALS: &str = "/etc/xng/atc.json";

/// Modes the station file may name, in the order the setup offers them.
/// Most run from xng's built-in plan without hand-picked channels;
/// [`needs_channels`] lists the ones that don't have one, and `airband` takes
/// its channels from XNG_AIRBAND_CHANNELS. xng's `aero-c` (C-band feeder
/// bursts) is left out: it needs a C-band LNB in front of the radio.
pub const MODES: &[&str] = &[
    "airband", "acars", "vdl2", "hfdl", "adsb", "uat", "ads-l", "aero", "iridium", "std-c",
    "ais", "vdes", "dsc", "navtex", "sonde", "sarsat", "vor", "ils", "dme", "aprs",
    "meshtastic", "meshcore", "fanet", "pocsag", "flex", "eot", "atcs", "itc", "time", "ft8", "ft4", "wspr",
    "rid-wifi", "dji-droneid", "drone-link", "fpv", "analog-video", "ble", "ble5", "bt-classic",
];

/// First xng release that runs each newer mode; older images refuse a
/// station file that names it.
pub fn mode_min_xng(mode: &str) -> Option<(u32, u32, u32)> {
    match mode {
        "fanet" | "rid-wifi" | "dji-droneid" | "drone-link" | "fpv" | "analog-video" | "ble"
        | "ble5" | "bt-classic" => Some((0, 36, 0)),
        "itc" => Some((0, 37, 0)),
        "ft8" | "ft4" | "wspr" => Some((0, 42, 0)),
        _ => None,
    }
}


/// Modes xng has no built-in channel plan for: the radio needs its own list.
pub fn needs_channels(mode: &str) -> bool {
    matches!(mode, "aero" | "vor" | "ils" | "dme")
}

/// Manager-side directory holding per-app config (`<dir>/<app id>/...`).
pub fn apps_dir() -> PathBuf {
    std::env::var("AIRWAVES_APPS_DIR")
        .ok()
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("/etc/airwaves/apps"))
}

/// The same directory as the Docker host sees it, for bind mounts. Equal to
/// [`apps_dir`] on devices (/etc/airwaves is mounted at the same path); the
/// dev compose file overrides it.
pub fn host_apps_dir() -> PathBuf {
    std::env::var("AIRWAVES_HOST_APPS_DIR")
        .ok()
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(apps_dir)
}

#[derive(Debug, Clone, PartialEq, Default)]
pub struct Session {
    pub sdr: String,
    pub mode: String,
    pub gain: Option<f64>,
    /// Channels in MHz (`131.550`); empty = the mode's plan.
    pub channels: Vec<String>,
    /// The manager's id of the SDR (`usb-...`), to record the assignment.
    pub device_id: String,
    /// Airband sessions: this radio's share of XNG_AIRBAND_CHANNELS
    /// (frequency, label), from [`allocate_airband`].
    pub airband_channels: Vec<(String, Option<String>)>,
    /// The serial as the radio list shows it (`AIRSPY SN:...`), which the
    /// control app keys radios by; `sdr` carries the driver's form.
    pub key: String,
    /// Widest spread of airband channels this radio hears at once, in MHz
    /// ([`airband_span_mhz`]); 0 means [`AIRBAND_MAX_SPAN_MHZ`].
    pub airband_span_mhz: f64,
    /// Sonde sessions: scanner settings that differ from xng's defaults.
    pub sonde: Option<SondeScan>,
}

/// Sonde band scanning settings for a sonde session (`[session.sonde]`).
#[derive(Debug, Clone, PartialEq, Default)]
pub struct SondeScan {
    pub scan: bool,
    pub lockout: Vec<String>,
}

/// Frequency range (MHz) a radio type can tune, roughly; used to offer only
/// the modes a radio can actually receive.
fn tuning_range_mhz(device_type: &SdrType) -> &'static [(f64, f64)] {
    match device_type {
        // R820T/R828D tuners; HF and MF only on HF-capable models (V4,
        // direct sampling), which the USB ids don't reveal, so they are
        // allowed.
        SdrType::RtlSdr => &[(0.4, 1766.0)],
        SdrType::Airspy => &[(24.0, 1800.0)],
        SdrType::AirspyHf => &[(0.0005, 31.0), (60.0, 260.0)],
        SdrType::HackRf => &[(1.0, 6000.0)],
        SdrType::SdrPlay => &[(0.001, 2000.0)],
        SdrType::FuncubeDongle | SdrType::Unknown => &[],
    }
}

/// What a radio tunes (MHz) as the user sees it: its type's range shifted
/// down by the frequency converter in front of it (a 120 MHz SpyVerter
/// makes an Airspy's 24 MHz floor 0, so it hears HF).
fn device_ranges_mhz(d: &SdrDevice) -> Vec<(f64, f64)> {
    shifted_ranges(tuning_range_mhz(&d.device_type), crate::radio_settings::offset_mhz(d))
}

fn shifted_ranges(ranges: &[(f64, f64)], offset_mhz: f64) -> Vec<(f64, f64)> {
    ranges
        .iter()
        .filter_map(|(a, b)| {
            let (a, b) = ((a - offset_mhz).max(0.0), b - offset_mhz);
            (b > a).then_some((a, b))
        })
        .collect()
}

/// The band (MHz) each mode needs; a radio supports the mode when it can
/// tune the whole band.
pub fn mode_band_mhz(mode: &str) -> Option<(f64, f64)> {
    Some(match mode {
        "airband" => (118.0, 137.0),
        "acars" => (129.0, 132.0),
        "vdl2" => (136.6, 137.0),
        "hfdl" => (2.9, 22.0),
        "adsb" => (1090.0, 1090.0),
        "uat" => (978.0, 978.0),
        "ais" => (161.9, 162.1),
        "iridium" => (1616.0, 1627.0),
        "std-c" => (1537.0, 1542.0),
        "sonde" => (400.0, 406.0),
        "aero" => (1525.0, 1559.0),
        "ads-l" => (868.0, 868.6),
        "vdes" => (161.9, 162.1),
        "dsc" => (2.1, 16.9),
        "navtex" => (0.49, 0.52),
        "sarsat" => (406.0, 406.1),
        "vor" => (108.0, 118.0),
        // Localizers (108.1 to 112) and glide slopes (328.6 to 335.4).
        "ils" => (108.1, 335.4),
        "dme" => (962.0, 1213.0),
        "aprs" => (144.3, 146.0),
        // Meshtastic and MeshCore: the 868 (EU) and 915 (US) ISM bands.
        "meshtastic" | "meshcore" => (863.0, 928.0),
        "pocsag" => (138.0, 932.0),
        "flex" => (929.0, 932.0),
        "eot" => (452.9, 458.0),
        "atcs" => (896.0, 936.0),
        "time" => (2.5, 20.0),
        "ft8" | "wspr" => (1.8, 29.7),
        "ft4" => (3.5, 29.7),
        // FANET on the ADS-L channels: 868.2 (EU) and 920.8 MHz.
        "fanet" => (868.0, 921.0),
        // ITC (rail PTC) channels 80 to 220 on the 25 kHz raster.
        "itc" => (219.5, 223.1),
        // 2.4 GHz Wi-Fi channel 6 and the drone control/video bands.
        "rid-wifi" => (2400.0, 2483.5),
        "drone-link" => (2400.0, 2483.5),
        "dji-droneid" => (2399.0, 5832.0),
        // 5.8 GHz analog FPV video.
        "fpv" | "analog-video" => (5645.0, 5945.0),
        // Bluetooth advertising channels (2402, 2426, 2480 MHz).
        "ble" | "ble5" | "bt-classic" => (2402.0, 2480.0),
        _ => return None,
    })
}

/// Modes this kind of radio can run, in [`MODES`] order (no converter).
#[cfg(test)]
pub fn supported_modes(device_type: &SdrType) -> Vec<&'static str> {
    modes_within(device_type, tuning_range_mhz(device_type))
}

/// Modes this radio can run, counting a converter in front of it.
pub fn supported_modes_for(d: &SdrDevice) -> Vec<&'static str> {
    modes_within(&d.device_type, &device_ranges_mhz(d))
}

fn modes_within(device_type: &SdrType, ranges: &[(f64, f64)]) -> Vec<&'static str> {
    if driver(device_type).is_none() {
        return Vec::new();
    }
    MODES
        .iter()
        .copied()
        .filter(|m| {
            mode_band_mhz(m).is_some_and(|(lo, hi)| {
                ranges.iter().any(|(a, b)| *a <= lo && hi <= *b)
            })
        })
        .collect()
}

/// Widest spread of channels one capture holds for a plan mode, in MHz:
/// 80% of the mode's usual sample rate (2.4 MS/s; 2 MS/s for the LoRa
/// meshes and ADS-L; 768 kS/s for the HF modes).
pub fn max_span_mhz(mode: &str) -> f64 {
    match mode {
        "hfdl" | "dsc" | "navtex" | "time" | "ft8" | "ft4" | "wspr" => 0.6,
        "meshtastic" | "meshcore" | "ads-l" | "fanet" => 1.6,
        _ => 1.9,
    }
}

/// Modes that decode the whole capture at one frequency; they take no
/// channel list.
pub fn is_wideband(mode: &str) -> bool {
    matches!(
        mode,
        "adsb" | "uat" | "rid-wifi" | "dji-droneid" | "drone-link" | "fpv" | "analog-video"
            | "ble" | "ble5" | "bt-classic"
    )
}

#[derive(Debug, Clone, PartialEq)]
struct Override {
    /// One or more modes; `off` alone.
    modes: Vec<String>,
    gain: Option<f64>,
}

/// Most modes one radio runs at once.
pub const MAX_MODES_PER_RADIO: usize = 4;

/// First xng release that opens one radio for several sessions.
pub const SHARED_RADIO_XNG: (u32, u32, u32) = (0, 31, 0);

/// True when the xng image can run several modes on one radio. Images
/// without a version tag (`latest`, digests) are assumed to.
pub fn image_shares_radios(image: &str) -> bool {
    image_at_least(image, SHARED_RADIO_XNG)
}

/// First xng release that picks the sample rate from an airband radio's
/// channel spread (xng #262). Older ones capture at the mode's plan rate
/// (2.4 to 3 MS/s) and exit when a channel falls outside it, so airband
/// radios stay at [`AIRBAND_MAX_SPAN_MHZ`] with them.
pub const WIDE_AIRBAND_XNG: (u32, u32, u32) = (0, 31, 0);

/// True when the xng image hears each airband radio's full width.
pub fn image_hears_wide_airband(image: &str) -> bool {
    image_at_least(image, WIDE_AIRBAND_XNG)
}

/// First xng that scans the sonde band and reads `[session.sonde]`. Older
/// images refuse a station file that has the table, so it is only written
/// for these (they scan by default either way).
pub const SONDE_SCAN_XNG: (u32, u32, u32) = (0, 35, 0);

/// These official images omit native HF+ and Bookworm's Soapy Airspy
/// module serves the R2/Mini only. Keep custom and newer builds independent.
pub fn missing_hf_driver(image: &str) -> bool {
    let image = image.split('@').next().unwrap_or_default();
    image.strip_prefix("ghcr.io/airframesio/xng:").is_some_and(|tag| {
        matches!(tag.trim_start_matches('v'),
            "0.42.0" | "0.42.1" | "0.42.2" | "0.42.3" | "0.43.0" | "0.43.1" | "0.43.2")
    })
}

fn session_serial(d: &SdrDevice) -> Option<&str> {
    d.configured_serial.as_deref().or(d.serial.as_deref()).map(str::trim).filter(|s| !s.is_empty())
}

fn image_sessions(
    image: &str, mut radios: Vec<&SdrDevice>, modes: &str, channels: &str,
) -> Result<Vec<Session>, AppError> {
    if !missing_hf_driver(image) || !radios.iter().any(|d| matches!(d.device_type, SdrType::AirspyHf)) {
        return sessions_with_channels(radios, modes, channels).map_err(AppError::BadRequest);
    }
    // Parse only keys that sessions_with_channels can actually select.
    // Old USB addresses and aliases can outlive a replug. A skipped radio's
    // alias can also match another radio's serial. Keep exact active matches.
    radios.retain(|d| !matches!(d.device_type, SdrType::AirspyHf));
    let mut keys = std::collections::HashSet::new();
    for d in &radios {
        keys.insert(d.id.as_str());
        if let Some(serial) = session_serial(d) {
            keys.insert(serial);
        }
    }
    let active = |records: &str, per_mode: bool| records.split([',', '\n']).filter(|entry| {
        let key = entry.split('=').next().unwrap_or_default().trim();
        keys.contains(key) || (per_mode && key.rsplit_once('+').is_some_and(|(base, _)| keys.contains(base)))
    }).collect::<Vec<_>>().join(",");
    let sessions = sessions_with_channels(radios, &active(modes, false), &active(channels, true))
        .map_err(AppError::BadRequest)?;
    let why = format!("{image} lacks the Airspy HF+ driver. Update to an xng image with native HF+ support or choose another receiver.");
    if sessions.is_empty() {
        return Err(AppError::BadRequest(why));
    }
    tracing::warn!("xng: leaving Airspy HF+ out. {why}");
    Ok(sessions)
}

/// First xng with SDRplay support in its image (SoapySDRPlay3, SDRplay's
/// API downloaded on the device once the license is accepted) and the
/// `bandwidth=` radio key (xng #415).
pub const SDRPLAY_XNG: (u32, u32, u32) = (0, 40, 0);

/// First xng that applies `offset=` (a frequency converter) on SoapySDR
/// radios (RTL-SDR, HackRF, SDRplay).
pub const OFFSET_SOAPY_XNG: (u32, u32, u32) = (0, 38, 0);
/// First xng that applies `offset=` on its native Airspy and Airspy HF+
/// backends too (and reads `upconverter=`/`downconverter=`).
pub const OFFSET_NATIVE_XNG: (u32, u32, u32) = (0, 41, 0);

/// True when the xng image tunes this kind of radio through a converter.
pub fn image_applies_offset(image: &str, device_type: &SdrType) -> bool {
    match device_type {
        SdrType::Airspy | SdrType::AirspyHf => image_at_least(image, OFFSET_NATIVE_XNG),
        _ => image_at_least(image, OFFSET_SOAPY_XNG),
    }
}

/// First xng whose native HackRF backend applies `ppm=`.
pub const PPM_HACKRF_XNG: (u32, u32, u32) = (0, 43, 0);
/// First xng whose native Airspy R2 / Mini backend applies `ppm=` (xng #465).
pub const PPM_AIRSPY_XNG: (u32, u32, u32) = (0, 44, 0);

/// The first xng that applies a frequency correction on this kind of radio:
/// `None` for a radio that has none (the Airspy HF+), 0.0.0 where SoapySDR
/// has always taken it.
pub fn ppm_min_xng(device_type: &SdrType) -> Option<(u32, u32, u32)> {
    match device_type {
        SdrType::AirspyHf => None,
        SdrType::Airspy => Some(PPM_AIRSPY_XNG),
        SdrType::HackRf => Some(PPM_HACKRF_XNG),
        _ => Some((0, 0, 0)),
    }
}

/// True when the xng image applies `ppm=` on this kind of radio. An image
/// that would not is given no `ppm=` key: the radio still runs, uncorrected.
pub fn image_applies_ppm(image: &str, device_type: &SdrType) -> bool {
    ppm_min_xng(device_type).is_some_and(|min| image_at_least(image, min))
}

/// Container env that lets xng download SDRplay's API (the user accepted
/// SDRplay's license on the Radios page).
pub const SDRPLAY_LICENSE_ENV: &str = "XNG_SDRPLAY_LICENSE";

/// True when the xng image runs SDRplay radios and reads `bandwidth=`.
pub fn image_runs_sdrplay(image: &str) -> bool {
    image_at_least(image, SDRPLAY_XNG)
}

/// True when the xng image takes `[session.sonde]`.
pub fn image_scans_sondes(image: &str) -> bool {
    image_at_least(image, SONDE_SCAN_XNG)
}

/// Parse `XNG_SONDE_LOCKOUT`: MHz frequencies or `lo-hi` ranges, separated
/// by commas, spaces or semicolons; returned as xng writes them.
pub fn parse_sonde_lockout(raw: &str) -> Result<Vec<String>, String> {
    let mut out = Vec::new();
    for item in raw
        .split([',', ';', '\n'])
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        let item = item.replace(' ', "");
        let ok = |t: &str| {
            t.parse::<f64>()
                .ok()
                .filter(|f| (390.0..=420.0).contains(f))
        };
        let valid = match item.split_once('-') {
            Some((a, b)) => matches!((ok(a), ok(b)), (Some(a), Some(b)) if a <= b),
            None => ok(&item).is_some(),
        };
        if !valid {
            return Err(format!(
                "XNG_SONDE_LOCKOUT: '{item}' is not a frequency or range in MHz (for example 403.500 or 401.100-401.200)"
            ));
        }
        out.push(item);
    }
    Ok(out)
}

/// First xng release with `[outputs.sonde]` (flight history, SondeHub and
/// APRS uploads, xng #292). Older ones reject the block, so it is left out
/// for them.
pub const SONDE_OUTPUTS_XNG: (u32, u32, u32) = (0, 35, 0);

/// True when the xng image takes `[outputs.sonde]`.
pub fn image_has_sonde_outputs(image: &str) -> bool {
    image_at_least(image, SONDE_OUTPUTS_XNG)
}

/// True when the image's version tag is at least `v`. Images without a
/// version tag (`latest`, digests) are assumed to be.
pub(crate) fn image_at_least(image: &str, v: (u32, u32, u32)) -> bool {
    // The version is in the tag, not in a digest after '@'.
    let image = image.split_once('@').map_or(image, |(name, _)| name);
    let tag = image.rsplit_once(':').map(|(_, t)| t).unwrap_or("");
    let nums: Vec<u32> = tag
        .trim_start_matches('v')
        .split(['.', '-'])
        .take(3)
        .map_while(|p| p.parse().ok())
        .collect();
    match nums.as_slice() {
        [a, b, c] => (*a, *b, *c) >= v,
        _ => true,
    }
}

/// The SoapySDR / native driver name for a device, or None when xng can't
/// open it.
pub fn driver(device_type: &SdrType) -> Option<&'static str> {
    match device_type {
        SdrType::RtlSdr => Some("rtlsdr"),
        SdrType::Airspy => Some("airspy"),
        SdrType::AirspyHf => Some("airspyhf"),
        SdrType::HackRf => Some("hackrf"),
        SdrType::SdrPlay => Some("sdrplay"),
        SdrType::FuncubeDongle | SdrType::Unknown => None,
    }
}

/// What an SDR does when the user hasn't chosen: HF receivers decode HFDL;
/// RTL-SDRs take ACARS, VDL2, ADS-B and AIS in turn; other wideband SDRs
/// start on VDL2.
pub fn default_mode(device_type: &SdrType, rtl_index: usize) -> &'static str {
    match device_type {
        SdrType::AirspyHf => "hfdl",
        SdrType::RtlSdr => ["acars", "vdl2", "adsb", "ais"][rtl_index % 4],
        _ => "vdl2",
    }
}

/// [`default_mode`] for a radio as it is now, converter included: the usual
/// default when the radio can still tune it, else the first mode it can, else
/// `off` (a downconverter can put every mode out of reach).
pub fn default_mode_for(d: &SdrDevice, rtl_index: usize) -> &'static str {
    let usual = default_mode(&d.device_type, rtl_index);
    let modes = supported_modes_for(d);
    if modes.contains(&usual) {
        usual
    } else {
        modes.first().copied().unwrap_or("off")
    }
}

fn parse_overrides(raw: &str) -> Result<HashMap<String, Override>, String> {
    let mut out = HashMap::new();
    for item in raw
        .split([',', '\n'])
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        let (key, value) = item
            .split_once('=')
            .ok_or_else(|| format!("'{item}' should look like <serial>=<mode>"))?;
        let (mode, gain) = match value.split_once('@') {
            Some((m, g)) => {
                let g = g
                    .trim()
                    .parse::<f64>()
                    .map_err(|_| format!("'{item}': gain must be a number of dB"))?;
                (m.trim(), Some(g))
            }
            None => (value.trim(), None),
        };
        let mut modes: Vec<String> = Vec::new();
        for m in mode.split('+').map(|m| m.trim().to_ascii_lowercase()) {
            if m != "off" && !MODES.contains(&m.as_str()) {
                return Err(format!(
                    "'{item}': unknown mode '{m}' (use one of {} or off)",
                    MODES.join(", ")
                ));
            }
            if !modes.contains(&m) {
                modes.push(m);
            }
        }
        if modes.len() > 1 {
            if modes.iter().any(|m| m == "off") {
                return Err(format!("'{item}': off can't be combined with other modes"));
            }
            if let Some(m) = modes.iter().find(|m| is_wideband(m)) {
                return Err(format!(
                    "'{item}': {m} decodes the whole capture at one frequency, so it needs a radio of its own"
                ));
            }
            if modes.len() > MAX_MODES_PER_RADIO {
                return Err(format!(
                    "'{item}': at most {MAX_MODES_PER_RADIO} modes on one radio"
                ));
            }
        }
        out.insert(key.trim().to_string(), Override { modes, gain });
    }
    Ok(out)
}

/// MHz with three decimals, or four when the channel needs them (DSC's
/// 2.1875 MHz).
fn format_mhz(mhz: f64) -> String {
    let three = format!("{mhz:.3}");
    if (three.parse::<f64>().unwrap_or(mhz) - mhz).abs() > 1e-9 {
        format!("{mhz:.4}")
    } else {
        three
    }
}

/// Parse `XNG_CHANNELS`: `<serial|id>=<mhz>/<mhz>/...` per SDR.
pub fn parse_channel_lists(raw: &str) -> Result<HashMap<String, Vec<String>>, String> {
    let mut out = HashMap::new();
    for item in raw
        .split([',', '\n'])
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        let (key, value) = item
            .split_once('=')
            .ok_or_else(|| format!("'{item}' should look like <serial>=131.550/131.725"))?;
        let mut list: Vec<String> = Vec::new();
        for f in value.split('/').map(str::trim).filter(|s| !s.is_empty()) {
            let mhz: f64 = f
                .parse()
                .map_err(|_| format!("'{item}': '{f}' should be a frequency in MHz"))?;
            if !(0.4..=2000.0).contains(&mhz) {
                return Err(format!("'{item}': {f} MHz is out of range"));
            }
            let f = format_mhz(mhz);
            if !list.contains(&f) {
                list.push(f);
            }
        }
        if list.len() > 32 {
            return Err(format!("'{key}': at most 32 channels per radio"));
        }
        out.insert(key.trim().to_string(), list);
    }
    Ok(out)
}

/// Check a radio's channel list against its mode: inside the mode's band
/// and within one capture.
pub fn check_channels(mode: &str, channels: &[String]) -> Result<(), String> {
    if channels.is_empty() {
        return Ok(());
    }
    if mode == "airband" {
        return Err("airband channels are set in XNG_AIRBAND_CHANNELS".into());
    }
    if is_wideband(mode) {
        return Err(format!("{mode} listens on one frequency and takes no channel list"));
    }
    let mhz: Vec<f64> = channels.iter().filter_map(|c| c.parse().ok()).collect();
    if let Some((lo, hi)) = mode_band_mhz(mode) {
        // A little slack around the band for channels at its edges.
        if let Some(f) = mhz.iter().find(|f| **f < lo - 0.5 || **f > hi + 0.5) {
            return Err(format!("{f:.3} MHz is outside the {mode} band ({lo} to {hi} MHz)"));
        }
    }
    // ILS is two bands: localizers (108.1-111.95) and glide slopes
    // (329.15-335.0); nothing between them.
    if mode == "ils" {
        if let Some(f) = mhz.iter().find(|f| **f > 112.5 && **f < 328.6) {
            return Err(format!(
                "{f:.3} MHz is between the ILS localizer (108.1 to 111.95 MHz) and glide slope (329.15 to 335 MHz) bands"
            ));
        }
    }
    let lo = mhz.iter().copied().fold(f64::INFINITY, f64::min);
    let hi = mhz.iter().copied().fold(f64::NEG_INFINITY, f64::max);
    let span = max_span_mhz(mode);
    if hi - lo > span + 1e-9 {
        return Err(format!(
            "the {mode} channels span {lo:.3} to {hi:.3} MHz; one radio hears channels within {span} MHz of each other"
        ));
    }
    Ok(())
}

/// One session per usable SDR, in device order.
#[cfg(test)]
pub fn sessions<'a>(
    devices: impl IntoIterator<Item = &'a SdrDevice>,
    modes: &str,
) -> Result<Vec<Session>, String> {
    sessions_with_channels(devices, modes, "")
}

/// [`sessions`] with per-SDR channel lists (`XNG_CHANNELS`).
pub fn sessions_with_channels<'a>(
    devices: impl IntoIterator<Item = &'a SdrDevice>,
    modes: &str,
    channel_lists: &str,
) -> Result<Vec<Session>, String> {
    let overrides = parse_overrides(modes)?;
    let lists = parse_channel_lists(channel_lists)?;
    let mut rtl_index = 0;
    let mut out = Vec::new();
    for d in devices {
        let Some(drv) = driver(&d.device_type) else {
            continue;
        };
        let serial = session_serial(d);
        let chosen = serial
            .and_then(|s| overrides.get(s))
            .or_else(|| overrides.get(&d.id));
        let is_rtl = matches!(d.device_type, SdrType::RtlSdr);
        let (modes, gain) = match chosen {
            Some(o) => (o.modes.clone(), o.gain),
            None => (vec![default_mode_for(d, rtl_index).to_string()], None),
        };
        if is_rtl {
            rtl_index += 1;
        }
        if modes.iter().any(|m| m == "off") {
            continue;
        }
        let name = d.configured_name.as_deref().unwrap_or(&d.name);
        let key = serial.unwrap_or(&d.id).to_string();
        let sdr = match serial {
            Some(s) => format!("driver={drv},serial={}", crate::sdr::driver_serial(s)),
            None => format!("driver={drv}"),
        };
        let mut radio_sessions = Vec::new();
        for (i, mode) in modes.iter().enumerate() {
            let list_for = |k: &str| {
                lists
                    .get(&format!("{k}+{mode}"))
                    .or_else(|| (i == 0).then(|| lists.get(k)).flatten())
            };
            let channels = serial
                .and_then(list_for)
                .or_else(|| list_for(&d.id))
                .cloned()
                .unwrap_or_default();
            check_radio_mode(d, name, mode, &channels, chosen.is_some())?;
            radio_sessions.push(Session {
                sdr: sdr.clone(),
                mode: mode.clone(),
                gain,
                channels,
                device_id: d.id.clone(),
                airband_channels: Vec::new(),
                key: key.clone(),
                airband_span_mhz: if mode == "airband" { airband_span_mhz(d) } else { 0.0 },
                sonde: None,
            });
        }
        if radio_sessions.len() > 1 {
            // Airband shares one capture with the other modes: its channels
            // go in the room they leave (`assign_airband`). xng moves the
            // centre 25 kHz off DC, so leave the same margin as
            // check_shared_fit.
            let usable = crate::sdr_models::usable_mhz(d) - SHARED_DC_MARGIN_MHZ;
            for s in radio_sessions.iter_mut().filter(|s| s.mode == "airband") {
                s.airband_span_mhz = s.airband_span_mhz.min(usable);
            }
            check_shared_fit(d, &radio_sessions)?;
        }
        out.extend(radio_sessions);
    }
    Ok(out)
}

/// Check one mode of a radio: the radio tunes it and its channels fit.
fn check_radio_mode(
    d: &SdrDevice,
    name: &str,
    mode: &str,
    channels: &[String],
    chosen: bool,
) -> Result<(), String> {
    // A radio that can't tune the mode's whole band can still hear the
    // channels listed for it (ILS localizers on an Airspy HF+), so a
    // channel list is checked channel by channel instead.
    if chosen && !is_wideband(mode) && !channels.is_empty() && mode_band_mhz(mode).is_some() {
        let ranges = device_ranges_mhz(d);
        if let Some(f) = channels.iter().find(|f| {
            let mhz: f64 = f.parse().unwrap_or(0.0);
            !ranges.iter().any(|(a, b)| *a <= mhz && mhz <= *b)
        }) {
            return Err(format!("{name} can't tune {f} MHz; pick another channel or radio"));
        }
    } else if chosen && !supported_modes_for(d).contains(&mode) {
        let (lo, hi) = mode_band_mhz(mode).unwrap_or_default();
        return Err(format!(
            "{name} can't tune {mode} ({lo} to {hi} MHz); pick another mode for it"
        ));
    }
    check_channels(mode, channels).map_err(|e| format!("{name}: {e}"))?;
    if needs_channels(mode) && channels.is_empty() {
        return Err(format!(
            "{name}: {mode} has no built-in channel plan; list the channels it should hear"
        ));
    }
    Ok(())
}

/// Where a mode's channels will sit on a shared radio (MHz): its listed
/// channels, else (plan modes) the part of its band nearest `near`.
fn mode_extent(s: &Session, near: Option<f64>) -> Option<(f64, f64)> {
    let listed: Vec<f64> = if s.mode == "airband" {
        s.airband_channels.iter().filter_map(|(f, _)| f.parse().ok()).collect()
    } else {
        s.channels.iter().filter_map(|c| c.parse().ok()).collect()
    };
    if !listed.is_empty() {
        let lo = listed.iter().copied().fold(f64::INFINITY, f64::min);
        let hi = listed.iter().copied().fold(f64::NEG_INFINITY, f64::max);
        return Some((lo, hi));
    }
    if s.mode == "airband" {
        return None;
    }
    let (lo, hi) = mode_band_mhz(&s.mode)?;
    Some(match near {
        // xng picks the plan channels nearest the other modes.
        Some(f) => {
            let p = f.clamp(lo, hi);
            (p, p)
        }
        None => (lo, lo.max(hi.min(lo + max_span_mhz(&s.mode)))),
    })
}

/// Check that the modes sharing one radio fit one capture of it.
/// xng moves a shared capture's center 25 kHz off a channel that sits on DC,
/// so the channels must fit this much inside the usable width (MHz).
pub const SHARED_DC_MARGIN_MHZ: f64 = 0.05;

pub fn check_shared_fit(d: &SdrDevice, sessions: &[Session]) -> Result<(), String> {
    let usable = crate::sdr_models::usable_mhz(d) - SHARED_DC_MARGIN_MHZ;
    let name = d.configured_name.as_deref().unwrap_or(&d.name);
    // Listed channels first, then the plan modes beside them.
    let mut lo = f64::INFINITY;
    let mut hi = f64::NEG_INFINITY;
    let (fixed, auto): (Vec<&Session>, Vec<&Session>) = sessions.iter().partition(|s| {
        !s.channels.is_empty() || (s.mode == "airband" && !s.airband_channels.is_empty())
    });
    for s in fixed.iter().chain(auto.iter()) {
        let near = (lo.is_finite()).then_some((lo + hi) / 2.0);
        if let Some((a, b)) = mode_extent(s, near) {
            lo = lo.min(a);
            hi = hi.max(b);
        }
    }
    if hi - lo > usable + 1e-9 {
        let model = crate::sdr_models::for_device(d);
        let modes: Vec<&str> = sessions.iter().map(|s| s.mode.as_str()).collect();
        return Err(format!(
            "{name}: {} span {lo:.3} to {hi:.3} MHz, but one {} capture holds {usable:.2} MHz; give one of them its own radio or pick channels closer together",
            modes.join(" + "),
            model.name
        ));
    }
    Ok(())
}

#[derive(Serialize)]
#[serde(rename_all = "kebab-case")]
struct StationFile<'a> {
    station_id: &'a str,
    outputs: Outputs,
    session: Vec<SessionFile<'a>>,
}

#[derive(Serialize)]
#[serde(rename_all = "kebab-case")]
struct Outputs {
    feed_airframes: bool,
    http: &'static str,
    metrics: &'static str,
    airframes: AirframesOutput,
    #[serde(skip_serializing_if = "Option::is_none")]
    airband: Option<AirbandOutputsFile>,
    #[serde(skip_serializing_if = "Option::is_none")]
    sonde: Option<SondeOutputsFile>,
    /// Beast binary TCP server (Mode S / ADS-B) for feeder apps such as
    /// Plane.Watch, on the app network only; only with one unmixed 1090 source.
    #[serde(skip_serializing_if = "Option::is_none")]
    beast: Option<&'static str>,
    /// SBS (BaseStation) TCP server for feeders such as ADSBHub; only when
    /// ADS-B is the only mode, so other modes' positions stay off it.
    #[serde(skip_serializing_if = "Option::is_none")]
    sbs: Option<&'static str>,
    /// NMEA (AIVDM) TCP server for the AIS Networks Feeder; only with a radio on AIS.
    #[serde(skip_serializing_if = "Option::is_none")]
    nmea_tcp: Option<&'static str>,
    /// Keep converted UAT, HFDL and ACARS positions off `beast` and `sbs`;
    /// only for images that know it.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    mode_s_only: bool,
    /// UAT TCP servers in dump978's formats, for the ADS-B feeders; only with
    /// a radio on UAT.
    #[serde(skip_serializing_if = "Option::is_none")]
    uat_raw: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    uat_json: Option<&'static str>,
}

/// `[outputs.sonde]`: radiosonde history and uploads.
#[derive(Serialize, Debug, Clone, PartialEq, Default)]
#[serde(rename_all = "kebab-case")]
pub struct SondeOutputsFile {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub callsign: Option<String>,
    /// `[lat, lon, alt]` as other networks may see it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub position: Option<[f64; 3]>,
    pub history_dir: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sondehub: Option<SondeHubFile>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub aprs: Option<AprsFile>,
}

#[derive(Serialize, Debug, Clone, PartialEq, Default)]
#[serde(rename_all = "kebab-case")]
pub struct SondeHubFile {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub contact_email: Option<String>,
}

#[derive(Serialize, Debug, Clone, PartialEq, Default)]
#[serde(rename_all = "kebab-case")]
pub struct AprsFile {
    pub callsign: String,
}

/// The `[outputs.sonde]` block from the xng app settings. `position` is the
/// station position as feeder networks may see it.
pub fn sonde_outputs(
    env: &HashMap<String, String>,
    position: Option<[f64; 3]>,
) -> Result<SondeOutputsFile, String> {
    let get = |k: &str| env.get(k).map(|v| v.trim().to_string()).filter(|v| !v.is_empty());
    let on = |k: &str| {
        get(k).is_some_and(|v| matches!(v.to_ascii_lowercase().as_str(), "true" | "1" | "yes" | "on"))
    };
    let callsign = get(SONDE_CALLSIGN_KEY).map(|c| c.to_ascii_uppercase());
    let sondehub = if on(SONDEHUB_KEY) {
        if callsign.is_none() {
            return Err("Set a callsign or station name for SondeHub uploads.".into());
        }
        Some(SondeHubFile { contact_email: get(SONDEHUB_EMAIL_KEY) })
    } else {
        None
    };
    let aprs = if on(APRS_KEY) {
        let call = get(APRS_CALLSIGN_KEY)
            .map(|c| c.to_ascii_uppercase())
            .or_else(|| callsign.clone())
            .unwrap_or_default();
        // APRS-IS takes CALL or CALL-SSID, the SSID one or two letters or digits.
        let (base, ssid) = call.split_once('-').unwrap_or((&call, "A"));
        let looks_amateur = (3..=6).contains(&base.len())
            && base.chars().all(|c| c.is_ascii_alphanumeric())
            && base.chars().any(|c| c.is_ascii_digit())
            && (1..=2).contains(&ssid.len())
            && ssid.chars().all(|c| c.is_ascii_alphanumeric())
            && !matches!(base, "N0CALL" | "NOCALL" | "MYCALL");
        if !looks_amateur {
            return Err(format!(
                "APRS needs an amateur radio callsign, for example KE7ABC-11 (got \"{call}\")."
            ));
        }
        Some(AprsFile { callsign: call })
    } else {
        None
    };
    Ok(SondeOutputsFile {
        callsign,
        position,
        history_dir: CONTAINER_SONDE_HISTORY.to_string(),
        sondehub,
        aprs,
    })
}

#[derive(Serialize)]
#[serde(rename_all = "kebab-case")]
struct AirframesOutput {
    enabled: bool,
    auto_suffix: bool,
    /// `ports` when only other networks are fed: no feed gateway connection.
    #[serde(skip_serializing_if = "Option::is_none")]
    transport: Option<&'static str>,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    drones: bool,
    /// `[outputs.airframes.<mode>]` for modes also sent to other networks.
    #[serde(flatten)]
    modes: std::collections::BTreeMap<String, ModeTargets>,
}

#[derive(Serialize)]
struct ModeTargets {
    targets: Vec<String>,
}

/// Airframes' ingest for a mode as xng's `targets` take it (no transport:
/// xng uses the mode's usual one, and the feed gateway when connected).
fn airframes_ingest(mode: &str) -> Option<&'static str> {
    match mode {
        "acars" => Some("feed.airframes.io:5550"),
        "vdl2" => Some("feed.airframes.io:5552"),
        "hfdl" => Some("feed.airframes.io:5556"),
        _ => None,
    }
}

/// Set on xng when it feeds other networks but not Airframes, so it doesn't
/// register those stations with an Airframes account it may be signed in to.
pub const STATION_SYNC_ENV: &str = "XNG_STATION_SYNC";

#[derive(Serialize)]
#[serde(rename_all = "kebab-case")]
struct SessionFile<'a> {
    feed: bool,
    sdr: &'a str,
    mode: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    gain: Option<f64>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    channels: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    receiver_pos: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    airband: Option<SessionAirbandFile>,
    #[serde(skip_serializing_if = "Option::is_none")]
    sonde: Option<SessionSondeFile>,
}

#[derive(Serialize)]
#[serde(rename_all = "kebab-case")]
struct SessionSondeFile {
    scan: bool,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    lockout: Vec<String>,
}

/// Airband settings for the station file.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Airband {
    /// (frequency, label)
    pub channels: Vec<(String, Option<String>)>,
    /// Feed the Airframes ATC network under this station name.
    pub atc: Option<String>,
    pub transcribe: bool,
    /// How finely the ATC feed reports the station position, in metres
    /// (0 = 500). Set from the Airframes location sharing level.
    pub atc_precision_m: u32,
}

/// Widest spread of airband channels an RTL-SDR (and any radio we know
/// nothing better about) is set up for. xng captures 2.4 MHz around the
/// middle of the channels; 2 MHz keeps every channel clear of the edges.
pub const AIRBAND_MAX_SPAN_MHZ: f64 = 2.0;

/// Widest spread of airband channels `d` hears at once, in MHz: the usable
/// width of its fastest rate from the SDR catalog ([`crate::sdr_models`]),
/// since xng picks the sample rate from the channels (an Airspy Mini takes
/// 6 MS/s, an R2 10 MS/s). RTL-SDRs keep [`AIRBAND_MAX_SPAN_MHZ`], and wide
/// radios are held to 8 MHz, which twelve channels never need more of.
/// The control app mirrors this (`airbandAllocation.ts`).
pub fn airband_span_mhz(d: &SdrDevice) -> f64 {
    match d.device_type {
        SdrType::RtlSdr | SdrType::Unknown => AIRBAND_MAX_SPAN_MHZ,
        _ => ((crate::sdr_models::usable_mhz(d) * 10.0).round() / 10.0).clamp(0.1, 8.0),
    }
}

/// Parse `XNG_AIRBAND_CHANNELS`: `freq[=label]` separated by commas or
/// newlines. Frequencies are MHz between 108 and 400; how they fit the
/// airband radios is checked by [`allocate_airband`].
pub fn parse_airband_channels(raw: &str) -> Result<Vec<(String, Option<String>)>, String> {
    let mut out: Vec<(String, Option<String>)> = Vec::new();
    for item in raw
        .split([',', '\n'])
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        let (freq, label) = match item.split_once('=') {
            Some((f, l)) => (f.trim(), Some(l.trim()).filter(|l| !l.is_empty())),
            None => (item, None),
        };
        let mhz: f64 = freq
            .parse()
            .map_err(|_| format!("'{item}': the frequency should be in MHz, like 120.500"))?;
        if !(108.0..=400.0).contains(&mhz) {
            return Err(format!(
                "'{item}': {mhz} MHz is outside the airband (108 to 400 MHz)"
            ));
        }
        let freq = format!("{mhz:.3}");
        if out.iter().any(|(f, _)| *f == freq) {
            return Err(format!("{freq} MHz is listed twice"));
        }
        if let Some(l) = label {
            if l.len() > 60 || l.chars().any(char::is_control) {
                return Err(format!(
                    "'{item}': labels are one line of at most 60 characters"
                ));
            }
        }
        out.push((freq, label.map(str::to_string)));
    }
    Ok(out)
}

/// One airband channel: frequency in MHz (`120.500`) and an optional label.
pub type AirbandChannel = (String, Option<String>);

/// The key a radio is known by in the settings: its serial, else the
/// manager's device id (the control app's `XngRadio.key`).
fn session_key(s: &Session) -> &str {
    if !s.key.is_empty() {
        return &s.key;
    }
    s.sdr
        .split(',')
        .find_map(|p| p.strip_prefix("serial="))
        .unwrap_or(&s.device_id)
}

/// Give each airband session its share of `channels`. Radios are taken in
/// the order of their keys (byte order) so the control app, which lists
/// radios in its own order, can show the same split.
pub fn assign_airband(sessions: &mut [Session], channels: &[AirbandChannel]) -> Result<(), String> {
    let mut order: Vec<usize> = (0..sessions.len()).filter(|&i| sessions[i].mode == "airband").collect();
    order.sort_by(|&a, &b| session_key(&sessions[a]).cmp(session_key(&sessions[b])));
    let rooms: Vec<AirbandRoom> = order
        .iter()
        .map(|&i| {
            let s = &sessions[i];
            let span = if s.airband_span_mhz > 0.0 { s.airband_span_mhz } else { AIRBAND_MAX_SPAN_MHZ };
            AirbandRoom::beside(span, sessions.iter().filter(|o| o.device_id == s.device_id && o.sdr == s.sdr && o.mode != "airband"))
        })
        .collect();
    let shares = allocate_airband_rooms(channels, &rooms)?;
    let mut airband: Vec<&mut Session> = sessions.iter_mut().filter(|s| s.mode == "airband").collect();
    airband.sort_by(|a, b| session_key(a).cmp(session_key(b)));
    for (s, share) in airband.into_iter().zip(shares) {
        s.airband_channels = share;
    }
    Ok(())
}

/// Most airband channels one radio is given (xng's CPU per radio; the setup
/// page uses the same limit).
pub const AIRBAND_MAX_CHANNELS_PER_RADIO: usize = 12;

/// Share airband channels out across airband radios that hear `spans[i]`
/// MHz each (in radio key order). Each radio takes a run of neighbouring
/// channels within its span, at most [`AIRBAND_MAX_CHANNELS_PER_RADIO`],
/// using as few radios as possible (wide radios where the channels are
/// spread out); spare radios then take the upper part of the largest share
/// that fits them, so every airband radio has work. Returns one share per
/// radio, in the order of `spans`. The control app (`airbandAllocation.ts`)
/// does the same, so the page shows the split the manager writes.
#[cfg_attr(not(test), allow(dead_code))]
pub fn allocate_airband(
    channels: &[AirbandChannel],
    spans: &[f64],
) -> Result<Vec<Vec<AirbandChannel>>, String> {
    let rooms: Vec<AirbandRoom> = spans.iter().map(|&s| AirbandRoom::alone(s)).collect();
    allocate_airband_rooms(channels, &rooms)
}

/// Room for airband channels on one radio: its span, plus where the other
/// modes on the same radio sit, which have to stay in the same capture.
#[derive(Debug, Clone, PartialEq)]
pub struct AirbandRoom {
    /// What one capture of the radio holds (MHz).
    pub span: f64,
    /// Listed channels of the other modes on the radio (lowest, highest).
    pub fixed: Option<(f64, f64)>,
    /// Bands of the other plan modes without a list; xng tunes the plan
    /// channels nearest the rest ([`mode_extent`]).
    pub plan_bands: Vec<(f64, f64)>,
}

impl AirbandRoom {
    /// A radio that runs airband only.
    pub fn alone(span: f64) -> Self {
        Self { span, fixed: None, plan_bands: Vec::new() }
    }

    /// A radio that also runs `others` (its non-airband sessions).
    pub fn beside<'a>(span: f64, others: impl IntoIterator<Item = &'a Session>) -> Self {
        let mut room = Self::alone(span);
        for o in others {
            let listed: Vec<f64> = o.channels.iter().filter_map(|c| c.parse().ok()).collect();
            if listed.is_empty() {
                if let Some(band) = mode_band_mhz(&o.mode) {
                    room.plan_bands.push(band);
                }
                continue;
            }
            let lo = listed.iter().copied().fold(f64::INFINITY, f64::min);
            let hi = listed.iter().copied().fold(f64::NEG_INFINITY, f64::max);
            room.fixed = Some(room.fixed.map_or((lo, hi), |(a, b)| (a.min(lo), b.max(hi))));
        }
        room
    }

    /// True when airband channels from `lo` to `hi` MHz fit with the other
    /// modes, placed the way [`check_shared_fit`] places them.
    fn fits(&self, lo: f64, hi: f64) -> bool {
        let (mut a, mut b) = self.fixed.map_or((lo, hi), |(x, y)| (x.min(lo), y.max(hi)));
        for &(blo, bhi) in &self.plan_bands {
            let p = ((a + b) / 2.0).clamp(blo, bhi);
            a = a.min(p);
            b = b.max(p);
        }
        b - a <= self.span + 1e-9
    }
}

/// [`allocate_airband`] for radios that may share their capture with other
/// modes: each radio's share fits beside them.
pub fn allocate_airband_rooms(
    channels: &[AirbandChannel],
    rooms: &[AirbandRoom],
) -> Result<Vec<Vec<AirbandChannel>>, String> {
    let spans: Vec<f64> = rooms.iter().map(|r| r.span).collect();
    let radios = spans.len();
    if radios == 0 {
        return Ok(Vec::new());
    }
    let mhz = |c: &AirbandChannel| c.0.parse::<f64>().unwrap_or(0.0);
    let mut sorted = channels.to_vec();
    sorted.sort_by(|a, b| mhz(a).total_cmp(&mhz(b)));
    let f: Vec<f64> = sorted.iter().map(mhz).collect();
    let ranges = match airband_cover(&f, rooms) {
        Some(r) => r,
        None => {
            return Err(format!(
                "the airband channels need {} radios but {radios} {} set to airband; each hears channels within its own span ({}) and at most {AIRBAND_MAX_CHANNELS_PER_RADIO}. Add a radio or drop channels",
                airband_needed(&f, rooms).max(radios + 1),
                if radios == 1 { "is" } else { "are" },
                spans.iter().map(|s| format!("{s} MHz")).collect::<Vec<_>>().join(", ")
            ))
        }
    };
    let mut shares: Vec<Vec<AirbandChannel>> = ranges
        .iter()
        .map(|r| r.map(|(a, b)| sorted[a..b].to_vec()).unwrap_or_default())
        .collect();
    // Spare radios (key order) take the upper part of the largest share
    // that fits them, at most half of it.
    for i in 0..radios {
        if !shares[i].is_empty() {
            continue;
        }
        let mut order: Vec<usize> = (0..radios).filter(|&j| shares[j].len() > 1).collect();
        order.sort_by(|&a, &b| shares[b].len().cmp(&shares[a].len()).then(a.cmp(&b)));
        for j in order {
            let g = &shares[j];
            let top = mhz(&g[g.len() - 1]);
            let mut k = g.len() / 2;
            while k > 1 && !rooms[i].fits(mhz(&g[g.len() - k]), top) {
                k -= 1;
            }
            if k >= 1 && rooms[i].fits(mhz(&g[g.len() - k]), top) {
                let at = shares[j].len() - k;
                shares[i] = shares[j].split_off(at);
                break;
            }
        }
    }
    if let Some(n) = (channels.len() < radios).then_some(channels.len()) {
        return Err(format!(
            "{radios} radios are set to airband but there are only {n} channels; add channels or use a radio for another mode"
        ));
    }
    Ok(shares)
}

/// The end of the run of channels a radio with `room` takes from index
/// `i`; `i` itself when channel `i` doesn't fit it.
fn airband_run(f: &[f64], i: usize, room: &AirbandRoom) -> usize {
    let mut j = i;
    while j < f.len() && j - i < AIRBAND_MAX_CHANNELS_PER_RADIO && room.fits(f[i], f[j]) {
        j += 1;
    }
    j
}

/// Fewest radios covering the sorted frequencies `f`, each radio a run of
/// neighbours within its span: for each radio, the `[start, end)` of its
/// run, or None when unused. None when the radios can't cover them.
/// Radios are tried in order, so ties go to the earlier key.
fn airband_cover(f: &[f64], rooms: &[AirbandRoom]) -> Option<Vec<Option<(usize, usize)>>> {
    use std::collections::HashMap;
    let n = rooms.len().min(20);
    fn best(
        f: &[f64],
        rooms: &[AirbandRoom],
        i: usize,
        used: u32,
        memo: &mut HashMap<(usize, u32), Option<(usize, usize)>>,
    ) -> Option<(usize, usize)> {
        // (radios needed, first radio to use)
        if i >= f.len() {
            return Some((0, usize::MAX));
        }
        if let Some(v) = memo.get(&(i, used)) {
            return *v;
        }
        let mut out: Option<(usize, usize)> = None;
        for r in 0..rooms.len() {
            if used & (1 << r) != 0 {
                continue;
            }
            let j = airband_run(f, i, &rooms[r]);
            if j == i {
                continue;
            }
            if let Some((k, _)) = best(f, rooms, j, used | (1 << r), memo) {
                if out.is_none_or(|(b, _)| k + 1 < b) {
                    out = Some((k + 1, r));
                }
            }
        }
        memo.insert((i, used), out);
        out
    }
    let rooms = &rooms[..n];
    let mut memo = HashMap::new();
    let mut ranges = vec![None; rooms.len()];
    let (mut i, mut used) = (0usize, 0u32);
    while i < f.len() {
        let (_, r) = best(f, rooms, i, used, &mut memo)?;
        let j = airband_run(f, i, &rooms[r]);
        ranges[r] = Some((i, j));
        used |= 1 << r;
        i = j;
    }
    Some(ranges)
}

/// How many radios the channels would need: the radios set to airband
/// first (the widest run each time), then more radios of the narrowest
/// span among them.
fn airband_needed(f: &[f64], rooms: &[AirbandRoom]) -> usize {
    let mut left: Vec<&AirbandRoom> = rooms.iter().collect();
    let extra = AirbandRoom::alone(
        rooms.iter().map(|r| r.span).fold(f64::INFINITY, f64::min).min(AIRBAND_MAX_SPAN_MHZ),
    );
    let (mut i, mut n) = (0, 0);
    while i < f.len() {
        let (k, j) = left
            .iter()
            .enumerate()
            .map(|(k, r)| (k, airband_run(f, i, r)))
            .filter(|&(_, j)| j > i)
            .max_by(|a, b| a.1.cmp(&b.1).then(b.0.cmp(&a.0)))
            .unwrap_or((usize::MAX, airband_run(f, i, &extra).max(i + 1)));
        if k != usize::MAX {
            left.remove(k);
        }
        i = j;
        n += 1;
    }
    n
}

#[derive(Serialize)]
#[serde(rename_all = "kebab-case")]
struct AirbandOutputsFile {
    #[serde(skip_serializing_if = "Option::is_none")]
    atc: Option<AtcFile>,
    #[serde(skip_serializing_if = "Option::is_none")]
    transcribe: Option<TranscribeFile>,
}

#[derive(Serialize)]
#[serde(rename_all = "kebab-case")]
struct AtcFile {
    credentials: &'static str,
    station_name: String,
    location_precision_m: u32,
}

#[derive(Serialize)]
struct TranscribeFile {}

#[derive(Serialize)]
#[serde(rename_all = "kebab-case")]
struct SessionAirbandFile {
    channel: Vec<ChannelFile>,
}

#[derive(Serialize)]
#[serde(rename_all = "kebab-case")]
struct ChannelFile {
    freq: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    label: Option<String>,
}

/// Render `station.toml`.
#[cfg(test)]
pub fn render_station(
    station_id: &str,
    feed_airframes: bool,
    receiver_pos: Option<(f64, f64)>,
    sessions: &[Session],
    airband: &Airband,
) -> String {
    render_station_with(station_id, feed_airframes, receiver_pos, sessions, airband, None)
}

/// [`render_station`] with the radiosonde block.
#[cfg(test)]
pub fn render_station_with(
    station_id: &str,
    feed_airframes: bool,
    receiver_pos: Option<(f64, f64)>,
    sessions: &[Session],
    airband: &Airband,
    sonde: Option<SondeOutputsFile>,
) -> String {
    render_station_full(station_id, feed_airframes, receiver_pos, sessions, airband, sonde, ExtraSharing::default())
}

/// Payloads described as local in earlier versions of Control require
/// their own affirmative switch even when the gateway accepts the mode.
#[derive(Default)]
struct ExtraSharing {
    paused: String,
    drones: bool,
    stdc: bool,
    /// Other networks that take ACARS, VDL2 and HFDL
    /// ([`crate::datalink_networks`]).
    networks: Vec<&'static crate::datalink_networks::Network>,
    /// The image can split its feeds ([`image_splits_feeds`]).
    split: bool,
}

/// Where each datalink mode goes when other networks are picked, and which
/// sessions are fed. A mode's targets are shared by all its sessions, so:
/// when any session of the mode feeds Airframes, the mode goes to Airframes
/// and the networks, and a session paused for Airframes sends nowhere (it
/// can't skip Airframes alone); when none does (Airframes off, or every
/// session of the mode paused), every session of the mode goes to the
/// networks only.
struct DatalinkPlan {
    modes: std::collections::BTreeMap<String, ModeTargets>,
    /// Modes whose targets leave Airframes out.
    networks_only: std::collections::BTreeSet<String>,
}

fn datalink_plan<'a>(
    sessions: impl Iterator<Item = (&'a str, bool)> + Clone,
    networks: &[&'static crate::datalink_networks::Network],
) -> DatalinkPlan {
    let mut plan = DatalinkPlan { modes: Default::default(), networks_only: Default::default() };
    for mode in crate::datalink_networks::MODES {
        let mut of_mode = sessions.clone().filter(|(m, _)| *m == mode).peekable();
        if of_mode.peek().is_none() {
            continue;
        }
        let nets: Vec<String> = networks
            .iter()
            .filter_map(|n| n.feeds.get(mode))
            .map(crate::datalink_networks::target)
            .collect();
        if nets.is_empty() {
            continue;
        }
        let airframes = of_mode.any(|(_, fed)| fed);
        let mut targets = Vec::new();
        if airframes {
            targets.extend(airframes_ingest(mode).map(str::to_owned));
        } else {
            plan.networks_only.insert(mode.to_string());
        }
        targets.extend(nets);
        plan.modes.insert(mode.to_string(), ModeTargets { targets });
    }
    plan
}
fn render_station_full(
    station_id: &str,
    feed_airframes: bool,
    receiver_pos: Option<(f64, f64)>,
    sessions: &[Session],
    airband: &Airband,
    sonde: Option<SondeOutputsFile>,
    extra: ExtraSharing,
) -> String {
    let drones = extra.drones;
    let pos = receiver_pos.map(|(lat, lon)| format!("{lat:.4},{lon:.4}"));
    let has_airband = sessions.iter().any(|s| s.mode == "airband");
    let airband_outputs =
        (has_airband && (airband.atc.is_some() || airband.transcribe)).then(|| {
            AirbandOutputsFile {
                atc: airband.atc.as_ref().map(|name| AtcFile {
                    credentials: CONTAINER_ATC_CREDENTIALS,
                    station_name: name.clone(),
                    location_precision_m: if airband.atc_precision_m == 0 {
                        500
                    } else {
                        airband.atc_precision_m
                    },
                }),
                transcribe: airband.transcribe.then_some(TranscribeFile {}),
            }
        });
    // Explicit exclusions survive gateway capability changes and fallback.
    let airframes_fed = |s: &Session| {
        feed_airframes
            && share_mode(&s.mode, drones, extra.stdc)
            && !session_paused(&extra.paused, session_key(s), &s.mode)
    };
    let datalink = datalink_plan(
        sessions.iter().map(|s| (s.mode.as_str(), airframes_fed(s))),
        &extra.networks,
    );
    let others_only = !feed_airframes && !datalink.modes.is_empty();
    let adsb = planned_adsb(sessions, extra.split);
    let uat = planned_uat(sessions, extra.split);
    let file = StationFile {
        station_id,
        outputs: Outputs {
            feed_airframes,
            http: "0.0.0.0:8080",
            metrics: "0.0.0.0:9090",
            airframes: AirframesOutput {
                enabled: feed_airframes || others_only,
                auto_suffix: true,
                transport: others_only.then_some("ports"),
                drones: drones && feed_airframes,
                modes: datalink.modes,
            },
            airband: airband_outputs,
            sonde,
            beast: adsb.beast.then_some(BEAST_LISTEN),
            sbs: adsb.sbs.then_some(SBS_LISTEN),
            nmea_tcp: planned_nmea(sessions).then_some(NMEA_LISTEN),
            mode_s_only: extra.split && adsb.beast,
            uat_raw: uat.then_some(UAT_RAW_LISTEN),
            uat_json: uat.then_some(UAT_JSON_LISTEN),
        },
        session: sessions
            .iter()
            .map(|s| SessionFile {
                feed: airframes_fed(s) || datalink.networks_only.contains(&s.mode),
                sdr: &s.sdr,
                mode: &s.mode,
                gain: s.gain,
                channels: if s.mode == "airband" {
                    Vec::new()
                } else {
                    s.channels.iter().map(|c| format!("{c}M")).collect()
                },
                receiver_pos: pos.clone(),
                airband: (s.mode == "airband").then(|| SessionAirbandFile {
                    channel: s
                        .airband_channels
                        .iter()
                        .map(|(freq, label)| ChannelFile {
                            freq: freq.clone(),
                            label: label.clone(),
                        })
                        .collect(),
                }),
                sonde: s.sonde.as_ref().filter(|_| s.mode == "sonde").map(|o| SessionSondeFile {
                    scan: o.scan,
                    lockout: o.lockout.clone(),
                }),
            })
            .collect(),
    };
    let body = toml::to_string(&file).expect("station file serializes");
    format!(
        "# Written by airwaves-manager from the xng app settings; edits are\n\
         # replaced on the next install or reconfigure.\n{body}"
    )
}

/// Publish xng's web interface on the host, or not (XNG_WEB_UI, on by
/// default). Without the host port it stays reachable on the app network
/// as `airwaves-xng:8080`, which is all Airwaves OS itself needs.
pub fn apply_web_ui(app: &mut CatalogApp) {
    let on = app
        .env
        .get(WEB_UI_KEY)
        .map(|v| v.trim().to_ascii_lowercase())
        .is_none_or(|v| !matches!(v.as_str(), "false" | "0" | "no" | "off"));
    if !on {
        for p in app.ports.iter_mut().filter(|p| p.container_port == HTTP_CONTAINER_PORT) {
            p.host_port = None;
        }
    }
}

/// Station idents are short uppercase tokens (letters, digits, '-', '_').
pub fn normalize_station_id(raw: &str) -> Result<String, String> {
    let id = raw.trim().to_ascii_uppercase();
    if id.is_empty() {
        return Err(
            "Set a station ID (for example XX-KSEA) so Airframes can credit your feed.".into(),
        );
    }
    if id.len() > 40
        || !id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
    {
        return Err(format!(
            "Station ID '{raw}' may only use letters, digits, '-' and '_' (40 characters at most)."
        ));
    }
    Ok(id)
}

/// True for the keys [`record_sessions`] writes.
pub fn is_session_record_key(key: &str) -> bool {
    key.starts_with(SDR_RECORD_PREFIX)
        || key
            .strip_prefix(crate::sdr::SDR_ID_ENV_PREFIX)
            .is_some_and(|k| k.starts_with(SDR_RECORD_PREFIX))
}

/// Drop the recorded sessions (before validation, so xng's own old record
/// never conflicts with the new plan).
pub fn clear_session_records(env: &mut HashMap<String, String>) {
    env.retain(|k, _| !is_session_record_key(k));
}

/// Record the SDRs xng opens as `XNG_SDR_<n>` (plus the exact device id), so
/// the radio list shows them as used by xng and other apps can't take them.
pub fn record_sessions(env: &mut HashMap<String, String>, sessions: &[Session]) {
    clear_session_records(env);
    // One record per radio: several modes on one radio are one claim on it.
    let mut seen = std::collections::HashSet::new();
    let radios = sessions.iter().filter(|s| seen.insert(s.device_id.as_str()));
    for (i, s) in radios.enumerate() {
        let key = format!("{SDR_RECORD_PREFIX}{}", i + 1);
        env.insert(
            crate::sdr::sdr_id_env_key(&key),
            s.device_id.clone(),
        );
        env.insert(key, s.sdr.clone());
    }
}

pub(crate) fn receiver_pos(config: &AirwavesConfig) -> Option<(f64, f64)> {
    let (lat, lon) = (config.station.latitude, config.station.longitude);
    let valid = lat.is_finite()
        && lon.is_finite()
        && (-90.0..=90.0).contains(&lat)
        && (-180.0..=180.0).contains(&lon)
        && !(lat == 0.0 && lon == 0.0);
    valid.then_some((lat, lon))
}

fn opted_in(env: &HashMap<String, String>, key: &str) -> bool {
    env.get(key).is_some_and(|v| {
        matches!(v.trim().to_ascii_lowercase().as_str(), "true" | "1" | "yes" | "on")
    })
}

pub(crate) const PAUSED: &str = "AIRWAVES_PAUSED_XNG_SESSIONS";

pub(crate) fn session_token(radio: &str, mode: &str) -> String {
    crate::routes::key(&[&crate::sdr::serial_key(radio), mode])
}

pub(crate) fn session_paused(mask: &str, radio: &str, mode: &str) -> bool {
    let token = session_token(radio, mode);
    mask.split(';').any(|entry| entry.trim() == token)
}

fn share_mode(mode: &str, drones: bool, stdc: bool) -> bool {
    matches!(mode, "acars" | "vdl2" | "hfdl" | "aero" | "ais" | "sonde" | "iridium")
        || (mode == "std-c" && stdc)
        || (drones && is_drone_mode(mode))
}

/// Explicit saved choices only. No claim that a radio is present or sending.
pub(crate) fn sharing_records(env: &HashMap<String, String>) -> Vec<(String, String)> {
    let mut rows = Vec::new();
    let drones = opted_in(env, DRONES_KEY);
    let stdc = opted_in(env, STDC_KEY);
    if let Some(Ok(records)) = env.get(MODES_KEY).map(|s| parse_overrides(s)) {
        for (radio, settings) in records {
            for mode in settings.modes {
                if share_mode(&mode, drones, stdc) {
                    rows.push((radio.clone(), mode));
                }
            }
        }
    }
    rows
}

/// A private station may have a saved ID. Never register it on sign-in.
pub fn shared_station_id(env: &HashMap<String, String>) -> Option<String> {
    if !opted_in(env, FEED_KEY) {
        return None;
    }
    normalize_station_id(env.get(STATION_ID_KEY)?).ok()
}

/// Ignore sharing defaults from cached catalogs. Apply recorded settings and
/// explicit wizard choices afterwards.
pub fn local_defaults(app: &mut CatalogApp) {
    if app.id == APP_ID {
        for key in [FEED_KEY, ATC_FEED_KEY, DRONES_KEY, STDC_KEY, SONDEHUB_KEY, APRS_KEY] {
            app.env.insert(key.to_string(), "false".into());
        }
        app.env.insert(crate::datalink_networks::NETWORKS_KEY.to_string(), String::new());
    }
}

/// Feeders that read an output of xng's which `planned` no longer has. The
/// owner has to give such a feeder another source first.
fn check_dependents(config: &AirwavesConfig, planned: Serving, split: bool) -> Result<(), String> {
    let Serving { beast, sbs, .. } = planned;
    for id in crate::adsb_networks::feeder_apps() {
        let settings = crate::handlers::apps::recorded_app_env(config, id);
        let on_xng = |k: &str| settings.get(k).is_some_and(|host| crate::app_sources::xng_host(host));
        if !beast && on_xng("BEASTHOST") {
            return Err(format!(
                "{id} uses xng for ADS-B. Keep one 1090 MHz radio{}, or change the feeder source first.",
                if split { "" } else { " without UAT or HFDL" }
            ));
        }
        if !sbs && on_xng("SBSHOST") {
            return Err(format!(
                "{id} uses xng's SBS output, which needs {}. Change the feeder source first.",
                if split { "one 1090 MHz radio" } else { "ADS-B to be xng's only mode" }
            ));
        }
        if !planned.uat && [crate::adsb_networks::UAT_HOST_KEY, "UAT_RECEIVER_HOST"].iter().any(|k| on_xng(k)) {
            return Err(format!(
                "{id} uses xng for UAT. Keep a radio on UAT (978 MHz), or change the feeder's UAT source first."
            ));
        }
    }
    let relay = crate::handlers::apps::recorded_app_env(config, crate::ais_networks::RELAY_APP);
    let relay_on_xng = relay
        .get(crate::ais_networks::HOST_KEY)
        .is_some_and(|host| crate::app_sources::xng_host(host));
    if relay_on_xng && !planned.nmea {
        return Err("The AIS Networks Feeder uses xng for AIS. Keep a radio on AIS, or change the feeder's source first.".into());
    }
    Ok(())
}

/// xng can hand all its radios to other apps: no feeder reads from it.
pub(crate) fn check_can_stop(config: &AirwavesConfig) -> Result<(), String> {
    check_dependents(config, Serving::default(), true)
}

/// Write the station file for `app` (the xng catalog entry with the user's
/// env merged in) and give the container the whole USB bus, since its
/// sessions can open any attached SDR.
pub async fn prepare(
    app: &mut CatalogApp,
    config: &AirwavesConfig,
    devices: &[SdrDevice],
) -> Result<(), AppError> {
    let env = &app.env;
    let flag = |key: &str, default: bool| {
        env.get(key)
            .map(|v| v.trim().to_ascii_lowercase())
            .filter(|v| !v.is_empty())
            .map(|v| !matches!(v.as_str(), "false" | "0" | "no" | "off"))
            .unwrap_or(default)
    };
    let feed = opted_in(env, FEED_KEY);
    let raw_id = env.get(STATION_ID_KEY).map(String::as_str).unwrap_or("").trim();
    let mut networks = crate::datalink_networks::chosen(env).map_err(AppError::BadRequest)?;
    if !networks.is_empty() && raw_id.is_empty() {
        let names = networks.iter().map(|n| n.name.as_str()).collect::<Vec<_>>().join(" and ");
        return Err(AppError::BadRequest(format!(
            "Set a station ID (for example XX-KSEA) so {names} can tell your feed apart."
        )));
    }
    if !networks.is_empty() && !image_at_least(&app.image, crate::datalink_networks::MIN_XNG) {
        // The Feeds page says so; an old pinned image still starts.
        tracing::info!("xng: this image can't send to other networks; update xng to use them");
        networks.clear();
    }
    let private_id = !feed && raw_id.is_empty();
    let station_id = if private_id {
        "LOCAL".to_string()
    } else {
        normalize_station_id(raw_id).map_err(AppError::BadRequest)?
    };
    // Leave SDRs that other apps were given to those apps.
    let taken: Vec<_> = crate::sdr::assignments_from_config(config)
        .into_iter()
        .filter(|r| r.app_id.as_deref() != Some(APP_ID))
        .collect();
    let free: Vec<&SdrDevice> = devices
        .iter()
        .filter(|d| {
            !taken.iter().any(|r| {
                r.device_id.as_deref() == Some(d.id.as_str())
                    || match (r.serial.as_deref(), d.serial.as_deref()) {
                        (Some(a), Some(b)) => {
                            crate::sdr::serial_key(a) == crate::sdr::serial_key(b)
                        }
                        _ => false,
                    }
            })
        })
        .collect();
    let mut sessions = image_sessions(
        &app.image, free,
        env.get(MODES_KEY).map(String::as_str).unwrap_or(""),
        env.get(CHANNELS_KEY).map(String::as_str).unwrap_or(""),
    )?;
    // SDRplay radios need SDRplay's API, which xng downloads only once the
    // user accepted SDRplay's license, and an xng that has the support.
    let device_of = |id: &str| devices.iter().find(|d| d.id == id);
    let sdrplay_image = image_runs_sdrplay(&app.image);
    let sdrplay_license = crate::radio_settings::sdrplay_license_accepted(config);
    let sdrplay_skipped = if sdrplay_image && sdrplay_license {
        None
    } else if !sdrplay_image {
        Some(format!(
            "SDRplay radios need xng {}.{}.{} or newer, and this device has {}. Update xng first.",
            SDRPLAY_XNG.0, SDRPLAY_XNG.1, SDRPLAY_XNG.2, app.image
        ))
    } else {
        Some("SDRplay radios need SDRplay's API: accept SDRplay's license on the Radios page first.".to_string())
    };
    if let Some(why) = &sdrplay_skipped {
        let before = sessions.len();
        sessions.retain(|s| !device_of(&s.device_id).is_some_and(crate::radio_settings::is_sdrplay));
        if sessions.len() < before {
            tracing::warn!("xng: leaving SDRplay radios out. {why}");
            if sessions.is_empty() {
                return Err(AppError::BadRequest(why.clone()));
            }
        }
    }
    let uses_sdrplay = sessions
        .iter()
        .any(|s| device_of(&s.device_id).is_some_and(crate::radio_settings::is_sdrplay));
    // Each radio's settings (bias tee, gain stages, filter, antenna,
    // notches) go on its sdr string; every session of a radio gets the same
    // keys, so shared captures still open it once.
    // A converter in front of a radio needs an xng that tunes through it;
    // an older one would tune the radio to the wanted frequency itself.
    let before = sessions.len();
    sessions.retain(|s| {
        let Some(d) = device_of(&s.device_id) else { return true };
        let has_offset = crate::radio_settings::for_device(config, d).offset_mhz.is_some();
        !has_offset || image_applies_offset(&app.image, &d.device_type)
    });
    if sessions.len() < before {
        let why = format!(
            "A frequency offset (upconverter) on an Airspy needs xng {}.{}.{} or newer ({}.{}.{} for other radios), and this device has {}. Update xng first.",
            OFFSET_NATIVE_XNG.0, OFFSET_NATIVE_XNG.1, OFFSET_NATIVE_XNG.2,
            OFFSET_SOAPY_XNG.0, OFFSET_SOAPY_XNG.1, OFFSET_SOAPY_XNG.2, app.image
        );
        tracing::warn!("xng: leaving radios with a frequency offset out. {why}");
        if sessions.is_empty() {
            return Err(AppError::BadRequest(why));
        }
    }
    for s in sessions.iter_mut() {
        if let Some(d) = device_of(&s.device_id) {
            let rs = crate::radio_settings::for_device(config, d);
            if !rs.gains.is_empty() {
                // Named stages replace the mode's overall gain.
                s.gain = None;
            }
            s.sdr.push_str(&rs.sdr_args(sdrplay_image));
            s.sdr.push_str(&rs.offset_arg());
            if image_applies_ppm(&app.image, &d.device_type) {
                s.sdr.push_str(&rs.ppm_arg());
            } else if rs.ppm.is_some() {
                tracing::warn!(
                    "xng: {} runs without its frequency correction, which {} does not apply to this radio",
                    s.device_id, app.image
                );
            }
        }
    }
    let mut radios_seen = std::collections::HashSet::new();
    if sessions.iter().any(|s| !radios_seen.insert(s.device_id.as_str()))
        && !image_shares_radios(&app.image)
    {
        return Err(AppError::BadRequest(format!(
            "Several modes on one radio needs xng {}.{}.{} or newer, and this device has {}. Update xng first.",
            SHARED_RADIO_XNG.0, SHARED_RADIO_XNG.1, SHARED_RADIO_XNG.2, app.image
        )));
    }
    if sessions.is_empty() {
        return Err(AppError::BadRequest(
            "xng found no free SDR. Plug one in, free one from another app, or check XNG_MODES for SDRs set to off."
                .into(),
        ));
    }

    // Reject a change before touching station.toml if it would strand a
    // configured feeder. The user can switch that feeder to another source.
    // A restored mixed plan must still decode locally. An image that can't
    // split its feeds gets no Beast output then, so it cannot continue
    // forwarding synthesized frames.
    // The same XNG_MODES can still plan differently (a radio added or gone),
    // so a plan that drops an output the running station has is checked too.
    let prior = crate::handlers::apps::recorded_app_env(config, APP_ID);
    let split = image_splits_feeds(&app.image);
    let AdsbState { beast, sbs, .. } = planned_adsb(&sessions, split);
    let planned = Serving { beast, sbs, nmea: planned_nmea(&sessions), uat: planned_uat(&sessions, split) };
    let was = adsb_state(&app.image);
    let running = Serving { beast: was.beast, sbs: was.sbs, nmea: ais_state().ais, uat: uat_state().serving };
    if sources_need_check(prior.get(MODES_KEY) != env.get(MODES_KEY), running, planned) {
        check_dependents(config, planned, split).map_err(AppError::BadRequest)?;
    }

    // Modes newer than the installed xng.
    if let Some((s, v)) = sessions.iter().find_map(|s| {
        mode_min_xng(&s.mode)
            .filter(|v| !image_at_least(&app.image, *v))
            .map(|v| (s, v))
    }) {
        return Err(AppError::BadRequest(format!(
            "{} needs xng {}.{}.{} or newer, and this device has {}. Update xng first.",
            s.mode, v.0, v.1, v.2, app.image
        )));
    }

    if !image_hears_wide_airband(&app.image) {
        for s in sessions.iter_mut().filter(|s| s.mode == "airband") {
            s.airband_span_mhz = s.airband_span_mhz.min(AIRBAND_MAX_SPAN_MHZ);
        }
    }
    let mut airband = Airband::default();
    let airband_sessions = sessions.iter().filter(|s| s.mode == "airband").count();
    if airband_sessions > 0 {
        airband.channels = parse_airband_channels(
            env.get(AIRBAND_CHANNELS_KEY)
                .map(String::as_str)
                .unwrap_or(""),
        )
        .map_err(AppError::BadRequest)?;
        if airband.channels.is_empty() {
            return Err(AppError::BadRequest(
                "An SDR is set to airband: list its channels in XNG_AIRBAND_CHANNELS, e.g. 120.500=Tower, 121.800=Ground.".into(),
            ));
        }
        assign_airband(&mut sessions, &airband.channels).map_err(AppError::BadRequest)?;
        // An airband share on a radio that also runs another mode has to
        // fit one capture with it.
        for d in devices {
            let shared: Vec<Session> =
                sessions.iter().filter(|s| s.device_id == d.id).cloned().collect();
            if shared.len() > 1 && shared.iter().any(|s| s.mode == "airband") {
                check_shared_fit(d, &shared).map_err(AppError::BadRequest)?;
            }
        }
        if opted_in(env, ATC_FEED_KEY) {
            if crate::airframes::signed_in().await {
                let name = env
                    .get(ATC_NAME_KEY)
                    .map(|s| s.trim().to_string())
                    .filter(|s| !s.is_empty())
                    .unwrap_or_else(|| config.device.name.clone());
                airband.atc = Some(if name.trim().is_empty() {
                    station_id.clone()
                } else {
                    name
                });
            } else {
                tracing::info!(
                    "xng airband: not signed in to Airframes, so the ATC feed stays off"
                );
            }
        }
        airband.transcribe = flag(TRANSCRIBE_KEY, false);
        airband.atc_precision_m = crate::location::atc_precision_m(config);
    }

    // Sonde scanning: only settings that differ from xng's defaults are
    // written, and only for images that read them.
    if sessions.iter().any(|s| s.mode == "sonde") {
        let lockout =
            parse_sonde_lockout(env.get(SONDE_LOCKOUT_KEY).map(String::as_str).unwrap_or(""))
                .map_err(AppError::BadRequest)?;
        let scan = flag(SONDE_SCAN_KEY, true);
        if !scan || !lockout.is_empty() {
            if image_scans_sondes(&app.image) {
                for s in sessions.iter_mut().filter(|s| s.mode == "sonde") {
                    s.sonde = Some(SondeScan {
                        scan,
                        lockout: lockout.clone(),
                    });
                }
            } else {
                tracing::info!("xng sonde: this xng image has no band scanning settings; update xng to use them");
            }
        }
    }

    crate::sdr::raise_usbfs_limit();
    // Radiosonde history and uploads, for xng releases that take them.
    let sonde = if sessions.iter().any(|s| s.mode == "sonde") && image_has_sonde_outputs(&app.image) {
        let position = crate::location::shared_position(&config.station, config.station.sharing.feeders)
            .map(|(lat, lon)| [lat, lon, f64::from(config.station.altitude_m)]);
        Some(sonde_outputs(env, position).map_err(AppError::BadRequest)?)
    } else {
        None
    };
    // On unless the user turned it off, and written only when a radio runs a
    // drone mode. xng sends drone reports only for the modes the feed gateway
    // lists in its WELCOME, so they start flowing by themselves once
    // Airframes takes them.
    let drones = opted_in(env, DRONES_KEY) && sessions.iter().any(|s| is_drone_mode(&s.mode));
    if drones && feed && !image_at_least(&app.image, DRONES_XNG) {
        tracing::info!("xng drones: this xng image can't feed drone detections; update xng to use it");
    }
    let drones = drones && image_at_least(&app.image, DRONES_XNG);
    let toml = render_station_full(
        &station_id,
        feed,
        receiver_pos(config),
        &sessions,
        &airband,
        sonde,
        ExtraSharing {
            drones,
            stdc: opted_in(env, STDC_KEY),
            paused: env.get(PAUSED).cloned().unwrap_or_default(),
            networks: networks.clone(),
            split,
        },
    );
    let dir = apps_dir().join(APP_ID);
    tokio::fs::create_dir_all(&dir)
        .await
        .map_err(|e| AppError::Internal(format!("create {}: {e}", dir.display())))?;
    let path = dir.join("station.toml");
    // Keep the file the running xng was started with until the install
    // succeeds: a failed pull leaves the old container, which may refuse
    // modes only the new image has (restore_station puts it back).
    let prev = dir.join(STATION_PREV);
    let _ = tokio::fs::remove_file(&prev).await;
    if tokio::fs::try_exists(&path).await.unwrap_or(false) {
        tokio::fs::copy(&path, &prev)
            .await
            .map_err(|e| AppError::Internal(format!("keep {}: {e}", path.display())))?;
    }
    tokio::fs::write(&path, toml)
        .await
        .map_err(|e| AppError::Internal(format!("write {}: {e}", path.display())))?;

    if !private_id {
        app.env.insert(STATION_ID_KEY.to_string(), station_id);
    }
    if !feed && !networks.is_empty() {
        app.env.insert(STATION_SYNC_ENV.to_string(), "off".to_string());
    } else {
        app.env.remove(STATION_SYNC_ENV);
    }
    if uses_sdrplay {
        app.env.insert(SDRPLAY_LICENSE_ENV.to_string(), "accept".to_string());
    } else {
        app.env.remove(SDRPLAY_LICENSE_ENV);
    }
    record_sessions(&mut app.env, &sessions);
    app.env.insert(
        crate::sdr::SDR_USB_ACCESS_ENV_KEY.to_string(),
        "full-bus".to_string(),
    );
    tracing::info!(
        "xng station file written: {} session(s): {}",
        sessions.len(),
        sessions
            .iter()
            .map(|s| format!("{} on {}", s.mode, s.sdr))
            .collect::<Vec<_>>()
            .join(", ")
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_converter_shifts_what_a_radio_tunes() {
        // SpyVerter (120 MHz) on an Airspy: HF opens up, 1090 still fits.
        let r = shifted_ranges(tuning_range_mhz(&SdrType::Airspy), 120.0);
        assert_eq!(r, vec![(0.0, 1680.0)]);
        let hf = modes_within(&SdrType::Airspy, &r);
        assert!(hf.contains(&"hfdl") && hf.contains(&"adsb"), "{hf:?}");
        assert!(!supported_modes(&SdrType::Airspy).contains(&"hfdl"));
        // A downconverter moves the range up.
        assert_eq!(shifted_ranges(&[(24.0, 1800.0)], -1998.0), vec![(2022.0, 3798.0)]);
        assert!(image_applies_offset("ghcr.io/airframesio/xng:0.40.0", &SdrType::RtlSdr));
        assert!(!image_applies_offset("ghcr.io/airframesio/xng:0.40.0", &SdrType::Airspy));
        assert!(image_applies_offset("ghcr.io/airframesio/xng:0.41.0", &SdrType::Airspy));
        assert!(image_applies_ppm("ghcr.io/airframesio/xng:0.36.0", &SdrType::RtlSdr));
        assert!(!image_applies_ppm("ghcr.io/airframesio/xng:0.42.3", &SdrType::HackRf));
        assert!(image_applies_ppm("ghcr.io/airframesio/xng:0.43.0", &SdrType::HackRf));
        assert!(!image_applies_ppm("ghcr.io/airframesio/xng:0.43.2", &SdrType::Airspy));
        assert!(image_applies_ppm("ghcr.io/airframesio/xng:0.44.0", &SdrType::Airspy));
        assert!(!image_applies_ppm("ghcr.io/airframesio/xng:0.44.0", &SdrType::AirspyHf));
    }

    #[test]
    fn sonde_scan_settings_go_in_the_station_file() {
        let mut s = vec![
            Session {
                sdr: "driver=airspy,serial=A".into(),
                mode: "sonde".into(),
                ..Default::default()
            },
            Session {
                sdr: "driver=rtlsdr,serial=B".into(),
                mode: "acars".into(),
                ..Default::default()
            },
        ];
        // Defaults write nothing, so older xng images keep reading the file.
        let plain = render_station("XX", true, None, &s, &Airband::default());
        assert!(!plain.contains("[session.sonde]"), "{plain}");
        s[0].sonde = Some(SondeScan {
            scan: true,
            lockout: vec!["403.500".into(), "401.100-401.200".into()],
        });
        s[1].sonde = Some(SondeScan {
            scan: false,
            lockout: Vec::new(),
        });
        let v: toml::Value =
            toml::from_str(&render_station("XX", true, None, &s, &Airband::default())).unwrap();
        let sonde = &v["session"][0]["sonde"];
        assert_eq!(sonde["scan"].as_bool(), Some(true));
        assert_eq!(sonde["lockout"].as_array().unwrap().len(), 2);
        assert!(
            v["session"][1].get("sonde").is_none(),
            "only sonde sessions carry it"
        );
    }

    #[test]
    fn sonde_lockout_parses_frequencies_and_ranges() {
        assert_eq!(
            parse_sonde_lockout(" 403.500, 401.100 - 401.200;405.1 ").unwrap(),
            vec!["403.500", "401.100-401.200", "405.1"]
        );
        assert!(parse_sonde_lockout("").unwrap().is_empty());
        assert!(
            parse_sonde_lockout("131.550").is_err(),
            "outside the sonde band"
        );
        assert!(
            parse_sonde_lockout("402.2-401.0").is_err(),
            "backwards range"
        );
        assert!(parse_sonde_lockout("abc").is_err());
        assert!(image_scans_sondes("ghcr.io/airframesio/xng:0.35.0"));
        assert!(!image_scans_sondes("ghcr.io/airframesio/xng:0.34.3"));
        assert!(image_scans_sondes("ghcr.io/airframesio/xng:latest"));
    }

    fn dev(id: &str, t: SdrType, serial: Option<&str>) -> SdrDevice {
        SdrDevice {
            id: id.to_string(),
            name: id.to_string(),
            device_type: t,
            vendor_id: 0,
            product_id: 0,
            serial: serial.map(str::to_string),
            status: "available".to_string(),
            assigned_to: None,
            configured_name: None,
            configured_serial: None,
            usb_port: None,
            model: None,
        }
    }

    #[test]
    fn the_default_mode_is_one_the_converter_leaves_in_reach() {
        let plain = dev("usb-9-1", SdrType::Airspy, Some("DEFAULT-MODE-PLAIN"));
        assert_eq!(default_mode_for(&plain, 0), "vdl2");
        // A 1998 MHz downconverter leaves 2022-3798 MHz: VDL2 is out of
        // reach, so the radio starts on a mode it can tune.
        let down = dev("usb-9-2", SdrType::Airspy, Some("DEFAULT-MODE-DOWN"));
        crate::radio_settings::set_offset_for_test("default-mode-down", -1998.0);
        let m = default_mode_for(&down, 0);
        assert_ne!(m, "vdl2");
        assert!(supported_modes_for(&down).contains(&m), "{m}");
        // With nothing in reach the radio is left off.
        let none = dev("usb-9-4", SdrType::Airspy, Some("DEFAULT-MODE-NONE"));
        crate::radio_settings::set_offset_for_test("default-mode-none", -15_000.0);
        assert_eq!(default_mode_for(&none, 0), "off");
        // A SpyVerter keeps VDL2 in reach, so the usual default stays.
        let up = dev("usb-9-3", SdrType::Airspy, Some("DEFAULT-MODE-UP"));
        crate::radio_settings::set_offset_for_test("default-mode-up", 120.0);
        assert_eq!(default_mode_for(&up, 0), "vdl2");
    }

    #[test]
    fn several_modes_share_a_radio_when_they_fit() {
        let mut airspy = dev("usb-1-4", SdrType::Airspy, Some("AIRSPY SN:26A464DC28874393"));
        (airspy.vendor_id, airspy.product_id) = (0x1d50, 0x60a1);
        airspy.model = Some("airspy-mini".into());
        airspy.configured_name = Some("Airspy R2 roof".into());
        let devices = vec![airspy];
        let s = sessions_with_channels(
            &devices,
            "AIRSPY SN:26A464DC28874393=acars+vdl2@30",
            "AIRSPY SN:26A464DC28874393=131.525/131.725, AIRSPY SN:26A464DC28874393+vdl2=136.725/136.975",
        )
        .unwrap();
        assert_eq!(s.len(), 2);
        assert_eq!((s[0].mode.as_str(), s[1].mode.as_str()), ("acars", "vdl2"));
        assert_eq!(s[0].sdr, s[1].sdr);
        assert_eq!(s[1].gain, Some(30.0));
        assert_eq!(s[1].channels, vec!["136.725", "136.975"]);
        // One record for the radio.
        let mut env = HashMap::new();
        record_sessions(&mut env, &s);
        assert_eq!(env.keys().filter(|k| k.starts_with(SDR_RECORD_PREFIX) && !k.contains("__")).count(), 1);
        // Both sessions name the same sdr in the station file.
        let v: toml::Value =
            toml::from_str(&render_station("XX", true, None, &s, &Airband::default())).unwrap();
        assert_eq!(v["session"][0]["sdr"], v["session"][1]["sdr"]);
    }

    #[test]
    fn modes_that_dont_fit_one_capture_are_refused() {
        // An Airspy that isn't named R2 is planned as a Mini: 4.8 MHz.
        let devices = vec![dev("usb-1-4", SdrType::Airspy, Some("AIRSPY SN:26A464DC28874393"))];
        let err = sessions_with_channels(
            &devices,
            "AIRSPY SN:26A464DC28874393=acars+vdl2",
            "AIRSPY SN:26A464DC28874393=131.525",
        )
        .unwrap_err();
        assert!(err.contains("Airspy Mini"), "{err}");
        // An RTL-SDR holds AIS and VDES.
        let rtl = vec![dev("usb-1-1", SdrType::RtlSdr, Some("00000001"))];
        assert_eq!(sessions_with_channels(&rtl, "00000001=ais+vdes", "").unwrap().len(), 2);
        // But not ACARS and VDL2.
        assert!(sessions_with_channels(&rtl, "00000001=acars+vdl2", "00000001=131.550").is_err());
    }

    #[test]
    fn shared_radios_need_a_new_enough_xng() {
        assert!(!image_shares_radios("ghcr.io/airframesio/xng:0.30.1"));
        assert!(image_shares_radios("ghcr.io/airframesio/xng:0.31.0"));
        assert!(image_shares_radios("ghcr.io/airframesio/xng:v1.2.0"));
        assert!(image_shares_radios("ghcr.io/airframesio/xng:latest"));
        // xng 0.30.1 captures airband at its plan rate: 2 MHz per radio.
        assert!(!image_hears_wide_airband("ghcr.io/airframesio/xng:0.30.1"));
        assert!(image_hears_wide_airband("ghcr.io/airframesio/xng:0.31.0"));
        assert!(!image_runs_sdrplay("ghcr.io/airframesio/xng:0.39.1"));
        assert!(image_runs_sdrplay("ghcr.io/airframesio/xng:0.40.0"));
    }

    #[test]
    fn drone_and_bluetooth_modes_need_a_hackrf_of_their_own() {
        let rtl = vec![dev("usb-1-1", SdrType::RtlSdr, Some("1"))];
        assert!(sessions(&rtl, "1=rid-wifi").unwrap_err().contains("can't tune"));
        assert!(sessions(&rtl, "1=ble").unwrap_err().contains("can't tune"));
        // ITC (220 MHz) and FANET (868/921 MHz) are in an RTL-SDR's range.
        assert_eq!(sessions(&rtl, "1=itc").unwrap()[0].mode, "itc");
        assert_eq!(sessions(&rtl, "1=fanet").unwrap()[0].mode, "fanet");
        let hackrf = vec![dev("usb-1-2", SdrType::HackRf, Some("2"))];
        for m in ["rid-wifi", "dji-droneid", "drone-link", "fpv", "analog-video", "ble", "ble5", "bt-classic"] {
            assert_eq!(sessions(&hackrf, &format!("2={m}")).unwrap()[0].mode, m);
        }
        assert!(sessions(&hackrf, "2=rid-wifi+ble").unwrap_err().contains("own"));
    }

    #[tokio::test]
    async fn a_failed_install_puts_the_old_station_file_back() {
        let dir = std::env::temp_dir().join(format!("xng-station-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let (path, prev) = (dir.join("station.toml"), dir.join(STATION_PREV));
        std::fs::write(&path, "new").unwrap();
        std::fs::write(&prev, "old").unwrap();
        finish_station_in(&dir, false).await;
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "old");
        assert!(!prev.exists());
        std::fs::write(&path, "new").unwrap();
        std::fs::write(&prev, "old").unwrap();
        finish_station_in(&dir, true).await;
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "new");
        assert!(!prev.exists());
        // A first install that fails (no older file): the new one goes too.
        std::fs::write(&path, "new").unwrap();
        finish_station_in(&dir, false).await;
        assert!(!path.exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn newer_modes_say_which_xng_they_need() {
        assert_eq!(mode_min_xng("itc"), Some((0, 37, 0)));
        assert_eq!(mode_min_xng("ble"), Some((0, 36, 0)));
        assert_eq!(mode_min_xng("acars"), None);
        assert!(!image_at_least("ghcr.io/airframesio/xng:0.35.6", mode_min_xng("fanet").unwrap()));
        assert!(image_at_least("ghcr.io/airframesio/xng:0.38.0", mode_min_xng("itc").unwrap()));
    }

    #[test]
    fn drone_feeding_goes_in_the_airframes_block() {
        let d = vec![dev("usb-1-2", SdrType::HackRf, Some("2"))];
        let s = sessions(&d, "2=rid-wifi").unwrap();
        let on = render_station_full("XX", true, None, &s, &Airband::default(), None, ExtraSharing { drones: true, ..Default::default() });
        let v: toml::Value = toml::from_str(&on).unwrap();
        assert_eq!(v["outputs"]["airframes"]["drones"].as_bool(), Some(true));
        // Off, or with feeding off, the key is left out (older xng refuse it).
        let off = render_station_full("XX", true, None, &s, &Airband::default(), None, ExtraSharing::default());
        assert!(!off.contains("drones"));
        let no_feed = render_station_full("XX", false, None, &s, &Airband::default(), None, ExtraSharing { drones: true, ..Default::default() });
        assert!(!no_feed.contains("drones"));
        assert!(is_drone_mode("rid-wifi") && is_drone_mode("fpv"));
        assert!(!is_drone_mode("ble") && !is_drone_mode("acars"));
    }

    #[test]
    fn web_interface_is_published_unless_turned_off() {
        let catalog: Vec<CatalogApp> = serde_json::from_str(include_str!(
            "../../../armbian/userpatches/extensions/airwaves-os/config/catalog.json"
        ))
        .unwrap();
        let xng = catalog.iter().find(|a| a.id == APP_ID).unwrap().clone();
        assert_eq!(xng.env.get(WEB_UI_KEY).map(String::as_str), Some("true"));
        let host = |a: &CatalogApp| {
            a.ports.iter().find(|p| p.container_port == HTTP_CONTAINER_PORT).unwrap().host_port
        };
        let mut on = xng.clone();
        apply_web_ui(&mut on);
        assert_eq!(host(&on), Some(8090));
        let mut off = xng.clone();
        off.env.insert(WEB_UI_KEY.into(), "false".into());
        apply_web_ui(&mut off);
        assert_eq!(host(&off), None);
        // Older recorded settings have no key: on.
        let mut old = xng;
        old.env.remove(WEB_UI_KEY);
        apply_web_ui(&mut old);
        assert_eq!(host(&old), Some(8090));
    }

    #[test]
    fn whole_capture_and_off_modes_never_share() {
        let d = vec![dev("usb-1-1", SdrType::RtlSdr, Some("1"))];
        assert!(sessions(&d, "1=adsb+uat").unwrap_err().contains("own"));
        assert!(sessions(&d, "1=off+acars").unwrap_err().contains("off"));
        assert!(sessions(&d, "1=acars+vdl2+ais+vdes+sonde").unwrap_err().contains("at most"));
    }

    #[test]
    fn defaults_follow_the_hardware() {
        let devices = vec![
            dev("a", SdrType::RtlSdr, Some("00000001")),
            dev("b", SdrType::AirspyHf, Some("abc")),
            dev("c", SdrType::RtlSdr, Some("00000002")),
            dev("d", SdrType::FuncubeDongle, None),
        ];
        let s = sessions(&devices, "").unwrap();
        assert_eq!(
            s.iter()
                .map(|s| (s.sdr.as_str(), s.mode.as_str()))
                .collect::<Vec<_>>(),
            vec![
                ("driver=rtlsdr,serial=00000001", "acars"),
                ("driver=airspyhf,serial=abc", "hfdl"),
                ("driver=rtlsdr,serial=00000002", "vdl2"),
            ]
        );
    }

    #[test]
    fn airspy_opens_by_hex_serial_but_keeps_its_key() {
        let devices = vec![dev("usb-1-4", SdrType::Airspy, Some("AIRSPY SN:26A464DC28874393"))];
        let s = sessions(&devices, "AIRSPY SN:26A464DC28874393=airband").unwrap();
        assert_eq!(s[0].sdr, "driver=airspy,serial=26A464DC28874393");
        assert_eq!(s[0].mode, "airband");
        assert_eq!(session_key(&s[0]), "AIRSPY SN:26A464DC28874393");
    }

    #[test]
    fn overrides_pick_mode_gain_or_off() {
        let devices = vec![
            dev("a", SdrType::RtlSdr, Some("00000001")),
            dev("b", SdrType::RtlSdr, Some("00000002")),
            dev("usb-1-3", SdrType::RtlSdr, None),
        ];
        let s = sessions(&devices, "00000001=adsb@42.1\n00000002=off, usb-1-3=AIS").unwrap();
        assert_eq!(
            s,
            vec![
                Session {
                    sdr: "driver=rtlsdr,serial=00000001".into(),
                    mode: "adsb".into(),
                    gain: Some(42.1),
                    device_id: "a".into(),
                    key: "00000001".into(),
                    ..Default::default()
                },
                Session {
                    sdr: "driver=rtlsdr".into(),
                    mode: "ais".into(),
                    gain: None,
                    device_id: "usb-1-3".into(),
                    key: "usb-1-3".into(),
                    ..Default::default()
                },
            ]
        );
    }

    #[test]
    fn bad_overrides_are_explained() {
        let d = vec![dev("a", SdrType::RtlSdr, Some("1"))];
        assert!(sessions(&d, "1=fm").unwrap_err().contains("unknown mode"));
        assert!(sessions(&d, "1=acars@loud").unwrap_err().contains("gain"));
        assert!(sessions(&d, "acars")
            .unwrap_err()
            .contains("<serial>=<mode>"));
    }

    #[test]
    fn station_file_is_valid_toml_with_auto_suffix() {
        let s = vec![Session {
            sdr: "driver=rtlsdr,serial=1".into(),
            mode: "acars".into(),
            gain: Some(40.0),
            ..Default::default()
        }];
        let out = render_station(
            "XX-KSEA",
            true,
            Some((47.6205, -122.3493)),
            &s,
            &Airband::default(),
        );
        let v: toml::Value = toml::from_str(&out).unwrap();
        assert_eq!(v["station-id"].as_str(), Some("XX-KSEA"));
        assert_eq!(v["outputs"]["feed-airframes"].as_bool(), Some(true));
        assert_eq!(
            v["outputs"]["airframes"]["auto-suffix"].as_bool(),
            Some(true)
        );
        assert_eq!(v["session"][0]["mode"].as_str(), Some("acars"));
        assert_eq!(v["session"][0]["gain"].as_float(), Some(40.0));
        assert_eq!(
            v["session"][0]["receiver-pos"].as_str(),
            Some("47.6205,-122.3493")
        );
    }

    #[test]
    fn reconfigure_keeps_the_selected_radio_and_mode_local() {
        let sessions = [("AIRSPY SN:ABC", "acars"), ("AIRSPY SN:ABC", "vdl2"), ("DEF", "acars")]
            .map(|(radio, mode)| Session { key: radio.into(), mode: mode.into(), ..Default::default() });
        let extra = ExtraSharing { paused: format!("other;  {} ; ", session_token("abc", "acars")), ..Default::default() };
        let raw = render_station_full("XX", true, None, &sessions, &Airband::default(), None, extra);
        let v: toml::Value = toml::from_str(&raw).unwrap();
        for (idx, expected) in [false, true, true].into_iter().enumerate() {
            assert_eq!(v["session"][idx]["feed"].as_bool(), Some(expected));
        }
    }

    #[test]
    fn other_networks_get_datalink_modes_next_to_airframes() {
        let italia = vec![crate::datalink_networks::by_id("adsbitalia").unwrap()];
        let sessions = [("A", "acars"), ("A", "vdl2"), ("B", "hfdl"), ("C", "ais"), ("D", "acars")]
            .map(|(radio, mode)| Session { key: radio.into(), mode: mode.into(), ..Default::default() });
        let targets = |v: &toml::Value, mode: &str| -> Option<Vec<String>> {
            v["outputs"]["airframes"].get(mode)?["targets"]
                .as_array()
                .map(|t| t.iter().map(|x| x.as_str().unwrap().to_owned()).collect())
        };
        let feeds = |v: &toml::Value| -> Vec<bool> {
            (0..5).map(|i| v["session"][i]["feed"].as_bool().unwrap()).collect()
        };

        // Airframes on: each datalink mode goes to both; AIS to Airframes only.
        let extra = ExtraSharing { networks: italia.clone(), ..Default::default() };
        let v: toml::Value = toml::from_str(&render_station_full("XX", true, None, &sessions, &Airband::default(), None, extra)).unwrap();
        assert_eq!(targets(&v, "acars").unwrap(), ["feed.airframes.io:5550", "udp://feed.adsbitalia.it:5550"]);
        assert_eq!(targets(&v, "vdl2").unwrap(), ["feed.airframes.io:5552", "udp://feed.adsbitalia.it:5555"]);
        assert_eq!(targets(&v, "hfdl").unwrap(), ["feed.airframes.io:5556", "tcp://feed.adsbitalia.it:5556"]);
        assert_eq!(targets(&v, "ais"), None);
        assert_eq!(v["outputs"]["airframes"].get("transport"), None);
        assert_eq!(feeds(&v), [true; 5]);

        // Airframes off: only the networks, over ports; AIS stays local.
        let extra = ExtraSharing { networks: italia.clone(), ..Default::default() };
        let v: toml::Value = toml::from_str(&render_station_full("XX", false, None, &sessions, &Airband::default(), None, extra)).unwrap();
        assert_eq!(v["outputs"]["airframes"]["enabled"].as_bool(), Some(true));
        assert_eq!(v["outputs"]["airframes"]["transport"].as_str(), Some("ports"));
        assert_eq!(targets(&v, "acars").unwrap(), ["udp://feed.adsbitalia.it:5550"]);
        assert_eq!(targets(&v, "hfdl").unwrap(), ["tcp://feed.adsbitalia.it:5556"]);
        assert_eq!(feeds(&v), [true, true, true, false, true]);

        // One ACARS radio paused for Airframes while the other feeds it: the
        // shared targets include Airframes, so the paused one sends nowhere.
        // HFDL's only radio paused: it goes to ADSB Italia alone.
        let paused = format!("{};{}", session_token("A", "acars"), session_token("B", "hfdl"));
        let extra = ExtraSharing { networks: italia.clone(), paused, ..Default::default() };
        let v: toml::Value = toml::from_str(&render_station_full("XX", true, None, &sessions, &Airband::default(), None, extra)).unwrap();
        assert_eq!(targets(&v, "acars").unwrap(), ["feed.airframes.io:5550", "udp://feed.adsbitalia.it:5550"]);
        assert_eq!(targets(&v, "hfdl").unwrap(), ["tcp://feed.adsbitalia.it:5556"]);
        assert_eq!(feeds(&v), [false, true, true, true, true]);

        // No networks: the file is as before.
        let plain = render_station_full("XX", false, None, &sessions, &Airband::default(), None, ExtraSharing::default());
        let v: toml::Value = toml::from_str(&plain).unwrap();
        assert_eq!(v["outputs"]["airframes"]["enabled"].as_bool(), Some(false));
        assert_eq!(targets(&v, "acars"), None);
        assert_eq!(feeds(&v), [false; 5]);

        // And the status reads back what was written.
        let written = crate::datalink_networks::read_station(&render_station_full(
            "XX", false, None, &sessions, &Airband::default(), None,
            ExtraSharing { networks: italia, ..Default::default() },
        ));
        assert_eq!(written.targets["vdl2"], ["udp://feed.adsbitalia.it:5555"]);
        assert!(!written.targets.contains_key("ais"));
    }

    #[test]
    fn session_sharing_is_explicit_even_for_secondary_modes() {
        let sessions: Vec<_> = ["acars", "adsb", "rid-wifi", "airband", "future", "std-c"]
            .iter().map(|m| Session { mode: m.to_string(), ..Default::default() }).collect();
        for (feed, drones, stdc) in [(false, true, true), (true, false, false), (true, true, false), (true, false, true)] {
            let out = render_station_full("XX", feed, None, &sessions, &Airband::default(), None, ExtraSharing { drones, stdc, ..Default::default() });
            let v: toml::Value = toml::from_str(&out).unwrap();
            for (i, allowed) in [feed, false, feed && drones, false, false, feed && stdc].iter().enumerate() {
                assert_eq!(v["session"][i]["feed"].as_bool(), Some(*allowed));
            }
        }
    }

    #[test]
    fn station_registration_requires_positive_consent() {
        let mut env = HashMap::from([(STATION_ID_KEY.to_string(), "XX".into())]);
        assert_eq!(shared_station_id(&env), None);
        for flag in ["", "false", "typo", "0"] {
            env.insert(FEED_KEY.into(), flag.into());
            assert_eq!(shared_station_id(&env), None);
        }
        env.insert(FEED_KEY.into(), " YES ".into());
        assert_eq!(shared_station_id(&env).as_deref(), Some("XX"));
    }

    #[test]
    fn station_ids_are_checked() {
        assert_eq!(normalize_station_id(" xx-ksea ").unwrap(), "XX-KSEA");
        assert!(normalize_station_id("").is_err());
        assert!(normalize_station_id("XX KSEA").is_err());
        assert!(normalize_station_id("XX\"]\n[x").is_err());
    }

    #[test]
    fn airband_channels_parse_and_reject_junk() {
        let c = parse_airband_channels("120.5=SFO Tower,\n121.8").unwrap();
        assert_eq!(
            c,
            vec![
                ("120.500".to_string(), Some("SFO Tower".to_string())),
                ("121.800".to_string(), None)
            ]
        );
        assert!(parse_airband_channels("88.5")
            .unwrap_err()
            .contains("outside"));
        assert!(parse_airband_channels("tower").unwrap_err().contains("MHz"));
        assert!(parse_airband_channels("118.0,120.0").is_ok());
        // Wide lists are fine here; allocate_airband checks the radios.
        assert!(parse_airband_channels("118.0,127.5").is_ok());
        assert!(parse_airband_channels("120.5,120.500")
            .unwrap_err()
            .contains("twice"));
    }

    #[test]
    fn airband_session_renders_channels_and_atc() {
        let s = vec![
            Session {
                sdr: "driver=rtlsdr,serial=1".into(),
                mode: "acars".into(),
                gain: None,
                ..Default::default()
            },
            Session {
                sdr: "driver=rtlsdr,serial=2".into(),
                mode: "airband".into(),
                gain: None,
                airband_channels: vec![
                    ("120.500".into(), Some("SFO \"Tower\"".into())),
                    ("121.800".into(), None),
                ],
                ..Default::default()
            },
        ];
        let ab = Airband {
            atc: Some("Ridge".into()),
            transcribe: true,
            atc_precision_m: 5000,
            ..Default::default()
        };
        let out = render_station("XX-KSFO", true, None, &s, &ab);
        let v: toml::Value = toml::from_str(&out).unwrap();
        assert!(v["session"][0].get("airband").is_none());
        let ch = &v["session"][1]["airband"]["channel"];
        assert_eq!(ch[0]["freq"].as_str(), Some("120.500"));
        assert_eq!(ch[0]["label"].as_str(), Some("SFO \"Tower\""));
        assert!(ch[1].get("label").is_none());
        let atc = &v["outputs"]["airband"]["atc"];
        assert_eq!(atc["credentials"].as_str(), Some(CONTAINER_ATC_CREDENTIALS));
        assert_eq!(atc["station-name"].as_str(), Some("Ridge"));
        assert_eq!(atc["location-precision-m"].as_integer(), Some(5000));
        assert!(v["outputs"]["airband"].get("transcribe").is_some());
    }

    fn ch(list: &str) -> Vec<(String, Option<String>)> {
        parse_airband_channels(list).unwrap()
    }

    fn freqs(groups: &[Vec<(String, Option<String>)>]) -> Vec<Vec<&str>> {
        groups
            .iter()
            .map(|g| g.iter().map(|c| c.0.as_str()).collect())
            .collect()
    }

    #[test]
    fn airband_channels_are_shared_across_radios() {
        // Two clusters need two radios, lowest first; labels travel along.
        let g = allocate_airband(&ch("124.350=App, 118.700=Twr, 119.100, 125.300"), &[2.0, 2.0]).unwrap();
        assert_eq!(
            freqs(&g),
            vec![vec!["118.700", "119.100"], vec!["124.350", "125.300"]]
        );
        assert_eq!(g[0][0].1.as_deref(), Some("Twr"));
        // Too spread out for one radio.
        let e = allocate_airband(&ch("118.700, 124.350"), &[2.0]).unwrap_err();
        assert!(e.contains("need 2 radios") && e.contains("1 is set"), "{e}");
        // One cluster, two radios: the second takes the upper half.
        let g = allocate_airband(&ch("118.1, 118.3, 118.5, 118.7, 119.0"), &[2.0, 2.0]).unwrap();
        assert_eq!(
            freqs(&g),
            vec![vec!["118.100", "118.300", "118.500"], vec!["118.700", "119.000"]]
        );
        // More radios than channels.
        assert!(allocate_airband(&ch("118.1"), &[2.0, 2.0])
            .unwrap_err()
            .contains("only 1 channels"));
        // At most 12 per radio, even inside 2 MHz.
        let many: Vec<String> = (0..14).map(|i| format!("{:.3}", 118.0 + i as f64 * 0.025)).collect();
        let g = allocate_airband(&ch(&many.join(",")), &[2.0, 2.0]).unwrap();
        assert_eq!((g[0].len(), g[1].len()), (12, 2));
        assert!(allocate_airband(&ch(&many.join(",")), &[2.0]).is_err());
    }

    #[test]
    fn wide_radios_take_the_spread_out_channels() {
        // KSMF Clearance 121.100, Ground 121.700, Tower 125.700 and ATIS
        // 126.750 with KMHR Tower 120.650: 6.1 MHz, too wide for one Mini.
        let list = ch("120.650, 121.100, 121.700, 125.700, 126.750");
        assert!(allocate_airband(&list, &[4.8]).is_err());
        // A Mini and an RTL-SDR: the RTL-SDR (first key) takes the low
        // three, the Mini the rest.
        let g = allocate_airband(&list, &[2.0, 4.8]).unwrap();
        assert_eq!(freqs(&g), vec![vec!["120.650", "121.100", "121.700"], vec!["125.700", "126.750"]]);
        // 4.3 MHz fits one Mini; a spare RTL-SDR takes the upper part that
        // fits its 2 MHz.
        let list = ch("119.400, 120.650, 121.100, 121.700, 123.700");
        let g = allocate_airband(&list, &[4.8]).unwrap();
        assert_eq!(g[0].len(), 5);
        let g = allocate_airband(&list, &[4.8, 2.0]).unwrap();
        assert_eq!(freqs(&g), vec![vec!["119.400", "120.650", "121.100"], vec!["121.700", "123.700"]]);
        // Too many for the radios: the count assumes RTL-SDR spans after
        // the Mini is used.
        let e = allocate_airband(&ch("118.0, 123.0, 128.0, 133.0"), &[4.8]).unwrap_err();
        assert!(e.contains("need 4 radios"), "{e}");
    }

    #[test]
    fn airband_beside_other_modes_stays_in_their_capture() {
        // A Mini runs ACARS on 131.525/131.725 and airband; an RTL-SDR
        // runs airband alone. The Mini's key sorts first.
        let mut mini = dev("usb-1-4", SdrType::Airspy, Some("AIRSPY SN:26A464DC28874393"));
        (mini.vendor_id, mini.product_id) = (0x1d50, 0x60a1);
        let devices = vec![dev("usb-1-1", SdrType::RtlSdr, Some("Z0000001")), mini];
        let mut s = sessions_with_channels(
            &devices,
            "Z0000001=airband, AIRSPY SN:26A464DC28874393=acars+airband",
            "AIRSPY SN:26A464DC28874393=131.525/131.725",
        )
        .unwrap();
        let list = ch("124.000, 125.000, 128.000, 130.000");
        // Alone, the Mini would take the low three (4 MHz).
        let alone = allocate_airband(&list, &[4.8, 2.0]).unwrap();
        assert_eq!(freqs(&alone)[0], vec!["124.000", "125.000", "128.000"]);
        // Beside ACARS it takes the ones near 131.5 MHz.
        assign_airband(&mut s, &list).unwrap();
        let share = |dev: &str| -> Vec<String> {
            s.iter()
                .find(|x| x.device_id == dev && x.mode == "airband")
                .unwrap()
                .airband_channels
                .iter()
                .map(|c| c.0.clone())
                .collect()
        };
        assert_eq!(share("usb-1-4"), vec!["128.000", "130.000"]);
        assert_eq!(share("usb-1-1"), vec!["124.000", "125.000"]);
        let shared: Vec<Session> = s.iter().filter(|x| x.device_id == "usb-1-4").cloned().collect();
        check_shared_fit(&devices[1], &shared).unwrap();
        // Channels that don't fit beside ACARS are refused, not handed to
        // the Mini.
        let rooms = [AirbandRoom { span: 4.8, fixed: Some((131.525, 131.725)), plan_bands: vec![] }];
        let e = allocate_airband_rooms(&ch("124.000, 125.000"), &rooms).unwrap_err();
        assert!(e.contains("need 2 radios"), "{e}");
        assert!(allocate_airband(&ch("124.000, 125.000"), &[4.8]).is_ok());
        // A plan mode without a list (VDL2, 136-137 MHz) pulls the share up.
        let rooms = [AirbandRoom { span: 4.8, fixed: None, plan_bands: vec![(136.6, 137.0)] }];
        let g = allocate_airband_rooms(&ch("128.000, 132.000, 134.500"), &rooms).unwrap_err();
        assert!(g.contains("need 2"), "{g}");
        let g = allocate_airband_rooms(&ch("132.000, 134.500"), &rooms).unwrap();
        assert_eq!(g[0].len(), 2);
    }

    #[test]
    fn airband_span_follows_the_radio_model() {
        let mut d = dev("a", SdrType::Airspy, Some("AIRSPY SN:26A464DC28874393"));
        (d.vendor_id, d.product_id, d.name) = (0x1d50, 0x60a1, "AIRSPY".into());
        // Airspys report the same strings: a Mini unless named R2.
        assert_eq!(airband_span_mhz(&d), 4.8);
        d.configured_name = Some("Airspy R2 roof".into());
        assert_eq!(airband_span_mhz(&d), 8.0);
        assert_eq!(airband_span_mhz(&dev("b", SdrType::RtlSdr, Some("1"))), 2.0);
    }

    #[test]
    fn airband_shares_follow_the_radio_keys() {
        let mut s = vec![
            Session { sdr: "driver=rtlsdr,serial=B".into(), mode: "airband".into(), ..Default::default() },
            Session { sdr: "driver=rtlsdr,serial=X".into(), mode: "acars".into(), ..Default::default() },
            Session { sdr: "driver=rtlsdr".into(), mode: "airband".into(), device_id: "A-usb".into(), ..Default::default() },
        ];
        assign_airband(&mut s, &ch("125.250, 118.700")).unwrap();
        assert_eq!(s[2].airband_channels[0].0, "118.700");
        assert_eq!(s[0].airband_channels[0].0, "125.250");
        assert!(s[1].airband_channels.is_empty());
    }

    #[test]
    fn every_airband_session_gets_its_share() {
        let s = vec![
            Session {
                sdr: "driver=rtlsdr,serial=1".into(),
                mode: "airband".into(),
                airband_channels: ch("118.700=KSMF Tower"),
                ..Default::default()
            },
            Session {
                sdr: "driver=rtlsdr,serial=2".into(),
                mode: "airband".into(),
                airband_channels: ch("125.250"),
                ..Default::default()
            },
        ];
        let v: toml::Value =
            toml::from_str(&render_station("XX", true, None, &s, &Airband::default())).unwrap();
        assert_eq!(v["session"][0]["airband"]["channel"][0]["freq"].as_str(), Some("118.700"));
        assert_eq!(v["session"][1]["airband"]["channel"][0]["freq"].as_str(), Some("125.250"));
        assert_eq!(v["session"][1]["airband"]["channel"].as_array().unwrap().len(), 1);
    }

    #[test]
    fn newer_modes_are_accepted_and_checked() {
        let devices = vec![dev("a", SdrType::RtlSdr, Some("1")), dev("b", SdrType::AirspyHf, Some("2"))];
        for m in ["aprs", "sarsat", "meshtastic", "pocsag", "navtex", "ads-l", "vdes", "time"] {
            let s = sessions_with_channels(&devices[..1], &format!("1={m}"), "").unwrap();
            assert_eq!(s[0].mode, m);
        }
        for (mode, dial) in [("ft8", "14.074"), ("ft4", "7.0475"), ("wspr", "14.0956")] {
            assert_eq!(mode_min_xng(mode), Some((0, 42, 0)));
            assert!(supported_modes(&SdrType::AirspyHf).contains(&mode));
            let s = sessions_with_channels(&devices, &format!("2={mode}"), &format!("2={dial}")).unwrap();
            assert_eq!(s[1].channels, vec![dial]);
            assert!(check_channels(mode, &["7.074".into(), "14.074".into()]).is_err());
        }
        // No built-in plan: channels are required.
        assert!(sessions_with_channels(&devices, "1=aero", "")
            .unwrap_err()
            .contains("no built-in channel plan"));
        let s = sessions_with_channels(&devices, "1=aero", "1=1545.880/1546.045").unwrap();
        assert_eq!(s[0].channels, vec!["1545.880", "1546.045"]);
        let s = sessions_with_channels(&devices, "2=dsc", "2=2.1875/2.1775").unwrap();
        assert_eq!(s[1].channels, vec!["2.1875", "2.1775"]);
        assert!(sessions_with_channels(&devices, "1=vor", "1=131.550")
            .unwrap_err()
            .contains("outside the vor band"));
        // The HF radio can't reach L-band or the meshes.
        assert!(sessions_with_channels(&devices, "2=meshtastic", "")
            .unwrap_err()
            .contains("can't tune"));
        let hf = supported_modes(&SdrType::AirspyHf);
        assert!(hf.contains(&"navtex") && hf.contains(&"dsc") && !hf.contains(&"aero"));
        // Listed channels are checked one by one: ILS localizers fit the HF
        // radio's 60-260 MHz range, glide slopes don't.
        let s = sessions_with_channels(&devices, "2=ils", "2=110.300").unwrap();
        assert_eq!(s[1].channels, vec!["110.300"]);
        assert!(sessions_with_channels(&devices, "2=ils", "2=110.300/335.000")
            .unwrap_err()
            .contains("can't tune 335.000 MHz"));
        assert!(sessions_with_channels(&devices, "1=ils", "1=200.000")
            .unwrap_err()
            .contains("between the ILS localizer"));
        let s = sessions_with_channels(&devices, "1=ils", "1=332.600").unwrap();
        assert_eq!(s[0].channels, vec!["332.600"]);
        let s = sessions_with_channels(&devices, "1=navtex", "1=0.490").unwrap();
        assert_eq!(s[0].channels, vec!["0.490"]);
    }

    #[test]
    fn no_airband_outputs_without_an_airband_session() {
        let s = vec![Session {
            sdr: "driver=rtlsdr".into(),
            mode: "acars".into(),
            gain: None,
            ..Default::default()
        }];
        let ab = Airband {
            atc: Some("x".into()),
            ..Default::default()
        };
        let v: toml::Value = toml::from_str(&render_station("XX", true, None, &s, &ab)).unwrap();
        assert!(v["outputs"].get("airband").is_none());
    }

    #[test]
    fn modes_follow_what_the_radio_can_tune() {
        let hf = supported_modes(&SdrType::AirspyHf);
        assert!(hf.contains(&"hfdl") && hf.contains(&"acars") && hf.contains(&"ais"));
        assert!(!hf.contains(&"adsb") && !hf.contains(&"sonde"));
        let airspy = supported_modes(&SdrType::Airspy);
        assert!(airspy.contains(&"adsb") && !airspy.contains(&"hfdl"));
        // RTL-SDRs tune everything below 1.77 GHz; the 2.4/5.8 GHz drone
        // and Bluetooth modes are HackRF only.
        let rtl = supported_modes(&SdrType::RtlSdr);
        assert_eq!(rtl.len(), MODES.len() - 8);
        assert!(rtl.contains(&"itc") && rtl.contains(&"fanet") && !rtl.contains(&"ble"));
        assert!(!supported_modes(&SdrType::HackRf).contains(&"navtex"));
        assert_eq!(supported_modes(&SdrType::HackRf).len(), MODES.len() - 1);
        assert!(supported_modes(&SdrType::FuncubeDongle).is_empty());
    }

    #[test]
    fn channel_lists_are_checked_against_the_mode() {
        let devices = vec![
            dev("a", SdrType::RtlSdr, Some("1")),
            dev("b", SdrType::AirspyHf, Some("2")),
        ];
        let s = sessions_with_channels(
            &devices,
            "1=acars, 2=hfdl",
            "1=131.550/131.725/130.025, 2=8.927/8.936",
        )
        .unwrap();
        assert_eq!(s[0].channels, vec!["131.550", "131.725", "130.025"]);
        assert_eq!(s[1].channels, vec!["8.927", "8.936"]);
        let toml = render_station("XX", true, None, &s, &Airband::default());
        let v: toml::Value = toml::from_str(&toml).unwrap();
        assert_eq!(v["session"][0]["channels"][0].as_str(), Some("131.550M"));
        // Too wide for one capture.
        assert!(sessions_with_channels(&devices, "1=acars", "1=129.125/131.850")
            .unwrap_err()
            .contains("within 1.9 MHz"));
        assert!(sessions_with_channels(&devices, "2=hfdl", "2=8.927/10.027")
            .unwrap_err()
            .contains("within 0.6 MHz"));
        // Outside the band.
        assert!(sessions_with_channels(&devices, "1=vdl2", "1=131.550")
            .unwrap_err()
            .contains("outside the vdl2 band"));
        // ADS-B takes no list.
        assert!(sessions_with_channels(&devices, "1=adsb", "1=1090")
            .unwrap_err()
            .contains("no channel list"));
        // A mode the radio can't tune.
        assert!(sessions_with_channels(&devices, "2=adsb", "")
            .unwrap_err()
            .contains("can't tune adsb"));
    }

    #[test]
    fn recorded_sessions_mark_the_radios_as_xng() {
        let devices = vec![
            dev("usb-1-bus001-dev004", SdrType::RtlSdr, Some("00000001")),
            dev("usb-1-bus001-dev005", SdrType::RtlSdr, Some("00000002")),
        ];
        let s = sessions_with_channels(&devices, "00000002=off", "").unwrap();
        let mut env = HashMap::from([("XNG_SDR_9".to_string(), "stale".to_string())]);
        record_sessions(&mut env, &s);
        assert!(!env.contains_key("XNG_SDR_9"));
        assert_eq!(env["XNG_SDR_1"], "driver=rtlsdr,serial=00000001");
        let config = AirwavesConfig {
            version: 1,
            device: crate::domain::DeviceConfig {
                id: "d".into(),
                name: "d".into(),
                hostname: "d".into(),
            },
            station: crate::domain::StationConfig {
                latitude: 0.0,
                longitude: 0.0,
                altitude_m: 0,
                operator: String::new(),
                ..Default::default()
            },
            network: crate::domain::NetworkConfig { mode: "dhcp".into() },
            services: crate::domain::ServicesConfig {
                gateway: crate::domain::ServiceState { enabled: true },
                manager: crate::domain::ServiceState { enabled: true },
            },
            aggregators: serde_json::Value::Null,
            apps: serde_json::json!([{ "id": "xng", "env": env }]),
            hardware: serde_json::json!({}),
            preferences: serde_json::json!({}),
        };
        let mut devices = devices;
        crate::sdr::annotate_sdr_devices(&mut devices, &config);
        assert_eq!(devices[0].assigned_to.as_deref(), Some("xng"));
        assert_eq!(devices[1].assigned_to, None);
    }

    #[test]
    fn sonde_block() {
        let mut env = HashMap::new();
        let none = sonde_outputs(&env, None).unwrap();
        assert!(none.sondehub.is_none() && none.aprs.is_none());
        assert_eq!(none.history_dir, CONTAINER_SONDE_HISTORY);
        env.insert(SONDEHUB_KEY.into(), "true".into());
        assert!(sonde_outputs(&env, None).is_err(), "SondeHub needs a callsign");
        env.insert(SONDE_CALLSIGN_KEY.into(), "ke7abc".into());
        env.insert(APRS_KEY.into(), "true".into());
        env.insert(APRS_CALLSIGN_KEY.into(), "ke7abc-11".into());
        let s = sonde_outputs(&env, Some([47.6, -122.3, 120.0])).unwrap();
        assert_eq!(s.callsign.as_deref(), Some("KE7ABC"));
        assert_eq!(s.aprs.as_ref().unwrap().callsign, "KE7ABC-11");
        env.insert(APRS_CALLSIGN_KEY.into(), "MYSTATION".into());
        assert!(sonde_outputs(&env, None).is_err(), "APRS needs an amateur callsign");
        for bad in ["KE7ABC-123", "KE7ABC-", "KE7ABC-1/"] {
            env.insert(APRS_CALLSIGN_KEY.into(), bad.into());
            assert!(sonde_outputs(&env, None).is_err(), "bad SSID {bad}");
        }
        env.insert(APRS_CALLSIGN_KEY.into(), "KE7ABC".into());
        assert_eq!(sonde_outputs(&env, None).unwrap().aprs.unwrap().callsign, "KE7ABC");
        env.remove(APRS_CALLSIGN_KEY);
        env.insert(APRS_KEY.into(), "false".into());
        let s = sonde_outputs(&env, Some([47.6, -122.3, 120.0])).unwrap();
        let sessions = [Session { sdr: "driver=rtlsdr".into(), mode: "sonde".into(), ..Default::default() }];
        let out = render_station_with("XX", true, None, &sessions, &Airband::default(), Some(s));
        let v: toml::Value = toml::from_str(&out).unwrap();
        let so = &v["outputs"]["sonde"];
        assert_eq!(so["callsign"].as_str(), Some("KE7ABC"));
        assert_eq!(so["history-dir"].as_str(), Some(CONTAINER_SONDE_HISTORY));
        assert!(so.get("sondehub").is_some() && so.get("aprs").is_none());
        assert_eq!(so["position"].as_array().unwrap().len(), 3);
        assert!(image_has_sonde_outputs("ghcr.io/airframesio/xng:0.35.0"));
        assert!(!image_has_sonde_outputs("ghcr.io/airframesio/xng:0.34.3"));
        let digest = "@sha256:0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
        assert!(!image_has_sonde_outputs(&format!("ghcr.io/airframesio/xng:0.34.3{digest}")));
        assert!(image_has_sonde_outputs(&format!("ghcr.io/airframesio/xng:0.35.0{digest}")));
        assert!(image_has_sonde_outputs(&format!("ghcr.io/airframesio/xng{digest}")));
    }

    #[test]
    fn airspy_hf_hfdl_needs_a_driver_before_starting_the_container() {
        let mut devices = vec![dev("hf", SdrType::AirspyHf, Some("AIRSPYHF SN:0123456789ABCDEF"))];
        let hf = sessions_with_channels(&devices, "", "").unwrap();
        assert_eq!(hf[0].sdr, "driver=airspyhf,serial=0123456789ABCDEF");
        assert_eq!(hf[0].mode, "hfdl");
        devices[0].configured_serial = Some("MY-HF".into());
        for tag in ["0.42.0", "0.43.2", "v0.43.2@sha256:abc"] {
            let image = format!("ghcr.io/airframesio/xng:{tag}");
            assert!(image_sessions(&image, vec![&devices[0]], "", "").is_err());
            let other = dev("a", SdrType::Airspy, Some("1"));
            let mixed = image_sessions(&image, vec![&devices[0], &other],
                "hf=bad,1=acars,MY-HF=bad,0123456789abcdef=bad",
                "hf+hfdl=bad,MY-HF+hfdl=bad,AIRSPYHF SN:0123456789ABCDEF+hfdl=bad").unwrap();
            assert_eq!(mixed.len(), 1);
            assert_eq!(mixed[0].sdr, "driver=airspy,serial=1");
            let shared = dev("b", SdrType::Airspy, Some("MY-HF"));
            let active = image_sessions(&image, vec![&devices[0], &shared],
                "old-alias=bad,MY-HF=acars", "old-alias+hfdl=bad,MY-HF+acars=131.550").unwrap();
            assert_eq!(active[0].mode, "acars");
            assert_eq!(active[0].channels.len(), 1);
            assert!(image_sessions(&image, vec![&devices[0], &shared], "MY-HF=bad", "").is_err());
        }
        assert!(!missing_hf_driver("local/xng:0.43.2"));
        assert!(!missing_hf_driver("ghcr.io/airframesio/xng:dev"));
    }

    #[test]
    fn keep_synthetic_or_mixed_frames_off_feeder_sockets() {
        for mode in ["uat", "hfdl", "adsb"] {
            let sessions = [
                Session { sdr: "driver=rtlsdr,serial=A".into(), mode: "adsb".into(), ..Default::default() },
                Session { sdr: "driver=rtlsdr,serial=B".into(), mode: mode.into(), ..Default::default() },
            ];
            let out = render_station("XX", false, None, &sessions, &Airband::default());
            assert!(!out.contains("beast ="));
            let mut old: toml::Value = toml::from_str(&out).unwrap();
            old["outputs"].as_table_mut().unwrap().insert("beast".into(), BEAST_LISTEN.into());
            let old = toml::to_string(&old).unwrap();
            let state = adsb_state_of(&old, "xng:0.47.0");
            assert!(state.adsb && state.unsafe_source && !state.beast);
            // The file predates an xng that can keep them apart: usable once
            // it is re-applied, except with two receivers.
            let state = adsb_state_of(&old, "xng:0.48.0");
            assert!(!state.beast && state.unsafe_source == (mode == "adsb"));

            let extra = ExtraSharing { split: true, ..Default::default() };
            let out = render_station_full("XX", false, None, &sessions, &Airband::default(), None, extra);
            let state = adsb_state_of(&out, "xng:0.48.0");
            let one = mode != "adsb";
            assert_eq!((state.beast, state.sbs, state.unsafe_source), (one, one, !one), "{mode}");
            assert_eq!(out.contains("mode-s-only = true"), one);
            let uat = mode == "uat";
            assert_eq!(uat_state_of(&out), UatState { uat, serving: uat });
            assert_eq!(out.contains("uat-raw = \"0.0.0.0:30978\""), uat);
            assert_eq!(out.contains("uat-json = \"0.0.0.0:30979\""), uat);
        }
        assert!(!beast_source([("adsb", "file")].into_iter(), true).beast);
        assert!(!image_splits_feeds("ghcr.io/airframesio/xng:0.47.0"));
        assert!(image_splits_feeds("ghcr.io/airframesio/xng:0.48.0"));
    }

    #[test]
    fn beast_output_follows_adsb_radios() {
        let mut s = vec![Session {
            sdr: "driver=rtlsdr,serial=A".into(),
            mode: "acars".into(),
            ..Default::default()
        }];
        let out = render_station("XX", true, None, &s, &Airband::default());
        assert_eq!(adsb_state_of(&out, "xng:0.47.0"), AdsbState::default());
        s.push(Session {
            sdr: "driver=rtlsdr,serial=B".into(),
            mode: "adsb".into(),
            ..Default::default()
        });
        let out = render_station("XX", true, None, &s, &Airband::default());
        let v: toml::Value = toml::from_str(&out).unwrap();
        assert_eq!(v["outputs"]["beast"].as_str(), Some("0.0.0.0:30005"));
        // ACARS shares xng: its positions would reach an SBS output.
        assert!(!out.contains("sbs ="));
        assert_eq!(adsb_state_of(&out, "xng:0.47.0"), AdsbState { adsb: true, beast: true, unsafe_source: false, sbs: false, only_adsb: false });
        // A file from an older manager: adsb radio, no Beast output.
        let old = out.replace("beast = \"0.0.0.0:30005\"\n", "");
        assert_eq!(adsb_state_of(&old, "xng:0.47.0"), AdsbState { adsb: true, beast: false, unsafe_source: false, sbs: false, only_adsb: false });
        // ADS-B alone: SBS too.
        s.remove(0);
        let out = render_station("XX", true, None, &s, &Airband::default());
        let v: toml::Value = toml::from_str(&out).unwrap();
        assert_eq!(v["outputs"]["sbs"].as_str(), Some("0.0.0.0:30003"));
        assert_eq!(adsb_state_of(&out, "xng:0.47.0"), AdsbState { adsb: true, beast: true, unsafe_source: false, sbs: true, only_adsb: true });
        assert_eq!(adsb_state_of("not toml [", "xng:0.47.0"), AdsbState::default());
    }

    #[test]
    fn feeder_sources_are_checked_when_a_running_output_goes() {
        let none = Serving::default();
        let all = Serving { beast: true, sbs: true, nmea: true, uat: true };
        // Same modes, same outputs: nothing to check.
        assert!(!sources_need_check(false, all, all));
        assert!(!sources_need_check(false, none, none));
        // A changed XNG_MODES is always checked.
        assert!(sources_need_check(true, none, none));
        // Same modes, but one output is gone from the plan.
        for planned in [
            Serving { beast: false, ..all },
            Serving { sbs: false, ..all },
            Serving { nmea: false, ..all },
            Serving { uat: false, ..all },
        ] {
            assert!(sources_need_check(false, all, planned));
        }
    }

    #[test]
    fn nmea_output_follows_ais_radios() {
        let mut s = vec![Session {
            sdr: "driver=rtlsdr,serial=A".into(),
            mode: "acars".into(),
            ..Default::default()
        }];
        let out = render_station("XX", true, None, &s, &Airband::default());
        assert!(!out.contains("nmea-tcp"));
        assert_eq!(ais_state_of(&out), AisState::default());
        s.push(Session {
            sdr: "driver=rtlsdr,serial=B".into(),
            mode: "ais".into(),
            ..Default::default()
        });
        let out = render_station("XX", true, None, &s, &Airband::default());
        let v: toml::Value = toml::from_str(&out).unwrap();
        assert_eq!(v["outputs"]["nmea-tcp"].as_str(), Some("0.0.0.0:10110"));
        assert_eq!(ais_state_of(&out), AisState { ais: true, nmea: true });
        // A file from an older manager: AIS radio, no NMEA output.
        let old = out.replace("nmea-tcp = \"0.0.0.0:10110\"\n", "");
        assert_eq!(ais_state_of(&old), AisState { ais: true, nmea: false });
        assert_eq!(ais_state_of("not toml ["), AisState::default());
    }
}
