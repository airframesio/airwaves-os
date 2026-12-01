//! Tell an Airspy R2 from an Airspy Mini by asking the radio.
//!
//! Both have USB id 1d50:60a1 and the same USB strings, but their firmware
//! answers `AIRSPY_GET_SAMPLERATES` (vendor request 25, as libairspy's
//! `airspy_get_samplerates`) with different rates: 10 and 2.5 MS/s on an R2,
//! 6 and 3 MS/s on a Mini. The request is a control transfer to the device,
//! which usbfs allows without claiming an interface, so it works while xng
//! streams from the radio and leaves that stream alone.
//!
//! Answers are kept per USB address (bus + device number), which changes
//! whenever the radio is plugged in again, so each radio is asked once.

use std::collections::HashMap;
use std::sync::{Mutex, OnceLock};

use crate::sdr_models::{self, SdrModel};

pub const AIRSPY_VID: u16 = 0x1d50;
pub const AIRSPY_PID: u16 = 0x60a1;

const AIRSPY_GET_SAMPLERATES: u8 = 25;
/// Device to host, vendor request, to the device.
const REQUEST_TYPE_IN_VENDOR_DEVICE: u8 = 0xc0;
const TIMEOUT_MS: u32 = 500;

/// Model id (or no answer) by USB bus and device number.
type Answers = Mutex<HashMap<(u8, u8), Option<&'static str>>>;

fn answers() -> &'static Answers {
    static ANSWERS: OnceLock<Answers> = OnceLock::new();
    ANSWERS.get_or_init(|| Mutex::new(HashMap::new()))
}

/// The catalog model an Airspy at `bus`/`address` says it is, by its sample
/// rates. None when it can't be asked or the answer fits no model.
pub fn model_for(bus: u8, address: u8) -> Option<&'static SdrModel> {
    let key = (bus, address);
    if let Some(known) = answers().lock().ok()?.get(&key) {
        return known.and_then(sdr_models::by_id);
    }
    let path = format!("/dev/bus/usb/{bus:03}/{address:03}");
    let found = read_rates(&path).ok().and_then(|rates| {
        let model = model_for_rates(&sdr_models::alternatives(AIRSPY_VID, AIRSPY_PID), &rates);
        match model {
            Some(m) => tracing::info!("Airspy at {path} runs at {rates:?} S/s: {}", m.name),
            None => tracing::warn!("Airspy at {path} runs at {rates:?} S/s: no catalog model fits"),
        }
        model
    });
    if let Ok(mut map) = answers().lock() {
        // Device numbers only grow until reboot; drop old ones now and then.
        if map.len() > 64 {
            map.clear();
        }
        map.insert(key, found.map(|m| m.id.as_str()));
    }
    found
}

/// The model among `models` whose fixed rates hold the radio's top rate.
pub fn model_for_rates(models: &[&'static SdrModel], rates: &[u32]) -> Option<&'static SdrModel> {
    let top = *rates.iter().max()? as f64 / 1e6;
    models
        .iter()
        .copied()
        .find(|m| m.rates_msps.iter().any(|r| (r - top).abs() < 0.05))
}

/// Mirrors `struct usbdevfs_ctrltransfer` (linux/usbdevice_fs.h).
#[repr(C)]
struct CtrlTransfer {
    request_type: u8,
    request: u8,
    value: u16,
    index: u16,
    length: u16,
    timeout: u32,
    data: *mut libc::c_void,
}

/// _IOWR('U', 0, struct usbdevfs_ctrltransfer); its size differs between
/// 32- and 64-bit boards.
const USBDEVFS_CONTROL: u64 =
    (3u64 << 30) | ((std::mem::size_of::<CtrlTransfer>() as u64) << 16) | ((b'U' as u64) << 8);

fn control_in(f: &std::fs::File, index: u16, buf: &mut [u8]) -> std::io::Result<usize> {
    use std::os::fd::AsRawFd;
    let mut xfer = CtrlTransfer {
        request_type: REQUEST_TYPE_IN_VENDOR_DEVICE,
        request: AIRSPY_GET_SAMPLERATES,
        value: 0,
        index,
        length: buf.len() as u16,
        timeout: TIMEOUT_MS,
        data: buf.as_mut_ptr().cast(),
    };
    // SAFETY: `xfer` points at `buf`, which outlives the call and is
    // `length` bytes long; the kernel writes at most that many.
    let rc = unsafe {
        libc::ioctl(
            f.as_raw_fd(),
            USBDEVFS_CONTROL as _,
            &mut xfer as *mut CtrlTransfer,
        )
    };
    if rc < 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(rc as usize)
}

/// The sample rates (S/s) the radio's firmware lists: first the count, then
/// the list, as libairspy asks.
fn read_rates(path: &str) -> std::io::Result<Vec<u32>> {
    let f = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(path)?;
    let mut count = [0u8; 4];
    if control_in(&f, 0, &mut count)? < 4 {
        return Err(std::io::Error::other("short answer"));
    }
    let n = u32::from_le_bytes(count).min(16) as usize;
    if n == 0 {
        return Err(std::io::Error::other("no rates"));
    }
    let mut list = vec![0u8; n * 4];
    let got = control_in(&f, n as u16, &mut list)?;
    Ok(list[..got - got % 4]
        .chunks_exact(4)
        .map(|c| u32::from_le_bytes([c[0], c[1], c[2], c[3]]))
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rates_tell_r2_from_mini() {
        let models = sdr_models::alternatives(AIRSPY_VID, AIRSPY_PID);
        assert_eq!(
            model_for_rates(&models, &[10_000_000, 2_500_000])
                .unwrap()
                .id,
            "airspy-r2"
        );
        assert_eq!(
            model_for_rates(&models, &[6_000_000, 3_000_000])
                .unwrap()
                .id,
            "airspy-mini"
        );
        assert!(model_for_rates(&models, &[]).is_none());
        assert!(model_for_rates(&models, &[20_000_000]).is_none());
    }

    #[test]
    fn ioctl_number_matches_the_kernel() {
        #[cfg(target_pointer_width = "64")]
        assert_eq!(USBDEVFS_CONTROL, 0xc018_5500);
        #[cfg(target_pointer_width = "32")]
        assert_eq!(USBDEVFS_CONTROL, 0xc010_5500);
    }
}
