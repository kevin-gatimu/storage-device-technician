#![cfg_attr(not(any(test, target_os = "windows")), allow(dead_code))]

use serde::Deserialize;
use serde_json::Value;

use crate::storage::StorageDevice;

use super::{combine_stable_id, normalize_bus_type, push_unique_mount};

#[cfg(target_os = "windows")]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

#[cfg(target_os = "windows")]
const POWERSHELL_DISCOVERY_SCRIPT: &str = r#"
[Console]::OutputEncoding = [System.Text.Encoding]::UTF8
Get-Disk | Sort-Object Number | ForEach-Object {
  $d = $_
  $parts = @(Get-Partition -DiskNumber $d.Number -ErrorAction SilentlyContinue)
  $vols = @($parts | Get-Volume -ErrorAction SilentlyContinue)
  $mounts = @(
    $parts | ForEach-Object {
      if ($_.DriveLetter -and [int]$_.DriveLetter -ne 0) { "$($_.DriveLetter):\" }
      if ($_.AccessPaths) { $_.AccessPaths }
    }
    $vols | ForEach-Object {
      if ($_.DriveLetter -and [int]$_.DriveLetter -ne 0) { "$($_.DriveLetter):\" }
    }
  ) | Where-Object { $_ -and $_ -notlike '\\?\Volume*' } | Select-Object -Unique
  [PSCustomObject]@{
    Number = $d.Number
    FriendlyName = $d.FriendlyName
    BusType = [string]$d.BusType
    Size = $d.Size
    LogicalSectorSize = $d.LogicalSectorSize
    IsSystem = [bool]$d.IsSystem
    IsBoot = [bool]$d.IsBoot
    IsRemovable = [bool]$d.IsRemovable -or (($vols | Where-Object { $_.DriveType -eq 'Removable' }).Count -gt 0)
    MountPoints = @($mounts)
    SerialNumber = [string]$d.SerialNumber
    UniqueId = [string]$d.UniqueId
  }
} | ConvertTo-Json -Depth 3
"#;

#[cfg(target_os = "windows")]
pub(crate) fn discover() -> Result<Vec<StorageDevice>, String> {
    use std::os::windows::process::CommandExt;
    use std::process::Command;

    let output = Command::new("powershell")
        .args([
            "-NoProfile",
            "-NonInteractive",
            "-Command",
            POWERSHELL_DISCOVERY_SCRIPT,
        ])
        .creation_flags(CREATE_NO_WINDOW)
        .output()
        .map_err(|err| format!("Failed to invoke PowerShell for disk discovery: {err}"))?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
        return Err(if stderr.is_empty() {
            format!(
                "PowerShell disk discovery exited with status {}",
                output.status
            )
        } else {
            format!("PowerShell disk discovery failed: {stderr}")
        });
    }

    let stdout = String::from_utf8_lossy(&output.stdout);
    let system_drive = std::env::var("SystemDrive").unwrap_or_else(|_| "C:".to_string());
    parse_windows_disks_json(&stdout, &system_drive)
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "PascalCase")]
struct RawWindowsDisk {
    number: u32,
    #[serde(default)]
    friendly_name: Option<String>,
    #[serde(default)]
    bus_type: Option<Value>,
    #[serde(default)]
    size: Option<u64>,
    #[serde(default)]
    logical_sector_size: Option<u32>,
    #[serde(default)]
    is_system: Option<bool>,
    #[serde(default)]
    is_boot: Option<bool>,
    #[serde(default)]
    is_removable: Option<bool>,
    #[serde(default)]
    mount_points: Option<Value>,
    #[serde(default)]
    drive_letters: Option<Value>,
    #[serde(default)]
    serial_number: Option<String>,
    #[serde(default)]
    unique_id: Option<String>,
}

/// Parses PowerShell `Get-Disk` JSON output (single object or array) into `StorageDevice` entries.
pub(crate) fn parse_windows_disks_json(
    json: &str,
    system_drive: &str,
) -> Result<Vec<StorageDevice>, String> {
    let trimmed = json.trim();
    if trimmed.is_empty() || trimmed == "null" {
        return Ok(Vec::new());
    }

    let parsed: Value = serde_json::from_str(trimmed)
        .map_err(|err| format!("Failed to parse Windows disk JSON: {err}"))?;

    let items = match parsed {
        Value::Null => return Ok(Vec::new()),
        Value::Object(_) => vec![parsed],
        Value::Array(items) => items,
        _ => {
            return Err("Expected a JSON object or array from Windows disk discovery".to_string());
        }
    };

    let normalized_sys_drive = normalize_drive_root(system_drive);
    let mut devices = Vec::with_capacity(items.len());

    for item in items {
        let raw: RawWindowsDisk = serde_json::from_value(item)
            .map_err(|err| format!("Invalid Windows disk entry in JSON: {err}"))?;

        let id = format!("\\\\.\\PhysicalDrive{}", raw.number);
        let name = raw
            .friendly_name
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned)
            .unwrap_or_else(|| format!("PhysicalDrive{}", raw.number));

        let bus_type = parse_bus_type(raw.bus_type.as_ref());
        let reported_bytes = raw.size.unwrap_or(0);
        let logical_sector_size = match raw.logical_sector_size {
            Some(sz) if sz > 0 => sz,
            _ => 512,
        };

        let mut mount_points = Vec::new();
        collect_mounts(&mut mount_points, raw.mount_points.as_ref());
        collect_mounts(&mut mount_points, raw.drive_letters.as_ref());

        let matches_system_drive = normalized_sys_drive.as_deref().is_some_and(|sys_root| {
            mount_points
                .iter()
                .any(|mount| mount.eq_ignore_ascii_case(sys_root))
        });

        let is_system_disk =
            raw.is_system.unwrap_or(false) || raw.is_boot.unwrap_or(false) || matches_system_drive;
        let removable = raw.is_removable.unwrap_or(false)
            || bus_type.eq_ignore_ascii_case("USB")
            || bus_type.eq_ignore_ascii_case("SD");

        devices.push(StorageDevice {
            id,
            name,
            bus_type,
            reported_bytes,
            logical_sector_size,
            removable,
            is_system_disk,
            mount_points,
            stable_id: combine_stable_id(&[
                ("serial", raw.serial_number.as_deref()),
                ("uid", raw.unique_id.as_deref()),
            ]),
        });
    }

    Ok(devices)
}

fn parse_bus_type(value: Option<&Value>) -> String {
    match value {
        Some(Value::String(s)) => normalize_bus_type(s),
        Some(Value::Number(num)) => match num.as_u64() {
            Some(3) => "ATA".to_string(),
            Some(7) => "USB".to_string(),
            Some(8) => "RAID".to_string(),
            Some(10) => "SAS".to_string(),
            Some(11) => "SATA".to_string(),
            Some(12) => "SD".to_string(),
            Some(13) => "MMC".to_string(),
            Some(17) => "NVMe".to_string(),
            _ => "Unknown".to_string(),
        },
        _ => "Unknown".to_string(),
    }
}

fn collect_mounts(mounts: &mut Vec<String>, value: Option<&Value>) {
    match value {
        Some(Value::String(s)) => {
            if let Some(normalized) = normalize_mount_point(s) {
                push_unique_mount(mounts, normalized);
            }
        }
        Some(Value::Array(items)) => {
            for item in items {
                if let Some(s) = item.as_str()
                    && let Some(normalized) = normalize_mount_point(s)
                {
                    push_unique_mount(mounts, normalized);
                }
            }
        }
        _ => {}
    }
}

fn normalize_mount_point(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.starts_with(r"\\?\Volume") {
        return None;
    }

    if let Some(drive_root) = normalize_drive_root(trimmed) {
        return Some(drive_root);
    }

    Some(trimmed.to_string())
}

fn normalize_drive_root(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    let bytes = trimmed.as_bytes();
    if bytes.len() == 1 && bytes[0].is_ascii_alphabetic() {
        let letter = (bytes[0] as char).to_ascii_uppercase();
        return Some(format!("{letter}:\\"));
    }
    if bytes.len() == 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' {
        let letter = (bytes[0] as char).to_ascii_uppercase();
        return Some(format!("{letter}:\\"));
    }
    if bytes.len() == 3
        && bytes[0].is_ascii_alphabetic()
        && bytes[1] == b':'
        && (bytes[2] == b'\\' || bytes[2] == b'/')
    {
        let letter = (bytes[0] as char).to_ascii_uppercase();
        return Some(format!("{letter}:\\"));
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_single_object_system_disk_from_powershell() {
        // PowerShell ConvertTo-Json emits a single object rather than an array for 1 disk.
        let json = r#"{
            "Number": 0,
            "FriendlyName": "SAMSUNG MZAL81T0HFLB-00BL2",
            "BusType": "NVMe",
            "Size": 1024209543168,
            "LogicalSectorSize": 512,
            "IsSystem": true,
            "IsBoot": true,
            "IsRemovable": null,
            "MountPoints": ["C:\\", "D:\\"]
        }"#;

        let devices = parse_windows_disks_json(json, "C:").unwrap();
        assert_eq!(devices.len(), 1);
        assert_eq!(devices[0].id, r"\\.\PhysicalDrive0");
        assert_eq!(devices[0].name, "SAMSUNG MZAL81T0HFLB-00BL2");
        assert_eq!(devices[0].bus_type, "NVMe");
        assert_eq!(devices[0].reported_bytes, 1_024_209_543_168);
        assert_eq!(devices[0].logical_sector_size, 512);
        assert!(!devices[0].removable);
        assert!(devices[0].is_system_disk);
        assert_eq!(devices[0].mount_points, vec!["C:\\", "D:\\"]);
    }

    #[test]
    fn detects_system_disk_via_system_drive_even_when_flags_false() {
        let json = r#"{
            "Number": 0,
            "FriendlyName": "System SSD",
            "BusType": "SATA",
            "Size": 512110190592,
            "LogicalSectorSize": 512,
            "IsSystem": false,
            "IsBoot": false,
            "IsRemovable": false,
            "MountPoints": "c:\\"
        }"#;

        let devices = parse_windows_disks_json(json, "C:").unwrap();
        assert_eq!(devices.len(), 1);
        assert!(devices[0].is_system_disk);
        assert_eq!(devices[0].mount_points, vec!["C:\\"]);
    }

    #[test]
    fn parses_array_with_system_nvme_and_removable_usb_flash() {
        let json = r#"[
            {
                "Number": 0,
                "FriendlyName": "WD Black SN850X",
                "BusType": "NVMe",
                "Size": 1000204886016,
                "LogicalSectorSize": 512,
                "IsSystem": true,
                "IsBoot": true,
                "IsRemovable": false,
                "MountPoints": ["C:\\"]
            },
            {
                "Number": 1,
                "FriendlyName": "SanDisk Ultra USB 3.0",
                "BusType": "USB",
                "Size": 61530439680,
                "LogicalSectorSize": 512,
                "IsSystem": false,
                "IsBoot": false,
                "IsRemovable": true,
                "MountPoints": ["E:\\"]
            },
            {
                "Number": 2,
                "FriendlyName": "SDXC Card Reader",
                "BusType": "SD",
                "Size": 127865454592,
                "LogicalSectorSize": 512,
                "IsSystem": false,
                "IsBoot": false,
                "IsRemovable": false,
                "MountPoints": null
            }
        ]"#;

        let devices = parse_windows_disks_json(json, "C:\\").unwrap();
        assert_eq!(devices.len(), 3);

        assert!(devices[0].is_system_disk);
        assert!(!devices[0].removable);

        assert_eq!(devices[1].id, r"\\.\PhysicalDrive1");
        assert_eq!(devices[1].bus_type, "USB");
        assert!(devices[1].removable);
        assert!(!devices[1].is_system_disk);
        assert_eq!(devices[1].mount_points, vec!["E:\\"]);

        assert_eq!(devices[2].id, r"\\.\PhysicalDrive2");
        assert_eq!(devices[2].bus_type, "SD");
        assert!(devices[2].removable);
        assert!(!devices[2].is_system_disk);
        assert!(devices[2].mount_points.is_empty());
    }

    #[test]
    fn parses_serial_and_unique_id_into_stable_id() {
        let json = r#"[
            {"Number": 1, "SerialNumber": " 4C530001 ", "UniqueId": "5000C500A1B2"},
            {"Number": 2, "SerialNumber": "0000_0000_0000_0000.", "UniqueId": ""},
            {"Number": 3, "SerialNumber": null}
        ]"#;
        let devices = parse_windows_disks_json(json, "C:").unwrap();
        assert_eq!(
            devices[0].stable_id.as_deref(),
            Some("serial:4C530001|uid:5000C500A1B2")
        );
        assert_eq!(devices[1].stable_id, None);
        assert_eq!(devices[2].stable_id, None);
    }

    #[test]
    fn handles_empty_and_null_windows_output() {
        assert_eq!(parse_windows_disks_json("", "C:").unwrap(), Vec::new());
        assert_eq!(
            parse_windows_disks_json("   \r\n  ", "C:").unwrap(),
            Vec::new()
        );
        assert_eq!(parse_windows_disks_json("null", "C:").unwrap(), Vec::new());
    }

    #[test]
    fn rejects_malformed_windows_json() {
        let err = parse_windows_disks_json("{bad json", "C:").unwrap_err();
        assert!(err.contains("Failed to parse Windows disk JSON"));

        let err_scalar = parse_windows_disks_json("42", "C:").unwrap_err();
        assert!(err_scalar.contains("Expected a JSON object or array"));
    }
}
