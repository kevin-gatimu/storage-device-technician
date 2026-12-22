#![cfg_attr(not(any(test, target_os = "linux")), allow(dead_code))]

use serde::Deserialize;
use serde_json::Value;

use crate::storage::StorageDevice;

use super::{combine_stable_id, normalize_bus_type, push_unique_mount};

#[cfg(target_os = "linux")]
pub(crate) fn discover() -> Result<Vec<StorageDevice>, String> {
    use std::process::Command;

    // Older util-linux (<2.37) only exposes singular MOUNTPOINT; the last set also drops the
    // identity columns for releases that predate them.
    const COLUMN_SETS: [&str; 3] = [
        "NAME,MODEL,TRAN,SIZE,LOG-SEC,RM,MOUNTPOINTS,TYPE,SERIAL,WWN",
        "NAME,MODEL,TRAN,SIZE,LOG-SEC,RM,MOUNTPOINT,TYPE,SERIAL,WWN",
        "NAME,MODEL,TRAN,SIZE,LOG-SEC,RM,MOUNTPOINT,TYPE",
    ];

    let mut failure = String::new();
    for columns in COLUMN_SETS {
        let output = Command::new("lsblk")
            .args(["-J", "-b", "-o", columns])
            .output()
            .map_err(|err| format!("Failed to invoke lsblk for disk discovery: {err}"))?;

        if output.status.success() {
            return parse_linux_lsblk_json(&String::from_utf8_lossy(&output.stdout));
        }

        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
        failure = if stderr.is_empty() {
            format!("lsblk exited with status {}", output.status)
        } else {
            format!("lsblk disk discovery failed: {stderr}")
        };
    }

    Err(failure)
}

#[derive(Debug, Deserialize)]
struct LsblkOutput {
    #[serde(default)]
    blockdevices: Option<Vec<LsblkDevice>>,
}

#[derive(Debug, Deserialize)]
struct LsblkDevice {
    name: String,
    #[serde(default)]
    model: Option<String>,
    #[serde(default)]
    tran: Option<String>,
    #[serde(default)]
    size: Option<Value>,
    #[serde(default, rename = "log-sec")]
    log_sec: Option<Value>,
    #[serde(default)]
    rm: Option<Value>,
    #[serde(default)]
    mountpoint: Option<String>,
    #[serde(default)]
    mountpoints: Option<Vec<Option<String>>>,
    #[serde(default, rename = "type")]
    dev_type: Option<String>,
    #[serde(default)]
    serial: Option<String>,
    #[serde(default)]
    wwn: Option<String>,
    #[serde(default)]
    children: Option<Vec<LsblkDevice>>,
}

/// Parses `lsblk -J -b` JSON output into `StorageDevice` entries for `type == "disk"`.
pub(crate) fn parse_linux_lsblk_json(json: &str) -> Result<Vec<StorageDevice>, String> {
    let trimmed = json.trim();
    if trimmed.is_empty() {
        return Ok(Vec::new());
    }

    let parsed: LsblkOutput = serde_json::from_str(trimmed)
        .map_err(|err| format!("Failed to parse lsblk JSON: {err}"))?;

    let Some(blockdevices) = parsed.blockdevices else {
        return Ok(Vec::new());
    };

    let mut devices = Vec::new();
    for dev in blockdevices {
        let is_disk = dev
            .dev_type
            .as_deref()
            .is_some_and(|t| t.eq_ignore_ascii_case("disk"));
        if !is_disk {
            continue;
        }

        let dev_name = dev.name.trim();
        if dev_name.is_empty() {
            continue;
        }

        let id = if dev_name.starts_with("/dev/") {
            dev_name.to_string()
        } else {
            format!("/dev/{dev_name}")
        };

        let name = dev
            .model
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(dev_name)
            .to_string();

        let bus_type = dev
            .tran
            .as_deref()
            .map(normalize_bus_type)
            .unwrap_or_else(|| "Unknown".to_string());

        let reported_bytes = parse_u64(dev.size.as_ref()).unwrap_or(0);
        let logical_sector_size = parse_u64(dev.log_sec.as_ref())
            .and_then(|v| u32::try_from(v).ok())
            .filter(|&v| v > 0)
            .unwrap_or(512);

        let mut mount_points = Vec::new();
        collect_mount_points(&dev, &mut mount_points);

        let is_system_disk = mount_points.iter().any(|mp| is_linux_system_mount(mp));
        let removable = parse_bool(dev.rm.as_ref())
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
                ("serial", dev.serial.as_deref()),
                ("wwn", dev.wwn.as_deref()),
            ]),
        });
    }

    Ok(devices)
}

fn collect_mount_points(dev: &LsblkDevice, out: &mut Vec<String>) {
    if let Some(mp) = dev.mountpoint.as_deref()
        && let Some(normalized) = normalize_linux_mount(mp)
    {
        push_unique_mount(out, normalized);
    }

    if let Some(mps) = dev.mountpoints.as_ref() {
        for mp in mps.iter().flatten() {
            if let Some(normalized) = normalize_linux_mount(mp) {
                push_unique_mount(out, normalized);
            }
        }
    }

    if let Some(children) = dev.children.as_ref() {
        for child in children {
            collect_mount_points(child, out);
        }
    }
}

fn normalize_linux_mount(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    if trimmed == "/" {
        return Some("/".to_string());
    }
    let without_trailing = trimmed.trim_end_matches('/');
    if without_trailing.is_empty() {
        Some("/".to_string())
    } else {
        Some(without_trailing.to_string())
    }
}

fn is_linux_system_mount(mount_point: &str) -> bool {
    matches!(mount_point, "/" | "/boot" | "/boot/efi")
}

fn parse_u64(value: Option<&Value>) -> Option<u64> {
    match value {
        Some(Value::Number(num)) => num.as_u64(),
        Some(Value::String(s)) => s.trim().parse::<u64>().ok(),
        _ => None,
    }
}

fn parse_bool(value: Option<&Value>) -> bool {
    match value {
        Some(Value::Bool(b)) => *b,
        Some(Value::Number(num)) => num.as_u64().is_some_and(|n| n != 0),
        Some(Value::String(s)) => {
            matches!(s.trim().to_ascii_lowercase().as_str(), "1" | "true" | "yes")
        }
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_system_nvme_and_removable_usb_and_skips_loop() {
        let json = r#"{
            "blockdevices": [
                {
                    "name": "loop0",
                    "model": null,
                    "tran": null,
                    "size": 67108864,
                    "log-sec": 512,
                    "rm": false,
                    "mountpoints": ["/snap/core22/1"],
                    "type": "loop"
                },
                {
                    "name": "nvme0n1",
                    "model": "Samsung SSD 980 PRO 1TB",
                    "tran": "nvme",
                    "size": 1000204886016,
                    "log-sec": 512,
                    "rm": false,
                    "mountpoints": [null],
                    "type": "disk",
                    "children": [
                        {
                            "name": "nvme0n1p1",
                            "mountpoints": ["/boot/efi"],
                            "type": "part"
                        },
                        {
                            "name": "nvme0n1p2",
                            "mountpoints": ["/"],
                            "type": "part"
                        }
                    ]
                },
                {
                    "name": "sdb",
                    "model": "SanDisk Extreme",
                    "tran": "usb",
                    "size": "64023257088",
                    "log-sec": "512",
                    "rm": true,
                    "mountpoints": [null],
                    "type": "disk",
                    "children": [
                        {
                            "name": "sdb1",
                            "mountpoints": ["/media/user/USB_DRIVE"],
                            "type": "part"
                        }
                    ]
                }
            ]
        }"#;

        let devices = parse_linux_lsblk_json(json).unwrap();
        assert_eq!(devices.len(), 2);

        assert_eq!(devices[0].id, "/dev/nvme0n1");
        assert_eq!(devices[0].name, "Samsung SSD 980 PRO 1TB");
        assert_eq!(devices[0].bus_type, "NVMe");
        assert_eq!(devices[0].reported_bytes, 1_000_204_886_016);
        assert_eq!(devices[0].logical_sector_size, 512);
        assert!(!devices[0].removable);
        assert!(devices[0].is_system_disk);
        assert_eq!(devices[0].mount_points, vec!["/boot/efi", "/"]);

        assert_eq!(devices[1].id, "/dev/sdb");
        assert_eq!(devices[1].name, "SanDisk Extreme");
        assert_eq!(devices[1].bus_type, "USB");
        assert_eq!(devices[1].reported_bytes, 64_023_257_088);
        assert!(devices[1].removable);
        assert!(!devices[1].is_system_disk);
        assert_eq!(devices[1].mount_points, vec!["/media/user/USB_DRIVE"]);
    }

    #[test]
    fn parses_legacy_mountpoint_column_and_boot_only_disk() {
        let json = r#"{
            "blockdevices": [
                {
                    "name": "sda",
                    "model": null,
                    "tran": "sata",
                    "size": 256060514304,
                    "log-sec": 4096,
                    "rm": "0",
                    "mountpoint": null,
                    "type": "disk",
                    "children": [
                        {
                            "name": "sda1",
                            "mountpoint": "/boot",
                            "type": "part"
                        }
                    ]
                }
            ]
        }"#;

        let devices = parse_linux_lsblk_json(json).unwrap();
        assert_eq!(devices.len(), 1);
        assert_eq!(devices[0].id, "/dev/sda");
        assert_eq!(devices[0].name, "sda");
        assert_eq!(devices[0].bus_type, "SATA");
        assert_eq!(devices[0].logical_sector_size, 4096);
        assert!(devices[0].is_system_disk);
        assert_eq!(devices[0].mount_points, vec!["/boot"]);
    }

    #[test]
    fn parses_serial_and_wwn_into_stable_id() {
        let json = r#"{"blockdevices": [
            {"name": "sda", "type": "disk", "serial": " S4EVNF0M ", "wwn": "0x5002538e"},
            {"name": "sdb", "type": "disk", "serial": "000000000000", "wwn": null}
        ]}"#;
        let devices = parse_linux_lsblk_json(json).unwrap();
        assert_eq!(
            devices[0].stable_id.as_deref(),
            Some("serial:S4EVNF0M|wwn:0x5002538e")
        );
        assert_eq!(devices[1].stable_id, None);
    }

    #[test]
    fn handles_empty_and_malformed_linux_input() {
        assert_eq!(parse_linux_lsblk_json("").unwrap(), Vec::new());
        assert_eq!(parse_linux_lsblk_json("   \n  ").unwrap(), Vec::new());
        assert_eq!(
            parse_linux_lsblk_json(r#"{"blockdevices": []}"#).unwrap(),
            Vec::new()
        );

        let err = parse_linux_lsblk_json("{invalid").unwrap_err();
        assert!(err.contains("Failed to parse lsblk JSON"));
    }
}
