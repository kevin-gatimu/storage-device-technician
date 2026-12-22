#![cfg_attr(not(any(test, target_os = "windows")), allow(dead_code))]

//! Windows Subsystem for Linux (WSL 2) detection and raw block device bridge.
//!
//! Enables formatting external drives with Linux filesystems (`ext4`, `btrfs`, `xfs`)
//! on Windows by attaching the physical disk with `wsl --mount --bare` and guaranteeing
//! cleanup via an RAII `Drop` guard.

use std::collections::HashSet;

use serde::Serialize;

#[cfg(target_os = "windows")]
use crate::storage::{StorageDevice, assert_destructive_allowed};

#[cfg(target_os = "windows")]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

/// Runtime WSL 2 availability and supported Linux filesystem tools.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct WslCapabilities {
    pub available: bool,
    pub default_distro: Option<String>,
    pub linux_filesystems: Vec<String>,
}

impl WslCapabilities {
    /// Returns an unavailable WSL capability report (used on non-Windows hosts or when WSL 2 is absent).
    pub fn unavailable() -> Self {
        Self {
            available: false,
            default_distro: None,
            linux_filesystems: Vec::new(),
        }
    }
}

/// Decodes raw stdout bytes from `wsl.exe`, handling UTF-16LE (with or without BOM) and UTF-8.
pub(crate) fn decode_wsl_output(bytes: &[u8]) -> String {
    let raw = if bytes.starts_with(&[0xFF, 0xFE]) {
        let units: Vec<u16> = bytes[2..]
            .as_chunks::<2>()
            .0
            .iter()
            .map(|c| u16::from_le_bytes(*c))
            .collect();
        String::from_utf16_lossy(&units)
    } else if bytes.len() >= 2 && bytes.iter().skip(1).step_by(2).any(|&b| b == 0) {
        let units: Vec<u16> = bytes
            .as_chunks::<2>()
            .0
            .iter()
            .map(|c| u16::from_le_bytes(*c))
            .collect();
        String::from_utf16_lossy(&units)
    } else {
        String::from_utf8_lossy(bytes).into_owned()
    };

    raw.replace(['\0', '\u{FEFF}'], "")
}

/// Parses `wsl --list --verbose` and `command -v mkfs.*` output into `WslCapabilities`.
pub(crate) fn parse_wsl_capabilities(list_verbose_out: &str, which_out: &str) -> WslCapabilities {
    let cleaned_list = list_verbose_out.replace(['\0', '\u{FEFF}'], "");
    let mut default_wsl2: Option<String> = None;
    let mut first_wsl2: Option<String> = None;

    for raw_line in cleaned_list.lines() {
        let trimmed = raw_line.trim();
        if trimmed.is_empty() {
            continue;
        }

        let (is_default, rest) = if let Some(after_star) = trimmed.strip_prefix('*') {
            (true, after_star.trim())
        } else {
            (false, trimmed)
        };

        let tokens: Vec<&str> = rest.split_whitespace().collect();
        if tokens.len() < 3 {
            continue;
        }

        let version = tokens[tokens.len() - 1];
        if version != "2" {
            continue;
        }

        let distro_name = tokens[..tokens.len() - 2].join(" ");
        if distro_name.is_empty() {
            continue;
        }

        if is_default {
            default_wsl2 = Some(distro_name);
        } else if first_wsl2.is_none() {
            first_wsl2 = Some(distro_name);
        }
    }

    let selected_distro = default_wsl2.or(first_wsl2);
    let Some(distro) = selected_distro else {
        return WslCapabilities::unavailable();
    };

    let cleaned_which = which_out.replace(['\0', '\u{FEFF}'], "");
    let mut linux_filesystems = Vec::new();
    for token in cleaned_which.split_whitespace() {
        let bin = token.rsplit('/').next().unwrap_or(token).trim();
        let fs_name = match bin {
            "mkfs.ext4" => Some("ext4"),
            "mkfs.btrfs" => Some("btrfs"),
            "mkfs.xfs" => Some("xfs"),
            _ => None,
        };
        if let Some(fs) = fs_name
            && !linux_filesystems.iter().any(|existing| existing == fs)
        {
            linux_filesystems.push(fs.to_string());
        }
    }

    WslCapabilities {
        available: true,
        default_distro: Some(distro),
        linux_filesystems,
    }
}

/// Detects WSL 2 and Linux formatting tools at runtime on Windows; returns unavailable on other OSes.
pub fn detect_wsl_capabilities() -> WslCapabilities {
    #[cfg(target_os = "windows")]
    {
        detect_wsl_capabilities_windows()
    }
    #[cfg(not(target_os = "windows"))]
    {
        WslCapabilities::unavailable()
    }
}

#[cfg(target_os = "windows")]
fn detect_wsl_capabilities_windows() -> WslCapabilities {
    use std::os::windows::process::CommandExt;
    use std::process::Command;

    let list_output = match Command::new("wsl")
        .args(["--list", "--verbose"])
        .creation_flags(CREATE_NO_WINDOW)
        .output()
    {
        Ok(out) if out.status.success() => decode_wsl_output(&out.stdout),
        _ => return WslCapabilities::unavailable(),
    };

    // Quick pre-check: avoid spinning up a WSL distro if no WSL 2 distribution exists.
    let precheck = parse_wsl_capabilities(&list_output, "");
    if !precheck.available {
        return WslCapabilities::unavailable();
    }

    let which_output = Command::new("wsl")
        .args([
            "--",
            "sh",
            "-c",
            "command -v mkfs.ext4 mkfs.btrfs mkfs.xfs e2fsck",
        ])
        .creation_flags(CREATE_NO_WINDOW)
        .output()
        .map(|out| decode_wsl_output(&out.stdout))
        .unwrap_or_default();

    parse_wsl_capabilities(&list_output, &which_output)
}

fn parse_lsblk_disks(lsblk_out: &str) -> Vec<String> {
    let cleaned = lsblk_out.replace(['\0', '\u{FEFF}'], "");
    let mut devices = Vec::new();

    for line in cleaned.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let mut parts = trimmed.split_whitespace();
        let Some(raw_name) = parts.next() else {
            continue;
        };
        if raw_name.eq_ignore_ascii_case("NAME") {
            continue;
        }
        if let Some(dev_type) = parts.next()
            && !dev_type.eq_ignore_ascii_case("disk")
        {
            continue;
        }
        if raw_name.starts_with("loop")
            || raw_name.starts_with("ram")
            || raw_name.starts_with("zram")
        {
            continue;
        }

        let dev_path = if raw_name.starts_with("/dev/") {
            raw_name.to_string()
        } else {
            format!("/dev/{raw_name}")
        };

        if !devices.contains(&dev_path) {
            devices.push(dev_path);
        }
    }

    devices
}

/// Diffs `lsblk` disk snapshots before and after `wsl --mount --bare` to locate the newly attached `/dev/sdX`.
pub(crate) fn diff_new_block_device(before_lsblk: &str, after_lsblk: &str) -> Option<String> {
    let before: HashSet<String> = parse_lsblk_disks(before_lsblk).into_iter().collect();
    parse_lsblk_disks(after_lsblk)
        .into_iter()
        .find(|dev| !before.contains(dev))
}

#[cfg(target_os = "windows")]
fn run_wsl_command(args: &[&str]) -> Result<String, String> {
    use std::os::windows::process::CommandExt;
    use std::process::Command;

    let output = Command::new("wsl")
        .args(args)
        .creation_flags(CREATE_NO_WINDOW)
        .output()
        .map_err(|err| format!("Failed to invoke wsl {}: {err}", args.join(" ")))?;

    let stdout = decode_wsl_output(&output.stdout);
    if !output.status.success() {
        let stderr = decode_wsl_output(&output.stderr);
        let detail = if stderr.trim().is_empty() {
            stdout.trim().to_string()
        } else {
            stderr.trim().to_string()
        };
        return Err(if detail.is_empty() {
            format!(
                "wsl {} exited with status {}",
                args.join(" "),
                output.status
            )
        } else {
            format!("wsl {} failed: {detail}", args.join(" "))
        });
    }

    Ok(stdout)
}

#[cfg(target_os = "windows")]
fn unmount_wsl_disk(device_id: &str) -> Result<(), String> {
    run_wsl_command(&["--unmount", device_id]).map(|_| ())
}

/// RAII guard for a Windows physical disk attached bare inside WSL 2 via `wsl --mount --bare`.
///
/// Always unmounts the disk in `Drop` if `detach()` was not already called.
#[cfg(target_os = "windows")]
pub struct WslAttachedDisk {
    device_id: String,
    linux_dev_path: String,
    detached: bool,
}

#[cfg(target_os = "windows")]
impl WslAttachedDisk {
    /// Attaches a non-system disk bare into WSL 2 after verifying `assert_destructive_allowed`.
    pub fn attach(device: &StorageDevice) -> Result<Self, String> {
        assert_destructive_allowed(device)?;

        let before = run_wsl_command(&["--", "lsblk", "-dn", "-o", "NAME,TYPE"])?;
        run_wsl_command(&["--mount", &device.id, "--bare"])?;

        // Give udev inside the WSL 2 VM a moment to expose the newly attached block node.
        let mut found = None;
        for attempt in 0..6 {
            let after = match run_wsl_command(&["--", "lsblk", "-dn", "-o", "NAME,TYPE"]) {
                Ok(out) => out,
                Err(err) => {
                    if let Err(unmount_err) = unmount_wsl_disk(&device.id) {
                        eprintln!(
                            "Failed to clean up WSL mount for '{}' after lsblk failure: {unmount_err}",
                            device.id
                        );
                    }
                    return Err(err);
                }
            };
            if let Some(dev_path) = diff_new_block_device(&before, &after) {
                found = Some(dev_path);
                break;
            }
            if attempt < 5 {
                std::thread::sleep(std::time::Duration::from_millis(200));
            }
        }

        let Some(linux_dev_path) = found else {
            if let Err(unmount_err) = unmount_wsl_disk(&device.id) {
                eprintln!(
                    "Failed to clean up WSL mount for '{}' after block device detection failed: {unmount_err}",
                    device.id
                );
            }
            return Err(format!(
                "Mounted '{}' in WSL 2, but could not identify the new Linux block device",
                device.id
            ));
        };

        Ok(Self {
            device_id: device.id.clone(),
            linux_dev_path,
            detached: false,
        })
    }

    /// Returns the `/dev/sdX` device path inside the WSL 2 environment.
    pub fn linux_device_path(&self) -> &str {
        &self.linux_dev_path
    }

    /// Explicitly detaches the disk from WSL 2 (`wsl --unmount`).
    pub fn detach(&mut self) -> Result<(), String> {
        if self.detached {
            return Ok(());
        }
        unmount_wsl_disk(&self.device_id)?;
        self.detached = true;
        Ok(())
    }
}

#[cfg(target_os = "windows")]
impl Drop for WslAttachedDisk {
    fn drop(&mut self) {
        if !self.detached {
            if let Err(err) = unmount_wsl_disk(&self.device_id) {
                eprintln!(
                    "Failed to unmount WSL disk '{}' during Drop: {err}",
                    self.device_id
                );
            }
            self.detached = true;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_wsl2_running_with_utf16le_null_bytes_and_tools() {
        let list_out = "\u{feff}  N\0A\0M\0E\0              S\0T\0A\0T\0E\0           V\0E\0R\0S\0I\0O\0N\0\r\n\
                        * U\0b\0u\0n\0t\0u\0            R\0u\0n\0n\0i\0n\0g\0         2\0\r\n\
                          d\0o\0c\0k\0e\0r\0-\0d\0e\0s\0k\0t\0o\0p\0  S\0t\0o\0p\0p\0e\0d\0         2\0\r\n";
        let which_out = "/usr/sbin/mkfs.ext4\0\n/usr/bin/mkfs.btrfs\n/sbin/e2fsck\n";

        let caps = parse_wsl_capabilities(list_out, which_out);
        assert!(caps.available);
        assert_eq!(caps.default_distro.as_deref(), Some("Ubuntu"));
        assert_eq!(caps.linux_filesystems, vec!["ext4", "btrfs"]);
    }

    #[test]
    fn decodes_raw_utf16le_bytes_cleanly() {
        let text = "  NAME   STATE   VERSION\r\n* Ubuntu Running 2\r\n";
        let mut bytes = vec![0xFFu8, 0xFEu8];
        for unit in text.encode_utf16() {
            bytes.extend_from_slice(&unit.to_le_bytes());
        }
        let decoded = decode_wsl_output(&bytes);
        let caps = parse_wsl_capabilities(&decoded, "/sbin/mkfs.ext4\n/sbin/mkfs.xfs");
        assert!(caps.available);
        assert_eq!(caps.default_distro.as_deref(), Some("Ubuntu"));
        assert_eq!(caps.linux_filesystems, vec!["ext4", "xfs"]);
    }

    #[test]
    fn rejects_wsl1_only_and_empty_output() {
        let wsl1_only =
            "  NAME            STATE           VERSION\n* Ubuntu-18.04    Running         1\n";
        let caps_wsl1 = parse_wsl_capabilities(wsl1_only, "/sbin/mkfs.ext4");
        assert!(!caps_wsl1.available);
        assert_eq!(caps_wsl1.default_distro, None);
        assert!(caps_wsl1.linux_filesystems.is_empty());

        let caps_empty = parse_wsl_capabilities("", "");
        assert!(!caps_empty.available);
        assert_eq!(caps_empty.default_distro, None);
        assert!(caps_empty.linux_filesystems.is_empty());
    }

    #[test]
    fn diffs_new_block_device_from_lsblk_snapshots() {
        let before = "sda disk\nsdb disk\nloop0 loop\n";
        let after = "sda disk\nsdb disk\nsdc disk\nloop0 loop\n";
        assert_eq!(
            diff_new_block_device(before, after).as_deref(),
            Some("/dev/sdc")
        );

        assert_eq!(diff_new_block_device(before, before), None);
    }

    #[cfg(target_os = "windows")]
    #[test]
    fn wsl_attach_refuses_system_disk_immediately() {
        let sys_disk = StorageDevice {
            id: r"\\.\PhysicalDrive0".into(),
            name: "OS NVMe".into(),
            bus_type: "NVMe".into(),
            reported_bytes: 512_000_000_000,
            logical_sector_size: 512,
            removable: false,
            is_system_disk: true,
            mount_points: vec!["C:\\".into()],
            stable_id: None,
        };
        let err = WslAttachedDisk::attach(&sys_disk).err().unwrap();
        assert!(err.contains("Refusing destructive operation"));
    }
}
