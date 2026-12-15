pub mod linux;
pub mod macos;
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
    }
}
