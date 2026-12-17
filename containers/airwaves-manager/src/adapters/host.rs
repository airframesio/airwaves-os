use std::process::Command;

/// `sensors` ran past its time limit (a wedged I2C or SMBus).
#[derive(Debug)]
pub struct TimedOut;

use crate::error::AppError;
use crate::ports::HostPort;

/// Services the manager is allowed to restart on the host.
const ALLOWED_SERVICES: &[&str] = &[
    "avahi-daemon",
    "NetworkManager",
    "systemd-networkd",
    "systemd-resolved",
    "docker",
    "ssh",
    "sshd",
    "airwaves-containers",
];

/// Executes privileged operations against the host. When running inside the
/// management container (`HOST_VIA_NSENTER=1`), commands are run in the host's
/// namespaces via `nsenter -t 1`, so they talk to the host's systemd, hostnamed
/// and timedated. When running natively (dev), commands run directly.
pub struct HostAdapter {
    via_nsenter: bool,
}

impl HostAdapter {
    pub fn new() -> Self {
        let via_nsenter = std::env::var("HOST_VIA_NSENTER")
            .map(|v| v == "1" || v == "true")
            .unwrap_or(false);
        if via_nsenter {
            tracing::info!("Host control enabled via nsenter (host PID namespace)");
        } else {
            tracing::warn!("Host control running in direct mode (not in host namespaces)");
        }
        Self { via_nsenter }
    }

    /// Run a host command and map a non-zero exit (or spawn failure) to an error.
    async fn run(&self, args: Vec<String>) -> Result<(), AppError> {
        let via_nsenter = self.via_nsenter;
        let description = args.join(" ");
        tokio::task::spawn_blocking(move || {
            let arg_refs: Vec<&str> = args.iter().map(String::as_str).collect();
            let mut cmd = if via_nsenter {
                let mut c = Command::new("nsenter");
                c.args(["-t", "1", "-m", "-u", "-i", "-n", "-p", "--"]);
                c.args(&arg_refs);
                c
            } else {
                let mut c = Command::new(arg_refs[0]);
                c.args(&arg_refs[1..]);
                c
            };
            let output = cmd
                .output()
                .map_err(|e| AppError::Internal(format!("Failed to run '{description}': {e}")))?;
            if output.status.success() {
                Ok(())
            } else {
                let stderr = String::from_utf8_lossy(&output.stderr);
                Err(AppError::Internal(format!(
                    "Command '{description}' failed (exit {}): {}",
                    output.status.code().unwrap_or(-1),
                    stderr.trim()
                )))
            }
        })
        .await
        .map_err(|e| AppError::Internal(format!("Task join error: {e}")))?
    }

    /// Run a host command and capture stdout (best-effort; None on failure).
    async fn run_capture(&self, args: Vec<String>) -> Option<String> {
        let via_nsenter = self.via_nsenter;
        tokio::task::spawn_blocking(move || {
            let arg_refs: Vec<&str> = args.iter().map(String::as_str).collect();
            let mut cmd = if via_nsenter {
                let mut c = Command::new("nsenter");
                c.args(["-t", "1", "-m", "-u", "-i", "-n", "-p", "--"]);
                c.args(&arg_refs);
                c
            } else {
                let mut c = Command::new(arg_refs[0]);
                c.args(&arg_refs[1..]);
                c
            };
            cmd.output().ok().and_then(|o| {
                if o.status.success() {
                    Some(String::from_utf8_lossy(&o.stdout).to_string())
                } else {
                    None
                }
            })
        })
        .await
        .ok()
        .flatten()
    }

    /// The host journal since `since` (UTC), for backups. None if journalctl
    /// is not available.
    pub async fn journal_since(&self, since: chrono::DateTime<chrono::Utc>) -> Option<String> {
        self.run_capture(vec![
            "journalctl".into(),
            "--no-pager".into(),
            "-o".into(),
            "short-iso".into(),
            "--since".into(),
            since.format("%Y-%m-%d %H:%M:%S UTC").to_string(),
        ])
        .await
    }

    /// Writes a file on the host (a backup restore). Only paths a backup
    /// carries are accepted; the content travels base64 in argv, so files
    /// must be small (Wi-Fi connections, SSH keys).
    pub async fn restore_host_file(
        &self,
        path: &str,
        content: &[u8],
        mode: u32,
    ) -> Result<(), AppError> {
        if !crate::backup::host_path_allowed(path) || content.len() > 64 * 1024 {
            return Err(AppError::BadRequest(format!(
                "Not a host file a backup restores: {path}"
            )));
        }
        use base64::Engine;
        let b64 = base64::engine::general_purpose::STANDARD.encode(content);
        self.run(vec![
            "sh".into(),
            "-c".into(),
            "umask 077 && mkdir -p \"$(dirname \"$2\")\" && printf %s \"$1\" | base64 -d > \"$2.tmp\" && chmod \"$3\" \"$2.tmp\" && mv \"$2.tmp\" \"$2\"".into(),
            "sh".into(),
            b64,
            path.to_string(),
            format!("{mode:o}"),
        ])
        .await
    }

    /// Run an `nmcli` subcommand on the host and capture stdout (None on
    /// failure). argv[0] is hard-coded to "nmcli", so callers only supply
    /// subargs and this can never be coerced into running another binary.
    /// Args are passed as discrete argv (never a shell string), so SSID /
    /// password values cannot inject commands.
    pub async fn nmcli_capture(&self, args: &[&str]) -> Option<String> {
        let mut full = Vec::with_capacity(args.len() + 1);
        full.push("nmcli".to_string());
        full.extend(args.iter().map(|s| s.to_string()));
        self.run_capture(full).await
    }

    /// Run an `nmcli` subcommand on the host, mapping a non-zero exit to an
    /// error. Same argv[0]="nmcli" constraint as [`nmcli_capture`].
    pub async fn nmcli_run(&self, args: &[&str]) -> Result<(), AppError> {
        let mut full = Vec::with_capacity(args.len() + 1);
        full.push("nmcli".to_string());
        full.extend(args.iter().map(|s| s.to_string()));
        self.run(full).await
    }

    /// `sensors -j` on the host (lm-sensors, images from 1.0.73). Returns
    /// stdout even when `sensors` exits 1 (one chip failed, the rest read).
    /// None when it isn't installed or prints nothing.
    pub async fn sensors_json(&self) -> Result<Option<String>, TimedOut> {
        let mut cmd = if self.via_nsenter {
            let mut c = tokio::process::Command::new("nsenter");
            c.args([
                "-t", "1", "-m", "-u", "-i", "-n", "-p", "--", "sensors", "-j",
            ]);
            c
        } else {
            let mut c = tokio::process::Command::new("sensors");
            c.arg("-j");
            c
        };
        // A hung `sensors` (a wedged I2C bus) is killed when the timeout
        // drops the future, so polling can't pile processes up.
        cmd.kill_on_drop(true).stdin(std::process::Stdio::null());
        let Ok(out) = tokio::time::timeout(std::time::Duration::from_secs(8), cmd.output()).await
        else {
            return Err(TimedOut);
        };
        let Ok(out) = out else { return Ok(None) };
        let text = String::from_utf8_lossy(&out.stdout).trim().to_string();
        Ok((!text.is_empty()).then_some(text))
    }

    /// Whether a command exists on the host (`command -v`). Only fixed names
    /// are passed by callers.
    pub async fn has_command(&self, name: &'static str) -> bool {
        self.run_capture(vec!["sh".into(), "-c".into(), format!("command -v {name}")])
            .await
            .is_some_and(|s| !s.trim().is_empty())
    }

    /// Loads sensor drivers on the host. Images from 1.0.73 have
    /// `airwaves-sensors-setup` (probes x86 with sensors-detect, writes
    /// /etc/modules-load.d/airwaves-sensors.conf). Older images get the CPU
    /// and SATA drive temperature drivers loaded and kept for next boot.
    pub async fn sensors_setup(&self) -> Result<crate::sensors::SetupResult, AppError> {
        const SCRIPT: &str = "/opt/airwaves/scripts/airwaves-sensors-setup";
        const CONF: &str = "/etc/modules-load.d/airwaves-sensors.conf";
        let root = std::env::var("HOST_ROOT").unwrap_or_default();
        let read_conf = || {
            std::fs::read_to_string(format!("{root}{CONF}"))
                .unwrap_or_default()
                .lines()
                .map(str::trim)
                .filter(|l| !l.is_empty() && !l.starts_with('#'))
                .map(str::to_string)
                .collect::<Vec<_>>()
        };
        if std::path::Path::new(&format!("{root}{SCRIPT}")).exists() {
            self.run(vec![SCRIPT.into(), "--force".into()]).await?;
            return Ok(crate::sensors::SetupResult {
                method: "sensors-detect",
                loaded: read_conf(),
            });
        }
        if !matches!(std::env::consts::ARCH, "x86_64" | "x86") {
            return Ok(crate::sensors::SetupResult {
                method: "device-tree",
                loaded: vec![],
            });
        }
        let mut loaded = vec![];
        for m in ["coretemp", "k10temp", "drivetemp"] {
            if self
                .run(vec!["modprobe".into(), "-q".into(), m.into()])
                .await
                .is_ok()
            {
                loaded.push(m.to_string());
            }
        }
        if !loaded.is_empty() {
            let body = format!(
                "# Airwaves OS - hardware sensor drivers\n{}\n",
                loaded.join("\n")
            );
            // Module names are from the fixed list above.
            self.run(vec![
                "sh".into(),
                "-c".into(),
                format!("printf '%s' '{body}' > {CONF}"),
            ])
            .await?;
        }
        Ok(crate::sensors::SetupResult {
            method: "modprobe",
            loaded,
        })
    }

    /// Count upgradable apt packages on the host (best-effort, uses cached
    /// package lists — does not run `apt-get update`).
    pub async fn upgradable_packages(&self) -> Option<u32> {
        let out = self
            .run_capture(vec![
                "apt-get".into(),
                "-s".into(),
                "-o".into(),
                "Debug::NoLocking=true".into(),
                "upgrade".into(),
            ])
            .await?;
        // Lines like "Inst <pkg> ..." indicate a package to be installed/upgraded.
        let count = out.lines().filter(|l| l.starts_with("Inst ")).count();
        Some(count as u32)
    }

    /// True when the unit state means the updater is still doing work. The
    /// updater unit is Type=oneshot without RemainAfterExit, so systemd
    /// reports "activating" (not "active") for its entire run.
    fn is_running_state(state: &str) -> bool {
        matches!(
            state,
            "active" | "activating" | "reloading" | "deactivating"
        )
    }

    pub async fn is_update_service_active(&self) -> bool {
        // `systemctl is-active` exits non-zero for every state except
        // "active" (run_capture discards output on non-zero exit), and the
        // oneshot updater unit never reports "active" while running — use
        // `show`, which always exits 0 and prints the raw ActiveState.
        self.run_capture(vec![
            "systemctl".into(),
            "show".into(),
            "-p".into(),
            "ActiveState".into(),
            "--value".into(),
            "airwaves-update.service".into(),
        ])
        .await
        .map(|out| Self::is_running_state(out.trim()))
        .unwrap_or(false)
    }

    /// Refresh host-side bootstrap files from the repo before running an update,
    /// so already-deployed devices pick up out-of-band updater fixes without a
    /// manual bootstrap. Best-effort; the signed manifest performs the
    /// integrity-checked sync once the host updater starts.
    pub async fn refresh_updater_files(&self) -> Result<(), AppError> {
        const RAW: &str = "https://raw.githubusercontent.com/airframesio/airwaves-os/main/armbian/userpatches/extensions/airwaves-os";
        for (src, dest, executable) in [
            (
                "scripts/airwaves-update",
                "/opt/airwaves/scripts/airwaves-update",
                true,
            ),
            (
                "scripts/airwaves-growfs",
                "/opt/airwaves/scripts/airwaves-growfs",
                true,
            ),
            (
                "scripts/airwaves-init",
                "/opt/airwaves/scripts/airwaves-init",
                true,
            ),
            (
                "config/templates/systemd-airwaves-update.service",
                "/etc/systemd/system/airwaves-update.service",
                false,
            ),
            (
                "config/templates/systemd-airwaves-growfs.service",
                "/etc/systemd/system/airwaves-growfs.service",
                false,
            ),
            (
                "config/templates/systemd-airwaves-init.service",
                "/etc/systemd/system/airwaves-init.service",
                false,
            ),
            (
                "config/templates/systemd-airwaves-containers.service",
                "/etc/systemd/system/airwaves-containers.service",
                false,
            ),
        ] {
            let _ = self
                .run(vec![
                    "curl".into(),
                    "-fsSL".into(),
                    format!("{RAW}/{src}"),
                    "-o".into(),
                    dest.into(),
                ])
                .await;
            if executable {
                let _ = self
                    .run(vec!["chmod".into(), "+x".into(), dest.into()])
                    .await;
            }
        }
        let _ = self
            .run(vec!["systemctl".into(), "daemon-reload".into()])
            .await;
        Ok(())
    }

    /// Whether the host's OpenSSH server is enabled at boot and running now.
    /// `systemctl show` always exits 0, so a missing unit reads as
    /// LoadState=not-found rather than an error.
    pub async fn ssh_status(&self) -> SshStatus {
        let out = self
            .run_capture(vec![
                "systemctl".into(),
                "show".into(),
                "-p".into(),
                "LoadState".into(),
                "-p".into(),
                "UnitFileState".into(),
                "-p".into(),
                "ActiveState".into(),
                "ssh.service".into(),
            ])
            .await;
        SshStatus::parse(out.as_deref())
    }

    /// Enable and start, or disable and stop, the host's OpenSSH server.
    /// ssh.socket is stopped too when disabling, so socket activation cannot
    /// bring sshd back.
    pub async fn set_ssh(&self, enabled: bool) -> Result<SshStatus, AppError> {
        if enabled {
            self.run(vec![
                "systemctl".into(),
                "enable".into(),
                "--now".into(),
                "ssh.service".into(),
            ])
            .await?;
        } else {
            self.run(vec![
                "systemctl".into(),
                "disable".into(),
                "--now".into(),
                "ssh.service".into(),
            ])
            .await?;
            // Not every image has the socket unit; ignore failures here.
            let _ = self
                .run(vec![
                    "systemctl".into(),
                    "disable".into(),
                    "--now".into(),
                    "ssh.socket".into(),
                ])
                .await;
        }
        Ok(self.ssh_status().await)
    }

    /// Start the host-side updater oneshot service.
    pub async fn start_update_service(&self) -> Result<(), AppError> {
        self.run(vec![
            "systemctl".into(),
            "start".into(),
            "--no-block".into(),
            "airwaves-update.service".into(),
        ])
        .await
    }

    /// List candidate internal install-target disks (JSON array string) as seen
    /// from the HOST, so virtio/NVMe/host disks are enumerated (not the
    /// container's view). Runs airwaves-install --list-json via nsenter.
    pub async fn list_install_disks(&self) -> Result<String, AppError> {
        self.run_capture(vec![
            "/opt/airwaves/scripts/airwaves-install".into(),
            "--list-json".into(),
        ])
        .await
        .ok_or_else(|| AppError::Internal("Failed to list install disks".into()))
    }

    /// Whether `device` is a safe whole-disk path (/dev/<alnum>), guarding
    /// against shell injection before interpolation into a command.
    fn valid_block_device(device: &str) -> bool {
        device
            .strip_prefix("/dev/")
            .map(|n| !n.is_empty() && n.chars().all(|c| c.is_ascii_alphanumeric()))
            .unwrap_or(false)
    }

    /// Launch airwaves-install on the HOST against `device`, fully detached
    /// (setsid + background) so this returns immediately; the installer writes
    /// /etc/airwaves/install/status.json which the manager polls for progress.
    pub async fn start_install(&self, device: &str) -> Result<(), AppError> {
        if !Self::valid_block_device(device) {
            return Err(AppError::BadRequest(format!(
                "Invalid target device: {device}"
            )));
        }
        let inner = format!(
            "setsid sh -c 'AIRWAVES_INSTALL_APPLY=1 /opt/airwaves/scripts/airwaves-install --target {device} >/var/log/airwaves-install.log 2>&1' &"
        );
        self.run(vec!["sh".into(), "-c".into(), inner]).await
    }

    /// Run a command after a short delay, detached, so the HTTP response can be
    /// sent before the host action takes effect (used for reboot/shutdown).
    fn run_detached_delayed(&self, args: Vec<String>) {
        let via_nsenter = self.via_nsenter;
        tokio::spawn(async move {
            tokio::time::sleep(std::time::Duration::from_millis(500)).await;
            let arg_refs: Vec<&str> = args.iter().map(String::as_str).collect();
            let mut cmd = if via_nsenter {
                let mut c = Command::new("nsenter");
                c.args(["-t", "1", "-m", "-u", "-i", "-n", "-p", "--"]);
                c.args(&arg_refs);
                c
            } else {
                let mut c = Command::new(arg_refs[0]);
                c.args(&arg_refs[1..]);
                c
            };
            match cmd.output() {
                Ok(o) if o.status.success() => {}
                Ok(o) => tracing::error!(
                    "Detached host command {:?} failed: {}",
                    args,
                    String::from_utf8_lossy(&o.stderr).trim()
                ),
                Err(e) => tracing::error!("Detached host command {:?} errored: {e}", args),
            }
        });
    }
}

/// Validate an RFC 1123 hostname label (lowercased, <=63 chars, alnum + hyphen).
fn valid_hostname(name: &str) -> bool {
    let n = name.trim();
    if n.is_empty() || n.len() > 63 {
        return false;
    }
    let bytes = n.as_bytes();
    if bytes[0] == b'-' || bytes[bytes.len() - 1] == b'-' {
        return false;
    }
    n.chars().all(|c| c.is_ascii_alphanumeric() || c == '-')
}

/// Validate a timezone identifier (e.g. "America/New_York"). Conservative: no
/// shell metacharacters, must look like a tz path component set.
fn valid_timezone(tz: &str) -> bool {
    !tz.is_empty()
        && tz.len() <= 64
        && tz
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '/' | '_' | '+' | '-'))
}

impl HostPort for HostAdapter {
    async fn set_hostname(&self, hostname: &str) -> Result<(), AppError> {
        let name = hostname.trim().to_lowercase();
        if !valid_hostname(&name) {
            return Err(AppError::BadRequest(format!(
                "Invalid hostname '{hostname}': must be 1-63 chars, alphanumeric or hyphen, not starting/ending with a hyphen"
            )));
        }
        self.run(vec![
            "hostnamectl".into(),
            "set-hostname".into(),
            name.clone(),
        ])
        .await?;
        // Refresh mDNS advertisement; ignore failure (avahi may be absent in dev).
        let _ = self
            .run(vec![
                "systemctl".into(),
                "restart".into(),
                "avahi-daemon".into(),
            ])
            .await;
        Ok(())
    }

    async fn reboot(&self) -> Result<(), AppError> {
        self.run_detached_delayed(vec!["systemctl".into(), "reboot".into()]);
        Ok(())
    }

    async fn shutdown(&self) -> Result<(), AppError> {
        self.run_detached_delayed(vec!["systemctl".into(), "poweroff".into()]);
        Ok(())
    }

    async fn restart_service(&self, service: &str) -> Result<(), AppError> {
        if !ALLOWED_SERVICES.contains(&service) {
            return Err(AppError::BadRequest(format!(
                "Service '{service}' is not in the allowlist"
            )));
        }
        self.run(vec![
            "systemctl".into(),
            "restart".into(),
            service.to_string(),
        ])
        .await
    }

    async fn set_timezone(&self, timezone: &str) -> Result<(), AppError> {
        if !valid_timezone(timezone) {
            return Err(AppError::BadRequest(format!(
                "Invalid timezone '{timezone}'"
            )));
        }
        self.run(vec![
            "timedatectl".into(),
            "set-timezone".into(),
            timezone.to_string(),
        ])
        .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hostname_validation() {
        assert!(valid_hostname("airwaves-a1b2c3"));
        assert!(valid_hostname("node1"));
        assert!(!valid_hostname(""));
        assert!(!valid_hostname("-bad"));
        assert!(!valid_hostname("bad-"));
        assert!(!valid_hostname("has space"));
        assert!(!valid_hostname("inject;rm -rf"));
        assert!(!valid_hostname(&"a".repeat(64)));
    }

    #[test]
    fn timezone_validation() {
        assert!(valid_timezone("America/New_York"));
        assert!(valid_timezone("UTC"));
        assert!(valid_timezone("Etc/GMT+5"));
        assert!(!valid_timezone("../etc/passwd"));
        assert!(!valid_timezone("foo;reboot"));
        assert!(!valid_timezone(""));
    }

    #[test]
    fn install_device_validation_blocks_injection() {
        assert!(HostAdapter::valid_block_device("/dev/sda"));
        assert!(HostAdapter::valid_block_device("/dev/nvme0n1"));
        assert!(HostAdapter::valid_block_device("/dev/vda"));
        // Reject partitions-with-paths, shell metacharacters, traversal, empty.
        assert!(!HostAdapter::valid_block_device("/dev/sda1; rm -rf /"));
        assert!(!HostAdapter::valid_block_device("/dev/sda/../../etc"));
        assert!(!HostAdapter::valid_block_device("/dev/"));
        assert!(!HostAdapter::valid_block_device("sda"));
        assert!(!HostAdapter::valid_block_device("/dev/sd a"));
        assert!(!HostAdapter::valid_block_device("/dev/$(reboot)"));
    }

    #[test]
    fn update_service_running_states() {
        // A Type=oneshot unit spends its whole run in "activating" — treating
        // that as not-running made the progress watchdog fail every update
        // mid-run ("last recorded phase was syncing-host-files").
        assert!(HostAdapter::is_running_state("activating"));
        assert!(HostAdapter::is_running_state("active"));
        assert!(HostAdapter::is_running_state("reloading"));
        assert!(HostAdapter::is_running_state("deactivating"));
        assert!(!HostAdapter::is_running_state("inactive"));
        assert!(!HostAdapter::is_running_state("failed"));
        assert!(!HostAdapter::is_running_state(""));
    }
}

/// State of the host's OpenSSH server (ssh.service).
#[derive(Debug, Clone, PartialEq, serde::Serialize)]
pub struct SshStatus {
    /// False when ssh.service is not installed (or systemd was unreachable).
    pub available: bool,
    /// Starts at boot.
    pub enabled: bool,
    /// Running now.
    pub active: bool,
}

impl SshStatus {
    fn parse(out: Option<&str>) -> Self {
        let mut load = "";
        let mut unit_file = "";
        let mut active = "";
        for line in out.unwrap_or_default().lines() {
            match line.split_once('=') {
                Some(("LoadState", v)) => load = v.trim(),
                Some(("UnitFileState", v)) => unit_file = v.trim(),
                Some(("ActiveState", v)) => active = v.trim(),
                _ => {}
            }
        }
        Self {
            available: load == "loaded",
            enabled: matches!(unit_file, "enabled" | "enabled-runtime" | "alias"),
            active: matches!(active, "active" | "activating" | "reloading"),
        }
    }
}

#[cfg(test)]
mod ssh_status_tests {
    use super::SshStatus;

    #[test]
    fn parses_systemctl_show() {
        let s = SshStatus::parse(Some(
            "LoadState=loaded\nUnitFileState=enabled\nActiveState=active\n",
        ));
        assert_eq!(
            s,
            SshStatus {
                available: true,
                enabled: true,
                active: true
            }
        );
        let s = SshStatus::parse(Some(
            "LoadState=loaded\nUnitFileState=disabled\nActiveState=inactive\n",
        ));
        assert_eq!(
            s,
            SshStatus {
                available: true,
                enabled: false,
                active: false
            }
        );
        let s = SshStatus::parse(Some(
            "LoadState=not-found\nUnitFileState=\nActiveState=inactive\n",
        ));
        assert!(!s.available);
        assert!(!SshStatus::parse(None).available);
    }
}
