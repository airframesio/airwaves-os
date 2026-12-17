//! "Is this radio hearing anything?": a short look at a few bands, to spot a
//! radio with no antenna (or a broken one) during setup.
//!
//! The manager samples a free RTL-SDR with `rtl_sdr` for half a second on
//! each of a few bands that carry signals nearly everywhere: FM broadcast,
//! VHF aviation data (ACARS/VDL2) and ADS-B at 1090 MHz. For each it averages
//! the power spectrum and looks for what a bare input doesn't show:
//! - wide signals: 50 kHz or more standing 10 dB over the floor (FM stations);
//! - bursts: frames whose power jumps 6 dB over the median (ADS-B, VDL2).
//!
//! Narrow peaks don't count: an RTL-SDR has spurs of its own with nothing
//! connected. Quiet doesn't prove there is no antenna (a filtered antenna is
//! quiet outside its band, a remote site may hear little), so the verdict is
//! "heard" or "quiet", never "no antenna".
//!
//! Radios an app is using can't be opened here; xng reports the same numbers
//! for the radios it runs.

use serde::Serialize;

use crate::ports::HardwarePort;
use std::collections::HashMap;
use std::sync::{Mutex, OnceLock};
use std::time::Duration;

pub const RATE: u32 = 2_400_000;
const FFT: usize = 1024;
/// Samples per band after the ones dropped while the tuner settles.
const SAMPLES: usize = RATE as usize / 2;
const SETTLE: usize = 65_536;
const GAIN_DB: &str = "40";

#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct BandReport {
    pub band: String,
    pub center_mhz: f64,
    /// Median bin power (dBFS).
    pub noise_floor_dbfs: f64,
    /// Strongest bin (dBFS).
    pub peak_dbfs: f64,
    pub signal_margin_db: f64,
    /// Signals 50 kHz or wider standing 10 dB over the floor.
    pub wide_signals: u32,
    /// Power jumps of 6 dB or more per second.
    pub bursts_per_s: f64,
    pub heard: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct SignalCheck {
    pub radio_id: String,
    /// "heard", "quiet" or "unavailable".
    pub status: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    pub bands: Vec<BandReport>,
    pub checked_at: String,
}

/// Bands with signals nearly everywhere.
pub const BANDS: [(&str, f64); 3] = [
    ("FM broadcast", 98.0),
    ("VHF aviation data", 131.0),
    ("ADS-B", 1090.0),
];

fn results() -> &'static Mutex<HashMap<String, SignalCheck>> {
    static R: OnceLock<Mutex<HashMap<String, SignalCheck>>> = OnceLock::new();
    R.get_or_init(|| Mutex::new(HashMap::new()))
}

/// The latest check of every radio checked since the manager started.
pub fn latest() -> Vec<SignalCheck> {
    let mut list: Vec<SignalCheck> = results()
        .lock()
        .map(|m| m.values().cloned().collect())
        .unwrap_or_default();
    list.sort_by(|a, b| a.radio_id.cmp(&b.radio_id));
    list
}

pub fn remember(check: &SignalCheck) {
    if let Ok(mut m) = results().lock() {
        m.insert(check.radio_id.clone(), check.clone());
    }
}

pub fn unavailable(radio_id: &str, reason: impl Into<String>) -> SignalCheck {
    SignalCheck {
        radio_id: radio_id.to_string(),
        status: "unavailable".into(),
        reason: Some(reason.into()),
        bands: Vec::new(),
        checked_at: chrono::Utc::now().to_rfc3339(),
    }
}

/// Sample a free RTL-SDR (picked by its serial) on each band and judge it.
pub async fn check_rtl(radio_id: &str, serial: &str) -> SignalCheck {
    let mut bands = Vec::new();
    for (name, mhz) in BANDS {
        match capture(serial, mhz).await {
            Ok(iq) => bands.push(analyze(name, mhz, &iq, RATE)),
            Err(e) => return unavailable(radio_id, e),
        }
    }
    let heard = bands.iter().any(|b| b.heard);
    SignalCheck {
        radio_id: radio_id.to_string(),
        status: if heard { "heard" } else { "quiet" }.into(),
        reason: None,
        bands,
        checked_at: chrono::Utc::now().to_rfc3339(),
    }
}

async fn capture(serial: &str, mhz: f64) -> Result<Vec<u8>, String> {
    let n = ((SETTLE + SAMPLES) * 2).to_string();
    let freq = format!("{}", (mhz * 1e6).round() as u64);
    let rate = RATE.to_string();
    let out = tokio::time::timeout(
        Duration::from_secs(15),
        tokio::process::Command::new("rtl_sdr")
            .args([
                "-d", serial, "-f", &freq, "-s", &rate, "-g", GAIN_DB, "-n", &n, "-",
            ])
            .kill_on_drop(true)
            .output(),
    )
    .await
    .map_err(|_| "The radio didn't answer in time.".to_string())?
    .map_err(|e| format!("Couldn't run rtl_sdr: {e}"))?;
    let stderr = String::from_utf8_lossy(&out.stderr);
    if stderr.contains("usb_claim_interface") || stderr.contains("Failed to open") {
        return Err(
            "The radio is in use by an app. Radios xng runs are checked by xng 0.32 or later."
                .into(),
        );
    }
    if stderr.contains("No supported devices") || stderr.contains("No matching devices") {
        return Err("The radio wasn't found.".into());
    }
    if out.stdout.len() < (SETTLE + SAMPLES / 2) * 2 {
        return Err("The radio sent too little data.".into());
    }
    Ok(out.stdout[SETTLE * 2..].to_vec())
}

/// Judge interleaved unsigned 8-bit IQ (rtl_sdr's output) taken at `rate`.
pub fn analyze(band: &str, center_mhz: f64, iq: &[u8], rate: u32) -> BandReport {
    let window: Vec<f32> = (0..FFT)
        .map(|i| 0.5 - 0.5 * (2.0 * std::f32::consts::PI * i as f32 / FFT as f32).cos())
        .collect();
    let norm: f32 = window.iter().sum::<f32>().powi(2);
    // Skip the DC spike and the band edges, where the RTL's filter rolls off.
    let edge = FFT / 10;
    let kept: Vec<usize> = (edge..FFT - edge)
        .filter(|&k| k.abs_diff(FFT / 2) > 4)
        .collect();

    let mut avg = vec![0f64; FFT];
    let mut frame_power = Vec::new();
    let mut re = vec![0f32; FFT];
    let mut im = vec![0f32; FFT];
    for frame in iq.as_chunks::<{ FFT * 2 }>().0 {
        for i in 0..FFT {
            re[i] = (frame[2 * i] as f32 - 127.5) / 127.5 * window[i];
            im[i] = (frame[2 * i + 1] as f32 - 127.5) / 127.5 * window[i];
        }
        fft(&mut re, &mut im);
        let mut total = 0f64;
        for (k, a) in avg.iter_mut().enumerate() {
            // fftshift: bin k of the shifted spectrum.
            let j = (k + FFT / 2) % FFT;
            let p = ((re[j] * re[j] + im[j] * im[j]) / norm) as f64;
            *a += p;
            if kept.binary_search(&k).is_ok() {
                total += p;
            }
        }
        frame_power.push(total);
    }
    let frames = frame_power.len().max(1) as f64;
    let db = |p: f64| 10.0 * (p.max(1e-20)).log10();
    let mut levels: Vec<f64> = kept.iter().map(|&k| db(avg[k] / frames)).collect();
    let spectrum = levels.clone();
    levels.sort_by(|a, b| a.total_cmp(b));
    let floor = levels.get(levels.len() / 2).copied().unwrap_or(-120.0);
    let peak = levels.last().copied().unwrap_or(floor);

    // Runs of bins 10 dB over the floor, at least 50 kHz wide.
    let bin_hz = rate as f64 / FFT as f64;
    let min_run = (50_000.0 / bin_hz).ceil() as usize;
    let mut wide = 0;
    let mut run = 0;
    let mut prev: Option<usize> = None;
    for (i, &k) in kept.iter().enumerate() {
        let contiguous = prev.is_some_and(|p| k == p + 1);
        if spectrum[i] >= floor + 10.0 {
            run = if contiguous { run + 1 } else { 1 };
            if run == min_run {
                wide += 1;
            }
        } else {
            run = 0;
        }
        prev = Some(k);
    }

    // Bursts: rising edges of frames 6 dB over the median frame.
    let mut sorted = frame_power.clone();
    sorted.sort_by(|a, b| a.total_cmp(b));
    let median = sorted.get(sorted.len() / 2).copied().unwrap_or(0.0);
    let mut bursts = 0;
    let mut high = false;
    for &p in &frame_power {
        let now = median > 0.0 && p >= median * 4.0;
        if now && !high {
            bursts += 1;
        }
        high = now;
    }
    let seconds = frames * FFT as f64 / rate as f64;
    let bursts_per_s = if seconds > 0.0 {
        bursts as f64 / seconds
    } else {
        0.0
    };

    let r1 = |v: f64| (v * 10.0).round() / 10.0;
    BandReport {
        band: band.to_string(),
        center_mhz,
        noise_floor_dbfs: r1(floor),
        peak_dbfs: r1(peak),
        signal_margin_db: r1(peak - floor),
        wide_signals: wide,
        bursts_per_s: r1(bursts_per_s),
        heard: wide > 0 || bursts_per_s >= 2.0,
    }
}

/// A check made from xng's numbers for a radio it runs: one "band", the
/// span xng captures, judged with the same rule.
pub fn from_xng(
    radio_id: &str,
    center_hz: u64,
    s: &crate::sdr_diagnostics::SignalHealth,
) -> SignalCheck {
    let heard = s.heard();
    SignalCheck {
        radio_id: radio_id.to_string(),
        status: if heard { "heard" } else { "quiet" }.into(),
        reason: None,
        bands: vec![BandReport {
            band: "What xng is receiving".into(),
            center_mhz: (center_hz as f64 / 1e4).round() / 100.0,
            noise_floor_dbfs: s.noise_floor_dbfs,
            peak_dbfs: s.peak_dbfs,
            signal_margin_db: s.signal_margin_db,
            wide_signals: s.wide_signals,
            bursts_per_s: s.bursts_per_s,
            heard,
        }],
        checked_at: s
            .updated_at
            .clone()
            .unwrap_or_else(|| chrono::Utc::now().to_rfc3339()),
    }
}

/// xng's health entry for a radio, matched by its serial.
fn xng_health_for<'a>(
    serial: Option<&str>,
    health: &'a [crate::sdr_diagnostics::RadioHealth],
) -> Option<&'a crate::sdr_diagnostics::RadioHealth> {
    let want = crate::sdr::driver_serial(serial?).to_ascii_lowercase();
    if want.is_empty() {
        return None;
    }
    health.iter().find(|h| {
        h.serial
            .clone()
            .or_else(|| crate::sdr_diagnostics::selector_value(&h.sdr, "serial"))
            .is_some_and(|s| s.trim().to_ascii_lowercase() == want)
    })
}

/// Checks from xng for every radio it runs and reports signal numbers for.
async fn xng_checks(devices: &[crate::domain::SdrDevice]) -> Vec<SignalCheck> {
    let crate::sdr_diagnostics::XngHealth::Radios(health) =
        crate::sdr_diagnostics::fetch_radio_health().await
    else {
        return Vec::new();
    };
    devices
        .iter()
        .filter_map(|d| {
            let h = xng_health_for(d.serial.as_deref(), &health)?;
            Some(from_xng(&d.id, h.center_hz, h.signal.as_ref()?))
        })
        .collect()
}

/// GET /api/v1/hardware/sdr/signal-checks: the latest check of each radio.
/// Radios xng runs are listed from xng's live numbers (xng 0.32+).
pub async fn list_checks(
    axum::extract::State(state): axum::extract::State<crate::AppState>,
) -> axum::Json<serde_json::Value> {
    let devices = state.hardware.list_sdr_devices().unwrap_or_default();
    for c in xng_checks(&devices).await {
        remember(&c);
    }
    axum::Json(serde_json::json!({ "checks": latest() }))
}

/// POST /api/v1/hardware/sdr/{id}/signal-check: sample a free radio now
/// (about 3 s). Radios an app is using come back "unavailable".
pub async fn run_check(
    axum::extract::State(state): axum::extract::State<crate::AppState>,
    axum::extract::Path(radio_id): axum::extract::Path<String>,
) -> Result<axum::Json<SignalCheck>, crate::error::AppError> {
    use crate::domain::SdrType;
    // One radio at a time: each capture moves 2.4 MB/s over USB.
    static ONE_AT_A_TIME: OnceLock<tokio::sync::Mutex<()>> = OnceLock::new();
    let devices = state.hardware.list_sdr_devices()?;
    let radio = devices.iter().find(|d| d.id == radio_id).ok_or_else(|| {
        crate::error::AppError::NotFound(format!(
            "SDR device {radio_id} is not currently connected"
        ))
    })?;
    // A radio xng runs: use xng's own numbers.
    if let Some(c) = xng_checks(std::slice::from_ref(radio)).await.pop() {
        remember(&c);
        return Ok(axum::Json(c));
    }
    let check = if !matches!(radio.device_type, SdrType::RtlSdr) {
        unavailable(&radio_id, "Only RTL-SDR radios can be checked when free. Radios xng runs are checked by xng 0.32 or later.")
    } else {
        match radio.serial.as_deref().filter(|s| !s.is_empty()) {
            None => unavailable(&radio_id, "The radio has no serial to pick it by."),
            Some(serial)
                if devices
                    .iter()
                    .filter(|d| matches!(d.device_type, SdrType::RtlSdr) && d.serial.as_deref() == Some(serial))
                    .count()
                    > 1 =>
            {
                unavailable(&radio_id, "Another radio has the same serial. Give the radios serials of their own first.")
            }
            Some(serial) => {
                let _one = ONE_AT_A_TIME.get_or_init(|| tokio::sync::Mutex::new(())).lock().await;
                check_rtl(&radio_id, serial).await
            }
        }
    };
    remember(&check);
    Ok(axum::Json(check))
}

/// In-place radix-2 FFT; `re.len()` must be a power of two.
fn fft(re: &mut [f32], im: &mut [f32]) {
    let n = re.len();
    let mut j = 0;
    for i in 1..n {
        let mut bit = n >> 1;
        while j & bit != 0 {
            j ^= bit;
            bit >>= 1;
        }
        j |= bit;
        if i < j {
            re.swap(i, j);
            im.swap(i, j);
        }
    }
    let mut len = 2;
    while len <= n {
        let ang = -2.0 * std::f32::consts::PI / len as f32;
        for start in (0..n).step_by(len) {
            for k in 0..len / 2 {
                let (s, c) = (ang * k as f32).sin_cos();
                let a = start + k;
                let b = a + len / 2;
                let tr = re[b] * c - im[b] * s;
                let ti = re[b] * s + im[b] * c;
                re[b] = re[a] - tr;
                im[b] = im[a] - ti;
                re[a] += tr;
                im[a] += ti;
            }
        }
        len <<= 1;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A small deterministic noise source.
    struct Lcg(u64);
    impl Lcg {
        fn gauss(&mut self) -> f32 {
            let mut s = 0.0;
            for _ in 0..12 {
                self.0 = self
                    .0
                    .wrapping_mul(6364136223846793005)
                    .wrapping_add(1442695040888963407);
                s += (self.0 >> 40) as f32 / (1u64 << 24) as f32;
            }
            s - 6.0
        }
    }

    fn to_u8(i: f32, q: f32) -> [u8; 2] {
        let c = |v: f32| (v * 127.5 + 127.5).round().clamp(0.0, 255.0) as u8;
        [c(i), c(q)]
    }

    fn make(n: usize, mut sample: impl FnMut(usize, &mut Lcg) -> (f32, f32)) -> Vec<u8> {
        let mut rng = Lcg(7);
        let mut out = Vec::with_capacity(n * 2);
        for t in 0..n {
            let (i, q) = sample(t, &mut rng);
            out.extend_from_slice(&to_u8(i, q));
        }
        out
    }

    const N: usize = 240_000;

    #[test]
    fn xng_numbers_use_the_same_rule() {
        let mut s = crate::sdr_diagnostics::SignalHealth {
            noise_floor_dbfs: -60.0,
            peak_dbfs: -40.0,
            signal_margin_db: 20.0,
            wide_signals: 0,
            bursts_per_s: 0.5,
            clipped_percent: 0.0,
            seconds: 10,
            updated_at: None,
        };
        let c = from_xng("r1", 131_550_000, &s);
        assert_eq!(c.status, "quiet");
        assert_eq!(c.bands[0].center_mhz, 131.55);
        s.bursts_per_s = 12.0;
        assert_eq!(from_xng("r1", 131_550_000, &s).status, "heard");
    }

    #[test]
    fn bare_noise_is_quiet() {
        let iq = make(N, |_, r| (0.03 * r.gauss(), 0.03 * r.gauss()));
        let b = analyze("FM broadcast", 98.0, &iq, RATE);
        assert!(!b.heard, "{b:?}");
        assert_eq!(b.wide_signals, 0);
    }

    #[test]
    fn a_spur_is_not_a_signal() {
        let iq = make(N, |t, r| {
            let ph = 2.0 * std::f32::consts::PI * 300_000.0 * t as f32 / RATE as f32;
            (
                0.03 * r.gauss() + 0.3 * ph.cos(),
                0.03 * r.gauss() + 0.3 * ph.sin(),
            )
        });
        let b = analyze("FM broadcast", 98.0, &iq, RATE);
        assert!(b.signal_margin_db > 20.0, "{b:?}");
        assert!(!b.heard, "{b:?}");
    }

    #[test]
    fn an_fm_station_is_heard() {
        // A carrier swinging +-75 kHz around +400 kHz.
        let mut phase = 0f32;
        let iq = make(N, |t, r| {
            let dev =
                75_000.0 * (2.0 * std::f32::consts::PI * 1_000.0 * t as f32 / RATE as f32).sin();
            phase += 2.0 * std::f32::consts::PI * (400_000.0 + dev) / RATE as f32;
            (
                0.03 * r.gauss() + 0.3 * phase.cos(),
                0.03 * r.gauss() + 0.3 * phase.sin(),
            )
        });
        let b = analyze("FM broadcast", 98.0, &iq, RATE);
        assert!(b.wide_signals >= 1, "{b:?}");
        assert!(b.heard);
    }

    #[test]
    fn bursts_are_heard() {
        // 120 us pulses of wideband power every 10 ms, like ADS-B replies.
        let iq = make(N, |t, r| {
            let on = t % 24_000 < 288;
            let a = if on { 0.4 } else { 0.03 };
            (a * r.gauss(), a * r.gauss())
        });
        let b = analyze("ADS-B", 1090.0, &iq, RATE);
        assert!(b.bursts_per_s > 50.0, "{b:?}");
        assert!(b.heard);
    }
}
