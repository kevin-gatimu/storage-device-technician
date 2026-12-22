//! Secure disk sanitization (Zero-fill, Random-fill, NIST SP 800-88 Clear)
//! and reversible Soft-Clean metadata backup/restore.

use std::fs::File;
use std::io::Write;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Instant;

use serde::{Deserialize, Serialize};

use crate::storage::{
    StorageDevice, assert_destructive_allowed,
    imaging::{
        path_is_on_device_mounts,
        sha256::{Sha256, encode_hex},
    },
    verify::{BlockDevice, device::AlignedBuf, pattern::generate_run_seed},
};

/// Streaming I/O chunk size (1 MiB) for wipe passes.
const WIPE_CHUNK_BYTES: usize = 1024 * 1024;

/// Maximum head/tail region size (1 MiB each) captured and cleared by `SoftClean`.
const SOFT_CLEAN_REGION_BYTES: u64 = 1024 * 1024;

/// Versioned magic header for Soft-Clean backup bundles (`"SDTSC01\0"`).
const SOFT_CLEAN_MAGIC: &[u8; 8] = b"SDTSC01\0";

/// Maximum Soft-Clean backup file size accepted during restore (16 MiB safety bound).
const MAX_SOFT_CLEAN_BUNDLE_BYTES: u64 = 16 * 1024 * 1024;

/// Sanitization mode selected by the user.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub enum WipeMode {
    ZeroFill,
    RandomFill,
    NistClear,
    SoftClean,
}

/// Lifecycle phase emitted in `WipeProgressEvent`.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub enum WipePhase {
    BackingUp,
    Wiping,
    Verifying,
    Restoring,
    Complete,
    Cancelled,
}

/// Streaming progress update forwarded to the UI via Tauri `Channel`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct WipeProgressEvent {
    pub phase: WipePhase,
    pub percent: f64,
    pub processed_bytes: u64,
    pub total_bytes: u64,
    pub throughput_mb_per_sec: f64,
}

/// Final summary returned when a wipe or soft-clean restore finishes or is cancelled.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct WipeReport {
    pub device_id: String,
    pub mode: WipeMode,
    pub bytes_processed: u64,
    pub backup_path: Option<String>,
    pub backup_sha256: Option<String>,
    pub reversible: bool,
    pub elapsed_ms: u64,
    pub cancelled: bool,
    pub summary: String,
}

#[inline]
fn splitmix64(state: &mut u64) -> u64 {
    *state = state.wrapping_add(0x9E37_79B9_7F4A_7C15);
    let mut z = *state;
    z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    z ^ (z >> 31)
}

fn fill_random_bytes(buf: &mut [u8], state: &mut u64) {
    let mut offset = 0usize;
    while offset + 8 <= buf.len() {
        let word = splitmix64(state).to_le_bytes();
        buf[offset..offset + 8].copy_from_slice(&word);
        offset += 8;
    }
    if offset < buf.len() {
        let word = splitmix64(state).to_le_bytes();
        let rem = buf.len() - offset;
        buf[offset..].copy_from_slice(&word[..rem]);
    }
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
    let aligned_target = (WIPE_CHUNK_BYTES / sec_usize).max(1) * sec_usize;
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

struct CancelledInfo {
    mode: WipeMode,
    bytes_processed: u64,
    total_bytes: u64,
    backup_path: Option<String>,
    backup_sha256: Option<String>,
    reversible: bool,
    percent: f64,
    started: Instant,
}

fn cancelled_report<F: FnMut(WipeProgressEvent)>(
    device: &StorageDevice,
    info: CancelledInfo,
    on_progress: &mut F,
) -> WipeReport {
    let elapsed = info.started.elapsed();
    on_progress(WipeProgressEvent {
        phase: WipePhase::Cancelled,
        percent: info.percent,
        processed_bytes: info.bytes_processed,
        total_bytes: info.total_bytes,
        throughput_mb_per_sec: throughput_mb_per_sec(info.bytes_processed, elapsed),
    });
    WipeReport {
        device_id: device.id.clone(),
        mode: info.mode,
        bytes_processed: info.bytes_processed,
        backup_path: info.backup_path,
        backup_sha256: info.backup_sha256,
        reversible: info.reversible,
        elapsed_ms: elapsed.as_millis() as u64,
        cancelled: true,
        summary: format!(
            "Wipe ({:?}) cancelled for '{}' after {}/{} bytes",
            info.mode, device.id, info.bytes_processed, info.total_bytes
        ),
    }
}

/// Runs a wipe or reversible soft-clean operation against a non-system `block_dev`.
///
/// Always calls `assert_destructive_allowed(device)` before accessing the device.
pub fn run_wipe<D: BlockDevice, F: FnMut(WipeProgressEvent)>(
    device: &StorageDevice,
    block_dev: &mut D,
    mode: WipeMode,
    backup_path: Option<&Path>,
    cancel: &AtomicBool,
    mut on_progress: F,
) -> Result<WipeReport, String> {
    assert_destructive_allowed(device)?;

    let (sector_size, addressable_bytes) = validate_block_geometry(device, block_dev)?;
    let started = Instant::now();

    if cancel.load(Ordering::SeqCst) {
        return Ok(cancelled_report(
            device,
            CancelledInfo {
                mode,
                bytes_processed: 0,
                total_bytes: addressable_bytes,
                backup_path: backup_path.map(|p| p.to_string_lossy().into_owned()),
                backup_sha256: None,
                reversible: mode == WipeMode::SoftClean,
                percent: 0.0,
                started,
            },
            &mut on_progress,
        ));
    }

    match mode {
        WipeMode::ZeroFill => run_single_pass_wipe(
            device,
            block_dev,
            WipeMode::ZeroFill,
            sector_size,
            addressable_bytes,
            false,
            0.0,
            100.0,
            started,
            cancel,
            &mut on_progress,
        ),
        WipeMode::RandomFill => run_single_pass_wipe(
            device,
            block_dev,
            WipeMode::RandomFill,
            sector_size,
            addressable_bytes,
            true,
            0.0,
            100.0,
            started,
            cancel,
            &mut on_progress,
        ),
        WipeMode::NistClear => run_nist_clear(
            device,
            block_dev,
            sector_size,
            addressable_bytes,
            started,
            cancel,
            &mut on_progress,
        ),
        WipeMode::SoftClean => {
            let path = backup_path
                .filter(|p| !p.to_string_lossy().trim().is_empty())
                .ok_or_else(|| {
                    "Soft-clean requires a non-empty backup_path before clearing metadata"
                        .to_string()
                })?;
            run_soft_clean(
                device,
                block_dev,
                path,
                sector_size,
                addressable_bytes,
                started,
                cancel,
                &mut on_progress,
            )
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn write_pass<D: BlockDevice, F: FnMut(WipeProgressEvent)>(
    device: &StorageDevice,
    block_dev: &mut D,
    mode: WipeMode,
    sector_size: u64,
    total_bytes: u64,
    random_fill: bool,
    base_pct: f64,
    span_pct: f64,
    started: Instant,
    cancel: &AtomicBool,
    on_progress: &mut F,
) -> Result<Option<WipeReport>, String> {
    let chunk_bytes = select_chunk_bytes(total_bytes, sector_size);
    let mut buf = AlignedBuf::new(chunk_bytes, sector_size as usize)?;
    let mut prng_state = generate_run_seed();
    let pass_started = Instant::now();
    let mut offset: u64 = 0;

    while offset < total_bytes {
        if cancel.load(Ordering::SeqCst) {
            let pct = base_pct + (offset as f64 / total_bytes as f64) * span_pct;
            return Ok(Some(cancelled_report(
                device,
                CancelledInfo {
                    mode,
                    bytes_processed: offset,
                    total_bytes,
                    backup_path: None,
                    backup_sha256: None,
                    reversible: false,
                    percent: pct,
                    started,
                },
                on_progress,
            )));
        }

        let len = (chunk_bytes as u64).min(total_bytes - offset) as usize;
        if random_fill {
            fill_random_bytes(&mut buf.as_mut_slice()[..len], &mut prng_state);
        }
        block_dev.write_at(offset, &buf.as_slice()[..len])?;
        offset += len as u64;

        on_progress(WipeProgressEvent {
            phase: WipePhase::Wiping,
            percent: base_pct + (offset as f64 / total_bytes as f64) * span_pct,
            processed_bytes: offset,
            total_bytes,
            throughput_mb_per_sec: throughput_mb_per_sec(offset, pass_started.elapsed()),
        });
    }

    block_dev.sync_all()?;
    Ok(None)
}

#[allow(clippy::too_many_arguments)]
fn run_single_pass_wipe<D: BlockDevice, F: FnMut(WipeProgressEvent)>(
    device: &StorageDevice,
    block_dev: &mut D,
    mode: WipeMode,
    sector_size: u64,
    total_bytes: u64,
    random_fill: bool,
    base_pct: f64,
    span_pct: f64,
    started: Instant,
    cancel: &AtomicBool,
    on_progress: &mut F,
) -> Result<WipeReport, String> {
    if let Some(cancelled) = write_pass(
        device,
        block_dev,
        mode,
        sector_size,
        total_bytes,
        random_fill,
        base_pct,
        span_pct,
        started,
        cancel,
        on_progress,
    )? {
        return Ok(cancelled);
    }

    let elapsed = started.elapsed();
    on_progress(WipeProgressEvent {
        phase: WipePhase::Complete,
        percent: 100.0,
        processed_bytes: total_bytes,
        total_bytes,
        throughput_mb_per_sec: throughput_mb_per_sec(total_bytes, elapsed),
    });

    Ok(WipeReport {
        device_id: device.id.clone(),
        mode,
        bytes_processed: total_bytes,
        backup_path: None,
        backup_sha256: None,
        reversible: false,
        elapsed_ms: elapsed.as_millis() as u64,
        cancelled: false,
        summary: format!(
            "Completed {mode:?} wipe across {total_bytes} bytes on '{}'",
            device.id
        ),
    })
}

fn run_nist_clear<D: BlockDevice, F: FnMut(WipeProgressEvent)>(
    device: &StorageDevice,
    block_dev: &mut D,
    sector_size: u64,
    total_bytes: u64,
    started: Instant,
    cancel: &AtomicBool,
    on_progress: &mut F,
) -> Result<WipeReport, String> {
    // Pass 1: random overwrite (0..45%) -> sync.
    if let Some(cancelled) = write_pass(
        device,
        block_dev,
        WipeMode::NistClear,
        sector_size,
        total_bytes,
        true,
        0.0,
        45.0,
        started,
        cancel,
        on_progress,
    )? {
        return Ok(cancelled);
    }

    // Pass 2: zero overwrite (45..90%) -> sync.
    if let Some(cancelled) = write_pass(
        device,
        block_dev,
        WipeMode::NistClear,
        sector_size,
        total_bytes,
        false,
        45.0,
        45.0,
        started,
        cancel,
        on_progress,
    )? {
        return Ok(cancelled);
    }

    // Pass 3: full read-back verification confirming every byte is 0x00 (90..100%).
    let chunk_bytes = select_chunk_bytes(total_bytes, sector_size);
    let mut read_buf = AlignedBuf::new(chunk_bytes, sector_size as usize)?;
    let verify_started = Instant::now();
    let mut offset: u64 = 0;

    while offset < total_bytes {
        if cancel.load(Ordering::SeqCst) {
            let pct = 90.0 + (offset as f64 / total_bytes as f64) * 10.0;
            return Ok(cancelled_report(
                device,
                CancelledInfo {
                    mode: WipeMode::NistClear,
                    bytes_processed: offset,
                    total_bytes,
                    backup_path: None,
                    backup_sha256: None,
                    reversible: false,
                    percent: pct,
                    started,
                },
                on_progress,
            ));
        }

        let len = (chunk_bytes as u64).min(total_bytes - offset) as usize;
        block_dev.read_at(offset, &mut read_buf.as_mut_slice()[..len])?;
        if let Some(rel_idx) = read_buf.as_slice()[..len].iter().position(|&b| b != 0) {
            return Err(format!(
                "NIST Clear verification failed on '{}': non-zero byte at offset {}",
                device.id,
                offset + rel_idx as u64
            ));
        }

        offset += len as u64;
        on_progress(WipeProgressEvent {
            phase: WipePhase::Verifying,
            percent: 90.0 + (offset as f64 / total_bytes as f64) * 10.0,
            processed_bytes: offset,
            total_bytes,
            throughput_mb_per_sec: throughput_mb_per_sec(offset, verify_started.elapsed()),
        });
    }

    let elapsed = started.elapsed();
    on_progress(WipeProgressEvent {
        phase: WipePhase::Complete,
        percent: 100.0,
        processed_bytes: total_bytes,
        total_bytes,
        throughput_mb_per_sec: throughput_mb_per_sec(total_bytes, elapsed),
    });

    Ok(WipeReport {
        device_id: device.id.clone(),
        mode: WipeMode::NistClear,
        bytes_processed: total_bytes,
        backup_path: None,
        backup_sha256: None,
        reversible: false,
        elapsed_ms: elapsed.as_millis() as u64,
        cancelled: false,
        summary: format!(
            "Completed NIST SP 800-88 Clear (random + zero + verified) across {total_bytes} bytes on '{}'",
            device.id
        ),
    })
}

fn encode_soft_clean_bundle(
    device_id: &str,
    device_size_bytes: u64,
    sector_size: u32,
    head_bytes: &[u8],
    tail_offset: u64,
    tail_bytes: &[u8],
) -> Result<(Vec<u8>, String), String> {
    let id_bytes = device_id.as_bytes();
    let id_len = u32::try_from(id_bytes.len())
        .map_err(|_| "Device ID too long for soft-clean bundle".to_string())?;
    let head_len = head_bytes.len() as u64;
    let tail_len = tail_bytes.len() as u64;

    let payload_len =
        8 + 4 + id_bytes.len() + 8 + 4 + 8 + 8 + 8 + head_bytes.len() + tail_bytes.len();
    let mut bundle = Vec::with_capacity(payload_len + 32);
    bundle.extend_from_slice(SOFT_CLEAN_MAGIC);
    bundle.extend_from_slice(&id_len.to_le_bytes());
    bundle.extend_from_slice(id_bytes);
    bundle.extend_from_slice(&device_size_bytes.to_le_bytes());
    bundle.extend_from_slice(&sector_size.to_le_bytes());
    bundle.extend_from_slice(&head_len.to_le_bytes());
    bundle.extend_from_slice(&tail_offset.to_le_bytes());
    bundle.extend_from_slice(&tail_len.to_le_bytes());
    bundle.extend_from_slice(head_bytes);
    bundle.extend_from_slice(tail_bytes);

    let mut hasher = Sha256::new();
    hasher.update(&bundle);
    let digest = hasher.finalize();
    let digest_hex = encode_hex(&digest);
    bundle.extend_from_slice(&digest);

    Ok((bundle, digest_hex))
}

struct ParsedSoftCleanBundle<'a> {
    device_size_bytes: u64,
    sector_size: u32,
    head_bytes: &'a [u8],
    tail_offset: u64,
    tail_bytes: &'a [u8],
    sha256_hex: String,
}

fn decode_soft_clean_bundle(raw: &[u8]) -> Result<ParsedSoftCleanBundle<'_>, String> {
    // Minimum header (8 + 4 + 8 + 4 + 8 + 8 + 8 = 48) + 32-byte SHA-256 trailer.
    if raw.len() < 48 + 32 {
        return Err("Soft-clean backup file is truncated or too small".to_string());
    }
    if &raw[..8] != SOFT_CLEAN_MAGIC {
        return Err("Invalid soft-clean backup magic header".to_string());
    }

    let (body, stored_digest) = raw.split_at(raw.len() - 32);
    let mut hasher = Sha256::new();
    hasher.update(body);
    let computed_digest = hasher.finalize();
    if computed_digest != stored_digest {
        return Err(
            "Soft-clean backup failed SHA-256 integrity check (corrupted or tampered)".to_string(),
        );
    }

    let mut cursor = 8usize;
    let id_len = u32::from_le_bytes(
        body[cursor..cursor + 4]
            .try_into()
            .map_err(|_| "Corrupt device_id length in soft-clean backup")?,
    ) as usize;
    cursor += 4;

    if cursor + id_len + 36 > body.len() {
        return Err("Soft-clean backup header exceeds bundle length".to_string());
    }
    let _device_id = std::str::from_utf8(&body[cursor..cursor + id_len])
        .map_err(|_| "Soft-clean backup contains non-UTF-8 device ID")?;
    cursor += id_len;

    let device_size_bytes = u64::from_le_bytes(
        body[cursor..cursor + 8]
            .try_into()
            .map_err(|_| "Corrupt device size in soft-clean backup")?,
    );
    cursor += 8;

    let sector_size = u32::from_le_bytes(
        body[cursor..cursor + 4]
            .try_into()
            .map_err(|_| "Corrupt sector size in soft-clean backup")?,
    );
    cursor += 4;

    let head_len = u64::from_le_bytes(
        body[cursor..cursor + 8]
            .try_into()
            .map_err(|_| "Corrupt head_len in soft-clean backup")?,
    ) as usize;
    cursor += 8;

    let tail_offset = u64::from_le_bytes(
        body[cursor..cursor + 8]
            .try_into()
            .map_err(|_| "Corrupt tail_offset in soft-clean backup")?,
    );
    cursor += 8;

    let tail_len = u64::from_le_bytes(
        body[cursor..cursor + 8]
            .try_into()
            .map_err(|_| "Corrupt tail_len in soft-clean backup")?,
    ) as usize;
    cursor += 8;

    let expected_end = cursor
        .checked_add(head_len)
        .and_then(|v| v.checked_add(tail_len))
        .ok_or_else(|| "Soft-clean backup payload lengths overflow".to_string())?;
    if expected_end != body.len() {
        return Err(format!(
            "Soft-clean backup payload length mismatch: expected {expected_end}, got {}",
            body.len()
        ));
    }

    let head_bytes = &body[cursor..cursor + head_len];
    let tail_bytes = &body[cursor + head_len..expected_end];

    Ok(ParsedSoftCleanBundle {
        device_size_bytes,
        sector_size,
        head_bytes,
        tail_offset,
        tail_bytes,
        sha256_hex: encode_hex(&computed_digest),
    })
}

#[allow(clippy::too_many_arguments)]
fn run_soft_clean<D: BlockDevice, F: FnMut(WipeProgressEvent)>(
    device: &StorageDevice,
    block_dev: &mut D,
    backup_path: &Path,
    sector_size: u64,
    addressable_bytes: u64,
    started: Instant,
    cancel: &AtomicBool,
    on_progress: &mut F,
) -> Result<WipeReport, String> {
    let backup_str = backup_path.to_string_lossy().into_owned();
    if path_is_on_device_mounts(&backup_str, &device.mount_points) {
        return Err(format!(
            "Refusing soft-clean: backup path '{}' is located on target device '{}'",
            backup_path.display(),
            device.id
        ));
    }

    let sec_usize = sector_size as usize;
    let region_cap = SOFT_CLEAN_REGION_BYTES.max(sector_size);
    let head_len = region_cap.min(addressable_bytes);
    let tail_len = if addressable_bytes > head_len {
        region_cap.min(addressable_bytes - head_len)
    } else {
        0
    };
    let tail_offset = addressable_bytes - tail_len;
    let total_meta_bytes = head_len + tail_len;

    on_progress(WipeProgressEvent {
        phase: WipePhase::BackingUp,
        percent: 10.0,
        processed_bytes: 0,
        total_bytes: total_meta_bytes,
        throughput_mb_per_sec: 0.0,
    });

    let mut head_buf = AlignedBuf::new(head_len as usize, sec_usize)?;
    block_dev.read_at(0, head_buf.as_mut_slice())?;

    let mut tail_buf = if tail_len > 0 {
        let mut buf = AlignedBuf::new(tail_len as usize, sec_usize)?;
        block_dev.read_at(tail_offset, buf.as_mut_slice())?;
        Some(buf)
    } else {
        None
    };

    if cancel.load(Ordering::SeqCst) {
        return Ok(cancelled_report(
            device,
            CancelledInfo {
                mode: WipeMode::SoftClean,
                bytes_processed: 0,
                total_bytes: total_meta_bytes,
                backup_path: Some(backup_str),
                backup_sha256: None,
                reversible: true,
                percent: 25.0,
                started,
            },
            on_progress,
        ));
    }

    let tail_slice = tail_buf.as_ref().map_or(&[][..], |b| b.as_slice());
    let (bundle, sha_hex) = encode_soft_clean_bundle(
        &device.id,
        addressable_bytes,
        sector_size as u32,
        head_buf.as_slice(),
        tail_offset,
        tail_slice,
    )?;

    let mut out_file = File::create(backup_path).map_err(|err| {
        format!(
            "Failed to create soft-clean backup '{}': {err}",
            backup_path.display()
        )
    })?;
    out_file.write_all(&bundle).map_err(|err| {
        format!(
            "Failed writing soft-clean backup '{}': {err}",
            backup_path.display()
        )
    })?;
    out_file.sync_all().map_err(|err| {
        format!(
            "Failed syncing soft-clean backup '{}': {err}",
            backup_path.display()
        )
    })?;
    drop(out_file);

    // Re-check persisted file size on disk before touching a single metadata sector.
    let actual_len = std::fs::metadata(backup_path)
        .map_err(|err| {
            format!(
                "Failed verifying soft-clean backup '{}': {err}",
                backup_path.display()
            )
        })?
        .len();
    if actual_len != bundle.len() as u64 {
        return Err(format!(
            "Soft-clean backup verification failed: expected {} bytes in '{}', found {actual_len}",
            bundle.len(),
            backup_path.display()
        ));
    }

    if cancel.load(Ordering::SeqCst) {
        return Ok(cancelled_report(
            device,
            CancelledInfo {
                mode: WipeMode::SoftClean,
                bytes_processed: 0,
                total_bytes: total_meta_bytes,
                backup_path: Some(backup_str),
                backup_sha256: Some(sha_hex),
                reversible: true,
                percent: 50.0,
                started,
            },
            on_progress,
        ));
    }

    on_progress(WipeProgressEvent {
        phase: WipePhase::Wiping,
        percent: 60.0,
        processed_bytes: 0,
        total_bytes: total_meta_bytes,
        throughput_mb_per_sec: throughput_mb_per_sec(total_meta_bytes, started.elapsed()),
    });

    head_buf.as_mut_slice().fill(0);
    block_dev.write_at(0, head_buf.as_slice())?;

    if let Some(buf) = tail_buf.as_mut() {
        buf.as_mut_slice().fill(0);
        block_dev.write_at(tail_offset, buf.as_slice())?;
    }
    block_dev.sync_all()?;

    let elapsed = started.elapsed();
    on_progress(WipeProgressEvent {
        phase: WipePhase::Complete,
        percent: 100.0,
        processed_bytes: total_meta_bytes,
        total_bytes: total_meta_bytes,
        throughput_mb_per_sec: throughput_mb_per_sec(total_meta_bytes, elapsed),
    });

    Ok(WipeReport {
        device_id: device.id.clone(),
        mode: WipeMode::SoftClean,
        bytes_processed: total_meta_bytes,
        backup_path: Some(backup_str),
        backup_sha256: Some(sha_hex),
        reversible: true,
        elapsed_ms: elapsed.as_millis() as u64,
        cancelled: false,
        summary: format!(
            "Soft-cleaned {total_meta_bytes} metadata bytes on '{}' with verified backup",
            device.id
        ),
    })
}

/// Restores MBR/GPT header and tail metadata previously saved by `SoftClean`.
///
/// Always calls `assert_destructive_allowed` first and validates magic + SHA-256 before writing.
pub fn run_restore_soft_clean<D: BlockDevice>(
    device: &StorageDevice,
    block_dev: &mut D,
    backup_path: &Path,
) -> Result<WipeReport, String> {
    assert_destructive_allowed(device)?;

    let (sector_size, addressable_bytes) = validate_block_geometry(device, block_dev)?;
    let sec_usize = sector_size as usize;
    let started = Instant::now();

    let meta = std::fs::metadata(backup_path).map_err(|err| {
        format!(
            "Failed reading soft-clean backup metadata '{}': {err}",
            backup_path.display()
        )
    })?;
    if meta.len() > MAX_SOFT_CLEAN_BUNDLE_BYTES {
        return Err(format!(
            "Soft-clean backup '{}' ({} bytes) exceeds maximum allowed bundle size",
            backup_path.display(),
            meta.len()
        ));
    }

    let raw = std::fs::read(backup_path).map_err(|err| {
        format!(
            "Failed reading soft-clean backup '{}': {err}",
            backup_path.display()
        )
    })?;
    let parsed = decode_soft_clean_bundle(&raw)?;

    if u64::from(parsed.sector_size) != sector_size {
        return Err(format!(
            "Soft-clean backup sector size ({}) does not match device '{}' ({sector_size})",
            parsed.sector_size, device.id
        ));
    }
    if parsed.device_size_bytes != addressable_bytes {
        return Err(format!(
            "Soft-clean backup size ({}) does not match device '{}' addressable size ({addressable_bytes})",
            parsed.device_size_bytes, device.id
        ));
    }

    let head_len = parsed.head_bytes.len() as u64;
    let tail_len = parsed.tail_bytes.len() as u64;
    if head_len == 0 || !head_len.is_multiple_of(sector_size) || head_len > addressable_bytes {
        return Err("Soft-clean backup head region has invalid sector alignment or bounds".into());
    }
    if tail_len > 0 {
        let tail_end = parsed
            .tail_offset
            .checked_add(tail_len)
            .ok_or_else(|| "Soft-clean backup tail offset overflow".to_string())?;
        if !parsed.tail_offset.is_multiple_of(sector_size)
            || !tail_len.is_multiple_of(sector_size)
            || parsed.tail_offset < head_len
            || tail_end > addressable_bytes
        {
            return Err(
                "Soft-clean backup tail region has invalid sector alignment or bounds".into(),
            );
        }
    }

    let mut head_buf = AlignedBuf::new(parsed.head_bytes.len(), sec_usize)?;
    head_buf.as_mut_slice().copy_from_slice(parsed.head_bytes);
    block_dev.write_at(0, head_buf.as_slice())?;

    if tail_len > 0 {
        let mut tail_buf = AlignedBuf::new(parsed.tail_bytes.len(), sec_usize)?;
        tail_buf.as_mut_slice().copy_from_slice(parsed.tail_bytes);
        block_dev.write_at(parsed.tail_offset, tail_buf.as_slice())?;
    }
    block_dev.sync_all()?;

    let bytes_processed = head_len + tail_len;
    Ok(WipeReport {
        device_id: device.id.clone(),
        mode: WipeMode::SoftClean,
        bytes_processed,
        backup_path: Some(backup_path.to_string_lossy().into_owned()),
        backup_sha256: Some(parsed.sha256_hex),
        reversible: true,
        elapsed_ms: started.elapsed().as_millis() as u64,
        cancelled: false,
        summary: format!(
            "Restored {bytes_processed} metadata bytes to '{}' from soft-clean backup",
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
                r"\\.\PhysicalDrive2".into()
            },
            name: if is_system {
                "OS NVMe".into()
            } else {
                "USB Flash".into()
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

    fn temp_bundle_path(name: &str) -> PathBuf {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        std::env::temp_dir().join(format!(
            "sdt_wipe_test_{name}_{}_{nanos}.scb",
            std::process::id()
        ))
    }

    fn seed_sim_device(dev: &mut SimBlockDevice, total_bytes: u64) {
        let mut buf = AlignedBuf::new(total_bytes as usize, 512).unwrap();
        for (idx, b) in buf.as_mut_slice().iter_mut().enumerate() {
            *b = ((idx * 17 + 0x5A) & 0xFF) as u8;
        }
        dev.write_at(0, buf.as_slice()).unwrap();
        dev.sync_all().unwrap();
    }

    #[test]
    fn zero_fill_overwrites_all_bytes_with_zeros() {
        let size = 64 * 1024u64;
        let meta = test_device(false, size, vec![]);
        let mut dev = SimBlockDevice::new(size, 512, FaultMode::Healthy);
        seed_sim_device(&mut dev, size);

        let cancel = AtomicBool::new(false);
        let mut events = Vec::new();
        let report = run_wipe(&meta, &mut dev, WipeMode::ZeroFill, None, &cancel, |e| {
            events.push(e)
        })
        .unwrap();

        assert!(!report.cancelled);
        assert!(!report.reversible);
        assert_eq!(report.bytes_processed, size);
        assert_eq!(events.last().map(|e| e.phase), Some(WipePhase::Complete));

        let mut buf = AlignedBuf::new(size as usize, 512).unwrap();
        dev.read_at(0, buf.as_mut_slice()).unwrap();
        assert!(buf.as_slice().iter().all(|&b| b == 0));
    }

    #[test]
    fn random_fill_replaces_existing_zero_bytes() {
        let size = 64 * 1024u64;
        let meta = test_device(false, size, vec![]);
        let mut dev = SimBlockDevice::new(size, 512, FaultMode::Healthy);

        let cancel = AtomicBool::new(false);
        let report =
            run_wipe(&meta, &mut dev, WipeMode::RandomFill, None, &cancel, |_| {}).unwrap();
        assert!(!report.cancelled);
        assert_eq!(report.bytes_processed, size);

        let mut buf = AlignedBuf::new(size as usize, 512).unwrap();
        dev.read_at(0, buf.as_mut_slice()).unwrap();
        assert!(buf.as_slice().iter().any(|&b| b != 0));
    }

    #[test]
    fn nist_clear_writes_random_then_zeros_and_verifies() {
        let size = 64 * 1024u64;
        let meta = test_device(false, size, vec![]);
        let mut dev = SimBlockDevice::new(size, 512, FaultMode::Healthy);
        seed_sim_device(&mut dev, size);

        let cancel = AtomicBool::new(false);
        let mut events = Vec::new();
        let report = run_wipe(&meta, &mut dev, WipeMode::NistClear, None, &cancel, |e| {
            events.push(e)
        })
        .unwrap();

        assert!(!report.cancelled);
        assert!(!report.reversible);
        assert_eq!(report.bytes_processed, size);
        assert!(events.iter().any(|e| e.phase == WipePhase::Verifying));
        assert_eq!(events.last().map(|e| e.phase), Some(WipePhase::Complete));

        let mut buf = AlignedBuf::new(size as usize, 512).unwrap();
        dev.read_at(0, buf.as_mut_slice()).unwrap();
        assert!(buf.as_slice().iter().all(|&b| b == 0));
    }

    #[test]
    fn soft_clean_and_restore_round_trip_restores_exact_bytes() {
        let size = 3 * 1024 * 1024u64;
        let meta = test_device(false, size, vec![]);
        let mut dev = SimBlockDevice::new(size, 512, FaultMode::Healthy);
        seed_sim_device(&mut dev, size);

        let mut expected_snapshot = AlignedBuf::new(size as usize, 512).unwrap();
        dev.read_at(0, expected_snapshot.as_mut_slice()).unwrap();

        let bundle_path = temp_bundle_path("roundtrip");
        let cancel = AtomicBool::new(false);
        let clean_report = run_wipe(
            &meta,
            &mut dev,
            WipeMode::SoftClean,
            Some(&bundle_path),
            &cancel,
            |_| {},
        )
        .unwrap();

        assert!(clean_report.reversible);
        assert!(!clean_report.cancelled);
        assert_eq!(clean_report.bytes_processed, 2 * 1024 * 1024);
        assert!(clean_report.backup_sha256.is_some());

        // Verify head and tail 1 MiB were zeroed while middle 1 MiB remained untouched.
        let mut wiped = AlignedBuf::new(size as usize, 512).unwrap();
        dev.read_at(0, wiped.as_mut_slice()).unwrap();
        assert!(wiped.as_slice()[..1024 * 1024].iter().all(|&b| b == 0));
        assert_eq!(
            &wiped.as_slice()[1024 * 1024..2 * 1024 * 1024],
            &expected_snapshot.as_slice()[1024 * 1024..2 * 1024 * 1024]
        );
        assert!(wiped.as_slice()[2 * 1024 * 1024..].iter().all(|&b| b == 0));

        // Restore metadata and confirm entire disk matches original snapshot byte-for-byte.
        let restore_report = run_restore_soft_clean(&meta, &mut dev, &bundle_path).unwrap();
        assert!(restore_report.reversible);
        assert_eq!(restore_report.bytes_processed, 2 * 1024 * 1024);

        let mut restored = AlignedBuf::new(size as usize, 512).unwrap();
        dev.read_at(0, restored.as_mut_slice()).unwrap();
        assert_eq!(restored.as_slice(), expected_snapshot.as_slice());

        let _ = std::fs::remove_file(&bundle_path);
    }

    #[test]
    fn restore_soft_clean_rejects_tampered_backup_without_writing() {
        let size = 2 * 1024 * 1024u64;
        let meta = test_device(false, size, vec![]);
        let mut dev = SimBlockDevice::new(size, 512, FaultMode::Healthy);
        seed_sim_device(&mut dev, size);

        let bundle_path = temp_bundle_path("tampered");
        let cancel = AtomicBool::new(false);
        run_wipe(
            &meta,
            &mut dev,
            WipeMode::SoftClean,
            Some(&bundle_path),
            &cancel,
            |_| {},
        )
        .unwrap();

        let mut bytes = std::fs::read(&bundle_path).unwrap();
        let last_payload_idx = bytes.len() - 40;
        bytes[last_payload_idx] ^= 0xFF;
        std::fs::write(&bundle_path, &bytes).unwrap();

        let writes_before = dev.write_count;
        let err = run_restore_soft_clean(&meta, &mut dev, &bundle_path).unwrap_err();
        assert!(err.contains("SHA-256 integrity check"));
        assert_eq!(dev.write_count, writes_before);

        let _ = std::fs::remove_file(&bundle_path);
    }

    #[test]
    fn wipe_and_soft_clean_restore_refuse_system_disk_with_zero_writes() {
        let size = 64 * 1024u64;
        let sys_meta = test_device(true, size, vec!["C:\\".into()]);
        let mut sys_dev = SimBlockDevice::new(size, 512, FaultMode::Healthy);
        let cancel = AtomicBool::new(false);

        for mode in [
            WipeMode::ZeroFill,
            WipeMode::RandomFill,
            WipeMode::NistClear,
            WipeMode::SoftClean,
        ] {
            let err = run_wipe(
                &sys_meta,
                &mut sys_dev,
                mode,
                Some(Path::new("backup.scb")),
                &cancel,
                |_| {},
            )
            .unwrap_err();
            assert!(err.contains("Refusing destructive operation"));
        }

        let err =
            run_restore_soft_clean(&sys_meta, &mut sys_dev, Path::new("backup.scb")).unwrap_err();
        assert!(err.contains("Refusing destructive operation"));
        assert_eq!(sys_dev.write_count, 0);
    }

    #[test]
    fn soft_clean_refuses_backup_path_on_target_device_mount_point() {
        let size = 64 * 1024u64;
        #[cfg(target_os = "windows")]
        let (mounts, bad_path) = (
            vec![r"E:\".to_string()],
            PathBuf::from(r"E:\softclean\meta.scb"),
        );
        #[cfg(not(target_os = "windows"))]
        let (mounts, bad_path) = (
            vec!["/mnt/usb".to_string()],
            PathBuf::from("/mnt/usb/softclean/meta.scb"),
        );

        let meta = test_device(false, size, mounts);
        let mut dev = SimBlockDevice::new(size, 512, FaultMode::Healthy);
        let cancel = AtomicBool::new(false);

        let err = run_wipe(
            &meta,
            &mut dev,
            WipeMode::SoftClean,
            Some(&bad_path),
            &cancel,
            |_| {},
        )
        .unwrap_err();
        assert!(err.contains("located on target device"));
        assert_eq!(dev.write_count, 0);
    }

    #[test]
    fn wipe_cancellation_flag_exits_cleanly_without_writes() {
        let size = 64 * 1024u64;
        let meta = test_device(false, size, vec![]);
        let mut dev = SimBlockDevice::new(size, 512, FaultMode::Healthy);
        let cancel = AtomicBool::new(true);
        let mut events = Vec::new();

        let report = run_wipe(&meta, &mut dev, WipeMode::ZeroFill, None, &cancel, |e| {
            events.push(e)
        })
        .unwrap();

        assert!(report.cancelled);
        assert_eq!(report.bytes_processed, 0);
        assert_eq!(dev.write_count, 0);
        assert_eq!(events.last().map(|e| e.phase), Some(WipePhase::Cancelled));
    }

    #[test]
    fn soft_clean_handles_device_smaller_than_one_mib() {
        let size = 128 * 1024u64;
        let meta = test_device(false, size, vec![]);
        let mut dev = SimBlockDevice::new(size, 512, FaultMode::Healthy);
        seed_sim_device(&mut dev, size);

        let mut expected = AlignedBuf::new(size as usize, 512).unwrap();
        dev.read_at(0, expected.as_mut_slice()).unwrap();

        let bundle_path = temp_bundle_path("small_dev");
        let cancel = AtomicBool::new(false);
        let clean_rep = run_wipe(
            &meta,
            &mut dev,
            WipeMode::SoftClean,
            Some(&bundle_path),
            &cancel,
            |_| {},
        )
        .unwrap();
        assert_eq!(clean_rep.bytes_processed, size);

        let restore_rep = run_restore_soft_clean(&meta, &mut dev, &bundle_path).unwrap();
        assert_eq!(restore_rep.bytes_processed, size);

        let mut restored = AlignedBuf::new(size as usize, 512).unwrap();
        dev.read_at(0, restored.as_mut_slice()).unwrap();
        assert_eq!(restored.as_slice(), expected.as_slice());

        let _ = std::fs::remove_file(&bundle_path);
    }

    #[test]
    fn serde_types_use_camel_case_fields() {
        let evt = WipeProgressEvent {
            phase: WipePhase::BackingUp,
            percent: 42.5,
            processed_bytes: 512,
            total_bytes: 1024,
            throughput_mb_per_sec: 88.0,
        };
        let evt_json = serde_json::to_value(&evt).unwrap();
        assert_eq!(evt_json["phase"], "backingUp");
        assert_eq!(evt_json["processedBytes"], 512);
        assert_eq!(evt_json["totalBytes"], 1024);
        assert_eq!(evt_json["throughputMbPerSec"], 88.0);

        let report = WipeReport {
            device_id: "dev2".into(),
            mode: WipeMode::NistClear,
            bytes_processed: 1024,
            backup_path: Some("meta.scb".into()),
            backup_sha256: Some("deadbeef".into()),
            reversible: false,
            elapsed_ms: 99,
            cancelled: false,
            summary: "done".into(),
        };
        let rep_json = serde_json::to_value(&report).unwrap();
        assert_eq!(rep_json["deviceId"], "dev2");
        assert_eq!(rep_json["mode"], "nistClear");
        assert_eq!(rep_json["bytesProcessed"], 1024);
        assert_eq!(rep_json["backupPath"], "meta.scb");
        assert_eq!(rep_json["backupSha256"], "deadbeef");
        assert_eq!(rep_json["elapsedMs"], 99);
    }
}
