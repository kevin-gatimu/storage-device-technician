//! Advanced partition management operations, pure validators, and raw block device cloning.

use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Instant;

use serde::{Deserialize, Serialize};

use crate::storage::{
    StorageDevice, assert_destructive_allowed,
    format::{FilesystemType, OperationResult},
    format_bytes,
    identity::owns_drive_letter,
    imaging::{ImagePhase, ImageProgressEvent},
    partition::PartitionScheme,
    verify::{AlignedBuf, BlockDevice},
};

#[cfg(target_os = "windows")]
use crate::storage::{
    partition::{SET_PARTITION_STYLE_PS, parse_windows_disk_number},
    wsl::{WslAttachedDisk, decode_wsl_output, detect_wsl_capabilities},
};

#[cfg(any(target_os = "linux", target_os = "macos"))]
use crate::storage::partition::validate_posix_device_path;

#[cfg(target_os = "windows")]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

/// Minimum partition size (16 MiB) enforced across create, resize, and quick-partition operations.
pub const MIN_PARTITION_BYTES: u64 = 16 * 1024 * 1024;

/// Streaming chunk size (1 MiB) for raw block device cloning.
const CLONE_CHUNK_BYTES: usize = 1024 * 1024;

/// Maximum label prefix length for quick-partitioning so `<prefix><index>` fits FAT32 (11 chars).
const MAX_LABEL_PREFIX_LEN: usize = 10;

/// Request parameters for creating and formatting a new partition on a device.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CreatePartitionRequest {
    pub size_bytes: u64,
    pub filesystem: FilesystemType,
    pub label: String,
    pub drive_letter: Option<String>,
}

/// Request parameters for wiping and quick-partitioning a disk into equal aligned partitions.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct QuickPartitionRequest {
    pub scheme: PartitionScheme,
    pub count: u32,
    pub filesystem: FilesystemType,
    pub label_prefix: String,
}

/// Request parameters for updating a partition's drive letter, volume label, or hidden flag.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PartitionMetadataRequest {
    pub partition_index: u32,
    pub drive_letter: Option<String>,
    pub label: Option<String>,
    pub hidden: Option<bool>,
}

/// Partition table or filesystem conversion action.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum ConvertAction {
    ToGpt,
    ToMbr,
    RebuildMbr,
    Fat32ToNtfs,
}

/// BitLocker status inspection or decryption action.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum BitLockerAction {
    Status,
    Disable,
}

fn fs_display_name(fs: FilesystemType) -> &'static str {
    match fs {
        FilesystemType::Fat32 => "FAT32",
        FilesystemType::Exfat => "exFAT",
        FilesystemType::Ntfs => "NTFS",
        FilesystemType::Ext4 => "ext4",
        FilesystemType::Btrfs => "btrfs",
        FilesystemType::Xfs => "xfs",
    }
}

fn fs_max_label_len(fs: FilesystemType) -> usize {
    match fs {
        FilesystemType::Fat32 => 11,
        FilesystemType::Exfat => 15,
        FilesystemType::Ntfs => 32,
        FilesystemType::Ext4 | FilesystemType::Btrfs => 16,
        FilesystemType::Xfs => 12,
    }
}

fn validate_safe_label(raw: &str, max_len: usize, field_name: &str) -> Result<String, String> {
    let trimmed = raw.trim();
    if let Some(bad_char) = trimmed
        .chars()
        .find(|&c| !(c.is_ascii_alphanumeric() || c == ' ' || c == '-' || c == '_'))
    {
        return Err(format!(
            "{field_name} contains disallowed character '{bad_char}'; only ASCII letters, digits, spaces, '-', and '_' are allowed"
        ));
    }
    if trimmed.len() > max_len {
        return Err(format!(
            "{field_name} '{trimmed}' ({} chars) exceeds maximum length of {max_len} characters",
            trimmed.len()
        ));
    }
    Ok(trimmed.to_string())
}

/// Validates and normalizes a single ASCII drive letter (`A`..=`Z`) to uppercase.
pub fn validate_drive_letter(letter: &str) -> Result<char, String> {
    let trimmed = letter.trim();
    let mut chars = trimmed.chars();
    let Some(ch) = chars.next() else {
        return Err("Drive letter cannot be empty".to_string());
    };
    if chars.next().is_some() || !ch.is_ascii_alphabetic() {
        return Err(format!(
            "Invalid drive letter '{letter}'; expected a single ASCII letter A-Z"
        ));
    }
    Ok(ch.to_ascii_uppercase())
}

/// Validates a quick-partition request, enforcing `assert_destructive_allowed` and bounds.
pub fn validate_quick_partition(
    device: &StorageDevice,
    req: &QuickPartitionRequest,
) -> Result<(), String> {
    assert_destructive_allowed(device)?;

    if req.scheme == PartitionScheme::Raw {
        return Err("Cannot quick-partition with scheme 'raw'; choose 'gpt' or 'mbr'".to_string());
    }

    if !(1..=8).contains(&req.count) {
        return Err(format!(
            "Quick-partition count {} is out of range; choose between 1 and 8 partitions",
            req.count
        ));
    }

    validate_safe_label(&req.label_prefix, MAX_LABEL_PREFIX_LEN, "Label prefix")?;

    let required = u64::from(req.count).saturating_mul(MIN_PARTITION_BYTES);
    if device.reported_bytes < required {
        return Err(format!(
            "Device '{}' ({}) is too small for {} partitions of at least {} ({} required)",
            device.name,
            format_bytes(device.reported_bytes),
            req.count,
            format_bytes(MIN_PARTITION_BYTES),
            format_bytes(required)
        ));
    }

    Ok(())
}

/// Validates a partition merge request, requiring non-system disk and adjacent indices (`secondary == primary + 1`).
pub fn validate_merge_request(
    device: &StorageDevice,
    primary_index: u32,
    secondary_index: u32,
) -> Result<(), String> {
    assert_destructive_allowed(device)?;

    if primary_index < 1 || secondary_index < 1 {
        return Err("Partition indices must be >= 1".to_string());
    }
    if primary_index == secondary_index {
        return Err(format!(
            "Cannot merge partition {primary_index} with itself"
        ));
    }
    if primary_index.checked_add(1) != Some(secondary_index) {
        return Err(format!(
            "Partitions {primary_index} and {secondary_index} are not adjacent; secondary partition index must be primary + 1"
        ));
    }

    Ok(())
}

/// Validates a partition resize request (`partition_index >= 1`, `new_size_bytes >= 16 MiB`, within disk capacity).
pub fn validate_resize_request(
    device: &StorageDevice,
    partition_index: u32,
    new_size_bytes: u64,
) -> Result<(), String> {
    if partition_index < 1 {
        return Err("Partition index must be >= 1".to_string());
    }
    if new_size_bytes < MIN_PARTITION_BYTES {
        return Err(format!(
            "Requested partition size ({}) is below the minimum of {}",
            format_bytes(new_size_bytes),
            format_bytes(MIN_PARTITION_BYTES)
        ));
    }
    if new_size_bytes > device.reported_bytes {
        return Err(format!(
            "Requested partition size ({new_size_bytes} bytes) exceeds device '{}' capacity ({} bytes)",
            device.name, device.reported_bytes
        ));
    }
    Ok(())
}

fn device_ids_equal(a: &str, b: &str) -> bool {
    let ta = a.trim();
    let tb = b.trim();
    if cfg!(target_os = "windows") {
        ta.eq_ignore_ascii_case(tb)
    } else {
        ta == tb
    }
}

/// Validates a raw block-device clone request, protecting system targets, same-device clones, and undersized targets.
pub fn validate_clone_request(
    source: &StorageDevice,
    target: &StorageDevice,
) -> Result<(), String> {
    assert_destructive_allowed(target)?;

    if device_ids_equal(&source.id, &target.id) {
        return Err(format!(
            "Refusing clone: source and target device cannot be the same ('{}')",
            source.id
        ));
    }
    if source.reported_bytes == 0 {
        return Err(format!(
            "Source device '{}' has reported capacity of 0 bytes",
            source.id
        ));
    }
    if target.reported_bytes < source.reported_bytes {
        return Err(format!(
            "Target device '{}' ({} bytes) is smaller than source device '{}' ({} bytes)",
            target.name, target.reported_bytes, source.name, source.reported_bytes
        ));
    }
    Ok(())
}

fn validate_create_request(
    device: &StorageDevice,
    req: &CreatePartitionRequest,
) -> Result<(String, Option<char>), String> {
    assert_destructive_allowed(device)?;

    if req.size_bytes < MIN_PARTITION_BYTES {
        return Err(format!(
            "Requested partition size ({}) is below the minimum of {}",
            format_bytes(req.size_bytes),
            format_bytes(MIN_PARTITION_BYTES)
        ));
    }
    if req.size_bytes > device.reported_bytes {
        return Err(format!(
            "Requested partition size ({} bytes) exceeds device '{}' capacity ({} bytes)",
            req.size_bytes, device.name, device.reported_bytes
        ));
    }

    let clean_label =
        validate_safe_label(&req.label, fs_max_label_len(req.filesystem), "Volume label")?;

    let drive_letter = match req.drive_letter.as_deref() {
        Some(raw) if !raw.trim().is_empty() => {
            let ch = validate_drive_letter(raw)?;
            if ch == 'C' {
                return Err("Refusing to assign reserved system drive letter 'C:'".to_string());
            }
            Some(ch)
        }
        _ => None,
    };

    Ok((clean_label, drive_letter))
}

fn validate_metadata_request(
    device: &StorageDevice,
    req: &PartitionMetadataRequest,
) -> Result<(Option<char>, Option<String>), String> {
    if req.partition_index < 1 {
        return Err("Partition index must be >= 1".to_string());
    }
    if req.drive_letter.is_none() && req.label.is_none() && req.hidden.is_none() {
        return Err(
            "No metadata changes requested; provide driveLetter, label, or hidden".to_string(),
        );
    }

    if device.is_system_disk && req.hidden == Some(true) {
        return Err("Refusing to hide a partition on a system disk".to_string());
    }

    let letter = match req.drive_letter.as_deref() {
        Some(raw) if !raw.trim().is_empty() => {
            let ch = validate_drive_letter(raw)?;
            if ch == 'C' || device.is_system_disk {
                return Err(format!(
                    "Refusing to reassign drive letter '{ch}:' on protected/system partition"
                ));
            }
            Some(ch)
        }
        _ => None,
    };

    let label = match req.label.as_deref() {
        Some(raw) => Some(validate_safe_label(raw, 32, "Volume label")?),
        None => None,
    };

    Ok((letter, label))
}

#[cfg(target_os = "windows")]
fn command_error_detail(stdout: &[u8], stderr: &[u8]) -> String {
    let err = String::from_utf8_lossy(stderr).trim().to_string();
    if !err.is_empty() {
        return err;
    }
    String::from_utf8_lossy(stdout).trim().to_string()
}

#[cfg(target_os = "windows")]
fn run_powershell_env(
    script: &str,
    envs: &[(&str, String)],
    context: &str,
) -> Result<String, String> {
    use std::os::windows::process::CommandExt;
    use std::process::Command;

    let mut cmd = Command::new("powershell");
    cmd.args(["-NoProfile", "-NonInteractive", "-Command", script])
        .creation_flags(CREATE_NO_WINDOW);
    for (k, v) in envs {
        cmd.env(k, v);
    }

    let output = cmd
        .output()
        .map_err(|err| format!("Failed to invoke PowerShell for {context}: {err}"))?;

    let stdout = String::from_utf8_lossy(&output.stdout).trim().to_string();
    if !output.status.success() {
        let detail = command_error_detail(&output.stdout, &output.stderr);
        return Err(if detail.is_empty() {
            format!("{context} failed with exit status {}", output.status)
        } else {
            format!("{context} failed: {detail}")
        });
    }

    Ok(stdout)
}

#[cfg(target_os = "windows")]
fn run_windows_tool(
    program: &str,
    args: &[&str],
    context: &str,
) -> Result<(Option<i32>, String, String), String> {
    use std::os::windows::process::CommandExt;
    use std::process::Command;

    let output = Command::new(program)
        .args(args)
        .creation_flags(CREATE_NO_WINDOW)
        .output()
        .map_err(|err| format!("Failed to invoke {program} for {context}: {err}"))?;

    let stdout = String::from_utf8_lossy(&output.stdout).trim().to_string();
    let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
    Ok((output.status.code(), stdout, stderr))
}

#[cfg(target_os = "windows")]
fn windows_native_fs_arg(fs: FilesystemType) -> Result<&'static str, String> {
    match fs {
        FilesystemType::Fat32 => Ok("FAT32"),
        FilesystemType::Exfat => Ok("exFAT"),
        FilesystemType::Ntfs => Ok("NTFS"),
        FilesystemType::Ext4 | FilesystemType::Btrfs | FilesystemType::Xfs => Err(format!(
            "Windows native partition formatting does not support {}; use FAT32, exFAT, or NTFS",
            fs_display_name(fs)
        )),
    }
}

#[cfg(target_os = "windows")]
fn resolve_partition_drive_letter(disk_number: u32, part_number: u32) -> Result<char, String> {
    let script = r#"
$ErrorActionPreference = 'Stop'
$part = Get-Partition -DiskNumber ([uint32]$env:SDT_DISK_NUMBER) -PartitionNumber ([uint32]$env:SDT_PART_NUMBER)
if (-not $part.DriveLetter -or [int][char]$part.DriveLetter -lt 65) {
  throw "Partition $($env:SDT_PART_NUMBER) does not have a drive letter assigned"
}
([string]$part.DriveLetter).ToUpperInvariant()
"#;
    let out = run_powershell_env(
        script,
        &[
            ("SDT_DISK_NUMBER", disk_number.to_string()),
            ("SDT_PART_NUMBER", part_number.to_string()),
        ],
        "drive letter lookup",
    )?;
    validate_drive_letter(&out)
}

#[cfg(target_os = "linux")]
fn linux_partition_path(disk_path: &str, part_num: u32) -> String {
    if disk_path.ends_with(|c: char| c.is_ascii_digit()) {
        format!("{disk_path}p{part_num}")
    } else {
        format!("{disk_path}{part_num}")
    }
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

#[cfg(target_os = "macos")]
fn macos_partition_slice(disk_path: &str, part_num: u32) -> String {
    let trimmed = disk_path.trim_end_matches('/');
    format!("{trimmed}s{part_num}")
}

#[cfg(target_os = "macos")]
fn run_macos_cmd(prog: &str, args: &[&str]) -> Result<String, String> {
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

/// Creates and formats a new partition on a non-system storage device.
pub fn create_partition(
    device: &StorageDevice,
    req: &CreatePartitionRequest,
) -> Result<OperationResult, String> {
    let (clean_label, drive_letter) = validate_create_request(device, req)?;
    create_partition_os(device, req, &clean_label, drive_letter)
}

#[cfg(target_os = "windows")]
fn create_partition_os(
    device: &StorageDevice,
    req: &CreatePartitionRequest,
    clean_label: &str,
    drive_letter: Option<char>,
) -> Result<OperationResult, String> {
    let disk_number = parse_windows_disk_number(&device.id)?;
    let fs_arg = windows_native_fs_arg(req.filesystem)?;

    let script = r#"
$ErrorActionPreference = 'Stop'
$diskNum = [uint32]$env:SDT_DISK_NUMBER
$reqSize = [uint64]$env:SDT_SIZE_BYTES
$fs = $env:SDT_FS
$label = $env:SDT_LABEL
$dl = $env:SDT_DRIVE_LETTER
$disk = Get-Disk -Number $diskNum
if ($disk.PartitionStyle -eq 'RAW') {
  Set-SdtPartitionStyle $diskNum 'GPT'
  $disk = Get-Disk -Number $diskNum
}
$free = [uint64]$disk.LargestFreeExtent
if ($free -eq 0) {
  throw "No unallocated space available on disk $diskNum"
}
$partParams = @{ DiskNumber = $diskNum }
if ($reqSize -ge $free -or ($free - $reqSize) -lt 1048576) {
  $partParams['UseMaximumSize'] = $true
} else {
  $partParams['Size'] = $reqSize
}
if ($dl -and $dl.Length -eq 1) {
  $partParams['DriveLetter'] = $dl
} else {
  $partParams['AssignDriveLetter'] = $true
}
$part = New-Partition @partParams
$fmtParams = @{
  Partition = $part
  FileSystem = $fs
  Confirm = $false
}
if ($label) {
  $fmtParams['NewFileSystemLabel'] = $label
}
$vol = Format-Volume @fmtParams
[PSCustomObject]@{
  PartitionNumber = $part.PartitionNumber
  DriveLetter = if ($vol.DriveLetter) { [string]$vol.DriveLetter } else { $null }
  FileSystem = [string]$vol.FileSystem
  Size = [uint64]$part.Size
} | ConvertTo-Json -Compress
"#;

    let dl_env = drive_letter.map(|c| c.to_string()).unwrap_or_default();
    let out = run_powershell_env(
        &format!("{SET_PARTITION_STYLE_PS}{script}"),
        &[
            ("SDT_DISK_NUMBER", disk_number.to_string()),
            ("SDT_SIZE_BYTES", req.size_bytes.to_string()),
            ("SDT_FS", fs_arg.to_string()),
            ("SDT_LABEL", clean_label.to_string()),
            ("SDT_DRIVE_LETTER", dl_env),
        ],
        "create partition",
    )?;

    Ok(OperationResult {
        success: true,
        device_id: device.id.clone(),
        summary: format!(
            "Created {} partition on {}",
            fs_display_name(req.filesystem),
            device.name
        ),
        details: if out.is_empty() {
            format!(
                "Created and formatted {} partition ({}) on {}",
                fs_display_name(req.filesystem),
                format_bytes(req.size_bytes),
                device.id
            )
        } else {
            out
        },
        used_wsl_bridge: false,
    })
}

#[cfg(target_os = "linux")]
fn create_partition_os(
    device: &StorageDevice,
    req: &CreatePartitionRequest,
    clean_label: &str,
    _drive_letter: Option<char>,
) -> Result<OperationResult, String> {
    let dev_path = validate_posix_device_path(&device.id)?;
    let size_mib = (req.size_bytes / (1024 * 1024)).max(16);

    let before_out = run_linux_cmd("parted", &["-ms", dev_path, "unit", "MiB", "print", "free"])?;
    let mut start_mib: Option<u64> = None;
    for line in before_out.lines() {
        let cols: Vec<&str> = line.split(':').collect();
        if cols.len() >= 5 && cols[4].trim().starts_with("free") {
            let free_start = cols[1]
                .trim()
                .trim_end_matches("MiB")
                .parse::<f64>()
                .unwrap_or(0.0);
            let free_size = cols[3]
                .trim()
                .trim_end_matches("MiB")
                .parse::<f64>()
                .unwrap_or(0.0);
            if free_size >= size_mib as f64 {
                start_mib = Some((free_start.ceil() as u64).max(1));
                break;
            }
        }
    }
    let start = start_mib.ok_or_else(|| {
        format!(
            "No unallocated space of {} found on {dev_path}",
            format_bytes(size_mib * 1024 * 1024)
        )
    })?;
    let end = start.saturating_add(size_mib);
    let start_arg = format!("{start}MiB");
    let end_arg = format!("{end}MiB");

    run_linux_cmd(
        "parted",
        &[
            "-s", "-a", "optimal", dev_path, "mkpart", "primary", &start_arg, &end_arg,
        ],
    )?;

    let after_out = run_linux_cmd("parted", &["-ms", dev_path, "print"])?;
    let new_part_num = after_out
        .lines()
        .filter_map(|line| line.split(':').next()?.trim().parse::<u32>().ok())
        .max()
        .unwrap_or(1);

    let part_path = linux_partition_path(dev_path, new_part_num);
    let mut args: Vec<String> = Vec::new();
    let prog = match req.filesystem {
        FilesystemType::Fat32 => {
            args.extend(["-F".to_string(), "32".to_string()]);
            if !clean_label.is_empty() {
                args.extend(["-n".to_string(), clean_label.to_string()]);
            }
            "mkfs.vfat"
        }
        FilesystemType::Exfat => {
            if !clean_label.is_empty() {
                args.extend(["-n".to_string(), clean_label.to_string()]);
            }
            "mkfs.exfat"
        }
        FilesystemType::Ntfs => {
            args.push("-Q".to_string());
            if !clean_label.is_empty() {
                args.extend(["-L".to_string(), clean_label.to_string()]);
            }
            "mkfs.ntfs"
        }
        FilesystemType::Ext4 => {
            args.push("-F".to_string());
            if !clean_label.is_empty() {
                args.extend(["-L".to_string(), clean_label.to_string()]);
            }
            "mkfs.ext4"
        }
        FilesystemType::Btrfs => {
            args.push("-f".to_string());
            if !clean_label.is_empty() {
                args.extend(["-L".to_string(), clean_label.to_string()]);
            }
            "mkfs.btrfs"
        }
        FilesystemType::Xfs => {
            args.push("-f".to_string());
            if !clean_label.is_empty() {
                args.extend(["-L".to_string(), clean_label.to_string()]);
            }
            "mkfs.xfs"
        }
    };
    args.push(part_path.clone());
    let arg_refs: Vec<&str> = args.iter().map(String::as_str).collect();
    let mkfs_out = run_linux_cmd(prog, &arg_refs)?;

    Ok(OperationResult {
        success: true,
        device_id: device.id.clone(),
        summary: format!(
            "Created {} partition {} on {}",
            fs_display_name(req.filesystem),
            part_path,
            device.name
        ),
        details: if mkfs_out.is_empty() {
            format!("Created and formatted {part_path}")
        } else {
            mkfs_out
        },
        used_wsl_bridge: false,
    })
}

#[cfg(target_os = "macos")]
fn create_partition_os(
    device: &StorageDevice,
    req: &CreatePartitionRequest,
    clean_label: &str,
    _drive_letter: Option<char>,
) -> Result<OperationResult, String> {
    let dev_path = validate_posix_device_path(&device.id)?;
    let fs_arg = match req.filesystem {
        FilesystemType::Fat32 => "FAT32",
        FilesystemType::Exfat => "ExFAT",
        FilesystemType::Ntfs
        | FilesystemType::Ext4
        | FilesystemType::Btrfs
        | FilesystemType::Xfs => {
            return Err(format!(
                "Creating {} partitions is not natively supported by diskutil on macOS",
                fs_display_name(req.filesystem)
            ));
        }
    };
    let vol_name = if clean_label.is_empty() {
        "UNTITLED"
    } else {
        clean_label
    };
    let size_arg = format!("{}B", req.size_bytes);
    let out = run_macos_cmd(
        "diskutil",
        &["addPartition", dev_path, fs_arg, vol_name, &size_arg],
    )?;

    Ok(OperationResult {
        success: true,
        device_id: device.id.clone(),
        summary: format!(
            "Created {} partition on {}",
            fs_display_name(req.filesystem),
            device.name
        ),
        details: out,
        used_wsl_bridge: false,
    })
}

#[cfg(not(any(target_os = "windows", target_os = "linux", target_os = "macos")))]
fn create_partition_os(
    _device: &StorageDevice,
    _req: &CreatePartitionRequest,
    _clean_label: &str,
    _drive_letter: Option<char>,
) -> Result<OperationResult, String> {
    Err(format!(
        "Partition creation is not supported on OS '{}'",
        std::env::consts::OS
    ))
}

/// Deletes a single partition on a non-system storage device.
pub fn delete_partition(
    device: &StorageDevice,
    partition_index: u32,
) -> Result<OperationResult, String> {
    assert_destructive_allowed(device)?;
    if partition_index < 1 {
        return Err("Partition index must be >= 1".to_string());
    }
    delete_partition_os(device, partition_index)
}

#[cfg(target_os = "windows")]
fn delete_partition_os(
    device: &StorageDevice,
    partition_index: u32,
) -> Result<OperationResult, String> {
    let disk_number = parse_windows_disk_number(&device.id)?;
    let script = r#"
$ErrorActionPreference = 'Stop'
Remove-Partition -DiskNumber ([uint32]$env:SDT_DISK_NUMBER) -PartitionNumber ([uint32]$env:SDT_PART_NUMBER) -Confirm:$false
"#;
    run_powershell_env(
        script,
        &[
            ("SDT_DISK_NUMBER", disk_number.to_string()),
            ("SDT_PART_NUMBER", partition_index.to_string()),
        ],
        "delete partition",
    )?;

    Ok(OperationResult {
        success: true,
        device_id: device.id.clone(),
        summary: format!("Deleted partition {partition_index} on {}", device.name),
        details: format!(
            "Removed partition {partition_index} from disk {disk_number} ({})",
            device.id
        ),
        used_wsl_bridge: false,
    })
}

#[cfg(target_os = "linux")]
fn delete_partition_os(
    device: &StorageDevice,
    partition_index: u32,
) -> Result<OperationResult, String> {
    let dev_path = validate_posix_device_path(&device.id)?;
    let idx_str = partition_index.to_string();
    let out = run_linux_cmd("parted", &["-s", dev_path, "rm", &idx_str])?;
    Ok(OperationResult {
        success: true,
        device_id: device.id.clone(),
        summary: format!("Deleted partition {partition_index} on {}", device.name),
        details: if out.is_empty() {
            format!("Executed `parted -s {dev_path} rm {partition_index}`")
        } else {
            out
        },
        used_wsl_bridge: false,
    })
}

#[cfg(target_os = "macos")]
fn delete_partition_os(
    device: &StorageDevice,
    partition_index: u32,
) -> Result<OperationResult, String> {
    let dev_path = validate_posix_device_path(&device.id)?;
    let slice = macos_partition_slice(dev_path, partition_index);
    let out = run_macos_cmd("diskutil", &["eraseVolume", "free", "free", &slice])?;
    Ok(OperationResult {
        success: true,
        device_id: device.id.clone(),
        summary: format!("Deleted partition {partition_index} on {}", device.name),
        details: out,
        used_wsl_bridge: false,
    })
}

#[cfg(not(any(target_os = "windows", target_os = "linux", target_os = "macos")))]
fn delete_partition_os(
    _device: &StorageDevice,
    _partition_index: u32,
) -> Result<OperationResult, String> {
    Err(format!(
        "Partition deletion is not supported on OS '{}'",
        std::env::consts::OS
    ))
}

/// Resizes (extends or shrinks) an existing partition.
pub fn resize_partition(
    device: &StorageDevice,
    partition_index: u32,
    new_size_bytes: u64,
) -> Result<OperationResult, String> {
    validate_resize_request(device, partition_index, new_size_bytes)?;
    resize_partition_os(device, partition_index, new_size_bytes)
}

#[cfg(target_os = "windows")]
fn resize_partition_os(
    device: &StorageDevice,
    partition_index: u32,
    new_size_bytes: u64,
) -> Result<OperationResult, String> {
    let disk_number = parse_windows_disk_number(&device.id)?;
    let script = r#"
$ErrorActionPreference = 'Stop'
$diskNum = [uint32]$env:SDT_DISK_NUMBER
$partNum = [uint32]$env:SDT_PART_NUMBER
$targetSize = [uint64]$env:SDT_NEW_SIZE
$supported = Get-PartitionSupportedSize -DiskNumber $diskNum -PartitionNumber $partNum
if ($targetSize -gt [uint64]$supported.SizeMax) {
  $targetSize = [uint64]$supported.SizeMax
}
if ($targetSize -lt [uint64]$supported.SizeMin) {
  throw "Requested size ($targetSize bytes) is below minimum supported partition size ($($supported.SizeMin) bytes)"
}
Resize-Partition -DiskNumber $diskNum -PartitionNumber $partNum -Size $targetSize
$updated = Get-Partition -DiskNumber $diskNum -PartitionNumber $partNum
[PSCustomObject]@{
  PartitionNumber = $updated.PartitionNumber
  Size = [uint64]$updated.Size
} | ConvertTo-Json -Compress
"#;

    let out = run_powershell_env(
        script,
        &[
            ("SDT_DISK_NUMBER", disk_number.to_string()),
            ("SDT_PART_NUMBER", partition_index.to_string()),
            ("SDT_NEW_SIZE", new_size_bytes.to_string()),
        ],
        "resize partition",
    )?;

    Ok(OperationResult {
        success: true,
        device_id: device.id.clone(),
        summary: format!(
            "Resized partition {partition_index} on {} to {}",
            device.name,
            format_bytes(new_size_bytes),
        ),
        details: out,
        used_wsl_bridge: false,
    })
}

#[cfg(target_os = "linux")]
fn resize_partition_os(
    device: &StorageDevice,
    partition_index: u32,
    new_size_bytes: u64,
) -> Result<OperationResult, String> {
    let dev_path = validate_posix_device_path(&device.id)?;
    let idx_str = partition_index.to_string();
    let layout = run_linux_cmd("parted", &["-ms", dev_path, "unit", "B", "print"])?;
    let mut start_bytes: Option<u64> = None;
    for line in layout.lines() {
        let cols: Vec<&str> = line.split(':').collect();
        if cols.len() >= 2 && cols[0].trim() == idx_str {
            let raw = cols[1].trim().trim_end_matches('B');
            start_bytes = raw.parse::<u64>().ok();
            break;
        }
    }
    let start = start_bytes.ok_or_else(|| {
        format!("Could not locate partition {partition_index} start offset on {dev_path}")
    })?;
    let end = start.saturating_add(new_size_bytes).saturating_sub(1);
    let end_arg = format!("{end}B");

    let out = run_linux_cmd(
        "parted",
        &["-s", dev_path, "resizepart", &idx_str, &end_arg],
    )?;
    Ok(OperationResult {
        success: true,
        device_id: device.id.clone(),
        summary: format!(
            "Resized partition {partition_index} on {} to {}",
            device.name,
            format_bytes(new_size_bytes),
        ),
        details: if out.is_empty() {
            format!("Executed `parted -s {dev_path} resizepart {partition_index} {end_arg}`")
        } else {
            out
        },
        used_wsl_bridge: false,
    })
}

#[cfg(target_os = "macos")]
fn resize_partition_os(
    device: &StorageDevice,
    partition_index: u32,
    new_size_bytes: u64,
) -> Result<OperationResult, String> {
    let dev_path = validate_posix_device_path(&device.id)?;
    let slice = macos_partition_slice(dev_path, partition_index);
    let size_arg = format!("{new_size_bytes}B");
    let out = run_macos_cmd("diskutil", &["resizeVolume", &slice, &size_arg])?;
    Ok(OperationResult {
        success: true,
        device_id: device.id.clone(),
        summary: format!(
            "Resized partition {partition_index} on {} to {}",
            device.name,
            format_bytes(new_size_bytes),
        ),
        details: out,
        used_wsl_bridge: false,
    })
}

#[cfg(not(any(target_os = "windows", target_os = "linux", target_os = "macos")))]
fn resize_partition_os(
    _device: &StorageDevice,
    _partition_index: u32,
    _new_size_bytes: u64,
) -> Result<OperationResult, String> {
    Err(format!(
        "Partition resize is not supported on OS '{}'",
        std::env::consts::OS
    ))
}

/// Merges two adjacent partitions (`secondary_index == primary_index + 1`) on a non-system disk.
pub fn merge_partitions(
    device: &StorageDevice,
    primary_index: u32,
    secondary_index: u32,
) -> Result<OperationResult, String> {
    validate_merge_request(device, primary_index, secondary_index)?;
    merge_partitions_os(device, primary_index, secondary_index)
}

#[cfg(target_os = "windows")]
fn merge_partitions_os(
    device: &StorageDevice,
    primary_index: u32,
    secondary_index: u32,
) -> Result<OperationResult, String> {
    let disk_number = parse_windows_disk_number(&device.id)?;
    let script = r#"
$ErrorActionPreference = 'Stop'
$diskNum = [uint32]$env:SDT_DISK_NUMBER
$priNum = [uint32]$env:SDT_PRIMARY_PART
$secNum = [uint32]$env:SDT_SECONDARY_PART
Remove-Partition -DiskNumber $diskNum -PartitionNumber $secNum -Confirm:$false
$supported = Get-PartitionSupportedSize -DiskNumber $diskNum -PartitionNumber $priNum
Resize-Partition -DiskNumber $diskNum -PartitionNumber $priNum -Size ([uint64]$supported.SizeMax)
$updated = Get-Partition -DiskNumber $diskNum -PartitionNumber $priNum
[PSCustomObject]@{
  PartitionNumber = $updated.PartitionNumber
  Size = [uint64]$updated.Size
} | ConvertTo-Json -Compress
"#;

    let out = run_powershell_env(
        script,
        &[
            ("SDT_DISK_NUMBER", disk_number.to_string()),
            ("SDT_PRIMARY_PART", primary_index.to_string()),
            ("SDT_SECONDARY_PART", secondary_index.to_string()),
        ],
        "merge partitions",
    )?;

    Ok(OperationResult {
        success: true,
        device_id: device.id.clone(),
        summary: format!(
            "Merged partition {secondary_index} into partition {primary_index} on {}",
            device.name
        ),
        details: out,
        used_wsl_bridge: false,
    })
}

#[cfg(target_os = "linux")]
fn merge_partitions_os(
    device: &StorageDevice,
    primary_index: u32,
    secondary_index: u32,
) -> Result<OperationResult, String> {
    let dev_path = validate_posix_device_path(&device.id)?;
    let sec_str = secondary_index.to_string();
    let pri_str = primary_index.to_string();

    run_linux_cmd("parted", &["-s", dev_path, "rm", &sec_str])?;
    let out = run_linux_cmd("parted", &["-s", dev_path, "resizepart", &pri_str, "100%"])?;

    Ok(OperationResult {
        success: true,
        device_id: device.id.clone(),
        summary: format!(
            "Merged partition {secondary_index} into partition {primary_index} on {}",
            device.name
        ),
        details: if out.is_empty() {
            format!(
                "Removed partition {secondary_index} and extended partition {primary_index} on {dev_path}"
            )
        } else {
            out
        },
        used_wsl_bridge: false,
    })
}

#[cfg(target_os = "macos")]
fn merge_partitions_os(
    device: &StorageDevice,
    primary_index: u32,
    secondary_index: u32,
) -> Result<OperationResult, String> {
    let dev_path = validate_posix_device_path(&device.id)?;
    let pri_slice = macos_partition_slice(dev_path, primary_index);
    let sec_slice = macos_partition_slice(dev_path, secondary_index);
    let out = run_macos_cmd(
        "diskutil",
        &["mergePartitions", "ExFAT", "MERGED", &pri_slice, &sec_slice],
    )?;
    Ok(OperationResult {
        success: true,
        device_id: device.id.clone(),
        summary: format!(
            "Merged partition {secondary_index} into partition {primary_index} on {}",
            device.name
        ),
        details: out,
        used_wsl_bridge: false,
    })
}

#[cfg(not(any(target_os = "windows", target_os = "linux", target_os = "macos")))]
fn merge_partitions_os(
    _device: &StorageDevice,
    _primary_index: u32,
    _secondary_index: u32,
) -> Result<OperationResult, String> {
    Err(format!(
        "Partition merge is not supported on OS '{}'",
        std::env::consts::OS
    ))
}

/// Clears a non-system disk, initializes GPT/MBR, and creates `count` equal aligned formatted partitions.
pub fn quick_partition_disk(
    device: &StorageDevice,
    req: &QuickPartitionRequest,
) -> Result<OperationResult, String> {
    validate_quick_partition(device, req)?;
    quick_partition_disk_os(device, req)
}

#[cfg(target_os = "windows")]
fn run_wsl_step(args: &[&str]) -> Result<String, String> {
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
fn quick_partition_disk_os(
    device: &StorageDevice,
    req: &QuickPartitionRequest,
) -> Result<OperationResult, String> {
    let prefix = req.label_prefix.trim();
    match req.filesystem {
        FilesystemType::Fat32 | FilesystemType::Exfat | FilesystemType::Ntfs => {
            let disk_number = parse_windows_disk_number(&device.id)?;
            let style = match req.scheme {
                PartitionScheme::Gpt => "GPT",
                PartitionScheme::Mbr => "MBR",
                PartitionScheme::Raw => unreachable!("Raw already rejected"),
            };
            let fs_arg = windows_native_fs_arg(req.filesystem)?;
            let max_len = fs_max_label_len(req.filesystem);

            let script = r#"
$ErrorActionPreference = 'Stop'
$diskNum = [uint32]$env:SDT_DISK_NUMBER
$style = $env:SDT_STYLE
$count = [uint32]$env:SDT_COUNT
$fs = $env:SDT_FS
$prefix = $env:SDT_LABEL_PREFIX
$maxLen = [int]$env:SDT_MAX_LABEL_LEN

$disk = Get-Disk -Number $diskNum
if ($disk.PartitionStyle -ne 'RAW') {
  Clear-Disk -Number $diskNum -RemoveData -RemoveOEM -Confirm:$false
}
Set-SdtPartitionStyle $diskNum $style
$disk = Get-Disk -Number $diskNum
$usable = [uint64]$disk.LargestFreeExtent
$align = [uint64]1048576
$perPart = [uint64]([Math]::Floor(($usable / $count) / $align) * $align)
if ($perPart -lt (16 * $align)) {
  throw "Usable disk space ($usable bytes) is too small for $count aligned partitions"
}

$results = @()
for ($i = 1; $i -le $count; $i++) {
  $partParams = @{ DiskNumber = $diskNum; AssignDriveLetter = $true }
  if ($i -eq $count) {
    $partParams['UseMaximumSize'] = $true
  } else {
    $partParams['Size'] = $perPart
  }
  $part = New-Partition @partParams
  $fmtParams = @{ Partition = $part; FileSystem = $fs; Confirm = $false }
  if ($prefix) {
    $lbl = "$prefix$i"
    if ($lbl.Length -gt $maxLen) { $lbl = $lbl.Substring(0, $maxLen) }
    $fmtParams['NewFileSystemLabel'] = $lbl
  }
  $vol = Format-Volume @fmtParams
  $results += [PSCustomObject]@{
    PartitionNumber = $part.PartitionNumber
    DriveLetter = if ($vol.DriveLetter) { [string]$vol.DriveLetter } else { $null }
    Label = $vol.FileSystemLabel
    Size = [uint64]$part.Size
  }
}
$results | ConvertTo-Json -Compress
"#;

            let out = run_powershell_env(
                &format!("{SET_PARTITION_STYLE_PS}{script}"),
                &[
                    ("SDT_DISK_NUMBER", disk_number.to_string()),
                    ("SDT_STYLE", style.to_string()),
                    ("SDT_COUNT", req.count.to_string()),
                    ("SDT_FS", fs_arg.to_string()),
                    ("SDT_LABEL_PREFIX", prefix.to_string()),
                    ("SDT_MAX_LABEL_LEN", max_len.to_string()),
                ],
                "quick partition",
            )?;

            Ok(OperationResult {
                success: true,
                device_id: device.id.clone(),
                summary: format!(
                    "Quick-partitioned {} into {} {} ({style}) partitions",
                    device.name,
                    req.count,
                    fs_display_name(req.filesystem)
                ),
                details: out,
                used_wsl_bridge: false,
            })
        }
        FilesystemType::Ext4 | FilesystemType::Btrfs | FilesystemType::Xfs => {
            let fs_key = fs_display_name(req.filesystem);
            let caps = detect_wsl_capabilities();
            if !caps.available {
                return Err(format!(
                    "WSL 2 is required to quick-partition with {fs_key} on Windows"
                ));
            }
            if !caps.linux_filesystems.iter().any(|fs| fs == fs_key) {
                return Err(format!(
                    "WSL 2 distribution does not have mkfs.{fs_key} installed"
                ));
            }

            let mut attached = WslAttachedDisk::attach(device)?;
            let linux_disk = attached.linux_device_path().to_string();
            let mklabel = match req.scheme {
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
            for idx in 1..=req.count {
                let start_pct = ((idx - 1) * 100) / req.count;
                let end_pct = (idx * 100) / req.count;
                let start_arg = format!("{start_pct}%");
                let end_arg = format!("{end_pct}%");
                run_wsl_step(&[
                    "--",
                    "parted",
                    "-s",
                    "-a",
                    "optimal",
                    &linux_disk,
                    "mkpart",
                    "primary",
                    &start_arg,
                    &end_arg,
                ])?;
            }

            let max_len = fs_max_label_len(req.filesystem);
            for idx in 1..=req.count {
                let part_path = if linux_disk.ends_with(|c: char| c.is_ascii_digit()) {
                    format!("{linux_disk}p{idx}")
                } else {
                    format!("{linux_disk}{idx}")
                };
                for attempt in 0..5 {
                    if run_wsl_step(&["--", "test", "-b", &part_path]).is_ok() {
                        break;
                    }
                    if attempt < 4 {
                        std::thread::sleep(std::time::Duration::from_millis(200));
                    }
                }
                let lbl = if prefix.is_empty() {
                    String::new()
                } else {
                    let mut s = format!("{prefix}{idx}");
                    s.truncate(max_len);
                    s
                };
                let mut args = vec!["--".to_string()];
                match req.filesystem {
                    FilesystemType::Ext4 => {
                        args.extend(["mkfs.ext4".to_string(), "-F".to_string()]);
                        if !lbl.is_empty() {
                            args.extend(["-L".to_string(), lbl]);
                        }
                    }
                    FilesystemType::Btrfs => {
                        args.extend(["mkfs.btrfs".to_string(), "-f".to_string()]);
                        if !lbl.is_empty() {
                            args.extend(["-L".to_string(), lbl]);
                        }
                    }
                    FilesystemType::Xfs => {
                        args.extend(["mkfs.xfs".to_string(), "-f".to_string()]);
                        if !lbl.is_empty() {
                            args.extend(["-L".to_string(), lbl]);
                        }
                    }
                    _ => unreachable!(),
                }
                args.push(part_path);
                let refs: Vec<&str> = args.iter().map(String::as_str).collect();
                run_wsl_step(&refs)?;
            }

            attached.detach()?;

            Ok(OperationResult {
                success: true,
                device_id: device.id.clone(),
                summary: format!(
                    "Quick-partitioned {} into {} {fs_key} partitions via WSL 2",
                    device.name, req.count
                ),
                details: format!("Created {0} {fs_key} partitions on {linux_disk}", req.count),
                used_wsl_bridge: true,
            })
        }
    }
}

#[cfg(target_os = "linux")]
fn quick_partition_disk_os(
    device: &StorageDevice,
    req: &QuickPartitionRequest,
) -> Result<OperationResult, String> {
    let dev_path = validate_posix_device_path(&device.id)?;
    let mklabel = match req.scheme {
        PartitionScheme::Gpt => "gpt",
        PartitionScheme::Mbr => "msdos",
        PartitionScheme::Raw => unreachable!("Raw already rejected"),
    };
    run_linux_cmd(
        "parted",
        &["-s", "-a", "optimal", dev_path, "mklabel", mklabel],
    )?;

    let prefix = req.label_prefix.trim();
    let max_len = fs_max_label_len(req.filesystem);
    for idx in 1..=req.count {
        let start_pct = ((idx - 1) * 100) / req.count;
        let end_pct = (idx * 100) / req.count;
        let start_arg = format!("{start_pct}%");
        let end_arg = format!("{end_pct}%");
        run_linux_cmd(
            "parted",
            &[
                "-s", "-a", "optimal", dev_path, "mkpart", "primary", &start_arg, &end_arg,
            ],
        )?;

        let part_path = linux_partition_path(dev_path, idx);
        let lbl = if prefix.is_empty() {
            String::new()
        } else {
            let mut s = format!("{prefix}{idx}");
            s.truncate(max_len);
            s
        };
        let mut args: Vec<String> = Vec::new();
        let prog = match req.filesystem {
            FilesystemType::Fat32 => {
                args.extend(["-F".to_string(), "32".to_string()]);
                if !lbl.is_empty() {
                    args.extend(["-n".to_string(), lbl]);
                }
                "mkfs.vfat"
            }
            FilesystemType::Exfat => {
                if !lbl.is_empty() {
                    args.extend(["-n".to_string(), lbl]);
                }
                "mkfs.exfat"
            }
            FilesystemType::Ntfs => {
                args.push("-Q".to_string());
                if !lbl.is_empty() {
                    args.extend(["-L".to_string(), lbl]);
                }
                "mkfs.ntfs"
            }
            FilesystemType::Ext4 => {
                args.push("-F".to_string());
                if !lbl.is_empty() {
                    args.extend(["-L".to_string(), lbl]);
                }
                "mkfs.ext4"
            }
            FilesystemType::Btrfs => {
                args.push("-f".to_string());
                if !lbl.is_empty() {
                    args.extend(["-L".to_string(), lbl]);
                }
                "mkfs.btrfs"
            }
            FilesystemType::Xfs => {
                args.push("-f".to_string());
                if !lbl.is_empty() {
                    args.extend(["-L".to_string(), lbl]);
                }
                "mkfs.xfs"
            }
        };
        args.push(part_path);
        let refs: Vec<&str> = args.iter().map(String::as_str).collect();
        run_linux_cmd(prog, &refs)?;
    }

    Ok(OperationResult {
        success: true,
        device_id: device.id.clone(),
        summary: format!(
            "Quick-partitioned {} into {} {} partitions",
            device.name,
            req.count,
            fs_display_name(req.filesystem)
        ),
        details: format!(
            "Created {} {} partitions on {dev_path}",
            req.count,
            fs_display_name(req.filesystem)
        ),
        used_wsl_bridge: false,
    })
}

#[cfg(target_os = "macos")]
fn quick_partition_disk_os(
    device: &StorageDevice,
    req: &QuickPartitionRequest,
) -> Result<OperationResult, String> {
    let dev_path = validate_posix_device_path(&device.id)?;
    let map_name = match req.scheme {
        PartitionScheme::Gpt => "GPT",
        PartitionScheme::Mbr => "MBR",
        PartitionScheme::Raw => unreachable!("Raw already rejected"),
    };
    let fs_arg = match req.filesystem {
        FilesystemType::Fat32 => "FAT32",
        FilesystemType::Exfat => "ExFAT",
        FilesystemType::Ntfs
        | FilesystemType::Ext4
        | FilesystemType::Btrfs
        | FilesystemType::Xfs => {
            return Err(format!(
                "Quick-partitioning as {} is not natively supported by diskutil on macOS",
                fs_display_name(req.filesystem)
            ));
        }
    };

    let count_str = req.count.to_string();
    let mut args = vec![
        "partitionDisk".to_string(),
        dev_path.to_string(),
        count_str,
        map_name.to_string(),
    ];
    let prefix = req.label_prefix.trim();
    let base_pct = 100 / req.count;
    let remainder = 100 % req.count;
    for idx in 1..=req.count {
        let vol_name = if prefix.is_empty() {
            format!("PART{idx}")
        } else {
            format!("{prefix}{idx}")
        };
        let pct = if idx == req.count {
            base_pct + remainder
        } else {
            base_pct
        };
        args.push(fs_arg.to_string());
        args.push(vol_name);
        args.push(format!("{pct}%"));
    }
    let refs: Vec<&str> = args.iter().map(String::as_str).collect();
    let out = run_macos_cmd("diskutil", &refs)?;

    Ok(OperationResult {
        success: true,
        device_id: device.id.clone(),
        summary: format!(
            "Quick-partitioned {} into {} {} partitions",
            device.name,
            req.count,
            fs_display_name(req.filesystem)
        ),
        details: out,
        used_wsl_bridge: false,
    })
}

#[cfg(not(any(target_os = "windows", target_os = "linux", target_os = "macos")))]
fn quick_partition_disk_os(
    _device: &StorageDevice,
    _req: &QuickPartitionRequest,
) -> Result<OperationResult, String> {
    Err(format!(
        "Quick-partitioning is not supported on OS '{}'",
        std::env::consts::OS
    ))
}

/// Updates a partition's drive letter, volume label, and/or hidden attribute.
pub fn update_partition_metadata(
    device: &StorageDevice,
    req: &PartitionMetadataRequest,
) -> Result<OperationResult, String> {
    let (letter, label) = validate_metadata_request(device, req)?;
    update_partition_metadata_os(
        device,
        req.partition_index,
        letter,
        label.as_deref(),
        req.hidden,
    )
}

#[cfg(target_os = "windows")]
fn update_partition_metadata_os(
    device: &StorageDevice,
    partition_index: u32,
    drive_letter: Option<char>,
    label: Option<&str>,
    hidden: Option<bool>,
) -> Result<OperationResult, String> {
    let disk_number = parse_windows_disk_number(&device.id)?;
    let script = r#"
$ErrorActionPreference = 'Stop'
$diskNum = [uint32]$env:SDT_DISK_NUMBER
$partNum = [uint32]$env:SDT_PART_NUMBER
$dl = $env:SDT_DRIVE_LETTER
$hasLabel = $env:SDT_HAS_LABEL -eq '1'
$label = $env:SDT_LABEL
$hiddenMode = $env:SDT_HIDDEN

$part = Get-Partition -DiskNumber $diskNum -PartitionNumber $partNum
if ($part.DriveLetter -and [string]$part.DriveLetter -eq 'C' -and ($hiddenMode -eq '1' -or ($dl -and $dl.Length -eq 1))) {
  throw "Refusing to hide or reassign system drive C:"
}

$disk = Get-Disk -Number $diskNum
if ($hiddenMode -eq '1') {
  if ($part.DriveLetter -and [int][char]$part.DriveLetter -ge 65) {
    Remove-PartitionAccessPath -DiskNumber $diskNum -PartitionNumber $partNum -AccessPath "$($part.DriveLetter):\" -ErrorAction SilentlyContinue
  }
  if ($disk.PartitionStyle -eq 'GPT') {
    Set-Partition -DiskNumber $diskNum -PartitionNumber $partNum -IsHidden $true
  }
} elseif ($hiddenMode -eq '0') {
  if ($disk.PartitionStyle -eq 'GPT') {
    Set-Partition -DiskNumber $diskNum -PartitionNumber $partNum -IsHidden $false
  }
}

if ($dl -and $dl.Length -eq 1) {
  Set-Partition -DiskNumber $diskNum -PartitionNumber $partNum -NewDriveLetter $dl
}

if ($hasLabel) {
  $part = Get-Partition -DiskNumber $diskNum -PartitionNumber $partNum
  $vol = $part | Get-Volume -ErrorAction SilentlyContinue | Select-Object -First 1
  if (-not $vol) {
    throw "No mounted volume found on partition $partNum to rename"
  }
  Set-Volume -InputObject $vol -NewFileSystemLabel $label
}

$finalPart = Get-Partition -DiskNumber $diskNum -PartitionNumber $partNum
$finalVol = $finalPart | Get-Volume -ErrorAction SilentlyContinue | Select-Object -First 1
[PSCustomObject]@{
  PartitionNumber = $finalPart.PartitionNumber
  DriveLetter = if ($finalPart.DriveLetter -and [int][char]$finalPart.DriveLetter -ge 65) { [string]$finalPart.DriveLetter } else { $null }
  Label = if ($finalVol) { $finalVol.FileSystemLabel } else { $null }
  IsHidden = [bool]$finalPart.IsHidden
} | ConvertTo-Json -Compress
"#;

    let hidden_env = match hidden {
        Some(true) => "1",
        Some(false) => "0",
        None => "none",
    };

    let out = run_powershell_env(
        script,
        &[
            ("SDT_DISK_NUMBER", disk_number.to_string()),
            ("SDT_PART_NUMBER", partition_index.to_string()),
            (
                "SDT_DRIVE_LETTER",
                drive_letter.map(|c| c.to_string()).unwrap_or_default(),
            ),
            (
                "SDT_HAS_LABEL",
                if label.is_some() { "1" } else { "0" }.to_string(),
            ),
            ("SDT_LABEL", label.unwrap_or("").to_string()),
            ("SDT_HIDDEN", hidden_env.to_string()),
        ],
        "update partition metadata",
    )?;

    Ok(OperationResult {
        success: true,
        device_id: device.id.clone(),
        summary: format!(
            "Updated partition {partition_index} metadata on {}",
            device.name
        ),
        details: out,
        used_wsl_bridge: false,
    })
}

#[cfg(target_os = "linux")]
fn update_partition_metadata_os(
    device: &StorageDevice,
    partition_index: u32,
    drive_letter: Option<char>,
    label: Option<&str>,
    hidden: Option<bool>,
) -> Result<OperationResult, String> {
    let dev_path = validate_posix_device_path(&device.id)?;
    let part_path = linux_partition_path(dev_path, partition_index);

    if let Some(new_label) = label {
        let fstype = run_linux_cmd("lsblk", &["-no", "FSTYPE", &part_path])?;
        let trimmed_fs = fstype.trim().to_ascii_lowercase();
        match trimmed_fs.as_str() {
            "ext2" | "ext3" | "ext4" => {
                run_linux_cmd("e2label", &[&part_path, new_label])?;
            }
            "vfat" | "fat32" => {
                run_linux_cmd("fatlabel", &[&part_path, new_label])?;
            }
            "exfat" => {
                run_linux_cmd("exfatlabel", &[&part_path, new_label])?;
            }
            "ntfs" => {
                run_linux_cmd("ntfslabel", &[&part_path, new_label])?;
            }
            other => {
                return Err(format!(
                    "Updating volume label on filesystem '{other}' is not supported on Linux"
                ));
            }
        }
    } else if drive_letter.is_some() || hidden.is_some() {
        return Err(
            "Drive letters and Windows hidden attributes are only applicable on Windows"
                .to_string(),
        );
    }

    Ok(OperationResult {
        success: true,
        device_id: device.id.clone(),
        summary: format!(
            "Updated partition {partition_index} metadata on {}",
            device.name
        ),
        details: format!("Updated metadata on {part_path}"),
        used_wsl_bridge: false,
    })
}

#[cfg(target_os = "macos")]
fn update_partition_metadata_os(
    device: &StorageDevice,
    partition_index: u32,
    drive_letter: Option<char>,
    label: Option<&str>,
    hidden: Option<bool>,
) -> Result<OperationResult, String> {
    let dev_path = validate_posix_device_path(&device.id)?;
    let slice = macos_partition_slice(dev_path, partition_index);
    if let Some(new_label) = label {
        let out = run_macos_cmd("diskutil", &["rename", &slice, new_label])?;
        return Ok(OperationResult {
            success: true,
            device_id: device.id.clone(),
            summary: format!("Renamed partition {partition_index} on {}", device.name),
            details: out,
            used_wsl_bridge: false,
        });
    }
    if drive_letter.is_some() || hidden.is_some() {
        return Err(
            "Drive letters and Windows hidden attributes are only applicable on Windows"
                .to_string(),
        );
    }
    Ok(OperationResult {
        success: true,
        device_id: device.id.clone(),
        summary: "No changes applied".to_string(),
        details: String::new(),
        used_wsl_bridge: false,
    })
}

#[cfg(not(any(target_os = "windows", target_os = "linux", target_os = "macos")))]
fn update_partition_metadata_os(
    _device: &StorageDevice,
    _partition_index: u32,
    _drive_letter: Option<char>,
    _label: Option<&str>,
    _hidden: Option<bool>,
) -> Result<OperationResult, String> {
    Err(format!(
        "Updating partition metadata is not supported on OS '{}'",
        std::env::consts::OS
    ))
}

/// Verifies or repairs a partition's filesystem (`chkdsk` on Windows, `fsck` on Linux, `diskutil` on macOS).
pub fn check_partition_filesystem(
    device: &StorageDevice,
    partition_index: u32,
    repair: bool,
) -> Result<OperationResult, String> {
    if partition_index < 1 {
        return Err("Partition index must be >= 1".to_string());
    }
    check_partition_filesystem_os(device, partition_index, repair)
}

#[cfg(target_os = "windows")]
fn check_partition_filesystem_os(
    device: &StorageDevice,
    partition_index: u32,
    repair: bool,
) -> Result<OperationResult, String> {
    let disk_number = parse_windows_disk_number(&device.id)?;
    let dl = resolve_partition_drive_letter(disk_number, partition_index)?;
    let target = format!("{dl}:");
    let args: Vec<&str> = if repair {
        vec![&target, "/f"]
    } else {
        vec![&target]
    };

    let (code, stdout, stderr) = run_windows_tool("chkdsk", &args, "filesystem check")?;
    let ok = matches!(code, Some(0)) || (repair && matches!(code, Some(1 | 2)));
    if !ok {
        let detail = if stderr.is_empty() { stdout } else { stderr };
        return Err(if detail.is_empty() {
            format!("chkdsk {target} exited with code {:?}", code)
        } else {
            format!("chkdsk {target} failed: {detail}")
        });
    }

    Ok(OperationResult {
        success: true,
        device_id: device.id.clone(),
        summary: format!(
            "{} filesystem on {target} (partition {partition_index})",
            if repair { "Repaired" } else { "Checked" }
        ),
        details: stdout,
        used_wsl_bridge: false,
    })
}

#[cfg(target_os = "linux")]
fn check_partition_filesystem_os(
    device: &StorageDevice,
    partition_index: u32,
    repair: bool,
) -> Result<OperationResult, String> {
    let dev_path = validate_posix_device_path(&device.id)?;
    let part_path = linux_partition_path(dev_path, partition_index);
    let flag = if repair { "-y" } else { "-n" };
    let out = run_linux_cmd("fsck", &[flag, &part_path])?;
    Ok(OperationResult {
        success: true,
        device_id: device.id.clone(),
        summary: format!(
            "{} filesystem on {part_path}",
            if repair { "Repaired" } else { "Checked" }
        ),
        details: out,
        used_wsl_bridge: false,
    })
}

#[cfg(target_os = "macos")]
fn check_partition_filesystem_os(
    device: &StorageDevice,
    partition_index: u32,
    repair: bool,
) -> Result<OperationResult, String> {
    let dev_path = validate_posix_device_path(&device.id)?;
    let slice = macos_partition_slice(dev_path, partition_index);
    let subcmd = if repair {
        "repairVolume"
    } else {
        "verifyVolume"
    };
    let out = run_macos_cmd("diskutil", &[subcmd, &slice])?;
    Ok(OperationResult {
        success: true,
        device_id: device.id.clone(),
        summary: format!(
            "{} filesystem on {slice}",
            if repair { "Repaired" } else { "Checked" }
        ),
        details: out,
        used_wsl_bridge: false,
    })
}

#[cfg(not(any(target_os = "windows", target_os = "linux", target_os = "macos")))]
fn check_partition_filesystem_os(
    _device: &StorageDevice,
    _partition_index: u32,
    _repair: bool,
) -> Result<OperationResult, String> {
    Err(format!(
        "Filesystem check is not supported on OS '{}'",
        std::env::consts::OS
    ))
}

/// Validates a conversion: the disk must not be a system disk, and for the volume-level actions a
/// supplied drive letter must belong to the selected disk.
pub fn validate_convert_request(
    device: &StorageDevice,
    action: ConvertAction,
    drive_letter: Option<&str>,
) -> Result<Option<char>, String> {
    assert_destructive_allowed(device)?;

    let letter = match drive_letter {
        Some(raw) if !raw.trim().is_empty() => Some(validate_drive_letter(raw)?),
        _ => None,
    };

    if matches!(
        action,
        ConvertAction::RebuildMbr | ConvertAction::Fat32ToNtfs
    ) && let Some(letter) = letter
        && !owns_drive_letter(device, letter)
    {
        return Err(format!(
            "Refusing conversion: drive {letter}: is not on the selected disk '{}' ({})",
            device.name, device.id
        ));
    }

    Ok(letter)
}

/// Converts a disk partition style (`ToGpt`/`ToMbr`), rebuilds MBR boot sectors, or converts FAT32 to NTFS.
pub fn convert_partition_or_disk(
    device: &StorageDevice,
    action: ConvertAction,
    drive_letter: Option<String>,
) -> Result<OperationResult, String> {
    let validated_letter = validate_convert_request(device, action, drive_letter.as_deref())?;

    convert_partition_or_disk_os(device, action, validated_letter)
}

#[cfg(target_os = "windows")]
fn convert_partition_or_disk_os(
    device: &StorageDevice,
    action: ConvertAction,
    drive_letter: Option<char>,
) -> Result<OperationResult, String> {
    let disk_number = parse_windows_disk_number(&device.id)?;
    match action {
        ConvertAction::ToGpt | ConvertAction::ToMbr => {
            let style = if action == ConvertAction::ToGpt {
                "GPT"
            } else {
                "MBR"
            };
            let script = r#"
$ErrorActionPreference = 'Stop'
$diskNum = [uint32]$env:SDT_DISK_NUMBER
$style = $env:SDT_STYLE
$disk = Get-Disk -Number $diskNum
if ($disk.PartitionStyle -ne 'RAW') {
  Clear-Disk -Number $diskNum -RemoveData -RemoveOEM -Confirm:$false
}
Set-SdtPartitionStyle $diskNum $style
"#;
            run_powershell_env(
                &format!("{SET_PARTITION_STYLE_PS}{script}"),
                &[
                    ("SDT_DISK_NUMBER", disk_number.to_string()),
                    ("SDT_STYLE", style.to_string()),
                ],
                "convert partition table",
            )?;

            Ok(OperationResult {
                success: true,
                device_id: device.id.clone(),
                summary: format!("Erased {} and initialized it as {style}", device.name),
                details: format!("Initialized disk {disk_number} ({}) as {style}", device.id),
                used_wsl_bridge: false,
            })
        }
        ConvertAction::RebuildMbr => {
            let dl = match drive_letter {
                Some(ch) => ch,
                None => resolve_partition_drive_letter(disk_number, 1)?,
            };
            let target = format!("{dl}:");
            let (code, stdout, stderr) =
                run_windows_tool("bootsect", &["/nt60", &target, "/mbr"], "rebuild MBR")?;
            if code != Some(0) {
                let detail = if stderr.is_empty() { stdout } else { stderr };
                return Err(if detail.is_empty() {
                    format!("bootsect /nt60 {target} /mbr exited with code {:?}", code)
                } else {
                    format!("bootsect failed: {detail}")
                });
            }
            Ok(OperationResult {
                success: true,
                device_id: device.id.clone(),
                summary: format!("Rebuilt MBR boot code on {target}"),
                details: stdout,
                used_wsl_bridge: false,
            })
        }
        ConvertAction::Fat32ToNtfs => {
            let dl = match drive_letter {
                Some(ch) => ch,
                None => resolve_partition_drive_letter(disk_number, 1)?,
            };
            let target = format!("{dl}:");
            let (code, stdout, stderr) = run_windows_tool(
                "convert",
                &[&target, "/fs:ntfs"],
                "FAT32 to NTFS conversion",
            )?;
            if code != Some(0) {
                let detail = if stderr.is_empty() { stdout } else { stderr };
                return Err(if detail.is_empty() {
                    format!("convert {target} /fs:ntfs exited with code {:?}", code)
                } else {
                    format!("FAT32 to NTFS conversion failed: {detail}")
                });
            }
            Ok(OperationResult {
                success: true,
                device_id: device.id.clone(),
                summary: format!("Converted {target} from FAT32 to NTFS"),
                details: stdout,
                used_wsl_bridge: false,
            })
        }
    }
}

#[cfg(target_os = "linux")]
fn convert_partition_or_disk_os(
    device: &StorageDevice,
    action: ConvertAction,
    _drive_letter: Option<char>,
) -> Result<OperationResult, String> {
    let dev_path = validate_posix_device_path(&device.id)?;
    match action {
        ConvertAction::ToGpt => {
            let out = run_linux_cmd("parted", &["-s", dev_path, "mklabel", "gpt"])?;
            Ok(OperationResult {
                success: true,
                device_id: device.id.clone(),
                summary: format!("Erased {} and initialized it as GPT", device.name),
                details: out,
                used_wsl_bridge: false,
            })
        }
        ConvertAction::ToMbr => {
            let out = run_linux_cmd("parted", &["-s", dev_path, "mklabel", "msdos"])?;
            Ok(OperationResult {
                success: true,
                device_id: device.id.clone(),
                summary: format!("Erased {} and initialized it as MBR", device.name),
                details: out,
                used_wsl_bridge: false,
            })
        }
        ConvertAction::RebuildMbr => {
            Err("RebuildMbr via bootsect /nt60 is only supported on Windows".to_string())
        }
        ConvertAction::Fat32ToNtfs => Err(
            "In-place FAT32 to NTFS conversion via convert.exe is only supported on Windows"
                .to_string(),
        ),
    }
}

#[cfg(target_os = "macos")]
fn convert_partition_or_disk_os(
    device: &StorageDevice,
    action: ConvertAction,
    _drive_letter: Option<char>,
) -> Result<OperationResult, String> {
    let dev_path = validate_posix_device_path(&device.id)?;
    match action {
        ConvertAction::ToGpt | ConvertAction::ToMbr => {
            let map_name = if action == ConvertAction::ToGpt {
                "GPT"
            } else {
                "MBR"
            };
            let out = run_macos_cmd(
                "diskutil",
                &[
                    "partitionDisk",
                    dev_path,
                    "1",
                    map_name,
                    "Free Space",
                    "%noformat%",
                    "100%",
                ],
            )?;
            Ok(OperationResult {
                success: true,
                device_id: device.id.clone(),
                summary: format!("Erased {} and initialized it as {map_name}", device.name),
                details: out,
                used_wsl_bridge: false,
            })
        }
        ConvertAction::RebuildMbr => {
            Err("RebuildMbr via bootsect /nt60 is only supported on Windows".to_string())
        }
        ConvertAction::Fat32ToNtfs => Err(
            "In-place FAT32 to NTFS conversion via convert.exe is only supported on Windows"
                .to_string(),
        ),
    }
}

#[cfg(not(any(target_os = "windows", target_os = "linux", target_os = "macos")))]
fn convert_partition_or_disk_os(
    _device: &StorageDevice,
    _action: ConvertAction,
    _drive_letter: Option<char>,
) -> Result<OperationResult, String> {
    Err(format!(
        "Disk conversion is not supported on OS '{}'",
        std::env::consts::OS
    ))
}

/// Inspects BitLocker encryption status or initiates decryption (`manage-bde`) on a Windows drive letter.
pub fn manage_bitlocker(
    drive_letter: &str,
    action: BitLockerAction,
) -> Result<OperationResult, String> {
    let dl = validate_drive_letter(drive_letter)?;
    manage_bitlocker_os(dl, action)
}

#[cfg(target_os = "windows")]
fn manage_bitlocker_os(dl: char, action: BitLockerAction) -> Result<OperationResult, String> {
    let target = format!("{dl}:");
    let flag = match action {
        BitLockerAction::Status => "-status",
        BitLockerAction::Disable => "-off",
    };

    let (code, stdout, stderr) = run_windows_tool("manage-bde", &[flag, &target], "BitLocker")?;
    if code != Some(0) {
        let detail = if stderr.is_empty() { stdout } else { stderr };
        return Err(if detail.is_empty() {
            format!("manage-bde {flag} {target} exited with code {:?}", code)
        } else {
            format!("manage-bde {flag} {target} failed: {detail}")
        });
    }

    let summary = match action {
        BitLockerAction::Status => format!("Queried BitLocker status for {target}"),
        BitLockerAction::Disable => format!("Started BitLocker decryption on {target}"),
    };

    Ok(OperationResult {
        success: true,
        device_id: target,
        summary,
        details: stdout,
        used_wsl_bridge: false,
    })
}

#[cfg(not(target_os = "windows"))]
fn manage_bitlocker_os(_dl: char, _action: BitLockerAction) -> Result<OperationResult, String> {
    Err("BitLocker management (manage-bde) is only supported on Windows".to_string())
}

fn throughput_mb_per_sec(bytes: u64, elapsed: std::time::Duration) -> f64 {
    let secs = elapsed.as_secs_f64();
    if secs <= 1e-6 || bytes == 0 {
        0.0
    } else {
        (bytes as f64 / (1024.0 * 1024.0)) / secs
    }
}

/// Streams a sector-aligned 1 MiB chunk-by-chunk clone from `src` to `dst`, honoring cancellation.
pub fn run_clone_block_device<S: BlockDevice, T: BlockDevice, F: FnMut(ImageProgressEvent)>(
    source_meta: &StorageDevice,
    target_meta: &StorageDevice,
    src: &mut S,
    dst: &mut T,
    cancel: &AtomicBool,
    mut on_progress: F,
) -> Result<OperationResult, String> {
    validate_clone_request(source_meta, target_meta)?;

    let src_sec = src.sector_size();
    let dst_sec = dst.sector_size();
    if src_sec < 512 || !src_sec.is_power_of_two() {
        return Err(format!(
            "Unsupported source sector size {src_sec} on '{}'",
            source_meta.id
        ));
    }
    if dst_sec < 512 || !dst_sec.is_power_of_two() {
        return Err(format!(
            "Unsupported target sector size {dst_sec} on '{}'",
            target_meta.id
        ));
    }

    let align_sec = u64::from(src_sec.max(dst_sec));
    let src_bytes = src.size_bytes();
    let dst_bytes = dst.size_bytes();
    if dst_bytes < src_bytes {
        return Err(format!(
            "Target block device '{}' ({dst_bytes} bytes) is smaller than source '{}' ({src_bytes} bytes)",
            target_meta.id, source_meta.id
        ));
    }

    let total_bytes = (src_bytes / align_sec) * align_sec;
    if total_bytes == 0 {
        return Err(format!(
            "Source device '{}' size ({src_bytes} bytes) is smaller than alignment sector ({align_sec} bytes)",
            source_meta.id
        ));
    }

    let started = Instant::now();
    if cancel.load(Ordering::SeqCst) {
        on_progress(ImageProgressEvent {
            phase: ImagePhase::Cancelled,
            percent: 0.0,
            processed_bytes: 0,
            total_bytes,
            throughput_mb_per_sec: 0.0,
        });
        return Ok(OperationResult {
            success: false,
            device_id: target_meta.id.clone(),
            summary: format!(
                "Clone cancelled for '{}' before writing any bytes",
                target_meta.id
            ),
            details: "Cancelled before transfer started".to_string(),
            used_wsl_bridge: false,
        });
    }

    let align_usize = align_sec as usize;
    let aligned_target = (CLONE_CHUNK_BYTES / align_usize).max(1) * align_usize;
    let capped = (aligned_target as u64).min(total_bytes) as usize;
    let chunk_bytes = (capped / align_usize).max(1) * align_usize;
    let mut buf = AlignedBuf::new(chunk_bytes, align_usize)?;

    let mut offset: u64 = 0;
    while offset < total_bytes {
        if cancel.load(Ordering::SeqCst) {
            on_progress(ImageProgressEvent {
                phase: ImagePhase::Cancelled,
                percent: (offset as f64 / total_bytes as f64) * 100.0,
                processed_bytes: offset,
                total_bytes,
                throughput_mb_per_sec: throughput_mb_per_sec(offset, started.elapsed()),
            });
            return Ok(OperationResult {
                success: false,
                device_id: target_meta.id.clone(),
                summary: format!(
                    "Clone cancelled for '{}' after {offset}/{total_bytes} bytes",
                    target_meta.id
                ),
                details: format!("Cancelled after cloning {offset} of {total_bytes} bytes"),
                used_wsl_bridge: false,
            });
        }

        let len = (chunk_bytes as u64).min(total_bytes - offset) as usize;
        src.read_at(offset, &mut buf.as_mut_slice()[..len])?;
        dst.write_at(offset, &buf.as_slice()[..len])?;
        offset += len as u64;

        on_progress(ImageProgressEvent {
            phase: ImagePhase::Writing,
            percent: (offset as f64 / total_bytes as f64) * 100.0,
            processed_bytes: offset,
            total_bytes,
            throughput_mb_per_sec: throughput_mb_per_sec(offset, started.elapsed()),
        });
    }

    dst.sync_all()?;
    let elapsed = started.elapsed();

    on_progress(ImageProgressEvent {
        phase: ImagePhase::Complete,
        percent: 100.0,
        processed_bytes: total_bytes,
        total_bytes,
        throughput_mb_per_sec: throughput_mb_per_sec(total_bytes, elapsed),
    });

    Ok(OperationResult {
        success: true,
        device_id: target_meta.id.clone(),
        summary: format!(
            "Cloned {} ({}) to {}",
            source_meta.name,
            format_bytes(total_bytes),
            target_meta.name
        ),
        details: format!(
            "Streamed {total_bytes} bytes from '{}' to '{}' in {} ms",
            source_meta.id,
            target_meta.id,
            elapsed.as_millis()
        ),
        used_wsl_bridge: false,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::storage::verify::device::{FaultMode, SimBlockDevice};

    fn non_system_disk(id: &str, bytes: u64) -> StorageDevice {
        StorageDevice {
            id: id.into(),
            name: "USB Drive".into(),
            bus_type: "USB".into(),
            reported_bytes: bytes,
            logical_sector_size: 512,
            removable: true,
            is_system_disk: false,
            mount_points: vec!["E:\\".into()],
            stable_id: None,
        }
    }

    fn system_disk() -> StorageDevice {
        StorageDevice {
            id: r"\\.\PhysicalDrive0".into(),
            name: "System NVMe".into(),
            bus_type: "NVMe".into(),
            reported_bytes: 512 * 1024 * 1024 * 1024,
            logical_sector_size: 512,
            removable: false,
            is_system_disk: true,
            mount_points: vec!["C:\\".into()],
            stable_id: None,
        }
    }

    #[test]
    fn validate_convert_request_guards_system_disk_and_letter_ownership() {
        let actions = [
            ConvertAction::ToGpt,
            ConvertAction::ToMbr,
            ConvertAction::RebuildMbr,
            ConvertAction::Fat32ToNtfs,
        ];
        let usb = non_system_disk(r"\\.\PhysicalDrive2", 256 * 1024 * 1024);
        for action in actions {
            assert!(
                validate_convert_request(&system_disk(), action, Some("C"))
                    .unwrap_err()
                    .contains("Refusing destructive operation")
            );
            assert!(
                convert_partition_or_disk(&system_disk(), action, None)
                    .unwrap_err()
                    .contains("Refusing destructive operation")
            );
        }
        for action in [ConvertAction::RebuildMbr, ConvertAction::Fat32ToNtfs] {
            assert_eq!(
                validate_convert_request(&usb, action, Some("e")).unwrap(),
                Some('E')
            );
            assert_eq!(validate_convert_request(&usb, action, None).unwrap(), None);
            assert!(
                validate_convert_request(&usb, action, Some("C"))
                    .unwrap_err()
                    .contains("not on the selected disk")
            );
        }
    }

    #[test]
    fn validate_drive_letter_normalizes_and_rejects_invalid_inputs() {
        assert_eq!(validate_drive_letter("e").unwrap(), 'E');
        assert_eq!(validate_drive_letter(" Z ").unwrap(), 'Z');
        assert!(validate_drive_letter("C:").is_err());
        assert!(validate_drive_letter("1").is_err());
        assert!(validate_drive_letter("AB").is_err());
        assert!(validate_drive_letter("").is_err());
    }

    #[test]
    fn validate_quick_partition_enforces_safety_and_bounds() {
        let sys = system_disk();
        let valid_req = QuickPartitionRequest {
            scheme: PartitionScheme::Gpt,
            count: 2,
            filesystem: FilesystemType::Ntfs,
            label_prefix: "DATA".into(),
        };
        assert!(
            validate_quick_partition(&sys, &valid_req)
                .unwrap_err()
                .contains("Refusing destructive operation")
        );

        let usb = non_system_disk(r"\\.\PhysicalDrive2", 256 * 1024 * 1024);
        assert!(validate_quick_partition(&usb, &valid_req).is_ok());

        let raw_req = QuickPartitionRequest {
            scheme: PartitionScheme::Raw,
            ..valid_req.clone()
        };
        assert!(validate_quick_partition(&usb, &raw_req).is_err());

        for bad_count in [0, 9] {
            let count_req = QuickPartitionRequest {
                count: bad_count,
                ..valid_req.clone()
            };
            assert!(validate_quick_partition(&usb, &count_req).is_err());
        }

        for bad_prefix in ["BAD;rm", "A|B", "$(calc)", "TOO_LONG_11"] {
            let prefix_req = QuickPartitionRequest {
                label_prefix: bad_prefix.into(),
                ..valid_req.clone()
            };
            assert!(
                validate_quick_partition(&usb, &prefix_req).is_err(),
                "expected rejection for label_prefix '{bad_prefix}'"
            );
        }

        let tiny_usb = non_system_disk(r"\\.\PhysicalDrive3", 20 * 1024 * 1024);
        assert!(validate_quick_partition(&tiny_usb, &valid_req).is_err());
    }

    #[test]
    fn validate_merge_request_refuses_system_disk_same_index_and_non_adjacent() {
        let sys = system_disk();
        assert!(
            validate_merge_request(&sys, 1, 2)
                .unwrap_err()
                .contains("Refusing destructive operation")
        );

        let usb = non_system_disk(r"\\.\PhysicalDrive2", 64 * 1024 * 1024);
        assert!(validate_merge_request(&usb, 1, 2).is_ok());
        assert!(validate_merge_request(&usb, 2, 2).is_err());
        assert!(validate_merge_request(&usb, 1, 3).is_err());
        assert!(validate_merge_request(&usb, 3, 2).is_err());
        assert!(validate_merge_request(&usb, 0, 1).is_err());
    }

    #[test]
    fn validate_resize_request_allows_system_disk_and_checks_bounds() {
        let sys = system_disk();
        assert!(validate_resize_request(&sys, 1, 64 * 1024 * 1024).is_ok());
        assert!(validate_resize_request(&sys, 0, 64 * 1024 * 1024).is_err());
        assert!(validate_resize_request(&sys, 1, 8 * 1024 * 1024).is_err());
        assert!(validate_resize_request(&sys, 1, sys.reported_bytes + 512).is_err());
    }

    #[test]
    fn validate_clone_request_refuses_system_target_same_device_and_undersized_target() {
        let src = non_system_disk(r"\\.\PhysicalDrive1", 128 * 1024 * 1024);
        let sys = system_disk();
        assert!(
            validate_clone_request(&src, &sys)
                .unwrap_err()
                .contains("Refusing destructive operation")
        );

        assert!(validate_clone_request(&src, &src).is_err());

        let small_target = non_system_disk(r"\\.\PhysicalDrive2", 64 * 1024 * 1024);
        assert!(validate_clone_request(&src, &small_target).is_err());

        let ok_target = non_system_disk(r"\\.\PhysicalDrive2", 128 * 1024 * 1024);
        assert!(validate_clone_request(&src, &ok_target).is_ok());
    }

    #[test]
    fn run_clone_block_device_clones_byte_for_byte_and_honors_cancellation() {
        let total_bytes = 2 * 1024 * 1024u64;
        let src_meta = non_system_disk(r"\\.\PhysicalDrive1", total_bytes);
        let dst_meta = non_system_disk(r"\\.\PhysicalDrive2", total_bytes);

        let mut src = SimBlockDevice::new(total_bytes, 512, FaultMode::Healthy);
        let mut seed = AlignedBuf::new(total_bytes as usize, 512).unwrap();
        for (i, b) in seed.as_mut_slice().iter_mut().enumerate() {
            *b = ((i * 17 + 5) & 0xFF) as u8;
        }
        src.write_at(0, seed.as_slice()).unwrap();
        src.sync_all().unwrap();

        let mut dst = SimBlockDevice::new(total_bytes, 512, FaultMode::Healthy);
        let cancel = AtomicBool::new(false);
        let mut events = Vec::new();
        let res =
            run_clone_block_device(&src_meta, &dst_meta, &mut src, &mut dst, &cancel, |evt| {
                events.push(evt)
            })
            .unwrap();

        assert!(res.success);
        assert_eq!(events.last().map(|e| e.phase), Some(ImagePhase::Complete));

        let mut dst_read = AlignedBuf::new(total_bytes as usize, 512).unwrap();
        dst.read_at(0, dst_read.as_mut_slice()).unwrap();
        assert_eq!(seed.as_slice(), dst_read.as_slice());

        // Pre-cancelled clone writes zero bytes.
        let mut untouched_dst = SimBlockDevice::new(total_bytes, 512, FaultMode::Healthy);
        let pre_cancel = AtomicBool::new(true);
        let mut cancel_events = Vec::new();
        let cancel_res = run_clone_block_device(
            &src_meta,
            &dst_meta,
            &mut src,
            &mut untouched_dst,
            &pre_cancel,
            |evt| cancel_events.push(evt),
        )
        .unwrap();

        assert!(!cancel_res.success);
        assert!(cancel_res.summary.contains("cancelled"));
        assert_eq!(
            cancel_events.last().map(|e| e.phase),
            Some(ImagePhase::Cancelled)
        );
        let mut verify_zero = AlignedBuf::new(4096, 512).unwrap();
        untouched_dst
            .read_at(0, verify_zero.as_mut_slice())
            .unwrap();
        assert!(verify_zero.as_slice().iter().all(|&b| b == 0));
    }

    #[test]
    fn serializes_all_new_ops_types_in_camel_case() {
        let create = CreatePartitionRequest {
            size_bytes: 32 * 1024 * 1024,
            filesystem: FilesystemType::Ntfs,
            label: "DATA".into(),
            drive_letter: Some("E".into()),
        };
        let create_json = serde_json::to_value(&create).unwrap();
        assert_eq!(create_json["sizeBytes"], 32 * 1024 * 1024);
        assert_eq!(create_json["filesystem"], "ntfs");
        assert_eq!(create_json["driveLetter"], "E");

        let quick = QuickPartitionRequest {
            scheme: PartitionScheme::Gpt,
            count: 3,
            filesystem: FilesystemType::Exfat,
            label_prefix: "VOL".into(),
        };
        let quick_json = serde_json::to_value(&quick).unwrap();
        assert_eq!(quick_json["scheme"], "gpt");
        assert_eq!(quick_json["count"], 3);
        assert_eq!(quick_json["filesystem"], "exfat");
        assert_eq!(quick_json["labelPrefix"], "VOL");

        let meta = PartitionMetadataRequest {
            partition_index: 2,
            drive_letter: Some("F".into()),
            label: Some("ARCHIVE".into()),
            hidden: Some(false),
        };
        let meta_json = serde_json::to_value(&meta).unwrap();
        assert_eq!(meta_json["partitionIndex"], 2);
        assert_eq!(meta_json["driveLetter"], "F");
        assert_eq!(meta_json["label"], "ARCHIVE");
        assert_eq!(meta_json["hidden"], false);

        assert_eq!(serde_json::to_value(ConvertAction::ToGpt).unwrap(), "toGpt");
        assert_eq!(serde_json::to_value(ConvertAction::ToMbr).unwrap(), "toMbr");
        assert_eq!(
            serde_json::to_value(ConvertAction::RebuildMbr).unwrap(),
            "rebuildMbr"
        );
        assert_eq!(
            serde_json::to_value(ConvertAction::Fat32ToNtfs).unwrap(),
            "fat32ToNtfs"
        );

        assert_eq!(
            serde_json::to_value(BitLockerAction::Status).unwrap(),
            "status"
        );
        assert_eq!(
            serde_json::to_value(BitLockerAction::Disable).unwrap(),
            "disable"
        );
    }
}
