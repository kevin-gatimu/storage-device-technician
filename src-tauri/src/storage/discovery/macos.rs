#![cfg_attr(not(any(test, target_os = "macos")), allow(dead_code))]

use std::collections::HashMap;

use crate::storage::StorageDevice;

use super::{combine_stable_id, normalize_bus_type, push_unique_mount};

#[cfg(target_os = "macos")]
pub(crate) fn discover() -> Result<Vec<StorageDevice>, String> {
    use std::process::Command;

    let all_info = Command::new("diskutil")
        .args(["info", "-all"])
        .output()
        .map_err(|err| format!("Failed to invoke diskutil for disk discovery: {err}"))?;

    if all_info.status.success() {
        let stdout = String::from_utf8_lossy(&all_info.stdout);
        return Ok(parse_macos_diskutil_output(&stdout));
    }

    // Fallback: list disks and query `diskutil info` per disk identifier.
    let list_out = Command::new("diskutil")
        .arg("list")
        .output()
        .map_err(|err| format!("Failed to invoke diskutil list fallback: {err}"))?;

    if !list_out.status.success() {
        let stderr = String::from_utf8_lossy(&list_out.stderr).trim().to_string();
        return Err(if stderr.is_empty() {
            format!("diskutil exited with status {}", list_out.status)
        } else {
            format!("diskutil list failed: {stderr}")
        });
    }

    let list_stdout = String::from_utf8_lossy(&list_out.stdout);
    let mut combined = String::new();
    for line in list_stdout.lines() {
        let trimmed = line.trim();
        if let Some(rest) = trimmed.strip_prefix("/dev/")
            && let Some(disk_id) = rest.split_whitespace().next()
        {
            if let Ok(info_out) = Command::new("diskutil").args(["info", disk_id]).output()
                && info_out.status.success()
            {
                if !combined.is_empty() {
                    combined.push_str("\n**********\n");
                }
                combined.push_str(&String::from_utf8_lossy(&info_out.stdout));
            }
        }
    }

    Ok(parse_macos_diskutil_output(&combined))
}

#[derive(Debug, Default)]
struct RawDiskutilBlock {
    device_id: Option<String>,
    device_node: Option<String>,
    whole: Option<bool>,
    part_of_whole: Option<String>,
    is_virtual: bool,
    media_name: Option<String>,
    volume_name: Option<String>,
    protocol: Option<String>,
    disk_size_bytes: Option<u64>,
    block_size_bytes: Option<u32>,
    removable: bool,
    mount_point: Option<String>,
    apfs_physical_stores: Vec<String>,
    disk_uuid: Option<String>,
    media_uuid: Option<String>,
}

/// Parses `diskutil info` text output (single block or `**********`-delimited blocks).
pub(crate) fn parse_macos_diskutil_output(text: &str) -> Vec<StorageDevice> {
    if text.trim().is_empty() {
        return Vec::new();
    }

    let blocks = parse_blocks(text);
    if blocks.is_empty() {
        return Vec::new();
    }

    let mut part_to_whole: HashMap<String, String> = HashMap::new();
    let mut container_to_stores: HashMap<String, Vec<String>> = HashMap::new();

    for block in &blocks {
        let Some(id) = block.device_id.as_ref() else {
            continue;
        };
        if let Some(pow) = block.part_of_whole.as_ref() {
            part_to_whole.insert(id.clone(), pow.clone());
        }
        if !block.apfs_physical_stores.is_empty() {
            container_to_stores.insert(id.clone(), block.apfs_physical_stores.clone());
        }
    }

    let mut physical_indices: Vec<usize> = Vec::new();
    let mut id_to_device_idx: HashMap<String, usize> = HashMap::new();

    for (idx, block) in blocks.iter().enumerate() {
        let Some(id) = block.device_id.as_ref() else {
            continue;
        };
        if is_physical_whole_disk(block, id) {
            let out_idx = physical_indices.len();
            physical_indices.push(idx);
            id_to_device_idx.insert(id.clone(), out_idx);
        }
    }

    let mut aggregated_mounts: Vec<Vec<String>> = vec![Vec::new(); physical_indices.len()];

    for block in &blocks {
        let Some(mount) = block.mount_point.as_ref() else {
            continue;
        };
        let Some(id) = block.device_id.as_ref() else {
            continue;
        };

        let mut target_disk_ids = Vec::new();
        resolve_owning_physical_disks(
            id,
            &part_to_whole,
            &container_to_stores,
            &id_to_device_idx,
            &mut target_disk_ids,
            0,
        );

        for disk_id in target_disk_ids {
            if let Some(&dev_idx) = id_to_device_idx.get(&disk_id) {
                push_unique_mount(&mut aggregated_mounts[dev_idx], mount.clone());
            }
        }
    }

    physical_indices
        .into_iter()
        .enumerate()
        .map(|(out_idx, block_idx)| {
            let block = &blocks[block_idx];
            let dev_id = block.device_id.as_deref().unwrap_or_default();
            let id = block
                .device_node
                .clone()
                .unwrap_or_else(|| format!("/dev/{dev_id}"));
            let name = block
                .media_name
                .as_deref()
                .or(block.volume_name.as_deref())
                .filter(|s| !s.is_empty())
                .unwrap_or(dev_id)
                .to_string();
            let bus_type = block
                .protocol
                .as_deref()
                .map(normalize_bus_type)
                .unwrap_or_else(|| "Unknown".to_string());
            let reported_bytes = block.disk_size_bytes.unwrap_or(0);
            let logical_sector_size = block.block_size_bytes.filter(|&b| b > 0).unwrap_or(512);
            let mount_points = aggregated_mounts[out_idx].clone();
            let is_system_disk = mount_points
                .iter()
                .any(|mp| mp == "/" || mp == "/System/Volumes/Data");
            let removable = block.removable
                || bus_type.eq_ignore_ascii_case("USB")
                || bus_type.eq_ignore_ascii_case("Secure Digital")
                || bus_type.eq_ignore_ascii_case("SD");

            StorageDevice {
                id,
                name,
                bus_type,
                reported_bytes,
                logical_sector_size,
                removable,
                is_system_disk,
                mount_points,
                stable_id: combine_stable_id(&[
                    ("disk-uuid", block.disk_uuid.as_deref()),
                    ("media-uuid", block.media_uuid.as_deref()),
                ]),
            }
        })
        .collect()
}

fn parse_blocks(text: &str) -> Vec<RawDiskutilBlock> {
    let mut blocks = Vec::new();
    let mut current = RawDiskutilBlock::default();

    for line in text.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        if trimmed.starts_with("**********") {
            if current.device_id.is_some() {
                blocks.push(current);
                current = RawDiskutilBlock::default();
            }
            continue;
        }

        let Some((raw_key, raw_val)) = trimmed.split_once(':') else {
            continue;
        };
        let key = raw_key.trim();
        let val = raw_val.trim();

        if key == "Device Identifier" && current.device_id.is_some() {
            blocks.push(current);
            current = RawDiskutilBlock::default();
        }

        match key {
            "Device Identifier" => {
                if !val.is_empty() {
                    current.device_id = Some(val.to_string());
                }
            }
            "Disk / Partition UUID" => {
                if !is_not_applicable(val) {
                    current.disk_uuid = Some(val.to_string());
                }
            }
            "Media UUID" => {
                if !is_not_applicable(val) {
                    current.media_uuid = Some(val.to_string());
                }
            }
            "Device Node" => {
                if !val.is_empty() {
                    current.device_node = Some(val.to_string());
                }
            }
            "Whole" => {
                current.whole = parse_yes_no(val);
            }
            "Part of Whole" => {
                if !val.is_empty() {
                    current.part_of_whole = Some(val.to_string());
                }
            }
            "Virtual" => {
                if let Some(is_virt) = parse_yes_no(val) {
                    current.is_virtual = is_virt;
                }
            }
            "Device / Media Name" | "Media Name" => {
                if !is_not_applicable(val) {
                    current.media_name = Some(val.to_string());
                }
            }
            "Volume Name" => {
                if !is_not_applicable(val) {
                    current.volume_name = Some(val.to_string());
                }
            }
            "Protocol" => {
                if !is_not_applicable(val) {
                    current.protocol = Some(val.to_string());
                }
            }
            "Disk Size" | "Total Size" => {
                if let Some(bytes) = parse_byte_count(val) {
                    current.disk_size_bytes = Some(bytes);
                }
            }
            "Device Block Size" => {
                if let Some(bytes) = parse_byte_count(val).and_then(|v| u32::try_from(v).ok()) {
                    current.block_size_bytes = Some(bytes);
                }
            }
            "Removable Media" => {
                let lower = val.to_ascii_lowercase();
                if lower == "removable" || lower == "yes" {
                    current.removable = true;
                }
            }
            "Mount Point" => {
                if !is_not_applicable(val) {
                    current.mount_point = Some(normalize_macos_mount(val));
                }
            }
            "APFS Physical Store" => {
                if !is_not_applicable(val)
                    && let Some(store_id) = val.split_whitespace().next()
                {
                    current.apfs_physical_stores.push(store_id.to_string());
                }
            }
            _ => {}
        }
    }

    if current.device_id.is_some() {
        blocks.push(current);
    }

    blocks
}

fn is_physical_whole_disk(block: &RawDiskutilBlock, id: &str) -> bool {
    if block.is_virtual {
        return false;
    }
    match block.whole {
        Some(true) => true,
        Some(false) => false,
        None => {
            if let Some(pow) = block.part_of_whole.as_deref() {
                pow == id
            } else {
                !looks_like_partition_id(id)
            }
        }
    }
}

fn looks_like_partition_id(id: &str) -> bool {
    let Some(rest) = id.strip_prefix("disk") else {
        return false;
    };
    rest.contains('s')
}

fn strip_partition_suffix(id: &str) -> Option<&str> {
    let rest = id.strip_prefix("disk")?;
    let s_offset = rest.find('s')?;
    Some(&id[.."disk".len() + s_offset])
}

fn resolve_owning_physical_disks(
    id: &str,
    part_to_whole: &HashMap<String, String>,
    container_to_stores: &HashMap<String, Vec<String>>,
    physical_disks: &HashMap<String, usize>,
    out: &mut Vec<String>,
    depth: u8,
) {
    if depth > 5 {
        return;
    }
    if physical_disks.contains_key(id) {
        push_unique_mount(out, id.to_string());
        return;
    }

    if let Some(stores) = container_to_stores.get(id) {
        for store in stores {
            resolve_owning_physical_disks(
                store,
                part_to_whole,
                container_to_stores,
                physical_disks,
                out,
                depth + 1,
            );
        }
        return;
    }

    if let Some(whole) = part_to_whole.get(id)
        && whole != id
    {
        resolve_owning_physical_disks(
            whole,
            part_to_whole,
            container_to_stores,
            physical_disks,
            out,
            depth + 1,
        );
        return;
    }

    if let Some(base) = strip_partition_suffix(id)
        && base != id
    {
        resolve_owning_physical_disks(
            base,
            part_to_whole,
            container_to_stores,
            physical_disks,
            out,
            depth + 1,
        );
    }
}

fn parse_yes_no(val: &str) -> Option<bool> {
    match val.trim().to_ascii_lowercase().as_str() {
        "yes" | "true" => Some(true),
        "no" | "false" => Some(false),
        _ => None,
    }
}

fn is_not_applicable(val: &str) -> bool {
    let trimmed = val.trim();
    trimmed.is_empty() || trimmed.to_ascii_lowercase().starts_with("not applicable")
}

fn normalize_macos_mount(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed == "/" {
        "/".to_string()
    } else {
        trimmed.trim_end_matches('/').to_string()
    }
}

fn parse_byte_count(val: &str) -> Option<u64> {
    // Check parenthesized clauses first, e.g. "(500277790720 Bytes)".
    for segment in val.split('(').skip(1) {
        if let Some((inside, _)) = segment.split_once(')') {
            let mut parts = inside.split_whitespace();
            if let (Some(num_str), Some(unit)) = (parts.next(), parts.next())
                && unit.to_ascii_lowercase().starts_with("byte")
                && let Ok(bytes) = num_str.parse::<u64>()
            {
                return Some(bytes);
            }
        }
    }

    // Fallback for plain "<n> Bytes" such as Device Block Size.
    let mut tokens = val.split_whitespace();
    if let (Some(num_str), Some(unit)) = (tokens.next(), tokens.next())
        && unit.to_ascii_lowercase().starts_with("byte")
        && let Ok(bytes) = num_str.parse::<u64>()
    {
        return Some(bytes);
    }

    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_apfs_system_disk_and_removable_usb_drive() {
        let diskutil_text = r#"
   Device Identifier:         disk0
   Device Node:               /dev/disk0
   Whole:                     Yes
   Part of Whole:             disk0
   Device / Media Name:       APPLE SSD AP0512Q
   Volume Name:               Not applicable (no file system)
   Mount Point:               Not applicable (no file system)
   Protocol:                  Apple Fabric
   Removable Media:           Fixed
   Virtual:                   No
   Disk Size:                 500.3 GB (500277790720 Bytes) (exactly 977105060 512-Byte-Units)
   Device Block Size:         4096 Bytes

**********

   Device Identifier:         disk0s2
   Device Node:               /dev/disk0s2
   Whole:                     No
   Part of Whole:             disk0
   Mount Point:               Not applicable (no file system)

**********

   Device Identifier:         disk3
   Device Node:               /dev/disk3
   Whole:                     Yes
   Part of Whole:             disk3
   Virtual:                   Yes
   APFS Physical Store:       disk0s2
   Disk Size:                 494.4 GB (494384795648 Bytes)

**********

   Device Identifier:         disk3s1s1
   Device Node:               /dev/disk3s1s1
   Whole:                     No
   Part of Whole:             disk3
   Mount Point:               /

**********

   Device Identifier:         disk3s5
   Device Node:               /dev/disk3s5
   Whole:                     No
   Part of Whole:             disk3
   Mount Point:               /System/Volumes/Data

**********

   Device Identifier:         disk4
   Device Node:               /dev/disk4
   Whole:                     Yes
   Part of Whole:             disk4
   Device / Media Name:       SanDisk Ultra USB 3.0
   Mount Point:               Not applicable (no file system)
   Protocol:                  USB
   Removable Media:           Removable
   Virtual:                   No
   Disk Size:                 64.0 GB (64023257088 Bytes) (exactly 125045424 512-Byte-Units)
   Device Block Size:         512 Bytes

**********

   Device Identifier:         disk4s1
   Device Node:               /dev/disk4s1
   Whole:                     No
   Part of Whole:             disk4
   Mount Point:               /Volumes/USB_BACKUP
"#;

        let devices = parse_macos_diskutil_output(diskutil_text);
        assert_eq!(devices.len(), 2);

        assert_eq!(devices[0].id, "/dev/disk0");
        assert_eq!(devices[0].name, "APPLE SSD AP0512Q");
        assert_eq!(devices[0].bus_type, "Apple Fabric");
        assert_eq!(devices[0].reported_bytes, 500_277_790_720);
        assert_eq!(devices[0].logical_sector_size, 4096);
        assert!(!devices[0].removable);
        assert!(devices[0].is_system_disk);
        assert_eq!(devices[0].mount_points, vec!["/", "/System/Volumes/Data"]);

        assert_eq!(devices[1].id, "/dev/disk4");
        assert_eq!(devices[1].name, "SanDisk Ultra USB 3.0");
        assert_eq!(devices[1].bus_type, "USB");
        assert_eq!(devices[1].reported_bytes, 64_023_257_088);
        assert_eq!(devices[1].logical_sector_size, 512);
        assert!(devices[1].removable);
        assert!(!devices[1].is_system_disk);
        assert_eq!(devices[1].mount_points, vec!["/Volumes/USB_BACKUP"]);
    }

    #[test]
    fn marks_system_disk_when_only_system_volumes_data_mounted() {
        let text = r#"
   Device Identifier:         disk0
   Device Node:               /dev/disk0
   Whole:                     Yes
   Part of Whole:             disk0
   Device / Media Name:       Internal NVMe
   Protocol:                  PCI-Express
   Removable Media:           Fixed
   Virtual:                   No
   Disk Size:                 256.0 GB (256060514304 Bytes)
   Device Block Size:         4096 Bytes
   Mount Point:               /System/Volumes/Data
"#;

        let devices = parse_macos_diskutil_output(text);
        assert_eq!(devices.len(), 1);
        assert_eq!(devices[0].bus_type, "PCIe");
        assert!(devices[0].is_system_disk);
        assert!(!devices[0].removable);
    }

    #[test]
    fn parses_disk_uuid_into_stable_id_and_never_uses_the_disk_name() {
        let text = r#"
   Device Identifier:         disk4
   Whole:                     Yes
   Disk / Partition UUID:     1A2B3C4D-0000-4E5F-8899-AABBCCDDEEFF

**********

   Device Identifier:         disk5
   Whole:                     Yes
   Disk / Partition UUID:     Not applicable
"#;
        let devices = parse_macos_diskutil_output(text);
        assert_eq!(
            devices[0].stable_id.as_deref(),
            Some("disk-uuid:1A2B3C4D-0000-4E5F-8899-AABBCCDDEEFF")
        );
        assert_eq!(devices[1].stable_id, None);
    }

    #[test]
    fn handles_empty_and_malformed_macos_output() {
        assert_eq!(parse_macos_diskutil_output(""), Vec::new());
        assert_eq!(parse_macos_diskutil_output("   \n\t  "), Vec::new());
        assert_eq!(
            parse_macos_diskutil_output("not diskutil output at all\nrandom: line"),
            Vec::new()
        );
    }
}
