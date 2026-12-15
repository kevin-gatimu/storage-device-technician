pub mod benchmark;
pub mod discovery;
pub mod verify;

use serde::{Deserialize, Serialize};

/// Supported operating system target for storage operations.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PlatformCapabilities {
    pub os: &'static str,
    pub arch: &'static str,
    pub raw_io_backend: &'static str,
    pub requires_elevation_for_raw_write: bool,
    pub features: Vec<&'static str>,
}

/// Logical representation of a physical or removable storage device.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct StorageDevice {
    pub id: String,
    pub name: String,
    pub bus_type: String,
    pub reported_bytes: u64,
    pub logical_sector_size: u32,
    pub removable: bool,
    pub is_system_disk: bool,
    pub mount_points: Vec<String>,
}

/// Safety guard: never permit destructive raw writes on a system/boot disk.
pub fn assert_destructive_allowed(device: &StorageDevice) -> Result<(), String> {
    if device.is_system_disk {
        return Err(format!(
            "Refusing destructive operation on system disk '{}' ({})",
            device.name, device.id
        ));
    }
    Ok(())
}

/// Returns platform metadata and planned/available backend capabilities.
pub fn platform_capabilities() -> PlatformCapabilities {
    let raw_io_backend = if cfg!(target_os = "windows") {
        "Win32 CreateFileW / DeviceIoControl (FILE_FLAG_NO_BUFFERING)"
    } else if cfg!(target_os = "macos") {
        "POSIX /dev/rdisk* + F_NOCACHE + diskutil"
    } else {
        "Linux /dev/sd* /dev/nvme* + O_DIRECT + lsblk/wipefs"
    };

    PlatformCapabilities {
        os: std::env::consts::OS,
        arch: std::env::consts::ARCH,
        raw_io_backend,
        requires_elevation_for_raw_write: true,
        features: vec![
            "fake-capacity-verify",
            "read-write-benchmark",
            "format-volume",
            "partition-manager",
            "backup-restore-image",
            "deleted-file-recovery",
            "secure-wipe",
            "reversible-soft-clean",
            "smart-health",
        ],
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn blocks_destructive_ops_on_system_disk() {
        let sys_disk = StorageDevice {
            id: "\\\\.\\PhysicalDrive0".into(),
            name: "OS NVMe".into(),
            bus_type: "NVMe".into(),
            reported_bytes: 512_000_000_000,
            logical_sector_size: 512,
            removable: false,
            is_system_disk: true,
            mount_points: vec!["C:\\".into()],
        };
        let err = assert_destructive_allowed(&sys_disk).unwrap_err();
        assert!(err.contains("Refusing destructive operation"));
    }

    #[test]
    fn allows_destructive_ops_on_non_system_removable_disk() {
        let usb = StorageDevice {
            id: "\\\\.\\PhysicalDrive1".into(),
            name: "Generic USB Flash".into(),
            bus_type: "USB".into(),
            reported_bytes: 64_000_000_000,
            logical_sector_size: 512,
            removable: true,
            is_system_disk: false,
            mount_points: vec!["E:\\".into()],
        };
        assert!(assert_destructive_allowed(&usb).is_ok());
    }
}
