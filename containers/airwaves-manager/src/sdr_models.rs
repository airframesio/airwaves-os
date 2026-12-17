//! The catalog of known SDR models (`data/sdr-models.json`): USB ids, the
//! strings that tell models apart, sample rates, tuning range and USB
//! traffic. Everything that packs channels onto radios (airband, several
//! modes on one radio) asks it how wide a radio's capture is. Served at
//! `GET /api/v1/hardware/sdr/models`; each radio in the lists carries its
//! model id.

use std::collections::HashMap;
use std::sync::{OnceLock, RwLock};

use serde::{Deserialize, Serialize};

use crate::domain::{SdrDevice, SdrType};

const RAW: &str = include_str!("../data/sdr-models.json");

/// Share of the sample rate clear of the anti-alias roll-off (xng's rule).
pub const USABLE_FRACTION: f64 = 0.8;

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct MatchStrings {
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub manufacturer: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub product: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub serial: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SdrModel {
    pub id: String,
    pub name: String,
    /// The radio type (`rtl_sdr`, `airspy`, ...), as `SdrType` serializes.
    pub driver: String,
    /// (vendor id, product id) in hex.
    pub usb: Vec<(String, String)>,
    #[serde(default, rename = "match", skip_serializing_if = "Option::is_none")]
    pub matches: Option<MatchStrings>,
    /// The only rates the radio runs at, when it has a fixed set.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub rates_msps: Vec<f64>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub rate_range_msps: Vec<(f64, f64)>,
    pub max_rate_msps: f64,
    pub tuning_mhz: Vec<(f64, f64)>,
    pub bytes_per_sample: f64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub notes: Option<String>,
    /// What can be set on the radio (bias tee, gain stages, filter,
    /// antenna port, notch filters); the Radios page offers these.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub controls: Option<RadioControls>,
}

/// One gain stage of a radio, by the name SoapySDR gives it.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct GainStage {
    pub name: String,
    pub label: String,
    pub min: f64,
    pub max: f64,
    pub step: f64,
    /// True when the number takes gain away (SDRplay IFGR and LNA state).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub reduction: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub help: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Notch {
    /// The SoapySDR setting (`rfnotch_ctrl`).
    pub key: String,
    pub label: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default, PartialEq)]
pub struct RadioControls {
    #[serde(default)]
    pub bias_tee: bool,
    /// The radio has automatic gain (used when no stage is set).
    #[serde(default)]
    pub agc: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub gains: Vec<GainStage>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub bandwidths_mhz: Vec<f64>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub antennas: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub notches: Vec<Notch>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub defaults_note: Option<String>,
}

impl SdrModel {
    /// Widest spread of channels one capture holds (MHz).
    pub fn usable_mhz(&self) -> f64 {
        self.max_rate_msps * USABLE_FRACTION
    }
    /// USB traffic at `rate_msps` (MB/s).
    pub fn usb_mbps(&self, rate_msps: f64) -> f64 {
        rate_msps * self.bytes_per_sample
    }
    fn has_usb(&self, vendor_id: u16, product_id: u16) -> bool {
        self.usb.iter().any(|(v, p)| {
            u16::from_str_radix(v, 16).ok() == Some(vendor_id)
                && u16::from_str_radix(p, 16).ok() == Some(product_id)
        })
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Catalog {
    pub version: u32,
    pub models: Vec<SdrModel>,
    /// Model id per radio type, for radios no model matches.
    pub fallbacks: std::collections::BTreeMap<String, String>,
}

pub fn catalog() -> &'static Catalog {
    static CATALOG: OnceLock<Catalog> = OnceLock::new();
    CATALOG.get_or_init(|| serde_json::from_str(RAW).expect("data/sdr-models.json parses"))
}

pub fn by_id(id: &str) -> Option<&'static SdrModel> {
    catalog().models.iter().find(|m| m.id == id)
}

fn type_key(t: &SdrType) -> &'static str {
    match t {
        SdrType::RtlSdr => "rtl_sdr",
        SdrType::Airspy => "airspy",
        SdrType::AirspyHf => "airspy_hf",
        SdrType::HackRf => "hack_rf",
        SdrType::SdrPlay => "sdr_play",
        SdrType::FuncubeDongle => "funcube_dongle",
        SdrType::Unknown => "unknown",
    }
}

/// The model a type falls back to.
pub fn fallback(t: &SdrType) -> &'static SdrModel {
    let c = catalog();
    c.fallbacks
        .get(type_key(t))
        .and_then(|id| by_id(id))
        .unwrap_or(&c.models[0])
}

fn contains_any(hay: &str, needles: &[String]) -> bool {
    let hay = hay.to_ascii_lowercase();
    needles
        .iter()
        .any(|n| hay.contains(&n.to_ascii_lowercase()))
}

/// The model for a radio from its USB ids and strings. `names` are the
/// product string and any name the user gave the radio; a model with match
/// strings needs one of them to match.
pub fn identify(
    vendor_id: u16,
    product_id: u16,
    manufacturer: Option<&str>,
    names: &[&str],
    serial: Option<&str>,
    device_type: &SdrType,
) -> &'static SdrModel {
    for m in &catalog().models {
        if !m.has_usb(vendor_id, product_id) {
            continue;
        }
        let Some(want) = &m.matches else {
            // The plain model for these ids; the catalog lists models with
            // match strings before it.
            return m;
        };
        let manufacturer_ok = want.manufacturer.is_empty()
            || manufacturer.is_some_and(|s| contains_any(s, &want.manufacturer));
        let product_ok =
            want.product.is_empty() || names.iter().any(|s| contains_any(s, &want.product));
        let serial_ok =
            want.serial.is_empty() || serial.is_some_and(|s| contains_any(s, &want.serial));
        if manufacturer_ok && product_ok && serial_ok {
            return m;
        }
    }
    fallback(device_type)
}

// ---------------------------------------------------------------------------
// Models the user picked. Some models can't be told apart over USB (an
// Airspy R2 and a Mini share ids and strings), so the user says which one a
// radio is. Kept in `config.hardware.sdr_models` by serial (else radio id),
// and held here so every radio list uses it, including the one xng is
// planned from.

fn choices() -> &'static RwLock<HashMap<String, String>> {
    static CHOICES: OnceLock<RwLock<HashMap<String, String>>> = OnceLock::new();
    CHOICES.get_or_init(|| RwLock::new(HashMap::new()))
}

/// The key a model choice is kept under: the serial, else the radio id.
pub fn choice_key(serial: Option<&str>, id: &str) -> String {
    serial
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| s.to_ascii_lowercase())
        .unwrap_or_else(|| id.to_string())
}

/// Read the choices from the config (`hardware.sdr_models`).
pub fn load_choices(config: &crate::domain::AirwavesConfig) {
    let map: HashMap<String, String> = config
        .hardware
        .get("sdr_models")
        .and_then(|v| v.as_object())
        .map(|o| {
            o.iter()
                .filter_map(|(k, v)| v.as_str().map(|m| (k.to_ascii_lowercase(), m.to_string())))
                .collect()
        })
        .unwrap_or_default();
    if let Ok(mut c) = choices().write() {
        *c = map;
    }
}

/// Models that share this radio's USB ids (more than one: the user picks).
pub fn alternatives(vendor_id: u16, product_id: u16) -> Vec<&'static SdrModel> {
    catalog()
        .models
        .iter()
        .filter(|m| m.has_usb(vendor_id, product_id))
        .collect()
}

/// The model the user picked for this radio, when it fits its USB ids.
pub fn chosen(
    vendor_id: u16,
    product_id: u16,
    serial: Option<&str>,
    id: &str,
) -> Option<&'static SdrModel> {
    let key = choice_key(serial, id).to_ascii_lowercase();
    let picked = choices().read().ok()?.get(&key).cloned()?;
    by_id(&picked).filter(|m| m.has_usb(vendor_id, product_id))
}

/// The model of a listed radio: a model its user-given name points to (an
/// Airspy named "Airspy R2"), else the one found when it was detected, else
/// worked out again from what the list has.
pub fn for_device(d: &SdrDevice) -> &'static SdrModel {
    if let Some(m) = chosen(d.vendor_id, d.product_id, d.serial.as_deref(), &d.id) {
        return m;
    }
    if let Some(name) = d.configured_name.as_deref() {
        let named = identify(
            d.vendor_id,
            d.product_id,
            None,
            &[name],
            None,
            &d.device_type,
        );
        if named
            .matches
            .as_ref()
            .is_some_and(|m| !m.product.is_empty())
        {
            return named;
        }
    }
    if let Some(m) = d.model.as_deref().and_then(by_id) {
        return m;
    }
    let names: Vec<&str> = [Some(d.name.as_str()), d.configured_name.as_deref()]
        .into_iter()
        .flatten()
        .collect();
    identify(
        d.vendor_id,
        d.product_id,
        None,
        &names,
        d.serial.as_deref(),
        &d.device_type,
    )
}

/// Widest spread of channels one capture of this radio holds (MHz).
pub fn usable_mhz(d: &SdrDevice) -> f64 {
    for_device(d).usable_mhz()
}

/// GET /api/v1/hardware/sdr/models
pub async fn list_models() -> axum::Json<serde_json::Value> {
    let c = catalog();
    axum::Json(serde_json::json!({
        "version": c.version,
        "models": c.models.iter().map(|m| {
            let mut v = serde_json::to_value(m).unwrap_or_default();
            v["usable_mhz"] = serde_json::json!((m.usable_mhz() * 1000.0).round() / 1000.0);
            v
        }).collect::<Vec<_>>(),
        "fallbacks": c.fallbacks,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn catalog_parses_and_fallbacks_exist() {
        let c = catalog();
        assert!(c.models.len() > 10);
        for id in c.fallbacks.values() {
            assert!(by_id(id).is_some(), "fallback {id} is not a model");
        }
        let mut ids: Vec<&str> = c.models.iter().map(|m| m.id.as_str()).collect();
        ids.sort();
        ids.dedup();
        assert_eq!(ids.len(), c.models.len(), "model ids are unique");
        for m in &c.models {
            assert!(
                m.max_rate_msps > 0.0 && !m.tuning_mhz.is_empty() && !m.usb.is_empty(),
                "{}",
                m.id
            );
            // The planned rate is one the radio can run.
            let ok = m
                .rates_msps
                .iter()
                .any(|r| (r - m.max_rate_msps).abs() < 1e-9)
                || m.rate_range_msps
                    .iter()
                    .any(|(lo, hi)| *lo <= m.max_rate_msps && m.max_rate_msps <= *hi);
            assert!(ok, "{}: max_rate_msps is not one of its rates", m.id);
        }
    }

    #[test]
    fn models_are_told_apart_by_their_strings() {
        let rtl = SdrType::RtlSdr;
        assert_eq!(
            identify(
                0x0bda,
                0x2838,
                Some("RTLSDRBlog"),
                &["Blog V4"],
                Some("00000001"),
                &rtl
            )
            .id,
            "rtl-sdr-blog-v4"
        );
        assert_eq!(
            identify(0x0bda, 0x2838, Some("RTLSDRBlog"), &["Blog V3"], None, &rtl).id,
            "rtl-sdr-blog-v3"
        );
        assert_eq!(
            identify(
                0x0bda,
                0x2838,
                Some("NooElec"),
                &["NESDR SMArt v5"],
                None,
                &rtl
            )
            .id,
            "nooelec-nesdr-smart"
        );
        assert_eq!(
            identify(
                0x0bda,
                0x2838,
                Some("Realtek"),
                &["RTL2838UHIDIR"],
                None,
                &rtl
            )
            .id,
            "rtl-sdr"
        );
        assert_eq!(
            identify(0x0bda, 0x2832, None, &[], None, &rtl).id,
            "rtl-sdr"
        );
    }

    #[test]
    fn an_airspy_is_a_mini_unless_named_r2() {
        let a = SdrType::Airspy;
        let mini = identify(
            0x1d50,
            0x60a1,
            None,
            &["AIRSPY"],
            Some("AIRSPY SN:26A464DC28874393"),
            &a,
        );
        assert_eq!(mini.id, "airspy-mini");
        assert!((mini.usable_mhz() - 4.8).abs() < 1e-9);
        let r2 = identify(0x1d50, 0x60a1, None, &["AIRSPY", "Airspy R2 VDL"], None, &a);
        assert_eq!(r2.id, "airspy-r2");
        assert!((r2.usable_mhz() - 8.0).abs() < 1e-9);
    }

    #[test]
    fn unknown_ids_fall_back_by_type() {
        assert_eq!(
            identify(0x1234, 0x5678, None, &[], None, &SdrType::SdrPlay).id,
            "sdrplay-rsp1a"
        );
        assert!(
            (identify(0x1234, 0x5678, None, &[], None, &SdrType::RtlSdr).usable_mhz() - 1.92).abs()
                < 1e-9
        );
    }

    #[test]
    fn a_picked_model_wins_for_that_serial_only() {
        choices()
            .write()
            .unwrap()
            .insert("airspy sn:b8b067dc2542bd1f".into(), "airspy-r2".into());
        let r2 = chosen(0x1d50, 0x60a1, Some("AIRSPY SN:B8B067DC2542BD1F"), "x");
        assert_eq!(r2.map(|m| m.id.as_str()), Some("airspy-r2"));
        assert!(chosen(0x1d50, 0x60a1, Some("AIRSPY SN:26A464DC28874393"), "y").is_none());
        // A pick that doesn't fit the radio's USB ids is ignored.
        assert!(chosen(0x0bda, 0x2838, Some("AIRSPY SN:B8B067DC2542BD1F"), "z").is_none());
        assert_eq!(alternatives(0x1d50, 0x60a1).len(), 2);
        choices().write().unwrap().clear();
    }
}

#[cfg(test)]
mod controls_tests {
    use super::*;

    #[test]
    fn hackrf_pro_is_told_from_the_one() {
        let h = SdrType::HackRf;
        assert_eq!(
            identify(
                0x1d50,
                0x6089,
                Some("Great Scott Gadgets"),
                &["HackRF Pro"],
                None,
                &h
            )
            .id,
            "hackrf-pro"
        );
        assert_eq!(
            identify(
                0x1d50,
                0x6089,
                Some("Great Scott Gadgets"),
                &["HackRF One"],
                None,
                &h
            )
            .id,
            "hackrf-one"
        );
    }

    #[test]
    fn every_sdrplay_model_is_known() {
        let s = SdrType::SdrPlay;
        for (pid, id) in [
            (0x2500, "sdrplay-rsp1"),
            (0x3000, "sdrplay-rsp1a"),
            (0x3010, "sdrplay-rsp2"),
            (0x3020, "sdrplay-rspduo"),
            (0x3030, "sdrplay-rspdx"),
            (0x3050, "sdrplay-rsp1b"),
            (0x3060, "sdrplay-rspdx-r2"),
        ] {
            assert_eq!(identify(0x1df7, pid, None, &[], None, &s).id, id);
        }
    }

    #[test]
    fn controls_are_consistent() {
        for m in &catalog().models {
            let Some(c) = &m.controls else { continue };
            for g in &c.gains {
                assert!(g.min < g.max && g.step > 0.0, "{} {}", m.id, g.name);
            }
            let mut names: Vec<&str> = c.gains.iter().map(|g| g.name.as_str()).collect();
            names.dedup();
            assert_eq!(names.len(), c.gains.len(), "{}", m.id);
            for bw in &c.bandwidths_mhz {
                assert!(*bw > 0.0 && *bw <= m.max_rate_msps * 2.0, "{} {bw}", m.id);
            }
        }
        // The RSP1 has no bias tee; every other RSP has one.
        assert!(
            !by_id("sdrplay-rsp1")
                .unwrap()
                .controls
                .as_ref()
                .unwrap()
                .bias_tee
        );
        assert!(
            by_id("sdrplay-rsp1b")
                .unwrap()
                .controls
                .as_ref()
                .unwrap()
                .bias_tee
        );
    }
}
