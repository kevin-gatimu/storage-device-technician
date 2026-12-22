pub mod benchmark;
pub mod bootable;
pub mod discovery;
pub mod format;
pub mod health;
pub mod identity;
pub mod imaging;
pub mod jobs;
pub mod partition;
pub mod recovery;
pub mod report;
pub mod system;
pub mod verify;
pub mod wipe;
pub mod wsl;

use serde::{Deserialize, Serialize};

/// Supported operating system target for storage operations.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PlatformCapabilities {
    pub os: &'static str,
    pub arch: &'static str,
    pub raw_io_backend: &'static str,
    pub requires_elevation_for_raw_write: bool,
    /// Whether this run of the app already has that elevation.
    pub elevated: bool,
    pub wsl2_available: bool,
    pub supported_filesystems: Vec<String>,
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
    /// Hardware identity (serial / unique id). `None` when the OS reports no usable identifier.
    #[serde(default)]
    pub stable_id: Option<String>,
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

    let wsl_caps = wsl::detect_wsl_capabilities();
    let supported_filesystems = build_supported_filesystems(&wsl_caps);

    PlatformCapabilities {
        os: std::env::consts::OS,
        arch: std::env::consts::ARCH,
        raw_io_backend,
        requires_elevation_for_raw_write: true,
        elevated: system::is_elevated(),
        wsl2_available: cfg!(target_os = "windows") && wsl_caps.available,
        supported_filesystems,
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
            "bootable-windows-disk",
        ],
    }
}

fn build_supported_filesystems(wsl_caps: &wsl::WslCapabilities) -> Vec<String> {
    if cfg!(target_os = "windows") {
        let mut filesystems = vec!["fat32".to_string(), "exfat".to_string(), "ntfs".to_string()];
        if wsl_caps.available {
            for fs in &wsl_caps.linux_filesystems {
                if !filesystems.iter().any(|existing| existing == fs) {
                    filesystems.push(fs.clone());
                }
            }
        }
        filesystems
    } else if cfg!(target_os = "macos") {
        vec!["fat32".to_string(), "exfat".to_string()]
    } else {
        vec![
            "fat32".to_string(),
            "exfat".to_string(),
            "ntfs".to_string(),
            "ext4".to_string(),
            "btrfs".to_string(),
            "xfs".to_string(),
        ]
    }
}

/// Formats a size the way the window does: decimal units, one decimal place.
pub(crate) fn format_bytes(bytes: u64) -> String {
    const UNITS: [&str; 5] = ["KB", "MB", "GB", "TB", "PB"];
    if bytes < 1000 {
        return format!("{bytes} B");
    }
    let mut value = bytes as f64 / 1000.0;
    let mut unit = 0;
    while value >= 1000.0 && unit < UNITS.len() - 1 {
        value /= 1000.0;
        unit += 1;
    }
    format!("{value:.1} {}", UNITS[unit])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sizes_use_decimal_units() {
        assert_eq!(format_bytes(999), "999 B");
        assert_eq!(format_bytes(1_000), "1.0 KB");
        assert_eq!(format_bytes(16 * 1024 * 1024), "16.8 MB");
        assert_eq!(format_bytes(125_829_120_512), "125.8 GB");
        assert_eq!(format_bytes(1_024_209_543_168), "1.0 TB");
    }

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
            stable_id: None,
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
            stable_id: None,
        };
        assert!(assert_destructive_allowed(&usb).is_ok());
    }

    #[test]
    fn platform_capabilities_serializes_wsl2_and_filesystems_camel_case() {
        let caps = PlatformCapabilities {
            os: "windows",
            arch: "x86_64",
            raw_io_backend: "Win32",
            requires_elevation_for_raw_write: true,
            elevated: system::is_elevated(),
            wsl2_available: true,
            supported_filesystems: vec![
                "fat32".into(),
                "exfat".into(),
                "ntfs".into(),
                "ext4".into(),
            ],
            features: vec!["format-volume"],
        };
        let json = serde_json::to_value(&caps).unwrap();
        assert_eq!(json["wsl2Available"], true);
        assert_eq!(
            json["supportedFilesystems"],
            serde_json::json!(["fat32", "exfat", "ntfs", "ext4"])
        );
    }
}
