//! The host's USB buses and which radios sit on each, for the setup wizard.
//!
//! `GET /api/v1/hardware/usb/buses` lists every root hub under
//! `/sys/bus/usb/devices/usbN`: its speed, the host controller behind it, and
//! the SDRs plugged in below it (hubs included). Radios on one bus share its
//! bandwidth, so the wizard adds up what each radio streams and warns when a
//! bus would carry more than it moves in practice (`budget_mbps`).
//!
//! An xHCI controller shows up as two buses, a USB 2.0 one and a USB 3 one,
//! with the same `controller`. SDRs are USB 2.0 devices, so they always sit on
//! the 2.0 half: plugging one into a blue port doesn't give it more room.

use axum::extract::State;
use axum::Json;
use serde::Serialize;
use std::path::Path;

use crate::domain::SdrDevice;
use crate::error::AppError;
use crate::ports::HardwarePort;
use crate::AppState;

/// What one USB 2.0 bus moves in practice (MB/s), as the control app's
/// `USB2_BUDGET_MBPS`.
pub const USB2_BUDGET_MBPS: f64 = 35.0;

#[derive(Debug, Serialize, Clone, PartialEq)]
pub struct UsbBus {
    pub bus: u16,
    /// Root hub speed in Mbit/s: 12 (1.1), 480 (2.0), 5000+ (3.x).
    pub speed_mbps: u32,
    /// "1.1", "2.0", "3.0", "3.1", "3.2"
    pub version: String,
    /// The host controller's sysfs name (`0000:01:00.0`, `fd500000.pcie`).
    /// Buses with the same controller are two halves of one xHCI.
    pub controller: String,
    /// "xHCI Host Controller", "DWC OTG Controller", ...
    pub controller_name: String,
    /// Ports on the root hub.
    pub ports: u32,
    /// What the bus moves in practice (MB/s).
    pub budget_mbps: f64,
    /// SDRs below this bus (radio ids as `GET /hardware/sdr` lists them).
    pub radios: Vec<String>,
}

#[derive(Debug, Serialize)]
pub struct UsbBusesResponse {
    pub buses: Vec<UsbBus>,
}

fn read(dir: &Path, name: &str) -> Option<String> {
    std::fs::read_to_string(dir.join(name))
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

fn version_for(speed: u32) -> &'static str {
    match speed {
        0..=12 => "1.1",
        13..=480 => "2.0",
        481..=5000 => "3.0",
        5001..=10000 => "3.1",
        _ => "3.2",
    }
}

/// Practical throughput of a bus at `speed` Mbit/s, in MB/s.
pub fn budget_for(speed: u32) -> f64 {
    match speed {
        0..=12 => 1.0,
        13..=480 => USB2_BUDGET_MBPS,
        // About 70% of the line rate after 8b/10b coding and protocol.
        s => (s as f64 / 8.0 * 0.56).round(),
    }
}

/// The bus a radio is on: its USB port (`1-1.4`), else its id
/// (`rtl_sdr-...-bus001-dev005`).
pub fn radio_bus(d: &SdrDevice) -> Option<u16> {
    radio_bus_of(&d.id, d.usb_port.as_deref())
}

/// [`radio_bus`] from a radio's id and USB port.
pub fn radio_bus_of(id: &str, usb_port: Option<&str>) -> Option<u16> {
    if let Some(port) = usb_port {
        if let Some(bus) = port.split('-').next().and_then(|b| b.parse().ok()) {
            return Some(bus);
        }
    }
    let (before_dev, _) = id.rsplit_once("-dev")?;
    let (_, bus) = before_dev.rsplit_once("-bus")?;
    bus.parse().ok()
}

/// Root hubs under `root` (normally `/sys/bus/usb/devices`), by bus number.
pub fn read_buses(root: &Path) -> Vec<UsbBus> {
    let Ok(entries) = std::fs::read_dir(root) else {
        return Vec::new();
    };
    let mut buses: Vec<UsbBus> = entries
        .flatten()
        .filter_map(|e| {
            let name = e.file_name().to_string_lossy().to_string();
            let n: u16 = name.strip_prefix("usb")?.parse().ok()?;
            let dir = e.path();
            let bus = read(&dir, "busnum")
                .and_then(|b| b.parse().ok())
                .unwrap_or(n);
            let speed = read(&dir, "speed")
                .and_then(|s| s.parse::<f64>().ok())
                .map(|s| s as u32)
                .unwrap_or(480);
            // usbN links to .../<controller>/usbN.
            let controller = std::fs::canonicalize(&dir)
                .ok()
                .and_then(|p| {
                    p.parent()
                        .and_then(|c| c.file_name())
                        .map(|c| c.to_string_lossy().to_string())
                })
                .unwrap_or_default();
            Some(UsbBus {
                bus,
                speed_mbps: speed,
                version: version_for(speed).to_string(),
                controller,
                controller_name: read(&dir, "product")
                    .unwrap_or_else(|| "USB host controller".into()),
                ports: read(&dir, "maxchild")
                    .and_then(|p| p.parse().ok())
                    .unwrap_or(0),
                budget_mbps: budget_for(speed),
                radios: Vec::new(),
            })
        })
        .collect();
    buses.sort_by_key(|b| b.bus);
    buses
}

/// Put each radio on its bus. Radios whose bus isn't listed (no sysfs in a
/// dev container) get a bus of their own so they still show.
pub fn place_radios(buses: &mut Vec<UsbBus>, devices: &[SdrDevice]) {
    for d in devices {
        let Some(n) = radio_bus(d) else { continue };
        match buses.iter_mut().find(|b| b.bus == n) {
            Some(b) => b.radios.push(d.id.clone()),
            None => buses.push(UsbBus {
                bus: n,
                speed_mbps: 480,
                version: "2.0".into(),
                controller: String::new(),
                controller_name: "USB host controller".into(),
                ports: 0,
                budget_mbps: USB2_BUDGET_MBPS,
                radios: vec![d.id.clone()],
            }),
        }
    }
    buses.sort_by_key(|b| b.bus);
}

/// GET /api/v1/hardware/usb/buses
pub async fn get_buses(State(state): State<AppState>) -> Result<Json<UsbBusesResponse>, AppError> {
    let devices = state.hardware.list_sdr_devices().unwrap_or_default();
    let mut buses = read_buses(Path::new("/sys/bus/usb/devices"));
    place_radios(&mut buses, &devices);
    Ok(Json(UsbBusesResponse { buses }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::SdrType;

    fn device(id: &str, port: Option<&str>) -> SdrDevice {
        SdrDevice {
            id: id.into(),
            name: "RTL-SDR".into(),
            device_type: SdrType::RtlSdr,
            vendor_id: 0x0bda,
            product_id: 0x2838,
            serial: None,
            status: "available".into(),
            assigned_to: None,
            configured_name: None,
            configured_serial: None,
            usb_port: port.map(str::to_string),
            model: None,
        }
    }

    fn write(dir: &Path, name: &str, value: &str) {
        std::fs::write(dir.join(name), value).unwrap();
    }

    #[test]
    fn reads_root_hubs_and_their_controllers() {
        let tmp = std::env::temp_dir().join(format!("usb-buses-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        let ctrl = tmp.join("pci/0000:01:00.0");
        let root = tmp.join("devices");
        std::fs::create_dir_all(&root).unwrap();
        for (n, speed, product) in [
            (1, "480", "xHCI Host Controller"),
            (2, "5000", "xHCI Host Controller"),
        ] {
            let hub = ctrl.join(format!("usb{n}"));
            std::fs::create_dir_all(&hub).unwrap();
            write(&hub, "busnum", &n.to_string());
            write(&hub, "speed", speed);
            write(&hub, "product", product);
            write(&hub, "maxchild", "4");
            #[cfg(unix)]
            std::os::unix::fs::symlink(&hub, root.join(format!("usb{n}"))).unwrap();
        }
        // Not a root hub.
        std::fs::create_dir_all(root.join("1-1.4")).unwrap();

        let mut buses = read_buses(&root);
        assert_eq!(buses.len(), 2);
        assert_eq!(buses[0].bus, 1);
        assert_eq!(buses[0].version, "2.0");
        assert_eq!(buses[0].budget_mbps, USB2_BUDGET_MBPS);
        assert_eq!(buses[0].ports, 4);
        assert_eq!(buses[1].version, "3.0");
        assert_eq!(buses[0].controller, "0000:01:00.0");
        assert_eq!(buses[0].controller, buses[1].controller);

        place_radios(
            &mut buses,
            &[
                device("rtl_sdr-0bda-2838-bus001-dev005", Some("1-1.4")),
                device("rtl_sdr-0bda-2838-bus003-dev002", None),
            ],
        );
        assert_eq!(
            buses[0].radios,
            vec!["rtl_sdr-0bda-2838-bus001-dev005".to_string()]
        );
        // Bus 3 isn't in sysfs: listed anyway as USB 2.0.
        assert_eq!(buses.len(), 3);
        assert_eq!(buses[2].bus, 3);
        assert_eq!(buses[2].radios.len(), 1);
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn radio_bus_prefers_the_port() {
        assert_eq!(radio_bus(&device("x-bus002-dev009", Some("4-1"))), Some(4));
        assert_eq!(radio_bus(&device("x-bus002-dev009", None)), Some(2));
        assert_eq!(radio_bus(&device("airspy-abc", None)), None);
    }

    #[test]
    fn budgets() {
        assert_eq!(budget_for(12), 1.0);
        assert_eq!(budget_for(480), 35.0);
        assert_eq!(budget_for(5000), 350.0);
    }
}
