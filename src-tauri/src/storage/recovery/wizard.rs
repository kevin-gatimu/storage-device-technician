//! Data recovery wizard helpers: Recycle Bin / Trash recovery, lost partition scanning, and file preview.

use std::fs::{self, File, OpenOptions, create_dir_all};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};

use serde::{Deserialize, Serialize};

use super::{
    RecoverableFile, RecoveryExtractReport, RecoveryPhase, RecoveryProgressEvent, read_item,
    salvage::SalvageReader, select_chunk_bytes, validate_block_geometry,
};
use crate::storage::{
    StorageDevice,
    verify::{AlignedBuf, BlockDevice},
};

/// Maximum bytes read into memory when generating a carved file preview (2 MiB).
const MAX_PREVIEW_BYTES: u64 = 2 * 1024 * 1024;

/// Maximum bytes formatted into the preview hex dump.
const HEX_DUMP_BYTES: usize = 256;

/// Minimum window size needed to inspect an ext4 superblock (`+1024` + 1024 bytes).
const EXT4_SUPERBLOCK_WINDOW: usize = 2048;

/// Windows FILETIME epoch offset to Unix epoch (seconds between 1601-01-01 and 1970-01-01).
const WINDOWS_TO_UNIX_EPOCH_SECS: u64 = 11_644_473_600;

/// Metadata for an item discovered in a Recycle Bin or OS Trash directory.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct RecycleBinItem {
    pub id: String,
    pub original_path: String,
    pub file_name: String,
    pub deleted_timestamp: Option<String>,
    pub size_bytes: u64,
    pub data_path: String,
    pub is_directory: bool,
}

/// Candidate orphaned partition discovered by scanning raw sectors for filesystem boot records.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct LostPartitionCandidate {
    pub offset_bytes: u64,
    pub start_lba: u64,
    pub filesystem: String,
    pub label: Option<String>,
    pub estimated_size_bytes: u64,
    pub signature: String,
}

/// Non-destructive preview payload for a carved file candidate on a block device.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct FilePreview {
    pub preview_kind: String,
    pub mime_type: String,
    pub data_base64: Option<String>,
    pub text_content: Option<String>,
    pub hex_dump: String,
    pub truncated: bool,
}

/// Converts a Windows FILETIME (100-ns ticks since 1601-01-01 UTC) to an ISO-8601 UTC string.
fn filetime_to_iso8601(filetime: u64) -> Option<String> {
    let total_secs = filetime / 10_000_000;
    if total_secs < WINDOWS_TO_UNIX_EPOCH_SECS {
        return None;
    }
    let unix_secs = total_secs - WINDOWS_TO_UNIX_EPOCH_SECS;
    let days = (unix_secs / 86_400) as i64;
    let rem_secs = unix_secs % 86_400;
    let hour = rem_secs / 3_600;
    let minute = (rem_secs % 3_600) / 60;
    let second = rem_secs % 60;

    // Howard Hinnant's civil-from-days algorithm for proleptic Gregorian calendar.
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let y = (yoe as i64) + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = y + if month <= 2 { 1 } else { 0 };

    Some(format!(
        "{year:04}-{month:02}-{day:02}T{hour:02}:{minute:02}:{second:02}Z"
    ))
}

fn decode_utf16le_nul(bytes: &[u8], max_units: Option<usize>) -> String {
    let mut units = Vec::new();
    for pair in bytes.as_chunks::<2>().0 {
        if let Some(limit) = max_units
            && units.len() >= limit
        {
            break;
        }
        let code = u16::from_le_bytes(*pair);
        if code == 0 {
            break;
        }
        units.push(code);
    }
    String::from_utf16_lossy(&units)
}

/// Parses a Windows `$I` Recycle Bin metadata file (v1 Vista/7 or v2 Win10/11).
///
/// Returns `(original_path, size_bytes, deleted_timestamp_iso8601)`.
pub(crate) fn parse_windows_recycle_i_file(bytes: &[u8]) -> Option<(String, u64, Option<String>)> {
    if bytes.len() < 26 {
        return None;
    }
    let version = u64::from_le_bytes(bytes[0..8].try_into().ok()?);
    let size_bytes = u64::from_le_bytes(bytes[8..16].try_into().ok()?);
    let filetime = u64::from_le_bytes(bytes[16..24].try_into().ok()?);
    let deleted_timestamp = filetime_to_iso8601(filetime);

    let path = match version {
        1 => decode_utf16le_nul(&bytes[24..], None),
        2 => {
            if bytes.len() < 30 {
                return None;
            }
            let char_count = u32::from_le_bytes(bytes[24..28].try_into().ok()?) as usize;
            if char_count == 0 {
                return None;
            }
            decode_utf16le_nul(&bytes[28..], Some(char_count))
        }
        _ => return None,
    };

    if path.trim().is_empty() {
        return None;
    }
    Some((path, size_bytes, deleted_timestamp))
}

fn percent_decode(input: &str) -> String {
    let raw = input.as_bytes();
    let mut out = Vec::with_capacity(raw.len());
    let mut i = 0;
    while i < raw.len() {
        if raw[i] == b'%'
            && i + 2 < raw.len()
            && let Ok(hex_str) = std::str::from_utf8(&raw[i + 1..i + 3])
            && let Ok(byte) = u8::from_str_radix(hex_str, 16)
        {
            out.push(byte);
            i += 3;
            continue;
        }
        out.push(raw[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Parses a FreeDesktop `.trashinfo` file, returning `(decoded_original_path, deletion_date)`.
pub(crate) fn parse_linux_trashinfo(text: &str) -> Option<(String, Option<String>)> {
    let mut in_section = false;
    let mut path: Option<String> = None;
    let mut deletion_date: Option<String> = None;

    for raw_line in text.lines() {
        let line = raw_line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        if line.starts_with('[') && line.ends_with(']') {
            in_section = line == "[Trash Info]";
            continue;
        }
        if !in_section {
            continue;
        }
        if let Some(val) = line.strip_prefix("Path=") {
            let decoded = percent_decode(val.trim());
            if !decoded.trim().is_empty() {
                path = Some(decoded);
            }
        } else if let Some(val) = line.strip_prefix("DeletionDate=") {
            let trimmed = val.trim();
            if !trimmed.is_empty() {
                deletion_date = Some(trimmed.to_string());
            }
        }
    }

    path.map(|p| (p, deletion_date))
}

fn extract_basename_cross_platform(path: &str) -> String {
    path.rsplit(['/', '\\'])
        .find(|part| !part.is_empty())
        .unwrap_or("recovered_item")
        .to_string()
}

fn compute_entry_size(path: &Path) -> u64 {
    let Ok(meta) = fs::symlink_metadata(path) else {
        return 0;
    };
    if meta.is_file() {
        return meta.len();
    }
    if !meta.is_dir() {
        return 0;
    }
    let mut total = 0u64;
    let Ok(entries) = fs::read_dir(path) else {
        return 0;
    };
    for entry in entries.flatten() {
        let p = entry.path();
        if let Ok(m) = fs::symlink_metadata(&p) {
            if m.is_file() {
                total = total.saturating_add(m.len());
            } else if m.is_dir() {
                total = total.saturating_add(compute_entry_size(&p));
            }
        }
    }
    total
}

fn scan_windows_sid_dir(dir: &Path, out: &mut Vec<RecycleBinItem>) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let i_path = entry.path();
        let Some(name_os) = i_path.file_name() else {
            continue;
        };
        let name = name_os.to_string_lossy();
        let Some(suffix) = name.strip_prefix("$I") else {
            continue;
        };
        if suffix.is_empty() {
            continue;
        }
        let r_path = dir.join(format!("$R{suffix}"));
        if !r_path.exists() {
            continue;
        }
        let Ok(bytes) = fs::read(&i_path) else {
            continue;
        };
        let Some((original_path, parsed_size, deleted_timestamp)) =
            parse_windows_recycle_i_file(&bytes)
        else {
            continue;
        };

        let is_directory = r_path.is_dir();
        let size_bytes = if is_directory {
            let dir_sz = compute_entry_size(&r_path);
            if dir_sz > 0 { dir_sz } else { parsed_size }
        } else if parsed_size > 0 {
            parsed_size
        } else {
            fs::metadata(&r_path).map(|m| m.len()).unwrap_or(0)
        };

        out.push(RecycleBinItem {
            id: String::new(),
            file_name: extract_basename_cross_platform(&original_path),
            original_path,
            deleted_timestamp,
            size_bytes,
            data_path: r_path.to_string_lossy().into_owned(),
            is_directory,
        });
    }
}

fn scan_windows_recycle_root(root: &Path, out: &mut Vec<RecycleBinItem>) {
    if !root.is_dir() {
        return;
    }
    // Handle either `$Recycle.Bin/<SID>/$I...` or direct `$I...` inside `root`.
    scan_windows_sid_dir(root, out);
    let Ok(entries) = fs::read_dir(root) else {
        return;
    };
    for entry in entries.flatten() {
        let p = entry.path();
        if p.is_dir() {
            scan_windows_sid_dir(&p, out);
        }
    }
}

fn scan_freedesktop_trash(trash_root: &Path, out: &mut Vec<RecycleBinItem>) {
    let info_dir = trash_root.join("info");
    let files_dir = trash_root.join("files");
    if !info_dir.is_dir() || !files_dir.is_dir() {
        return;
    }
    let Ok(entries) = fs::read_dir(&info_dir) else {
        return;
    };
    for entry in entries.flatten() {
        let info_path = entry.path();
        if info_path.extension().and_then(|e| e.to_str()) != Some("trashinfo") {
            continue;
        }
        let Some(stem) = info_path.file_stem() else {
            continue;
        };
        let data_path = files_dir.join(stem);
        if !data_path.exists() {
            continue;
        }
        let Ok(text) = fs::read_to_string(&info_path) else {
            continue;
        };
        let Some((original_path, deleted_timestamp)) = parse_linux_trashinfo(&text) else {
            continue;
        };
        let is_directory = data_path.is_dir();
        let size_bytes = compute_entry_size(&data_path);
        out.push(RecycleBinItem {
            id: String::new(),
            file_name: extract_basename_cross_platform(&original_path),
            original_path,
            deleted_timestamp,
            size_bytes,
            data_path: data_path.to_string_lossy().into_owned(),
            is_directory,
        });
    }
}

fn scan_plain_trash_dir(trash_root: &Path, out: &mut Vec<RecycleBinItem>) {
    let Ok(entries) = fs::read_dir(trash_root) else {
        return;
    };
    for entry in entries.flatten() {
        let data_path = entry.path();
        let Some(name_os) = data_path.file_name() else {
            continue;
        };
        let name = name_os.to_string_lossy().into_owned();
        if name == ".DS_Store" || name.starts_with("$I") {
            continue;
        }
        let is_directory = data_path.is_dir();
        let size_bytes = compute_entry_size(&data_path);
        out.push(RecycleBinItem {
            id: String::new(),
            original_path: name.clone(),
            file_name: name,
            deleted_timestamp: None,
            size_bytes,
            data_path: data_path.to_string_lossy().into_owned(),
            is_directory,
        });
    }
}

fn scan_explicit_trash_path(path: &Path, out: &mut Vec<RecycleBinItem>) {
    let recycle_sub = path.join("$Recycle.Bin");
    if recycle_sub.is_dir() {
        scan_windows_recycle_root(&recycle_sub, out);
        return;
    }
    if path.join("info").is_dir() && path.join("files").is_dir() {
        scan_freedesktop_trash(path, out);
        return;
    }

    let before = out.len();
    scan_windows_recycle_root(path, out);
    if out.len() == before && path.is_dir() {
        scan_plain_trash_dir(path, out);
    }
}

fn normalize_drive_root(raw: &str) -> Option<PathBuf> {
    let trimmed = raw.trim();
    let bytes = trimmed.as_bytes();
    if bytes.len() == 1 && bytes[0].is_ascii_alphabetic() {
        return Some(PathBuf::from(format!(
            "{}:\\",
            trimmed.to_ascii_uppercase()
        )));
    }
    if bytes.len() == 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' {
        return Some(PathBuf::from(format!(
            "{}:\\",
            (bytes[0] as char).to_ascii_uppercase()
        )));
    }
    if bytes.len() == 3
        && bytes[0].is_ascii_alphabetic()
        && bytes[1] == b':'
        && (bytes[2] == b'\\' || bytes[2] == b'/')
    {
        return Some(PathBuf::from(format!(
            "{}:\\",
            (bytes[0] as char).to_ascii_uppercase()
        )));
    }
    None
}

/// Scans the OS Recycle Bin / Trash (or a specified drive/path) for restorable deleted items.
pub fn scan_recycle_bin(drive_or_path: Option<&str>) -> Result<Vec<RecycleBinItem>, String> {
    let mut items = Vec::new();

    if let Some(raw) = drive_or_path.map(str::trim).filter(|s| !s.is_empty()) {
        let target = normalize_drive_root(raw).unwrap_or_else(|| PathBuf::from(raw));
        if !target.exists() {
            return Err(format!("Trash/Recycle Bin path '{}' does not exist", raw));
        }
        scan_explicit_trash_path(&target, &mut items);
    } else {
        #[cfg(target_os = "windows")]
        {
            for letter in b'C'..=b'Z' {
                let candidate = PathBuf::from(format!("{}:\\$Recycle.Bin", letter as char));
                if candidate.is_dir() {
                    scan_windows_recycle_root(&candidate, &mut items);
                }
            }
        }

        #[cfg(target_os = "linux")]
        {
            if let Some(xdg) = std::env::var_os("XDG_DATA_HOME") {
                scan_freedesktop_trash(&PathBuf::from(xdg).join("Trash"), &mut items);
            } else if let Some(home) = std::env::var_os("HOME") {
                scan_freedesktop_trash(&PathBuf::from(home).join(".local/share/Trash"), &mut items);
            }
        }

        #[cfg(target_os = "macos")]
        {
            if let Some(home) = std::env::var_os("HOME") {
                scan_plain_trash_dir(&PathBuf::from(home).join(".Trash"), &mut items);
            }
        }
    }

    items.sort_by(|a, b| a.original_path.cmp(&b.original_path));
    for (idx, item) in items.iter_mut().enumerate() {
        item.id = format!("bin-{:04}", idx + 1);
    }
    Ok(items)
}

pub(super) fn sanitize_restore_basename(raw_name: &str, fallback_index: usize) -> String {
    let leaf = raw_name
        .rsplit(['/', '\\'])
        .find(|part| !part.is_empty() && *part != "." && *part != "..")
        .unwrap_or("");
    let cleaned: String = leaf
        .chars()
        .map(|c| {
            if c.is_control() || matches!(c, '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*') {
                '_'
            } else {
                c
            }
        })
        .collect();
    let trimmed = cleaned.trim_matches([' ', '.']);
    if trimmed.is_empty() || trimmed == "." || trimmed == ".." {
        format!("restored_{fallback_index:04}")
    } else {
        trimmed.to_string()
    }
}

/// Atomically claims an unused entry in `dir` named after `safe_name` (`name`, `name_1`, ...).
///
/// `create` must fail rather than reuse an existing entry (`create_new` / `create_dir`).
fn claim_destination<T>(
    dir: &Path,
    safe_name: &str,
    create: impl Fn(&Path) -> std::io::Result<T>,
) -> Result<(PathBuf, T), String> {
    let path_obj = Path::new(safe_name);
    let stem = path_obj
        .file_stem()
        .and_then(|s| s.to_str())
        .filter(|s| !s.is_empty())
        .unwrap_or(safe_name);
    let ext = path_obj.extension().and_then(|e| e.to_str());

    for n in 0..=10_000u32 {
        let candidate = dir.join(match ext {
            _ if n == 0 => safe_name.to_string(),
            Some(e) if !e.is_empty() => format!("{stem}_{n}.{e}"),
            _ => format!("{stem}_{n}"),
        });
        match create(&candidate) {
            Ok(created) => return Ok((candidate, created)),
            // Windows reports some name clashes (file vs. directory) as other error kinds.
            Err(_) if fs::symlink_metadata(&candidate).is_ok() => {}
            Err(err) => {
                return Err(format!(
                    "Failed creating destination '{}': {err}",
                    candidate.display()
                ));
            }
        }
    }
    Err(format!(
        "Could not find a free name for '{safe_name}' in '{}'",
        dir.display()
    ))
}

/// Copies `src` to a new file in `dir`, returning its path and the bytes copied.
fn copy_file_synced(src: &Path, dir: &Path, safe_name: &str) -> Result<(PathBuf, u64), String> {
    let mut in_file = File::open(src)
        .map_err(|err| format!("Failed opening source '{}': {err}", src.display()))?;
    let (dst, mut out_file) = claim_destination(dir, safe_name, |path| {
        OpenOptions::new().write(true).create_new(true).open(path)
    })?;
    let copied = std::io::copy(&mut in_file, &mut out_file).map_err(|err| {
        format!(
            "Failed copying '{}' to '{}': {err}",
            src.display(),
            dst.display()
        )
    })?;
    out_file
        .sync_all()
        .map_err(|err| format!("Failed syncing '{}': {err}", dst.display()))?;
    Ok((dst, copied))
}

/// Copies `src_dir` into a new directory in `dir`, returning its path and the bytes copied.
fn copy_dir_recursive_safe(
    src_dir: &Path,
    dir: &Path,
    safe_name: &str,
) -> Result<(PathBuf, u64), String> {
    let (dst_dir, ()) = claim_destination(dir, safe_name, |path| fs::create_dir(path))?;
    let mut total = 0u64;
    let entries = fs::read_dir(src_dir)
        .map_err(|err| format!("Failed reading directory '{}': {err}", src_dir.display()))?;
    for entry in entries {
        let entry = entry
            .map_err(|err| format!("Failed iterating directory '{}': {err}", src_dir.display()))?;
        let src_path = entry.path();
        let meta = fs::symlink_metadata(&src_path).map_err(|err| {
            format!(
                "Failed reading metadata for '{}': {err}",
                src_path.display()
            )
        })?;
        if meta.file_type().is_symlink() {
            continue;
        }
        let child_name = sanitize_restore_basename(&entry.file_name().to_string_lossy(), 0);
        if meta.is_dir() {
            let (_, copied) = copy_dir_recursive_safe(&src_path, &dst_dir, &child_name)?;
            total = total.saturating_add(copied);
        } else if meta.is_file() {
            let (_, copied) = copy_file_synced(&src_path, &dst_dir, &child_name)?;
            total = total.saturating_add(copied);
        }
    }
    Ok((dst_dir, total))
}

/// Safely restores Recycle Bin / Trash items into `output_dir` with sanitized filenames.
pub fn restore_recycle_bin_items(
    items: &[RecycleBinItem],
    output_dir: &Path,
) -> Result<RecoveryExtractReport, String> {
    let out_str = output_dir.to_string_lossy().into_owned();
    if out_str.trim().is_empty() {
        return Err("Restore output directory cannot be empty".to_string());
    }
    create_dir_all(output_dir).map_err(|err| {
        format!(
            "Failed to create restore output directory '{}': {err}",
            output_dir.display()
        )
    })?;

    let mut saved_paths = Vec::with_capacity(items.len());
    let mut total_bytes_recovered = 0u64;

    for (idx, item) in items.iter().enumerate() {
        let src = Path::new(&item.data_path);
        if !src.exists() {
            return Err(format!(
                "Recycle Bin data path '{}' for '{}' no longer exists",
                item.data_path, item.file_name
            ));
        }

        let raw_name = if item.file_name.trim().is_empty() {
            extract_basename_cross_platform(&item.original_path)
        } else {
            item.file_name.clone()
        };
        let safe_name = sanitize_restore_basename(&raw_name, idx);
        let (dest, copied) = if src.is_dir() {
            copy_dir_recursive_safe(src, output_dir, &safe_name)?
        } else {
            copy_file_synced(src, output_dir, &safe_name)?
        };
        total_bytes_recovered = total_bytes_recovered.saturating_add(copied);
        saved_paths.push(dest.to_string_lossy().into_owned());
    }

    let recovered_count = saved_paths.len() as u32;
    Ok(RecoveryExtractReport {
        output_dir: out_str,
        recovered_count,
        total_bytes_recovered,
        saved_paths,
        failed: Vec::new(),
        unreadable_bytes: 0,
        cancelled: false,
        summary: format!(
            "Restored {recovered_count} Recycle Bin item(s) ({total_bytes_recovered} bytes) to '{}'",
            output_dir.display()
        ),
    })
}

fn parse_fat32_label(sector: &[u8]) -> Option<String> {
    if sector.len() < 82 {
        return None;
    }
    let raw = String::from_utf8_lossy(&sector[71..82]);
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.eq_ignore_ascii_case("NO NAME") {
        None
    } else {
        Some(trimmed.to_string())
    }
}

fn parse_ext4_label(window: &[u8]) -> Option<String> {
    if window.len() < 1160 {
        return None;
    }
    let slice = &window[1144..1160];
    let end = slice.iter().position(|&b| b == 0).unwrap_or(slice.len());
    let text = String::from_utf8_lossy(&slice[..end]).trim().to_string();
    if text.is_empty() { None } else { Some(text) }
}

fn detect_lost_partition_at(
    window: &[u8],
    rel: usize,
    abs_pos: u64,
    sector_size: u64,
) -> Option<LostPartitionCandidate> {
    let sector = &window[rel..];
    if sector.len() >= 512 && sector[510] == 0x55 && sector[511] == 0xAA {
        if &sector[3..11] == b"NTFS    " {
            let bps = u16::from_le_bytes([sector[11], sector[12]]);
            let unit = if bps >= 512 && bps.is_power_of_two() {
                u64::from(bps)
            } else {
                sector_size
            };
            let total_sectors = u64::from_le_bytes([
                sector[40], sector[41], sector[42], sector[43], sector[44], sector[45], sector[46],
                sector[47],
            ]);
            return Some(LostPartitionCandidate {
                offset_bytes: abs_pos,
                start_lba: abs_pos / sector_size,
                filesystem: "ntfs".to_string(),
                label: None,
                estimated_size_bytes: total_sectors.saturating_mul(unit),
                signature: "NTFS".to_string(),
            });
        }
        if &sector[82..90] == b"FAT32   " {
            let bps = u16::from_le_bytes([sector[11], sector[12]]);
            let unit = if bps >= 512 && bps.is_power_of_two() {
                u64::from(bps)
            } else {
                sector_size
            };
            let tot16 = u16::from_le_bytes([sector[19], sector[20]]);
            let tot32 = u32::from_le_bytes([sector[32], sector[33], sector[34], sector[35]]);
            let sectors = if tot16 != 0 {
                u64::from(tot16)
            } else {
                u64::from(tot32)
            };
            return Some(LostPartitionCandidate {
                offset_bytes: abs_pos,
                start_lba: abs_pos / sector_size,
                filesystem: "fat32".to_string(),
                label: parse_fat32_label(sector),
                estimated_size_bytes: sectors.saturating_mul(unit),
                signature: "FAT32".to_string(),
            });
        }
        if &sector[3..11] == b"EXFAT   " {
            let shift = sector[108];
            let unit = if (9..=12).contains(&shift) {
                1u64 << shift
            } else {
                sector_size
            };
            let volume_sectors = u64::from_le_bytes([
                sector[72], sector[73], sector[74], sector[75], sector[76], sector[77], sector[78],
                sector[79],
            ]);
            return Some(LostPartitionCandidate {
                offset_bytes: abs_pos,
                start_lba: abs_pos / sector_size,
                filesystem: "exfat".to_string(),
                label: None,
                estimated_size_bytes: volume_sectors.saturating_mul(unit),
                signature: "exFAT".to_string(),
            });
        }
    }

    if sector.len() >= 1082 && sector[1080] == 0x53 && sector[1081] == 0xEF {
        let log_block_size =
            u32::from_le_bytes([sector[1048], sector[1049], sector[1050], sector[1051]]);
        let block_size = 1024u64 << log_block_size.min(6);
        let blocks_lo = u64::from(u32::from_le_bytes([
            sector[1028],
            sector[1029],
            sector[1030],
            sector[1031],
        ]));
        let blocks_hi = if sector.len() >= 1364 {
            u64::from(u32::from_le_bytes([
                sector[1360],
                sector[1361],
                sector[1362],
                sector[1363],
            ]))
        } else {
            0
        };
        let total_blocks = (blocks_hi << 32) | blocks_lo;
        return Some(LostPartitionCandidate {
            offset_bytes: abs_pos,
            start_lba: abs_pos / sector_size,
            filesystem: "ext4".to_string(),
            label: parse_ext4_label(sector),
            estimated_size_bytes: total_blocks.saturating_mul(block_size),
            signature: "ext4 (0xEF53)".to_string(),
        });
    }

    None
}

/// Scans `block_dev` in aligned 1 MiB streaming chunks for orphaned NTFS, FAT32, exFAT, and ext4 partitions.
pub fn scan_lost_partitions_block_device<D: BlockDevice, F: FnMut(RecoveryProgressEvent)>(
    device: &StorageDevice,
    block_dev: &mut D,
    cancel: &AtomicBool,
    mut on_progress: F,
) -> Result<Vec<LostPartitionCandidate>, String> {
    let (sector_size, total_bytes) = validate_block_geometry(device, block_dev)?;
    if cancel.load(Ordering::SeqCst) {
        on_progress(RecoveryProgressEvent {
            phase: RecoveryPhase::Cancelled,
            percent: 0.0,
            scanned_bytes: 0,
            total_bytes,
            files_found: 0,
        });
        return Ok(Vec::new());
    }

    let sec_usize = sector_size as usize;
    let chunk_bytes = select_chunk_bytes(total_bytes, sector_size);
    let mut read_buf = AlignedBuf::new(chunk_bytes, sec_usize)?;
    let mut salvage = SalvageReader::default();
    let mut window: Vec<u8> = Vec::with_capacity(EXT4_SUPERBLOCK_WINDOW + chunk_bytes);
    let mut tail: Vec<u8> = Vec::new();
    let mut candidates: Vec<LostPartitionCandidate> = Vec::new();
    let mut offset: u64 = 0;

    while offset < total_bytes {
        if cancel.load(Ordering::SeqCst) {
            on_progress(RecoveryProgressEvent {
                phase: RecoveryPhase::Cancelled,
                percent: (offset as f64 / total_bytes as f64) * 100.0,
                scanned_bytes: offset,
                total_bytes,
                files_found: candidates.len() as u32,
            });
            return Ok(candidates);
        }

        let len = (chunk_bytes as u64).min(total_bytes - offset) as usize;
        salvage.read(block_dev, offset, &mut read_buf.as_mut_slice()[..len])?;
        let chunk = &read_buf.as_slice()[..len];

        let window_base = offset - tail.len() as u64;
        window.clear();
        window.extend_from_slice(&tail);
        window.extend_from_slice(chunk);

        let is_last_chunk = offset + len as u64 >= total_bytes;
        let scan_limit = if is_last_chunk {
            window.len()
        } else {
            window.len().saturating_sub(EXT4_SUPERBLOCK_WINDOW)
        };

        let mut rel = 0usize;
        while rel < scan_limit {
            let abs_pos = window_base + rel as u64;
            if let Some(candidate) = detect_lost_partition_at(&window, rel, abs_pos, sector_size)
                && candidates
                    .last()
                    .is_none_or(|prev| prev.offset_bytes != abs_pos)
            {
                candidates.push(candidate);
            }
            rel += sec_usize;
        }

        if !is_last_chunk {
            let remaining = window.len().saturating_sub(scan_limit);
            tail.clear();
            tail.extend_from_slice(&window[window.len() - remaining..]);
        } else {
            tail.clear();
        }
        offset += len as u64;

        on_progress(RecoveryProgressEvent {
            phase: RecoveryPhase::Scanning,
            percent: (offset as f64 / total_bytes as f64) * 100.0,
            scanned_bytes: offset,
            total_bytes,
            files_found: candidates.len() as u32,
        });
    }

    on_progress(RecoveryProgressEvent {
        phase: RecoveryPhase::Complete,
        percent: 100.0,
        scanned_bytes: offset,
        total_bytes,
        files_found: candidates.len() as u32,
    });

    Ok(candidates)
}

/// Pure-Rust RFC 4648 Base64 encoder with standard `=` padding.
pub(crate) fn base64_encode(bytes: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let b0 = chunk[0] as u32;
        let b1 = if chunk.len() > 1 { chunk[1] as u32 } else { 0 };
        let b2 = if chunk.len() > 2 { chunk[2] as u32 } else { 0 };
        let triple = (b0 << 16) | (b1 << 8) | b2;
        out.push(TABLE[((triple >> 18) & 0x3F) as usize] as char);
        out.push(TABLE[((triple >> 12) & 0x3F) as usize] as char);
        out.push(if chunk.len() > 1 {
            TABLE[((triple >> 6) & 0x3F) as usize] as char
        } else {
            '='
        });
        out.push(if chunk.len() > 2 {
            TABLE[(triple & 0x3F) as usize] as char
        } else {
            '='
        });
    }
    out
}

fn format_hex_dump(bytes: &[u8]) -> String {
    let slice = &bytes[..bytes.len().min(HEX_DUMP_BYTES)];
    let mut lines = Vec::with_capacity(slice.len().div_ceil(16));
    for (row_idx, row) in slice.chunks(16).enumerate() {
        let mut hex_part = String::with_capacity(16 * 3);
        let mut ascii_part = String::with_capacity(16);
        for i in 0..16 {
            if i < row.len() {
                let b = row[i];
                hex_part.push_str(&format!("{b:02x} "));
                ascii_part.push(if (0x20..=0x7E).contains(&b) {
                    b as char
                } else {
                    '.'
                });
            } else {
                hex_part.push_str("   ");
            }
        }
        lines.push(format!("{:08x}: {hex_part} |{ascii_part}|", row_idx * 16));
    }
    lines.join("\n")
}

fn extract_readable_text(bytes: &[u8], max_chars: usize) -> String {
    let mut out = String::new();
    for &b in bytes.iter().take(max_chars * 2) {
        if out.len() >= max_chars {
            break;
        }
        if b == b'\n' || b == b'\r' || b == b'\t' || (0x20..=0x7E).contains(&b) {
            out.push(b as char);
        }
    }
    out
}

fn looks_like_text(bytes: &[u8]) -> bool {
    let sample = &bytes[..bytes.len().min(1024)];
    if sample.is_empty() {
        return false;
    }
    let printable = sample
        .iter()
        .filter(|&&b| b == b'\n' || b == b'\r' || b == b'\t' || (0x20..=0x7E).contains(&b))
        .count();
    printable * 10 >= sample.len() * 8
}

/// Reads up to 2 MiB of a carved `RecoverableFile` from `block_dev` and builds an in-memory preview.
pub fn preview_block_file<D: BlockDevice>(
    block_dev: &mut D,
    item: &RecoverableFile,
) -> Result<FilePreview, String> {
    if item.size_bytes == 0 {
        return Err(format!("Cannot preview zero-byte item '{}'", item.id));
    }
    let mut data = Vec::new();
    read_item(
        block_dev,
        item,
        MAX_PREVIEW_BYTES,
        &mut SalvageReader::default(),
        |part| {
            data.extend_from_slice(part);
            Ok(())
        },
    )?;
    let data = data.as_slice();
    let truncated = item.size_bytes > data.len() as u64;
    let hex_dump = format_hex_dump(data);

    let ft = item.file_type.trim().to_ascii_lowercase();
    let image_mime = match ft.as_str() {
        "jpeg" | "jpg" => Some("image/jpeg"),
        "png" => Some("image/png"),
        "gif" => Some("image/gif"),
        "webp" => Some("image/webp"),
        "bmp" => Some("image/bmp"),
        _ => None,
    };

    if let Some(mime) = image_mime {
        return Ok(FilePreview {
            preview_kind: "image".to_string(),
            mime_type: mime.to_string(),
            data_base64: Some(base64_encode(data)),
            text_content: None,
            hex_dump,
            truncated,
        });
    }

    if ft == "pdf" {
        return Ok(FilePreview {
            preview_kind: "text".to_string(),
            mime_type: "application/pdf".to_string(),
            data_base64: None,
            text_content: Some(extract_readable_text(data, 4096)),
            hex_dump,
            truncated,
        });
    }

    if looks_like_text(data) {
        return Ok(FilePreview {
            preview_kind: "text".to_string(),
            mime_type: "text/plain".to_string(),
            data_base64: None,
            text_content: Some(String::from_utf8_lossy(&data[..data.len().min(8192)]).into_owned()),
            hex_dump,
            truncated,
        });
    }

    Ok(FilePreview {
        preview_kind: "hex".to_string(),
        mime_type: "application/octet-stream".to_string(),
        data_base64: None,
        text_content: None,
        hex_dump,
        truncated,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::storage::verify::device::{FaultMode, SimBlockDevice};

    fn test_device(size: u64) -> StorageDevice {
        StorageDevice {
            id: r"\\.\PhysicalDrive2".into(),
            name: "Wizard Test Disk".into(),
            bus_type: "USB".into(),
            reported_bytes: size,
            logical_sector_size: 512,
            removable: true,
            is_system_disk: false,
            mount_points: vec![],
            stable_id: None,
        }
    }

    fn write_bytes_at_sector(dev: &mut SimBlockDevice, offset: u64, payload: &[u8]) {
        let sec = u64::from(dev.sector_size());
        let aligned_len = payload.len().div_ceil(sec as usize) * (sec as usize);
        let mut buf = AlignedBuf::new(aligned_len, sec as usize).unwrap();
        buf.as_mut_slice()[..payload.len()].copy_from_slice(payload);
        dev.write_at(offset, buf.as_slice()).unwrap();
    }

    fn temp_dir(name: &str) -> PathBuf {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        std::env::temp_dir().join(format!(
            "sdt_wizard_test_{name}_{}_{nanos}",
            std::process::id()
        ))
    }

    #[test]
    fn parses_windows_recycle_i_v1_and_v2_and_linux_trashinfo() {
        // 2024-01-15T10:20:30Z -> unix 1705314030 -> filetime (1705314030 + 11644473600) * 10_000_000
        let filetime: u64 = (1_705_314_030 + WINDOWS_TO_UNIX_EPOCH_SECS) * 10_000_000;

        // v1 format: header(8)=1, size(8), filetime(8), UTF-16LE path
        let mut v1 = Vec::new();
        v1.extend_from_slice(&1u64.to_le_bytes());
        v1.extend_from_slice(&4096u64.to_le_bytes());
        v1.extend_from_slice(&filetime.to_le_bytes());
        for unit in "C:\\Users\\Alice\\report.pdf".encode_utf16() {
            v1.extend_from_slice(&unit.to_le_bytes());
        }
        v1.extend_from_slice(&0u16.to_le_bytes());

        let (p1, s1, ts1) = parse_windows_recycle_i_file(&v1).unwrap();
        assert_eq!(p1, r"C:\Users\Alice\report.pdf");
        assert_eq!(s1, 4096);
        assert_eq!(ts1.as_deref(), Some("2024-01-15T10:20:30Z"));

        // v2 format: header(8)=2, size(8), filetime(8), char_count(4), UTF-16LE path
        let path_v2 = r"D:\Photos\holiday.jpg";
        let units_v2: Vec<u16> = path_v2.encode_utf16().chain(std::iter::once(0)).collect();
        let mut v2 = Vec::new();
        v2.extend_from_slice(&2u64.to_le_bytes());
        v2.extend_from_slice(&98765u64.to_le_bytes());
        v2.extend_from_slice(&filetime.to_le_bytes());
        v2.extend_from_slice(&(units_v2.len() as u32).to_le_bytes());
        for u in units_v2 {
            v2.extend_from_slice(&u.to_le_bytes());
        }

        let (p2, s2, ts2) = parse_windows_recycle_i_file(&v2).unwrap();
        assert_eq!(p2, path_v2);
        assert_eq!(s2, 98765);
        assert_eq!(ts2.as_deref(), Some("2024-01-15T10:20:30Z"));

        // Invalid version rejected
        let mut bad = v2.clone();
        bad[0] = 9;
        assert!(parse_windows_recycle_i_file(&bad).is_none());

        // Linux .trashinfo
        let info = "[Trash Info]\nPath=/home/user/My%20Docs/notes%252024.txt\nDeletionDate=2024-03-01T08:00:00\n";
        let (lp, lts) = parse_linux_trashinfo(info).unwrap();
        assert_eq!(lp, "/home/user/My Docs/notes%2024.txt");
        assert_eq!(lts.as_deref(), Some("2024-03-01T08:00:00"));
    }

    #[test]
    fn scans_and_restores_recycle_bin_safely_without_path_traversal() {
        let root = temp_dir("recycle_scan_restore");
        let sid_dir = root.join("$Recycle.Bin").join("S-1-5-21-1000");
        let out_dir = root.join("restored");
        create_dir_all(&sid_dir).unwrap();

        let payload = b"important recovered document bytes";
        let mut i_bytes = Vec::new();
        i_bytes.extend_from_slice(&2u64.to_le_bytes());
        i_bytes.extend_from_slice(&(payload.len() as u64).to_le_bytes());
        i_bytes.extend_from_slice(
            &((1_700_000_000 + WINDOWS_TO_UNIX_EPOCH_SECS) * 10_000_000).to_le_bytes(),
        );
        let orig = r"C:\Work\..\..\evil\budget.txt";
        let units: Vec<u16> = orig.encode_utf16().chain(std::iter::once(0)).collect();
        i_bytes.extend_from_slice(&(units.len() as u32).to_le_bytes());
        for u in units {
            i_bytes.extend_from_slice(&u.to_le_bytes());
        }

        fs::write(sid_dir.join("$IABCD01.txt"), &i_bytes).unwrap();
        fs::write(sid_dir.join("$RABCD01.txt"), payload).unwrap();

        let items = scan_recycle_bin(Some(&root.to_string_lossy())).unwrap();
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].file_name, "budget.txt");
        assert_eq!(items[0].size_bytes, payload.len() as u64);

        // Even if caller supplies traversal in file_name, restore must sanitize to basename inside out_dir.
        let mut tampered = items[0].clone();
        tampered.file_name = "../../outside_escape.txt".to_string();
        let report = restore_recycle_bin_items(&[tampered], &out_dir).unwrap();
        assert_eq!(report.recovered_count, 1);
        assert_eq!(report.total_bytes_recovered, payload.len() as u64);
        let saved = PathBuf::from(&report.saved_paths[0]);
        assert_eq!(saved.parent().unwrap(), out_dir.as_path());
        assert_eq!(
            saved.file_name().unwrap().to_str().unwrap(),
            "outside_escape.txt"
        );
        assert_eq!(fs::read(&saved).unwrap(), payload);

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn restore_never_overwrites_or_merges_existing_entries() {
        let root = temp_dir("recycle_no_overwrite");
        let out_dir = root.join("restored");
        let src_dir = root.join("src_dir");
        let src_file = root.join("src_file");
        create_dir_all(src_dir.join("inner")).unwrap();
        create_dir_all(out_dir.join("photos")).unwrap();
        fs::write(src_dir.join("inner").join("a.txt"), b"new-a").unwrap();
        fs::write(&src_file, b"new-doc").unwrap();
        fs::write(out_dir.join("doc.txt"), b"old-doc").unwrap();
        fs::write(out_dir.join("photos").join("old.txt"), b"old-photo").unwrap();

        let item = |name: &str, path: &Path, is_directory: bool| RecycleBinItem {
            id: "bin-0001".into(),
            file_name: name.into(),
            original_path: name.into(),
            deleted_timestamp: None,
            size_bytes: 0,
            data_path: path.to_string_lossy().into_owned(),
            is_directory,
        };
        let items = [
            item("doc.txt", &src_file, false),
            item("photos", &src_dir, true),
            // A directory clashing with an existing file must also pick a new name.
            item("doc.txt", &src_dir, true),
        ];
        let report = restore_recycle_bin_items(&items, &out_dir).unwrap();

        assert_eq!(fs::read(out_dir.join("doc.txt")).unwrap(), b"old-doc");
        assert_eq!(
            fs::read(out_dir.join("photos").join("old.txt")).unwrap(),
            b"old-photo"
        );
        assert!(!out_dir.join("photos").join("inner").exists());
        assert_eq!(fs::read(&report.saved_paths[0]).unwrap(), b"new-doc");
        for saved in &report.saved_paths[1..] {
            let restored = Path::new(saved).join("inner").join("a.txt");
            assert_eq!(fs::read(restored).unwrap(), b"new-a");
        }
        assert_ne!(report.saved_paths[0], report.saved_paths[2]);

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn scans_lost_partitions_ntfs_fat32_exfat_and_ext4() {
        let size = 2 * 1024 * 1024u64;
        let device = test_device(size);
        let mut sim = SimBlockDevice::new(size, 512, FaultMode::Healthy);

        // NTFS at offset 4096
        let mut ntfs = [0u8; 512];
        ntfs[3..11].copy_from_slice(b"NTFS    ");
        ntfs[11..13].copy_from_slice(&512u16.to_le_bytes());
        ntfs[40..48].copy_from_slice(&2048u64.to_le_bytes());
        ntfs[510..512].copy_from_slice(&[0x55, 0xAA]);
        write_bytes_at_sector(&mut sim, 4096, &ntfs);

        // FAT32 at offset 32768
        let mut fat32 = [0u8; 512];
        fat32[11..13].copy_from_slice(&512u16.to_le_bytes());
        fat32[32..36].copy_from_slice(&4096u32.to_le_bytes());
        fat32[71..82].copy_from_slice(b"USB_DATA   ");
        fat32[82..90].copy_from_slice(b"FAT32   ");
        fat32[510..512].copy_from_slice(&[0x55, 0xAA]);
        write_bytes_at_sector(&mut sim, 32768, &fat32);

        // exFAT at offset 65536
        let mut exfat = [0u8; 512];
        exfat[3..11].copy_from_slice(b"EXFAT   ");
        exfat[72..80].copy_from_slice(&8192u64.to_le_bytes());
        exfat[108] = 9; // 512 bytes/sector
        exfat[510..512].copy_from_slice(&[0x55, 0xAA]);
        write_bytes_at_sector(&mut sim, 65536, &exfat);

        // ext4 straddling the 1 MiB chunk boundary! (starts at 1 MiB - 512, superblock magic at +1080)
        let ext4_offset = 1024 * 1024 - 512;
        let mut ext4 = vec![0u8; 2048];
        ext4[1028..1032].copy_from_slice(&1024u32.to_le_bytes()); // s_blocks_count_lo
        ext4[1048..1052].copy_from_slice(&2u32.to_le_bytes()); // 4 KiB blocks
        ext4[1080] = 0x53;
        ext4[1081] = 0xEF;
        ext4[1144..1152].copy_from_slice(b"LINUXVOL");
        write_bytes_at_sector(&mut sim, ext4_offset, &ext4);
        sim.sync_all().unwrap();

        let cancel = AtomicBool::new(false);
        let mut events = Vec::new();
        let found =
            scan_lost_partitions_block_device(&device, &mut sim, &cancel, |e| events.push(e))
                .unwrap();

        assert_eq!(found.len(), 4);
        assert!(events.iter().any(|e| e.phase == RecoveryPhase::Complete));

        assert_eq!(found[0].filesystem, "ntfs");
        assert_eq!(found[0].offset_bytes, 4096);
        assert_eq!(found[0].estimated_size_bytes, 2048 * 512);

        assert_eq!(found[1].filesystem, "fat32");
        assert_eq!(found[1].offset_bytes, 32768);
        assert_eq!(found[1].label.as_deref(), Some("USB_DATA"));
        assert_eq!(found[1].estimated_size_bytes, 4096 * 512);

        assert_eq!(found[2].filesystem, "exfat");
        assert_eq!(found[2].offset_bytes, 65536);
        assert_eq!(found[2].estimated_size_bytes, 8192 * 512);

        assert_eq!(found[3].filesystem, "ext4");
        assert_eq!(found[3].offset_bytes, ext4_offset);
        assert_eq!(found[3].start_lba, ext4_offset / 512);
        assert_eq!(found[3].label.as_deref(), Some("LINUXVOL"));
        assert_eq!(found[3].estimated_size_bytes, 1024 * 4096);
    }

    #[test]
    fn previews_carved_image_with_base64_and_hex_dump() {
        let size = 64 * 1024u64;
        let mut sim = SimBlockDevice::new(size, 512, FaultMode::Healthy);
        let png_bytes = vec![
            0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A, 0x00, 0x00, 0x00, 0x0D, 0x49, 0x48,
            0x44, 0x52, 0x49, 0x45, 0x4E, 0x44, 0xAE, 0x42, 0x60, 0x82,
        ];
        write_bytes_at_sector(&mut sim, 4096, &png_bytes);
        sim.sync_all().unwrap();

        let item = RecoverableFile {
            id: "rec-0001".into(),
            file_type: "png".into(),
            category: "photo".into(),
            extension: "png".into(),
            offset_bytes: 4096,
            size_bytes: png_bytes.len() as u64,
            confidence: "high".into(),
            ..Default::default()
        };

        let preview = preview_block_file(&mut sim, &item).unwrap();
        assert_eq!(preview.preview_kind, "image");
        assert_eq!(preview.mime_type, "image/png");
        assert!(!preview.truncated);
        assert_eq!(preview.data_base64, Some(base64_encode(&png_bytes)));
        assert!(preview.hex_dump.contains("89 50 4e 47"));
        assert!(preview.hex_dump.contains("PNG"));
    }

    #[test]
    fn wizard_types_serialize_in_camel_case() {
        let bin = RecycleBinItem {
            id: "bin-0001".into(),
            original_path: r"C:\test.txt".into(),
            file_name: "test.txt".into(),
            deleted_timestamp: Some("2024-01-01T00:00:00Z".into()),
            size_bytes: 128,
            data_path: r"C:\$Recycle.Bin\S-1-5-21\$R1.txt".into(),
            is_directory: false,
        };
        let bin_json = serde_json::to_value(&bin).unwrap();
        let bin_obj = bin_json.as_object().unwrap();
        assert!(bin_obj.contains_key("originalPath"));
        assert!(bin_obj.contains_key("fileName"));
        assert!(bin_obj.contains_key("deletedTimestamp"));
        assert!(bin_obj.contains_key("sizeBytes"));
        assert!(bin_obj.contains_key("dataPath"));
        assert!(bin_obj.contains_key("isDirectory"));

        let part = LostPartitionCandidate {
            offset_bytes: 1048576,
            start_lba: 2048,
            filesystem: "ntfs".into(),
            label: Some("Data".into()),
            estimated_size_bytes: 10_000_000,
            signature: "NTFS".into(),
        };
        let part_json = serde_json::to_value(&part).unwrap();
        let part_obj = part_json.as_object().unwrap();
        assert!(part_obj.contains_key("offsetBytes"));
        assert!(part_obj.contains_key("startLba"));
        assert!(part_obj.contains_key("estimatedSizeBytes"));

        let prev = FilePreview {
            preview_kind: "image".into(),
            mime_type: "image/png".into(),
            data_base64: Some("AAAA".into()),
            text_content: None,
            hex_dump: "00000000: 00".into(),
            truncated: false,
        };
        let prev_json = serde_json::to_value(&prev).unwrap();
        let prev_obj = prev_json.as_object().unwrap();
        assert!(prev_obj.contains_key("previewKind"));
        assert!(prev_obj.contains_key("mimeType"));
        assert!(prev_obj.contains_key("dataBase64"));
        assert!(prev_obj.contains_key("textContent"));
        assert!(prev_obj.contains_key("hexDump"));
    }
}
