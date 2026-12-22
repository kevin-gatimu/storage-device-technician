pub mod linux;
pub mod macos;
pub mod token;
pub mod windows;

use super::StorageDevice;

/// Discovers physical and removable storage devices on the current operating system.
pub fn discover_devices() -> Result<Vec<StorageDevice>, String> {
    #[cfg(target_os = "windows")]
    {
        windows::discover()
    }
    #[cfg(target_os = "linux")]
    {
        linux::discover()
    }
    #[cfg(target_os = "macos")]
    {
        macos::discover()
    }
    #[cfg(not(any(target_os = "windows", target_os = "linux", target_os = "macos")))]
    {
        Err(format!(
            "Storage device discovery is not supported on OS '{}'",
            std::env::consts::OS
        ))
    }
}

/// Normalizes a bus/transport string into a consistent label.
pub(crate) fn normalize_bus_type(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return "Unknown".to_string();
    }
    match trimmed.to_ascii_lowercase().as_str() {
        "nvme" => "NVMe".to_string(),
        "usb" => "USB".to_string(),
        "sata" => "SATA".to_string(),
        "ata" => "ATA".to_string(),
        "sas" => "SAS".to_string(),
        "scsi" => "SCSI".to_string(),
        "sd" => "SD".to_string(),
        "mmc" => "MMC".to_string(),
        "raid" => "RAID".to_string(),
        "thunderbolt" => "Thunderbolt".to_string(),
        "apple fabric" => "Apple Fabric".to_string(),
        "pci-express" | "pcie" => "PCIe".to_string(),
        "unknown" => "Unknown".to_string(),
        _ => trimmed.to_string(),
    }
}

/// Trims a hardware identifier, discarding empty, all-zero and placeholder values.
pub(crate) fn normalize_identifier(raw: &str) -> Option<String> {
    let trimmed = raw.trim_matches(|c: char| c.is_whitespace() || c.is_control());
    let significant: String = trimmed
        .chars()
        .filter(char::is_ascii_alphanumeric)
        .collect::<String>()
        .to_ascii_lowercase();
    if significant.chars().all(|c| c == '0') || significant.chars().all(|c| c == 'f') {
        return None;
    }
    if matches!(
        significant.as_str(),
        "none"
            | "null"
            | "na"
            | "unknown"
            | "notapplicable"
            | "notavailable"
            | "notspecified"
            | "defaultstring"
            | "tobefilledbyoem"
            | "serialnumber"
            | "123456789"
            | "0123456789"
            | "123456789abcdef"
            | "0123456789abcdef"
    ) {
        return None;
    }
    Some(trimmed.to_string())
}

/// Joins the usable identifier `parts` (`(kind, value)`, in caller order) into a stable id.
pub(crate) fn combine_stable_id(parts: &[(&str, Option<&str>)]) -> Option<String> {
    let joined = parts
        .iter()
        .filter_map(|(kind, value)| {
            value
                .and_then(normalize_identifier)
                .map(|v| format!("{kind}:{v}"))
        })
        .collect::<Vec<_>>()
        .join("|");
    (!joined.is_empty()).then_some(joined)
}

/// Pushes `mount` into `mounts` if it is not already present.
pub(crate) fn push_unique_mount(mounts: &mut Vec<String>, mount: String) {
    if !mounts.iter().any(|existing| existing == &mount) {
        mounts.push(mount);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn serializes_storage_device_with_camel_case_keys() {
        let dev = StorageDevice {
            id: r"\\.\PhysicalDrive1".into(),
            name: "USB Flash".into(),
            bus_type: "USB".into(),
            reported_bytes: 32_000_000_000,
            logical_sector_size: 512,
            removable: true,
            is_system_disk: false,
            mount_points: vec!["E:\\".into()],
            stable_id: Some("serial:ABC".into()),
        };
        let value = serde_json::to_value(&dev).unwrap();
        let obj = value.as_object().unwrap();
        assert!(obj.contains_key("id"));
        assert!(obj.contains_key("name"));
        assert!(obj.contains_key("busType"));
        assert!(obj.contains_key("reportedBytes"));
        assert!(obj.contains_key("logicalSectorSize"));
        assert!(obj.contains_key("removable"));
        assert!(obj.contains_key("isSystemDisk"));
        assert!(obj.contains_key("mountPoints"));
        assert_eq!(value["stableId"], "serial:ABC");
    }

    #[test]
    fn deserializes_device_without_stable_id() {
        let dev: StorageDevice = serde_json::from_value(serde_json::json!({
            "id": "/dev/sdb",
            "name": "USB",
            "busType": "USB",
            "reportedBytes": 1024,
            "logicalSectorSize": 512,
            "removable": true,
            "isSystemDisk": false,
            "mountPoints": []
        }))
        .unwrap();
        assert_eq!(dev.stable_id, None);
    }

    #[test]
    fn combines_identifiers_and_drops_blank_or_placeholder_values() {
        for junk in [
            "",
            "   ",
            "0000_0000_0000_0000.",
            "FFFFFFFF",
            "N/A",
            "To Be Filled By O.E.M.",
            "0123456789ABCDEF",
        ] {
            assert_eq!(normalize_identifier(junk), None, "{junk:?}");
        }
        assert_eq!(
            combine_stable_id(&[("serial", Some("  AB12 ")), ("uid", Some("x-9"))]),
            Some("serial:AB12|uid:x-9".to_string())
        );
        assert_eq!(
            combine_stable_id(&[("serial", Some("0000")), ("uid", Some("x-9"))]),
            Some("uid:x-9".to_string())
        );
        assert_eq!(
            combine_stable_id(&[("serial", None), ("uid", Some(""))]),
            None
        );
    }
}
