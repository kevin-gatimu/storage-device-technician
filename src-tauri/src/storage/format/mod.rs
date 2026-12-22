//! Cross-platform filesystem formatting with strict label validation and Windows WSL 2 Linux FS bridge.

use serde::{Deserialize, Serialize};

use crate::storage::{StorageDevice, assert_destructive_allowed, partition::PartitionScheme};

#[cfg(target_os = "windows")]
use crate::storage::{
    partition::parse_windows_disk_number,
    wsl::{WslAttachedDisk, detect_wsl_capabilities},
};

#[cfg(target_os = "linux")]
use crate::storage::partition::validate_posix_device_path;

#[cfg(target_os = "macos")]
use crate::storage::partition::validate_posix_device_path;

#[cfg(target_os = "windows")]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

/// Supported target filesystems for device formatting.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum FilesystemType {
    Fat32,
    Exfat,
    Ntfs,
    Ext4,
    Btrfs,
    Xfs,
}

impl FilesystemType {
    fn display_name(self) -> &'static str {
        match self {
            Self::Fat32 => "FAT32",
            Self::Exfat => "exFAT",
            Self::Ntfs => "NTFS",
            Self::Ext4 => "ext4",
            Self::Btrfs => "btrfs",
            Self::Xfs => "xfs",
        }
    }

    fn max_label_len(self) -> usize {
        match self {
            Self::Fat32 => 11,
            Self::Exfat => 15,
            Self::Ntfs => 32,
            Self::Ext4 | Self::Btrfs => 16,
            Self::Xfs => 12,
        }
    }
}

/// Request parameters for formatting a non-system storage device.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FormatRequest {
    pub filesystem: FilesystemType,
    pub label: String,
    pub quick_format: bool,
    pub cluster_size_bytes: Option<u32>,
    pub partition_scheme: PartitionScheme,
}

/// Result summary returned after partition initialization or device formatting.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OperationResult {
    pub success: bool,
    pub device_id: String,
    pub summary: String,
    pub details: String,
    pub used_wsl_bridge: bool,
}

/// Validates safety invariants, partition scheme, cluster size, and volume label against injection.
///
/// Returns the trimmed, validated volume label on success.
pub fn validate_format_request(
    device: &StorageDevice,
    req: &FormatRequest,
) -> Result<String, String> {
    assert_destructive_allowed(device)?;

    if req.partition_scheme == PartitionScheme::Raw {
        return Err("Cannot format with partition scheme 'raw'; choose 'gpt' or 'mbr'".to_string());
    }

    let label = req.label.trim();
    if let Some(bad_char) = label
        .chars()
        .find(|&c| !(c.is_ascii_alphanumeric() || c == ' ' || c == '-' || c == '_'))
    {
        return Err(format!(
            "Volume label contains disallowed character '{bad_char}'; only ASCII letters, digits, spaces, '-', and '_' are allowed"
        ));
    }

    let max_len = req.filesystem.max_label_len();
    if label.len() > max_len {
        return Err(format!(
            "Volume label '{}' ({} chars) exceeds maximum length of {} characters for {}",
            label,
            label.len(),
            max_len,
            req.filesystem.display_name()
        ));
    }

    if let Some(cluster_size) = req.cluster_size_bytes
        && (!(512..=65536).contains(&cluster_size) || !cluster_size.is_power_of_two())
    {
        return Err(format!(
            "Cluster size {cluster_size} bytes is invalid; must be a power of two between 512 and 65536"
        ));
    }

    Ok(label.to_string())
}

#[cfg_attr(
    not(any(test, target_os = "windows", target_os = "linux")),
    allow(dead_code)
)]
fn linux_partition_path(disk_path: &str, part_num: u32) -> String {
    if disk_path.ends_with(|c: char| c.is_ascii_digit()) {
        format!("{disk_path}p{part_num}")
    } else {
        format!("{disk_path}{part_num}")
    }
}

/// Formats a non-system storage device according to `req`.
///
/// Enforces `validate_format_request` (including `assert_destructive_allowed`) before touching hardware.
pub fn format_device(
    device: &StorageDevice,
    req: &FormatRequest,
) -> Result<OperationResult, String> {
    let clean_label = validate_format_request(device, req)?;
    format_device_os(device, req, &clean_label)
}

#[cfg(target_os = "windows")]
fn format_device_os(
    device: &StorageDevice,
    req: &FormatRequest,
    clean_label: &str,
) -> Result<OperationResult, String> {
    match req.filesystem {
        FilesystemType::Fat32 | FilesystemType::Exfat | FilesystemType::Ntfs => {
            format_windows_native(device, req, clean_label)
        }
        FilesystemType::Ext4 | FilesystemType::Btrfs | FilesystemType::Xfs => {
            format_windows_via_wsl(device, req, clean_label)
        }
    }
}

#[cfg(target_os = "windows")]
fn format_windows_native(
    device: &StorageDevice,
    req: &FormatRequest,
    clean_label: &str,
) -> Result<OperationResult, String> {
    use std::os::windows::process::CommandExt;
    use std::process::Command;

    let disk_number = parse_windows_disk_number(&device.id)?;
    let style = match req.partition_scheme {
        PartitionScheme::Gpt => "GPT",
        PartitionScheme::Mbr => "MBR",
        PartitionScheme::Raw => unreachable!("Raw already rejected"),
    };
    let fs_arg = match req.filesystem {
        FilesystemType::Fat32 => "FAT32",
        FilesystemType::Exfat => "exFAT",
        FilesystemType::Ntfs => "NTFS",
        _ => unreachable!("Linux FS routed to WSL bridge"),
    };

    let mut format_args = format!("-Partition $part -FileSystem {fs_arg}");
    if !clean_label.is_empty() {
        format_args.push_str(&format!(" -NewFileSystemLabel '{clean_label}'"));
    }
    if let Some(cluster_size) = req.cluster_size_bytes {
        format_args.push_str(&format!(" -AllocationUnitSize {cluster_size}"));
    }
    if !req.quick_format {
        format_args.push_str(" -Full");
    }
    format_args.push_str(" -Confirm:$false");

    let script = format!(
        "$ErrorActionPreference = 'Stop'\n\
         $disk = Get-Disk -Number {disk_number}\n\
         if ($disk.PartitionStyle -ne 'RAW') {{\n\
           Clear-Disk -Number {disk_number} -RemoveData -RemoveOEM -Confirm:$false\n\
         }}\n\
         Initialize-Disk -Number {disk_number} -PartitionStyle {style}\n\
         $part = New-Partition -DiskNumber {disk_number} -UseMaximumSize -AssignDriveLetter\n\
         $vol = Format-Volume {format_args}\n\
         $vol | Select-Object DriveLetter, FileSystem, FileSystemLabel | ConvertTo-Json -Compress"
    );

    let output = Command::new("powershell")
        .args(["-NoProfile", "-NonInteractive", "-Command", &script])
        .creation_flags(CREATE_NO_WINDOW)
        .output()
        .map_err(|err| format!("Failed to invoke PowerShell for formatting: {err}"))?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
        let stdout = String::from_utf8_lossy(&output.stdout).trim().to_string();
        let detail = if stderr.is_empty() { stdout } else { stderr };
        return Err(if detail.is_empty() {
            format!(
                "PowerShell Format-Volume exited with status {}",
                output.status
            )
        } else {
            format!("Format failed: {detail}")
        });
    }

    let stdout = String::from_utf8_lossy(&output.stdout).trim().to_string();
    Ok(OperationResult {
        success: true,
        device_id: device.id.clone(),
        summary: format!(
            "Formatted {} as {} ({style})",
            device.name,
            req.filesystem.display_name()
        ),
        details: if stdout.is_empty() {
            format!(
                "Initialized {style} and formatted {} as {}",
                device.id,
                req.filesystem.display_name()
            )
        } else {
            stdout
        },
        used_wsl_bridge: false,
    })
}

#[cfg(target_os = "windows")]
fn run_wsl_step(args: &[&str]) -> Result<String, String> {
    use std::os::windows::process::CommandExt;
    use std::process::Command;

    use crate::storage::wsl::decode_wsl_output;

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
fn format_windows_via_wsl(
    device: &StorageDevice,
    req: &FormatRequest,
    clean_label: &str,
) -> Result<OperationResult, String> {
    let fs_key = req.filesystem.display_name();
    let wsl_caps = detect_wsl_capabilities();
    if !wsl_caps.available {
        return Err(format!(
            "WSL 2 is required to format {fs_key} on Windows, but no WSL 2 distribution was detected"
        ));
    }
    if !wsl_caps.linux_filesystems.iter().any(|fs| fs == fs_key) {
        return Err(format!(
            "WSL 2 distribution '{}' does not have mkfs.{fs_key} installed",
            wsl_caps.default_distro.as_deref().unwrap_or("default")
        ));
    }

    let mut attached = WslAttachedDisk::attach(device)?;
    let linux_disk = attached.linux_device_path().to_string();
    let mklabel = match req.partition_scheme {
        PartitionScheme::Gpt => "gpt",
        PartitionScheme::Mbr => "msdos",
        PartitionScheme::Raw => unreachable!("Raw already rejected"),
    };

    run_wsl_step(&[
        "--",
        "parted",
        "-s",
        "-a",
        "optimal",
        &linux_disk,
        "mklabel",
        mklabel,
    ])?;
    run_wsl_step(&[
        "--",
        "parted",
        "-s",
        "-a",
        "optimal",
        &linux_disk,
        "mkpart",
        "primary",
        "0%",
        "100%",
    ])?;

    let part_path = linux_partition_path(&linux_disk, 1);
    // Allow udev inside WSL 2 a brief moment to create the partition device node.
    for attempt in 0..5 {
        if run_wsl_step(&["--", "test", "-b", &part_path]).is_ok() {
            break;
        }
        if attempt < 4 {
            std::thread::sleep(std::time::Duration::from_millis(200));
        }
    }

    let mut mkfs_args: Vec<String> = vec!["--".to_string()];
    match req.filesystem {
        FilesystemType::Ext4 => {
            mkfs_args.push("mkfs.ext4".to_string());
            mkfs_args.push("-F".to_string());
            if !clean_label.is_empty() {
                mkfs_args.push("-L".to_string());
                mkfs_args.push(clean_label.to_string());
            }
            if let Some(c) = req.cluster_size_bytes
                && matches!(c, 1024 | 2048 | 4096)
            {
                mkfs_args.push("-b".to_string());
                mkfs_args.push(c.to_string());
            }
            if !req.quick_format {
                mkfs_args.push("-E".to_string());
                mkfs_args.push("lazy_itable_init=0,lazy_journal_init=0".to_string());
            }
        }
        FilesystemType::Btrfs => {
            mkfs_args.push("mkfs.btrfs".to_string());
            mkfs_args.push("-f".to_string());
            if !clean_label.is_empty() {
                mkfs_args.push("-L".to_string());
                mkfs_args.push(clean_label.to_string());
            }
            if let Some(c) = req.cluster_size_bytes
                && c >= 4096
            {
                mkfs_args.push("-s".to_string());
                mkfs_args.push(c.to_string());
            }
        }
        FilesystemType::Xfs => {
            mkfs_args.push("mkfs.xfs".to_string());
            mkfs_args.push("-f".to_string());
            if !clean_label.is_empty() {
                mkfs_args.push("-L".to_string());
                mkfs_args.push(clean_label.to_string());
            }
            if let Some(c) = req.cluster_size_bytes {
                mkfs_args.push("-b".to_string());
                mkfs_args.push(format!("size={c}"));
            }
        }
        _ => unreachable!("Non-Linux FS handled natively"),
    }
    mkfs_args.push(part_path.clone());

    let mkfs_refs: Vec<&str> = mkfs_args.iter().map(String::as_str).collect();
    let mkfs_out = run_wsl_step(&mkfs_refs)?;

    attached.detach()?;

    Ok(OperationResult {
        success: true,
        device_id: device.id.clone(),
        summary: format!(
            "Formatted {} as {} via WSL 2 ({})",
            device.name,
            fs_key,
            mklabel.to_uppercase()
        ),
        details: if mkfs_out.trim().is_empty() {
            format!(
                "Formatted {part_path} ({}) as {fs_key} via WSL 2",
                device.id
            )
        } else {
            mkfs_out.trim().to_string()
        },
        used_wsl_bridge: true,
    })
}

#[cfg(target_os = "linux")]
fn run_linux_cmd(prog: &str, args: &[&str]) -> Result<String, String> {
    use std::process::Command;

    let output = Command::new(prog)
        .args(args)
        .output()
        .map_err(|err| format!("Failed to invoke {prog}: {err}"))?;

    let stdout = String::from_utf8_lossy(&output.stdout).trim().to_string();
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
        let detail = if stderr.is_empty() { stdout } else { stderr };
        return Err(if detail.is_empty() {
            format!("{prog} exited with status {}", output.status)
        } else {
            format!("{prog} failed: {detail}")
        });
    }
    Ok(stdout)
}

#[cfg(target_os = "linux")]
fn format_device_os(
    device: &StorageDevice,
    req: &FormatRequest,
    clean_label: &str,
) -> Result<OperationResult, String> {
    let dev_path = validate_posix_device_path(&device.id)?;
    let mklabel = match req.partition_scheme {
        PartitionScheme::Gpt => "gpt",
        PartitionScheme::Mbr => "msdos",
        PartitionScheme::Raw => unreachable!("Raw already rejected"),
    };

    run_linux_cmd(
        "parted",
        &["-s", "-a", "optimal", dev_path, "mklabel", mklabel],
    )?;
    run_linux_cmd(
        "parted",
        &[
            "-s", "-a", "optimal", dev_path, "mkpart", "primary", "0%", "100%",
        ],
    )?;

    let part_path = linux_partition_path(dev_path, 1);
    let mut args: Vec<String> = Vec::new();
    let prog = match req.filesystem {
        FilesystemType::Fat32 => {
            args.push("-F".to_string());
            args.push("32".to_string());
            if !clean_label.is_empty() {
                args.push("-n".to_string());
                args.push(clean_label.to_string());
            }
            "mkfs.vfat"
        }
        FilesystemType::Exfat => {
            if !clean_label.is_empty() {
                args.push("-n".to_string());
                args.push(clean_label.to_string());
            }
            "mkfs.exfat"
        }
        FilesystemType::Ntfs => {
            if req.quick_format {
                args.push("-Q".to_string());
            }
            if !clean_label.is_empty() {
                args.push("-L".to_string());
                args.push(clean_label.to_string());
            }
            if let Some(c) = req.cluster_size_bytes {
                args.push("-c".to_string());
                args.push(c.to_string());
            }
            "mkfs.ntfs"
        }
        FilesystemType::Ext4 => {
            args.push("-F".to_string());
            if !clean_label.is_empty() {
                args.push("-L".to_string());
                args.push(clean_label.to_string());
            }
            if let Some(c) = req.cluster_size_bytes
                && matches!(c, 1024 | 2048 | 4096)
            {
                args.push("-b".to_string());
                args.push(c.to_string());
            }
            if !req.quick_format {
                args.push("-E".to_string());
                args.push("lazy_itable_init=0,lazy_journal_init=0".to_string());
            }
            "mkfs.ext4"
        }
        FilesystemType::Btrfs => {
            args.push("-f".to_string());
            if !clean_label.is_empty() {
                args.push("-L".to_string());
                args.push(clean_label.to_string());
            }
            if let Some(c) = req.cluster_size_bytes
                && c >= 4096
            {
                args.push("-s".to_string());
                args.push(c.to_string());
            }
            "mkfs.btrfs"
        }
        FilesystemType::Xfs => {
            args.push("-f".to_string());
            if !clean_label.is_empty() {
                args.push("-L".to_string());
                args.push(clean_label.to_string());
            }
            if let Some(c) = req.cluster_size_bytes {
                args.push("-b".to_string());
                args.push(format!("size={c}"));
            }
            "mkfs.xfs"
        }
    };
    args.push(part_path.clone());

    let arg_refs: Vec<&str> = args.iter().map(String::as_str).collect();
    let out = run_linux_cmd(prog, &arg_refs)?;

    Ok(OperationResult {
        success: true,
        device_id: device.id.clone(),
        summary: format!(
            "Formatted {} as {} ({})",
            device.name,
            req.filesystem.display_name(),
            mklabel.to_uppercase()
        ),
        details: if out.is_empty() {
            format!("Formatted {part_path} as {}", req.filesystem.display_name())
        } else {
            out
        },
        used_wsl_bridge: false,
    })
}

#[cfg(target_os = "macos")]
fn format_device_os(
    device: &StorageDevice,
    req: &FormatRequest,
    clean_label: &str,
) -> Result<OperationResult, String> {
    use std::process::Command;

    let dev_path = validate_posix_device_path(&device.id)?;
    let fs_arg = match req.filesystem {
        FilesystemType::Fat32 => "FAT32",
        FilesystemType::Exfat => "ExFAT",
        FilesystemType::Ntfs
        | FilesystemType::Ext4
        | FilesystemType::Btrfs
        | FilesystemType::Xfs => {
            return Err(format!(
                "Formatting {} is not natively supported by diskutil on macOS",
                req.filesystem.display_name()
            ));
        }
    };
    let scheme_arg = match req.partition_scheme {
        PartitionScheme::Gpt => "GPT",
        PartitionScheme::Mbr => "MBR",
        PartitionScheme::Raw => unreachable!("Raw already rejected"),
    };
    let vol_name = if clean_label.is_empty() {
        "UNTITLED"
    } else {
        clean_label
    };

    let output = Command::new("diskutil")
        .args(["eraseDisk", fs_arg, vol_name, scheme_arg, dev_path])
        .output()
        .map_err(|err| format!("Failed to invoke diskutil eraseDisk: {err}"))?;

    let stdout = String::from_utf8_lossy(&output.stdout).trim().to_string();
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
        let detail = if stderr.is_empty() { stdout } else { stderr };
        return Err(if detail.is_empty() {
            format!("diskutil eraseDisk exited with status {}", output.status)
        } else {
            format!("diskutil eraseDisk failed: {detail}")
        });
    }

    Ok(OperationResult {
        success: true,
        device_id: device.id.clone(),
        summary: format!(
            "Formatted {} as {} ({scheme_arg})",
            device.name,
            req.filesystem.display_name()
        ),
        details: stdout,
        used_wsl_bridge: false,
    })
}

#[cfg(not(any(target_os = "windows", target_os = "linux", target_os = "macos")))]
fn format_device_os(
    _device: &StorageDevice,
    _req: &FormatRequest,
    _clean_label: &str,
) -> Result<OperationResult, String> {
    Err(format!(
        "Device formatting is not supported on OS '{}'",
        std::env::consts::OS
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn removable_usb() -> StorageDevice {
        StorageDevice {
            id: r"\\.\PhysicalDrive2".into(),
            name: "SanDisk USB".into(),
            bus_type: "USB".into(),
            reported_bytes: 64_000_000_000,
            logical_sector_size: 512,
            removable: true,
            is_system_disk: false,
            mount_points: vec!["E:\\".into()],
            stable_id: None,
        }
    }

    fn system_nvme() -> StorageDevice {
        StorageDevice {
            id: r"\\.\PhysicalDrive0".into(),
            name: "OS NVMe".into(),
            bus_type: "NVMe".into(),
            reported_bytes: 512_000_000_000,
            logical_sector_size: 512,
            removable: false,
            is_system_disk: true,
            mount_points: vec!["C:\\".into()],
            stable_id: None,
        }
    }

    #[test]
    fn accepts_clean_labels_and_valid_cluster_sizes() {
        let usb = removable_usb();
        let req = FormatRequest {
            filesystem: FilesystemType::Fat32,
            label: "  USB_DATA-1 ".into(),
            quick_format: true,
            cluster_size_bytes: Some(4096),
            partition_scheme: PartitionScheme::Mbr,
        };
        assert_eq!(validate_format_request(&usb, &req).unwrap(), "USB_DATA-1");

        let ext4_req = FormatRequest {
            filesystem: FilesystemType::Ext4,
            label: "BACKUP_EXT4_16CH".into(),
            quick_format: false,
            cluster_size_bytes: None,
            partition_scheme: PartitionScheme::Gpt,
        };
        assert_eq!(
            validate_format_request(&usb, &ext4_req).unwrap(),
            "BACKUP_EXT4_16CH"
        );
    }

    #[test]
    fn rejects_shell_injection_characters_and_overlength_labels() {
        let usb = removable_usb();
        for bad_label in [
            "USB;rm -rf",
            "A|B",
            "A&B",
            "$(whoami)",
            "`id`",
            "O'Reilly",
            "\"quoted\"",
            "dir\\name",
            "dir/name",
        ] {
            let req = FormatRequest {
                filesystem: FilesystemType::Exfat,
                label: bad_label.into(),
                quick_format: true,
                cluster_size_bytes: None,
                partition_scheme: PartitionScheme::Gpt,
            };
            let err = validate_format_request(&usb, &req).unwrap_err();
            assert!(
                err.contains("disallowed character"),
                "expected injection rejection for '{bad_label}', got: {err}"
            );
        }

        let too_long_fat32 = FormatRequest {
            filesystem: FilesystemType::Fat32,
            label: "TWELVE_CHARS".into(),
            quick_format: true,
            cluster_size_bytes: None,
            partition_scheme: PartitionScheme::Mbr,
        };
        let err_fat = validate_format_request(&usb, &too_long_fat32).unwrap_err();
        assert!(err_fat.contains("11 characters"));

        let too_long_ext4 = FormatRequest {
            filesystem: FilesystemType::Ext4,
            label: "SEVENTEEN_CHARS_1".into(),
            quick_format: true,
            cluster_size_bytes: None,
            partition_scheme: PartitionScheme::Gpt,
        };
        let err_ext4 = validate_format_request(&usb, &too_long_ext4).unwrap_err();
        assert!(err_ext4.contains("16 characters"));
    }

    #[test]
    fn rejects_invalid_cluster_sizes_and_raw_partition_scheme() {
        let usb = removable_usb();
        for bad_cluster in [256, 1500, 131_072] {
            let req = FormatRequest {
                filesystem: FilesystemType::Ntfs,
                label: "DATA".into(),
                quick_format: true,
                cluster_size_bytes: Some(bad_cluster),
                partition_scheme: PartitionScheme::Gpt,
            };
            let err = validate_format_request(&usb, &req).unwrap_err();
            assert!(err.contains("Cluster size"));
        }

        let raw_req = FormatRequest {
            filesystem: FilesystemType::Exfat,
            label: "DATA".into(),
            quick_format: true,
            cluster_size_bytes: None,
            partition_scheme: PartitionScheme::Raw,
        };
        let err_raw = validate_format_request(&usb, &raw_req).unwrap_err();
        assert!(err_raw.contains("raw"));
    }

    #[test]
    fn format_device_refuses_system_disk_before_any_os_calls() {
        let sys_disk = system_nvme();
        for fs in [
            FilesystemType::Fat32,
            FilesystemType::Exfat,
            FilesystemType::Ntfs,
            FilesystemType::Ext4,
            FilesystemType::Btrfs,
            FilesystemType::Xfs,
        ] {
            let req = FormatRequest {
                filesystem: fs,
                label: "SYS".into(),
                quick_format: true,
                cluster_size_bytes: None,
                partition_scheme: PartitionScheme::Gpt,
            };
            let err = format_device(&sys_disk, &req).unwrap_err();
            assert!(err.contains("Refusing destructive operation"));
        }
    }

    #[test]
    fn serializes_format_request_and_operation_result_in_camel_case() {
        let req = FormatRequest {
            filesystem: FilesystemType::Ext4,
            label: "LINUX_USB".into(),
            quick_format: true,
            cluster_size_bytes: Some(4096),
            partition_scheme: PartitionScheme::Gpt,
        };
        let req_json = serde_json::to_value(&req).unwrap();
        assert_eq!(req_json["filesystem"], "ext4");
        assert_eq!(req_json["label"], "LINUX_USB");
        assert_eq!(req_json["quickFormat"], true);
        assert_eq!(req_json["clusterSizeBytes"], 4096);
        assert_eq!(req_json["partitionScheme"], "gpt");

        let roundtrip: FormatRequest = serde_json::from_value(req_json).unwrap();
        assert_eq!(roundtrip, req);

        let res = OperationResult {
            success: true,
            device_id: r"\\.\PhysicalDrive2".into(),
            summary: "Formatted USB as ext4".into(),
            details: "mkfs.ext4 ok".into(),
            used_wsl_bridge: true,
        };
        let res_json = serde_json::to_value(&res).unwrap();
        assert_eq!(res_json["success"], true);
        assert_eq!(res_json["deviceId"], r"\\.\PhysicalDrive2");
        assert_eq!(res_json["summary"], "Formatted USB as ext4");
        assert_eq!(res_json["details"], "mkfs.ext4 ok");
        assert_eq!(res_json["usedWslBridge"], true);
    }

    #[test]
    fn linux_partition_path_handles_sd_and_nvme_names() {
        assert_eq!(linux_partition_path("/dev/sdb", 1), "/dev/sdb1");
        assert_eq!(linux_partition_path("/dev/nvme0n1", 1), "/dev/nvme0n1p1");
    }
}
