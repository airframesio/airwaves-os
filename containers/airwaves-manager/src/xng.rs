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
/// Optional per-SDR channel lists for plan modes,
/// `<serial|id>=<mhz>/<mhz>/...` separated by commas or newlines. SDRs not
/// listed use the mode's built-in plan (xng picks the busiest window).
pub const CHANNELS_KEY: &str = "XNG_CHANNELS";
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
    "meshtastic", "meshcore", "pocsag", "flex", "eot", "atcs", "time",
];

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
        _ => return None,
    })
}

/// Modes this kind of radio can run, in [`MODES`] order.
pub fn supported_modes(device_type: &SdrType) -> Vec<&'static str> {
    let ranges = tuning_range_mhz(device_type);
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
        "hfdl" | "dsc" | "navtex" | "time" => 0.6,
        "meshtastic" | "meshcore" | "ads-l" => 1.6,
        _ => 1.9,
    }
}

/// Modes that decode the whole capture at one frequency; they take no
/// channel list.
pub fn is_wideband(mode: &str) -> bool {
    matches!(mode, "adsb" | "uat")
}

#[derive(Debug, Clone, PartialEq)]
struct Override {
    mode: String,
    gain: Option<f64>,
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
        let mode = mode.to_ascii_lowercase();
        if mode != "off" && !MODES.contains(&mode.as_str()) {
            return Err(format!(
                "'{item}': unknown mode '{mode}' (use one of {} or off)",
                MODES.join(", ")
            ));
        }
        out.insert(key.trim().to_string(), Override { mode, gain });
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
        let serial = d
            .configured_serial
            .as_deref()
            .or(d.serial.as_deref())
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let chosen = serial
            .and_then(|s| overrides.get(s))
            .or_else(|| overrides.get(&d.id));
        let is_rtl = matches!(d.device_type, SdrType::RtlSdr);
        let (mode, gain) = match chosen {
            Some(o) => (o.mode.clone(), o.gain),
            None => (default_mode(&d.device_type, rtl_index).to_string(), None),
        };
        if is_rtl {
            rtl_index += 1;
        }
        if mode == "off" {
            continue;
        }
        let name = d.configured_name.as_deref().unwrap_or(&d.name);
        let channels = serial
            .and_then(|s| lists.get(s))
            .or_else(|| lists.get(&d.id))
            .cloned()
            .unwrap_or_default();
        // A radio that can't tune the mode's whole band can still hear the
        // channels listed for it (ILS localizers on an Airspy HF+), so a
        // channel list is checked channel by channel instead.
        if chosen.is_some()
            && !is_wideband(&mode)
            && !channels.is_empty()
            && mode_band_mhz(&mode).is_some()
        {
            let ranges = tuning_range_mhz(&d.device_type);
            if let Some(f) = channels.iter().find(|f| {
                let mhz: f64 = f.parse().unwrap_or(0.0);
                !ranges.iter().any(|(a, b)| *a <= mhz && mhz <= *b)
            }) {
                return Err(format!("{name} can't tune {f} MHz; pick another channel or radio"));
            }
        } else if chosen.is_some() && !supported_modes(&d.device_type).contains(&mode.as_str()) {
            let (lo, hi) = mode_band_mhz(&mode).unwrap_or_default();
            return Err(format!(
                "{name} can't tune {mode} ({lo} to {hi} MHz); pick another mode for it"
            ));
        }
        check_channels(&mode, &channels).map_err(|e| format!("{name}: {e}"))?;
        if needs_channels(&mode) && channels.is_empty() {
            return Err(format!(
                "{name}: {mode} has no built-in channel plan; list the channels it should hear"
            ));
        }
        let sdr = match serial {
            Some(s) => format!("driver={drv},serial={}", crate::sdr::driver_serial(s)),
            None => format!("driver={drv}"),
        };
        let airband_span_mhz = if mode == "airband" { airband_span_mhz(d) } else { 0.0 };
        out.push(Session {
            sdr,
            mode,
            gain,
            channels,
            device_id: d.id.clone(),
            airband_channels: Vec::new(),
            key: serial.unwrap_or(&d.id).to_string(),
            airband_span_mhz,
        });
    }
    Ok(out)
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
}

#[derive(Serialize)]
#[serde(rename_all = "kebab-case")]
struct AirframesOutput {
    enabled: bool,
    auto_suffix: bool,
}

#[derive(Serialize)]
#[serde(rename_all = "kebab-case")]
struct SessionFile<'a> {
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
    let mut airband: Vec<&mut Session> = sessions.iter_mut().filter(|s| s.mode == "airband").collect();
    airband.sort_by(|a, b| session_key(a).cmp(session_key(b)));
    let spans: Vec<f64> = airband
        .iter()
        .map(|s| if s.airband_span_mhz > 0.0 { s.airband_span_mhz } else { AIRBAND_MAX_SPAN_MHZ })
        .collect();
    let shares = allocate_airband(channels, &spans)?;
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
pub fn allocate_airband(
    channels: &[AirbandChannel],
    spans: &[f64],
) -> Result<Vec<Vec<AirbandChannel>>, String> {
    let radios = spans.len();
    if radios == 0 {
        return Ok(Vec::new());
    }
    let mhz = |c: &AirbandChannel| c.0.parse::<f64>().unwrap_or(0.0);
    let mut sorted = channels.to_vec();
    sorted.sort_by(|a, b| mhz(a).total_cmp(&mhz(b)));
    let f: Vec<f64> = sorted.iter().map(mhz).collect();
    let ranges = match airband_cover(&f, spans) {
        Some(r) => r,
        None => {
            return Err(format!(
                "the airband channels need {} radios but {radios} {} set to airband; each hears channels within its own span ({}) and at most {AIRBAND_MAX_CHANNELS_PER_RADIO}. Add a radio or drop channels",
                airband_needed(&f, spans),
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
            while k > 1 && top - mhz(&g[g.len() - k]) > spans[i] + 1e-9 {
                k -= 1;
            }
            if k >= 1 {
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

/// The run of channels radio `r` (span `span` MHz) takes from index `i`.
fn airband_run(f: &[f64], i: usize, span: f64) -> usize {
    let mut j = i;
    while j < f.len() && j - i < AIRBAND_MAX_CHANNELS_PER_RADIO && f[j] - f[i] <= span + 1e-9 {
        j += 1;
    }
    j
}

/// Fewest radios covering the sorted frequencies `f`, each radio a run of
/// neighbours within its span: for each radio, the `[start, end)` of its
/// run, or None when unused. None when the radios can't cover them.
/// Radios are tried in order, so ties go to the earlier key.
fn airband_cover(f: &[f64], spans: &[f64]) -> Option<Vec<Option<(usize, usize)>>> {
    use std::collections::HashMap;
    let n = spans.len().min(20);
    fn best(
        f: &[f64],
        spans: &[f64],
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
        for r in 0..spans.len() {
            if used & (1 << r) != 0 {
                continue;
            }
            let j = airband_run(f, i, spans[r]);
            if let Some((k, _)) = best(f, spans, j, used | (1 << r), memo) {
                if out.is_none_or(|(b, _)| k + 1 < b) {
                    out = Some((k + 1, r));
                }
            }
        }
        memo.insert((i, used), out);
        out
    }
    let spans = &spans[..n];
    let mut memo = HashMap::new();
    let mut ranges = vec![None; n];
    let (mut i, mut used) = (0usize, 0u32);
    while i < f.len() {
        let (_, r) = best(f, spans, i, used, &mut memo)?;
        let j = airband_run(f, i, spans[r]);
        ranges[r] = Some((i, j));
        used |= 1 << r;
        i = j;
    }
    Some(ranges)
}

/// How many radios the channels would need: the radios set to airband
/// first (the widest run each time), then more radios of the narrowest
/// span among them.
fn airband_needed(f: &[f64], spans: &[f64]) -> usize {
    let mut left: Vec<f64> = spans.to_vec();
    let extra = spans.iter().copied().fold(f64::INFINITY, f64::min).min(AIRBAND_MAX_SPAN_MHZ);
    let (mut i, mut n) = (0, 0);
    while i < f.len() {
        let (k, j) = left
            .iter()
            .enumerate()
            .map(|(k, s)| (k, airband_run(f, i, *s)))
            .max_by(|a, b| a.1.cmp(&b.1).then(b.0.cmp(&a.0)))
            .unwrap_or((usize::MAX, airband_run(f, i, extra)));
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
pub fn render_station(
    station_id: &str,
    feed_airframes: bool,
    receiver_pos: Option<(f64, f64)>,
    sessions: &[Session],
    airband: &Airband,
) -> String {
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
    let file = StationFile {
        station_id,
        outputs: Outputs {
            feed_airframes,
            http: "0.0.0.0:8080",
            metrics: "0.0.0.0:9090",
            airframes: AirframesOutput {
                enabled: feed_airframes,
                auto_suffix: true,
            },
            airband: airband_outputs,
        },
        session: sessions
            .iter()
            .map(|s| SessionFile {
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
            })
            .collect(),
    };
    let body = toml::to_string(&file).expect("station file serializes");
    format!(
        "# Written by airwaves-manager from the xng app settings; edits are\n\
         # replaced on the next install or reconfigure.\n{body}"
    )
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
    for (i, s) in sessions.iter().enumerate() {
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
    let station_id =
        normalize_station_id(env.get(STATION_ID_KEY).map(String::as_str).unwrap_or(""))
            .map_err(AppError::BadRequest)?;
    let feed = flag(FEED_KEY, true);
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
    let sessions = sessions_with_channels(
        free,
        env.get(MODES_KEY).map(String::as_str).unwrap_or(""),
        env.get(CHANNELS_KEY).map(String::as_str).unwrap_or(""),
    )
    .map_err(AppError::BadRequest)?;
    if sessions.is_empty() {
        return Err(AppError::BadRequest(
            "xng found no free SDR. Plug one in, free one from another app, or check XNG_MODES for SDRs set to off."
                .into(),
        ));
    }

    let mut sessions = sessions;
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
        if flag(ATC_FEED_KEY, true) {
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

    let toml = render_station(&station_id, feed, receiver_pos(config), &sessions, &airband);
    let dir = apps_dir().join(APP_ID);
    tokio::fs::create_dir_all(&dir)
        .await
        .map_err(|e| AppError::Internal(format!("create {}: {e}", dir.display())))?;
    let path = dir.join("station.toml");
    tokio::fs::write(&path, toml)
        .await
        .map_err(|e| AppError::Internal(format!("write {}: {e}", path.display())))?;

    app.env.insert(STATION_ID_KEY.to_string(), station_id);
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
        assert_eq!(supported_modes(&SdrType::RtlSdr).len(), MODES.len());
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
}
