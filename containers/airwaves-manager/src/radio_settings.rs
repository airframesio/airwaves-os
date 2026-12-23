//! Per-radio settings the Radios page offers from the model's
//! [`RadioControls`](crate::sdr_models::RadioControls): bias tee, gain
//! stages, IF filter, antenna port and notch filters. Kept in
//! `config.hardware.sdr_settings` by serial (else radio id, like model
//! picks) and handed to xng as keys of the radio's `sdr` string
//! (`bias=1,bandwidth=6M,gain.IFGR=40,antenna=Antenna B,set.rfnotch_ctrl=true`).
//!
//! Also a frequency converter in front of the radio (`offset_mhz`: an
//! upconverter such as a SpyVerter, 120 MHz, or a Ham It Up, 125 MHz, for
//! HF on a VHF radio; negative for a downconverter). xng tunes the radio to
//! the wanted frequency plus the offset (`offset=120M`), and the planner
//! treats the radio as tuning its range minus the offset. Unlike the other
//! settings it does not depend on the model's controls.
//!
//! Also a frequency correction (`ppm`) for a radio whose clock runs off:
//! `ppm=N` on the sdr string. xng applies it through SoapySDR (RTL-SDR,
//! SDRplay) and on its native HackRF and Airspy R2 / Mini backends; the
//! Airspy HF+ has none.
//!
//! Also the SDRplay API license: SDRplay's API may not be shipped in the
//! image, so xng downloads it from sdrplay.com on the device, and only after
//! the user accepted SDRplay's license (`hardware.sdrplay_license_accepted`).

use std::collections::{BTreeMap, HashMap};
use std::sync::{OnceLock, RwLock};

use serde::{Deserialize, Serialize};

use crate::domain::{AirwavesConfig, SdrDevice, SdrType};
use crate::sdr_models::RadioControls;

/// Where SDRplay's license and API are published.
pub const SDRPLAY_LICENSE_URL: &str = "https://www.sdrplay.com/api/";

/// Config key (under `hardware`) of the settings, by radio.
pub const SETTINGS_KEY: &str = "sdr_settings";
/// Config key (under `hardware`) of the SDRplay license acceptance.
pub const SDRPLAY_LICENSE_KEY: &str = "sdrplay_license_accepted";

#[derive(Debug, Clone, Serialize, Deserialize, Default, PartialEq)]
pub struct RadioSettings {
    /// Power on the antenna input (for an active antenna or LNA).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bias_tee: Option<bool>,
    /// Gain stages by name (dB, or LNA state); empty = xng's choice or AGC.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub gains: BTreeMap<String, f64>,
    /// IF / baseband filter width; None = follows the sample rate.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bandwidth_mhz: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub antenna: Option<String>,
    /// Notch filters by SoapySDR setting key; missing = the driver default.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub notches: BTreeMap<String, bool>,
    /// Frequency converter LO in MHz: positive for an upconverter (radio
    /// tunes wanted + offset), negative for a downconverter.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub offset_mhz: Option<f64>,
    /// Frequency correction in parts per million, as xng's `ppm=` reads it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ppm: Option<f64>,
}

/// Largest frequency correction accepted (ppm, either sign).
pub const MAX_PPM: f64 = 200.0;

/// Largest converter offset accepted (MHz).
pub const MAX_OFFSET_MHZ: f64 = 20_000.0;

/// Common converters, offered as presets on the Radios page.
pub const CONVERTER_PRESETS: &[(&str, f64)] = &[
    ("SpyVerter (120 MHz)", 120.0),
    ("Ham It Up (125 MHz)", 125.0),
    ("NooElec Ham It Up Plus (125 MHz)", 125.0),
    ("Generic 100 MHz upconverter", 100.0),
];

impl RadioSettings {
    pub fn is_empty(&self) -> bool {
        *self == Self::default()
    }

    /// Check the settings against what the radio has.
    pub fn validate(&self, c: &RadioControls) -> Result<(), String> {
        if let Some(o) = self.offset_mhz {
            if !o.is_finite() || o == 0.0 || o.abs() > MAX_OFFSET_MHZ {
                return Err(format!(
                    "The frequency offset must be between -{MAX_OFFSET_MHZ} and {MAX_OFFSET_MHZ} MHz, and not 0"
                ));
            }
        }
        if let Some(p) = self.ppm {
            if !p.is_finite() || p == 0.0 || p.abs() > MAX_PPM {
                return Err(format!(
                    "The frequency correction must be between -{MAX_PPM} and {MAX_PPM} ppm, and not 0"
                ));
            }
        }
        if self.bias_tee == Some(true) && !c.bias_tee {
            return Err("This radio has no bias tee".into());
        }
        for (name, v) in &self.gains {
            let stage = c
                .gains
                .iter()
                .find(|g| &g.name == name)
                .ok_or_else(|| format!("This radio has no {name} gain stage"))?;
            if !v.is_finite() || *v < stage.min - 1e-9 || *v > stage.max + 1e-9 {
                return Err(format!(
                    "{} must be between {} and {}",
                    stage.label, stage.min, stage.max
                ));
            }
        }
        if let Some(bw) = self.bandwidth_mhz {
            if !c.bandwidths_mhz.iter().any(|b| (b - bw).abs() < 1e-6) {
                return Err(format!("{bw} MHz is not a filter this radio has"));
            }
        }
        if let Some(a) = &self.antenna {
            if !c.antennas.iter().any(|x| x == a) {
                return Err(format!("{a} is not an antenna port of this radio"));
            }
        }
        for key in self.notches.keys() {
            if !c.notches.iter().any(|n| &n.key == key) {
                return Err(format!("This radio has no {key} filter"));
            }
        }
        Ok(())
    }

    /// Drop what the radio no longer has (its model was changed).
    pub fn fitted(&self, c: &RadioControls) -> Self {
        let mut s = self.clone();
        if !c.bias_tee {
            s.bias_tee = None;
        }
        s.gains.retain(|n, v| {
            c.gains
                .iter()
                .any(|g| &g.name == n && *v >= g.min - 1e-9 && *v <= g.max + 1e-9)
        });
        if s
            .bandwidth_mhz
            .is_some_and(|bw| !c.bandwidths_mhz.iter().any(|b| (b - bw).abs() < 1e-6))
        {
            s.bandwidth_mhz = None;
        }
        if s.antenna.as_ref().is_some_and(|a| !c.antennas.contains(a)) {
            s.antenna = None;
        }
        s.notches.retain(|k, _| c.notches.iter().any(|n| &n.key == k));
        // A converter sits in front of any radio, and any clock can run
        // off: both are kept whatever the model.
        s
    }

    /// Keys for the radio's xng `sdr` string, each with a leading comma.
    /// `with_bandwidth`: the xng image reads `bandwidth=` (older ones pass it
    /// to the driver as a device argument, so it is left out for them).
    pub fn sdr_args(&self, with_bandwidth: bool) -> String {
        let mut out = String::new();
        if let Some(b) = self.bias_tee {
            out.push_str(if b { ",bias=1" } else { ",bias=0" });
        }
        if with_bandwidth {
            if let Some(bw) = self.bandwidth_mhz {
                out.push_str(&format!(",bandwidth={}M", trim_num(bw)));
            }
        }
        if let Some(a) = &self.antenna {
            // The sdr string is comma separated; no antenna name has one.
            out.push_str(&format!(",antenna={}", a.replace(',', " ")));
        }
        for (n, v) in &self.gains {
            out.push_str(&format!(",gain.{n}={}", trim_num(*v)));
        }
        for (k, on) in &self.notches {
            out.push_str(&format!(",set.{k}={on}"));
        }
        out
    }

    /// The `ppm=` key for the frequency correction, with a leading comma.
    pub fn ppm_arg(&self) -> String {
        match self.ppm {
            Some(p) if p != 0.0 => format!(",ppm={}", trim_num(p)),
            _ => String::new(),
        }
    }

    /// The `offset=` key for the converter, with a leading comma.
    pub fn offset_arg(&self) -> String {
        match self.offset_mhz {
            Some(o) if o != 0.0 => format!(",offset={}M", offset_num(o)),
            _ => String::new(),
        }
    }
}

fn offsets() -> &'static RwLock<HashMap<String, f64>> {
    static OFFSETS: OnceLock<RwLock<HashMap<String, f64>>> = OnceLock::new();
    OFFSETS.get_or_init(|| RwLock::new(HashMap::new()))
}

#[cfg(test)]
pub fn set_offset_for_test(key: &str, offset_mhz: f64) {
    offsets().write().unwrap().insert(key.to_string(), offset_mhz);
}

/// Remember each radio's converter offset (at start and after each save),
/// so the mode planner can shift the radio's range without the config.
pub fn load_offsets(config: &AirwavesConfig) {
    let map = all(config)
        .into_iter()
        .filter_map(|(k, s)| s.offset_mhz.filter(|o| *o != 0.0).map(|o| (k, o)))
        .collect();
    if let Ok(mut m) = offsets().write() {
        *m = map;
    }
}

/// The converter offset (MHz) in front of this radio; 0 for none.
pub fn offset_mhz(d: &SdrDevice) -> f64 {
    offsets()
        .read()
        .ok()
        .and_then(|m| m.get(&key_for(d)).copied())
        .unwrap_or(0.0)
}

/// Read a frequency as typed in an sdr string (`120M`, `125000k`,
/// `120000000`, `-125M`) as MHz.
pub fn parse_offset_mhz(v: &str) -> Option<f64> {
    let v = v.trim();
    let (neg, v) = match v.strip_prefix('-') {
        Some(r) => (true, r),
        None => (false, v.strip_prefix('+').unwrap_or(v)),
    };
    let (num, scale) = match v.chars().last()? {
        'G' | 'g' => (&v[..v.len() - 1], 1e3),
        'M' | 'm' => (&v[..v.len() - 1], 1.0),
        'k' | 'K' => (&v[..v.len() - 1], 1e-3),
        _ => (v, 1e-6),
    };
    let mhz = num.trim().parse::<f64>().ok()? * scale;
    mhz.is_finite().then_some(if neg { -mhz } else { mhz })
}

/// The converter offset typed into an sdr string (`offset=`, `upconverter=`,
/// `downconverter=` as xng reads them): `Some(None)` when the string has
/// none, `None` when it has one xng could not read.
pub fn offset_in_sdr_string(sdr: &str) -> Option<Option<f64>> {
    let mut found = None;
    for part in sdr.split(',').map(str::trim) {
        let Some((k, v)) = part.split_once('=') else { continue };
        let sign = match k.trim() {
            "offset" | "freq_offset" | "upconverter" => 1.0,
            "downconverter" => -1.0,
            _ => continue,
        };
        found = Some(parse_offset_mhz(v)? * sign);
    }
    Some(found.filter(|o| *o != 0.0))
}

/// The serial named in an sdr string, if any.
pub fn serial_in_sdr_string(sdr: &str) -> Option<&str> {
    sdr.split(',')
        .filter_map(|p| p.trim().split_once('='))
        .find(|(k, _)| k.trim() == "serial")
        .map(|(_, v)| v.trim())
        .filter(|v| !v.is_empty())
}

/// Converter offsets typed by hand into xng's radio records
/// (`XNG_SDR_1=driver=rtlsdr,serial=978uat,offset=120M` on the app's
/// settings). The manager rewrites those records on every apply, so the
/// edit itself never sticks; the offset is moved into the radio's settings
/// instead. Only records whose value changed are read. Returns (settings
/// key, offset or None to clear it).
pub fn offsets_from_records(
    edited: &HashMap<String, String>,
    recorded: &HashMap<String, String>,
) -> Vec<(String, Option<f64>)> {
    let mut out = Vec::new();
    for (k, v) in edited {
        if !k.starts_with(crate::xng::SDR_RECORD_PREFIX) || recorded.get(k) == Some(v) {
            continue;
        }
        let Some(offset) = offset_in_sdr_string(v) else {
            tracing::warn!("{k}: the frequency offset in {v:?} is not a frequency (e.g. 120M)");
            continue;
        };
        let id_key = crate::sdr::sdr_id_env_key(k);
        let key = match serial_in_sdr_string(v) {
            Some(s) => crate::sdr_models::choice_key(Some(s), ""),
            None => match edited.get(&id_key).or_else(|| recorded.get(&id_key)) {
                Some(id) => id.clone(),
                None => continue,
            },
        };
        out.push((key, offset));
    }
    out.sort_by(|a, b| a.0.cmp(&b.0));
    out
}

/// An offset in MHz to the hertz, so xng tunes what the planner assumed.
fn offset_num(v: f64) -> String {
    let s = format!("{v:.6}");
    s.trim_end_matches('0').trim_end_matches('.').to_string()
}

/// The settings key for a radio named in a typed xng record. Records carry
/// the serial xng wants (an Airspy's bare hex, without `AIRSPY SN:`) or the
/// device id, so match them to a connected radio and use its own key.
pub fn record_key_for(key: &str, devices: &[SdrDevice]) -> String {
    devices
        .iter()
        .find(|d| {
            d.id == key
                || d.serial.as_deref().is_some_and(|s| {
                    s.trim().eq_ignore_ascii_case(key)
                        || crate::sdr::driver_serial(s).eq_ignore_ascii_case(key)
                })
        })
        .map(key_for)
        .unwrap_or_else(|| key.to_string())
}

fn trim_num(v: f64) -> String {
    let s = format!("{v:.3}");
    s.trim_end_matches('0').trim_end_matches('.').to_string()
}

/// The key a radio's settings are kept under (same as model picks).
pub fn key_for(d: &SdrDevice) -> String {
    crate::sdr_models::choice_key(d.serial.as_deref(), &d.id)
}

/// All saved settings, by key.
pub fn all(config: &AirwavesConfig) -> BTreeMap<String, RadioSettings> {
    config
        .hardware
        .get(SETTINGS_KEY)
        .and_then(|v| serde_json::from_value(v.clone()).ok())
        .unwrap_or_default()
}

/// A radio's settings, limited to what its model has (the converter
/// offset and the frequency correction are kept for any radio).
pub fn for_device(config: &AirwavesConfig, d: &SdrDevice) -> RadioSettings {
    let saved = all(config).remove(&key_for(d)).unwrap_or_default();
    match &crate::sdr_models::for_device(d).controls {
        Some(c) => saved.fitted(c),
        None => RadioSettings {
            offset_mhz: saved.offset_mhz,
            ppm: saved.ppm,
            ..Default::default()
        },
    }
}

/// True once the user accepted SDRplay's API license.
pub fn sdrplay_license_accepted(config: &AirwavesConfig) -> bool {
    config
        .hardware
        .get(SDRPLAY_LICENSE_KEY)
        .and_then(|v| v.as_bool())
        .unwrap_or(false)
}

pub fn is_sdrplay(d: &SdrDevice) -> bool {
    matches!(d.device_type, SdrType::SdrPlay)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rspdx() -> RadioControls {
        crate::sdr_models::by_id("sdrplay-rspdx-r2")
            .unwrap()
            .controls
            .clone()
            .unwrap()
    }

    #[test]
    fn settings_become_sdr_keys() {
        let mut s = RadioSettings {
            bias_tee: Some(true),
            bandwidth_mhz: Some(1.536),
            antenna: Some("Antenna B".into()),
            ..Default::default()
        };
        s.gains.insert("IFGR".into(), 40.0);
        s.gains.insert("RFGR".into(), 3.0);
        s.notches.insert("rfnotch_ctrl".into(), true);
        s.validate(&rspdx()).unwrap();
        assert_eq!(
            s.sdr_args(true),
            ",bias=1,bandwidth=1.536M,antenna=Antenna B,gain.IFGR=40,gain.RFGR=3,set.rfnotch_ctrl=true"
        );
        // Older xng: no bandwidth key.
        assert!(!s.sdr_args(false).contains("bandwidth"));
        assert_eq!(RadioSettings::default().sdr_args(true), "");
    }

    #[test]
    fn converter_offset_goes_on_the_sdr_string() {
        let s = RadioSettings {
            offset_mhz: Some(120.0),
            ..Default::default()
        };
        s.validate(&RadioControls::default()).unwrap();
        assert_eq!(s.offset_arg(), ",offset=120M");
        assert_eq!(s.sdr_args(true), "", "the offset has its own key and version check");
        let down = RadioSettings {
            offset_mhz: Some(-1998.5),
            ..Default::default()
        };
        assert_eq!(down.offset_arg(), ",offset=-1998.5M");
        // To the hertz: what xng tunes is what the planner assumed.
        let fine = RadioSettings {
            offset_mhz: Some(106.2504),
            ..Default::default()
        };
        assert_eq!(fine.offset_arg(), ",offset=106.2504M");
        for bad in [0.0, 30_000.0, f64::NAN] {
            let s = RadioSettings {
                offset_mhz: Some(bad),
                ..Default::default()
            };
            assert!(s.validate(&RadioControls::default()).is_err(), "{bad}");
        }
        // A model without controls keeps the offset.
        let hackrf = crate::sdr_models::by_id("hackrf-one").unwrap().controls.clone().unwrap();
        assert_eq!(s_with_offset().fitted(&hackrf).offset_mhz, Some(125.0));
    }

    #[test]
    fn frequency_correction_goes_on_the_sdr_string() {
        let s = RadioSettings {
            ppm: Some(-0.34),
            ..Default::default()
        };
        s.validate(&RadioControls::default()).unwrap();
        assert_eq!(s.ppm_arg(), ",ppm=-0.34");
        assert_eq!(s.sdr_args(true), "", "ppm has its own key and version check");
        assert_eq!(RadioSettings { ppm: Some(52.0), ..Default::default() }.ppm_arg(), ",ppm=52");
        assert_eq!(RadioSettings::default().ppm_arg(), "");
        for bad in [0.0, 250.0, -200.5, f64::NAN] {
            let s = RadioSettings { ppm: Some(bad), ..Default::default() };
            assert!(s.validate(&RadioControls::default()).is_err(), "{bad}");
        }
        // A model change keeps it.
        let hackrf = crate::sdr_models::by_id("hackrf-one").unwrap().controls.clone().unwrap();
        assert_eq!(s.fitted(&hackrf).ppm, Some(-0.34));
    }

    #[test]
    fn typed_records_find_the_radios_own_key() {
        let airspy = SdrDevice {
            id: "usb-1-4".into(),
            name: "Airspy".into(),
            device_type: SdrType::Airspy,
            vendor_id: 0x1d50,
            product_id: 0x60a1,
            serial: Some("AIRSPY SN:26A464DC28874393".into()),
            status: "available".into(),
            assigned_to: None,
            configured_name: None,
            configured_serial: None,
            usb_port: None,
            model: None,
        };
        let key = key_for(&airspy);
        let devices = [airspy];
        // xng's record carries the bare hex; the settings use the full serial.
        assert_eq!(record_key_for("26a464dc28874393", &devices), key);
        assert_eq!(record_key_for("usb-1-4", &devices), key);
        assert_eq!(record_key_for("978uat", &devices), "978uat", "not connected: kept as typed");
    }

    fn s_with_offset() -> RadioSettings {
        RadioSettings {
            offset_mhz: Some(125.0),
            ..Default::default()
        }
    }

    #[test]
    fn offsets_typed_into_xng_records_are_read() {
        assert_eq!(parse_offset_mhz("120M"), Some(120.0));
        assert_eq!(parse_offset_mhz("125000k"), Some(125.0));
        assert_eq!(parse_offset_mhz("120000000"), Some(120.0));
        assert_eq!(parse_offset_mhz("-125M"), Some(-125.0));
        assert_eq!(parse_offset_mhz("far"), None);
        assert_eq!(offset_in_sdr_string("driver=rtlsdr,downconverter=1998M"), Some(Some(-1998.0)));
        assert_eq!(offset_in_sdr_string("driver=rtlsdr"), Some(None));
        assert_eq!(offset_in_sdr_string("offset=far"), None);

        let recorded = HashMap::from([
            ("XNG_SDR_1".to_string(), "driver=rtlsdr,serial=978UAT".to_string()),
            ("XNG_SDR_2".to_string(), "driver=rtlsdr,serial=00000002".to_string()),
            ("AIRWAVES_SDR_ID__XNG_SDR_3".to_string(), "usb-1-1.3".to_string()),
            ("XNG_SDR_3".to_string(), "driver=airspy,offset=120M".to_string()),
        ]);
        let mut edited = recorded.clone();
        // The screenshot from Discord: offset typed onto the record.
        edited.insert("XNG_SDR_1".into(), "driver=rtlsdr,serial=978uat,offset=120M".into());
        // A record without a serial: matched by its device id; offset removed.
        edited.insert("XNG_SDR_3".into(), "driver=airspy".into());
        edited.insert("XNG_MODES".into(), "978uat=hfdl".into());
        assert_eq!(
            offsets_from_records(&edited, &recorded),
            vec![("978uat".to_string(), Some(120.0)), ("usb-1-1.3".to_string(), None)]
        );
    }

    #[test]
    fn settings_outside_the_radio_are_refused() {
        let c = rspdx();
        let mut s = RadioSettings::default();
        s.gains.insert("IFGR".into(), 70.0);
        assert!(s.validate(&c).is_err());
        let s = RadioSettings {
            bandwidth_mhz: Some(20.0),
            ..Default::default()
        };
        assert!(s.validate(&c).is_err());
        let s = RadioSettings {
            antenna: Some("Hi-Z".into()),
            ..Default::default()
        };
        assert!(s.validate(&c).is_err());
        let rsp1 = crate::sdr_models::by_id("sdrplay-rsp1")
            .unwrap()
            .controls
            .clone()
            .unwrap();
        let s = RadioSettings {
            bias_tee: Some(true),
            ..Default::default()
        };
        assert!(s.validate(&rsp1).is_err(), "the RSP1 has no bias tee");
    }

    #[test]
    fn a_model_change_drops_what_the_new_model_lacks() {
        let hackrf = crate::sdr_models::by_id("hackrf-one")
            .unwrap()
            .controls
            .clone()
            .unwrap();
        let mut s = RadioSettings {
            bias_tee: Some(true),
            antenna: Some("Antenna C".into()),
            ..Default::default()
        };
        s.gains.insert("IFGR".into(), 40.0);
        s.gains.insert("LNA".into(), 32.0);
        let f = s.fitted(&hackrf);
        assert_eq!(f.bias_tee, Some(true));
        assert_eq!(f.antenna, None);
        assert_eq!(f.gains.keys().collect::<Vec<_>>(), ["LNA"]);
    }
}
