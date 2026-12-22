//! Cheap fingerprint of the attached disks, polled by the UI to detect hotplug.
//!
//! Never opens a disk or starts PowerShell. A card inserted into an already attached reader may
//! not change the token on every OS, and Windows drive letter changes are not covered.

#[cfg(any(test, target_os = "linux"))]
use std::fs;
#[cfg(any(test, target_os = "linux"))]
use std::path::Path;

/// Returns a string that changes when the set of attached disks changes.
#[cfg(target_os = "windows")]
pub fn device_change_token() -> Result<String, String> {
    use std::os::windows::process::CommandExt;
    use std::process::Command;

    const CREATE_NO_WINDOW: u32 = 0x0800_0000;

    // Lists attached disks with their PnP instance paths.
    let output = Command::new("reg")
        .args(["query", r"HKLM\SYSTEM\CurrentControlSet\Services\disk\Enum"])
        .creation_flags(CREATE_NO_WINDOW)
        .output()
        .map_err(|err| format!("Failed to query the disk registry key: {err}"))?;
    if !output.status.success() {
        return Err(format!(
            "Disk registry query failed ({}): {}",
            output.status,
            String::from_utf8_lossy(&output.stderr).trim()
        ));
    }
    normalize_token(windows_disk_lines(&String::from_utf8_lossy(&output.stdout)))
}

/// Returns a string that changes when the set of attached disks changes.
#[cfg(target_os = "linux")]
pub fn device_change_token() -> Result<String, String> {
    normalize_token(linux_disk_lines(Path::new("/sys/block"))?)
}

/// Returns a string that changes when the set of attached disks changes.
#[cfg(target_os = "macos")]
pub fn device_change_token() -> Result<String, String> {
    let read_error = |err: std::io::Error| format!("Failed to list /dev: {err}");
    let mut names = Vec::new();
    for entry in std::fs::read_dir("/dev").map_err(read_error)? {
        let name = entry.map_err(read_error)?.file_name();
        names.push(name.to_string_lossy().into_owned());
    }
    normalize_token(macos_disk_lines(names))
}

/// Returns a string that changes when the set of attached disks changes.
#[cfg(not(any(target_os = "windows", target_os = "linux", target_os = "macos")))]
pub fn device_change_token() -> Result<String, String> {
    Err(format!(
        "Device change detection is not supported on OS '{}'",
        std::env::consts::OS
    ))
}

/// Builds an order-independent token, refusing to return an empty one.
#[cfg_attr(
    not(any(test, target_os = "windows", target_os = "linux", target_os = "macos")),
    allow(dead_code)
)]
fn normalize_token(lines: Vec<String>) -> Result<String, String> {
    let mut lines: Vec<&str> = lines
        .iter()
        .map(|line| line.trim())
        .filter(|line| !line.is_empty())
        .collect();
    if lines.is_empty() {
        return Err("No disks found while checking for device changes".to_string());
    }
    lines.sort_unstable();
    Ok(lines.join("\n"))
}

/// Keeps only the `<index> REG_SZ <instance path>` rows of `reg query` output.
#[cfg_attr(not(any(test, target_os = "windows")), allow(dead_code))]
fn windows_disk_lines(output: &str) -> Vec<String> {
    output
        .lines()
        .filter_map(|line| {
            let mut fields = line.split_whitespace();
            let index: u32 = fields.next()?.parse().ok()?;
            if fields.next()? != "REG_SZ" {
                return None;
            }
            let path = fields.collect::<Vec<_>>().join(" ");
            (!path.is_empty()).then(|| format!("{index} {path}"))
        })
        .collect()
}

/// One line per disk under `sys_block`, skipping loop, ram and zram devices.
#[cfg(any(test, target_os = "linux"))]
fn linux_disk_lines(sys_block: &Path) -> Result<Vec<String>, String> {
    let read_error = |err: std::io::Error| format!("Failed to list {}: {err}", sys_block.display());
    let mut lines = Vec::new();
    for entry in fs::read_dir(sys_block).map_err(read_error)? {
        let entry = entry.map_err(read_error)?;
        let name = entry.file_name().to_string_lossy().into_owned();
        if ["loop", "ram", "zram"]
            .iter()
            .any(|prefix| name.starts_with(prefix))
        {
            continue;
        }
        let dir = entry.path();
        // Attributes are optional: which ones exist depends on the driver and kernel.
        let attribute = |relative: &str| {
            fs::read_to_string(dir.join(relative))
                .map(|value| value.trim().to_string())
                .unwrap_or_default()
        };
        // `diskseq` changes whenever another disk or medium takes over a name.
        let values = ["size", "diskseq", "wwid", "device/wwid", "device/serial"].map(attribute);
        lines.push(format!("{name}|{}", values.join("|")));
    }
    Ok(lines)
}

/// Keeps `disk*` device nodes (whole disks and slices) out of the `/dev` names.
#[cfg_attr(not(any(test, target_os = "macos")), allow(dead_code))]
fn macos_disk_lines(names: Vec<String>) -> Vec<String> {
    names
        .into_iter()
        .filter(|name| {
            name.strip_prefix("disk")
                .is_some_and(|rest| rest.starts_with(|c: char| c.is_ascii_digit()))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn reg_output(rows: &[&str]) -> String {
        let mut out = String::from(
            "\r\nHKEY_LOCAL_MACHINE\\SYSTEM\\CurrentControlSet\\Services\\disk\\Enum\r\n",
        );
        for row in rows {
            out.push_str(&format!("    {row}\r\n"));
        }
        out
    }

    fn token(rows: &[&str]) -> Result<String, String> {
        normalize_token(windows_disk_lines(&reg_output(rows)))
    }

    #[test]
    fn windows_token_keeps_only_disk_rows_in_stable_order() {
        let first = token(&[
            r"0    REG_SZ    SCSI\Disk&Ven_NVMe&Prod_A\5&1",
            r"1    REG_SZ    USBSTOR\Disk&Ven_B&Prod_C\SER1&0",
            "Count    REG_DWORD    0x2",
            "NextInstance    REG_DWORD    0x2",
        ])
        .unwrap();
        let reordered = token(&[
            r"1    REG_SZ    USBSTOR\Disk&Ven_B&Prod_C\SER1&0",
            r"0    REG_SZ    SCSI\Disk&Ven_NVMe&Prod_A\5&1",
            "NextInstance    REG_DWORD    0x7",
        ])
        .unwrap();
        assert_eq!(first, reordered);
        assert!(!first.contains("Count"));
        assert!(!first.contains("HKEY"));
    }

    #[test]
    fn windows_token_changes_on_unplug_and_on_swap_at_same_index() {
        let system = r"0    REG_SZ    SCSI\Disk&Prod_A\5&1";
        let usb_a = r"1    REG_SZ    USBSTOR\Disk&Prod_C\SER1&0";
        let usb_b = r"1    REG_SZ    USBSTOR\Disk&Prod_C\SER2&0";
        let with_a = token(&[system, usb_a]).unwrap();
        assert_ne!(with_a, token(&[system]).unwrap());
        assert_ne!(with_a, token(&[system, usb_b]).unwrap());
    }

    #[test]
    fn empty_or_unrecognised_sources_are_errors() {
        assert!(token(&["Count    REG_DWORD    0x0"]).is_err());
        assert!(normalize_token(windows_disk_lines("")).is_err());
        assert!(normalize_token(vec!["  ".to_string()]).is_err());
    }

    #[test]
    fn linux_token_reads_identity_and_skips_virtual_devices() {
        let root = std::env::temp_dir().join(format!("sdt_token_sys_{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        for name in ["sda", "loop0", "ram0", "zram0"] {
            fs::create_dir_all(root.join(name).join("device")).unwrap();
            fs::write(root.join(name).join("size"), "100\n").unwrap();
        }
        fs::write(root.join("sda/device/serial"), "SER1\n").unwrap();

        let before = linux_disk_lines(&root).unwrap();
        fs::write(root.join("sda/device/serial"), "SER2\n").unwrap();
        let after = linux_disk_lines(&root).unwrap();
        fs::remove_dir_all(&root).unwrap();

        assert_eq!(before, vec!["sda|100||||SER1".to_string()]);
        assert_ne!(before, after);
        assert!(linux_disk_lines(&root).is_err());
    }

    #[test]
    fn macos_token_keeps_disk_nodes_only() {
        let names = ["disk0", "disk0s1", "rdisk0", "diskette", "null", "disk2"];
        let lines = macos_disk_lines(names.map(str::to_string).to_vec());
        assert_eq!(lines, ["disk0", "disk0s1", "disk2"]);
    }
}
