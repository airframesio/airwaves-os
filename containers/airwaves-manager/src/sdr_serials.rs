//! Write new serial numbers to RTL-SDR dongles (their EEPROM), so identical
//! radios can be told apart and apps find the same radio after a reboot.
//!
//! `POST /api/v1/hardware/sdr/serials` with `{ serials: [{device_id, serial}],
//! dry_run }`. For each radio whose serial changes:
//!
//! 1. Apps that use an RTL-SDR (or the whole USB bus, like xng) are stopped.
//! 2. The other RTL-SDRs are set aside (`authorized` = 0 in sysfs), so the
//!    target is librtlsdr's only device (index 0) even when every dongle
//!    still says `00000001`. `rtl_eeprom -d 0` must then report one device
//!    with the target's current serial before anything is written.
//! 3. `rtl_eeprom -d 0 -s <serial>` writes it; the others come back.
//! 4. A USB reset re-enumerates the dongle so the kernel reads the new
//!    serial. When it doesn't show up, the radio needs a replug (or reboot).
//!
//! Then app settings that named the old serial or device id are rewritten
//! (`serial=` values, bare serial fields, `XNG_MODES`/`XNG_CHANNELS` keys,
//! the recorded device ids), names given on the Radios page follow the radio,
//! and the apps that were running are recreated.

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::Mutex as StdMutex;
use std::time::Duration;

use axum::extract::State;
use axum::Json;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::domain::{AirwavesConfig, SdrDevice, SdrType};
use crate::error::AppError;
use crate::ports::{ConfigPort, DockerPort, HardwarePort};
use crate::AppState;

pub const MAX_SERIAL_LEN: usize = 16;

/// Env keys whose value is a list of `<serial|id>=...` items.
const KEYED_LIST_KEYS: &[&str] = &[crate::xng::MODES_KEY, crate::xng::CHANNELS_KEY];

static WRITING: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// Serials "written" while SIMULATE_HARDWARE is on, by device id.
static SIMULATED: StdMutex<Option<HashMap<String, String>>> = StdMutex::new(None);

fn simulating() -> bool {
    std::env::var("SIMULATE_HARDWARE")
        .map(|v| v == "true" || v == "1")
        .unwrap_or(false)
}

pub fn apply_simulated_serials(devices: &mut [SdrDevice]) {
    let guard = SIMULATED.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(map) = guard.as_ref() {
        for d in devices {
            if let Some(s) = map.get(&d.id) {
                d.serial = Some(s.clone());
            }
        }
    }
}

#[derive(Debug, Deserialize)]
pub struct SerialAssignment {
    pub device_id: String,
    pub serial: String,
}

#[derive(Debug, Deserialize)]
pub struct WriteSerialsRequest {
    pub serials: Vec<SerialAssignment>,
    #[serde(default)]
    pub dry_run: bool,
}

#[derive(Debug, Serialize, Clone)]
pub struct AppRef {
    pub id: String,
    pub name: String,
}

#[derive(Debug, Serialize, Clone)]
pub struct SerialResult {
    pub device_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub usb_port: Option<String>,
    pub old_serial: Option<String>,
    pub serial: String,
    /// `unchanged`, `planned` (dry run), `written`, `replug` (written; the
    /// radio shows the new serial after a replug or reboot) or `failed`.
    pub status: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
    /// The radio's id after the change, when it re-enumerated.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub new_device_id: Option<String>,
}

#[derive(Debug, Serialize)]
pub struct WriteSerialsResponse {
    pub dry_run: bool,
    pub results: Vec<SerialResult>,
    /// Apps stopped while writing (dry run: the ones that would be).
    pub apps_stopped: Vec<AppRef>,
    /// Apps started again afterwards.
    pub apps_restarted: Vec<String>,
    pub warnings: Vec<String>,
}

/// A serial the dongle can store and every app can name: letters, digits,
/// `-` and `_`, at most 16 characters.
pub fn check_serial(raw: &str) -> Result<String, String> {
    let s = raw.trim();
    if s.is_empty() {
        return Err("Serials can't be empty.".into());
    }
    if s.len() > MAX_SERIAL_LEN {
        return Err(format!("'{s}' is longer than {MAX_SERIAL_LEN} characters."));
    }
    if !s
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
    {
        return Err(format!("'{s}' may only use letters, digits, - and _."));
    }
    Ok(s.to_string())
}

/// Planned changes: (device, new serial). Rejects unknown or non-RTL radios
/// and serials that would be shared by two radios afterwards.
pub fn plan<'a>(
    devices: &'a [SdrDevice],
    request: &[SerialAssignment],
) -> Result<Vec<(&'a SdrDevice, String)>, AppError> {
    let mut chosen: HashMap<&str, String> = HashMap::new();
    let mut problems = Vec::new();
    for a in request {
        let Some(d) = devices.iter().find(|d| d.id == a.device_id) else {
            problems.push(format!("Radio {} isn't connected any more.", a.device_id));
            continue;
        };
        if !matches!(d.device_type, SdrType::RtlSdr) {
            problems.push(format!(
                "{} isn't an RTL-SDR; only RTL-SDR serials can be written.",
                d.name
            ));
            continue;
        }
        match check_serial(&a.serial) {
            Ok(s) => {
                chosen.insert(d.id.as_str(), s);
            }
            Err(e) => problems.push(e),
        }
    }

    // Serials every radio will have afterwards.
    let mut owners: HashMap<String, Vec<&str>> = HashMap::new();
    for d in devices {
        let s = chosen
            .get(d.id.as_str())
            .cloned()
            .or_else(|| d.serial.clone())
            .unwrap_or_default();
        if !s.trim().is_empty() {
            owners
                .entry(crate::sdr::serial_key(&s))
                .or_default()
                .push(d.id.as_str());
        }
    }
    let mut dupes: Vec<String> = Vec::new();
    for (id, s) in &chosen {
        let n = owners
            .get(&crate::sdr::serial_key(s))
            .map(Vec::len)
            .unwrap_or(0);
        if n > 1 && !dupes.contains(s) {
            let others_kept = owners[&crate::sdr::serial_key(s)]
                .iter()
                .any(|o| o != id && !chosen.contains_key(o));
            dupes.push(s.clone());
            problems.push(if others_kept {
                format!("{s} is already the serial of another radio.")
            } else {
                format!("{s} is given to more than one radio.")
            });
        }
    }
    if !problems.is_empty() {
        return Err(AppError::BadRequest(problems.join(" ")));
    }

    let mut out: Vec<(&SdrDevice, String)> = devices
        .iter()
        .filter_map(|d| chosen.get(d.id.as_str()).map(|s| (d, s.clone())))
        .collect();
    out.sort_by_key(|(d, _)| port_order(d));
    Ok(out)
}

/// Sort key for a USB port path: `1-1.10` after `1-1.9`.
pub fn port_order(d: &SdrDevice) -> Vec<u32> {
    d.usb_port
        .as_deref()
        .unwrap_or("")
        .split(['-', '.'])
        .map(|p| p.parse().unwrap_or(u32::MAX))
        .collect()
}

/// How a radio's old identity maps to its new one, for rewriting settings.
#[derive(Debug, Clone)]
pub struct Change {
    pub old_id: String,
    pub old_serial: Option<String>,
    /// No other radio had the old serial, so a bare serial means this one.
    pub serial_unique: bool,
    /// None when the radio hasn't re-enumerated yet (needs a replug).
    pub new_id: Option<String>,
    pub new_serial: String,
}

fn same_serial(a: &str, b: &str) -> bool {
    crate::sdr::serial_key(a) == crate::sdr::serial_key(b)
}

/// Rewrite `<key>=...` items of `XNG_MODES`/`XNG_CHANNELS`, keeping the
/// separators as they were.
fn rewrite_keyed_list(value: &str, c: &Change) -> String {
    let mut out = String::new();
    let mut item = String::new();
    let flush = |item: &mut String, out: &mut String| {
        if let Some((k, rest)) = item.split_once('=') {
            let lead = &k[..k.len() - k.trim_start().len()];
            let trail = &k[k.trim_end().len()..];
            let key = k.trim();
            let new_key = if key == c.old_id {
                c.new_id.clone().unwrap_or_else(|| c.new_serial.clone())
            } else if c.serial_unique
                && c.old_serial.as_deref().is_some_and(|o| same_serial(o, key))
            {
                c.new_serial.clone()
            } else {
                key.to_string()
            };
            out.push_str(&format!("{lead}{new_key}{trail}={rest}"));
        } else {
            out.push_str(item);
        }
        item.clear();
    };
    for ch in value.chars() {
        if ch == ',' || ch == '\n' {
            flush(&mut item, &mut out);
            out.push(ch);
        } else {
            item.push(ch);
        }
    }
    flush(&mut item, &mut out);
    out
}

/// Replace `serial=<old>` inside a `driver=rtlsdr,serial=...` value.
fn rewrite_serial_part(value: &str, old: &str, new: &str) -> Option<String> {
    let mut changed = false;
    let parts: Vec<String> = value
        .split(',')
        .map(|part| match part.split_once('=') {
            Some((k, v)) if k.trim().eq_ignore_ascii_case("serial") && same_serial(v, old) => {
                changed = true;
                format!("{k}={new}")
            }
            _ => part.to_string(),
        })
        .collect();
    changed.then(|| parts.join(","))
}

/// Point an app's settings at the radio's new serial and id. Returns
/// whether anything changed, plus fields that named the old serial but
/// can't be tied to this radio (several radios shared it).
pub fn rewrite_env(env: &mut HashMap<String, String>, c: &Change) -> (bool, Vec<String>) {
    let mut changed = false;
    let mut unclear = Vec::new();
    // Decide from the settings as they were (the id keys change below).
    let original = env.clone();
    let mut keys: Vec<&String> = original.keys().collect();
    keys.sort();
    for key in keys {
        let key = key.clone();
        let value = original[&key].clone();
        if crate::sdr::is_sdr_id_env_key(&key) {
            if value.trim() == c.old_id {
                match &c.new_id {
                    Some(id) => {
                        env.insert(key, id.clone());
                    }
                    None => {
                        env.remove(&key);
                    }
                }
                changed = true;
            }
            continue;
        }
        if KEYED_LIST_KEYS.contains(&key.as_str()) {
            let next = rewrite_keyed_list(&value, c);
            if next != value {
                env.insert(key, next);
                changed = true;
            } else if !c.serial_unique
                && c.old_serial.as_deref().is_some_and(|o| {
                    value
                        .split([',', '\n'])
                        .filter_map(|i| i.split_once('='))
                        .any(|(k, _)| same_serial(k, o))
                })
            {
                unclear.push(key);
            }
            continue;
        }
        let Some(old) = c.old_serial.as_deref() else {
            continue;
        };
        // Is this field about this radio?
        let recorded_id = original
            .get(&crate::sdr::sdr_id_env_key(&key))
            .map(|v| v.trim());
        let ours = match recorded_id {
            Some(id) => id == c.old_id || c.new_id.as_deref() == Some(id),
            None => c.serial_unique,
        };
        let next = rewrite_serial_part(&value, old, &c.new_serial).or_else(|| {
            (crate::sdr::key_allows_bare_serial(&key) && same_serial(&value, old))
                .then(|| c.new_serial.clone())
        });
        let Some(next) = next else {
            continue;
        };
        if ours {
            env.insert(key, next);
            changed = true;
        } else if recorded_id.is_none() {
            unclear.push(key);
        }
    }
    (changed, unclear)
}

// ---------- sysfs / USB ----------

fn sysfs(port: &str) -> PathBuf {
    PathBuf::from("/sys/bus/usb/devices").join(port)
}

fn set_authorized(port: &str, on: bool) -> std::io::Result<()> {
    std::fs::write(sysfs(port).join("authorized"), if on { "1" } else { "0" })
}

fn read_serial(port: &str) -> Option<String> {
    std::fs::read_to_string(sysfs(port).join("serial"))
        .ok()
        .map(|s| s.trim().to_string())
}

fn devnode(port: &str) -> Option<String> {
    let read = |f: &str| -> Option<u16> {
        std::fs::read_to_string(sysfs(port).join(f))
            .ok()?
            .trim()
            .parse()
            .ok()
    };
    Some(format!(
        "/dev/bus/usb/{:03}/{:03}",
        read("busnum")?,
        read("devnum")?
    ))
}

/// USBDEVFS_RESET: the kernel sees the changed serial string and
/// re-enumerates the device.
fn usb_reset(path: &str) -> std::io::Result<()> {
    use std::os::fd::AsRawFd;
    const USBDEVFS_RESET: u64 = 0x5514; // _IO('U', 20)
    let f = std::fs::OpenOptions::new().write(true).open(path)?;
    // SAFETY: plain ioctl on an open usbfs node; no argument is read.
    let rc = unsafe { libc::ioctl(f.as_raw_fd(), USBDEVFS_RESET as _, 0) };
    if rc < 0 {
        let e = std::io::Error::last_os_error();
        // ENODEV means it already went away to re-enumerate.
        if e.raw_os_error() != Some(libc::ENODEV) {
            return Err(e);
        }
    }
    Ok(())
}

async fn rtl_eeprom(args: &[&str], answer_yes: bool) -> Result<String, String> {
    use tokio::io::AsyncWriteExt;
    let mut cmd = tokio::process::Command::new("rtl_eeprom");
    cmd.args(args)
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true);
    let mut child = cmd
        .spawn()
        .map_err(|e| format!("couldn't run rtl_eeprom: {e}"))?;
    if let Some(mut stdin) = child.stdin.take() {
        let _ = stdin
            .write_all(if answer_yes { b"y\n" } else { b"n\n" })
            .await;
    }
    let out = tokio::time::timeout(Duration::from_secs(30), child.wait_with_output())
        .await
        .map_err(|_| "rtl_eeprom took too long".to_string())?
        .map_err(|e| format!("rtl_eeprom failed: {e}"))?;
    Ok(format!(
        "{}{}",
        String::from_utf8_lossy(&out.stderr),
        String::from_utf8_lossy(&out.stdout)
    ))
}

/// `Found N device(s)` and `Serial number:  X` from rtl_eeprom's dump.
pub fn parse_eeprom_dump(out: &str) -> (Option<usize>, Option<String>) {
    let count = out.lines().find_map(|l| {
        l.trim()
            .strip_prefix("Found ")?
            .split_whitespace()
            .next()?
            .parse()
            .ok()
    });
    // The current configuration comes before any "New configuration".
    let current = out.split("New configuration").next().unwrap_or(out);
    let serial = current.lines().find_map(|l| {
        l.trim()
            .strip_prefix("Serial number:")
            .map(|s| s.trim().to_string())
    });
    (count, serial)
}

/// Write one radio. `others` are the ports of every other RTL-SDR.
async fn write_one(target: &SdrDevice, serial: &str, others: &[String]) -> Result<bool, String> {
    let port = target
        .usb_port
        .clone()
        .ok_or("couldn't find its USB port")?;

    let mut set_aside = Vec::new();
    let mut result: Result<(), String> = Ok(());
    for p in others {
        match set_authorized(p, false) {
            Ok(()) => set_aside.push(p.clone()),
            Err(e) => {
                result = Err(format!("couldn't set the other radios aside ({p}: {e})"));
                break;
            }
        }
    }
    if result.is_ok() {
        tokio::time::sleep(Duration::from_millis(400)).await;
        result = async {
            let dump = rtl_eeprom(&["-d", "0"], false).await?;
            let (count, current) = parse_eeprom_dump(&dump);
            if count != Some(1) {
                return Err(format!(
                    "expected to see only this radio but rtl_eeprom found {}",
                    count
                        .map(|c| c.to_string())
                        .unwrap_or_else(|| "none".into())
                ));
            }
            if let (Some(cur), Some(expected)) = (current.as_deref(), target.serial.as_deref()) {
                if !same_serial(cur, expected) {
                    return Err(format!(
                        "rtl_eeprom saw serial {cur}, expected {expected}; nothing written"
                    ));
                }
            }
            let out = rtl_eeprom(&["-d", "0", "-s", serial], true).await?;
            if !out.contains("successfully written") {
                let last = out
                    .lines()
                    .rev()
                    .find(|l| !l.trim().is_empty())
                    .unwrap_or("no output");
                return Err(format!("rtl_eeprom didn't write: {}", last.trim()));
            }
            Ok(())
        }
        .await;
    }
    for p in &set_aside {
        if let Err(e) = set_authorized(p, true) {
            tracing::warn!("serials: couldn't bring back USB {p}: {e}");
        }
    }
    result?;

    // Re-enumerate so the kernel (and the apps) see the new serial.
    if let Some(node) = devnode(&port) {
        if let Err(e) = usb_reset(&node) {
            tracing::info!("serials: USB reset of {port} failed: {e}");
        }
    }
    for _ in 0..20 {
        tokio::time::sleep(Duration::from_millis(400)).await;
        if read_serial(&port).is_some_and(|s| same_serial(&s, serial)) {
            return Ok(true);
        }
    }
    Ok(false)
}

// ---------- apps ----------

fn app_name(id: &str, catalog: &[crate::domain::CatalogApp]) -> String {
    catalog
        .iter()
        .find(|a| a.id == id)
        .map(|a| a.name.clone())
        .unwrap_or_else(|| id.to_string())
}

/// Recorded apps that hold an RTL-SDR, or the whole USB bus.
fn rtl_apps(config: &AirwavesConfig, devices: &[SdrDevice]) -> Vec<String> {
    let rtl: Vec<&SdrDevice> = devices
        .iter()
        .filter(|d| matches!(d.device_type, SdrType::RtlSdr))
        .collect();
    let mut ids: Vec<String> = crate::sdr::assignments_from_config(config)
        .into_iter()
        .filter(|r| {
            rtl.iter().any(|d| {
                r.device_id.as_deref() == Some(d.id.as_str())
                    || match (r.serial.as_deref(), d.serial.as_deref()) {
                        (Some(a), Some(b)) => same_serial(a, b),
                        _ => false,
                    }
            })
        })
        .filter_map(|r| r.app_id)
        .collect();
    for id in crate::handlers::apps::recorded_app_ids(config) {
        let env = crate::handlers::apps::recorded_app_env(config, &id);
        if crate::sdr::requires_full_usb_bus_access(&env) {
            ids.push(id);
        }
    }
    let mut seen = HashSet::new();
    ids.retain(|id| seen.insert(id.clone()));
    ids
}

fn move_device_overrides(hardware: &mut Value, old_id: &str, new_id: Option<&str>) -> bool {
    let Some(map) = hardware
        .get_mut("sdr_devices")
        .and_then(Value::as_object_mut)
    else {
        return false;
    };
    let Some(mut entry) = map.remove(old_id) else {
        return false;
    };
    // The radio now carries its serial itself.
    if let Some(obj) = entry.as_object_mut() {
        obj.remove("serial");
    }
    let empty = entry.as_object().is_some_and(|o| o.is_empty());
    let id = new_id.unwrap_or(old_id);
    if !empty {
        map.insert(id.to_string(), entry);
    }
    true
}

async fn current_devices(
    state: &AppState,
    config: &AirwavesConfig,
) -> Result<Vec<SdrDevice>, AppError> {
    let mut devices = state.hardware.list_sdr_devices()?;
    crate::sdr::annotate_sdr_devices(&mut devices, config);
    Ok(devices)
}

pub async fn run(
    state: &AppState,
    req: WriteSerialsRequest,
) -> Result<WriteSerialsResponse, AppError> {
    let _guard = if req.dry_run {
        None
    } else {
        Some(WRITING.try_lock().map_err(|_| {
            AppError::BadRequest(
                "Serials are being written already; wait for that to finish.".into(),
            )
        })?)
    };
    let config = state.config.read_config().await?;
    let devices = current_devices(state, &config).await?;
    let planned = plan(&devices, &req.serials)?;
    let catalog = crate::handlers::apps::load_catalog().await;

    let mut results: Vec<SerialResult> = Vec::new();
    let mut todo: Vec<(&SdrDevice, String)> = Vec::new();
    for (d, s) in planned {
        if d.serial.as_deref() == Some(s.as_str()) {
            results.push(SerialResult {
                device_id: d.id.clone(),
                usb_port: d.usb_port.clone(),
                old_serial: d.serial.clone(),
                serial: s,
                status: "unchanged",
                message: None,
                new_device_id: None,
            });
        } else {
            todo.push((d, s));
        }
    }

    let containers = state.docker.list_containers().await.unwrap_or_default();
    let running = |id: &str| {
        let name = format!("airwaves-{id}");
        containers
            .iter()
            .any(|c| c.name == name && c.state == "running")
    };
    let to_stop: Vec<AppRef> = if todo.is_empty() {
        Vec::new()
    } else {
        rtl_apps(&config, &devices)
            .into_iter()
            .filter(|id| running(id))
            .map(|id| AppRef {
                name: app_name(&id, &catalog),
                id,
            })
            .collect()
    };

    if req.dry_run {
        for (d, s) in todo {
            results.push(SerialResult {
                device_id: d.id.clone(),
                usb_port: d.usb_port.clone(),
                old_serial: d.serial.clone(),
                serial: s,
                status: "planned",
                message: None,
                new_device_id: None,
            });
        }
        return Ok(WriteSerialsResponse {
            dry_run: true,
            results,
            apps_stopped: to_stop,
            apps_restarted: Vec::new(),
            warnings: Vec::new(),
        });
    }

    let mut warnings = Vec::new();
    let mut changes: Vec<Change> = Vec::new();
    if !todo.is_empty() {
        for app in &to_stop {
            if let Err(e) = state
                .docker
                .stop_container(&format!("airwaves-{}", app.id))
                .await
            {
                warnings.push(format!("Couldn't stop {}: {e}", app.name));
            } else {
                tracing::info!("serials: stopped {} while writing", app.id);
            }
        }
        if !to_stop.is_empty() {
            // Let the decoders let go of their radios.
            tokio::time::sleep(Duration::from_secs(1)).await;
        }

        let rtl_ports: Vec<String> = devices
            .iter()
            .filter(|d| matches!(d.device_type, SdrType::RtlSdr))
            .filter_map(|d| d.usb_port.clone())
            .collect();
        let counts = |s: &str| {
            devices
                .iter()
                .filter(|d| d.serial.as_deref().is_some_and(|x| same_serial(x, s)))
                .count()
        };
        for (d, s) in &todo {
            let outcome = if simulating() {
                let mut g = SIMULATED.lock().unwrap_or_else(|e| e.into_inner());
                g.get_or_insert_with(HashMap::new)
                    .insert(d.id.clone(), s.clone());
                Ok(true)
            } else {
                let others: Vec<String> = rtl_ports
                    .iter()
                    .filter(|p| Some(*p) != d.usb_port.as_ref())
                    .cloned()
                    .collect();
                write_one(d, s, &others).await
            };
            let (status, message) = match &outcome {
                Ok(true) => ("written", None),
                Ok(false) => (
                    "replug",
                    Some("Written. Unplug the radio and plug it back in (or restart the device) to load it.".to_string()),
                ),
                Err(e) => ("failed", Some(e.clone())),
            };
            if outcome.is_ok() {
                changes.push(Change {
                    old_id: d.id.clone(),
                    old_serial: d.serial.clone(),
                    serial_unique: d.serial.as_deref().map(counts).unwrap_or(0) == 1,
                    new_id: None,
                    new_serial: s.clone(),
                });
            }
            tracing::info!(
                "serials: {} ({}) {:?} -> {s}: {status}",
                d.id,
                d.usb_port.as_deref().unwrap_or("?"),
                d.serial
            );
            results.push(SerialResult {
                device_id: d.id.clone(),
                usb_port: d.usb_port.clone(),
                old_serial: d.serial.clone(),
                serial: s.clone(),
                status,
                message,
                new_device_id: None,
            });
        }
    }

    // Find the radios again by port and point the settings at them.
    let after = state.hardware.list_sdr_devices()?;
    for (c, r) in changes.iter_mut().zip(
        results
            .iter_mut()
            .filter(|r| matches!(r.status, "written" | "replug")),
    ) {
        let found = after.iter().find(|n| {
            n.usb_port.is_some()
                && n.usb_port == r.usb_port
                && n.serial
                    .as_deref()
                    .is_some_and(|s| same_serial(s, &c.new_serial))
        });
        if simulating() {
            c.new_id = Some(c.old_id.clone());
        } else {
            c.new_id = found.map(|n| n.id.clone());
        }
        r.new_device_id = c.new_id.clone();
    }

    if !changes.is_empty() {
        let mut config = state.config.read_config().await?;
        let mut touched = false;
        if let Value::Array(apps) = &mut config.apps {
            for rec in apps.iter_mut() {
                let id = rec
                    .get("id")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                let Some(mut env) = rec
                    .get("env")
                    .cloned()
                    .and_then(|e| serde_json::from_value::<HashMap<String, String>>(e).ok())
                else {
                    continue;
                };
                let mut app_changed = false;
                let mut unclear = Vec::new();
                for c in &changes {
                    let (ch, u) = rewrite_env(&mut env, c);
                    app_changed |= ch;
                    unclear.extend(u);
                }
                if app_changed {
                    rec["env"] = serde_json::to_value(&env).unwrap_or_default();
                    touched = true;
                }
                unclear.sort();
                unclear.dedup();
                if !unclear.is_empty() {
                    warnings.push(format!(
                        "{} names a serial several radios shared ({}); check which radio it should use.",
                        app_name(&id, &catalog),
                        unclear.join(", ")
                    ));
                }
            }
        }
        for c in &changes {
            touched |= move_device_overrides(&mut config.hardware, &c.old_id, c.new_id.as_deref());
        }
        if touched {
            state.config.write_config(&config).await?;
        }
    }

    // Start what was running again, with the new settings.
    let mut restarted = Vec::new();
    let config = state.config.read_config().await?;
    for app in &to_stop {
        let tag = crate::handlers::apps::recorded_app_image(&config, &app.id)
            .and_then(|(img, _)| crate::handlers::backups::image_tag(&img));
        let env = crate::handlers::apps::recorded_app_env(&config, &app.id);
        match crate::handlers::apps::reapply_app(state, &app.id, env, tag).await {
            Ok(_) => restarted.push(app.id.clone()),
            Err(e) => {
                tracing::warn!("serials: couldn't recreate {}: {e}", app.id);
                match state
                    .docker
                    .start_container(&format!("airwaves-{}", app.id))
                    .await
                {
                    Ok(()) => {
                        restarted.push(app.id.clone());
                        warnings.push(format!("{} started with its old settings: {e}", app.name));
                    }
                    Err(e2) => warnings.push(format!("Couldn't start {} again: {e2}", app.name)),
                }
            }
        }
    }

    for r in &results {
        let _ = state.events_tx.send(crate::ws::Event::SdrDeviceChanged {
            action: "serial".to_string(),
            device_id: r
                .new_device_id
                .clone()
                .unwrap_or_else(|| r.device_id.clone()),
        });
    }

    Ok(WriteSerialsResponse {
        dry_run: false,
        results,
        apps_stopped: to_stop,
        apps_restarted: restarted,
        warnings,
    })
}

/// POST /api/v1/hardware/sdr/serials
pub async fn write_serials(
    State(state): State<AppState>,
    Json(req): Json<WriteSerialsRequest>,
) -> Result<Json<WriteSerialsResponse>, AppError> {
    Ok(Json(run(&state, req).await?))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rtl(id: &str, serial: &str, port: &str) -> SdrDevice {
        SdrDevice {
            id: id.into(),
            name: "RTL-SDR".into(),
            device_type: SdrType::RtlSdr,
            vendor_id: 0x0bda,
            product_id: 0x2838,
            serial: Some(serial.into()),
            status: "available".into(),
            assigned_to: None,
            configured_name: None,
            configured_serial: None,
            usb_port: Some(port.into()),
            model: None,
        }
    }

    fn ask(pairs: &[(&str, &str)]) -> Vec<SerialAssignment> {
        pairs
            .iter()
            .map(|(d, s)| SerialAssignment {
                device_id: d.to_string(),
                serial: s.to_string(),
            })
            .collect()
    }

    #[test]
    fn serials_are_checked() {
        assert_eq!(check_serial(" ACARS-01 ").unwrap(), "ACARS-01");
        assert!(check_serial("").is_err());
        assert!(check_serial("a b").is_err());
        assert!(check_serial("x=1").is_err());
        assert!(check_serial("12345678901234567").is_err());
    }

    #[test]
    fn duplicates_are_refused() {
        let devs = vec![
            rtl("a", "00000001", "1-1.1"),
            rtl("b", "00000001", "1-1.2"),
            rtl("c", "VDL2-01", "1-1.10"),
        ];
        // Swapping and renumbering all of them is fine.
        let ok = plan(&devs, &ask(&[("a", "ACARS-01"), ("b", "ACARS-02")])).unwrap();
        assert_eq!(ok.len(), 2);
        // Two radios given the same serial.
        let e = plan(&devs, &ask(&[("a", "X"), ("b", "x")])).unwrap_err();
        assert!(e.to_string().contains("more than one radio"), "{e}");
        // A serial another radio keeps.
        let e = plan(&devs, &ask(&[("a", "VDL2-01")])).unwrap_err();
        assert!(e.to_string().contains("already the serial"), "{e}");
        // Taking a serial the other radio is giving up is fine.
        assert!(plan(&devs, &ask(&[("a", "VDL2-01"), ("c", "VDL2-02")])).is_ok());
        assert!(plan(&devs, &ask(&[("zz", "1")])).is_err());
    }

    #[test]
    fn plans_follow_usb_ports() {
        let devs = vec![
            rtl("c", "3", "1-1.10"),
            rtl("a", "1", "1-1.2"),
            rtl("b", "2", "1-1.9"),
        ];
        let p = plan(&devs, &ask(&[("a", "x1"), ("b", "x2"), ("c", "x3")])).unwrap();
        let order: Vec<&str> = p.iter().map(|(d, _)| d.id.as_str()).collect();
        assert_eq!(order, ["a", "b", "c"]);
    }

    #[test]
    fn settings_follow_the_new_serial() {
        let c = Change {
            old_id: "0bda:2838-00000001-bus001-dev004".into(),
            old_serial: Some("00000001".into()),
            serial_unique: true,
            new_id: Some("0bda:2838-ACARS-01-bus001-dev009".into()),
            new_serial: "ACARS-01".into(),
        };
        let mut env = HashMap::from([
            (
                "SOAPYSDR".to_string(),
                "driver=rtlsdr,serial=00000001".to_string(),
            ),
            ("RTL_SERIAL".to_string(), "00000001".to_string()),
            ("GAIN".to_string(), "00000001".to_string()),
            (
                "XNG_MODES".to_string(),
                "00000001=acars@40, other=vdl2".to_string(),
            ),
            (
                "XNG_CHANNELS".to_string(),
                "0bda:2838-00000001-bus001-dev004=131.550/131.725".to_string(),
            ),
            (
                "AIRWAVES_SDR_ID__SOAPYSDR".to_string(),
                "0bda:2838-00000001-bus001-dev004".to_string(),
            ),
        ]);
        let (changed, unclear) = rewrite_env(&mut env, &c);
        assert!(changed);
        assert!(unclear.is_empty());
        assert_eq!(env["SOAPYSDR"], "driver=rtlsdr,serial=ACARS-01");
        assert_eq!(env["RTL_SERIAL"], "ACARS-01");
        assert_eq!(env["GAIN"], "00000001");
        assert_eq!(env["XNG_MODES"], "ACARS-01=acars@40, other=vdl2");
        assert_eq!(
            env["XNG_CHANNELS"],
            "0bda:2838-ACARS-01-bus001-dev009=131.550/131.725"
        );
        assert_eq!(
            env["AIRWAVES_SDR_ID__SOAPYSDR"],
            "0bda:2838-ACARS-01-bus001-dev009"
        );
    }

    #[test]
    fn shared_serials_only_move_with_a_recorded_id() {
        let c = Change {
            old_id: "id-a".into(),
            old_serial: Some("00000001".into()),
            serial_unique: false,
            new_id: None,
            new_serial: "ADSB-01".into(),
        };
        let mut env = HashMap::from([
            ("A".to_string(), "driver=rtlsdr,serial=00000001".to_string()),
            ("AIRWAVES_SDR_ID__A".to_string(), "id-a".to_string()),
            ("B_SERIAL".to_string(), "00000001".to_string()),
            ("C_SERIAL".to_string(), "00000001".to_string()),
            ("AIRWAVES_SDR_ID__C_SERIAL".to_string(), "id-b".to_string()),
            ("XNG_MODES".to_string(), "00000001=ais".to_string()),
        ]);
        let (changed, mut unclear) = rewrite_env(&mut env, &c);
        unclear.sort();
        assert!(changed);
        assert_eq!(env["A"], "driver=rtlsdr,serial=ADSB-01");
        // Not re-enumerated yet: the stale id goes, the serial finds it later.
        assert!(!env.contains_key("AIRWAVES_SDR_ID__A"));
        assert_eq!(env["B_SERIAL"], "00000001");
        assert_eq!(env["C_SERIAL"], "00000001");
        assert_eq!(unclear, ["B_SERIAL", "XNG_MODES"]);
    }

    #[test]
    fn eeprom_dump_is_read() {
        let out = "Found 1 device(s):\n  0:  Generic RTL2832U OEM\n\nUsing device 0: Generic RTL2832U OEM\nFound Rafael Micro R820T tuner\n\nCurrent configuration:\n__________________________________________\nVendor ID:\t\t0x0bda\nProduct ID:\t\t0x2838\nManufacturer:\t\tRealtek\nProduct:\t\tRTL2838UHIDIR\nSerial number:\t\t00000001\n\nNew configuration:\nSerial number:\t\tACARS-01\n";
        assert_eq!(parse_eeprom_dump(out), (Some(1), Some("00000001".into())));
        assert_eq!(
            parse_eeprom_dump("No supported devices found.\n"),
            (None, None)
        );
    }

    #[test]
    fn overrides_follow_the_radio() {
        let mut hardware = serde_json::json!({"sdr_devices": {"old": {"name": "Roof", "serial": "X"}, "gone": {"serial": "Y"}}});
        assert!(move_device_overrides(&mut hardware, "old", Some("new")));
        assert!(move_device_overrides(&mut hardware, "gone", None));
        assert_eq!(
            hardware["sdr_devices"],
            serde_json::json!({"new": {"name": "Roof"}})
        );
    }
}
