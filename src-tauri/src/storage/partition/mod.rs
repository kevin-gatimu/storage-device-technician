//! Pure-Rust MBR and GPT partition table inspection and OS-native partition table initialization.

pub mod ops;

use serde::{Deserialize, Serialize};

use crate::storage::{
    StorageDevice, assert_destructive_allowed,
    format::OperationResult,
    format_bytes,
    verify::{AlignedBuf, BlockDevice},
};

#[cfg(target_os = "windows")]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

/// Partitioning scheme detected on or requested for a storage device.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum PartitionScheme {
    Gpt,
    Mbr,
    Raw,
}

/// Metadata and alignment status for a single partition entry.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PartitionEntry {
    pub index: u32,
    pub name: String,
    pub type_label: String,
    pub start_lba: u64,
    pub size_bytes: u64,
    pub is_aligned_4k: bool,
    pub is_aligned_1m: bool,
    pub drive_letter: Option<String>,
    pub filesystem: Option<String>,
    pub used_bytes: Option<u64>,
    pub free_bytes: Option<u64>,
    pub is_hidden: bool,
    pub bitlocker_status: Option<String>,
}

/// Suggested partition extension into adjacent trailing unallocated disk space.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SmartSpaceSuggestion {
    pub partition_index: u32,
    pub current_bytes: u64,
    pub suggested_bytes: u64,
    pub reclaimable_bytes: u64,
    pub reason: String,
}

/// Complete partition table inspection report for a block device.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PartitionTableInfo {
    pub device_id: String,
    pub scheme: PartitionScheme,
    pub sector_size: u32,
    pub total_bytes: u64,
    pub unallocated_bytes: u64,
    pub smart_suggestions: Vec<SmartSpaceSuggestion>,
    pub partitions: Vec<PartitionEntry>,
}

const GPT_EFI_SYSTEM_GUID: [u8; 16] = [
    0x28, 0x73, 0x2A, 0xC1, 0x1F, 0xF8, 0xD2, 0x11, 0xBA, 0x4B, 0x00, 0xA0, 0xC9, 0x3E, 0xC9, 0x3B,
];
const GPT_MS_BASIC_DATA_GUID: [u8; 16] = [
    0xA2, 0xA0, 0xD0, 0xEB, 0xE5, 0xB9, 0x33, 0x44, 0x87, 0xC0, 0x68, 0xB6, 0xB7, 0x26, 0x99, 0xC7,
];
const GPT_LINUX_FS_GUID: [u8; 16] = [
    0xAF, 0x3D, 0xC6, 0x0F, 0x83, 0x84, 0x72, 0x47, 0x8E, 0x79, 0x3D, 0x69, 0xD8, 0x47, 0x7D, 0xE4,
];
const GPT_LINUX_SWAP_GUID: [u8; 16] = [
    0x6D, 0xFD, 0x57, 0x06, 0xAB, 0xA4, 0xC4, 0x43, 0x84, 0xE5, 0x09, 0x33, 0xC8, 0x4B, 0x4F, 0x4F,
];

fn gpt_type_label(guid: &[u8; 16]) -> &'static str {
    if *guid == GPT_EFI_SYSTEM_GUID {
        "EFI System"
    } else if *guid == GPT_MS_BASIC_DATA_GUID {
        "Microsoft Basic Data"
    } else if *guid == GPT_LINUX_FS_GUID {
        "Linux Filesystem"
    } else if *guid == GPT_LINUX_SWAP_GUID {
        "Linux Swap"
    } else {
        "Unknown"
    }
}

fn mbr_type_label(part_type: u8) -> String {
    match part_type {
        0x07 => "NTFS / exFAT".to_string(),
        0x0B | 0x0C => "FAT32".to_string(),
        0x01 | 0x04 | 0x06 | 0x0E => "FAT12 / FAT16".to_string(),
        0x82 => "Linux Swap".to_string(),
        0x83 => "Linux Filesystem".to_string(),
        0xEE => "GPT Protective".to_string(),
        0xEF => "EFI System".to_string(),
        other => format!("MBR Type 0x{other:02X}"),
    }
}

fn alignment_flags(start_lba: u64, sector_size: u32) -> (bool, bool) {
    let start_byte = start_lba.saturating_mul(u64::from(sector_size));
    (
        start_byte.is_multiple_of(4096),
        start_byte.is_multiple_of(1_048_576),
    )
}

fn decode_utf16le_name(bytes: &[u8]) -> String {
    let mut units = Vec::with_capacity(bytes.len() / 2);
    for pair in bytes.as_chunks::<2>().0 {
        let code = u16::from_le_bytes(*pair);
        if code == 0 {
            break;
        }
        units.push(code);
    }
    String::from_utf16_lossy(&units).trim().to_string()
}

fn read_u32_le(slice: &[u8]) -> Result<u32, String> {
    let arr: [u8; 4] = slice
        .try_into()
        .map_err(|_| "Unexpected slice length reading u32".to_string())?;
    Ok(u32::from_le_bytes(arr))
}

fn read_u64_le(slice: &[u8]) -> Result<u64, String> {
    let arr: [u8; 8] = slice
        .try_into()
        .map_err(|_| "Unexpected slice length reading u64".to_string())?;
    Ok(u64::from_le_bytes(arr))
}

/// Minimum unallocated gap size (16 MiB) before recommending a partition extension.
const SMART_SPACE_MIN_GAP_BYTES: u64 = 16 * 1024 * 1024;

/// Detects unallocated gaps >= 16 MiB immediately following partitions so they can be extended.
pub fn compute_smart_space_plan(
    total_bytes: u64,
    sector_size: u32,
    partitions: &[PartitionEntry],
) -> Vec<SmartSpaceSuggestion> {
    if partitions.is_empty() || sector_size == 0 || total_bytes == 0 {
        return Vec::new();
    }

    let sec_u64 = u64::from(sector_size);
    let mut ordered: Vec<&PartitionEntry> = partitions.iter().collect();
    ordered.sort_by_key(|p| (p.start_lba, p.index));

    let mut suggestions = Vec::new();
    for (idx, part) in ordered.iter().enumerate() {
        let start_byte = part.start_lba.saturating_mul(sec_u64);
        let end_byte = start_byte.saturating_add(part.size_bytes);
        if end_byte >= total_bytes {
            continue;
        }

        let next_boundary = if let Some(next_part) = ordered.get(idx + 1) {
            next_part.start_lba.saturating_mul(sec_u64).min(total_bytes)
        } else {
            total_bytes
        };

        let gap = next_boundary.saturating_sub(end_byte);
        if gap >= SMART_SPACE_MIN_GAP_BYTES {
            suggestions.push(SmartSpaceSuggestion {
                partition_index: part.index,
                current_bytes: part.size_bytes,
                suggested_bytes: part.size_bytes.saturating_add(gap),
                reclaimable_bytes: gap,
                reason: format!(
                    "{} of unallocated space immediately follows partition {} and can be reclaimed by extending it",
                    format_bytes(gap),
                    part.index
                ),
            });
        }
    }

    suggestions
}

fn compute_unallocated_bytes(total_bytes: u64, partitions: &[PartitionEntry]) -> u64 {
    let allocated = partitions
        .iter()
        .map(|p| p.size_bytes)
        .fold(0u64, u64::saturating_add);
    total_bytes.saturating_sub(allocated)
}

/// Inspects a block device's MBR/GPT structures directly via `BlockDevice` without mutating it.
pub fn inspect_block_device<D: BlockDevice>(
    device_id: &str,
    dev: &mut D,
) -> Result<PartitionTableInfo, String> {
    let sector_size = dev.sector_size();
    let total_bytes = dev.size_bytes();

    if sector_size < 512 || !sector_size.is_power_of_two() {
        return Err(format!(
            "Invalid sector size {sector_size} on device '{device_id}'"
        ));
    }
    if total_bytes < u64::from(sector_size) {
        return Err(format!(
            "Device '{device_id}' ({total_bytes} bytes) is smaller than one sector ({sector_size} bytes)"
        ));
    }

    let sec_usize = sector_size as usize;
    let sec_u64 = u64::from(sector_size);

    let mut lba0_buf = AlignedBuf::new(sec_usize, sec_usize)?;
    dev.read_at(0, lba0_buf.as_mut_slice())?;
    let lba0 = lba0_buf.as_slice();

    let has_mbr_sig = lba0[510] == 0x55 && lba0[511] == 0xAA;
    let has_protective_mbr = has_mbr_sig && (0..4).any(|idx| lba0[446 + idx * 16 + 4] == 0xEE);

    let mut lba1_buf = AlignedBuf::new(sec_usize, sec_usize)?;
    let has_gpt_sig = if total_bytes >= sec_u64.saturating_mul(2) {
        dev.read_at(sec_u64, lba1_buf.as_mut_slice())?;
        &lba1_buf.as_slice()[0..8] == b"EFI PART"
    } else {
        false
    };

    if has_gpt_sig && (has_protective_mbr || !has_mbr_sig || has_gpt_sig) {
        let lba1 = lba1_buf.as_slice();
        let entry_start_lba = read_u64_le(&lba1[72..80])?;
        let num_entries = read_u32_le(&lba1[80..84])?;
        let entry_size = read_u32_le(&lba1[84..88])?;

        if !(128..=4096).contains(&entry_size) {
            return Err(format!(
                "Unsupported GPT partition entry size {entry_size} on '{device_id}'"
            ));
        }

        let partitions = parse_gpt_entries(
            dev,
            sector_size,
            total_bytes,
            entry_start_lba,
            num_entries,
            entry_size as usize,
        )?;

        let unallocated_bytes = compute_unallocated_bytes(total_bytes, &partitions);
        let smart_suggestions = compute_smart_space_plan(total_bytes, sector_size, &partitions);

        return Ok(PartitionTableInfo {
            device_id: device_id.to_string(),
            scheme: PartitionScheme::Gpt,
            sector_size,
            total_bytes,
            unallocated_bytes,
            smart_suggestions,
            partitions,
        });
    }

    if !has_mbr_sig {
        return Ok(PartitionTableInfo {
            device_id: device_id.to_string(),
            scheme: PartitionScheme::Raw,
            sector_size,
            total_bytes,
            unallocated_bytes: total_bytes,
            smart_suggestions: Vec::new(),
            partitions: Vec::new(),
        });
    }

    let mut partitions = Vec::new();
    for idx in 0..4usize {
        let entry = &lba0[446 + idx * 16..446 + (idx + 1) * 16];
        let part_type = entry[4];
        let start_lba = u64::from(read_u32_le(&entry[8..12])?);
        let num_sectors = u64::from(read_u32_le(&entry[12..16])?);

        if part_type == 0 || num_sectors == 0 {
            continue;
        }

        let (is_aligned_4k, is_aligned_1m) = alignment_flags(start_lba, sector_size);
        partitions.push(PartitionEntry {
            index: (idx + 1) as u32,
            name: format!("Partition {}", idx + 1),
            type_label: mbr_type_label(part_type),
            start_lba,
            size_bytes: num_sectors.saturating_mul(sec_u64),
            is_aligned_4k,
            is_aligned_1m,
            drive_letter: None,
            filesystem: None,
            used_bytes: None,
            free_bytes: None,
            is_hidden: false,
            bitlocker_status: None,
        });
    }

    let unallocated_bytes = compute_unallocated_bytes(total_bytes, &partitions);
    let smart_suggestions = compute_smart_space_plan(total_bytes, sector_size, &partitions);

    Ok(PartitionTableInfo {
        device_id: device_id.to_string(),
        scheme: PartitionScheme::Mbr,
        sector_size,
        total_bytes,
        unallocated_bytes,
        smart_suggestions,
        partitions,
    })
}

fn parse_gpt_entries<D: BlockDevice>(
    dev: &mut D,
    sector_size: u32,
    total_bytes: u64,
    entry_start_lba: u64,
    num_entries: u32,
    entry_size: usize,
) -> Result<Vec<PartitionEntry>, String> {
    let sec_u64 = u64::from(sector_size);
    let sec_usize = sector_size as usize;
    let capped_entries = num_entries.min(4096) as usize;
    if capped_entries == 0 {
        return Ok(Vec::new());
    }

    let Some(start_offset) = entry_start_lba.checked_mul(sec_u64) else {
        return Err("GPT partition entry LBA overflow".to_string());
    };
    if start_offset >= total_bytes {
        return Ok(Vec::new());
    }

    let total_entry_bytes = capped_entries.saturating_mul(entry_size);
    let max_readable_bytes = ((total_bytes - start_offset) / sec_u64) * sec_u64;
    let needed_aligned_bytes =
        (total_entry_bytes.div_ceil(sec_usize) as u64).saturating_mul(sec_u64);
    let bytes_to_read = needed_aligned_bytes.min(max_readable_bytes);

    let chunk_size = (65_536usize / sec_usize).max(1) * sec_usize;
    let mut chunk_buf = AlignedBuf::new(chunk_size, sec_usize)?;
    let mut leftover: Vec<u8> = Vec::new();
    let mut partitions = Vec::new();
    let mut slot_index: u32 = 0;
    let mut read_offset = start_offset;
    let end_offset = start_offset + bytes_to_read;

    while read_offset < end_offset && (slot_index as usize) < capped_entries {
        let remaining = (end_offset - read_offset) as usize;
        let to_read = remaining.min(chunk_size);
        dev.read_at(read_offset, &mut chunk_buf.as_mut_slice()[..to_read])?;
        read_offset += to_read as u64;

        leftover.extend_from_slice(&chunk_buf.as_slice()[..to_read]);

        let mut cursor = 0usize;
        while cursor + entry_size <= leftover.len() && (slot_index as usize) < capped_entries {
            let entry = &leftover[cursor..cursor + entry_size];
            cursor += entry_size;
            slot_index += 1;

            let type_guid: [u8; 16] = entry[0..16]
                .try_into()
                .map_err(|_| "Invalid GPT type GUID slice".to_string())?;
            if type_guid.iter().all(|&b| b == 0) {
                continue;
            }

            let first_lba = read_u64_le(&entry[32..40])?;
            let last_lba = read_u64_le(&entry[40..48])?;
            if last_lba < first_lba {
                continue;
            }

            let size_bytes = (last_lba - first_lba + 1).saturating_mul(sec_u64);
            let name = decode_utf16le_name(&entry[56..128]);
            let (is_aligned_4k, is_aligned_1m) = alignment_flags(first_lba, sector_size);

            partitions.push(PartitionEntry {
                index: slot_index,
                name,
                type_label: gpt_type_label(&type_guid).to_string(),
                start_lba: first_lba,
                size_bytes,
                is_aligned_4k,
                is_aligned_1m,
                drive_letter: None,
                filesystem: None,
                used_bytes: None,
                free_bytes: None,
                is_hidden: false,
                bitlocker_status: None,
            });
        }

        if cursor > 0 {
            leftover.drain(..cursor);
        }
    }

    Ok(partitions)
}

/// PowerShell function that gives a cleared disk its partition style.
///
/// Windows reports a cleared removable disk as an initialized MBR disk, so `Initialize-Disk`
/// refuses it with error 41001. Such a disk has to be converted instead.
#[cfg(target_os = "windows")]
pub(crate) const SET_PARTITION_STYLE_PS: &str = r#"
function Set-SdtPartitionStyle($Number, $Style) {
  Update-Disk -Number $Number -ErrorAction SilentlyContinue
  if ((Get-Disk -Number $Number).PartitionStyle -eq 'RAW') {
    try {
      Initialize-Disk -Number $Number -PartitionStyle $Style -ErrorAction Stop
    } catch {
      if ($_.FullyQualifiedErrorId -notlike '*41001*') { throw }
      Update-Disk -Number $Number -ErrorAction SilentlyContinue
    }
  }
  if ((Get-Disk -Number $Number).PartitionStyle -ne $Style) {
    Set-Disk -Number $Number -PartitionStyle $Style -ErrorAction Stop
  }
}
"#;

/// Validates and extracts the numeric disk index from a Windows `\\.\PhysicalDriveN` path.
#[cfg_attr(not(any(test, target_os = "windows")), allow(dead_code))]
pub(crate) fn parse_windows_disk_number(device_id: &str) -> Result<u32, String> {
    let trimmed = device_id.trim();
    let lower = trimmed.to_ascii_lowercase();
    let rest = lower
        .strip_prefix(r"\\.\physicaldrive")
        .ok_or_else(|| format!("Invalid Windows physical drive identifier '{device_id}'"))?;
    if rest.is_empty() || !rest.chars().all(|c| c.is_ascii_digit()) {
        return Err(format!(
            "Invalid Windows physical drive number in '{device_id}'"
        ));
    }
    rest.parse::<u32>()
        .map_err(|err| format!("Failed to parse disk number from '{device_id}': {err}"))
}

/// Validates a POSIX block device path (`/dev/...`) before passing it to system tools.
#[cfg_attr(
    not(any(test, target_os = "linux", target_os = "macos")),
    allow(dead_code)
)]
pub(crate) fn validate_posix_device_path(device_id: &str) -> Result<&str, String> {
    let trimmed = device_id.trim();
    if !trimmed.starts_with("/dev/") || trimmed.len() <= 5 {
        return Err(format!("Invalid block device path '{device_id}'"));
    }
    if !trimmed
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '/' | '-' | '_'))
    {
        return Err(format!(
            "Device path '{device_id}' contains disallowed characters"
        ));
    }
    Ok(trimmed)
}

/// Initializes a clean GPT or MBR partition table on a non-system storage device.
///
/// Enforces `assert_destructive_allowed` first and rejects `PartitionScheme::Raw`.
pub fn initialize_device_partition_table(
    device: &StorageDevice,
    scheme: PartitionScheme,
) -> Result<OperationResult, String> {
    assert_destructive_allowed(device)?;

    if scheme == PartitionScheme::Raw {
        return Err(
            "Cannot initialize a partition table as 'raw'; choose 'gpt' or 'mbr'".to_string(),
        );
    }

    initialize_partition_table_os(device, scheme)
}

#[cfg(target_os = "windows")]
fn initialize_partition_table_os(
    device: &StorageDevice,
    scheme: PartitionScheme,
) -> Result<OperationResult, String> {
    use std::os::windows::process::CommandExt;
    use std::process::Command;

    let disk_number = parse_windows_disk_number(&device.id)?;
    let style = match scheme {
        PartitionScheme::Gpt => "GPT",
        PartitionScheme::Mbr => "MBR",
        PartitionScheme::Raw => unreachable!("Raw already rejected"),
    };

    let script = format!(
        "$ErrorActionPreference = 'Stop'\n\
         {SET_PARTITION_STYLE_PS}\n\
         $disk = Get-Disk -Number {disk_number}\n\
         if ($disk.PartitionStyle -ne 'RAW') {{\n\
           Clear-Disk -Number {disk_number} -RemoveData -RemoveOEM -Confirm:$false\n\
         }}\n\
         Set-SdtPartitionStyle {disk_number} {style}\n\
         $null = New-Partition -DiskNumber {disk_number} -UseMaximumSize"
    );

    let output = Command::new("powershell")
        .args(["-NoProfile", "-NonInteractive", "-Command", &script])
        .creation_flags(CREATE_NO_WINDOW)
        .output()
        .map_err(|err| format!("Failed to invoke PowerShell for partition init: {err}"))?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
        let stdout = String::from_utf8_lossy(&output.stdout).trim().to_string();
        let detail = if stderr.is_empty() { stdout } else { stderr };
        return Err(if detail.is_empty() {
            format!(
                "PowerShell partition initialization exited with status {}",
                output.status
            )
        } else {
            format!("Partition initialization failed: {detail}")
        });
    }

    Ok(OperationResult {
        success: true,
        device_id: device.id.clone(),
        summary: format!("Initialized {} as {style}", device.name),
        details: format!(
            "Cleared existing partition layout and initialized {style} partition table with a primary unformatted partition on {}",
            device.id
        ),
        used_wsl_bridge: false,
    })
}

#[cfg(target_os = "linux")]
fn initialize_partition_table_os(
    device: &StorageDevice,
    scheme: PartitionScheme,
) -> Result<OperationResult, String> {
    use std::process::Command;

    let dev_path = validate_posix_device_path(&device.id)?;
    let label = match scheme {
        PartitionScheme::Gpt => "gpt",
        PartitionScheme::Mbr => "msdos",
        PartitionScheme::Raw => unreachable!("Raw already rejected"),
    };

    let output = Command::new("parted")
        .args(["-s", dev_path, "mklabel", label])
        .output()
        .map_err(|err| format!("Failed to invoke parted: {err}"))?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
        return Err(if stderr.is_empty() {
            format!("parted exited with status {}", output.status)
        } else {
            format!("parted mklabel failed: {stderr}")
        });
    }

    Ok(OperationResult {
        success: true,
        device_id: device.id.clone(),
        summary: format!("Initialized {} as {}", device.name, label.to_uppercase()),
        details: format!("Executed `parted -s {dev_path} mklabel {label}`"),
        used_wsl_bridge: false,
    })
}

#[cfg(target_os = "macos")]
fn initialize_partition_table_os(
    device: &StorageDevice,
    scheme: PartitionScheme,
) -> Result<OperationResult, String> {
    use std::process::Command;

    let dev_path = validate_posix_device_path(&device.id)?;
    let map_name = match scheme {
        PartitionScheme::Gpt => "GPT",
        PartitionScheme::Mbr => "MBR",
        PartitionScheme::Raw => unreachable!("Raw already rejected"),
    };

    let output = Command::new("diskutil")
        .args([
            "partitionDisk",
            dev_path,
            "1",
            map_name,
            "Free Space",
            "%noformat%",
            "100%",
        ])
        .output()
        .map_err(|err| format!("Failed to invoke diskutil: {err}"))?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
        return Err(if stderr.is_empty() {
            format!(
                "diskutil partitionDisk exited with status {}",
                output.status
            )
        } else {
            format!("diskutil partitionDisk failed: {stderr}")
        });
    }

    Ok(OperationResult {
        success: true,
        device_id: device.id.clone(),
        summary: format!("Initialized {} as {map_name}", device.name),
        details: format!("Executed `diskutil partitionDisk {dev_path} 1 {map_name} ...`"),
        used_wsl_bridge: false,
    })
}

#[cfg(not(any(target_os = "windows", target_os = "linux", target_os = "macos")))]
fn initialize_partition_table_os(
    _device: &StorageDevice,
    _scheme: PartitionScheme,
) -> Result<OperationResult, String> {
    Err(format!(
        "Partition table initialization is not supported on OS '{}'",
        std::env::consts::OS
    ))
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "PascalCase")]
#[cfg_attr(not(any(test, target_os = "windows")), allow(dead_code))]
struct RawWindowsPartitionMeta {
    partition_number: u32,
    #[serde(default)]
    offset: Option<u64>,
    #[serde(default)]
    drive_letter: Option<String>,
    #[serde(default)]
    file_system: Option<String>,
    #[serde(default)]
    file_system_label: Option<String>,
    #[serde(default)]
    size: Option<u64>,
    #[serde(default)]
    size_remaining: Option<u64>,
    #[serde(default)]
    is_hidden: Option<bool>,
}

#[cfg_attr(not(any(test, target_os = "windows")), allow(dead_code))]
fn parse_windows_partition_metadata_json(json: &str) -> Vec<RawWindowsPartitionMeta> {
    let trimmed = json.trim();
    if trimmed.is_empty() || trimmed == "null" {
        return Vec::new();
    }

    let Ok(parsed) = serde_json::from_str::<serde_json::Value>(trimmed) else {
        return Vec::new();
    };

    let items = match parsed {
        serde_json::Value::Object(_) => vec![parsed],
        serde_json::Value::Array(items) => items,
        _ => return Vec::new(),
    };

    items
        .into_iter()
        .filter_map(|item| serde_json::from_value::<RawWindowsPartitionMeta>(item).ok())
        .collect()
}

#[cfg_attr(not(any(test, target_os = "windows")), allow(dead_code))]
fn merge_windows_partition_metadata(
    info: &mut PartitionTableInfo,
    meta: &[RawWindowsPartitionMeta],
) {
    if meta.is_empty() || info.partitions.is_empty() {
        return;
    }

    let sec_u64 = u64::from(info.sector_size);
    for entry in &mut info.partitions {
        let entry_offset = entry.start_lba.saturating_mul(sec_u64);
        let matched = meta
            .iter()
            .find(|m| m.offset.is_some_and(|off| off > 0 && off == entry_offset))
            .or_else(|| meta.iter().find(|m| m.partition_number == entry.index));

        let Some(m) = matched else {
            continue;
        };

        entry.drive_letter = m
            .drive_letter
            .as_deref()
            .and_then(|s| s.trim().chars().find(|c| c.is_ascii_alphabetic()))
            .map(|c| c.to_ascii_uppercase().to_string());
        entry.filesystem = m
            .file_system
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned);
        if let (Some(sz), Some(rem)) = (m.size, m.size_remaining) {
            entry.used_bytes = Some(sz.saturating_sub(rem));
            entry.free_bytes = Some(rem);
        }
        if let Some(hidden) = m.is_hidden {
            entry.is_hidden = hidden;
        }
        if entry.name.trim().is_empty()
            && let Some(lbl) = m
                .file_system_label
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
        {
            entry.name = lbl.to_string();
        }
    }
}

/// Enriches inspected partition entries with OS-level filesystem, usage, drive letter, and hidden state.
///
/// Falls back silently to the raw MBR/GPT metadata if OS inspection returns nothing or fails.
pub fn enrich_partition_table_with_os(device: &StorageDevice, info: &mut PartitionTableInfo) {
    #[cfg(target_os = "windows")]
    {
        use std::os::windows::process::CommandExt;
        use std::process::Command;

        let Ok(disk_number) = parse_windows_disk_number(&device.id) else {
            return;
        };

        let script = r#"
$ErrorActionPreference = 'SilentlyContinue'
[Console]::OutputEncoding = [System.Text.Encoding]::UTF8
$parts = @(Get-Partition -DiskNumber ([uint32]$env:SDT_DISK_NUMBER) -ErrorAction SilentlyContinue)
if ($parts.Count -eq 0) { exit 0 }
$parts | ForEach-Object {
  $p = $_
  $vol = $p | Get-Volume -ErrorAction SilentlyContinue | Select-Object -First 1
  $dl = $null
  if ($p.DriveLetter -and [int][char]$p.DriveLetter -ge 65) {
    $dl = ([string]$p.DriveLetter).ToUpperInvariant()
  } elseif ($vol -and $vol.DriveLetter -and [int][char]$vol.DriveLetter -ge 65) {
    $dl = ([string]$vol.DriveLetter).ToUpperInvariant()
  }
  $sz = if ($vol -and $null -ne $vol.Size) { [uint64]$vol.Size } else { $null }
  $rem = if ($vol -and $null -ne $vol.SizeRemaining) { [uint64]$vol.SizeRemaining } else { $null }
  [PSCustomObject]@{
    PartitionNumber = [uint32]$p.PartitionNumber
    Offset = [uint64]$p.Offset
    DriveLetter = $dl
    FileSystem = if ($vol -and $vol.FileSystem) { [string]$vol.FileSystem } else { $null }
    FileSystemLabel = if ($vol -and $vol.FileSystemLabel) { [string]$vol.FileSystemLabel } else { $null }
    Size = $sz
    SizeRemaining = $rem
    IsHidden = [bool]$p.IsHidden
  }
} | ConvertTo-Json -Depth 2
"#;

        let Ok(output) = Command::new("powershell")
            .args(["-NoProfile", "-NonInteractive", "-Command", script])
            .env("SDT_DISK_NUMBER", disk_number.to_string())
            .creation_flags(CREATE_NO_WINDOW)
            .output()
        else {
            return;
        };

        if !output.status.success() {
            return;
        }

        let stdout = String::from_utf8_lossy(&output.stdout);
        let meta = parse_windows_partition_metadata_json(&stdout);
        merge_windows_partition_metadata(info, &meta);
    }

    #[cfg(not(target_os = "windows"))]
    {
        let _ = (device, info);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::storage::verify::device::{FaultMode, SimBlockDevice};

    fn write_gpt_entry(
        buf: &mut [u8],
        type_guid: &[u8; 16],
        first_lba: u64,
        last_lba: u64,
        name: &str,
    ) {
        buf[0..16].copy_from_slice(type_guid);
        buf[16..32].fill(0x11);
        buf[32..40].copy_from_slice(&first_lba.to_le_bytes());
        buf[40..48].copy_from_slice(&last_lba.to_le_bytes());
        for (i, unit) in name.encode_utf16().take(36).enumerate() {
            buf[56 + i * 2..58 + i * 2].copy_from_slice(&unit.to_le_bytes());
        }
    }

    /// Runs the shared PowerShell function against simulated disk commands, never a real disk.
    #[cfg(target_os = "windows")]
    fn simulate_partition_style(reported: &str, actual: &str, wanted: &str) -> String {
        let script = format!(
            r#"$ErrorActionPreference = 'Stop'
$script:reported = '{reported}'; $script:actual = '{actual}'; $script:calls = @()
function Get-Disk($Number) {{ [PSCustomObject]@{{ PartitionStyle = $script:reported }} }}
function Update-Disk {{ [CmdletBinding()] param($Number) }}
function Initialize-Disk {{ [CmdletBinding()] param($Number, $PartitionStyle)
  $script:calls += 'init'
  if ($script:actual -eq 'BROKEN') {{ Write-Error 'write protected' -ErrorId 'StorageWMI 41002' }}
  if ($script:actual -ne 'RAW') {{
    $script:reported = $script:actual
    Write-Error 'already initialized' -ErrorId 'StorageWMI 41001'
  }}
  $script:reported = $script:actual = $PartitionStyle }}
function Set-Disk {{ [CmdletBinding()] param($Number, $PartitionStyle)
  $script:calls += 'convert'; $script:reported = $script:actual = $PartitionStyle }}
{SET_PARTITION_STYLE_PS}
try {{ Set-SdtPartitionStyle 99 {wanted} }} catch {{ $script:calls += "error: $_" }}
"$($script:actual) $($script:calls -join ',')""#
        );
        let output = std::process::Command::new("powershell")
            .args(["-NoProfile", "-NonInteractive", "-Command", &script])
            .output()
            .unwrap();
        String::from_utf8_lossy(&output.stdout).trim().to_string()
    }

    #[cfg(target_os = "windows")]
    #[test]
    fn cleared_removable_disks_are_converted_instead_of_initialized() {
        assert_eq!(simulate_partition_style("RAW", "RAW", "GPT"), "GPT init");
        // A cleared USB stick: Windows already calls it MBR.
        assert_eq!(simulate_partition_style("MBR", "MBR", "GPT"), "GPT convert");
        assert_eq!(simulate_partition_style("MBR", "MBR", "MBR"), "MBR");
        // Windows can still report RAW for a moment and then refuse to initialize.
        assert_eq!(
            simulate_partition_style("RAW", "MBR", "GPT"),
            "GPT init,convert"
        );
        // Any other failure has to reach the user.
        assert_eq!(
            simulate_partition_style("RAW", "BROKEN", "GPT"),
            "BROKEN init,error: write protected"
        );
    }

    #[test]
    fn parses_synthetic_gpt_with_utf16le_names_and_alignment() {
        let total_bytes = 64 * 1024 * 1024;
        let mut dev = SimBlockDevice::new(total_bytes, 512, FaultMode::Healthy);

        // LBA 0: Protective MBR (0xEE) + 0x55 0xAA.
        let mut lba0 = AlignedBuf::new(512, 512).unwrap();
        lba0.as_mut_slice()[446 + 4] = 0xEE;
        lba0.as_mut_slice()[446 + 8..446 + 12].copy_from_slice(&1u32.to_le_bytes());
        lba0.as_mut_slice()[446 + 12..446 + 16].copy_from_slice(&131_071u32.to_le_bytes());
        lba0.as_mut_slice()[510] = 0x55;
        lba0.as_mut_slice()[511] = 0xAA;
        dev.write_at(0, lba0.as_slice()).unwrap();

        // LBA 1: GPT header pointing to entry array at LBA 2.
        let mut lba1 = AlignedBuf::new(512, 512).unwrap();
        let hdr = lba1.as_mut_slice();
        hdr[0..8].copy_from_slice(b"EFI PART");
        hdr[72..80].copy_from_slice(&2u64.to_le_bytes());
        hdr[80..84].copy_from_slice(&128u32.to_le_bytes());
        hdr[84..88].copy_from_slice(&128u32.to_le_bytes());
        dev.write_at(512, hdr).unwrap();

        // LBA 2..33: Partition entries.
        let mut entries = AlignedBuf::new(512 * 32, 512).unwrap();
        let slice = entries.as_mut_slice();
        // Partition 1: EFI System aligned to 1 MiB (LBA 2048 * 512 = 1 MiB).
        write_gpt_entry(
            &mut slice[0..128],
            &GPT_EFI_SYSTEM_GUID,
            2048,
            4095,
            "EFI System Partition",
        );
        // Partition 2: Linux Filesystem aligned to 4K (LBA 4096 * 512 = 2 MiB -> 1 MiB too) and Partition 3 aligned to 4K only (LBA 4104).
        write_gpt_entry(
            &mut slice[128..256],
            &GPT_LINUX_FS_GUID,
            4104,
            20479,
            "Linux Root",
        );
        dev.write_at(1024, slice).unwrap();

        let info = inspect_block_device(r"\\.\PhysicalDrive9", &mut dev).unwrap();
        assert_eq!(info.device_id, r"\\.\PhysicalDrive9");
        assert_eq!(info.scheme, PartitionScheme::Gpt);
        assert_eq!(info.sector_size, 512);
        assert_eq!(info.total_bytes, total_bytes);
        assert_eq!(info.partitions.len(), 2);

        assert_eq!(info.partitions[0].index, 1);
        assert_eq!(info.partitions[0].name, "EFI System Partition");
        assert_eq!(info.partitions[0].type_label, "EFI System");
        assert_eq!(info.partitions[0].start_lba, 2048);
        assert_eq!(info.partitions[0].size_bytes, 2048 * 512);
        assert!(info.partitions[0].is_aligned_4k);
        assert!(info.partitions[0].is_aligned_1m);

        assert_eq!(info.partitions[1].index, 2);
        assert_eq!(info.partitions[1].name, "Linux Root");
        assert_eq!(info.partitions[1].type_label, "Linux Filesystem");
        assert_eq!(info.partitions[1].start_lba, 4104);
        assert_eq!(info.partitions[1].size_bytes, (20479 - 4104 + 1) * 512);
        assert!(info.partitions[1].is_aligned_4k);
        assert!(!info.partitions[1].is_aligned_1m);
    }

    #[test]
    fn parses_mbr_primary_partitions_with_aligned_and_unaligned_offsets() {
        let total_bytes = 32 * 1024 * 1024;
        let mut dev = SimBlockDevice::new(total_bytes, 512, FaultMode::Healthy);

        let mut lba0 = AlignedBuf::new(512, 512).unwrap();
        let buf = lba0.as_mut_slice();
        // Entry 1: Legacy sector 63 (unaligned for 4K and 1M), FAT32 (0x0C).
        buf[446 + 4] = 0x0C;
        buf[446 + 8..446 + 12].copy_from_slice(&63u32.to_le_bytes());
        buf[446 + 12..446 + 16].copy_from_slice(&2000u32.to_le_bytes());

        // Entry 2: Sector 2048 (aligned to both 4K and 1M), NTFS/exFAT (0x07).
        buf[462 + 4] = 0x07;
        buf[462 + 8..462 + 12].copy_from_slice(&2048u32.to_le_bytes());
        buf[462 + 12..462 + 16].copy_from_slice(&4096u32.to_le_bytes());

        buf[510] = 0x55;
        buf[511] = 0xAA;
        dev.write_at(0, buf).unwrap();

        let info = inspect_block_device("/dev/sdb", &mut dev).unwrap();
        assert_eq!(info.scheme, PartitionScheme::Mbr);
        assert_eq!(info.partitions.len(), 2);

        assert_eq!(info.partitions[0].index, 1);
        assert_eq!(info.partitions[0].type_label, "FAT32");
        assert_eq!(info.partitions[0].start_lba, 63);
        assert_eq!(info.partitions[0].size_bytes, 2000 * 512);
        assert!(!info.partitions[0].is_aligned_4k);
        assert!(!info.partitions[0].is_aligned_1m);

        assert_eq!(info.partitions[1].index, 2);
        assert_eq!(info.partitions[1].type_label, "NTFS / exFAT");
        assert_eq!(info.partitions[1].start_lba, 2048);
        assert_eq!(info.partitions[1].size_bytes, 4096 * 512);
        assert!(info.partitions[1].is_aligned_4k);
        assert!(info.partitions[1].is_aligned_1m);
    }

    #[test]
    fn raw_empty_disk_returns_raw_scheme_with_zero_partitions() {
        let mut dev = SimBlockDevice::new(8 * 1024 * 1024, 512, FaultMode::Healthy);
        let info = inspect_block_device(r"\\.\PhysicalDrive5", &mut dev).unwrap();
        assert_eq!(info.scheme, PartitionScheme::Raw);
        assert!(info.partitions.is_empty());
        assert_eq!(info.sector_size, 512);
    }

    #[test]
    fn initialize_partition_table_refuses_system_disk_and_raw_scheme() {
        let sys_disk = StorageDevice {
            id: r"\\.\PhysicalDrive0".into(),
            name: "System NVMe".into(),
            bus_type: "NVMe".into(),
            reported_bytes: 512_000_000_000,
            logical_sector_size: 512,
            removable: false,
            is_system_disk: true,
            mount_points: vec!["C:\\".into()],
            stable_id: None,
        };
        let err_sys =
            initialize_device_partition_table(&sys_disk, PartitionScheme::Gpt).unwrap_err();
        assert!(err_sys.contains("Refusing destructive operation"));

        let usb = StorageDevice {
            id: r"\\.\PhysicalDrive2".into(),
            name: "USB Drive".into(),
            bus_type: "USB".into(),
            reported_bytes: 64_000_000_000,
            logical_sector_size: 512,
            removable: true,
            is_system_disk: false,
            mount_points: vec![],
            stable_id: None,
        };
        let err_raw = initialize_device_partition_table(&usb, PartitionScheme::Raw).unwrap_err();
        assert!(err_raw.contains("raw"));
    }

    #[test]
    fn validates_windows_disk_number_and_posix_device_paths() {
        assert_eq!(parse_windows_disk_number(r"\\.\PhysicalDrive3").unwrap(), 3);
        assert!(parse_windows_disk_number(r"\\.\PhysicalDriveX").is_err());
        assert!(parse_windows_disk_number(r"\\.\PhysicalDrive1;calc").is_err());

        assert_eq!(validate_posix_device_path("/dev/sdb").unwrap(), "/dev/sdb");
        assert_eq!(
            validate_posix_device_path("/dev/nvme0n1").unwrap(),
            "/dev/nvme0n1"
        );
        assert!(validate_posix_device_path("/dev/sdb;rm").is_err());
        assert!(validate_posix_device_path("/tmp/fake").is_err());
    }

    #[test]
    fn serializes_partition_table_info_in_camel_case() {
        let info = PartitionTableInfo {
            device_id: r"\\.\PhysicalDrive1".into(),
            scheme: PartitionScheme::Gpt,
            sector_size: 512,
            total_bytes: 1_048_576,
            unallocated_bytes: 524_288,
            smart_suggestions: vec![SmartSpaceSuggestion {
                partition_index: 1,
                current_bytes: 524_288,
                suggested_bytes: 1_048_576,
                reclaimable_bytes: 524_288,
                reason: "Reclaimable gap".into(),
            }],
            partitions: vec![PartitionEntry {
                index: 1,
                name: "Data".into(),
                type_label: "Microsoft Basic Data".into(),
                start_lba: 2048,
                size_bytes: 524_288,
                is_aligned_4k: true,
                is_aligned_1m: true,
                drive_letter: Some("E".into()),
                filesystem: Some("NTFS".into()),
                used_bytes: Some(100_000),
                free_bytes: Some(424_288),
                is_hidden: false,
                bitlocker_status: None,
            }],
        };

        let val = serde_json::to_value(&info).unwrap();
        assert_eq!(val["deviceId"], r"\\.\PhysicalDrive1");
        assert_eq!(val["scheme"], "gpt");
        assert_eq!(val["sectorSize"], 512);
        assert_eq!(val["totalBytes"], 1_048_576);
        assert_eq!(val["unallocatedBytes"], 524_288);
        assert_eq!(val["smartSuggestions"][0]["partitionIndex"], 1);
        assert_eq!(val["smartSuggestions"][0]["currentBytes"], 524_288);
        assert_eq!(val["smartSuggestions"][0]["suggestedBytes"], 1_048_576);
        assert_eq!(val["smartSuggestions"][0]["reclaimableBytes"], 524_288);
        assert_eq!(val["partitions"][0]["typeLabel"], "Microsoft Basic Data");
        assert_eq!(val["partitions"][0]["startLba"], 2048);
        assert_eq!(val["partitions"][0]["sizeBytes"], 524_288);
        assert_eq!(val["partitions"][0]["isAligned4k"], true);
        assert_eq!(val["partitions"][0]["isAligned1m"], true);
        assert_eq!(val["partitions"][0]["driveLetter"], "E");
        assert_eq!(val["partitions"][0]["filesystem"], "NTFS");
        assert_eq!(val["partitions"][0]["usedBytes"], 100_000);
        assert_eq!(val["partitions"][0]["freeBytes"], 424_288);
        assert_eq!(val["partitions"][0]["isHidden"], false);
        assert!(val["partitions"][0]["bitlockerStatus"].is_null());
    }

    fn make_entry(index: u32, start_lba: u64, size_bytes: u64) -> PartitionEntry {
        PartitionEntry {
            index,
            name: format!("Part {index}"),
            type_label: "Microsoft Basic Data".into(),
            start_lba,
            size_bytes,
            is_aligned_4k: true,
            is_aligned_1m: true,
            drive_letter: None,
            filesystem: None,
            used_bytes: None,
            free_bytes: None,
            is_hidden: false,
            bitlocker_status: None,
        }
    }

    #[test]
    fn compute_smart_space_plan_detects_reclaimable_gaps_and_ignores_tiny_gaps() {
        const MIB: u64 = 1024 * 1024;
        let total_bytes = 200 * MIB;
        let sector_size = 512u32;

        // Partition 1: starts at 1 MiB (LBA 2048), size 40 MiB -> ends at 41 MiB.
        // Partition 2: starts at 80 MiB (LBA 163840), size 110 MiB -> ends at 190 MiB.
        // Gap after Part 1 = 39 MiB (>= 16 MiB) -> suggested!
        // Gap after Part 2 = 10 MiB (< 16 MiB) -> ignored!
        let partitions = vec![
            make_entry(1, 2048, 40 * MIB),
            make_entry(2, (80 * MIB) / 512, 110 * MIB),
        ];

        let plan = compute_smart_space_plan(total_bytes, sector_size, &partitions);
        assert_eq!(plan.len(), 1);
        assert_eq!(plan[0].partition_index, 1);
        assert_eq!(plan[0].current_bytes, 40 * MIB);
        assert_eq!(plan[0].reclaimable_bytes, 39 * MIB);
        assert_eq!(plan[0].suggested_bytes, 79 * MIB);
        assert!(plan[0].reason.contains("40.9 MB"));
    }

    #[test]
    fn merges_windows_powershell_partition_metadata_gracefully() {
        let mut info = PartitionTableInfo {
            device_id: r"\\.\PhysicalDrive2".into(),
            scheme: PartitionScheme::Gpt,
            sector_size: 512,
            total_bytes: 128 * 1024 * 1024,
            unallocated_bytes: 0,
            smart_suggestions: Vec::new(),
            partitions: vec![
                make_entry(1, 2048, 64 * 1024 * 1024),
                make_entry(2, 133_120, 32 * 1024 * 1024),
            ],
        };

        let json = r#"[
            {
                "PartitionNumber": 1,
                "Offset": 1048576,
                "DriveLetter": "e",
                "FileSystem": "NTFS",
                "FileSystemLabel": "DATA",
                "Size": 67108864,
                "SizeRemaining": 47108864,
                "IsHidden": false
            },
            {
                "PartitionNumber": 2,
                "Offset": 68157440,
                "DriveLetter": null,
                "FileSystem": "FAT32",
                "FileSystemLabel": "ESP",
                "Size": 33554432,
                "SizeRemaining": 13554432,
                "IsHidden": true
            }
        ]"#;

        let meta = parse_windows_partition_metadata_json(json);
        merge_windows_partition_metadata(&mut info, &meta);

        assert_eq!(info.partitions[0].drive_letter.as_deref(), Some("E"));
        assert_eq!(info.partitions[0].filesystem.as_deref(), Some("NTFS"));
        assert_eq!(info.partitions[0].used_bytes, Some(20_000_000));
        assert_eq!(info.partitions[0].free_bytes, Some(47_108_864));
        assert!(!info.partitions[0].is_hidden);

        assert_eq!(info.partitions[1].drive_letter, None);
        assert_eq!(info.partitions[1].filesystem.as_deref(), Some("FAT32"));
        assert_eq!(info.partitions[1].used_bytes, Some(20_000_000));
        assert_eq!(info.partitions[1].free_bytes, Some(13_554_432));
        assert!(info.partitions[1].is_hidden);

        // Empty / malformed PowerShell output leaves entries intact.
        assert!(parse_windows_partition_metadata_json("").is_empty());
        assert!(parse_windows_partition_metadata_json("null").is_empty());
        assert!(parse_windows_partition_metadata_json("{bad").is_empty());
    }
}
