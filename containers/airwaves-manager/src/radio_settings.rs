//! Per-radio settings the Radios page offers from the model's
//! [`RadioControls`](crate::sdr_models::RadioControls): bias tee, gain
//! stages, IF filter, antenna port and notch filters. Kept in
//! `config.hardware.sdr_settings` by serial (else radio id, like model
//! picks) and handed to xng as keys of the radio's `sdr` string
//! (`bias=1,bandwidth=6M,gain.IFGR=40,antenna=Antenna B,set.rfnotch_ctrl=true`).
//!
//! Also the SDRplay API license: SDRplay's API may not be shipped in the
//! image, so xng downloads it from sdrplay.com on the device, and only after
//! the user accepted SDRplay's license (`hardware.sdrplay_license_accepted`).

use std::collections::BTreeMap;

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
}

impl RadioSettings {
    pub fn is_empty(&self) -> bool {
        *self == Self::default()
    }

    /// Check the settings against what the radio has.
    pub fn validate(&self, c: &RadioControls) -> Result<(), String> {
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

/// A radio's settings, limited to what its model has.
pub fn for_device(config: &AirwavesConfig, d: &SdrDevice) -> RadioSettings {
    let saved = all(config).remove(&key_for(d)).unwrap_or_default();
    match &crate::sdr_models::for_device(d).controls {
        Some(c) => saved.fitted(c),
        None => RadioSettings::default(),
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
