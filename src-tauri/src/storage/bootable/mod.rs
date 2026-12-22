//! Bootable Windows disk creation (Windows To Go & Windows Installer) via DISM and PowerShell.

use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Instant;

use serde::{Deserialize, Serialize};

use crate::storage::{
    StorageDevice, assert_destructive_allowed, format_bytes, imaging::path_is_on_device_mounts,
};

#[cfg(target_os = "windows")]
use crate::storage::partition::{SET_PARTITION_STYLE_PS, parse_windows_disk_number};

#[cfg(target_os = "windows")]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

/// Minimum disk capacity for Windows To Go (16 GiB).
const MIN_WTG_BYTES: u64 = 16 * 1024 * 1024 * 1024;

/// Minimum disk capacity for Windows Installer USB (8 GiB).
const MIN_INSTALLER_BYTES: u64 = 8 * 1024 * 1024 * 1024;

/// Maximum volume label length supported for the target NTFS partition.
const MAX_LABEL_LEN: usize = 32;

/// Target bootable Windows disk creation mode.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum BootableMode {
    WindowsToGo,
    WindowsInstaller,
}

/// Target firmware and partition table layout.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum FirmwareTarget {
    UefiGpt,
    BiosMbr,
}

/// Lifecycle phase emitted in `BootableProgressEvent`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum BootablePhase {
    Validating,
    MountingIso,
    Partitioning,
    ApplyingImage,
    InstallingBootloader,
    Cleanup,
    Complete,
    Cancelled,
}

/// Single Windows edition entry discovered inside a WIM or ESD image.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WindowsEdition {
    pub index: u32,
    pub name: String,
    pub description: String,
    pub size_bytes: u64,
}

/// Metadata and edition list extracted from a Windows `.iso`, `.wim`, or `.esd` image.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WindowsImageInfo {
    pub image_path: String,
    pub wim_type: String,
    pub editions: Vec<WindowsEdition>,
}

/// Request parameters for creating a bootable Windows disk.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BootableWindowsRequest {
    pub mode: BootableMode,
    pub image_path: String,
    pub edition_index: u32,
    pub firmware: FirmwareTarget,
    pub label: String,
    pub portable_os_flag: bool,
}

/// Streaming progress update forwarded to the UI via Tauri `Channel`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BootableProgressEvent {
    pub phase: BootablePhase,
    pub percent: f64,
    pub message: String,
}

/// Final summary returned when bootable Windows disk creation finishes or is cancelled.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BootableWindowsReport {
    pub device_id: String,
    pub mode: BootableMode,
    pub firmware: FirmwareTarget,
    pub edition_name: Option<String>,
    pub efi_partition_label: String,
    pub os_partition_label: String,
    pub elapsed_ms: u64,
    pub cancelled: bool,
    pub summary: String,
}

/// Parses `dism /Get-WimInfo` stdout into structured `WindowsEdition` records.
#[cfg_attr(not(any(test, target_os = "windows")), allow(dead_code))]
pub(crate) fn parse_dism_wim_info(output: &str) -> Vec<WindowsEdition> {
    let mut editions = Vec::new();
    let mut current: Option<WindowsEdition> = None;

    for raw_line in output.lines() {
        let line = raw_line.trim();
        let Some((raw_key, raw_val)) = line.split_once(':') else {
            continue;
        };
        let key = raw_key.trim();
        let val = raw_val.trim();

        if key.eq_ignore_ascii_case("Index") {
            if let Some(ed) = current.take() {
                editions.push(ed);
            }
            if let Ok(index) = val.parse::<u32>()
                && index > 0
            {
                current = Some(WindowsEdition {
                    index,
                    name: String::new(),
                    description: String::new(),
                    size_bytes: 0,
                });
            }
        } else if let Some(ed) = current.as_mut() {
            if key.eq_ignore_ascii_case("Name") {
                ed.name = val.to_string();
            } else if key.eq_ignore_ascii_case("Description") {
                ed.description = val.to_string();
            } else if key.eq_ignore_ascii_case("Size") {
                let numeric_part = val
                    .split_once("bytes")
                    .or_else(|| val.split_once("BYTES"))
                    .map(|(head, _)| head)
                    .unwrap_or(val);
                let digits: String = numeric_part
                    .chars()
                    .filter(|c| c.is_ascii_digit())
                    .collect();
                ed.size_bytes = digits.parse::<u64>().unwrap_or(0);
            }
        }
    }

    if let Some(ed) = current {
        editions.push(ed);
    }

    editions
}

/// Validates image path syntax and extension (`.iso`, `.wim`, or `.esd`).
fn validate_image_path_syntax(image_path: &str) -> Result<(&str, &str), String> {
    let trimmed = image_path.trim();
    if trimmed.is_empty() {
        return Err("Image path cannot be empty".to_string());
    }
    if trimmed.chars().any(|c| c == '\0' || c.is_control()) {
        return Err("Image path contains disallowed control characters".to_string());
    }

    let lower = trimmed.to_ascii_lowercase();
    let ext = if lower.ends_with(".iso") {
        "iso"
    } else if lower.ends_with(".wim") {
        "wim"
    } else if lower.ends_with(".esd") {
        "esd"
    } else {
        return Err(format!(
            "Unsupported image file '{trimmed}'; expected a .iso, .wim, or .esd file"
        ));
    };

    Ok((trimmed, ext))
}

/// Validates safety invariants, image path, capacity, edition index, and volume label.
///
/// Always enforces `assert_destructive_allowed` first and returns the sanitized volume label.
pub fn validate_bootable_request(
    device: &StorageDevice,
    req: &BootableWindowsRequest,
) -> Result<String, String> {
    assert_destructive_allowed(device)?;

    let (_, ext) = validate_image_path_syntax(&req.image_path)?;

    if req.mode == BootableMode::WindowsInstaller && ext != "iso" {
        return Err(format!(
            "Windows Installer mode requires a .iso image file (got '.{ext}')"
        ));
    }

    if req.mode == BootableMode::WindowsToGo && req.edition_index < 1 {
        return Err("Edition index must be >= 1 for Windows To Go".to_string());
    }

    let min_bytes = match req.mode {
        BootableMode::WindowsToGo => MIN_WTG_BYTES,
        BootableMode::WindowsInstaller => MIN_INSTALLER_BYTES,
    };
    if device.reported_bytes < min_bytes {
        return Err(format!(
            "Target device '{}' ({}) is too small; minimum required capacity is {}",
            device.name,
            format_bytes(device.reported_bytes),
            format_bytes(min_bytes)
        ));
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
    if label.len() > MAX_LABEL_LEN {
        return Err(format!(
            "Volume label '{label}' ({} chars) exceeds maximum length of {MAX_LABEL_LEN} characters",
            label.len()
        ));
    }

    Ok(label.to_string())
}

/// Inspects a Windows `.iso`, `.wim`, or `.esd` image and returns its edition index list.
pub fn inspect_windows_image(image_path: &str) -> Result<WindowsImageInfo, String> {
    let (trimmed, ext) = validate_image_path_syntax(image_path)?;
    if !Path::new(trimmed).is_file() {
        return Err(format!("Image file '{trimmed}' does not exist"));
    }

    inspect_windows_image_os(trimmed, ext)
}

#[cfg(not(target_os = "windows"))]
fn inspect_windows_image_os(_image_path: &str, _ext: &str) -> Result<WindowsImageInfo, String> {
    Err(
        "DISM WIM/ESD edition inspection requires Windows (while raw .iso hybrid writing is supported cross-platform)"
            .to_string(),
    )
}

/// Creates a bootable Windows To Go or Windows Installer drive on a non-system storage device.
///
/// Enforces `validate_bootable_request` (including `assert_destructive_allowed`) before any disk writes.
pub fn run_create_bootable_windows_disk<F: FnMut(BootableProgressEvent)>(
    device: &StorageDevice,
    req: &BootableWindowsRequest,
    cancel: &AtomicBool,
    mut on_progress: F,
) -> Result<BootableWindowsReport, String> {
    let start = Instant::now();
    let clean_label = validate_bootable_request(device, req)?;

    on_progress(BootableProgressEvent {
        phase: BootablePhase::Validating,
        percent: 0.0,
        message: "Validating target device and Windows image...".to_string(),
    });

    let efi_label = "EFI".to_string();
    let os_label = if clean_label.is_empty() {
        match req.mode {
            BootableMode::WindowsToGo => "WIN_TO_GO".to_string(),
            BootableMode::WindowsInstaller => "WIN_INSTALL".to_string(),
        }
    } else {
        clean_label
    };

    if cancel.load(Ordering::SeqCst) {
        return Ok(cancelled_report(
            device,
            req,
            None,
            efi_label,
            os_label,
            start,
            &mut on_progress,
        ));
    }

    let trimmed_image = req.image_path.trim();
    if !Path::new(trimmed_image).is_file() {
        return Err(format!(
            "Windows image file '{trimmed_image}' does not exist or is not a file"
        ));
    }

    if path_is_on_device_mounts(trimmed_image, &device.mount_points) {
        return Err(format!(
            "Refusing operation: image path '{trimmed_image}' is located on target device '{}'",
            device.id
        ));
    }

    run_create_bootable_windows_disk_os(
        device,
        req,
        trimmed_image,
        efi_label,
        os_label,
        start,
        cancel,
        &mut on_progress,
    )
}

fn cancelled_report<F: FnMut(BootableProgressEvent)>(
    device: &StorageDevice,
    req: &BootableWindowsRequest,
    edition_name: Option<String>,
    efi_partition_label: String,
    os_partition_label: String,
    start: Instant,
    on_progress: &mut F,
) -> BootableWindowsReport {
    on_progress(BootableProgressEvent {
        phase: BootablePhase::Cancelled,
        percent: 0.0,
        message: "Bootable Windows disk creation cancelled".to_string(),
    });
    BootableWindowsReport {
        device_id: device.id.clone(),
        mode: req.mode,
        firmware: req.firmware,
        edition_name,
        efi_partition_label,
        os_partition_label,
        elapsed_ms: start.elapsed().as_millis() as u64,
        cancelled: true,
        summary: format!(
            "Cancelled bootable Windows disk creation on {}",
            device.name
        ),
    }
}

#[cfg(not(target_os = "windows"))]
#[allow(clippy::too_many_arguments)]
fn run_create_bootable_windows_disk_os<F: FnMut(BootableProgressEvent)>(
    _device: &StorageDevice,
    _req: &BootableWindowsRequest,
    _image_path: &str,
    _efi_label: String,
    _os_label: String,
    _start: Instant,
    _cancel: &AtomicBool,
    _on_progress: &mut F,
) -> Result<BootableWindowsReport, String> {
    Err(
        "Creating a bootable Windows disk via Windows To Go / DISM requires a Windows host"
            .to_string(),
    )
}

#[cfg(target_os = "windows")]
struct MountedIsoGuard {
    iso_path: String,
    drive_letter: char,
    dismounted: bool,
}

#[cfg(target_os = "windows")]
impl MountedIsoGuard {
    fn mount(iso_path: &str) -> Result<Self, String> {
        use std::os::windows::process::CommandExt;
        use std::process::Command;

        let script = r#"
$ErrorActionPreference = 'Stop'
$img = Mount-DiskImage -ImagePath $env:SDT_ISO_PATH -PassThru
try {
  $vol = $null
  for ($i = 0; $i -lt 15; $i++) {
    $vol = $img | Get-Volume -ErrorAction SilentlyContinue | Where-Object { $_.DriveLetter } | Select-Object -First 1
    if ($vol -and $vol.DriveLetter) { break }
    Start-Sleep -Milliseconds 200
  }
  if (-not $vol -or -not $vol.DriveLetter) {
    throw 'Mounted ISO did not receive a drive letter'
  }
  [string]$vol.DriveLetter
} catch {
  Dismount-DiskImage -ImagePath $env:SDT_ISO_PATH -ErrorAction SilentlyContinue | Out-Null
  throw
}
"#;

        let output = Command::new("powershell")
            .args(["-NoProfile", "-NonInteractive", "-Command", script])
            .env("SDT_ISO_PATH", iso_path)
            .creation_flags(CREATE_NO_WINDOW)
            .output()
            .map_err(|err| format!("Failed to invoke PowerShell to mount ISO: {err}"))?;

        if !output.status.success() {
            let detail = command_error_detail(&output.stdout, &output.stderr);
            return Err(if detail.is_empty() {
                format!(
                    "Failed to mount ISO '{iso_path}' (status {})",
                    output.status
                )
            } else {
                format!("Failed to mount ISO '{iso_path}': {detail}")
            });
        }

        let letter_str = String::from_utf8_lossy(&output.stdout).trim().to_string();
        let drive_letter = letter_str
            .chars()
            .find(|c| c.is_ascii_alphabetic())
            .map(|c| c.to_ascii_uppercase())
            .ok_or_else(|| {
                dismount_iso_best_effort(iso_path);
                format!("Unexpected drive letter '{letter_str}' returned when mounting ISO")
            })?;

        Ok(Self {
            iso_path: iso_path.to_string(),
            drive_letter,
            dismounted: false,
        })
    }

    fn root_path(&self) -> std::path::PathBuf {
        std::path::PathBuf::from(format!("{}:\\", self.drive_letter))
    }

    fn dismount(mut self) -> Result<(), String> {
        self.dismounted = true;
        dismount_iso_strict(&self.iso_path)
    }
}

#[cfg(target_os = "windows")]
impl Drop for MountedIsoGuard {
    fn drop(&mut self) {
        if !self.dismounted {
            self.dismounted = true;
            dismount_iso_best_effort(&self.iso_path);
        }
    }
}

#[cfg(target_os = "windows")]
fn dismount_iso_strict(iso_path: &str) -> Result<(), String> {
    use std::os::windows::process::CommandExt;
    use std::process::Command;

    let output = Command::new("powershell")
        .args([
            "-NoProfile",
            "-NonInteractive",
            "-Command",
            "$ErrorActionPreference = 'Stop'; Dismount-DiskImage -ImagePath $env:SDT_ISO_PATH | Out-Null",
        ])
        .env("SDT_ISO_PATH", iso_path)
        .creation_flags(CREATE_NO_WINDOW)
        .output()
        .map_err(|err| format!("Failed to invoke PowerShell to dismount ISO: {err}"))?;

    if !output.status.success() {
        let detail = command_error_detail(&output.stdout, &output.stderr);
        return Err(if detail.is_empty() {
            format!(
                "Failed to dismount ISO '{iso_path}' (status {})",
                output.status
            )
        } else {
            format!("Failed to dismount ISO '{iso_path}': {detail}")
        });
    }
    Ok(())
}

#[cfg(target_os = "windows")]
fn dismount_iso_best_effort(iso_path: &str) {
    use std::os::windows::process::CommandExt;
    use std::process::Command;

    let _ = Command::new("powershell")
        .args([
            "-NoProfile",
            "-NonInteractive",
            "-Command",
            "Dismount-DiskImage -ImagePath $env:SDT_ISO_PATH -ErrorAction SilentlyContinue | Out-Null",
        ])
        .env("SDT_ISO_PATH", iso_path)
        .creation_flags(CREATE_NO_WINDOW)
        .output();
}

#[cfg(target_os = "windows")]
struct OfflineHiveGuard {
    mount_key: &'static str,
    unloaded: bool,
}

#[cfg(target_os = "windows")]
impl OfflineHiveGuard {
    fn load(mount_key: &'static str, hive_path: &Path) -> Result<Self, String> {
        use std::os::windows::process::CommandExt;
        use std::process::Command;

        let hive_str = hive_path.to_string_lossy().into_owned();
        let output = Command::new("reg")
            .args(["load", mount_key, &hive_str])
            .creation_flags(CREATE_NO_WINDOW)
            .output()
            .map_err(|err| format!("Failed to invoke reg load: {err}"))?;

        if !output.status.success() {
            let detail = command_error_detail(&output.stdout, &output.stderr);
            return Err(format!(
                "Failed to load offline SYSTEM registry hive: {detail}"
            ));
        }

        Ok(Self {
            mount_key,
            unloaded: false,
        })
    }

    fn unload(mut self) -> Result<(), String> {
        use std::os::windows::process::CommandExt;
        use std::process::Command;

        self.unloaded = true;
        let output = Command::new("reg")
            .args(["unload", self.mount_key])
            .creation_flags(CREATE_NO_WINDOW)
            .output()
            .map_err(|err| format!("Failed to invoke reg unload: {err}"))?;

        if !output.status.success() {
            let detail = command_error_detail(&output.stdout, &output.stderr);
            return Err(format!(
                "Failed to unload offline SYSTEM registry hive '{}': {detail}",
                self.mount_key
            ));
        }
        Ok(())
    }
}

#[cfg(target_os = "windows")]
impl Drop for OfflineHiveGuard {
    fn drop(&mut self) {
        if !self.unloaded {
            use std::os::windows::process::CommandExt;
            use std::process::Command;

            self.unloaded = true;
            let _ = Command::new("reg")
                .args(["unload", self.mount_key])
                .creation_flags(CREATE_NO_WINDOW)
                .output();
        }
    }
}

#[cfg(target_os = "windows")]
fn command_error_detail(stdout: &[u8], stderr: &[u8]) -> String {
    let err_str = String::from_utf8_lossy(stderr).trim().to_string();
    if !err_str.is_empty() {
        return err_str;
    }
    String::from_utf8_lossy(stdout).trim().to_string()
}

#[cfg(target_os = "windows")]
fn find_install_wim_in_iso(iso_root: &Path) -> Result<(std::path::PathBuf, String), String> {
    let wim_candidate = iso_root.join("sources").join("install.wim");
    if wim_candidate.is_file() {
        return Ok((wim_candidate, "wim".to_string()));
    }
    let esd_candidate = iso_root.join("sources").join("install.esd");
    if esd_candidate.is_file() {
        return Ok((esd_candidate, "esd".to_string()));
    }
    Err(format!(
        "Mounted ISO at '{}' does not contain sources\\install.wim or sources\\install.esd",
        iso_root.display()
    ))
}

#[cfg(target_os = "windows")]
fn run_dism_get_wim_info(wim_path: &Path) -> Result<Vec<WindowsEdition>, String> {
    use std::os::windows::process::CommandExt;
    use std::process::Command;

    let wim_arg = format!("/WimFile:{}", wim_path.display());
    let output = Command::new("dism")
        .args(["/Get-WimInfo", &wim_arg])
        .creation_flags(CREATE_NO_WINDOW)
        .output()
        .map_err(|err| format!("Failed to invoke DISM: {err}"))?;

    let stdout = String::from_utf8_lossy(&output.stdout).to_string();
    if !output.status.success() {
        let detail = command_error_detail(&output.stdout, &output.stderr);
        return Err(if detail.is_empty() {
            format!("dism /Get-WimInfo exited with status {}", output.status)
        } else {
            format!("DISM /Get-WimInfo failed: {detail}")
        });
    }

    let editions = parse_dism_wim_info(&stdout);
    if editions.is_empty() {
        return Err(format!(
            "No Windows editions found in '{}'",
            wim_path.display()
        ));
    }
    Ok(editions)
}

#[cfg(target_os = "windows")]
fn inspect_windows_image_os(image_path: &str, ext: &str) -> Result<WindowsImageInfo, String> {
    if ext == "iso" {
        let guard = MountedIsoGuard::mount(image_path)?;
        let (wim_path, wim_type) = find_install_wim_in_iso(&guard.root_path())?;
        let editions = run_dism_get_wim_info(&wim_path)?;
        guard.dismount()?;
        Ok(WindowsImageInfo {
            image_path: image_path.to_string(),
            wim_type,
            editions,
        })
    } else {
        let wim_path = Path::new(image_path);
        let editions = run_dism_get_wim_info(wim_path)?;
        Ok(WindowsImageInfo {
            image_path: image_path.to_string(),
            wim_type: ext.to_string(),
            editions,
        })
    }
}

#[cfg(target_os = "windows")]
#[derive(Deserialize)]
struct PartitionLetters {
    efi: String,
    os: String,
}

#[cfg(target_os = "windows")]
fn partition_target_disk(
    disk_number: u32,
    firmware: FirmwareTarget,
    efi_size_mib: u64,
    os_label: &str,
) -> Result<(char, char), String> {
    use std::os::windows::process::CommandExt;
    use std::process::Command;

    let style = match firmware {
        FirmwareTarget::UefiGpt => "GPT",
        FirmwareTarget::BiosMbr => "MBR",
    };

    let efi_partition_cmd = match firmware {
        FirmwareTarget::UefiGpt => format!(
            "New-Partition -DiskNumber {disk_number} -Size ({efi_size_mib} * 1MB) -GptType '{{c12a7328-f81f-11d2-ba4b-00a0c93ec93b}}' -AssignDriveLetter"
        ),
        FirmwareTarget::BiosMbr => format!(
            "New-Partition -DiskNumber {disk_number} -Size ({efi_size_mib} * 1MB) -MbrType FAT32 -IsActive -AssignDriveLetter"
        ),
    };

    let os_partition_cmd = match firmware {
        FirmwareTarget::UefiGpt => {
            format!("New-Partition -DiskNumber {disk_number} -UseMaximumSize -AssignDriveLetter")
        }
        FirmwareTarget::BiosMbr => format!(
            "New-Partition -DiskNumber {disk_number} -UseMaximumSize -MbrType IFS -AssignDriveLetter"
        ),
    };

    let script = format!(
        r#"$ErrorActionPreference = 'Stop'
{SET_PARTITION_STYLE_PS}
$disk = Get-Disk -Number {disk_number}
if ($disk.PartitionStyle -ne 'RAW') {{
  Clear-Disk -Number {disk_number} -RemoveData -RemoveOEM -Confirm:$false
}}
Set-SdtPartitionStyle {disk_number} {style}

function Ensure-DriveLetter($part) {{
  if ($part.DriveLetter -and ([string]$part.DriveLetter).Trim()) {{
    return [string]$part.DriveLetter
  }}
  $used = (Get-Volume | Where-Object {{ $_.DriveLetter }} | ForEach-Object {{ [string]$_.DriveLetter }})
  $free = ([char[]](68..90) | ForEach-Object {{ [string]$_ }} | Where-Object {{ $used -notcontains $_ }} | Select-Object -First 1)
  if (-not $free) {{
    throw 'No free drive letters available'
  }}
  $part | Set-Partition -NewDriveLetter $free
  return $free
}}

$efiPart = {efi_partition_cmd}
$efiLetter = Ensure-DriveLetter $efiPart
$efiPart = Get-Partition -DiskNumber {disk_number} -PartitionNumber $efiPart.PartitionNumber
$null = Format-Volume -Partition $efiPart -FileSystem FAT32 -NewFileSystemLabel 'EFI' -Confirm:$false

$osPart = {os_partition_cmd}
$osLetter = Ensure-DriveLetter $osPart
$osPart = Get-Partition -DiskNumber {disk_number} -PartitionNumber $osPart.PartitionNumber
if ($env:SDT_OS_LABEL) {{
  $null = Format-Volume -Partition $osPart -FileSystem NTFS -NewFileSystemLabel $env:SDT_OS_LABEL -Confirm:$false
}} else {{
  $null = Format-Volume -Partition $osPart -FileSystem NTFS -Confirm:$false
}}

@{{ efi = $efiLetter; os = $osLetter }} | ConvertTo-Json -Compress
"#
    );

    let output = Command::new("powershell")
        .args(["-NoProfile", "-NonInteractive", "-Command", &script])
        .env("SDT_OS_LABEL", os_label)
        .creation_flags(CREATE_NO_WINDOW)
        .output()
        .map_err(|err| format!("Failed to invoke PowerShell for partitioning: {err}"))?;

    if !output.status.success() {
        let detail = command_error_detail(&output.stdout, &output.stderr);
        return Err(if detail.is_empty() {
            format!("Disk partitioning exited with status {}", output.status)
        } else {
            format!("Disk partitioning failed: {detail}")
        });
    }

    let stdout = String::from_utf8_lossy(&output.stdout).trim().to_string();
    let parsed: PartitionLetters = serde_json::from_str(&stdout).map_err(|err| {
        format!("Failed to parse assigned drive letters from PowerShell output '{stdout}': {err}")
    })?;

    let efi_letter = parse_single_drive_letter(&parsed.efi, "EFI")?;
    let os_letter = parse_single_drive_letter(&parsed.os, "OS")?;
    if efi_letter == 'C' || os_letter == 'C' {
        return Err("Refusing operation: partitioned drive letter resolved to C:".to_string());
    }

    Ok((efi_letter, os_letter))
}

#[cfg(target_os = "windows")]
fn parse_single_drive_letter(raw: &str, role: &str) -> Result<char, String> {
    raw.trim()
        .chars()
        .find(|c| c.is_ascii_alphabetic())
        .map(|c| c.to_ascii_uppercase())
        .ok_or_else(|| {
            format!("PowerShell did not assign a valid drive letter to {role} partition")
        })
}

#[cfg(target_os = "windows")]
fn parse_dism_progress_percent(line: &str) -> Option<f64> {
    let pct_idx = line.find('%')?;
    let prefix = &line[..pct_idx];
    let start = prefix
        .rfind(|c: char| !(c.is_ascii_digit() || c == '.'))
        .map(|i| i + 1)
        .unwrap_or(0);
    let num_str = prefix[start..].trim();
    if num_str.is_empty() {
        return None;
    }
    let val = num_str.parse::<f64>().ok()?;
    if (0.0..=100.0).contains(&val) {
        Some(val)
    } else {
        None
    }
}

#[cfg(target_os = "windows")]
fn apply_wim_with_dism<F: FnMut(BootableProgressEvent)>(
    wim_path: &Path,
    edition_index: u32,
    os_drive: char,
    cancel: &AtomicBool,
    on_progress: &mut F,
) -> Result<bool, String> {
    use std::io::Read;
    use std::os::windows::process::CommandExt;
    use std::process::{Command, Stdio};

    let image_arg = format!("/ImageFile:{}", wim_path.display());
    let index_arg = format!("/Index:{edition_index}");
    let apply_arg = format!("/ApplyDir:{os_drive}:\\");

    let mut child = Command::new("dism")
        .args(["/Apply-Image", &image_arg, &index_arg, &apply_arg])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .creation_flags(CREATE_NO_WINDOW)
        .spawn()
        .map_err(|err| format!("Failed to spawn DISM /Apply-Image: {err}"))?;

    let mut stdout_pipe = child
        .stdout
        .take()
        .ok_or_else(|| "Failed to capture DISM stdout".to_string())?;
    let mut stderr_pipe = child
        .stderr
        .take()
        .ok_or_else(|| "Failed to capture DISM stderr".to_string())?;

    let mut stdout_acc = String::new();
    let mut stderr_buf = Vec::new();
    let mut cancelled = false;
    let mut last_percent = -1.0_f64;

    std::thread::scope(|scope| -> Result<(), String> {
        let stderr_handle = scope.spawn(|| {
            let mut err_bytes = Vec::new();
            let _ = stderr_pipe.read_to_end(&mut err_bytes);
            err_bytes
        });

        let mut chunk = [0u8; 512];
        let mut line_buf = String::new();
        loop {
            if cancel.load(Ordering::SeqCst) {
                cancelled = true;
                let _ = child.kill();
                break;
            }

            let read_n = stdout_pipe
                .read(&mut chunk)
                .map_err(|err| format!("Failed reading DISM output: {err}"))?;
            if read_n == 0 {
                break;
            }

            let text = String::from_utf8_lossy(&chunk[..read_n]);
            stdout_acc.push_str(&text);
            for ch in text.chars() {
                if ch == '\r' || ch == '\n' {
                    if let Some(dism_pct) = parse_dism_progress_percent(&line_buf)
                        && (dism_pct - last_percent).abs() >= 0.5
                    {
                        last_percent = dism_pct;
                        let overall = 25.0 + (dism_pct / 100.0) * 55.0;
                        on_progress(BootableProgressEvent {
                            phase: BootablePhase::ApplyingImage,
                            percent: overall,
                            message: format!("Applying Windows image ({dism_pct:.1}%)..."),
                        });
                    }
                    line_buf.clear();
                } else {
                    line_buf.push(ch);
                }
            }
        }

        if let Ok(bytes) = stderr_handle.join() {
            stderr_buf = bytes;
        }
        Ok(())
    })?;

    let status = child
        .wait()
        .map_err(|err| format!("Failed waiting for DISM process: {err}"))?;

    if cancelled || cancel.load(Ordering::SeqCst) {
        return Ok(true);
    }

    if !status.success() {
        let stderr_str = String::from_utf8_lossy(&stderr_buf).trim().to_string();
        let detail = if !stderr_str.is_empty() {
            stderr_str
        } else {
            stdout_acc.trim().to_string()
        };
        return Err(if detail.is_empty() {
            format!("DISM /Apply-Image exited with status {status}")
        } else {
            format!("DISM /Apply-Image failed: {detail}")
        });
    }

    Ok(false)
}

#[cfg(target_os = "windows")]
fn install_wtg_bootloader(
    os_drive: char,
    efi_drive: char,
    firmware: FirmwareTarget,
    portable_os_flag: bool,
) -> Result<(), String> {
    use std::os::windows::process::CommandExt;
    use std::process::Command;

    let windows_dir = format!("{os_drive}:\\Windows");
    let efi_target = format!("{efi_drive}:");
    let fw_arg = match firmware {
        FirmwareTarget::UefiGpt => "UEFI",
        FirmwareTarget::BiosMbr => "BIOS",
    };

    let output = Command::new("bcdboot")
        .args([&windows_dir, "/s", &efi_target, "/f", fw_arg])
        .creation_flags(CREATE_NO_WINDOW)
        .output()
        .map_err(|err| format!("Failed to invoke bcdboot: {err}"))?;

    if !output.status.success() {
        let detail = command_error_detail(&output.stdout, &output.stderr);
        return Err(if detail.is_empty() {
            format!("bcdboot exited with status {}", output.status)
        } else {
            format!("bcdboot failed: {detail}")
        });
    }

    if portable_os_flag {
        let hive_path = Path::new(&windows_dir)
            .join("System32")
            .join("config")
            .join("SYSTEM");
        let hive_guard = OfflineHiveGuard::load("HKLM\\SDT_WTG", &hive_path)?;

        let reg_out = Command::new("reg")
            .args([
                "add",
                "HKLM\\SDT_WTG\\ControlSet001\\Control",
                "/v",
                "PortableOperatingSystem",
                "/t",
                "REG_DWORD",
                "/d",
                "1",
                "/f",
            ])
            .creation_flags(CREATE_NO_WINDOW)
            .output()
            .map_err(|err| format!("Failed to invoke reg add: {err}"))?;

        if !reg_out.status.success() {
            let detail = command_error_detail(&reg_out.stdout, &reg_out.stderr);
            return Err(format!(
                "Failed to set PortableOperatingSystem flag in offline registry: {detail}"
            ));
        }

        hive_guard.unload()?;
    }

    Ok(())
}

#[cfg(target_os = "windows")]
struct FileCopyEntry {
    abs: std::path::PathBuf,
    rel: std::path::PathBuf,
}

#[cfg(target_os = "windows")]
fn measure_dir_bytes(dir: &Path) -> Result<(u64, Vec<FileCopyEntry>), String> {
    let mut stack = vec![(dir.to_path_buf(), std::path::PathBuf::new())];
    let mut files = Vec::new();
    let mut total_bytes = 0u64;

    while let Some((abs_dir, rel_dir)) = stack.pop() {
        let entries = std::fs::read_dir(&abs_dir)
            .map_err(|err| format!("Failed to read directory '{}': {err}", abs_dir.display()))?;
        for entry_res in entries {
            let entry =
                entry_res.map_err(|err| format!("Failed to inspect directory entry: {err}"))?;
            let file_type = entry
                .file_type()
                .map_err(|err| format!("Failed to inspect entry type: {err}"))?;
            let rel_path = rel_dir.join(entry.file_name());
            if file_type.is_dir() {
                stack.push((entry.path(), rel_path));
            } else if file_type.is_file() {
                let len = entry
                    .metadata()
                    .map_err(|err| {
                        format!(
                            "Failed to read metadata for '{}': {err}",
                            entry.path().display()
                        )
                    })?
                    .len();
                total_bytes = total_bytes.saturating_add(len);
                files.push(FileCopyEntry {
                    abs: entry.path(),
                    rel: rel_path,
                });
            }
        }
    }

    Ok((total_bytes, files))
}

#[cfg(target_os = "windows")]
fn copy_file_streaming(
    src: &Path,
    dst: &Path,
    copied_so_far: &mut u64,
    total_bytes: u64,
    cancel: &AtomicBool,
    on_progress: &mut impl FnMut(u64, u64),
) -> Result<bool, String> {
    use std::io::{Read, Write};

    if let Some(parent) = dst.parent() {
        std::fs::create_dir_all(parent)
            .map_err(|err| format!("Failed to create directory '{}': {err}", parent.display()))?;
    }

    let mut reader = std::fs::File::open(src)
        .map_err(|err| format!("Failed to open source file '{}': {err}", src.display()))?;
    let mut writer = std::fs::File::create(dst).map_err(|err| {
        format!(
            "Failed to create destination file '{}': {err}",
            dst.display()
        )
    })?;

    let mut buf = vec![0u8; 1024 * 1024];
    loop {
        if cancel.load(Ordering::SeqCst) {
            return Ok(true);
        }
        let n = reader
            .read(&mut buf)
            .map_err(|err| format!("Failed reading '{}': {err}", src.display()))?;
        if n == 0 {
            break;
        }
        writer
            .write_all(&buf[..n])
            .map_err(|err| format!("Failed writing '{}': {err}", dst.display()))?;
        *copied_so_far = copied_so_far.saturating_add(n as u64);
        on_progress(*copied_so_far, total_bytes);
    }

    writer
        .flush()
        .map_err(|err| format!("Failed flushing '{}': {err}", dst.display()))?;
    Ok(false)
}

#[cfg(target_os = "windows")]
fn copy_windows_installer_files<F: FnMut(BootableProgressEvent)>(
    iso_root: &Path,
    efi_drive: char,
    os_drive: char,
    cancel: &AtomicBool,
    on_progress: &mut F,
) -> Result<bool, String> {
    let efi_root = std::path::PathBuf::from(format!("{efi_drive}:\\"));
    let os_root = std::path::PathBuf::from(format!("{os_drive}:\\"));

    let (iso_total, iso_files) = measure_dir_bytes(iso_root)?;

    let mut efi_files: Vec<FileCopyEntry> = Vec::new();
    let mut efi_total = 0u64;

    for subdir in ["boot", "efi"] {
        let src_sub = iso_root.join(subdir);
        if src_sub.is_dir() {
            let (sub_bytes, sub_files) = measure_dir_bytes(&src_sub)?;
            efi_total = efi_total.saturating_add(sub_bytes);
            for item in sub_files {
                efi_files.push(FileCopyEntry {
                    abs: item.abs,
                    rel: Path::new(subdir).join(item.rel),
                });
            }
        }
    }

    let boot_wim_src = iso_root.join("sources").join("boot.wim");
    if boot_wim_src.is_file() {
        let len = std::fs::metadata(&boot_wim_src)
            .map_err(|err| {
                format!(
                    "Failed to read metadata for '{}': {err}",
                    boot_wim_src.display()
                )
            })?
            .len();
        efi_total = efi_total.saturating_add(len);
        efi_files.push(FileCopyEntry {
            abs: boot_wim_src,
            rel: std::path::PathBuf::from("sources").join("boot.wim"),
        });
    }

    let grand_total = iso_total.saturating_add(efi_total).max(1);
    let mut copied = 0u64;
    let mut last_pct = -1.0_f64;

    let mut emit = |done: u64, total: u64| {
        let ratio = (done as f64 / total as f64).clamp(0.0, 1.0);
        let overall = 25.0 + ratio * 60.0;
        if (overall - last_pct).abs() >= 0.5 || done == total {
            last_pct = overall;
            on_progress(BootableProgressEvent {
                phase: BootablePhase::ApplyingImage,
                percent: overall,
                message: format!("Copying Windows installer files ({:.1}%)...", ratio * 100.0),
            });
        }
    };

    for item in &iso_files {
        let dst = os_root.join(&item.rel);
        if copy_file_streaming(&item.abs, &dst, &mut copied, grand_total, cancel, &mut emit)? {
            return Ok(true);
        }
    }

    for item in &efi_files {
        let dst = efi_root.join(&item.rel);
        if copy_file_streaming(&item.abs, &dst, &mut copied, grand_total, cancel, &mut emit)? {
            return Ok(true);
        }
    }

    Ok(false)
}

#[cfg(target_os = "windows")]
fn install_installer_mbr_bootsect(iso_root: &Path, efi_drive: char) -> Result<(), String> {
    use std::os::windows::process::CommandExt;
    use std::process::Command;

    let iso_bootsect = iso_root.join("boot").join("bootsect.exe");
    let target = format!("{efi_drive}:");

    let cmd_res = if iso_bootsect.is_file() {
        Command::new(&iso_bootsect)
            .args(["/nt60", &target, "/mbr"])
            .creation_flags(CREATE_NO_WINDOW)
            .output()
    } else {
        Command::new("bootsect")
            .args(["/nt60", &target, "/mbr"])
            .creation_flags(CREATE_NO_WINDOW)
            .output()
    };

    let output = match cmd_res {
        Ok(out) => out,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(err) => return Err(format!("Failed to invoke bootsect: {err}")),
    };

    if !output.status.success() {
        let detail = command_error_detail(&output.stdout, &output.stderr);
        return Err(if detail.is_empty() {
            format!("bootsect exited with status {}", output.status)
        } else {
            format!("bootsect failed: {detail}")
        });
    }

    Ok(())
}

#[cfg(target_os = "windows")]
#[allow(clippy::too_many_arguments)]
fn run_create_bootable_windows_disk_os<F: FnMut(BootableProgressEvent)>(
    device: &StorageDevice,
    req: &BootableWindowsRequest,
    image_path: &str,
    efi_label: String,
    os_label: String,
    start: Instant,
    cancel: &AtomicBool,
    on_progress: &mut F,
) -> Result<BootableWindowsReport, String> {
    let disk_number = parse_windows_disk_number(&device.id)?;
    let is_iso = image_path.to_ascii_lowercase().ends_with(".iso");

    let iso_guard = if is_iso {
        on_progress(BootableProgressEvent {
            phase: BootablePhase::MountingIso,
            percent: 5.0,
            message: "Mounting Windows ISO image...".to_string(),
        });
        Some(MountedIsoGuard::mount(image_path)?)
    } else {
        None
    };

    if cancel.load(Ordering::SeqCst) {
        return Ok(cancelled_report(
            device,
            req,
            None,
            efi_label,
            os_label,
            start,
            on_progress,
        ));
    }

    let (wim_path, edition_name, efi_size_mib) = match req.mode {
        BootableMode::WindowsToGo => {
            let wim = if let Some(guard) = iso_guard.as_ref() {
                find_install_wim_in_iso(&guard.root_path())?.0
            } else {
                std::path::PathBuf::from(image_path)
            };
            let editions = run_dism_get_wim_info(&wim)?;
            let chosen = editions
                .iter()
                .find(|ed| ed.index == req.edition_index)
                .ok_or_else(|| {
                    format!(
                        "Requested edition index {} not found in '{}'",
                        req.edition_index,
                        wim.display()
                    )
                })?;
            (Some(wim), Some(chosen.name.clone()), 260u64)
        }
        BootableMode::WindowsInstaller => {
            let guard = iso_guard
                .as_ref()
                .ok_or_else(|| "Windows Installer mode requires a mounted ISO".to_string())?;
            let iso_root = guard.root_path();
            let boot_wim = iso_root.join("sources").join("boot.wim");
            let boot_wim_mib = if boot_wim.is_file() {
                let bytes = std::fs::metadata(&boot_wim)
                    .map_err(|err| format!("Failed to read boot.wim metadata: {err}"))?
                    .len();
                bytes.div_ceil(1024 * 1024)
            } else {
                0
            };
            let size_mib = 260u64.max(boot_wim_mib.saturating_add(128));
            (None, None, size_mib)
        }
    };

    if cancel.load(Ordering::SeqCst) {
        return Ok(cancelled_report(
            device,
            req,
            edition_name,
            efi_label,
            os_label,
            start,
            on_progress,
        ));
    }

    on_progress(BootableProgressEvent {
        phase: BootablePhase::Partitioning,
        percent: 15.0,
        message: format!(
            "Partitioning {} ({} FAT32 EFI + NTFS)...",
            device.name,
            format_bytes(efi_size_mib * 1024 * 1024)
        ),
    });

    let (efi_drive, os_drive) =
        partition_target_disk(disk_number, req.firmware, efi_size_mib, &os_label)?;

    if cancel.load(Ordering::SeqCst) {
        return Ok(cancelled_report(
            device,
            req,
            edition_name,
            efi_label,
            os_label,
            start,
            on_progress,
        ));
    }

    match req.mode {
        BootableMode::WindowsToGo => {
            let wim = wim_path
                .as_ref()
                .ok_or_else(|| "Missing WIM path".to_string())?;
            on_progress(BootableProgressEvent {
                phase: BootablePhase::ApplyingImage,
                percent: 25.0,
                message: format!(
                    "Applying Windows image (Index {}) to {os_drive}:\\...",
                    req.edition_index
                ),
            });
            if apply_wim_with_dism(wim, req.edition_index, os_drive, cancel, on_progress)? {
                return Ok(cancelled_report(
                    device,
                    req,
                    edition_name,
                    efi_label,
                    os_label,
                    start,
                    on_progress,
                ));
            }

            on_progress(BootableProgressEvent {
                phase: BootablePhase::InstallingBootloader,
                percent: 85.0,
                message: "Installing Windows To Go bootloader...".to_string(),
            });
            install_wtg_bootloader(os_drive, efi_drive, req.firmware, req.portable_os_flag)?;
        }
        BootableMode::WindowsInstaller => {
            let guard = iso_guard
                .as_ref()
                .ok_or_else(|| "Missing mounted ISO handle".to_string())?;
            let iso_root = guard.root_path();
            on_progress(BootableProgressEvent {
                phase: BootablePhase::ApplyingImage,
                percent: 25.0,
                message: "Copying Windows installer files to target partitions...".to_string(),
            });
            if copy_windows_installer_files(&iso_root, efi_drive, os_drive, cancel, on_progress)? {
                return Ok(cancelled_report(
                    device,
                    req,
                    edition_name,
                    efi_label,
                    os_label,
                    start,
                    on_progress,
                ));
            }

            on_progress(BootableProgressEvent {
                phase: BootablePhase::InstallingBootloader,
                percent: 88.0,
                message: "Configuring installer boot files...".to_string(),
            });
            if req.firmware == FirmwareTarget::BiosMbr {
                install_installer_mbr_bootsect(&iso_root, efi_drive)?;
            }
        }
    }

    on_progress(BootableProgressEvent {
        phase: BootablePhase::Cleanup,
        percent: 95.0,
        message: "Dismounting temporary ISO image...".to_string(),
    });
    if let Some(guard) = iso_guard {
        guard.dismount()?;
    }

    on_progress(BootableProgressEvent {
        phase: BootablePhase::Complete,
        percent: 100.0,
        message: "Bootable Windows disk created successfully".to_string(),
    });

    let mode_label = match req.mode {
        BootableMode::WindowsToGo => "Windows To Go",
        BootableMode::WindowsInstaller => "Windows Installer",
    };
    let fw_label = match req.firmware {
        FirmwareTarget::UefiGpt => "UEFI/GPT",
        FirmwareTarget::BiosMbr => "BIOS/MBR",
    };
    let summary = match edition_name.as_deref() {
        Some(ed) => format!("Created {mode_label} ({ed}, {fw_label}) on {}", device.name),
        None => format!("Created {mode_label} ({fw_label}) on {}", device.name),
    };

    Ok(BootableWindowsReport {
        device_id: device.id.clone(),
        mode: req.mode,
        firmware: req.firmware,
        edition_name,
        efi_partition_label: efi_label,
        os_partition_label: os_label,
        elapsed_ms: start.elapsed().as_millis() as u64,
        cancelled: false,
        summary,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn usb_32g() -> StorageDevice {
        StorageDevice {
            id: r"\\.\PhysicalDrive2".into(),
            name: "SanDisk Extreme Pro".into(),
            bus_type: "USB".into(),
            reported_bytes: 32 * 1024 * 1024 * 1024,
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
            reported_bytes: 512 * 1024 * 1024 * 1024,
            logical_sector_size: 512,
            removable: false,
            is_system_disk: true,
            mount_points: vec!["C:\\".into()],
            stable_id: None,
        }
    }

    #[test]
    fn parses_multi_edition_dism_wim_info_and_empty_output() {
        let sample = "\r\nDeployment Image Servicing and Management tool\r\n\
            Version: 10.0.22621.2792\r\n\r\n\
            Details for image : D:\\sources\\install.wim\r\n\r\n\
            Index : 1\r\n\
            Name : Windows 11 Home\r\n\
            Description : Windows 11 Home\r\n\
            Size : 18,234,567,890 bytes\r\n\r\n\
            Index : 2\r\n\
            Name : Windows 11 Pro\r\n\
            Description : Windows 11 Pro Edition\r\n\
            Size : 18,654,321,000 bytes\r\n\r\n\
            Index : 3\r\n\
            Name : Windows 11 Enterprise\r\n\
            Description : Windows 11 Enterprise\r\n\
            Size : 19 000 123 456 bytes\r\n\r\n\
            The operation completed successfully.\r\n";

        let editions = parse_dism_wim_info(sample);
        assert_eq!(editions.len(), 3);

        assert_eq!(editions[0].index, 1);
        assert_eq!(editions[0].name, "Windows 11 Home");
        assert_eq!(editions[0].description, "Windows 11 Home");
        assert_eq!(editions[0].size_bytes, 18_234_567_890);

        assert_eq!(editions[1].index, 2);
        assert_eq!(editions[1].name, "Windows 11 Pro");
        assert_eq!(editions[1].description, "Windows 11 Pro Edition");
        assert_eq!(editions[1].size_bytes, 18_654_321_000);

        assert_eq!(editions[2].index, 3);
        assert_eq!(editions[2].name, "Windows 11 Enterprise");
        assert_eq!(editions[2].description, "Windows 11 Enterprise");
        assert_eq!(editions[2].size_bytes, 19_000_123_456);

        assert!(parse_dism_wim_info("").is_empty());
        assert!(parse_dism_wim_info("The operation completed successfully.").is_empty());
    }

    #[test]
    fn validate_bootable_request_refuses_system_disk() {
        let sys = system_nvme();
        let req = BootableWindowsRequest {
            mode: BootableMode::WindowsToGo,
            image_path: r"D:\ISOs\Win11.iso".into(),
            edition_index: 1,
            firmware: FirmwareTarget::UefiGpt,
            label: "WIN_TO_GO".into(),
            portable_os_flag: true,
        };
        let err = validate_bootable_request(&sys, &req).unwrap_err();
        assert!(err.contains("Refusing destructive operation"));
    }

    #[test]
    fn validate_bootable_request_refuses_undersized_disks() {
        let mut small_wtg = usb_32g();
        small_wtg.reported_bytes = 16 * 1024 * 1024 * 1024 - 1;
        let wtg_req = BootableWindowsRequest {
            mode: BootableMode::WindowsToGo,
            image_path: r"D:\Win11.iso".into(),
            edition_index: 1,
            firmware: FirmwareTarget::UefiGpt,
            label: "WTG".into(),
            portable_os_flag: true,
        };
        let err_wtg = validate_bootable_request(&small_wtg, &wtg_req).unwrap_err();
        assert!(err_wtg.contains("capacity is 17.2 GB"));

        let mut small_inst = usb_32g();
        small_inst.reported_bytes = 8 * 1024 * 1024 * 1024 - 1;
        let inst_req = BootableWindowsRequest {
            mode: BootableMode::WindowsInstaller,
            image_path: r"D:\Win11.iso".into(),
            edition_index: 1,
            firmware: FirmwareTarget::UefiGpt,
            label: "INSTALL".into(),
            portable_os_flag: false,
        };
        let err_inst = validate_bootable_request(&small_inst, &inst_req).unwrap_err();
        assert!(err_inst.contains("capacity is 8.6 GB"));
    }

    #[test]
    fn validate_bootable_request_rejects_bad_extensions_installer_wim_and_injection_labels() {
        let usb = usb_32g();

        let bad_ext = BootableWindowsRequest {
            mode: BootableMode::WindowsToGo,
            image_path: r"D:\Win11.img".into(),
            edition_index: 1,
            firmware: FirmwareTarget::UefiGpt,
            label: "WTG".into(),
            portable_os_flag: true,
        };
        assert!(validate_bootable_request(&usb, &bad_ext).is_err());

        for non_iso in [r"D:\sources\install.wim", r"D:\sources\install.esd"] {
            let inst_non_iso = BootableWindowsRequest {
                mode: BootableMode::WindowsInstaller,
                image_path: non_iso.into(),
                edition_index: 1,
                firmware: FirmwareTarget::UefiGpt,
                label: "WIN11".into(),
                portable_os_flag: false,
            };
            let err = validate_bootable_request(&usb, &inst_non_iso).unwrap_err();
            assert!(err.contains(".iso"));
        }

        let bad_index = BootableWindowsRequest {
            mode: BootableMode::WindowsToGo,
            image_path: r"D:\Win11.iso".into(),
            edition_index: 0,
            firmware: FirmwareTarget::UefiGpt,
            label: "WTG".into(),
            portable_os_flag: true,
        };
        assert!(validate_bootable_request(&usb, &bad_index).is_err());

        for bad_label in ["WIN;calc", "A|B", "$(whoami)", "O'Reilly", "a/b", "a\\b"] {
            let bad_lbl_req = BootableWindowsRequest {
                mode: BootableMode::WindowsToGo,
                image_path: r"D:\Win11.iso".into(),
                edition_index: 1,
                firmware: FirmwareTarget::UefiGpt,
                label: bad_label.into(),
                portable_os_flag: true,
            };
            let err = validate_bootable_request(&usb, &bad_lbl_req).unwrap_err();
            assert!(err.contains("disallowed character"));
        }

        let too_long = BootableWindowsRequest {
            mode: BootableMode::WindowsToGo,
            image_path: r"D:\Win11.iso".into(),
            edition_index: 1,
            firmware: FirmwareTarget::UefiGpt,
            label: "A".repeat(33),
            portable_os_flag: true,
        };
        assert!(
            validate_bootable_request(&usb, &too_long)
                .unwrap_err()
                .contains("32")
        );
    }

    #[test]
    fn validate_bootable_request_accepts_valid_usb_ssd_hdd_requests() {
        let usb = usb_32g();
        let wtg_iso = BootableWindowsRequest {
            mode: BootableMode::WindowsToGo,
            image_path: r"D:\ISOs\Win11_24H2.ISO".into(),
            edition_index: 2,
            firmware: FirmwareTarget::UefiGpt,
            label: "  Win11_ToGo-1 ".into(),
            portable_os_flag: true,
        };
        assert_eq!(
            validate_bootable_request(&usb, &wtg_iso).unwrap(),
            "Win11_ToGo-1"
        );

        let ext_ssd = StorageDevice {
            id: r"\\.\PhysicalDrive4".into(),
            name: "Samsung T7 SSD".into(),
            bus_type: "USB".into(),
            reported_bytes: 500 * 1024 * 1024 * 1024,
            logical_sector_size: 512,
            removable: false,
            is_system_disk: false,
            mount_points: vec!["F:\\".into()],
            stable_id: None,
        };
        let wtg_esd = BootableWindowsRequest {
            mode: BootableMode::WindowsToGo,
            image_path: r"D:\sources\install.esd".into(),
            edition_index: 1,
            firmware: FirmwareTarget::BiosMbr,
            label: "SSD_WTG".into(),
            portable_os_flag: true,
        };
        assert_eq!(
            validate_bootable_request(&ext_ssd, &wtg_esd).unwrap(),
            "SSD_WTG"
        );

        let hdd_8g = StorageDevice {
            id: r"\\.\PhysicalDrive5".into(),
            name: "External HDD".into(),
            bus_type: "SATA".into(),
            reported_bytes: 8 * 1024 * 1024 * 1024,
            logical_sector_size: 512,
            removable: false,
            is_system_disk: false,
            mount_points: vec![],
            stable_id: None,
        };
        let installer_req = BootableWindowsRequest {
            mode: BootableMode::WindowsInstaller,
            image_path: r"D:\Win11.iso".into(),
            edition_index: 0,
            firmware: FirmwareTarget::UefiGpt,
            label: "WIN11 INSTALL".into(),
            portable_os_flag: false,
        };
        assert_eq!(
            validate_bootable_request(&hdd_8g, &installer_req).unwrap(),
            "WIN11 INSTALL"
        );
    }

    #[test]
    fn serializes_bootable_types_in_camel_case() {
        let req = BootableWindowsRequest {
            mode: BootableMode::WindowsToGo,
            image_path: r"D:\Win11.iso".into(),
            edition_index: 2,
            firmware: FirmwareTarget::UefiGpt,
            label: "WIN_TO_GO".into(),
            portable_os_flag: true,
        };
        let req_json = serde_json::to_value(&req).unwrap();
        assert_eq!(req_json["mode"], "windowsToGo");
        assert_eq!(req_json["imagePath"], r"D:\Win11.iso");
        assert_eq!(req_json["editionIndex"], 2);
        assert_eq!(req_json["firmware"], "uefiGpt");
        assert_eq!(req_json["label"], "WIN_TO_GO");
        assert_eq!(req_json["portableOsFlag"], true);

        let edition = WindowsEdition {
            index: 2,
            name: "Windows 11 Pro".into(),
            description: "Windows 11 Pro".into(),
            size_bytes: 18_654_321_000,
        };
        let ed_json = serde_json::to_value(&edition).unwrap();
        assert_eq!(ed_json["sizeBytes"], 18_654_321_000u64);

        let info = WindowsImageInfo {
            image_path: r"D:\Win11.iso".into(),
            wim_type: "wim".into(),
            editions: vec![edition],
        };
        let info_json = serde_json::to_value(&info).unwrap();
        assert_eq!(info_json["imagePath"], r"D:\Win11.iso");
        assert_eq!(info_json["wimType"], "wim");

        let evt = BootableProgressEvent {
            phase: BootablePhase::InstallingBootloader,
            percent: 85.0,
            message: "Installing bootloader...".into(),
        };
        let evt_json = serde_json::to_value(&evt).unwrap();
        assert_eq!(evt_json["phase"], "installingBootloader");
        assert_eq!(evt_json["percent"], 85.0);

        let report = BootableWindowsReport {
            device_id: r"\\.\PhysicalDrive2".into(),
            mode: BootableMode::WindowsInstaller,
            firmware: FirmwareTarget::BiosMbr,
            edition_name: Some("Windows 11 Pro".into()),
            efi_partition_label: "EFI".into(),
            os_partition_label: "WIN11".into(),
            elapsed_ms: 42_000,
            cancelled: false,
            summary: "Done".into(),
        };
        let rep_json = serde_json::to_value(&report).unwrap();
        assert_eq!(rep_json["deviceId"], r"\\.\PhysicalDrive2");
        assert_eq!(rep_json["mode"], "windowsInstaller");
        assert_eq!(rep_json["firmware"], "biosMbr");
        assert_eq!(rep_json["editionName"], "Windows 11 Pro");
        assert_eq!(rep_json["efiPartitionLabel"], "EFI");
        assert_eq!(rep_json["osPartitionLabel"], "WIN11");
        assert_eq!(rep_json["elapsedMs"], 42_000);
        assert_eq!(rep_json["cancelled"], false);
    }
}
