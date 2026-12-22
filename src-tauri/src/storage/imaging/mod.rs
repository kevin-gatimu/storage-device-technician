//! Streaming raw disk image backup and verified restore engine.

pub mod files;
pub mod sha256;

use std::fs::File;
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Instant;

use serde::{Deserialize, Serialize};

use crate::storage::recovery::salvage::SalvageReader;

use crate::storage::{
    StorageDevice, assert_destructive_allowed, format_bytes, verify::BlockDevice,
    verify::device::AlignedBuf,
};

use self::sha256::Sha256;

/// Streaming I/O chunk size (1 MiB) for backup and restore transfers.
const IMAGE_CHUNK_BYTES: usize = 1024 * 1024;

/// Lifecycle phase emitted in `ImageProgressEvent`.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub enum ImagePhase {
    Reading,
    Writing,
    Verifying,
    Complete,
    Cancelled,
}

/// Direction of an imaging operation.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub enum ImageMode {
    Backup,
    Restore,
}

/// Streaming progress update forwarded to the UI via Tauri `Channel`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct ImageProgressEvent {
    pub phase: ImagePhase,
    pub percent: f64,
    pub processed_bytes: u64,
    pub total_bytes: u64,
    pub throughput_mb_per_sec: f64,
}

/// Final summary returned when a backup or restore finishes or is cancelled.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct ImageReport {
    pub device_id: String,
    pub mode: ImageMode,
    pub image_path: String,
    pub bytes_transferred: u64,
    pub sha256: String,
    pub checksum_verified: bool,
    pub elapsed_ms: u64,
    pub cancelled: bool,
    /// Bytes on bad sectors, which are zeros in the image.
    pub unreadable_bytes: u64,
    pub summary: String,
}

/// Returns `true` if `path` resides on any of the device's mounted paths or drive roots.
///
/// Prevents backup or soft-clean metadata files from writing onto the same device being imaged or wiped.
pub(crate) fn path_is_on_device_mounts(path: &str, mount_points: &[String]) -> bool {
    let trimmed = path.trim();
    if trimmed.is_empty() || mount_points.is_empty() {
        return false;
    }

    #[cfg(target_os = "windows")]
    {
        let resolved = resolve_windows_candidate(trimmed);
        let norm_path = normalize_windows_path(&resolved);
        for mp in mount_points {
            let norm_mp = normalize_windows_path(mp);
            if norm_mp.is_empty() {
                continue;
            }
            // Drive root like "e:" matches "e:", "e:\...", and drive-relative "e:foo".
            if norm_mp.len() == 2 && norm_mp.as_bytes()[1] == b':' {
                if norm_path.starts_with(&norm_mp) {
                    return true;
                }
            } else if norm_path == norm_mp
                || norm_path
                    .strip_prefix(&norm_mp)
                    .is_some_and(|rest| rest.starts_with('\\'))
            {
                return true;
            }
        }
        false
    }

    #[cfg(not(target_os = "windows"))]
    {
        let resolved = if trimmed.starts_with('/') {
            trimmed.to_string()
        } else if let Ok(cwd) = std::env::current_dir() {
            cwd.join(trimmed).to_string_lossy().into_owned()
        } else {
            trimmed.to_string()
        };
        let norm_path = normalize_posix_path(&resolved);
        for mp in mount_points {
            let norm_mp = normalize_posix_path(mp.trim());
            if norm_mp.is_empty() {
                continue;
            }
            if norm_mp == "/" {
                if norm_path.starts_with('/') {
                    return true;
                }
            } else if norm_path == norm_mp
                || norm_path
                    .strip_prefix(&norm_mp)
                    .is_some_and(|rest| rest.starts_with('/'))
            {
                return true;
            }
        }
        false
    }
}

#[cfg(target_os = "windows")]
fn resolve_windows_candidate(raw: &str) -> String {
    let bytes = raw.as_bytes();
    let has_drive = bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':';
    let is_rooted = has_drive || raw.starts_with("\\\\") || raw.starts_with('/');
    if is_rooted {
        raw.to_string()
    } else if let Ok(cwd) = std::env::current_dir() {
        cwd.join(raw).to_string_lossy().into_owned()
    } else {
        raw.to_string()
    }
}

#[cfg(target_os = "windows")]
fn normalize_windows_path(raw: &str) -> String {
    let mut s = raw.trim().replace('/', "\\");
    if let Some(stripped) = s.strip_prefix(r"\\?\") {
        s = stripped.to_string();
    }
    let lower = s.to_ascii_lowercase();
    let trimmed = lower.trim_end_matches('\\');
    trimmed.to_string()
}

#[cfg(not(target_os = "windows"))]
fn normalize_posix_path(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut prev_slash = false;
    for ch in raw.chars() {
        if ch == '/' {
            if !prev_slash {
                out.push('/');
            }
            prev_slash = true;
        } else {
            out.push(ch);
            prev_slash = false;
        }
    }
    if out.len() > 1 {
        while out.ends_with('/') {
            out.pop();
        }
    }
    out
}

fn validate_block_geometry<D: BlockDevice>(
    device: &StorageDevice,
    block_dev: &D,
) -> Result<(u64, u64), String> {
    let sector_size = u64::from(block_dev.sector_size());
    if sector_size < 512 || !sector_size.is_power_of_two() {
        return Err(format!(
            "Unsupported logical sector size {sector_size} on '{}'",
            device.id
        ));
    }
    let addressable_bytes = (block_dev.size_bytes() / sector_size) * sector_size;
    if addressable_bytes == 0 {
        return Err(format!(
            "Device '{}' size ({} bytes) is smaller than one sector ({sector_size} bytes)",
            device.id,
            block_dev.size_bytes()
        ));
    }
    Ok((sector_size, addressable_bytes))
}

fn select_chunk_bytes(total_bytes: u64, sector_size: u64) -> usize {
    let sec_usize = sector_size as usize;
    let aligned_target = (IMAGE_CHUNK_BYTES / sec_usize).max(1) * sec_usize;
    let capped = (aligned_target as u64).min(total_bytes) as usize;
    (capped / sec_usize).max(1) * sec_usize
}

fn throughput_mb_per_sec(bytes: u64, elapsed: std::time::Duration) -> f64 {
    let secs = elapsed.as_secs_f64();
    if secs <= 1e-6 || bytes == 0 {
        0.0
    } else {
        (bytes as f64 / (1024.0 * 1024.0)) / secs
    }
}

/// Streams a raw sector-aligned disk image from `block_dev` to `output_path` while computing SHA-256.
///
/// Refuses to write if `output_path` resides on any mount point belonging to `device`.
pub fn run_backup<D: BlockDevice, F: FnMut(ImageProgressEvent)>(
    device: &StorageDevice,
    block_dev: &mut D,
    output_path: &Path,
    verify_checksum: bool,
    cancel: &AtomicBool,
    mut on_progress: F,
) -> Result<ImageReport, String> {
    let path_str = output_path.to_string_lossy().into_owned();
    if path_str.trim().is_empty() {
        return Err("Backup output path cannot be empty".to_string());
    }
    if path_is_on_device_mounts(&path_str, &device.mount_points) {
        return Err(format!(
            "Refusing backup: output path '{}' is located on source device '{}'",
            output_path.display(),
            device.id
        ));
    }

    let (sector_size, total_bytes) = validate_block_geometry(device, block_dev)?;
    let started = Instant::now();

    if cancel.load(Ordering::SeqCst) {
        on_progress(ImageProgressEvent {
            phase: ImagePhase::Cancelled,
            percent: 0.0,
            processed_bytes: 0,
            total_bytes,
            throughput_mb_per_sec: 0.0,
        });
        return Ok(ImageReport {
            device_id: device.id.clone(),
            mode: ImageMode::Backup,
            image_path: path_str,
            bytes_transferred: 0,
            sha256: String::new(),
            checksum_verified: false,
            elapsed_ms: started.elapsed().as_millis() as u64,
            cancelled: true,
            unreadable_bytes: 0,
            summary: format!(
                "Backup cancelled for '{}' before writing any bytes",
                device.id
            ),
        });
    }

    let chunk_bytes = select_chunk_bytes(total_bytes, sector_size);
    let mut buf = AlignedBuf::new(chunk_bytes, sector_size as usize)?;
    let mut out_file = File::create(output_path).map_err(|err| {
        format!(
            "Failed to create image file '{}': {err}",
            output_path.display()
        )
    })?;

    let mut hasher = Sha256::new();
    let mut salvage = SalvageReader::default();
    let mut offset: u64 = 0;
    let read_weight = if verify_checksum { 50.0 } else { 100.0 };

    while offset < total_bytes {
        if cancel.load(Ordering::SeqCst) {
            on_progress(ImageProgressEvent {
                phase: ImagePhase::Cancelled,
                percent: (offset as f64 / total_bytes as f64) * read_weight,
                processed_bytes: offset,
                total_bytes,
                throughput_mb_per_sec: throughput_mb_per_sec(offset, started.elapsed()),
            });
            return Ok(ImageReport {
                device_id: device.id.clone(),
                mode: ImageMode::Backup,
                image_path: path_str,
                bytes_transferred: offset,
                sha256: String::new(),
                checksum_verified: false,
                elapsed_ms: started.elapsed().as_millis() as u64,
                cancelled: true,
                unreadable_bytes: salvage.unreadable_bytes,
                summary: format!(
                    "Backup cancelled for '{}' after {} of {}",
                    device.id,
                    format_bytes(offset),
                    format_bytes(total_bytes)
                ),
            });
        }

        let len = (chunk_bytes as u64).min(total_bytes - offset) as usize;
        salvage.read(block_dev, offset, &mut buf.as_mut_slice()[..len])?;
        out_file
            .write_all(&buf.as_slice()[..len])
            .map_err(|err| format!("Failed writing image '{}': {err}", output_path.display()))?;
        hasher.update(&buf.as_slice()[..len]);
        offset += len as u64;

        on_progress(ImageProgressEvent {
            phase: ImagePhase::Reading,
            percent: (offset as f64 / total_bytes as f64) * read_weight,
            processed_bytes: offset,
            total_bytes,
            throughput_mb_per_sec: throughput_mb_per_sec(offset, started.elapsed()),
        });
    }

    out_file.sync_all().map_err(|err| {
        format!(
            "Failed syncing image file '{}': {err}",
            output_path.display()
        )
    })?;
    drop(out_file);

    let sha256_hex = hasher.finalize_hex();

    if verify_checksum {
        let mut verify_file = File::open(output_path).map_err(|err| {
            format!(
                "Failed reopening image '{}' for verification: {err}",
                output_path.display()
            )
        })?;
        let actual_len = verify_file
            .metadata()
            .map_err(|err| {
                format!(
                    "Failed reading metadata of '{}': {err}",
                    output_path.display()
                )
            })?
            .len();
        if actual_len != total_bytes {
            return Err(format!(
                "Backup verification failed: expected {total_bytes} bytes in '{}', found {actual_len}",
                output_path.display()
            ));
        }

        let mut verify_hasher = Sha256::new();
        let mut verified: u64 = 0;
        let verify_started = Instant::now();

        while verified < total_bytes {
            if cancel.load(Ordering::SeqCst) {
                on_progress(ImageProgressEvent {
                    phase: ImagePhase::Cancelled,
                    percent: 50.0 + (verified as f64 / total_bytes as f64) * 50.0,
                    processed_bytes: verified,
                    total_bytes,
                    throughput_mb_per_sec: throughput_mb_per_sec(
                        verified,
                        verify_started.elapsed(),
                    ),
                });
                return Ok(ImageReport {
                    device_id: device.id.clone(),
                    mode: ImageMode::Backup,
                    image_path: path_str,
                    bytes_transferred: total_bytes,
                    sha256: sha256_hex,
                    checksum_verified: false,
                    elapsed_ms: started.elapsed().as_millis() as u64,
                    cancelled: true,
                    unreadable_bytes: salvage.unreadable_bytes,
                    summary: format!("Backup verification cancelled for '{}'", device.id),
                });
            }

            let to_read = (chunk_bytes as u64).min(total_bytes - verified) as usize;
            verify_file
                .read_exact(&mut buf.as_mut_slice()[..to_read])
                .map_err(|err| {
                    format!(
                        "Failed reading '{}' during checksum verification: {err}",
                        output_path.display()
                    )
                })?;
            verify_hasher.update(&buf.as_slice()[..to_read]);
            verified += to_read as u64;

            on_progress(ImageProgressEvent {
                phase: ImagePhase::Verifying,
                percent: 50.0 + (verified as f64 / total_bytes as f64) * 50.0,
                processed_bytes: verified,
                total_bytes,
                throughput_mb_per_sec: throughput_mb_per_sec(verified, verify_started.elapsed()),
            });
        }

        let actual_sha = verify_hasher.finalize_hex();
        if actual_sha != sha256_hex {
            return Err(format!(
                "Backup checksum verification failed for '{}': expected {sha256_hex}, got {actual_sha}",
                output_path.display()
            ));
        }
    }

    let elapsed = started.elapsed();
    on_progress(ImageProgressEvent {
        phase: ImagePhase::Complete,
        percent: 100.0,
        processed_bytes: total_bytes,
        total_bytes,
        throughput_mb_per_sec: throughput_mb_per_sec(total_bytes, elapsed),
    });

    Ok(ImageReport {
        device_id: device.id.clone(),
        mode: ImageMode::Backup,
        image_path: path_str,
        bytes_transferred: total_bytes,
        sha256: sha256_hex,
        checksum_verified: verify_checksum,
        elapsed_ms: elapsed.as_millis() as u64,
        cancelled: false,
        unreadable_bytes: salvage.unreadable_bytes,
        summary: if salvage.unreadable_bytes > 0 {
            format!(
                "Backed up '{}', but {} bytes were on bad sectors and are zeros in the image",
                device.id, salvage.unreadable_bytes
            )
        } else {
            format!(
                "Backed up {} from '{}' (checksum verified: {verify_checksum})",
                format_bytes(total_bytes),
                device.id
            )
        },
    })
}

/// Restores a raw image file at `input_path` onto a non-system `block_dev`.
///
/// Always calls `assert_destructive_allowed` first and verifies `expected_sha256` before any writes.
pub fn run_restore<D: BlockDevice, F: FnMut(ImageProgressEvent)>(
    device: &StorageDevice,
    block_dev: &mut D,
    input_path: &Path,
    expected_sha256: Option<&str>,
    cancel: &AtomicBool,
    mut on_progress: F,
) -> Result<ImageReport, String> {
    assert_destructive_allowed(device)?;

    let path_str = input_path.to_string_lossy().into_owned();
    let (sector_size, addressable_bytes) = validate_block_geometry(device, block_dev)?;
    let sec_usize = sector_size as usize;

    let mut in_file = File::open(input_path).map_err(|err| {
        format!(
            "Failed to open image file '{}': {err}",
            input_path.display()
        )
    })?;
    let file_len = in_file
        .metadata()
        .map_err(|err| {
            format!(
                "Failed reading image metadata '{}': {err}",
                input_path.display()
            )
        })?
        .len();

    if file_len == 0 {
        return Err(format!(
            "Image file '{}' is empty (0 bytes)",
            input_path.display()
        ));
    }
    if file_len > block_dev.size_bytes() {
        return Err(format!(
            "Image file '{}' ({file_len} bytes) exceeds target device '{}' capacity ({} bytes)",
            input_path.display(),
            device.id,
            block_dev.size_bytes()
        ));
    }

    let padded_total = file_len.div_ceil(sector_size) * sector_size;
    if padded_total > addressable_bytes {
        return Err(format!(
            "Image file '{}' padded size ({padded_total} bytes) exceeds addressable sector capacity ({addressable_bytes} bytes) on '{}'",
            input_path.display(),
            device.id
        ));
    }

    let started = Instant::now();
    if cancel.load(Ordering::SeqCst) {
        on_progress(ImageProgressEvent {
            phase: ImagePhase::Cancelled,
            percent: 0.0,
            processed_bytes: 0,
            total_bytes: file_len,
            throughput_mb_per_sec: 0.0,
        });
        return Ok(ImageReport {
            device_id: device.id.clone(),
            mode: ImageMode::Restore,
            image_path: path_str,
            bytes_transferred: 0,
            sha256: String::new(),
            checksum_verified: false,
            elapsed_ms: started.elapsed().as_millis() as u64,
            cancelled: true,
            unreadable_bytes: 0,
            summary: format!(
                "Restore cancelled for '{}' before writing any bytes",
                device.id
            ),
        });
    }

    let expected_norm = expected_sha256
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_ascii_lowercase);

    let chunk_bytes = select_chunk_bytes(padded_total, sector_size);
    let mut buf = AlignedBuf::new(chunk_bytes, sec_usize)?;

    let checksum_verified = if let Some(expected_hex) = &expected_norm {
        let mut pre_hasher = Sha256::new();
        let mut hashed: u64 = 0;
        let verify_started = Instant::now();

        while hashed < file_len {
            if cancel.load(Ordering::SeqCst) {
                on_progress(ImageProgressEvent {
                    phase: ImagePhase::Cancelled,
                    percent: (hashed as f64 / file_len as f64) * 50.0,
                    processed_bytes: hashed,
                    total_bytes: file_len,
                    throughput_mb_per_sec: throughput_mb_per_sec(hashed, verify_started.elapsed()),
                });
                return Ok(ImageReport {
                    device_id: device.id.clone(),
                    mode: ImageMode::Restore,
                    image_path: path_str,
                    bytes_transferred: 0,
                    sha256: String::new(),
                    checksum_verified: false,
                    elapsed_ms: started.elapsed().as_millis() as u64,
                    cancelled: true,
                    unreadable_bytes: 0,
                    summary: format!(
                        "Restore cancelled for '{}' during pre-write checksum verification",
                        device.id
                    ),
                });
            }

            let to_read = (chunk_bytes as u64).min(file_len - hashed) as usize;
            in_file
                .read_exact(&mut buf.as_mut_slice()[..to_read])
                .map_err(|err| {
                    format!(
                        "Failed reading '{}' during checksum verification: {err}",
                        input_path.display()
                    )
                })?;
            pre_hasher.update(&buf.as_slice()[..to_read]);
            hashed += to_read as u64;

            on_progress(ImageProgressEvent {
                phase: ImagePhase::Verifying,
                percent: (hashed as f64 / file_len as f64) * 50.0,
                processed_bytes: hashed,
                total_bytes: file_len,
                throughput_mb_per_sec: throughput_mb_per_sec(hashed, verify_started.elapsed()),
            });
        }

        let actual_hex = pre_hasher.finalize_hex();
        if &actual_hex != expected_hex {
            return Err(format!(
                "Refusing restore: SHA-256 mismatch for '{}' (expected {expected_hex}, got {actual_hex})",
                input_path.display()
            ));
        }

        in_file
            .seek(SeekFrom::Start(0))
            .map_err(|err| format!("Failed rewinding '{}': {err}", input_path.display()))?;
        true
    } else {
        false
    };

    let mut write_hasher = Sha256::new();
    let mut offset: u64 = 0;
    let write_base_pct = if checksum_verified { 50.0 } else { 0.0 };
    let write_span_pct = if checksum_verified { 50.0 } else { 100.0 };
    let write_started = Instant::now();

    while offset < file_len {
        if cancel.load(Ordering::SeqCst) {
            on_progress(ImageProgressEvent {
                phase: ImagePhase::Cancelled,
                percent: write_base_pct + (offset as f64 / file_len as f64) * write_span_pct,
                processed_bytes: offset,
                total_bytes: file_len,
                throughput_mb_per_sec: throughput_mb_per_sec(offset, write_started.elapsed()),
            });
            return Ok(ImageReport {
                device_id: device.id.clone(),
                mode: ImageMode::Restore,
                image_path: path_str,
                bytes_transferred: offset,
                sha256: String::new(),
                checksum_verified,
                elapsed_ms: started.elapsed().as_millis() as u64,
                cancelled: true,
                unreadable_bytes: 0,
                summary: format!(
                    "Restore cancelled for '{}' after {offset}/{file_len} bytes",
                    device.id
                ),
            });
        }

        let raw_len = (chunk_bytes as u64).min(file_len - offset) as usize;
        in_file
            .read_exact(&mut buf.as_mut_slice()[..raw_len])
            .map_err(|err| format!("Failed reading image '{}': {err}", input_path.display()))?;
        write_hasher.update(&buf.as_slice()[..raw_len]);

        // Zero-pad any final partial sector so direct/sector-aligned writes stay valid.
        let aligned_len = raw_len.div_ceil(sec_usize) * sec_usize;
        if aligned_len > raw_len {
            buf.as_mut_slice()[raw_len..aligned_len].fill(0);
        }

        block_dev.write_at(offset, &buf.as_slice()[..aligned_len])?;
        offset += raw_len as u64;

        on_progress(ImageProgressEvent {
            phase: ImagePhase::Writing,
            percent: write_base_pct + (offset as f64 / file_len as f64) * write_span_pct,
            processed_bytes: offset,
            total_bytes: file_len,
            throughput_mb_per_sec: throughput_mb_per_sec(offset, write_started.elapsed()),
        });
    }

    block_dev.sync_all()?;
    let sha256_hex = write_hasher.finalize_hex();
    let elapsed = started.elapsed();

    on_progress(ImageProgressEvent {
        phase: ImagePhase::Complete,
        percent: 100.0,
        processed_bytes: file_len,
        total_bytes: file_len,
        throughput_mb_per_sec: throughput_mb_per_sec(file_len, elapsed),
    });

    Ok(ImageReport {
        device_id: device.id.clone(),
        mode: ImageMode::Restore,
        image_path: path_str,
        bytes_transferred: file_len,
        sha256: sha256_hex,
        checksum_verified,
        elapsed_ms: elapsed.as_millis() as u64,
        cancelled: false,
        unreadable_bytes: 0,
        summary: format!(
            "Restored {file_len} bytes to '{}' (checksum verified: {checksum_verified})",
            device.id
        ),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::storage::verify::device::{FaultMode, SimBlockDevice};
    use std::path::PathBuf;

    fn test_device(is_system: bool, size: u64, mounts: Vec<String>) -> StorageDevice {
        StorageDevice {
            id: if is_system {
                r"\\.\PhysicalDrive0".into()
            } else {
                r"\\.\PhysicalDrive1".into()
            },
            name: if is_system {
                "OS NVMe".into()
            } else {
                "Test USB".into()
            },
            bus_type: "USB".into(),
            reported_bytes: size,
            logical_sector_size: 512,
            removable: !is_system,
            is_system_disk: is_system,
            mount_points: mounts,
            stable_id: None,
        }
    }

    fn temp_image_path(name: &str) -> PathBuf {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        std::env::temp_dir().join(format!(
            "sdt_imaging_test_{name}_{}_{nanos}.img",
            std::process::id()
        ))
    }

    fn seed_sim_device(dev: &mut SimBlockDevice, total_bytes: u64) {
        let mut buf = AlignedBuf::new(total_bytes as usize, 512).unwrap();
        for (idx, b) in buf.as_mut_slice().iter_mut().enumerate() {
            *b = ((idx * 31 + 7) & 0xFF) as u8;
        }
        dev.write_at(0, buf.as_slice()).unwrap();
        dev.sync_all().unwrap();
    }

    #[test]
    fn backup_and_restore_round_trip_matches_byte_for_byte_with_verified_sha256() {
        let size = 128 * 1024u64;
        let dev_meta = test_device(false, size, vec![]);
        let mut src = SimBlockDevice::new(size, 512, FaultMode::Healthy);
        seed_sim_device(&mut src, size);

        let img_path = temp_image_path("roundtrip");
        let cancel = AtomicBool::new(false);
        let mut backup_events = Vec::new();

        let backup_report = run_backup(&dev_meta, &mut src, &img_path, true, &cancel, |evt| {
            backup_events.push(evt);
        })
        .unwrap();

        assert!(!backup_report.cancelled);
        assert!(backup_report.checksum_verified);
        assert_eq!(backup_report.bytes_transferred, size);
        assert_eq!(backup_report.sha256.len(), 64);
        assert!(
            backup_events
                .iter()
                .any(|e| e.phase == ImagePhase::Verifying)
        );
        assert_eq!(
            backup_events.last().map(|e| e.phase),
            Some(ImagePhase::Complete)
        );

        // Restore into a blank destination device with matching expected_sha256.
        let mut dst = SimBlockDevice::new(size, 512, FaultMode::Healthy);
        let mut restore_events = Vec::new();
        let restore_report = run_restore(
            &dev_meta,
            &mut dst,
            &img_path,
            Some(&backup_report.sha256),
            &cancel,
            |evt| restore_events.push(evt),
        )
        .unwrap();

        assert!(!restore_report.cancelled);
        assert!(restore_report.checksum_verified);
        assert_eq!(restore_report.sha256, backup_report.sha256);
        assert_eq!(restore_report.bytes_transferred, size);
        assert_eq!(
            restore_events.last().map(|e| e.phase),
            Some(ImagePhase::Complete)
        );

        let mut src_read = AlignedBuf::new(size as usize, 512).unwrap();
        let mut dst_read = AlignedBuf::new(size as usize, 512).unwrap();
        src.read_at(0, src_read.as_mut_slice()).unwrap();
        dst.read_at(0, dst_read.as_mut_slice()).unwrap();
        assert_eq!(src_read.as_slice(), dst_read.as_slice());

        let _ = std::fs::remove_file(&img_path);
    }

    #[test]
    fn restore_rejects_mismatched_sha256_without_writing_any_bytes() {
        let size = 64 * 1024u64;
        let dev_meta = test_device(false, size, vec![]);
        let mut src = SimBlockDevice::new(size, 512, FaultMode::Healthy);
        seed_sim_device(&mut src, size);

        let img_path = temp_image_path("bad_sha");
        let cancel = AtomicBool::new(false);
        run_backup(&dev_meta, &mut src, &img_path, false, &cancel, |_| {}).unwrap();

        let mut dst = SimBlockDevice::new(size, 512, FaultMode::Healthy);
        let wrong_sha = "0".repeat(64);
        let err = run_restore(
            &dev_meta,
            &mut dst,
            &img_path,
            Some(&wrong_sha),
            &cancel,
            |_| {},
        )
        .unwrap_err();

        assert!(err.contains("SHA-256 mismatch"));
        assert_eq!(dst.write_count, 0);

        let _ = std::fs::remove_file(&img_path);
    }

    #[test]
    fn backup_refuses_output_path_on_source_device_mount_point() {
        let size = 32 * 1024u64;
        #[cfg(target_os = "windows")]
        let (mounts, bad_path) = (
            vec!["E:\\".to_string()],
            PathBuf::from(r"e:\backups\disk.img"),
        );
        #[cfg(not(target_os = "windows"))]
        let (mounts, bad_path) = (
            vec!["/mnt/usb".to_string()],
            PathBuf::from("/mnt/usb/backups/disk.img"),
        );

        let dev_meta = test_device(false, size, mounts);
        let mut src = SimBlockDevice::new(size, 512, FaultMode::Healthy);
        let cancel = AtomicBool::new(false);

        let err = run_backup(&dev_meta, &mut src, &bad_path, false, &cancel, |_| {}).unwrap_err();
        assert!(err.contains("located on source device"));
        assert_eq!(src.read_count, 0);
    }

    #[test]
    fn path_is_on_device_mounts_respects_boundaries() {
        #[cfg(target_os = "windows")]
        {
            assert!(path_is_on_device_mounts(
                r"e:\folder\backup.img",
                &[r"E:\".to_string()]
            ));
            assert!(path_is_on_device_mounts(
                r"C:\mnt\usb\backup.img",
                &[r"c:\mnt\usb".to_string()]
            ));
            assert!(!path_is_on_device_mounts(
                r"C:\mnt\usb2\backup.img",
                &[r"C:\mnt\usb".to_string()]
            ));
            assert!(!path_is_on_device_mounts(
                r"D:\backup.img",
                &[r"E:\".to_string()]
            ));
        }
        #[cfg(not(target_os = "windows"))]
        {
            assert!(path_is_on_device_mounts(
                "/mnt/usb/backup.img",
                &["/mnt/usb".to_string()]
            ));
            assert!(!path_is_on_device_mounts(
                "/mnt/usb2/backup.img",
                &["/mnt/usb".to_string()]
            ));
        }
    }

    #[test]
    fn restore_refuses_system_disk_with_zero_writes() {
        let size = 32 * 1024u64;
        let sys_meta = test_device(true, size, vec!["C:\\".into()]);
        let img_path = temp_image_path("sys_disk");
        std::fs::write(&img_path, vec![0xAAu8; size as usize]).unwrap();

        let mut sys_dev = SimBlockDevice::new(size, 512, FaultMode::Healthy);
        let cancel = AtomicBool::new(false);
        let err =
            run_restore(&sys_meta, &mut sys_dev, &img_path, None, &cancel, |_| {}).unwrap_err();

        assert!(err.contains("Refusing destructive operation"));
        assert_eq!(sys_dev.write_count, 0);

        let _ = std::fs::remove_file(&img_path);
    }

    #[test]
    fn restore_pads_partial_final_sector_with_zeroes() {
        let size = 4096u64;
        let dev_meta = test_device(false, size, vec![]);
        let img_path = temp_image_path("partial_sector");
        let payload = vec![0x5Au8; 700];
        std::fs::write(&img_path, &payload).unwrap();

        let mut dst = SimBlockDevice::new(size, 512, FaultMode::Healthy);
        let cancel = AtomicBool::new(false);
        let report = run_restore(&dev_meta, &mut dst, &img_path, None, &cancel, |_| {}).unwrap();
        assert_eq!(report.bytes_transferred, 700);

        let mut read_back = AlignedBuf::new(1024, 512).unwrap();
        dst.read_at(0, read_back.as_mut_slice()).unwrap();
        assert_eq!(&read_back.as_slice()[..700], &payload[..]);
        assert!(read_back.as_slice()[700..1024].iter().all(|&b| b == 0));

        let _ = std::fs::remove_file(&img_path);
    }

    #[test]
    fn preset_cancellation_exits_cleanly_without_writes() {
        let size = 16 * 1024u64;
        let dev_meta = test_device(false, size, vec![]);
        let mut src = SimBlockDevice::new(size, 512, FaultMode::Healthy);
        let img_path = temp_image_path("cancelled");
        let cancel = AtomicBool::new(true);

        let mut backup_events = Vec::new();
        let backup_rep = run_backup(&dev_meta, &mut src, &img_path, false, &cancel, |e| {
            backup_events.push(e)
        })
        .unwrap();
        assert!(backup_rep.cancelled);
        assert_eq!(backup_rep.bytes_transferred, 0);
        assert!(!img_path.exists());
        assert_eq!(
            backup_events.last().map(|e| e.phase),
            Some(ImagePhase::Cancelled)
        );

        std::fs::write(&img_path, vec![0x11u8; size as usize]).unwrap();
        let mut dst = SimBlockDevice::new(size, 512, FaultMode::Healthy);
        let restore_rep =
            run_restore(&dev_meta, &mut dst, &img_path, None, &cancel, |_| {}).unwrap();
        assert!(restore_rep.cancelled);
        assert_eq!(restore_rep.bytes_transferred, 0);
        assert_eq!(dst.write_count, 0);

        let _ = std::fs::remove_file(&img_path);
    }

    #[test]
    fn serde_types_use_camel_case_fields() {
        let evt = ImageProgressEvent {
            phase: ImagePhase::Verifying,
            percent: 75.0,
            processed_bytes: 1024,
            total_bytes: 2048,
            throughput_mb_per_sec: 120.5,
        };
        let evt_json = serde_json::to_value(&evt).unwrap();
        assert_eq!(evt_json["phase"], "verifying");
        assert_eq!(evt_json["processedBytes"], 1024);
        assert_eq!(evt_json["totalBytes"], 2048);
        assert_eq!(evt_json["throughputMbPerSec"], 120.5);

        let report = ImageReport {
            device_id: "dev1".into(),
            mode: ImageMode::Backup,
            image_path: "out.img".into(),
            bytes_transferred: 2048,
            sha256: "abc".into(),
            checksum_verified: true,
            elapsed_ms: 15,
            cancelled: false,
            unreadable_bytes: 0,
            summary: "ok".into(),
        };
        let rep_json = serde_json::to_value(&report).unwrap();
        assert_eq!(rep_json["deviceId"], "dev1");
        assert_eq!(rep_json["imagePath"], "out.img");
        assert_eq!(rep_json["bytesTransferred"], 2048);
        assert_eq!(rep_json["checksumVerified"], true);
        assert_eq!(rep_json["elapsedMs"], 15);
    }

    #[test]
    fn backup_continues_past_bad_sectors_and_says_so() {
        use crate::storage::recovery::salvage::tests::FaultyDisk;

        let size = 2 * 1024 * 1024u64;
        let mut disk = FaultyDisk {
            data: vec![7; size as usize],
            bad: std::iter::once(8192..8704).collect(),
            unplugged: false,
        };
        let device = StorageDevice {
            id: "disk".into(),
            name: "Failing".into(),
            bus_type: "USB".into(),
            reported_bytes: size,
            logical_sector_size: 512,
            removable: true,
            is_system_disk: false,
            mount_points: Vec::new(),
            stable_id: None,
        };
        let path = std::env::temp_dir().join(format!("sdt_bad_{}.img", std::process::id()));
        let cancel = AtomicBool::new(false);
        let report = run_backup(&device, &mut disk, &path, true, &cancel, |_| {}).unwrap();
        let image = std::fs::read(&path).unwrap();
        let _ = std::fs::remove_file(&path);
        assert_eq!(report.unreadable_bytes, 4096);
        assert!(report.summary.contains("bad sectors"));
        assert_eq!(image.len() as u64, size);
        assert_eq!(image.iter().filter(|b| **b == 0).count(), 4096);
    }
}
